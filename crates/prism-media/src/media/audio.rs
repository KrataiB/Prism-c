//! P2.1 audio receiver and lip-sync helper (specification 7.4).

use prism_core::protocol::MsgType;
use prism_core::types::frame_diff;
use prism_core::{Result, Status};

use super::keys::MediaContext;
use super::wire;
use crate::util::FragBitmap;

/// Cumulative delivery counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub lost_frames: u64,
    pub delivered_frames: u64,
}

/// A completed audio frame; `data` borrows the receiver buffer.
#[derive(Clone, Copy, Debug)]
pub struct Completed<'a> {
    pub seq: u32,
    pub pts: u32,
    pub codec: u8,
    pub data: &'a [u8],
}

/// Audio reassembly state.
pub struct AudioReceiver {
    session_id: u32,
    require_auth: bool,
    highest: Option<u32>,
    slots: Vec<Slot>,
    lost_frames: u64,
    delivered_frames: u64,
}

#[derive(Default)]
struct Slot {
    seq: Option<u32>,
    pts: u32,
    codec: u8,
    size: u32,
    mtu: u16,
    frags: u16,
    received: u16,
    seen: FragBitmap<256>,
    buf: Vec<u8>,
}

impl AudioReceiver {
    /// Allocate an audio receiver with a `max_frame_bytes` reassembly buffer.
    /// `max_frame_bytes` must be `1..=2046*8932`.
    ///
    /// # Errors
    /// [`Status::Invalid`] for an out-of-range size, [`Status::OutOfMemory`]
    /// when the buffer cannot be reserved.
    pub fn new(session_id: u32, require_auth: bool, max_frame_bytes: usize) -> Result<Self> {
        Self::allocate(session_id, require_auth, max_frame_bytes, 1)
    }

    /// Allocate a four-sequence reassembly window. Unlike [`Self::new`],
    /// this accepts interleaved audio frames. Frames are returned on
    /// completion. Order them by PTS before playout. A partial frame is
    /// counted lost when it falls outside the four most recent sequences.
    /// Only registered audio codecs are accepted in this mode.
    ///
    /// # Errors
    /// Same as [`Self::new`]. Four buffers of `max_frame_bytes` are reserved.
    pub fn with_reordering(
        session_id: u32,
        require_auth: bool,
        max_frame_bytes: usize,
    ) -> Result<Self> {
        Self::allocate(session_id, require_auth, max_frame_bytes, 4)
    }

