//! Git primitives on one repository or work tree on this host.
//!
//! - [`fetch`]: one ref fetched into one repository, from an https URL or from a bundle file.
//! - [`checkout`]: the branch of one work tree, checked out, renamed, reset or cleaned.
//! - [`worktree_read`]: the state of one work tree, read only.
//! - [`history_read`]: answers about one repository's commit graph, read only.
//! - [`archive_commit`]: the files of one pinned commit of an HTTPS remote, as one tar file on the node.
//! - [`bundle_ensure`]: one bundle file of one ref, written from a repository on the node.
//!
//! An input may name `at`: one Incus instance on this host and a non-root user in it. Git then runs inside that instance,
//! as that user, through the Incus exec API with the same Git argument list; `/usr/bin/git` is the guest's own binary there.
//! Incus runs on Linux only: on every other target the instance entry points are compiled out, the crate does not depend
//! on `orbit-incus`, and an order that names `at` is refused as `git.input_invalid`.
//!
//! Every path, ref, URL and credential reference comes from the caller. Git runs as `/usr/bin/git` with an argument list
//! fixed here, never through a shell, in a cleared environment, and with `--` or `--end-of-options` before each operand
//! where Git takes it. Every operand is checked first, so none can read as an option. A repository whose own configuration
//! could redirect a transport or run a program is refused before anything runs, unless a fixed setting of the same key
//! overrides that configuration on every call.

// JSON fixtures still exercise validation on the typed inputs. Only the test crate builds this adapter.
#[cfg(test)]
macro_rules! git_fixture {
    ($run:path, $system:expr, $input:expr $(,)?) => {
        $crate::parse($input).and_then(|input| $run($system, &input))
    };
}

mod archive;
mod bundle;
mod checkout;
mod fetch;
mod hardened;
mod history;
mod read;
mod source;
#[cfg(test)]
mod tests;

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub use archive::archive_commit;
pub use bundle::{bundle_ensure, header as bundle_header, verify_checkout, BundleInput, Head};
pub use checkout::{checkout, head_commit, init_worktree, CheckedOut, CheckoutInput};
pub use fetch::{askpass_env, fetch, remote_head, FetchInput, Fetched};
pub use hardened::HardenedGit;
pub use history::{history_read, Answer, History, HistoryInput, Query as HistoryQuery};
pub use read::{
    worktree_clean, worktree_exactly_clean, worktree_read, ReadInput as WorktreeInput, Worktree,
};
pub use source::{head_objects, is_tree_path, source_files, SourceEntry};

/// The `user.name` an Instance's agents commit under when nothing names another: a Linux container's system Git
/// configuration and a macOS guest checkout's own configuration both carry it.
pub const DEFAULT_USER_NAME: &str = "Orbit";
/// The `user.email` that goes with [`DEFAULT_USER_NAME`].
pub const DEFAULT_USER_EMAIL: &str = "orbit@orbit.test";

const GIT: &str = HardenedGit::BINARY;
const TIMEOUT: &str = "/usr/bin/timeout";
#[cfg(all(test, target_os = "linux"))]
const INCUS: &str = "/usr/bin/incus";
#[cfg(target_os = "linux")]
const RUNUSER: &str = "/usr/sbin/runuser";
#[cfg(target_os = "linux")]
const ENV: &str = "/usr/bin/env";
#[cfg(target_os = "linux")]
const FIND: &str = "/usr/bin/find";
#[cfg(target_os = "linux")]
const GETENT: &str = "/usr/bin/getent";
/// `timeout`'s signal under a budget, so a Git that ignores TERM still ends at the deadline.
const KILL: &str = "--signal=KILL";
/// A local call's bound; a remote call has its own.
const LOCAL_SECONDS: u32 = 60;
/// What a capped read says when standard output passes its limit. Callers map it to their own code.
pub(crate) const OUTPUT_LIMIT: &str = "output exceeds the scan limit";
const REMOTE_SECONDS: u32 = 120;
/// Bounds each output stream of a call, on the Node or in an instance, when a Git caller gives no smaller limit.
const MAX_GUEST_OUTPUT: usize = 16 * 1024 * 1024;
/// The Node's own bound on one call, 30 s past the longest `timeout` a call's argument list carries ([`REMOTE_SECONDS`]), in case that `timeout` does
/// not end it. An order's budget stops it sooner.
const OUTER_LIMIT: Duration = Duration::from_secs(150);

/// A typed failure: the code goes to the Hub, the detail only to the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The stable failure code.
    pub code: &'static str,
    /// Set when a guest path probe found that the path does not resolve, which [`NodeSystem::exists`] answers as `false`.
    pub(crate) unresolved: bool,
    /// What went wrong, for the log only. It never holds a credential: URL user information is masked.
    pub detail: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{}: {}", self.code, self.detail)
    }
}

impl std::error::Error for Failure {}

impl Failure {
    pub(crate) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            unresolved: false,
            detail: redact(&detail.into(), &[]),
        }
    }

    #[cfg(target_os = "linux")]
    fn unresolved(mut self) -> Self {
        self.unresolved = true;
        self
    }

    /// The same failure with every given secret masked in its detail.
    pub(crate) fn without(mut self, secrets: &[&str]) -> Self {
        self.detail = redact(&self.detail, secrets);
        self
    }
}

/// Masks each secret and the user information of every URL in a text.
pub(crate) fn redact(text: &str, secrets: &[&str]) -> String {
    let mut text = text.to_owned();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        text = text.replace(secret, "***");
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find("://") {
        out.push_str(&rest[..at + 3]);
        rest = &rest[at + 3..];
        let end = rest
            .find(|c: char| c == '/' || c.is_whitespace() || c == '\'' || c == '"')
            .unwrap_or(rest.len());
        if let Some(user) = rest[..end].rfind('@') {
            out.push_str("***");
            rest = &rest[user..];
        }
    }
    out.push_str(rest);
    out
}

pub(crate) fn invalid(detail: impl Into<String>) -> Failure {
    Failure::new("git.input_invalid", detail)
}

/// A non-root identity for a Git command on the Node.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostUser {
    uid: u32,
    gid: u32,
}

impl HostUser {
    pub(crate) fn apply(
        &self,
        system: &NodeSystem,
        at: Option<&At>,
    ) -> Result<NodeSystem, Failure> {
        if at.is_some() || self.uid == 0 || self.gid == 0 {
            return Err(invalid(
                "user names one non-root account on the Node and takes no at",
            ));
        }
        Ok(system.as_user(self.uid, self.gid))
    }
}

/// The host this family runs on: Git itself and the executor's blob cache.
#[derive(Debug, Clone)]
pub struct NodeSystem {
    /// Content by its SHA-256, which an input names as `{"blob": {"sha256": "…"}}`.
    blobs: std::collections::HashMap<String, Vec<u8>>,
    /// The instance Git runs in, when the order names `at`.
    #[cfg(target_os = "linux")]
    guest: Option<Guest>,
    /// The order's budget: every call is stopped at it, with its whole process group (`git.read_timeout`).
    deadline: Option<Instant>,
    /// Settings an order adds to every call it makes, such as `core.excludesFile=<path>`; empty unless an option asks.
    settings: Vec<String>,
    /// The account Git and a file read run as, when the order names one. Empty means the executor's own account.
    pub(crate) identity: Option<(u32, u32)>,
    /// The most standard-output bytes one call keeps. Past this the call is killed and answers [`OUTPUT_LIMIT`].
    stdout_limit: Option<usize>,
    /// The most standard-error bytes one call keeps. Past this the call is killed and answers [`OUTPUT_LIMIT`].
    stderr_limit: Option<usize>,
    #[cfg(test)]
    pub(crate) script: Option<tests::Script>,
    /// A test's clock: once the read reaches the named phase, every later reading of the clock is an hour ahead.
    #[cfg(test)]
    pub(crate) expire_at: Option<(&'static str, std::sync::Arc<std::sync::atomic::AtomicBool>)>,
}

/// A host checkout account, pinned by its current passwd entry.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostAccount {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
}

/// `at` in an order: one Incus instance on this host and a non-root user in it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct At {
    instance: AtInstance,
    user: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct AtInstance {
    project: String,
    name: String,
}

