//! High-level Prism media receiver with P3 handshake, burst FEC recovery, and feedback.

use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use prism::codec::{geometry, lossless};
use prism::media::receiver as media_rx;
use prism::media::sender::{FecMode, max_strip_bytes};
use prism::media::wire as media_wire;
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

struct RawStrip {
    strip: media_rx::OwnedStrip,
    received_at: Instant,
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

struct PendingRawFrame {
    frame_id: u32,
    pts_90khz: u32,
    strips: Vec<RawStrip>,
    decoded: Option<DecodedPicture>,
    deadline: Instant,
    first_strip_at: Option<Instant>,
    /// Display budget that applied when the frame was first seen.
    budget: Duration,
}

impl PendingRawFrame {
    fn strip_count(&self) -> usize {
        self.decoded.as_ref().map_or(self.strips.len(), |decoded| {
            decoded.completed_mask.count_ones() as usize
        })
    }
}

struct DecodedPicture {
    picture: Picture,
    completed_mask: u64,
    repaired_strips: u8,
    decode_ns: u64,
    error: Option<SdkError>,
}

#[derive(Clone)]
enum Picture {
    Planar(VideoFrame),
    Nv12(FrameBuffer),
}

/// Single-thread owned Prism video receiver over UDP.
pub struct Receiver {
    sock: udp::Socket,
    peer_addr: udp::Address,
    session: session::Session,
    media_rx: media_rx::Receiver,
    codec: Arc<dyn VideoCodec>,
    parallel_strips: bool,
    format: VideoFormat,
    mtu_width: u16,
    rx_batch: udp::ReceiveBatch,
    reply_buf: Vec<u8>,
    next_control_tick: Instant,
    fb_seq: u32,
    last_stale_fb: Option<Instant>,
    pending_raw: [Option<PendingRawFrame>; WINDOW],
    watermark: Option<u32>,
    highest_frame: Option<u32>,
    display_budget: Duration,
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
        crate::error::check_handshake_cancelled(cancelled)?;
        let Self { sock, cfg, codec } = self;
        let local_params = cfg.negotiation_params(codec.as_ref(), protocol::Role::Sink);
        let psk = cfg.psk.as_deref().copied();

