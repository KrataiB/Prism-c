//! Opt-in, receiver-initiated P3 subscriptions. One listener per pinned viewer
//! and rendition. Keys, feedback, pacing and packetization stay per session.

use crate::{
    AudioCodec, BoundReceiver, CodecProfile, Receiver, Result, SdkError, Sender, StreamConfig,
    VideoCodec,
};
use prism::{
    negotiation::Params,
    protocol::{CtrlType, Role},
    types::frame_diff,
};
use prism_platform::udp;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub(crate) type Admission = Arc<Mutex<prism::admission::Admission>>;
pub(crate) struct Connection {
    pub cfg: StreamConfig,
    pub codec: Box<dyn VideoCodec>,
    pub sock: udp::Socket,
    pub peer_addr: udp::Address,
    pub session: prism::session::Session,
    pub first_media_len: Option<usize>,
    pub live_control: Control,
    pub admission: Option<Admission>,
    pub audio: bool,
    pub handshake_duration: Duration,
    pub buf: Vec<u8>,
    pub reply: Vec<u8>,
}

/// A viewer can be both on the program bus and in preview.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub program: bool,
    pub preview: bool,
}
impl Tally {
    pub(crate) const fn bits(self) -> u8 {
        (self.program as u8) | ((self.preview as u8) << 1)
    }
}

#[derive(Default)]
pub(crate) struct Control {
    session: Option<u32>,
    seq: Option<u32>,
    value: Tally,
    pub metadata: Option<Vec<u8>>,
}
impl Control {
    // A control can itself confirm a replacement session. Reset the old
    // sequence before applying that event and preserve it on subsequent sync.
    pub fn switch_session(&mut self, id: u32) {
        if self.session != Some(id) {
            *self = Self {
                session: Some(id),
                ..Self::default()
            };
        }
    }

    pub fn on_packet(
        &mut self,
        session: &mut prism::session::Session,
        packet: &[u8],
        now_ns: u64,
        reply: &mut [u8],
    ) -> std::result::Result<usize, prism::types::Error> {
        prism::control::on_control_event(session, packet, now_ns, Some(reply), |kind, seq, body| {
            // The callback only sees a complete authenticated P2 header
            // whose session ID matched the current or pending media keys.
            self.switch_session(u32::from_be_bytes(packet[4..8].try_into().unwrap()));
            self.accept(kind, seq, body);
        })
    }

    fn accept(&mut self, kind: CtrlType, seq: u32, body: &[u8]) {
        if self.seq.is_some_and(|last| frame_diff(seq, last) <= 0) {
            return;
        }
        match kind {
            CtrlType::Tally if body.len() == 1 && body[0] <= 3 => {
                self.value = Tally {
                    program: body[0] & 1 != 0,
                    preview: body[0] & 2 != 0,
                };
            }
            CtrlType::Metadata if body.len() <= 252 => self.metadata = Some(body.to_vec()),
            _ => return,
        }
        self.seq = Some(seq);
    }
    pub const fn tally(&self) -> Tally {
        self.value
    }
}

/// One bound source port dedicated to a previously paired viewer.
pub struct BoundSource(BoundReceiver);
impl BoundSource {
    /// # Errors
    /// Returns the socket error if the address is unavailable.
    pub fn local_port(&self) -> Result<u16> {
        self.0.local_port()
    }
    /// Wait for a subscriber. The returned sender belongs to the caller until attached.
    /// # Errors
    /// Propagates handshake, timeout and negotiation errors.
    pub fn accept(self) -> Result<Sender> {
        Sender::from_connection(self.0.establish(None, Role::Source)?)
    }

    /// Accept one subscriber while checking a caller-owned cancellation
    /// flag between handshake polls. Cancellation releases the listener.
    ///
    /// # Errors
    /// As [`Self::accept`], plus a handshake error when interrupted.
    pub fn accept_interruptible(self, cancelled: &std::sync::atomic::AtomicBool) -> Result<Sender> {
        Sender::from_connection(self.0.establish(Some(cancelled), Role::Source)?)
    }
}

