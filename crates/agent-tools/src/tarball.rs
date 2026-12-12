//! A pinned release tarball, shared by the `release` Tool Manager ([`crate::release`]) and the agent Tool
//! ([`crate::agent_install`]) on Linux and macOS: the pin's shape, a bounded HTTPS download checked against the pinned
//! SHA-256 before anything is unpacked, and the unpack that must yield the pinned executable.

use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use orbit_host::System;
use orbit_host::download::{Download, Transport};
use serde::Deserialize;

use crate::ToolError;
use crate::agent_install::runtime::sha256_file;

/// The largest tarball a release download may be.
const MAX_TARBALL_BYTES: u64 = 512 * 1024 * 1024;

/// What the Gateway pins for one release Tool version.
#[derive(Clone, Deserialize)]
pub struct ReleaseInput {
    /// The tarball (`.tar.gz`), `https` only.
    pub url: String,
    /// Its SHA-256 in lower-case hex.
    pub sha256: String,
    /// The binary's path inside the tarball, such as `conn-server/conn-server`.
    pub source: String,
    /// A systemd unit to restart after the switch, for a service such as the Conn Server.
    #[serde(default)]
    pub unit: Option<String>,
}

impl std::fmt::Debug for ReleaseInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReleaseInput")
            .field("sha256", &self.sha256)
            .field("source", &self.source)
            .field("unit", &self.unit)
            .finish_non_exhaustive()
    }
}

fn valid_source(source: &str) -> bool {
    let path = Path::new(source);
    !source.is_empty()
        && source.len() <= 255
        && !source.contains(['\n', '\0', '\\'])
        && path.components().all(|c| matches!(c, Component::Normal(_)))
        && path.file_name().is_some()
}

fn valid_unit(unit: &str) -> bool {
    unit.ends_with(".service")
        && unit.len() <= 128
        && !unit.starts_with('-')
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@._-".contains(&b))
}

impl ReleaseInput {
    pub(crate) fn validate(&self) -> Result<(), ToolError> {
        let invalid = |what: &str| Err(ToolError::new("tool.release_invalid", what.to_owned()));
        if !self.url.starts_with("https://")
            || self.url.len() > 2048
            || self
                .url
                .bytes()
                .any(|b| b <= b' ' || b == 127 || b == b'"' || b == b'\\')
        {
            return invalid("url");
        }
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return invalid("sha256");
        }
        if !valid_source(&self.source) {
            return invalid("source");
        }
        if self.unit.as_deref().is_some_and(|u| !valid_unit(u)) {
            return invalid("unit");
        }
        Ok(())
    }
}

/// Downloads `release`'s tarball to `tarball` through the node's egress proxy and checks its SHA-256 before anything is
/// unpacked.
pub fn download<S: System>(
    system: &S,
    release: &ReleaseInput,
    tarball: &Path,
) -> Result<(), ToolError> {
    let request = Download {
        url: &release.url,
        timeout: Duration::from_secs(600),
        max_bytes: MAX_TARBALL_BYTES,
        transport: Transport::Https,
    };
    system
        .download(&request, tarball)
        .map_err(|error| ToolError::new("tool.release_download_failed", error))?;
    let found = sha256_file(tarball)
        .map_err(|e| ToolError::new("tool.release_failed", format!("tarball: {e}")))?;
    if found != release.sha256 {
        return Err(ToolError::new(
            "tool.release_checksum_mismatch",
            format!("the tarball's SHA-256 is {found}, not the pinned one"),
        ));
    }
    Ok(())
}

