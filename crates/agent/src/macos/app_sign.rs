//! `macos.app_sign`: fail-closed macOS `.app` release signing on `mini`.
//!
//! Runs under the root system LaunchDaemon, requires a configured unprivileged `primary_user` who
//! is the active logged-in GUI console user, and drops privileges via `/bin/launchctl asuser <uid>`
//! and `/usr/bin/sudo -n -H -u #<uid> -- /usr/bin/env -i ...` before any untrusted archive
//! handling or signing. Never shells out, never reads private keys, never modifies keychains, and
//! removes its private scratch workspace on every exit path.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, chown};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use orbit_proto::ActionError;
use orbit_proto::macos_signing::{
    AppSignOrder, AppSignReceipt, ApprovedBundle, ApprovedHelper, MAX_ARCHIVE_BYTES,
    MAX_ARCHIVE_ENTRIES, MAX_EXTRACTED_BYTES, OutputObjectRef, SIGNING_HOST, Sha256Hex,
    TRANSFER_TIMEOUT, TRUSTED_TEAM_ID, error_code,
};
use orbit_proto::object;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// Fixed system tool paths on macOS. No `PATH` lookup, no shell, no scripts.
pub(crate) const LAUNCHCTL_PATH: &str = "/bin/launchctl";
pub(crate) const SUDO_PATH: &str = "/usr/bin/sudo";
pub(crate) const ENV_PATH: &str = "/usr/bin/env";
pub(crate) const DITTO_PATH: &str = "/usr/bin/ditto";
pub(crate) const SECURITY_PATH: &str = "/usr/bin/security";
pub(crate) const CODESIGN_PATH: &str = "/usr/bin/codesign";
pub(crate) const PLUTIL_PATH: &str = "/usr/bin/plutil";
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Bounded timeouts for individual fixed system tool invocations.
const QUICK_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const SIGN_TOOL_TIMEOUT: Duration = Duration::from_secs(120);
const ARCHIVE_TOOL_TIMEOUT: Duration = Duration::from_secs(180);
#[cfg_attr(
    not(target_os = "macos"),
    expect(
        dead_code,
        reason = "used by SystemToolRunner on macOS; Linux tests use a fake ToolRunner"
    )
)]
const TOOL_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// World-traversable parent for private `0700` per-order workspaces owned by `primary_user`.
/// Root's `/var/folders/.../T` on macOS is `0700 root:wheel` and unreachable after dropping uid.
#[cfg(target_os = "macos")]
const SCRATCH_PARENT: &str = "/private/tmp";
#[cfg(not(target_os = "macos"))]
const SCRATCH_PARENT: &str = "/tmp";

/// Serialize signing orders on `mini` to avoid concurrent keychain/codesign contention.
static SIGNING_LOCK: Mutex<()> = Mutex::new(());

/// Configured unprivileged signing user on `mini`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SigningUser {
    pub(crate) name: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) home: PathBuf,
}

/// Host identity and session state inspected before touching object storage or host tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostState {
    pub(crate) node: String,
    pub(crate) is_macos: bool,
    pub(crate) effective_uid: u32,
    pub(crate) console_uid: Option<u32>,
    pub(crate) primary_user: Option<SigningUser>,
    pub(crate) chown_scratch: bool,
}

/// How system tools must execute for the authorized `primary_user`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrivilegeMode {
    /// Agent runs as root under system launchd; must enter GUI context and drop to `primary_user`.
    DropToPrimaryUser,
    /// Agent is already running as the exact unprivileged logged-in `primary_user`.
    AlreadyPrimaryUser,
}

/// Captured result of one fixed system tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutput {
    pub(crate) success: bool,
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Executes one fixed argv vector without a shell, with bounded time and output and null stdin.
pub(crate) trait ToolRunner {
    fn run(&self, argv: &[String], timeout: Duration) -> Result<ToolOutput, String>;
}

/// Real bounded command runner backed by `orbit_command::BoundedCommand`.
#[cfg_attr(
    not(target_os = "macos"),
    expect(
        dead_code,
        reason = "used by the macOS agent binary; Linux compiles this module for offline tests"
    )
)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SystemToolRunner;

impl ToolRunner for SystemToolRunner {
    fn run(&self, argv: &[String], timeout: Duration) -> Result<ToolOutput, String> {
        let mut cmd =
            orbit_command::BoundedCommand::from_argv(argv, timeout).ok_or("empty tool command")?;
        cmd.output_limit(TOOL_OUTPUT_LIMIT)
            .on_overflow(orbit_command::Overflow::Kill);
        match cmd.run() {
            Ok(out) => Ok(ToolOutput {
                success: out.success(),
                code: out.code(),
                stdout: out.stdout_lossy(),
                stderr: out.stderr_lossy(),
            }),
            Err(orbit_command::Error::TimedOut(_)) => {
                Err(format!("command timed out after {}s", timeout.as_secs()))
            }
            Err(err) => Err(err.to_string()),
        }
    }
}

/// Shared NATS JetStream object channels for `macos.app_sign` (in-bucket read, out-bucket write).
pub(crate) trait ObjectChannel {
    /// Returns the out-bucket name (`<prefix>-out-<node>`) reported in the receipt.
    fn out_bucket(&self) -> String;

    /// Streams `object` from `<prefix>-in-<node>` into `dest`, capping at `limit` bytes, returning
    /// `(bytes_written, sha256_hex)`.
    fn download(&self, object: &str, dest: &Path, limit: u64) -> Result<(u64, String), String>;

    /// Streams `src` into `<prefix>-out-<node>` under `object`, capping at `limit` bytes, returning
    /// `(bytes_written, sha256_hex)`.
    fn upload(&self, object: &str, src: &Path, limit: u64) -> Result<(u64, String), String>;
}

/// Synchronous file adapter for `orbit_proto::object::write` without requiring `tokio`'s `fs` feature.
#[cfg_attr(
    not(target_os = "macos"),
    expect(
        dead_code,
        reason = "used by JetStreamObjectChannel on macOS; Linux tests use a fake ObjectChannel"
    )
)]
struct SyncFileReader(File);

impl tokio::io::AsyncRead for SyncFileReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut TaskContext<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let slice = buf.initialize_unfilled();
        match self.0.read(slice) {
            Ok(n) => {
                buf.advance(n);
                Poll::Ready(Ok(()))
            }
            Err(err) => Poll::Ready(Err(err)),
        }
    }
}

/// Real JetStream object channel bridging the blocking order thread to NATS in/out buckets.
#[cfg_attr(
    not(target_os = "macos"),
    expect(
        dead_code,
        reason = "used by the macOS agent order consumer; Linux tests use a fake ObjectChannel"
    )
)]
pub(crate) struct JetStreamObjectChannel {
    pub(crate) client: async_nats::Client,
    pub(crate) runtime: tokio::runtime::Handle,
    pub(crate) prefix: String,
    pub(crate) node: String,
}

impl ObjectChannel for JetStreamObjectChannel {
    fn out_bucket(&self) -> String {
        object::out_bucket(&self.prefix, &self.node)
    }

    fn download(&self, name: &str, dest: &Path, limit: u64) -> Result<(u64, String), String> {
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dest)
            .map_err(|err| format!("create input archive file: {err}"))?;
        let mut reader = object::Reader::new(self.client.clone(), &self.prefix, &self.node, name);
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        self.runtime.block_on(async {
            tokio::time::timeout(TRANSFER_TIMEOUT, async {
                while let Some(chunk) = reader.next().await.map_err(|err| err.to_string())? {
                    total = total
                        .checked_add(chunk.len() as u64)
                        .ok_or_else(|| "input archive size overflow".to_owned())?;
                    if total > limit {
                        return Err(format!("input archive exceeded limit of {limit} bytes"));
                    }
                    hasher.update(&chunk);
                    out.write_all(&chunk)
                        .map_err(|err| format!("write input archive: {err}"))?;
                }
                Ok::<(), String>(())
            })
            .await
            .map_err(|_| "input archive download timed out".to_owned())?
        })?;
        out.sync_all()
            .map_err(|err| format!("sync input archive: {err}"))?;
        Ok((total, hex_digest(&hasher.finalize())))
    }

    fn upload(&self, name: &str, src: &Path, limit: u64) -> Result<(u64, String), String> {
        let meta =
            fs::symlink_metadata(src).map_err(|err| format!("stat signed archive: {err}"))?;
        if !meta.file_type().is_file() {
            return Err("signed archive is not a regular file".into());
        }
        if meta.len() == 0 || meta.len() > limit {
            return Err(format!(
                "signed archive size {} is outside 1..={limit}",
                meta.len()
            ));
        }
        let file = File::open(src).map_err(|err| format!("open signed archive: {err}"))?;
        let mut reader = SyncFileReader(file);
        let js = async_nats::jetstream::new(self.client.clone());
        let bucket = self.out_bucket();
        let written = self.runtime.block_on(async {
            tokio::time::timeout(
                TRANSFER_TIMEOUT,
                object::write(&js, &bucket, name, &mut reader, limit),
            )
            .await
            .map_err(|_| "signed archive upload timed out".to_owned())?
        })?;
        Ok((written.bytes, written.sha256))
    }
}

/// Private per-order temporary directory tree, always removed on drop.
struct SigningScratch {
    dir: tempfile::TempDir,
    in_zip: PathBuf,
    work_dir: PathBuf,
    out_zip: PathBuf,
    verify_dir: PathBuf,
    tmp_dir: PathBuf,
    owner: Option<(u32, u32)>,
}

impl SigningScratch {
    fn new(owner: Option<(u32, u32)>) -> Result<Self, String> {
        let dir = tempfile::Builder::new()
            .prefix("orbit-sign-")
            .tempdir_in(SCRATCH_PARENT)
            .map_err(|err| format!("create signing workspace: {err}"))?;
        let root = dir.path();
        let in_dir = root.join("in");
        let work_dir = root.join("work");
        let out_dir = root.join("out");
        let verify_dir = root.join("verify");
        let tmp_dir = root.join("tmp");
        for path in [root, &in_dir, &work_dir, &out_dir, &verify_dir, &tmp_dir] {
            if path != root {
                fs::create_dir(path).map_err(|err| format!("create scratch subdir: {err}"))?;
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                .map_err(|err| format!("chmod scratch dir: {err}"))?;
            if let Some((uid, gid)) = owner {
                chown(path, Some(uid), Some(gid))
                    .map_err(|err| format!("chown scratch dir: {err}"))?;
            }
        }
        Ok(Self {
            in_zip: in_dir.join("input.zip"),
            work_dir,
            out_zip: out_dir.join("signed.zip"),
            verify_dir,
            tmp_dir,
            dir,
            owner,
        })
    }

    fn hand_file_to_user(&self, path: &Path) -> Result<(), String> {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("chmod staged archive: {err}"))?;
        if let Some((uid, gid)) = self.owner {
            chown(path, Some(uid), Some(gid))
                .map_err(|err| format!("chown staged archive: {err}"))?;
        }
        Ok(())
    }
}

impl Drop for SigningScratch {
    fn drop(&mut self) {
        // Best-effort ensure directories are writable before TempDir removes them.
        make_tree_removable(self.dir.path());
    }
}

fn make_tree_removable(root: &Path) {
    let Ok(meta) = fs::symlink_metadata(root) else {
        return;
    };
    if meta.file_type().is_dir() {
        let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o700));
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                make_tree_removable(&entry.path());
            }
        }
    }
}

/// Validates host, node identity, configured `primary_user`, and active GUI console session.
pub(crate) fn authorize_host(
    state: &HostState,
) -> Result<(&SigningUser, PrivilegeMode), ActionError> {
    if !state.is_macos {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.app_sign runs on macOS only",
        ));
    }
    if state.node != SIGNING_HOST {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            format!(
                "macos.app_sign is restricted to host {SIGNING_HOST}, refusing node {}",
                state.node
            ),
        ));
    }
    let Some(user) = state.primary_user.as_ref() else {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "configured unprivileged primary_user is required; root signing is refused",
        ));
    };
    if user.uid == 0 || user.name.is_empty() || !user.home.is_absolute() {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "primary_user must resolve to a valid non-root account with an absolute home directory",
        ));
    }
    if state.console_uid != Some(user.uid) {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            format!(
                "configured primary_user {} (uid {}) is not the active logged-in GUI console user (console uid: {:?})",
                user.name, user.uid, state.console_uid
            ),
        ));
    }
    let mode = if state.effective_uid == 0 {
        PrivilegeMode::DropToPrimaryUser
    } else if state.effective_uid == user.uid {
        PrivilegeMode::AlreadyPrimaryUser
    } else {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            format!(
                "agent uid {} does not match root or configured primary_user uid {}",
                state.effective_uid, user.uid
            ),
        ));
    };
    Ok((user, mode))
}

