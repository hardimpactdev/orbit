//! The build channel and the socket directory it implies.
//!
//! The service and its shell must be the same channel: a release service never serves a
//! development Commander and the other way round. Each refuses the other channel at startup
//! ([`check_channel`]), and the two channels use different socket directories:
//!
//! - release: `/tmp/cps-<uid>`;
//! - development: `/tmp/cps-<uid>-<tag>`, where `<tag>` is 16 hex digits of the SHA-256 of the
//!   service executable's canonical path, computed before the directory is created, so each
//!   development checkout gets a service of its own.
//!
//! The directories sit in `/tmp` rather than `$TMPDIR` so the socket path stays within
//! [`MAX_SOCKET_PATH_BYTES`]; each is `0700` and refused when it is not this user's.

use conn_web::AppChannel;
use conn_web::ipc::{self, SOCKET_FILE};
use sha2::{Digest as _, Sha256};
use std::io;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// The longest socket path `bind` accepts (`sun_path` holds 104 bytes with its NUL).
pub const MAX_SOCKET_PATH_BYTES: usize = 103;

/// The `--channel` name of `channel`.
#[must_use]
pub fn channel_name(channel: AppChannel) -> &'static str {
    match channel {
        AppChannel::Release => "release",
        AppChannel::Dev => "dev",
    }
}

/// The channel a `--channel` name names.
#[must_use]
pub fn parse_channel(name: &str) -> Option<AppChannel> {
    match name {
        "release" => Some(AppChannel::Release),
        "dev" => Some(AppChannel::Dev),
        _ => None,
    }
}

/// A channel this build does not serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("channel {} does not match this {} build", channel_name(*.requested), channel_name(*.built))]
pub struct ChannelMismatch {
    /// The channel asked for.
    pub requested: AppChannel,
    /// The channel this build was compiled for.
    pub built: AppChannel,
}

/// Requires `requested` to be `built` exactly: a release build refuses `dev` and a development
/// build refuses `release`.
///
/// # Errors
///
/// [`ChannelMismatch`] when they differ.
pub fn check_channel(requested: AppChannel, built: AppChannel) -> Result<(), ChannelMismatch> {
    if requested == built {
        Ok(())
    } else {
        Err(ChannelMismatch { requested, built })
    }
}

/// [`check_channel`] against [`AppChannel::for_build`].
///
/// # Errors
///
/// [`ChannelMismatch`] when `requested` is not this build's channel.
pub fn check_build_channel(requested: AppChannel) -> Result<(), ChannelMismatch> {
    check_channel(requested, AppChannel::for_build())
}

/// The socket directory of `channel` for the service executable at `executable` (see the module
/// docs). Nothing is created.
///
/// # Errors
///
/// The error from canonicalizing `executable` (development only), or
/// [`io::ErrorKind::InvalidInput`] when the socket path would be too long.
pub fn default_socket_dir(channel: AppChannel, executable: &Path) -> io::Result<PathBuf> {
    let uid = ipc::own_euid();
    let dir = match channel {
        AppChannel::Release => PathBuf::from(format!("/tmp/cps-{uid}")),
        AppChannel::Dev => {
            let canonical = std::fs::canonicalize(executable)?;
            let digest = Sha256::digest(canonical.as_os_str().as_encoded_bytes());
            let tag: String = digest[..8]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            PathBuf::from(format!("/tmp/cps-{uid}-{tag}"))
        }
    };
    check_socket_path(&dir)?;
    Ok(dir)
}

/// Requires the socket in `dir` to fit in a Unix socket address.
///
/// # Errors
///
/// [`io::ErrorKind::InvalidInput`] when `dir`/`host.sock` is longer than
/// [`MAX_SOCKET_PATH_BYTES`].
pub fn check_socket_path(dir: &Path) -> io::Result<()> {
    let len = dir.join(SOCKET_FILE).as_os_str().len();
    if len > MAX_SOCKET_PATH_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the socket path in {} is {len} bytes, over {MAX_SOCKET_PATH_BYTES}",
                dir.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_build_refuses_the_other_channel() {
        assert!(
            check_channel(AppChannel::Dev, AppChannel::Dev).is_ok(),
            "dev"
        );
        assert!(
            check_channel(AppChannel::Release, AppChannel::Release).is_ok(),
            "release"
        );
        assert_eq!(
            check_channel(AppChannel::Dev, AppChannel::Release),
            Err(ChannelMismatch {
                requested: AppChannel::Dev,
                built: AppChannel::Release
            }),
            "a release build refuses dev"
        );
        assert!(
            check_channel(AppChannel::Release, AppChannel::Dev).is_err(),
            "a development build refuses release"
        );
        assert_eq!(parse_channel("dev"), Some(AppChannel::Dev), "dev");
        assert_eq!(
            parse_channel("release"),
            Some(AppChannel::Release),
            "release"
        );
        assert_eq!(parse_channel("Release"), None, "exact names only");
    }

    #[test]
    fn socket_dirs_are_short_stable_and_per_checkout() {
        let exe = std::env::current_exe().expect("exe");
        let release = default_socket_dir(AppChannel::Release, &exe).expect("release");
        assert_eq!(
            release,
            PathBuf::from(format!("/tmp/cps-{}", ipc::own_euid())),
            "release"
        );
        let dev = default_socket_dir(AppChannel::Dev, &exe).expect("dev");
        assert_eq!(
            dev,
            default_socket_dir(AppChannel::Dev, &exe).expect("again"),
            "stable"
        );
        let name = dev
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        let tag = name.rsplit('-').next().expect("tag");
        assert_eq!(tag.len(), 16, "16 hex digits");
        assert!(tag.bytes().all(|b| b.is_ascii_hexdigit()), "hex");
        let other = default_socket_dir(AppChannel::Dev, Path::new("/bin/sh")).expect("other");
        assert_ne!(dev, other, "another executable, another directory");
        assert!(
            dev.join(SOCKET_FILE).as_os_str().len() <= MAX_SOCKET_PATH_BYTES,
            "fits"
        );
        let long = PathBuf::from(format!("/tmp/{}", "x".repeat(100)));
        assert!(check_socket_path(&long).is_err(), "too long");
    }
}
