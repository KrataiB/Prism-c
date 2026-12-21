//! Identity, provisioning and pairing records (specification section 8.2):
//! X25519 static keypairs, public-key fingerprints, six-digit pairing codes,
//! the pairing record text format v1, hex conversion and secret erasure.

use core::fmt;

use prism_core::bytes::read_be32;
use prism_core::protocol::Role;
use prism_core::{RandomSource, Status};
use prism_crypto::{self, KeyPair, Sha256Hasher, Zeroizing};
use zeroize::Zeroize as _;

/// Peer name capacity of a pairing record, including the terminating NUL.
pub const PAIR_NAME_CAP: usize = 64;
/// Fingerprint text length excluding the NUL: "xxxx-xxxx-xxxx-xxxx".
pub const FINGERPRINT_LEN: usize = 19;
/// Upper bound of a formatted pairing record in bytes (including trailing NUL).
const MAX_PAIRING_TEXT: usize = 512;

/// Pairing record. PSK bytes are private, zeroized on drop and redacted in `Debug`.
#[derive(Clone)]
pub struct PairingRecord {
    pub peer_name: [u8; PAIR_NAME_CAP],
    pub peer_static: [u8; 32],
    pub local_static: [u8; 32],
    pub role: Role,
    /// `0..=999_999`.
    pub confirm_code: u32,
    pub has_psk: bool,
    psk: Zeroizing<[u8; 32]>,
}

impl fmt::Debug for PairingRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingRecord")
            .field("peer_name", &self.name())
            .field("role", &self.role)
            .field("confirm_code", &self.confirm_code)
            .field("has_psk", &self.has_psk)
            .field("psk", &if self.has_psk { "<redacted>" } else { "<none>" })
            .finish_non_exhaustive()
    }
}

impl Default for PairingRecord {
    fn default() -> Self {
        Self {
            peer_name: [0; PAIR_NAME_CAP],
            peer_static: [0; 32],
            local_static: [0; 32],
            role: Role::Source,
            confirm_code: 0,
            has_psk: false,
            psk: Zeroizing::new([0; 32]),
        }
    }
}

impl PairingRecord {
    /// Copies `name` into the record (`<= 63` bytes, no CR or LF).
    ///
    /// # Errors
    /// [`Status::Invalid`] for an oversized name or embedded CR/LF.
    pub fn set_name(&mut self, text: &[u8]) -> Result<(), Status> {
        if text.len() >= PAIR_NAME_CAP || text.contains(&b'\n') || text.contains(&b'\r') {
            return Err(Status::Invalid);
        }
        self.peer_name = [0; PAIR_NAME_CAP];
        self.peer_name[..text.len()].copy_from_slice(text);
        Ok(())
    }

    #[must_use]
    pub fn name(&self) -> &[u8] {
        match self.peer_name.iter().position(|&b| b == 0) {
            Some(n) => &self.peer_name[..n],
            None => &self.peer_name,
        }
    }

    pub fn set_psk(&mut self, psk: [u8; 32]) {
        self.psk = Zeroizing::new(psk);
        self.has_psk = true;
    }

    #[must_use]
    pub fn psk(&self) -> Option<&[u8; 32]> {
        self.has_psk.then_some(&self.psk)
    }

    pub fn clear_psk(&mut self) {
        self.psk.zeroize();
        self.has_psk = false;
    }
}

/// Generates a fresh X25519 static keypair from `rng`.
///
/// # Errors
/// [`Status::Io`] when the random source fails.
pub fn generate_keypair(rng: &mut dyn RandomSource) -> Result<KeyPair, Status> {
    let mut seed = Zeroizing::new([0u8; 32]);
    rng.fill(seed.as_mut())?;
    Ok(KeyPair::from_secret(*seed))
}

/// Erases the PSK of a pairing record.
pub fn zeroize_record(rec: &mut PairingRecord) {
    rec.psk.zeroize();
}

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// Encodes `input` as lowercase hex into `out`, which must hold `2 * input.len()`
/// bytes; no terminator is written.
///
/// # Panics
/// When `out` is shorter than `2 * input.len()`.
pub fn hex_encode(input: &[u8], out: &mut [u8]) {
    let need = input.len().checked_mul(2).expect("hex output length");
    assert!(out.len() >= need);
    for (i, byte) in input.iter().enumerate() {
        out[i * 2] = HEX_LOWER[usize::from(byte >> 4)];
        out[i * 2 + 1] = HEX_LOWER[usize::from(byte & 0x0F)];
    }
}

