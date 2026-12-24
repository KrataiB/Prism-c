//! P2.1 receiver state machine (specification 7.8, 9.5).

use prism_core::protocol::{self, CodecProfile, FecHint, MsgType};
use prism_core::types::frame_diff;
use prism_core::{Result, Status};

use super::keys::MediaContext;
use super::wire::{self, Feedback};
use crate::util::{FragBitmap, xor_into};

const RING_FRAMES: usize = protocol::P2_RING_FRAMES as usize;

struct StripSlot {
    active: bool,
    complete: bool,
    repaired: bool,
    has_parity: bool,
    is_idr: bool,
    last_strip: bool,
    frag_count: u16,
    received: u16,
    repaired_frags: u16,
    strip_size: u32,
    seen: FragBitmap<256>,
    data: Vec<u8>,
    parity: Vec<u8>,
    burst_spec: Option<(protocol::BurstGroupSize, bool)>,
    burst_seen: FragBitmap<32>,
    burst_parity: Vec<u8>,
    burst_max_groups: u8,
}

impl StripSlot {
    fn new(max_strip_size: u32, mtu_width: u16, enable_burst_fec: bool) -> Result<Self> {
        let mut data = Vec::new();
        data.try_reserve_exact(max_strip_size as usize)
            .map_err(|_| Status::OutOfMemory)?;
        data.resize(max_strip_size as usize, 0);
        let mut parity = Vec::new();
        parity
            .try_reserve_exact(usize::from(mtu_width))
            .map_err(|_| Status::OutOfMemory)?;
        parity.resize(usize::from(mtu_width), 0);
        let (burst_parity, burst_max_groups) = if enable_burst_fec {
            let max_frags = wire::frag_count(max_strip_size, mtu_width);
            let max_groups = max_frags
                .div_ceil(protocol::BurstGroupSize::G4.count())
                .min(protocol::P2_MAX_BURST_GROUPS as u16) as u8;
            let bytes = usize::from(max_groups)
                .checked_mul(usize::from(mtu_width))
                .ok_or(Status::OutOfMemory)?;
            let mut bp = Vec::new();
            bp.try_reserve_exact(bytes)
                .map_err(|_| Status::OutOfMemory)?;
            bp.resize(bytes, 0);
            (bp, max_groups)
        } else {
            (Vec::new(), 0)
        };
        Ok(Self {
            active: false,
            complete: false,
            repaired: false,
            has_parity: false,
            is_idr: false,
            last_strip: false,
            frag_count: 0,
            received: 0,
            repaired_frags: 0,
            strip_size: 0,
            seen: FragBitmap::new(),
            data,
            parity,
            burst_spec: None,
            burst_seen: FragBitmap::new(),
            burst_parity,
            burst_max_groups,
        })
    }

    fn reset(&mut self) {
        self.active = false;
        self.complete = false;
        self.repaired = false;
        self.has_parity = false;
        self.is_idr = false;
        self.last_strip = false;
        self.frag_count = 0;
        self.received = 0;
        self.repaired_frags = 0;
        self.strip_size = 0;
        self.seen.clear();
        self.burst_spec = None;
        self.burst_seen.clear();
    }
}

fn try_repair_burst_group(
    ss: &mut StripSlot,
    scratch: &mut [u8],
    group_idx: u8,
    group_size: protocol::BurstGroupSize,
    interleaved: bool,
    mtu_width: u16,
) {
    if !ss.burst_seen.get(usize::from(group_idx)) {
        return;
    }
    let Some(num_groups) = wire::burst_num_groups(ss.frag_count, group_size) else {
        return;
    };
    let mut missing = 0u16;
    let mut miss_idx = 0u16;
    for step in 0..group_size.count() {
        let Some(m) = wire::burst_group_member(
            ss.frag_count,
            num_groups,
            group_size,
            interleaved,
            group_idx,
            step,
        ) else {
            break;
        };
        if !ss.seen.get(usize::from(m)) {
            missing += 1;
            miss_idx = m;
            if missing > 1 {
                return;
            }
        }
    }
    if missing != 1 {
        return;
    }
    let w = usize::from(mtu_width);
    let parity_len = w.min(ss.strip_size as usize);
    let miss_off = usize::from(miss_idx) * w;
    let miss_len = w.min(ss.strip_size as usize - miss_off);
    let recovered = &mut scratch[..miss_len];
    let p_off = usize::from(group_idx) * w;
    recovered.copy_from_slice(&ss.burst_parity[p_off..][..miss_len]);
    for step in 0..group_size.count() {
        let Some(m) = wire::burst_group_member(
            ss.frag_count,
            num_groups,
            group_size,
            interleaved,
            group_idx,
            step,
        ) else {
            break;
        };
        if m == miss_idx {
            continue;
        }
        let off = usize::from(m) * w;
        let chunk = parity_len.min(ss.strip_size as usize - off).min(miss_len);
        xor_into(recovered, &ss.data[off..off + chunk]);
    }
    ss.data[miss_off..miss_off + miss_len].copy_from_slice(recovered);
    ss.seen.set(usize::from(miss_idx));
    ss.received += 1;
    ss.repaired_frags += 1;
    ss.repaired = true;
}

struct FrameSlot {
    in_use: bool,
    expired: bool,
    frame_id: u32,
    pts_90khz: u32,
    completed_mask: u64,
    repaired_mask: u64,
    stale_mask: u64,
    strips: Vec<StripSlot>,
}

impl FrameSlot {
    fn reset(&mut self) {
        self.in_use = false;
        self.expired = false;
        self.frame_id = 0;
        self.pts_90khz = 0;
        self.completed_mask = 0;
        self.repaired_mask = 0;
        self.stale_mask = 0;
        for ss in &mut self.strips {
            ss.reset();
        }
    }
}

#[derive(Clone, Copy, Default)]
struct StripTrack {
    has_valid: bool,
    valid_frame: u32,
    has_pending: bool,
    pending_frame: u32,
    has_hwm: bool,
    hwm_frame: u32,
    stale: bool,
}

/// Cumulative receiver counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub total_completed: u64,
    pub total_repaired: u64,
    pub total_expired_incomplete: u64,
}

/// A completed strip handed to the application.
#[derive(Clone, Copy, Debug)]
pub struct StripEvent<'a> {
    pub frame_id: u32,
    pub pts_90khz: u32,
    pub strip_id: u8,
    pub is_idr: bool,
    pub repaired: bool,
    pub last_strip: bool,
    /// Valid during the callback only.
    pub data: &'a [u8],
    pub size: u32,
}

/// A completed strip whose backing allocation is owned by the caller.
#[derive(Debug)]
pub struct OwnedStrip {
    pub frame_id: u32,
    pub pts_90khz: u32,
    pub strip_id: u8,
    pub is_idr: bool,
    pub repaired: bool,
    pub last_strip: bool,
    buffer: Vec<u8>,
    len: usize,
}

impl OwnedStrip {
    /// Borrows the coded bytes, excluding unused buffer space.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.buffer[..self.len]
    }

    /// Takes ownership of just the coded bytes. The allocation is retained.
    #[must_use]
    pub fn into_payload(mut self) -> Vec<u8> {
        self.buffer.truncate(self.len);
        self.buffer
    }
}

/// Validated metadata from an owned receive operation.
#[derive(Debug)]
pub enum IngestOutcome {
    /// The packet was accepted. A completed strip, if any, is handed off once.
    Accepted {
        header: wire::Header,
        strip: Option<OwnedStrip>,
    },
    /// An inter-coded strip could not be dispatched because its reference was stale.
    Stale(wire::Header),
}

enum Dispatch {
    Pending,
    Complete,
    Stale,
}

/// Receiver configuration.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub session_id: u32,
    pub profile: u8,
    pub strip_count: u8,
    pub mtu_width: u16,
    pub max_strip_size: u32,
    pub require_auth: bool,
    pub support_feedback_ext: bool,
    /// Preallocate storage for `MsgType::BURST_PARITY` (`0x3`) recovery.
    pub enable_burst_fec: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            session_id: 0,
            profile: 0,
            strip_count: 1,
            mtu_width: protocol::P2_DEFAULT_MTU_WIDTH,
            max_strip_size: 1,
            require_auth: false,
            support_feedback_ext: false,
            enable_burst_fec: false,
        }
    }
}