/// Builds the fixed, shell-free argv for invoking one macOS system tool as `primary_user` with a
/// sealed environment inside the active GUI session.
pub(crate) fn build_tool_argv(
    mode: PrivilegeMode,
    user: &SigningUser,
    tmp_dir: &Path,
    tool: &str,
    args: &[&str],
) -> Vec<String> {
    let mut argv = Vec::with_capacity(args.len() + 20);
    if mode == PrivilegeMode::DropToPrimaryUser {
        argv.extend(
            [
                LAUNCHCTL_PATH,
                "asuser",
                &user.uid.to_string(),
                SUDO_PATH,
                "-n",
                "-H",
                "-u",
                &format!("#{}", user.uid),
                "--",
            ]
            .into_iter()
            .map(str::to_owned),
        );
    }
    argv.extend([
        ENV_PATH.to_owned(),
        "-i".to_owned(),
        format!("HOME={}", user.home.display()),
        format!("USER={}", user.name),
        format!("LOGNAME={}", user.name),
        format!("PATH={SYSTEM_PATH}"),
        "LANG=C".to_owned(),
        "LC_ALL=C".to_owned(),
        format!("TMPDIR={}", tmp_dir.display()),
        tool.to_owned(),
    ]);
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    argv
}

/// Resolved Developer ID Application identity for [`TRUSTED_TEAM_ID`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct SigningIdentity {
    sha1: String,
    label: String,
}

/// Parses `security find-identity -v -p codesigning` output and requires exactly one unambiguous
/// valid `Developer ID Application: ... (9SVJ4SYB9B)` identity.
fn resolve_signing_identity(output: &str) -> Result<SigningIdentity, ActionError> {
    let suffix = format!(" ({TRUSTED_TEAM_ID})");
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        let Some((_, after_idx)) = line.split_once(')') else {
            continue;
        };
        let rest = after_idx.trim_start();
        let Some((hash, after_hash)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let quoted = after_hash.trim();
        // Reject lines with trailing error markers such as `(CSSMERR_TP_CERT_REVOKED)`.
        let Some(label) = quoted.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
            continue;
        };
        if label.contains('"') {
            continue;
        }
        let Some(subject) = label.strip_prefix("Developer ID Application: ") else {
            continue;
        };
        let Some(org) = subject.strip_suffix(&suffix) else {
            continue;
        };
        if org.trim().is_empty() {
            continue;
        }
        found.insert(hash.to_ascii_uppercase(), label.to_owned());
    }
    match found.len() {
        0 => Err(ActionError::coded(
            error_code::IDENTITY_UNAVAILABLE,
            format!(
                "no valid Developer ID Application identity for team {TRUSTED_TEAM_ID} in active user session"
            ),
        )),
        1 => {
            let Some((sha1, label)) = found.into_iter().next() else {
                unreachable!("len checked to be 1");
            };
            Ok(SigningIdentity { sha1, label })
        }
        n => Err(ActionError::coded(
            error_code::IDENTITY_UNAVAILABLE,
            format!(
                "found {n} distinct Developer ID Application identities for team {TRUSTED_TEAM_ID}; refusing ambiguous signing"
            ),
        )),
    }
}

/// Checks a ZIP archive's central directory and local headers without extracting any files.
fn inspect_zip_containment(
    path: &Path,
    bundle_name: &str,
    expect_signed: bool,
) -> Result<(), ActionError> {
    let mut file = File::open(path).map_err(|err| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("open zip archive: {err}"),
        )
    })?;
    let file_len = file
        .metadata()
        .map_err(|err| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("stat zip archive: {err}"),
            )
        })?
        .len();
    if !(22..=MAX_ARCHIVE_BYTES).contains(&file_len) {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("zip archive length {file_len} is out of bounds"),
        ));
    }

    // Read the tail up to 65535 + 22 bytes to locate End of Central Directory (EOCD).
    let tail_len = usize::try_from(file_len.min(65_557)).unwrap_or(65_557);
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start)).map_err(|err| {
        ActionError::coded(error_code::ARCHIVE_INVALID, format!("seek zip tail: {err}"))
    })?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail).map_err(|err| {
        ActionError::coded(error_code::ARCHIVE_INVALID, format!("read zip tail: {err}"))
    })?;

    let mut eocd_rel = None;
    for i in (0..=tail.len() - 22).rev() {
        if u32_le(&tail, i) == Some(0x0605_4b50) {
            let comment_len = usize::from(u16_le(&tail, i + 20).unwrap_or(u16::MAX));
            if i + 22 + comment_len == tail.len() {
                eocd_rel = Some(i);
                break;
            }
        }
    }
    let Some(eocd_i) = eocd_rel else {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "not a valid zip archive (missing end of central directory)",
        ));
    };
    let eocd_offset = tail_start + eocd_i as u64;
    let disk_no = u16_le(&tail, eocd_i + 4).unwrap_or(u16::MAX);
    let cd_disk = u16_le(&tail, eocd_i + 6).unwrap_or(u16::MAX);
    let entries_disk = u16_le(&tail, eocd_i + 8).unwrap_or(u16::MAX);
    let entries_total = u16_le(&tail, eocd_i + 10).unwrap_or(u16::MAX);
    let cd_size = u32_le(&tail, eocd_i + 12).unwrap_or(u32::MAX);
    let cd_offset = u32_le(&tail, eocd_i + 16).unwrap_or(u32::MAX);

    if disk_no != 0 || cd_disk != 0 || entries_disk != entries_total {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "multi-disk zip archives are not accepted",
        ));
    }
    if entries_total == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "zip64 archives are not accepted",
        ));
    }
    let entry_count = usize::from(entries_total);
    if entry_count == 0 || entry_count > MAX_ARCHIVE_ENTRIES {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("zip entry count {entry_count} outside 1..={MAX_ARCHIVE_ENTRIES}"),
        ));
    }
    let cd_end = u64::from(cd_offset)
        .checked_add(u64::from(cd_size))
        .ok_or_else(|| {
            ActionError::coded(error_code::ARCHIVE_INVALID, "central directory overflow")
        })?;
    if cd_end > eocd_offset {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "central directory extends past EOCD",
        ));
    }

    let cd_len = usize::try_from(cd_size).map_err(|_| {
        ActionError::coded(error_code::ARCHIVE_INVALID, "central directory too large")
    })?;
    if cd_len > 32 * 1024 * 1024 {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "central directory exceeds 32 MiB cap",
        ));
    }
    file.seek(SeekFrom::Start(u64::from(cd_offset)))
        .map_err(|err| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("seek central directory: {err}"),
            )
        })?;
    let mut cd = vec![0u8; cd_len];
    file.read_exact(&mut cd).map_err(|err| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("read central directory: {err}"),
        )
    })?;

    let mut pos = 0usize;
    let mut total_uncompressed = 0u64;
    let mut seen_lower = BTreeSet::new();
    let mut has_code_resources = false;
    let code_sig_prefix = format!("{bundle_name}/Contents/_CodeSignature");
    let code_resources_path = format!("{code_sig_prefix}/CodeResources");

    for _ in 0..entry_count {
        if pos + 46 > cd.len() || u32_le(&cd, pos) != Some(0x0201_4b50) {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "corrupt zip central directory header",
            ));
        }
        let made_by = u16_le(&cd, pos + 4).unwrap_or(0);
        let flags = u16_le(&cd, pos + 8).unwrap_or(0);
        let method = u16_le(&cd, pos + 10).unwrap_or(u16::MAX);
        let compressed_size = u32_le(&cd, pos + 20).unwrap_or(u32::MAX);
        let uncompressed_size = u32_le(&cd, pos + 24).unwrap_or(u32::MAX);
        let name_len = usize::from(u16_le(&cd, pos + 28).unwrap_or(0));
        let extra_len = usize::from(u16_le(&cd, pos + 30).unwrap_or(0));
        let comment_len = usize::from(u16_le(&cd, pos + 32).unwrap_or(0));
        let external_attr = u32_le(&cd, pos + 38).unwrap_or(0);
        let local_offset = u32_le(&cd, pos + 42).unwrap_or(u32::MAX);

        let name_end = pos + 46 + name_len;
        let next_pos = name_end + extra_len + comment_len;
        if next_pos > cd.len() {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "truncated zip central directory entry",
            ));
        }
        let raw_name = &cd[pos + 46..name_end];
        let name = std::str::from_utf8(raw_name).map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "zip entry path is not valid UTF-8",
            )
        })?;
        pos = next_pos;

        if flags & 0x1 != 0 {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{name}: encrypted zip members are not accepted"),
            ));
        }
        if method != 0 && method != 8 {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{name}: unsupported zip compression method {method}"),
            ));
        }
        if compressed_size == u32::MAX || uncompressed_size == u32::MAX || local_offset == u32::MAX
        {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{name}: zip64 entry fields are not accepted"),
            ));
        }
        if (made_by >> 8) != 3 {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{name}: zip member lacks Unix file mode"),
            ));
        }
        let unix_mode = external_attr >> 16;
        let file_type = unix_mode & 0o170_000;
        let is_dir = match file_type {
            0o100_000 => false,
            0o040_000 => true,
            0o120_000 => {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    format!("{name}: symlink zip members are not accepted"),
                ));
            }
            _ => {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    format!("{name}: unsupported zip member file type 0o{file_type:o}"),
                ));
            }
        };
        let perm = unix_mode & 0o7777;
        if perm & 0o7000 != 0 {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{name}: setuid/setgid/sticky mode 0o{perm:o} is not accepted"),
            ));
        }
        if perm & 0o022 != 0 {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{name}: group/world-writable mode 0o{perm:o} is not accepted"),
            ));
        }
        if !is_dir && (perm & 0o444) != 0o444 {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{name}: file mode 0o{perm:o} is not readable"),
            ));
        }
        if is_dir && uncompressed_size != 0 {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{name}: directory member carries non-zero data"),
            ));
        }
        if !is_dir && name.ends_with('/') {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{name}: regular file member ends with '/'"),
            ));
        }

        let normalized = validate_member_path(name, bundle_name, is_dir)?;
        if !seen_lower.insert(normalized.to_ascii_lowercase()) {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{normalized}: duplicate or case-colliding zip entry"),
            ));
        }

        if !expect_signed
            && (normalized == code_sig_prefix
                || normalized.starts_with(&format!("{code_sig_prefix}/")))
        {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{normalized}: unsigned input must not contain Contents/_CodeSignature"),
            ));
        }
        if !is_dir && normalized == code_resources_path {
            has_code_resources = true;
        }

        total_uncompressed = total_uncompressed
            .checked_add(u64::from(uncompressed_size))
            .ok_or_else(|| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "zip uncompressed size overflow",
                )
            })?;
        if total_uncompressed > MAX_EXTRACTED_BYTES {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("zip uncompressed size exceeds {MAX_EXTRACTED_BYTES} byte limit"),
            ));
        }

        // Cross-check local header matches central directory name to defeat parser differentials.
        verify_local_header(
            &mut file,
            u64::from(local_offset),
            u64::from(cd_offset),
            raw_name,
            name,
        )?;
    }

    if pos != cd.len() {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "trailing bytes in zip central directory",
        ));
    }
    if expect_signed && !has_code_resources {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("signed zip is missing {code_resources_path}"),
        ));
    }
    Ok(())
}

fn verify_local_header(
    file: &mut File,
    local_offset: u64,
    cd_offset: u64,
    expected_name: &[u8],
    display_name: &str,
) -> Result<(), ActionError> {
    if local_offset
        .checked_add(30)
        .is_none_or(|end| end > cd_offset)
    {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{display_name}: local header offset out of bounds"),
        ));
    }
    file.seek(SeekFrom::Start(local_offset)).map_err(|err| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{display_name}: seek local header: {err}"),
        )
    })?;
    let mut header = [0u8; 30];
    file.read_exact(&mut header).map_err(|err| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{display_name}: read local header: {err}"),
        )
    })?;
    if u32_le(&header, 0) != Some(0x0403_4b50) {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{display_name}: invalid zip local file header"),
        ));
    }
    let local_name_len = usize::from(u16_le(&header, 26).unwrap_or(0));
    if local_name_len != expected_name.len()
        || local_offset
            .checked_add(30 + local_name_len as u64)
            .is_none_or(|end| end > cd_offset)
    {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{display_name}: local header name length disagrees with central directory"),
        ));
    }
    let mut local_name = vec![0u8; local_name_len];
    file.read_exact(&mut local_name).map_err(|err| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{display_name}: read local header name: {err}"),
        )
    })?;
    if local_name != expected_name {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{display_name}: local header name disagrees with central directory"),
        ));
    }
    Ok(())
}

