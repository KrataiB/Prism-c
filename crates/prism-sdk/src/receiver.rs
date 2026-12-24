//! High-level Prism media receiver with P3 handshake, burst FEC recovery, and feedback.

#[cfg(feature = "jpegxs")]
use crate::workers::Workers;
#[cfg(feature = "jpegxs")]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use prism::codec::{geometry, lossless};
use prism::media::sender::{FecMode, max_strip_bytes};
use prism::media::wire as media_wire;
use prism::media::{audio, receiver as media_rx};
use prism::protocol::{self, CodecProfile, MsgType, PixelFormat};
use prism::types::{Status, frame_diff};
use prism::{admission, control, session};
use prism_platform::clock;
use prism_platform::random::OsRandom;
use prism_platform::udp;

use crate::codec::{VideoCodec, build_codec_for_format};
use crate::config::{ReceiverStats, StreamConfig, effective_fec};
use crate::error::{Result, SdkError};
use crate::frame::{
    DecodedStrip, ReceivedFrame, ReceivedFrameBuffer, VideoFrame, nv12_strip_ranges,
};
use crate::{FrameBuffer, VideoFormat};

/// Whole-frame encoded access unit returned by [`Receiver::recv_access_unit`].
#[derive(Clone, Debug)]
pub struct ReceivedAccessUnit {
    pub frame_id: u32,
    pub pts_90khz: u32,
    pub is_idr: bool,
    pub repaired: bool,
    pub payload: Vec<u8>,
    pub received_at: Instant,
}

/// Encoded audio synchronized to the same 90 kHz timeline as video.
#[derive(Debug)]
pub struct AudioFrame {
    pub pts_90khz: u32,
    pub codec: protocol::AudioCodec,
    pub data: Vec<u8>,
}

const AUDIO_QUEUE: usize = 16;

// Hold complete frames in presentation order even if the last fragments
// arrived in a different order. Report whether one frame was discarded.
fn queue_audio(
    sounds: &mut std::collections::VecDeque<(AudioFrame, Instant)>,
    frame: AudioFrame,
    ready: Instant,
) -> bool {
    let mut index = sounds.len();
    while index != 0 && frame_diff(frame.pts_90khz, sounds[index - 1].0.pts_90khz) < 0 {
        index -= 1;
    }
    let full = sounds.len() == AUDIO_QUEUE;
    if full {
        if index == 0 {
            return true;
        }
        sounds.pop_front();
        index -= 1;
    }
    sounds.insert(index, (frame, ready));
    full
}

struct RawStrip {
    strip: media_rx::OwnedStrip,
    received_at: Instant,
}

// Limit zero-timeout calls even when the socket never becomes empty.
// Timed calls use the existing absolute deadline, including across strips.
struct ReadBudget {
    remaining: Option<u16>,
    audio: Option<(u32, u16)>,
}

impl ReadBudget {
    fn new(timeout_ms: u32) -> Self {
        Self {
            remaining: (timeout_ms == 0).then_some(256),
            audio: None,
        }
    }

    fn take(&mut self) -> bool {
        match &mut self.remaining {
            None => true,
            Some(0) => false,
            Some(remaining) => {
                *remaining -= 1;
                true
            }
        }
    }
}

const WINDOW: usize = protocol::P2_RING_FRAMES as usize;
const CONTROL_TICK_INTERVAL: Duration = Duration::from_millis(50);

/// Display behavior when a picture reaches its deadline with missing strips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FramePolicy {
    /// Skip incomplete pictures.
    #[default]
    DropIncomplete,
    /// Keep missing regions from the last displayed picture, if available.
    HoldPrevious,
}

/// Upper bound on an adapting display budget: a picture that keeps arriving
/// within it is still assembled, but one that stalls expires.
const MAX_DISPLAY_BUDGET: Duration = Duration::from_secs(2);

#[cfg(feature = "jpegxs")]
type Decoding = mpsc::Receiver<(RawStrip, Result<DecodedStrip>)>;

struct PendingRawFrame {
    #[cfg(feature = "jpegxs")]
    decoding: Vec<Decoding>,
    frame_id: u32,
    pts_90khz: u32,
    strips: Vec<RawStrip>,
    decoded: Option<DecodedPicture>,
    deadline: Instant,
    first_strip_at: Option<Instant>,
    /// Display budget that applied when the frame was first seen.
    budget: Duration,
    fixed: bool,
}

impl PendingRawFrame {
    fn strip_count(&self) -> usize {
        let pending = self.strips.len();
        #[cfg(feature = "jpegxs")]
        let pending = pending + self.decoding.len();
        pending
            + self
                .decoded
                .as_ref()
                .map_or(0, |decoded| decoded.completed_mask.count_ones() as usize)
    }
}

struct DecodedPicture {
    picture: Picture,
    completed_mask: u64,
    repaired_strips: u8,
    decode_ns: u64,
    error: Option<SdkError>,
}

impl DecodedPicture {
    fn new(picture: Picture) -> Self {
        Self {
            picture,
            completed_mask: 0,
            repaired_strips: 0,
            decode_ns: 0,
            error: None,
        }
    }
}

#[derive(Clone)]
enum Picture {
    Planar(VideoFrame),
    Packed(FrameBuffer),
}

/// Receiver counters since accept, including across in-session rekeys.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveStats {
    pub expired_frames: u64,
    pub evicted_frames: u64,
    pub pool_hits: u64,
    pub rekeys: u64,
    /// Partial audio frames evicted during reassembly plus playout queue drops.
    pub audio_drops: u64,
}

impl Picture {
    fn i422_mut(
        &mut self,
        geometry: protocol::GeometryId,
        id: u8,
    ) -> Result<(geometry::StripGeom, lossless::StripMut<'_>)> {
        match self {
            Self::Planar(f) => f.strip_view_mut(geometry, id),
            Self::Packed(f) => {
                let g = geometry::strip_geom(geometry, id)?;
                let width = f.format().width;
                let w = usize::from(width);
                let (y, c) = f.planes_mut();
                let (u, v) = c.split_at_mut(c.len() / 2);
                let start = usize::from(g.row_start) * w;
                let end = usize::from(g.row_end) * w;
                Ok((
                    g,
                    lossless::StripMut {
                        width,
                        height: g.height,
                        y: &mut y[start..end],
                        u: &mut u[start / 2..end / 2],
                        v: &mut v[start / 2..end / 2],
                        y_stride: w,
                        u_stride: w / 2,
                        v_stride: w / 2,
                    },
                ))
            }
        }
    }
    fn i422_planes(&self) -> (&[u8], &[u8], &[u8]) {
        match self {
            Self::Planar(f) => (&f.y, &f.u, &f.v),
            Self::Packed(f) => {
                let (y, c) = f.planes();
                let (u, v) = c.split_at(c.len() / 2);
                (y, u, v)
            }
        }
    }
}

/// Single-thread owned Prism video receiver over UDP.
pub struct Receiver {
    sock: udp::Socket,
    peer_addr: udp::Address,
    session: session::Session,
    admission: Option<crate::live::Admission>,
    live_control: crate::live::Control,
    tally_interval: Option<Duration>,
    last_tally: Option<(crate::Tally, Instant)>,
    negotiated: prism::negotiation::Params,
    media_rx: media_rx::Receiver,
    audio_rx: Option<audio::AudioReceiver>,
    sounds: std::collections::VecDeque<(AudioFrame, Instant)>,
    codec: Arc<dyn VideoCodec>,
    #[cfg(feature = "jpegxs")]
    workers: Option<Workers>,
    // At most one returned set of tight planes per strip. Ownership moves
    // into the decoder job and back after copying the completed picture.
    #[cfg(feature = "jpegxs")]
    planes: [[Vec<u8>; 3]; geometry::STRIPS_1080P as usize],
    format: VideoFormat,
    mtu_width: u16,
    rx_batch: udp::ReceiveBatch,
    first_media: Option<Vec<u8>>,
    // Audio polling stops at the first completed video strip.
    prefetched: Option<RawStrip>,
    reply_buf: Vec<u8>,
    next_control_tick: Instant,
    fb_seq: u32,
    last_stale_fb: Option<Instant>,
    pending_raw: [Option<PendingRawFrame>; WINDOW],
    watermark: Option<u32>,
    highest_frame: Option<u32>,
    display_budget: Duration,
    fixed_deadline: bool,
    packed_output: bool,
    spare: Option<FrameBuffer>,
    live: LiveStats,
    frame_policy: FramePolicy,
    previous_frame: Option<Picture>,
    codec_scratch: lossless::Scratch,
    nv12_scratch: lossless::Nv12Scratch,
    stats: ReceiverStats,
    closed: bool,
}

