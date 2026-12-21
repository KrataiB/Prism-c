//! Responder admission (specification sections 8.5 and 8.6): stateless HMAC
//! cookies, a per-source and global token-bucket rate limiter, and the bounded
//! duplicate-handshake cache.

use prism_core::bytes::{write_be16, write_be32};
use prism_core::protocol;
use prism_core::types::PeerAddr;
use prism_core::{RandomSource, Status};
use prism_crypto::{self, Zeroizing};
use zeroize::Zeroize as _;

pub const COOKIE_BUCKET_SEC: u64 = 60;
pub const CACHE_TTL_NS: u64 = 10 * NS_PER_SEC;
pub const CACHE_MAX_TOTAL: usize = 256;
pub const CACHE_MAX_PER_IP: usize = 4;
pub const INIT_TIMEOUT_NS: u64 = 8 * NS_PER_SEC;
pub const CONFIRM_TIMEOUT_NS: u64 = NS_PER_SEC;
pub const IDLE_KEEPALIVE_NS: u64 = NS_PER_SEC;
pub const SILENCE_TIMEOUT_NS: u64 = 5 * NS_PER_SEC;
pub const MAX_RETRANSMITS: u32 = 14;

const NS_PER_SEC: u64 = 1_000_000_000;

const fn bucket_of(now_ns: u64) -> u32 {
    ((now_ns / NS_PER_SEC) / COOKIE_BUCKET_SEC) as u32
}

/// Stateless cookie context: a 32-byte secret rotated every 60-second bucket,
/// with the previous bucket's secret accepted for one more bucket.
pub struct CookieCtx {
    cur_secret: Zeroizing<[u8; 32]>,
    prev_secret: Zeroizing<[u8; 32]>,
    has_prev: bool,
    cur_bucket: u32,
}

impl CookieCtx {
    /// Initializes a cookie context using `rng`.
    ///
    /// # Errors
    /// [`Status::Io`] when `rng` fails to provide the initial secret.
    pub fn new(rng: &mut dyn RandomSource, now_ns: u64) -> Result<Self, Status> {
        let mut cur_secret = Zeroizing::new([0u8; 32]);
        rng.fill(cur_secret.as_mut())?;
        Ok(Self {
            cur_secret,
            prev_secret: Zeroizing::new([0u8; 32]),
            has_prev: false,
            cur_bucket: bucket_of(now_ns),
        })
    }

    /// Rotates the cookie secret when the time bucket advances. On RNG failure
    /// the previous secret and bucket remain intact.
    ///
    /// # Errors
    /// [`Status::Io`] when `rng` fails.
    pub fn rotate_if_needed(
        &mut self,
        rng: &mut dyn RandomSource,
        now_ns: u64,
    ) -> Result<(), Status> {
        let b = bucket_of(now_ns);
        if b == self.cur_bucket {
            return Ok(());
        }
        let mut next_secret = Zeroizing::new([0u8; 32]);
        rng.fill(next_secret.as_mut())?;
        if b == self.cur_bucket.wrapping_add(1) {
            self.prev_secret = core::mem::replace(&mut self.cur_secret, next_secret);
            self.has_prev = true;
        } else {
            self.prev_secret.zeroize();
            self.has_prev = false;
            self.cur_secret = next_secret;
        }
        self.cur_bucket = b;
        Ok(())
    }

    fn compute_with(
        secret: &[u8; 32],
        addr: &PeerAddr,
        e_prefix: [u8; 8],
        bucket: u32,
    ) -> [u8; protocol::HS_COOKIE_SIZE] {
        let mut port_be = [0u8; 2];
        let mut bucket_be = [0u8; 4];
        write_be16(&mut port_be, addr.port);
        write_be32(&mut bucket_be, bucket);

        // Max input: 16-byte IPv6 + 2-byte port + 8-byte e_prefix + 4-byte bucket = 30.
        let mut mac_input = [0u8; 30];
        let ip = addr.ip_slice();
        let mut pos = 0usize;
        mac_input[pos..pos + ip.len()].copy_from_slice(ip);
        pos += ip.len();
        mac_input[pos..pos + 2].copy_from_slice(&port_be);
        pos += 2;
        mac_input[pos..pos + 8].copy_from_slice(&e_prefix);
        pos += 8;
        mac_input[pos..pos + 4].copy_from_slice(&bucket_be);
        pos += 4;

        let mut full = prism_crypto::hmac_sha256(secret, &mac_input[..pos]);
        let mut cookie = [0u8; protocol::HS_COOKIE_SIZE];
        cookie.copy_from_slice(&full[..protocol::HS_COOKIE_SIZE]);
        prism_crypto::zeroize(&mut full);
        cookie
    }

