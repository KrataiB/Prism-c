//! P3 session lifecycle (specification 8.4, 8.5, 8.8, 8.10): configuration
//! validation, handshake orchestration, retransmission, rekey, close and the
//! caller-driven tick state machine.
//!
//! A [`Session`] is `Send` (shared responder admission uses `Arc<Mutex<_>>`)
//! for exclusive `&mut` ownership transfer across threads, and zeroizes all
//! secret state on [`Session::zeroize`] and on [`Drop`].

use std::sync::{Arc, Mutex};

use prism_core::protocol;
use prism_core::types::PeerAddr;
use prism_core::{Error, RandomSource, Status};
use prism_crypto::{self, KeyPair, Zeroizing};
use prism_media::media::keys::{self, MediaContext};
use prism_media::media::wire as media;
use zeroize::Zeroize as _;

use crate::admission::{self, Admission};
use crate::control;
use crate::negotiation::{self, Params as NegParams};
use crate::noise::{self, Handshake};

/// Normative timers (8.10).
pub const INIT_TIMEOUT_NS: u64 = admission::INIT_TIMEOUT_NS;
pub const CONFIRM_TIMEOUT_NS: u64 = admission::CONFIRM_TIMEOUT_NS;
pub const IDLE_KEEPALIVE_NS: u64 = admission::IDLE_KEEPALIVE_NS;
pub const SILENCE_TIMEOUT_NS: u64 = admission::SILENCE_TIMEOUT_NS;
pub const MAX_RETRANSMITS: u32 = admission::MAX_RETRANSMITS;

const INITIAL_RETX_NS: u64 = 250 * 1_000_000;
const MAX_RETX_NS: u64 = 2 * 1_000_000_000;

/// Session states (8.10).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum State {
    #[default]
    Idle = 0,
    Initiating = 1,
    Confirming = 2,
    Established = 3,
    Rekeying = 4,
    Closing = 5,
}

/// Outcome of [`Session::on_hello_init`]: a normal `HELLO_RESP` or a stateless
/// `HELLO_RETRY` challenge, each carrying its exact encoded length in `out_pkt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelloInitOutcome {
    Resp(usize),
    Retry(usize),
}

/// Everything [`Session::new`] needs; borrowed contents are copied.
pub struct Config {
    pub is_initiator: bool,
    pub suite: protocol::CipherSuite,
    pub local_static: KeyPair,
    pub peer_static: [u8; 32],
    pub psk: Option<[u8; 32]>,
    pub local_params: NegParams,
    pub require_cookie: bool,
    pub pairing_mode: bool,
    pub confirm_code: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            is_initiator: false,
            suite: protocol::CipherSuite::IkAesGcm,
            local_static: KeyPair::from_secret([0; 32]),
            peer_static: [0; 32],
            psk: None,
            local_params: NegParams::default(),
            require_cookie: false,
            pairing_mode: false,
            confirm_code: 0,
        }
    }
}

/// One P3 session. Zeroizes all secret material and drops cached responses on [`Drop`].
pub struct Session {
    pub(crate) closed: bool,
    pub(crate) admission: Option<Arc<Mutex<Admission>>>,
    pub(crate) cache_owner_id: u64,
    pub(crate) state: State,
    pub(crate) is_initiator: bool,
    require_cookie: bool,
    pairing_mode: bool,
    confirm_code: u32,
    suite: protocol::CipherSuite,
    local_static: KeyPair,
    peer_static: [u8; 32],
    has_psk: bool,
    psk: Zeroizing<[u8; 32]>,
    local_params: NegParams,
    pub(crate) agreed: NegParams,
    pub(crate) pending_agreed: NegParams,

    noise: Handshake,
    pub(crate) media_keys: MediaContext,
    pub(crate) has_media_keys: bool,
    pub(crate) pending_keys: MediaContext,
    pub(crate) has_pending_keys: bool,

    pub(crate) ctrl_seq_tx: u32,
    pub(crate) state_enter_ns: u64,
    pub(crate) last_rx_ns: u64,
    pub(crate) last_tx_ns: u64,
    pub(crate) last_tick_ns: u64,
    pub(crate) last_retransmit_ns: u64,
    retransmit_interval_ns: u64,
    retransmit_attempts: u32,
    last_init_pkt: [u8; protocol::HS_MAX_UDP_PAYLOAD],
    last_init_len: usize,
    noise_msg1_cache: [u8; protocol::HS_MAX_UDP_PAYLOAD],
    noise_msg1_len: usize,
    cookie_sent: bool,
    pub(crate) close_sent: bool,
    pub(crate) close_received: bool,
    pub(crate) rekey_requested: bool,
    pub(crate) rekey_request_sent: bool,
    last_rekey_request_ns: u64,
    /// Outstanding correlated MTU probe: `(probe_id, probed_width, sent_ns)`.
    /// At most one probe is outstanding; `tick` retransmits it a bounded
    /// number of times before giving up and clearing it.
    pub(crate) mtu_probe_pending: Option<(u16, u16, u64)>,
    pub(crate) mtu_probe_retries: u32,
    pub(crate) mtu_next_probe_id: u16,
    /// Largest width confirmed by a matching `MTU_PROBE_ACK`, if any.
    /// Probe loss never lowers this value (no black-hole shrink here;
    /// applying a changed width requires rebuilding media state on both
    /// peers, which remains the caller's decision via rekey).
    pub(crate) mtu_confirmed_width: u16,
}

/// How long a correlated MTU probe may stay unacknowledged before `tick`
/// retransmits it.
pub const MTU_PROBE_TIMEOUT_NS: u64 = 200_000_000;
/// Retransmissions of one MTU probe before the attempt is abandoned.
pub const MTU_PROBE_MAX_RETRIES: u32 = 3;