/// Bound receiver socket waiting to complete the P3 Noise handshake.
pub struct BoundReceiver {
    sock: udp::Socket,
    cfg: StreamConfig,
    codec: Box<dyn VideoCodec>,
    audio: bool,
}

impl BoundReceiver {
    /// Local UDP port bound by this listener.
    ///
    /// # Errors
    /// [`SdkError::Protocol`] if the OS address query fails.
    pub fn local_port(&self) -> Result<u16> {
        Ok(self.sock.local_port()?)
    }

    /// Accepts one P3 Noise handshake (enforcing stateless cookie retry when
    /// `cfg.require_cookie` is set) and returns a ready [`Receiver`].
    ///
    /// # Errors
    /// Returns [`SdkError`] on socket failure or handshake failure/timeout.
    pub fn accept(self) -> Result<Receiver> {
        self.accept_inner(None)
    }

    /// Accepts like [`Self::accept`], checking a caller-owned flag between I/O polls.
    /// Another thread may set the flag to interrupt the handshake.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::accept`] or a handshake error on cancellation.
    pub fn accept_interruptible(
        self,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Receiver> {
        self.accept_inner(Some(cancelled))
    }

    fn accept_inner(self, cancelled: Option<&std::sync::atomic::AtomicBool>) -> Result<Receiver> {
        Receiver::from_connection(self.establish(cancelled, protocol::Role::Sink)?)
    }

    pub(crate) fn establish(
        self,
        cancelled: Option<&std::sync::atomic::AtomicBool>,
        role: protocol::Role,
    ) -> Result<crate::live::Connection> {
        crate::error::check_handshake_cancelled(cancelled)?;
        let Self {
            sock,
            cfg,
            codec,
            audio,
        } = self;
        let mut local_params = cfg.negotiation_params(codec.as_ref(), role);
        if role == protocol::Role::Source {
            local_params.capabilities |= protocol::capability::LIVE_V1;
        }
        if audio {
            local_params.flags |= protocol::neg_flag::AUDIO;
            local_params.capabilities |= protocol::capability::AUDIO;
        }
        let psk = cfg.psk.as_deref().copied();

        let mut rng = OsRandom;
        let mut resp_s = session::Session::new(&session::Config {
            is_initiator: false,
            suite: cfg.suite,
            local_static: cfg.local_identity.session_keypair(),
            peer_static: cfg.peer_public_key,
            psk,
            local_params,
            require_cookie: cfg.require_cookie,
            ..Default::default()
        })?;
        let now = clock::monotonic_ns();
        let adm = Arc::new(Mutex::new(admission::Admission::new(&mut rng, now)?));

        let hs_t0 = Instant::now();
        let deadline = hs_t0 + Duration::from_millis(u64::from(cfg.handshake_timeout_ms));
        let mut buf = vec![0u8; protocol::P2_MAX_PACKET];
        let mut reply = vec![0u8; protocol::P2_MAX_PACKET];
        let mut confirming = None;
        let mut live_control = crate::live::Control::default();
        let mut first_media_len = None;

        let peer_addr = loop {
            crate::error::check_handshake_cancelled(cancelled)?;
            let rem = deadline
                .checked_duration_since(Instant::now())
                .ok_or(SdkError::Handshake("receiver handshake timed out"))?;
            let poll_ms = if cancelled.is_some() { 100 } else { 250 };
            let wait_ms = rem.as_millis().clamp(1, poll_ms) as u32;
            let received = sock.receive_timeout(&mut buf, Some(wait_ms))?;
            crate::error::check_handshake_cancelled(cancelled)?;
            let (mlen, from) = match received {
                udp::RecvOutcome::Datagram { len, from } => (len, from),
                udp::RecvOutcome::Timeout | udp::RecvOutcome::Empty { .. } => {
                    if resp_s.state() == session::State::Confirming {
                        let tick_now = clock::monotonic_ns();
                        match resp_s.tick(&mut rng, tick_now, &mut reply) {
                            Ok(_) => {}
                            Err(prism::types::Error::Status(Status::P3Timeout)) => {
                                return Err(SdkError::Handshake("receiver confirm timed out"));
                            }
                            Err(e) => return Err(e.into()),
                        }
                    }
                    continue;
                }
                udp::RecvOutcome::Truncated { from, .. } if confirming != Some(from) => continue,
                udp::RecvOutcome::Truncated { full_len, .. } => {
                    return Err(SdkError::TruncatedDatagram { full_len });
                }
            };
            let now_ns = clock::monotonic_ns();
            if mlen < 5 || &buf[..2] != b"P2" || confirming.is_some_and(|addr| addr != from) {
                continue;
            }
            let kind = MsgType(buf[2] >> 4);
            if kind == MsgType::HELLO && buf[4] == protocol::HsType::HelloInit as u8 {
                let len = match resp_s.on_hello_init(
                    &mut rng,
                    &buf[..mlen],
                    &from.peer(),
                    &adm,
                    now_ns,
                    &mut reply,
                )? {
                    session::HelloInitOutcome::Retry(n) => n,
                    session::HelloInitOutcome::Resp(n) => {
                        confirming = Some(from);
                        n
                    }
                };
                sock.send(from, &reply[..len])?;
                continue;
            }
            // A reused port can still receive a CLOSE from the old session.
            // Only the authenticated HELLO peer can confirm the new one.
            if resp_s.state() != session::State::Confirming || mlen < media_wire::HEADER_SIZE {
                continue;
            }
            if kind == MsgType::CONTROL {
                let len =
                    match live_control.on_packet(&mut resp_s, &buf[..mlen], now_ns, &mut reply) {
                        Ok(len) => len,
                        Err(_) if resp_s.state() == session::State::Confirming => continue,
                        Err(error) => return Err(error.into()),
                    };
                if len > 0 {
                    sock.send(from, &reply[..len])?;
                }
            } else if control::on_media(&mut resp_s, &buf[..mlen], now_ns).is_ok() {
                // Authentication can confirm a lost HELLO_CONFIRM. Keep that
                // datagram for the normal audio/video depacketizer.
                first_media_len = Some(mlen);
            }
            if resp_s.state() == session::State::Established {
                break from;
            }
        };

        let handshake_duration = hs_t0.elapsed();

        Ok(crate::live::Connection {
            cfg,
            codec,
            sock,
            peer_addr,
            session: resp_s,
            first_media_len,
            live_control,
            admission: Some(adm),
            audio,
            handshake_duration,
            buf,
            reply,
        })
    }
}

impl Receiver {
    pub(crate) fn from_connection(connection: crate::live::Connection) -> Result<Self> {
        let crate::live::Connection {
            cfg,
            codec,
            sock,
            peer_addr,
            session: mut resp_s,
            first_media_len,
            live_control,
            admission: adm,
            audio,
            handshake_duration,
            mut buf,
            reply,
        } = connection;
        let sid = resp_s.media()?.session_id();
        let negotiated = resp_s.agreed()?;
        if adm.is_none()
            && (negotiated.capabilities & protocol::capability::LIVE_V1 == 0
                || negotiated.role != protocol::Role::Source)
        {
            return Err(SdkError::Handshake("subscription not negotiated"));
        }
        let agreed_mtu = negotiated.mtu_width;
        let agreed_caps = negotiated.capabilities;
        let agreed_audio = negotiated.flags & protocol::neg_flag::AUDIO != 0;
        let enable_burst_fec = matches!(
            effective_fec(cfg.fec, agreed_caps),
            FecMode::BurstXor { .. }
        );

        let strip_count = codec.strip_count();
        let max_strip_size = codec
            .max_strip_size()
            .min(max_strip_bytes(agreed_mtu, FecMode::StripXor) as u32);
        let p2rx = media_rx::Receiver::new(&media_rx::Config {
            session_id: sid,
            profile: codec.profile() as u8,
            strip_count,
            mtu_width: agreed_mtu,
            max_strip_size,
            require_auth: true,
            support_feedback_ext: true,
            enable_burst_fec,
        })?;

        let format = VideoFormat::from_stream(
            cfg.width,
            cfg.height,
            cfg.fps_num,
            cfg.fps_den,
            codec.pixel_format(),
        );
        Ok(Receiver {
            sock,
            peer_addr,
            negotiated,
            session: resp_s,
            admission: adm,
            live_control,
            last_tally: None,
            tally_interval: None,
            media_rx: p2rx,
            audio_rx: if audio && agreed_caps & protocol::capability::AUDIO != 0 && agreed_audio {
                Some(audio::AudioReceiver::with_reordering(sid, true, 65_536)?)
            } else {
                None
            },
            sounds: std::collections::VecDeque::with_capacity(if audio && agreed_audio {
                AUDIO_QUEUE
            } else {
                0
            }),
            codec: Arc::from(codec),
            #[cfg(feature = "jpegxs")]
            workers: cfg.codec.parallel_strips().then(Workers::new).transpose()?,
            #[cfg(feature = "jpegxs")]
            planes: Default::default(),
            format,
            mtu_width: agreed_mtu,
            rx_batch: udp::ReceiveBatch::new(buf.len())?,
            first_media: first_media_len.map(|len| {
                buf.truncate(len);
                buf
            }),
            prefetched: None,
            reply_buf: reply,
            next_control_tick: Instant::now() + CONTROL_TICK_INTERVAL,
            fb_seq: 0,
            last_stale_fb: None,
            pending_raw: std::array::from_fn(|_| None),
            watermark: None,
            highest_frame: None,
            display_budget: Duration::from_millis(100),
            fixed_deadline: false,
            packed_output: false,
            spare: None,
            live: LiveStats::default(),
            frame_policy: FramePolicy::default(),
            previous_frame: None,
            codec_scratch: lossless::Scratch::default(),
            nv12_scratch: lossless::Nv12Scratch::default(),
            stats: ReceiverStats {
                handshake_duration,
                ..ReceiverStats::default()
            },
            closed: false,
        })
    }
}

impl Receiver {
    pub(crate) fn tally(&mut self, tally: crate::Tally) -> Result<()> {
        if self.closed {
            return Err(SdkError::Closed);
        }
        let n = control::emit_control(
            &mut self.session,
            protocol::CtrlType::Tally as u8,
            &[tally.bits()],
            clock::monotonic_ns(),
            &mut self.reply_buf,
        )?;
        self.sock.send(self.peer_addr, &self.reply_buf[..n])?;
        self.last_tally = Some((tally, Instant::now()));
        Ok(())
    }