fn validate_member_path<'a>(
    raw: &'a str,
    bundle_name: &str,
    is_dir: bool,
) -> Result<&'a str, ActionError> {
    let trimmed = if is_dir {
        raw.strip_suffix('/').unwrap_or(raw)
    } else {
        raw
    };
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.bytes().any(|b| b <= 0x1f || b == 0x7f)
        || (trimmed.len() >= 2
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':')
    {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{raw:?}: unsafe zip member path"),
        ));
    }
    let mut segments = trimmed.split('/');
    let Some(first) = segments.next() else {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{raw:?}: empty zip member path"),
        ));
    };
    if first != bundle_name {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{trimmed}: member sits outside {bundle_name}/"),
        ));
    }
    for segment in std::iter::once(first).chain(segments) {
        if matches!(segment, "" | "." | "..") {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{trimmed}: unsafe path segment"),
            ));
        }
        if segment == "__MACOSX" || segment.starts_with("._") {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{trimmed}: AppleDouble or resource-fork member is not accepted"),
            ));
        }
    }
    Ok(trimmed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File {
        size: u64,
        sha256: String,
        is_macho: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeEntry {
    kind: EntryKind,
    mode: u32,
}

/// Walks an extracted bundle directory using `symlink_metadata` (never following symlinks),
/// enforcing strict containment and returning a deterministic baseline inventory keyed by
/// bundle-relative POSIX path (`Contents/Info.plist`, etc.).
fn scan_extracted_bundle(
    extract_root: &Path,
    bundle_name: &str,
) -> Result<BTreeMap<String, TreeEntry>, ActionError> {
    let mut top_entries = Vec::new();
    for entry in fs::read_dir(extract_root).map_err(|err| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("read extracted directory: {err}"),
        )
    })? {
        let entry = entry.map_err(|err| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("read extracted entry: {err}"),
            )
        })?;
        top_entries.push(entry.file_name());
    }
    if top_entries.len() != 1 || top_entries[0] != bundle_name {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("extracted archive must contain only {bundle_name}, found {top_entries:?}"),
        ));
    }

    let bundle_root = extract_root.join(bundle_name);
    let root_meta = fs::symlink_metadata(&bundle_root).map_err(|err| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("stat {bundle_name}: {err}"),
        )
    })?;
    if !root_meta.file_type().is_dir() {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{bundle_name} is not a real directory"),
        ));
    }
    check_unix_mode(bundle_name, root_meta.permissions().mode(), true)?;

    let mut inventory = BTreeMap::new();
    let mut total_bytes = 0u64;
    walk_bundle_dir(&bundle_root, "", &mut inventory, &mut total_bytes)?;
    Ok(inventory)
}

fn walk_bundle_dir(
    dir: &Path,
    rel_prefix: &str,
    inventory: &mut BTreeMap<String, TreeEntry>,
    total_bytes: &mut u64,
) -> Result<(), ActionError> {
    let mut children: Vec<String> = Vec::new();
    for entry in fs::read_dir(dir).map_err(|err| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("read bundle directory: {err}"),
        )
    })? {
        let entry = entry.map_err(|err| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("read bundle entry: {err}"),
            )
        })?;
        let name = entry.file_name().into_string().map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "bundle contains a non-UTF-8 filename",
            )
        })?;
        children.push(name);
    }
    children.sort();

    for name in children {
        if name == "__MACOSX"
            || name.starts_with("._")
            || name.bytes().any(|b| b <= 0x1f || b == 0x7f)
        {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("disallowed filename {name:?} in extracted bundle"),
            ));
        }
        let rel = if rel_prefix.is_empty() {
            name.clone()
        } else {
            format!("{rel_prefix}/{name}")
        };
        if inventory.len() >= MAX_ARCHIVE_ENTRIES {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("extracted bundle exceeds {MAX_ARCHIVE_ENTRIES} entries"),
            ));
        }
        let path = dir.join(&name);
        let meta = fs::symlink_metadata(&path).map_err(|err| {
            ActionError::coded(error_code::ARCHIVE_INVALID, format!("stat {rel}: {err}"))
        })?;
        let ft = meta.file_type();
        let mode = meta.permissions().mode() & 0o7777;
        if ft.is_symlink() {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{rel}: symlinks are not permitted in bundle"),
            ));
        } else if ft.is_dir() {
            check_unix_mode(&rel, mode, true)?;
            inventory.insert(
                rel.clone(),
                TreeEntry {
                    kind: EntryKind::Dir,
                    mode,
                },
            );
            walk_bundle_dir(&path, &rel, inventory, total_bytes)?;
        } else if ft.is_file() {
            check_unix_mode(&rel, mode, false)?;
            let size = meta.len();
            *total_bytes = total_bytes.checked_add(size).ok_or_else(|| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "extracted bundle size overflow",
                )
            })?;
            if *total_bytes > MAX_EXTRACTED_BYTES {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    format!("extracted bundle exceeds {MAX_EXTRACTED_BYTES} byte limit"),
                ));
            }
            let (sha256, is_macho) = hash_and_inspect_file(&path)?;
            inventory.insert(
                rel,
                TreeEntry {
                    kind: EntryKind::File {
                        size,
                        sha256,
                        is_macho,
                    },
                    mode,
                },
            );
        } else {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{rel}: unsupported special file in bundle"),
            ));
        }
    }
    Ok(())
}

fn check_unix_mode(rel: &str, mode: u32, is_dir: bool) -> Result<(), ActionError> {
    let perm = mode & 0o7777;
    if perm & 0o7000 != 0 {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{rel}: setuid/setgid/sticky mode 0o{perm:o} is refused"),
        ));
    }
    if perm & 0o022 != 0 {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{rel}: group/world-writable mode 0o{perm:o} is refused"),
        ));
    }
    if !is_dir && (perm & 0o444) != 0o444 {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("{rel}: file mode 0o{perm:o} is not readable"),
        ));
    }
    Ok(())
}

/// Computes SHA-256 and detects whether a file starts with a Mach-O or Fat Mach-O header.
fn hash_and_inspect_file(path: &Path) -> Result<(String, bool), ActionError> {
    let mut file = File::open(path).map_err(|err| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("read {}: {err}", path.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut header = [0u8; 8];
    let mut header_len = 0usize;
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("read {}: {err}", path.display()),
            )
        })?;
        if n == 0 {
            break;
        }
        if header_len < header.len() {
            let take = (header.len() - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        hasher.update(&buf[..n]);
    }
    Ok((
        hex_digest(&hasher.finalize()),
        is_macho_header(&header[..header_len]),
    ))
}

fn is_macho_header(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    let magic = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    match magic {
        // MH_MAGIC / MH_CIGAM / MH_MAGIC_64 / MH_CIGAM_64 / FAT_MAGIC_64 / FAT_CIGAM_64
        0xfeed_face | 0xcefa_edfe | 0xfeed_facf | 0xcffa_edfe | 0xcafe_babf | 0xbfba_feca => true,
        // FAT_MAGIC (0xCAFEBABE): distinguish from Java class files via reasonable nfat_arch (1..=32).
        0xcafe_babe if bytes.len() >= 8 => {
            let nfat = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            (1..=32).contains(&nfat)
        }
        0xbeba_feca if bytes.len() >= 8 => {
            let nfat = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
            (1..=32).contains(&nfat)
        }
        _ => false,
    }
}

/// Validates extracted bundle contents against the approved bundle + helper policy.
fn validate_bundle_policy(
    inventory: &BTreeMap<String, TreeEntry>,
    bundle: ApprovedBundle,
    helpers: &[ApprovedHelper],
    info_plist_xml: &str,
    allow_code_signature: bool,
) -> Result<(), ActionError> {
    let plist = parse_top_level_plist_strings(info_plist_xml)?;
    let check_plist = |key: &str, want: &str| -> Result<(), ActionError> {
        match plist.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            actual => Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("Info.plist {key} is {actual:?}, expected {want:?}"),
            )),
        }
    };
    check_plist("CFBundleIdentifier", bundle.bundle_id())?;
    check_plist("CFBundleExecutable", bundle.executable_name())?;
    check_plist("CFBundlePackageType", "APPL")?;

    let mut allowed_executables: BTreeSet<&str> = BTreeSet::new();
    allowed_executables.insert(bundle.main_executable_path());
    for helper in helpers {
        allowed_executables.insert(helper.relative_path());
    }

    for (rel, entry) in inventory {
        if !allow_code_signature
            && (rel == "Contents/_CodeSignature" || rel.starts_with("Contents/_CodeSignature/"))
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("{rel}: pre-existing signature metadata is not allowed in unsigned input"),
            ));
        }

        match &entry.kind {
            EntryKind::Dir => {
                if is_disallowed_nested_bundle_dir(rel) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!("{rel}: nested code bundle outside policy"),
                    ));
                }
            }
            EntryKind::File { is_macho, .. } => {
                let is_exec_mode = (entry.mode & 0o111) != 0;
                let lower = rel.to_ascii_lowercase();
                let is_shared_lib = lower.ends_with(".dylib") || lower.ends_with(".so");
                if allowed_executables.contains(rel.as_str()) {
                    if !*is_macho {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            format!("{rel}: approved executable is not a Mach-O binary"),
                        ));
                    }
                    if (entry.mode & 0o777) != 0o755 {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            format!(
                                "{rel}: approved executable mode is 0o{:o}, expected 0o755",
                                entry.mode & 0o777
                            ),
                        ));
                    }
                } else if *is_macho || is_exec_mode || is_shared_lib {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "{rel}: unexpected executable or native binary outside signing policy"
                        ),
                    ));
                }
            }
        }
    }

    for required in &allowed_executables {
        match inventory.get(*required) {
            Some(TreeEntry {
                kind: EntryKind::File { .. },
                ..
            }) => {}
            _ => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!("{required}: required approved executable is missing from bundle"),
                ));
            }
        }
    }

    Ok(())
}

/// Rejects nested code bundle directories (`.app`, `.xpc`, `.framework`, `.appex`, `.plugin`,
/// `.kext`, `.qlgenerator`, `.mdimporter`). Pure SwiftPM resource `*.bundle` directories inside
/// `Contents/Resources/` are permitted only when they contain no Mach-O or executable files
/// (enforced on every file member above).
fn is_disallowed_nested_bundle_dir(rel: &str) -> bool {
    let last = rel.rsplit('/').next().unwrap_or(rel);
    let lower = last.to_ascii_lowercase();
    const FORBIDDEN_SUFFIXES: &[&str] = &[
        ".app",
        ".xpc",
        ".framework",
        ".appex",
        ".plugin",
        ".kext",
        ".qlgenerator",
        ".mdimporter",
    ];
    if FORBIDDEN_SUFFIXES.iter().any(|ext| lower.ends_with(ext)) {
        return true;
    }
    if lower.ends_with(".bundle") && !rel.starts_with("Contents/Resources/") {
        return true;
    }
    false
}

/// Verifies the re-extracted signed bundle against the pre-sign baseline:
/// - Every baseline entry remains present with identical type and Unix mode.
/// - Every non-executable file is byte-for-byte unchanged (identical SHA-256).
/// - Only allowed executables (main executable + approved helpers) may have changed bytes.
/// - Every newly added entry sits strictly under `Contents/_CodeSignature`, and
///   `Contents/_CodeSignature/CodeResources` is present.
fn verify_signed_tree_diff(
    baseline: &BTreeMap<String, TreeEntry>,
    signed: &BTreeMap<String, TreeEntry>,
    bundle: ApprovedBundle,
    helpers: &[ApprovedHelper],
) -> Result<(), ActionError> {
    let mut allowed_executables: BTreeSet<&str> = BTreeSet::new();
    allowed_executables.insert(bundle.main_executable_path());
    for helper in helpers {
        allowed_executables.insert(helper.relative_path());
    }

    for (rel, before) in baseline {
        let Some(after) = signed.get(rel) else {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{rel}: missing from re-extracted signed bundle"),
            ));
        };
        if after.mode != before.mode {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "{rel}: mode changed from 0o{:o} to 0o{:o}",
                    before.mode, after.mode
                ),
            ));
        }
        match (&before.kind, &after.kind) {
            (EntryKind::Dir, EntryKind::Dir) => {}
            (
                EntryKind::File {
                    sha256: before_sha, ..
                },
                EntryKind::File {
                    sha256: after_sha,
                    is_macho,
                    ..
                },
            ) => {
                if allowed_executables.contains(rel.as_str()) {
                    if !*is_macho {
                        return Err(ActionError::coded(
                            error_code::VERIFY_FAILED,
                            format!("{rel}: signed executable is no longer a valid Mach-O"),
                        ));
                    }
                } else if before_sha != after_sha {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        format!("{rel}: non-executable file changed during signing"),
                    ));
                }
            }
            _ => {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: file type changed during signing"),
                ));
            }
        }
    }

    for rel in signed.keys() {
        if baseline.contains_key(rel) {
            continue;
        }
        if rel != "Contents/_CodeSignature" && !rel.starts_with("Contents/_CodeSignature/") {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{rel}: unexpected file added outside Contents/_CodeSignature"),
            ));
        }
    }

    match signed.get("Contents/_CodeSignature/CodeResources") {
        Some(TreeEntry {
            kind: EntryKind::File { size, .. },
            ..
        }) if *size > 0 => Ok(()),
        _ => Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Contents/_CodeSignature/CodeResources missing or empty in signed bundle",
        )),
    }
}

