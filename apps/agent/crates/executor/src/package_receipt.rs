//! Isolated package proof feature. The verifier pins the Node key independently of NATS.
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use ed25519_dalek::{Signer as _, SigningKey};
use zeroize::Zeroizing;

pub(super) fn load(path: &Path) -> io::Result<SigningKey> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.uid() != 0
        || meta.gid() != 0
        || meta.mode() & 0o7777 != 0o600
        || meta.len() != 32
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected a root-owned 0600 Ed25519 seed",
        ));
    }
    let mut seed = Zeroizing::new([0; 32]);
    file.read_exact(&mut *seed)?;
    Ok(SigningKey::from_bytes(&seed))
}

pub(super) fn sign(
    key: &SigningKey,
    subject: &str,
    message_id: &str,
    wire: &[u8],
    body: &str,
) -> String {
    let digest = crate::bus::hex_digest(wire);
    let bytes = ["package-receipt-v1", subject, message_id, &digest, body].join("\0");
    STANDARD.encode(key.sign(bytes.as_bytes()).to_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn refuses_missing_symlink_and_invalid_seed() {
        let dir = tempfile::tempdir().expect("private temporary directory");
        let path = dir.path().join("key");
        assert!(load(&path).is_err());
        std::fs::write(&path, [0; 31]).expect("write invalid seed");
        assert!(load(&path).is_err());
        let link = dir.path().join("link");
        symlink(path, &link).expect("create test symlink");
        assert_eq!(load(&link).expect_err("symlink refused").raw_os_error(), Some(libc::ELOOP));
    }
}