    pub(crate) fn set_tally_refresh(&mut self, interval: Option<Duration>) -> Result<()> {
        if interval.is_some_and(|every| every < CONTROL_TICK_INTERVAL) {
            return Err(SdkError::InvalidConfig("Tally interval below 50 ms"));
        }
        self.tally_interval = interval;
        Ok(())
    }

    fn refresh_tally(&mut self, now: Instant, rekeyed: bool) -> Result<()> {
        if let Some(every) = self.tally_interval
            && let Some((value, sent)) = self.last_tally
            && (rekeyed || now.saturating_duration_since(sent) >= every)
            && self.session.state() == session::State::Established
        {
            self.tally(value)?;
        }
        Ok(())
    }

    pub(crate) fn metadata(&mut self) -> Option<Vec<u8>> {
        self.live_control.metadata.take()
    }

    pub(crate) fn initiate_rekey(&mut self) -> Result<()> {
        let n =
            self.session
                .start_rekey(&mut OsRandom, clock::monotonic_ns(), &mut self.reply_buf)?;
        self.sock.send(self.peer_addr, &self.reply_buf[..n])?;
        Ok(())
    }

    /// Binds a UDP socket without blocking for the handshake so callers can
    /// read [`BoundReceiver::local_port`] before starting the peer.
    ///
    /// # Errors
    /// Returns [`SdkError`] on invalid config or socket bind failure.
    pub fn bind(cfg: StreamConfig) -> Result<BoundReceiver> {
        Self::bind_inner(cfg, None)
    }

    /// Binds a receiver with an explicit pixel format. The native lossless profile uses the even-row
    /// geometry for `Nv12` and delivers those pictures via [`Self::recv_frame_buffer`].
    ///
    /// # Errors
    /// Returns [`SdkError`] for an unsupported format, invalid config, or bind failure.
    pub fn bind_with_pixel_format(
        cfg: StreamConfig,
        pixel_format: PixelFormat,
    ) -> Result<BoundReceiver> {
        Self::bind_inner(cfg, Some(pixel_format))
    }

    /// Offers audio reception on the video socket.
    ///
    /// # Errors
    /// Same failures as [`Self::bind`].
    pub fn bind_with_audio(cfg: StreamConfig) -> Result<BoundReceiver> {
        let mut bound = Self::bind(cfg)?;
        bound.audio = true;
        Ok(bound)
    }

    /// Poll after receiving video. Hold early audio, discard late audio,
    /// and return the oldest frame within the given 90 kHz tolerance.
    pub fn pop_audio_for(&mut self, video_pts: u32, tolerance: u16) -> Option<AudioFrame> {
        self.pop_timed_audio_for(video_pts, tolerance)
            .map(|(frame, _)| frame)
    }

    /// Like [`Self::pop_audio_for`], also returning the local instant at which
    /// the last audio fragment was assembled. This excludes device playout.
    pub fn pop_timed_audio_for(
        &mut self,
        video_pts: u32,
        tolerance: u16,
    ) -> Option<(AudioFrame, Instant)> {
        while let Some((sound, _)) = self.sounds.front() {
            match audio::lip_sync_decide(
                frame_diff(sound.pts_90khz, video_pts),
                0,
                i32::from(tolerance),
            ) {
                audio::LipSyncAction::Hold => return None,
                audio::LipSyncAction::Drop => {
                    self.sounds.pop_front();
                    self.live.audio_drops += 1;
                }
                audio::LipSyncAction::Play => return self.sounds.pop_front(),
            }
        }
        None
    }

    /// Like [`Self::pop_timed_audio_for`], also reading the socket for late
    /// fragments. Call after receiving a picture and reporting its decode.
    /// Set the timeout to the remaining playout budget. Zero polls at most
    /// 256 datagrams. Without negotiated audio this returns `Ok(None)`.
    ///
    /// Stops at the next completed video strip, which remains available
    /// to the next video receive. A timeout, a video completion, or a
    /// pending picture's deadline can thus return `Ok(None)` before audio
    /// arrives. Early audio stays in presentation order.
    ///
    /// # Errors
    /// Propagates the same session, protocol and I/O errors as video receive.
    pub fn recv_timed_audio_for(
        &mut self,
        video_pts: u32,
        tolerance: u16,
        timeout_ms: u32,
    ) -> Result<Option<(AudioFrame, Instant)>> {
        let queued = self.pop_timed_audio_for(video_pts, tolerance);
        if queued.is_some() || self.audio_rx.is_none() || self.prefetched.is_some() {
            return Ok(queued);
        }
        let mut budget = ReadBudget::new(timeout_ms);
        budget.audio = Some((video_pts, tolerance));
        self.prefetched = self.next_raw_strip(timeout_ms, true, &mut budget)?;
        Ok(self.pop_timed_audio_for(video_pts, tolerance))
    }

