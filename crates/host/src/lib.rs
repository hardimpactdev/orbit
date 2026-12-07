//! Host primitives. Each acts on one resource that any Linux host can have; the caller sends every path, name, owner, mode,
//! lock and unit.
//!
//! - [`file_ensure`]: one file, folder or link, or its absence, on the node or inside one Incus instance on it.
//! - [`file_read`]: the digest, type, owner and mode of one path, and one range of a plain file's bytes when asked, read
//!   only, on the node or inside one Incus instance on it.
//! - [`account_read`]: the uid, primary group and home of one account, read only through the host's NSS, or from the
//!   account files of one Incus instance on it.
//! - [`dotenv_ensure`]: keys of one dotenv file, on the node or inside one local container.
//! - [`dotenv_edit`]: the same guest editor on bytes the caller holds, with removal of lines Orbit wrote and a report by
//!   key name; [`dotenv_check`] checks its input.
//! - [`manager_ensure`]: the systemd manager has loaded its unit files.
//! - [`unit_ensure`]: one unit, enabled and running or stopped.
//! - [`probe`]: one HTTP answer, read with a bounded wait and a typed expectation, on the node or in the network namespace
//!   of one Incus instance on it.
//! - [`package_ensure`]: one Debian package at one exact version, or absent; [`package_read`] reads it.
//! - [`lock_exclusive`]: an exclusive lock on one lock file that other writers of the same files share.
//! - [`caddy_publish`]: one Caddyfile over the revision the caller read, validated under a reserved name, then reloaded.
//! - [`swap_file`]: one whole file written so that it can be put back ([`Swap::undo`]) when the caller's checks fail.
//!
//! Every command is fixed here; none comes from the input. File content arrives as a blob the caller handed the
//! [`NodeSystem`] ([`NodeSystem::blob`]), checked by its SHA-256.

mod account;
mod at;
mod dotenv;
mod file;
mod fs;
mod guest;
mod lock;
mod package;
mod probe;
mod publish;
mod read;
mod statfs;
mod swap;
mod unit;
mod xattr;

#[cfg(test)]
mod at_tests;
#[cfg(test)]
mod dotenv_at_tests;
#[cfg(test)]
mod guest_tests;
#[cfg(test)]
mod package_tests;
#[cfg(test)]
mod probe_curl_tests;
#[cfg(test)]
mod probe_tests;
#[cfg(test)]
mod row2_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod unit_ensure_at_tests;
#[cfg(test)]
mod unit_tests;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Deserialize;

pub use account::{account_read, Account};
pub use dotenv::{
    dotenv_check, dotenv_edit, dotenv_ensure, Pair as DotenvPair, Report as DotenvReport,
    Written as DotenvWritten,
};
pub use file::file_ensure;
pub use lock::{lock_exclusive, FileLock, LOCK_WAIT};
pub use package::{package_ensure, package_read, Installed};
pub use probe::{body_output, probe, Probed, MAX_BODY as PROBE_MAX_BODY};
pub use publish::{caddy_publish, file_publish, FileMode};
pub use read::{file_read, Content, Read};
pub use swap::{swap_file, Swap};
pub use unit::{manager_ensure, unit_ensure, unit_ensure_answer, Ensured};

const TIMEOUT: &str = "/usr/bin/timeout";
/// The only variable a change command's environment holds.
const CLEAN_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";
/// The proxy settings an outbound command keeps from the service environment; everything else stays cleared. A node
/// whose systemd manager sets a proxy (such as an inner fleet node's `90-fleet-proxy.conf`) reaches external hosts
/// only through it. Ported from `apps/agent/crates/host/src/download.rs` on `feat/gateway-rust-migration`.
const PROXY_VARIABLES: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
];
/// The longest proxy setting passed on; a longer one is dropped rather than truncated.
const MAX_PROXY_SETTING: usize = 4096;

/// A user or group name.
pub(crate) static NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z_][a-z0-9_-]{0,31}$").expect("a valid pattern"));
/// A SHA-256 in lower-case hex.
pub(crate) static DIGEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{64}$").expect("a valid pattern"));