    /// `Trunc16(HMAC-SHA-256(secret, src_ip || src_port || e[0:8] || bucket))`.
    ///
    /// # Errors
    /// [`Status::Io`] when rotating the cookie secret fails.
    pub fn compute(
        &mut self,
        rng: &mut dyn RandomSource,
        addr: &PeerAddr,
        e_prefix: [u8; 8],
        now_ns: u64,
    ) -> Result<[u8; protocol::HS_COOKIE_SIZE], Status> {
        self.rotate_if_needed(rng, now_ns)?;
        Ok(Self::compute_with(
            &self.cur_secret,
            addr,
            e_prefix,
            self.cur_bucket,
        ))
    }

    /// Accepts a cookie from the current or, for one bucket, the previous
    /// secret.
    ///
    /// # Errors
    /// [`Status::Io`] when rotating the cookie secret fails.
    pub fn verify(
        &mut self,
        rng: &mut dyn RandomSource,
        addr: &PeerAddr,
        e_prefix: [u8; 8],
        cookie: [u8; protocol::HS_COOKIE_SIZE],
        now_ns: u64,
    ) -> Result<bool, Status> {
        self.rotate_if_needed(rng, now_ns)?;
        let expect = Self::compute_with(&self.cur_secret, addr, e_prefix, self.cur_bucket);
        if prism_crypto::ct_eq(&expect, &cookie) {
            return Ok(true);
        }
        if self.has_prev && self.cur_bucket > 0 {
            let prev = Self::compute_with(
                &self.prev_secret,
                addr,
                e_prefix,
                self.cur_bucket.wrapping_sub(1),
            );
            if prism_crypto::ct_eq(&prev, &cookie) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn zeroize(&mut self) {
        self.cur_secret.zeroize();
        self.prev_secret.zeroize();
        self.has_prev = false;
    }
}

#[derive(Clone, Copy)]
struct RateBucket {
    addr: PeerAddr,
    tokens_milli: u64,
    last_ns: u64,
    used: bool,
}

impl RateBucket {
    const fn empty() -> Self {
        Self {
            addr: PeerAddr::v4([0; 4], 0),
            tokens_milli: 0,
            last_ns: 0,
            used: false,
        }
    }
}

/// Token bucket: `per_ip_per_sec` per source address and `global_per_sec`
/// overall, both in 1/1000-token units.
pub struct RateLimiter {
    pub per_ip_per_sec: u32,
    pub global_per_sec: u32,
    global_tokens_milli: u64,
    global_last_ns: u64,
    buckets: [RateBucket; 64],
}

impl RateLimiter {
    #[must_use]
    pub const fn new(per_ip_per_sec: u32, global_per_sec: u32) -> Self {
        Self {
            per_ip_per_sec,
            global_per_sec,
            global_tokens_milli: (global_per_sec as u64) * 1000,
            global_last_ns: 0,
            buckets: [RateBucket::empty(); 64],
        }
    }

    pub fn allow(&mut self, addr: &PeerAddr, now_ns: u64) -> bool {
        refill(
            &mut self.global_tokens_milli,
            &mut self.global_last_ns,
            self.global_per_sec,
            now_ns,
        );
        if self.global_tokens_milli < 1000 {
            return false;
        }

        let mut slot: Option<usize> = None;
        let mut oldest = 0usize;
        for (i, bucket) in self.buckets.iter().enumerate() {
            if bucket.used && bucket.addr.same_ip(addr) {
                slot = Some(i);
                break;
            }
            if !bucket.used && slot.is_none() {
                slot = Some(i);
            }
            if bucket.last_ns < self.buckets[oldest].last_ns {
                oldest = i;
            }
        }
        let b = &mut self.buckets[slot.unwrap_or(oldest)];
        if !b.used || !b.addr.same_ip(addr) {
            b.used = true;
            b.addr = *addr;
            b.addr.port = 0;
            b.tokens_milli = u64::from(self.per_ip_per_sec) * 1000;
            b.last_ns = now_ns;
        } else {
            refill(
                &mut b.tokens_milli,
                &mut b.last_ns,
                self.per_ip_per_sec,
                now_ns,
            );
        }
        if b.tokens_milli < 1000 {
            return false;
        }
        b.tokens_milli -= 1000;
        self.global_tokens_milli -= 1000;
        true
    }
}

fn refill(tokens_milli: &mut u64, last_ns: &mut u64, rate_per_sec: u32, now_ns: u64) {
    let cap: u64 = u64::from(rate_per_sec) * 1000;
    if *last_ns == 0 {
        *tokens_milli = cap;
        *last_ns = now_ns;
        return;
    }
    if now_ns > *last_ns {
        let dt_ns = now_ns - *last_ns;
        let add: u64 =
            ((u128::from(dt_ns) * u128::from(rate_per_sec) * 1000) / u128::from(NS_PER_SEC)) as u64;
        if add > 0 {
            if add >= cap || *tokens_milli > cap - add {
                *tokens_milli = cap;
            } else {
                *tokens_milli += add;
            }
            *last_ns = now_ns;
        }
    }
}

/// Cached responder handshake response.
pub struct CacheEntry {
    used: bool,
    addr: PeerAddr,
    e_pub: [u8; 32],
    resp_pkt: [u8; protocol::HS_MAX_UDP_PAYLOAD],
    resp_len: usize,
    created_ns: u64,
    pub owner_id: u64,
}

impl CacheEntry {
    const fn empty() -> Self {
        Self {
            used: false,
            addr: PeerAddr::v4([0; 4], 0),
            e_pub: [0; 32],
            resp_pkt: [0; protocol::HS_MAX_UDP_PAYLOAD],
            resp_len: 0,
            created_ns: 0,
            owner_id: 0,
        }
    }
}

/// Bounded cache of responder handshake responses keyed by
/// (source address, source port, client ephemeral key).
pub struct HandshakeCache {
    entries: [CacheEntry; CACHE_MAX_TOTAL],
    pub max_per_ip: usize,
    pub ttl_ns: u64,
}

impl HandshakeCache {
    #[must_use]
    pub fn new(ttl_ns: u64, max_per_ip: usize) -> Self {
        let entries = std::array::from_fn(|_| CacheEntry::empty());
        Self {
            entries,
            ttl_ns: if ttl_ns == 0 { CACHE_TTL_NS } else { ttl_ns },
            max_per_ip: if max_per_ip == 0 {
                CACHE_MAX_PER_IP
            } else {
                max_per_ip
            },
        }
    }

    pub(crate) fn find(
        &self,
        addr: &PeerAddr,
        e_pub: [u8; 32],
        now_ns: u64,
    ) -> Option<&CacheEntry> {
        self.entries.iter().find(|e| {
            e.used
                && now_ns >= e.created_ns
                && now_ns - e.created_ns <= self.ttl_ns
                && e.addr == *addr
                && e.e_pub == e_pub
        })
    }

    /// Copies a cached response into `out_pkt` and returns `(owner_id, len)`.
    pub fn lookup_with_owner(
        &self,
        addr: &PeerAddr,
        e_pub: [u8; 32],
        now_ns: u64,
        out_pkt: &mut [u8],
    ) -> Option<(u64, Result<usize, Status>)> {
        let e = self.find(addr, e_pub, now_ns)?;
        if out_pkt.len() < e.resp_len {
            return Some((e.owner_id, Err(Status::BufferTooSmall)));
        }
        out_pkt[..e.resp_len].copy_from_slice(&e.resp_pkt[..e.resp_len]);
        Some((e.owner_id, Ok(e.resp_len)))
    }

    /// Copies a cached response into `out_pkt`.
    pub fn lookup(
        &self,
        addr: &PeerAddr,
        e_pub: [u8; 32],
        now_ns: u64,
        out_pkt: &mut [u8],
    ) -> Option<usize> {
        let (_, res) = self.lookup_with_owner(addr, e_pub, now_ns, out_pkt)?;
        res.ok()
    }

    pub fn remove(&mut self, owner_id: u64) {
        for e in &mut self.entries {
            if e.used && e.owner_id == owner_id {
                e.used = false;
            }
        }
    }

    /// Inserts a response. A new ephemeral from the same address replaces the
    /// old entry; per-IP and total bounds evict the oldest entries.
    pub fn put(
        &mut self,
        addr: &PeerAddr,
        e_pub: [u8; 32],
        resp_pkt: &[u8],
        now_ns: u64,
    ) -> Option<&mut CacheEntry> {
        if resp_pkt.len() > protocol::HS_MAX_UDP_PAYLOAD {
            return None;
        }

        let mut free_idx: Option<usize> = None;
        let mut oldest: Option<(usize, u64)> = None;
        let mut ip_count: usize = 0;
        let mut ip_oldest: Option<(usize, u64)> = None;
        let mut exact_match: Option<usize> = None;

        for (i, e) in self.entries.iter_mut().enumerate() {
            if e.used && now_ns > e.created_ns && now_ns - e.created_ns > self.ttl_ns {
                e.used = false;
            }
            if !e.used {
                if free_idx.is_none() {
                    free_idx = Some(i);
                }
                continue;
            }
            if e.addr == *addr {
                exact_match = Some(i);
                break;
            }
            if e.addr.same_ip(addr) {
                ip_count += 1;
                if ip_oldest.is_none_or(|(_, ts)| e.created_ns < ts) {
                    ip_oldest = Some((i, e.created_ns));
                }
            }
            if oldest.is_none_or(|(_, ts)| e.created_ns < ts) {
                oldest = Some((i, e.created_ns));
            }
        }

        let target = if let Some(idx) = exact_match {
            idx
        } else if ip_count >= self.max_per_ip
            && let Some((idx, _)) = ip_oldest
        {
            idx
        } else {
            free_idx.or_else(|| oldest.map(|(idx, _)| idx)).unwrap_or(0)
        };

        let dst = &mut self.entries[target];
        dst.used = true;
        dst.addr = *addr;
        dst.e_pub = e_pub;
        dst.resp_pkt[..resp_pkt.len()].copy_from_slice(resp_pkt);
        dst.resp_len = resp_pkt.len();
        dst.created_ns = now_ns;
        dst.owner_id = 0;
        Some(dst)
    }
}

/// One admission context shared by responder sessions on a thread.
pub struct Admission {
    pub cookie: CookieCtx,
    pub rate: RateLimiter,
    pub cache: HandshakeCache,
    pub next_owner_id: u64,
}

impl Admission {
    /// Creates admission with defaults: 10 requests/s per IP, 1000 total,
    /// 256 cached responses (4 per IP, 10 s TTL).
    ///
    /// # Errors
    /// [`Status::Io`] when `rng` fails to seed the cookie secret.
    pub fn new(rng: &mut dyn RandomSource, now_ns: u64) -> Result<Self, Status> {
        Ok(Self {
            cookie: CookieCtx::new(rng, now_ns)?,
            rate: RateLimiter::new(10, 1000),
            cache: HandshakeCache::new(CACHE_TTL_NS, CACHE_MAX_PER_IP),
            next_owner_id: 0,
        })
    }

    /// Erases cookie secrets explicitly (`Drop` also zeroizes them).
    pub fn destroy(&mut self) {
        self.cookie.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    struct FailingRandom;

    impl RandomSource for FailingRandom {
        fn fill(&mut self, _out: &mut [u8]) -> Result<(), Status> {
            Err(Status::Io)
        }
    }

    #[test]
    fn cookie_accepts_current_bucket_tolerates_one_rotation_expires_after_two() {
        let t0: u64 = 1000 * NS_PER_SEC;
        let mut rng = TestRandom(1);
        let mut cc = CookieCtx::new(&mut rng, t0).unwrap();
        let a = PeerAddr::v4([127, 0, 0, 1], 5290);
        let ep = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let cookie = cc.compute(&mut rng, &a, ep, t0).unwrap();
        assert!(cc.verify(&mut rng, &a, ep, cookie, t0).unwrap());
        let a2 = PeerAddr::v4([127, 0, 0, 1], 5291);
        assert!(!cc.verify(&mut rng, &a2, ep, cookie, t0).unwrap());
        assert!(
            cc.verify(&mut rng, &a, ep, cookie, t0 + 60 * NS_PER_SEC)
                .unwrap()
        );
        assert!(
            !cc.verify(&mut rng, &a, ep, cookie, t0 + 120 * NS_PER_SEC)
                .unwrap()
        );
    }

    #[test]
    fn cookie_reports_rng_failures_without_zero_secrets() {
        let mut fail = FailingRandom;
        assert_eq!(Err(Status::Io), CookieCtx::new(&mut fail, 0).map(|_| ()));
        let mut rng = TestRandom(1);
        let mut cc = CookieCtx::new(&mut rng, 0).unwrap();
        assert_eq!(
            Err(Status::Io),
            cc.rotate_if_needed(&mut fail, 60 * NS_PER_SEC)
        );
    }

    #[test]
    fn cookie_binds_the_ephemeral_prefix_and_the_address_family() {
        let t0: u64 = 1234;
        let mut rng = TestRandom(2);
        let mut cc = CookieCtx::new(&mut rng, t0).unwrap();
        let v4 = PeerAddr::v4([10, 1, 2, 3], 7);
        let mut v6_bytes = [0u8; 16];
        v6_bytes[..4].copy_from_slice(&[10, 1, 2, 3]);
        let v6 = PeerAddr::v6(v6_bytes, 7);
        let ep = [9u8, 8, 7, 6, 5, 4, 3, 2];
        let cookie = cc.compute(&mut rng, &v4, ep, t0).unwrap();
        assert!(!cc.verify(&mut rng, &v6, ep, cookie, t0).unwrap());
        let mut other_ep = ep;
        other_ep[0] ^= 1;
        assert!(!cc.verify(&mut rng, &v4, other_ep, cookie, t0).unwrap());
    }

    #[test]
    fn rate_limiter_per_ip_and_refill() {
        let t0: u64 = 5_000_000_000;
        let mut rl = RateLimiter::new(2, 10);
        let a = PeerAddr::v4([127, 0, 0, 1], 5290);
        assert!(rl.allow(&a, t0));
        assert!(rl.allow(&a, t0));
        assert!(!rl.allow(&a, t0));
        assert!(rl.allow(&a, t0 + NS_PER_SEC));
    }

    #[test]
    fn rate_limiter_global_cap() {
        let mut rl = RateLimiter::new(100, 2);
        let a = PeerAddr::v4([1, 0, 0, 1], 1);
        let b = PeerAddr::v4([2, 0, 0, 1], 1);
        let c = PeerAddr::v4([3, 0, 0, 1], 1);
        assert!(rl.allow(&a, 1));
        assert!(rl.allow(&b, 1));
        assert!(!rl.allow(&c, 1));
    }

    #[test]
    fn handshake_cache_hit_ttl_expiry_and_ownership() {
        let t0: u64 = 1_000_000_000;
        let mut cache = HandshakeCache::new(CACHE_TTL_NS, 4);
        let a = PeerAddr::v4([10, 0, 0, 1], 4000);
        let mut e32 = [0u8; 32];
        e32[0] = 9;
        let fake_resp = b"CACHED-RESPONSE";
        let mut out = [0u8; 64];
        let entry = cache.put(&a, e32, fake_resp, t0).unwrap();
        entry.owner_id = 7;
        let got = cache
            .lookup(&a, e32, t0 + 5 * NS_PER_SEC, &mut out)
            .unwrap();
        assert_eq!(fake_resp.len(), got);
        assert_eq!(fake_resp, &out[..got]);
        assert!(
            cache
                .lookup(&a, e32, t0 + 11 * NS_PER_SEC, &mut out)
                .is_none()
        );
        cache.remove(7);
    }

    #[test]
    fn handshake_cache_is_bounded_per_ip_and_overall() {
        let t0: u64 = 100;
        let mut cache = HandshakeCache::new(CACHE_TTL_NS, 2);
        let mut resp = [0xAAu8];
        for i in 0..3u16 {
            let a = PeerAddr::v4([10, 0, 0, 2], 4000 + i);
            let mut e = [0u8; 32];
            e[0] = i as u8;
            resp[0] = i as u8;
            cache.put(&a, e, &resp, t0 + u64::from(i)).unwrap();
        }
        let live = cache.entries.iter().filter(|e| e.used).count();
        assert_eq!(2, live);

        let mut newest_e = [0u8; 32];
        newest_e[0] = 2;
        let newest_addr = PeerAddr::v4([10, 0, 0, 2], 4002);
        let mut out = [0u8; 8];
        assert_eq!(
            1,
            cache
                .lookup(&newest_addr, newest_e, t0 + 5, &mut out)
                .unwrap()
        );
        assert_eq!(2, out[0]);
        let oldest_addr = PeerAddr::v4([10, 0, 0, 2], 4000);
        let mut oldest_e = [0u8; 32];
        oldest_e[0] = 0;
        assert!(
            cache
                .lookup(&oldest_addr, oldest_e, t0 + 5, &mut out)
                .is_none()
        );

        let mut e = [0u8; 32];
        e[0] = 9;
        cache.put(&newest_addr, e, &resp, t0 + 10).unwrap();
        let live = cache.entries.iter().filter(|x| x.used).count();
        assert_eq!(2, live);
    }

    #[test]
    fn admission_defaults() {
        let mut rng = TestRandom(3);
        let admission = Admission::new(&mut rng, 42).unwrap();
        assert_eq!(10, admission.rate.per_ip_per_sec);
        assert_eq!(1000, admission.rate.global_per_sec);
        assert_eq!(CACHE_MAX_PER_IP, admission.cache.max_per_ip);
        assert_eq!(0, admission.next_owner_id);
    }
}