    fn bind_inner(cfg: StreamConfig, pixel_format: Option<PixelFormat>) -> Result<BoundReceiver> {
        cfg.validate()?;
        let codec = build_codec_for_format(cfg.codec, pixel_format)?;
        let is_ipv6 = cfg.bind_addr.is_ipv6();
        let bind_ip = cfg.bind_addr.ip().to_string();
        let sock = udp::Socket::open(
            Some(&bind_ip),
            cfg.bind_addr.port(),
            is_ipv6,
            cfg.rcvbuf_bytes,
        )?;
        Ok(BoundReceiver {
            sock,
            cfg,
            codec,
            audio: false,
        })
    }

    /// Binds a UDP socket and accepts one P3 Noise handshake immediately.
    ///
    /// # Errors
    /// Returns [`SdkError`] on invalid config, socket failure, or handshake failure/timeout.
    pub fn bind_and_accept(cfg: StreamConfig) -> Result<Self> {
        Self::bind(cfg)?.accept()
    }

    /// Local UDP port bound by this receiver.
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
        self.mtu_width
    }

    /// Cumulative receiver statistics snapshot.
    #[must_use]
    pub fn stats(&self) -> ReceiverStats {
        let mut s = self.stats;
        let inner = self.media_rx.stats();
        s.strips_completed = inner.total_completed;
        s.strips_repaired = inner.total_repaired;
        s.strips_expired = inner.total_expired_incomplete;
        s
    }

    /// Receives the next completed whole-frame access unit for
    /// `CodecKind::External` streams (`strip_count = 1`), returning `Ok(None)`
    /// on timeout. For inter-coded streams, call [`Self::finish_access_unit`]
    /// or [`Self::report_decode`] before receiving the next access unit.
    /// A zero timeout processes up to 256 datagrams. Call again to continue
    /// a partially received picture.
    ///
    /// # Errors
    /// Returns [`SdkError`] on closed session, configuration mismatch, or socket/protocol error.
    pub fn recv_access_unit(&mut self, timeout_ms: u32) -> Result<Option<ReceivedAccessUnit>> {
        if self.codec.strip_count() != 1 {
            return Err(SdkError::InvalidConfig(
                "recv_access_unit requires CodecKind::External (strip_count = 1)",
            ));
        }
        let read_deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let mut budget = ReadBudget::new(timeout_ms);
        loop {
            self.expire_access_units()?;
            let wait_ms = if timeout_ms == 0 {
                0
            } else {
                read_deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .clamp(1, u128::from(u32::MAX)) as u32
            };
            if let Some(raw) = self.next_raw_strip(wait_ms, true, &mut budget)? {
                let RawStrip { strip, received_at } = raw;
                self.pending_raw[strip.frame_id as usize % WINDOW] = None;
                self.expire_before(strip.frame_id);
                if !self.codec.is_inter_coded() {
                    self.send_feedback(strip.frame_id)?;
                }
                return Ok(Some(ReceivedAccessUnit {
                    frame_id: strip.frame_id,
                    pts_90khz: strip.pts_90khz,
                    is_idr: strip.is_idr,
                    repaired: strip.repaired,
                    payload: strip.into_payload(),
                    received_at,
                }));
            }
            let expired = self.expire_access_units()?;
            if Instant::now() >= read_deadline && (timeout_ms != 0 || !expired) {
                return Ok(None);
            }
        }
    }

    /// Returns an access unit's owned payload allocation to the receive pool.
    /// Call after the application has finished borrowing the payload.
    pub fn recycle_access_unit(&mut self, unit: ReceivedAccessUnit) {
        self.media_rx.recycle_strip_buffer(unit.payload);
    }

    /// Returns the access-unit allocation to the receive pool and, for an
    /// inter-coded stream, reports the decode outcome before the next receive.
    ///
    /// # Errors
    /// Propagates decode-report validation and feedback send errors. The
    /// allocation is returned to the pool even when the report fails.
    pub fn finish_access_unit(&mut self, unit: ReceivedAccessUnit, decoded: bool) -> Result<()> {
        let id = unit.frame_id;
        self.recycle_access_unit(unit);
        if self.codec.is_inter_coded() {
            self.report_decode(id, 0, decoded)?;
        }
        Ok(())
    }

    fn expire_access_units(&mut self) -> Result<bool> {
        let mut expired = false;
        while let Some(frame) = self.oldest_pending() {
            if Instant::now() < frame.deadline
                || self
                    .prefetched
                    .as_ref()
                    .is_some_and(|raw| raw.strip.frame_id == frame.frame_id)
            {
                break;
            }
            let id = frame.frame_id;
            self.pending_raw[id as usize % WINDOW] = None;
            self.live.expired_frames += 1;
            self.expire_before(id.wrapping_add(1));
            self.send_feedback(id)?;
            expired = true;
        }
        Ok(expired)
    }

    fn tick_session(&mut self, now: Instant) -> Result<()> {
        self.next_control_tick = now + CONTROL_TICK_INTERVAL;
        let mut rng = OsRandom;
        match self
            .session
            .tick(&mut rng, clock::monotonic_ns(), &mut self.reply_buf)
        {
            Ok(n) if n > 0 => {
                let _ = self.sock.send(self.peer_addr, &self.reply_buf[..n]);
            }
            Ok(_) => {}
            Err(prism::types::Error::Status(Status::P3Timeout)) => {
                self.closed = true;
                return Err(SdkError::Closed);
            }
            Err(error) => return Err(error.into()),
        }
        self.refresh_tally(now, false)
    }

    // Authenticated confirmation changes both the session and the packet
    // assembler. Never mix pending strips across the boundary.
    fn sync_media_session(&mut self) -> Result<()> {
        let sid = self.session.media()?.session_id();
        if sid == self.media_rx.cfg().session_id {
            return Ok(());
        }
        let agreed = self.session.agreed()?;
        if agreed != self.negotiated {
            self.closed = true;
            return Err(SdkError::Protocol(Status::P3Negotiation));
        }
        self.live_control.switch_session(sid);
        self.media_rx.confirm_rekey(sid);
        self.live.rekeys += 1;
        if self.audio_rx.is_some() {
            self.audio_rx = Some(audio::AudioReceiver::with_reordering(sid, true, 65_536)?);
        }
        self.sounds.clear();
        self.prefetched = None;
        self.fb_seq = 0;
        self.last_stale_fb = None;
        self.pending_raw = std::array::from_fn(|_| None);
        self.highest_frame = None;
        self.watermark = None;
        self.previous_frame = None;
        self.refresh_tally(Instant::now(), true)
    }

