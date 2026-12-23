//! High-level Prism media sender with P3 handshake, pacing, FEC, and feedback handling.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use prism::codec::{geometry, lossless};
use prism::media::sender::{self as media_tx, FecMode};
use prism::media::wire as media_wire;
use prism::pacing::pacer::{PaceClock, Pacer};
use prism::protocol::{self, GeometryId, HsType, MsgType, PixelFormat};
use prism::types::{Status, frame_diff};
use prism::{control, session};
use prism_platform::clock;
use prism_platform::random::OsRandom;
use prism_platform::udp;

use crate::FrameBuffer;
use crate::codec::{VideoCodec, build_codec_for_format, validate_frame};
use crate::config::{SenderStats, StreamConfig, effective_fec};
use crate::error::{Result, SdkError};
use crate::frame::{VideoFrame, nv12_strip_ranges};
use crate::rate::{NetworkStats, RateControl, RateControlConfig, RateRecommendation};

const STRIPS: u8 = geometry::STRIPS_1080P;

#[derive(Clone, Copy)]
enum Picture<'a> {
    Planar(&'a VideoFrame),
    Packed(&'a FrameBuffer),
}

impl<'a> Picture<'a> {
    fn planar_strip(self, geom: GeometryId, id: u8) -> Result<lossless::Strip<'a>> {
        match self {
            Self::Planar(frame) => frame.strip_view(geom, id).map(|(_, view)| view),
            Self::Packed(frame) => {
                let (y, chroma) = frame.planes();
                let (u, v) = chroma.split_at(chroma.len() / 2);
                let g = geometry::strip_geom(geom, id)?;
                let width = frame.format().width;
                let w = usize::from(width);
                let cw = w / 2;
                let rows = usize::from(g.row_start)..usize::from(g.row_end);
                Ok(lossless::Strip {
                    width,
                    height: g.height,
                    y: &y[rows.start * w..rows.end * w],
                    u: &u[rows.start * cw..rows.end * cw],
                    v: &v[rows.start * cw..rows.end * cw],
                    y_stride: w,
                    u_stride: cw,
                    v_stride: cw,
                })
            }
        }
    }
}

struct StdPaceClock {
    origin: Instant,
}

impl PaceClock for StdPaceClock {
    fn now_ns(&mut self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn sleep_ns(&mut self, ns: u64) {
        let target = self.now_ns().saturating_add(ns);
        if ns > 200_000 {
            thread::sleep(Duration::from_nanos(ns - 150_000));
        }
        while self.now_ns() < target {
            std::hint::spin_loop();
        }
    }
}

/// The configured rate caps the rate negotiated with the peer (9.3). With
/// no local limit the negotiated steady rate applies as the default cap, so
/// a sender never emits faster than the peer agreed to receive merely
/// because the caller did not configure pacing. A zero agreed rate is
/// treated as "no negotiated limit" rather than a zero-rate pacer.
fn negotiated_rate_mbps(local: Option<u32>, agreed: Option<u16>) -> Option<u32> {
    let agreed = agreed.filter(|a| *a > 0).map(u32::from);
    match (local, agreed) {
        (Some(local), Some(agreed)) => Some(local.min(agreed)),
        (Some(local), None) => Some(local),
        (None, agreed) => agreed,
    }
}

fn access_unit_fec(bytes: usize, mtu: u16, preferred: FecMode, fallback: FecMode) -> FecMode {
    if bytes > media_tx::max_strip_bytes(mtu, preferred) {
        fallback
    } else {
        preferred
    }
}

fn send_ready_strips(
    count: u8,
    top: &[u8],
    encode: impl Fn(u8) -> Result<Vec<u8>> + Sync,
    mut emit: impl FnMut(u8, &[u8], bool) -> Result<()>,
) -> Result<u64> {
    let started = Instant::now();
    thread::scope(|scope| {
        let (ready, completed) = std::sync::mpsc::sync_channel(usize::from(count - 1));
        for id in 1..count {
            let ready = ready.clone();
            let encode = &encode;
            scope.spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| encode(id)))
                    .unwrap_or_else(|_| Err(SdkError::Codec("encoder thread panicked".to_owned())));
                let _ = ready.send((id, outcome, Instant::now()));
            });
        }
        drop(ready);
        emit(0, top, false)?;
        let mut last_ready = started;
        for position in 1..count {
            let (id, data, encoded_at) = completed.recv().map_err(|_| {
                SdkError::Codec("encoder workers stopped before finishing the picture".to_owned())
            })?;
            last_ready = last_ready.max(encoded_at);
            emit(id, &data?, position + 1 == count)?;
        }
        Ok(u64::try_from(last_ready.duration_since(started).as_nanos()).unwrap_or(u64::MAX))
    })
}

/// Per-frame transmission summary returned by [`Sender::send_frame`] or
/// [`Sender::send_access_unit`].
///
/// For pre-encoded external units, `encode_ns` is `0` because encoding ran
/// outside the SDK before `send_access_unit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendFrameReport {
    pub frame_id: u32,
    pub encode_ns: u64,
    pub coded_bytes: usize,
    pub packets_sent: u64,
    pub packets_dropped: u64,
}

