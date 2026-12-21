//! Bridges between Prism and the OBS/`FFmpeg` ecosystem.
//!
//! `FFmpeg` runs as a child process (invoked, never linked) and owns the
//! SRT connection and RTP output, with timestamped MPEG-TS over local
//! pipes. The CLI receives RTP, assembles H.264 access units, and forwards
//! them to `FFmpeg` for normalization. Prism carries H.264 between bridges.
//!
//! `FFmpeg` is a deployment dependency documented per command; nothing in this
//! module links against it.

mod transport_stream;

use std::net::SocketAddr;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use prism::media::sender::max_strip_bytes;
use prism_sdk::{CodecKind, GeometryId, KeyIdentity, Receiver, Sender, StreamConfig};

use crate::ffmpeg::{FfmpegChild, FfmpegWriter, PIPE_TIMEOUT};

/// MTU used by bridges on standard Ethernet paths.
const BRIDGE_MTU_WIDTH: u16 = prism::protocol::P2_DEFAULT_MTU_WIDTH;

/// Access units buffered between `FFmpeg`'s reader thread and the Prism sender:
/// enough to absorb a slow sender without growing without bound.
const QUEUE_DEPTH: usize = 4;

/// External edge selected by the bridge command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Srt,
    Rtp,
}

/// Which side of the bridge talks to the external tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// External source -> Prism sender.
    Ingest,
    /// Prism receiver -> external sink.
    Export,
}

/// Settings shared by both bridge directions. The identity is owned and
/// consumed by `run`.
pub struct BridgeConfig {
    pub edge: Edge,
    pub direction: Direction,
    /// External URL: `srt://...` or `rtp://...`.
    pub url: String,
    /// SDP file: written on export, read on ingest for RTP.
    pub sdp: Option<String>,
    /// SRT latency buffer.
    pub latency_ms: u32,
    /// Pixel format the Prism side negotiates, matching the peer's encoder.
    pub pixel_format: prism_sdk::PixelFormat,
    /// `FFmpeg` executable.
    pub ffmpeg: String,
    /// Local Prism address: the port a sender targets in export mode.
    pub bind: SocketAddr,
    /// Prism peer (the other endpoint).
    pub peer: SocketAddr,
    pub peer_public_key: [u8; 32],
    pub identity: KeyIdentity,
    pub frames: Option<usize>,
}

/// Builds the `FFmpeg` arguments for one direction.
///
/// Ingest writes a video-only MPEG-TS stream to stdout. Exports read
/// timestamped MPEG-TS on stdin.
#[must_use]
pub fn ffmpeg_args(cfg: &BridgeConfig) -> Vec<String> {
    let mut a: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
    match (cfg.edge, cfg.direction) {
        (Edge::Srt, Direction::Ingest) => {
            a.extend(["-copyts", "-analyzeduration", "100000", "-f", "mpegts"].map(str::to_owned));
            a.extend(["-i".into(), srt_url(&cfg.url, cfg.latency_ms, false)]);
            push_ingest_output(&mut a);
        }
        (Edge::Srt, Direction::Export) => {
            a.extend(
                [
                    "-f",
                    "data",
                    "-raw_packet_size",
                    "1316",
                    "-i",
                    "pipe:0",
                    "-map",
                    "0:0",
                    "-c",
                    "copy",
                    "-flush_packets",
                    "1",
                    "-f",
                    "data",
                ]
                .map(str::to_owned),
            );
            a.push(srt_url(&cfg.url, cfg.latency_ms, true));
        }
        (Edge::Rtp, Direction::Ingest) => {
            push_timestamped_input(&mut a);
            push_ingest_output(&mut a);
        }
        (Edge::Rtp, Direction::Export) => {
            push_timestamped_input(&mut a);
            a.extend(["-map", "0:v:0", "-c:v", "copy"].map(str::to_owned));
            if let Some(sdp) = &cfg.sdp {
                a.extend(["-sdp_file".into(), sdp.clone()]);
            }
            // FFmpeg's immediate BYE can reach a receiver ahead of queued RTP.
            // Keep sender reports enabled and let the receiver time out after EOF.
            a.extend(["-f".into(), "rtp".into()]);
            a.push(cfg.url.clone());
        }
    }
    a
}

fn srt_drain_delay(url: &str, latency_ms: u32) -> Duration {
    let micros = url
        .split_once('?')
        .and_then(|(_, query)| {
            query.split('&').find_map(|p| {
                p.strip_prefix("latency=")
                    .and_then(|v| v.parse::<u64>().ok())
            })
        })
        .unwrap_or(u64::from(latency_ms) * 1000);
    Duration::from_micros(micros.saturating_mul(2).saturating_add(160_000))
}

fn push_timestamped_input(args: &mut Vec<String>) {
    args.extend(
        [
            "-copyts",
            "-analyzeduration",
            "100000",
            "-f",
            "mpegts",
            "-i",
            "pipe:0",
        ]
        .map(str::to_owned),
    );
}

fn push_ingest_output(args: &mut Vec<String>) {
    args.extend(
        [
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
            "-bsf:v",
            "h264_metadata=aud=insert",
            "-mpegts_start_pid",
            "256",
            "-mpegts_copyts",
            "1",
            "-omit_video_pes_length",
            "0",
            "-muxdelay",
            "0",
            "-flush_packets",
            "1",
            "-f",
            "mpegts",
            "pipe:1",
        ]
        .map(str::to_owned),
    );
}