    fn allocate(
        session_id: u32,
        require_auth: bool,
        max_frame_bytes: usize,
        count: usize,
    ) -> Result<Self> {
        let max = usize::from(prism_core::protocol::P2_MAX_FRAGS)
            * usize::from(prism_core::protocol::P2_MAX_MTU_WIDTH);
        if max_frame_bytes == 0 || max_frame_bytes > max {
            return Err(Status::Invalid.into());
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(count)
            .map_err(|_| Status::OutOfMemory)?;
        for _ in 0..count {
            let mut buf = Vec::new();
            buf.try_reserve_exact(max_frame_bytes)
                .map_err(|_| Status::OutOfMemory)?;
            buf.resize(max_frame_bytes, 0);
            slots.push(Slot {
                buf,
                ..Slot::default()
            });
        }
        Ok(Self {
            session_id,
            require_auth,
            highest: None,
            slots,
            lost_frames: 0,
            delivered_frames: 0,
        })
    }

    #[must_use]
    pub const fn stats(&self) -> Stats {
        Stats {
            lost_frames: self.lost_frames,
            delivered_frames: self.delivered_frames,
        }
    }

    /// Ingest one AUDIO datagram.
    ///
    /// # Errors
    /// Propagates [`wire::open_packet`] errors, plus [`Status::Invalid`] for
    /// a non-audio message, a foreign session or inconsistent metadata.
    pub fn ingest(
        &mut self,
        pkt: &[u8],
        ks: Option<&MediaContext>,
        now_ns: u64,
    ) -> Result<Option<Completed<'_>>> {
        let mut scratch = [0u8; wire::MAX_MTU_WIDTH];
        let (hdr, payload) =
            wire::open_packet(pkt, ks, 0, now_ns, self.require_auth, &mut scratch)?;
        let pay_len = payload.len();
        if hdr.msg_type != MsgType::AUDIO.0 || hdr.session_id != self.session_id {
            return Err(Status::Invalid.into());
        }
        if self.slots.len() > 1 {
            prism_core::protocol::AudioCodec::try_from(hdr.codec_profile)?;
        }
        if hdr.strip_id != 0
            || hdr.strip_size == 0
            || hdr.strip_size as usize > self.slots[0].buf.len()
        {
            return Err(Status::Invalid.into());
        }
        let n = wire::frag_count(hdr.strip_size, hdr.mtu_width);
        if n == 0 || hdr.frag_idx >= n {
            return Err(Status::Invalid.into());
        }
        let off: u32 = u32::from(hdr.frag_idx) * u32::from(hdr.mtu_width);
        let rem: u32 = hdr.strip_size - off;
        let expected: usize = usize::min(usize::from(hdr.mtu_width), rem as usize);
        if pay_len != expected {
            return Err(Status::Invalid.into());
        }

        // Validate and open the packet before letting its sequence evict
        // anything. Both supported sizes divide the 32-bit sequence space.
        let width = i32::try_from(self.slots.len()).map_err(|_| Status::Invalid)?;
        let seq = hdr.frame_id;
        if let Some(highest) = self.highest
            && frame_diff(seq, highest) <= -width
        {
            return Ok(None);
        }
        if self
            .highest
            .is_none_or(|highest| frame_diff(seq, highest) > 0)
        {
            for slot in &mut self.slots {
                if slot
                    .seq
                    .is_some_and(|id| seq.wrapping_sub(id) >= width as u32)
                {
                    self.lost_frames += u64::from(slot.received < slot.frags);
                    slot.seq = None;
                }
            }
            self.highest = Some(seq);
        }
        let index = seq as usize % self.slots.len();
        let slot = &mut self.slots[index];
        if slot.seq.is_none() {
            slot.seq = Some(seq);
            slot.pts = hdr.pts_90khz;
            slot.codec = hdr.codec_profile;
            slot.size = hdr.strip_size;
            slot.mtu = hdr.mtu_width;
            slot.frags = n;
            slot.received = 0;
            slot.seen.clear();
        }
        if slot.received == slot.frags {
            return Ok(None);
        }
        if slot.seq != Some(seq)
            || hdr.strip_size != slot.size
            || hdr.mtu_width != slot.mtu
            || hdr.pts_90khz != slot.pts
            || hdr.codec_profile != slot.codec
        {
            return Err(Status::Invalid.into());
        }
        if slot.seen.get(usize::from(hdr.frag_idx)) {
            return Ok(None);
        }
        let o = off as usize;
        slot.buf[o..][..pay_len].copy_from_slice(payload);
        slot.seen.set(usize::from(hdr.frag_idx));
        slot.received += 1;
        if slot.received < slot.frags {
            return Ok(None);
        }
        self.delivered_frames += 1;
        Ok(Some(Completed {
            seq,
            pts: slot.pts,
            codec: slot.codec,
            data: &slot.buf[..slot.size as usize],
        }))
    }
}

/// Lip-sync action (7.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum LipSyncAction {
    Play = 0,
    Hold = 1,
    Drop = 2,
}

/// Decide lip sync from a signed offset (`audio_pts - video_pts`, positive
/// means audio ahead). A negative tolerance is clamped to zero.
#[must_use]
pub const fn lip_sync_decide(
    offset_ticks: i32,
    target_ticks: i32,
    tolerance_ticks: i32,
) -> LipSyncAction {
    let diff = offset_ticks as i64 - target_ticks as i64;
    let tolerance = if tolerance_ticks < 0 {
        0
    } else {
        tolerance_ticks as i64
    };
    if diff > tolerance {
        return LipSyncAction::Hold;
    }
    if diff < -tolerance {
        return LipSyncAction::Drop;
    }
    LipSyncAction::Play
}

#[cfg(test)]
mod tests {
    use super::*;
    use prism_core::protocol::{AudioCodec, flags};
    use prism_crypto::AeadAlg;

    fn test_keys(sid: u32) -> MediaContext {
        let mut master = [0u8; 32];
        let mut salt = [0u8; 32];
        for i in 0..32 {
            master[i] = (i + 1) as u8;
            salt[i] = (0xA0 + i) as u8;
        }
        MediaContext::new(&master, &salt, sid, AeadAlg::ChaCha20Poly1305, 0, 0).unwrap()
    }

    #[test]
    fn factory_bounds() {
        let arx = AudioReceiver::new(7, false, 512).unwrap();
        assert_eq!(Stats::default(), arx.stats());

        assert_eq!(
            Err(Status::Invalid.into()),
            AudioReceiver::new(7, false, 0).map(|_| ())
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            AudioReceiver::new(
                7,
                false,
                usize::from(prism_core::protocol::P2_MAX_FRAGS)
                    * usize::from(prism_core::protocol::P2_MAX_MTU_WIDTH)
                    + 1
            )
            .map(|_| ())
        );
    }