/// Parses top-level `<key>...</key><string>...</string>` pairs from an XML property list while
/// safely skipping nested `<dict>`/`<array>` values (such as `CFBundleURLTypes`).
fn parse_top_level_plist_strings(xml: &str) -> Result<BTreeMap<String, String>, ActionError> {
    let mut s = xml.trim();
    let Some(plist_start) = s.find("<plist") else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Info.plist is not an XML property list",
        ));
    };
    s = &s[plist_start..];
    let Some(plist_tag_end) = s.find('>') else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "malformed <plist> tag in Info.plist",
        ));
    };
    s = &s[plist_tag_end + 1..];
    let Some(plist_close) = s.rfind("</plist>") else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "missing </plist> closing tag in Info.plist",
        ));
    };
    s = s[..plist_close].trim();

    let mut cursor = 0usize;
    let mut depth = 0usize;
    let mut seen_root_dict = false;
    let mut pending_key: Option<String> = None;
    let mut seen_keys = BTreeSet::new();
    let mut strings = BTreeMap::new();

    while cursor < s.len() {
        let rest = &s[cursor..];
        let trimmed = rest.trim_start();
        cursor += rest.len() - trimmed.len();
        if cursor >= s.len() {
            break;
        }
        if s[cursor..].starts_with("<!--") {
            let Some(end) = s[cursor..].find("-->") else {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "unterminated XML comment in Info.plist",
                ));
            };
            cursor += end + 3;
            continue;
        }
        if !s[cursor..].starts_with('<') {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "unexpected character data in Info.plist",
            ));
        }
        let Some(tag_end_rel) = s[cursor..].find('>') else {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "unterminated XML tag in Info.plist",
            ));
        };
        let tag = &s[cursor + 1..cursor + tag_end_rel].trim();
        cursor += tag_end_rel + 1;

        match *tag {
            "dict" => {
                if depth == 0 {
                    if seen_root_dict {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            "Info.plist has multiple root dicts",
                        ));
                    }
                    seen_root_dict = true;
                } else if depth == 1 {
                    pending_key.take();
                }
                depth += 1;
            }
            "/dict" => {
                if depth == 0 {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unbalanced </dict> in Info.plist",
                    ));
                }
                depth -= 1;
            }
            "array" => {
                if depth == 0 {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "Info.plist root must be a <dict>",
                    ));
                }
                if depth == 1 {
                    pending_key.take();
                }
                depth += 1;
            }
            "/array" => {
                if depth <= 1 {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unbalanced </array> in Info.plist",
                    ));
                }
                depth -= 1;
            }
            "dict/" | "array/" | "true/" | "false/" => {
                if depth == 0 {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "Info.plist root must be a non-empty <dict>",
                    ));
                }
                if depth == 1 {
                    pending_key.take();
                }
            }
            "key" => {
                let (content, next) = read_xml_text_until(s, cursor, "</key>")?;
                cursor = next;
                if depth == 1 {
                    let key = unescape_xml(content)?;
                    if !seen_keys.insert(key.clone()) {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            format!("Info.plist lists duplicate key {key:?}"),
                        ));
                    }
                    pending_key = Some(key);
                }
            }
            "string" => {
                let (content, next) = read_xml_text_until(s, cursor, "</string>")?;
                cursor = next;
                if depth == 1
                    && let Some(key) = pending_key.take()
                {
                    strings.insert(key, unescape_xml(content)?);
                }
            }
            "string/" => {
                if depth == 1
                    && let Some(key) = pending_key.take()
                {
                    strings.insert(key, String::new());
                }
            }
            "integer" | "real" | "data" | "date" => {
                let closing = format!("</{tag}>");
                let (_, next) = read_xml_text_until(s, cursor, &closing)?;
                cursor = next;
                if depth == 1 {
                    pending_key.take();
                }
            }
            other => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!("unexpected XML tag <{other}> in Info.plist"),
                ));
            }
        }
    }

    if !seen_root_dict || depth != 0 {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Info.plist has unbalanced structure",
        ));
    }
    Ok(strings)
}

fn read_xml_text_until<'a>(
    s: &'a str,
    start: usize,
    closing: &str,
) -> Result<(&'a str, usize), ActionError> {
    let Some(rel_end) = s[start..].find(closing) else {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("missing {closing} in Info.plist"),
        ));
    };
    let content = &s[start..start + rel_end];
    if content.contains('<') {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("nested markup inside Info.plist element before {closing}"),
        ));
    }
    Ok((content, start + rel_end + closing.len()))
}

fn unescape_xml(text: &str) -> Result<String, ActionError> {
    if !text.contains('&') {
        return Ok(text.to_owned());
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find('&') {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 1..];
        let Some(semi) = after.find(';') else {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "malformed XML entity in Info.plist",
            ));
        };
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!("unsupported XML entity &{entity}; in Info.plist"),
                ));
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Verifies `codesign -dvv` output for trusted team `9SVJ4SYB9B`, Developer ID Application chain,
/// hardened runtime, secure timestamp, and exact `Identifier`.
fn verify_signature_details(details: &str, expected_identifier: &str) -> Result<(), ActionError> {
    let mut identifiers = Vec::new();
    let mut teams = Vec::new();
    let mut authorities = Vec::new();
    let mut has_runtime = false;
    let mut has_timestamp = false;
    let mut is_adhoc = false;

    for raw in details.lines() {
        let line = raw.trim();
        if let Some(id) = line.strip_prefix("Identifier=") {
            identifiers.push(id);
        } else if let Some(team) = line.strip_prefix("TeamIdentifier=") {
            teams.push(team);
        } else if let Some(auth) = line.strip_prefix("Authority=") {
            authorities.push(auth);
        } else if line == "Signature=adhoc" {
            is_adhoc = true;
        } else if let Some(ts) = line.strip_prefix("Timestamp=")
            && !ts.trim().is_empty()
            && !ts.trim().eq_ignore_ascii_case("none")
        {
            has_timestamp = true;
        }
        if has_hardened_runtime_flag(line) {
            has_runtime = true;
        }
    }

    if is_adhoc {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "signature is ad-hoc; Developer ID Application signature is required",
        ));
    }
    if identifiers.len() != 1 || identifiers[0] != expected_identifier {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("signed Identifier is {identifiers:?}, expected {expected_identifier:?}"),
        ));
    }
    if teams.len() != 1 || teams[0] != TRUSTED_TEAM_ID {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("signed TeamIdentifier is {teams:?}, expected {TRUSTED_TEAM_ID:?}"),
        ));
    }
    if !has_runtime {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "signature does not enable hardened runtime",
        ));
    }
    if !has_timestamp {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "signature does not carry a secure timestamp",
        ));
    }
    let leaf_suffix = format!(" ({TRUSTED_TEAM_ID})");
    let leaf_ok = authorities.first().is_some_and(|leaf| {
        leaf.strip_prefix("Developer ID Application: ")
            .and_then(|rest| rest.strip_suffix(&leaf_suffix))
            .is_some_and(|org| !org.trim().is_empty())
    });
    if authorities.len() != 3
        || !leaf_ok
        || authorities[1] != "Developer ID Certification Authority"
        || authorities[2] != "Apple Root CA"
    {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "unexpected Developer ID authority chain: {}",
                authorities.join(" < ")
            ),
        ));
    }
    Ok(())
}

fn has_hardened_runtime_flag(line: &str) -> bool {
    let Some(idx) = line.find("flags=0x") else {
        return false;
    };
    let rest = &line[idx + "flags=0x".len()..];
    let hex_len = rest.bytes().take_while(u8::is_ascii_hexdigit).count();
    if hex_len == 0 {
        return false;
    }
    let after_hex = &rest[hex_len..];
    let Some(inner) = after_hex
        .strip_prefix('(')
        .and_then(|s| s.split(')').next())
    else {
        return false;
    };
    inner.split(',').any(|flag| flag.trim() == "runtime")
}

/// Canonicalizes a `codesign` designated requirement string (matching `release-lib.mjs`
/// `canonicalRequirement`).
fn canonical_requirement(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut rest = text;
    // Normalize `/* exists */` comments printed by `codesign -d -r-` back to `exists`.
    while let Some(start) = rest.find("/*") {
        normalized.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("*/") {
            let inside = after[..end].trim();
            if inside == "exists" {
                normalized.push_str("exists");
            } else {
                normalized.push_str("/*");
                normalized.push_str(&after[..end]);
                normalized.push_str("*/");
            }
            rest = &after[end + 2..];
        } else {
            normalized.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    normalized.push_str(rest);

    // Strip quotes around plain `[A-Za-z0-9.-]+` tokens.
    let mut unquoted = String::with_capacity(normalized.len());
    let bytes = normalized.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"'
            && let Some(rel_end) = normalized[i + 1..].find('"')
        {
            let token = &normalized[i + 1..i + 1 + rel_end];
            if !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                unquoted.push_str(token);
                i += rel_end + 2;
                continue;
            }
        }
        let Some(ch) = normalized[i..].chars().next() else {
            break;
        };
        unquoted.push(ch);
        i += ch.len_utf8();
    }

    unquoted.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Verifies `codesign -d -r-` output embeds the exact expected designated requirement.
fn verify_designated_requirement(output: &str, expected: &str) -> Result<(), ActionError> {
    let lines: Vec<&str> = output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("designated => "))
        .collect();
    if lines.len() != 1 {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("expected one designated requirement, found {}", lines.len()),
        ));
    }
    if canonical_requirement(lines[0]) != canonical_requirement(expected) {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "embedded designated requirement {:?} does not match expected {:?}",
                lines[0], expected
            ),
        ));
    }
    Ok(())
}

/// Verifies `codesign -d --entitlements - --xml` stdout grants zero entitlements.
fn verify_no_entitlements(stdout: &str) -> Result<(), ActionError> {
    let text = stdout.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Ok(());
    }
    if text.contains("<key>") {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "signed binary carries entitlements outside policy (expected none)",
        ));
    }
    let Some(plist_pos) = text.find("<plist") else {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "entitlements output is not an empty property list",
        ));
    };
    let after_open = &text[plist_pos..];
    let Some(tag_end) = after_open.find('>') else {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "malformed entitlements property list",
        ));
    };
    let Some(close_pos) = after_open.rfind("</plist>") else {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "unclosed entitlements property list",
        ));
    };
    let inner = after_open[tag_end + 1..close_pos].trim();
    let collapsed: String = inner.chars().filter(|c| !c.is_whitespace()).collect();
    if matches!(collapsed.as_str(), "<dict/>" | "<dict></dict>") {
        Ok(())
    } else {
        Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "entitlements property list is not empty",
        ))
    }
}

/// Shared execution context for invoking fixed macOS system tools as `primary_user`.
#[derive(Clone, Copy)]
struct ToolContext<'a> {
    runner: &'a dyn ToolRunner,
    mode: PrivilegeMode,
    user: &'a SigningUser,
    tmp_dir: &'a Path,
}

impl ToolContext<'_> {
    fn run(
        self,
        tool: &str,
        args: &[&str],
        timeout: Duration,
        failure_code: &'static str,
        context: &str,
    ) -> Result<ToolOutput, ActionError> {
        let argv = build_tool_argv(self.mode, self.user, self.tmp_dir, tool, args);
        let out = self
            .runner
            .run(&argv, timeout)
            .map_err(|err| ActionError::coded(failure_code, format!("{context}: {err}")))?;
        if out.success {
            Ok(out)
        } else {
            let code = out
                .code
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            let detail = if out.stderr.trim().is_empty() {
                out.stdout.trim()
            } else {
                out.stderr.trim()
            };
            let msg = if detail.is_empty() {
                format!("{context} exited with status {code}")
            } else {
                format!("{context} exited with status {code}: {detail}")
            };
            Err(ActionError::coded(failure_code, msg))
        }
    }
}

