//! Key-file adapter. Identity files hold exactly 32 raw private-key bytes.
//!
//! Writes use a random temporary file created with `create_new` (mode 0600 on
//! Unix; on Windows the file inherits the parent directory ACL), `fsync`, and
//! atomic publication: `hard_link` when `overwrite` is
//! false (eliminating the TOCTOU overwrite race) or `rename` when `overwrite`
//! is true. A drop guard deletes the temporary file on any failure path.

use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use prism_core::Status;
use zeroize::Zeroizing;

/// Identity key length in bytes.
pub const KEY_LEN: usize = 32;

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn parent_dir(target: &Path) -> &Path {
    match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

fn random_temp_path(dir: &Path) -> Result<PathBuf, Status> {
    let mut rand = [0u8; 16];
    getrandom::fill(&mut rand).map_err(|_| Status::Io)?;
    let mut name = String::with_capacity(11 + 32 + 4);
    name.push_str(".prism-key-");
    for b in rand {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        name.push(HEX[usize::from(b >> 4)] as char);
        name.push(HEX[usize::from(b & 0x0F)] as char);
    }
    name.push_str(".tmp");
    Ok(dir.join(name))
}

/// Saves `key` to `path` with mode 0600 on Unix.
///
/// On Windows there is no mode bit; the file inherits the parent directory's
/// ACL, so callers that need key material restricted must keep the directory
/// private (for example under the per-user app data directory).
///
/// # Errors
/// [`Status::State`] when the file already exists and `overwrite` is false,
/// [`Status::Io`] on any OS failure, leaving the previous file untouched.
pub fn save(path: impl AsRef<Path>, key: &[u8; KEY_LEN], overwrite: bool) -> Result<(), Status> {
    let target = path.as_ref();
    if target.file_name().is_none() {
        return Err(Status::Io);
    }
    let dir = parent_dir(target);
    let tmp = random_temp_path(dir)?;
    let guard = TempFileGuard::new(tmp.clone());

    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp).map_err(|_| Status::Io)?;
        file.write_all(key).map_err(|_| Status::Io)?;
        file.sync_all().map_err(|_| Status::Io)?;
    }

    if overwrite {
        fs::rename(&tmp, target).map_err(|_| Status::Io)?;
        let mut guard = guard;
        guard.disarm();
    } else {
        match fs::hard_link(&tmp, target) {
            Ok(()) => {
                // `guard` stays armed and removes the temp link on return.
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(Status::State);
            }
            Err(_) => return Err(Status::Io),
        }
    }

    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Loads exactly 32 key bytes from `path` into `key`. Reads at most
/// `KEY_LEN + 1` bytes into a zeroized stack buffer.
///
/// # Errors
/// [`Status::Invalid`] when the file holds any other length, [`Status::Io`]
/// when it cannot be read; `key` is unchanged on error.
pub fn load(path: impl AsRef<Path>, key: &mut [u8; KEY_LEN]) -> Result<(), Status> {
    let file = File::open(path.as_ref()).map_err(|_| Status::Io)?;
    let mut buf = Zeroizing::new([0u8; KEY_LEN + 1]);
    let mut reader = file.take((KEY_LEN + 1) as u64);
    let mut total = 0usize;
    loop {
        let n = reader.read(&mut buf[total..]).map_err(|_| Status::Io)?;
        if n == 0 {
            break;
        }
        total += n;
        if total == KEY_LEN + 1 {
            return Err(Status::Invalid);
        }
    }
    if total != KEY_LEN {
        return Err(Status::Invalid);
    }
    key.copy_from_slice(&buf[..KEY_LEN]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        let mut rand = [0u8; 8];
        getrandom::fill(&mut rand).unwrap();
        let dir = std::env::temp_dir().join(format!(
            "prism-keystore-{}-{:016x}",
            name,
            u64::from_le_bytes(rand)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_and_load_round_trip_and_refuse_overwrite() {
        let dir = test_dir("roundtrip");
        let path = dir.join("a.key");
        let key = [0x42u8; KEY_LEN];
        save(&path, &key, false).unwrap();
        let mut out = [0u8; KEY_LEN];
        load(&path, &mut out).unwrap();
        assert_eq!(key, out);
        assert_eq!(Err(Status::State), save(&path, &key, false));
        save(&path, &key, true).unwrap();

        let short = dir.join("short.key");
        fs::write(&short, [0u8; 5]).unwrap();
        let mut keep = [0xAAu8; KEY_LEN];
        assert_eq!(Err(Status::Invalid), load(&short, &mut keep));
        assert_eq!([0xAAu8; KEY_LEN], keep);

        let long = dir.join("long.key");
        fs::write(&long, [0u8; KEY_LEN + 10]).unwrap();
        assert_eq!(Err(Status::Invalid), load(&long, &mut keep));
        assert_eq!([0xAAu8; KEY_LEN], keep);

        assert_eq!(Err(Status::Io), load(dir.join("missing.key"), &mut keep));

        // Verify no leftover temp files remain in the directory.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|n| {
            Path::new(n)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"))
        }));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn saved_key_has_mode_0600() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = test_dir("mode");
        let path = dir.join("k.key");
        save(&path, &[0x11; KEY_LEN], false).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(0o600, mode);
        let _ = fs::remove_dir_all(&dir);
    }
}