    #[test]
    fn fragment_metadata_must_be_consistent_across_a_frame() {
        let mut arx = AudioReceiver::new(7, false, 512).unwrap();
        let payload = [0u8; 256];
        let mut packet = [0u8; 512];
        let mut hdr = wire::Header {
            msg_type: MsgType::AUDIO.0,
            session_id: 7,
            frame_id: 1,
            pts_90khz: 900,
            strip_size: 512,
            mtu_width: 256,
            ..wire::Header::default()
        };
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        assert!(arx.ingest(&packet[..len], None, 0).unwrap().is_none());
        hdr.frag_idx = 1;
        hdr.pts_90khz += 1;
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            arx.ingest(&packet[..len], None, 0).map(|_| ())
        );
        hdr.pts_90khz -= 1;
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        let done = arx.ingest(&packet[..len], None, 0).unwrap().unwrap();
        assert_eq!(1, done.seq);
        assert_eq!(900, done.pts);
        assert_eq!(512, done.data.len());
    }

    #[test]
    fn interleaved_audio_survives_four_sequences_across_wrap() {
        let mut rx = AudioReceiver::with_reordering(7, false, 512).unwrap();
        let mut packet = [0u8; 512];
        let mut send = |seq: u32, part: u16| {
            let hdr = wire::Header {
                msg_type: MsgType::AUDIO.0,
                session_id: 7,
                frame_id: seq,
                pts_90khz: seq.wrapping_mul(1500),
                strip_size: 512,
                frag_idx: part,
                mtu_width: 256,
                ..wire::Header::default()
            };
            let payload = [((seq & 7) * 2 + u32::from(part)) as u8; 256];
            let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
            rx.ingest(&packet[..len], None, 0).unwrap().map(|done| {
                assert_eq!((done.seq, done.pts), (seq, seq.wrapping_mul(1500)));
                (done.data[0], done.data[511])
            })
        };
        for seq in [u32::MAX - 1, 0, 1, u32::MAX] {
            assert_eq!(send(seq, 1), None);
            assert_eq!(send(seq, 1), None);
        }
        assert_eq!(send(0, 0), Some((0, 1)));
        assert_eq!(send(u32::MAX, 0), Some((14, 15)));
        assert_eq!(send(u32::MAX - 1, 0), Some((12, 13)));
        assert_eq!(send(0, 0), None);
        assert_eq!(send(5, 0), None);
        assert_eq!(send(1, 0), None);
        assert_eq!(send(5, 1), Some((10, 11)));
        assert_eq!(
            rx.stats(),
            Stats {
                lost_frames: 1,
                delivered_frames: 4
            }
        );
    }

    #[test]
    fn invalid_audio_does_not_move_the_reordering_window() {
        let mut rx = AudioReceiver::with_reordering(7, false, 512).unwrap();
        let mut packet = [0u8; 512];
        for (seq, part, size) in [(1, 0, 512), (13, 0, 768), (14, 0, 512), (1, 1, 512)] {
            let hdr = wire::Header {
                msg_type: MsgType::AUDIO.0,
                session_id: 7,
                frame_id: seq,
                codec_profile: if seq == 14 { 7 } else { 0 },
                strip_size: size,
                frag_idx: part,
                mtu_width: 256,
                ..wire::Header::default()
            };
            let len = wire::seal_packet(&hdr, None, 0, &[23; 256], &mut packet).unwrap();
            let result = rx.ingest(&packet[..len], None, 0);
            if seq > 1 {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap().is_some(), part == 1);
            }
        }
        assert_eq!(rx.stats().lost_frames, 0);
    }

    #[test]
    fn partial_frame_is_discarded_and_counted_lost_when_a_newer_sequence_arrives() {
        let mut ks = test_keys(0x7777_7777);
        let mut arx = AudioReceiver::new(0x7777_7777, true, 4096).unwrap();

        let mut apay = [0u8; 600];
        for (i, b) in apay.iter_mut().enumerate() {
            *b = (i & 0xFF) as u8;
        }
        let mut hdr = wire::Header {
            msg_type: MsgType::AUDIO.0,
            flags: flags::AUTH | flags::ENCRYPTED,
            codec_profile: AudioCodec::Lpcm16 as u8,
            session_id: 0x7777_7777,
            frame_id: 1,
            pts_90khz: 1920,
            strip_id: 0,
            frag_idx: 0,
            mtu_width: 300,
            strip_size: 600,
            ..wire::Header::default()
        };
        let mut apkt = [0u8; 1024];
        let aplen = wire::seal_packet(&hdr, Some(&mut ks), 0, &apay[..300], &mut apkt).unwrap();
        assert!(
            arx.ingest(&apkt[..aplen], Some(&ks), 1_000_000_000)
                .unwrap()
                .is_none()
        );

        hdr.frame_id = 2;
        hdr.mtu_width = 600;
        let aplen = wire::seal_packet(&hdr, Some(&mut ks), 0, &apay, &mut apkt).unwrap();
        let done = arx
            .ingest(&apkt[..aplen], Some(&ks), 1_000_000_000)
            .unwrap()
            .unwrap();
        assert_eq!(2, done.seq);
        assert_eq!(&apay[..], done.data);

        let stats = arx.stats();
        assert_eq!(1, stats.lost_frames);
        assert_eq!(1, stats.delivered_frames);
    }

    #[test]
    fn duplicates_and_old_sequences_are_dropped_silently() {
        let mut arx = AudioReceiver::new(7, false, 512).unwrap();
        let payload = [1u8; 256];
        let mut packet = [0u8; 512];
        let mut hdr = wire::Header {
            msg_type: MsgType::AUDIO.0,
            session_id: 7,
            frame_id: 5,
            strip_size: 256,
            mtu_width: 256,
            ..wire::Header::default()
        };
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        assert!(arx.ingest(&packet[..len], None, 0).unwrap().is_some());
        assert!(arx.ingest(&packet[..len], None, 0).unwrap().is_none());
        hdr.frame_id = 6;
        hdr.strip_size = 512;
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        assert!(arx.ingest(&packet[..len], None, 0).unwrap().is_none());
        assert!(arx.ingest(&packet[..len], None, 0).unwrap().is_none());
    }

    #[test]
    fn malformed_audio_datagrams_are_rejected() {
        let mut arx = AudioReceiver::new(7, false, 512).unwrap();
        let payload = [0u8; 256];
        let mut packet = [0u8; 512];
        let mut hdr = wire::Header {
            msg_type: MsgType::AUDIO.0,
            session_id: 7,
            frame_id: 1,
            strip_size: 512,
            mtu_width: 256,
            ..wire::Header::default()
        };
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            arx.ingest(&packet[..len - 1], None, 0).map(|_| ())
        );
        let mut other = AudioReceiver::new(8, false, 512).unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            other.ingest(&packet[..len], None, 0).map(|_| ())
        );
        hdr.strip_id = 1;
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            arx.ingest(&packet[..len], None, 0).map(|_| ())
        );
        hdr.strip_id = 0;
        hdr.strip_size = 0;
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            arx.ingest(&packet[..len], None, 0).map(|_| ())
        );
        hdr.strip_size = 256;
        hdr.frag_idx = 1;
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            arx.ingest(&packet[..len], None, 0).map(|_| ())
        );
    }

    #[test]
    fn require_auth_rejects_unauthenticated_audio() {
        let mut arx = AudioReceiver::new(7, true, 512).unwrap();
        let payload = [0u8; 256];
        let mut packet = [0u8; 512];
        let hdr = wire::Header {
            msg_type: MsgType::AUDIO.0,
            session_id: 7,
            frame_id: 1,
            strip_size: 256,
            mtu_width: 256,
            ..wire::Header::default()
        };
        let len = wire::seal_packet(&hdr, None, 0, &payload, &mut packet).unwrap();
        assert_eq!(
            Err(Status::P2Auth.into()),
            arx.ingest(&packet[..len], None, 0).map(|_| ())
        );
    }

    #[test]
    fn lip_sync_decisions_and_extreme_offsets() {
        assert_eq!(LipSyncAction::Hold, lip_sync_decide(500, 0, 200));
        assert_eq!(LipSyncAction::Drop, lip_sync_decide(-500, 0, 200));
        assert_eq!(LipSyncAction::Play, lip_sync_decide(100, 0, 200));
        assert_eq!(LipSyncAction::Play, lip_sync_decide(200, 0, 200));
        assert_eq!(LipSyncAction::Play, lip_sync_decide(-200, 0, 200));
        assert_eq!(LipSyncAction::Hold, lip_sync_decide(1, 0, -5));
        assert_eq!(LipSyncAction::Drop, lip_sync_decide(-1, 0, -5));
        assert_eq!(LipSyncAction::Play, lip_sync_decide(0, 0, -5));
        assert_eq!(LipSyncAction::Hold, lip_sync_decide(i32::MAX, i32::MIN, 1));
        assert_eq!(LipSyncAction::Drop, lip_sync_decide(i32::MIN, i32::MAX, 1));
    }
}