/// Single-thread owned Prism video sender over UDP.
pub struct Sender {
    sock: udp::Socket,
    peer_addr: udp::Address,
    ip_udp_overhead: usize,
    session: session::Session,
    codec: Arc<dyn VideoCodec>,
    width: u16,
    height: u16,
    parallel_strips: bool,
    fec: FecMode,
    base_fec: FecMode,
    /// Whether the negotiated capabilities include `BURST_FEC`; gates
    /// feedback-driven upgrades to burst parity in `poll_feedback`.
    burst_fec_negotiated: bool,
    refresh_k: u8,
    tx_cfg: media_tx::Config,
    pacer: Option<Pacer>,
    pacing_cap: Option<u32>,
    pacing_mbps: Option<u32>,
    last_access_unit_pacing: Option<u32>,
    rate_control: Option<RateControl>,
    feedback_seq: Option<u32>,
    feedback_frame: Option<u32>,
    feedback_at: Option<Instant>,
    repaired_strips: u32,
    last_idr: [Option<u32>; protocol::P2_MAX_STRIPS as usize],
    last_idr_request: [Option<u32>; protocol::P2_MAX_STRIPS as usize],
    pace_clock: StdPaceClock,
    drop_rate: f64,
    drop_rng: u32,
    frame_id: u32,
    stale_idr_mask: u64,
    strip_buf: Vec<u8>,
    native_lossless: Option<geometry::LosslessCodec>,
    codec_scratch: lossless::Scratch,
    nv12_scratch: lossless::Nv12Scratch,
    parity_scratch: Vec<u8>,
    rx_buf: Vec<u8>,
    reply_buf: Vec<u8>,
    stats: SenderStats,
    closed: bool,
}

impl Sender {
    /// Connects to the receiver, completes the P3 Noise handshake (including
    /// cookie retry when required), and returns a ready sender.
    ///
    /// # Errors
    /// Returns [`SdkError`] on invalid configuration, socket errors, or handshake failure.
    pub fn connect(cfg: StreamConfig) -> Result<Self> {
        Self::connect_inner(cfg, None, None)
    }

    /// Connects with an explicit pixel format. The native lossless profile supports `Nv12` on both peers
    /// via the nine-strip even-row geometry and [`Self::send_frame_buffer`].
    ///
    /// # Errors
    /// Returns [`SdkError`] on an unsupported format, socket error, or handshake failure.
    pub fn connect_with_pixel_format(cfg: StreamConfig, pixel_format: PixelFormat) -> Result<Self> {
        Self::connect_inner(cfg, Some(pixel_format), None)
    }