/// Normalizes an SRT URL for the selected direction, adding the latency buffer
/// (`FFmpeg` takes microseconds) and the connection mode when absent.
#[must_use]
pub fn srt_url(url: &str, latency_ms: u32, export: bool) -> String {
    let trimmed = url.trim();
    if !trimmed.starts_with("srt://") && trimmed.contains("://") {
        return trimmed.to_owned();
    }
    let prefixed = if trimmed.starts_with("srt://") {
        trimmed.to_owned()
    } else {
        format!("srt://{trimmed}")
    };
    let (base, query) = match prefixed.split_once('?') {
        Some((head, query)) => (head.to_owned(), query),
        None => (prefixed, ""),
    };
    let mut params: Vec<String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    if !params.iter().any(|p| p.starts_with("latency=")) && latency_ms > 0 {
        params.push(format!("latency={}", u64::from(latency_ms) * 1000));
    }
    if !params.iter().any(|p| p.starts_with("mode=")) {
        // An ingest bridge connects out to OBS's listener; an export bridge
        // listens for the player or OBS input to connect in.
        params.push(if export {
            "mode=listener".into()
        } else {
            "mode=caller".into()
        });
    }
    if export && !params.iter().any(|p| p.starts_with("linger=")) {
        params.push("linger=2".into());
    }
    if export && !params.iter().any(|p| p.starts_with("pkt_size=")) {
        params.push("pkt_size=1316".into());
    }
    if params.is_empty() {
        base
    } else {
        format!("{base}?{}", params.join("&"))
    }
}

/// Splits Annex B bytes into NAL units, keeping the start codes.
#[must_use]
pub fn annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut nals = Vec::with_capacity(starts.len());
    for (n, &s) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(data.len());
        nals.push(&data[s..end]);
    }
    nals
}

/// NAL unit type from a start-code-prefixed unit.
fn nal_type(nal: &[u8]) -> Option<u8> {
    let idx = nal.windows(3).position(|w| w == [0, 0, 1])?;
    nal.get(idx + 3).map(|b| b & 0x1F)
}

/// Reassembles an H.264 RTP payload stream (RFC 6184) into Annex B NAL units.
///
/// `FFmpeg`'s RTP muxer fragments large NAL units as FU-A, so a receiver cannot
/// parse them as a plain byte stream; single NAL unit, STAP-A, and FU-A
/// packets are the packetization modes the bridge accepts.
#[derive(Default)]
pub struct RtpDepacketizer {
    out: Vec<u8>,
    fu: Option<Vec<u8>>,
    fu_next_sequence: Option<u16>,
}

impl RtpDepacketizer {
    /// Feeds one RTP packet (header included) and returns completed NAL units
    /// as Annex B bytes.
    pub fn push(&mut self, packet: &[u8]) -> Vec<u8> {
        let Some(header_len) = rtp_header_len(packet) else {
            return Vec::new();
        };
        let payload_end = if packet[0] & 0x20 == 0 {
            packet.len()
        } else {
            let padding = usize::from(packet[packet.len() - 1]);
            if padding == 0 || padding > packet.len() - header_len {
                return Vec::new();
            }
            packet.len() - padding
        };
        let payload = &packet[header_len..payload_end];
        let Some(&first) = payload.first() else {
            return Vec::new();
        };
        match first & 0x1F {
            // FU-A: a fragmented NAL unit spanning several packets.
            28 => {
                let Some(&second) = payload.get(1) else {
                    return Vec::new();
                };
                let sequence = u16::from_be_bytes([packet[2], packet[3]]);
                let start = second & 0x80 != 0;
                let end = second & 0x40 != 0;
                let reconstructed = (first & 0xE0) | (second & 0x1F);
                if start {
                    self.fu = Some(vec![reconstructed]);
                } else if self.fu_next_sequence != Some(sequence) {
                    self.fu = None;
                    self.fu_next_sequence = None;
                    return Vec::new();
                }
                self.fu_next_sequence = Some(sequence.wrapping_add(1));
                if let Some(unit) = self.fu.as_mut() {
                    unit.extend_from_slice(&payload[2..]);
                    if end {
                        let done = self.fu.take().unwrap_or_default();
                        self.fu_next_sequence = None;
                        self.out.extend_from_slice(&[0, 0, 0, 1]);
                        self.out.extend_from_slice(&done);
                    }
                }
            }
            // STAP-A: several whole NAL units in one packet.
            24 => {
                let mut i = 1;
                while i + 2 <= payload.len() {
                    let size = usize::from(payload[i]) << 8 | usize::from(payload[i + 1]);
                    let begin = i + 2;
                    let Some(nal) = payload
                        .get(begin..begin + size)
                        .filter(|nal| !nal.is_empty())
                    else {
                        self.out.clear();
                        return Vec::new();
                    };
                    self.out.extend_from_slice(&[0, 0, 0, 1]);
                    self.out.extend_from_slice(nal);
                    i = begin + size;
                }
            }
            // A single NAL unit in this packet.
            1..=23 => {
                self.out.extend_from_slice(&[0, 0, 0, 1]);
                self.out.extend_from_slice(payload);
            }
            _ => {}
        }
        std::mem::take(&mut self.out)
    }
}

#[derive(Default)]
struct RtpFrames {
    depacketizer: RtpDepacketizer,
    ssrc: Option<u32>,
    sequence: Option<u16>,
    timestamp: Option<u32>,
    finished: bool,
    damaged: bool,
    annexb: Vec<u8>,
}