impl Default for Session {
    fn default() -> Self {
        Self {
            closed: false,
            admission: None,
            cache_owner_id: 0,
            state: State::Idle,
            is_initiator: false,
            require_cookie: false,
            pairing_mode: false,
            confirm_code: 0,
            suite: protocol::CipherSuite::IkAesGcm,
            local_static: KeyPair::from_secret([0; 32]),
            peer_static: [0; 32],
            has_psk: false,
            psk: Zeroizing::new([0; 32]),
            local_params: NegParams::default(),
            agreed: NegParams::default(),
            pending_agreed: NegParams::default(),
            noise: Handshake::default(),
            media_keys: MediaContext::default(),
            has_media_keys: false,
            pending_keys: MediaContext::default(),
            has_pending_keys: false,
            ctrl_seq_tx: 0,
            state_enter_ns: 0,
            last_rx_ns: 0,
            last_tx_ns: 0,
            last_tick_ns: 0,
            last_retransmit_ns: 0,
            retransmit_interval_ns: 0,
            retransmit_attempts: 0,
            last_init_pkt: [0; protocol::HS_MAX_UDP_PAYLOAD],
            last_init_len: 0,
            noise_msg1_cache: [0; protocol::HS_MAX_UDP_PAYLOAD],
            noise_msg1_len: 0,
            cookie_sent: false,
            close_sent: false,
            close_received: false,
            rekey_requested: false,
            rekey_request_sent: false,
            last_rekey_request_ns: 0,
            mtu_probe_pending: None,
            mtu_probe_retries: 0,
            mtu_next_probe_id: 0,
            mtu_confirmed_width: 0,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl Session {
    /// Validates `cfg` and copies it. The new session is open, in IDLE.
    ///
    /// # Errors
    /// [`Status::Invalid`] for a PSK mismatch, or out-of-range parameters or
    /// confirm code.
    pub fn new(cfg: &Config) -> Result<Self, Status> {
        let psk_suite = noise::is_psk_suite(cfg.suite);
        if cfg.confirm_code > 999_999 || (!cfg.pairing_mode && cfg.confirm_code != 0) {
            return Err(Status::Invalid);
        }
        let p = cfg.local_params;
        let wildcard_sink = p.role == protocol::Role::Sink && p.width == 0 && p.height == 0;
        if psk_suite != cfg.psk.is_some()
            || psk_suite != ((p.flags & protocol::neg_flag::PSK_USED) != 0)
            || p.version != protocol::P3_VERSION
            || p.codec_profiles == 0
            || (p.codec_profiles & !protocol::CodecProfile::ALL_MASK) != 0
            || (!wildcard_sink && (p.width == 0 || p.height == 0))
            || p.fps_num == 0
            || p.fps_den == 0
            || p.strip_count == 0
            || p.strip_count > protocol::P2_MAX_STRIPS
            || !(protocol::P2_MIN_MTU_WIDTH..=protocol::P2_MAX_MTU_WIDTH).contains(&p.mtu_width)
            || (p.flags & !protocol::neg_flag::ALL_MASK) != 0
            || (p.capabilities & !protocol::capability::ALL_MASK) != 0
            || (p.strip_count > 16 && (p.capabilities & protocol::capability::FEEDBACK_EXT) == 0)
        {
            return Err(Status::Invalid);
        }

        let mut s = Self::default();
        s.is_initiator = cfg.is_initiator;
        s.suite = cfg.suite;
        s.local_static = cfg.local_static.clone();
        s.peer_static = cfg.peer_static;
        s.has_psk = psk_suite;
        s.local_params = cfg.local_params;
        s.require_cookie = cfg.require_cookie;
        s.pairing_mode = cfg.pairing_mode;
        s.confirm_code = cfg.confirm_code;
        if let Some(psk) = cfg.psk {
            s.psk = Zeroizing::new(psk);
        }
        Ok(s)
    }

    #[must_use]
    pub const fn media_ready(&self) -> bool {
        !self.closed
            && self.has_media_keys
            && matches!(self.state, State::Established | State::Rekeying)
    }

    #[must_use]
    pub const fn valid_time(&self, now_ns: u64) -> bool {
        now_ns >= self.state_enter_ns
            && now_ns >= self.last_tx_ns
            && now_ns >= self.last_rx_ns
            && now_ns >= self.last_retransmit_ns
            && now_ns >= self.last_tick_ns
    }

    #[must_use]
    pub const fn state(&self) -> State {
        self.state
    }

    /// Copies the negotiated parameters once media keys are usable.
    ///
    /// # Errors
    /// [`Status::State`] when media keys are not usable.
    pub fn agreed(&self) -> Result<NegParams, Status> {
        if !self.media_ready() {
            return Err(Status::State);
        }
        Ok(self.agreed)
    }

    /// Width confirmed by a matching `MTU_PROBE_ACK`, or `None` if no probe
    /// has been acknowledged yet on this session.
    #[must_use]
    pub fn confirmed_mtu_width(&self) -> Option<u16> {
        (self.mtu_confirmed_width > 0).then_some(self.mtu_confirmed_width)
    }

    /// Width currently being probed, while a correlated probe is outstanding.
    #[must_use]
    pub fn pending_mtu_probe_width(&self) -> Option<u16> {
        self.mtu_probe_pending.map(|(_, width, _)| width)
    }

    /// Returns the authenticated peer static public key (learned from `msg1`
    /// on responder sessions during `pairing_mode`).
    #[must_use]
    pub const fn peer_static(&self) -> [u8; 32] {
        self.peer_static
    }

    /// Borrows the live media key schedule.
    ///
    /// # Errors
    /// [`Status::State`] when media keys are not usable.
    pub fn media(&mut self) -> Result<&mut MediaContext, Status> {
        if !self.media_ready() {
            return Err(Status::State);
        }
        Ok(&mut self.media_keys)
    }

    /// Erases handshake state, both key schedules, the static secret and the
    /// PSK, and leaves the session closed in IDLE. Idempotent.
    pub fn zeroize(&mut self) {
        self.discard_cached_response();
        self.cache_owner_id = 0;
        self.admission = None;
        self.noise.zeroize();
        self.media_keys.zeroize_all();
        self.pending_keys.zeroize_all();
        self.local_static.zeroize();
        self.psk.zeroize();
        prism_crypto::zeroize(&mut self.last_init_pkt);
        prism_crypto::zeroize(&mut self.noise_msg1_cache);
        self.has_media_keys = false;
        self.has_pending_keys = false;
        self.mtu_probe_pending = None;
        self.mtu_probe_retries = 0;
        self.closed = true;
        self.state = State::Idle;
    }

    fn discard_cached_response(&mut self) {
        if let Some(adm) = &self.admission
            && self.cache_owner_id != 0
            && let Ok(mut guard) = adm.lock()
        {
            guard.cache.remove(self.cache_owner_id);
        }
    }

    fn ensure_ephemeral(hs: &mut Handshake, rng: &mut dyn RandomSource) -> Result<(), Status> {
        if !hs.has_override_e {
            let mut secret = Zeroizing::new([0u8; 32]);
            rng.fill(secret.as_mut())?;
            hs.set_ephemeral(*secret);
        }
        Ok(())
    }

    fn install_derived_keys(&mut self, dst: &mut MediaContext, now_ns: u64) -> Result<(), Status> {
        if !self.is_initiator {
            self.peer_static = self.noise.rs_pub;
        }
        let mut secrets = noise::derive_media_secrets(self.noise.h, *self.noise.c1, *self.noise.c2);
        let rc = MediaContext::new(
            &secrets.master,
            &secrets.media_salt,
            secrets.session_id,
            noise::suite_to_p2_aead(self.suite),
            keys::DEFAULT_GRACE_NS,
            now_ns,
        );
        secrets.zeroize();
        self.noise.zeroize();
        *dst = rc.map_err(|e| match e {
            Error::Status(st) => st,
            Error::Io(_) => Status::Io,
        })?;
        Ok(())
    }

    fn build_hello_init_with_cookie(
        &mut self,
        cookie: Option<[u8; protocol::HS_COOKIE_SIZE]>,
        out: &mut [u8],
    ) -> Result<usize, Status> {
        let mut body = [0u8; protocol::HS_MAX_UDP_PAYLOAD];
        if protocol::HS_COOKIE_SIZE + self.noise_msg1_len > body.len() {
            return Err(Status::Invalid);
        }
        if let Some(c) = cookie {
            body[..protocol::HS_COOKIE_SIZE].copy_from_slice(&c);
        }
        body[protocol::HS_COOKIE_SIZE..][..self.noise_msg1_len]
            .copy_from_slice(&self.noise_msg1_cache[..self.noise_msg1_len]);
        let body_len = protocol::HS_COOKIE_SIZE + self.noise_msg1_len;
        let hs_flags = if cookie.is_some() {
            protocol::HS_FLAG_COOKIE_PRESENT
        } else {
            0
        };
        let len = control::hello_encode(
            protocol::HsType::HelloInit as u8,
            hs_flags,
            &body[..body_len],
            out,
        )?;
        self.last_init_pkt[..len].copy_from_slice(&out[..len]);
        self.last_init_len = len;
        Ok(len)
    }

    /// Initiator: builds `HELLO_INIT` and enters `INITIATING` (or stays `REKEYING`).
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::State`], [`Status::BufferTooSmall`],
    /// [`Status::Io`].
    pub fn start(
        &mut self,
        rng: &mut dyn RandomSource,
        now_ns: u64,
        out_pkt: &mut [u8],
    ) -> Result<usize, Error> {
        if !self.is_initiator {
            return Err(Status::Invalid.into());
        }
        if self.closed || (self.state != State::Idle && self.state != State::Rekeying) {
            return Err(Status::State.into());
        }
        if !self.valid_time(now_ns) {
            return Err(Status::Invalid.into());
        }

        let prologue_init_key = if self.pairing_mode {
            [0u8; 32]
        } else {
            self.local_static.public
        };
        let prologue =
            noise::build_prologue(prologue_init_key, self.peer_static, self.confirm_code);
        let psk = if self.has_psk { Some(*self.psk) } else { None };
        let mut hs = Handshake::new(
            self.suite,
            true,
            &self.local_static,
            Some(self.peer_static),
            psk,
            prologue,
        )?;
        if let Err(e) = Self::ensure_ephemeral(&mut hs, rng) {
            hs.zeroize();
            return Err(e.into());
        }
        self.noise = hs;

        let mut tlv = [0u8; negotiation::MAX_ENCODED];
        let tlv_len = negotiation::encode(&self.local_params, 0, &mut tlv).inspect_err(|_| {
            self.noise.zeroize();
        })?;
        let msg1_len = self
            .noise
            .write_msg1(&tlv[..tlv_len], &mut self.noise_msg1_cache, rng)
            .inspect_err(|_| {
                self.noise.zeroize();
            })?;
        self.noise_msg1_len = msg1_len;

        let len = self
            .build_hello_init_with_cookie(None, out_pkt)
            .inspect_err(|_| {
                self.noise.zeroize();
            })?;
        if self.state != State::Rekeying {
            self.state = State::Initiating;
        }
        self.state_enter_ns = now_ns;
        self.last_tx_ns = now_ns;
        self.last_retransmit_ns = now_ns;
        self.retransmit_interval_ns = INITIAL_RETX_NS;
        self.retransmit_attempts = 1;
        self.cookie_sent = false;
        Ok(len)
    }

    /// Responder: processes `HELLO_INIT`. Returns either
    /// [`HelloInitOutcome::Retry`] (with exact `HELLO_RETRY` byte length) or
    /// [`HelloInitOutcome::Resp`] (with exact `HELLO_RESP` byte length).
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::State`], [`Status::P3Rate`],
    /// [`Status::P3Prologue`], [`Status::P3UnknownKey`],
    /// [`Status::P3Negotiation`], [`Status::BufferTooSmall`], [`Status::Io`].
    pub fn on_hello_init(
        &mut self,
        rng: &mut dyn RandomSource,
        pkt: &[u8],
        src: &PeerAddr,
        adm: &Arc<Mutex<Admission>>,
        now_ns: u64,
        out_pkt: &mut [u8],
    ) -> Result<HelloInitOutcome, Error> {
        if self.is_initiator {
            return Err(Status::Invalid.into());
        }
        if self.closed {
            return Err(Status::State.into());
        }
        if !self.valid_time(now_ns)
            || self
                .admission
                .as_ref()
                .is_some_and(|a| !Arc::ptr_eq(a, adm))
        {
            return Err(Status::Invalid.into());
        }
        let adm_arc = Arc::clone(adm);
        let mut adm_guard = adm.lock().map_err(|_| Status::State)?;
        let adm = &mut *adm_guard;

        if !adm.rate.allow(src, now_ns) {
            return Err(Status::P3Rate.into());
        }

        let hello = control::hello_decode(pkt)?;
        if hello.hs_type != protocol::HsType::HelloInit as u8
            || hello.body.len() < protocol::HS_COOKIE_SIZE + 32
        {
            return Err(Status::Invalid.into());
        }
        let cookie: [u8; protocol::HS_COOKIE_SIZE] =
            hello.body[..protocol::HS_COOKIE_SIZE].try_into().unwrap();
        let msg1 = &hello.body[protocol::HS_COOKIE_SIZE..];
        let e_pub: [u8; 32] = msg1[..32].try_into().unwrap();

        if self.require_cookie {
            let e_prefix: [u8; 8] = msg1[..8].try_into().unwrap();
            let valid = (hello.hs_flags & protocol::HS_FLAG_COOKIE_PRESENT) != 0
                && adm.cookie.verify(rng, src, e_prefix, cookie, now_ns)?;
            if !valid {
                let new_cookie = adm.cookie.compute(rng, src, e_prefix, now_ns)?;
                let len = control::hello_encode(
                    protocol::HsType::HelloRetry as u8,
                    0,
                    &new_cookie,
                    out_pkt,
                )?;
                return Ok(HelloInitOutcome::Retry(len));
            }
        }

        if let Some((owner_id, copy_res)) = adm.cache.lookup_with_owner(src, e_pub, now_ns, out_pkt)
        {
            if self.cache_owner_id == 0 || owner_id != self.cache_owner_id {
                return Err(Status::State.into());
            }
            let cached_len = copy_res?;
            self.last_tx_ns = now_ns;
            return Ok(HelloInitOutcome::Resp(cached_len));
        }
        if self.cache_owner_id == 0 && adm.next_owner_id == u64::MAX {
            return Err(Status::State.into());
        }

        let prologue_init_key = if self.pairing_mode {
            [0u8; 32]
        } else {
            self.peer_static
        };
        let prologue = noise::build_prologue(
            prologue_init_key,
            self.local_static.public,
            self.confirm_code,
        );
        let psk = if self.has_psk { Some(*self.psk) } else { None };
        let local_static = self.local_static.clone();
        let mut hs = Handshake::new(self.suite, false, &local_static, None, psk, prologue)?;
        if let Err(e) = Self::ensure_ephemeral(&mut hs, rng) {
            hs.zeroize();
            return Err(e.into());
        }
        self.noise = hs;

        let mut tlv_in = [0u8; protocol::HS_MAX_UDP_PAYLOAD];
        let expected_peer = if self.pairing_mode {
            None
        } else {
            Some(self.peer_static)
        };
        let tlv_in_len = self
            .noise
            .read_msg1(msg1, expected_peer, &mut tlv_in)
            .inspect_err(|_| {
                self.noise.zeroize();
            })?;
        if self.pairing_mode
            && crate::identity::pairing_code(self.noise.rs_pub, self.local_static.public)
                != self.confirm_code
        {
            self.noise.zeroize();
            return Err(Status::P3Prologue.into());
        }

        let peer_offer = negotiation::decode(&tlv_in[..tlv_in_len]).inspect_err(|_| {
            self.noise.zeroize();
        })?;
        let agreed = negotiation::negotiate(&peer_offer, &self.local_params, self.noise.is_psk)
            .inspect_err(|_| {
                self.noise.zeroize();
            })?;

        let mut tlv_out = [0u8; negotiation::MAX_ENCODED];
        let tlv_out_len = negotiation::encode(&agreed, 0, &mut tlv_out).inspect_err(|_| {
            self.noise.zeroize();
        })?;

        let mut msg2 = [0u8; protocol::HS_MAX_UDP_PAYLOAD];
        let msg2_len = self
            .noise
            .write_msg2(&tlv_out[..tlv_out_len], &mut msg2, rng)
            .inspect_err(|_| {
                self.noise.zeroize();
            })?;

        let len = control::hello_encode(
            protocol::HsType::HelloResp as u8,
            0,
            &msg2[..msg2_len],
            out_pkt,
        )
        .inspect_err(|_| {
            self.noise.zeroize();
        })?;

        // Rekey keeps the current keys and agreed parameters live until HELLO_CONFIRM.
        if self.state == State::Established && self.has_media_keys {
            let mut pending = core::mem::take(&mut self.pending_keys);
            self.install_derived_keys(&mut pending, now_ns)?;
            self.pending_keys = pending;
            self.pending_agreed = agreed;
            self.has_pending_keys = true;
        } else {
            let mut media = core::mem::take(&mut self.media_keys);
            self.install_derived_keys(&mut media, now_ns)?;
            self.media_keys = media;
            self.agreed = agreed;
            self.has_media_keys = true;
            self.state = State::Confirming;
        }
        self.state_enter_ns = now_ns;
        self.last_rx_ns = now_ns;
        self.last_tx_ns = now_ns;

        if self.cache_owner_id == 0 {
            adm.next_owner_id = adm.next_owner_id.wrapping_add(1);
            self.cache_owner_id = adm.next_owner_id;
            self.admission = Some(Arc::clone(&adm_arc));
        }
        let stored = adm
            .cache
            .put(src, e_pub, &out_pkt[..len], now_ns)
            .ok_or(Status::State)?;
        stored.owner_id = self.cache_owner_id;
        Ok(HelloInitOutcome::Resp(len))
    }

    /// Initiator: handles `HELLO_RETRY` by retransmitting `HELLO_INIT` with the
    /// cookie and the unchanged Noise message 1.
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::State`], [`Status::BufferTooSmall`].
    pub fn on_hello_retry(
        &mut self,
        pkt: &[u8],
        now_ns: u64,
        out_pkt: &mut [u8],
    ) -> Result<usize, Status> {
        if !self.is_initiator {
            return Err(Status::Invalid);
        }
        if self.state != State::Initiating && self.state != State::Rekeying {
            return Err(Status::State);
        }
        if !self.valid_time(now_ns) {
            return Err(Status::Invalid);
        }
        let hello = control::hello_decode(pkt)?;
        if hello.hs_type != protocol::HsType::HelloRetry as u8
            || hello.body.len() != protocol::HS_COOKIE_SIZE
        {
            return Err(Status::Invalid);
        }
        let cookie: [u8; protocol::HS_COOKIE_SIZE] = hello.body.try_into().unwrap();
        let len = self.build_hello_init_with_cookie(Some(cookie), out_pkt)?;
        self.cookie_sent = true;
        self.last_tx_ns = now_ns;
        self.last_retransmit_ns = now_ns;
        Ok(len)
    }

    /// Initiator: handles `HELLO_RESP`, derives keys, enters `ESTABLISHED` and
    /// emits `HELLO_CONFIRM`.
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::State`], [`Status::BufferTooSmall`],
    /// [`Status::P3Prologue`], [`Status::P3Negotiation`].
    pub fn on_hello_resp(
        &mut self,
        pkt: &[u8],
        now_ns: u64,
        out_confirm: &mut [u8],
    ) -> Result<usize, Error> {
        if !self.is_initiator {
            return Err(Status::Invalid.into());
        }
        if out_confirm.len() < protocol::P2_HEADER_SIZE + protocol::P2_TAG_SIZE + 4 {
            return Err(Status::BufferTooSmall.into());
        }
        if self.state != State::Initiating && self.state != State::Rekeying {
            return Err(Status::State.into());
        }
        if !self.valid_time(now_ns) {
            return Err(Status::Invalid.into());
        }

        let hello = control::hello_decode(pkt)?;
        if hello.hs_type != protocol::HsType::HelloResp as u8 {
            return Err(Status::Invalid.into());
        }

        let mut tlv_buf = [0u8; protocol::HS_MAX_UDP_PAYLOAD];
        let tlv_len = self
            .noise
            .read_msg2(hello.body, &mut tlv_buf)
            .inspect_err(|_| {
                if self.state != State::Rekeying {
                    self.state = State::Closing;
                }
            })?;
        let agreed = negotiation::decode(&tlv_buf[..tlv_len])?;

        // 8.7: verify format equality and reject downgrades of required security flags/MTU.
        let lp = &self.local_params;
        let required_flags = lp.flags
            & (protocol::neg_flag::REQUIRE_AUTH
                | protocol::neg_flag::ENCRYPT
                | protocol::neg_flag::PSK_USED);
        let wildcard_sink = lp.role == protocol::Role::Sink && lp.width == 0 && lp.height == 0;
        let format_ok = if wildcard_sink {
            agreed.width > 0 && agreed.height > 0 && agreed.fps_num > 0 && agreed.fps_den > 0
        } else {
            agreed.width == lp.width
                && agreed.height == lp.height
                && agreed.fps_num == lp.fps_num
                && agreed.fps_den == lp.fps_den
                && agreed.pixfmt == lp.pixfmt
                && agreed.strip_count == lp.strip_count
                && agreed.geometry_id == lp.geometry_id
        };
        if !format_ok
            || (agreed.codec_profiles & lp.codec_profiles) == 0
            || agreed.mtu_width > lp.mtu_width
            || (agreed.flags & required_flags) != required_flags
        {
            self.noise.zeroize();
            return Err(Status::P3Negotiation.into());
        }

        let mut new_ks = MediaContext::default();
        self.install_derived_keys(&mut new_ks, now_ns)?;
        self.media_keys = new_ks;
        self.has_media_keys = true;
        self.agreed = agreed;
        self.ctrl_seq_tx = 0;
        self.state = State::Established;
        self.state_enter_ns = now_ns;
        self.last_rx_ns = now_ns;
        self.last_tx_ns = now_ns;

        control::emit_control(
            self,
            protocol::CtrlType::Keepalive as u8,
            &[],
            now_ns,
            out_confirm,
        )
    }

    /// Keeps caller-driven idle timers current after authenticated receipt or
    /// successful transmission.
    ///
    /// # Errors
    /// [`Status::State`], [`Status::Invalid`].
    pub fn note_activity(&mut self, now_ns: u64, received: bool) -> Result<(), Status> {
        if !self.media_ready() {
            return Err(Status::State);
        }
        if !self.valid_time(now_ns) {
            return Err(Status::Invalid);
        }
        if received {
            self.last_rx_ns = now_ns;
        } else {
            self.last_tx_ns = now_ns;
        }
        Ok(())
    }

    /// Initiator: starts a non-disruptive rekey; media continues under the old
    /// keys until the new `HELLO_CONFIRM`.
    ///
    /// # Errors
    /// [`Status::Invalid`] outside `ESTABLISHED`, plus [`Session::start`] errors.
    pub fn start_rekey(
        &mut self,
        rng: &mut dyn RandomSource,
        now_ns: u64,
        out_pkt: &mut [u8],
    ) -> Result<usize, Error> {
        if !self.is_initiator || self.state != State::Established {
            return Err(Status::Invalid.into());
        }
        self.state = State::Rekeying;
        self.start(rng, now_ns, out_pkt).inspect_err(|_| {
            self.state = State::Established;
        })
    }

    /// Builds a best-effort CLOSE, erases keys and leaves the handle in IDLE.
    ///
    /// # Errors
    /// [`Status::State`], [`Status::Invalid`], or encoding error after erasure.
    pub fn close(
        &mut self,
        reason: u8,
        now_ns: u64,
        out_pkt: Option<&mut [u8]>,
    ) -> Result<usize, Status> {
        if self.closed {
            return Err(Status::State);
        }
        if !self.valid_time(now_ns) {
            return Err(Status::Invalid);
        }
        let mut out_len = 0usize;
        let mut rc: Option<Status> = None;
        if self.has_media_keys
            && let Some(buf) = out_pkt
        {
            let reason_buf = [reason];
            let seq = self.ctrl_seq_tx;
            self.ctrl_seq_tx = self.ctrl_seq_tx.wrapping_add(1);
            let flags = tx_flags(self);
            let dir = tx_dir(self);
            match media::encode_control(
                protocol::CtrlType::Close as u8,
                0,
                &reason_buf,
                seq,
                self.agreed.mtu_width,
                flags,
                dir,
                Some(&mut self.media_keys),
                buf,
            ) {
                Ok(len) => out_len = len,
                Err(Error::Status(st)) => rc = Some(st),
                Err(Error::Io(_)) => rc = Some(Status::Io),
            }
            self.close_sent = true;
        }
        self.zeroize();
        match rc {
            Some(e) => Err(e),
            None => Ok(out_len),
        }
    }

    /// Drives timers: retransmissions, handshake/confirm/silence timeouts,
    /// hourly and packet-budget rotation and full rekey requests.
    ///
    /// # Errors
    /// [`Status::Invalid`], [`Status::State`], [`Status::P3Timeout`],
    /// [`Status::BufferTooSmall`], plus control-encoding errors.
    pub fn tick(
        &mut self,
        rng: &mut dyn RandomSource,
        now_ns: u64,
        out_pkt: &mut [u8],
    ) -> Result<usize, Error> {
        if !self.valid_time(now_ns) {
            return Err(Status::Invalid.into());
        }
        if self.closed {
            return Err(Status::State.into());
        }

        if self.state == State::Initiating || self.state == State::Rekeying {
            if now_ns.saturating_sub(self.state_enter_ns) >= INIT_TIMEOUT_NS
                || self.retransmit_attempts >= MAX_RETRANSMITS
            {
                self.noise.zeroize();
                if self.state == State::Initiating {
                    self.zeroize();
                } else {
                    self.state = State::Established;
                    self.last_tick_ns = now_ns;
                }
                return Err(Status::P3Timeout.into());
            }
            if now_ns.saturating_sub(self.last_retransmit_ns) >= self.retransmit_interval_ns {
                if out_pkt.len() < self.last_init_len {
                    return Err(Status::BufferTooSmall.into());
                }
                out_pkt[..self.last_init_len]
                    .copy_from_slice(&self.last_init_pkt[..self.last_init_len]);
                let len = self.last_init_len;
                self.last_retransmit_ns = now_ns;
                self.last_tx_ns = now_ns;
                self.retransmit_attempts = self.retransmit_attempts.saturating_add(1);
                self.retransmit_interval_ns = self
                    .retransmit_interval_ns
                    .saturating_mul(2)
                    .min(MAX_RETX_NS);
                self.last_tick_ns = now_ns;
                return Ok(len);
            }
            self.last_tick_ns = now_ns;
            return Ok(0);
        }

        if self.state == State::Confirming {
            if now_ns.saturating_sub(self.state_enter_ns) >= CONFIRM_TIMEOUT_NS {
                self.zeroize();
                return Err(Status::P3Timeout.into());
            }
            self.last_tick_ns = now_ns;
            return Ok(0);
        }

        if self.state == State::Established {
            if self.has_pending_keys
                && now_ns.saturating_sub(self.state_enter_ns) >= CONFIRM_TIMEOUT_NS
            {
                self.pending_keys.zeroize_all();
                self.has_pending_keys = false;
                self.discard_cached_response();
                self.last_tick_ns = now_ns;
                return Err(Status::P3Timeout.into());
            }
            if now_ns.saturating_sub(self.last_rx_ns) >= SILENCE_TIMEOUT_NS {
                self.zeroize();
                return Err(Status::P3Timeout.into());
            }
            let rotate = self.media_keys.needs_rotation(now_ns, 0);
            let rehandshake = self.media_keys.rehandshake_required()
                || now_ns.saturating_sub(self.media_keys.session_start_ns())
                    >= keys::SESSION_MAX_NS
                || (rotate
                    && self.media_keys.current_epoch() == 15
                    && self.media_keys.epoch_wraps() >= 1);
            if rehandshake {
                self.media_keys.mark_rehandshake_required();
            }
            let request_due = !self.rekey_request_sent
                || now_ns.saturating_sub(self.last_rekey_request_ns) >= IDLE_KEEPALIVE_NS;
            if !self.has_pending_keys
                && (self.rekey_requested || (rehandshake && (self.is_initiator || request_due)))
            {
                let rc = if self.is_initiator {
                    self.start_rekey(rng, now_ns, out_pkt)
                } else {
                    control::emit_control(
                        self,
                        protocol::CtrlType::RekeyRequest as u8,
                        &[0],
                        now_ns,
                        out_pkt,
                    )
                };
                let len = rc?;
                self.rekey_requested = false;
                self.rekey_request_sent = true;
                self.last_rekey_request_ns = now_ns;
                return Ok(len);
            }
            if rotate && !rehandshake && !self.has_pending_keys {
                return control::rotate_epoch(self, now_ns, out_pkt);
            }
            if let Some((probe_id, probe_width, sent_ns)) = self.mtu_probe_pending
                && now_ns.saturating_sub(sent_ns) >= MTU_PROBE_TIMEOUT_NS
            {
                if self.mtu_probe_retries >= MTU_PROBE_MAX_RETRIES {
                    self.mtu_probe_pending = None;
                    self.mtu_probe_retries = 0;
                } else {
                    self.mtu_probe_retries += 1;
                    return control::encode_mtu_probe(self, probe_id, probe_width, now_ns, out_pkt);
                }
            }
            if now_ns.saturating_sub(self.last_tx_ns) >= IDLE_KEEPALIVE_NS && self.has_media_keys {
                return control::emit_control(
                    self,
                    protocol::CtrlType::Keepalive as u8,
                    &[],
                    now_ns,
                    out_pkt,
                );
            }
        }
        self.last_tick_ns = now_ns;
        Ok(0)
    }
}

pub(crate) fn tx_flags(s: &Session) -> u8 {
    let mut flags = protocol::flags::AUTH;
    if s.agreed.flags & protocol::neg_flag::ENCRYPT != 0 {
        flags |= protocol::flags::ENCRYPTED;
    }
    flags
}

pub(crate) const fn tx_dir(s: &Session) -> u8 {
    if s.is_initiator { 0 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{control, noise};
    use prism_core::protocol;
    use prism_media::media::wire as media;

    struct TestRandom(u64);

    impl RandomSource for TestRandom {
        fn fill(&mut self, out: &mut [u8]) -> Result<(), Status> {
            for b in out {
                self.0 = self
                    .0
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                *b = (self.0 >> 33) as u8;
            }
            Ok(())
        }
    }

    struct Peers {
        tx: Session,
        rx: Session,
        extra: Option<Session>,
        adm: Arc<Mutex<Admission>>,
        addr: PeerAddr,
        now: u64,
        rng: TestRandom,
    }

    impl Peers {
        fn init(now: u64, extra: bool) -> Self {
            let mut rng = TestRandom(7);
            let adm = Admission::new(&mut rng, now).unwrap();
            let mut p = Self {
                tx: Session::default(),
                rx: Session::default(),
                extra: None,
                adm: Arc::new(Mutex::new(adm)),
                addr: PeerAddr::v4([127, 0, 0, 1], 4000),
                now,
                rng,
            };
            let a = noise::test_keypair_increment(0x10);
            let a_pub = a.public;
            let b = noise::test_keypair_increment(0x30);
            let mut cfg = Config {
                is_initiator: true,
                suite: protocol::CipherSuite::IkAesGcm,
                local_static: a,
                peer_static: b.public,
                local_params: default_params(protocol::Role::Source),
                ..Config::default()
            };
            p.tx = Session::new(&cfg).unwrap();
            cfg.is_initiator = false;
            cfg.local_static = b;
            cfg.peer_static = a_pub;
            cfg.local_params = default_params(protocol::Role::Sink);
            p.rx = Session::new(&cfg).unwrap();
            if extra {
                p.extra = Some(Session::new(&cfg).unwrap());
            }
            p
        }

        fn establish(&mut self) {
            let mut a = [0u8; 512];
            let mut b = [0u8; 512];
            let al = self.tx.start(&mut self.rng, self.now, &mut a).unwrap();
            let HelloInitOutcome::Resp(bl) = self
                .rx
                .on_hello_init(
                    &mut self.rng,
                    &a[..al],
                    &self.addr,
                    &self.adm,
                    self.now,
                    &mut b,
                )
                .unwrap()
            else {
                panic!("expected HELLO_RESP");
            };
            let conf = self.tx.on_hello_resp(&b[..bl], self.now, &mut a).unwrap();
            control::on_control(&mut self.rx, &a[..conf], self.now, Some(&mut b)).unwrap();
        }
    }

    fn default_params(role: protocol::Role) -> NegParams {
        NegParams {
            version: protocol::P3_VERSION,
            role,
            codec_profiles: 1 << (protocol::CodecProfile::Raw as u8),
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
            pixfmt: protocol::PixelFormat::I422,
            strip_count: 9,
            geometry_id: protocol::GeometryId::EvenRowBoundaries,
            mtu_width: protocol::P2_DEFAULT_MTU_WIDTH,
            pacing_open_mbps: 350,
            pacing_steady_mbps: 250,
            flags: protocol::neg_flag::REQUIRE_AUTH | protocol::neg_flag::ENCRYPT,
            capabilities: protocol::capability::FEEDBACK_EXT
                | protocol::capability::COOKIE_SUPPORTED,
        }
    }

    #[test]
    fn factory_validation_and_preestablishment() {
        let a = noise::test_keypair_increment(0x10);
        let b = noise::test_keypair_increment(0x30);
        let mut cfg = Config {
            is_initiator: true,
            suite: protocol::CipherSuite::IkAesGcm,
            local_static: a,
            peer_static: b.public,
            local_params: default_params(protocol::Role::Source),
            ..Config::default()
        };
        assert_eq!(None, protocol::CipherSuite::from_u8(0));
        cfg.suite = protocol::CipherSuite::IkPsk2AesGcm;
        assert_eq!(Err(Status::Invalid), Session::new(&cfg).map(|_| ()));
        cfg.suite = protocol::CipherSuite::IkAesGcm;
        cfg.local_params.fps_den = 0;
        assert_eq!(Err(Status::Invalid), Session::new(&cfg).map(|_| ()));
        cfg.local_params = default_params(protocol::Role::Source);
        let s = Session::new(&cfg).unwrap();
        assert_eq!(State::Idle, s.state());
        assert_eq!(Err(Status::State), s.agreed());
    }

    #[test]
    fn retransmit_capacity_and_schedule() {
        let mut p = Peers::init(1_000_000_000, false);
        let mut first = [0u8; 512];
        let mut out = [0u8; 512];
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            p.tx.start(&mut p.rng, p.now, &mut first[..0])
        );
        assert_eq!(State::Idle, p.tx.state());
        let now = p.now;
        let first_len = p.tx.start(&mut p.rng, now, &mut first).unwrap();

        assert_eq!(
            0,
            p.tx.tick(&mut p.rng, now + 249_999_999, &mut out).unwrap()
        );
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            p.tx.tick(&mut p.rng, now + 250_000_000, &mut out[..1])
        );
        for t in [250_000_000u64, 750_000_000, 1_750_000_000, 3_750_000_000] {
            let len = p.tx.tick(&mut p.rng, now + t, &mut out).unwrap();
            assert_eq!(first_len, len);
            assert_eq!(&first[..first_len], &out[..len]);
        }
    }