const fn hex_nibble_lower(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(10 + (c - b'a')),
        _ => None,
    }
}

/// Decodes exactly `hex.len() == 2 * out.len()` lowercase hex characters.
/// `out` is left unchanged on error (uppercase is rejected).
///
/// # Errors
/// [`Status::Invalid`] for a length mismatch or a non-lowercase-hex byte.
pub fn hex_decode_lower(hex: &[u8], out: &mut [u8]) -> Result<(), Status> {
    if out.len().checked_mul(2) != Some(hex.len()) {
        return Err(Status::Invalid);
    }
    if hex.iter().any(|&c| hex_nibble_lower(c).is_none()) {
        return Err(Status::Invalid);
    }
    for (i, byte) in out.iter_mut().enumerate() {
        let hi = hex_nibble_lower(hex[i * 2]).unwrap();
        let lo = hex_nibble_lower(hex[i * 2 + 1]).unwrap();
        *byte = (hi << 4) | lo;
    }
    Ok(())
}

/// First 8 bytes of SHA-256(pub) as 16 lowercase hex digits in four groups
/// separated by '-', plus a terminating NUL: `out[0..19]` is the text.
pub fn fingerprint(pub_key: [u8; 32], out: &mut [u8; FINGERPRINT_LEN + 1]) {
    let hash = prism_crypto::sha256(&pub_key);
    let mut pos = 0usize;
    for (i, byte) in hash.iter().enumerate().take(8) {
        if i > 0 && i % 2 == 0 {
            out[pos] = b'-';
            pos += 1;
        }
        out[pos] = HEX_LOWER[usize::from(byte >> 4)];
        out[pos + 1] = HEX_LOWER[usize::from(byte & 0x0F)];
        pos += 2;
    }
    out[pos] = 0;
}

/// Six-digit pairing code (`0..=999_999`) over the lexicographically ordered
/// public keys: `BE32(SHA-256("Prism P3 pairing" || pk_a || pk_b)) mod 1e6`.
#[must_use]
pub fn pairing_code(pk_a: [u8; 32], pk_b: [u8; 32]) -> u32 {
    let (first, second) = if pk_a > pk_b {
        (pk_b, pk_a)
    } else {
        (pk_a, pk_b)
    };
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"Prism P3 pairing");
    hasher.update(&first);
    hasher.update(&second);
    let digest = hasher.finalize();
    read_be32(digest.first_chunk::<4>().unwrap()) % 1_000_000
}

const fn role_to_str(role: Role) -> &'static str {
    match role {
        Role::Source => "source",
        Role::Sink => "sink",
        Role::Bidirectional => "bidirectional",
    }
}

fn str_to_role(s: &[u8]) -> Option<Role> {
    match s {
        b"source" => Some(Role::Source),
        b"sink" => Some(Role::Sink),
        b"bidirectional" => Some(Role::Bidirectional),
        _ => None,
    }
}

fn push_bytes(buf: &mut [u8], pos: &mut usize, data: &[u8]) -> Result<(), Status> {
    let end = pos.checked_add(data.len()).ok_or(Status::BufferTooSmall)?;
    if end >= buf.len() {
        return Err(Status::BufferTooSmall);
    }
    buf[*pos..end].copy_from_slice(data);
    *pos = end;
    Ok(())
}

fn format_6_digits(mut n: u32) -> [u8; 6] {
    let mut out = [b'0'; 6];
    for digit in out.iter_mut().rev() {
        *digit = b'0' + (n % 10) as u8;
        n /= 10;
    }
    out
}

