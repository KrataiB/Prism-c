//! P2.1 audio receiver and lip-sync helper (specification 7.4).

use prism_core::protocol::MsgType;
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
    has_next_seq: bool,
    next_seq: u32,
    active: bool,
    cur_seq: u32,
    cur_pts: u32,
    cur_codec: u8,
    cur_size: u32,
    cur_mtu: u16,
    cur_frags: u16,
    cur_received: u16,
    seen: FragBitmap<256>,
    buf: Vec<u8>,
    lost_frames: u64,
    delivered_frames: u64,
}

impl AudioReceiver {
    /// Allocate an audio receiver with a `max_frame_bytes` reassembly buffer.
    /// `max_frame_bytes` must be `1..=2046*8932`.
    ///
    /// # Errors
    /// [`Status::Invalid`] for an out-of-range size, [`Status::OutOfMemory`]
    /// when the buffer cannot be reserved.
    pub fn new(session_id: u32, require_auth: bool, max_frame_bytes: usize) -> Result<Self> {
        let max = usize::from(prism_core::protocol::P2_MAX_FRAGS)
            * usize::from(prism_core::protocol::P2_MAX_MTU_WIDTH);
        if max_frame_bytes == 0 || max_frame_bytes > max {
            return Err(Status::Invalid.into());
        }
        let mut buf = Vec::new();
        buf.try_reserve_exact(max_frame_bytes)
            .map_err(|_| Status::OutOfMemory)?;
        buf.resize(max_frame_bytes, 0);
        Ok(Self {
            session_id,
            require_auth,
            has_next_seq: false,
            next_seq: 0,
            active: false,
            cur_seq: 0,
            cur_pts: 0,
            cur_codec: 0,
            cur_size: 0,
            cur_mtu: 0,
            cur_frags: 0,
            cur_received: 0,
            seen: FragBitmap::new(),
            buf,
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
        if hdr.strip_id != 0 || hdr.strip_size == 0 || hdr.strip_size as usize > self.buf.len() {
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

        if self.has_next_seq && prism_core::types::frame_diff(hdr.frame_id, self.next_seq) < 0 {
            return Ok(None);
        }
        if self.active && hdr.frame_id != self.cur_seq {
            if prism_core::types::frame_diff(hdr.frame_id, self.cur_seq) > 0 {
                self.lost_frames += 1;
                self.active = false;
            } else {
                return Ok(None);
            }
        }
        if !self.active {
            self.active = true;
            self.cur_seq = hdr.frame_id;
            self.cur_pts = hdr.pts_90khz;
            self.cur_codec = hdr.codec_profile;
            self.cur_size = hdr.strip_size;
            self.cur_mtu = hdr.mtu_width;
            self.cur_frags = n;
            self.cur_received = 0;
            self.seen.clear();
        }
        if hdr.strip_size != self.cur_size
            || hdr.mtu_width != self.cur_mtu
            || hdr.pts_90khz != self.cur_pts
            || hdr.codec_profile != self.cur_codec
        {
            return Err(Status::Invalid.into());
        }
        if self.seen.get(usize::from(hdr.frag_idx)) {
            return Ok(None);
        }
        let o = off as usize;
        self.buf[o..][..pay_len].copy_from_slice(&payload[..pay_len]);
        self.seen.set(usize::from(hdr.frag_idx));
        self.cur_received += 1;

        if self.cur_received < self.cur_frags {
            return Ok(None);
        }
        self.active = false;
        self.has_next_seq = true;
        self.next_seq = self.cur_seq.wrapping_add(1);
        self.delivered_frames += 1;
        let size = self.cur_size as usize;
        Ok(Some(Completed {
            seq: self.cur_seq,
            pts: self.cur_pts,
            codec: self.cur_codec,
            data: &self.buf[..size],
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