impl RtpFrames {
    fn push(&mut self, packet: &[u8]) -> Option<(u32, &[u8])> {
        let header_len = rtp_header_len(packet)?;
        let ssrc = u32::from_be_bytes(packet[8..12].try_into().ok()?);
        if *self.ssrc.get_or_insert(ssrc) != ssrc {
            return None;
        }
        let sequence = u16::from_be_bytes([packet[2], packet[3]]);
        let distance = self
            .sequence
            .map_or(1, |prev| sequence.wrapping_sub(prev).cast_signed());
        if distance <= 0 {
            return None;
        }
        self.sequence = Some(sequence);
        let timestamp = u32::from_be_bytes(packet[4..8].try_into().ok()?);
        if self.timestamp != Some(timestamp) {
            self.timestamp = Some(timestamp);
            self.finished = false;
            self.damaged = false;
            self.annexb.clear();
            self.depacketizer.fu = None;
            self.depacketizer.fu_next_sequence = None;
        }
        if self.finished {
            return None;
        }
        self.damaged |= distance != 1;
        if !self.damaged {
            let kind = packet.get(header_len)? & 0x1f;
            let nals = self.depacketizer.push(packet);
            let limit = max_strip_bytes(BRIDGE_MTU_WIDTH, prism_sdk::FecMode::StripXor);
            self.damaged = (nals.is_empty() && (kind != 28 || self.depacketizer.fu.is_none()))
                || self.annexb.len() + nals.len() > limit
                || self
                    .depacketizer
                    .fu
                    .as_ref()
                    .is_some_and(|fu| fu.len() > limit);
            if !self.damaged {
                self.annexb.extend_from_slice(&nals);
            }
        }
        if packet[1] & 0x80 == 0 {
            return None;
        }
        self.finished = true;
        (!self.damaged && self.depacketizer.fu.is_none() && contains_vcl(&self.annexb))
            .then_some((timestamp, &self.annexb))
    }
}

/// Extracts the H.264 parameter sets announced in an SDP as
/// `a=fmtp:... sprop-parameter-sets=<SPS>,<PPS>` (RFC 6184 8.1), returned as
/// Annex B so a receiver has them before the first in-band update.
#[must_use]
pub fn sdp_parameter_sets(sdp: &str) -> Vec<u8> {
    use base64::Engine as _;
    let mut out = Vec::new();
    for line in sdp.lines() {
        let Some(rest) = line.split_once("sprop-parameter-sets=").map(|(_, r)| r) else {
            continue;
        };
        let value = rest.split([';', ' ']).next().unwrap_or("");
        for item in value.split(',') {
            let Ok(nal) = base64::engine::general_purpose::STANDARD.decode(item) else {
                continue;
            };
            if nal.is_empty() {
                continue;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&nal);
        }
    }
    out
}

/// Length of an RTP header including CSRC list and the extension when present.
fn rtp_header_len(packet: &[u8]) -> Option<usize> {
    let first = *packet.first()?;
    if first >> 6 != 2 {
        return None; // not RTP version 2
    }
    let mut len = 12 + 4 * usize::from(first & 0x0F);
    if first & 0x10 != 0 {
        let ext = packet.get(len..len + 4)?;
        let words = usize::from(ext[2]) << 8 | usize::from(ext[3]);
        len += 4 + 4 * words;
    }
    (packet.len() >= len).then_some(len)
}

fn contains_vcl(data: &[u8]) -> bool {
    annexb_nals(data)
        .iter()
        .any(|nal| nal_type(nal).is_some_and(|kind| (1..=5).contains(&kind)))
}

fn ffmpeg_command(cfg: &BridgeConfig) -> Command {
    let mut command = Command::new(&cfg.ffmpeg);
    command.args(ffmpeg_args(cfg)).stderr(Stdio::inherit());
    command
}

/// Codec the Prism side of a bridge uses: external H.264 access units.
///
/// One access unit travels as one strip, so its limit is the fragment capacity
/// of the configured MTU.
#[must_use]
pub fn bridge_codec(mtu_width: u16, pixel_format: prism_sdk::PixelFormat) -> CodecKind {
    CodecKind::External {
        profile: prism_sdk::CodecProfile::Avc422,
        geometry_id: GeometryId::Standard,
        pixel_format,
        max_unit_bytes: max_strip_bytes(mtu_width, prism_sdk::FecMode::StripXor) as u32,
    }
}

/// Runs one bridge direction until the external stream ends or `frames` units
/// were transferred.
///
/// # Errors
/// Returns a message on `FFmpeg`, socket, handshake, or protocol failure.
fn rtp_bind_address(url: &str) -> Result<SocketAddr, String> {
    let address = url
        .strip_prefix("rtp://")
        .and_then(|s| s.split('?').next())
        .unwrap_or("")
        .trim_end_matches('/')
        .parse::<SocketAddr>()
        .map_err(|_| "RTP ingest URL must contain an IPv4 address and port".to_owned())?;
    if !address.is_ipv4() || address.port() == 0 {
        return Err("RTP ingest URL requires an IPv4 address and nonzero port".to_owned());
    }
    Ok(address)
}