fn verify_signed_target(
    tools: ToolContext<'_>,
    target: &Path,
    expected_identifier: &str,
    expected_requirement: &str,
    deep: bool,
) -> Result<(), ActionError> {
    let target_str = target
        .to_str()
        .ok_or_else(|| ActionError::coded(error_code::VERIFY_FAILED, "target path is not UTF-8"))?;
    let test_req = format!("={expected_requirement}");
    let mut verify_args = vec!["--verify", "--strict"];
    if deep {
        verify_args.push("--deep");
    }
    verify_args.extend(["--verbose=2", "--test-requirement", &test_req, target_str]);
    tools.run(
        CODESIGN_PATH,
        &verify_args,
        SIGN_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        &format!("codesign verify {expected_identifier}"),
    )?;

    let details_out = tools.run(
        CODESIGN_PATH,
        &["-dvv", target_str],
        QUICK_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        &format!("codesign details {expected_identifier}"),
    )?;
    let combined_details = format!("{}\n{}", details_out.stdout, details_out.stderr);
    verify_signature_details(&combined_details, expected_identifier)?;

    let req_out = tools.run(
        CODESIGN_PATH,
        &["-d", "-r-", target_str],
        QUICK_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        &format!("codesign requirements {expected_identifier}"),
    )?;
    let combined_req = format!("{}\n{}", req_out.stdout, req_out.stderr);
    verify_designated_requirement(&combined_req, expected_requirement)?;

    let ent_out = tools.run(
        CODESIGN_PATH,
        &["-d", "--entitlements", "-", "--xml", target_str],
        QUICK_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        &format!("codesign entitlements {expected_identifier}"),
    )?;
    verify_no_entitlements(&ent_out.stdout)?;
    Ok(())
}

/// Executes one sealed `macos.app_sign` order end-to-end and returns its serialized
/// [`AppSignReceipt`].
pub(crate) fn run(
    host: &HostState,
    objects: &dyn ObjectChannel,
    runner: &dyn ToolRunner,
    params: &Value,
) -> Result<Value, ActionError> {
    let order: AppSignOrder = serde_json::from_value(params.clone()).map_err(|err| {
        ActionError::coded(
            error_code::VALIDATION_FAILED,
            format!("invalid macos.app_sign params: {err}"),
        )
    })?;
    order
        .validate()
        .map_err(|err| ActionError::coded(error_code::VALIDATION_FAILED, err))?;

    let (user, mode) = authorize_host(host)?;

    let _lock = SIGNING_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let scratch_owner = (mode == PrivilegeMode::DropToPrimaryUser && host.chown_scratch)
        .then_some((user.uid, user.gid));
    let scratch = SigningScratch::new(scratch_owner)
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
    let tools = ToolContext {
        runner,
        mode,
        user,
        tmp_dir: &scratch.tmp_dir,
    };

    // 1. Prove the active logged-in primary_user session holds an unambiguous Developer ID identity.
    let id_out = tools.run(
        SECURITY_PATH,
        &["find-identity", "-v", "-p", "codesigning"],
        QUICK_TOOL_TIMEOUT,
        error_code::IDENTITY_UNAVAILABLE,
        "security find-identity",
    )?;
    let identity = resolve_signing_identity(&id_out.stdout)?;
    tracing::info!(
        bundle = ?order.bundle,
        identity = %identity.label,
        "resolved Developer ID signing identity"
    );

    // 2. Stream input ZIP from the node's in-bucket and verify immutable size + SHA-256.
    let (downloaded_bytes, downloaded_sha) = objects
        .download(
            order.input.object.as_str(),
            &scratch.in_zip,
            order.input.bytes,
        )
        .map_err(|err| ActionError::coded(error_code::INPUT_UNAVAILABLE, err))?;
    if downloaded_bytes != order.input.bytes || downloaded_sha != order.input.sha256.as_str() {
        return Err(ActionError::coded(
            error_code::INPUT_MISMATCH,
            format!(
                "input archive digest/size mismatch: got {downloaded_bytes} bytes ({downloaded_sha}), expected {} bytes ({})",
                order.input.bytes, order.input.sha256
            ),
        ));
    }
    scratch
        .hand_file_to_user(&scratch.in_zip)
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;

    // 3. Pre-extraction ZIP containment inspection (before invoking ditto).
    let bundle_name = order.bundle.bundle_name();
    inspect_zip_containment(&scratch.in_zip, bundle_name, false)?;

    // 4. Extract untrusted archive with dropped privileges via fixed /usr/bin/ditto.
    let in_zip_str = path_str(&scratch.in_zip, error_code::ARCHIVE_INVALID)?;
    let work_dir_str = path_str(&scratch.work_dir, error_code::ARCHIVE_INVALID)?;
    tools.run(
        DITTO_PATH,
        &[
            "-x",
            "-k",
            "--norsrc",
            "--noextattr",
            "--noacl",
            in_zip_str,
            work_dir_str,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::ARCHIVE_INVALID,
        "ditto extract input zip",
    )?;

    // 5. Inspect extracted bundle tree and enforce approved bundle/helper/executable policy.
    let baseline = scan_extracted_bundle(&scratch.work_dir, bundle_name)?;
    let app_dir = scratch.work_dir.join(bundle_name);
    let plist_path = app_dir.join("Contents/Info.plist");
    if !baseline.contains_key("Contents/Info.plist") {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Contents/Info.plist is missing from bundle",
        ));
    }
    let plist_str = path_str(&plist_path, error_code::POLICY_VIOLATION)?;
    let plist_out = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", plist_str],
        QUICK_TOOL_TIMEOUT,
        error_code::POLICY_VIOLATION,
        "plutil convert Info.plist",
    )?;

    let mut sorted_helpers = order.helpers.clone();
    sorted_helpers.sort();
    validate_bundle_policy(
        &baseline,
        order.bundle,
        &sorted_helpers,
        &plist_out.stdout,
        false,
    )?;

    // 6. Sign permitted nested helpers inside-out first, then sign the outer app bundle.
    for &helper in &sorted_helpers {
        let helper_path = app_dir.join(helper.relative_path());
        let helper_str = path_str(&helper_path, error_code::SIGN_FAILED)?;
        let req_arg = format!("=designated => {}", helper.designated_requirement());
        tools.run(
            CODESIGN_PATH,
            &[
                "--force",
                "--sign",
                &identity.sha1,
                "--options",
                "runtime",
                "--timestamp",
                "--identifier",
                helper.identifier(),
                "--requirements",
                &req_arg,
                helper_str,
            ],
            SIGN_TOOL_TIMEOUT,
            error_code::SIGN_FAILED,
            &format!("codesign helper {}", helper.identifier()),
        )?;
    }

    let app_str = path_str(&app_dir, error_code::SIGN_FAILED)?;
    let bundle_req = order.bundle.designated_requirement();
    let bundle_req_arg = format!("=designated => {bundle_req}");
    tools.run(
        CODESIGN_PATH,
        &[
            "--force",
            "--sign",
            &identity.sha1,
            "--options",
            "runtime",
            "--timestamp",
            "--identifier",
            order.bundle.bundle_id(),
            "--requirements",
            &bundle_req_arg,
            app_str,
        ],
        SIGN_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        &format!("codesign bundle {}", order.bundle.bundle_id()),
    )?;

    // 7. Package final signed bundle into a clean ZIP as primary_user via fixed /usr/bin/ditto.
    let out_zip_str = path_str(&scratch.out_zip, error_code::SIGN_FAILED)?;
    tools.run(
        DITTO_PATH,
        &[
            "-c",
            "-k",
            "--keepParent",
            "--norsrc",
            "--noextattr",
            "--noacl",
            app_str,
            out_zip_str,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "ditto package signed zip",
    )?;

    let (final_bytes, final_sha) = digest_regular_file(&scratch.out_zip, MAX_ARCHIVE_BYTES)
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;

    // 8. Re-extract final ZIP into a fresh verify folder and strictly verify containment, tree
    // diff, and every signature/requirement/entitlement.
    inspect_zip_containment(&scratch.out_zip, bundle_name, true)?;
    let verify_dir_str = path_str(&scratch.verify_dir, error_code::VERIFY_FAILED)?;
    tools.run(
        DITTO_PATH,
        &[
            "-x",
            "-k",
            "--norsrc",
            "--noextattr",
            "--noacl",
            out_zip_str,
            verify_dir_str,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        "ditto re-extract signed zip",
    )?;

    let verified_tree = scan_extracted_bundle(&scratch.verify_dir, bundle_name)
        .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
    let verify_app = scratch.verify_dir.join(bundle_name);
    let verify_plist = verify_app.join("Contents/Info.plist");
    let verify_plist_str = path_str(&verify_plist, error_code::VERIFY_FAILED)?;
    let verify_plist_out = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", verify_plist_str],
        QUICK_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        "plutil convert re-extracted Info.plist",
    )?;
    validate_bundle_policy(
        &verified_tree,
        order.bundle,
        &sorted_helpers,
        &verify_plist_out.stdout,
        true,
    )
    .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
    verify_signed_tree_diff(&baseline, &verified_tree, order.bundle, &sorted_helpers)?;

    for &helper in &sorted_helpers {
        let verify_helper = verify_app.join(helper.relative_path());
        verify_signed_target(
            tools,
            &verify_helper,
            helper.identifier(),
            &helper.designated_requirement(),
            false,
        )?;
    }
    verify_signed_target(
        tools,
        &verify_app,
        order.bundle.bundle_id(),
        &bundle_req,
        true,
    )?;

    // 9. Upload verified signed ZIP to the node's out-bucket and confirm digest stability.
    let (uploaded_bytes, uploaded_sha) = objects
        .upload(
            order.output_object.as_str(),
            &scratch.out_zip,
            MAX_ARCHIVE_BYTES,
        )
        .map_err(|err| ActionError::coded(error_code::OUTPUT_FAILED, err))?;
    if uploaded_bytes != final_bytes || uploaded_sha != final_sha {
        return Err(ActionError::coded(
            error_code::OUTPUT_FAILED,
            "signed archive changed between verification and upload",
        ));
    }

    let sha256 = Sha256Hex::parse(&uploaded_sha).ok_or_else(|| {
        ActionError::coded(error_code::OUTPUT_FAILED, "computed invalid SHA-256 digest")
    })?;
    let receipt = AppSignReceipt {
        bundle: order.bundle,
        bundle_id: order.bundle.bundle_id().to_owned(),
        team_id: TRUSTED_TEAM_ID.to_owned(),
        signed_helpers: sorted_helpers,
        sha256,
        bytes: uploaded_bytes,
        output: OutputObjectRef {
            bucket: objects.out_bucket(),
            object: order.output_object,
        },
    };
    serde_json::to_value(receipt).map_err(|err| {
        ActionError::coded(
            error_code::OUTPUT_FAILED,
            format!("serialize signing receipt: {err}"),
        )
    })
}

