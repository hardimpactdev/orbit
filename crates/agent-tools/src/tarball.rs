//! A pinned release tarball, shared by the `release` Tool Manager ([`crate::release`]) and the agent Tool
//! ([`crate::agent_install`]) on Linux and macOS: the pin's shape, a bounded HTTPS download checked against the pinned
//! SHA-256 before anything is unpacked, and the unpack that must yield the pinned executable.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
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

/// Unpacks `tarball` into `folder` and returns `release.source` in it, which must be an executable file.
pub fn unpack<S: System>(
    system: &S,
    release: &ReleaseInput,
    tarball: &Path,
    folder: &Path,
) -> Result<PathBuf, ToolError> {
    system
        .change(
            300,
            &[
                "/usr/bin/tar".into(),
                "-xzf".into(),
                tarball.display().to_string(),
                "-C".into(),
                folder.display().to_string(),
                "--no-same-owner".into(),
            ],
        )
        .map_err(|e| {
            ToolError::new(
                "tool.release_layout_mismatch",
                format!("the tarball does not unpack: {e}"),
            )
        })?;
    let binary = folder.join(&release.source);
    if !executable(&binary) {
        return Err(ToolError::new(
            "tool.release_layout_mismatch",
            format!("the tarball has no executable {}", release.source),
        ));
    }
    Ok(binary)
}