/// Why a primitive failed: a stable code, and a detail for the executor's log only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The code the receipt carries.
    pub code: &'static str,
    /// What the executor logs. Never sent to the Gateway: it can name paths, never content.
    pub detail: String,
}

impl Failure {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for Failure {}

/// What the primitives need from the host. The Node itself in production; a double in the tests.
pub trait System {
    /// Where `/` is: the real root on a node, a scratch folder in the tests.
    fn root(&self) -> &Path {
        Path::new("/")
    }

    /// Runs a command with a time limit and returns its standard output.
    ///
    /// # Errors
    ///
    /// The command's standard error when it fails or cannot start.
    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        let output = Command::new(TIMEOUT)
            .arg(seconds.to_string())
            .args(argv)
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    /// Runs a command with a time limit and returns its exit code, `None` when a signal ended it, and its standard output as
    /// the exact bytes, whatever the code.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        let output = Command::new(TIMEOUT)
            .arg(seconds.to_string())
            .args(argv)
            .output()
            .map_err(|error| error.to_string())?;
        Ok((output.status.code(), output.stdout))
    }

    /// Runs a command with a time limit, a clean environment that holds only a fixed `PATH` (no `HOME`, `CURL_HOME` or proxy
    /// variable reaches it), and `stdin` on its standard input when given; returns its exit code, `None` when a signal ended
    /// it, and its standard output as the exact bytes.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn status_input(
        &self,
        seconds: u32,
        argv: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        use std::io::Write as _;
        let mut command = Command::new(TIMEOUT);
        command.arg(seconds.to_string()).args(argv);
        clean(&mut command);
        let mut child = command
            .stdin(if stdin.is_some() {
                std::process::Stdio::piped()
            } else {
                std::process::Stdio::null()
            })
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        if let (Some(mut input), Some(stdin)) = (child.stdin.take(), stdin) {
            // A command that exits before it reads its input is judged by its exit, not by the broken pipe.
            let _ = input.write_all(stdin);
        }
        let output = child
            .wait_with_output()
            .map_err(|error| error.to_string())?;
        Ok((output.status.code(), output.stdout))
    }

    /// Runs a command that changes the host, with a time limit and a clean environment that holds only a fixed `PATH`, and
    /// returns its standard output.
    ///
    /// # Errors
    ///
    /// The command's standard error when it fails or cannot start.
    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String>;

    /// Runs a command as [`System::run`] does, with an empty environment, so nothing the executor inherited reaches it, and a
    /// time limit in milliseconds. A zero limit is the caller's to refuse: `timeout 0` would wait forever.
    ///
    /// # Errors
    ///
    /// The command's standard error when it fails or cannot start.
    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String>;

    /// Runs a command as [`System::run`] does, in the executor's own environment, with a time limit in milliseconds, and
    /// returns how `timeout` exited, so a caller tells a timeout from an answer by the exit status alone. A zero limit is the
    /// caller's to refuse: `timeout 0` would wait forever.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn run_for(&self, limit: Duration, argv: &[String]) -> Result<Exit, String> {
        let millis = limit.as_millis();
        let output = Command::new(TIMEOUT)
            .arg(format!("{}.{:03}", millis / 1000, millis % 1000))
            .args(argv)
            .output()
            .map_err(|error| error.to_string())?;
        Ok(Exit {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    /// Runs a command with a time limit, an environment that holds only a fixed `PATH`, and `stdin` on its standard input,
    /// and returns how it exited, whatever the code. Secrets go through `stdin`, never `argv`.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn exec(&self, seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        exec_command(seconds, argv, stdin, &[])
    }

    /// Runs an outbound network command (such as a `curl` download) as [`System::exec`] does, while keeping the service
    /// environment's proxy settings (`HTTPS_PROXY`, `https_proxy`, `HTTP_PROXY`, `http_proxy`, `NO_PROXY`, `no_proxy`)
    /// alongside the fixed `PATH`. Every other variable stays cleared so no secret, `HOME`, or `CURL_HOME` reaches the
    /// child.
    ///
    /// # Errors
    ///
    /// A message when the command cannot start.
    fn exec_outbound(
        &self,
        seconds: u32,
        argv: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<Exit, String> {
        let proxy = proxy_env(|name| std::env::var(name).ok());
        exec_command(seconds, argv, stdin, &proxy)
    }

    /// The owner a Conn Server binary and every folder above it must have: root on a Node.
    fn binary_owner(&self) -> u32 {
        0
    }

    /// A user's id by name.
    ///
    /// # Errors
    ///
    /// A message when the user does not exist.
    fn user(&self, name: &str) -> Result<u32, String> {
        let line = self.run(10, &strings(&["/usr/bin/getent", "passwd", name]))?;
        line.trim()
            .split(':')
            .nth(2)
            .and_then(|uid| uid.parse().ok())
            .ok_or_else(|| format!("no user {name}"))
    }

    /// A group's id by name.
    ///
    /// # Errors
    ///
    /// A message when the group does not exist.
    fn group(&self, name: &str) -> Result<u32, String> {
        let line = self.run(10, &strings(&["/usr/bin/getent", "group", name]))?;
        line.trim()
            .split(':')
            .nth(2)
            .and_then(|gid| gid.parse().ok())
            .ok_or_else(|| format!("no group {name}"))
    }

    /// The uid, gid and permission bits of a path, without following a final link.
    ///
    /// # Errors
    ///
    /// The system error.
    fn owner_of(&self, path: &Path) -> Result<(u32, u32, u32), String> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(path).map_err(|error| error.to_string())?;
        Ok((meta.uid(), meta.gid(), meta.mode() & 0o7777))
    }

    /// The uid, gid and permission bits of an open file, in the caller's user namespace. The descriptor names the inode, so
    /// a replaced directory entry is not consulted.
    ///
    /// # Errors
    ///
    /// The system error.
    fn owner_of_fd(&self, file: std::os::fd::BorrowedFd<'_>) -> Result<(u32, u32, u32), String> {
        let stat = rustix::fs::fstat(file).map_err(|error| error.to_string())?;
        Ok((stat.st_uid, stat.st_gid, stat.st_mode & 0o7777))
    }

    /// Every group id a user is in: its primary group and each supplementary group.
    ///
    /// # Errors
    ///
    /// A message when the user does not exist.
    fn groups(&self, name: &str) -> Result<Vec<u32>, String> {
        let line = self.run(10, &strings(&["/usr/bin/getent", "passwd", name]))?;
        let primary = line
            .trim()
            .split(':')
            .nth(3)
            .and_then(|gid| gid.parse().ok())
            .ok_or_else(|| format!("no user {name}"))?;
        let listed = self.run(10, &strings(&["/usr/bin/getent", "initgroups", name]))?;
        let mut groups: Vec<u32> = listed
            .split_whitespace()
            .skip(1)
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| format!("no groups for {name}"))?;
        groups.push(primary);
        Ok(groups)
    }

    /// Changes the owner of a path without following a final link.
    ///
    /// # Errors
    ///
    /// The system error.
    fn lchown(&self, path: &Path, uid: u32, gid: u32) -> Result<(), String> {
        std::os::unix::fs::lchown(path, Some(uid), Some(gid)).map_err(|error| error.to_string())
    }

    /// A descriptor's extended attribute, such as its access list; `None` when it has none.
    ///
    /// # Errors
    ///
    /// The system error.
    fn xattr(
        &self,
        fd: std::os::fd::BorrowedFd<'_>,
        name: &str,
    ) -> std::io::Result<Option<Vec<u8>>> {
        xattr::read_xattr(fd, name)
    }

    /// Sets a descriptor's extended attribute, or removes it for `None`.
    ///
    /// # Errors
    ///
    /// The system error.
    fn set_xattr(
        &self,
        fd: std::os::fd::BorrowedFd<'_>,
        name: &str,
        value: Option<&[u8]>,
    ) -> std::io::Result<()> {
        xattr::write_xattr(fd, name, value)
    }

    /// The content an input names by its SHA-256 (`{"blob": {"sha256": "…"}}`).
    ///
    /// # Errors
    ///
    /// A message when the system holds no such content.
    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no content {sha256}"))
    }

    /// The ids of `root`, which every Linux host fixes at 0:0, so no name lookup runs.
    fn root_ids(&self) -> (u32, u32) {
        (0, 0)
    }

    /// Writes a folder's entries to disk (`fsync` on the folder), so a rename in it survives a crash.
    ///
    /// # Errors
    ///
    /// The system error.
    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        std::fs::File::open(path)?.sync_all()
    }

    /// The monotonic time a probe's budget is measured on.
    fn now(&self) -> Instant {
        Instant::now()
    }

    /// Waits before a probe or a lock is tried again.
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    /// The path of `value` under [`System::root`].
    fn path(&self, value: &str) -> PathBuf {
        self.root().join(value.trim_start_matches('/'))
    }
}