fn read_rtp_sdp(path: &str, port: u16) -> Result<(u8, Vec<u8>), String> {
    use std::io::Read as _;

    const MAX_SDP_BYTES: u64 = 16 * 1024;
    let mut sdp = String::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_SDP_BYTES + 1).read_to_string(&mut sdp))
        .map_err(|e| format!("reading RTP SDP '{path}': {e}"))?;
    if sdp.len() as u64 > MAX_SDP_BYTES {
        return Err(format!("RTP SDP '{path}' exceeds {MAX_SDP_BYTES} bytes"));
    }
    let invalid =
        || format!("RTP SDP '{path}' must describe one H264/90000 video stream on port {port}");
    let mut streams = sdp.lines().filter_map(|line| line.strip_prefix("m="));
    let mut media = streams.next().ok_or_else(invalid)?.split_whitespace();
    if streams.next().is_some()
        || media.next() != Some("video")
        || media.next().and_then(|value| value.parse().ok()) != Some(port)
        || media.next() != Some("RTP/AVP")
    {
        return Err(invalid());
    }
    let payload = media
        .next()
        .and_then(|value| value.parse::<u8>().ok())
        .filter(|pt| (96..=127).contains(pt))
        .filter(|_| media.next().is_none())
        .ok_or_else(invalid)?;
    let mapping = format!("a=rtpmap:{payload} ");
    if !sdp.lines().any(|line| {
        line.strip_prefix(&mapping)
            .is_some_and(|codec| codec.trim().eq_ignore_ascii_case("H264/90000"))
    }) {
        return Err(invalid());
    }
    Ok((payload, sdp_parameter_sets(&sdp)))
}

/// Transfers one H.264 stream and returns the number of access units forwarded.
///
/// # Errors
/// Returns a message on `FFmpeg`, socket, handshake, or protocol failure.
pub fn run_interruptible(cfg: BridgeConfig) -> Result<usize, String> {
    crate::interrupt::run("bridge", |cancelled| run(cfg, cancelled))
}

fn check_interrupt(cancelled: &AtomicBool) -> Result<(), String> {
    if cancelled.load(Ordering::Relaxed) {
        Err("bridge interrupted".to_owned())
    } else {
        Ok(())
    }
}

fn run(cfg: BridgeConfig, cancelled: &AtomicBool) -> Result<usize, String> {
    match cfg.direction {
        Direction::Ingest => {
            let rtp = (cfg.edge == Edge::Rtp)
                .then(|| RtpInput::bind(&cfg))
                .transpose()?;
            run_ingest(cfg, rtp, cancelled)
        }
        Direction::Export => run_export(cfg, cancelled),
    }
}

fn run_export(cfg: BridgeConfig, cancelled: &AtomicBool) -> Result<usize, String> {
    let mut ff = FfmpegWriter::spawn(ffmpeg_command(&cfg).stdout(Stdio::null()))?;
    let mut config = StreamConfig::default_1080p60(
        cfg.bind,
        cfg.identity,
        cfg.peer_public_key,
        bridge_codec(BRIDGE_MTU_WIDTH, cfg.pixel_format),
    );
    config.mtu_width = BRIDGE_MTU_WIDTH;
    let mut rx = Receiver::bind(config)
        .and_then(|bound| bound.accept_interruptible(cancelled))
        .map_err(|e| e.to_string())?;
    let result = (|| {
        let mut transport = transport_stream::Writer::default();
        let mut transferred = 0;
        let mut last_write = Instant::now();
        let idle_limit = Duration::from_secs(if cfg.frames.is_some() { 60 } else { 10 });
        while cfg.frames.is_none_or(|limit| transferred < limit) {
            check_interrupt(cancelled)?;
            match rx.recv_access_unit(100) {
                Ok(Some(au)) => {
                    ff.write(
                        &[transport.frame(&au.payload, au.pts_90khz, au.is_idr)],
                        cancelled,
                    )?;
                    last_write = Instant::now();
                    let _ = rx.report_decode(au.frame_id, 0, true);
                    rx.recycle_access_unit(au);
                    transferred += 1;
                }
                Ok(None) if last_write.elapsed() >= idle_limit => break,
                Ok(None) => {}
                Err(prism_sdk::SdkError::Closed) => break,
                Err(e) => return Err(e.to_string()),
            }
        }
        if cfg.edge == Edge::Srt && transferred > 0 {
            let padding = transport.pad_srt_payload();
            if !padding.is_empty() {
                ff.write(&[padding], cancelled)?;
                last_write = Instant::now();
            }
            // libsrt's linger waits for sends, not delayed receiver delivery.
            let drain = srt_drain_delay(&cfg.url, cfg.latency_ms);
            loop {
                check_interrupt(cancelled)?;
                let remaining = drain.saturating_sub(last_write.elapsed());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(20)));
            }
        }
        ensure_frame_count(transferred, cfg.frames)?;
        Ok(transferred)
    })();
    rx.close();
    let transferred = result?;
    ff.finish(cancelled)?;
    Ok(transferred)
}

struct RtpInput {
    socket: std::net::UdpSocket,
    control: std::net::UdpSocket,
    payload_type: u8,
    seed: Vec<u8>,
}

