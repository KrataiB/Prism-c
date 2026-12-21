//! P2.1 epoch key schedule (specification 7.7, 8.8, 8.10).
//!
//! Secret key bytes and expanded [`AeadKey`] cipher schedules are kept private
//! inside [`MediaContext`], cached per epoch and direction so steady-state
//! packet handling runs zero HKDF calls and zero key expansions. Rotation
//! advances the epoch label modulo 16 while a generation counter keeps
//! derivations distinct across label wraps.

use prism_core::{Result, Status};
use prism_crypto::{self, AeadAlg, AeadKey, Zeroizing};
use zeroize::Zeroize as _;

pub const EPOCH_MAX_NS: u64 = 60 * 60 * 1_000_000_000; // 1 hour
pub const EPOCH_MAX_PKTS: u64 = 1 << 30; // 2^30 packets
pub const DEFAULT_GRACE_NS: u64 = 10 * 1_000_000_000;
pub const SESSION_MAX_NS: u64 = 24 * 60 * 60 * 1_000_000_000;
pub const SESSION_MAX_PKTS: u64 = 1 << 31;

/// Cached AEAD cipher schedules for one epoch (slot 0 is shared when
/// `use_dir_keys` is false; slots 0 and 1 hold direction keys otherwise).
#[derive(Clone, Default)]
struct EpochCiphers {
    slots: [Option<AeadKey>; 2],
}

impl EpochCiphers {
    fn clear(&mut self) {
        self.slots = [None, None];
    }

    fn build(
        alg: AeadAlg,
        key_len: usize,
        epoch_key: &[u8; 32],
        use_dir_keys: bool,
    ) -> Result<Self> {
        if use_dir_keys {
            let k0 = derive_dir_key(key_len, epoch_key, 0)?;
            let k1 = derive_dir_key(key_len, epoch_key, 1)?;
            Ok(Self {
                slots: [
                    Some(AeadKey::new(alg, &k0[..key_len])?),
                    Some(AeadKey::new(alg, &k1[..key_len])?),
                ],
            })
        } else {
            Ok(Self {
                slots: [Some(AeadKey::new(alg, &epoch_key[..key_len])?), None],
            })
        }
    }

    fn get(&self, dir: u8, use_dir_keys: bool) -> Option<&AeadKey> {
        let idx = if use_dir_keys {
            usize::from(dir & 1)
        } else {
            0
        };
        self.slots[idx].as_ref()
    }
}

fn derive_dir_key(key_len: usize, epoch_key: &[u8; 32], dir: u8) -> Result<Zeroizing<[u8; 32]>> {
    let prk = prism_crypto::hkdf_extract(&[], &epoch_key[..key_len]);
    let info = [b'P', b'2', b'-', b'd', b'i', b'r', dir & 1];
    let mut out = Zeroizing::new([0u8; 32]);
    prism_crypto::hkdf_expand(&prk, &info, &mut out[..key_len])?;
    Ok(out)
}

/// Opaque, zeroized-on-drop media key schedule.
#[derive(Clone)]
pub struct MediaContext {
    alg: AeadAlg,
    /// 0 marks a closed/zeroized schedule.
    key_len: usize,
    session_id: u32,
    prk: Zeroizing<[u8; 32]>,
    current_epoch: u8,
    epoch_gen: u32,
    epoch_wraps: u32,
    cur_key: Zeroizing<[u8; 32]>,
    cur_ciphers: EpochCiphers,
    session_start_ns: u64,
    epoch_start_ns: u64,
    epoch_pkt_count: u64,
    session_pkt_count: u64,
    grace_ns: u64,
    has_prev_epoch: bool,
    prev_epoch: u8,
    prev_key: Zeroizing<[u8; 32]>,
    prev_ciphers: EpochCiphers,
    grace_deadline_ns: u64,
    rehandshake_required: bool,
    use_dir_keys: bool,
}

impl Default for MediaContext {
    fn default() -> Self {
        Self {
            alg: AeadAlg::Aes128Gcm,
            key_len: 0,
            session_id: 0,
            prk: Zeroizing::new([0; 32]),
            current_epoch: 0,
            epoch_gen: 0,
            epoch_wraps: 0,
            cur_key: Zeroizing::new([0; 32]),
            cur_ciphers: EpochCiphers::default(),
            session_start_ns: 0,
            epoch_start_ns: 0,
            epoch_pkt_count: 0,
            session_pkt_count: 0,
            grace_ns: 0,
            has_prev_epoch: false,
            prev_epoch: 0,
            prev_key: Zeroizing::new([0; 32]),
            prev_ciphers: EpochCiphers::default(),
            grace_deadline_ns: 0,
            rehandshake_required: false,
            use_dir_keys: false,
        }
    }
}