/// Formats a pairing record into a NUL-terminated buffer with zero heap
/// allocations (so PSK hex can never leak through a reallocated `Vec`).
///
/// # Errors
/// [`Status::Invalid`] for an out-of-range confirm code or an
/// unterminated/multiline name; [`Status::BufferTooSmall`].
pub fn pairing_format(rec: &PairingRecord, out: &mut [u8]) -> Result<usize, Status> {
    if rec.confirm_code >= 1_000_000 {
        return Err(Status::Invalid);
    }
    if !rec.peer_name.contains(&0) {
        return Err(Status::Invalid);
    }
    if rec.peer_name.contains(&b'\n') || rec.peer_name.contains(&b'\r') {
        return Err(Status::Invalid);
    }

    let mut peer_hex = [0u8; 64];
    let mut local_hex = [0u8; 64];
    hex_encode(&rec.peer_static, &mut peer_hex);
    hex_encode(&rec.local_static, &mut local_hex);
    let code_digits = format_6_digits(rec.confirm_code);

    let mut text = Zeroizing::new([0u8; MAX_PAIRING_TEXT]);
    let mut pos = 0usize;
    push_bytes(text.as_mut(), &mut pos, b"prism-pairing 1\n")?;
    push_bytes(text.as_mut(), &mut pos, b"peer-name: ")?;
    push_bytes(text.as_mut(), &mut pos, rec.name())?;
    push_bytes(text.as_mut(), &mut pos, b"\npeer-static: ")?;
    push_bytes(text.as_mut(), &mut pos, &peer_hex)?;
    push_bytes(text.as_mut(), &mut pos, b"\nlocal-static: ")?;
    push_bytes(text.as_mut(), &mut pos, &local_hex)?;
    push_bytes(text.as_mut(), &mut pos, b"\nrole: ")?;
    push_bytes(text.as_mut(), &mut pos, role_to_str(rec.role).as_bytes())?;
    push_bytes(text.as_mut(), &mut pos, b"\nconfirmed: ")?;
    push_bytes(text.as_mut(), &mut pos, &code_digits)?;
    push_bytes(text.as_mut(), &mut pos, b"\n")?;
    if rec.has_psk {
        let mut psk_hex = Zeroizing::new([0u8; 64]);
        hex_encode(rec.psk.as_ref(), psk_hex.as_mut());
        push_bytes(text.as_mut(), &mut pos, b"psk: ")?;
        push_bytes(text.as_mut(), &mut pos, psk_hex.as_ref())?;
        push_bytes(text.as_mut(), &mut pos, b"\n")?;
    }

    if pos >= out.len() {
        return Err(Status::BufferTooSmall);
    }
    out[..pos].copy_from_slice(&text[..pos]);
    out[pos] = 0;
    Ok(pos)
}