/// The proxy variables `lookup` holds, non-empty and within [`MAX_PROXY_SETTING`], in proxy-variable order.
pub fn proxy_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    PROXY_VARIABLES
        .iter()
        .filter_map(|name| {
            lookup(name)
                .filter(|value| !value.is_empty() && value.len() <= MAX_PROXY_SETTING)
                .map(|value| (*name, value))
        })
        .collect()
}

/// Runs `argv` under `timeout` with a cleared environment holding `CLEAN_PATH` plus `extra_env`.
fn exec_command(
    seconds: u32,
    argv: &[String],
    stdin: Option<&[u8]>,
    extra_env: &[(&str, String)],
) -> Result<Exit, String> {
    use std::io::Write as _;
    let mut command = Command::new(TIMEOUT);
    command
        .arg(seconds.to_string())
        .args(argv)
        .env_clear()
        .env("PATH", CLEAN_PATH);
    for (name, value) in extra_env {
        command.env(name, value);
    }
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    if let Some(mut input) = child.stdin.take() {
        // A command that exits before it reads its input is judged by its exit, not by the broken pipe.
        let _ = input.write_all(stdin.unwrap_or_default());
    }
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    Ok(Exit {
        code: output.status.code(),
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

/// Clears a command's environment but for the fixed `PATH`.
pub(crate) fn clean(command: &mut Command) -> &mut Command {
    command.env_clear().env("PATH", CLEAN_PATH)
}

/// The Node's own system: real paths, `timeout`-bounded commands, and the content an action hands its primitives.
#[derive(Debug, Clone, Default)]
pub struct NodeSystem {
    /// File content by its SHA-256, which a primitive's input names as `{"blob": {"sha256": "…"}}`.
    blobs: std::collections::HashMap<String, Vec<u8>>,
}

impl NodeSystem {
    /// A system that holds no content yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Holds `content` for this system's primitives and answers the reference an input names it by.
    pub fn blob(&mut self, content: impl Into<Vec<u8>>) -> serde_json::Value {
        let content = content.into();
        let digest = sha256(&content);
        self.blobs.insert(digest.clone(), content);
        serde_json::json!({"blob": {"sha256": digest}})
    }
}

impl System for NodeSystem {
    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        let output = Command::new(TIMEOUT)
            .arg(seconds.to_string())
            .args(argv)
            .env_clear()
            .env("PATH", CLEAN_PATH)
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String> {
        let millis = limit.as_millis();
        let limit = format!("{}.{:03}", millis / 1000, millis % 1000);
        let output = Command::new(TIMEOUT)
            .env_clear()
            .arg(limit)
            .args(argv)
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.blobs
            .get(sha256)
            .cloned()
            .ok_or_else(|| format!("no content {sha256}"))
    }
}

/// How a command run by [`System::exec`] ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exit {
    /// The exit code, `None` when a signal ended it.
    pub code: Option<i32>,
    /// Its standard output.
    pub stdout: Vec<u8>,
    /// Its standard error.
    pub stderr: Vec<u8>,
}

impl Exit {
    /// Whether the command exited with 0.
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// Its standard output as text.
    pub fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Its standard error as text, trimmed.
    pub fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_owned()
    }
}

/// A blob reference in an order: `{"blob": {"sha256": "…"}}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlobRef {
    pub(crate) blob: BlobDigest,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlobDigest {
    pub(crate) sha256: String,
}

impl BlobRef {
    /// The blob's bytes, only when the reference is a SHA-256 and the bytes read hash to it.
    pub(crate) fn bytes(&self, system: &impl System) -> Result<Vec<u8>, Failure> {
        if !DIGEST.is_match(&self.blob.sha256) {
            return Err(invalid("blob reference"));
        }
        let bytes = system
            .blob(&self.blob.sha256)
            .map_err(|detail| Failure::new("host.content_missing", detail))?;
        if sha256(&bytes) != self.blob.sha256 {
            return Err(Failure::new(
                "host.content_missing",
                "the blob does not hash to its reference",
            ));
        }
        Ok(bytes)
    }
}

/// The owner and mode the Gateway names for a placed file or folder.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Owner {
    pub(crate) user: String,
    pub(crate) group: String,
    /// Octal, such as `0644`.
    pub(crate) mode: String,
}