impl MediaContext {
    /// Initializes the schedule from the P3-derived master and media salt
    /// (8.8). AES-256-GCM is rejected: P2.1 uses AES-128-GCM or
    /// ChaCha20-Poly1305. A zero session id becomes 1 and a zero grace period
    /// becomes the 10 s default.
    ///
    /// # Errors
    /// [`Status::Invalid`] for an unsupported algorithm.
    pub fn new(
        master: &[u8; 32],
        media_salt: &[u8; 32],
        session_id: u32,
        alg: AeadAlg,
        grace_ns: u64,
        now_ns: u64,
    ) -> Result<Self> {
        if alg == AeadAlg::Aes256Gcm {
            return Err(Status::Invalid.into());
        }
        let key_len = prism_crypto::aead_key_length(alg);
        let mut ks = Self::default();
        ks.alg = alg;
        ks.key_len = key_len;
        ks.session_id = if session_id == 0 { 1 } else { session_id };
        ks.session_start_ns = now_ns;
        ks.epoch_start_ns = now_ns;
        ks.grace_ns = if grace_ns == 0 {
            DEFAULT_GRACE_NS
        } else {
            grace_ns
        };
        ks.prk = prism_crypto::hkdf_extract(media_salt, master);
        let mut key = Zeroizing::new([0u8; 32]);
        ks.derive_epoch(0, 0, &mut key)
            .inspect_err(|_| ks.zeroize_all())?;
        ks.cur_ciphers =
            EpochCiphers::build(alg, key_len, &key, false).inspect_err(|_| ks.zeroize_all())?;
        ks.cur_key = key;
        Ok(ks)
    }

    /// Enables or disables per-direction keys (8.8), rebuilding cached cipher
    /// schedules immediately.
    ///
    /// # Errors
    /// [`Status::State`] when the context is closed.
    pub fn set_use_dir_keys(&mut self, enable: bool) -> Result<()> {
        if self.key_len == 0 {
            return Err(Status::State.into());
        }
        if self.use_dir_keys == enable {
            return Ok(());
        }
        let cur = EpochCiphers::build(self.alg, self.key_len, &self.cur_key, enable)?;
        let prev = if self.has_prev_epoch {
            EpochCiphers::build(self.alg, self.key_len, &self.prev_key, enable)?
        } else {
            EpochCiphers::default()
        };
        self.use_dir_keys = enable;
        self.cur_ciphers = cur;
        self.prev_ciphers = prev;
        Ok(())
    }

    #[must_use]
    pub const fn alg(&self) -> AeadAlg {
        self.alg
    }

    #[must_use]
    pub const fn key_len(&self) -> usize {
        self.key_len
    }

    #[must_use]
    pub const fn session_id(&self) -> u32 {
        self.session_id
    }

    #[must_use]
    pub const fn current_epoch(&self) -> u8 {
        self.current_epoch
    }

    #[must_use]
    pub const fn epoch_start_ns(&self) -> u64 {
        self.epoch_start_ns
    }

    #[must_use]
    pub const fn session_start_ns(&self) -> u64 {
        self.session_start_ns
    }

    #[must_use]
    pub const fn grace_ns(&self) -> u64 {
        self.grace_ns
    }

    #[must_use]
    pub const fn epoch_wraps(&self) -> u32 {
        self.epoch_wraps
    }

    #[must_use]
    pub const fn session_pkt_count(&self) -> u64 {
        self.session_pkt_count
    }

    pub fn set_session_pkt_count(&mut self, count: u64) {
        self.session_pkt_count = count;
    }

    #[must_use]
    pub const fn rehandshake_required(&self) -> bool {
        self.rehandshake_required
    }

    pub fn mark_rehandshake_required(&mut self) {
        self.rehandshake_required = true;
    }

    /// Snapshot of the schedule for status reporting. A zeroized schedule is
    /// a closed context and reports [`Status::State`].
    ///
    /// # Errors
    /// [`Status::State`] when the context is closed.
    pub fn info(&self) -> Result<Info> {
        if self.key_len == 0 {
            return Err(Status::State.into());
        }
        Ok(Info {
            session_id: self.session_id,
            key_epoch: self.current_epoch,
            rehandshake_required: self.rehandshake_required,
        })
    }