/// P2.1 receiver state machine.
pub struct Receiver {
    cfg: Config,
    has_highest: bool,
    highest_frame: u32,
    has_watermark: bool,
    expired_watermark: u32,
    slots: [FrameSlot; RING_FRAMES],
    track: Vec<StripTrack>,
    scratch: Vec<u8>,
    free_buffers: Vec<Vec<u8>>,
    total_completed: u64,
    total_repaired: u64,
    total_expired_incomplete: u64,
    loss_ewma_permille: u32,
    rx_jitter_us: u32,
    last_jitter_sample: Option<(u32, u32, u64)>,
    jitter_ns: i64,
    burst_interleaved_seen: bool,
}

const fn is_inter_coded(profile: u8) -> bool {
    profile == CodecProfile::Avc422 as u8 || profile == CodecProfile::Hevc422 as u8
}

impl Receiver {
    /// Preallocate all reassembly storage.
    ///
    /// # Errors
    /// [`Status::Invalid`] for an out-of-range configuration,
    /// [`Status::OutOfMemory`] when the reassembly buffers cannot be reserved.
    pub fn new(cfg: &Config) -> Result<Self> {
        if CodecProfile::from_u8(cfg.profile).is_none()
            || cfg.strip_count == 0
            || cfg.strip_count > protocol::P2_MAX_STRIPS
            || !(protocol::P2_MIN_MTU_WIDTH..=protocol::P2_MAX_MTU_WIDTH).contains(&cfg.mtu_width)
            || cfg.max_strip_size == 0
            || wire::frag_count(cfg.max_strip_size, cfg.mtu_width) == 0
        {
            return Err(Status::Invalid.into());
        }
        if cfg.strip_count > 16 && !cfg.support_feedback_ext {
            return Err(Status::Invalid.into());
        }

        let mut slots = Vec::new();
        slots
            .try_reserve_exact(RING_FRAMES)
            .map_err(|_| Status::OutOfMemory)?;
        for _ in 0..RING_FRAMES {
            let mut strips = Vec::new();
            strips
                .try_reserve_exact(usize::from(cfg.strip_count))
                .map_err(|_| Status::OutOfMemory)?;
            for _ in 0..cfg.strip_count {
                strips.push(StripSlot::new(
                    cfg.max_strip_size,
                    cfg.mtu_width,
                    cfg.enable_burst_fec,
                )?);
            }
            slots.push(FrameSlot {
                in_use: false,
                expired: false,
                frame_id: 0,
                pts_90khz: 0,
                completed_mask: 0,
                repaired_mask: 0,
                stale_mask: 0,
                strips,
            });
        }
        let mut track = Vec::new();
        track
            .try_reserve_exact(usize::from(cfg.strip_count))
            .map_err(|_| Status::OutOfMemory)?;
        track.resize(usize::from(cfg.strip_count), StripTrack::default());
        let mut scratch = Vec::new();
        scratch
            .try_reserve_exact(usize::from(cfg.mtu_width))
            .map_err(|_| Status::OutOfMemory)?;
        scratch.resize(usize::from(cfg.mtu_width), 0);

        Ok(Self {
            cfg: *cfg,
            has_highest: false,
            highest_frame: 0,
            has_watermark: false,
            expired_watermark: 0,
            slots: slots.try_into().map_err(|_| Status::Invalid)?,
            track,
            scratch,
            free_buffers: Vec::new(),
            total_completed: 0,
            total_repaired: 0,
            total_expired_incomplete: 0,
            loss_ewma_permille: 0,
            rx_jitter_us: 0,
            last_jitter_sample: None,
            jitter_ns: 0,
            burst_interleaved_seen: false,
        })
    }

    /// Switch the receive window after authenticated session confirmation
    /// with unchanged media parameters. Supply the matching new media
    /// context on subsequent ingest calls. Keep allocations and counters.
    pub fn confirm_rekey(&mut self, session_id: u32) {
        if self.cfg.session_id == session_id {
            return;
        }
        for i in 0..RING_FRAMES {
            self.expire_slot_strips(i);
            self.slots[i].reset();
        }
        self.cfg.session_id = session_id;
        self.track.fill(StripTrack::default());
        self.has_highest = false;
        self.highest_frame = 0;
        self.has_watermark = false;
        self.expired_watermark = 0;
        self.loss_ewma_permille = 0;
        self.last_jitter_sample = None;
        self.jitter_ns = 0;
        self.rx_jitter_us = 0;
        self.burst_interleaved_seen = false;
    }

    #[must_use]
    pub const fn cfg(&self) -> &Config {
        &self.cfg
    }

    #[must_use]
    pub const fn stats(&self) -> Stats {
        Stats {
            total_completed: self.total_completed,
            total_repaired: self.total_repaired,
            total_expired_incomplete: self.total_expired_incomplete,
        }
    }

    fn update_jitter(&mut self, frame_id: u32, pts_90khz: u32, now_ns: u64) {
        if let Some((prior_frame, prior_pts, prior_time)) = self.last_jitter_sample {
            if frame_diff(frame_id, prior_frame) <= 0 || now_ns < prior_time {
                return;
            }
            let arrival_delta = i64::try_from(now_ns - prior_time).unwrap_or(i64::MAX);
            let media_delta = i64::from(frame_diff(pts_90khz, prior_pts)) * 1_000_000_000 / 90_000;
            let delta = i64::try_from(arrival_delta.saturating_sub(media_delta).unsigned_abs())
                .unwrap_or(i64::MAX);
            self.jitter_ns += (delta - self.jitter_ns) / 16;
            self.rx_jitter_us = u16::try_from(self.jitter_ns / 1000)
                .unwrap_or(u16::MAX)
                .into();
        }
        self.last_jitter_sample = Some((frame_id, pts_90khz, now_ns));
    }

    fn expire_slot_strips(&mut self, slot_idx: usize) {
        if !self.slots[slot_idx].in_use || self.slots[slot_idx].expired {
            return;
        }
        self.slots[slot_idx].expired = true;
        let frame_id = self.slots[slot_idx].frame_id;
        let mut incomplete = 0u32;
        for b in 0..usize::from(self.cfg.strip_count) {
            if (self.slots[slot_idx].completed_mask >> b) & 1 == 0 {
                incomplete += 1;
                self.total_expired_incomplete += 1;
                let tr = &mut self.track[b];
                if !tr.has_valid || frame_diff(tr.valid_frame, frame_id) <= 0 {
                    tr.has_valid = false;
                    tr.stale = true;
                    self.slots[slot_idx].stale_mask |= 1 << b;
                }
            }
        }
        // Unrecoverable strips are loss too, not only the repairs counted on
        // completion (7.3 loss_permille).
        let sample = incomplete * 1000 / u32::from(self.cfg.strip_count);
        self.loss_ewma_permille = (self.loss_ewma_permille * 7 + sample) / 8;
    }

    /// Advance the monotonic expiry watermark and invalidate everything older.
    pub fn expire(&mut self, min_wanted_frame: u32) {
        if self.has_watermark && frame_diff(min_wanted_frame, self.expired_watermark) <= 0 {
            return;
        }
        self.has_watermark = true;
        self.expired_watermark = min_wanted_frame;

        for tr in &mut self.track {
            if tr.has_pending && frame_diff(tr.pending_frame, min_wanted_frame) < 0 {
                tr.has_pending = false;
                tr.stale = true;
            }
            if tr.has_hwm && frame_diff(tr.hwm_frame, min_wanted_frame) < 0 {
                tr.has_hwm = false;
            }
            if tr.has_valid && frame_diff(tr.valid_frame, min_wanted_frame.wrapping_sub(1)) < 0 {
                tr.has_valid = false;
                tr.stale = true;
            }
        }

        for i in 0..RING_FRAMES {
            if self.slots[i].in_use && frame_diff(self.slots[i].frame_id, min_wanted_frame) < 0 {
                self.expire_slot_strips(i);
            }
        }
    }

