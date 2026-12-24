//! High-level Prism media sender with P3 handshake, pacing, FEC, and feedback handling.

use std::sync::Arc;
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
    rate_mbps: u32,
}

// Coalesce short waits within 8 KiB of the 64 KiB bucket. The pacer charges
// every packet separately and only credits time that has actually elapsed.
fn packet_wait_ns(ns: u64, rate_mbps: u32) -> u64 {
    if ns == 0 || rate_mbps == 0 {
        return ns;
    }
    let quantum = (8 * 1024 * 8 * 1000 / u64::from(rate_mbps)).min(240_000);
    ns.max(quantum)
}

impl PaceClock for StdPaceClock {
    fn now_ns(&mut self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn sleep_ns(&mut self, ns: u64) {
        let wait = if cfg!(unix) {
            packet_wait_ns(ns, self.rate_mbps)
        } else {
            ns
        };
        clock::wait_for_pacing(Duration::from_nanos(wait));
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

#[cfg(any(test, feature = "jpegxs"))]
fn send_ready_strips<F>(
    pool: &crate::workers::Workers,
    remaining: impl ExactSizeIterator<Item = u8>,
    mut prepare: impl FnMut(u8) -> Result<F>,
    mut emit: impl FnMut(u8, Vec<u8>, bool) -> Result<()>,
) -> Result<u64>
where
    F: FnOnce() -> Result<Vec<u8>> + Send + 'static,
{
    let started = Instant::now();
    let count = remaining.len() + 1;
    let (tx, rx) = std::sync::mpsc::sync_channel(count);
    // Queue the short top strip first. Its completion opens the send path.
    let (top_tx, top_rx) = std::sync::mpsc::sync_channel(1);
    let first = prepare(0)?;
    pool.submit(move || {
        let _ = top_tx.send((first(), Instant::now()));
    })?;
    for id in remaining {
        let job = prepare(id)?;
        let tx = tx.clone();
        pool.submit(move || {
            let _ = tx.send((id, job(), Instant::now()));
        })?;
    }
    drop(tx);
    let stopped = |_| SdkError::Codec("encoder worker stopped".into());
    let (top, mut last_ready) = top_rx.recv().map_err(stopped)?;
    emit(0, top?, count == 1)?;
    for position in 1..count {
        let (id, data, ready) = rx.recv().map_err(stopped)?;
        last_ready = last_ready.max(ready);
        emit(id, data?, position + 1 == count)?;
    }
    Ok(u64::try_from(last_ready.duration_since(started).as_nanos()).unwrap_or(u64::MAX))
}

// Keep one repair mode for the entire picture. Every candidate must fit
// the actual per-strip wire cost for this viewer, including authentication.
#[cfg(feature = "jpegxs")]
fn select_studio_fec(
    base: FecMode,
    allow_stronger: bool,
    loss: u16,
    jitter_us: u16,
    feedback_age: Option<Duration>,
    check: impl Fn(FecMode) -> Result<()>,
) -> Result<FecMode> {
    let stronger = FecMode::BurstXor {
        group_size: protocol::BurstGroupSize::G4,
        interleaved: true,
    };
    if allow_stronger
        && loss >= 10
        && jitter_us < 8_333
        && feedback_age.is_some_and(|age| age <= Duration::from_millis(250))
        && check(stronger).is_ok()
    {
        return Ok(stronger);
    }
    check(base)?;
    Ok(base)
}

#[cfg(feature = "jpegxs")]
fn studio_bytes(total: usize, id: u8) -> Result<usize> {
    let g = geometry::strip_geom(GeometryId::EvenRowBoundaries, id)?;
    let height = usize::from(geometry::HEIGHT_1080P);
    Ok(total * usize::from(g.row_end) / height - total * usize::from(g.row_start) / height)
}

// Estimate horizontal detail on sampled rows. Bound the weight of
// isolated edges and reserve a base allocation for every row, including
// flat luma with complex chroma. Round cumulative totals exactly once.
#[cfg(feature = "jpegxs")]
pub(crate) fn studio_allocation(frame: &VideoFrame, size: usize) -> Result<[usize; 9]> {
    let mut weights = [0u64; 9];
    for id in 0..STRIPS {
        let (_, strip) = frame.strip_view(GeometryId::EvenRowBoundaries, id)?;
        let base = u64::from(strip.height) * 1920;
        let mut weight = base;
        for (plane, width) in [(strip.y, 1920), (strip.u, 960), (strip.v, 960)] {
            for row in plane.chunks_exact(width).step_by(8) {
                for samples in row.as_chunks::<4>().0 {
                    let contrast = samples[0]
                        .abs_diff(samples[1])
                        .max(samples[0].abs_diff(samples[3]));
                    weight += u64::from(contrast.saturating_sub(3).min(32)) * 16;
                }
            }
        }
        weights[usize::from(id)] = weight.min(base * 3);
    }
    let total = weights.iter().sum::<u64>();
    let (mut allocated, mut cumulative) = (0, 0);
    Ok(weights.map(|weight| {
        cumulative += weight;
        let next = (cumulative * size as u64 / total) as usize;
        let bytes = next - allocated;
        allocated = next;
        bytes
    }))
}

// A viewer reserves one queue entry for a whole picture. The producer
// publishes each strip once in completion order. No viewer holds a lock
// while waiting for another viewer or writing to its own socket.
#[cfg(feature = "jpegxs")]
type StudioSlot = std::sync::OnceLock<Option<(u8, Vec<u8>)>>;

#[cfg(feature = "jpegxs")]
pub(crate) struct StudioPicture {
    sizes: [usize; 9],
    strips: [StudioSlot; 9],
}

#[cfg(feature = "jpegxs")]
struct StudioWriter {
    picture: Arc<StudioPicture>,
    next: usize,
}

#[cfg(feature = "jpegxs")]
impl StudioWriter {
    fn new(sizes: [usize; 9]) -> Self {
        Self {
            picture: Arc::new(StudioPicture {
                sizes,
                strips: std::array::from_fn(|_| StudioSlot::new()),
            }),
            next: 0,
        }
    }

    fn push(&mut self, id: u8, data: Vec<u8>) -> Result<()> {
        if self.picture.sizes.get(usize::from(id)) != Some(&data.len()) {
            return Err(SdkError::Codec("unexpected Studio strip size".into()));
        }
        self.picture
            .strips
            .get(self.next)
            .ok_or(SdkError::Closed)?
            .set(Some((id, data)))
            .map_err(|_| SdkError::Closed)?;
        self.next += 1;
        Ok(())
    }
}

#[cfg(feature = "jpegxs")]
impl Drop for StudioWriter {
    fn drop(&mut self) {
        // Complete the publication even if a worker or the capture thread
        // unwinds. No viewer can wait forever on a missing strip.
        for slot in &self.picture.strips[self.next..] {
            let _ = slot.set(None);
        }
    }
}

#[cfg(feature = "jpegxs")]
pub(crate) struct EncoderPool {
    workers: crate::workers::Workers,
    codec: crate::JpegXsCodec,
    inputs: [Arc<std::sync::Mutex<Option<oxideav_jpegxs::JpegXsImage>>>; STRIPS as usize],
}

#[cfg(feature = "jpegxs")]
impl EncoderPool {
    fn new(options: crate::JpegXsConfig) -> Result<Self> {
        Ok(Self {
            codec: crate::JpegXsCodec::new(options)?,
            workers: crate::workers::Workers::new()?,
            inputs: Default::default(),
        })
    }

    // Each slot has fixed dimensions for the life of a rendition. Take
    // exclusive ownership before copying or filtering, and return the
    // allocation before waking the writer. Never borrow the camera buffer
    // or hold a slot lock while a worker is encoding.
    fn prepare(
        &self,
        id: u8,
        strip: lossless::Strip<'_>,
        target: Option<(usize, crate::StudioProfile)>,
    ) -> Result<impl FnOnce() -> Result<Vec<u8>> + Send + 'static + use<>> {
        let codec = self.codec;
        let slot = Arc::clone(&self.inputs[usize::from(id)]);
        let storage = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let mut image = if let Some(mut image) = storage {
            for (plane, samples) in image.planes.iter_mut().zip([strip.y, strip.u, strip.v]) {
                if plane.data.len() != samples.len() {
                    return Err(SdkError::InvalidConfig("strip geometry changed"));
                }
                plane.data.copy_from_slice(samples);
            }
            image
        } else {
            crate::JpegXsCodec::prepare(strip)?
        };
        Ok(move || {
            let result = match target {
                Some((size, crate::StudioProfile::Main)) => {
                    crate::JpegXsCodec::live_strip(&mut image, size)
                }
                Some((size, crate::StudioProfile::High)) => {
                    crate::JpegXsCodec::high_strip(&mut image, size)
                }
                None => codec.compress(&image),
            };
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(image);
            result
        })
    }
}

#[cfg(feature = "jpegxs")]
fn studio_work_order(sizes: [usize; 9]) -> [u8; 8] {
    // The top strip always opens transmission. The other strips cost
    // more to code when they have larger detail-weighted byte budgets.
    let mut order = [1, 2, 3, 4, 5, 6, 7, 8];
    order.sort_unstable_by_key(|&id| (std::cmp::Reverse(sizes[usize::from(id)]), id));
    order
}

#[cfg(feature = "jpegxs")]
pub(crate) fn shared_studio(
    pool: &EncoderPool,
    frame: &VideoFrame,
    size: usize,
    profile: crate::StudioProfile,
    begin: impl FnOnce(Arc<StudioPicture>) -> usize,
) -> Result<usize> {
    validate_frame(frame, 1920, 1080)?;
    if !(225_000..=250_000).contains(&size) {
        return Err(SdkError::InvalidConfig("invalid Studio budget"));
    }
    let allocation = studio_allocation(frame, size)?;
    let mut writer = StudioWriter::new(allocation);
    let count = begin(Arc::clone(&writer.picture));
    if count == 0 {
        return Ok(0);
    }
    send_ready_strips(
        &pool.workers,
        studio_work_order(allocation).into_iter(),
        |id| {
            let strip = frame.strip_view(GeometryId::EvenRowBoundaries, id)?.1;
            let budget = allocation[usize::from(id)];
            pool.prepare(id, strip, Some((budget, profile)))
        },
        |id, bytes, _| writer.push(id, bytes),
    )?;
    Ok(count)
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
    admission: Option<crate::live::Admission>,
    negotiated: prism::negotiation::Params,
    live_control: crate::live::Control,
    codec: Arc<dyn VideoCodec>,
    width: u16,
    height: u16,
    #[cfg(feature = "jpegxs")]
    parallel: Option<EncoderPool>,
    #[cfg(feature = "jpegxs")]
    studio_target: Option<usize>,
    #[cfg(feature = "jpegxs")]
    studio_window: Option<media_tx::BurstWindow>,
    #[cfg(feature = "jpegxs")]
    studio_backoff: bool,
    #[cfg(feature = "jpegxs")]
    fps: (u16, u16),
    fec: FecMode,
    base_fec: FecMode,
    /// Whether the negotiated capabilities include `BURST_FEC`; gates
    /// feedback-driven upgrades to burst parity in `poll_feedback`.
    burst_fec_negotiated: bool,
    refresh_k: u8,
    tx_cfg: media_tx::Config,
    audio_seq: u32,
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
        Self::connect_inner(cfg, None, None, false)
    }

    /// Connects with an explicit pixel format. The native lossless profile supports `Nv12` on both peers
    /// via the nine-strip even-row geometry and [`Self::send_frame_buffer`].
    ///
    /// # Errors
    /// Returns [`SdkError`] on an unsupported format, socket error, or handshake failure.
    pub fn connect_with_pixel_format(cfg: StreamConfig, pixel_format: PixelFormat) -> Result<Self> {
        Self::connect_inner(cfg, Some(pixel_format), None, false)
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
        Self::connect_inner(cfg, None, Some(cancelled), false)
    }

    /// Offers interleaved timestamped audio. Video-only peers can still connect.
    ///
    /// # Errors
    /// Same failures as [`Self::connect`].
    pub fn connect_with_audio(cfg: StreamConfig) -> Result<Self> {
        Self::connect_inner(cfg, None, None, true)
    }

    /// Sends one caller-encoded audio frame using the video timeline.
    /// Both applications must agree on sample format and channel layout.
    ///
    /// # Errors
    /// Rejects unnegotiated audio, oversized frames or transport failure.
    pub fn send_audio(
        &mut self,
        codec: protocol::AudioCodec,
        pts_90khz: u32,
        data: &[u8],
    ) -> Result<()> {
        self.poll_feedback()?;
        if self.closed {
            return Err(SdkError::Closed);
        }
        let agreed = self.session.agreed()?;
        if agreed.capabilities & protocol::capability::AUDIO == 0
            || agreed.flags & protocol::neg_flag::AUDIO == 0
            || data.is_empty()
            || data.len() > 65_536
        {
            return Err(SdkError::InvalidConfig("audio unavailable or invalid size"));
        }
        let seq = self.audio_seq;
        self.audio_seq = self.audio_seq.checked_add(1).ok_or(Status::State)?;
        let mtu = self.tx_cfg.mtu_width;
        let mut packet = [0; protocol::P2_MAX_PACKET];
        for (index, part) in data.chunks(usize::from(mtu)).enumerate() {
            let hdr = media_wire::Header {
                msg_type: MsgType::AUDIO.0,
                codec_profile: codec as u8,
                flags: self.tx_cfg.flags,
                frame_id: seq,
                pts_90khz,
                strip_size: data.len() as u32,
                mtu_width: mtu,
                frag_idx: index as u16,
                ..Default::default()
            };
            let n =
                media_wire::seal_packet(&hdr, Some(self.session.media()?), 0, part, &mut packet)?;
            self.apply_pacing(n)?;
            self.sock.send(self.peer_addr, &packet[..n])?;
        }
        self.session.note_activity(clock::monotonic_ns(), false)?;
        Ok(())
    }

    fn connect_inner(
        cfg: StreamConfig,
        pixel_format: Option<PixelFormat>,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
        audio: bool,
    ) -> Result<Self> {
        Self::from_connection(Self::initiate(
            cfg,
            pixel_format,
            cancelled,
            audio,
            protocol::Role::Source,
        )?)
    }

    pub(crate) fn initiate(
        cfg: StreamConfig,
        pixel_format: Option<PixelFormat>,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
        audio: bool,
        role: protocol::Role,
    ) -> Result<crate::live::Connection> {
        crate::error::check_handshake_cancelled(cancelled)?;
        cfg.validate()?;
        let peer_sockaddr = cfg
            .peer_addr
            .ok_or(SdkError::InvalidConfig("sender requires peer_addr"))?;
        let codec = build_codec_for_format(cfg.codec, pixel_format)?;
        let is_ipv6 = cfg.bind_addr.is_ipv6();
        let bind_ip = cfg.bind_addr.ip().to_string();
        let sock = udp::Socket::open(
            Some(&bind_ip),
            cfg.bind_addr.port(),
            is_ipv6,
            cfg.rcvbuf_bytes,
        )?;
        let peer_addr = udp::Address::from(peer_sockaddr);

        let mut local_params = cfg.negotiation_params(codec.as_ref(), role);
        if role == protocol::Role::Sink {
            local_params.capabilities |= protocol::capability::LIVE_V1;
        }
        if audio {
            local_params.flags |= protocol::neg_flag::AUDIO;
            local_params.capabilities |= protocol::capability::AUDIO;
        }
        let psk = cfg.psk.as_deref().copied();

        let mut rng = OsRandom;
        let mut init_s = session::Session::new(&session::Config {
            is_initiator: true,
            suite: cfg.suite,
            local_static: cfg.local_identity.session_keypair(),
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
                udp::RecvOutcome::Datagram { len, from } if from == peer_addr => len,
                udp::RecvOutcome::Datagram { .. } => continue,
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
                udp::RecvOutcome::Truncated { from, .. } if from != peer_addr => continue,
                udp::RecvOutcome::Truncated { full_len, .. } => {
                    return Err(SdkError::TruncatedDatagram { full_len });
                }
            };
            // Both endpoints can reuse their UDP ports on reconnect.
            // Only a HELLO subheader has a handshake subtype at byte four.
            if msg_len < 5 || &buf[..2] != b"P2" || buf[2] >> 4 != MsgType::HELLO.0 {
                continue;
            }
            let now_ns = clock::monotonic_ns();
            if buf[4] == HsType::HelloRetry as u8 {
                if retried {
                    return Err(SdkError::Handshake("duplicate HELLO_RETRY"));
                }
                retried = true;
                let n = init_s.on_hello_retry(&buf[..msg_len], now_ns, &mut reply)?;
                sock.send(peer_addr, &reply[..n])?;
                continue;
            }
            if buf[4] != HsType::HelloResp as u8 {
                continue;
            }
            let confirm_len = init_s.on_hello_resp(&buf[..msg_len], now_ns, &mut reply)?;
            sock.send(peer_addr, &reply[..confirm_len])?;
            break;
        }
        let handshake_duration = hs_t0.elapsed();

        Ok(crate::live::Connection {
            cfg,
            codec,
            sock,
            peer_addr,
            session: init_s,
            first_media_len: None,
            live_control: crate::live::Control::default(),
            admission: None,
            audio,
            handshake_duration,
            buf,
            reply,
        })
    }

    pub(crate) fn from_connection(connection: crate::live::Connection) -> Result<Self> {
        let crate::live::Connection {
            cfg,
            codec,
            sock,
            peer_addr,
            session: mut init_s,
            live_control,
            admission,
            handshake_duration,
            buf,
            reply,
            ..
        } = connection;
        let negotiated = init_s.agreed()?;
        if admission.is_some()
            && (negotiated.capabilities & protocol::capability::LIVE_V1 == 0
                || negotiated.role != protocol::Role::Source)
        {
            return Err(SdkError::Handshake("source subscription unavailable"));
        }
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
            ip_udp_overhead: if cfg.bind_addr.is_ipv6() { 48 } else { 28 },
            session: init_s,
            admission,
            negotiated,
            live_control,
            codec: Arc::from(codec),
            width: cfg.width,
            height: cfg.height,
            #[cfg(feature = "jpegxs")]
            parallel: match cfg.codec {
                crate::CodecKind::JpegXs(options) if options.parallel_strips => {
                    Some(EncoderPool::new(options)?)
                }
                _ => None,
            },
            #[cfg(feature = "jpegxs")]
            studio_target: None,
            #[cfg(feature = "jpegxs")]
            studio_window: None,
            #[cfg(feature = "jpegxs")]
            studio_backoff: false,
            #[cfg(feature = "jpegxs")]
            fps: (cfg.fps_num, cfg.fps_den),
            fec: effective_fec(cfg.fec, agreed_caps),
            base_fec: effective_fec(cfg.fec, agreed_caps),
            burst_fec_negotiated: agreed_caps & protocol::capability::BURST_FEC != 0,
            refresh_k: cfg.refresh_k,
            audio_seq: 0,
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
                rate_mbps: rate_mbps.unwrap_or_default(),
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

    pub(crate) const fn is_closed(&self) -> bool {
        self.closed
    }

    /// Select cross-strip scheduling for this viewer before passing it
    /// to [`crate::Publisher::attach`]. The default sends each Studio
    /// strip as soon as it is ready. When enabled, the publisher waits
    /// for several strips and spaces members of each XOR group apart,
    /// including its repair. This adds buffering time without increasing
    /// bandwidth. The receiver needs no additional configuration.
    ///
    /// # Errors
    /// Returns an error for closed senders. Enabling requires a Studio
    /// subscription with parallel strips and interleaved burst XOR.
    #[cfg(feature = "jpegxs")]
    pub fn set_studio_interleaving(&mut self, enabled: bool) -> Result<()> {
        if self.closed {
            return Err(SdkError::Closed);
        }
        if !enabled {
            self.studio_window = None;
        } else if self.admission.is_some()
            && self.parallel.is_some()
            && self.fps == (60, 1)
            && self.burst_fec_negotiated
            && matches!(
                self.base_fec,
                FecMode::BurstXor {
                    interleaved: true,
                    ..
                }
            )
        {
            self.studio_window
                .get_or_insert_with(media_tx::BurstWindow::default);
        } else {
            return Err(SdkError::InvalidConfig(
                "interleaving requires a Studio subscriber with burst XOR",
            ));
        }
        Ok(())
    }

    #[cfg(feature = "jpegxs")]
    pub(crate) fn share_studio_encoder(&mut self) -> Result<EncoderPool> {
        self.enable_studio(225_000)?;
        self.parallel
            .take()
            .ok_or(SdkError::InvalidConfig("Studio requires parallel strips"))
    }

    #[cfg(feature = "jpegxs")]
    pub(crate) fn emit_studio(&mut self, picture: &StudioPicture, pts: u32) -> Result<bool> {
        self.fec = self.studio_fec(|fec| {
            let mut wire = 0;
            for &size in &picture.sizes {
                wire += media_tx::strip_wire_bytes(&self.tx_cfg, size, fec, self.ip_udp_overhead)?;
            }
            self.check_studio_wire(wire)
        })?;
        let fid = self.frame_id;
        self.frame_id = fid.wrapping_add(1);
        // For a single five-datagram burst, target six columns even in
        // the longest group. Never leave a shorter tail. A whole picture
        // below this threshold still gets the widest possible spacing.
        let mut counts = [0usize; 9];
        let mut minimum = 0;
        if self.studio_window.is_some()
            && let FecMode::BurstXor {
                group_size,
                interleaved: true,
            } = self.fec
        {
            minimum = 6 * (usize::from(group_size.count()) + 1);
            for (count, &size) in counts.iter_mut().zip(&picture.sizes) {
                let n = media_wire::frag_count(size as u32, self.tx_cfg.mtu_width);
                let repairs = media_wire::burst_num_groups(n, group_size).ok_or(Status::Invalid)?;
                *count = usize::from(n) + usize::from(repairs);
            }
        }
        let mut remaining = counts.iter().sum::<usize>();
        let mut packets = 0;
        let mut batch = [media_tx::Strip {
            strip_id: 0,
            data: &[],
            is_idr: true,
            est_decode_us: 100,
        }; 9];
        let mut len = 0;
        for (pos, slot) in picture.strips.iter().enumerate() {
            let Some((id, bytes)) = slot.wait() else {
                return Ok(false);
            };
            batch[len].strip_id = *id;
            batch[len].data = bytes;
            len += 1;
            let count = counts[usize::from(*id)];
            packets += count;
            remaining -= count;
            let last = pos + 1 == picture.strips.len();
            if last || (packets >= minimum && remaining >= minimum) {
                let strips = &batch[..len];
                self.emit_strips(fid, pts, strips, last)?;
                self.stats.strips_sent += len as u64;
                self.stats.coded_bytes += strips.iter().map(|s| s.data.len() as u64).sum::<u64>();
                packets = 0;
                len = 0;
            }
        }
        self.stats.frames_sent += 1;
        Ok(true)
    }

    pub(crate) fn live_format(&self) -> (prism::negotiation::Params, bool) {
        (self.negotiated, self.admission.is_some())
    }

    pub(crate) fn tally(&self) -> crate::Tally {
        self.live_control.tally()
    }

    pub(crate) fn metadata(&mut self, data: &[u8]) -> Result<()> {
        if self.negotiated.capabilities & protocol::capability::LIVE_V1 == 0 || data.len() > 252 {
            return Err(SdkError::InvalidConfig("metadata unavailable or too long"));
        }
        let n = control::emit_control(
            &mut self.session,
            protocol::CtrlType::Metadata as u8,
            data,
            clock::monotonic_ns(),
            &mut self.reply_buf,
        )?;
        self.apply_pacing(n)?;
        self.sock.send(self.peer_addr, &self.reply_buf[..n])?;
        Ok(())
    }

    fn sync_source(&mut self) -> Result<()> {
        let sid = self.session.media()?.session_id();
        if sid != self.tx_cfg.session_id {
            if self.session.agreed()? != self.negotiated {
                self.closed = true;
                return Err(SdkError::Protocol(Status::P3Negotiation));
            }
            self.tx_cfg.session_id = sid;
            self.live_control.switch_session(sid);
            self.feedback_seq = None;
            self.feedback_frame = None;
            self.feedback_at = None;
            if self.codec.is_inter_coded() {
                self.stale_idr_mask |= 1;
            }
        }
        Ok(())
    }

    /// Ask the OS to associate this UDP socket with the established peer
    /// before sending media or attaching to a [`crate::Publisher`].
    /// This optional setting lasts for the rest of this sender's lifetime.
    /// The socket keeps its local port. The OS may select a specific local
    /// address and report asynchronous errors for an unreachable destination.
    /// The default uses a destination address on each send.
    ///
    /// # Errors
    /// Returns a protocol I/O error when the OS rejects the association,
    /// or [`SdkError::Closed`] if the sender is closed.
    pub fn connect_udp_peer(&mut self) -> Result<()> {
        if self.is_closed() {
            return Err(SdkError::Closed);
        }
        self.sock.connect_peer(self.peer_addr)?;
        Ok(())
    }

    /// Local UDP port bound by this sender.
    ///
    /// # Errors
    /// [`SdkError::Protocol`] if the OS address query fails.
    pub fn local_port(&self) -> Result<u16> {
        Ok(self.sock.local_port()?)
    }

    /// Maximum media payload bytes per fragment agreed by the two peers.
    /// This excludes Prism, authentication, UDP and IP headers. Negotiation
    /// cannot establish whether the physical path supports the requested MTU.
    #[must_use]
    pub const fn negotiated_mtu_width(&self) -> u16 {
        self.tx_cfg.mtu_width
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
    /// Rejects a closed session, a zero rate, a rate above the ceiling or
    /// a rate that cannot carry the configured Studio picture and base repairs.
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
            #[cfg(feature = "jpegxs")]
            if let Some(target) = self.studio_target {
                let bytes = self.studio_wire_bytes(target, self.base_fec)?;
                Self::check_studio_rate(bytes, Some(mbps))?;
            }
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
            self.pace_clock.rate_mbps = mbps;
        }
        Ok(())
    }

    /// Sets a coded byte budget for each subsequent 1080p60 JPEG XS picture.
    /// Uses Main 422.10, 8-bit input and nine independently coded strips.
    /// The receiver uses the existing JPEG XS wire profile.
    ///
    /// # Errors
    /// Requires parallel JPEG XS, `225_000..=250_000` coded bytes, and a media
    /// rate (including repairs and IP/UDP) fitting both 150 Mbps and pacing.
    #[cfg(feature = "jpegxs")]
    pub fn enable_studio(&mut self, bytes_per_frame: usize) -> Result<()> {
        if self.closed {
            return Err(SdkError::Closed);
        }
        if self.parallel.is_none()
            || self.fps != (60, 1)
            || !(225_000..=250_000).contains(&bytes_per_frame)
        {
            return Err(SdkError::InvalidConfig(
                "invalid Studio stream or frame size",
            ));
        }
        self.check_studio_budget(bytes_per_frame, self.base_fec)?;
        self.studio_target = Some(bytes_per_frame);
        Ok(())
    }

    #[cfg(feature = "jpegxs")]
    fn studio_fec(&self, check: impl Fn(FecMode) -> Result<()>) -> Result<FecMode> {
        select_studio_fec(
            self.base_fec,
            self.burst_fec_negotiated && !self.studio_backoff,
            self.stats.last_loss_permille,
            self.stats.last_jitter_us,
            self.feedback_at.map(|when| when.elapsed()),
            check,
        )
    }

    #[cfg(feature = "jpegxs")]
    fn check_studio_budget(&self, total: usize, fec: FecMode) -> Result<()> {
        self.check_studio_wire(self.studio_wire_bytes(total, fec)?)
    }

    #[cfg(feature = "jpegxs")]
    fn studio_wire_bytes(&self, total: usize, fec: FecMode) -> Result<usize> {
        let mut bytes = 0;
        for id in 0..STRIPS {
            bytes += media_tx::strip_wire_bytes(
                &self.tx_cfg,
                studio_bytes(total, id)?,
                fec,
                self.ip_udp_overhead,
            )?;
        }
        Ok(bytes)
    }

    #[cfg(feature = "jpegxs")]
    fn check_studio_wire(&self, bytes: usize) -> Result<()> {
        Self::check_studio_rate(bytes, self.pacing_mbps)
    }

    #[cfg(feature = "jpegxs")]
    fn check_studio_rate(bytes: usize, rate: Option<u32>) -> Result<()> {
        let cap = rate.unwrap_or(150).min(150);
        if bytes as u64 * 480 > u64::from(cap) * 1_000_000 {
            return Err(SdkError::InvalidConfig(
                "Studio frame exceeds the link budget",
            ));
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
        if (is_idr || self.admission.is_some())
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
        // Never reuse a wire picture ID after a partial send.
        self.frame_id = self.frame_id.wrapping_add(1);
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
        #[cfg(feature = "jpegxs")]
        if let Some(target) = self.studio_target {
            self.fec = self.studio_fec(|mode| self.check_studio_budget(target, mode))?;
        }
        let fid = self.frame_id;
        // Never reuse a wire picture ID after a partial send.
        self.frame_id = self.frame_id.wrapping_add(1);
        let geom_id = self.codec.geometry_id();
        let mut coded_bytes = 0usize;
        let mut pkts_before = self.stats.packets_sent;
        let mut drops_before = self.stats.packets_dropped;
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

        #[cfg(not(feature = "jpegxs"))]
        let serial = true;
        #[cfg(feature = "jpegxs")]
        let serial = if let Some(pool) = self.parallel.take() {
            let target = self.studio_target;
            let result = send_ready_strips(
                &pool.workers,
                1..strip_count,
                |id| {
                    let bytes = target.map(|total| studio_bytes(total, id)).transpose()?;
                    pool.prepare(
                        id,
                        frame.planar_strip(geom_id, id)?,
                        bytes.map(|n| (n, crate::StudioProfile::Main)),
                    )
                },
                |id, data, last| {
                    coded_bytes += data.len();
                    self.emit_strip(fid, pts, id, &data, is_idr_flags[usize::from(id)], last)
                },
            );
            self.parallel = Some(pool);
            encode_ns = result?;
            false
        } else {
            true
        };
        if serial {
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
        self.emit_strips(frame_id, pts_90khz, &[strip], is_last)
    }

    fn emit_strips(
        &mut self,
        frame_id: u32,
        pts_90khz: u32,
        strips: &[media_tx::Strip<'_>],
        is_last: bool,
    ) -> Result<()> {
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

        let mut emit = |pkt: &[u8]| -> prism::types::Result<()> {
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
        };
        let keys = self.session.media()?;
        #[cfg(feature = "jpegxs")]
        let spread = self.studio_window.is_some();
        #[cfg(not(feature = "jpegxs"))]
        let spread = false;
        let res = if let [strip] = strips
            && !spread
        {
            media_tx::send_strip_with_scratch(
                &self.tx_cfg,
                Some(keys),
                frame_id,
                pts_90khz,
                strip,
                is_last,
                self.fec,
                &mut self.parity_scratch,
                &mut emit,
            )
        } else {
            #[cfg(feature = "jpegxs")]
            {
                let FecMode::BurstXor {
                    group_size,
                    interleaved: true,
                } = self.fec
                else {
                    return Err(Status::Invalid.into());
                };
                self.studio_window.as_mut().ok_or(Status::Invalid)?.send(
                    &self.tx_cfg,
                    keys,
                    frame_id,
                    pts_90khz,
                    strips,
                    is_last,
                    group_size,
                    &mut emit,
                )
            }
            #[cfg(not(feature = "jpegxs"))]
            return Err(Status::Invalid.into());
        };
        self.stats.packets_sent = pkt_sent;
        self.stats.packets_dropped = pkt_drop;
        self.stats.wire_payload_bytes = wire_bytes;
        self.drop_rng = rng_state;
        res?;
        for strip in strips {
            if strip.is_idr {
                self.last_idr[usize::from(strip.strip_id)] = Some(frame_id);
                self.stale_idr_mask &= !(1u64 << strip.strip_id);
            }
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

    /// Starts a fresh handshake while the current session still carries video.
    /// Continue sending or polling feedback until the session ID changes.
    ///
    /// # Errors
    /// Returns a protocol error on transport failure or overlapping rekeys.
    pub fn request_rekey(&mut self) -> Result<()> {
        if self.closed {
            return Err(SdkError::Closed);
        }
        let n = if self.admission.is_some() {
            control::emit_control(
                &mut self.session,
                protocol::CtrlType::RekeyRequest as u8,
                &[0],
                clock::monotonic_ns(),
                &mut self.reply_buf,
            )?
        } else {
            self.session
                .start_rekey(&mut OsRandom, clock::monotonic_ns(), &mut self.reply_buf)?
        };
        self.apply_pacing(n)?;
        self.sock.send(self.peer_addr, &self.reply_buf[..n])?;
        Ok(())
    }

    fn rekey_reply(&mut self, len: usize, now: u64) -> Result<()> {
        let packet = &self.rx_buf[..len];
        let n = match packet.get(4).copied() {
            Some(t) if t == HsType::HelloRetry as u8 => {
                self.session
                    .on_hello_retry(packet, now, &mut self.reply_buf)?
            }
            Some(t) if t == HsType::HelloResp as u8 => {
                let previous = self.session.agreed()?;
                let n = self
                    .session
                    .on_hello_resp(packet, now, &mut self.reply_buf)?;
                if self.session.agreed()? != previous {
                    self.closed = true;
                    return Err(SdkError::Protocol(Status::P3Negotiation));
                }
                self.tx_cfg.session_id = self.session.media()?.session_id();
                self.feedback_seq = None;
                self.feedback_frame = None;
                self.feedback_at = None;
                if self.codec.is_inter_coded() {
                    self.stale_idr_mask |= 1;
                }
                n
            }
            _ => return Ok(()),
        };
        self.apply_pacing(n)?;
        self.sock.send(self.peer_addr, &self.reply_buf[..n])?;
        Ok(())
    }

    /// Drains up to 256 pending `FEEDBACK`, `FEEDBACK_EXT`, or `CONTROL` datagrams
    /// without blocking, updates targeted IDR refresh state, and drives the
    /// session lifecycle timers (`keepalive`, epoch rotation, rekey, silence timeout).
    ///
    /// # Errors
    /// Propagates socket errors other than timeout/would-block, or `P3Timeout`.
    pub fn poll_feedback(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        // Bound one poll so continuously queued traffic cannot starve video or timers.
        for _ in 0..256 {
            let len = match self.sock.receive_timeout(&mut self.rx_buf, Some(0))? {
                udp::RecvOutcome::Datagram { len, from } if from == self.peer_addr => len,
                udp::RecvOutcome::Datagram { .. } | udp::RecvOutcome::Empty { .. } => continue,
                udp::RecvOutcome::Timeout => break,
                udp::RecvOutcome::Truncated { from, .. } if from != self.peer_addr => continue,
                udp::RecvOutcome::Truncated { full_len, .. } => {
                    return Err(SdkError::TruncatedDatagram { full_len });
                }
            };
            if len < media_wire::HEADER_SIZE || &self.rx_buf[..2] != b"P2" {
                continue;
            }
            let msg_type = (self.rx_buf[2] >> 4) & 0x0F;
            let now_ns = clock::monotonic_ns();
            if msg_type == MsgType::HELLO.0
                && let Some(admission) = &self.admission
            {
                match self.session.on_hello_init(
                    &mut OsRandom,
                    &self.rx_buf[..len],
                    &self.peer_addr.peer(),
                    admission,
                    now_ns,
                    &mut self.reply_buf,
                ) {
                    Ok(
                        session::HelloInitOutcome::Retry(n) | session::HelloInitOutcome::Resp(n),
                    ) => self.sock.send(self.peer_addr, &self.reply_buf[..n])?,
                    Err(_) => self.stats.control_rejected += 1,
                }
                continue;
            }
            if msg_type == MsgType::HELLO.0 && self.session.state() == session::State::Rekeying {
                self.rekey_reply(len, now_ns)?;
                continue;
            }
            if msg_type == MsgType::FEEDBACK.0 || msg_type == MsgType::FEEDBACK_EXT.0 {
                if self.admission.is_some()
                    && self.rx_buf[4..8] != self.tx_cfg.session_id.to_be_bytes()
                {
                    if control::on_media(&mut self.session, &self.rx_buf[..len], now_ns).is_err() {
                        continue;
                    }
                    self.sync_source()?;
                }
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
                match self.live_control.on_packet(
                    &mut self.session,
                    &self.rx_buf[..len],
                    now_ns,
                    &mut self.reply_buf,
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
                        self.sync_source()?;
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
        self.drive_tick(clock::monotonic_ns())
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
            #[cfg(feature = "jpegxs")]
            {
                self.studio_backoff = fb.fec_hint == protocol::FecHint::Backoff as u8;
            }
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

    #[cfg(feature = "jpegxs")]
    #[test]
    fn studio_feedback_respects_actual_strip_sizes_age_and_link_budget() {
        use super::{FecMode, Sender, media_tx, protocol, select_studio_fec, studio_bytes};
        use std::time::Duration;
        let g4 = FecMode::BurstXor {
            group_size: protocol::BurstGroupSize::G4,
            interleaved: true,
        };
        let g8 = FecMode::BurstXor {
            group_size: protocol::BurstGroupSize::G8,
            interleaved: true,
        };
        let cfg = media_tx::Config {
            profile: protocol::CodecProfile::JpegXs422 as u8,
            strip_count: 9,
            flags: protocol::flags::AUTH | protocol::flags::ENCRYPTED,
            ..Default::default()
        };
        let low: [usize; 9] = std::array::from_fn(|i| studio_bytes(225_000, i as u8).unwrap());
        let high: [usize; 9] = std::array::from_fn(|i| studio_bytes(250_000, i as u8).unwrap());
        let choose = |sizes: [usize; 9], limit, allowed, loss, jitter, age| {
            select_studio_fec(g8, allowed, loss, jitter, age, |mode| {
                let mut wire = 0;
                for size in sizes {
                    wire += media_tx::strip_wire_bytes(&cfg, size, mode, 28)?;
                }
                Sender::check_studio_rate(wire, Some(limit))
            })
        };
        let fresh = Some(Duration::from_millis(250));
        assert_eq!(choose(low, 150, true, 10, 8332, fresh).unwrap(), g4);
        assert_eq!(choose(low, 140, true, 10, 8332, fresh).unwrap(), g8);
        assert!(choose(low, 130, true, 10, 8332, fresh).is_err());
        assert_eq!(choose(high, 150, true, 10, 8332, fresh).unwrap(), g8);
        assert_eq!(choose(low, 150, false, 10, 8332, fresh).unwrap(), g8);
        assert_eq!(choose(low, 150, true, 9, 8332, fresh).unwrap(), g8);
        assert_eq!(choose(low, 150, true, 10, 8333, fresh).unwrap(), g8);
        assert_eq!(choose(low, 150, true, 10, 1, None).unwrap(), g8);
        assert_eq!(
            choose(low, 150, true, 10, 1, Some(Duration::from_millis(251))).unwrap(),
            g8
        );
        // The same payload can occupy more packets at a strip boundary.
        let mut split = low;
        split[0] += 2400;
        split[1] -= 2400;
        let rate = |sizes: [usize; 9]| {
            sizes
                .iter()
                .map(|&n| media_tx::strip_wire_bytes(&cfg, n, g4, 28).unwrap())
                .sum::<usize>()
        };
        assert_ne!(rate(low), rate(split));
    }

    #[test]
    fn packet_wakes_never_advance_the_wire_schedule() {
        use super::packet_wait_ns;
        assert_eq!(packet_wait_ns(0, 200), 0);
        assert_eq!(packet_wait_ns(58_320, 200), 240_000);
        assert_eq!(packet_wait_ns(58_320, 1_000), 65_536);
        assert_eq!(packet_wait_ns(10_000, 10_000), 10_000);
        assert_eq!(packet_wait_ns(11_664_000, 1), 11_664_000);
        assert_eq!(packet_wait_ns(20, 0), 20);
    }

    #[cfg(feature = "jpegxs")]
    #[test]
    fn studio_starts_long_jobs_early_and_keeps_the_top_strip_first() {
        let work = super::studio_work_order([40, 2, 6, 4, 10, 3, 8, 7, 3]);
        assert_eq!(work, [4, 6, 7, 2, 3, 5, 8, 1]);
        let mut order = Vec::new();
        super::send_ready_strips(
            &crate::workers::Workers::with_count(1).unwrap(),
            work.into_iter(),
            |id| Ok(move || Ok(vec![id])),
            |id, bytes, last| {
                order.push(id);
                assert_eq!(bytes, [id]);
                assert_eq!(last, id == 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(order, [0, 4, 6, 7, 2, 3, 5, 8, 1]);
    }

    #[cfg(feature = "jpegxs")]
    #[test]
    fn studio_input_storage_is_reused_without_mutating_the_source() {
        let pool = super::EncoderPool::new(crate::JpegXsConfig::default()).unwrap();
        let mut frame = crate::VideoFrame::synthetic_1080p(2);
        let strip = |picture: &crate::VideoFrame| {
            let (_, view) = picture
                .strip_view(crate::GeometryId::EvenRowBoundaries, 0)
                .unwrap();
            pool.prepare(0, view, Some((3333, crate::StudioProfile::Main)))
                .unwrap()()
            .unwrap()
        };
        let original = frame.y[..1920 * 16].to_vec();
        let first = strip(&frame);
        assert_eq!(frame.y[..original.len()], original);
        let storage = || {
            pool.inputs[0].lock().unwrap().as_ref().unwrap().planes[0]
                .data
                .as_ptr()
        };
        let previous = storage();
        frame.y[..original.len()].fill(128);
        assert!(first != strip(&frame));
        assert_eq!(previous, storage());
        frame.y[..original.len()].copy_from_slice(&original);
        assert!(first == strip(&frame));
        assert_eq!(previous, storage());
    }

    #[cfg(feature = "jpegxs")]
    #[test]
    fn viewers_share_ready_strips_and_wake_on_an_aborted_picture() {
        let mut writer = super::StudioWriter::new([1; 9]);
        let (seen, ready) = std::sync::mpsc::channel();
        let viewers: [_; 2] = std::array::from_fn(|_| {
            let picture = std::sync::Arc::clone(&writer.picture);
            let seen = seen.clone();
            std::thread::spawn(move || {
                let (id, data) = picture.strips[0].wait().as_ref().unwrap();
                assert_eq!((*id, &data[..]), (0, &[7][..]));
                seen.send(()).unwrap();
                assert!(picture.strips[1].wait().is_none());
            })
        });
        writer.push(0, vec![7]).unwrap();
        for _ in 0..2 {
            ready
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
        }
        assert!(writer.push(1, vec![]).is_err());
        drop(writer);
        for viewer in viewers {
            viewer.join().unwrap();
        }
    }

    #[cfg(feature = "jpegxs")]
    #[test]
    fn studio_allocates_more_bytes_for_detail_without_changing_the_total() {
        let mut frame = crate::VideoFrame::blank(1920, 1080, 0).unwrap();
        let uniform = super::studio_allocation(&frame, 225_000).unwrap();
        for (i, value) in frame.y[..1920 * 16].iter_mut().enumerate() {
            *value = if i % 2 == 0 { 0 } else { 235 };
        }
        let detail = super::studio_allocation(&frame, 225_000).unwrap();
        assert!(detail[0] > uniform[0]);
        assert_eq!(detail.iter().sum::<usize>(), 225_000);
        assert_eq!(uniform.iter().sum::<usize>(), 225_000);
    }

    #[test]
    fn ready_strip_is_emitted_before_a_blocked_sibling() {
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;

        let (release, blocked) = mpsc::channel();
        let blocked = std::sync::Arc::new(Mutex::new(blocked));
        let mut seen = Vec::new();
        super::send_ready_strips(
            &crate::workers::Workers::with_count(2).unwrap(),
            1..3,
            |id| {
                let blocked = blocked.clone();
                Ok(move || {
                    if id == 1 {
                        blocked
                            .lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(2))
                            .unwrap();
                    }
                    Ok(vec![id])
                })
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
