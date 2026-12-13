//! `tool.*`: optional host packages the Gateway manages on this node, and the signed apt repositories they come from.
//!
//! The Gateway owns intent: which Tools exist, who owns each package, which packages are protected and which versions are
//! pinned. Each action here carries out one whole step on the node and reports what it found and did, so the Gateway can
//! record it. Only the `apt` manager writes packages in this slice; `tool.scan` and `tool.manager_list` read every
//! manager.
//!
//! Ported from Orbit's Swamp tool programs and Ansible tasks (hardimpactdev/orbit `main`); see [`apt`] and
//! [`repository`].
//!
//! On macOS only the portable parts build: the agent Tool's install and swap ([`agent_install`]) and the pinned release
//! tarball ([`tarball`]). The apt, release and repository managers are Linux only.

#![cfg(any(target_os = "linux", target_os = "macos"))]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::dbg_macro,
        clippy::todo,
        clippy::undocumented_unsafe_blocks,
        clippy::panic_in_result_fn
    )
)]

pub mod agent_install;
#[cfg(target_os = "linux")]
pub mod apt;
pub mod check;
#[cfg(target_os = "linux")]
pub mod release;
#[cfg(target_os = "linux")]
pub mod repository;
#[cfg(target_os = "linux")]
pub mod reserved;
pub mod tarball;
pub mod zip;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

use std::path::Path;

use orbit_proto::ActionError;
use serde::Deserialize;

use check::Dependent;

/// A failure with a stable code; `detail` names packages and paths, never a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    pub code: &'static str,
    pub detail: String,
}

impl ToolError {
    pub fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

/// Writes `bytes` to a new file beside `path` with `mode`, syncs it and moves it in place ([`orbit_atomic_file`]),
/// making missing folders with mode 0755.
pub fn write_file(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    orbit_atomic_file::Publish::new(mode)
        .create_parent(0o755)
        .write(path, bytes)
}

/// One Tool as an action names it.
#[derive(Debug, Clone, Deserialize)]
pub struct ToolInput {
    /// The Gateway's Tool id; echoed in `tool.converge` results.
    #[serde(default)]
    pub id: Option<u64>,
    pub manager: String,
    pub package: String,
    /// An exact version to install, or `null` for the manager's candidate.
    #[serde(default)]
    pub desired_version: Option<String>,
    /// A Composer range the installed version and the candidate must meet ([`orbit_proto::version`]). apt only.
    #[serde(default)]
    pub version_constraint: Option<String>,
    /// Whether Orbit owns the package on this node: it installed or adopted it.
    #[serde(default)]
    pub package_owned: bool,
    /// The repository the package comes from.
    #[serde(default)]
    #[cfg(target_os = "linux")]
    pub repository: Option<repository::Repository>,
    /// The packages of that repository Orbit owns, this one included once it is owned.
    #[serde(default)]
    pub repository_packages: Vec<String>,
    /// The repository a write leaves, with the owned packages that remain there.
    #[serde(default)]
    #[cfg(target_os = "linux")]
    pub previous_repository: Option<RepositoryInput>,
    /// The confirmed repository differs from the requested one.
    #[serde(default)]
    pub repository_changed: bool,
    /// For the `release` manager: the pinned tarball, its SHA-256, the binary in it and an optional unit.
    #[serde(default)]
    pub release: Option<tarball::ReleaseInput>,
    /// The Processes on this node that run this Tool's program. A write that changes the Tool restarts and checks each,
    /// and switches the Tool back when one fails (see [`check::verify`]).
    #[serde(default)]
    pub processes: Vec<Dependent>,
}

impl From<ToolError> for ActionError {
    fn from(error: ToolError) -> Self {
        Self::from_parts(error.to_string(), Some(error.code.into()), None)
    }
}