    /// Report the synchronous decode result for a dispatched inter-coded strip.
    ///
    /// # Errors
    /// [`Status::Invalid`] for an out-of-range strip id, [`Status::P2Old`]
    /// for a report that matches no pending strip.
    pub fn report_decode(&mut self, frame_id: u32, strip_id: u8, ok: bool) -> Result<()> {
        if strip_id >= self.cfg.strip_count {
            return Err(Status::Invalid.into());
        }
        if self.has_watermark && frame_diff(frame_id, self.expired_watermark) < 0 {
            return Err(Status::P2Old.into());
        }
        let tr = &mut self.track[usize::from(strip_id)];
        if !tr.has_pending || tr.pending_frame != frame_id {
            return Err(Status::P2Old.into());
        }
        tr.has_pending = false;
        if ok {
            tr.has_valid = true;
            tr.valid_frame = frame_id;
            tr.stale = false;
        } else {
            tr.has_valid = false;
            tr.stale = true;
        }
        Ok(())
    }

    /// Ingest one DATA or PARITY datagram using pre-validated header decoding
    /// and cached AEAD cipher schedules.
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::P2Session`], [`Status::P2Auth`],
    /// [`Status::P2Old`], [`Status::P2Dup`], [`Status::P2Stale`], [`Status::State`],
    /// or [`Status::OutOfMemory`] when replenishing a slot after an owned receive.
    pub fn ingest(
        &mut self,
        pkt: &[u8],
        ks: Option<&MediaContext>,
        now_ns: u64,
        on_strip: Option<&mut dyn FnMut(&StripEvent<'_>)>,
    ) -> Result<()> {
        let (header, dispatch) = self.ingest_packet(pkt, ks, now_ns)?;
        match dispatch {
            Dispatch::Pending => Ok(()),
            Dispatch::Stale => Err(Status::P2Stale.into()),
            Dispatch::Complete => {
                if let Some(callback) = on_strip {
                    callback(&self.strip_event(header));
                }
                Ok(())
            }
        }
    }

    /// Ingests a datagram and returns its validated header. On completion the
    /// caller owns the coded strip and can retain it across receive calls.
    /// Return the strip through [`Self::recycle_strip`] when it is no longer needed.
    /// Subsequent ingest calls replenish the vacant slot when a new strip starts.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::ingest`], with stale delivery reported
    /// as [`IngestOutcome::Stale`].
    pub fn ingest_owned(
        &mut self,
        pkt: &[u8],
        ks: Option<&MediaContext>,
        now_ns: u64,
    ) -> Result<IngestOutcome> {
        let (header, dispatch) = self.ingest_packet(pkt, ks, now_ns)?;
        match dispatch {
            Dispatch::Pending => Ok(IngestOutcome::Accepted {
                header,
                strip: None,
            }),
            Dispatch::Stale => Ok(IngestOutcome::Stale(header)),
            Dispatch::Complete => {
                let StripEvent {
                    frame_id,
                    pts_90khz,
                    strip_id,
                    is_idr,
                    repaired,
                    last_strip,
                    size,
                    ..
                } = self.strip_event(header);
                let slot = &mut self.slots[(frame_id & 3) as usize].strips[usize::from(strip_id)];
                let buffer = std::mem::take(&mut slot.data);
                let strip = OwnedStrip {
                    frame_id,
                    pts_90khz,
                    strip_id,
                    is_idr,
                    repaired,
                    last_strip,
                    buffer,
                    len: size as usize,
                };
                Ok(IngestOutcome::Accepted {
                    header,
                    strip: Some(strip),
                })
            }
        }
    }

    /// Returns a completed strip allocation to this receiver's bounded pool.
    pub fn recycle_strip(&mut self, strip: OwnedStrip) {
        self.recycle_strip_buffer(strip.buffer);
    }

    /// Returns an allocation previously obtained from [`OwnedStrip::into_payload`].
    /// Buffers that do not fit the configured pool are dropped.
    pub fn recycle_strip_buffer(&mut self, buffer: Vec<u8>) {
        let limit = usize::from(self.cfg.strip_count) * RING_FRAMES;
        if buffer.capacity() == self.cfg.max_strip_size as usize && self.free_buffers.len() < limit
        {
            self.free_buffers.push(buffer);
        }
    }

    fn strip_event(&self, header: wire::Header) -> StripEvent<'_> {
        let slot = &self.slots[(header.frame_id & 3) as usize];
        let strip = &slot.strips[usize::from(header.strip_id)];
        StripEvent {
            frame_id: header.frame_id,
            pts_90khz: slot.pts_90khz,
            strip_id: header.strip_id,
            is_idr: strip.is_idr,
            repaired: strip.repaired,
            last_strip: strip.last_strip,
            data: &strip.data[..strip.strip_size as usize],
            size: strip.strip_size,
        }
    }

    fn ingest_packet(
        &mut self,
        pkt: &[u8],
        ks: Option<&MediaContext>,
        now_ns: u64,
    ) -> Result<(wire::Header, Dispatch)> {
        if let Some(k) = ks {
            k.info()?;
        }

        // 1. Header validation (read-only).
        let hdr = wire::header_decode(pkt)?;
        let is_parity = hdr.msg_type == MsgType::PARITY.0;
        let is_burst_parity = hdr.msg_type == MsgType::BURST_PARITY.0;
        if hdr.msg_type != MsgType::DATA.0 && !is_parity && !is_burst_parity {
            return Err(Status::Invalid.into());
        }
        if is_burst_parity && !self.cfg.enable_burst_fec {
            return Err(Status::Invalid.into());
        }
        if hdr.session_id != self.cfg.session_id {
            return Err(Status::P2Session.into());
        }
        if hdr.codec_profile != self.cfg.profile {
            return Err(Status::Invalid.into());
        }
        if hdr.strip_id >= self.cfg.strip_count || hdr.mtu_width != self.cfg.mtu_width {
            return Err(Status::Invalid.into());
        }
        if hdr.strip_size == 0 || hdr.strip_size > self.cfg.max_strip_size {
            return Err(Status::Invalid.into());
        }

        let n = wire::frag_count(hdr.strip_size, hdr.mtu_width);
        if n == 0 {
            return Err(Status::Invalid.into());
        }
        let burst_spec = if is_burst_parity {
            let spec = wire::decode_burst_frag_idx(hdr.frag_idx).ok_or(Status::Invalid)?;
            let num_groups = wire::burst_num_groups(n, spec.group_size).ok_or(Status::Invalid)?;
            if spec.group_idx >= num_groups {
                return Err(Status::Invalid.into());
            }
            Some((spec, num_groups))
        } else {
            if if is_parity {
                hdr.frag_idx != n
            } else {
                hdr.frag_idx >= n
            } {
                return Err(Status::Invalid.into());
            }
            None
        };

        let auth = (hdr.flags & protocol::flags::AUTH) != 0;
        if self.cfg.require_auth && !auth {
            return Err(Status::P2Auth.into());
        }
        let expected_pay: usize = if is_parity || is_burst_parity {
            usize::min(usize::from(hdr.mtu_width), hdr.strip_size as usize)
        } else {
            let offset: u32 = u32::from(hdr.frag_idx) * u32::from(hdr.mtu_width);
            let rem: u32 = hdr.strip_size - offset;
            usize::min(usize::from(hdr.mtu_width), rem as usize)
        };
        let expected_total =
            wire::HEADER_SIZE + expected_pay + if auth { wire::TAG_SIZE } else { 0 };
        if pkt.len() != expected_total {
            return Err(Status::Invalid.into());
        }

        // 2. Read-only pre-AEAD replay/expiry shedding (7.8).
        if self.has_watermark && frame_diff(hdr.frame_id, self.expired_watermark) < 0 {
            return Err(Status::P2Old.into());
        }
        if self.has_highest && frame_diff(hdr.frame_id, self.highest_frame) <= -4 {
            return Err(Status::P2Old.into());
        }

        // 3. Epoch and AEAD verification before any state mutation.
        let pay_len = wire::open_packet_with_header(
            pkt,
            &hdr,
            ks,
            0,
            now_ns,
            self.cfg.require_auth,
            &mut self.scratch,
        )?
        .len();

        // 3b. Arrival jitter (7.3): transit against the presentation stamp,
        // sampled once per frame, EWMA of the deviation (RFC 3550 style).
        self.update_jitter(hdr.frame_id, hdr.pts_90khz, now_ns);

        // 4. Frame bookkeeping (only after AEAD succeeds).
        if !self.has_highest {
            self.has_highest = true;
            self.highest_frame = hdr.frame_id;
        } else if frame_diff(hdr.frame_id, self.highest_frame) > 0 {
            let min_keep = hdr.frame_id.wrapping_sub(3);
            for i in 0..RING_FRAMES {
                if self.slots[i].in_use && frame_diff(self.slots[i].frame_id, min_keep) < 0 {
                    self.expire_slot_strips(i);
                }
            }
            self.highest_frame = hdr.frame_id;
        }

        let slot_idx = usize::try_from(hdr.frame_id & 3).unwrap();
        if !self.slots[slot_idx].in_use || self.slots[slot_idx].frame_id != hdr.frame_id {
            if self.slots[slot_idx].in_use
                && frame_diff(self.slots[slot_idx].frame_id, hdr.frame_id) > 0
            {
                return Err(Status::P2Old.into());
            }
            self.slots[slot_idx].reset();
            self.slots[slot_idx].in_use = true;
            self.slots[slot_idx].frame_id = hdr.frame_id;
            self.slots[slot_idx].pts_90khz = hdr.pts_90khz;
        } else if self.slots[slot_idx].expired {
            return Err(Status::P2Old.into());
        }

        // 5. Strip consistency, duplicate check, store and XOR recovery.
        let strip = usize::from(hdr.strip_id);
        {
            let ss = &mut self.slots[slot_idx].strips[strip];
            if ss.complete {
                return Err(Status::P2Dup.into());
            }
            if ss.active && ss.strip_size != hdr.strip_size {
                return Err(Status::Invalid.into());
            }
            if let Some((spec, _)) = burst_spec {
                if ss.has_parity || spec.group_idx >= ss.burst_max_groups {
                    return Err(Status::Invalid.into());
                }
                if let Some(prev) = ss.burst_spec
                    && prev != (spec.group_size, spec.interleaved)
                {
                    return Err(Status::Invalid.into());
                }
                if ss.burst_seen.get(usize::from(spec.group_idx)) {
                    return Err(Status::P2Dup.into());
                }
            } else {
                if is_parity && ss.burst_spec.is_some() {
                    return Err(Status::Invalid.into());
                }
                if ss.active && ss.seen.get(usize::from(hdr.frag_idx)) {
                    return Err(Status::P2Dup.into());
                }
            }
            if !ss.active {
                if ss.data.capacity() == 0 {
                    ss.data = if let Some(buffer) = self.free_buffers.pop() {
                        buffer
                    } else {
                        let mut buffer = Vec::new();
                        buffer
                            .try_reserve_exact(self.cfg.max_strip_size as usize)
                            .map_err(|_| Status::OutOfMemory)?;
                        buffer
                    };
                }
                let needed = hdr.strip_size as usize;
                if ss.data.len() < needed {
                    ss.data.resize(needed, 0);
                }
                ss.active = true;
                ss.frag_count = n;
                ss.strip_size = hdr.strip_size;
                ss.is_idr = (hdr.flags & protocol::flags::IDR) != 0;
                ss.last_strip = (hdr.flags & protocol::flags::LAST_STRIP) != 0;
            }

            if let Some((spec, _)) = burst_spec {
                ss.burst_spec = Some((spec.group_size, spec.interleaved));
                if spec.interleaved {
                    self.burst_interleaved_seen = true;
                }
                let p_off = usize::from(spec.group_idx) * usize::from(hdr.mtu_width);
                ss.burst_parity[p_off..][..pay_len].copy_from_slice(&self.scratch[..pay_len]);
                ss.burst_seen.set(usize::from(spec.group_idx));
                try_repair_burst_group(
                    ss,
                    &mut self.scratch,
                    spec.group_idx,
                    spec.group_size,
                    spec.interleaved,
                    hdr.mtu_width,
                );
            } else if is_parity {
                ss.parity[..pay_len].copy_from_slice(&self.scratch[..pay_len]);
                ss.has_parity = true;
                ss.seen.set(usize::from(hdr.frag_idx));
                ss.received += 1;
            } else {
                let offset: u32 = u32::from(hdr.frag_idx) * u32::from(hdr.mtu_width);
                let off = offset as usize;
                ss.data[off..][..pay_len].copy_from_slice(&self.scratch[..pay_len]);
                ss.seen.set(usize::from(hdr.frag_idx));
                ss.received += 1;
                if let Some((gs, inter)) = ss.burst_spec
                    && let Some(num_groups) = wire::burst_num_groups(ss.frag_count, gs)
                {
                    let g = wire::burst_group_for_frag(hdr.frag_idx, num_groups, gs, inter);
                    try_repair_burst_group(ss, &mut self.scratch, g, gs, inter, hdr.mtu_width);
                }
            }
        }

        if self.slots[slot_idx].strips[strip].received
            < self.slots[slot_idx].strips[strip].frag_count
        {
            return Ok((hdr, Dispatch::Pending));
        }
        let repaired;
        {
            let ss = &mut self.slots[slot_idx].strips[strip];
            if ss.burst_spec.is_some() {
                repaired = ss.repaired_frags > 0;
            } else if ss.has_parity
                && let Some(missing) = (0..ss.frag_count).find(|&i| !ss.seen.get(usize::from(i)))
            {
                let parity_len = usize::min(usize::from(hdr.mtu_width), ss.strip_size as usize);
                let miss_off = usize::from(missing) * usize::from(hdr.mtu_width);
                let miss_len = usize::min(
                    usize::from(hdr.mtu_width),
                    ss.strip_size as usize - miss_off,
                );
                let recovered = &mut self.scratch[..miss_len];
                recovered.copy_from_slice(&ss.parity[..miss_len]);
                for i in 0..ss.frag_count {
                    if i == missing {
                        continue;
                    }
                    let off = usize::from(i) * usize::from(hdr.mtu_width);
                    let chunk = usize::min(parity_len, ss.strip_size as usize - off).min(miss_len);
                    xor_into(recovered, &ss.data[off..off + chunk]);
                }
                ss.data[miss_off..miss_off + miss_len].copy_from_slice(recovered);
                ss.repaired_frags = 1;
                repaired = true;
            } else {
                repaired = false;
            }
            ss.complete = true;
            ss.repaired = repaired;
        }
        let bit = 1u64 << strip;
        self.slots[slot_idx].completed_mask |= bit;
        self.total_completed += 1;
        if repaired {
            self.slots[slot_idx].repaired_mask |= bit;
            self.total_repaired += 1;
        }

        let frag_count = self.slots[slot_idx].strips[strip].frag_count;
        let repaired_frags = self.slots[slot_idx].strips[strip].repaired_frags;
        let sample_loss: u32 = if repaired {
            (u32::from(repaired_frags) * 1000) / u32::from(frag_count)
        } else {
            0
        };
        self.loss_ewma_permille = (self.loss_ewma_permille * 7 + sample_loss) / 8;

        // 6. Dispatch gating (7.8 Dispatch).
        {
            let ss = &self.slots[slot_idx].strips[strip];
            let tr = &mut self.track[strip];
            if is_inter_coded(self.cfg.profile) {
                if tr.has_hwm && frame_diff(hdr.frame_id, tr.hwm_frame) <= 0 {
                    return Err(Status::P2Old.into());
                }
                if !ss.is_idr {
                    let pred_frame = hdr.frame_id.wrapping_sub(1);
                    let pred_ok = tr.has_valid && tr.valid_frame == pred_frame && !tr.has_pending;
                    if !pred_ok {
                        tr.stale = true;
                        self.slots[slot_idx].stale_mask |= bit;
                        return Ok((hdr, Dispatch::Stale));
                    }
                }
                tr.has_hwm = true;
                tr.hwm_frame = hdr.frame_id;
                tr.has_pending = true;
                tr.pending_frame = hdr.frame_id;
            } else {
                tr.has_hwm = true;
                tr.hwm_frame = hdr.frame_id;
                tr.has_valid = true;
                tr.valid_frame = hdr.frame_id;
                tr.stale = false;
            }
        }

        Ok((hdr, Dispatch::Complete))
    }

    /// Build the feedback message for `frame_id` from the ring slot and the
    /// per-strip stale flags (7.3).
    #[must_use]
    pub fn feedback(&self, frame_id: u32) -> Feedback {
        let mut fb = Feedback {
            ack_frame: frame_id,
            ..Feedback::default()
        };
        let slot_idx = usize::try_from(frame_id & 3).unwrap();
        let slot = &self.slots[slot_idx];
        if slot.in_use && slot.frame_id == frame_id {
            fb.completed_mask = slot.completed_mask;
            fb.repaired_mask = slot.repaired_mask;
            fb.stale_idr_mask = slot.stale_mask;
        }
        for (b, tr) in self.track.iter().enumerate() {
            if tr.stale {
                fb.stale_idr_mask |= 1u64 << b;
            }
        }
        fb.loss_permille = u16::try_from(self.loss_ewma_permille.min(1000)).unwrap();
        fb.rx_jitter_us = u16::try_from(self.rx_jitter_us.min(65535)).unwrap();
        fb.fec_hint = if self.burst_interleaved_seen {
            FecHint::BurstInterleaved as u8
        } else {
            FecHint::Xor as u8
        };
        let any = fb.completed_mask | fb.repaired_mask | fb.stale_idr_mask;
        fb.extended = any > 0xFFFF;
        fb
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::keys::MediaContext;
    use crate::media::wire::Header;
    use prism_core::bytes::{write_be16, write_be32};
    use prism_crypto::AeadAlg;

    const NS_PER_S: u64 = 1_000_000_000;
    const SID: u32 = 0x0001_0203;

    fn test_keys(sid: u32) -> MediaContext {
        let mut master = [0u8; 32];
        let mut salt = [0u8; 32];
        for i in 0..32 {
            master[i] = (i + 1) as u8;
            salt[i] = (0xA0 + i) as u8;
        }
        MediaContext::new(&master, &salt, sid, AeadAlg::Aes128Gcm, 0, NS_PER_S).unwrap()
    }

    fn cfg(profile: u8, strip_count: u8, max_strip_size: u32) -> Config {
        Config {
            session_id: SID,
            profile,
            strip_count,
            mtu_width: 1390,
            max_strip_size,
            require_auth: true,
            support_feedback_ext: true,
            enable_burst_fec: false,
        }
    }

    fn seal_data(
        ks: &mut MediaContext,
        profile: u8,
        frame_id: u32,
        strip_id: u8,
        flags: u8,
        data: &[u8],
    ) -> Vec<u8> {
        seal_data_pts(ks, profile, frame_id, strip_id, flags, 0, data)
    }

    fn seal_data_pts(
        ks: &mut MediaContext,
        profile: u8,
        frame_id: u32,
        strip_id: u8,
        flags: u8,
        pts_90khz: u32,
        data: &[u8],
    ) -> Vec<u8> {
        let hdr = Header {
            msg_type: MsgType::DATA.0,
            flags,
            codec_profile: profile,
            session_id: SID,
            frame_id,
            pts_90khz,
            strip_id,
            frag_idx: 0,
            mtu_width: 1390,
            strip_size: data.len() as u32,
            ..Header::default()
        };
        let mut dg = [0u8; 256];
        let len = wire::seal_packet(&hdr, Some(ks), 0, data, &mut dg).unwrap();
        dg[..len].to_vec()
    }

    #[test]
    fn confirmed_rekey_reuses_storage_and_forgets_the_old_window() {
        let profile = CodecProfile::Lossless as u8;
        let mut rx = Receiver::new(&cfg(profile, 1, 32)).unwrap();
        let mut old = test_keys(SID);
        let flags = protocol::flags::AUTH | protocol::flags::ENCRYPTED;
        let packet = seal_data(&mut old, profile, 4, 0, flags, b"old");
        let IngestOutcome::Accepted {
            strip: Some(strip), ..
        } = rx.ingest_owned(&packet, Some(&old), NS_PER_S).unwrap()
        else {
            panic!("expected strip")
        };
        let ptr = strip.data().as_ptr();
        rx.recycle_strip(strip);
        rx.expire(5);
        rx.confirm_rekey(SID + 1);
        assert!(rx.ingest_owned(&packet, Some(&old), NS_PER_S + 1).is_err());
        let mut current = test_keys(SID + 1);
        let packet = seal_data(&mut current, profile, 0, 0, flags, b"new");
        let IngestOutcome::Accepted {
            strip: Some(strip), ..
        } = rx
            .ingest_owned(&packet, Some(&current), NS_PER_S + 2)
            .unwrap()
        else {
            panic!("expected new strip")
        };
        assert_eq!(ptr, strip.data().as_ptr());
        assert_eq!(strip.data(), b"new");
        assert_eq!(rx.stats().total_completed, 2);
    }

    #[test]
    fn owned_strip_survives_ring_reuse_and_can_be_recycled() {
        let profile = CodecProfile::Lossless as u8;
        let mut rx = Receiver::new(&cfg(profile, 1, 32)).unwrap();
        let mut keys = test_keys(SID);
        let flags = protocol::flags::AUTH | protocol::flags::ENCRYPTED;
        let first = seal_data_pts(&mut keys, profile, u32::MAX, 0, flags, 77, b"held");
        let IngestOutcome::Accepted {
            header,
            strip: Some(held),
        } = rx.ingest_owned(&first, Some(&keys), NS_PER_S).unwrap()
        else {
            panic!("expected completed strip");
        };
        assert_eq!((u32::MAX, 77), (header.frame_id, header.pts_90khz));
        assert_eq!(held.data(), b"held");

        let next = seal_data_pts(&mut keys, profile, 3, 0, flags, 88, b"new payload");
        let mut completions = 0;
        rx.ingest(
            &next,
            Some(&keys),
            NS_PER_S + 1,
            Some(&mut |event| {
                assert_eq!((3, 88), (event.frame_id, event.pts_90khz));
                assert_eq!(event.data, b"new payload");
                completions += 1;
            }),
        )
        .unwrap();
        assert_eq!(completions, 1);
        assert_eq!(held.data(), b"held");
        assert!(matches!(
            rx.ingest_owned(&next, Some(&keys), NS_PER_S + 2),
            Err(prism_core::types::Error::Status(Status::P2Dup))
        ));
        let ptr = held.data().as_ptr();
        rx.recycle_strip_buffer(held.into_payload());

        let next = seal_data_pts(&mut keys, profile, 7, 0, flags, 99, b"another");
        rx.ingest_owned(&next, Some(&keys), NS_PER_S + 3).unwrap();
        let packet = seal_data_pts(&mut keys, profile, 11, 0, flags, 111, b"longer payload");
        let IngestOutcome::Accepted {
            strip: Some(reused),
            ..
        } = rx.ingest_owned(&packet, Some(&keys), NS_PER_S + 4).unwrap()
        else {
            panic!("expected completed strip");
        };
        assert_eq!(reused.data(), b"longer payload");
        assert_eq!(reused.data().as_ptr(), ptr);
    }

    #[test]
    fn expired_incomplete_strips_feed_the_loss_estimate() {
        let mut ks = test_keys(SID);
        let profile = CodecProfile::Raw as u8;
        let mut rx = Receiver::new(&cfg(profile, 2, 4096)).unwrap();
        let data = [0x33u8; 100];

        // Only strip 0 of frame 1 arrives; strip 1 expires.
        let pkt = seal_data(&mut ks, profile, 1, 0, protocol::flags::AUTH, &data);
        rx.ingest(&pkt, Some(&ks), NS_PER_S, None).unwrap();
        rx.expire(5);
        // Half of the strips are missing: sample 500, EWMA 500 / 8 = 62.
        assert_eq!(62, rx.feedback(1).loss_permille);
    }

    #[test]
    fn feedback_jitter_ignores_late_frames_and_pts_wrap() {
        let mut rx = Receiver::new(&cfg(CodecProfile::Hevc422 as u8, 1, 100)).unwrap();
        rx.update_jitter(12, u32::MAX - 899, 1_000_000_000);
        rx.update_jitter(13, 0, 1_010_000_000);
        rx.update_jitter(12, u32::MAX - 899, 1_013_000_000);
        rx.update_jitter(14, 900, 1_020_000_000);
        assert_eq!(0, rx.feedback(14).rx_jitter_us);
    }

    #[test]
    fn feedback_jitter_tracks_transit_deviation() {
        let mut ks = test_keys(SID);
        let profile = CodecProfile::Raw as u8;
        let mut rx = Receiver::new(&cfg(profile, 1, 4096)).unwrap();
        let data = [0x22u8; 100];

        let pkt = seal_data_pts(&mut ks, profile, 1, 0, protocol::flags::AUTH, 0, &data);
        rx.ingest(&pkt, Some(&ks), NS_PER_S, None).unwrap();
        // Frame 2 is due 3000 ticks (33.3 ms) later but arrives 5 ms late:
        // the transit deviation is 5 ms, so the EWMA (1/16) is 312 us.
        let pkt = seal_data_pts(&mut ks, profile, 2, 0, protocol::flags::AUTH, 3000, &data);
        rx.ingest(&pkt, Some(&ks), NS_PER_S + 38_333_333, None)
            .unwrap();
        assert_eq!(312, rx.feedback(2).rx_jitter_us);
    }

    #[test]
    fn factory_validation() {
        let bad = Config {
            strip_count: 1,
            mtu_width: 255,
            max_strip_size: 512,
            ..Config::default()
        };
        assert_eq!(Err(Status::Invalid.into()), Receiver::new(&bad).map(|_| ()));
    }

    #[test]
    fn factory_accepts_minimums_and_rejects_out_of_range_configs() {
        let mut c = Config {
            session_id: 7,
            profile: 0,
            strip_count: 1,
            mtu_width: 256,
            max_strip_size: 512,
            ..Config::default()
        };
        Receiver::new(&c).unwrap();

        c.strip_count = 0;
        assert_eq!(Err(Status::Invalid.into()), Receiver::new(&c).map(|_| ()));
        c.strip_count = 17;
        assert_eq!(Err(Status::Invalid.into()), Receiver::new(&c).map(|_| ()));
        c.support_feedback_ext = true;
        c.max_strip_size = u32::MAX;
        assert_eq!(Err(Status::Invalid.into()), Receiver::new(&c).map(|_| ()));
        c.strip_count = 1;
        c.max_strip_size = 512;
        c.profile = 0xFF;
        assert_eq!(Err(Status::Invalid.into()), Receiver::new(&c).map(|_| ()));
    }

    #[test]
    fn idr_dispatches_immediately_and_a_forged_packet_does_not_advance_state() {
        let mut ks = test_keys(SID);
        let profile = CodecProfile::Avc422 as u8;
        let mut rx = Receiver::new(&cfg(profile, 9, 4096)).unwrap();
        let mut captured: Vec<(u32, u8)> = Vec::new();
        let data = [0x42u8; 100];
        let z = NS_PER_S;

        let pkt = seal_data(
            &mut ks,
            profile,
            10,
            0,
            protocol::flags::AUTH | protocol::flags::ENCRYPTED | protocol::flags::IDR,
            &data,
        );
        rx.ingest(
            &pkt,
            Some(&ks),
            z,
            Some(&mut |ev: &StripEvent<'_>| {
                captured.push((ev.frame_id, ev.strip_id));
            }),
        )
        .unwrap();
        assert_eq!(vec![(10, 0)], captured);

        let mut forged = seal_data(
            &mut ks,
            profile,
            1000,
            0,
            protocol::flags::AUTH | protocol::flags::ENCRYPTED | protocol::flags::IDR,
            &data,
        );
        let last = forged.len() - 1;
        forged[last] ^= 0xFF;
        assert_eq!(
            Err(Status::P2Auth.into()),
            rx.ingest(&forged, Some(&ks), z, None)
        );
        assert_eq!(vec![(10, 0)], captured);
        assert_eq!(10, rx.highest_frame);
    }

    #[test]
    fn inter_coded_predecessor_gating_stale_report_and_feedback() {
        let mut ks = test_keys(SID);
        let profile = CodecProfile::Avc422 as u8;
        let mut rx = Receiver::new(&cfg(profile, 1, 4096)).unwrap();
        let mut count = 0usize;
        let data = [0x42u8; 100];
        let z = NS_PER_S;

        let pkt = seal_data(
            &mut ks,
            profile,
            10,
            0,
            protocol::flags::AUTH | protocol::flags::IDR,
            &data,
        );
        rx.ingest(
            &pkt,
            Some(&ks),
            z,
            Some(&mut |_: &StripEvent<'_>| count += 1),
        )
        .unwrap();
        assert_eq!(1, count);

        rx.report_decode(10, 0, true).unwrap();
        let pkt = seal_data(&mut ks, profile, 11, 0, protocol::flags::AUTH, &data);
        rx.ingest(
            &pkt,
            Some(&ks),
            z,
            Some(&mut |_: &StripEvent<'_>| count += 1),
        )
        .unwrap();
        assert_eq!(2, count);

        let pkt = seal_data(&mut ks, profile, 12, 0, protocol::flags::AUTH, &data);
        assert_eq!(
            Err(Status::P2Stale.into()),
            rx.ingest(
                &pkt,
                Some(&ks),
                z,
                Some(&mut |_: &StripEvent<'_>| count += 1)
            )
        );
        assert_eq!(2, count);

        let fb = rx.feedback(12);
        assert_ne!(0, fb.stale_idr_mask & 1);
    }

    #[test]
    fn expiry_watermark_is_monotonic_and_sheds_old_frames() {
        let mut ks = test_keys(SID);
        let profile = CodecProfile::Raw as u8;
        let mut rx = Receiver::new(&cfg(profile, 1, 4096)).unwrap();
        let data = [0x11u8; 100];
        let z = NS_PER_S;

        let pkt = seal_data(&mut ks, profile, 20, 0, protocol::flags::AUTH, &data);
        rx.ingest(&pkt, Some(&ks), z, None).unwrap();
        rx.expire(25);
        rx.expire(22);
        assert_eq!(25, rx.expired_watermark);

        let pkt = seal_data(&mut ks, profile, 24, 0, protocol::flags::AUTH, &data);
        assert_eq!(
            Err(Status::P2Old.into()),
            rx.ingest(&pkt, Some(&ks), z, None)
        );
        let pkt = seal_data(&mut ks, profile, 25, 0, protocol::flags::AUTH, &data);
        rx.ingest(&pkt, Some(&ks), z, None).unwrap();
    }

    #[test]
    fn read_only_shedding_at_highest_minus_4() {
        let mut ks = test_keys(SID);
        let profile = CodecProfile::Raw as u8;
        let mut rx = Receiver::new(&cfg(profile, 1, 4096)).unwrap();
        let data = [0u8; 10];
        let z = NS_PER_S;
        let pkt = seal_data(&mut ks, profile, 100, 0, protocol::flags::AUTH, &data);
        rx.ingest(&pkt, Some(&ks), z, None).unwrap();
        let pkt = seal_data(&mut ks, profile, 96, 0, protocol::flags::AUTH, &data);
        assert_eq!(
            Err(Status::P2Old.into()),
            rx.ingest(&pkt, Some(&ks), z, None)
        );
        let pkt = seal_data(&mut ks, profile, 97, 0, protocol::flags::AUTH, &data);
        rx.ingest(&pkt, Some(&ks), z, None).unwrap();
    }

    #[test]
    fn duplicates_and_completed_strips_are_discarded() {
        let mut ks = test_keys(SID);
        let profile = CodecProfile::Raw as u8;
        let mut rx = Receiver::new(&cfg(profile, 1, 4096)).unwrap();
        let mut count = 0usize;
        let data = [0u8; 100];
        let z = NS_PER_S;
        let pkt = seal_data(&mut ks, profile, 1, 0, protocol::flags::AUTH, &data);
        rx.ingest(
            &pkt,
            Some(&ks),
            z,
            Some(&mut |_: &StripEvent<'_>| count += 1),
        )
        .unwrap();
        assert_eq!(
            Err(Status::P2Dup.into()),
            rx.ingest(
                &pkt,
                Some(&ks),
                z,
                Some(&mut |_: &StripEvent<'_>| count += 1)
            )
        );
        assert_eq!(1, count);
    }

    #[test]
    fn xor_parity_recovers_one_missing_fragment_and_marks_it_repaired() {
        let mut ks = test_keys(5);
        let mut count = 0usize;
        let c = Config {
            session_id: 5,
            profile: CodecProfile::Raw as u8,
            strip_count: 1,
            mtu_width: 256,
            max_strip_size: 1024,
            ..Config::default()
        };
        let mut rx = Receiver::new(&c).unwrap();

        let mut data = [0u8; 600];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i & 0xFF) as u8;
        }
        let n = wire::frag_count(data.len() as u32, 256);

        let mut parity = [0u8; 256];
        let mut frags = [[0u8; 256]; 3];
        let mut frag_lens = [0usize; 3];
        for i in 0..usize::from(n) {
            let off = i * 256;
            let len = usize::min(256, data.len() - off);
            frag_lens[i] = len;
            frags[i][..len].copy_from_slice(&data[off..][..len]);
            xor_into(&mut parity, &frags[i][..len]);
        }
        let parity_len: usize = usize::min(256, data.len());

        for i in [0u16, 2] {
            let hdr = Header {
                msg_type: MsgType::DATA.0,
                flags: protocol::flags::AUTH,
                codec_profile: CodecProfile::Raw as u8,
                session_id: 5,
                frame_id: 3,
                strip_id: 0,
                frag_idx: i,
                mtu_width: 256,
                strip_size: data.len() as u32,
                ..Header::default()
            };
            let mut pkt = [0u8; 512];
            let len = wire::seal_packet(
                &hdr,
                Some(&mut ks),
                0,
                &frags[usize::from(i)][..frag_lens[usize::from(i)]],
                &mut pkt,
            )
            .unwrap();
            rx.ingest(
                &pkt[..len],
                Some(&ks),
                0,
                Some(&mut |_: &StripEvent<'_>| count += 1),
            )
            .unwrap();
            assert_eq!(0, count);
        }
        let phdr = Header {
            msg_type: MsgType::PARITY.0,
            flags: protocol::flags::AUTH,
            codec_profile: CodecProfile::Raw as u8,
            session_id: 5,
            frame_id: 3,
            strip_id: 0,
            frag_idx: n,
            mtu_width: 256,
            strip_size: data.len() as u32,
            ..Header::default()
        };
        let mut pkt = [0u8; 512];
        let len =
            wire::seal_packet(&phdr, Some(&mut ks), 0, &parity[..parity_len], &mut pkt).unwrap();
        let mut recovered = Vec::new();
        rx.ingest(
            &pkt[..len],
            Some(&ks),
            0,
            Some(&mut |ev: &StripEvent<'_>| {
                count += 1;
                recovered.extend_from_slice(ev.data);
            }),
        )
        .unwrap();
        assert_eq!(1, count);
        assert_eq!(&data[..], recovered.as_slice());
        assert_eq!(1, rx.stats().total_repaired);

        let fb = rx.feedback(3);
        assert_ne!(0, fb.repaired_mask & 1);
        assert_ne!(0, fb.completed_mask & 1);
        assert_eq!(FecHint::Xor as u8, fb.fec_hint);
    }

    #[test]
    fn malformed_datagrams_are_rejected_without_dispatch() {
        let mut ks = test_keys(SID);
        let profile = CodecProfile::Raw as u8;
        let mut rx = Receiver::new(&cfg(profile, 1, 4096)).unwrap();
        let mut count = 0usize;
        let data = [0u8; 100];
        let z = NS_PER_S;
        let mut on_strip = |_: &StripEvent<'_>| count += 1;

        let mut pkt = seal_data(&mut ks, profile, 1, 0, protocol::flags::AUTH, &data);
        write_be32((&mut pkt[4..8]).try_into().unwrap(), 0xDEAD);
        assert_eq!(
            Err(Status::P2Session.into()),
            rx.ingest(&pkt, Some(&ks), z, Some(&mut on_strip))
        );
        let mut pkt = seal_data(&mut ks, profile, 1, 0, protocol::flags::AUTH, &data);
        pkt[3] = 0x70;
        assert_eq!(
            Err(Status::Invalid.into()),
            rx.ingest(&pkt, Some(&ks), z, Some(&mut on_strip))
        );
        let pkt = seal_data(&mut ks, profile, 1, 1, protocol::flags::AUTH, &data);
        assert_eq!(
            Err(Status::Invalid.into()),
            rx.ingest(&pkt, Some(&ks), z, Some(&mut on_strip))
        );
        let mut pkt = seal_data(&mut ks, profile, 1, 0, protocol::flags::AUTH, &data);
        write_be16((&mut pkt[18..20]).try_into().unwrap(), 1400);
        assert_eq!(
            Err(Status::Invalid.into()),
            rx.ingest(&pkt, Some(&ks), z, Some(&mut on_strip))
        );
        let mut pkt = seal_data(&mut ks, profile, 1, 0, protocol::flags::AUTH, &data);
        write_be32((&mut pkt[20..24]).try_into().unwrap(), 5000);
        assert_eq!(
            Err(Status::Invalid.into()),
            rx.ingest(&pkt, Some(&ks), z, Some(&mut on_strip))
        );
        let pkt = seal_data(&mut ks, profile, 1, 0, protocol::flags::AUTH, &data);
        assert_eq!(
            Err(Status::Invalid.into()),
            rx.ingest(&pkt[..10], Some(&ks), z, Some(&mut on_strip))
        );
        let pkt = seal_data(&mut ks, profile, 1, 0, 0, &data);
        assert_eq!(
            Err(Status::P2Auth.into()),
            rx.ingest(&pkt, Some(&ks), z, Some(&mut on_strip))
        );
        let mut pkt = seal_data(&mut ks, profile, 1, 0, protocol::flags::AUTH, &data);
        pkt.push(0);
        assert_eq!(
            Err(Status::Invalid.into()),
            rx.ingest(&pkt, Some(&ks), z, Some(&mut on_strip))
        );
        assert_eq!(0, count);
    }

    #[test]
    fn a_closed_key_schedule_is_a_state_error_and_a_report_below_the_watermark_is_old() {
        let mut ks = test_keys(SID);
        let profile = CodecProfile::Avc422 as u8;
        let mut rx = Receiver::new(&cfg(profile, 1, 4096)).unwrap();
        let data = [0u8; 100];
        let pkt = seal_data(
            &mut ks,
            profile,
            1,
            0,
            protocol::flags::AUTH | protocol::flags::IDR,
            &data,
        );
        rx.ingest(&pkt, Some(&ks), 0, None).unwrap();

        assert_eq!(Err(Status::Invalid.into()), rx.report_decode(1, 1, true));
        assert_eq!(Err(Status::P2Old.into()), rx.report_decode(99, 0, true));
        rx.report_decode(1, 0, false).unwrap();
        assert!(rx.track[0].stale);
        let idr2 = seal_data(
            &mut ks,
            profile,
            2,
            0,
            protocol::flags::AUTH | protocol::flags::IDR,
            &data,
        );
        rx.ingest(&idr2, Some(&ks), 0, None).unwrap();
        rx.expire(3);
        assert_eq!(Err(Status::P2Old.into()), rx.report_decode(2, 0, true));

        ks.zeroize_all();
        assert_eq!(
            Err(Status::State.into()),
            rx.ingest(&pkt, Some(&ks), 0, None)
        );
    }

    #[test]
    fn spread_window_recovers_every_five_packet_burst_with_unchanged_datagrams() {
        use crate::media::sender::{self, BurstWindow, FecMode, Strip};
        let profile = CodecProfile::JpegXs422 as u8;
        let mut rx_cfg = cfg(profile, 3, 33_333);
        rx_cfg.enable_burst_fec = true;
        let tx_cfg = sender::Config {
            session_id: SID,
            profile,
            strip_count: 3,
            mtu_width: 1390,
            flags: protocol::flags::AUTH | protocol::flags::ENCRYPTED,
            use_lpt: false,
        };
        let payloads = [3704, 29_630, 33_333]
            .map(|len| (0..len).map(|i| (i * 31 + len) as u8).collect::<Vec<_>>());
        let strips: [_; 3] = std::array::from_fn(|id| Strip {
            strip_id: id as u8,
            data: &payloads[id],
            is_idr: true,
            est_decode_us: 0,
        });
        let mut ordinary = Vec::new();
        let mut spread = Vec::new();
        let size = protocol::BurstGroupSize::G8;
        let mut normal_keys = test_keys(SID);
        for strip in &strips {
            sender::send_strip_with_fec(
                &tx_cfg,
                Some(&mut normal_keys),
                1,
                1500,
                strip,
                strip.strip_id == 2,
                FecMode::BurstXor {
                    group_size: size,
                    interleaved: true,
                },
                &mut |p| {
                    ordinary.push(p.to_vec());
                    Ok(())
                },
            )
            .unwrap();
        }
        BurstWindow::default()
            .send(
                &tx_cfg,
                &mut test_keys(SID),
                1,
                1500,
                &strips,
                true,
                size,
                &mut |p| {
                    spread.push(p.to_vec());
                    Ok(())
                },
            )
            .unwrap();
        // 3 + 22 + 24 originals and 1 + 3 + 3 repair packets.
        assert_eq!(spread.len(), 56);
        assert!(!ordinary.iter().eq(&spread));
        ordinary.sort_unstable();
        let mut all = spread.clone();
        all.sort_unstable();
        assert!(ordinary.iter().eq(&all));
        let keys = test_keys(SID);
        for missing in 0..=spread.len() - 5 {
            let mut rx = Receiver::new(&rx_cfg).unwrap();
            let mut completed = 0;
            for (index, packet) in spread.iter().enumerate() {
                if (missing..missing + 5).contains(&index) {
                    continue;
                }
                let result = rx.ingest(
                    packet,
                    Some(&keys),
                    index as u64,
                    Some(&mut |strip| {
                        assert_eq!((strip.frame_id, strip.pts_90khz), (1, 1500));
                        assert!(strip.data == payloads[usize::from(strip.strip_id)]);
                        completed += 1;
                    }),
                );
                if result != Err(Status::P2Dup.into()) {
                    result.unwrap();
                }
            }
            assert_eq!(completed, 3, "burst starting at {missing}");
            assert_eq!(rx.feedback(1).completed_mask, 0b111);
        }
    }

    #[test]
    fn burst_parity_recovers_contiguous_burst_loss_and_out_of_order_parity() {
        use crate::media::sender::{self, FecMode, Strip};
        let mut tx_ks = test_keys(SID);
        let rx_ks = test_keys(SID);
        let profile = CodecProfile::Raw as u8;
        let strip_len = 73 * 1390 + 321; // 74 fragments (short final fragment)
        let mut payload = vec![0u8; strip_len];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 131 + 17) & 0xFF) as u8;
        }
        let tx_cfg = sender::Config {
            session_id: SID,
            profile,
            strip_count: 1,
            mtu_width: 1390,
            flags: protocol::flags::AUTH | protocol::flags::ENCRYPTED,
            use_lpt: false,
        };
        let mut pkts = Vec::new();
        sender::send_strip_with_fec(
            &tx_cfg,
            Some(&mut tx_ks),
            1,
            1500,
            &Strip {
                strip_id: 0,
                data: &payload,
                is_idr: true,
                est_decode_us: 0,
            },
            true,
            FecMode::BurstXor {
                group_size: protocol::BurstGroupSize::G8,
                interleaved: true,
            },
            &mut |p| {
                pkts.push(p.to_vec());
                Ok(())
            },
        )
        .unwrap();

        // 74 originals + ceil(74/8) = 10 interleaved burst parity packets.
        assert_eq!(84, pkts.len());

        // Receiver with enable_burst_fec: false must reject BURST_PARITY.
        let mut legacy_rx = Receiver::new(&cfg(profile, 1, strip_len as u32)).unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            legacy_rx.ingest(&pkts[74], Some(&rx_ks), 0, None)
        );

        // Drop a 10-packet contiguous burst (including the short final frag 73!).
        let mut rx_cfg = cfg(profile, 1, strip_len as u32);
        rx_cfg.enable_burst_fec = true;
        let mut rx = Receiver::new(&rx_cfg).unwrap();
        let mut got = Vec::new();
        let mut was_repaired = false;
        // Feed parity packets FIRST to verify out-of-order recovery.
        for p in &pkts[74..] {
            rx.ingest(p, Some(&rx_ks), 0, None).unwrap();
        }
        // Duplicate parity must be rejected.
        assert_eq!(
            Err(Status::P2Dup.into()),
            rx.ingest(&pkts[74], Some(&rx_ks), 0, None)
        );
        for (idx, p) in pkts[..74].iter().enumerate() {
            if (64..74).contains(&idx) {
                continue;
            }
            rx.ingest(
                p,
                Some(&rx_ks),
                0,
                Some(&mut |ev| {
                    was_repaired = ev.repaired;
                    got = ev.data.to_vec();
                }),
            )
            .unwrap();
        }
        assert!(was_repaired);
        assert_eq!(payload, got);
        let fb = rx.feedback(1);
        assert_eq!(1, fb.completed_mask);
        assert_eq!(1, fb.repaired_mask);
        assert_eq!(FecHint::BurstInterleaved as u8, fb.fec_hint);
    }

    #[test]
    fn burst_parity_rejects_mixing_with_legacy_strip_parity() {
        use crate::media::sender::{self, FecMode, Strip};
        let mut tx_ks = test_keys(SID);
        let rx_ks = test_keys(SID);
        let profile = CodecProfile::Raw as u8;
        let payload = vec![0x42u8; 5000];
        let tx_cfg = sender::Config {
            session_id: SID,
            profile,
            strip_count: 1,
            mtu_width: 1390,
            flags: protocol::flags::AUTH,
            use_lpt: false,
        };
        let mut strip_pkts = Vec::new();
        sender::send_strip_with_fec(
            &tx_cfg,
            Some(&mut tx_ks),
            1,
            0,
            &Strip {
                strip_id: 0,
                data: &payload,
                is_idr: true,
                est_decode_us: 0,
            },
            true,
            FecMode::StripXor,
            &mut |p| {
                strip_pkts.push(p.to_vec());
                Ok(())
            },
        )
        .unwrap();
        let mut burst_pkts = Vec::new();
        sender::send_strip_with_fec(
            &tx_cfg,
            Some(&mut tx_ks),
            1,
            0,
            &Strip {
                strip_id: 0,
                data: &payload,
                is_idr: true,
                est_decode_us: 0,
            },
            true,
            FecMode::BurstXor {
                group_size: protocol::BurstGroupSize::G4,
                interleaved: false,
            },
            &mut |p| {
                burst_pkts.push(p.to_vec());
                Ok(())
            },
        )
        .unwrap();

        let mut rx_cfg = cfg(profile, 1, 5000);
        rx_cfg.enable_burst_fec = true;
        let mut rx = Receiver::new(&rx_cfg).unwrap();
        rx.ingest(strip_pkts.last().unwrap(), Some(&rx_ks), 0, None)
            .unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            rx.ingest(burst_pkts.last().unwrap(), Some(&rx_ks), 0, None)
        );
    }
}