    fn next_raw_strip(
        &mut self,
        timeout_ms: u32,
        assemble: bool,
        budget: &mut ReadBudget,
    ) -> Result<Option<RawStrip>> {
        if self.closed {
            return Err(SdkError::Closed);
        }

        if let Some(raw) = self.prefetched.take() {
            if !assemble && !self.codec.is_inter_coded() && raw.strip.last_strip {
                self.send_feedback(raw.strip.frame_id)?;
            }
            return Ok(Some(raw));
        }
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let mut polled = false;
        loop {
            let now = Instant::now();
            let display_wait = if assemble {
                self.oldest_pending().map(|frame| frame.deadline)
            } else {
                None
            };
            if display_wait.is_some_and(|deadline| now >= deadline) {
                return Ok(None);
            }
            // After a pause in polling, give queued media a chance to record
            // activity before a timer can declare the session silent.
            if polled && now >= self.next_control_tick {
                self.tick_session(now)?;
            }
            let deadline = display_wait.map_or(deadline, |display| display.min(deadline));
            let wait_ms = if timeout_ms == 0 {
                0
            } else {
                match deadline.checked_duration_since(now) {
                    Some(rem) => u32::try_from(rem.as_millis().clamp(1, 50)).unwrap_or(50),
                    // An elapsed deadline still gets one final poll.
                    None if !polled => 0,
                    None => return Ok(None),
                }
            };
            if !budget.take() {
                return Ok(None);
            }
            polled = true;
            if self.first_media.is_none() && self.rx_batch.peek().is_none() {
                self.sock.fill_batch(&mut self.rx_batch, wait_ms)?;
            }
            if matches!(
                self.rx_batch.peek(),
                Some(udp::RecvOutcome::Datagram { .. })
            ) && display_wait.is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Ok(None);
            }
            let first = self.first_media.take();
            let packet = if let Some(packet) = first.as_deref() {
                packet
            } else {
                match self.rx_batch.pop() {
                    Some((udp::RecvOutcome::Datagram { from, .. }, packet))
                        if from == self.peer_addr =>
                    {
                        packet
                    }
                    Some((
                        udp::RecvOutcome::Datagram { .. } | udp::RecvOutcome::Empty { .. },
                        _,
                    )) => {
                        continue;
                    }
                    Some((udp::RecvOutcome::Truncated { from, .. }, _))
                        if from != self.peer_addr =>
                    {
                        continue;
                    }
                    Some((udp::RecvOutcome::Truncated { full_len, .. }, _)) => {
                        return Err(SdkError::TruncatedDatagram { full_len });
                    }
                    None | Some((udp::RecvOutcome::Timeout, _)) => {
                        self.tick_session(Instant::now())?;
                        if timeout_ms == 0 {
                            return Ok(None);
                        }
                        continue;
                    }
                }
            };
            self.stats.datagrams_received += 1;
            if packet.len() < media_wire::HEADER_SIZE || &packet[..2] != b"P2" {
                continue;
            }
            let msg_type = (packet[2] >> 4) & 0x0F;
            let now_ns = clock::monotonic_ns();

            if msg_type == MsgType::HELLO.0 {
                let Some(admission) = &self.admission else {
                    if self.session.state() == session::State::Rekeying {
                        let n = match packet.get(4).copied() {
                            Some(t) if t == protocol::HsType::HelloRetry as u8 => self
                                .session
                                .on_hello_retry(packet, now_ns, &mut self.reply_buf)?,
                            Some(t) if t == protocol::HsType::HelloResp as u8 => self
                                .session
                                .on_hello_resp(packet, now_ns, &mut self.reply_buf)?,
                            _ => continue,
                        };
                        self.sock.send(self.peer_addr, &self.reply_buf[..n])?;
                        self.sync_media_session()?;
                    }
                    continue;
                };
                match self.session.on_hello_init(
                    &mut OsRandom,
                    packet,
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
            if msg_type == MsgType::CONTROL.0 {
                self.stats.control_received += 1;
                match self.live_control.on_packet(
                    &mut self.session,
                    packet,
                    now_ns,
                    &mut self.reply_buf,
                ) {
                    Ok(rlen) => {
                        if rlen > 0 {
                            let _ = self.sock.send(self.peer_addr, &self.reply_buf[..rlen]);
                        }
                        if matches!(
                            self.session.state(),
                            session::State::Closing | session::State::Idle
                        ) {
                            self.closed = true;
                            return Err(SdkError::Closed);
                        }
                        self.sync_media_session()?;
                    }
                    Err(_) => {
                        self.stats.control_rejected += 1;
                    }
                }
                continue;
            }

            // A new authenticated data packet can confirm a lost handshake ACK.
            let saved;
            let packet = if packet[4..8] == self.media_rx.cfg().session_id.to_be_bytes() {
                packet
            } else {
                if control::on_media(&mut self.session, packet, now_ns).is_err() {
                    continue;
                }
                saved = packet.to_vec();
                self.sync_media_session()?;
                saved.as_slice()
            };
            let ks = self.session.media()?;
            if msg_type == MsgType::AUDIO.0 {
                if let Some(audio) = &mut self.audio_rx {
                    let previous = audio.stats().lost_frames;
                    let mut matched = false;
                    if let Some(frame) = audio.ingest(packet, Some(ks), now_ns)? {
                        let ready = Instant::now();
                        let frame = AudioFrame {
                            pts_90khz: frame.pts,
                            codec: protocol::AudioCodec::try_from(frame.codec)?,
                            data: frame.data.to_vec(),
                        };
                        matched = budget.audio.is_some_and(|(pts, tolerance)| {
                            frame_diff(frame.pts_90khz, pts).unsigned_abs() <= u32::from(tolerance)
                        });
                        self.live.audio_drops +=
                            u64::from(queue_audio(&mut self.sounds, frame, ready));
                        self.session.note_activity(now_ns, true)?;
                    }
                    self.live.audio_drops += audio.stats().lost_frames - previous;
                    if matched {
                        return Ok(None);
                    }
                }
                continue;
            }
            let ready = match self.media_rx.ingest_owned(packet, Some(ks), now_ns) {
                Ok(media_rx::IngestOutcome::Accepted { header, strip }) => {
                    let ready = strip.map(|strip| RawStrip {
                        strip,
                        received_at: Instant::now(),
                    });
                    let _ = self.session.note_activity(now_ns, true);
                    if assemble {
                        self.observe_frame(header.frame_id, header.pts_90khz);
                    }
                    ready
                }
                Ok(media_rx::IngestOutcome::Stale(header)) => {
                    let _ = self.session.note_activity(now_ns, true);
                    if assemble {
                        self.observe_frame(header.frame_id, header.pts_90khz);
                    }
                    let should_notify = self
                        .last_stale_fb
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(16));
                    if should_notify {
                        self.last_stale_fb = Some(Instant::now());
                        let _ = self.send_feedback(header.frame_id);
                    }
                    continue;
                }
                Err(prism::types::Error::Status(Status::P2Old | Status::P2Dup)) => {
                    let _ = self.session.note_activity(now_ns, true);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };

            if let Some(raw) = ready {
                if raw.received_at >= self.next_control_tick
                    && let Err(error) = self.tick_session(raw.received_at)
                {
                    self.media_rx.recycle_strip(raw.strip);
                    return Err(error);
                }
                if !assemble && !self.codec.is_inter_coded() && raw.strip.last_strip {
                    let _ = self.send_feedback(raw.strip.frame_id);
                }
                return Ok(Some(raw));
            }
        }
    }

    fn decode_raw_strip(
        layout: protocol::GeometryId,
        width: u16,
        raw: &RawStrip,
        decode: impl FnOnce(geometry::StripGeom) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)>,
    ) -> Result<DecodedStrip> {
        let dec_t0 = Instant::now();
        let g = geometry::strip_geom(layout, raw.strip.strip_id)?;
        let planes = decode(g)?;
        let decode_ns = u64::try_from(dec_t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        Ok(DecodedStrip {
            frame_id: raw.strip.frame_id,
            pts_90khz: raw.strip.pts_90khz,
            strip_id: raw.strip.strip_id,
            is_idr: raw.strip.is_idr,
            repaired: raw.strip.repaired,
            last_strip: raw.strip.last_strip,
            width,
            height: g.height,
            y: planes.0,
            u: planes.1,
            v: planes.2,
            decode_ns,
        })
    }

    /// Receives and decodes the next completed strip within `timeout_ms`.
    /// Returns `Ok(None)` on timeout. A zero timeout polls up to 256 datagrams.
    ///
    /// # Errors
    /// Returns [`SdkError::Closed`] after peer close, or protocol/codec/socket errors.
    pub fn recv_strip(&mut self, timeout_ms: u32) -> Result<Option<DecodedStrip>> {
        if self.codec.strip_count() != 1 && self.format.pixel_format == PixelFormat::Nv12 {
            return Err(SdkError::InvalidConfig(
                "use Receiver::recv_frame_buffer for NV12",
            ));
        }
        let Some(raw) = self.next_raw_strip(timeout_ms, false, &mut ReadBudget::new(timeout_ms))?
        else {
            return Ok(None);
        };
        let width = self.format.width;
        let result = Self::decode_raw_strip(self.codec.geometry_id(), width, &raw, |geom| {
            self.codec
                .decode_strip(raw.strip.strip_id, geom, width, raw.strip.data())
        });
        if self.codec.is_inter_coded() {
            self.media_rx
                .report_decode(raw.strip.frame_id, raw.strip.strip_id, result.is_ok())?;
            if result.is_err() || raw.strip.last_strip {
                self.send_feedback(raw.strip.frame_id)?;
            }
        }
        self.media_rx.recycle_strip(raw.strip);
        result.map(Some)
    }

    /// Bounds assembly time from the first authenticated packet of each new
    /// picture. Incomplete pictures are dropped. Decode time is separate.
    ///
    /// # Errors
    /// Rejects zero and budgets over two seconds.
    pub fn set_live_deadline(&mut self, budget: Duration) -> Result<()> {
        if budget.is_zero() || budget > MAX_DISPLAY_BUDGET {
            return Err(SdkError::InvalidConfig("invalid live deadline"));
        }
        self.set_frame_policy(FramePolicy::DropIncomplete, budget);
        self.fixed_deadline = true;
        Ok(())
    }

    #[must_use]
    pub const fn live_stats(&self) -> LiveStats {
        self.live
    }

    /// Supplies one owned buffer for the next new packed picture. A later
    /// submission replaces the spare. Already pending pictures keep their storage.
    ///
    /// # Errors
    /// Rejects a format mismatch or an externally encoded stream.
    pub fn recycle_frame_buffer(&mut self, buffer: FrameBuffer) -> Result<()> {
        if self.codec.strip_count() == 1 || buffer.format() != self.format {
            return Err(SdkError::InvalidConfig("receiver buffer format mismatch"));
        }
        self.spare = Some(buffer);
        Ok(())
    }

    /// Sets the display budget from first authenticated packet arrival for
    /// both access units and pictures, and the policy for missing picture regions.
    /// The default budget is 100 ms. Existing deadlines retain their budget.
    pub fn set_frame_policy(&mut self, policy: FramePolicy, display_budget: Duration) {
        self.fixed_deadline = false;
        self.frame_policy = policy;
        self.display_budget = display_budget;
        if policy == FramePolicy::DropIncomplete {
            self.previous_frame = None;
        }
    }

    /// Discards frames older than `min_wanted_frame` using protocol frame ordering.
    /// Lower watermarks are ignored. This also expires partial media and decode state.
    pub fn expire_before(&mut self, min_wanted_frame: u32) {
        if self
            .watermark
            .is_some_and(|old| frame_diff(min_wanted_frame, old) <= 0)
        {
            return;
        }
        self.watermark = Some(min_wanted_frame);
        self.media_rx.expire(min_wanted_frame);
        if let Some(raw) = self
            .prefetched
            .take_if(|raw| frame_diff(raw.strip.frame_id, min_wanted_frame) < 0)
        {
            self.media_rx.recycle_strip(raw.strip);
        }
        for index in 0..WINDOW {
            if self.pending_raw[index]
                .as_ref()
                .is_some_and(|frame| frame_diff(frame.frame_id, min_wanted_frame) < 0)
            {
                let frame = self.pending_raw[index].take().unwrap();
                self.live.evicted_frames += 1;
                self.recycle_pending(frame);
            }
        }
    }

    // An expired picture must not hold up the next one. Reclaim storage
    // already returned by workers and detach jobs still in flight.
    fn recycle_pending(&mut self, frame: PendingRawFrame) {
        for raw in frame.strips {
            self.media_rx.recycle_strip(raw.strip);
        }
        #[cfg(feature = "jpegxs")]
        for task in frame.decoding {
            if let Ok((raw, result)) = task.try_recv() {
                self.media_rx.recycle_strip(raw.strip);
                if let Ok(strip) = result {
                    self.planes[usize::from(strip.strip_id)] = [strip.y, strip.u, strip.v];
                }
            }
        }
        // Preserve an explicitly supplied spare. All regions of a reused
        // picture are decoded or restored from the last displayed picture.
        if self.spare.is_none()
            && let Some(DecodedPicture {
                picture: Picture::Packed(buffer),
                ..
            }) = frame.decoded
        {
            self.spare = Some(buffer);
        }
    }

    fn observe_frame(&mut self, frame_id: u32, pts_90khz: u32) {
        if self
            .highest_frame
            .is_none_or(|highest| frame_diff(frame_id, highest) > 0)
        {
            self.highest_frame = Some(frame_id);
            // Match the media layer's receive window. Avoid advancing an initial
            // watermark ahead of a caller-supplied expiry.
            self.expire_before(frame_id.wrapping_sub((WINDOW - 1) as u32));
        }
        let slot = &mut self.pending_raw[frame_id as usize % WINDOW];
        if slot.is_none() {
            let now = Instant::now();
            *slot = Some(PendingRawFrame {
                frame_id,
                pts_90khz,
                strips: Vec::new(),
                #[cfg(feature = "jpegxs")]
                decoding: Vec::new(),
                decoded: None,
                deadline: now
                    .checked_add(self.display_budget)
                    .unwrap_or_else(|| now + Duration::from_secs(u64::from(u32::MAX))),
                first_strip_at: None,
                budget: self.display_budget,
                fixed: self.fixed_deadline,
            });
        }
    }

    fn oldest_pending(&self) -> Option<&PendingRawFrame> {
        self.pending_raw.iter().flatten().reduce(|a, b| {
            if frame_diff(a.frame_id, b.frame_id) <= 0 {
                a
            } else {
                b
            }
        })
    }

    /// Returns the next displayable picture. A read timeout leaves partial
    /// pictures in the receive window until their display deadline.
    /// A zero timeout processes up to 256 queued datagrams without waiting
    /// for more input. Repeat the poll to continue an incomplete picture.
    ///
    /// # Errors
    /// Propagates socket, protocol, or codec errors.
    pub fn recv_frame(&mut self, timeout_ms: u32) -> Result<Option<ReceivedFrame>> {
        if self.codec.strip_count() != 1 && self.format.pixel_format == PixelFormat::Nv12 {
            return Err(SdkError::InvalidConfig(
                "use Receiver::recv_frame_buffer for NV12",
            ));
        }
        self.packed_output = false;
        self.recv_picture(timeout_ms)?
            .map(|received| {
                received.map_buffer(|picture| match picture {
                    Picture::Planar(frame) => Ok(frame),
                    Picture::Packed(f) => VideoFrame::from_tight_i422(
                        self.format.width,
                        self.format.height,
                        f.as_bytes(),
                        f.pts_90khz(),
                    ),
                })
            })
            .transpose()
    }

    /// Returns the next displayable picture in the negotiated tightly packed
    /// format with PTS and strip completeness. Color metadata uses local
    /// BT.709 limited-range defaults. Timeout and display policy match [`Self::recv_frame`].
    ///
    /// # Errors
    /// Propagates socket, protocol, or codec errors. External access-unit
    /// sessions must use [`Self::recv_access_unit`].
    pub fn recv_frame_buffer(&mut self, timeout_ms: u32) -> Result<Option<ReceivedFrameBuffer>> {
        self.packed_output = true;
        self.recv_picture(timeout_ms)?
            .map(|received| {
                received.map_buffer(|picture| match picture {
                    Picture::Packed(frame) => Ok(frame),
                    Picture::Planar(frame) => {
                        FrameBuffer::new(self.format, frame.pts_90khz, frame.to_tight_i422())
                    }
                })
            })
            .transpose()
    }

    fn recv_picture(&mut self, timeout_ms: u32) -> Result<Option<ReceivedFrame<Picture>>> {
        let strip_count = self.codec.strip_count();
        if strip_count == 1 {
            return Err(SdkError::InvalidConfig(
                "use Receiver::recv_access_unit for CodecKind::External (strip_count = 1)",
            ));
        }
        let read_deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let mut budget = ReadBudget::new(timeout_ms);
        let mut polled = false;
        loop {
            if let Some(frame) = self.oldest_pending() {
                let count = frame.strip_count();
                let complete = count == usize::from(strip_count);
                if complete || Instant::now() >= frame.deadline {
                    let id = frame.frame_id;
                    let frame = self.pending_raw[id as usize % WINDOW].take().unwrap();
                    if !complete {
                        self.live.expired_frames += 1;
                    }
                    let displayed = if complete
                        || self.frame_policy == FramePolicy::HoldPrevious
                            && self.previous_frame.is_some()
                            && count != 0
                    {
                        self.finish_pending_raw(frame).map(Some)
                    } else {
                        self.recycle_pending(frame);
                        Ok(None)
                    };
                    self.expire_before(id.wrapping_add(1));
                    self.send_feedback(id)?;
                    if let Some(frame) = displayed? {
                        return Ok(Some(frame));
                    }
                    continue;
                }
            }
            let now = Instant::now();
            if polled && timeout_ms != 0 && now >= read_deadline {
                return Ok(None);
            }
            let wait_ms = if timeout_ms == 0 {
                0
            } else {
                read_deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .clamp(1, 50) as u32
            };
            polled = true;
            if let Some(raw) = self.next_raw_strip(wait_ms, true, &mut budget)? {
                let index = raw.strip.frame_id as usize % WINDOW;
                let frame = self.pending_raw[index].as_mut().unwrap();
                if raw.strip.strip_id == 0 {
                    frame.first_strip_at = Some(raw.received_at);
                }
                // A picture still arriving is not late: keep its deadline one
                // display budget ahead of the newest strip, so a slow codec or a
                // sender burst cannot expire it mid-assembly. The budget grows
                // (bounded) with each strip so a loaded CPU cannot outrun a fixed
                // deadline, while a stalled picture still expires on schedule.
                if !frame.fixed {
                    let span = raw
                        .received_at
                        .saturating_duration_since(frame.first_strip_at.unwrap_or(raw.received_at));
                    frame.budget = frame
                        .budget
                        .max(frame.budget.saturating_add(span / 2))
                        .min(MAX_DISPLAY_BUDGET);
                    frame.deadline =
                        raw.received_at
                            .checked_add(frame.budget)
                            .unwrap_or_else(|| {
                                raw.received_at + Duration::from_secs(u64::from(u32::MAX))
                            });
                }
                #[cfg(feature = "jpegxs")]
                if let Some(pool) = &self.workers {
                    // Only JPEG XS requests a parallel decoder pool.
                    debug_assert_eq!(self.codec.profile(), CodecProfile::JpegXs422);
                    let layout = self.codec.geometry_id();
                    let planes = std::mem::take(&mut self.planes[usize::from(raw.strip.strip_id)]);
                    let width = self.format.width;
                    let (tx, rx) = mpsc::sync_channel(1);
                    pool.submit(move || {
                        let decoded = Self::decode_raw_strip(layout, width, &raw, |geom| {
                            crate::JpegXsCodec::decode_reusing(
                                geom,
                                width,
                                raw.strip.data(),
                                planes,
                            )
                        });
                        let _ = tx.send((raw, decoded));
                    })?;
                    frame.decoding.push(rx);
                    if frame.decoding.len() > 1 {
                        let mut picture = self.pending_raw[index].take().unwrap();
                        self.collect_parallel(&mut picture, false)?;
                        self.pending_raw[index] = Some(picture);
                    }
                    continue;
                }
                if matches!(
                    self.codec.profile(),
                    CodecProfile::Lossless | CodecProfile::JpegXs422
                ) {
                    let decoded = frame.decoded.take();
                    let pts = frame.pts_90khz;
                    let decoded = self.decode_arriving_strip(decoded, raw.strip, pts)?;
                    self.pending_raw[index].as_mut().unwrap().decoded = Some(decoded);
                } else {
                    frame.strips.push(raw);
                }
            } else if timeout_ms == 0
                && self
                    .oldest_pending()
                    .is_none_or(|frame| Instant::now() < frame.deadline)
            {
                return Ok(None);
            }
        }
    }

    // Merge finished strips between arrivals. A slow first job must
    // not block other ready strips or packet intake. Only wait once the
    // whole picture has arrived, or when presenting held regions.
    #[cfg(feature = "jpegxs")]
    fn collect_parallel(&mut self, frame: &mut PendingRawFrame, wait: bool) -> Result<()> {
        let mut i = 0;
        while i < frame.decoding.len() {
            let (raw, result) = if wait {
                frame.decoding[i]
                    .recv()
                    .map_err(|_| SdkError::Codec("decoder worker stopped".into()))?
            } else if let Ok(completed) = frame.decoding[i].try_recv() {
                completed
            } else {
                i += 1;
                continue;
            };
            frame.decoding.swap_remove(i);
            let id = raw.strip.strip_id;
            let repaired = raw.strip.repaired;
            self.media_rx.recycle_strip(raw.strip);
            if frame.decoded.is_none() {
                frame.decoded = Some(DecodedPicture::new(self.blank_picture(frame.pts_90khz)?));
            }
            let decoded = frame.decoded.as_mut().unwrap();
            match result {
                Ok(strip) => {
                    let (_, dst) = decoded.picture.i422_mut(self.codec.geometry_id(), id)?;
                    dst.y.copy_from_slice(&strip.y);
                    dst.u.copy_from_slice(&strip.u);
                    dst.v.copy_from_slice(&strip.v);
                    self.planes[usize::from(id)] = [strip.y, strip.u, strip.v];
                    decoded.decode_ns = decoded.decode_ns.saturating_add(strip.decode_ns);
                }
                Err(error) => {
                    decoded.error.get_or_insert(error);
                }
            }
            decoded.completed_mask |= 1 << id;
            decoded.repaired_strips += u8::from(repaired);
        }
        Ok(())
    }

    fn decode_arriving_strip(
        &mut self,
        decoded: Option<DecodedPicture>,
        strip: media_rx::OwnedStrip,
        pts: u32,
    ) -> Result<DecodedPicture> {
        let mut decoded = match decoded {
            Some(decoded) => decoded,
            None => DecodedPicture::new(self.blank_picture(pts)?),
        };
        let started = Instant::now();
        let id = strip.strip_id;
        let result = self.decode_into_picture(&strip, &mut decoded.picture);
        decoded.decode_ns = decoded
            .decode_ns
            .saturating_add(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX));
        if let Err(error) = result {
            decoded.error.get_or_insert(error);
        }
        decoded.completed_mask |= 1 << id;
        decoded.repaired_strips += u8::from(strip.repaired);
        self.media_rx.recycle_strip(strip);
        Ok(decoded)
    }