    /// Raw bytes of the current epoch key for interop vector printing only.
    #[cfg(any(test, feature = "test-util"))]
    #[must_use]
    pub fn current_key_for_test(&self) -> &[u8] {
        &self.cur_key[..self.key_len]
    }

    /// Derives the key for an epoch label and generation:
    /// `HKDF-Expand(prk, "P2-epoch" || epoch || session_id [|| gen], key_len)`
    /// (7.7, 8.8). The generation is appended only when nonzero so the first
    /// epoch matches the spec's three-field info exactly.
    ///
    /// # Errors
    /// [`Status::State`] when closed; [`Status::Invalid`] on HKDF bounds failure.
    pub fn derive_epoch(&self, epoch: u8, generation: u32, out_key: &mut [u8; 32]) -> Result<()> {
        if self.key_len == 0 {
            return Err(Status::State.into());
        }
        let mut info = [0u8; 8 + 1 + 4 + 4];
        info[0..8].copy_from_slice(b"P2-epoch");
        info[8] = epoch & 0x0F;
        info[9..13].copy_from_slice(&self.session_id.to_be_bytes());
        let info_len = if generation > 0 {
            info[13..17].copy_from_slice(&generation.to_be_bytes());
            17
        } else {
            13
        };
        *out_key = [0; 32];
        prism_crypto::hkdf_expand(&self.prk, &info[..info_len], &mut out_key[..self.key_len])?;
        Ok(())
    }

    /// Pre-expanded AEAD cipher schedule for outbound packets on the current epoch.
    pub(crate) fn send_cipher(&self, dir: u8) -> Result<&AeadKey> {
        if self.key_len == 0 {
            return Err(Status::State.into());
        }
        self.cur_ciphers
            .get(dir, self.use_dir_keys)
            .ok_or_else(|| Status::State.into())
    }

    /// Pre-expanded AEAD cipher schedule for inbound packets on `epoch` at `now_ns`.
    pub(crate) fn open_cipher(&self, epoch: u8, dir: u8, now_ns: u64) -> Result<&AeadKey> {
        if self.key_len == 0 {
            return Err(Status::State.into());
        }
        let ciphers = if epoch == self.current_epoch {
            &self.cur_ciphers
        } else if self.has_prev_epoch
            && epoch == self.prev_epoch
            && now_ns <= self.grace_deadline_ns
        {
            &self.prev_ciphers
        } else {
            return Err(Status::P2Auth.into());
        };
        ciphers
            .get(dir, self.use_dir_keys)
            .ok_or_else(|| Status::State.into())
    }

    /// Records one sent authenticated packet and triggers rehandshake when
    /// packet budgets are exhausted (spec 8.10).
    pub(crate) fn record_sent(&mut self) {
        self.epoch_pkt_count = self.epoch_pkt_count.saturating_add(1);
        self.session_pkt_count = self.session_pkt_count.saturating_add(1);
        if self.epoch_pkt_count >= EPOCH_MAX_PKTS || self.session_pkt_count >= SESSION_MAX_PKTS {
            self.rehandshake_required = true;
        }
    }

    /// Looks up the raw key bytes for an epoch accepted at `now_ns`.
    ///
    /// # Errors
    /// [`Status::State`] when closed, [`Status::P2Auth`] for any other epoch.
    #[cfg(test)]
    pub(crate) fn lookup(&self, epoch: u8, dir: u8, now_ns: u64) -> Result<Zeroizing<[u8; 32]>> {
        if self.key_len == 0 {
            return Err(Status::State.into());
        }
        let base = if epoch == self.current_epoch {
            &self.cur_key
        } else if self.has_prev_epoch
            && epoch == self.prev_epoch
            && now_ns <= self.grace_deadline_ns
        {
            &self.prev_key
        } else {
            return Err(Status::P2Auth.into());
        };
        if self.use_dir_keys {
            return derive_dir_key(self.key_len, base, dir);
        }
        let mut out = Zeroizing::new([0u8; 32]);
        out[..self.key_len].copy_from_slice(&base[..self.key_len]);
        Ok(out)
    }