impl At {
    /// A named Incus instance and a non-root user in it.
    ///
    /// # Errors
    ///
    /// Returns `git.input_invalid` for an invalid instance, project or user name.
    pub fn new(project: &str, instance: &str, user: &str) -> Result<Self, Failure> {
        let at = Self {
            instance: AtInstance {
                project: project.into(),
                name: instance.into(),
            },
            user: user.into(),
        };
        at.checked()?;
        Ok(at)
    }
}

/// A checked `at`.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Guest {
    project: String,
    name: String,
    user: String,
}

#[cfg(all(test, target_os = "linux"))]
#[derive(Deserialize)]
struct GuestStatus {
    status: String,
}

/// An Incus project name as Incus 7.0.2 admits it (`IsAPIName` and `projectValidateName`): at most 64 bytes that start
/// and end with an ASCII letter or digit, with no Unicode white space (so no U+00A0 or U+2003), no `_`, and none of
/// `$ ? & + * /`, quote or backquote. Any other byte passes as Incus lets it, `:`, U+0001 and DEL included. NUL alone is refused for
/// another reason: an argument list cannot carry it.
fn project_name(value: &str) -> bool {
    let edge = |byte: Option<u8>| byte.is_some_and(|byte| byte.is_ascii_alphanumeric());
    value.len() <= 64
        && edge(value.bytes().next())
        && edge(value.bytes().last())
        && !value.contains('\0')
        && !value.chars().any(char::is_whitespace)
        && !value.contains(['_', '$', '?', '&', '+', '"', '\'', '`', '*', '/'])
}

/// An Incus instance name as Incus admits it (`IsHostname`): 1 to 63 ASCII letters, digits and `-`, neither starting nor
/// ending with `-`, and not a number.
fn instance_name(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && !value.starts_with('-')
        && !value.ends_with('-')
        && value.parse::<u64>().is_err()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// A user name `[a-z_][a-z0-9_-]{0,31}`, never `root`.
fn user_name(value: &str) -> bool {
    value != "root"
        && value.len() <= 32
        && value
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte == b'_')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
}

/// A field that may be left out but, when given, holds a value: an explicit `null` refuses, so `"at": null` never selects
/// the Node and `"budget_ms": null` never means no bound.
pub(crate) fn given<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// `find`'s reason for a path that is not there.
#[cfg(target_os = "linux")]
const MISSING: &str = "No such file or directory";
/// `find`'s reasons for a path that does not resolve: below a regular file, or through a link loop.
#[cfg(target_os = "linux")]
const UNRESOLVED: [&str; 2] = ["Not a directory", "Too many levels of symbolic links"];

/// The reason `find` gave for the one path it was asked about, read without parsing the path: `find` escapes a path's
/// apostrophes, backslashes and non-ASCII bytes, but always puts the reason after it. So standard error must be exactly
/// one line that ends with `: <reason>` for a known reason; text inside the path can never stand at the line's end in its
/// place, and a path holding a newline makes more than one line. Any other message, or none, answers `None`.
#[cfg(target_os = "linux")]
fn find_reason(stderr: &str) -> Option<&'static str> {
    let line = stderr.strip_suffix('\n')?;
    if line.contains('\n') {
        return None;
    }
    std::iter::once(MISSING).chain(UNRESOLVED).find(|reason| {
        line.strip_suffix(reason)
            .is_some_and(|rest| rest.ends_with(": "))
    })
}

/// A path as a `find -path` pattern that matches only itself.
#[cfg(target_os = "linux")]
fn glob_escaped(path: &str) -> String {
    path.chars().fold(String::new(), |mut out, c| {
        if matches!(c, '*' | '?' | '[' | ']' | '\\') {
            out.push('\\');
        }
        out.push(c);
        out
    })
}

/// A query value with every byte but an unreserved one percent-encoded, so a project name such as `a#b` stays one value.
#[cfg(all(test, target_os = "linux"))]
fn query_value(value: &str) -> String {
    value.bytes().fold(String::new(), |mut out, byte| {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{byte:02X}"));
        }
        out
    })
}

/// A budget in milliseconds, 1 to 10,000.
pub(crate) fn budget(value: u64) -> Result<u64, Failure> {
    if (1..=10_000).contains(&value) {
        Ok(value)
    } else {
        Err(invalid("budget_ms is not 1 to 10000"))
    }
}

impl At {
    pub(crate) fn checked(&self) -> Result<(), Failure> {
        if !project_name(&self.instance.project) || !instance_name(&self.instance.name) {
            return Err(invalid("at names no valid Incus project and instance"));
        }
        if !user_name(&self.user) {
            return Err(invalid("at names no valid non-root user"));
        }
        Ok(())
    }

    /// The instance a checked `at` names.
    #[cfg(target_os = "linux")]
    fn guest(&self) -> Guest {
        Guest {
            project: self.instance.project.clone(),
            name: self.instance.name.clone(),
            user: self.user.clone(),
        }
    }
}

/// Settings every call takes, from [`HardenedGit::FIXED_CONFIG`]; a fetch adds the one protocol its order names.
const FIXED: [&str; 16] = HardenedGit::FIXED_CONFIG;

/// What a path holds, without following a final link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    Missing,
    Folder,
    /// A plain file.
    File,
    /// A link, FIFO, socket or device.
    Other,
}

impl Entry {
    fn of(kind: std::fs::FileType) -> Self {
        if kind.is_dir() {
            Self::Folder
        } else if kind.is_file() {
            Self::File
        } else {
            Self::Other
        }
    }
}

/// What one Git call answered.
#[derive(Debug)]
pub(crate) struct Ran {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
}

impl Default for NodeSystem {
    fn default() -> Self {
        Self::new()
    }
}

impl NodeSystem {
    /// A system with no content; [`NodeSystem::blob_of`] adds some.
    #[must_use]
    pub fn new() -> Self {
        Self {
            blobs: std::collections::HashMap::new(),
            #[cfg(target_os = "linux")]
            guest: None,
            deadline: None,
            settings: Vec::new(),
            identity: None,
            stdout_limit: None,
            stderr_limit: None,
            #[cfg(test)]
            script: None,
            #[cfg(test)]
            expire_at: None,
        }
    }

    /// The same system, stopped at `deadline`: every Git call, and any check that reads [`Self::within_budget`].
    #[must_use]
    pub fn until(&self, deadline: Instant) -> Self {
        let mut system = self.clone();
        system.deadline = Some(deadline);
        system
    }

    /// The same system, running Git and a file read as `uid` and `gid` rather than as the executor.
    pub(crate) fn as_user(&self, uid: u32, gid: u32) -> Self {
        let mut system = self.clone();
        system.identity = Some((uid, gid));
        system
    }

    /// The same system, keeping at most `limit` bytes of one call's standard error.
    pub(crate) fn limit_stderr(&self, limit: usize) -> Self {
        let mut system = self.clone();
        system.stderr_limit = Some(limit);
        system
    }

    /// The same system, keeping at most `limit` bytes of one call's standard output.
    pub(crate) fn capped(&self, limit: usize) -> Self {
        let mut system = self.clone();
        system.stdout_limit = Some(limit);
        system
    }

    /// The same system with `core.excludesFile` set to an order's absolute path on every call, or unchanged without one.
    pub(crate) fn excluding(&self, excludes_file: Option<&Path>) -> Self {
        let mut system = self.clone();
        if let Some(file) = excludes_file {
            system
                .settings
                .push(format!("core.excludesFile={}", file.display()));
        }
        system
    }