pub(crate) fn executable(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// Unpacks `tarball` into `folder` and returns `release.source` in it, which must be an executable file inside
/// `folder`. Only regular files and directories with relative, `..`-free paths unpack, and the unpacked bytes stay
/// under [`MAX_UNPACKED_BYTES`].
pub fn unpack(release: &ReleaseInput, tarball: &Path, folder: &Path) -> Result<PathBuf, ToolError> {
    let mismatch = |what: String| ToolError::new("tool.release_layout_mismatch", what);
    extract(tarball, folder, MAX_UNPACKED_BYTES)
        .map_err(|e| mismatch(format!("the tarball does not unpack: {e}")))?;
    let binary = folder.join(&release.source);
    if !executable(&binary) {
        return Err(mismatch(format!(
            "the tarball has no executable {}",
            release.source
        )));
    }
    let inside = fs::canonicalize(&binary)
        .and_then(|binary| Ok(binary.starts_with(fs::canonicalize(folder)?)))
        .unwrap_or(false);
    if !inside {
        return Err(mismatch(format!(
            "{} resolves outside the unpacked tarball",
            release.source
        )));
    }
    Ok(binary)
}

/// The most bytes a tarball may unpack to, across all its files.
const MAX_UNPACKED_BYTES: u64 = 2 * MAX_TARBALL_BYTES;
/// The most entries a tarball may hold.
const MAX_ENTRIES: usize = 100_000;

/// Unpacks the `.tar.gz` `tarball` into the empty folder `folder`: regular files (mode masked to 0755 at most) and
/// directories only, every path relative and free of `..`, and at most `max_bytes` of file content in all.
fn extract(tarball: &Path, folder: &Path, max_bytes: u64) -> io::Result<()> {
    let refuse = |what: String| Err(io::Error::new(io::ErrorKind::InvalidData, what));
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(tarball)?));
    let mut left = max_bytes;
    for (count, entry) in archive.entries()?.enumerate() {
        if count >= MAX_ENTRIES {
            return refuse(format!("more than {MAX_ENTRIES} entries"));
        }
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let mut relative = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => relative.push(part),
                Component::CurDir => {}
                _ => return refuse(format!("entry {} leaves the folder", path.display())),
            }
        }
        let kind = entry.header().entry_type();
        match kind {
            tar::EntryType::XGlobalHeader => continue,
            tar::EntryType::Directory => {
                if relative.as_os_str().is_empty() {
                    continue;
                }
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o755)
                    .create(folder.join(&relative))?;
            }
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                if relative.as_os_str().is_empty() {
                    return refuse(format!("entry {} has no name", path.display()));
                }
                let target = folder.join(&relative);
                if let Some(parent) = target.parent() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o755)
                        .create(parent)?;
                }
                let mode = entry.header().mode().unwrap_or(0o644) & 0o755;
                let mut file = fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(mode)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&target)?;
                let written = io::copy(&mut (&mut entry).take(left.saturating_add(1)), &mut file)?;
                if written > left {
                    return refuse(format!("it unpacks to more than {max_bytes} bytes"));
                }
                left -= written;
                fs::set_permissions(&target, fs::Permissions::from_mode(mode))?;
            }
            other => {
                return refuse(format!(
                    "entry {} is a {other:?}, not a file or folder",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("orbit-tarball-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("out")).unwrap();
        dir
    }

    /// Writes a `.tar.gz` from `entries` built by `add` and returns its path.
    fn archive(
        dir: &Path,
        add: impl FnOnce(&mut tar::Builder<flate2::write::GzEncoder<fs::File>>),
    ) -> PathBuf {
        let path = dir.join("t.tar.gz");
        let gz = flate2::write::GzEncoder::new(
            fs::File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut builder = tar::Builder::new(gz);
        add(&mut builder);
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    fn file(
        builder: &mut tar::Builder<flate2::write::GzEncoder<fs::File>>,
        name: &str,
        body: &[u8],
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o755);
        header.set_entry_type(tar::EntryType::Regular);
        builder.append_data(&mut header, name, body).unwrap();
    }

    fn release(source: &str) -> ReleaseInput {
        ReleaseInput {
            url: "https://example.test/a.tar.gz".into(),
            sha256: "a".repeat(64),
            source: source.into(),
            unit: None,
        }
    }

    #[test]
    fn unpacks_files_and_folders() {
        let dir = scratch();
        let tarball = archive(&dir, |b| file(b, "pkg/orbit-agent", b"agent"));
        let binary = unpack(&release("pkg/orbit-agent"), &tarball, &dir.join("out")).unwrap();
        assert_eq!(fs::read(&binary).unwrap(), b"agent");
        assert_eq!(
            fs::metadata(&binary).unwrap().permissions().mode() & 0o777,
            0o755
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_symlink_entry_is_refused() {
        let dir = scratch();
        let tarball = archive(&dir, |b| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            b.append_link(&mut header, "orbit-agent", "/usr/bin/true")
                .unwrap();
        });
        let error = unpack(&release("orbit-agent"), &tarball, &dir.join("out")).unwrap_err();
        assert_eq!(error.code, "tool.release_layout_mismatch");
        assert!(error.detail.contains("Symlink"), "{}", error.detail);
        assert!(fs::symlink_metadata(dir.join("out/orbit-agent")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_hardlink_or_escaping_entry_is_refused() {
        let dir = scratch();
        let tarball = archive(&dir, |b| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Link);
            header.set_size(0);
            b.append_link(&mut header, "orbit-agent", "../../etc/passwd")
                .unwrap();
        });
        assert!(extract(&tarball, &dir.join("out"), 1 << 20).is_err());

        // A raw header lets a `..` path through the builder's own check.
        let tarball = archive(&dir, |b| {
            let mut header = tar::Header::new_old();
            header.as_old_mut().name[..13].copy_from_slice(b"../escaped-ag");
            header.set_size(1);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            b.append(&header, &b"x"[..]).unwrap();
        });
        let error = extract(&tarball, &dir.join("out"), 1 << 20).unwrap_err();
        assert!(error.to_string().contains("leaves the folder"), "{error}");
        assert!(!dir.join("escaped-ag").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_unpacked_size_is_capped() {
        let dir = scratch();
        let tarball = archive(&dir, |b| {
            file(b, "a", &[0; 600]);
            file(b, "b", &[0; 600]);
        });
        let error = extract(&tarball, &dir.join("out"), 1000).unwrap_err();
        assert!(
            error.to_string().contains("more than 1000 bytes"),
            "{error}"
        );
        assert!(extract(&tarball, &dir.join("out"), 1200).is_ok());
        fs::remove_dir_all(dir).unwrap();
    }
}