/// A client for a main or preview source. The caller owns the receive loop.
pub struct Subscription(Receiver);
impl Subscription {
    /// Select the source at `cfg.peer_addr` with a separately verified public key.
    /// # Errors
    /// Fails if the source does not negotiate live v1 or the requested format.
    pub fn connect(cfg: StreamConfig, audio: bool) -> Result<Self> {
        let c = Sender::initiate(cfg, None, None, audio, Role::Sink)?;
        Receiver::from_connection(c).map(Self)
    }
    /// Connect to a source while checking for cancellation between polls.
    /// Another thread can set the flag when the operator selects another source.
    ///
    /// # Errors
    /// As [`Self::connect`], plus a handshake error when interrupted.
    pub fn connect_interruptible(
        cfg: StreamConfig,
        audio: bool,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Self> {
        let c = Sender::initiate(cfg, None, Some(cancelled), audio, Role::Sink)?;
        Receiver::from_connection(c).map(Self)
    }

    pub fn receiver(&mut self) -> &mut Receiver {
        &mut self.0
    }
    /// Send on changes and refresh periodically. UDP controls are best effort.
    /// # Errors
    /// Reports a closed session or a send failure.
    pub fn set_tally(&mut self, value: Tally) -> Result<()> {
        self.0.tally(value)
    }
    /// Repeat the last successfully sent Tally during receive polling and
    /// immediately after a session change. Disabled by default. Use `None`
    /// to stop refreshing. Call [`Self::set_tally`] on each change.
    ///
    /// # Errors
    /// Rejects intervals shorter than the 50 ms control tick.
    pub fn set_tally_refresh(&mut self, interval: Option<Duration>) -> Result<()> {
        self.0.set_tally_refresh(interval)
    }

    pub fn take_metadata(&mut self) -> Option<Vec<u8>> {
        self.0.metadata()
    }
    /// Keep polling the receiver during key rotation.
    /// # Errors
    /// Propagates session and socket errors.
    pub fn request_rekey(&mut self) -> Result<()> {
        self.0.initiate_rekey()
    }
}

#[derive(Clone)]
enum Item {
    Unit(u64, Arc<[u8]>, u32, bool),
    Audio(AudioCodec, u32, Arc<[u8]>),
    Metadata(Arc<[u8]>),
    #[cfg(feature = "jpegxs")]
    Studio(Arc<crate::sender::StudioPicture>, u32),
}

/// Per-subscriber snapshot. Enqueue success alone does not imply delivery.
#[derive(Clone, Copy, Debug, Default)]
pub struct ViewerStats {
    pub tally: Tally,
    pub needs_idr: bool,
    pub sent: u64,
    pub discarded: u64,
    pub stopped: bool,
    /// The worker stopped on an error other than a normal session close.
    pub failed: bool,
    /// Snapshot of the underlying transport after the last completed send.
    pub transport: crate::SenderStats,
    pub rate: Option<crate::RateRecommendation>,
}
#[derive(Default)]
struct ViewerState {
    snapshot: ViewerStats,
    // The producer may drop a picture while this worker finishes an older
    // IDR. Only a subsequent IDR repairs that particular prediction chain.
    last_gap: Option<u64>,
}

impl ViewerState {
    fn rejected(&mut self, item: &Item) {
        self.snapshot.discarded += 1;
        if let Item::Unit(index, ..) = item {
            self.last_gap = Some(*index);
            self.snapshot.needs_idr = true;
        }
    }