    /// Rotates to the next epoch: demotes the current key to the grace window
    /// and derives the next generation. Two epoch wraps, or 24 hours, force a
    /// rehandshake (8.10).
    ///
    /// # Errors
    /// [`Status::State`] when closed, or derivation failures.
    pub fn rotate(&mut self, now_ns: u64) -> Result<()> {
        if self.key_len == 0 {
            return Err(Status::State.into());
        }
        let next_epoch = (self.current_epoch + 1) & 0x0F;
        let next_gen = self.epoch_gen.checked_add(1).ok_or(Status::State)?;
        let mut next_key = Zeroizing::new([0u8; 32]);
        self.derive_epoch(next_epoch, next_gen, &mut next_key)?;
        let next_ciphers =
            EpochCiphers::build(self.alg, self.key_len, &next_key, self.use_dir_keys)?;

        self.prev_key = core::mem::replace(&mut self.cur_key, next_key);
        self.prev_ciphers = core::mem::replace(&mut self.cur_ciphers, next_ciphers);
        self.prev_epoch = self.current_epoch;
        self.has_prev_epoch = true;
        self.grace_deadline_ns = now_ns.saturating_add(self.grace_ns);

        self.current_epoch = next_epoch;
        self.epoch_gen = next_gen;
        self.epoch_start_ns = now_ns;
        self.epoch_pkt_count = 0;

        if next_epoch == 0 {
            self.epoch_wraps = self.epoch_wraps.saturating_add(1);
            if self.epoch_wraps >= 2 {
                self.rehandshake_required = true;
            }
        }
        if now_ns >= self.session_start_ns && now_ns - self.session_start_ns >= SESSION_MAX_NS {
            self.rehandshake_required = true;
        }
        Ok(())
    }

    /// Rotation triggers (7.7): one hour, `2^30` packets, or a frame id close
    /// to its 32-bit wrap.
    #[must_use]
    pub const fn needs_rotation(&self, now_ns: u64, current_frame_id: u32) -> bool {
        if now_ns >= self.epoch_start_ns && now_ns - self.epoch_start_ns >= EPOCH_MAX_NS {
            return true;
        }
        if self.epoch_pkt_count >= EPOCH_MAX_PKTS {
            return true;
        }
        current_frame_id >= 0xFFFF_F000
    }

    /// Wipes all secret material and marks the context closed (`key_len = 0`).
    pub fn zeroize_all(&mut self) {
        self.prk.zeroize();
        self.cur_key.zeroize();
        self.prev_key.zeroize();
        self.cur_ciphers.clear();
        self.prev_ciphers.clear();
        self.has_prev_epoch = false;
        self.key_len = 0;
        self.current_epoch = 0;
        self.prev_epoch = 0;
    }
}

impl Drop for MediaContext {
    fn drop(&mut self) {
        self.zeroize_all();
    }
}