    /// Whether Git runs inside an instance.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(clippy::unused_self, reason = "only a Linux node runs an instance")
    )]
    pub(crate) fn in_guest(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.guest.is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    /// The system an order's calls take: on the Node, or inside the instance `at` names once it is checked to run, and
    /// bounded by the order's budget from now. Every operand of `at` is checked before anything runs.
    pub(crate) fn targeted(
        &self,
        at: Option<&At>,
        budget_ms: Option<u64>,
    ) -> Result<Self, Failure> {
        self.targeted_since(at, budget_ms, Instant::now())
    }

    pub(crate) fn checkout_account(
        &self,
        account: Option<&HostAccount>,
        at: Option<&At>,
    ) -> Result<Self, Failure> {
        let Some(account) = account else {
            return Ok(self.clone());
        };
        let valid = !account.name.is_empty()
            && account.name.len() <= 32
            && !account.name.starts_with('-')
            && account
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        if at.is_some()
            || !valid
            || [0, u32::MAX].contains(&account.uid)
            || [0, u32::MAX].contains(&account.gid)
        {
            return Err(invalid("checkout account"));
        }
        path(&account.home, "checkout account home")?;
        let Some(held) = self.passwd(&account.name)? else {
            return Err(Failure::new(
                "git.account_changed",
                "the pinned host checkout account was not found",
            ));
        };
        if held.name != account.name
            || held.uid != account.uid
            || held.gid != account.gid
            || held.home != account.home
        {
            return Err(Failure::new(
                "git.account_changed",
                "the pinned host checkout account changed",
            ));
        }
        Ok(self.as_user(account.uid, account.gid))
    }

    /// The `passwd` entry of `name`, or `None` when the Node has no such account. On Linux, `getent` answers under a 5 s
    /// bound.
    #[cfg(target_os = "linux")]
    fn passwd(&self, name: &str) -> Result<Option<Passwd>, Failure> {
        let argv = [TIMEOUT, "5", GETENT, "passwd", "--", name]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let held = self.capped(4096).limit_stderr(1024).exec(&argv, &[], &[])?;
        let line = std::str::from_utf8(&held.stdout)
            .ok()
            .filter(|_| held.code == Some(0));
        let fields = line.map(|line| line.trim_end_matches('\n').split(':').collect::<Vec<_>>());
        Ok(fields
            .filter(|fields| fields.len() == 7)
            .and_then(|fields| {
                Some(Passwd {
                    name: fields[0].to_owned(),
                    uid: fields[2].parse().ok()?,
                    gid: fields[3].parse().ok()?,
                    home: fields[5].to_owned(),
                })
            }))
    }

    /// The `passwd` entry of `name`, or `None` when the Node has no such account. macOS has no `getent`; the C library
    /// answers.
    #[cfg(not(target_os = "linux"))]
    #[expect(
        clippy::unused_self,
        clippy::unnecessary_wraps,
        reason = "one signature on every platform; Linux asks `getent` through the system and can fail"
    )]
    fn passwd(&self, name: &str) -> Result<Option<Passwd>, Failure> {
        Ok(passwd_by_name(name))
    }

    /// [`Self::targeted`], with the budget counted from `since`: the moment the order's work began.
    pub(crate) fn targeted_since(
        &self,
        at: Option<&At>,
        budget_ms: Option<u64>,
        since: Instant,
    ) -> Result<Self, Failure> {
        at.map(At::checked).transpose()?;
        let budget_ms = budget_ms.map(budget).transpose()?;
        let mut system = self.clone();
        if let Some(ms) = budget_ms {
            system.deadline = Some(since + Duration::from_millis(ms));
        }
        #[cfg(target_os = "linux")]
        {
            let guest = at.map(At::guest);
            if let Some(guest) = &guest {
                if !system.guest_running(guest)? {
                    return Err(Failure::new(
                        "git.instance_unavailable",
                        format!("{} does not run", guest.name),
                    ));
                }
            }
            system.guest = guest;
        }
        #[cfg(not(target_os = "linux"))]
        if at.is_some() {
            return Err(invalid("at names an Incus instance, which only Linux runs"));
        }
        Ok(system)
    }

    #[cfg(target_os = "linux")]
    fn guest_running(&self, guest: &Guest) -> Result<bool, Failure> {
        #[cfg(test)]
        if self.script.is_some() {
            let url = format!(
                "/1.0/instances/{}/state?project={}",
                guest.name,
                query_value(&guest.project)
            );
            let ran = self.exec(&[INCUS.into(), "query".into(), url], &[], &[])?;
            if ran.code != Some(0) {
                return Err(Failure::new(
                    "git.instance_unreachable",
                    format!("incus query: {}", ran.stderr.trim()),
                ));
            }
            let state: GuestStatus = serde_json::from_slice(&ran.stdout)
                .map_err(|_| Failure::new("git.instance_unreachable", "incus answered no state"))?;
            return Ok(state.status == "Running");
        }
        let status = orbit_incus::Inner::node(None)
            .and_then(|incus| incus.status(&guest.project, &guest.name, self.guest_deadline()))
            .map_err(|error| guest_failure(&error))?;
        Ok(status.as_deref() == Some("Running"))
    }

    #[cfg(target_os = "linux")]
    fn guest_deadline(&self) -> Instant {
        self.deadline
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(u64::from(REMOTE_SECONDS)))
    }

    /// `git.read_timeout` once the order's budget is spent, so work done after the last call never answers late.
    pub(crate) fn within_budget(&self) -> Result<(), Failure> {
        if self.deadline.is_some_and(|deadline| self.now() >= deadline) {
            return Err(Failure::new(
                "git.read_timeout",
                "the order's budget is spent",
            ));
        }
        Ok(())
    }

    /// The clock the budget rules of `git.history.read` read.
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "only a test's clock reads the system")
    )]
    pub(crate) fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some((_, expired)) = &self.expire_at {
            if expired.load(std::sync::atomic::Ordering::SeqCst) {
                return Instant::now() + Duration::from_secs(3600);
            }
        }
        Instant::now()
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.blobs
            .get(sha256)
            .cloned()
            .ok_or_else(|| format!("no content {sha256}"))
    }

    /// Holds `content` for this system's primitives and answers the reference an input names it by.
    pub fn blob_of(&mut self, content: impl Into<Vec<u8>>) -> BlobRef {
        use sha2::Digest as _;
        let content = content.into();
        let digest = sha2::Sha256::digest(&content).iter().fold(
            String::with_capacity(64),
            |mut hex, byte| {
                let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
                hex
            },
        );
        self.blobs.insert(digest.clone(), content);
        BlobRef {
            blob: BlobDigest { sha256: digest },
        }
    }

    /// Runs Git on one folder with the fixed settings, a cleared environment and a time limit. `allow_protocol` names
    /// the single Git transport protocol (e.g. `"https"` or `"file"`) set in `GIT_ALLOW_PROTOCOL`, or `None` for empty
    /// (no protocol allowed). `secret` holds environment entries that carry a credential, never in the argument list
    /// that other users can read. Answers the exit code (`None` for a signal), standard output as bytes and standard error.
    pub(crate) fn run(
        &self,
        seconds: u32,
        at: &Path,
        allow_protocol: Option<&str>,
        settings: &[String],
        secret: &[(String, String)],
        args: &[&str],
    ) -> Result<Ran, Failure> {
        let directory = at.display().to_string();
        // Discovery stops here so a non-repository never resolves to one above it.
        let ceiling = at.parent().unwrap_or(at).display().to_string();
        let bound = self.bound(seconds)?;
        let mut git: Vec<String> = vec![TIMEOUT.to_owned()];
        // Under a budget `timeout` kills, so a Git that ignores TERM still ends at the deadline.
        if self.deadline.is_some() {
            git.push(KILL.to_owned());
        }
        git.extend([bound, GIT.to_owned()]);
        git.extend(HardenedGit::GLOBAL_OPTIONS.map(str::to_owned));
        // Inside an instance, or as an account the order names, that account need not own the repository, and no system
        // or global configuration is read: the one folder the call runs in, the order's own path, is trusted on the
        // command line, never `*`.
        let trusted = (self.in_guest() || self.identity.is_some())
            .then(|| format!("safe.directory={directory}"));
        // Every call has `GIT_ALLOW_PROTOCOL=` and `protocol.allow=never`; only a fetch allows the one transport its
        // order names, so no other call, such as a checkout that would fetch a promisor's missing objects, reaches any
        // transport.
        for setting in FIXED
            .iter()
            .map(|setting| (*setting).to_owned())
            .chain(trusted)
            .chain(self.settings.iter().cloned())
            .chain(settings.iter().cloned())
        {
            git.push("-c".to_owned());
            git.push(setting);
        }
        git.push("-C".to_owned());
        git.push(directory);
        git.extend(args.iter().map(|arg| (*arg).to_owned()));
        let allow_protocol = allow_protocol.unwrap_or("");
        let env: Vec<(&str, &str)> = HardenedGit::ENV
            .into_iter()
            .map(|(key, value)| {
                if key == "GIT_ALLOW_PROTOCOL" {
                    (key, allow_protocol)
                } else {
                    (key, value)
                }
            })
            .chain([("GIT_CEILING_DIRECTORIES", ceiling.as_str())])
            .collect();
        #[cfg(target_os = "linux")]
        if let Some(guest) = &self.guest {
            // Inside the instance the environment is the fixed `env -i` list; a secret never goes there, as an argument list
            // is readable by every user of the Node.
            if !secret.is_empty() {
                return Err(invalid("a credential cannot go into an instance"));
            }
            let mut tail: Vec<String> = env
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect();
            tail.extend(git);
            let ran = self.in_instance(guest, at, tail)?;
            return self.expired(ran);
        }
        // A credentialed fetch replaces `GIT_ASKPASS` and adds the answers it reads; nothing else enters the environment.
        let mut env: Vec<(String, String)> = env
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        env.extend(secret.iter().cloned());
        self.expired(self.exec(&git, &env, &[])?)
    }

    /// `timeout`'s bound for one call: the call's own seconds, or what is left of the order's budget to the millisecond, so
    /// the bound stops the work where it runs, inside an instance too. A spent budget is `git.read_timeout`.
    fn bound(&self, seconds: u32) -> Result<String, Failure> {
        let Some(deadline) = self.deadline else {
            return Ok(seconds.to_string());
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::new(
                "git.read_timeout",
                "the order's budget is spent",
            ));
        }
        let left = left.min(Duration::from_secs(u64::from(seconds)));
        Ok(format!(
            "{}.{:03}",
            left.as_secs(),
            left.subsec_millis().max(u32::from(left.as_secs() == 0))
        ))
    }

    /// Under a budget a call answers `git.read_timeout` only once the deadline has passed, measured on the Node. A call that
    /// `timeout` or anything else killed before then (124, or 137 for `KILL`) is no timeout: it fails `git.read_failed`.
    fn expired(&self, ran: Ran) -> Result<Ran, Failure> {
        let Some(deadline) = self.deadline else {
            return Ok(ran);
        };
        if Instant::now() >= deadline {
            return Err(Failure::new(
                "git.read_timeout",
                "stopped at the order's budget",
            ));
        }
        if matches!(ran.code, Some(124 | 137) | None) {
            return Err(Failure::new(
                "git.read_failed",
                format!("killed before the deadline: {}", ran.stderr.trim()),
            ));
        }
        Ok(ran)
    }

    /// Runs one fixed program inside the instance as its user, with only the environment `tail` starts with.
    #[cfg(target_os = "linux")]
    fn in_instance(&self, guest: &Guest, cwd: &Path, tail: Vec<String>) -> Result<Ran, Failure> {
        let cwd = cwd
            .to_str()
            .ok_or_else(|| invalid("a guest folder is not UTF-8"))?;
        let mut argv: Vec<String> = [RUNUSER, "-u", &guest.user, "--", ENV, "-i"]
            .map(str::to_owned)
            .into();
        argv.extend(tail);
        let ran = self.guest_exec(guest, cwd, &argv)?;
        // Incus, `runuser`, `env` and `timeout` speak before Git does; none of their failures is Git's answer.
        if matches!(ran.code, Some(125..=127 | 255))
            || ran.stderr.starts_with("Error: ")
            || ran.stderr.starts_with("runuser: ")
        {
            return Err(Failure::new(
                "git.instance_unreachable",
                format!("incus exec: {}", ran.stderr.trim()),
            ));
        }
        Ok(ran)
    }

    #[cfg(target_os = "linux")]
    fn guest_exec(&self, guest: &Guest, cwd: &str, argv: &[String]) -> Result<Ran, Failure> {
        #[cfg(test)]
        if self.script.is_some() {
            let mut invocation: Vec<String> = [
                INCUS,
                "--project",
                &guest.project,
                "exec",
                "--disable-stdin",
                "--cwd",
                cwd,
                &guest.name,
                "--",
            ]
            .map(str::to_owned)
            .into();
            invocation.extend_from_slice(argv);
            return self.exec(&invocation, &[], &[]);
        }
        let stdout_limit = self.stdout_limit.unwrap_or(MAX_GUEST_OUTPUT);
        let stderr_limit = self.stderr_limit.unwrap_or(MAX_GUEST_OUTPUT);
        let command = orbit_incus::LocalCommand {
            argv,
            uid: 0,
            gid: 0,
            cwd,
            stdin: None,
            max_output: stdout_limit.max(stderr_limit),
        };
        let done = orbit_incus::Local::default()
            .exec(&guest.project, &guest.name, &command, self.guest_deadline())
            .map_err(|error| guest_failure(&error))?;
        if done.stdout.len() > stdout_limit || done.stderr.len() > stderr_limit {
            return Err(Failure::new("git.read_failed", OUTPUT_LIMIT));
        }
        Ok(Ran {
            code: i32::try_from(done.code).ok(),
            stdout: done.stdout,
            stderr: String::from_utf8_lossy(&done.stderr).into_owned(),
        })
    }

    /// What is at a path, never following a final link, and whether the path resolves, following links, to anything.
    /// Inside an instance, the guest's `find` answers it as the order's user, under the order's bound. A failure that is no
    /// typed instance or budget failure fails with `code`.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(clippy::unused_self, reason = "only a Linux node runs an instance")
    )]
    pub(crate) fn probe(&self, code: &'static str, path: &Path) -> Result<(Entry, bool), Failure> {
        #[cfg(target_os = "linux")]
        if let Some(guest) = &self.guest {
            return self.probe_guest(guest, code, path);
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) => Ok((Entry::of(meta.file_type()), path.exists())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok((Entry::Missing, false))
            }
            Err(error) => Err(Failure::new(code, error.to_string())),
        }
    }

    /// [`Self::probe`] inside an instance.
    #[cfg(target_os = "linux")]
    fn probe_guest(
        &self,
        guest: &Guest,
        code: &'static str,
        path: &Path,
    ) -> Result<(Entry, bool), Failure> {
        let bound = self.bound(LOCAL_SECONDS)?;
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                KILL,
                &bound,
                FIND,
                &path.display().to_string(),
                "-maxdepth",
                "0",
                "-printf",
                "%y%Y",
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        match (ran.code, ran.stdout.as_slice()) {
            (Some(0), [own, followed]) => Ok((
                match own {
                    b'd' => Entry::Folder,
                    b'f' => Entry::File,
                    _ => Entry::Other,
                },
                !matches!(followed, b'N' | b'L'),
            )),
            (Some(1), _) => match find_reason(&ran.stderr) {
                Some(MISSING) => Ok((Entry::Missing, false)),
                // As `Path::exists` on the Node: a path below a file, or through a link loop, does not resolve; what is at
                // it fails as on the Node.
                Some(reason) if UNRESOLVED.contains(&reason) => {
                    Err(Failure::new(code, reason.to_owned()).unresolved())
                }
                _ => Err(Failure::new(code, format!("find: {}", ran.stderr.trim()))),
            },
            _ => Err(Failure::new(code, format!("find: {}", ran.stderr.trim()))),
        }
    }

    /// Whether a path resolves, following links, to anything, as `Path::exists` answers it on the Node: a path below a regular
    /// file, a dangling link or a link loop does not.
    pub(crate) fn exists(&self, code: &'static str, path: &Path) -> Result<bool, Failure> {
        if !self.in_guest() {
            return Ok(path.exists());
        }
        match self.probe(code, path) {
            Ok((_, resolves)) => Ok(resolves),
            Err(failure) if failure.unresolved => Ok(false),
            Err(failure) => Err(failure),
        }
    }

    /// Inside an instance, whether a Git folder holds a `sharedindex.*` file, read by the guest's `find` alone.
    #[cfg(target_os = "linux")]
    pub(crate) fn shared_index(&self, code: &'static str, folder: &Path) -> Result<bool, Failure> {
        let Some(guest) = &self.guest else {
            return Err(Failure::new(
                code,
                "a shared index is read on the Node from the index file",
            ));
        };
        let bound = self.bound(LOCAL_SECONDS)?;
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                KILL,
                &bound,
                FIND,
                &folder.display().to_string(),
                "-maxdepth",
                "1",
                "-name",
                "sharedindex.*",
                "-printf",
                "x",
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        if ran.code != Some(0) {
            return Err(Failure::new(code, format!("find: {}", ran.stderr.trim())));
        }
        Ok(!ran.stdout.is_empty())
    }

    /// Inside an instance, every entry below a folder by its relative path and whether it is a folder, from one fixed
    /// `find` that never follows a link; at most `limit` entries. `None` on the Node, where the caller reads the disk.
    #[cfg_attr(
        not(target_os = "linux"),
        expect(
            clippy::unused_self,
            clippy::unnecessary_wraps,
            reason = "only a Linux node runs an instance"
        )
    )]
    pub(crate) fn listing(
        &self,
        folder: &Path,
        limit: usize,
    ) -> Result<Option<std::collections::HashMap<Vec<u8>, bool>>, Failure> {
        #[cfg(target_os = "linux")]
        if let Some(guest) = &self.guest {
            return self.listing_guest(guest, folder, limit).map(Some);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (folder, limit);
        Ok(None)
    }

    /// [`Self::listing`] inside an instance.
    #[cfg(target_os = "linux")]
    fn listing_guest(
        &self,
        guest: &Guest,
        folder: &Path,
        limit: usize,
    ) -> Result<std::collections::HashMap<Vec<u8>, bool>, Failure> {
        let bound = self.bound(LOCAL_SECONDS)?;
        let top = folder.display().to_string();
        // The folder's own `.git` is pruned, never read: `-path` takes a pattern, so the folder's own `*`, `?`, `[` and `\`
        // are escaped to match only themselves.
        let own = format!("{}/.git", glob_escaped(&top));
        let ran = self.in_instance(
            guest,
            Path::new("/"),
            [
                "LC_ALL=C",
                TIMEOUT,
                KILL,
                &bound,
                FIND,
                &top,
                "-mindepth",
                "1",
                "-path",
                &own,
                "-prune",
                "-o",
                "-printf",
                "%y %P\\0",
            ]
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
        )?;
        let ran = self.expired(ran)?;
        if ran.code != Some(0) {
            return Err(Failure::new(
                "git.run_failed",
                format!("find: {}", ran.stderr.trim()),
            ));
        }
        let mut held = std::collections::HashMap::new();
        for entry in entries(&ran.stdout) {
            if held.len() >= limit {
                return Err(Failure::new(
                    "git.nested_repository",
                    "the work tree is too large to prove it holds no other repository",
                ));
            }
            if let Some(path) = entry.get(2..) {
                held.insert(path.to_vec(), entry.first() == Some(&b'd'));
            }
        }
        Ok(held)
    }

    /// Runs one fixed argument list with a cleared environment plus `env`, through `orbit-command`: in a process group of
    /// its own, with capped output. At the order's deadline the whole group is killed: `git.read_timeout`.
    fn exec(
        &self,
        argv: &[String],
        env: &[(String, String)],
        _stdin: &[u8],
    ) -> Result<Ran, Failure> {
        #[cfg(test)]
        if let Some(script) = &self.script {
            return script.answer(argv, env);
        }
        let (program, arguments) = argv
            .split_first()
            .ok_or_else(|| Failure::new("git.run_failed", "no command"))?;
        self.exec_with_file(program, arguments, env, None)
    }

    fn exec_with_file(
        &self,
        program: &str,
        arguments: &[impl AsRef<std::ffi::OsStr>],
        env: &[(String, String)],
        inherited: Option<&OwnedFd>,
    ) -> Result<Ran, Failure> {
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(Failure::new(
                "git.read_timeout",
                "the order's budget is spent",
            ));
        }
        let mut command = orbit_command::BoundedCommand::new(program, OUTER_LIMIT);
        command
            .env_clear()
            .envs(
                env.iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )
            .args(arguments)
            .stdout_limit(self.stdout_limit.unwrap_or(MAX_GUEST_OUTPUT))
            .stderr_limit(self.stderr_limit.unwrap_or(MAX_GUEST_OUTPUT))
            .on_overflow(orbit_command::Overflow::Kill);
        if let Some(deadline) = self.deadline {
            command.deadline(deadline);
        }
        let identity = self.identity;
        let inherited = inherited.map(AsRawFd::as_raw_fd);
        if inherited.is_some() || identity.is_some() {
            // SAFETY: this changes descriptor flags and identities only in the child before exec.
            unsafe {
                command.pre_exec(move || {
                    if let Some(fd) = inherited {
                        clear_close_on_exec(fd)?;
                    }
                    if let Some((uid, gid)) = identity {
                        drop_to(uid, gid)?;
                    }
                    Ok(())
                });
            }
        }
        match command.run() {
            Ok(output) => Ok(Ran {
                code: output.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                stdout: output.stdout,
            }),
            Err(orbit_command::Error::OutputLimit(_)) => {
                Err(Failure::new("git.read_failed", OUTPUT_LIMIT))
            }
            Err(orbit_command::Error::TimedOut(_)) => Err(Failure::new(
                "git.read_timeout",
                "stopped at the order's budget",
            )),
            Err(error) => Err(Failure::new("git.run_failed", error.to_string())),
        }
    }

    /// Runs Git with no extra settings.
    pub(crate) fn git(&self, seconds: u32, at: &Path, args: &[&str]) -> Result<Ran, Failure> {
        self.run(seconds, at, None, &[], &[], args)
    }

    /// Runs Git and answers its standard output as bytes, failing with `code` on any exit but 0.
    pub(crate) fn bytes(
        &self,
        code: &'static str,
        at: &Path,
        args: &[&str],
    ) -> Result<Vec<u8>, Failure> {
        let ran = self.git(LOCAL_SECONDS, at, args)?;
        if ran.code != Some(0) {
            return Err(Failure::new(
                code,
                format!("git {}: {}", args.first().unwrap_or(&""), ran.stderr.trim()),
            ));
        }
        Ok(ran.stdout)
    }

    /// Runs Git and answers its standard output as text, failing with `code` on any exit but 0 or on bytes that are not UTF-8.
    pub(crate) fn text(
        &self,
        code: &'static str,
        at: &Path,
        args: &[&str],
    ) -> Result<String, Failure> {
        String::from_utf8(self.bytes(code, at, args)?)
            .map_err(|_| Failure::new(code, "git answered bytes that are not UTF-8"))
    }
}