    fn blank_picture(&mut self, pts: u32) -> Result<Picture> {
        if self.format.pixel_format == PixelFormat::Nv12 || self.packed_output {
            if let Some(mut buffer) = self.spare.take() {
                buffer.set_pts_90khz(pts);
                self.live.pool_hits += 1;
                return Ok(Picture::Packed(buffer));
            }
            FrameBuffer::blank(self.format, pts).map(Picture::Packed)
        } else {
            VideoFrame::blank(self.format.width, self.format.height, pts).map(Picture::Planar)
        }
    }

    fn decode_into_picture(
        &mut self,
        strip: &media_rx::OwnedStrip,
        picture: &mut Picture,
    ) -> Result<()> {
        if self.format.pixel_format == PixelFormat::I422 {
            let (geom, output) = picture.i422_mut(self.codec.geometry_id(), strip.strip_id)?;
            self.codec.decode_into(
                strip.strip_id,
                geom,
                strip.data(),
                output,
                &mut self.codec_scratch,
            )
        } else {
            let Picture::Packed(frame) = picture else {
                return Err(SdkError::InvalidConfig("invalid NV12 output"));
            };
            let (y_rows, uv_rows) = nv12_strip_ranges(strip.strip_id)?;
            let (y, uv) = frame.planes_mut();
            lossless::decode_lossless_nv12(
                strip.strip_id,
                strip.data(),
                &mut y[y_rows],
                &mut uv[uv_rows],
                &mut self.nv12_scratch,
            )
            .map_err(SdkError::from)
        }
    }