        let mut rng = OsRandom;
        let mut resp_s = session::Session::new(&session::Config {
            is_initiator: false,
            suite: cfg.suite,
            local_static: cfg.local_identity.into_keypair(),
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
        let peer_addr: Option<udp::Address>;

        loop {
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
                udp::RecvOutcome::Truncated { full_len, .. } => {
                    return Err(SdkError::TruncatedDatagram { full_len });
                }
            };
            let now_ns = clock::monotonic_ns();
            if resp_s.state() != session::State::Established {
                if mlen >= 5 && &buf[..2] == b"P2" && (buf[2] >> 4) == MsgType::HELLO.0 {
                    match resp_s.on_hello_init(
                        &mut rng,
                        &buf[..mlen],
                        &from.peer(),
                        &adm,
                        now_ns,
                        &mut reply,
                    )? {
                        session::HelloInitOutcome::Retry(n)
                        | session::HelloInitOutcome::Resp(n) => {
                            sock.send(from, &reply[..n])?;
                        }
                    }
                } else if mlen >= media_wire::HEADER_SIZE
                    && &buf[..2] == b"P2"
                    && (buf[2] >> 4) == MsgType::CONTROL.0
                {
                    let n =
                        control::on_control(&mut resp_s, &buf[..mlen], now_ns, Some(&mut reply))?;
                    if n > 0 {
                        sock.send(from, &reply[..n])?;
                    }
                    if resp_s.state() == session::State::Established {
                        peer_addr = Some(from);
                        break;
                    }
                } else if resp_s.state() == session::State::Confirming
                    && mlen >= media_wire::HEADER_SIZE
                    && &buf[..2] == b"P2"
                    && control::on_media(&mut resp_s, &buf[..mlen], now_ns).is_ok()
                    && resp_s.state() == session::State::Established
                {
                    peer_addr = Some(from);
                    break;
                }
            }
        }

        let peer_addr = peer_addr.ok_or(SdkError::Handshake("missing peer address"))?;
        let handshake_duration = hs_t0.elapsed();
        let sid = resp_s.media()?.session_id();
        let agreed_mtu = resp_s.agreed().map_or(cfg.mtu_width, |p| p.mtu_width);
        let agreed_caps = resp_s.agreed().map_or(0, |p| p.capabilities);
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
            session: resp_s,
            media_rx: p2rx,
            codec: Arc::from(codec),
            parallel_strips: cfg.codec.parallel_strips(),
            format,
            mtu_width: agreed_mtu,
            rx_batch: udp::ReceiveBatch::new(buf.len())?,
            reply_buf: reply,
            next_control_tick: Instant::now() + CONTROL_TICK_INTERVAL,
            fb_seq: 0,
            last_stale_fb: None,
            pending_raw: std::array::from_fn(|_| None),
            watermark: None,
            highest_frame: None,
            display_budget: Duration::from_millis(100),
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
        Ok(BoundReceiver { sock, cfg, codec })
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
            if let Some(raw) = self.next_raw_strip(wait_ms, true)? {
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
            if Instant::now() < frame.deadline {
                break;
            }
            let id = frame.frame_id;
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
        Ok(())
    }

    fn next_raw_strip(&mut self, timeout_ms: u32, assemble: bool) -> Result<Option<RawStrip>> {
        if self.closed {
            return Err(SdkError::Closed);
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
            polled = true;
            if self.rx_batch.peek().is_none() {
                self.sock.fill_batch(&mut self.rx_batch, wait_ms)?;
            }
            if matches!(
                self.rx_batch.peek(),
                Some(udp::RecvOutcome::Datagram { .. })
            ) && display_wait.is_some_and(|deadline| Instant::now() >= deadline)
            {
                return Ok(None);
            }
            let packet = match self.rx_batch.pop() {
                Some((udp::RecvOutcome::Datagram { .. }, packet)) => packet,
                Some((udp::RecvOutcome::Empty { .. }, _)) => continue,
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
            };
            self.stats.datagrams_received += 1;
            if packet.len() < media_wire::HEADER_SIZE || &packet[..2] != b"P2" {
                continue;
            }
            let msg_type = (packet[2] >> 4) & 0x0F;
            let now_ns = clock::monotonic_ns();

            if msg_type == MsgType::CONTROL.0 {
                self.stats.control_received += 1;
                match control::on_control(
                    &mut self.session,
                    packet,
                    now_ns,
                    Some(&mut self.reply_buf),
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
                    }
                    Err(_) => {
                        self.stats.control_rejected += 1;
                    }
                }
                continue;
            }

            let ks = self.session.media()?;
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
        codec: &dyn VideoCodec,
        width: u16,
        raw: &RawStrip,
    ) -> Result<DecodedStrip> {
        let dec_t0 = Instant::now();
        let g = geometry::strip_geom(codec.geometry_id(), raw.strip.strip_id)?;
        let planes = codec.decode_strip(raw.strip.strip_id, g, width, raw.strip.data())?;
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
    /// Returns `Ok(None)` on timeout.
    ///
    /// # Errors
    /// Returns [`SdkError::Closed`] after peer close, or protocol/codec/socket errors.
    pub fn recv_strip(&mut self, timeout_ms: u32) -> Result<Option<DecodedStrip>> {
        if self.codec.strip_count() != 1 && self.format.pixel_format == PixelFormat::Nv12 {
            return Err(SdkError::InvalidConfig(
                "use Receiver::recv_frame_buffer for NV12",
            ));
        }
        let Some(raw) = self.next_raw_strip(timeout_ms, false)? else {
            return Ok(None);
        };
        let result = Self::decode_raw_strip(self.codec.as_ref(), self.format.width, &raw);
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

    /// Sets the display budget from first authenticated packet arrival for
    /// both access units and pictures, and the policy for missing picture regions.
    /// The default budget is 100 ms. Existing deadlines retain their budget.
    pub fn set_frame_policy(&mut self, policy: FramePolicy, display_budget: Duration) {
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
        for index in 0..WINDOW {
            if self.pending_raw[index]
                .as_ref()
                .is_some_and(|frame| frame_diff(frame.frame_id, min_wanted_frame) < 0)
            {
                let frame = self.pending_raw[index].take().unwrap();
                for raw in frame.strips {
                    self.media_rx.recycle_strip(raw.strip);
                }
            }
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
                decoded: None,
                deadline: now
                    .checked_add(self.display_budget)
                    .unwrap_or_else(|| now + Duration::from_secs(u64::from(u32::MAX))),
                first_strip_at: None,
                budget: self.display_budget,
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
    /// A zero timeout polls queued UDP datagrams without blocking.
    ///
    /// # Errors
    /// Propagates socket, protocol, or codec errors.
    pub fn recv_frame(&mut self, timeout_ms: u32) -> Result<Option<ReceivedFrame>> {
        if self.codec.strip_count() != 1 && self.format.pixel_format == PixelFormat::Nv12 {
            return Err(SdkError::InvalidConfig(
                "use Receiver::recv_frame_buffer for NV12",
            ));
        }
        self.recv_picture(timeout_ms)?
            .map(|received| {
                received.map_buffer(|picture| match picture {
                    Picture::Planar(frame) => Ok(frame),
                    Picture::Nv12(_) => unreachable!("planar format checked before receiving"),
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
        self.recv_picture(timeout_ms)?
            .map(|received| {
                received.map_buffer(|picture| match picture {
                    Picture::Nv12(frame) => Ok(frame),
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
        let mut polled = false;
        loop {
            if let Some(frame) = self.oldest_pending() {
                let count = frame.strip_count();
                let complete = count == usize::from(strip_count);
                if complete || Instant::now() >= frame.deadline {
                    let id = frame.frame_id;
                    let frame = self.pending_raw[id as usize % WINDOW].take().unwrap();
                    let displayed = if complete
                        || self.frame_policy == FramePolicy::HoldPrevious
                            && self.previous_frame.is_some()
                            && count != 0
                    {
                        self.finish_pending_raw(frame).map(Some)
                    } else {
                        for raw in frame.strips {
                            self.media_rx.recycle_strip(raw.strip);
                        }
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
            if let Some(raw) = self.next_raw_strip(wait_ms, true)? {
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
                let span = raw
                    .received_at
                    .saturating_duration_since(frame.first_strip_at.unwrap_or(raw.received_at));
                frame.budget = frame
                    .budget
                    .max(frame.budget.saturating_add(span / 2))
                    .min(MAX_DISPLAY_BUDGET);
                frame.deadline = raw
                    .received_at
                    .checked_add(frame.budget)
                    .unwrap_or_else(|| raw.received_at + Duration::from_secs(u64::from(u32::MAX)));
                if self.codec.profile() == CodecProfile::Lossless {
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

    fn decode_arriving_strip(
        &mut self,
        decoded: Option<DecodedPicture>,
        strip: media_rx::OwnedStrip,
        pts: u32,
    ) -> Result<DecodedPicture> {
        let mut decoded = match decoded {
            Some(decoded) => decoded,
            None => DecodedPicture {
                picture: self.blank_picture(pts)?,
                completed_mask: 0,
                repaired_strips: 0,
                decode_ns: 0,
                error: None,
            },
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

    fn blank_picture(&self, pts: u32) -> Result<Picture> {
        if self.format.pixel_format == PixelFormat::Nv12 {
            FrameBuffer::blank(self.format, pts).map(Picture::Nv12)
        } else {
            VideoFrame::blank(self.format.width, self.format.height, pts).map(Picture::Planar)
        }
    }

    fn decode_into_picture(
        &mut self,
        strip: &media_rx::OwnedStrip,
        picture: &mut Picture,
    ) -> Result<()> {
        match picture {
            Picture::Planar(frame) => {
                let (geom, output) =
                    frame.strip_view_mut(self.codec.geometry_id(), strip.strip_id)?;
                self.codec.decode_into(
                    strip.strip_id,
                    geom,
                    strip.data(),
                    output,
                    &mut self.codec_scratch,
                )
            }
            Picture::Nv12(frame) => {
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
    }

    fn finish_pending_raw(&mut self, mut p: PendingRawFrame) -> Result<ReceivedFrame<Picture>> {
        if let Some(decoded) = p.decoded.take() {
            return self.finish_decoded_picture(&p, decoded);
        }
        let codec = Arc::clone(&self.codec);
        let geom_id = codec.geometry_id();
        let expected_strips = codec.strip_count();
        let mut frame = match &self.previous_frame {
            Some(previous) if p.strips.len() != usize::from(expected_strips) => previous.clone(),
            _ => self.blank_picture(p.pts_90khz)?,
        };
        match &mut frame {
            Picture::Planar(frame) => frame.pts_90khz = p.pts_90khz,
            Picture::Nv12(frame) => frame.set_pts_90khz(p.pts_90khz),
        }

        let mut completed_mask = 0u64;
        let mut repaired_strips = 0;
        let dec_t0 = Instant::now();
        if self.parallel_strips
            && p.strips.len() > 1
            && let Picture::Planar(frame) = &mut frame
        {
            let decoded: Result<Vec<_>> = thread::scope(|scope| {
                let handles: Vec<_> = p
                    .strips
                    .iter()
                    .map(|raw| {
                        let codec = codec.as_ref();
                        let width = self.format.width;
                        scope.spawn(move || Self::decode_raw_strip(codec, width, raw))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| {
                        handle
                            .join()
                            .map_err(|_| SdkError::Codec("decoder thread panicked".to_owned()))?
                    })
                    .collect()
            });
            for raw in p.strips.drain(..) {
                self.media_rx.recycle_strip(raw.strip);
            }
            for strip in decoded? {
                frame.write_strip(geom_id, strip.strip_id, &strip)?;
                completed_mask |= 1u64 << strip.strip_id;
                repaired_strips += u8::from(strip.repaired);
            }
        } else {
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
        }
        let wall_decode_ns = u64::try_from(dec_t0.elapsed().as_nanos()).unwrap_or(u64::MAX);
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
            total_decode_ns: wall_decode_ns,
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
                    match (&mut picture, previous) {
                        (Picture::Planar(frame), Picture::Planar(previous)) => {
                            let geo = self.codec.geometry_id();
                            let (_, dst) = frame.strip_view_mut(geo, id)?;
                            let (_, src) = previous.strip_view(geo, id)?;
                            dst.y.copy_from_slice(src.y);
                            dst.u.copy_from_slice(src.u);
                            dst.v.copy_from_slice(src.v);
                        }
                        (Picture::Nv12(frame), Picture::Nv12(previous)) => {
                            let (y_rows, uv_rows) = nv12_strip_ranges(id)?;
                            let (y, uv) = frame.planes_mut();
                            let (old_y, old_uv) = previous.planes();
                            y[y_rows.clone()].copy_from_slice(&old_y[y_rows]);
                            uv[uv_rows.clone()].copy_from_slice(&old_uv[uv_rows]);
                        }
                        _ => unreachable!("the negotiated picture layout is fixed"),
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