    #[test]
    fn backwards_clock_and_handshake_timeout() {
        let mut p = Peers::init(1_000_000_000, false);
        let mut out = [0u8; 512];
        let now = p.now;
        p.tx.start(&mut p.rng, now, &mut out).unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            p.tx.tick(&mut p.rng, now - 1, &mut out)
        );
        assert_eq!(State::Initiating, p.tx.state());
        assert_eq!(
            Err(Status::P3Timeout.into()),
            p.tx.tick(&mut p.rng, now + INIT_TIMEOUT_NS, &mut out)
        );
        assert_eq!(
            Err(Status::State.into()),
            p.tx.start(&mut p.rng, now + INIT_TIMEOUT_NS, &mut out)
        );
    }

    #[test]
    fn confirm_timeout_and_capacity() {
        let mut p = Peers::init(1_000_000_000, false);
        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        let now = p.now;
        let al = p.tx.start(&mut p.rng, now, &mut a).unwrap();
        let HelloInitOutcome::Resp(bl) =
            p.rx.on_hello_init(&mut p.rng, &a[..al], &p.addr, &p.adm, now, &mut b)
                .unwrap()
        else {
            panic!("expected HELLO_RESP");
        };
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            p.tx.on_hello_resp(&b[..bl], now, &mut a[..1])
        );
        assert_eq!(State::Initiating, p.tx.state());
        p.tx.on_hello_resp(&b[..bl], now, &mut a).unwrap();
        assert_eq!(
            Err(Status::P3Timeout.into()),
            p.rx.tick(&mut p.rng, now + CONFIRM_TIMEOUT_NS, &mut b)
        );
        assert!(matches!(p.rx.media(), Err(Status::State)));
    }

    #[test]
    fn keepalive_and_silence() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let mut out = [0u8; 512];
        let now = p.now;
        assert_eq!(
            0,
            p.tx.tick(&mut p.rng, now + 999_999_999, &mut out).unwrap()
        );
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            p.tx.tick(&mut p.rng, now + IDLE_KEEPALIVE_NS, &mut out[..1])
        );
        let len =
            p.tx.tick(&mut p.rng, now + IDLE_KEEPALIVE_NS, &mut out)
                .unwrap();
        assert!(len > 0);

        let rm = p.rx.media().unwrap();
        let mut body = [0u8; 1];
        let ctrl = media::decode_control(&out[..len], Some(rm), 0, now, true, &mut body).unwrap();
        assert_eq!(protocol::CtrlType::Keepalive as u8, ctrl.control_type);
        assert_eq!(ctrl.body, []);
        assert_eq!(1, ctrl.control_seq);
        assert_eq!(
            Err(Status::P3Timeout.into()),
            p.tx.tick(&mut p.rng, now + SILENCE_TIMEOUT_NS, &mut out)
        );
    }

    #[test]
    fn control_results_and_rekey_request() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let now = p.now;
        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        let stats = [0u8; 12];
        let reason = [0u8; 1];
        let rm = p.rx.media().unwrap();

        let mut al = media::encode_control(
            protocol::CtrlType::Stats as u8,
            0,
            &stats,
            10,
            1390,
            protocol::flags::AUTH,
            1,
            Some(rm),
            &mut a,
        )
        .unwrap();
        assert_eq!(
            Err(Status::Unsupported.into()),
            control::on_control(&mut p.tx, &a[..al], now, Some(&mut b))
        );
        al = media::encode_control(
            protocol::CtrlType::Keepalive as u8,
            0,
            &reason,
            11,
            1390,
            protocol::flags::AUTH,
            1,
            Some(rm),
            &mut a,
        )
        .unwrap();
        assert_eq!(
            Err(Status::Invalid.into()),
            control::on_control(&mut p.tx, &a[..al], now, Some(&mut b))
        );
        al = media::encode_control(
            0xFE,
            0,
            &[],
            12,
            1390,
            protocol::flags::AUTH,
            1,
            Some(rm),
            &mut a,
        )
        .unwrap();
        control::on_control(&mut p.tx, &a[..al], now, Some(&mut b)).unwrap();
        al = media::encode_control(
            protocol::CtrlType::RekeyRequest as u8,
            0,
            &reason,
            13,
            1390,
            protocol::flags::AUTH,
            1,
            Some(rm),
            &mut a,
        )
        .unwrap();
        control::on_control(&mut p.tx, &a[..al], now, Some(&mut b)).unwrap();

        let len = p.tx.tick(&mut p.rng, now, &mut a).unwrap();
        assert!(len > 0);
        let hello = control::hello_decode(&a[..len]).unwrap();
        assert_eq!(protocol::HsType::HelloInit as u8, hello.hs_type);
        assert_eq!(State::Rekeying, p.tx.state());
    }

    #[test]
    fn rekey_capacity_preserves_session() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let mut out = [0u8; 512];
        let now = p.now;
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            p.tx.start_rekey(&mut p.rng, now, &mut out[..0])
        );
        assert_eq!(State::Established, p.tx.state());
        p.tx.start_rekey(&mut p.rng, now, &mut out).unwrap();
    }

    #[test]
    fn pending_rekey_expires_without_closing_media_or_mutating_agreed() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let before = p.rx.media().unwrap().info().unwrap();
        let agreed_before = p.rx.agreed().unwrap();

        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        let now = p.now;
        let al = p.tx.start_rekey(&mut p.rng, now, &mut a).unwrap();
        let HelloInitOutcome::Resp(bl) =
            p.rx.on_hello_init(&mut p.rng, &a[..al], &p.addr, &p.adm, now, &mut b)
                .unwrap()
        else {
            panic!("expected HELLO_RESP");
        };
        let conf = p.tx.on_hello_resp(&b[..bl], now, &mut a).unwrap();

        p.now += CONFIRM_TIMEOUT_NS;
        let now = p.now;
        assert_eq!(
            Err(Status::P3Timeout.into()),
            p.rx.tick(&mut p.rng, now, &mut b)
        );
        let after = p.rx.media().unwrap().info().unwrap();
        assert_eq!(before.session_id, after.session_id);
        assert_eq!(agreed_before, p.rx.agreed().unwrap());
        assert_eq!(State::Established, p.rx.state());
        assert!(control::on_control(&mut p.rx, &a[..conf], now, Some(&mut b)).is_err());
    }

    #[test]
    fn responder_requests_original_initiator() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let now = p.now;
        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        let reason = [0u8; 1];

        let al = media::encode_control(
            protocol::CtrlType::RekeyRequest as u8,
            0,
            &reason,
            40,
            1390,
            protocol::flags::AUTH,
            0,
            Some(p.tx.media().unwrap()),
            &mut a,
        )
        .unwrap();
        control::on_control(&mut p.rx, &a[..al], now, Some(&mut b)).unwrap();
        let len = p.rx.tick(&mut p.rng, now, &mut a).unwrap();
        assert!(len > 0);
        let mut decoded = [0u8; 1];
        let ctrl = media::decode_control(
            &a[..len],
            Some(p.tx.media().unwrap()),
            1,
            now,
            true,
            &mut decoded,
        )
        .unwrap();
        assert_eq!(protocol::CtrlType::RekeyRequest as u8, ctrl.control_type);
        control::on_control(&mut p.tx, &a[..len], now, Some(&mut b)).unwrap();
        p.tx.tick(&mut p.rng, now, &mut a).unwrap();
        assert_eq!(State::Rekeying, p.tx.state());
    }

    #[test]
    fn media_confirmation_and_activity() {
        let mut p = Peers::init(1_000_000_000, false);
        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        let now = p.now;
        let al = p.tx.start(&mut p.rng, now, &mut a).unwrap();
        let HelloInitOutcome::Resp(bl) =
            p.rx.on_hello_init(&mut p.rng, &a[..al], &p.addr, &p.adm, now, &mut b)
                .unwrap()
        else {
            panic!("expected HELLO_RESP");
        };
        p.tx.on_hello_resp(&b[..bl], now, &mut a).unwrap();

        let tm = p.tx.media().unwrap();
        let sample = [42u8; 1];
        let hdr = media::Header {
            msg_type: protocol::MsgType::DATA.0,
            flags: protocol::flags::AUTH,
            mtu_width: 256,
            strip_size: 1,
            ..media::Header::default()
        };
        let mut packet = [0u8; 512];
        let packet_len = media::seal_packet(&hdr, Some(tm), 0, &sample, &mut packet).unwrap();
        control::on_media(&mut p.rx, &packet[..packet_len], now).unwrap();
        assert_eq!(State::Established, p.rx.state());

        p.now += 4_000_000_000;
        let now = p.now;
        p.rx.note_activity(now, true).unwrap();
        p.tx.note_activity(now, false).unwrap();
        p.rx.tick(&mut p.rng, now + 4_000_000_000, &mut b).unwrap();
        assert_eq!(Err(Status::Invalid), p.rx.note_activity(now - 1, true));
        p.rx.close(0, now + 4_000_000_000, Some(&mut b)).unwrap();
        assert_eq!(
            Err(Status::State),
            p.rx.note_activity(now + 4_000_000_000, true)
        );
    }

    #[test]
    fn close_reply_failure_is_reported() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let now = p.now;
        let mut close_pkt = [0u8; 512];
        let mut reply = [0u8; 512];
        let close_len = p.tx.close(0, now, Some(&mut close_pkt)).unwrap();
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            control::on_control(
                &mut p.rx,
                &close_pkt[..close_len],
                now,
                Some(&mut reply[..1])
            )
        );
        assert_eq!(State::Idle, p.rx.state());
        assert_eq!(Err(Status::State.into()), p.rx.media_keys.info());
        assert!(
            control::on_control(&mut p.rx, &close_pkt[..close_len], now, Some(&mut reply)).is_err()
        );
    }

    #[test]
    fn time_after_quiet_tick() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let now = p.now;
        let mut packet = [0u8; 512];
        let mut out = [0u8; 512];
        let len = media::encode_control(
            protocol::CtrlType::Keepalive as u8,
            0,
            &[],
            1,
            1390,
            protocol::flags::AUTH,
            1,
            Some(p.rx.media().unwrap()),
            &mut packet,
        )
        .unwrap();

        assert_eq!(0, p.tx.tick(&mut p.rng, now + 100, &mut out).unwrap());
        assert_eq!(
            Err(Status::Invalid.into()),
            p.tx.tick(&mut p.rng, now + 99, &mut out)
        );
        assert_eq!(Err(Status::Invalid), p.tx.note_activity(now, true));
        assert_eq!(
            Err(Status::Invalid.into()),
            control::on_control(&mut p.tx, &packet[..len], now, Some(&mut out))
        );
        assert_eq!(
            Err(Status::Invalid.into()),
            p.tx.start_rekey(&mut p.rng, now, &mut out)
        );
        assert_eq!(State::Established, p.tx.state());
        control::on_control(&mut p.tx, &packet[..len], now + 100, Some(&mut out)).unwrap();
    }

    #[test]
    fn cache_requires_owning_session_and_drop_removes_cache_entry() {
        let mut p = Peers::init(1_000_000_000, true);
        let now = p.now;

        let mut init_pkt = [0u8; 512];
        let mut response = [0u8; 512];
        let mut retry = [0u8; 512];
        let il = p.tx.start(&mut p.rng, now, &mut init_pkt).unwrap();
        let HelloInitOutcome::Resp(rl) =
            p.rx.on_hello_init(
                &mut p.rng,
                &init_pkt[..il],
                &p.addr,
                &p.adm,
                now,
                &mut response,
            )
            .unwrap()
        else {
            panic!("expected HELLO_RESP");
        };
        let mut other = p.extra.take().unwrap();
        assert_eq!(
            Err(Status::State.into()),
            other.on_hello_init(
                &mut p.rng,
                &init_pkt[..il],
                &p.addr,
                &p.adm,
                now,
                &mut retry
            )
        );
        assert_eq!(
            Err(Status::BufferTooSmall.into()),
            p.rx.on_hello_init(
                &mut p.rng,
                &init_pkt[..il],
                &p.addr,
                &p.adm,
                now,
                &mut retry[..1]
            )
        );
        let HelloInitOutcome::Resp(repeat) =
            p.rx.on_hello_init(
                &mut p.rng,
                &init_pkt[..il],
                &p.addr,
                &p.adm,
                now,
                &mut retry,
            )
            .unwrap()
        else {
            panic!("expected cached HELLO_RESP");
        };
        assert_eq!(rl, repeat);
        assert_eq!(&response[..rl], &retry[..repeat]);

        // Dropping `p.rx` without calling `zeroize()` must remove its cache entry.
        p.rx = other;
        let HelloInitOutcome::Resp(rl2) =
            p.rx.on_hello_init(
                &mut p.rng,
                &init_pkt[..il],
                &p.addr,
                &p.adm,
                now,
                &mut response,
            )
            .unwrap()
        else {
            panic!("expected fresh HELLO_RESP");
        };
        let mut confirm = [0u8; 512];
        let cl =
            p.tx.on_hello_resp(&response[..rl2], now, &mut confirm)
                .unwrap();
        control::on_control(&mut p.rx, &confirm[..cl], now, Some(&mut response)).unwrap();
    }

    #[test]
    fn expired_rekey_response_is_not_cached() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let mut init_pkt = [0u8; 512];
        let mut response = [0u8; 512];
        let mut confirm = [0u8; 512];
        let now = p.now;
        let il = p.tx.start_rekey(&mut p.rng, now, &mut init_pkt).unwrap();
        p.rx.on_hello_init(
            &mut p.rng,
            &init_pkt[..il],
            &p.addr,
            &p.adm,
            now,
            &mut response,
        )
        .unwrap();
        p.now += CONFIRM_TIMEOUT_NS;
        let now = p.now;
        assert_eq!(
            Err(Status::P3Timeout.into()),
            p.rx.tick(&mut p.rng, now, &mut confirm)
        );
        let HelloInitOutcome::Resp(rl) =
            p.rx.on_hello_init(
                &mut p.rng,
                &init_pkt[..il],
                &p.addr,
                &p.adm,
                now,
                &mut response,
            )
            .unwrap()
        else {
            panic!("expected HELLO_RESP");
        };
        let cl =
            p.tx.on_hello_resp(&response[..rl], now, &mut confirm)
                .unwrap();
        control::on_control(&mut p.rx, &confirm[..cl], now, Some(&mut response)).unwrap();
    }

    #[test]
    fn tick_drives_hourly_rotation_and_daily_rekey() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let mut packet = [0u8; 512];
        let mut reply = [0u8; 512];

        p.now += 60 * 60 * 1_000_000_000;
        let now = p.now;
        p.tx.note_activity(now, true).unwrap();
        let len = p.tx.tick(&mut p.rng, now, &mut packet).unwrap();
        let mut epoch = [0u8; 1];
        let ctrl = media::decode_control(
            &packet[..len],
            Some(p.rx.media().unwrap()),
            0,
            now,
            true,
            &mut epoch,
        )
        .unwrap();
        assert_eq!(protocol::CtrlType::EpochAdvance as u8, ctrl.control_type);
        assert_eq!(&[1], ctrl.body);
        control::on_control(&mut p.rx, &packet[..len], now, Some(&mut reply)).unwrap();

        p.now += 23 * 60 * 60 * 1_000_000_000;
        let now = p.now;
        p.tx.note_activity(now, true).unwrap();
        let len = p.tx.tick(&mut p.rng, now, &mut packet).unwrap();
        assert_eq!(State::Rekeying, p.tx.state());
        let hello = control::hello_decode(&packet[..len]).unwrap();
        assert_eq!(protocol::HsType::HelloInit as u8, hello.hs_type);
    }

    #[test]
    fn borrowed_media_lifetime_across_rekey() {
        let mut p = Peers::init(1_000_000_000, false);
        p.establish();
        let before = p.rx.media().unwrap().info().unwrap();
        let tm = std::ptr::from_mut(p.tx.media().unwrap());

        p.now += 1_000_000;
        let now = p.now;
        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        let al = p.tx.start_rekey(&mut p.rng, now, &mut a).unwrap();
        let HelloInitOutcome::Resp(bl) =
            p.rx.on_hello_init(&mut p.rng, &a[..al], &p.addr, &p.adm, now, &mut b)
                .unwrap()
        else {
            panic!("expected HELLO_RESP");
        };
        let rm = std::ptr::from_mut(p.rx.media().unwrap());
        let after_init = p.rx.media().unwrap().info().unwrap();
        assert_eq!(before.session_id, after_init.session_id);
        let conf = p.tx.on_hello_resp(&b[..bl], now, &mut a).unwrap();
        control::on_control(&mut p.rx, &a[..conf], now, Some(&mut b)).unwrap();

        assert_eq!(rm, std::ptr::from_mut(p.rx.media().unwrap()));
        let after = p.rx.media().unwrap().info().unwrap();
        assert_ne!(before.session_id, after.session_id);
        assert_eq!(tm, std::ptr::from_mut(p.tx.media().unwrap()));
        assert_eq!(
            after.session_id,
            p.tx.media().unwrap().info().unwrap().session_id
        );

        let close_pkt = p.tx.close(0, now, Some(&mut a)).unwrap();
        control::on_control(&mut p.rx, &a[..close_pkt], now, Some(&mut b)).unwrap();
        assert_eq!(State::Idle, p.rx.state());
    }

    #[test]
    fn cookie_retry_round_trip() {
        let mut p = Peers::init(1_000_000_000, false);
        let now = p.now;
        let cfg = Config {
            is_initiator: false,
            suite: protocol::CipherSuite::IkAesGcm,
            local_static: noise::test_keypair_increment(0x30),
            peer_static: noise::test_keypair_increment(0x10).public,
            require_cookie: true,
            local_params: default_params(protocol::Role::Sink),
            ..Config::default()
        };
        let mut rx = Session::new(&cfg).unwrap();

        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        let al = p.tx.start(&mut p.rng, now, &mut a).unwrap();
        let HelloInitOutcome::Retry(retry_len) = rx
            .on_hello_init(&mut p.rng, &a[..al], &p.addr, &p.adm, now, &mut b)
            .unwrap()
        else {
            panic!("expected HELLO_RETRY");
        };
        let retry = control::hello_decode(&b[..retry_len]).unwrap();
        assert_eq!(protocol::HsType::HelloRetry as u8, retry.hs_type);
        assert_eq!(protocol::HS_COOKIE_SIZE, retry.body.len());
        let al2 = p.tx.on_hello_retry(&b[..retry_len], now, &mut a).unwrap();
        let HelloInitOutcome::Resp(bl) = rx
            .on_hello_init(&mut p.rng, &a[..al2], &p.addr, &p.adm, now, &mut b)
            .unwrap()
        else {
            panic!("expected HELLO_RESP");
        };
        let hello = control::hello_decode(&b[..bl]).unwrap();
        assert_eq!(protocol::HsType::HelloResp as u8, hello.hs_type);
        p.tx.on_hello_resp(&b[..bl], now, &mut a).unwrap();
    }

    #[test]
    fn create_rejects_foreign_session_inputs() {
        let base = Config {
            local_static: noise::test_keypair_increment(0x10),
            peer_static: noise::test_keypair_increment(0x30).public,
            local_params: default_params(protocol::Role::Source),
            ..Config::default()
        };
        let mut cfg = Config {
            confirm_code: 1,
            ..base
        };
        assert_eq!(Err(Status::Invalid), Session::new(&cfg).map(|_| ()));
        cfg.pairing_mode = true;
        cfg.confirm_code = 1_000_000;
        assert_eq!(Err(Status::Invalid), Session::new(&cfg).map(|_| ()));
        cfg.confirm_code = 999_999;
        let _ = Session::new(&cfg).unwrap();
    }

    #[test]
    fn pairing_mode_handshake_with_a_confirm_code() {
        let init_kp = noise::test_keypair_increment(0x10);
        let resp_kp = noise::test_keypair_increment(0x30);
        let init_pub = init_kp.public;
        let resp_pub = resp_kp.public;
        let code = crate::identity::pairing_code(init_pub, resp_pub);
        let mut p = Peers::init(1_000_000_000, false);
        let now = p.now;
        let tx_cfg = Config {
            is_initiator: true,
            suite: protocol::CipherSuite::IkAesGcm,
            local_static: init_kp,
            peer_static: resp_pub,
            pairing_mode: true,
            confirm_code: code,
            local_params: default_params(protocol::Role::Source),
            ..Config::default()
        };
        let mut tx = Session::new(&tx_cfg).unwrap();
        let mut rx_cfg = Config {
            is_initiator: false,
            suite: protocol::CipherSuite::IkAesGcm,
            local_static: resp_kp,
            // Unprovisioned responder does not know the initiator key yet.
            peer_static: [0u8; 32],
            pairing_mode: true,
            confirm_code: (code + 1) % 1_000_000,
            local_params: default_params(protocol::Role::Sink),
            ..Config::default()
        };
        let mut rx = Session::new(&rx_cfg).unwrap();

        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        let al = tx.start(&mut p.rng, now, &mut a).unwrap();
        assert_eq!(
            Err(Status::P3Prologue.into()),
            rx.on_hello_init(&mut p.rng, &a[..al], &p.addr, &p.adm, now, &mut b)
        );
        rx_cfg.confirm_code = code;
        let mut rx2 = Session::new(&rx_cfg).unwrap();
        let HelloInitOutcome::Resp(bl) = rx2
            .on_hello_init(&mut p.rng, &a[..al], &p.addr, &p.adm, now, &mut b)
            .unwrap()
        else {
            panic!("expected HELLO_RESP");
        };
        assert_eq!(init_pub, rx2.peer_static());
        tx.on_hello_resp(&b[..bl], now, &mut a).unwrap();
    }

    #[test]
    fn viewer_pull_sink_initiates_with_wildcard_format_and_on_media_accepts_burst_parity() {
        let mut p = Peers::init(1_000_000_000, false);
        let now = p.now;
        let src_kp = noise::test_keypair_increment(0x10);
        let sink_kp = noise::test_keypair_increment(0x30);
        let src_pub = src_kp.public;
        let sink_pub = sink_kp.public;

        let mut sink_params = default_params(protocol::Role::Sink);
        sink_params.width = 0;
        sink_params.height = 0;
        let mut sink = Session::new(&Config {
            is_initiator: true,
            suite: protocol::CipherSuite::IkAesGcm,
            local_static: sink_kp,
            peer_static: src_pub,
            local_params: sink_params,
            ..Config::default()
        })
        .unwrap();

        let mut src_params = default_params(protocol::Role::Source);
        src_params.width = 1280;
        src_params.height = 720;
        src_params.fps_num = 30;
        src_params.strip_count = 1;
        src_params.pixfmt = protocol::PixelFormat::Nv12;
        let mut src = Session::new(&Config {
            is_initiator: false,
            suite: protocol::CipherSuite::IkAesGcm,
            local_static: src_kp,
            peer_static: sink_pub,
            local_params: src_params,
            ..Config::default()
        })
        .unwrap();

        let mut a = [0u8; 512];
        let mut b = [0u8; 512];
        let al = sink.start(&mut p.rng, now, &mut a).unwrap();
        let HelloInitOutcome::Resp(bl) = src
            .on_hello_init(&mut p.rng, &a[..al], &p.addr, &p.adm, now, &mut b)
            .unwrap()
        else {
            panic!("expected HELLO_RESP");
        };
        let confirm_len = sink.on_hello_resp(&b[..bl], now, &mut a).unwrap();
        assert_eq!(1280, sink.agreed().unwrap().width);
        assert_eq!(720, sink.agreed().unwrap().height);
        assert_eq!(30, sink.agreed().unwrap().fps_num);
        assert_eq!(1, sink.agreed().unwrap().strip_count);

        // Confirm the responder so it enters Established before emitting media.
        control::on_control(&mut src, &a[..confirm_len], now, Some(&mut b)).unwrap();
        assert_eq!(State::Established, src.state());

        // Verify BURST_PARITY (dir = 0) passes on_media even when Sink initiated.
        let mut burst_pkt = [0u8; 256];
        let hdr = media::Header {
            msg_type: protocol::MsgType::BURST_PARITY.0,
            flags: protocol::flags::AUTH | protocol::flags::ENCRYPTED,
            codec_profile: protocol::CodecProfile::Raw as u8,
            key_epoch: src.media().unwrap().current_epoch(),
            session_id: src.media().unwrap().session_id(),
            frame_id: 0,
            pts_90khz: 0,
            strip_id: 0,
            frag_idx: 0,
            mtu_width: protocol::P2_DEFAULT_MTU_WIDTH,
            strip_size: 4,
        };
        let plen = media::seal_packet(
            &hdr,
            Some(src.media().unwrap()),
            0,
            &[1, 2, 3, 4],
            &mut burst_pkt,
        )
        .unwrap();
        control::on_media(&mut sink, &burst_pkt[..plen], now).unwrap();
    }

    #[test]
    fn session_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Session>();
    }
}
