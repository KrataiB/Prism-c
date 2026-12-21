//! Pairable peers: named public keys saved under the per-user config
//! directory. Only public keys are stored; private keys stay in identity files.
//!
//! File format (one record per line, UTF-8):
//! ```text
//! prism-peers 1
//! <sha256 of peer public key, 64 lowercase hex> <peer public key hex> <name>
//! ```
//! The leading digest lets a damaged or hand-edited line be rejected before its
//! name is trusted.

use std::path::{Path, PathBuf};

use prism_sdk::parse_public_key_hex;
use sha2::{Digest, Sha256};

const HEADER: &str = "prism-peers 1";
/// Longest accepted peer name.
pub const PEER_NAME_MAX: usize = 64;

/// One saved peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub name: String,
    pub public_key: [u8; 32],
}

impl Peer {
    #[must_use]
    pub fn public_hex(&self) -> String {
        hex(&self.public_key)
    }

    /// Grouped fingerprint shown in `discover`/`doctor` listings.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let mut out = [0u8; prism::identity::FINGERPRINT_LEN + 1];
        prism::identity::fingerprint(self.public_key, &mut out);
        String::from_utf8_lossy(&out[..prism::identity::FINGERPRINT_LEN]).into_owned()
    }
}

/// Default peer file next to the identity key.
#[must_use]
pub fn default_path(identity: &Path) -> PathBuf {
    identity.with_file_name("peers.txt")
}

fn digest(public_key: &[u8; 32]) -> String {
    let mut h = Sha256::new();
    h.update(b"prism-peer ");
    h.update(public_key);
    h.finalize().iter().fold(String::new(), |mut s, b| {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn hex(public_key: &[u8; 32]) -> String {
    public_key.iter().fold(String::new(), |mut s, b| {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > PEER_NAME_MAX {
        return Err(format!("peer name must be 1..={PEER_NAME_MAX} bytes"));
    }
    if name.contains(char::is_whitespace) || name.chars().any(char::is_control) {
        return Err("peer name must not contain whitespace or control characters".to_owned());
    }
    Ok(())
}

/// Parses the peer file, rejecting lines whose digest does not match.
///
/// # Errors
/// Returns a message naming the first invalid line.
pub fn parse(text: &str) -> Result<Vec<Peer>, String> {
    let mut lines = text.lines();
    match lines.next() {
        Some(HEADER) | None => {}
        Some(other) => return Err(format!("unexpected peer file header '{other}'")),
    }
    let mut peers = Vec::new();
    for (i, line) in lines.enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, ' ');
        let (Some(sum), Some(key), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("malformed peer record on line {}", i + 2));
        };
        let key = parse_public_key_hex(key).map_err(|e| format!("line {}: {e}", i + 2))?;
        if sum != digest(&key) {
            return Err(format!("peer record checksum mismatch on line {}", i + 2));
        }
        validate_name(name).map_err(|e| format!("line {}: {e}", i + 2))?;
        peers.push(Peer {
            name: name.to_owned(),
            public_key: key,
        });
    }
    Ok(peers)
}

/// Renders peers in the file format.
#[must_use]
pub fn render(peers: &[Peer]) -> String {
    use std::fmt::Write as _;
    let mut out = format!("{HEADER}\n");
    for p in peers {
        let _ = writeln!(
            out,
            "{} {} {}",
            digest(&p.public_key),
            hex(&p.public_key),
            p.name
        );
    }
    out
}

/// Loads the peer file; a missing file is an empty list.
///
/// # Errors
/// Returns a message when the file exists but is unreadable or invalid.
pub fn load(path: &Path) -> Result<Vec<Peer>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

/// Adds or refreshes `peer`. Re-saving the same key updates the name; a name
/// already bound to a different key is refused.
///
/// # Errors
/// Returns a message for an invalid name, a conflicting name, or a write failure.
pub fn save(path: &Path, peer: &Peer) -> Result<(), String> {
    validate_name(&peer.name)?;
    let mut peers = load(path)?;
    if peers
        .iter()
        .any(|p| p.name == peer.name && p.public_key != peer.public_key)
    {
        return Err(format!(
            "peer '{}' already refers to a different key; choose another name or remove the old record",
            peer.name
        ));
    }
    peers.retain(|p| p.public_key != peer.public_key);
    peers.retain(|p| p.name != peer.name);
    peers.push(peer.clone());
    peers.sort_by(|a, b| a.name.cmp(&b.name));
    let text = render(&peers);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("writing {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("publishing {}: {e}", path.display()))
}

/// Finds a saved peer by name.
#[must_use]
pub fn find<'a>(peers: &'a [Peer], name: &str) -> Option<&'a Peer> {
    peers.iter().find(|p| p.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(name: &str, byte: u8) -> Peer {
        Peer {
            name: name.to_owned(),
            public_key: [byte; 32],
        }
    }

    #[test]
    fn render_and_parse_round_trip() {
        let peers = vec![peer("camera", 7), peer("studio", 9)];
        assert_eq!(peers, parse(&render(&peers)).unwrap());
    }

    #[test]
    fn parse_rejects_a_tampered_key() {
        let text = render(&[peer("camera", 7)]).replace(&hex(&[7; 32]), &hex(&[8; 32]));
        assert!(parse(&text).is_err());
    }

    #[test]
    fn save_refreshes_the_same_key_and_refuses_a_conflicting_name() {
        let dir = std::env::temp_dir().join(format!("prism-peers-{}", std::process::id()));
        let path = dir.join("peers.txt");
        let _ = std::fs::remove_dir_all(&dir);
        save(&path, &peer("camera", 7)).unwrap();
        save(&path, &peer("camera-tx", 7)).unwrap();
        assert_eq!(vec![peer("camera-tx", 7)], load(&path).unwrap());
        assert!(save(&path, &peer("camera-tx", 8)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