/// An owner resolved to ids, with its mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ids {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) mode: u32,
}

impl Owner {
    pub(crate) fn valid(&self) -> bool {
        NAME.is_match(&self.user) && NAME.is_match(&self.group) && mode(&self.mode).is_some()
    }

    pub(crate) fn ids(&self, system: &impl System, code: &'static str) -> Result<Ids, Failure> {
        Ok(Ids {
            uid: system
                .user(&self.user)
                .map_err(|detail| Failure::new(code, detail))?,
            gid: system
                .group(&self.group)
                .map_err(|detail| Failure::new(code, detail))?,
            mode: mode(&self.mode).ok_or_else(|| Failure::new("host.input_invalid", "mode"))?,
        })
    }
}

/// `0644` or `644` as permission bits, at most `07777`.
pub(crate) fn mode(value: &str) -> Option<u32> {
    (value.len() <= 4 && !value.is_empty())
        .then(|| u32::from_str_radix(value, 8).ok())
        .flatten()
        .filter(|bits| *bits <= 0o7777)
}

/// [`absolute`], with each component at most 255 bytes and at most 4096 bytes in all, as a Linux file system admits.
pub(crate) fn bounded(value: &str) -> bool {
    orbit_incus::plain_path(value) && absolute(value)
}

/// An absolute path in its one spelling: below `/`, with no empty, `.` or `..` part, no trailing `/`, no line break and no
/// NUL. Two such paths name the same place only when they are equal, apart from links, so the root and its aliases fail.
pub(crate) fn absolute(value: &str) -> bool {
    value.strip_prefix('/').is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
    }) && !value.contains(['\n', '\0'])
}

/// The lower-case hex SHA-256 of `bytes`.
pub(crate) fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// The order's input in its typed shape, or `host.input_invalid`.
pub(crate) fn parse<T: serde::de::DeserializeOwned>(
    input: &serde_json::Value,
) -> Result<T, Failure> {
    serde_json::from_value(input.clone())
        .map_err(|error| Failure::new("host.input_invalid", error.to_string()))
}

pub(crate) fn invalid(detail: &str) -> Failure {
    Failure::new("host.input_invalid", detail.to_owned())
}

/// Owned strings, for an argument list.
pub fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

/// The largest answer an action may return, in bytes of its JSON string encoding: 60 KiB, which keeps the whole reply
/// within 64 KiB.
pub(crate) const MAX_OUTPUT_BYTES: usize = 60 * 1024;

/// Whether `stdout` fits a reply: its JSON string encoding, escapes included, is at most [`MAX_OUTPUT_BYTES`].
pub(crate) fn output_fits(stdout: &str) -> bool {
    serde_json::to_string(stdout).is_ok_and(|encoded| encoded.len() <= MAX_OUTPUT_BYTES)
}