    fn finish_pending_raw(&mut self, mut p: PendingRawFrame) -> Result<ReceivedFrame<Picture>> {
        #[cfg(feature = "jpegxs")]
        self.collect_parallel(&mut p, true)?;
        if let Some(decoded) = p.decoded.take() {
            return self.finish_decoded_picture(&p, decoded);
        }
        let expected_strips = self.codec.strip_count();
        let mut frame = match &self.previous_frame {
            Some(previous) if p.strip_count() != usize::from(expected_strips) => previous.clone(),
            _ => self.blank_picture(p.pts_90khz)?,
        };
        match &mut frame {
            Picture::Planar(frame) => frame.pts_90khz = p.pts_90khz,
            Picture::Packed(frame) => frame.set_pts_90khz(p.pts_90khz),
        }

        let mut completed_mask = 0u64;
        let mut repaired_strips = 0;
        let mut decode_ns = 0;
        if !p.strips.is_empty() {
            let dec_t0 = Instant::now();
            let mut failure = None;
            for raw in p.strips.drain(..) {
                let decoded = self.decode_into_picture(&raw.strip, &mut frame);
                if let Err(error) = decoded {
                    failure.get_or_insert(error);
                } else {
                    completed_mask |= 1u64 << raw.strip.strip_id;
                    repaired_strips += u8::from(raw.strip.repaired);
                }
                self.media_rx.recycle_strip(raw.strip);
            }
            if let Some(error) = failure {
                return Err(error);
            }
            decode_ns = u64::try_from(dec_t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
        }
        let completed_strips = completed_mask.count_ones() as u8;
        if self.frame_policy == FramePolicy::HoldPrevious {
            self.previous_frame = Some(frame.clone());
        }
        Ok(ReceivedFrame {
            frame_id: p.frame_id,
            pts_90khz: p.pts_90khz,
            frame,
            completed_mask,
            repaired_strips,
            completed_strips,
            expected_strips,
            total_decode_ns: decode_ns,
            first_strip_at: p.first_strip_at,
        })
    }

    fn finish_decoded_picture(
        &mut self,
        pending: &PendingRawFrame,
        decoded: DecodedPicture,
    ) -> Result<ReceivedFrame<Picture>> {
        let DecodedPicture {
            mut picture,
            completed_mask,
            repaired_strips,
            decode_ns,
            error,
        } = decoded;
        if let Some(error) = error {
            return Err(error);
        }
        let expected_strips = self.codec.strip_count();
        let completed_strips = completed_mask.count_ones() as u8;
        if self.frame_policy == FramePolicy::HoldPrevious {
            if completed_strips != expected_strips
                && let Some(previous) = &self.previous_frame
            {
                for id in 0..expected_strips {
                    if completed_mask & (1 << id) != 0 {
                        continue;
                    }
                    if self.format.pixel_format == PixelFormat::I422 {
                        let (g, dst) = picture.i422_mut(self.codec.geometry_id(), id)?;
                        let (y, u, v) = previous.i422_planes();
                        let start = usize::from(g.row_start) * usize::from(self.format.width);
                        let end = usize::from(g.row_end) * usize::from(self.format.width);
                        dst.y.copy_from_slice(&y[start..end]);
                        dst.u.copy_from_slice(&u[start / 2..end / 2]);
                        dst.v.copy_from_slice(&v[start / 2..end / 2]);
                    } else if let (Picture::Packed(frame), Picture::Packed(old)) =
                        (&mut picture, previous)
                    {
                        let (yr, uvr) = nv12_strip_ranges(id)?;
                        let (y, uv) = frame.planes_mut();
                        let (oy, ouv) = old.planes();
                        y[yr.clone()].copy_from_slice(&oy[yr]);
                        uv[uvr.clone()].copy_from_slice(&ouv[uvr]);
                    }
                }
            }
            self.previous_frame = Some(picture.clone());
        }
        Ok(ReceivedFrame {
            frame_id: pending.frame_id,
            pts_90khz: pending.pts_90khz,
            frame: picture,
            completed_mask,
            repaired_strips,
            completed_strips,
            expected_strips,
            total_decode_ns: decode_ns,
            first_strip_at: pending.first_strip_at,
        })
    }

    /// Reports the synchronous decode result for an inter-coded access unit
    /// (`AVC_422` / `HEVC_422`) so subsequent predicted frames dispatch cleanly
    /// or trigger `stale_idr_mask` feedback on failure.
    ///
    /// # Errors
    /// Propagates validation errors from `prism-media`, or socket and protocol
    /// errors when sending feedback.
    pub fn report_decode(&mut self, frame_id: u32, strip_id: u8, ok: bool) -> Result<()> {
        self.media_rx.report_decode(frame_id, strip_id, ok)?;
        self.send_feedback(frame_id)
    }

    /// Sends an authenticated `FEEDBACK` or `FEEDBACK_EXT` message for `frame_id`.
    ///
    /// # Errors
    /// Propagates wire sealing or socket errors.
    pub fn send_feedback(&mut self, frame_id: u32) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        let fb = self.media_rx.feedback(frame_id);
        let seq = self.fb_seq;
        self.fb_seq = self.fb_seq.wrapping_add(1);
        let ks = self.session.media()?;
        let n = media_wire::encode_feedback(
            &fb,
            seq,
            protocol::flags::AUTH | protocol::flags::ENCRYPTED,
            self.mtu_width,
            Some(ks),
            &mut self.reply_buf,
        )?;
        self.sock.send(self.peer_addr, &self.reply_buf[..n])?;
        let now_ns = clock::monotonic_ns();
        let _ = self.session.note_activity(now_ns, false);
        self.stats.feedback_sent += 1;
        Ok(())
    }