fn digest_regular_file(path: &Path, limit: u64) -> Result<(u64, String), String> {
    let meta = fs::symlink_metadata(path).map_err(|err| format!("stat archive: {err}"))?;
    if !meta.file_type().is_file() {
        return Err("signed archive is not a regular file".into());
    }
    if meta.len() == 0 || meta.len() > limit {
        return Err(format!(
            "signed archive size {} is outside 1..={limit}",
            meta.len()
        ));
    }
    let mut file = File::open(path).map_err(|err| format!("open archive: {err}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|err| format!("read archive: {err}"))?;
        if n == 0 {
            break;
        }
        total = total
            .checked_add(n as u64)
            .ok_or_else(|| "archive size overflow".to_owned())?;
        if total > limit {
            return Err(format!("signed archive exceeded {limit} bytes"));
        }
        hasher.update(&buf[..n]);
    }
    Ok((total, hex_digest(&hasher.finalize())))
}

fn path_str<'a>(path: &'a Path, code: &'static str) -> Result<&'a str, ActionError> {
    path.to_str()
        .ok_or_else(|| ActionError::coded(code, "workspace path is not valid UTF-8"))
}

fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn u16_le(buf: &[u8], offset: usize) -> Option<u16> {
    let slice = buf.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let slice = buf.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use orbit_proto::macos_signing::{InputArchive, ObjectKey};
    use serde_json::json;

    use super::*;

    /// Synthetic arm64 thin Mach-O header (little-endian MH_MAGIC_64 + CPU_TYPE_ARM64).
    fn fake_macho(tag: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0xcf, 0xfa, 0xed, 0xfe, 0x0c, 0x00, 0x00, 0x01];
        bytes.extend_from_slice(tag);
        bytes
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        hex_digest(&h.finalize())
    }

    /// Standard IEEE CRC-32 for synthetic stored ZIP fixtures.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    struct ZipFixtureEntry<'a> {
        path: &'a str,
        unix_mode: u32,
        data: &'a [u8],
    }

    /// Builds a valid PKZIP (method 0 stored) archive with Unix file modes.
    fn build_zip(entries: &[ZipFixtureEntry<'_>]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for entry in entries {
            let local_offset = u32::try_from(out.len()).expect("fixture fits u32");
            let name = entry.path.as_bytes();
            let crc = crc32(entry.data);
            let size = u32::try_from(entry.data.len()).expect("entry fits u32");
            let name_len = u16::try_from(name.len()).expect("name fits u16");

            // Local file header
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&0u16.to_le_bytes()); // method = stored
            out.extend_from_slice(&0u16.to_le_bytes()); // mtime
            out.extend_from_slice(&0u16.to_le_bytes()); // mdate
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&name_len.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name);
            out.extend_from_slice(entry.data);

            // Central directory header
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // Unix made_by
            central.extend_from_slice(&20u16.to_le_bytes()); // version needed
            central.extend_from_slice(&0u16.to_le_bytes()); // flags
            central.extend_from_slice(&0u16.to_le_bytes()); // method = stored
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&size.to_le_bytes());
            central.extend_from_slice(&name_len.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // extra len
            central.extend_from_slice(&0u16.to_le_bytes()); // comment len
            central.extend_from_slice(&0u16.to_le_bytes()); // disk start
            central.extend_from_slice(&0u16.to_le_bytes()); // internal attr
            central.extend_from_slice(&(entry.unix_mode << 16).to_le_bytes());
            central.extend_from_slice(&local_offset.to_le_bytes());
            central.extend_from_slice(name);
        }

        let cd_offset = u32::try_from(out.len()).expect("cd offset fits u32");
        let cd_size = u32::try_from(central.len()).expect("cd size fits u32");
        let count = u16::try_from(entries.len()).expect("count fits u16");
        out.extend_from_slice(&central);

        // End of central directory
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    /// Extracts our synthetic stored ZIP into `dest` preserving Unix modes.
    fn extract_stored_zip(zip_path: &Path, dest: &Path) -> Result<(), String> {
        let bytes = fs::read(zip_path).map_err(|e| format!("read zip: {e}"))?;
        let eocd = (0..=bytes.len().saturating_sub(22))
            .rev()
            .find(|&i| u32_le(&bytes, i) == Some(0x0605_4b50))
            .ok_or("no eocd")?;
        let count = usize::from(u16_le(&bytes, eocd + 10).ok_or("count")?);
        let mut pos = usize::try_from(u32_le(&bytes, eocd + 16).ok_or("cd_offset")?).unwrap();
        for _ in 0..count {
            let name_len = usize::from(u16_le(&bytes, pos + 28).ok_or("name_len")?);
            let extra_len = usize::from(u16_le(&bytes, pos + 30).ok_or("extra_len")?);
            let comment_len = usize::from(u16_le(&bytes, pos + 32).ok_or("comment_len")?);
            let size = usize::try_from(u32_le(&bytes, pos + 24).ok_or("size")?).unwrap();
            let external = u32_le(&bytes, pos + 38).ok_or("external")?;
            let local = usize::try_from(u32_le(&bytes, pos + 42).ok_or("local")?).unwrap();
            let name = std::str::from_utf8(&bytes[pos + 46..pos + 46 + name_len])
                .map_err(|e| e.to_string())?;
            pos += 46 + name_len + extra_len + comment_len;

            let unix_mode = external >> 16;
            let file_type = unix_mode & 0o170_000;
            let perm = unix_mode & 0o7777;
            let target = dest.join(name.trim_end_matches('/'));
            if file_type == 0o040_000 {
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                fs::set_permissions(&target, fs::Permissions::from_mode(perm))
                    .map_err(|e| e.to_string())?;
            } else if file_type == 0o100_000 {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let local_name_len = usize::from(u16_le(&bytes, local + 26).ok_or("l_name")?);
                let local_extra_len = usize::from(u16_le(&bytes, local + 28).ok_or("l_extra")?);
                let data_start = local + 30 + local_name_len + local_extra_len;
                fs::write(&target, &bytes[data_start..data_start + size])
                    .map_err(|e| e.to_string())?;
                fs::set_permissions(&target, fs::Permissions::from_mode(perm))
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Packs `app_dir` (with `--keepParent`) into a stored ZIP at `out_zip`.
    fn pack_stored_zip(app_dir: &Path, out_zip: &Path) -> Result<(), String> {
        let top = app_dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("bad app dir")?;
        let mut owned: Vec<(String, u32, Vec<u8>)> = Vec::new();
        fn collect(
            path: &Path,
            rel: &str,
            out: &mut Vec<(String, u32, Vec<u8>)>,
        ) -> Result<(), String> {
            let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
            let mode = meta.permissions().mode() & 0o7777;
            if meta.file_type().is_dir() {
                out.push((format!("{rel}/"), 0o040_000 | mode, Vec::new()));
                let mut entries: Vec<_> = fs::read_dir(path)
                    .map_err(|e| e.to_string())?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| e.to_string())?;
                entries.sort_by_key(|e| e.file_name());
                for entry in entries {
                    let name = entry.file_name().into_string().map_err(|_| "non-utf8")?;
                    collect(&entry.path(), &format!("{rel}/{name}"), out)?;
                }
            } else if meta.file_type().is_file() {
                let data = fs::read(path).map_err(|e| e.to_string())?;
                out.push((rel.to_owned(), 0o100_000 | mode, data));
            }
            Ok(())
        }
        collect(app_dir, top, &mut owned)?;
        let refs: Vec<ZipFixtureEntry<'_>> = owned
            .iter()
            .map(|(p, m, d)| ZipFixtureEntry {
                path: p,
                unix_mode: *m,
                data: d,
            })
            .collect();
        fs::write(out_zip, build_zip(&refs)).map_err(|e| e.to_string())
    }

    fn station_plist(bundle_id: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  <key>CFBundleExecutable</key><string>conn-server</string>
  <key>CFBundleName</key><string>Conn Server</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>1.2.3</string>
  <key>CFBundleVersion</key><string>1.2.3</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>"#
        )
    }

    fn conn_gpui_plist() -> String {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>conn-app</string>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn</string>
  <key>CFBundleName</key><string>Conn GPUI</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleURLTypes</key>
  <array>
    <dict>
      <key>CFBundleURLName</key><string>com.nckrtl.conn</string>
      <key>CFBundleURLSchemes</key>
      <array><string>conn</string></array>
    </dict>
  </array>
</dict>
</plist>"#
            .to_owned()
    }

    fn orbit_plist() -> String {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.hardimpact.orbit</string>
  <key>CFBundleExecutable</key><string>OrbitApp</string>
  <key>CFBundleName</key><string>Orbit</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>"#
            .to_owned()
    }

    fn station_zip() -> Vec<u8> {
        let plist = station_plist("com.nckrtl.conn-server");
        let exe = fake_macho(b"conn-server-bin");
        build_zip(&[
            ZipFixtureEntry {
                path: "Conn Server.app/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/MacOS/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Resources/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Resources/sdk-host/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/MacOS/conn-server",
                unix_mode: 0o100_755,
                data: &exe,
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Resources/AppIcon.icns",
                unix_mode: 0o100_644,
                data: b"icns-data",
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Resources/sdk-host/index.mjs",
                unix_mode: 0o100_644,
                data: b"export default {};\n",
            },
        ])
    }

    fn conn_gpui_zip(include_db_helper: bool) -> Vec<u8> {
        let plist = conn_gpui_plist();
        let app_exe = fake_macho(b"conn-app-bin");
        let browser_exe = fake_macho(b"conn-browser-panel-bin");
        let db_exe = fake_macho(b"conn-database-helper-bin");
        let mut entries = vec![
            ZipFixtureEntry {
                path: "Conn GPUI.app/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn GPUI.app/Contents/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn GPUI.app/Contents/MacOS/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn GPUI.app/Contents/Resources/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn GPUI.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn GPUI.app/Contents/MacOS/conn-app",
                unix_mode: 0o100_755,
                data: &app_exe,
            },
            ZipFixtureEntry {
                path: "Conn GPUI.app/Contents/MacOS/conn-browser-panel",
                unix_mode: 0o100_755,
                data: &browser_exe,
            },
            ZipFixtureEntry {
                path: "Conn GPUI.app/Contents/Resources/Conn.icns",
                unix_mode: 0o100_644,
                data: b"icns",
            },
        ];
        if include_db_helper {
            entries.push(ZipFixtureEntry {
                path: "Conn GPUI.app/Contents/MacOS/conn-database-helper",
                unix_mode: 0o100_755,
                data: &db_exe,
            });
        }
        build_zip(&entries)
    }

    fn orbit_zip() -> Vec<u8> {
        let plist = orbit_plist();
        let app_exe = fake_macho(b"OrbitApp-bin");
        let agent_exe = fake_macho(b"orbit-agent-bin");
        build_zip(&[
            ZipFixtureEntry {
                path: "Orbit.app/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/MacOS/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/Resources/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/Resources/Orbit_DesignKit.bundle/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/Library/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/Library/LaunchDaemons/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/MacOS/OrbitApp",
                unix_mode: 0o100_755,
                data: &app_exe,
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/MacOS/orbit-agent",
                unix_mode: 0o100_755,
                data: &agent_exe,
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/Resources/Orbit_DesignKit.bundle/icon.png",
                unix_mode: 0o100_644,
                data: b"png-bytes",
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/Library/LaunchDaemons/dev.hardimpact.orbit-agent.plist",
                unix_mode: 0o100_644,
                data: b"<plist/>",
            },
        ])
    }

    fn mini_root_host() -> HostState {
        HostState {
            node: SIGNING_HOST.to_owned(),
            is_macos: true,
            effective_uid: 0,
            console_uid: Some(501),
            primary_user: Some(SigningUser {
                name: "nckrtl".to_owned(),
                uid: 501,
                gid: 20,
                home: PathBuf::from("/Users/nckrtl"),
            }),
            chown_scratch: false,
        }
    }

    struct FakeObjects {
        in_bucket: BTreeMap<String, Vec<u8>>,
        out_bucket: RefCell<BTreeMap<String, Vec<u8>>>,
    }

    impl FakeObjects {
        fn with_input(key: &str, bytes: Vec<u8>) -> Self {
            let mut in_bucket = BTreeMap::new();
            in_bucket.insert(key.to_owned(), bytes);
            Self {
                in_bucket,
                out_bucket: RefCell::new(BTreeMap::new()),
            }
        }
    }

    impl ObjectChannel for FakeObjects {
        fn out_bucket(&self) -> String {
            "orbit-out-mini".to_owned()
        }

        fn download(&self, object: &str, dest: &Path, limit: u64) -> Result<(u64, String), String> {
            let data = self
                .in_bucket
                .get(object)
                .ok_or_else(|| format!("missing input object {object}"))?;
            if data.len() as u64 > limit {
                return Err("over limit".to_owned());
            }
            fs::write(dest, data).map_err(|e| e.to_string())?;
            Ok((data.len() as u64, sha256_bytes(data)))
        }

        fn upload(&self, object: &str, src: &Path, limit: u64) -> Result<(u64, String), String> {
            let data = fs::read(src).map_err(|e| e.to_string())?;
            if data.len() as u64 > limit {
                return Err("over limit".to_owned());
            }
            self.out_bucket
                .borrow_mut()
                .insert(object.to_owned(), data.clone());
            Ok((data.len() as u64, sha256_bytes(&data)))
        }
    }

    #[derive(Clone, Default)]
    struct Faults {
        security_output: Option<String>,
        tamper_resource_on_sign: bool,
        drop_extra_exec_on_sign: bool,
        override_details: Option<String>,
        override_requirement: Option<String>,
        override_entitlements: Option<String>,
    }

    struct FakeRunner {
        calls: RefCell<Vec<Vec<String>>>,
        signed_order: RefCell<Vec<(String, String)>>,
        /// Map from target relative filename (or bundle name) to embedded (id, req).
        signed_meta: RefCell<BTreeMap<String, (String, String)>>,
        observed_scratch: RefCell<Option<PathBuf>>,
        faults: Faults,
    }

    impl FakeRunner {
        fn new() -> Self {
            Self::with_faults(Faults::default())
        }

        fn with_faults(faults: Faults) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                signed_order: RefCell::new(Vec::new()),
                signed_meta: RefCell::new(BTreeMap::new()),
                observed_scratch: RefCell::new(None),
                faults,
            }
        }

        fn strip_wrapper<'a>(&self, argv: &'a [String]) -> (&'a str, &'a [String]) {
            let tool_idx = argv
                .iter()
                .position(|a| {
                    matches!(
                        a.as_str(),
                        SECURITY_PATH | DITTO_PATH | PLUTIL_PATH | CODESIGN_PATH
                    )
                })
                .expect("fixed system tool in argv");
            for arg in &argv[..tool_idx] {
                if let Some(tmp) = arg.strip_prefix("TMPDIR=")
                    && let Some(parent) = Path::new(tmp).parent()
                {
                    *self.observed_scratch.borrow_mut() = Some(parent.to_path_buf());
                }
            }
            (argv[tool_idx].as_str(), &argv[tool_idx + 1..])
        }
    }

    impl ToolRunner for FakeRunner {
        fn run(&self, argv: &[String], _timeout: Duration) -> Result<ToolOutput, String> {
            self.calls.borrow_mut().push(argv.to_vec());
            let (tool, args) = self.strip_wrapper(argv);
            let ok = |stdout: String, stderr: String| {
                Ok(ToolOutput {
                    success: true,
                    code: Some(0),
                    stdout,
                    stderr,
                })
            };
            match tool {
                SECURITY_PATH => {
                    let stdout = self.faults.security_output.clone().unwrap_or_else(|| {
                        "  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Developer ID Application: Nick Retel (9SVJ4SYB9B)\"\n     1 valid identities found\n".to_owned()
                    });
                    ok(stdout, String::new())
                }
                DITTO_PATH => {
                    if args.first().map(String::as_str) == Some("-x") {
                        let zip = Path::new(&args[args.len() - 2]);
                        let dest = Path::new(&args[args.len() - 1]);
                        extract_stored_zip(zip, dest)?;
                        ok(String::new(), String::new())
                    } else if args.first().map(String::as_str) == Some("-c") {
                        let src = Path::new(&args[args.len() - 2]);
                        let out = Path::new(&args[args.len() - 1]);
                        pack_stored_zip(src, out)?;
                        ok(String::new(), String::new())
                    } else {
                        Err(format!("unexpected ditto args: {args:?}"))
                    }
                }
                PLUTIL_PATH => {
                    let plist = Path::new(args.last().expect("plist path"));
                    let xml = fs::read_to_string(plist).map_err(|e| e.to_string())?;
                    ok(xml, String::new())
                }
                CODESIGN_PATH => {
                    if args.first().map(String::as_str) == Some("--force") {
                        let target = Path::new(args.last().expect("target"));
                        let id_pos = args.iter().position(|a| a == "--identifier").expect("id");
                        let id = args[id_pos + 1].clone();
                        let req_pos = args
                            .iter()
                            .position(|a| a == "--requirements")
                            .expect("req");
                        let req = args[req_pos + 1]
                            .strip_prefix("=designated => ")
                            .expect("=designated =>")
                            .to_owned();
                        let key = target
                            .file_name()
                            .and_then(|n| n.to_str())
                            .expect("name")
                            .to_owned();
                        self.signed_order
                            .borrow_mut()
                            .push((key.clone(), id.clone()));
                        self.signed_meta.borrow_mut().insert(key, (id, req));

                        if target.is_dir() {
                            // Simulate signing main executable & creating _CodeSignature/CodeResources.
                            let sig_dir = target.join("Contents/_CodeSignature");
                            fs::create_dir_all(&sig_dir).map_err(|e| e.to_string())?;
                            fs::set_permissions(&sig_dir, fs::Permissions::from_mode(0o755))
                                .map_err(|e| e.to_string())?;
                            let cr = sig_dir.join("CodeResources");
                            fs::write(&cr, b"<plist><dict/></plist>").map_err(|e| e.to_string())?;
                            fs::set_permissions(&cr, fs::Permissions::from_mode(0o644))
                                .map_err(|e| e.to_string())?;
                            // Append simulated signature bytes to main executable.
                            let macos_dir = target.join("Contents/MacOS");
                            for entry in fs::read_dir(&macos_dir).map_err(|e| e.to_string())? {
                                let p = entry.map_err(|e| e.to_string())?.path();
                                let mut data = fs::read(&p).map_err(|e| e.to_string())?;
                                data.extend_from_slice(b"SIG");
                                fs::write(&p, data).map_err(|e| e.to_string())?;
                            }
                            if self.faults.tamper_resource_on_sign {
                                fs::write(
                                    target.join("Contents/Resources/AppIcon.icns"),
                                    b"tampered!",
                                )
                                .map_err(|e| e.to_string())?;
                            }
                            if self.faults.drop_extra_exec_on_sign {
                                let rogue = target.join("Contents/MacOS/rogue");
                                fs::write(&rogue, fake_macho(b"rogue"))
                                    .map_err(|e| e.to_string())?;
                                fs::set_permissions(&rogue, fs::Permissions::from_mode(0o755))
                                    .map_err(|e| e.to_string())?;
                            }
                        } else {
                            let mut data = fs::read(target).map_err(|e| e.to_string())?;
                            data.extend_from_slice(b"HSIG");
                            fs::write(target, data).map_err(|e| e.to_string())?;
                        }
                        ok(String::new(), String::new())
                    } else if args.first().map(String::as_str) == Some("--verify") {
                        let target = Path::new(args.last().expect("target"));
                        assert!(target.exists(), "verify target must exist on disk");
                        ok(String::new(), String::new())
                    } else if args.first().map(String::as_str) == Some("-dvv") {
                        let target = Path::new(args.last().expect("target"));
                        let key = target.file_name().and_then(|n| n.to_str()).unwrap();
                        let (id, _) = self
                            .signed_meta
                            .borrow()
                            .get(key)
                            .cloned()
                            .unwrap_or_else(|| ("unknown".into(), String::new()));
                        let details = self.faults.override_details.clone().unwrap_or_else(|| {
                            format!(
                                "Executable={}\nIdentifier={id}\nCodeDirectory v=20500 size=100 flags=0x10000(runtime) hashes=1\nAuthority=Developer ID Application: Nick Retel (9SVJ4SYB9B)\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTimestamp=Dec 15, 2026 at 12:00:00 PM\nTeamIdentifier=9SVJ4SYB9B\n",
                                target.display()
                            )
                        });
                        // Real macOS codesign -dvv prints to stderr.
                        ok(String::new(), details)
                    } else if args.first().map(String::as_str) == Some("-d")
                        && args.get(1).map(String::as_str) == Some("-r-")
                    {
                        let target = Path::new(args.last().expect("target"));
                        let key = target.file_name().and_then(|n| n.to_str()).unwrap();
                        let (_, req) = self
                            .signed_meta
                            .borrow()
                            .get(key)
                            .cloned()
                            .unwrap_or_default();
                        let printed =
                            self.faults.override_requirement.clone().unwrap_or_else(|| {
                                let with_comments = req.replace("exists", "/* exists */");
                                format!("designated => {with_comments}\n")
                            });
                        ok(printed, format!("Executable={}\n", target.display()))
                    } else if args.first().map(String::as_str) == Some("-d")
                        && args.get(1).map(String::as_str) == Some("--entitlements")
                    {
                        let stdout = self
                            .faults
                            .override_entitlements
                            .clone()
                            .unwrap_or_else(|| {
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict/></plist>\n".to_owned()
                            });
                        ok(stdout, "Executable=/ignored/stderr\n".to_owned())
                    } else {
                        Err(format!("unexpected codesign args: {args:?}"))
                    }
                }
                other => Err(format!("unexpected tool {other}")),
            }
        }
    }

    fn order_json(bundle: ApprovedBundle, helpers: Vec<ApprovedHelper>, zip_bytes: &[u8]) -> Value {
        let order = AppSignOrder {
            bundle,
            helpers,
            expected_bundle_id: bundle.bundle_id().to_owned(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000001").unwrap(),
                sha256: Sha256Hex::parse(&sha256_bytes(zip_bytes)).unwrap(),
                bytes: zip_bytes.len() as u64,
            },
            output_object: ObjectKey::parse("sign-out-0000001").unwrap(),
        };
        serde_json::to_value(order).unwrap()
    }

    #[test]
    fn signs_station_and_verifies_reextracted_package_and_receipt() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, Vec::new(), &zip);
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::new();

        let out = run(&mini_root_host(), &objects, &runner, &params).expect("station signed");
        let receipt: AppSignReceipt = serde_json::from_value(out).expect("receipt");

        assert_eq!(receipt.bundle, ApprovedBundle::Station);
        assert_eq!(receipt.bundle_id, "com.nckrtl.conn-server");
        assert_eq!(receipt.team_id, TRUSTED_TEAM_ID);
        assert!(receipt.signed_helpers.is_empty());
        assert_eq!(receipt.output.bucket, "orbit-out-mini");
        assert_eq!(receipt.output.object.as_str(), "sign-out-0000001");

        let uploaded = objects.out_bucket.borrow();
        let final_zip = uploaded.get("sign-out-0000001").expect("uploaded zip");
        assert_eq!(receipt.bytes, final_zip.len() as u64);
        assert_eq!(receipt.sha256.as_str(), sha256_bytes(final_zip));

        // Every tool call dropped privileges into uid 501 GUI context with sealed env and no shell.
        let calls = runner.calls.borrow();
        assert!(!calls.is_empty());
        for argv in calls.iter() {
            assert_eq!(
                &argv[..11],
                [
                    LAUNCHCTL_PATH,
                    "asuser",
                    "501",
                    SUDO_PATH,
                    "-n",
                    "-H",
                    "-u",
                    "#501",
                    "--",
                    ENV_PATH,
                    "-i"
                ],
                "missing privilege drop / sealed env: {argv:?}"
            );
            assert!(
                !argv
                    .iter()
                    .any(|a| a.ends_with("/sh") || a.ends_with("/bash")),
                "must never invoke a shell: {argv:?}"
            );
        }

        // Verify exact Station designated requirement was embedded and tested.
        let sign_call = calls
            .iter()
            .find(|a| a.contains(&CODESIGN_PATH.to_owned()) && a.contains(&"--force".to_owned()))
            .expect("codesign sign call");
        assert!(sign_call.contains(&"--options".to_owned()));
        assert!(sign_call.contains(&"runtime".to_owned()));
        assert!(sign_call.contains(&"--timestamp".to_owned()));
        assert!(!sign_call.contains(&"--entitlements".to_owned()));
        assert!(!sign_call.contains(&"--deep".to_owned()));
        assert!(sign_call.contains(&format!(
            "=designated => {}",
            ApprovedBundle::Station.designated_requirement()
        )));

        // Verify re-extracted bundle under verify/ was verified.
        let verify_call = calls
            .iter()
            .find(|a| a.contains(&CODESIGN_PATH.to_owned()) && a.contains(&"--verify".to_owned()))
            .expect("codesign verify call");
        assert!(
            verify_call
                .last()
                .unwrap()
                .contains("/verify/Conn Server.app")
        );

        // Temp scratch workspace was cleaned up.
        let scratch = runner.observed_scratch.borrow().clone().expect("scratch");
        assert!(
            !scratch.exists(),
            "temp workspace must be cleaned on success"
        );
    }

    #[test]
    fn signs_conn_gpui_with_helpers_inside_out_and_verifies_all() {
        let zip = conn_gpui_zip(true);
        let params = order_json(
            ApprovedBundle::ConnGpui,
            vec![
                ApprovedHelper::ConnDatabaseHelper,
                ApprovedHelper::ConnBrowserPanel,
            ],
            &zip,
        );
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::new();

        let out = run(&mini_root_host(), &objects, &runner, &params).expect("conn_gpui signed");
        let receipt: AppSignReceipt = serde_json::from_value(out).expect("receipt");
        assert_eq!(receipt.bundle_id, "com.nckrtl.conn");
        assert_eq!(
            receipt.signed_helpers,
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
            ]
        );
        assert_eq!(
            *runner.signed_order.borrow(),
            vec![
                (
                    "conn-browser-panel".to_owned(),
                    "com.nckrtl.conn.browser-panel".to_owned()
                ),
                (
                    "conn-database-helper".to_owned(),
                    "com.nckrtl.conn.database-helper".to_owned()
                ),
                ("Conn GPUI.app".to_owned(), "com.nckrtl.conn".to_owned()),
            ]
        );
    }

    #[test]
    fn signs_orbit_with_agent_helper_inside_out_and_allows_resource_bundle() {
        let zip = orbit_zip();
        let params = order_json(
            ApprovedBundle::Orbit,
            vec![ApprovedHelper::OrbitAgent],
            &zip,
        );
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::new();

        let out = run(&mini_root_host(), &objects, &runner, &params).expect("orbit signed");
        let receipt: AppSignReceipt = serde_json::from_value(out).expect("receipt");
        assert_eq!(receipt.bundle_id, "dev.hardimpact.orbit");
        assert_eq!(receipt.signed_helpers, vec![ApprovedHelper::OrbitAgent]);
        assert_eq!(
            *runner.signed_order.borrow(),
            vec![
                (
                    "orbit-agent".to_owned(),
                    "dev.hardimpact.orbit-agent".to_owned()
                ),
                ("Orbit.app".to_owned(), "dev.hardimpact.orbit".to_owned()),
            ]
        );
    }

    #[test]
    fn refuses_non_mini_host_non_macos_missing_user_and_inactive_console_session() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, Vec::new(), &zip);

        let cases = [
            (
                HostState {
                    is_macos: false,
                    ..mini_root_host()
                },
                error_code::HOST_REFUSED,
            ),
            (
                HostState {
                    node: "nick".to_owned(),
                    ..mini_root_host()
                },
                error_code::HOST_REFUSED,
            ),
            (
                HostState {
                    primary_user: None,
                    ..mini_root_host()
                },
                error_code::SESSION_UNAVAILABLE,
            ),
            (
                HostState {
                    primary_user: Some(SigningUser {
                        name: "root".into(),
                        uid: 0,
                        gid: 0,
                        home: PathBuf::from("/var/root"),
                    }),
                    console_uid: Some(0),
                    ..mini_root_host()
                },
                error_code::SESSION_UNAVAILABLE,
            ),
            (
                HostState {
                    console_uid: None,
                    ..mini_root_host()
                },
                error_code::SESSION_UNAVAILABLE,
            ),
            (
                HostState {
                    console_uid: Some(0),
                    ..mini_root_host()
                },
                error_code::SESSION_UNAVAILABLE,
            ),
            (
                HostState {
                    console_uid: Some(502),
                    ..mini_root_host()
                },
                error_code::SESSION_UNAVAILABLE,
            ),
            (
                HostState {
                    effective_uid: 502,
                    ..mini_root_host()
                },
                error_code::SESSION_UNAVAILABLE,
            ),
        ];

        for (host, want_code) in cases {
            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let runner = FakeRunner::new();
            let err = run(&host, &objects, &runner, &params).expect_err("must refuse");
            assert_eq!(err.code(), want_code, "host={host:?} err={err}");
            assert!(runner.calls.borrow().is_empty(), "no tool may run");
            assert!(objects.out_bucket.borrow().is_empty());
        }
    }

    #[test]
    fn refuses_missing_revoked_or_ambiguous_developer_id_identity() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, Vec::new(), &zip);

        for bad_output in [
            "     0 valid identities found\n",
            "  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Developer ID Application: Other (OTHER12345)\"\n",
            "  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Developer ID Application: Nick Retel (9SVJ4SYB9B)\" (CSSMERR_TP_CERT_REVOKED)\n",
            "  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Developer ID Application: Nick Retel (9SVJ4SYB9B)\"\n  2) BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB \"Developer ID Application: Nick Retel (9SVJ4SYB9B)\"\n",
        ] {
            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let runner = FakeRunner::with_faults(Faults {
                security_output: Some(bad_output.to_owned()),
                ..Faults::default()
            });
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err("refused");
            assert_eq!(err.code(), error_code::IDENTITY_UNAVAILABLE, "{bad_output}");
            assert_eq!(runner.calls.borrow().len(), 1, "must stop before ditto");
            assert!(objects.out_bucket.borrow().is_empty());
        }
    }

    #[test]
    fn refuses_input_digest_and_size_mismatch_before_extraction() {
        let zip = station_zip();
        let mut params = order_json(ApprovedBundle::Station, Vec::new(), &zip);
        params["input"]["sha256"] = json!("f".repeat(64));

        let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
        let runner = FakeRunner::new();
        let err = run(&mini_root_host(), &objects, &runner, &params).expect_err("mismatch");
        assert_eq!(err.code(), error_code::INPUT_MISMATCH);
        assert!(
            !runner
                .calls
                .borrow()
                .iter()
                .any(|c| c.contains(&DITTO_PATH.to_owned())),
            "ditto must not run on mismatched digest"
        );
        assert!(objects.out_bucket.borrow().is_empty());
    }

    #[test]
    fn rejects_unsafe_zip_containment_before_extraction() {
        let plist = station_plist("com.nckrtl.conn-server");
        let exe = fake_macho(b"bin");
        let bad_zips: Vec<(&str, Vec<u8>)> = vec![
            (
                "traversal",
                build_zip(&[ZipFixtureEntry {
                    path: "Conn Server.app/../../etc/passwd",
                    unix_mode: 0o100_644,
                    data: b"x",
                }]),
            ),
            (
                "outside bundle",
                build_zip(&[ZipFixtureEntry {
                    path: "Other.app/Contents/Info.plist",
                    unix_mode: 0o100_644,
                    data: plist.as_bytes(),
                }]),
            ),
            (
                "symlink",
                build_zip(&[ZipFixtureEntry {
                    path: "Conn Server.app/Contents/MacOS/link",
                    unix_mode: 0o120_755,
                    data: b"/etc/passwd",
                }]),
            ),
            (
                "appledouble",
                build_zip(&[ZipFixtureEntry {
                    path: "Conn Server.app/Contents/._Info.plist",
                    unix_mode: 0o100_644,
                    data: b"x",
                }]),
            ),
            (
                "world writable",
                build_zip(&[ZipFixtureEntry {
                    path: "Conn Server.app/Contents/Info.plist",
                    unix_mode: 0o100_666,
                    data: plist.as_bytes(),
                }]),
            ),
            (
                "setuid",
                build_zip(&[ZipFixtureEntry {
                    path: "Conn Server.app/Contents/MacOS/conn-server",
                    unix_mode: 0o104_755,
                    data: &exe,
                }]),
            ),
            (
                "case collision",
                build_zip(&[
                    ZipFixtureEntry {
                        path: "Conn Server.app/Contents/Resources/a.txt",
                        unix_mode: 0o100_644,
                        data: b"1",
                    },
                    ZipFixtureEntry {
                        path: "Conn Server.app/Contents/Resources/A.txt",
                        unix_mode: 0o100_644,
                        data: b"2",
                    },
                ]),
            ),
            (
                "pre-existing _CodeSignature",
                build_zip(&[ZipFixtureEntry {
                    path: "Conn Server.app/Contents/_CodeSignature/CodeResources",
                    unix_mode: 0o100_644,
                    data: b"<plist/>",
                }]),
            ),
        ];

        for (label, zip) in bad_zips {
            let params = order_json(ApprovedBundle::Station, Vec::new(), &zip);
            let objects = FakeObjects::with_input("sign-in-00000001", zip);
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(
                err.code(),
                error_code::ARCHIVE_INVALID,
                "case {label}: {err}"
            );
            assert!(
                !runner
                    .calls
                    .borrow()
                    .iter()
                    .any(|c| c.contains(&DITTO_PATH.to_owned())),
                "ditto must not extract unsafe zip in case {label}"
            );
            assert!(objects.out_bucket.borrow().is_empty());
        }
    }

    #[test]
    fn rejects_extra_executables_nested_bundles_missing_helpers_and_plist_mismatch() {
        let good_plist = station_plist("com.nckrtl.conn-server");
        let wrong_plist = station_plist("com.example.spoof");
        let exe = fake_macho(b"main");
        let sneaky = fake_macho(b"sneaky");

        // 1. Extra Mach-O hidden in Resources.
        let extra_macho = build_zip(&[
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/MacOS/conn-server",
                unix_mode: 0o100_755,
                data: &exe,
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Resources/sneaky",
                unix_mode: 0o100_644,
                data: &sneaky,
            },
        ]);
        // 2. Extra +x script.
        let extra_script = build_zip(&[
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/MacOS/conn-server",
                unix_mode: 0o100_755,
                data: &exe,
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Resources/run.sh",
                unix_mode: 0o100_755,
                data: b"#!/bin/sh\n",
            },
        ]);
        // 3. Extra .dylib.
        let extra_dylib = build_zip(&[
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/MacOS/conn-server",
                unix_mode: 0o100_755,
                data: &exe,
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Resources/libevil.dylib",
                unix_mode: 0o100_644,
                data: b"not-macho",
            },
        ]);
        // 4. Nested .framework bundle.
        let nested_fw = build_zip(&[
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/MacOS/conn-server",
                unix_mode: 0o100_755,
                data: &exe,
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Frameworks/Bad.framework/",
                unix_mode: 0o040_755,
                data: &[],
            },
        ]);
        // 5. Spoofed CFBundleIdentifier in Info.plist.
        let spoof_plist = build_zip(&[
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: wrong_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/MacOS/conn-server",
                unix_mode: 0o100_755,
                data: &exe,
            },
        ]);

        for (label, zip) in [
            ("extra_macho", extra_macho),
            ("extra_script", extra_script),
            ("extra_dylib", extra_dylib),
            ("nested_framework", nested_fw),
            ("spoof_plist", spoof_plist),
        ] {
            let params = order_json(ApprovedBundle::Station, Vec::new(), &zip);
            let objects = FakeObjects::with_input("sign-in-00000001", zip);
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(
                err.code(),
                error_code::POLICY_VIOLATION,
                "case {label}: {err}"
            );
            assert!(
                !runner
                    .calls
                    .borrow()
                    .iter()
                    .any(|c| c.contains(&CODESIGN_PATH.to_owned())),
                "codesign must not run on policy violation ({label})"
            );
            assert!(objects.out_bucket.borrow().is_empty());
        }

        // 6. Unlisted helper present in Conn GPUI (order only permits ConnBrowserPanel).
        let zip_with_both = conn_gpui_zip(true);
        let params = order_json(
            ApprovedBundle::ConnGpui,
            vec![ApprovedHelper::ConnBrowserPanel],
            &zip_with_both,
        );
        let objects = FakeObjects::with_input("sign-in-00000001", zip_with_both);
        let runner = FakeRunner::new();
        let err = run(&mini_root_host(), &objects, &runner, &params).expect_err("unlisted helper");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 7. Listed helper missing from Conn GPUI.
        let zip_missing_db = conn_gpui_zip(false);
        let params = order_json(
            ApprovedBundle::ConnGpui,
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
            ],
            &zip_missing_db,
        );
        let objects = FakeObjects::with_input("sign-in-00000001", zip_missing_db);
        let runner = FakeRunner::new();
        let err = run(&mini_root_host(), &objects, &runner, &params).expect_err("missing helper");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
    }

    #[test]
    fn rejects_post_sign_tampering_bad_signatures_entitlements_and_cleans_temp() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, Vec::new(), &zip);

        let apple_default_req = r#"designated => anchor apple generic and identifier "com.nckrtl.conn-server" and (certificate leaf[field.1.2.840.113635.100.6.1.9] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = "9SVJ4SYB9B")"#;

        let cases = [
            (
                "tampered resource",
                Faults { tamper_resource_on_sign: true, ..Faults::default() },
                error_code::VERIFY_FAILED,
            ),
            (
                "extra executable added during signing",
                Faults { drop_extra_exec_on_sign: true, ..Faults::default() },
                error_code::VERIFY_FAILED,
            ),
            (
                "adhoc signature",
                Faults {
                    override_details: Some("Identifier=com.nckrtl.conn-server\nCodeDirectory v=20500 flags=0x10002(adhoc,runtime)\nSignature=adhoc\nTeamIdentifier=not set\n".into()),
                    ..Faults::default()
                },
                error_code::VERIFY_FAILED,
            ),
            (
                "missing hardened runtime",
                Faults {
                    override_details: Some("Identifier=com.nckrtl.conn-server\nCodeDirectory v=20500 flags=0x0(none)\nAuthority=Developer ID Application: Nick Retel (9SVJ4SYB9B)\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTimestamp=Dec 15, 2026\nTeamIdentifier=9SVJ4SYB9B\n".into()),
                    ..Faults::default()
                },
                error_code::VERIFY_FAILED,
            ),
            (
                "missing secure timestamp",
                Faults {
                    override_details: Some("Identifier=com.nckrtl.conn-server\nCodeDirectory v=20500 flags=0x10000(runtime)\nAuthority=Developer ID Application: Nick Retel (9SVJ4SYB9B)\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTeamIdentifier=9SVJ4SYB9B\n".into()),
                    ..Faults::default()
                },
                error_code::VERIFY_FAILED,
            ),
            (
                "wrong team",
                Faults {
                    override_details: Some("Identifier=com.nckrtl.conn-server\nCodeDirectory v=20500 flags=0x10000(runtime)\nAuthority=Developer ID Application: Other (OTHER12345)\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTimestamp=Dec 15, 2026\nTeamIdentifier=OTHER12345\n".into()),
                    ..Faults::default()
                },
                error_code::VERIFY_FAILED,
            ),
            (
                "weak default designated requirement",
                Faults {
                    override_requirement: Some(format!("{apple_default_req}\n")),
                    ..Faults::default()
                },
                error_code::VERIFY_FAILED,
            ),
            (
                "unexpected entitlement",
                Faults {
                    override_entitlements: Some("<plist version=\"1.0\"><dict><key>com.apple.security.get-task-allow</key><true/></dict></plist>\n".into()),
                    ..Faults::default()
                },
                error_code::POLICY_VIOLATION,
            ),
        ];

        for (label, faults, want_code) in cases {
            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let runner = FakeRunner::with_faults(faults);
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(err.code(), want_code, "case {label}: {err}");
            assert!(
                objects.out_bucket.borrow().is_empty(),
                "failed verify must never upload ({label})"
            );
            let scratch = runner.observed_scratch.borrow().clone().expect("scratch");
            assert!(
                !scratch.exists(),
                "temp workspace must be cleaned on failure ({label})"
            );
        }
    }
}
