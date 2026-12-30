//! The node's two secrets: its NATS nkey seed, which node add issued and the operator installed as
//! the file `ORBIT_NATS_CREDENTIALS` names, and its seal key, which the agent makes the first time
//! it starts (at node add) and keeps in its state folder. Both must belong to the agent's user and
//! be readable by nobody else; the agent refuses to start otherwise. Neither ever reaches a log, an
//! error or a command line.

use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use orbit_proto::seal::SealKey;

/// The most bytes in the file of one key.
const KEY_BYTES: u64 = 4096;

/// The seal key's file in the agent's state folder.
pub fn seal_key_path(state: &str) -> PathBuf {
    Path::new(state).join("seal.key")
}

fn euid() -> u32 {
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    unsafe { libc::geteuid() }
}

/// The first `limit` bytes of a small secret file's text: a regular file (not a link) of the agent's own user, with no group
/// or other access.
pub(crate) fn read_private(path: &Path, limit: u64) -> anyhow::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.uid() != euid() || meta.mode() & 0o077 != 0 {
        bail!(
            "{} must belong to the agent's user with mode 0600",
            path.display()
        );
    }
    let mut text = String::new();
    file.take(limit)
        .read_to_string(&mut text)
        .with_context(|| format!("read {}", path.display()))?;
    Ok(text.trim().to_owned())
}

/// The NATS nkey seed in `path`.
pub fn nats_seed(path: &Path) -> anyhow::Result<String> {
    let seed = read_private(path, KEY_BYTES)?;
    match nkeys::KeyPair::from_seed(&seed) {
        Ok(key) if key.key_pair_type() == nkeys::KeyPairType::User => Ok(seed),
        _ => bail!("{} holds no NATS user nkey seed", path.display()),
    }
}

/// The node's seal key from its file, made there the first time.
pub fn seal_key(path: &Path) -> anyhow::Result<SealKey> {
    if path.exists() || path.is_symlink() {
        let bytes: [u8; 32] = STANDARD
            .decode(read_private(path, KEY_BYTES)?)
            .ok()
            .and_then(|b| b.try_into().ok())
            .with_context(|| format!("{} holds no seal key", path.display()))?;
        return Ok(SealKey::from_bytes(bytes));
    }
    let key = SealKey::generate();
    let text = zeroize::Zeroizing::new(format!("{}\n", STANDARD.encode(key.to_bytes())));
    // Whole or absent after a crash, and never over a key another start made meanwhile.
    orbit_atomic_file::Publish::new(0o600)
        .create_parent(0o700)
        .no_replace()
        .write(path, text.as_bytes())
        .with_context(|| format!("create {}", path.display()))?;
    tracing::info!(path = %path.display(), "made the node's seal key");
    Ok(key)
}

/// The text the Hub sealed to this node, such as its AI router key. None when it was sealed to another key.
pub fn open_text(key: &SealKey, sealed: &str) -> Option<String> {
    String::from_utf8(key.open_sealed(sealed).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    fn dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("orbit-credentials-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(path: &Path, text: &str, mode: u32) {
        fs::write(path, text).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_nats_seed_must_be_private() {
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        let account = nkeys::KeyPair::new_account().seed().unwrap();
        let dir = dir();
        let path = dir.join("nats.nkey");
        write(&path, &format!("{seed}\n"), 0o600);
        assert_eq!(nats_seed(&path).unwrap(), seed);
        write(&path, &seed, 0o640);
        let err = nats_seed(&path).unwrap_err().to_string();
        assert!(err.contains("mode 0600"), "{err}");
        assert!(!err.contains(&seed));
        for bad in ["not a seed", account.as_str()] {
            write(&path, bad, 0o600);
            let err = nats_seed(&path).unwrap_err().to_string();
            assert!(err.contains("no NATS user nkey seed"), "{err}");
        }
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(nats_seed(&link).is_err());
        assert!(nats_seed(&dir.join("missing")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_seal_key_is_made_once_and_kept() {
        let dir = dir();
        let path = seal_key_path(&dir.join("state").to_string_lossy());
        let first = seal_key(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // The state folder it makes holds the key, so nobody else may list it.
        assert_eq!(
            fs::metadata(dir.join("state"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(fs::read_dir(dir.join("state")).unwrap().count(), 1);
        assert_eq!(seal_key(&path).unwrap().public(), first.public());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(seal_key(&path).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