    /// Closes the receiver session and zeroizes secret material.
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

impl Drop for Receiver {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_playout_orders_wrapped_pts_and_bounds_late_arrivals() {
        let mut sounds = std::collections::VecDeque::new();
        let mut drops = 0;
        for id in [1, 0, -1, -2, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, -3] {
            let frame = AudioFrame {
                pts_90khz: (id * 1500_i32).cast_unsigned(),
                codec: protocol::AudioCodec::Lpcm16,
                data: vec![0, 0],
            };
            drops += u32::from(queue_audio(&mut sounds, frame, Instant::now()));
        }
        assert_eq!(sounds.len(), 16);
        assert_eq!(drops, 2);
        for id in -1..=14 {
            let (frame, _) = sounds.pop_front().unwrap();
            assert_eq!(frame.pts_90khz, (id * 1500_i32).cast_unsigned());
        }
    }

    #[cfg(feature = "jpegxs")]
    #[test]
    fn parallel_picture_counts_ready_and_running_strips_once() {
        let mut picture = PendingRawFrame {
            frame_id: 0,
            pts_90khz: 0,
            strips: Vec::new(),
            decoding: Vec::new(),
            decoded: Some(DecodedPicture {
                picture: Picture::Planar(VideoFrame::blank(2, 2, 0).unwrap()),
                completed_mask: 0b1001,
                repaired_strips: 0,
                decode_ns: 0,
                error: None,
            }),
            first_strip_at: None,
            budget: Duration::from_millis(50),
            deadline: Instant::now(),
            fixed: true,
        };
        let (_tx, rx) = mpsc::sync_channel(1);
        picture.decoding.push(rx);
        assert_eq!(picture.strip_count(), 3);
        picture.decoding.clear();
        picture.decoded.as_mut().unwrap().completed_mask |= 0b10;
        assert_eq!(picture.strip_count(), 3);
    }

    #[test]
    fn nonblocking_budget_is_shared_across_strips() {
        let mut poll = ReadBudget::new(0);
        // Even a frame crossing several receive batches and strips gets
        // a single allowance, including unrelated datagrams.
        for count in [16, 128, 112] {
            for _ in 0..count {
                assert!(poll.take());
            }
        }
        assert!(!poll.take());
        assert!(!poll.take());
        assert!(ReadBudget::new(0).take());
        let mut timed = ReadBudget::new(10);
        assert!((0..512).all(|_| timed.take()));
    }
}