#[cfg(target_os = "linux")]
fn guest_failure(error: &orbit_incus::Failure) -> Failure {
    let code = if error.code == "incus.operation_timeout" {
        "git.read_timeout"
    } else {
        "git.instance_unreachable"
    };
    Failure::new(code, error.to_string())
}

/// The fields of one `passwd` entry that a pinned checkout account must match.
#[derive(Debug)]
struct Passwd {
    name: String,
    uid: u32,
    gid: u32,
    home: String,
}

/// Reads the `passwd` entry of `name` through the C library, as `getent passwd` does on Linux. `None` when the account
/// does not exist or its entry cannot be read.
#[cfg(any(test, not(target_os = "linux")))]
fn passwd_by_name(name: &str) -> Option<Passwd> {
    // The most the buffer may grow to: an entry past it is no ordinary account.
    const LARGEST: usize = 1 << 20;
    let name = CString::new(name).ok()?;
    // SAFETY: `sysconf` takes a constant name and reads no memory.
    let hint = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let mut size = usize::try_from(hint)
        .ok()
        .filter(|size| *size > 0)
        .unwrap_or(1024);
    loop {
        // SAFETY: `passwd` is plain data, and all-zero bytes are a valid (empty) value of it.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut buffer = vec![libc::c_char::default(); size];
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is valid for this call: `name` is NUL-terminated, `buffer` holds `size` bytes, and
        // `entry` and `found` are owned here. The strings the entry points to live in `buffer`.
        let status = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                &raw mut entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                &raw mut found,
            )
        };
        if status == libc::ERANGE && size < LARGEST {
            size *= 2;
            continue;
        }
        if status != 0 || found.is_null() {
            return None;
        }
        // SAFETY: `getpwnam_r` succeeded, so these two pointers are NUL-terminated strings inside `buffer`.
        let held = unsafe { std::ffi::CStr::from_ptr(entry.pw_name) };
        // SAFETY: as above.
        let home = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
        return Some(Passwd {
            name: held.to_str().ok()?.to_owned(),
            uid: entry.pw_uid,
            gid: entry.pw_gid,
            home: home.to_str().ok()?.to_owned(),
        });
    }
}