/// Public snapshot of the schedule state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info {
    pub session_id: u32,
    pub key_epoch: u8,
    pub rehandshake_required: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS_PER_S: u64 = 1_000_000_000;

    fn test_master() -> [u8; 32] {
        let mut m = [0u8; 32];
        for (i, b) in m.iter_mut().enumerate() {
            *b = (i + 1) as u8;
        }
        m
    }

    fn test_salt() -> [u8; 32] {
        let mut s = [0u8; 32];
        for (i, b) in s.iter_mut().enumerate() {
            *b = (0xA0 + i) as u8;
        }
        s
    }

    #[test]
    fn init_rejects_invalid_algorithms_and_defaults_zero_ids() {
        let (master, salt) = (test_master(), test_salt());
        assert_eq!(
            Err(Status::Invalid.into()),
            MediaContext::new(&master, &salt, 3, AeadAlg::Aes256Gcm, 0, 0).map(|_| ())
        );

        let ks = MediaContext::new(&master, &salt, 0, AeadAlg::Aes128Gcm, 0, 100).unwrap();
        assert_eq!(1, ks.session_id());
        assert_eq!(16, ks.key_len());
        assert_eq!(DEFAULT_GRACE_NS, ks.grace_ns());
        assert_eq!(0, ks.current_epoch());
        assert_eq!(0, ks.epoch_gen);
    }

    #[test]
    fn epoch_derivation_is_deterministic_and_generation_separated() {
        let (master, salt) = (test_master(), test_salt());
        let ks = MediaContext::new(&master, &salt, 42, AeadAlg::ChaCha20Poly1305, 0, 0).unwrap();

        let (mut a, mut b, mut c) = ([0u8; 32], [0u8; 32], [0u8; 32]);
        ks.derive_epoch(5, 0, &mut a).unwrap();
        ks.derive_epoch(5, 0, &mut b).unwrap();
        assert_eq!(a, b);
        ks.derive_epoch(5, 1, &mut c).unwrap();
        assert_ne!(a, c);
        let aes = MediaContext::new(&master, &salt, 42, AeadAlg::Aes128Gcm, 0, 0).unwrap();
        let mut half = [0u8; 32];
        aes.derive_epoch(1, 0, &mut half).unwrap();
        assert_eq!([0u8; 16], half[16..32]);
    }

    #[test]
    fn direction_keys_differ_per_direction_and_from_the_epoch_key() {
        let (master, salt) = (test_master(), test_salt());
        let ks = MediaContext::new(&master, &salt, 7, AeadAlg::Aes128Gcm, 0, 0).unwrap();
        let k0 = derive_dir_key(ks.key_len, &ks.cur_key, 0).unwrap();
        let k1 = derive_dir_key(ks.key_len, &ks.cur_key, 1).unwrap();
        assert_ne!(k0[0..16], k1[0..16]);
        assert_ne!(k0[0..16], ks.cur_key[0..16]);
    }

    #[test]
    fn grace_window_accepts_the_previous_epoch_only_until_its_deadline() {
        let (master, salt) = (test_master(), test_salt());
        let mut ks =
            MediaContext::new(&master, &salt, 9, AeadAlg::Aes128Gcm, 5 * NS_PER_S, 0).unwrap();
        ks.rotate(100).unwrap();
        assert_eq!(1, ks.current_epoch());
        assert!(ks.has_prev_epoch);
        assert_eq!(0, ks.prev_epoch);

        ks.lookup(0, 0, 100 + 5 * NS_PER_S).unwrap();
        assert_eq!(
            Err(Status::P2Auth.into()),
            ks.lookup(0, 0, 101 + 5 * NS_PER_S)
        );
        assert_eq!(Err(Status::P2Auth.into()), ks.lookup(7, 0, 0));
    }

    #[test]
    fn rotation_triggers_on_time_packet_budget_and_frame_wrap() {
        let (master, salt) = (test_master(), test_salt());
        let mut ks = MediaContext::new(&master, &salt, 1, AeadAlg::Aes128Gcm, 0, 1000).unwrap();
        assert!(!ks.needs_rotation(1000, 0));
        assert!(ks.needs_rotation(1000 + EPOCH_MAX_NS, 0));
        ks.epoch_pkt_count = EPOCH_MAX_PKTS;
        assert!(ks.needs_rotation(1000, 0));
        ks.epoch_pkt_count = 0;
        assert!(ks.needs_rotation(1000, 0xFFFF_F000));
        assert!(!ks.needs_rotation(1000, 0xFFFF_EFFF));
    }

    #[test]
    fn second_epoch_wrap_and_session_lifetime_require_a_rehandshake() {
        let (master, salt) = (test_master(), test_salt());
        let mut ks = MediaContext::new(&master, &salt, 1, AeadAlg::Aes128Gcm, 0, 0).unwrap();
        for _ in 0..16 {
            ks.rotate(0).unwrap();
        }
        assert_eq!(1, ks.epoch_wraps());
        assert!(!ks.rehandshake_required());
        for _ in 16..32 {
            ks.rotate(0).unwrap();
        }
        assert_eq!(2, ks.epoch_wraps());
        assert!(ks.rehandshake_required());

        let mut ks2 = MediaContext::new(&master, &salt, 1, AeadAlg::Aes128Gcm, 0, 0).unwrap();
        ks2.rotate(SESSION_MAX_NS).unwrap();
        assert!(ks2.rehandshake_required());
    }

    #[test]
    fn closed_context_refuses_info_lookup_and_rotate() {
        let (master, salt) = (test_master(), test_salt());
        let mut ks = MediaContext::new(&master, &salt, 0x55, AeadAlg::Aes128Gcm, 0, 0).unwrap();
        let info = ks.info().unwrap();
        assert_eq!(0x55, info.session_id);
        assert_eq!(0, info.key_epoch);
        ks.zeroize_all();
        assert_eq!(Err(Status::State.into()), ks.info());
        assert_eq!(Err(Status::State.into()), ks.lookup(0, 0, 0));
        assert_eq!(Err(Status::State.into()), ks.rotate(1));
        assert_eq!(Err(Status::State.into()), ks.send_cipher(0).map(|_| ()));
    }
}