impl RtpInput {
    fn bind(cfg: &BridgeConfig) -> Result<Self, String> {
        let address = rtp_bind_address(&cfg.url)?;
        let control_port = address
            .port()
            .checked_add(1)
            .ok_or("RTP port must leave room for the next RTCP port")?;
        let control_address = SocketAddr::new(address.ip(), control_port);
        let (payload_type, seed) = cfg.sdp.as_deref().map_or_else(
            || Ok((96, Vec::new())),
            |path| read_rtp_sdp(path, address.port()),
        )?;
        let socket = std::net::UdpSocket::bind(address)
            .map_err(|e| format!("binding RTP address {address}: {e}"))?;
        let control = std::net::UdpSocket::bind(control_address)
            .map_err(|e| format!("binding RTCP address {control_address}: {e}"))?;
        control.set_nonblocking(true).map_err(|e| e.to_string())?;
        socket
            .set_read_timeout(Some(Duration::from_millis(10)))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            socket,
            control,
            payload_type,
            seed,
        })
    }

    fn feed(
        mut self,
        mut input: ChildStdin,
        limit: Option<usize>,
        stopped: &AtomicBool,
        write_started: &Mutex<Option<Instant>>,
    ) -> std::io::Result<()> {
        use std::io::{ErrorKind, Write};
        use std::sync::atomic::Ordering;

        let mut packet = vec![0; 65_536];
        let mut units = RtpFrames::default();
        let mut writer = transport_stream::Writer::default();
        let mut sent = 0;
        let mut source_ip = None;
        while limit.is_none_or(|limit| sent < limit) && !stopped.load(Ordering::Relaxed) {
            match self.socket.recv_from(&mut packet) {
                Ok((n, source))
                    if n >= 12
                        && packet[1] & 0x7f == self.payload_type
                        && source_ip.is_none_or(|ip| ip == source.ip()) =>
                {
                    if let Some((pts, unit)) = units.push(&packet[..n]) {
                        let unit = if self.seed.is_empty() {
                            unit
                        } else {
                            self.seed.extend_from_slice(unit);
                            &self.seed
                        };
                        let data = writer.frame(unit, pts, is_idr(unit));
                        *write_started.lock().unwrap() = Some(Instant::now());
                        let result = input.write_all(data);
                        *write_started.lock().unwrap() = None;
                        result?;
                        self.seed.clear();
                        sent += 1;
                    }
                    if units.ssrc.is_some() {
                        source_ip = Some(source.ip());
                    }
                }
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    // Let queued media reach the pipe before reacting to BYE.
                    for _ in 0..16 {
                        match self.control.recv_from(&mut packet) {
                            Ok((n, source)) => {
                                if source_ip == Some(source.ip())
                                    && units.ssrc.is_some_and(|ssrc| rtcp_bye(&packet[..n], ssrc))
                                {
                                    return Ok(());
                                }
                            }
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(e) if e.kind() == ErrorKind::Interrupted => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

fn rtcp_bye(mut packet: &[u8], ssrc: u32) -> bool {
    let mut matched = false;
    let source = ssrc.to_be_bytes();
    while let Some(header) = packet.get(..4) {
        let size = 4 * (1 + usize::from(u16::from_be_bytes([header[2], header[3]])));
        let Some(body) = packet.get(4..size).filter(|_| header[0] >> 6 == 2) else {
            return false;
        };
        let sources_len = 4 * usize::from(header[0] & 0x1f);
        if header[1] == 203 {
            let Some(sources) = body.get(..sources_len) else {
                return false;
            };
            matched |= sources.as_chunks::<4>().0.contains(&source);
        }
        packet = &packet[size..];
    }
    matched && packet.is_empty()
}

fn is_idr(annexb: &[u8]) -> bool {
    annexb_nals(annexb)
        .iter()
        .any(|nal| nal_type(nal) == Some(5))
}

fn run_ingest(
    cfg: BridgeConfig,
    rtp: Option<RtpInput>,
    cancelled: &AtomicBool,
) -> Result<usize, String> {
    use std::sync::{Arc, mpsc};

    let mut ff = FfmpegChild::spawn(
        ffmpeg_command(&cfg)
            .stdin(if rtp.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped()),
    )?;
    let output = ff.take_stdout().ok_or("ffmpeg stdout unavailable")?;
    let mut config = StreamConfig::default_1080p60(
        cfg.bind,
        cfg.identity,
        cfg.peer_public_key,
        bridge_codec(BRIDGE_MTU_WIDTH, cfg.pixel_format),
    );
    config.mtu_width = BRIDGE_MTU_WIDTH;
    config.peer_addr = Some(cfg.peer);
    let mut tx = Sender::connect_interruptible(config, cancelled).map_err(|e| e.to_string())?;
    let (units, video) = mpsc::sync_channel(QUEUE_DEPTH);
    let stopped = Arc::new(AtomicBool::new(false));
    let write_started = Arc::new(Mutex::new(None));
    let producer = rtp.map(|rtp| {
        let input = ff.take_stdin().expect("FFmpeg stdin is piped");
        let stopped = Arc::clone(&stopped);
        let write_started = Arc::clone(&write_started);
        let errors = units.clone();
        std::thread::spawn(move || {
            if let Err(err) = rtp.feed(input, cfg.frames, &stopped, &write_started) {
                let _ = errors.send(Err(format!("feeding RTP to FFmpeg: {err}")));
            }
        })
    });
    let reader = std::thread::spawn(move || {
        let limit = max_strip_bytes(BRIDGE_MTU_WIDTH, prism_sdk::FecMode::StripXor);
        let mut reader = transport_stream::Reader::new(std::io::BufReader::new(output), limit);
        loop {
            match reader.next() {
                Ok(Some(unit)) => {
                    if units.send(Ok(Some(unit))).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = units.send(Ok(None));
                    break;
                }
                Err(err) => {
                    let _ = units.send(Err(format!("reading FFmpeg MPEG-TS: {err}")));
                    break;
                }
            }
        }
    });

    let mut transferred = 0;
    let result = (|| {
        let mut deadline = Instant::now() + Duration::from_secs(30);
        while cfg.frames.is_none_or(|limit| transferred < limit) {
            check_interrupt(cancelled)?;
            if write_started
                .lock()
                .unwrap()
                .is_some_and(|start| start.elapsed() >= PIPE_TIMEOUT)
            {
                return Err(format!(
                    "ffmpeg did not read RTP video within {PIPE_TIMEOUT:?}"
                ));
            }
            tx.poll_feedback().map_err(|e| e.to_string())?;
            match video.recv_timeout(Duration::from_millis(20)) {
                Ok(Ok(Some(unit))) => {
                    deadline = Instant::now() + Duration::from_secs(30);
                    tx.send_access_unit(&unit.annexb, unit.pts, is_idr(&unit.annexb))
                        .map_err(|e| e.to_string())?;
                    transferred += 1;
                }
                Ok(Ok(None)) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Ok(Err(err)) => return Err(err),
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() > deadline => {
                    return Err("no external video arrived within 30 s".to_owned());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        ensure_frame_count(transferred, cfg.frames)
    })();
    tx.close();
    stopped.store(true, Ordering::Relaxed);
    drop(video);
    let stop = result.is_err() || cfg.frames.is_some_and(|limit| transferred >= limit);
    let finished = ff.finish(|| stop || cancelled.load(Ordering::Relaxed), PIPE_TIMEOUT);
    drop(ff);
    reader.join().map_err(|_| "FFmpeg reader panicked")?;
    if let Some(producer) = producer {
        producer.join().map_err(|_| "RTP reader panicked")?;
    }
    result?;
    finished?;
    Ok(transferred)
}

fn ensure_frame_count(transferred: usize, requested: Option<usize>) -> Result<(), String> {
    if let Some(requested) = requested
        && transferred < requested
    {
        return Err(format!(
            "bridge transferred {transferred} of {requested} requested access units"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_bridge_reports_incomplete_transfer() {
        assert!(ensure_frame_count(2, Some(3)).is_err());
        assert!(ensure_frame_count(3, Some(3)).is_ok());
        assert!(ensure_frame_count(2, None).is_ok());
    }

    #[test]
    fn rtp_ingest_uses_requested_ipv4_bind_address() {
        assert_eq!(
            "0.0.0.0:5004".parse::<SocketAddr>().unwrap(),
            rtp_bind_address("rtp://0.0.0.0:5004").unwrap()
        );
        assert_eq!(
            "127.0.0.1:5004".parse::<SocketAddr>().unwrap(),
            rtp_bind_address("rtp://127.0.0.1:5004?foo=bar").unwrap()
        );
        assert!(rtp_bind_address("rtp://0.0.0.0:0").is_err());
        assert!(rtp_bind_address("rtp://[::1]:5004").is_err());
        assert!(rtp_bind_address("rtp://invalid").is_err());
    }

    #[test]
    fn rtp_ingest_rejects_missing_sdp_before_starting_ffmpeg() {
        let mut config = cfg(Edge::Rtp, Direction::Ingest);
        config.url = "rtp://127.0.0.1:5004".to_owned();
        config.sdp = Some("/nonexistent/prism-test.sdp".to_owned());
        config.ffmpeg = "/nonexistent/prism-test-ffmpeg".to_owned();
        let message = run(config, &AtomicBool::new(false)).unwrap_err();
        assert!(message.contains("reading RTP SDP"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn srt_ingest_keeps_prism_alive_while_ffmpeg_is_silent() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("prism-bridge-idle-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("ffmpeg");
        std::fs::write(&path, "#!/bin/sh\n/bin/sleep 6\nexec /bin/cat \"$0.ts\"\n").unwrap();
        let media = path.with_extension("ts");
        std::fs::write(
            &media,
            transport_stream::Writer::default().frame(&[0, 0, 1, 0x65, 1], 1234, true),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut config = cfg(Edge::Srt, Direction::Ingest);
        let rx_id = KeyIdentity::generate().unwrap();
        config.peer_public_key = rx_id.public_key();
        let codec = bridge_codec(BRIDGE_MTU_WIDTH, config.pixel_format);
        let bound = Receiver::bind(StreamConfig::default_1080p60(
            "127.0.0.1:0".parse().unwrap(),
            rx_id,
            config.identity.public_key(),
            codec,
        ))
        .unwrap();
        config.bind = "127.0.0.1:0".parse().unwrap();
        config.peer = SocketAddr::from(([127, 0, 0, 1], bound.local_port().unwrap()));
        config.ffmpeg = path.to_str().unwrap().to_owned();
        config.frames = Some(1);
        let bridge = std::thread::spawn(move || run(config, &AtomicBool::new(false)));
        let result = bound.accept().unwrap().recv_access_unit(8000);
        let transferred = bridge.join().unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(media).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert_eq!(Ok(1), transferred);
        assert_eq!(
            1234,
            result.unwrap().expect("missing access unit").pts_90khz
        );
    }

    #[cfg(unix)]
    #[test]
    fn rtp_ingest_drops_damaged_picture_and_drains_on_rtcp_bye() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("prism-bridge-cat-{}", std::process::id()));
        std::fs::write(&path, "#!/bin/sh\nexec /bin/cat\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let tx_id = KeyIdentity::generate().unwrap();
        let rx_id = KeyIdentity::generate().unwrap();
        let tx_pub = tx_id.public_key();
        let rx_pub = rx_id.public_key();
        let codec = bridge_codec(BRIDGE_MTU_WIDTH, prism_sdk::PixelFormat::Yuv422p);
        let bound = Receiver::bind(StreamConfig::default_1080p60(
            "127.0.0.1:0".parse().unwrap(),
            rx_id,
            tx_pub,
            codec,
        ))
        .unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 1], bound.local_port().unwrap()));
        let mut config = BridgeConfig {
            edge: Edge::Rtp,
            direction: Direction::Ingest,
            url: String::new(),
            sdp: None,
            latency_ms: 120,
            pixel_format: prism_sdk::PixelFormat::Yuv422p,
            ffmpeg: path.to_string_lossy().into_owned(),
            bind: "127.0.0.1:0".parse().unwrap(),
            peer,
            peer_public_key: rx_pub,
            identity: tx_id,
            frames: None,
        };
        let (port, input) = bind_test_rtp(&mut config);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(run_ingest(config, Some(input), &AtomicBool::new(false)));
        });
        let mut rx = bound.accept().unwrap();
        let source = std::thread::spawn(move || {
            let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let mut sequence = 0u16;
            for (frame, timestamp) in [1234u32, 2000, 3333, 8000].into_iter().enumerate() {
                let slice = [0x65u8, frame as u8, 2];
                for payload in [&[9u8, 0xf0][..], &slice[..]] {
                    if timestamp == 2000 && payload[0] == 0x65 {
                        sequence = sequence.wrapping_add(1);
                    }
                    let mut packet = vec![
                        0x80,
                        if payload[0] == 0x65 { 0xe0 } else { 96 },
                        (sequence >> 8) as u8,
                        sequence as u8,
                    ];
                    packet.extend_from_slice(&timestamp.to_be_bytes());
                    packet.extend_from_slice(&[0, 0, 0, 1]);
                    packet.extend_from_slice(payload);
                    let _ = sock.send_to(&packet, ("127.0.0.1", port));
                    sequence = sequence.wrapping_add(1);
                }
                if frame == 0 {
                    let other_source = [0x81, 203, 0, 1, 0, 0, 0, 2];
                    sock.send_to(&other_source, ("127.0.0.1", port + 1))
                        .unwrap();
                    std::thread::sleep(Duration::from_millis(35));
                }
            }
            let bye = [0x81, 203, 0, 1, 0, 0, 0, 1];
            sock.send_to(&bye, ("127.0.0.1", port + 1)).unwrap();
        });
        let received: Vec<_> = (0..3)
            .map(|_| {
                rx.recv_access_unit(1500)
                    .unwrap()
                    .expect("missing access unit")
            })
            .collect();
        source.join().unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            vec![1234, 3333, 8000],
            received.iter().map(|au| au.pts_90khz).collect::<Vec<_>>()
        );
        assert_eq!(
            vec![0, 1, 2],
            received.iter().map(|au| au.frame_id).collect::<Vec<_>>()
        );
        assert_eq!(
            done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("bridge did not stop")
                .unwrap(),
            3
        );
        rx.close();
    }

    #[cfg(unix)]
    fn bind_test_rtp(cfg: &mut BridgeConfig) -> (u16, RtpInput) {
        let mut error = String::new();
        for _ in 0..16 {
            let candidate = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = candidate.local_addr().unwrap().port();
            drop(candidate);
            cfg.url = format!("rtp://127.0.0.1:{port}");
            match RtpInput::bind(cfg) {
                Ok(input) => return (port, input),
                Err(err) => error = err,
            }
        }
        panic!("could not reserve RTP and RTCP: {error}");
    }

    #[cfg(unix)]
    #[test]
    fn rtp_ingest_reports_ffmpeg_exit_with_idle_source() {
        let mut config = cfg(Edge::Rtp, Direction::Ingest);
        config.sdp = None;
        config.ffmpeg = "/usr/bin/false".to_owned();
        config.bind = "127.0.0.1:0".parse().unwrap();
        let rx_id = KeyIdentity::generate().unwrap();
        config.peer_public_key = rx_id.public_key();
        let bound = Receiver::bind(StreamConfig::default_1080p60(
            "127.0.0.1:0".parse().unwrap(),
            rx_id,
            config.identity.public_key(),
            bridge_codec(BRIDGE_MTU_WIDTH, config.pixel_format),
        ))
        .unwrap();
        config.peer = SocketAddr::from(([127, 0, 0, 1], bound.local_port().unwrap()));
        let (_, input) = bind_test_rtp(&mut config);
        let (finished, result) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            finished
                .send(run_ingest(config, Some(input), &AtomicBool::new(false)))
                .unwrap();
        });
        let accepted = bound.accept();
        let error = result
            .recv_timeout(Duration::from_secs(2))
            .expect("bridge did not report FFmpeg exit")
            .unwrap_err();
        worker.join().unwrap();
        assert!(error.contains("ffmpeg exited"), "{error}");
        assert!(accepted.is_ok(), "receiver did not complete the handshake");
    }

    fn cfg(edge: Edge, direction: Direction) -> BridgeConfig {
        BridgeConfig {
            edge,
            direction,
            url: "srt://127.0.0.1:6000".to_owned(),
            sdp: Some("/tmp/x.sdp".to_owned()),
            latency_ms: 120,
            pixel_format: prism_sdk::PixelFormat::Yuv422p,
            ffmpeg: "ffmpeg".to_owned(),
            bind: "127.0.0.1:5291".parse().unwrap(),
            peer: "127.0.0.1:5290".parse().unwrap(),
            peer_public_key: [0; 32],
            identity: KeyIdentity::generate().unwrap(),
            frames: None,
        }
    }

    #[test]
    fn srt_url_adds_latency_in_microseconds_and_mode() {
        assert_eq!(
            "srt://h:1?latency=120000&mode=caller",
            srt_url("srt://h:1", 120, false)
        );
        assert_eq!(
            "srt://h:1?latency=120000&mode=listener&linger=2&pkt_size=1316",
            srt_url("h:1", 120, true)
        );
        assert_eq!(
            "srt://h:1?mode=listener&latency=9000&linger=3&pkt_size=1316",
            srt_url("srt://h:1?mode=listener&latency=9000&linger=3", 120, true)
        );
    }

    #[test]
    fn ffmpeg_args_match_the_direction() {
        let ingest = ffmpeg_args(&cfg(Edge::Srt, Direction::Ingest));
        assert!(!ingest.windows(2).any(|w| w == ["-fflags", "nobuffer"]));
        assert!(ingest.windows(2).any(|w| w == ["-f", "mpegts"]));
        assert_eq!(Some(&"pipe:1".to_owned()), ingest.last());
        let export = ffmpeg_args(&cfg(Edge::Srt, Direction::Export));
        assert!(export.windows(2).any(|w| w == ["-raw_packet_size", "1316"]));
        assert!(export.windows(2).any(|w| w == ["-f", "data"]));
        assert!(export.iter().any(|a| a.starts_with("srt://")));
        let rtp_out = ffmpeg_args(&cfg(Edge::Rtp, Direction::Export));
        assert!(rtp_out.windows(2).any(|w| w == ["-sdp_file", "/tmp/x.sdp"]));
        assert!(
            rtp_out
                .windows(4)
                .any(|w| w == ["-f", "mpegts", "-i", "pipe:0"])
        );
    }

    #[test]
    fn depacketizer_reassembles_fu_a_and_keeps_single_nals() {
        let sequence = std::cell::Cell::new(0u16);
        let rtp = |payload: &[u8]| {
            let value = sequence.get();
            sequence.set(value.wrapping_add(1));
            let mut p = vec![
                0x80u8,
                96,
                (value >> 8) as u8,
                value as u8,
                0,
                0,
                0,
                1,
                0x11,
                0x22,
                0x33,
                0x44,
            ];
            p.extend_from_slice(payload);
            p
        };
        let mut d = RtpDepacketizer::default();
        // Single NAL unit packet: SPS.
        assert_eq!(vec![0, 0, 0, 1, 0x67, 1, 2], d.push(&rtp(&[0x67, 1, 2])));
        // FU-A: an IDR slice header split over three packets.
        assert_eq!(0, d.push(&rtp(&[0x7C, 0x85, 0xAA])).len());
        assert_eq!(0, d.push(&rtp(&[0x7C, 0x05, 0xBB])).len());
        assert_eq!(
            vec![0, 0, 0, 1, 0x65, 0xAA, 0xBB, 0xCC],
            d.push(&rtp(&[0x7C, 0x45, 0xCC]))
        );
    }

    #[test]
    fn depacketizer_discards_fragmented_nal_after_packet_loss() {
        let packet = |seq: u16, payload: &[u8]| {
            let mut data = vec![
                0x80,
                96,
                (seq >> 8) as u8,
                seq as u8,
                0,
                0,
                0,
                1,
                1,
                2,
                3,
                4,
            ];
            data.extend_from_slice(payload);
            data
        };
        let mut depacketizer = RtpDepacketizer::default();
        assert_eq!(0, depacketizer.push(&packet(10, &[0x7c, 0x85, 0xaa])).len());
        assert!(
            depacketizer
                .push(&packet(12, &[0x7c, 0x45, 0xcc]))
                .is_empty(),
            "a missing RTP fragment must not produce a corrupted NAL"
        );
    }

    #[test]
    fn sdp_parameter_sets_are_decoded_in_order() {
        // SPS 67 42 00 1E and PPS 68 CE 3C 80 as base64.
        let sdp = "m=video 5004 RTP/AVP 96\na=fmtp:96 packetization-mode=1; sprop-parameter-sets=Z0IAHg==,aM48gA==\r\n";
        assert_eq!(
            vec![
                0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, 0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80
            ],
            sdp_parameter_sets(sdp)
        );
        assert_eq!(0, sdp_parameter_sets("m=video 5004 RTP/AVP 96").len());
    }

    #[test]
    fn missing_ffmpeg_is_reported_by_name() {
        let mut c = cfg(Edge::Srt, Direction::Ingest);
        c.ffmpeg = "/nonexistent/ffmpeg-for-prism-test".to_owned();
        let err = FfmpegChild::spawn(&mut ffmpeg_command(&c))
            .err()
            .unwrap_or_default();
        assert!(
            err.contains("ffmpeg-for-prism-test"),
            "unexpected error: {err}"
        );
        assert!(err.contains("failed to start"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn ffmpeg_shutdown_times_out_and_reaps_an_unresponsive_child() {
        let mut ffmpeg = FfmpegChild::spawn(Command::new("/bin/sleep").arg("10")).unwrap();
        let start = Instant::now();
        let err = ffmpeg
            .finish(|| false, Duration::from_millis(100))
            .unwrap_err();
        assert!(err.contains("ffmpeg did not exit"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn srt_url_keeps_a_non_srt_input_untouched() {
        assert_eq!(
            "http://127.0.0.1:8080/a.ts",
            srt_url("http://127.0.0.1:8080/a.ts", 120, false)
        );
    }

    #[test]
    fn annexb_splitter_keeps_every_nal() {
        let data = [0u8, 0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 8];
        let nals = annexb_nals(&data);
        assert_eq!(2, nals.len());
        assert_eq!(Some(7), nal_type(nals[0]));
        assert_eq!(Some(8), nal_type(nals[1]));
    }
}