/// Opens `path` as a directory, refusing a symbolic link on any component.
pub(crate) fn open_directory(path: &Path) -> Result<OwnedFd, Failure> {
    let failed = || Failure::new("git.run_failed", "the directory could not be opened");
    // SAFETY: `open` of `/` takes a constant path and the directory flag.
    let mut fd = unsafe {
        libc::open(
            c"/".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(failed());
    }
    for part in path.components() {
        let name = match part {
            std::path::Component::RootDir => continue,
            std::path::Component::Normal(name) => name,
            _ => {
                // SAFETY: `close` takes the descriptor this function opened.
                unsafe { libc::close(fd) };
                return Err(invalid("the path is not a normal directory"));
            }
        };
        let Ok(name) = CString::new(name.as_encoded_bytes()) else {
            // SAFETY: `close` takes the descriptor this function opened.
            unsafe { libc::close(fd) };
            return Err(invalid("the path is not a normal directory"));
        };
        // SAFETY: `openat` takes the descriptor this function owns and one component.
        let next = unsafe {
            libc::openat(
                fd,
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        // SAFETY: `close` takes the descriptor this function opened, before it is replaced.
        unsafe { libc::close(fd) };
        if next < 0 {
            return Err(failed());
        }
        fd = next;
    }
    // SAFETY: `fd` is open and owned by this function.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Lets a child inherit `fd`. The caller keeps it open until that child has started.
fn clear_close_on_exec(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    // SAFETY: F_SETFD takes an integer argument and reports invalid descriptors as errors.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Clears the supplementary groups, then sets the group and the user. A process that already is that account, and cannot
/// clear groups, stays that account: a test runs as the copy user, and the executor as root can drop.
fn drop_to(uid: u32, gid: u32) -> std::io::Result<()> {
    // SAFETY: a count of 0 clears the list and does not read the pointer.
    let cleared = unsafe { libc::setgroups(0, std::ptr::null()) };
    if cleared != 0 {
        let error = std::io::Error::last_os_error();
        // SAFETY: `geteuid` returns this process's effective user id.
        let user = unsafe { libc::geteuid() };
        // SAFETY: `getegid` returns this process's effective group id.
        let group = unsafe { libc::getegid() };
        if !(user == uid && group == gid && error.raw_os_error() == Some(libc::EPERM)) {
            return Err(error);
        }
    }
    // SAFETY: `setgid` takes the order's group id, before the user id drops privilege.
    if unsafe { libc::setgid(gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `setuid` takes the order's user id.
    if unsafe { libc::setuid(uid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// A blob reference in an order: `{"blob": {"sha256": "…"}}`. The executor fetched and hash-checked it before the run.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BlobRef {
    pub(crate) blob: BlobDigest,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BlobDigest {
    pub(crate) sha256: String,
}

impl BlobRef {
    /// The blob's bytes, checked against its reference again; a blob that is not cached or no longer hashes to it fails
    /// with `missing`.
    pub(crate) fn bytes(
        &self,
        system: &NodeSystem,
        missing: &'static str,
    ) -> Result<Vec<u8>, Failure> {
        use sha2::Digest as _;
        if self.blob.sha256.len() != 64
            || !self
                .blob
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(invalid("blob reference"));
        }
        let bytes = system
            .blob(&self.blob.sha256)
            .map_err(|_| Failure::new(missing, "the blob is not cached"))?;
        let digest = sha2::Sha256::digest(&bytes)
            .iter()
            .fold(String::new(), |mut hex, byte| {
                let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
                hex
            });
        if digest != self.blob.sha256 {
            return Err(Failure::new(
                missing,
                "the blob does not hash to its reference",
            ));
        }
        Ok(bytes)
    }
}

/// Parses an order's input into its typed form; an unknown field refuses. Serde's message is dropped: it can echo a value,
/// and a value may be a secret someone put in the wrong field.
#[cfg(test)]
fn parse<T: serde::de::DeserializeOwned>(input: &serde_json::Value) -> Result<T, Failure> {
    serde_json::from_value(input.clone())
        .map_err(|_| invalid("the input does not match the action's typed shape"))
}

/// An absolute, normal path: no `.` or `..` part, no empty part, no control byte, no trailing slash.
pub(crate) fn path(value: &str, what: &str) -> Result<PathBuf, Failure> {
    let normal = value.starts_with('/')
        && value.len() > 1
        && !value.ends_with('/')
        && !value.bytes().any(|byte| byte.is_ascii_control())
        && value[1..]
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if normal {
        Ok(PathBuf::from(value))
    } else {
        Err(invalid(format!("{what} is not an absolute normal path")))
    }
}

/// With `at`, every Git call trusts the order's path as `safe.directory`, where `*` trusts every repository and a final `/*`
/// every one below it. So a path with a `*` component refuses (`git.input_invalid`) before anything runs; on the Node no
/// call trusts a path, and nothing changes.
pub(crate) fn trustable(at: Option<&At>, path: &Path) -> Result<(), Failure> {
    if at.is_some() && path.components().any(|part| part.as_os_str() == "*") {
        return Err(invalid(
            "with at, a path has no `*` component, which safe.directory reads as a wildcard",
        ));
    }
    Ok(())
}

/// The longest branch name, and the longest component of any ref name, in bytes: a file name's limit.
const NAME_MAX: usize = 255;

/// A full ref name Git accepts (`git check-ref-format` rules) under `refs/`, which cannot read as an option. A branch,
/// tag or remote-tracking branch may be as long as a branch name under its `heads/`, `tags/` or `remotes/<remote>/`
/// prefix; any other ref, and every component, is at most [`NAME_MAX`] bytes after `refs/`.
pub(crate) fn full_ref(value: &str) -> Result<&str, Failure> {
    let valid = value.strip_prefix("refs/").is_some_and(|rest| {
        ref_syntax(rest)
            && short_name(rest).len() <= NAME_MAX
            && rest.split('/').all(|part| part.len() <= NAME_MAX)
    }) && value.split('/').all(|part| !part.starts_with('.'));
    if valid {
        Ok(value)
    } else {
        Err(invalid("ref is not a full ref name under refs/"))
    }
}

/// The name a ref under `refs/` gives below its namespace: `heads/<name>`, `tags/<name>` or `remotes/<remote>/<name>`;
/// any other ref is its own name.
fn short_name(rest: &str) -> &str {
    rest.strip_prefix("heads/")
        .or_else(|| rest.strip_prefix("tags/"))
        .or_else(|| {
            rest.strip_prefix("remotes/")
                .and_then(|remote| remote.split_once('/'))
                .map(|(_, name)| name)
        })
        .unwrap_or(rest)
}

/// A branch name Git accepts that cannot read as an option or leave `refs/heads`.
pub(crate) fn branch_name(branch: &str) -> bool {
    branch.len() <= NAME_MAX && ref_syntax(branch)
}

/// Git's ref name rules for a name of any length, which cannot read as an option.
fn ref_syntax(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with(['-', '/', '.'])
        && !branch.ends_with(['/', '.'])
        && !Path::new(branch)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("lock"))
        && !branch.contains("..")
        && !branch.contains("//")
        && !branch.contains("/.")
        && !branch.contains(".lock/")
        && !branch.contains("@{")
        && branch != "@"
        && !branch
            .bytes()
            .any(|byte| byte.is_ascii_control() || b" ~^:?*[\\".contains(&byte))
}

/// A branch given by its short name.
pub(crate) fn branch(value: &str) -> Result<&str, Failure> {
    if branch_name(value) {
        Ok(value)
    } else {
        Err(invalid("branch is not a branch name"))
    }
}

/// A full object id: 40 (SHA-1) or 64 (SHA-256) lowercase hex digits, never the null id.
pub(crate) fn commit(value: &str) -> Result<&str, Failure> {
    if matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && value.bytes().any(|byte| byte != b'0')
    {
        Ok(value)
    } else {
        Err(invalid("commit is not a full, non-null object id"))
    }
}

/// The object a full ref names, or `None` when the repository has no such ref. A symbolic ref refuses
/// (`git.ref_symbolic`): no primitive acts on, or answers for, the ref it points to. Any other error fails with `code`.
pub(crate) fn resolve(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    reference: &str,
) -> Result<Option<String>, Failure> {
    let symbolic = system.git(
        LOCAL_SECONDS,
        at,
        &["symbolic-ref", "--quiet", "--", reference],
    )?;
    match symbolic.code {
        Some(0) => {
            return Err(Failure::new(
                "git.ref_symbolic",
                format!("{reference} is a symbolic ref"),
            ))
        }
        Some(1) => {}
        _ => {
            return Err(Failure::new(
                code,
                format!("symbolic-ref: {}", symbolic.stderr.trim()),
            ))
        }
    }
    let ran = system.git(
        LOCAL_SECONDS,
        at,
        &["show-ref", "--verify", "--hash", "--", reference],
    )?;
    match ran.code {
        Some(0) => Ok(Some(String::from_utf8_lossy(&ran.stdout).trim().to_owned())),
        Some(1 | 128) if ran.stderr.contains("not a valid ref") => Ok(None),
        _ => Err(Failure::new(
            code,
            format!("show-ref: {}", ran.stderr.trim()),
        )),
    }
}

/// What a named folder must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A work tree's top folder.
    WorkTree,
    /// A bare repository, or a work tree whose `.git` is the repository.
    Repository,
    /// A bare repository, or the top of any work tree of one, a linked work tree's root included: what the actions this
    /// family added later read, which no older contract binds.
    Root,
}

/// Configuration a repository may not hold, by lowercase key prefix and suffix: each can redirect a transport, start a
/// program, or make a read write. Git applies the repository's own value where no fixed `-c` covers every name (a
/// `protocol.<name>.allow`, a `url.<base>.insteadOf`, a filter or merge driver), so such a repository is refused instead.
/// The four keys of [`OVERRIDDEN`] alone are let through.
const REFUSED: [(&str, &str); 22] = [
    ("url.", ".insteadof"),
    ("url.", ".pushinsteadof"),
    ("protocol.", ""),
    ("credential.", ""),
    ("http.", ""),
    ("filter.", ""),
    ("merge.", ".driver"),
    ("diff.", ".command"),
    ("diff.", ".textconv"),
    ("diff.external", ""),
    ("remote.", ".uploadpack"),
    ("remote.", ".receivepack"),
    ("remote.", ".proxy"),
    ("core.fsmonitor", ""),
    ("core.hookspath", ""),
    ("core.sshcommand", ""),
    ("core.askpass", ""),
    ("core.gitproxy", ""),
    ("core.worktree", ""),
    ("include", ""),
    ("uploadpack.", ""),
    // A bundle list, which a fetch downloads before it asks the remote and which no protocol setting covers.
    ("bundle.", ""),
];

/// Keys a repository may set, matched exactly once lowercased: a [`FIXED`] setting of the same key overrides each on every
/// call, and Git takes the command line's value last, so the repository's value never takes effect (feature
/// `git.at_overridden_keys`). Any longer name under the same prefix, such as `core.fsmonitorhookversion`, stays refused.
const OVERRIDDEN: [&str; 4] = [
    "core.hookspath",
    "core.fsmonitor",
    "core.sshcommand",
    "core.askpass",
];

/// Keys a repository may not hold, matched exactly once lowercased: a fetch downloads `fetch.bundleuri` whatever the
/// protocol settings say, `promisor.acceptfromserver` lets a server add promisor remotes, and
/// `core.alternaterefscommand` runs a program.
const REFUSED_EXACT: [&str; 3] = [
    "fetch.bundleuri",
    "promisor.acceptfromserver",
    "core.alternaterefscommand",
];

/// The repository's own top folder: the named path must be the work tree (or the bare repository) itself, and its own
/// configuration must hold no refused key. On the Node the folder is compared first and the configuration second, as
/// before `at` existed. Inside an instance the configuration is read before any other Git call, so no refused key ever
/// takes effect there (the guest's work tree and Git folder are then compared as exact bytes).
pub(crate) fn require_repository(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    kind: Kind,
) -> Result<(), Failure> {
    identified(system, code, at, kind).map(drop)
}

/// What the identity check of a repository inside an instance already read, so the read asks Git for it no second time.
#[derive(Debug, Default)]
pub(crate) struct Identity {
    /// The Git folder as `rev-parse --absolute-git-dir` prints it, its line terminator dropped: read for [`Kind::WorkTree`].
    pub(crate) git_dir: Option<PathBuf>,
}

/// [`require_repository`], answering what an instance's identity check read on the way. On the Node it reads nothing more.
pub(crate) fn identified(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    kind: Kind,
) -> Result<Identity, Failure> {
    if system.in_guest() {
        refuse_configuration(system, code, at)?;
        return guest_identity(system, code, at, kind);
    }
    let work_tree = kind == Kind::WorkTree;
    let flag = if work_tree {
        "--show-toplevel"
    } else {
        "--absolute-git-dir"
    };
    let top = PathBuf::from(system.text(code, at, &["rev-parse", flag])?.trim());
    let named = std::fs::canonicalize(at).map_err(|error| Failure::new(code, error.to_string()))?;
    let bare = !work_tree
        && system
            .text(code, at, &["rev-parse", "--is-bare-repository"])?
            .trim()
            == "true";
    let held = if work_tree || bare {
        top == named
    } else if kind == Kind::Root {
        Path::new(
            system
                .text(code, at, &["rev-parse", "--show-toplevel"])?
                .trim(),
        ) == named
    } else {
        top == named.join(".git")
    };
    if !held {
        return Err(Failure::new(
            code,
            format!("{} is not a repository's own folder", at.display()),
        ));
    }
    refuse_configuration(system, code, at)?;
    Ok(Identity::default())
}

/// The identity check of [`require_repository`] inside an instance: the guest's Git resolves the path, which is compared as
/// the exact bytes Git printed, its line terminator dropped. A work tree and a root take one `rev-parse` that asks every
/// flag at once; an answer of any other shape is asked again flag by flag, as [`guest_identity_apart`] does.
fn guest_identity(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    kind: Kind,
) -> Result<Identity, Failure> {
    let named = at.as_os_str().as_encoded_bytes();
    let not_own = || {
        Failure::new(
            code,
            format!("{} is not a repository's own folder", at.display()),
        )
    };
    match kind {
        Kind::WorkTree => {
            // Git prints each path on a line of its own. Only an answer of exactly two lines is read: then neither path
            // holds a line break, and each is complete. A path with one, such as a folder reached through a link whose name
            // holds a line break, is asked again flag by flag, where the complete top folder is compared and refuses.
            let printed = system.bytes(
                code,
                at,
                &["rev-parse", "--show-toplevel", "--absolute-git-dir"],
            )?;
            let lines: Vec<&[u8]> = printed
                .strip_suffix(b"\n")
                .unwrap_or_default()
                .split(|byte| *byte == b'\n')
                .collect();
            let [top, git_dir] = lines.as_slice() else {
                return guest_identity_apart(system, code, at, kind).map(|()| Identity::default());
            };
            if *top != named {
                return Err(not_own());
            }
            Ok(Identity {
                git_dir: Some(PathBuf::from(
                    <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(git_dir),
                )),
            })
        }
        Kind::Root => {
            // `--show-toplevel` comes last: in a bare repository it alone fails, after the other three printed.
            let ran = system.git(
                LOCAL_SECONDS,
                at,
                &[
                    "rev-parse",
                    "--is-bare-repository",
                    "--show-object-format",
                    "--absolute-git-dir",
                    "--show-toplevel",
                ],
            )?;
            let lines: Vec<&[u8]> = ran
                .stdout
                .strip_suffix(b"\n")
                .unwrap_or_default()
                .split(|byte| *byte == b'\n')
                .collect();
            let top = match (ran.code, lines.as_slice()) {
                (Some(0), [b"false", _, _, top]) => *top,
                (Some(exit), [b"true", _, git_dir]) if exit != 0 => *git_dir,
                _ => {
                    return guest_identity_apart(system, code, at, kind)
                        .map(|()| Identity::default())
                }
            };
            if top != named {
                return Err(not_own());
            }
            Ok(Identity { git_dir: None })
        }
        Kind::Repository => {
            guest_identity_apart(system, code, at, kind).map(|()| Identity::default())
        }
    }
}

/// The identity check inside an instance, one `rev-parse` per flag.
fn guest_identity_apart(
    system: &NodeSystem,
    code: &'static str,
    at: &Path,
    kind: Kind,
) -> Result<(), Failure> {
    let printed = |flag: &str| -> Result<PathBuf, Failure> {
        Ok(line_path(&system.bytes(code, at, &["rev-parse", flag])?))
    };
    let bare = kind != Kind::WorkTree
        && system
            .text(code, at, &["rev-parse", "--is-bare-repository"])?
            .trim()
            == "true";
    let (top, named) = match (kind, bare) {
        (Kind::WorkTree, _) | (Kind::Root, false) => {
            (printed("--show-toplevel")?, at.to_path_buf())
        }
        (_, true) => (printed("--absolute-git-dir")?, at.to_path_buf()),
        (Kind::Repository, false) => (printed("--absolute-git-dir")?, at.join(".git")),
    };
    if top.as_os_str().as_encoded_bytes() != named.as_os_str().as_encoded_bytes() {
        return Err(Failure::new(
            code,
            format!("{} is not a repository's own folder", at.display()),
        ));
    }
    Ok(())
}

/// A path Git printed on one line: only its line terminator is dropped, every other byte is kept.
pub(crate) fn line_path(printed: &[u8]) -> PathBuf {
    let printed = printed.strip_suffix(b"\n").unwrap_or(printed);
    PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(printed))
}

/// Refuses (`git.repository_refused`) a repository whose own configuration sets a refused key, on the Node and inside an
/// instance alike: inside one the repository's configuration could otherwise rewrite a URL to `ext::`, start a filter or
/// a diff program, or redirect a transport, as the order's user.
fn refuse_configuration(system: &NodeSystem, code: &'static str, at: &Path) -> Result<(), Failure> {
    let listed = system.bytes(
        code,
        at,
        &["config", "--list", "--null", "--show-scope", "--includes"],
    )?;
    let mut fields = listed.split(|byte| *byte == 0);
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        if scope == b"command" {
            continue;
        }
        let key = entry
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let key = String::from_utf8_lossy(&key);
        if OVERRIDDEN.contains(&key.as_ref()) {
            continue;
        }
        if REFUSED
            .iter()
            .any(|(prefix, suffix)| key.starts_with(prefix) && key.ends_with(suffix))
            || REFUSED_EXACT.contains(&key.as_ref())
            || partial_clone(&key)
        {
            return Err(Failure::new(
                "git.repository_refused",
                format!("the repository's configuration sets {key}"),
            ));
        }
    }
    Ok(())
}

/// Whether a lowercased key makes the repository a partial clone, which fetches missing objects from its promisor remote
/// during a checkout or a read: exactly `extensions.partialclone`, or `remote.<name>.promisor` or
/// `remote.<name>.partialclonefilter` with a non-empty remote name, which may hold dots. A key that only looks alike, such as
/// `extensions.partialclonebackup` or `remote.promisor`, is no partial clone.
fn partial_clone(key: &str) -> bool {
    if key == "extensions.partialclone" {
        return true;
    }
    // A remote's name may itself hold dots: `remote.a.b.promisor` names the remote `a.b`.
    key.strip_prefix("remote.").is_some_and(|rest| {
        [".promisor", ".partialclonefilter"].iter().any(|suffix| {
            rest.strip_suffix(suffix)
                .is_some_and(|name| !name.is_empty())
        })
    })
}

/// Paths a NUL-separated Git listing names, as raw bytes; a trailing `/` (a folder Git collapsed) is kept.
pub(crate) fn entries(listing: &[u8]) -> impl Iterator<Item = &[u8]> {
    listing
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
}

/// The branch `HEAD` names itself, one level only: `HEAD` that names a symbolic branch refuses (`git.ref_symbolic`), so no
/// primitive acts on or certifies the branch an alias points to. `None` when `HEAD` is detached.
pub(crate) fn head_branch(
    system: &NodeSystem,
    code: &'static str,
    tree: &Path,
) -> Result<Option<String>, Failure> {
    head_branch_decoded(system, code, tree, Decoding::Exact)
}

/// How a name Git answers as bytes becomes text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Decoding {
    /// Exactly: a name that is not UTF-8 fails.
    #[default]
    Exact,
    /// As UTF-8 with U+FFFD for each invalid sequence.
    Lossy,
}

/// [`head_branch`]; with [`Decoding::Lossy`], a ref name that is not UTF-8 reads with U+FFFD instead of failing. Such a
/// name is not resolved by its decoded text, which would name another ref: the caller's own listing of `refs/heads/`
/// refuses it when it is symbolic.
pub(crate) fn head_branch_decoded(
    system: &NodeSystem,
    code: &'static str,
    tree: &Path,
    decoding: Decoding,
) -> Result<Option<String>, Failure> {
    let ran = system.git(
        LOCAL_SECONDS,
        tree,
        &["symbolic-ref", "--quiet", "--no-recurse", "HEAD"],
    )?;
    match ran.code {
        Some(0) => {
            let named = match String::from_utf8(ran.stdout) {
                Ok(named) => named,
                Err(raw) if decoding == Decoding::Lossy => {
                    // The raw name cannot be passed to `symbolic-ref --quiet -- <ref>` as text, so the ref is checked by
                    // Git itself: `HEAD` resolved through every level names the same ref only when the one it names is
                    // not symbolic, existing or dangling.
                    let resolved =
                        system.git(LOCAL_SECONDS, tree, &["symbolic-ref", "--quiet", "HEAD"])?;
                    if resolved.code != Some(0) || resolved.stdout != raw.as_bytes() {
                        return Err(Failure::new(
                            "git.ref_symbolic",
                            "HEAD names a symbolic ref",
                        ));
                    }
                    let raw = raw.into_bytes();
                    let raw = raw.strip_suffix(b"\n").unwrap_or(&raw);
                    let branch = raw
                        .strip_prefix(b"refs/heads/")
                        .ok_or_else(|| Failure::new(code, "HEAD names a ref outside refs/heads"))?;
                    return Ok(Some(String::from_utf8_lossy(branch).into_owned()));
                }
                Err(_) => return Err(Failure::new(code, "HEAD names a ref that is not UTF-8")),
            };
            let named = named.trim_end_matches('\n');
            let branch = named
                .strip_prefix("refs/heads/")
                .ok_or_else(|| Failure::new(code, "HEAD names a ref outside refs/heads"))?;
            resolve(system, code, tree, named)?;
            Ok(Some(branch.to_owned()))
        }
        Some(1) => Ok(None),
        _ => Err(Failure::new(
            code,
            format!("symbolic-ref: {}", ran.stderr.trim()),
        )),
    }
}

/// Every folder above a relative path, nearest last.
pub(crate) fn ancestors(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'/')
        .map(move |(at, _)| &path[..at])
}

/// A relative path of a listing below a folder.
pub(crate) fn below(folder: &Path, relative: &[u8]) -> PathBuf {
    folder.join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(relative))
}

/// An exclusive `flock` on a descriptor, released when the guard drops.
///
/// Closing our descriptor alone does not release the lock while a process forked by another thread
/// still shares it before exec, so the guard unlocks explicitly.
#[derive(Debug)]
pub(crate) struct Flock<T: AsRawFd>(T);

impl<T: AsRawFd> Flock<T> {
    /// Takes the lock without waiting.
    pub(crate) fn try_new(held: T) -> std::io::Result<Self> {
        // SAFETY: the live descriptor is owned by `held`, which the guard keeps.
        if unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(held))
    }

    /// Takes the lock, waiting up to `wait` before returning `WouldBlock`.
    pub(crate) fn lock_wait(held: T, wait: Duration) -> std::io::Result<Self> {
        let deadline = Instant::now() + wait;
        loop {
            // SAFETY: the live descriptor is owned by `held`, which the guard keeps.
            if unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self(held));
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::WouldBlock || Instant::now() >= deadline {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl<T: AsRawFd> std::ops::Deref for Flock<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: AsRawFd> Drop for Flock<T> {
    fn drop(&mut self) {
        // SAFETY: the descriptor stays open until the field drops after this call.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}