/// Parses a pairing record from text bytes excluding any trailing NUL.
///
/// # Errors
/// [`Status::Invalid`] or [`Status::P3Prologue`].
pub fn pairing_parse(text: &[u8], out: &mut PairingRecord) -> Result<(), Status> {
    *out = PairingRecord::default();
    if text.is_empty() || text.contains(&0) {
        return Err(Status::Invalid);
    }

    let mut got_header = false;
    let mut got_name = false;
    let mut got_peer = false;
    let mut got_local = false;
    let mut got_role = false;
    let mut got_confirmed = false;
    let mut rc: Option<Status> = None;

    'parse: for raw in text.split(|&c| c == b'\n') {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        if line.is_empty() {
            continue;
        }
        if !got_header {
            if line != b"prism-pairing 1" {
                rc = Some(Status::Invalid);
                break 'parse;
            }
            got_header = true;
            continue;
        }
        if let Some(val) = line.strip_prefix(b"peer-name: ") {
            if val.len() >= PAIR_NAME_CAP || got_name {
                rc = Some(Status::Invalid);
                break 'parse;
            }
            out.peer_name[..val.len()].copy_from_slice(val);
            out.peer_name[val.len()] = 0;
            got_name = true;
        } else if let Some(val) = line.strip_prefix(b"peer-static: ") {
            if got_peer || hex_decode_lower(val, &mut out.peer_static).is_err() {
                rc = Some(Status::Invalid);
                break 'parse;
            }
            got_peer = true;
        } else if let Some(val) = line.strip_prefix(b"local-static: ") {
            if got_local || hex_decode_lower(val, &mut out.local_static).is_err() {
                rc = Some(Status::Invalid);
                break 'parse;
            }
            got_local = true;
        } else if let Some(val) = line.strip_prefix(b"role: ") {
            let Some(role) = str_to_role(val) else {
                rc = Some(Status::Invalid);
                break 'parse;
            };
            if got_role {
                rc = Some(Status::Invalid);
                break 'parse;
            }
            out.role = role;
            got_role = true;
        } else if let Some(val) = line.strip_prefix(b"confirmed: ") {
            if got_confirmed || val.len() != 6 {
                rc = Some(Status::Invalid);
                break 'parse;
            }
            let mut code: u32 = 0;
            for &c in val {
                if !c.is_ascii_digit() {
                    rc = Some(Status::Invalid);
                    break 'parse;
                }
                code = code * 10 + u32::from(c - b'0');
            }
            out.confirm_code = code;
            got_confirmed = true;
        } else if let Some(val) = line.strip_prefix(b"psk: ") {
            if out.has_psk || hex_decode_lower(val, out.psk.as_mut()).is_err() {
                rc = Some(Status::Invalid);
                break 'parse;
            }
            out.has_psk = true;
        } else {
            rc = Some(Status::Invalid);
            break 'parse;
        }
    }

    if rc.is_some()
        || !got_header
        || !got_name
        || !got_peer
        || !got_local
        || !got_role
        || !got_confirmed
    {
        *out = PairingRecord::default();
        return Err(rc.unwrap_or(Status::Invalid));
    }
    if pairing_code(out.local_static, out.peer_static) != out.confirm_code {
        *out = PairingRecord::default();
        return Err(Status::P3Prologue);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip_and_lowercase_only_decode() {
        let data = [0x00u8, 0xab, 0xff, 0x10];
        let mut hex = [0u8; 8];
        hex_encode(&data, &mut hex);
        assert_eq!(b"00abff10", &hex);
        let mut back = [0u8; 4];
        hex_decode_lower(&hex, &mut back).unwrap();
        assert_eq!(data, back);
        assert_eq!(
            Err(Status::Invalid),
            hex_decode_lower(b"00ABff10", &mut back)
        );
        assert_eq!(
            Err(Status::Invalid),
            hex_decode_lower(b"00abff1", &mut back)
        );
    }

    #[test]
    fn hex_failure_preserves_output() {
        let mut output = [0xAAu8, 0xBB];
        assert_eq!(Err(Status::Invalid), hex_decode_lower(b"00z0", &mut output));
        assert_eq!([0xAA, 0xBB], output);
        assert_eq!(Err(Status::Invalid), hex_decode_lower(b"", &mut output));
    }

    #[test]
    fn fingerprint_layout() {
        let pub_key = [0x42u8; 32];
        let mut fp = [0u8; FINGERPRINT_LEN + 1];
        fingerprint(pub_key, &mut fp);
        let text = &fp[..FINGERPRINT_LEN];
        assert_eq!(19, text.len());
        assert_eq!(b'-', fp[4]);
        assert_eq!(b'-', fp[9]);
        assert_eq!(b'-', fp[14]);
        assert_eq!(0, fp[FINGERPRINT_LEN]);
        let hash = prism_crypto::sha256(&pub_key);
        let mut expected = [0u8; 19];
        let mut pos = 0;
        for (i, byte) in hash.iter().enumerate().take(8) {
            if i > 0 && i % 2 == 0 {
                expected[pos] = b'-';
                pos += 1;
            }
            expected[pos..pos + 2].copy_from_slice(format!("{byte:02x}").as_bytes());
            pos += 2;
        }
        assert_eq!(&expected, text);
    }

    #[test]
    fn pairing_code_is_order_independent_and_below_one_million() {
        let a = [0x11u8; 32];
        let b = [0x99u8; 32];
        let ab = pairing_code(a, b);
        let ba = pairing_code(b, a);
        assert_eq!(ab, ba);
        assert!(ab < 1_000_000);
        let mut both = Vec::new();
        both.extend_from_slice(b"Prism P3 pairing");
        both.extend_from_slice(&[0x11u8; 32]);
        both.extend_from_slice(&[0x99u8; 32]);
        let digest = prism_crypto::sha256(&both);
        assert_eq!(
            read_be32(digest.first_chunk::<4>().unwrap()) % 1_000_000,
            ab
        );
    }

    #[test]
    fn pairing_format_and_parse_round_trip() {
        let mut rec = PairingRecord {
            role: Role::Source,
            confirm_code: 42,
            ..PairingRecord::default()
        };
        rec.set_name(b"StudioCam-A").unwrap();
        rec.peer_static = [0x22; 32];
        rec.local_static = [0x33; 32];
        rec.set_psk([0x44; 32]);
        rec.confirm_code = pairing_code(rec.local_static, rec.peer_static);

        let mut text = [0u8; 512];
        let text_len = pairing_format(&rec, &mut text).unwrap();
        assert_eq!(0, text[text_len]);

        let mut parsed = PairingRecord::default();
        pairing_parse(&text[..text_len], &mut parsed).unwrap();
        assert_eq!(b"StudioCam-A", parsed.name());
        assert_eq!(rec.peer_static, parsed.peer_static);
        assert_eq!(rec.local_static, parsed.local_static);
        assert_eq!(rec.psk(), parsed.psk());
        assert_eq!(Role::Source, parsed.role);
        assert_eq!(rec.confirm_code, parsed.confirm_code);
        zeroize_record(&mut parsed);

        rec.confirm_code = (rec.confirm_code + 1) % 1_000_000;
        let text_len = pairing_format(&rec, &mut text).unwrap();
        assert_eq!(
            Err(Status::P3Prologue),
            pairing_parse(&text[..text_len], &mut parsed)
        );
        assert_eq!(0, parsed.confirm_code);
        assert!(parsed.psk().is_none());
    }

    #[test]
    fn pairing_format_capacity_leaves_output_unchanged() {
        let rec = PairingRecord {
            role: Role::Sink,
            ..PairingRecord::default()
        };
        let mut output = [b'x'; 512];
        let saved = output;
        assert_eq!(
            Err(Status::BufferTooSmall),
            pairing_format(&rec, &mut output[0..8])
        );
        assert_eq!(saved, output);
        let len = pairing_format(&rec, &mut output).unwrap();
        assert_eq!(0, output[len]);
        let mut exact = [0u8; 512];
        let exact_len = pairing_format(&rec, &mut exact[..=len]).unwrap();
        assert_eq!(len, exact_len);
        assert_eq!(output[..=len], exact[..=len]);
    }

    #[test]
    fn pairing_format_validates_name() {
        let mut rec = PairingRecord {
            role: Role::Sink,
            ..PairingRecord::default()
        };
        let mut output = [0u8; 512];
        rec.peer_name = [b'x'; PAIR_NAME_CAP];
        assert_eq!(Err(Status::Invalid), pairing_format(&rec, &mut output));
        assert_eq!(Err(Status::Invalid), rec.set_name(b"line\nbreak"));
        assert_eq!(Err(Status::Invalid), rec.set_name(b"cr\rname"));
        assert_eq!(Err(Status::Invalid), rec.set_name(&[b'a'; 64]));
    }

    #[test]
    fn pairing_parse_rejects_embedded_nul_and_malformed_text() {
        let mut rec = PairingRecord {
            role: Role::Sink,
            ..PairingRecord::default()
        };
        rec.peer_static = [0x05; 32];
        rec.local_static = [0x06; 32];
        rec.confirm_code = pairing_code(rec.local_static, rec.peer_static);
        let mut text = [0u8; 512];
        let len = pairing_format(&rec, &mut text).unwrap();
        let mut parsed = PairingRecord::default();
        pairing_parse(&text[..len], &mut parsed).unwrap();
        text[len + 1] = b'x';
        assert_eq!(
            Err(Status::Invalid),
            pairing_parse(&text[..len + 2], &mut parsed)
        );
        assert_eq!(0, parsed.confirm_code);
        assert_eq!(
            Err(Status::Invalid),
            pairing_parse(b"not-a-record\n", &mut parsed)
        );
        assert_eq!(Err(Status::Invalid), pairing_parse(b"", &mut parsed));
        assert_eq!(
            Err(Status::Invalid),
            pairing_parse(b"prism-pairing 1\nrole: sink\nrole: sink\n", &mut parsed)
        );
        assert_eq!(
            Err(Status::Invalid),
            pairing_parse(b"prism-pairing 1\nbogus: 1\n", &mut parsed)
        );
    }

    #[test]
    fn pairing_parse_crlf() {
        let mut rec = PairingRecord {
            role: Role::Bidirectional,
            ..PairingRecord::default()
        };
        rec.peer_static = [0x01; 32];
        rec.local_static = [0x02; 32];
        rec.confirm_code = pairing_code(rec.local_static, rec.peer_static);
        let mut text = [0u8; 512];
        let len = pairing_format(&rec, &mut text).unwrap();
        let mut crlf = [0u8; 512];
        let mut crlf_len = 0;
        for &c in &text[..len] {
            if c == b'\n' {
                crlf[crlf_len] = b'\r';
                crlf_len += 1;
            }
            crlf[crlf_len] = c;
            crlf_len += 1;
        }
        let mut parsed = PairingRecord::default();
        pairing_parse(&crlf[..crlf_len], &mut parsed).unwrap();
        assert_eq!(Role::Bidirectional, parsed.role);
        zeroize_record(&mut parsed);
    }
}