    /// Connects like [`Self::connect`], checking a caller-owned flag between I/O polls.
    /// Another thread may set the flag to interrupt the handshake.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::connect`] or a handshake error on cancellation.
    pub fn connect_interruptible(
        cfg: StreamConfig,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Self> {
        Self::connect_inner(cfg, None, Some(cancelled))
    }

    fn connect_inner(
        cfg: StreamConfig,
        pixel_format: Option<PixelFormat>,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<Self> {
        crate::error::check_handshake_cancelled(cancelled)?;
        cfg.validate()?;
        let peer_sockaddr = cfg
            .peer_addr
            .ok_or(SdkError::InvalidConfig("sender requires peer_addr"))?;
        let codec: Arc<dyn VideoCodec> =
            Arc::from(build_codec_for_format(cfg.codec, pixel_format)?);
        let is_ipv6 = cfg.bind_addr.is_ipv6();
        let bind_ip = cfg.bind_addr.ip().to_string();
        let sock = udp::Socket::open(
            Some(&bind_ip),
            cfg.bind_addr.port(),
            is_ipv6,
            cfg.rcvbuf_bytes,
        )?;
        let peer_addr = udp::Address::from(peer_sockaddr);

        let local_params = cfg.negotiation_params(codec.as_ref(), protocol::Role::Source);
        let psk = cfg.psk.as_deref().copied();

        let mut rng = OsRandom;
        let mut init_s = session::Session::new(&session::Config {
            is_initiator: true,
            suite: cfg.suite,
            local_static: cfg.local_identity.into_keypair(),
            peer_static: cfg.peer_public_key,
            psk,
            local_params,
            ..Default::default()
        })?;

        let hs_t0 = Instant::now();
        let mut buf = vec![0u8; protocol::P2_MAX_PACKET];
        let mut reply = vec![0u8; protocol::P2_MAX_PACKET];
        let now = clock::monotonic_ns();
        let start_len = init_s.start(&mut rng, now, &mut buf)?;
        sock.send(peer_addr, &buf[..start_len])?;

        let deadline = hs_t0 + Duration::from_millis(u64::from(cfg.handshake_timeout_ms));
        let mut retried = false;
        loop {
            crate::error::check_handshake_cancelled(cancelled)?;
            let rem = deadline
                .checked_duration_since(Instant::now())
                .ok_or(SdkError::Handshake("handshake timed out"))?;
            let wait_ms = u32::try_from(rem.as_millis().clamp(1, 100)).unwrap_or(100);
            let received = sock.receive_timeout(&mut buf, Some(wait_ms))?;
            crate::error::check_handshake_cancelled(cancelled)?;
            let msg_len = match received {
                udp::RecvOutcome::Datagram { len, .. } => len,
                udp::RecvOutcome::Timeout | udp::RecvOutcome::Empty { .. } => {
                    let tick_now = clock::monotonic_ns();
                    match init_s.tick(&mut rng, tick_now, &mut reply) {
                        Ok(n) if n > 0 => sock.send(peer_addr, &reply[..n])?,
                        Ok(_) => {}
                        Err(prism::types::Error::Status(Status::P3Timeout)) => {
                            return Err(SdkError::Handshake("handshake timed out"));
                        }
                        Err(e) => return Err(e.into()),
                    }
                    continue;
                }
                udp::RecvOutcome::Truncated { full_len, .. } => {
                    return Err(SdkError::TruncatedDatagram { full_len });
                }
            };
            let now_ns = clock::monotonic_ns();
            if msg_len >= 5 && &buf[..2] == b"P2" && buf[4] == HsType::HelloRetry as u8 {
                if retried {
                    return Err(SdkError::Handshake("duplicate HELLO_RETRY"));
                }
                retried = true;
                let n = init_s.on_hello_retry(&buf[..msg_len], now_ns, &mut reply)?;
                sock.send(peer_addr, &reply[..n])?;
                continue;
            }
            let confirm_len = init_s.on_hello_resp(&buf[..msg_len], now_ns, &mut reply)?;
            sock.send(peer_addr, &reply[..confirm_len])?;
            break;
        }
        let handshake_duration = hs_t0.elapsed();

        let sid = init_s.media()?.session_id();
        let agreed_mtu = init_s.agreed().map_or(cfg.mtu_width, |p| p.mtu_width);
        let agreed_caps = init_s.agreed().map_or(0, |p| p.capabilities);
        let rate_mbps = negotiated_rate_mbps(
            cfg.pacing_mbps,
            init_s.agreed().ok().map(|p| p.pacing_steady_mbps),
        );
        let pacer = match rate_mbps {
            Some(mbps) => Some(
                Pacer::new(mbps, 64 * 1024)
                    .map_err(|_| SdkError::InvalidConfig("invalid pacing configuration"))?,
            ),
            None => None,
        };
        let strip_count = codec.strip_count();
        let native_lossless = cfg.codec.lossless_codec();
        let max_strip = if strip_count == 1 {
            0
        } else {
            codec.max_strip_size() as usize
        };
        let mut strip_buf = Vec::new();
        strip_buf
            .try_reserve_exact(max_strip)
            .map_err(|_| Status::OutOfMemory)?;
        if native_lossless.is_some() {
            strip_buf.resize(max_strip, 0);
        }
        Ok(Self {
            sock,
            peer_addr,
            ip_udp_overhead: if peer_sockaddr.is_ipv6() { 48 } else { 28 },
            session: init_s,
            codec,
            width: cfg.width,
            height: cfg.height,
            parallel_strips: cfg.codec.parallel_strips(),
            fec: effective_fec(cfg.fec, agreed_caps),
            base_fec: effective_fec(cfg.fec, agreed_caps),
            burst_fec_negotiated: agreed_caps & protocol::capability::BURST_FEC != 0,
            refresh_k: cfg.refresh_k,
            tx_cfg: media_tx::Config {
                session_id: sid,
                profile: cfg.codec.profile() as u8,
                strip_count,
                mtu_width: agreed_mtu,
                flags: protocol::flags::AUTH | protocol::flags::ENCRYPTED,
                use_lpt: cfg.use_lpt,
            },
            pacer,
            pacing_cap: rate_mbps,
            pacing_mbps: rate_mbps,
            last_access_unit_pacing: None,
            rate_control: None,
            feedback_seq: None,
            feedback_frame: None,
            feedback_at: None,
            repaired_strips: 0,
            last_idr: [None; protocol::P2_MAX_STRIPS as usize],
            last_idr_request: [None; protocol::P2_MAX_STRIPS as usize],
            pace_clock: StdPaceClock {
                origin: Instant::now(),
            },
            drop_rate: cfg.drop_rate,
            drop_rng: 0x1234_5678,
            frame_id: 0,
            stale_idr_mask: 0,
            strip_buf,
            native_lossless,
            codec_scratch: lossless::Scratch::default(),
            nv12_scratch: lossless::Nv12Scratch::default(),
            parity_scratch: Vec::with_capacity(
                if agreed_caps & protocol::capability::BURST_FEC != 0 {
                    protocol::P2_MAX_BURST_GROUPS * usize::from(agreed_mtu)
                } else {
                    0
                },
            ),
            rx_buf: buf,
            reply_buf: reply,
            stats: SenderStats {
                handshake_duration,
                ..SenderStats::default()
            },
            closed: false,
        })
    }

    /// Local UDP port bound by this sender.
    ///
    /// # Errors
    /// [`SdkError::Protocol`] if the OS address query fails.
    pub fn local_port(&self) -> Result<u16> {
        Ok(self.sock.local_port()?)
    }

    /// Negotiated P2.1 session ID.
    ///
    /// # Errors
    /// [`SdkError::Closed`] or [`SdkError::Protocol`] if the session is closed.
    pub fn session_id(&mut self) -> Result<u32> {
        if self.closed {
            return Err(SdkError::Closed);
        }
        Ok(self.session.media()?.session_id())
    }

    /// Snapshot of cumulative sender statistics.
    #[must_use]
    pub const fn stats(&self) -> SenderStats {
        self.stats
    }

    /// Updates the simulated per-datagram drop rate (`0.0..=1.0`) at runtime.
    ///
    /// # Errors
    /// [`SdkError::InvalidConfig`] when `drop_rate` is non-finite or outside `0.0..=1.0`.
    pub fn set_drop_rate(&mut self, drop_rate: f64) -> Result<()> {
        if !drop_rate.is_finite() || !(0.0..=1.0).contains(&drop_rate) {
            return Err(SdkError::InvalidConfig(
                "drop_rate must be finite in 0.0..=1.0",
            ));
        }
        self.drop_rate = drop_rate;
        Ok(())
    }

    /// Current packet pacing rate in Mbps, if the session uses a pacer.
    #[must_use]
    pub const fn active_pacing_mbps(&self) -> Option<u32> {
        self.pacing_mbps
    }

    /// Repair mode used to packetize the next strip.
    #[must_use]
    pub const fn fec_mode(&self) -> FecMode {
        self.fec
    }

    /// Sets the current pacing rate within the session's negotiated ceiling.
    /// Call after each recommendation if the application owns pacing policy.
    ///
    /// # Errors
    /// Returns an error for a zero rate, a rate above the ceiling, or a closed session.
    pub fn set_pacing_mbps(&mut self, mbps: u32) -> Result<()> {
        if self.closed {
            return Err(SdkError::Closed);
        }
        if mbps == 0 || self.pacing_cap.is_some_and(|cap| mbps > cap) {
            return Err(SdkError::InvalidConfig(
                "pacing rate outside session bounds",
            ));
        }
        if self.pacing_mbps != Some(mbps) {
            if let Some(pacer) = &mut self.pacer {
                pacer
                    .set_rate_mbps(mbps, &mut self.pace_clock)
                    .map_err(|_| SdkError::InvalidConfig("invalid pacing rate"))?;
            } else {
                self.pacer = Some(
                    Pacer::new(mbps, 64 * 1024)
                        .map_err(|_| SdkError::InvalidConfig("invalid pacing rate"))?,
                );
            }
            self.pacing_mbps = Some(mbps);
        }
        Ok(())
    }

    /// Enables per-session bitrate recommendations and automatic pacing for an
    /// external encoder. The caller applies the returned bitrate before encoding.
    ///
    /// # Errors
    /// Rejects unsupported codecs, invalid bounds, and a minimum that does not
    /// fit the session pacing ceiling.
    pub fn enable_rate_control(&mut self, config: RateControlConfig) -> Result<()> {
        if !self.codec.is_inter_coded()
            || self.tx_cfg.strip_count != 1
            || config.min_mbps == 0
            || config.min_mbps > config.target_mbps
            || config.target_mbps > config.max_mbps
            || config.latency_budget.is_zero()
        {
            return Err(SdkError::InvalidConfig(
                "invalid external encoder rate control",
            ));
        }
        let mut controller = RateControl::new(config, Instant::now());
        let cap = self.pacing_cap.unwrap_or(u32::MAX);
        if controller.pacing_for(config.min_mbps, self.fec) > cap {
            return Err(SdkError::InvalidConfig(
                "minimum bitrate exceeds session pacing bounds",
            ));
        }
        controller.fit_pacing(cap, self.fec);
        self.set_pacing_mbps(controller.pacing_for(controller.bitrate, self.fec))?;
        self.rate_control = Some(controller);
        Ok(())
    }

    /// Current recommendation for the external encoder, when rate control is enabled.
    #[must_use]
    pub fn rate_recommendation(&self) -> Option<RateRecommendation> {
        self.rate_control.as_ref().map(|rate| RateRecommendation {
            bitrate_mbps: rate.bitrate,
            pacing_mbps: rate
                .pacing_for(rate.bitrate, self.fec)
                .min(self.pacing_cap.unwrap_or(u32::MAX)),
            fec: self.fec,
            reduce_resolution: rate.reduce_resolution,
        })
    }

    /// Latest authenticated feedback and local send deadline measurements.
    #[must_use]
    pub fn network_stats(&self) -> NetworkStats {
        NetworkStats {
            loss_permille: self.stats.last_loss_permille,
            jitter_us: self.stats.last_jitter_us,
            repaired_strips: self.repaired_strips,
            deadline_misses: self
                .rate_control
                .as_ref()
                .map_or(0, |rate| rate.deadline_misses),
            feedback_age: self.feedback_at.map(|now| now.elapsed()),
        }
    }

    /// Polls feedback before the caller encodes an external access unit and
    /// consumes any pending IDR request.
    ///
    /// # Errors
    /// Returns socket or session errors, including a closed session.
    pub fn prepare_access_unit(&mut self) -> Result<bool> {
        self.poll_feedback()?;
        if self.closed {
            return Err(SdkError::Closed);
        }
        Ok(self.take_idr_requested())
    }

    /// Returns `true` and clears pending feedback requests when the receiver
    /// reported stale pixels requiring an IDR keyframe from an external encoder.
    pub fn take_idr_requested(&mut self) -> bool {
        let needed = self.stale_idr_mask != 0;
        if needed {
            self.stale_idr_mask = 0;
        }
        needed
    }

    /// Maximum access unit size in bytes at the negotiated MTU. Adaptive
    /// sessions fall back to their base repair mode for pictures that cannot
    /// fit their current stronger repair mode.
    #[must_use]
    pub fn max_access_unit_bytes(&self) -> usize {
        let fec = if self.rate_control.is_some() {
            self.base_fec
        } else {
            self.fec
        };
        (self.codec.max_strip_size() as usize)
            .min(media_tx::max_strip_bytes(self.tx_cfg.mtu_width, fec))
    }

    /// Pacing rate in Mbps used by the most recently sent external access unit.
    /// An adaptive recovery picture may use more than the steady pacing rate.
    #[must_use]
    pub const fn last_access_unit_pacing_mbps(&self) -> Option<u32> {
        self.last_access_unit_pacing
    }

    /// Transmits one pre-encoded whole-frame access unit (`strip_id = 0`,
    /// `LAST_STRIP` set) from an external codec over this session's P2.1/P3
    /// transport and polls receiver feedback.
    ///
    /// # Errors
    /// Returns [`SdkError`] on closed session, oversized/empty unit, or socket error.
    pub fn send_access_unit(
        &mut self,
        data: &[u8],
        pts_90khz: u32,
        is_idr: bool,
    ) -> Result<SendFrameReport> {
        if self.closed {
            return Err(SdkError::Closed);
        }
        if self.tx_cfg.strip_count != 1 {
            return Err(SdkError::InvalidConfig(
                "send_access_unit requires CodecKind::External (strip_count = 1)",
            ));
        }
        let max_len = self.max_access_unit_bytes();
        if data.is_empty() || data.len() > max_len {
            return Err(SdkError::InvalidConfig(
                "access unit length out of configured bounds",
            ));
        }
        let fec = if self.rate_control.is_some() {
            access_unit_fec(data.len(), self.tx_cfg.mtu_width, self.fec, self.base_fec)
        } else {
            self.fec
        };
        let steady = self.pacing_mbps;
        let mut picture_rate = steady;
        if is_idr
            && let (Some(controller), Some(steady), Some(ceiling)) =
                (self.rate_control.as_ref(), steady, self.pacing_cap)
        {
            let bytes =
                media_tx::strip_wire_bytes(&self.tx_cfg, data.len(), fec, self.ip_udp_overhead)?;
            let required = controller.recovery_pacing(bytes, steady, ceiling);
            self.set_pacing_mbps(required)?;
            picture_rate = Some(required);
        }
        let fid = self.frame_id;
        let pkts_before = self.stats.packets_sent;
        let drops_before = self.stats.packets_dropped;
        let started = Instant::now();
        let wire_before = self.stats.wire_payload_bytes;
        let preferred = std::mem::replace(&mut self.fec, fec);
        let result = self.emit_strip(fid, pts_90khz, 0, data, is_idr, true);
        let elapsed = started.elapsed();
        self.fec = preferred;
        let restored = steady.map_or(Ok(()), |mbps| self.set_pacing_mbps(mbps));
        result?;
        self.last_access_unit_pacing = picture_rate;
        if let Some(rate) = &mut self.rate_control {
            let wire = self.stats.wire_payload_bytes - wire_before
                + (self.stats.packets_sent - pkts_before) * self.ip_udp_overhead as u64;
            rate.record_send(Instant::now(), elapsed, data.len(), wire);
        }
        self.frame_id = self.frame_id.wrapping_add(1);
        self.stats.frames_sent += 1;
        self.stats.strips_sent += 1;
        self.stats.coded_bytes += data.len() as u64;
        restored?;
        self.poll_feedback()?;
        Ok(SendFrameReport {
            frame_id: fid,
            encode_ns: 0,
            coded_bytes: data.len(),
            packets_sent: self.stats.packets_sent - pkts_before,
            packets_dropped: self.stats.packets_dropped - drops_before,
        })
    }

    /// Encodes and transmits one video frame strip-by-strip (strip 0 first for
    /// minimal first-strip latency) and polls any pending receiver feedback.
    ///
    /// # Errors
    /// Returns [`SdkError`] on closed session, frame mismatch, codec failure, or socket error.
    pub fn send_frame(&mut self, frame: &VideoFrame) -> Result<SendFrameReport> {
        self.validate_picture_input()?;
        if self.codec.pixel_format() != PixelFormat::I422 {
            return Err(SdkError::InvalidConfig(
                "use Sender::send_frame_buffer for NV12",
            ));
        }
        validate_frame(frame, self.width, self.height)?;
        self.send_picture(Picture::Planar(frame), frame.pts_90khz)
    }

    /// Borrows and transmits one tightly packed native-codec picture using
    /// the buffer's PTS. The buffer stays owned by the caller.
    ///
    /// # Errors
    /// Returns [`SdkError`] on a closed session, unsupported layout, frame
    /// geometry or format mismatch, codec failure, or socket error.
    pub fn send_frame_buffer(&mut self, frame: &FrameBuffer) -> Result<SendFrameReport> {
        self.validate_picture_input()?;
        let format = frame.format();
        if format.width != self.width
            || format.height != self.height
            || format.pixel_format != self.codec.pixel_format()
        {
            return Err(SdkError::InvalidConfig(
                "frame buffer does not match the stream geometry or pixel format",
            ));
        }
        self.send_picture(Picture::Packed(frame), frame.pts_90khz())
    }

    fn validate_picture_input(&self) -> Result<()> {
        if self.closed {
            return Err(SdkError::Closed);
        }
        if self.tx_cfg.strip_count == 1 {
            return Err(SdkError::InvalidConfig(
                "use Sender::send_access_unit for CodecKind::External (strip_count = 1)",
            ));
        }
        Ok(())
    }

    fn send_picture(&mut self, frame: Picture<'_>, pts: u32) -> Result<SendFrameReport> {
        let strip_count = self.tx_cfg.strip_count;
        self.poll_feedback()?;
        if self.closed {
            return Err(SdkError::Closed);
        }
        let fid = self.frame_id;
        let geom_id = self.codec.geometry_id();
        let mut coded_bytes = 0usize;
        let mut pkts_before = self.stats.packets_sent;
        let mut drops_before = self.stats.packets_dropped;
        let enc_t0 = Instant::now();
        let mut encode_ns = 0u64;

        let mut is_idr_flags = [false; STRIPS as usize];
        for (b, slot) in is_idr_flags
            .iter_mut()
            .take(usize::from(strip_count))
            .enumerate()
        {
            let sid = b as u8;
            let idr = geometry::should_code_idr(fid, sid, self.refresh_k, self.stale_idr_mask);
            *slot = idr;
        }

        if self.parallel_strips && strip_count > 1 {
            // Overlap strip 0 encode+send with parallel worker encoding of strips 1..strip_count.
            let codec_arc = Arc::clone(&self.codec);
            let codec_ref = codec_arc.as_ref();
            let s0_view = frame.planar_strip(geom_id, 0)?;
            let s0_len = codec_ref.encode_strip(0, s0_view, &mut self.strip_buf)?;
            let mut s0_buf = std::mem::take(&mut self.strip_buf);
            s0_buf.truncate(s0_len);
            let top_encode_ns = u64::try_from(enc_t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let result = send_ready_strips(
                strip_count,
                &s0_buf,
                |id| {
                    let view = frame.planar_strip(geom_id, id)?;
                    let mut output = Vec::new();
                    let len = codec_ref.encode_strip(id, view, &mut output)?;
                    output.truncate(len);
                    Ok(output)
                },
                |id, data, last| {
                    coded_bytes += data.len();
                    self.emit_strip(fid, pts, id, data, is_idr_flags[usize::from(id)], last)
                },
            );
            self.strip_buf = s0_buf;
            encode_ns = top_encode_ns.saturating_add(result?);
        } else {
            for b in 0..strip_count {
                let t0 = Instant::now();
                let mut buf = std::mem::take(&mut self.strip_buf);
                let enc_res = match frame {
                    Picture::Packed(nv12) if self.codec.pixel_format() == PixelFormat::Nv12 => {
                        nv12_strip_ranges(b).and_then(|(y_rows, uv_rows)| {
                            let (y, uv) = nv12.planes();
                            lossless::encode_lossless_nv12(
                                b,
                                &y[y_rows],
                                &uv[uv_rows],
                                &mut buf,
                                &mut self.nv12_scratch,
                            )
                            .map_err(SdkError::from)
                        })
                    }
                    _ => frame.planar_strip(geom_id, b).and_then(|view| {
                        if let Some(codec) = self.native_lossless {
                            lossless::encode_with_scratch(
                                codec,
                                b,
                                view,
                                &mut buf,
                                &mut self.codec_scratch,
                            )
                            .map_err(SdkError::from)
                        } else {
                            self.codec.encode_strip(b, view, &mut buf)
                        }
                    }),
                };
                encode_ns += u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
                let len = match enc_res {
                    Ok(n) => n,
                    Err(e) => {
                        self.strip_buf = buf;
                        return Err(e);
                    }
                };
                coded_bytes += len;
                let send_res = self.emit_strip(
                    fid,
                    pts,
                    b,
                    &buf[..len],
                    is_idr_flags[usize::from(b)],
                    b + 1 == strip_count,
                );
                self.strip_buf = buf;
                send_res?;
            }
        }

        self.frame_id = self.frame_id.wrapping_add(1);
        self.stats.frames_sent += 1;
        self.stats.strips_sent += u64::from(strip_count);
        self.stats.coded_bytes += coded_bytes as u64;
        self.poll_feedback()?;

        pkts_before = self.stats.packets_sent - pkts_before;
        drops_before = self.stats.packets_dropped - drops_before;
        Ok(SendFrameReport {
            frame_id: fid,
            encode_ns,
            coded_bytes,
            packets_sent: pkts_before,
            packets_dropped: drops_before,
        })
    }

    fn emit_strip(
        &mut self,
        frame_id: u32,
        pts_90khz: u32,
        strip_id: u8,
        data: &[u8],
        is_idr: bool,
        is_last: bool,
    ) -> Result<()> {
        let strip = media_tx::Strip {
            strip_id,
            data,
            is_idr,
            est_decode_us: 100,
        };
        let mut pkt_sent = self.stats.packets_sent;
        let mut pkt_drop = self.stats.packets_dropped;
        let mut wire_bytes = self.stats.wire_payload_bytes;
        let mut rng_state = self.drop_rng;
        let drop_rate = self.drop_rate;
        let sock = &self.sock;
        let dst = self.peer_addr;
        let ip_udp_overhead = self.ip_udp_overhead;
        let pacer = &mut self.pacer;
        let pace_clock = &mut self.pace_clock;

        let res = media_tx::send_strip_with_scratch(
            &self.tx_cfg,
            Some(self.session.media()?),
            frame_id,
            pts_90khz,
            &strip,
            is_last,
            self.fec,
            &mut self.parity_scratch,
            &mut |pkt| {
                if let Some(p) = pacer.as_mut() {
                    p.pace(pkt.len() + ip_udp_overhead, pace_clock)
                        .map_err(|_| prism::types::Error::Status(Status::Invalid))?;
                }
                pkt_sent += 1;
                wire_bytes += pkt.len() as u64;
                if drop_rate > 0.0 {
                    rng_state ^= rng_state << 13;
                    rng_state ^= rng_state >> 17;
                    rng_state ^= rng_state << 5;
                    let r = f64::from(rng_state & 0xFF_FFFF) / f64::from(0x100_0000u32);
                    if r < drop_rate {
                        pkt_drop += 1;
                        return Ok(());
                    }
                }
                sock.send(dst, pkt).map_err(Into::into)
            },
        );
        self.stats.packets_sent = pkt_sent;
        self.stats.packets_dropped = pkt_drop;
        self.stats.wire_payload_bytes = wire_bytes;
        self.drop_rng = rng_state;
        res?;
        if is_idr {
            self.last_idr[usize::from(strip_id)] = Some(frame_id);
            self.stale_idr_mask &= !(1u64 << strip_id);
        }
        let now_ns = clock::monotonic_ns();
        let _ = self.session.note_activity(now_ns, false);
        Ok(())
    }

    /// Charges `bytes` (plus IP/UDP overhead, matching the media path)
    /// against the pacer. Control traffic counts toward the negotiated
    /// budget so keepalives and replies cannot bypass it.
    fn apply_pacing(&mut self, bytes: usize) -> Result<()> {
        if let Some(p) = self.pacer.as_mut() {
            p.pace(bytes + self.ip_udp_overhead, &mut self.pace_clock)
                .map_err(|_| SdkError::InvalidConfig("invalid pacing configuration"))?;
        }
        Ok(())
    }

    fn drive_tick(&mut self, now_ns: u64) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        let mut rng = OsRandom;
        match self.session.tick(&mut rng, now_ns, &mut self.reply_buf) {
            Ok(n) if n > 0 => {
                self.apply_pacing(n)?;
                self.sock.send(self.peer_addr, &self.reply_buf[..n])?;
            }
            Ok(_) => {}
            Err(prism::types::Error::Status(Status::P3Timeout)) => {
                self.closed = true;
                return Err(SdkError::Protocol(Status::P3Timeout));
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    /// Drains any pending `FEEDBACK`, `FEEDBACK_EXT`, or `CONTROL` datagrams
    /// without blocking, updates targeted IDR refresh state, and drives the
    /// session lifecycle timers (`keepalive`, epoch rotation, rekey, silence timeout).
    ///
    /// # Errors
    /// Propagates socket errors other than timeout/would-block, or `P3Timeout`.
    pub fn poll_feedback(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        let mut last_now = clock::monotonic_ns();
        loop {
            let len = match self.sock.receive_timeout(&mut self.rx_buf, Some(0))? {
                udp::RecvOutcome::Datagram { len, .. } => len,
                udp::RecvOutcome::Timeout | udp::RecvOutcome::Empty { .. } => break,
                udp::RecvOutcome::Truncated { full_len, .. } => {
                    return Err(SdkError::TruncatedDatagram { full_len });
                }
            };
            if len < media_wire::HEADER_SIZE || &self.rx_buf[..2] != b"P2" {
                continue;
            }
            let msg_type = (self.rx_buf[2] >> 4) & 0x0F;
            let now_ns = clock::monotonic_ns();
            last_now = now_ns;
            if msg_type == MsgType::FEEDBACK.0 || msg_type == MsgType::FEEDBACK_EXT.0 {
                let ks = self.session.media()?;
                match media_wire::decode_feedback(&self.rx_buf[..len], Some(ks), now_ns, true) {
                    Ok((fb, seq)) => {
                        if self.apply_feedback(fb, seq) {
                            let _ = self.session.note_activity(now_ns, true);
                        }
                    }
                    Err(_) => {
                        self.stats.control_rejected += 1;
                    }
                }
            } else if msg_type == MsgType::CONTROL.0 {
                match control::on_control(
                    &mut self.session,
                    &self.rx_buf[..len],
                    now_ns,
                    Some(&mut self.reply_buf),
                ) {
                    Ok(reply_len) => {
                        if reply_len > 0 {
                            let _ = self.apply_pacing(reply_len);
                            let _ = self.sock.send(self.peer_addr, &self.reply_buf[..reply_len]);
                        }
                        if matches!(
                            self.session.state(),
                            session::State::Closing | session::State::Idle
                        ) {
                            self.closed = true;
                            return Ok(());
                        }
                    }
                    Err(_) => {
                        self.stats.control_rejected += 1;
                    }
                }
            }
        }
        if let Some(rate) = &mut self.rate_control {
            let cap = self.pacing_cap.unwrap_or(u32::MAX);
            let stronger = FecMode::BurstXor {
                group_size: protocol::BurstGroupSize::G4,
                interleaved: true,
            };
            self.fec = if self.burst_fec_negotiated
                && rate.stronger_fec
                && rate.pacing_for(rate.config.min_mbps, stronger) <= cap
            {
                stronger
            } else {
                self.base_fec
            };
            rate.fit_pacing(cap, self.fec);
        }
        if let Some(recommendation) = self.rate_recommendation() {
            self.set_pacing_mbps(recommendation.pacing_mbps)?;
        }
        self.drive_tick(last_now)
    }

    fn apply_feedback(&mut self, fb: media_wire::Feedback, seq: u32) -> bool {
        if self
            .feedback_seq
            .is_some_and(|last| frame_diff(seq, last) <= 0)
            || frame_diff(fb.ack_frame, self.frame_id) >= 0
        {
            return false;
        }
        self.feedback_seq = Some(seq);
        self.stats.feedback_received += 1;
        if self
            .feedback_frame
            .is_none_or(|last| frame_diff(fb.ack_frame, last) >= 0)
        {
            let new_frame = self.feedback_frame != Some(fb.ack_frame);
            self.feedback_frame = Some(fb.ack_frame);
            let now = Instant::now();
            self.feedback_at = Some(now);
            self.repaired_strips = fb.repaired_mask.count_ones();
            self.stats.last_loss_permille = fb.loss_permille;
            self.stats.last_jitter_us = fb.rx_jitter_us;
            // An XOR hint never downgrades the configured repair mode.
            if fb.fec_hint == protocol::FecHint::BurstInterleaved as u8
                && self.burst_fec_negotiated
                && matches!(self.base_fec, FecMode::StripXor)
            {
                self.base_fec = FecMode::BurstXor {
                    group_size: protocol::BurstGroupSize::G8,
                    interleaved: true,
                };
                self.fec = self.base_fec;
            }
            if new_frame && let Some(rate) = &mut self.rate_control {
                rate.feedback(
                    now,
                    fb.loss_permille,
                    fb.rx_jitter_us,
                    fb.fec_hint == protocol::FecHint::Backoff as u8,
                );
            }
        }
        if self.codec.is_inter_coded() {
            for strip in 0..usize::from(self.tx_cfg.strip_count) {
                let bit = 1u64 << strip;
                if fb.stale_idr_mask & bit == 0
                    || self.last_idr[strip].is_some_and(|id| frame_diff(fb.ack_frame, id) < 0)
                    || self.last_idr_request[strip]
                        .is_some_and(|id| frame_diff(fb.ack_frame, id) <= 0)
                {
                    continue;
                }
                self.last_idr_request[strip] = Some(fb.ack_frame);
                self.stale_idr_mask |= bit;
                self.stats.stale_idr_requests += 1;
            }
        }
        true
    }

    /// Sends a graceful authenticated `CONTROL Close` and zeroizes session secrets.
    pub fn close(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let now_ns = clock::monotonic_ns();
        if let Ok(clen) = self.session.close(0, now_ns, Some(&mut self.reply_buf)) {
            let _ = self.sock.send(self.peer_addr, &self.reply_buf[..clen]);
        }
        self.session.zeroize();
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Ensures `Status::P2Old` is mapped consistently if callers inspect status directly.
#[allow(dead_code)]
fn _status_anchor(_: Status) {}

#[cfg(test)]
mod tests {
    use super::negotiated_rate_mbps;

    #[test]
    fn ready_strip_is_emitted_before_a_blocked_sibling() {
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;

        let (release, blocked) = mpsc::channel();
        let blocked = Mutex::new(blocked);
        let mut seen = Vec::new();
        super::send_ready_strips(
            3,
            &[0],
            |id| {
                if id == 1 {
                    blocked
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(2))
                        .unwrap();
                }
                Ok(vec![id])
            },
            |id, payload, last| {
                assert_eq!(payload, [id]);
                seen.push((id, last));
                if id == 2 {
                    release.send(()).unwrap();
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(seen, [(0, false), (2, false), (1, true)]);
    }

    #[test]
    fn adaptive_repair_falls_back_only_for_the_large_access_unit() {
        use super::{FecMode, access_unit_fec, protocol::BurstGroupSize};
        let base = FecMode::BurstXor {
            group_size: BurstGroupSize::G8,
            interleaved: true,
        };
        let strong = FecMode::BurstXor {
            group_size: BurstGroupSize::G4,
            interleaved: true,
        };
        assert_eq!(strong, access_unit_fec(1_000_000, 1390, strong, base));
        assert_eq!(base, access_unit_fec(2_000_000, 1390, strong, base));
    }

    #[test]
    fn negotiated_rate_is_capped_by_both_limits() {
        assert_eq!(Some(120), negotiated_rate_mbps(Some(350), Some(120)));
        assert_eq!(Some(350), negotiated_rate_mbps(Some(350), Some(2500)));
        assert_eq!(Some(350), negotiated_rate_mbps(Some(350), None));
        // No local limit: the negotiated steady rate is the default cap.
        assert_eq!(Some(120), negotiated_rate_mbps(None, Some(120)));
        assert_eq!(None, negotiated_rate_mbps(None, Some(0)));
        assert_eq!(None, negotiated_rate_mbps(None, None));
    }
}