    fn update_refresh(&mut self, requested: bool, sent_idr: Option<u64>) {
        if let (Some(gap), Some(idr)) = (self.last_gap, sent_idr)
            && idr.wrapping_sub(gap).cast_signed() > 0
        {
            self.last_gap = None;
        }
        self.snapshot.needs_idr = requested || self.last_gap.is_some();
    }
}

struct Viewer {
    queue: Option<mpsc::SyncSender<Item>>,
    stats: Arc<Mutex<ViewerState>>,
    progress: Arc<Condvar>,
    worker: Option<thread::JoinHandle<()>>,
    audio: bool,
    max_bytes: usize,
}
impl Drop for Viewer {
    fn drop(&mut self) {
        self.queue.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn serve(
    tx: &mut Sender,
    rx: &mpsc::Receiver<Item>,
    state: &Mutex<ViewerState>,
    progress: &Condvar,
) -> Result<()> {
    let mut expected = None;
    let external = tx.live_format().0.strip_count == 1;
    let mut refresh = external;
    let mut gap = true;
    loop {
        let item = rx.recv_timeout(Duration::from_millis(5));
        tx.poll_feedback()?;
        if tx.is_closed() {
            return Err(SdkError::Closed);
        }
        refresh |= tx.take_idr_requested();
        let mut sent_idr = None;
        let mut sent = 0;
        let mut discarded = 0;
        match item {
            Ok(Item::Unit(index, bytes, pts, idr)) => {
                gap |= expected != Some(index);
                refresh |= gap;
                expected = Some(index.wrapping_add(1));
                if gap && !idr {
                    discarded = 1;
                } else {
                    tx.send_access_unit(&bytes, pts, idr)?;
                    if idr {
                        sent_idr = Some(index);
                        refresh = false;
                        gap = false;
                    }
                    sent = 1;
                }
            }
            Ok(Item::Audio(codec, pts, bytes)) => tx.send_audio(codec, pts, &bytes)?,
            Ok(Item::Metadata(bytes)) => tx.metadata(&bytes)?,
            #[cfg(feature = "jpegxs")]
            Ok(Item::Studio(picture, pts)) => {
                if tx.emit_studio(&picture, pts)? {
                    sent = 1;
                } else {
                    discarded = 1;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // send_access_unit also polls after sending. Expose that feedback
        // before wait_for_sent can wake the producer for its next capture.
        refresh |= tx.take_idr_requested();
        let mut view = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        view.update_refresh(refresh && external, sent_idr);
        let status = &mut view.snapshot;
        status.tally = tx.tally();
        status.sent += sent;
        status.discarded += discarded;
        status.rate = tx.rate_recommendation();
        status.transport = tx.stats();
        drop(view);
        if sent != 0 {
            progress.notify_all();
        }
    }
}

/// Publish one encoded rendition to at most four independent unicast sessions.
/// A separate publisher owns the 360p preview rendition.
#[derive(Default)]
pub struct Publisher {
    viewers: Vec<Viewer>,
    format: Option<Params>,
    index: u64,
    #[cfg(feature = "jpegxs")]
    pool: Option<crate::sender::EncoderPool>,
}
impl Publisher {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Reserve a source port. Supply the intended viewer's pinned key in the config.
    /// # Errors
    /// Propagates validation and UDP bind failures.
    pub fn bind(cfg: StreamConfig, audio: bool) -> Result<BoundSource> {
        if audio {
            Receiver::bind_with_audio(cfg)
        } else {
            Receiver::bind(cfg)
        }
        .map(BoundSource)
    }
    /// Transfer a session to a dedicated worker. Returns its current viewer index.
    /// # Errors
    /// Rejects mismatched renditions, legacy push sessions and a fifth viewer.
    pub fn attach(&mut self, mut tx: Sender) -> Result<usize> {
        let (params, source) = tx.live_format();
        let external = params.strip_count == 1
            && [CodecProfile::Avc422, CodecProfile::Hevc422]
                .iter()
                .any(|p| params.codec_profiles == 1 << (*p as u8));
        let studio = cfg!(feature = "jpegxs")
            && params.codec_profiles == 1 << CodecProfile::JpegXs422 as u8
            && params.strip_count == 9
            && (params.fps_num, params.fps_den) == (60, 1);
        if !source
            || self.viewers.len() >= 4
            || !(external || studio)
            || self.format.is_some_and(|f| {
                (
                    f.width,
                    f.height,
                    f.pixfmt,
                    f.fps_num,
                    f.fps_den,
                    f.codec_profiles,
                    f.strip_count,
                    f.geometry_id,
                ) != (
                    params.width,
                    params.height,
                    params.pixfmt,
                    params.fps_num,
                    params.fps_den,
                    params.codec_profiles,
                    params.strip_count,
                    params.geometry_id,
                )
            })
        {
            return Err(SdkError::InvalidConfig("invalid viewer or rendition"));
        }
        let audio = params.flags & prism::protocol::neg_flag::AUDIO != 0
            && params.capabilities & prism::protocol::capability::AUDIO != 0;
        let max_bytes = tx.max_access_unit_bytes();
        #[cfg(feature = "jpegxs")]
        if studio {
            self.pool.get_or_insert(tx.share_studio_encoder()?);
        }
        let (queue, rx) = mpsc::sync_channel(4);
        let stats = Arc::new(Mutex::new(ViewerState {
            snapshot: ViewerStats {
                needs_idr: external,
                ..ViewerStats::default()
            },
            last_gap: None,
        }));
        let worker_view = Arc::clone(&stats);
        let progress = Arc::new(Condvar::new());
        let worker_progress = Arc::clone(&progress);
        let worker = thread::Builder::new()
            .name("prism-viewer".into())
            .spawn(move || {
                let outcome = serve(&mut tx, &rx, &worker_view, &worker_progress);
                let mut viewer = worker_view
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                viewer.snapshot.stopped = true;
                viewer.snapshot.failed = !matches!(outcome, Ok(()) | Err(SdkError::Closed));
                viewer.snapshot.tally = Tally::default();
                drop(viewer);
                worker_progress.notify_all();
            })
            .map_err(|_| SdkError::Closed)?;
        let id = self.viewers.len();
        self.viewers.push(Viewer {
            queue: Some(queue),
            stats,
            progress,
            worker: Some(worker),
            audio,
            max_bytes,
        });
        self.format = Some(params);
        Ok(id)
    }
    /// Detach and join a worker. Later viewer indices shift down by one.
    pub fn detach(&mut self, index: usize) -> bool {
        if index >= self.viewers.len() {
            return false;
        }
        self.viewers.remove(index);
        if self.viewers.is_empty() {
            self.format = None;
            #[cfg(feature = "jpegxs")]
            {
                self.pool = None;
            }
        }
        true
    }
    pub fn stats(&self) -> impl Iterator<Item = ViewerStats> + '_ {
        self.viewers.iter().map(|v| {
            v.stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .snapshot
        })
    }

    /// Wait until every attached viewer has sent at least `count` pictures
    /// since attachment. A timeout returns false. Zero duration polls once.
    /// This observes local sends only. Avoid blocking a capture loop on it.
    ///
    /// # Errors
    /// Returns [`SdkError::Closed`] if there is no viewer or a worker stopped
    /// before reaching the requested count.
    pub fn wait_for_sent(&self, count: u64, timeout: Duration) -> Result<bool> {
        if self.viewers.is_empty() {
            return Err(SdkError::Closed);
        }
        let start = Instant::now();
        for viewer in &self.viewers {
            let mut state = viewer
                .stats
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while state.snapshot.sent < count {
                if state.snapshot.stopped {
                    return Err(SdkError::Closed);
                }
                let remaining = timeout.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    return Ok(false);
                }
                state = viewer
                    .progress
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
        }
        Ok(true)
    }
    #[must_use]
    pub fn needs_idr(&self) -> bool {
        self.stats().any(|s| !s.stopped && s.needs_idr)
    }
    #[must_use]
    pub fn tally(&self) -> Tally {
        self.stats().fold(Tally::default(), |a, b| Tally {
            program: a.program || b.tally.program,
            preview: a.preview || b.tally.preview,
        })
    }
    fn enqueue(&self, item: &Item) -> usize {
        let mut queued = 0;
        for v in &self.viewers {
            if matches!(item, Item::Audio(..)) && !v.audio {
                continue;
            }
            let fits = !matches!(item,Item::Unit(_,data,_,_) if data.len()>v.max_bytes);
            if fits
                && let Some(tx) = &v.queue
                && tx.try_send(item.clone()).is_ok()
            {
                queued += 1;
            } else {
                v.stats
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .rejected(item);
            }
        }
        queued
    }
    /// Enqueue one complete encoded picture. Returns the number of accepting queues.
    /// # Errors
    /// Rejects empty or oversized units and incompatible publishers.
    pub fn send_access_unit(&mut self, data: Arc<[u8]>, pts: u32, idr: bool) -> Result<usize> {
        if self.format.is_none_or(|p| p.strip_count != 1)
            || data.is_empty()
            || self.viewers.iter().all(|v| data.len() > v.max_bytes)
        {
            return Err(SdkError::InvalidConfig("invalid published access unit"));
        }
        let index = self.index;
        self.index = self.index.wrapping_add(1);
        Ok(self.enqueue(&Item::Unit(index, data, pts, idr)))
    }
    /// # Errors
    /// Rejects empty or oversized audio. Video-only peers are skipped.
    pub fn send_audio(&self, codec: AudioCodec, pts: u32, data: Arc<[u8]>) -> Result<usize> {
        if data.is_empty() || data.len() > 65_536 {
            return Err(SdkError::InvalidConfig("invalid audio length"));
        }
        Ok(self.enqueue(&Item::Audio(codec, pts, data)))
    }
    /// # Errors
    /// Metadata must fit one control even at the minimum MTU.
    pub fn send_metadata(&self, data: &[u8]) -> Result<usize> {
        if data.len() > 252 {
            return Err(SdkError::InvalidConfig("metadata too long"));
        }
        Ok(self.enqueue(&Item::Metadata(Arc::from(data))))
    }
    /// Encode nine independent strips once for every viewer of this rendition.
    /// Each accepting viewer reserves one queue slot for the picture and can
    /// transmit strips as they finish. An encoder failure releases waiting
    /// workers and may leave an incomplete picture at the receiver.
    /// # Errors
    /// Requires a Studio publisher and a valid i422 frame and byte budget.
    #[cfg(feature = "jpegxs")]
    pub fn send_studio(&self, frame: &crate::VideoFrame, size: usize) -> Result<usize> {
        self.send_studio_with_profile(frame, size, crate::StudioProfile::Main)
    }

    /// Publish one 4:2:2 picture using the selected JPEG XS profile for all
    /// viewers. Check receiver support before choosing High. Negotiation
    /// identifies JPEG XS, while the codestream declares the profile.
    /// The byte budget, queue policy and return value match [`Self::send_studio`].
    ///
    /// # Errors
    /// Requires a Studio publisher, a 1920x1080 i422 frame and a budget
    /// of 225,000 to 250,000 bytes. A failed encode can leave a partial frame.
    #[cfg(feature = "jpegxs")]
    pub fn send_studio_with_profile(
        &self,
        frame: &crate::VideoFrame,
        size: usize,
        profile: crate::StudioProfile,
    ) -> Result<usize> {
        let pool = self
            .pool
            .as_ref()
            .filter(|_| self.format.is_some_and(|p| p.strip_count == 9))
            .ok_or(SdkError::InvalidConfig("Studio publisher required"))?;
        crate::sender::shared_studio(pool, frame, size, profile, |picture| {
            self.enqueue(&Item::Studio(picture, frame.pts_90khz))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_queued_keyframe_cannot_acknowledge_a_later_gap() {
        let mut state = ViewerState::default();
        state.rejected(&Item::Unit(u64::MAX - 1, Arc::from([1]), 10, false));
        state.rejected(&Item::Unit(u64::MAX, Arc::from([2]), 20, true));
        assert_eq!(state.snapshot.discarded, 2);
        assert!(state.snapshot.needs_idr);
        state.update_refresh(false, Some(u64::MAX - 2));
        assert!(state.snapshot.needs_idr);
        state.update_refresh(false, None);
        assert!(state.snapshot.needs_idr);
        state.update_refresh(true, Some(0));
        assert!(state.snapshot.needs_idr);
        state.update_refresh(false, Some(1));
        assert!(!state.snapshot.needs_idr);
        state.rejected(&Item::Metadata(Arc::from([3])));
        assert!(!state.snapshot.needs_idr);
        assert_eq!(state.snapshot.discarded, 3);
    }

    #[test]
    fn one_full_queue_does_not_block_another() {
        let mut publisher = Publisher::new();
        let mut queues = Vec::new();
        for _ in 0..2 {
            let (queue, rx) = mpsc::sync_channel(1);
            publisher.viewers.push(Viewer {
                queue: Some(queue),
                stats: Arc::default(),
                progress: Arc::default(),
                worker: None,
                audio: false,
                max_bytes: 64,
            });
            queues.push(rx);
        }
        let unit = Item::Unit(0, Arc::from([1]), 0, true);
        assert_eq!(publisher.enqueue(&unit), 2);
        queues[1].try_recv().unwrap();
        assert_eq!(publisher.enqueue(&unit), 1);
        assert_eq!(publisher.stats().next().unwrap().discarded, 1);
        assert!(publisher.needs_idr());
        assert!(queues[1].try_recv().is_ok());
        assert!(publisher.detach(0));
        assert!(!publisher.needs_idr());
    }

    #[test]
    fn confirming_control_starts_a_fresh_sequence_before_transport_sync() {
        let mut control = Control::default();
        control.switch_session(1);
        control.accept(CtrlType::Tally, 133, &[3]);
        control.accept(CtrlType::Metadata, 134, b"old");
        control.switch_session(2);
        assert_eq!(control.tally(), Tally::default());
        assert_eq!(control.metadata, None);
        control.accept(CtrlType::Metadata, 1, b"new");
        control.switch_session(2);
        assert_eq!(control.metadata.as_deref(), Some(b"new".as_slice()));
    }

    #[test]
    fn stale_or_invalid_control_cannot_overwrite_tally() {
        let mut control = Control::default();
        control.accept(CtrlType::Tally, u32::MAX, &[1]);
        control.accept(CtrlType::Tally, 1, &[2]);
        control.accept(CtrlType::Tally, 0, &[0]);
        control.accept(CtrlType::Tally, 2, &[4]);
        assert_eq!(
            control.tally(),
            Tally {
                program: false,
                preview: true
            }
        );
    }
}
