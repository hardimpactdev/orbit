//! `macos.app_sign`: fail-closed macOS `.app` release signing on a configured signing Mac.
//!
//! Runs under the root system LaunchDaemon, requires a valid root-owned `apple-signing.toml`
//! policy and a configured unprivileged `primary_user` who is the active logged-in GUI console
//! user, and drops privileges via `/bin/launchctl asuser <uid>`
//! and `/usr/bin/sudo -n -H -u #<uid> -- /usr/bin/env -i ...` before any untrusted archive
//! handling or signing. Never shells out, never reads private keys, never modifies keychains or
//! credentials, and removes its private scratch workspace on every exit path.
//!
//! ## Scope
//!
//! Closed release signing targets include:
//! - **Remote Control** (`ApprovedBundle::RemoteControl`) signs the nested helper before the
//!   outer app with Developer ID and hardened runtime. Fleet releases upload the verified ZIP
//!   without Apple notarization.
//! - **Conn Server** (`ApprovedBundle::Station`), with or without Factory Portal
//!   (zero entitlements, library validation intact, no `signed_cef_runtime`).
//! - **Orbit Agent** (`ApprovedBundle::OrbitAgent`): `Orbit Agent.app` Darwin Technician bundle
//!   release signing target (zero helpers, zero entitlements, library validation intact,
//!   `OrbitAgentCommit`, `Orbit.icns`, no `signed_cef_runtime`).
//! - **Darwin Technician** (`ApprovedBinary::DarwinTechnician`): standalone arm64
//!   `orbit-agent` executable signing target (zero entitlements, library validation intact).
//! - **Standalone Chromium (CEF) runtime** (`ApprovedChromium::CefFrameworkArm64`):
//!   version-only CEF framework signing target on a physical signing Mac via the embedded trusted
//!   `conn/apps/gpui/scripts/mini_sign_chromium_runtime.py` under root-owned
//!   `/Library/Developer/CommandLineTools/usr/bin/python3 -I` (framework + 3 nested dylibs +
//!   redistribution notices only, zero entitlements, library validation intact).
//! - **Commander / Conn** (`ApprovedBundle::ConnGpui`): `.app` release signing target on a physical
//!   signing Mac gated on a Hub-verified [`SignedCefRuntimeBinding`](orbit_proto::macos_signing::SignedCefRuntimeBinding) matched exactly against
//!   `Info.plist` (`OrbitCefVersion`, `OrbitCefArchiveSha256`, `OrbitCefArchiveBytes`) pre-sign and
//!   post-sign,
//!   exactly one helper layout (legacy 4 flat helpers, or `conn-browser-panel`,
//!   `conn-database-helper`, and the sealed nested `Contents/Helpers/Commander CEF Host.app`
//!   holding `conn-cef-host`, `conn-cef-helper`, and `conn-cef-renderer`, signed inside-out
//!   before its host seal), pristine identical pre-sign `conn-cef-helper`/`conn-cef-renderer`
//!   bytes, no embedded framework, no bootstrap/unexpected keys, and closed per-helper
//!   entitlements (`com.apple.security.cs.allow-jit=true` on `conn-cef-renderer` only; zero
//!   everywhere else including `conn-cef-host`, library validation intact).
//!
//! ## Non-interactive Keychain and GUI session limits
//!
//! Entering `primary_user`'s session via `launchctl asuser <uid>` + `sudo -n` (verified against
//! `/dev/console` and `/bin/launchctl managername == "Aqua"`) proves the subprocess runs inside
//! `primary_user`'s live Aqua GUI bootstrap domain without interactive elevation, **but cannot by
//! itself unlock a locked login keychain or grant private-key ACL access**. Because this agent
//! never stores keychain passwords, never runs `security unlock-keychain`, and never alters
//! keychain settings or key partition lists, headless signing requires operator-prepared
//! host state: `primary_user` must hold an active GUI login session with an unlocked login keychain
//! whose Developer ID private key already allows non-interactive `/usr/bin/codesign` access.
//!
//! When that session or non-interactive Keychain access is unavailable, signing fails closed with
//! `macos_signing.session_unavailable` (no interactive prompt when non-`Aqua` or on
//! `errSecInteractionNotAllowed`, and a process-group `SIGKILL` at `SIGN_TOOL_TIMEOUT` if macOS
//! blocks on a GUI prompt).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use chrono::{DateTime, Utc};
use flate2::bufread::GzDecoder;
use orbit_proto::ActionError;
use orbit_proto::macos_signing::{
    ALLOW_JIT_ENTITLEMENT, AppSignOrder, AppSignReceipt, ApprovedBundle, ApprovedHelper,
    BinarySignOrder, BinarySignReceipt, BundleIdentity, HelperIdentity, MAX_ARCHIVE_BYTES,
    MAX_ARCHIVE_ENTRIES, MAX_BINARY_ARCHIVE_BYTES, MAX_BINARY_EXTRACTED_BYTES, MAX_EXTRACTED_BYTES,
    OutputObjectRef, RemoteControlLaunchAgent, Sha256Hex, SignOrder, TRANSFER_TIMEOUT,
    designated_requirement_for, error_code,
};
use orbit_proto::object;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tar::EntryType;
use zip::CompressionMethod;
use zip::read::{ArchiveOffset, Config as ZipConfig, ZipArchive, ZipReadOptions};

#[cfg(all(test, not(target_os = "macos")))]
use crate::mac_policy_config as policy_config;
#[cfg(target_os = "macos")]
use crate::macos::policy_config;

#[path = "app_sign/chromium.rs"]
mod chromium;
#[path = "app_sign/generic.rs"]
mod generic;

/// Embedded trusted standalone CEF Mini signing script compiled into `orbit-agent`.
pub(crate) const EMBEDDED_MINI_SIGN_CHROMIUM_PY: &[u8] =
    include_bytes!("../../../../conn/apps/gpui/scripts/mini_sign_chromium_runtime.py");

/// Fixed system tool paths on macOS. No `PATH` lookup, no shell, no scripts.
pub(crate) const LAUNCHCTL_PATH: &str = "/bin/launchctl";
pub(crate) const SUDO_PATH: &str = "/usr/bin/sudo";
pub(crate) const ENV_PATH: &str = "/usr/bin/env";
pub(crate) const MKDIR_PATH: &str = "/bin/mkdir";
pub(crate) const CP_PATH: &str = "/bin/cp";
pub(crate) const CHMOD_PATH: &str = "/bin/chmod";
pub(crate) const RM_PATH: &str = "/bin/rm";
pub(crate) const DITTO_PATH: &str = "/usr/bin/ditto";
pub(crate) const TAR_PATH: &str = "/usr/bin/tar";
pub(crate) const SECURITY_PATH: &str = "/usr/bin/security";
pub(crate) const CODESIGN_PATH: &str = "/usr/bin/codesign";
pub(crate) const PLUTIL_PATH: &str = "/usr/bin/plutil";
pub(super) const XCRUN_PATH: &str = "/usr/bin/xcrun";
const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Bounded timeouts for individual fixed system tool invocations.
const QUICK_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const SIGN_TOOL_TIMEOUT: Duration = Duration::from_secs(120);
const ARCHIVE_TOOL_TIMEOUT: Duration = Duration::from_secs(180);
const CLEANUP_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest ZIP central directory + EOCD tail accepted before inspecting entries.
const MAX_CENTRAL_DIR_BYTES: u64 = 32 * 1024 * 1024;
/// Largest optional benign PAX extended header accepted on unsigned `tar.gz` input.
const MAX_PAX_HEADER_BYTES: u64 = 4096;
/// Maximum trailing zero-byte tar padding allowed after EOF blocks (covers 10 KiB bsdtar blocks).
const MAX_TAR_TRAILER_ZERO_BYTES: usize = 64 * 1024;
/// Maximum uncompressed tar stream bytes read when inspecting a standalone binary `tar.gz`.
const MAX_BINARY_TAR_STREAM_BYTES: u64 = MAX_BINARY_EXTRACTED_BYTES + 128 * 1024;
/// Hard byte cap on any diagnostic error message returned by `macos.app_sign`.
const MAX_DIAGNOSTIC_BYTES: usize = 256;
const TOOL_OUTPUT_LIMIT: usize = 4 * 1024 * 1024;

/// World-traversable parent for private `0700` per-order workspaces owned by `primary_user`.
/// Root's `/var/folders/.../T` on macOS is `0700 root:wheel` and unreachable after dropping uid.
#[cfg(target_os = "macos")]
const SCRATCH_PARENT: &str = "/private/tmp";
#[cfg(not(target_os = "macos"))]
const SCRATCH_PARENT: &str = "/tmp";

/// Serialize signing orders on the signing host to avoid concurrent keychain/codesign contention.
static SIGNING_LOCK: Mutex<()> = Mutex::new(());

/// Per-order fencing controls passed from the JetStream order consumer into `macos.app_sign`.
#[derive(Debug, Clone, Default)]
pub(crate) struct RunControls {
    /// Cancellation flag raised by `rpc::CancelOrder`.
    pub(crate) cancel: Option<Arc<AtomicBool>>,
    /// Order expiry deadline; stale orders are refused before signing and before upload.
    pub(crate) expires_at: Option<DateTime<Utc>>,
}

/// Configured unprivileged signing user on the signing Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SigningUser {
    pub(crate) name: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) home: PathBuf,
}

pub(crate) fn current_effective_uid() -> u32 {
    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    unsafe { libc::geteuid() }
}

/// Host identity and session state inspected before touching object storage or host tools.
///
/// In production builds, [`HostState::from_live_host`] is the only constructor: it reads the
/// process's real effective UID (`geteuid(2)`), loads the root-owned `apple-signing.toml` policy
/// from the agent's state directory, requires macOS under the root LaunchDaemon (`euid == 0`),
/// and enforces a distinct active non-root `primary_user` with mandatory privilege drop.
/// Simulated host states and unprivileged filesystem hooks exist only under `#[cfg(test)]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostState {
    node: String,
    is_macos: bool,
    effective_uid: u32,
    console_uid: Option<u32>,
    primary_user: Option<SigningUser>,
    signing_policy: Option<policy_config::AppleSigningPolicy>,
    state_dir: Option<PathBuf>,
    #[cfg(test)]
    simulate_unprivileged_fs: bool,
}

impl HostState {
    /// Snapshots and validates live host state directly from the OS (`geteuid(2)`,
    /// `cfg!(target_os = "macos")`, and root-owned `apple-signing.toml`), enforcing actual
    /// effective UID 0 and a distinct active non-root `primary_user`.
    pub(crate) fn from_live_host(
        node: String,
        state_dir: &Path,
        console_uid: Option<u32>,
        primary_user: Option<SigningUser>,
    ) -> Result<Self, ActionError> {
        let signing_policy = policy_config::load_apple_signing(state_dir).map_err(|err| {
            ActionError::coded(
                error_code::HOST_REFUSED,
                format!("invalid local apple-signing.toml policy: {err}"),
            )
        })?;
        let state = Self {
            node,
            is_macos: cfg!(target_os = "macos"),
            effective_uid: current_effective_uid(),
            console_uid,
            primary_user,
            signing_policy,
            state_dir: Some(state_dir.to_path_buf()),
            #[cfg(test)]
            simulate_unprivileged_fs: false,
        };
        authorize_host(&state)?;
        Ok(state)
    }

    pub(super) const fn enforce_root_profiles(&self) -> bool {
        #[cfg(test)]
        {
            !self.simulate_unprivileged_fs
        }
        #[cfg(not(test))]
        {
            true
        }
    }
}

/// Captured result of one fixed system tool invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolOutput {
    pub(crate) success: bool,
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Failure returned when invoking a bounded system tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolRunError {
    /// The order's cancellation flag stopped the command before or during execution.
    Cancelled,
    /// The command could not start, timed out, exceeded its output limit, or failed to wait.
    Failed(String),
}

/// Executes one fixed argv vector without a shell, with bounded time and output and null stdin.
pub(crate) trait ToolRunner {
    fn run(&self, argv: &[String], timeout: Duration) -> Result<ToolOutput, ToolRunError>;
}

/// Real bounded command runner backed by `orbit_command::BoundedCommand`.
#[derive(Debug, Clone, Default)]
pub(crate) struct SystemToolRunner {
    pub(crate) cancel: Option<Arc<AtomicBool>>,
}

impl ToolRunner for SystemToolRunner {
    fn run(&self, argv: &[String], timeout: Duration) -> Result<ToolOutput, ToolRunError> {
        let mut cmd = orbit_command::BoundedCommand::from_argv(argv, timeout)
            .ok_or_else(|| ToolRunError::Failed("empty tool command".to_owned()))?;
        cmd.output_limit(TOOL_OUTPUT_LIMIT)
            .on_overflow(orbit_command::Overflow::Kill);
        if let Some(cancel) = &self.cancel {
            cmd.cancel_on(Arc::clone(cancel));
        }
        match cmd.run() {
            Ok(out) => Ok(ToolOutput {
                success: out.success(),
                code: out.code(),
                stdout: out.stdout_lossy(),
                stderr: out.stderr_lossy(),
            }),
            Err(orbit_command::Error::Cancelled(_)) => Err(ToolRunError::Cancelled),
            Err(orbit_command::Error::TimedOut(_)) => Err(ToolRunError::Failed(format!(
                "command timed out after {}s",
                timeout.as_secs()
            ))),
            Err(orbit_command::Error::OutputLimit(_)) => Err(ToolRunError::Failed(
                "command output exceeded limit".to_owned(),
            )),
            Err(orbit_command::Error::Spawn(_) | orbit_command::Error::Wait(_)) => {
                Err(ToolRunError::Failed("command execution failed".to_owned()))
            }
            Err(_) => Err(ToolRunError::Failed("command failed".to_owned())),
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

/// Synchronous file adapter for `orbit_proto::object::write_once` without requiring `tokio`'s `fs`
/// feature.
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
pub(crate) struct JetStreamObjectChannel {
    pub(crate) client: async_nats::Client,
    pub(crate) runtime: tokio::runtime::Handle,
    pub(crate) prefix: String,
    pub(crate) node: String,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<JetStreamObjectChannel>();
    assert_send_sync::<SystemToolRunner>();
    assert_send_sync::<RunControls>();
};

impl ObjectChannel for JetStreamObjectChannel {
    fn out_bucket(&self) -> String {
        object::out_bucket(&self.prefix, &self.node)
    }

    fn download(&self, name: &str, dest: &Path, limit: u64) -> Result<(u64, String), String> {
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dest)
            .map_err(|_| "failed to create local input archive file".to_owned())?;
        let mut reader = object::Reader::new(self.client.clone(), &self.prefix, &self.node, name);
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        self.runtime.block_on(async {
            tokio::time::timeout(TRANSFER_TIMEOUT, async {
                while let Some(chunk) = reader
                    .next()
                    .await
                    .map_err(|_| "failed to read input archive from object relay".to_owned())?
                {
                    total = total
                        .checked_add(chunk.len() as u64)
                        .ok_or_else(|| "input archive size overflow".to_owned())?;
                    if total > limit {
                        return Err(format!("input archive exceeded limit of {limit} bytes"));
                    }
                    hasher.update(&chunk);
                    out.write_all(&chunk)
                        .map_err(|_| "failed to write local input archive".to_owned())?;
                }
                Ok::<(), String>(())
            })
            .await
            .map_err(|_| "input archive download timed out".to_owned())?
        })?;
        out.sync_all()
            .map_err(|_| "failed to sync local input archive".to_owned())?;
        Ok((total, hex_digest(&hasher.finalize())))
    }

    fn upload(&self, name: &str, src: &Path, limit: u64) -> Result<(u64, String), String> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(src)
            .map_err(|_| "failed to open signed archive before upload".to_owned())?;
        let meta = file
            .metadata()
            .map_err(|_| "failed to stat signed archive before upload".to_owned())?;
        if !meta.file_type().is_file() {
            return Err("signed archive is not a regular file".into());
        }
        if meta.len() == 0 || meta.len() > limit {
            return Err(format!(
                "signed archive size {} is outside 1..={limit}",
                meta.len()
            ));
        }
        let mut reader = SyncFileReader(file);
        let js = async_nats::jetstream::new(self.client.clone());
        let bucket = self.out_bucket();
        let written = self.runtime.block_on(async {
            tokio::time::timeout(
                TRANSFER_TIMEOUT,
                object::write_once(&js, &bucket, name, &mut reader, limit),
            )
            .await
            .map_err(|_| "signed archive upload timed out".to_owned())?
            .map_err(|_| {
                "signed archive upload failed (output key conflict or transport error; send a fresh signing order)".to_owned()
            })
        })?;
        Ok((written.bytes, written.sha256))
    }
}

/// Permission policy for the root-owned signing scratch hierarchy.
///
/// Production always uses `ROOT_SCRATCH_PERMS`: root owns the workspace root and `in/` as
/// `0o700 root:wheel` and seals every input/baseline/entitlements/output artifact as
/// `0o400 root:wheel` (zero POSIX group or other bits, so other local macOS `staff` (`gid 20`)
/// accounts can never traverse `root_dir`, traverse `in/`, or read staged inputs/evidence).
/// On Darwin, an individual-UID extended ACL (`ACL_TYPE_EXTENDED`, resolved via
/// `mbr_uid_to_uuid(signing_user.uid)`) grants ONLY `signing_user` traverse-only access on
/// `root_dir` and `in/` and read-only access on sealed `in/*` files while keeping root ownership
/// and immutability intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScratchPermissions {
    /// Mode for the root-owned workspace root (`0o700` `root:wheel` + signing-user traverse ACL).
    root_dir_mode: u32,
    /// Mode for the root-owned immutable input/baseline directory (`0o700` `root:wheel` + signing-user traverse ACL).
    in_dir_mode: u32,
    /// Mode for immutable files in `in/` (`0o400` `root:wheel` + signing-user read ACL).
    in_file_mode: u32,
    /// Mode for private directories owned by the signing user (`0o700` `uid`:`gid`).
    user_dir_mode: u32,
}

const ROOT_SCRATCH_PERMS: ScratchPermissions = ScratchPermissions {
    root_dir_mode: 0o700,
    in_dir_mode: 0o700,
    in_file_mode: 0o400,
    user_dir_mode: 0o700,
};

#[cfg(test)]
const TEST_SIMULATED_SCRATCH_PERMS: ScratchPermissions = ScratchPermissions {
    root_dir_mode: 0o700,
    in_dir_mode: 0o700,
    in_file_mode: 0o400,
    user_dir_mode: 0o700,
};

/// Darwin `<sys/acl.h>` / XNU `bsd/sys/kauth.h` extended ACL constants (ABI-frozen since macOS 10.4).
const DARWIN_ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;
const DARWIN_ACL_EXTENDED_ALLOW: libc::c_int = 1;
const DARWIN_ACL_READ_DATA: libc::c_int = 1 << 1; // 0x0002 (KAUTH_VNODE_READ_DATA)
const DARWIN_ACL_SEARCH: libc::c_int = 1 << 3; // 0x0008 (KAUTH_VNODE_SEARCH)
const DARWIN_ACL_READ_ATTRIBUTES: libc::c_int = 1 << 7; // 0x0080 (KAUTH_VNODE_READ_ATTRIBUTES)
const DARWIN_ACL_READ_EXTATTRIBUTES: libc::c_int = 1 << 9; // 0x0200 (KAUTH_VNODE_READ_EXTATTRIBUTES)

/// Least-privilege Darwin extended ACL grant applied exclusively to `signing_user.uid`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScratchAclAccess {
    /// Traverse + stat only on root-owned directories (`root_dir`, `in/`): grants `search` and
    /// `readattr` (no directory listing, no file/dir creation, no delete, no `chmod`/ACL write).
    DirTraverseOnly,
    /// Read-only on root-owned immutable files (`in/*`): grants `read`, `readattr`, and
    /// `readextattr` (no write, append, execute, delete, or `chmod`/ACL write).
    FileReadOnly,
}

const fn darwin_acl_perms(access: ScratchAclAccess) -> &'static [libc::c_int] {
    match access {
        ScratchAclAccess::DirTraverseOnly => &[DARWIN_ACL_SEARCH, DARWIN_ACL_READ_ATTRIBUTES],
        ScratchAclAccess::FileReadOnly => &[
            DARWIN_ACL_READ_DATA,
            DARWIN_ACL_READ_ATTRIBUTES,
            DARWIN_ACL_READ_EXTATTRIBUTES,
        ],
    }
}

#[cfg(target_os = "macos")]
mod darwin_acl {
    use std::ffi::c_void;
    use std::io;
    use std::os::fd::{AsRawFd as _, BorrowedFd};
    use std::ptr::{self, NonNull};

    use super::{
        DARWIN_ACL_EXTENDED_ALLOW, DARWIN_ACL_TYPE_EXTENDED, ScratchAclAccess, darwin_acl_perms,
    };

    // Darwin `<sys/acl.h>` and `<membership.h>` symbols live in `libSystem.B.dylib`, linked by
    // default into every macOS binary.
    unsafe extern "C" {
        fn mbr_uid_to_uuid(id: libc::uid_t, uu: *mut u8) -> libc::c_int;
        fn acl_init(count: libc::c_int) -> *mut c_void;
        fn acl_free(obj_p: *mut c_void) -> libc::c_int;
        fn acl_create_entry(acl_p: *mut *mut c_void, entry_p: *mut *mut c_void) -> libc::c_int;
        fn acl_set_tag_type(entry_d: *mut c_void, tag_type: libc::c_int) -> libc::c_int;
        fn acl_set_qualifier(entry_d: *mut c_void, tag_qualifier_p: *const c_void) -> libc::c_int;
        fn acl_get_permset(entry_d: *mut c_void, permset_p: *mut *mut c_void) -> libc::c_int;
        fn acl_clear_perms(permset_d: *mut c_void) -> libc::c_int;
        fn acl_add_perm(permset_d: *mut c_void, perm: libc::c_int) -> libc::c_int;
        fn acl_set_permset(entry_d: *mut c_void, permset_d: *mut c_void) -> libc::c_int;
        fn acl_set_fd_np(fd: libc::c_int, acl: *mut c_void, acl_type: libc::c_int) -> libc::c_int;
    }

    struct OwnedAcl(NonNull<c_void>);

    impl Drop for OwnedAcl {
        fn drop(&mut self) {
            // SAFETY: `self.0` was allocated by `acl_init` / `acl_create_entry` and is freed once here.
            unsafe {
                let _ = acl_free(self.0.as_ptr());
            }
        }
    }

    pub(super) fn grant_user_fd_acl(
        fd: BorrowedFd<'_>,
        uid: u32,
        access: ScratchAclAccess,
    ) -> io::Result<()> {
        let mut uuid = [0u8; 16];
        // SAFETY: `uuid` is a writable 16-byte `uuid_t` buffer required by `mbr_uid_to_uuid`.
        let rc = unsafe { mbr_uid_to_uuid(uid, uuid.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }

        // SAFETY: `acl_init(1)` allocates a fresh Darwin ACL buffer for 1 entry.
        let mut raw_acl = unsafe { acl_init(1) };
        let Some(non_null) = NonNull::new(raw_acl) else {
            return Err(io::Error::last_os_error());
        };
        let mut acl = OwnedAcl(non_null);

        let mut entry: *mut c_void = ptr::null_mut();
        // SAFETY: `raw_acl` is a valid `acl_t`; `acl_create_entry` updates `raw_acl` if reallocated.
        let rc = unsafe { acl_create_entry(&raw mut raw_acl, &raw mut entry) };
        if let Some(updated) = NonNull::new(raw_acl) {
            acl.0 = updated;
        }
        if rc != 0 || entry.is_null() {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `entry` is a valid `acl_entry_t` inside `acl.0`.
        if unsafe { acl_set_tag_type(entry, DARWIN_ACL_EXTENDED_ALLOW) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `uuid` is a valid 16-byte `uuid_t` copied by `acl_set_qualifier`.
        if unsafe { acl_set_qualifier(entry, uuid.as_ptr().cast()) } != 0 {
            return Err(io::Error::last_os_error());
        }

        let mut permset: *mut c_void = ptr::null_mut();
        // SAFETY: `entry` is a valid `acl_entry_t`; `acl_get_permset` writes its permset handle.
        if unsafe { acl_get_permset(entry, &raw mut permset) } != 0 || permset.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `permset` is a valid `acl_permset_t` owned by `entry`.
        if unsafe { acl_clear_perms(permset) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for &perm in darwin_acl_perms(access) {
            // SAFETY: `permset` is a valid `acl_permset_t` and `perm` is a Darwin `acl_perm_t`.
            if unsafe { acl_add_perm(permset, perm) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: `entry` and `permset` are valid handles from `acl.0`.
        if unsafe { acl_set_permset(entry, permset) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a valid open descriptor and `acl.0` is a complete Darwin extended ACL.
        if unsafe { acl_set_fd_np(fd.as_raw_fd(), acl.0.as_ptr(), DARWIN_ACL_TYPE_EXTENDED) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn clear_fd_acl(fd: BorrowedFd<'_>) -> io::Result<()> {
        // SAFETY: `acl_init(0)` allocates a valid empty Darwin ACL buffer.
        let raw_acl = unsafe { acl_init(0) };
        let Some(non_null) = NonNull::new(raw_acl) else {
            return Err(io::Error::last_os_error());
        };
        let acl = OwnedAcl(non_null);
        // SAFETY: `fd` is a valid open descriptor and `acl.0` is a valid empty Darwin extended ACL.
        if unsafe { acl_set_fd_np(fd.as_raw_fd(), acl.0.as_ptr(), DARWIN_ACL_TYPE_EXTENDED) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn grant_signing_user_fd_acl(
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] fd: BorrowedFd<'_>,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] uid: u32,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] access: ScratchAclAccess,
) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        darwin_acl::grant_user_fd_acl(fd, uid, access)
            .map_err(|_| "failed to set per-user Darwin ACL on signing workspace".to_owned())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("production SigningScratch per-user ACL isolation requires macOS (Darwin)".to_owned())
    }
}

fn clear_signing_user_fd_acl(
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))] fd: BorrowedFd<'_>,
) {
    #[cfg(target_os = "macos")]
    {
        let _ = darwin_acl::clear_fd_acl(fd);
    }
}

struct DirStream(NonNull<libc::DIR>);

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an open `DIR*` returned by `fdopendir` and closed once here.
        unsafe {
            libc::closedir(self.0.as_ptr());
        }
    }
}

fn clear_errno() {
    #[cfg(target_os = "macos")]
    // SAFETY: `__error` returns a valid thread-local `errno` pointer on macOS.
    unsafe {
        *libc::__error() = 0;
    }
    #[cfg(target_os = "linux")]
    // SAFETY: `__errno_location` returns a valid thread-local `errno` pointer on Linux.
    unsafe {
        *libc::__errno_location() = 0;
    }
}

fn validate_single_component(name: &str) -> io::Result<CString> {
    if name.is_empty() || matches!(name, "." | "..") || name.contains('/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid path component",
        ));
    }
    CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL"))
}

fn stat_mode_bits(st: &libc::stat) -> u32 {
    #[allow(clippy::unnecessary_cast)]
    {
        (st.st_mode as u32) & 0o7777
    }
}

fn fstat_fd(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    // SAFETY: `libc::stat` is plain old data; all zeros is valid before `fstat` populates it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is a valid borrowed descriptor and `st` is writable.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), &raw mut st) };
    if rc == 0 {
        Ok(st)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn fstatat_nofollow_cstr(dir_fd: BorrowedFd<'_>, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: `libc::stat` is plain old data; all zeros is valid before `fstatat` populates it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` is a valid borrowed directory fd, `name` is NUL-terminated, and `st` is writable.
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            name.as_ptr(),
            &raw mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        Ok(st)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn fstatat_nofollow(dir_fd: BorrowedFd<'_>, name: &str) -> io::Result<libc::stat> {
    let c_name = validate_single_component(name)?;
    fstatat_nofollow_cstr(dir_fd, &c_name)
}

pub(crate) fn fchmod_fd(fd: BorrowedFd<'_>, mode: u32) -> io::Result<()> {
    #[allow(clippy::unnecessary_cast)]
    let raw_mode = mode as libc::mode_t;
    // SAFETY: `fd` is a valid borrowed file descriptor.
    let rc = unsafe { libc::fchmod(fd.as_raw_fd(), raw_mode) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn fchown_fd(fd: BorrowedFd<'_>, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
    let raw_uid = uid.unwrap_or(libc::uid_t::MAX);
    let raw_gid = gid.unwrap_or(libc::gid_t::MAX);
    // SAFETY: `fd` is a valid borrowed file descriptor; `MAX` encodes `(id_t)-1` (unchanged).
    let rc = unsafe { libc::fchown(fd.as_raw_fd(), raw_uid, raw_gid) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn open_dir_nofollow(path: &Path) -> io::Result<OwnedFd> {
    use std::os::unix::ffi::OsStrExt as _;
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path; flags prohibit following trailing symlinks.
    let raw = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened valid descriptor exclusively owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

fn open_child_dir_nofollow_cstr(
    parent_fd: BorrowedFd<'_>,
    name: &CStr,
    expected_uid: Option<u32>,
) -> io::Result<OwnedFd> {
    // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
    let raw = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened valid descriptor exclusively owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let st = fstat_fd(fd.as_fd())?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a directory",
        ));
    }
    if let Some(uid) = expected_uid
        && st.st_uid != uid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "directory owner mismatch",
        ));
    }
    Ok(fd)
}

pub(crate) fn open_child_dir_nofollow(
    parent_fd: BorrowedFd<'_>,
    name: &str,
    expected_uid: Option<u32>,
) -> io::Result<OwnedFd> {
    let c_name = validate_single_component(name)?;
    open_child_dir_nofollow_cstr(parent_fd, &c_name, expected_uid)
}

fn mkdir_and_open_child_dir(
    parent_fd: BorrowedFd<'_>,
    name: &str,
    mode: u32,
) -> io::Result<OwnedFd> {
    let c_name = validate_single_component(name)?;
    #[allow(clippy::unnecessary_cast)]
    let raw_mode = mode as libc::mode_t;
    // SAFETY: `parent_fd` is a valid directory fd and `c_name` is a single NUL-terminated component.
    let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c_name.as_ptr(), raw_mode) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    open_child_dir_nofollow_cstr(parent_fd, &c_name, None)
}

pub(crate) fn open_child_file_nofollow(
    parent_fd: BorrowedFd<'_>,
    name: &str,
    expected_uid: Option<u32>,
    require_single_link: bool,
) -> io::Result<(File, libc::stat)> {
    let c_name = validate_single_component(name)?;
    // SAFETY: `parent_fd` is a valid directory fd and `c_name` is a single NUL-terminated component.
    // `O_NOFOLLOW | O_NONBLOCK` prevents symlink traversal and blocking on FIFOs before `fstat`.
    let raw = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened valid descriptor exclusively owned by `File`.
    let file = unsafe { File::from_raw_fd(raw) };
    let st = fstat_fd(file.as_fd())?;
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    if require_single_link && st.st_nlink != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "hardlinked file is not permitted",
        ));
    }
    if let Some(uid) = expected_uid
        && st.st_uid != uid
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "file owner mismatch",
        ));
    }
    Ok((file, st))
}

fn create_new_file_at(parent_fd: BorrowedFd<'_>, name: &str, mode: u32) -> io::Result<File> {
    let c_name = validate_single_component(name)?;
    let raw_mode: libc::c_uint = mode;
    // SAFETY: `parent_fd` is a valid directory fd, `c_name` is a single NUL-terminated component,
    // and `raw_mode` matches C variadic promotion for `mode_t` on both Linux and macOS arm64.
    let raw = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            raw_mode,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened valid descriptor exclusively owned by `File`.
    Ok(unsafe { File::from_raw_fd(raw) })
}

fn unlink_at_cstr(parent_fd: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    // SAFETY: `parent_fd` is a valid directory fd and `name` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), name.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn unlink_at(parent_fd: BorrowedFd<'_>, name: &str, flags: libc::c_int) -> io::Result<()> {
    let c_name = validate_single_component(name)?;
    unlink_at_cstr(parent_fd, &c_name, flags)
}

fn read_dir_cstrings_fd(dir_fd: BorrowedFd<'_>) -> io::Result<Vec<CString>> {
    // SAFETY: `dir_fd` is a valid open directory fd; `F_DUPFD_CLOEXEC` creates a private dup for `fdopendir`.
    let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `dup_fd` is a valid owned directory fd transferred to `fdopendir` on success.
    let raw_dir = unsafe { libc::fdopendir(dup_fd) };
    let Some(dir_ptr) = NonNull::new(raw_dir) else {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `dup_fd` is still owned by us and must be closed.
        unsafe {
            libc::close(dup_fd);
        }
        return Err(err);
    };
    let stream = DirStream(dir_ptr);
    // Reset shared open-file-description directory cursor so repeated scans start at entry 0.
    // SAFETY: `stream.0` is an active open `DIR*`.
    unsafe {
        libc::rewinddir(stream.0.as_ptr());
    }
    let mut names = Vec::new();
    loop {
        clear_errno();
        // SAFETY: `stream.0` is an active open `DIR*` exclusively owned by this loop.
        let entry = unsafe { libc::readdir(stream.0.as_ptr()) };
        if entry.is_null() {
            let err = io::Error::last_os_error();
            if err.raw_os_error().unwrap_or(0) != 0 {
                return Err(err);
            }
            break;
        }
        // SAFETY: `entry` is non-null and `d_name` is a NUL-terminated C string inside `dirent`.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

fn read_dir_names_fd(dir_fd: BorrowedFd<'_>) -> io::Result<Vec<String>> {
    let raw = read_dir_cstrings_fd(dir_fd)?;
    let mut names = Vec::with_capacity(raw.len());
    for entry in raw {
        let s = entry.into_string().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "directory contains non-UTF-8 filename",
            )
        })?;
        names.push(s);
    }
    names.sort();
    Ok(names)
}

fn dir_is_empty_fd(dir_fd: BorrowedFd<'_>) -> bool {
    matches!(read_dir_cstrings_fd(dir_fd), Ok(entries) if entries.is_empty())
}

/// Removes all entries inside `dir_fd` using `openat(..., O_NOFOLLOW | O_DIRECTORY)` and
/// `unlinkat`, never following symlinks or calling path-based `chmod`.
///
/// Only called on root-owned immutable directories (`in/`) or when the agent itself is unprivileged.
fn remove_dir_contents_nofollow_fd(dir_fd: BorrowedFd<'_>) {
    let Ok(entries) = read_dir_cstrings_fd(dir_fd) else {
        return;
    };
    for name in entries {
        let Ok(st) = fstatat_nofollow_cstr(dir_fd, &name) else {
            continue;
        };
        if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
            if let Ok(child_fd) = open_child_dir_nofollow_cstr(dir_fd, &name, None) {
                let _ = fchmod_fd(child_fd.as_fd(), 0o700);
                remove_dir_contents_nofollow_fd(child_fd.as_fd());
            }
            let _ = unlink_at_cstr(dir_fd, &name, libc::AT_REMOVEDIR);
        } else {
            let _ = unlink_at_cstr(dir_fd, &name, 0);
        }
    }
}

/// Builds the fixed, shell-free argv for cleaning up user-owned scratch directories as
/// `primary_user` without running privileged recursive writes or `chmod`s inside user paths.
pub(crate) fn build_cleanup_argv(user: &SigningUser, tool: &str, args: &[&str]) -> Vec<String> {
    let mut argv = Vec::with_capacity(args.len() + 16);
    argv.extend(
        [
            SUDO_PATH,
            "-n",
            "-H",
            "-u",
            &format!("#{}", user.uid),
            "--",
            ENV_PATH,
            "-i",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    argv.extend([
        format!("HOME={}", user.home.display()),
        format!("USER={}", user.name),
        format!("LOGNAME={}", user.name),
        format!("PATH={SYSTEM_PATH}"),
        "LANG=C".to_owned(),
        "LC_ALL=C".to_owned(),
        tool.to_owned(),
    ]);
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    argv
}

fn run_cleanup_as_user(user: &SigningUser, tool: &str, args: &[&str]) {
    let argv = build_cleanup_argv(user, tool, args);
    let Some(mut cmd) = orbit_command::BoundedCommand::from_argv(&argv, CLEANUP_TOOL_TIMEOUT)
    else {
        return;
    };
    cmd.output_limit(TOOL_OUTPUT_LIMIT)
        .on_overflow(orbit_command::Overflow::Kill);
    let _ = cmd.run();
}

/// Private per-order temporary directory tree, split into an immutable root-owned `in/` hierarchy
/// (`0o700 root:wheel` dirs, `0o400 root:wheel` files, with Darwin per-UID extended ACLs granting
/// traverse/read exclusively to `signing_user.uid` and zero primary-group `staff` access) and
/// isolated `primary_user`-owned `user/` + `tmp/` directories (`0o700` `uid`:`gid`).
///
/// In production builds, the service must run as actual effective UID 0 with a distinct non-root
/// `signing_user`, and root never performs writes, copies, `chmod`, or recursive deletes inside
/// `user/` or `tmp/`. Unprivileged filesystem simulation exists only under `#[cfg(test)]`.
pub(crate) struct SigningScratch {
    pub(crate) root_path: PathBuf,
    root_fd: OwnedFd,
    in_dir: PathBuf,
    in_fd: OwnedFd,
    pub(crate) user_dir: PathBuf,
    user_fd: OwnedFd,
    pub(crate) tmp_dir: PathBuf,
    tmp_fd: OwnedFd,
    in_zip: PathBuf,
    sealed_out_zip: PathBuf,
    pub(crate) work_dir: PathBuf,
    pub(crate) out_dir: PathBuf,
    out_zip: PathBuf,
    verify_dir: PathBuf,
    compare_dir: PathBuf,
    signing_user: SigningUser,
    #[cfg(test)]
    simulate_unprivileged_fs: bool,
}

impl SigningScratch {
    /// Creates a production root-owned scratch hierarchy, enforcing actual effective UID 0 and a
    /// distinct non-root `signing_user`.
    pub(crate) fn new(signing_user: SigningUser) -> Result<Self, String> {
        if current_effective_uid() != 0 {
            return Err(
                "signing workspace requires root effective uid 0; refusing non-root scratch creation"
                    .to_owned(),
            );
        }
        if signing_user.uid == 0 {
            return Err("signing user must be non-root".to_owned());
        }
        Self::create_with_perms(
            signing_user,
            ROOT_SCRATCH_PERMS,
            #[cfg(test)]
            false,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_simulated(signing_user: SigningUser) -> Result<Self, String> {
        if signing_user.uid == 0 {
            return Err("signing user must be non-root".to_owned());
        }
        Self::create_with_perms(signing_user, TEST_SIMULATED_SCRATCH_PERMS, true)
    }

    fn create_with_perms(
        signing_user: SigningUser,
        perms: ScratchPermissions,
        #[cfg(test)] simulate_unprivileged_fs: bool,
    ) -> Result<Self, String> {
        let dir = tempfile::Builder::new()
            .prefix("orbit-sign-")
            .tempdir_in(SCRATCH_PARENT)
            .map_err(|_| "failed to create signing workspace".to_owned())?;
        let root_path = dir.keep();
        let res = (|| -> Result<Self, String> {
            let root_fd = open_dir_nofollow(&root_path)
                .map_err(|_| "failed to open signing workspace root".to_owned())?;
            // Keep workspace root 0700 while creating and assigning child directories.
            fchmod_fd(root_fd.as_fd(), 0o700)
                .map_err(|_| "failed to lock signing workspace root".to_owned())?;

            let in_fd = mkdir_and_open_child_dir(root_fd.as_fd(), "in", 0o700)
                .map_err(|_| "failed to create signing input directory".to_owned())?;
            fchmod_fd(in_fd.as_fd(), perms.in_dir_mode)
                .map_err(|_| "failed to set permissions on signing input directory".to_owned())?;
            let user_fd = mkdir_and_open_child_dir(root_fd.as_fd(), "user", 0o700)
                .map_err(|_| "failed to create signing user directory".to_owned())?;
            fchmod_fd(user_fd.as_fd(), perms.user_dir_mode)
                .map_err(|_| "failed to set permissions on signing user directory".to_owned())?;
            let tmp_fd = mkdir_and_open_child_dir(root_fd.as_fd(), "tmp", 0o700)
                .map_err(|_| "failed to create signing temp directory".to_owned())?;
            fchmod_fd(tmp_fd.as_fd(), perms.user_dir_mode)
                .map_err(|_| "failed to set permissions on signing temp directory".to_owned())?;

            #[cfg(not(test))]
            {
                apply_root_scratch_ownership(
                    root_fd.as_fd(),
                    in_fd.as_fd(),
                    user_fd.as_fd(),
                    tmp_fd.as_fd(),
                    &signing_user,
                )?;
            }
            #[cfg(test)]
            if !simulate_unprivileged_fs {
                apply_root_scratch_ownership(
                    root_fd.as_fd(),
                    in_fd.as_fd(),
                    user_fd.as_fd(),
                    tmp_fd.as_fd(),
                    &signing_user,
                )?;
            }

            fchmod_fd(root_fd.as_fd(), perms.root_dir_mode)
                .map_err(|_| "failed to set mode on signing workspace root".to_owned())?;

            #[cfg(not(test))]
            {
                grant_signing_user_fd_acl(
                    root_fd.as_fd(),
                    signing_user.uid,
                    ScratchAclAccess::DirTraverseOnly,
                )?;
            }
            #[cfg(test)]
            if !simulate_unprivileged_fs {
                grant_signing_user_fd_acl(
                    root_fd.as_fd(),
                    signing_user.uid,
                    ScratchAclAccess::DirTraverseOnly,
                )?;
            }

            let in_dir = root_path.join("in");
            let user_dir = root_path.join("user");
            let tmp_dir = root_path.join("tmp");
            let work_dir = user_dir.join("work");
            let out_dir = user_dir.join("out");
            let out_zip = out_dir.join("signed.zip");
            let verify_dir = user_dir.join("verify");
            let compare_dir = user_dir.join("compare");
            Ok(Self {
                in_zip: in_dir.join("input.zip"),
                sealed_out_zip: in_dir.join("signed.zip"),
                root_path: root_path.clone(),
                root_fd,
                in_dir,
                in_fd,
                user_dir,
                user_fd,
                tmp_dir,
                tmp_fd,
                work_dir,
                out_dir,
                out_zip,
                verify_dir,
                compare_dir,
                signing_user,
                #[cfg(test)]
                simulate_unprivileged_fs,
            })
        })();
        if res.is_err()
            && let Ok(root_fd) = open_dir_nofollow(&root_path)
        {
            let _ = fchmod_fd(root_fd.as_fd(), 0o700);
            let _ = unlink_at(root_fd.as_fd(), "in", libc::AT_REMOVEDIR);
            let _ = unlink_at(root_fd.as_fd(), "user", libc::AT_REMOVEDIR);
            let _ = unlink_at(root_fd.as_fd(), "tmp", libc::AT_REMOVEDIR);
            let _ = fs::remove_dir(&root_path);
        }
        res
    }

    fn expected_user_uid(&self) -> Option<u32> {
        #[cfg(not(test))]
        {
            Some(self.signing_user.uid)
        }
        #[cfg(test)]
        {
            (!self.simulate_unprivileged_fs).then_some(self.signing_user.uid)
        }
    }

    pub(crate) fn in_file_path(&self, name: &str) -> PathBuf {
        self.in_dir.join(name)
    }

    pub(crate) fn create_in_file(&self, name: &str) -> Result<File, String> {
        create_new_file_at(self.in_fd.as_fd(), name, 0o600)
            .map_err(|_| "failed to create immutable workspace file".to_owned())
    }

    pub(crate) fn seal_in_file_fd(&self, file: &File) -> Result<(), String> {
        file.sync_all()
            .map_err(|_| "failed to sync immutable workspace file".to_owned())?;
        #[cfg(not(test))]
        {
            fchown_fd(file.as_fd(), Some(0), Some(0)).map_err(|_| {
                "failed to set root:wheel owner on immutable workspace file".to_owned()
            })?;
            fchmod_fd(file.as_fd(), ROOT_SCRATCH_PERMS.in_file_mode).map_err(|_| {
                "failed to set read-only mode on immutable workspace file".to_owned()
            })?;
            grant_signing_user_fd_acl(
                file.as_fd(),
                self.signing_user.uid,
                ScratchAclAccess::FileReadOnly,
            )
        }
        #[cfg(test)]
        {
            if !self.simulate_unprivileged_fs {
                fchown_fd(file.as_fd(), Some(0), Some(0)).map_err(|_| {
                    "failed to set root:wheel owner on immutable workspace file".to_owned()
                })?;
                fchmod_fd(file.as_fd(), ROOT_SCRATCH_PERMS.in_file_mode).map_err(|_| {
                    "failed to set read-only mode on immutable workspace file".to_owned()
                })?;
                grant_signing_user_fd_acl(
                    file.as_fd(),
                    self.signing_user.uid,
                    ScratchAclAccess::FileReadOnly,
                )
            } else {
                fchmod_fd(file.as_fd(), TEST_SIMULATED_SCRATCH_PERMS.in_file_mode).map_err(|_| {
                    "failed to set read-only mode on immutable workspace file".to_owned()
                })
            }
        }
    }

    pub(crate) fn seal_in_file(&self, name: &str) -> Result<(), String> {
        let (file, _) = open_child_file_nofollow(self.in_fd.as_fd(), name, None, true)
            .map_err(|_| "failed to open staged input file for sealing".to_owned())?;
        self.seal_in_file_fd(&file)
    }

    pub(crate) fn open_in_file(&self, name: &str) -> Result<(File, libc::stat), String> {
        open_child_file_nofollow(self.in_fd.as_fd(), name, None, true)
            .map_err(|_| "failed to open immutable workspace file".to_owned())
    }

    pub(crate) fn read_in_file(&self, name: &str, limit: u64) -> Result<Vec<u8>, String> {
        let (file, st) = self.open_in_file(name)?;
        read_bounded_file(file, &st, limit)
    }

    fn open_user_file(&self, rel_components: &[&str]) -> Result<(File, libc::stat), String> {
        let Some((last, parents)) = rel_components.split_last() else {
            return Err("empty user workspace relative path".to_owned());
        };
        let expected_uid = self.expected_user_uid();
        let mut current: Option<OwnedFd> = None;
        for component in parents {
            let parent_fd = current
                .as_ref()
                .map_or_else(|| self.user_fd.as_fd(), OwnedFd::as_fd);
            let next = open_child_dir_nofollow(parent_fd, component, expected_uid)
                .map_err(|_| "refused unsafe directory in signing workspace".to_owned())?;
            current = Some(next);
        }
        let parent_fd = current
            .as_ref()
            .map_or_else(|| self.user_fd.as_fd(), OwnedFd::as_fd);
        open_child_file_nofollow(parent_fd, last, expected_uid, true)
            .map_err(|_| "refused unsafe or redirected file in signing workspace".to_owned())
    }

    fn read_user_file(&self, rel_components: &[&str], limit: u64) -> Result<Vec<u8>, String> {
        let (file, st) = self.open_user_file(rel_components)?;
        read_bounded_file(file, &st, limit)
    }

    /// Streams one regular, non-symlink, single-link, user-owned file from `user/` into an
    /// immutable root-owned file under `in/`, returning `(bytes, sha256_hex)`.
    pub(crate) fn seal_user_file_to_in(
        &self,
        rel_components: &[&str],
        in_name: &str,
        limit: u64,
    ) -> Result<(u64, String), String> {
        let (mut src, st) = self.open_user_file(rel_components)?;
        let declared_len =
            u64::try_from(st.st_size).map_err(|_| "signed archive has invalid size".to_owned())?;
        if declared_len == 0 || declared_len > limit {
            return Err(format!(
                "signed archive size {declared_len} is outside 1..={limit}"
            ));
        }
        let mut dst = self.create_in_file(in_name)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 64 * 1024];
        let mut total = 0u64;
        loop {
            let n = src
                .read(&mut buf)
                .map_err(|_| "failed to read signed archive".to_owned())?;
            if n == 0 {
                break;
            }
            total = total
                .checked_add(n as u64)
                .ok_or_else(|| "signed archive size overflow".to_owned())?;
            if total > limit {
                return Err(format!("signed archive exceeded {limit} bytes"));
            }
            hasher.update(&buf[..n]);
            dst.write_all(&buf[..n])
                .map_err(|_| "failed to seal signed archive".to_owned())?;
        }
        if total == 0 {
            return Err("signed archive is empty".to_owned());
        }
        self.seal_in_file_fd(&dst)?;
        Ok((total, hex_digest(&hasher.finalize())))
    }
}

fn read_bounded_file(mut file: File, st: &libc::stat, limit: u64) -> Result<Vec<u8>, String> {
    let declared = u64::try_from(st.st_size).map_err(|_| "invalid file size".to_owned())?;
    if declared > limit {
        return Err(format!("file exceeded {limit} byte limit"));
    }
    let mut out = Vec::with_capacity(usize::try_from(declared).unwrap_or(0).min(1024 * 1024));
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|_| "failed to read workspace file".to_owned())?;
        if n == 0 {
            break;
        }
        let next_len = (out.len() as u64)
            .checked_add(n as u64)
            .ok_or_else(|| "file size overflow".to_owned())?;
        if next_len > limit {
            return Err(format!("file exceeded {limit} byte limit"));
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn apply_root_scratch_ownership(
    root_fd: BorrowedFd<'_>,
    in_fd: BorrowedFd<'_>,
    user_fd: BorrowedFd<'_>,
    tmp_fd: BorrowedFd<'_>,
    signing_user: &SigningUser,
) -> Result<(), String> {
    fchown_fd(in_fd, Some(0), Some(0))
        .map_err(|_| "failed to set root:wheel owner on signing input directory".to_owned())?;
    grant_signing_user_fd_acl(in_fd, signing_user.uid, ScratchAclAccess::DirTraverseOnly)?;
    fchown_fd(user_fd, Some(signing_user.uid), Some(signing_user.gid))
        .map_err(|_| "failed to set owner on signing user directory".to_owned())?;
    fchown_fd(tmp_fd, Some(signing_user.uid), Some(signing_user.gid))
        .map_err(|_| "failed to set owner on signing temp directory".to_owned())?;
    fchown_fd(root_fd, Some(0), Some(0))
        .map_err(|_| "failed to set root:wheel owner on signing workspace root".to_owned())?;
    Ok(())
}

impl SigningScratch {
    fn cleanup_user_dirs_as_signing_user(&self) {
        if (!dir_is_empty_fd(self.user_fd.as_fd()) || !dir_is_empty_fd(self.tmp_fd.as_fd()))
            && let (Some(user_str), Some(tmp_str)) = (self.user_dir.to_str(), self.tmp_dir.to_str())
        {
            run_cleanup_as_user(
                &self.signing_user,
                CHMOD_PATH,
                &["-R", "u+rwx", user_str, tmp_str],
            );
            run_cleanup_as_user(&self.signing_user, RM_PATH, &["-rf", user_str, tmp_str]);
        }
        let user_removed = unlink_at(self.root_fd.as_fd(), "user", libc::AT_REMOVEDIR).is_ok();
        let tmp_removed = unlink_at(self.root_fd.as_fd(), "tmp", libc::AT_REMOVEDIR).is_ok();
        if user_removed && tmp_removed {
            let _ = fs::remove_dir(&self.root_path);
        } else {
            // Never recurse as root into non-empty user-owned directories; lock down root_fd and
            // revoke the per-user traversal ACL so the abandoned scratch is inaccessible.
            clear_signing_user_fd_acl(self.root_fd.as_fd());
            let _ = fchown_fd(self.root_fd.as_fd(), Some(0), Some(0));
            let _ = fchmod_fd(self.root_fd.as_fd(), 0o700);
            tracing::warn!(
                "signing workspace user directories remained non-empty after user cleanup; refused privileged recursion"
            );
        }
    }
}

impl Drop for SigningScratch {
    fn drop(&mut self) {
        // 1. Root cleans only its own immutable `in/` directory via the held dirfd.
        remove_dir_contents_nofollow_fd(self.in_fd.as_fd());
        let _ = unlink_at(self.root_fd.as_fd(), "in", libc::AT_REMOVEDIR);

        // 2. Clean user-owned `user/` and `tmp/` without any privileged recursive writes/chmods.
        #[cfg(not(test))]
        self.cleanup_user_dirs_as_signing_user();
        #[cfg(test)]
        if !self.simulate_unprivileged_fs {
            self.cleanup_user_dirs_as_signing_user();
        } else {
            remove_dir_contents_nofollow_fd(self.user_fd.as_fd());
            remove_dir_contents_nofollow_fd(self.tmp_fd.as_fd());
            let _ = unlink_at(self.root_fd.as_fd(), "user", libc::AT_REMOVEDIR);
            let _ = unlink_at(self.root_fd.as_fd(), "tmp", libc::AT_REMOVEDIR);
            let _ = fs::remove_dir(&self.root_path);
        }
    }
}

/// Validates host, node identity, actual root daemon execution (`effective_uid == 0`),
/// Validates host OS, root-owned `apple-signing.toml` policy, actual root daemon execution
/// (`effective_uid == 0`), distinct non-root `primary_user`, and active GUI console session.
pub(crate) fn authorize_host(
    state: &HostState,
) -> Result<(&SigningUser, &policy_config::AppleSigningPolicy), ActionError> {
    if !state.is_macos {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.app_sign runs on macOS only",
        ));
    }
    if state.node.trim().is_empty() {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            "macos.app_sign requires an enrolled node name",
        ));
    }
    let Some(policy) = state.signing_policy.as_ref() else {
        return Err(ActionError::coded(
            error_code::HOST_REFUSED,
            format!(
                "macos.app_sign requires a root-owned apple-signing.toml policy on node {}",
                state.node
            ),
        ));
    };
    #[cfg(not(test))]
    {
        let actual_euid = current_effective_uid();
        if actual_euid != 0 {
            return Err(ActionError::coded(
                error_code::SESSION_UNAVAILABLE,
                format!(
                    "macos.app_sign requires the root LaunchDaemon (effective uid 0), refusing agent uid {actual_euid}"
                ),
            ));
        }
    }
    if state.effective_uid != 0 {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            format!(
                "macos.app_sign requires the root LaunchDaemon (effective uid 0), refusing agent uid {}",
                state.effective_uid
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
            "configured primary_user is not the active logged-in GUI console user",
        ));
    }
    Ok((user, policy))
}

/// Builds the fixed, shell-free argv for invoking one macOS system tool as `primary_user`
/// via mandatory privilege drop inside the active GUI session with a sealed environment.
pub(crate) fn build_tool_argv(
    user: &SigningUser,
    tmp_dir: &Path,
    tool: &str,
    args: &[&str],
) -> Vec<String> {
    let mut argv = Vec::with_capacity(args.len() + 20);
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
            ENV_PATH,
            "-i",
        ]
        .into_iter()
        .map(str::to_owned),
    );
    argv.extend([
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

/// Resolved Developer ID Application identity hash for the configured Apple Team ID.
///
/// Deliberately retains only the 40-char SHA-1 fingerprint so personal certificate display labels
/// never enter logs, receipts, or error diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SigningIdentity {
    sha1: String,
}

/// Parses `security find-identity -v -p codesigning` output and requires exactly one unambiguous
/// valid `Developer ID Application: ... (<team_id>)` identity.
fn resolve_signing_identity(output: &str, team_id: &str) -> Result<SigningIdentity, ActionError> {
    let suffix = format!(" ({team_id})");
    let mut found: BTreeSet<String> = BTreeSet::new();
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
        found.insert(hash.to_ascii_uppercase());
    }
    let count = found.len();
    let mut iter = found.into_iter();
    match (iter.next(), iter.next()) {
        (None, _) => Err(ActionError::coded(
            error_code::IDENTITY_UNAVAILABLE,
            format!(
                "no valid Developer ID Application identity for team {team_id} in active user session"
            ),
        )),
        (Some(sha1), None) => Ok(SigningIdentity { sha1 }),
        (Some(_), Some(_)) => Err(ActionError::coded(
            error_code::IDENTITY_UNAVAILABLE,
            format!(
                "found {count} distinct Developer ID Application identities for team {team_id}; refusing ambiguous signing"
            ),
        )),
    }
}

pub(super) struct ZipCaptureTarget<'a> {
    pub(super) bundle_rel: &'a str,
    pub(super) in_file_name: &'a str,
}

/// Maximum byte length allowed for a bounded relative resource symlink target inside an opted-in
/// nested bundle helper (`<nested_bundle>/Contents/MacOS/<name> -> ../Resources/<name>`).
const MAX_BOUNDED_SYMLINK_TARGET_BYTES: usize = 256;

/// Bounded symlink allowance for policy-driven nested bundles that opt into
/// `allow_relative_resource_symlinks = true`.
///
/// By default (`allowed_bundle_prefixes` empty), symlinks are refused everywhere. When a nested
/// bundle opts in, ONLY `<nested_bundle>/Contents/MacOS/<name> -> ../Resources/<name>` symlinks
/// targeting a regular non-Mach-O non-executable file inside the same nested bundle are accepted.
#[derive(Debug, Clone, Default)]
pub(super) struct SymlinkPolicy {
    pub(super) allowed_bundle_prefixes: Vec<String>,
}

impl SymlinkPolicy {
    /// Checks whether `rel` sits at `<nested_bundle>/Contents/MacOS/<name>` for an opted-in nested
    /// bundle and returns `Some((nested_bundle, name))`.
    fn allowed_link_parts<'a>(&self, rel: &'a str) -> Option<(&'a str, &'a str)> {
        for bp in &self.allowed_bundle_prefixes {
            let prefix = format!("{bp}/Contents/MacOS/");
            if let Some(name) = rel.strip_prefix(&prefix)
                && !name.is_empty()
                && !name.contains('/')
                && !matches!(name, "." | "..")
                && !name.contains("..")
            {
                return Some((&rel[..bp.len()], name));
            }
        }
        None
    }

    fn validate_link(&self, rel: &str, target: &str) -> Result<(), String> {
        let Some((_bp, name)) = self.allowed_link_parts(rel) else {
            return Err(format!("{rel}: symlinks are not permitted at this path"));
        };
        if target.len() > MAX_BOUNDED_SYMLINK_TARGET_BYTES {
            return Err(format!(
                "{rel}: symlink target exceeds {MAX_BOUNDED_SYMLINK_TARGET_BYTES} bytes"
            ));
        }
        let expected_target = format!("../Resources/{name}");
        if target != expected_target {
            return Err(format!(
                "{rel}: symlink target must be strictly {expected_target:?}"
            ));
        }
        Ok(())
    }
}

fn validate_symlink_targets(
    inventory: &BTreeMap<String, TreeEntry>,
    symlinks: &SymlinkPolicy,
    err_code: &'static str,
) -> Result<(), ActionError> {
    for (rel, entry) in inventory {
        let EntryKind::Symlink { target } = &entry.kind else {
            continue;
        };
        symlinks
            .validate_link(rel, target)
            .map_err(|msg| ActionError::coded(err_code, msg))?;
        let Some((bp, name)) = symlinks.allowed_link_parts(rel) else {
            return Err(ActionError::coded(
                err_code,
                format!("{rel}: symlinks are not permitted at this path"),
            ));
        };
        let resolved = format!("{bp}/Contents/Resources/{name}");
        match inventory.get(&resolved) {
            Some(TreeEntry {
                kind: EntryKind::File {
                    is_macho: false, ..
                },
                mode,
            }) if (mode & 0o111) == 0 => {}
            Some(TreeEntry {
                kind: EntryKind::File { is_macho: true, .. },
                ..
            }) => {
                return Err(ActionError::coded(
                    err_code,
                    format!("{rel}: symlink target {resolved} must not be a Mach-O binary"),
                ));
            }
            Some(TreeEntry {
                kind: EntryKind::File { .. },
                ..
            }) => {
                return Err(ActionError::coded(
                    err_code,
                    format!("{rel}: symlink target {resolved} must not be executable"),
                ));
            }
            Some(TreeEntry {
                kind: EntryKind::Symlink { .. },
                ..
            }) => {
                return Err(ActionError::coded(
                    err_code,
                    format!("{rel}: symlink target {resolved} must not be another symlink"),
                ));
            }
            _ => {
                return Err(ActionError::coded(
                    err_code,
                    format!("{rel}: symlink target {resolved} must exist as a regular file"),
                ));
            }
        }
    }
    Ok(())
}

fn inspect_and_baseline_zip(
    scratch: &SigningScratch,
    in_zip_name: &str,
    bundle_name: &str,
    expect_signed: bool,
    capture_targets: &[ZipCaptureTarget<'_>],
) -> Result<BTreeMap<String, TreeEntry>, ActionError> {
    inspect_and_baseline_zip_with_symlinks(
        scratch,
        in_zip_name,
        bundle_name,
        expect_signed,
        capture_targets,
        &SymlinkPolicy::default(),
    )
}

/// Checks an immutable ZIP archive under `in/` for structure, entry bounds, local/central header
/// consistency, Unix modes, and path containment, while streaming every file entry to build an
/// authoritative baseline inventory directly from the verified archive (never from a user-writable
/// directory). Selected entries (`capture_targets`) are streamed into immutable root-owned files
/// under `in/`.
pub(super) fn inspect_and_baseline_zip_with_symlinks(
    scratch: &SigningScratch,
    in_zip_name: &str,
    bundle_name: &str,
    expect_signed: bool,
    capture_targets: &[ZipCaptureTarget<'_>],
    symlinks: &SymlinkPolicy,
) -> Result<BTreeMap<String, TreeEntry>, ActionError> {
    let err_code = if expect_signed {
        error_code::VERIFY_FAILED
    } else {
        error_code::ARCHIVE_INVALID
    };
    let (file, st) = scratch
        .open_in_file(in_zip_name)
        .map_err(|_| ActionError::coded(err_code, "failed to open zip archive"))?;
    let file_len = u64::try_from(st.st_size)
        .map_err(|_| ActionError::coded(err_code, "failed to stat zip archive"))?;
    if !(22..=MAX_ARCHIVE_BYTES).contains(&file_len) {
        return Err(ActionError::coded(
            err_code,
            format!("zip archive length {file_len} is out of bounds"),
        ));
    }

    let config = ZipConfig {
        archive_offset: ArchiveOffset::Known(0),
    };
    let mut archive = ZipArchive::with_config(config, file)
        .map_err(|_| ActionError::coded(err_code, "not a valid plain zip archive"))?;
    let entry_count = archive.len();
    if entry_count == 0 || entry_count > MAX_ARCHIVE_ENTRIES {
        return Err(ActionError::coded(
            err_code,
            format!("zip entry count {entry_count} outside 1..={MAX_ARCHIVE_ENTRIES}"),
        ));
    }
    if file_len.saturating_sub(archive.central_directory_start()) > MAX_CENTRAL_DIR_BYTES {
        return Err(ActionError::coded(
            err_code,
            "zip central directory exceeds size cap",
        ));
    }
    if archive.has_duplicate_names() {
        return Err(ActionError::coded(
            err_code,
            "zip archive contains duplicate entry names",
        ));
    }
    if archive
        .has_overlapping_entries()
        .map_err(|_| ActionError::coded(err_code, "corrupt zip entry offsets"))?
    {
        return Err(ActionError::coded(
            err_code,
            "zip archive contains overlapping entries",
        ));
    }

    let mut total_uncompressed = 0u64;
    let mut seen_lower = BTreeSet::new();
    let mut has_code_resources = false;
    let mut inventory: BTreeMap<String, TreeEntry> = BTreeMap::new();
    let bundle_prefix = format!("{bundle_name}/");
    let code_sig_prefix = format!("{bundle_name}/Contents/_CodeSignature");
    let code_resources_path = format!("{code_sig_prefix}/CodeResources");

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ZipMemberType {
        File,
        Dir,
        Symlink,
    }

    for index in 0..entry_count {
        let (name, member_type, perm, uncompressed_size) = {
            let entry = archive
                .by_index_raw(index)
                .map_err(|_| ActionError::coded(err_code, "corrupt zip archive entry"))?;
            let raw_name = entry
                .name()
                .map_err(|_| ActionError::coded(err_code, "zip entry path is not valid UTF-8"))?;
            let safe_name = bounded_label(&raw_name, 96);
            if entry.encrypted() {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: encrypted zip members are not accepted"),
                ));
            }
            if !matches!(
                entry.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            ) {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: unsupported zip compression method"),
                ));
            }
            if entry.system() != zip::System::Unix {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: zip member lacks Unix file mode"),
                ));
            }
            // Read raw external_attributes directly: `ZipFile::unix_mode()` clears 0o7000
            // (setuid/setgid/sticky), which we must reject before extraction.
            let unix_mode = entry.external_attributes() >> 16;
            let file_type = unix_mode & 0o170_000;
            let member_type = if entry.is_symlink() || file_type == 0o120_000 {
                if symlinks.allowed_bundle_prefixes.is_empty() {
                    return Err(ActionError::coded(
                        err_code,
                        format!("{safe_name}: symlink zip members are not accepted"),
                    ));
                }
                ZipMemberType::Symlink
            } else {
                match file_type {
                    0o100_000 => ZipMemberType::File,
                    0o040_000 => ZipMemberType::Dir,
                    _ => {
                        return Err(ActionError::coded(
                            err_code,
                            format!(
                                "{safe_name}: unsupported zip member file type 0o{file_type:o}"
                            ),
                        ));
                    }
                }
            };
            let is_dir = member_type == ZipMemberType::Dir;
            let perm = unix_mode & 0o7777;
            if perm & 0o7000 != 0 {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: setuid/setgid/sticky mode 0o{perm:o} is not accepted"),
                ));
            }
            if member_type != ZipMemberType::Symlink && perm & 0o022 != 0 {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: group/world-writable mode 0o{perm:o} is not accepted"),
                ));
            }
            if member_type == ZipMemberType::File && (perm & 0o444) != 0o444 {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: file mode 0o{perm:o} is not readable"),
                ));
            }
            let size = entry.size();
            if is_dir && size != 0 {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: directory member carries non-zero data"),
                ));
            }
            if member_type == ZipMemberType::Symlink
                && (size == 0 || size as usize > MAX_BOUNDED_SYMLINK_TARGET_BYTES)
            {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: symlink target size out of bounds"),
                ));
            }
            if !is_dir && raw_name.ends_with('/') {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: regular file member ends with '/'"),
                ));
            }
            if entry.enclosed_name().is_none() {
                return Err(ActionError::coded(
                    err_code,
                    format!("{safe_name}: unsafe zip member path"),
                ));
            }
            (raw_name.into_owned(), member_type, perm, size)
        };

        let is_dir = member_type == ZipMemberType::Dir;
        let normalized = validate_member_path(&name, bundle_name, is_dir)
            .map_err(|err| err.with_code(err_code))?;
        if !seen_lower.insert(normalized.to_ascii_lowercase()) {
            return Err(ActionError::coded(
                err_code,
                format!(
                    "{}: duplicate or case-colliding zip entry",
                    bounded_label(normalized, 96)
                ),
            ));
        }

        if !expect_signed
            && (normalized.eq_ignore_ascii_case(&code_sig_prefix)
                || normalized
                    .to_ascii_lowercase()
                    .starts_with(&format!("{}/", code_sig_prefix.to_ascii_lowercase()))
                || normalized
                    .split('/')
                    .any(|seg| seg.eq_ignore_ascii_case("_CodeSignature")))
        {
            return Err(ActionError::coded(
                err_code,
                "unsigned input must not contain _CodeSignature",
            ));
        }
        if member_type == ZipMemberType::File && normalized == code_resources_path {
            has_code_resources = true;
        }

        let mut consistent = archive
            .by_index_with_options(
                index,
                ZipReadOptions::new().enforce_header_consistency(true),
            )
            .map_err(|_| {
                ActionError::coded(
                    err_code,
                    "zip local header disagrees with central directory",
                )
            })?;

        if normalized == bundle_name {
            if !is_dir {
                return Err(ActionError::coded(
                    err_code,
                    format!("{bundle_name} is not a real directory"),
                ));
            }
            check_unix_mode(bundle_name, perm, true).map_err(|err| err.with_code(err_code))?;
            continue;
        }

        let Some(rel) = normalized.strip_prefix(&bundle_prefix) else {
            return Err(ActionError::coded(
                err_code,
                format!(
                    "{}: member sits outside {bundle_name}/",
                    bounded_label(normalized, 96)
                ),
            ));
        };

        // Ensure every implicit parent directory is recorded in `inventory` and never collides
        // with a regular file entry.
        let mut cursor = 0usize;
        while let Some(slash) = rel[cursor..].find('/') {
            let parent = &rel[..cursor + slash];
            match inventory.get(parent) {
                Some(TreeEntry {
                    kind: EntryKind::Dir,
                    ..
                }) => {}
                Some(_) => {
                    return Err(ActionError::coded(
                        err_code,
                        format!(
                            "{}: zip entry collides with file at ancestor path",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
                None => {
                    if inventory.len() >= MAX_ARCHIVE_ENTRIES {
                        return Err(ActionError::coded(
                            err_code,
                            format!("zip archive exceeds {MAX_ARCHIVE_ENTRIES} entries"),
                        ));
                    }
                    inventory.insert(
                        parent.to_owned(),
                        TreeEntry {
                            kind: EntryKind::Dir,
                            mode: 0o755,
                        },
                    );
                }
            }
            cursor += slash + 1;
        }

        match member_type {
            ZipMemberType::Dir => {
                check_unix_mode(rel, perm, true).map_err(|err| err.with_code(err_code))?;
                match inventory.get_mut(rel) {
                    Some(TreeEntry {
                        kind: EntryKind::Dir,
                        mode,
                    }) => *mode = perm,
                    Some(_) => {
                        return Err(ActionError::coded(
                            err_code,
                            format!(
                                "{}: zip directory collides with regular file",
                                bounded_label(rel, 96)
                            ),
                        ));
                    }
                    None => {
                        if inventory.len() >= MAX_ARCHIVE_ENTRIES {
                            return Err(ActionError::coded(
                                err_code,
                                format!("zip archive exceeds {MAX_ARCHIVE_ENTRIES} entries"),
                            ));
                        }
                        inventory.insert(
                            rel.to_owned(),
                            TreeEntry {
                                kind: EntryKind::Dir,
                                mode: perm,
                            },
                        );
                    }
                }
            }
            ZipMemberType::Symlink => {
                if inventory.contains_key(rel) {
                    return Err(ActionError::coded(
                        err_code,
                        format!(
                            "{}: zip symlink collides with existing entry",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
                if inventory.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(ActionError::coded(
                        err_code,
                        format!("zip archive exceeds {MAX_ARCHIVE_ENTRIES} entries"),
                    ));
                }
                let mut raw_target = Vec::new();
                consistent
                    .take((MAX_BOUNDED_SYMLINK_TARGET_BYTES + 1) as u64)
                    .read_to_end(&mut raw_target)
                    .map_err(|_| {
                        ActionError::coded(err_code, "failed to read zip symlink target")
                    })?;
                if raw_target.len() as u64 != uncompressed_size
                    || raw_target.len() > MAX_BOUNDED_SYMLINK_TARGET_BYTES
                {
                    return Err(ActionError::coded(
                        err_code,
                        format!("{rel}: symlink target size mismatch"),
                    ));
                }
                total_uncompressed = total_uncompressed
                    .checked_add(raw_target.len() as u64)
                    .ok_or_else(|| ActionError::coded(err_code, "extracted size overflow"))?;
                if total_uncompressed > MAX_EXTRACTED_BYTES {
                    return Err(ActionError::coded(
                        err_code,
                        format!("extracted archive exceeds {MAX_EXTRACTED_BYTES} bytes"),
                    ));
                }
                let target = String::from_utf8(raw_target).map_err(|_| {
                    ActionError::coded(err_code, format!("{rel}: symlink target is not UTF-8"))
                })?;
                symlinks
                    .validate_link(rel, &target)
                    .map_err(|msg| ActionError::coded(err_code, msg))?;
                inventory.insert(
                    rel.to_owned(),
                    TreeEntry {
                        kind: EntryKind::Symlink { target },
                        mode: 0o777,
                    },
                );
            }
            ZipMemberType::File => {
                check_unix_mode(rel, perm, false).map_err(|err| err.with_code(err_code))?;
                if inventory.contains_key(rel) {
                    return Err(ActionError::coded(
                        err_code,
                        format!(
                            "{}: zip file collides with existing directory entry",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
                if inventory.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(ActionError::coded(
                        err_code,
                        format!("zip archive exceeds {MAX_ARCHIVE_ENTRIES} entries"),
                    ));
                }
                let mut capture_file = match capture_targets.iter().find(|t| t.bundle_rel == rel) {
                    Some(target) => Some(
                        scratch
                            .create_in_file(target.in_file_name)
                            .map_err(|err| ActionError::coded(err_code, err))?,
                    ),
                    None => None,
                };
                let (actual_size, sha256, is_macho, is_arm64_macho) = hash_and_inspect_reader(
                    &mut consistent,
                    &mut total_uncompressed,
                    capture_file.as_mut(),
                    err_code,
                )?;
                if actual_size != uncompressed_size {
                    return Err(ActionError::coded(
                        err_code,
                        "zip member decompressed size disagrees with header",
                    ));
                }
                if let Some(file) = capture_file {
                    scratch
                        .seal_in_file_fd(&file)
                        .map_err(|err| ActionError::coded(err_code, err))?;
                }
                inventory.insert(
                    rel.to_owned(),
                    TreeEntry {
                        kind: EntryKind::File {
                            size: actual_size,
                            sha256,
                            is_macho,
                            is_arm64_macho,
                        },
                        mode: perm,
                    },
                );
            }
        }
    }

    validate_symlink_targets(&inventory, symlinks, err_code)?;

    if expect_signed && !has_code_resources {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("signed zip is missing {code_resources_path}"),
        ));
    }
    if inventory.is_empty() {
        return Err(ActionError::coded(
            err_code,
            format!("zip archive contains no bundle contents under {bundle_name}/"),
        ));
    }
    Ok(inventory)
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
            format!("{}: unsafe zip member path", bounded_label(raw, 96)),
        ));
    }
    let mut segments = trimmed.split('/');
    let Some(first) = segments.next() else {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "empty zip member path",
        ));
    };
    if first != bundle_name {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!(
                "{}: member sits outside {bundle_name}/",
                bounded_label(trimmed, 96)
            ),
        ));
    }
    for segment in std::iter::once(first).chain(segments) {
        if matches!(segment, "" | "." | "..") {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{}: unsafe path segment", bounded_label(trimmed, 96)),
            ));
        }
        if segment == "__MACOSX" || segment.starts_with("._") {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!(
                    "{}: AppleDouble or resource-fork member is not accepted",
                    bounded_label(trimmed, 96)
                ),
            ));
        }
    }
    Ok(trimmed)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EntryKind {
    Dir,
    File {
        size: u64,
        sha256: String,
        is_macho: bool,
        is_arm64_macho: bool,
    },
    Symlink {
        target: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TreeEntry {
    pub(super) kind: EntryKind,
    pub(super) mode: u32,
}

fn readlink_at_bounded(dir_fd: BorrowedFd<'_>, name: &str) -> io::Result<String> {
    let c_name = validate_single_component(name)?;
    let mut buf = [0u8; MAX_BOUNDED_SYMLINK_TARGET_BYTES + 1];
    // SAFETY: `dir_fd` is a valid open directory fd, `c_name` is NUL-terminated, and `buf` is
    // writable for `buf.len()` bytes.
    let n = unsafe {
        libc::readlinkat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let len = usize::try_from(n).unwrap_or(usize::MAX);
    if len == 0 || len > MAX_BOUNDED_SYMLINK_TARGET_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "symlink target exceeds maximum bounded length",
        ));
    }
    String::from_utf8(buf[..len].to_vec())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "symlink target is not UTF-8"))
}

/// Walks an extracted bundle directory under `scratch.user_fd` using `openat(..., O_NOFOLLOW)`,
/// `fdopendir`, and `fstat` (refusing symlinks, hardlinks, special files, and owner mismatches),
/// returning a deterministic inventory keyed by bundle-relative POSIX path.
fn scan_user_extracted_bundle(
    scratch: &SigningScratch,
    user_subdir: &str,
    bundle_name: &str,
) -> Result<BTreeMap<String, TreeEntry>, ActionError> {
    scan_user_extracted_bundle_with_symlinks(
        scratch,
        user_subdir,
        bundle_name,
        &SymlinkPolicy::default(),
    )
}

pub(super) fn scan_user_extracted_bundle_with_symlinks(
    scratch: &SigningScratch,
    user_subdir: &str,
    bundle_name: &str,
    symlinks: &SymlinkPolicy,
) -> Result<BTreeMap<String, TreeEntry>, ActionError> {
    let expected_uid = scratch.expected_user_uid();
    let subdir_fd = open_child_dir_nofollow(scratch.user_fd.as_fd(), user_subdir, expected_uid)
        .map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "refused unsafe extracted directory in signing workspace",
            )
        })?;
    scan_extracted_bundle_fd_with_symlinks(subdir_fd.as_fd(), bundle_name, expected_uid, symlinks)
        .map_err(|err| err.with_code(error_code::VERIFY_FAILED))
}

fn scan_extracted_bundle_fd_with_symlinks(
    extract_fd: BorrowedFd<'_>,
    bundle_name: &str,
    expected_uid: Option<u32>,
    symlinks: &SymlinkPolicy,
) -> Result<BTreeMap<String, TreeEntry>, ActionError> {
    let top_entries = read_dir_names_fd(extract_fd).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "read extracted directory failed",
        )
    })?;
    if top_entries.len() != 1 || top_entries[0] != bundle_name {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!(
                "extracted archive must contain only {bundle_name} (found {} top-level entries)",
                top_entries.len()
            ),
        ));
    }

    let bundle_fd =
        open_child_dir_nofollow(extract_fd, bundle_name, expected_uid).map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!("{bundle_name} is not a safe real directory"),
            )
        })?;
    let root_st = fstat_fd(bundle_fd.as_fd()).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("stat {bundle_name} failed"),
        )
    })?;
    check_unix_mode(bundle_name, stat_mode_bits(&root_st), true)?;

    let mut inventory = BTreeMap::new();
    let mut total_bytes = 0u64;
    walk_bundle_dir_fd(
        bundle_fd.as_fd(),
        "",
        expected_uid,
        symlinks,
        &mut inventory,
        &mut total_bytes,
    )?;
    validate_symlink_targets(&inventory, symlinks, error_code::ARCHIVE_INVALID)?;
    Ok(inventory)
}

fn walk_bundle_dir_fd(
    dir_fd: BorrowedFd<'_>,
    rel_prefix: &str,
    expected_uid: Option<u32>,
    symlinks: &SymlinkPolicy,
    inventory: &mut BTreeMap<String, TreeEntry>,
    total_bytes: &mut u64,
) -> Result<(), ActionError> {
    let children = read_dir_names_fd(dir_fd).map_err(|_| {
        ActionError::coded(error_code::ARCHIVE_INVALID, "read bundle directory failed")
    })?;

    for name in children {
        if name == "__MACOSX"
            || name.starts_with("._")
            || name.bytes().any(|b| b <= 0x1f || b == 0x7f)
        {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                format!(
                    "disallowed filename {} in extracted bundle",
                    bounded_label(&name, 64)
                ),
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
        let st = fstatat_nofollow(dir_fd, &name).map_err(|_| {
            ActionError::coded(error_code::ARCHIVE_INVALID, format!("stat {rel} failed"))
        })?;
        match st.st_mode & libc::S_IFMT {
            libc::S_IFLNK => {
                if let Some(uid) = expected_uid
                    && st.st_uid != uid
                {
                    return Err(ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        format!("{rel}: symlink owner mismatch"),
                    ));
                }
                if symlinks.allowed_bundle_prefixes.is_empty() {
                    return Err(ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        format!("{rel}: symlinks are not permitted in bundle"),
                    ));
                }
                let target = readlink_at_bounded(dir_fd, &name).map_err(|_| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        format!("{rel}: failed to read bounded symlink target"),
                    )
                })?;
                symlinks
                    .validate_link(&rel, &target)
                    .map_err(|msg| ActionError::coded(error_code::ARCHIVE_INVALID, msg))?;
                inventory.insert(
                    rel,
                    TreeEntry {
                        kind: EntryKind::Symlink { target },
                        mode: 0o777,
                    },
                );
            }
            libc::S_IFDIR => {
                let child_fd =
                    open_child_dir_nofollow(dir_fd, &name, expected_uid).map_err(|_| {
                        ActionError::coded(
                            error_code::ARCHIVE_INVALID,
                            format!("{rel}: unsafe or redirected directory in bundle"),
                        )
                    })?;
                let child_st = fstat_fd(child_fd.as_fd()).map_err(|_| {
                    ActionError::coded(error_code::ARCHIVE_INVALID, format!("stat {rel} failed"))
                })?;
                let mode = stat_mode_bits(&child_st);
                check_unix_mode(&rel, mode, true)?;
                inventory.insert(
                    rel.clone(),
                    TreeEntry {
                        kind: EntryKind::Dir,
                        mode,
                    },
                );
                walk_bundle_dir_fd(
                    child_fd.as_fd(),
                    &rel,
                    expected_uid,
                    symlinks,
                    inventory,
                    total_bytes,
                )?;
            }
            libc::S_IFREG => {
                let (mut file, file_st) =
                    open_child_file_nofollow(dir_fd, &name, expected_uid, true).map_err(|_| {
                        ActionError::coded(
                            error_code::ARCHIVE_INVALID,
                            format!("{rel}: unsafe, symlinked, or hardlinked file in bundle"),
                        )
                    })?;
                let mode = stat_mode_bits(&file_st);
                check_unix_mode(&rel, mode, false)?;
                let (size, sha256, is_macho, is_arm64_macho) = hash_and_inspect_reader(
                    &mut file,
                    total_bytes,
                    None,
                    error_code::ARCHIVE_INVALID,
                )?;
                inventory.insert(
                    rel,
                    TreeEntry {
                        kind: EntryKind::File {
                            size,
                            sha256,
                            is_macho,
                            is_arm64_macho,
                        },
                        mode,
                    },
                );
            }
            _ => {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    format!("{rel}: unsupported special file in bundle"),
                ));
            }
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

/// Streams a reader with a cumulative `MAX_EXTRACTED_BYTES` cap, computing SHA-256, Mach-O
/// header detection, and optionally mirroring the exact bytes to an immutable capture file.
fn hash_and_inspect_reader<R: io::Read>(
    reader: &mut R,
    total_bytes: &mut u64,
    mut capture: Option<&mut File>,
    err_code: &'static str,
) -> Result<(u64, String, bool, bool), ActionError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut header = [0u8; 8];
    let mut header_len = 0usize;
    let mut file_bytes = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|_| ActionError::coded(err_code, "failed to read bundle file"))?;
        if n == 0 {
            break;
        }
        let chunk_len = n as u64;
        file_bytes = file_bytes
            .checked_add(chunk_len)
            .ok_or_else(|| ActionError::coded(err_code, "bundle file size overflow"))?;
        *total_bytes = total_bytes
            .checked_add(chunk_len)
            .ok_or_else(|| ActionError::coded(err_code, "extracted bundle size overflow"))?;
        if *total_bytes > MAX_EXTRACTED_BYTES {
            return Err(ActionError::coded(
                err_code,
                format!("extracted bundle exceeds {MAX_EXTRACTED_BYTES} byte limit"),
            ));
        }
        if header_len < header.len() {
            let take = (header.len() - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        hasher.update(&buf[..n]);
        if let Some(dst) = capture.as_deref_mut() {
            dst.write_all(&buf[..n]).map_err(|_| {
                ActionError::coded(err_code, "failed to stage immutable bundle file")
            })?;
        }
    }
    let head = &header[..header_len];
    Ok((
        file_bytes,
        hex_digest(&hasher.finalize()),
        is_macho_header(head),
        is_arm64_macho(head),
    ))
}

/// Thin 64-bit little-endian arm64 Mach-O (`MH_MAGIC_64` + `CPU_TYPE_ARM64`), matching Station's
/// `release-lib.mjs` `isArm64MachO`.
pub(crate) fn is_arm64_macho(bytes: &[u8]) -> bool {
    bytes.len() >= 8
        && u32_le(bytes, 0) == Some(0xfeed_facf)
        && u32_le(bytes, 4) == Some(0x0100_000c)
}

/// Expected Mach-O `mach_header_64.filetype` for thin arm64 binaries verified during signing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExpectedMachoFileType {
    /// `MH_EXECUTE` (`2`): main app executables, `.appex` / nested `.app` executables, helper
    /// executables, and standalone signed binaries.
    Execute,
    /// `MH_DYLIB` (`6`): dynamic shared library helpers (`HelperKind::Dylib`).
    Dylib,
}

impl ExpectedMachoFileType {
    pub(super) const fn raw(self) -> u32 {
        match self {
            Self::Execute => 2,
            Self::Dylib => 6,
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Execute => "MH_EXECUTE",
            Self::Dylib => "MH_DYLIB",
        }
    }
}

/// Thin 64-bit little-endian arm64 Mach-O (`CPU_SUBTYPE_ARM64_ALL`) matching `expected` filetype,
/// consistent with [`retained_layout_for`].
pub(super) fn is_arm64_macho_filetype(bytes: &[u8], expected: ExpectedMachoFileType) -> bool {
    bytes.len() >= 32
        && is_arm64_macho(bytes)
        && u32_le(bytes, 8) == Some(0)
        && u32_le(bytes, 12) == Some(expected.raw())
}

/// Thin 64-bit little-endian arm64 `MH_EXECUTE` Mach-O (`CPU_SUBTYPE_ARM64_ALL`), matching
/// [`retained_layout_for`].
fn is_arm64_macho_execute(bytes: &[u8]) -> bool {
    is_arm64_macho_filetype(bytes, ExpectedMachoFileType::Execute)
}

/// Hard-capped byte reader preventing gzip bombs from decompressing past `remaining` bytes.
struct BoundedReader<R> {
    inner: R,
    remaining: u64,
}

impl<R> BoundedReader<R> {
    fn new(inner: R, limit: u64) -> Self {
        Self {
            inner,
            remaining: limit,
        }
    }

    fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: io::Read> io::Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8; 1];
            return match self.inner.read(&mut probe)? {
                0 => Ok(0),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "decompressed tar stream exceeded byte limit",
                )),
            };
        }
        let cap = usize::try_from(self.remaining)
            .unwrap_or(buf.len())
            .min(buf.len());
        let n = self.inner.read(&mut buf[..cap])?;
        self.remaining -= n as u64;
        Ok(n)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InspectedBinary {
    size: u64,
    sha256: String,
    mode: u32,
    is_arm64_execute: bool,
}

/// Validates a single optional macOS `bsdtar` PAX extended header on unsigned binary `tar.gz`
/// input. Refuses path/link/size/owner overrides and arbitrary extended attributes.
fn validate_benign_pax_header(raw: &[u8], err_code: &'static str) -> Result<(), ActionError> {
    const ALLOWED_PAX_KEYS: &[&str] = &[
        "mtime",
        "atime",
        "ctime",
        "LIBARCHIVE.creationtime",
        "LIBARCHIVE.xattr.com.apple.provenance",
        "SCHILY.xattr.com.apple.provenance",
    ];
    if raw.is_empty() {
        return Err(ActionError::coded(err_code, "empty PAX extended header"));
    }
    let mut rest = raw;
    while !rest.is_empty() {
        let Some(space) = rest.iter().position(|&b| b == b' ') else {
            return Err(ActionError::coded(
                err_code,
                "malformed PAX extended header record",
            ));
        };
        let len_str = std::str::from_utf8(&rest[..space])
            .map_err(|_| ActionError::coded(err_code, "invalid PAX record length"))?;
        if len_str.is_empty()
            || len_str.len() > 6
            || !len_str.bytes().all(|b| b.is_ascii_digit())
            || len_str.starts_with('0')
        {
            return Err(ActionError::coded(err_code, "invalid PAX record length"));
        }
        let rec_len: usize = len_str
            .parse()
            .map_err(|_| ActionError::coded(err_code, "invalid PAX record length"))?;
        if rec_len < space + 3 || rec_len > rest.len() {
            return Err(ActionError::coded(
                err_code,
                "truncated PAX extended header record",
            ));
        }
        let rec = &rest[..rec_len];
        if rec[rec_len - 1] != b'\n' {
            return Err(ActionError::coded(
                err_code,
                "PAX record missing newline terminator",
            ));
        }
        let body = &rec[space + 1..rec_len - 1];
        let Some(eq) = body.iter().position(|&b| b == b'=') else {
            return Err(ActionError::coded(
                err_code,
                "PAX record missing key=value separator",
            ));
        };
        let key = std::str::from_utf8(&body[..eq])
            .map_err(|_| ActionError::coded(err_code, "non-UTF-8 PAX header key"))?;
        if !ALLOWED_PAX_KEYS.contains(&key) {
            return Err(ActionError::coded(
                err_code,
                format!(
                    "disallowed PAX header key {} in binary tar.gz",
                    bounded_label(key, 64)
                ),
            ));
        }
        rest = &rest[rec_len..];
    }
    Ok(())
}

/// Streams a single standalone executable reader up to `limit`, computing SHA-256, thin arm64
/// `MH_EXECUTE` header detection, and optionally mirroring the bytes into an immutable file.
fn hash_and_inspect_binary_reader<R: io::Read>(
    reader: &mut R,
    mut capture: Option<&mut File>,
    limit: u64,
    err_code: &'static str,
) -> Result<(u64, String, bool), ActionError> {
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut header = [0u8; 32];
    let mut header_len = 0usize;
    let mut file_bytes = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|_| ActionError::coded(err_code, "failed to read binary from tar.gz"))?;
        if n == 0 {
            break;
        }
        let chunk_len = n as u64;
        file_bytes = file_bytes
            .checked_add(chunk_len)
            .ok_or_else(|| ActionError::coded(err_code, "binary size overflow"))?;
        if file_bytes > limit {
            return Err(ActionError::coded(
                err_code,
                format!("extracted binary exceeds {limit} byte limit"),
            ));
        }
        if header_len < header.len() {
            let take = (header.len() - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        hasher.update(&buf[..n]);
        if let Some(dst) = capture.as_deref_mut() {
            dst.write_all(&buf[..n]).map_err(|_| {
                ActionError::coded(err_code, "failed to stage immutable binary file")
            })?;
        }
    }
    Ok((
        file_bytes,
        hex_digest(&hasher.finalize()),
        is_arm64_macho_execute(&header[..header_len]),
    ))
}

/// Inspects an immutable single-binary `tar.gz` under `in/` for strict gzip framing (single
/// member, no trailing bytes, bounded decompression), strict tar containment (exact regular entry
/// `binary_name`, no links/path aliases/special files/unsafe modes, zero trailing non-zero bytes),
/// and streams the executable into an immutable root-owned capture file under `in/`.
fn inspect_and_baseline_tar_gz(
    scratch: &SigningScratch,
    in_tar_name: &str,
    binary_name: &str,
    expect_signed: bool,
    capture_in_name: &str,
) -> Result<InspectedBinary, ActionError> {
    let err_code = if expect_signed {
        error_code::VERIFY_FAILED
    } else {
        error_code::ARCHIVE_INVALID
    };
    let (file, st) = scratch
        .open_in_file(in_tar_name)
        .map_err(|_| ActionError::coded(err_code, "failed to open tar.gz archive"))?;
    let file_len = u64::try_from(st.st_size)
        .map_err(|_| ActionError::coded(err_code, "failed to stat tar.gz archive"))?;
    if !(20..=MAX_BINARY_ARCHIVE_BYTES).contains(&file_len) {
        return Err(ActionError::coded(
            err_code,
            format!("tar.gz archive length {file_len} is out of bounds"),
        ));
    }

    let mut buf_reader = BufReader::new(file);
    let head = buf_reader
        .fill_buf()
        .map_err(|_| ActionError::coded(err_code, "failed to read gzip header"))?;
    if head.len() < 3 || head[..3] != [0x1f, 0x8b, 0x08] {
        return Err(ActionError::coded(
            err_code,
            "input archive is not a valid deflate gzip stream",
        ));
    }

    let gz = GzDecoder::new(buf_reader);
    let bounded = BoundedReader::new(gz, MAX_BINARY_TAR_STREAM_BYTES);
    let mut archive = tar::Archive::new(bounded);

    let mut seen_pax = false;
    let mut inspected: Option<InspectedBinary> = None;

    {
        let entries = archive
            .entries()
            .map_err(|_| ActionError::coded(err_code, "not a valid tar archive"))?
            .raw(true);
        for raw_entry in entries {
            let mut entry =
                raw_entry.map_err(|_| ActionError::coded(err_code, "corrupt tar archive entry"))?;
            let entry_type = entry.header().entry_type();
            match entry_type {
                EntryType::XHeader => {
                    if expect_signed {
                        return Err(ActionError::coded(
                            err_code,
                            "signed tar.gz must not contain PAX extended headers",
                        ));
                    }
                    if seen_pax || inspected.is_some() {
                        return Err(ActionError::coded(
                            err_code,
                            "unexpected duplicate or trailing PAX header in tar.gz",
                        ));
                    }
                    let pax_size = entry.size();
                    if pax_size == 0 || pax_size > MAX_PAX_HEADER_BYTES {
                        return Err(ActionError::coded(
                            err_code,
                            "PAX extended header size out of bounds",
                        ));
                    }
                    let mut pax_bytes = Vec::with_capacity(usize::try_from(pax_size).unwrap_or(0));
                    entry
                        .read_to_end(&mut pax_bytes)
                        .map_err(|_| ActionError::coded(err_code, "failed to read PAX header"))?;
                    if pax_bytes.len() as u64 != pax_size {
                        return Err(ActionError::coded(
                            err_code,
                            "truncated PAX extended header",
                        ));
                    }
                    validate_benign_pax_header(&pax_bytes, err_code)?;
                    seen_pax = true;
                }
                EntryType::Regular => {
                    if inspected.is_some() {
                        return Err(ActionError::coded(
                            err_code,
                            format!("tar.gz must contain only {binary_name}"),
                        ));
                    }
                    let path_bytes = entry.path_bytes();
                    if path_bytes.as_ref() != binary_name.as_bytes() {
                        let shown = String::from_utf8_lossy(path_bytes.as_ref());
                        return Err(ActionError::coded(
                            err_code,
                            format!(
                                "{}: tar.gz entry path must be exact {binary_name}",
                                bounded_label(&shown, 96)
                            ),
                        ));
                    }
                    if let Some(ustar) = entry.header().as_ustar()
                        && ustar.prefix.iter().any(|&b| b != 0)
                    {
                        return Err(ActionError::coded(
                            err_code,
                            "tar.gz entry must not carry a ustar path prefix",
                        ));
                    }
                    if entry
                        .header()
                        .link_name_bytes()
                        .is_some_and(|link| !link.is_empty())
                    {
                        return Err(ActionError::coded(
                            err_code,
                            "tar.gz regular entry must not carry a link target",
                        ));
                    }
                    if entry.header().device_major().ok().flatten().unwrap_or(0) != 0
                        || entry.header().device_minor().ok().flatten().unwrap_or(0) != 0
                    {
                        return Err(ActionError::coded(
                            err_code,
                            "tar.gz regular entry must not carry device numbers",
                        ));
                    }
                    let raw_mode = entry.header().mode().map_err(|_| {
                        ActionError::coded(err_code, "tar.gz entry lacks Unix mode")
                    })?;
                    let perm = raw_mode & 0o7777;
                    check_unix_mode(binary_name, perm, false)
                        .map_err(|err| err.with_code(err_code))?;
                    if (perm & 0o777) != 0o755 {
                        return Err(ActionError::coded(
                            err_code,
                            format!(
                                "{binary_name}: executable mode is 0o{:o}, expected 0o755",
                                perm & 0o777
                            ),
                        ));
                    }
                    let declared_size = entry.size();
                    if declared_size == 0 || declared_size > MAX_BINARY_EXTRACTED_BYTES {
                        return Err(ActionError::coded(
                            err_code,
                            format!(
                                "{binary_name}: size {declared_size} outside 1..={MAX_BINARY_EXTRACTED_BYTES}"
                            ),
                        ));
                    }
                    let mut capture_file = scratch
                        .create_in_file(capture_in_name)
                        .map_err(|err| ActionError::coded(err_code, err))?;
                    let (actual_size, sha256, is_arm64_execute) = hash_and_inspect_binary_reader(
                        &mut entry,
                        Some(&mut capture_file),
                        MAX_BINARY_EXTRACTED_BYTES,
                        err_code,
                    )?;
                    if actual_size != declared_size {
                        return Err(ActionError::coded(
                            err_code,
                            "tar.gz entry size disagrees with header",
                        ));
                    }
                    scratch
                        .seal_in_file_fd(&capture_file)
                        .map_err(|err| ActionError::coded(err_code, err))?;
                    inspected = Some(InspectedBinary {
                        size: actual_size,
                        sha256,
                        mode: perm,
                        is_arm64_execute,
                    });
                }
                EntryType::Symlink | EntryType::Link => {
                    return Err(ActionError::coded(
                        err_code,
                        "symlinks and hardlinks are not accepted in binary tar.gz",
                    ));
                }
                _ => {
                    return Err(ActionError::coded(
                        err_code,
                        "unsupported tar entry type in binary tar.gz",
                    ));
                }
            }
        }
    }

    let Some(inspected) = inspected else {
        return Err(ActionError::coded(
            err_code,
            format!("tar.gz archive is missing {binary_name}"),
        ));
    };

    // Drain any remaining tar EOF zero-padding through GzDecoder so gzip CRC32/ISIZE is verified
    // and any smuggled non-zero data after tar EOF blocks is refused.
    let mut bounded = archive.into_inner();
    let mut pad_buf = [0u8; 8 * 1024];
    let mut zero_pad_bytes = 0usize;
    loop {
        let n = bounded
            .read(&mut pad_buf)
            .map_err(|_| ActionError::coded(err_code, "corrupt or truncated gzip/tar stream"))?;
        if n == 0 {
            break;
        }
        if pad_buf[..n].iter().any(|&b| b != 0) {
            return Err(ActionError::coded(
                err_code,
                "tar.gz contains trailing non-zero data after end-of-archive",
            ));
        }
        zero_pad_bytes = zero_pad_bytes.saturating_add(n);
        if zero_pad_bytes > MAX_TAR_TRAILER_ZERO_BYTES {
            return Err(ActionError::coded(
                err_code,
                "tar.gz trailing zero padding exceeds limit",
            ));
        }
    }

    // Refuse concatenated gzip members or trailing bytes after the single gzip trailer.
    let mut inner_file = bounded.into_inner().into_inner();
    let mut trailing = [0u8; 1];
    let trailing_n = inner_file
        .read(&mut trailing)
        .map_err(|_| ActionError::coded(err_code, "failed to verify gzip end-of-stream"))?;
    if trailing_n != 0 {
        return Err(ActionError::coded(
            err_code,
            "tar.gz contains trailing data or multiple gzip members",
        ));
    }

    Ok(inspected)
}

/// Walks an extracted standalone binary directory under `scratch.user_fd` using `O_NOFOLLOW` and
/// `fstat` (refusing symlinks, hardlinks, extra files, and owner mismatches) to bind `user/verify`
/// back to immutable `in/signed.tar.gz`.
fn scan_user_extracted_binary(
    scratch: &SigningScratch,
    user_subdir: &str,
    binary_name: &str,
) -> Result<InspectedBinary, ActionError> {
    let expected_uid = scratch.expected_user_uid();
    let subdir_fd = open_child_dir_nofollow(scratch.user_fd.as_fd(), user_subdir, expected_uid)
        .map_err(|_| {
            ActionError::coded(
                error_code::VERIFY_FAILED,
                "refused unsafe extracted directory in signing workspace",
            )
        })?;
    let top_entries = read_dir_names_fd(subdir_fd.as_fd()).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "failed to read extracted verification directory",
        )
    })?;
    if top_entries.len() != 1 || top_entries[0] != binary_name {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "re-extracted tar.gz must contain only {binary_name} (found {} entries)",
                top_entries.len()
            ),
        ));
    }
    let (mut file, st) =
        open_child_file_nofollow(subdir_fd.as_fd(), binary_name, expected_uid, true).map_err(
            |_| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{binary_name}: unsafe, symlinked, or hardlinked file during verify"),
                )
            },
        )?;
    let mode = stat_mode_bits(&st);
    check_unix_mode(binary_name, mode, false)
        .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
    if (mode & 0o777) != 0o755 {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "{binary_name}: re-extracted mode is 0o{:o}, expected 0o755",
                mode & 0o777
            ),
        ));
    }
    let (size, sha256, is_arm64_execute) = hash_and_inspect_binary_reader(
        &mut file,
        None,
        MAX_BINARY_EXTRACTED_BYTES,
        error_code::VERIFY_FAILED,
    )?;
    Ok(InspectedBinary {
        size,
        sha256,
        mode,
        is_arm64_execute,
    })
}

pub(crate) fn is_macho_header(bytes: &[u8]) -> bool {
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

/// Resolve capture paths from the immutable ZIP. The baseline and signed plists
/// must both match this same identity before their executables can be accepted.
struct SigningLayout {
    root: &'static str,
    app: BundleIdentity,
    helpers: Vec<(ApprovedHelper, HelperIdentity)>,
}

fn signing_layout(
    scratch: &SigningScratch,
    in_zip_name: &str,
    builtin_bundle: ApprovedBundle,
    order: &AppSignOrder,
) -> Result<SigningLayout, ActionError> {
    let (file, _st) = scratch.open_in_file(in_zip_name).map_err(|_| {
        ActionError::coded(error_code::ARCHIVE_INVALID, "failed to open zip archive")
    })?;
    let config = ZipConfig {
        archive_offset: ArchiveOffset::Known(0),
    };
    let archive = ZipArchive::with_config(config, file).map_err(|_| {
        ActionError::coded(error_code::ARCHIVE_INVALID, "not a valid plain zip archive")
    })?;
    let first_name = archive
        .file_names()
        .next()
        .and_then(Result::ok)
        .map(std::borrow::Cow::into_owned)
        .unwrap_or_default();
    let first_root = first_name.split('/').next().unwrap_or_default();
    let bundle = builtin_bundle;
    let root = bundle
        .identities()
        .iter()
        .filter(|app| app.bundle_id() == order.expected_bundle_id)
        .flat_map(|app| app.names().iter().copied())
        .find(|name| *name == first_root)
        .ok_or_else(|| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "unapproved archive root for ordered bundle",
            )
        })?;
    // Orbit.app keeps its ID and root across the executable rename. Only
    // approved paths are capture candidates. Any extra executable fails policy.
    let incompatible =
        || ActionError::coded(error_code::POLICY_VIOLATION, "incompatible bundle identity");
    let mut candidates =
        bundle.identities().iter().copied().filter(|app| {
            app.names().contains(&root) && app.bundle_id() == order.expected_bundle_id
        });
    let first = candidates.next().ok_or_else(incompatible)?;
    // Select capture paths only. Check archive containment before reporting
    // missing or unexpected executables in the baseline inventory.
    let app = candidates
        .find(|app| {
            let path = format!("{root}/{}", app.main_executable_path());
            archive.file_names().flatten().any(|name| name == path)
        })
        .unwrap_or(first);
    let builtin_helpers: Vec<ApprovedHelper> = order
        .helpers
        .iter()
        .map(|h| {
            h.as_builtin().ok_or_else(|| {
                ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "non-builtin helper is not permitted for legacy bundle fallback",
                )
            })
        })
        .collect::<Result<_, _>>()?;
    let roles = bundle
        .helper_layout(&builtin_helpers)
        .map_err(|_| incompatible())?;
    let helpers = roles
        .iter()
        .map(|&role| Ok((role, app.helper(role).ok_or_else(incompatible)?)))
        .collect::<Result<_, ActionError>>()?;
    Ok(SigningLayout { root, app, helpers })
}

fn validate_bundle_policy(
    inventory: &BTreeMap<String, TreeEntry>,
    builtin_bundle: ApprovedBundle,
    order: &AppSignOrder,
    layout: &SigningLayout,
    info_plist_xml: &str,
    allow_code_signature: bool,
) -> Result<(), ActionError> {
    let bundle = builtin_bundle;
    let signed_cef_runtime = order.signed_cef_runtime.as_ref();
    let plist = parse_top_level_plist_values(info_plist_xml)?;
    let check_plist = |key: &str, want: &str| -> Result<(), ActionError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(_) => Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("Info.plist {key} does not match expected policy value"),
            )),
            None => Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("Info.plist is missing required key {key}"),
            )),
        }
    };
    check_plist("CFBundleIdentifier", layout.app.bundle_id())?;
    check_plist("CFBundleExecutable", layout.app.executable_name())?;
    check_plist("CFBundlePackageType", "APPL")?;
    check_plist("CFBundleShortVersionString", &order.release_version)?;
    // Remote Control is bound to the verified CI commit by the ordered archive digest.
    if bundle != ApprovedBundle::RemoteControl
        || plist.all_keys.contains(bundle.source_commit_plist_key())
    {
        check_plist(bundle.source_commit_plist_key(), &order.source_commit)?;
    }
    // The historical Conn GPUI alias predates the display-name pin.
    if layout.root == layout.app.names()[0]
        && matches!(
            bundle,
            ApprovedBundle::ConnGpui | ApprovedBundle::RemoteControl
        )
        && let Some(display_name) = layout.root.strip_suffix(".app")
    {
        check_plist("CFBundleName", display_name)?;
        check_plist("CFBundleDisplayName", display_name)?;
    }
    match plist.strings.get("CFBundleIconFile").map(String::as_str) {
        None if bundle == ApprovedBundle::RemoteControl => {}
        Some(actual) if bundle.matches_icon_plist_value(actual) => {}
        Some(_) => {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "Info.plist CFBundleIconFile does not match expected policy value",
            ));
        }
        None => {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "Info.plist is missing required key CFBundleIconFile",
            ));
        }
    }

    match (
        bundle.requires_signed_cef_runtime(),
        bundle.cef_distribution_plist_keys(),
        signed_cef_runtime,
    ) {
        (true, Some(cef_keys), Some(cef)) => {
            cef.validate()
                .map_err(|err| ActionError::coded(error_code::POLICY_VIOLATION, err))?;
            // Reject any unexpected `Orbit*`, `*Cef*`, `*Chromium*`, or `*Bootstrap*` keys so
            // callers cannot smuggle untrusted URLs, extra Orbit metadata, or bootstrap markers
            // into signed Commander builds.
            for key in &plist.all_keys {
                let lower = key.to_ascii_lowercase();
                let is_approved_orbit_key = key == bundle.source_commit_plist_key()
                    || key == cef_keys.version
                    || key == cef_keys.archive_sha256
                    || key == cef_keys.archive_bytes;
                if !is_approved_orbit_key
                    && (lower.starts_with("orbit")
                        || lower.contains("cef")
                        || lower.contains("chromium")
                        || lower.contains("bootstrap"))
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "Info.plist contains unexpected key {}",
                            bounded_label(key, 64)
                        ),
                    ));
                }
            }
            check_plist(cef_keys.version, &cef.cef_version)?;
            if cef.signed_release_url().is_none() {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "Info.plist CEF version/platform has no static official GitHub release URL",
                ));
            }
            check_plist(cef_keys.archive_sha256, cef.archive_sha256.as_str())?;
            let Some(&archive_bytes) = plist.integers.get(cef_keys.archive_bytes) else {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "Info.plist is missing required integer key {}",
                        cef_keys.archive_bytes
                    ),
                ));
            };
            let expected_bytes = i64::try_from(cef.archive_bytes).map_err(|_| {
                ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "signed_cef_runtime archive_bytes exceeds plist integer range",
                )
            })?;
            if archive_bytes != expected_bytes {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "Info.plist {} integer {archive_bytes} does not match approved {expected_bytes}",
                        cef_keys.archive_bytes
                    ),
                ));
            }
        }
        (true, _, None) | (true, None, _) => {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "signed_cef_runtime binding is required for this bundle",
            ));
        }
        (false, _, Some(_)) => {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "signed_cef_runtime binding is not permitted for this bundle",
            ));
        }
        (false, _, None) => {
            for key in &plist.all_keys {
                if key == bundle.source_commit_plist_key() {
                    continue;
                }
                let lower = key.to_ascii_lowercase();
                if key != bundle.source_commit_plist_key()
                    && (lower.starts_with("orbit")
                        || lower.contains("cef")
                        || lower.contains("chromium")
                        || lower.contains("bootstrap"))
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "Info.plist contains disallowed key {}",
                            bounded_label(key, 64)
                        ),
                    ));
                }
            }
        }
    }

    let mut allowed_executables: BTreeSet<&str> = BTreeSet::new();
    allowed_executables.insert(layout.app.main_executable_path());
    let mut allowed_nested_bundles: BTreeSet<&str> = BTreeSet::new();
    for (_, helper) in &layout.helpers {
        allowed_executables.insert(helper.relative_path);
        if let Some(nested) = helper.nested_bundle_path {
            allowed_nested_bundles.insert(nested);
        }
    }

    for (rel, entry) in inventory {
        if !allow_code_signature && rel.split('/').any(|seg| seg == "_CodeSignature") {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "pre-existing signature metadata is not allowed in unsigned input",
            ));
        }

        match &entry.kind {
            EntryKind::Symlink { .. } => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "{}: symlinks are not permitted in bundle",
                        bounded_label(rel, 96)
                    ),
                ));
            }
            EntryKind::Dir => {
                if !allowed_nested_bundles.contains(rel.as_str())
                    && is_disallowed_nested_bundle_dir(rel)
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!(
                            "{}: nested code bundle outside policy",
                            bounded_label(rel, 96)
                        ),
                    ));
                }
            }
            EntryKind::File {
                is_macho,
                is_arm64_macho: is_arm64,
                ..
            } => {
                let is_exec_mode = (entry.mode & 0o111) != 0;
                let lower = rel.to_ascii_lowercase();
                let is_shared_lib = lower.ends_with(".dylib") || lower.ends_with(".so");
                if allowed_executables.contains(rel.as_str()) {
                    if !*is_arm64 {
                        return Err(ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            format!("{rel}: approved executable is not a thin arm64 Mach-O binary"),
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
                            "{}: unexpected executable or native binary outside signing policy",
                            bounded_label(rel, 96)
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

    // The headless Remote Control service ships its LaunchAgent instead of a dock icon.
    let launch_agent;
    let required_resource = if bundle == ApprovedBundle::RemoteControl {
        launch_agent = format!("Contents/Resources/{}.plist", layout.app.bundle_id());
        launch_agent.as_str()
    } else {
        bundle.icon_relative_path()
    };
    match inventory.get(required_resource) {
        Some(TreeEntry {
            kind: EntryKind::File { size, .. },
            ..
        }) if *size > 0 => {}
        _ => {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                format!("{required_resource}: required app resource is missing or empty in bundle"),
            ));
        }
    }

    if !allow_code_signature {
        let layout_roles: Vec<ApprovedHelper> =
            layout.helpers.iter().map(|(role, _)| *role).collect();
        for (first, second) in bundle.identical_presign_helper_pairs_in(&layout_roles) {
            let path = |role| {
                layout
                    .app
                    .helper(role)
                    .map(|h| h.relative_path)
                    .ok_or_else(|| {
                        ActionError::coded(error_code::POLICY_VIOLATION, "unapproved helper pair")
                    })
            };
            let first_rel = path(first)?;
            let second_rel = path(second)?;
            match (inventory.get(first_rel), inventory.get(second_rel)) {
                (
                    Some(TreeEntry {
                        kind:
                            EntryKind::File {
                                size: first_size,
                                sha256: first_sha,
                                ..
                            },
                        ..
                    }),
                    Some(TreeEntry {
                        kind:
                            EntryKind::File {
                                size: second_size,
                                sha256: second_sha,
                                ..
                            },
                        ..
                    }),
                ) if first_size == second_size && first_sha == second_sha => {}
                _ => {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        format!("{first_rel} and {second_rel} must have identical pre-sign bytes"),
                    ));
                }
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
    layout: &SigningLayout,
) -> Result<(), ActionError> {
    let mut allowed_executables: BTreeSet<&str> = BTreeSet::new();
    allowed_executables.insert(layout.app.main_executable_path());
    for (_, helper) in &layout.helpers {
        allowed_executables.insert(helper.relative_path);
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
                    is_arm64_macho,
                    ..
                },
            ) => {
                if allowed_executables.contains(rel.as_str()) {
                    if !*is_arm64_macho {
                        return Err(ActionError::coded(
                            error_code::VERIFY_FAILED,
                            format!("{rel}: signed executable is no longer a valid arm64 Mach-O"),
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

    let mut allowed_sig_dirs: Vec<String> = vec!["Contents/_CodeSignature".to_owned()];
    for (_, helper) in &layout.helpers {
        if let Some(nested) = helper.nested_bundle_path {
            allowed_sig_dirs.push(format!("{nested}/Contents/_CodeSignature"));
        }
    }

    for rel in signed.keys() {
        if baseline.contains_key(rel) {
            continue;
        }
        let under_sig_dir = allowed_sig_dirs.iter().any(|dir| {
            rel == dir
                || rel
                    .strip_prefix(dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        if !under_sig_dir {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{rel}: unexpected file added outside Contents/_CodeSignature"),
            ));
        }
    }

    for sig_dir in &allowed_sig_dirs {
        let code_resources = format!("{sig_dir}/CodeResources");
        match signed.get(&code_resources) {
            Some(TreeEntry {
                kind: EntryKind::File { size, .. },
                ..
            }) if *size > 0 => {}
            _ => {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{code_resources} missing or empty in signed bundle"),
                ));
            }
        }
    }
    Ok(())
}

/// Pair of original and signature-stripped (`codesign --remove-signature`) Mach-O executable bytes.
#[derive(Clone, Copy)]
struct ExecutablePair<'a> {
    original: &'a [u8],
    stripped: &'a [u8],
}

/// Proven thin arm64 Mach-O layout where `__LINKEDIT.vmsize` was page-rounded for a replaced code
/// signature and left in place by `codesign --remove-signature` (mirroring Station's
/// `conn/apps/server/tools/release/release-lib.mjs` `retainedLayout`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RetainedLayout {
    vm_size_offset: usize,
    slot_start: usize,
    padding_start: usize,
}

fn retained_layout_for(
    pair: ExecutablePair<'_>,
    expected_type: ExpectedMachoFileType,
) -> Option<RetainedLayout> {
    const PAGE: usize = 16_384;
    const PAGE_U64: u64 = 16_384;
    const TEXT_NAME: [u8; 16] = *b"__TEXT\0\0\0\0\0\0\0\0\0\0";
    const LINKEDIT_NAME: [u8; 16] = *b"__LINKEDIT\0\0\0\0\0\0";

    let file = pair.original;
    let stripped = pair.stripped;
    if file.len() < 32
        || !is_arm64_macho(file)
        || u32_le(file, 8) != Some(0) // CPU_SUBTYPE_ARM64_ALL
        || u32_le(file, 12) != Some(expected_type.raw())
    {
        return None;
    }
    let count = u32_le(file, 16)?;
    let sizeofcmds = usize::try_from(u32_le(file, 20)?).ok()?;
    let end = 32usize.checked_add(sizeofcmds)?;
    if end > stripped.len() || end > file.len() {
        return None;
    }

    let mut at = 32usize;
    let mut segment_end = 0usize;
    let mut vm_end = 0u64;
    let mut linkedit: Option<(usize, usize)> = None;
    let mut signature: Option<usize> = None;

    for _ in 0..count {
        if at.checked_add(8)? > end {
            return None;
        }
        let cmd = u32_le(file, at)?;
        let size = usize::try_from(u32_le(file, at + 4)?).ok()?;
        if size < 8 || !size.is_multiple_of(8) || at.checked_add(size)? > end {
            return None;
        }
        if cmd == 0x19 {
            // LC_SEGMENT_64
            let nsects = usize::try_from(u32_le(file, at + 64)?).ok()?;
            let expected_size = 72usize.checked_add(nsects.checked_mul(80)?)?;
            if linkedit.is_some() || size < 72 || size != expected_size {
                return None;
            }
            let address = u64_le(file, at + 24)?;
            let allocation = u64_le(file, at + 32)?;
            let start = usize::try_from(u64_le(file, at + 40)?).ok()?;
            let length = usize::try_from(u64_le(file, at + 48)?).ok()?;
            let end_off = start.checked_add(length)?;
            if start != segment_end || !start.is_multiple_of(PAGE) || end_off > file.len() {
                return None;
            }
            if address < vm_end
                || !address.is_multiple_of(PAGE_U64)
                || allocation < u64::try_from(length).ok()?
            {
                return None;
            }
            vm_end = address.checked_add(allocation)?;
            segment_end = end_off;
            let name = file.get(at + 8..at + 24)?;
            if start == 0 && length > 0 && (name != TEXT_NAME || length < end) {
                return None;
            }
            if name == LINKEDIT_NAME {
                if size != 72 || start < end || start >= stripped.len() || segment_end != file.len()
                {
                    return None;
                }
                let length_u64 = u64::try_from(length).ok()?;
                let rounded = length_u64
                    .checked_add(PAGE_U64 - 1)?
                    .checked_div(PAGE_U64)?
                    .checked_mul(PAGE_U64)?;
                if allocation != rounded {
                    return None;
                }
                if u32_le(file, at + 56) != Some(1) || u32_le(file, at + 60) != Some(1) {
                    return None;
                }
                linkedit = Some((at, start));
            }
        } else if cmd == 0x1d {
            // LC_CODE_SIGNATURE, last command and last data in __LINKEDIT.
            if size != 16 || at + size != end {
                return None;
            }
            signature = Some(at);
        }
        at += size;
    }
    let (linkedit_cmd, linkedit_start) = linkedit?;
    let sig_cmd = signature?;
    if at != end {
        return None;
    }

    let offset = usize::try_from(u32_le(file, sig_cmd + 8)?).ok()?;
    let sig_size = usize::try_from(u32_le(file, sig_cmd + 12)?).ok()?;
    let aligned_stripped = stripped.len().checked_add(15)? & !15usize;
    if offset != aligned_stripped
        || sig_size < 12
        || offset.checked_add(sig_size)? != file.len()
        || file
            .get(stripped.len()..offset)?
            .iter()
            .any(|&byte| byte != 0)
    {
        return None;
    }

    // Bound the big-endian SuperBlob (CSMAGIC_EMBEDDED_SIGNATURE) and its blob index.
    if u32_be(file, offset) != Some(0xfade_0cc0) {
        return None;
    }
    let used = usize::try_from(u32_be(file, offset + 4)?).ok()?;
    let blobs = usize::try_from(u32_be(file, offset + 8)?).ok()?;
    let min_used = 12usize.checked_add(blobs.checked_mul(8)?)?;
    if blobs == 0 || used < min_used || used > sig_size {
        return None;
    }

    // Reproduce `codesign --remove-signature` byte-for-byte on the header + load commands.
    if file.get(end..stripped.len())? != stripped.get(end..)? {
        return None;
    }
    let mut expected = file.get(0..end)?.to_vec();
    expected[16..20].copy_from_slice(&count.checked_sub(1)?.to_le_bytes());
    let new_sizeofcmds = u32::try_from(sizeofcmds.checked_sub(16)?).ok()?;
    expected[20..24].copy_from_slice(&new_sizeofcmds.to_le_bytes());
    expected[sig_cmd..end].fill(0);
    let new_linkedit_filesize = u64::try_from(stripped.len().checked_sub(linkedit_start)?).ok()?;
    expected[linkedit_cmd + 48..linkedit_cmd + 56]
        .copy_from_slice(&new_linkedit_filesize.to_le_bytes());
    let matches_header = if expected.as_slice() == stripped.get(0..end)? {
        true
    } else {
        let shrunk_vmsize = new_linkedit_filesize
            .checked_add(PAGE_U64 - 1)?
            .checked_div(PAGE_U64)?
            .checked_mul(PAGE_U64)?;
        expected[linkedit_cmd + 32..linkedit_cmd + 40]
            .copy_from_slice(&shrunk_vmsize.to_le_bytes());
        expected.as_slice() == stripped.get(0..end)?
    };
    if !matches_header {
        return None;
    }

    Some(RetainedLayout {
        vm_size_offset: linkedit_cmd + 32,
        slot_start: offset,
        padding_start: offset.checked_add(used)?,
    })
}

/// Compares unsigned and signed executables after `codesign --remove-signature`, always proving
/// that both stripped outputs derive byte-for-byte from their immutable originals and match
/// `expected_type` (`MH_EXECUTE` or `MH_DYLIB`).
fn same_executable_for(
    unsigned: ExecutablePair<'_>,
    signed: ExecutablePair<'_>,
    expected_type: ExpectedMachoFileType,
) -> bool {
    let a = unsigned.stripped;
    let b = signed.stripped;
    if a.len() != b.len() || !is_arm64_macho_filetype(a, expected_type) {
        return false;
    }
    // Always prove `signed.stripped` was produced from the immutable `signed.original` by removing
    // only `LC_CODE_SIGNATURE`, preventing a substituted `compare/` file from forging `a == b`.
    let Some(candidate) = retained_layout_for(signed, expected_type) else {
        return false;
    };
    let linker = if unsigned.original == unsigned.stripped {
        None
    } else {
        let Some(layout) = retained_layout_for(unsigned, expected_type) else {
            return false;
        };
        Some(layout)
    };
    // codesign can leave bytes from the old signature after the new SuperBlob; only the baseline
    // unsigned executable may supply residue, and the baseline's own tail must be zero.
    if let Some(linker) = linker {
        if linker.slot_start != candidate.slot_start
            || linker.vm_size_offset != candidate.vm_size_offset
        {
            return false;
        }
        if unsigned
            .original
            .get(linker.padding_start..)
            .is_none_or(|tail| tail.iter().any(|&byte| byte != 0))
        {
            return false;
        }
        for (i, &byte) in signed
            .original
            .iter()
            .enumerate()
            .skip(candidate.padding_start)
        {
            if byte != 0 && unsigned.original.get(i).copied() != Some(byte) {
                return false;
            }
        }
    } else if signed
        .original
        .get(candidate.padding_start..)
        .is_none_or(|tail| tail.iter().any(|&byte| byte != 0))
    {
        return false;
    }
    if a == b {
        return true;
    }
    let offset = candidate.vm_size_offset;
    a.get(0..offset) == b.get(0..offset) && a.get(offset + 8..) == b.get(offset + 8..)
}

#[cfg(test)]
fn same_executable(unsigned: ExecutablePair<'_>, signed: ExecutablePair<'_>) -> bool {
    same_executable_for(unsigned, signed, ExpectedMachoFileType::Execute)
}

/// Verifies every signed executable (main binary + every approved helper) matches its immutable
/// unsigned baseline byte-for-byte after `codesign --remove-signature` (modulo proven
/// `__LINKEDIT.vmsize` page rounding), enforcing each target's expected Mach-O `filetype`
/// (`MH_EXECUTE` vs `MH_DYLIB`). All mutable copies and `chmod`s run as `primary_user`.
fn verify_signed_executables_typed(
    tools: ToolContext<'_>,
    scratch: &SigningScratch,
    baseline: &BTreeMap<String, TreeEntry>,
    verified: &BTreeMap<String, TreeEntry>,
    executables: &[(String, ExpectedMachoFileType)],
) -> Result<(), ActionError> {
    for (idx, (rel, expected_type)) in executables.iter().enumerate() {
        let Some(TreeEntry {
            kind:
                EntryKind::File {
                    sha256: baseline_sha,
                    ..
                },
            ..
        }) = baseline.get(rel)
        else {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{rel}: missing baseline executable digest"),
            ));
        };
        let Some(TreeEntry {
            kind:
                EntryKind::File {
                    sha256: verified_sha,
                    ..
                },
            ..
        }) = verified.get(rel)
        else {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{rel}: missing signed executable digest"),
            ));
        };

        let baseline_in_name = format!("baseline-exe-{idx}");
        let signed_in_name = format!("signed-exe-{idx}");
        let unsigned_orig = scratch
            .read_in_file(&baseline_in_name, MAX_EXTRACTED_BYTES)
            .map_err(|_| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: failed to read baseline executable"),
                )
            })?;
        let signed_orig = scratch
            .read_in_file(&signed_in_name, MAX_EXTRACTED_BYTES)
            .map_err(|_| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: failed to read signed executable"),
                )
            })?;
        if hex_digest(&Sha256::digest(&unsigned_orig)) != *baseline_sha
            || hex_digest(&Sha256::digest(&signed_orig)) != *verified_sha
        {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{rel}: immutable executable differs from archive digest"),
            ));
        }

        let baseline_in_path = scratch.in_file_path(&baseline_in_name);
        let signed_in_path = scratch.in_file_path(&signed_in_name);
        let u_strip_name = format!("unsigned-strip-{idx}");
        let s_strip_name = format!("signed-strip-{idx}");
        let unsigned_stripped_path = scratch.compare_dir.join(&u_strip_name);
        let signed_stripped_path = scratch.compare_dir.join(&s_strip_name);

        let baseline_in_str = path_str(&baseline_in_path, error_code::VERIFY_FAILED)?;
        let signed_in_str = path_str(&signed_in_path, error_code::VERIFY_FAILED)?;
        let u_strip_str = path_str(&unsigned_stripped_path, error_code::VERIFY_FAILED)?;
        let s_strip_str = path_str(&signed_stripped_path, error_code::VERIFY_FAILED)?;

        // Stage writable scratch copies strictly as primary_user (no privileged copy/chmod).
        tools.run(
            CP_PATH,
            &[baseline_in_str, u_strip_str],
            QUICK_TOOL_TIMEOUT,
            error_code::VERIFY_FAILED,
            "stage baseline executable for comparison",
        )?;
        tools.run(
            CP_PATH,
            &[signed_in_str, s_strip_str],
            QUICK_TOOL_TIMEOUT,
            error_code::VERIFY_FAILED,
            "stage signed executable for comparison",
        )?;
        tools.run(
            CHMOD_PATH,
            &["0700", u_strip_str, s_strip_str],
            QUICK_TOOL_TIMEOUT,
            error_code::VERIFY_FAILED,
            "chmod comparison executables",
        )?;
        tools.run(
            CODESIGN_PATH,
            &["--remove-signature", u_strip_str],
            QUICK_TOOL_TIMEOUT,
            error_code::VERIFY_FAILED,
            "codesign remove-signature baseline",
        )?;
        tools.run(
            CODESIGN_PATH,
            &["--remove-signature", s_strip_str],
            QUICK_TOOL_TIMEOUT,
            error_code::VERIFY_FAILED,
            "codesign remove-signature signed",
        )?;

        let unsigned_stripped = scratch
            .read_user_file(&["compare", &u_strip_name], MAX_EXTRACTED_BYTES)
            .map_err(|_| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: failed to safely read stripped baseline executable"),
                )
            })?;
        let signed_stripped = scratch
            .read_user_file(&["compare", &s_strip_name], MAX_EXTRACTED_BYTES)
            .map_err(|_| {
                ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("{rel}: failed to safely read stripped signed executable"),
                )
            })?;

        if !same_executable_for(
            ExecutablePair {
                original: &unsigned_orig,
                stripped: &unsigned_stripped,
            },
            ExecutablePair {
                original: &signed_orig,
                stripped: &signed_stripped,
            },
            *expected_type,
        ) {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("{rel}: executable differs beyond its signature"),
            ));
        }
    }
    Ok(())
}

/// Verifies every signed executable matches its immutable unsigned baseline as an `MH_EXECUTE`
/// binary after `codesign --remove-signature` (modulo proven `__LINKEDIT.vmsize` page rounding).
fn verify_signed_executables(
    tools: ToolContext<'_>,
    scratch: &SigningScratch,
    baseline: &BTreeMap<String, TreeEntry>,
    verified: &BTreeMap<String, TreeEntry>,
    executables: &[String],
) -> Result<(), ActionError> {
    let typed: Vec<(String, ExpectedMachoFileType)> = executables
        .iter()
        .map(|rel| (rel.clone(), ExpectedMachoFileType::Execute))
        .collect();
    verify_signed_executables_typed(tools, scratch, baseline, verified, &typed)
}

/// Parsed top-level keys plus `<string>` and `<integer>` values (and optional
/// `NSExtension.NSExtensionPointIdentifier`) from an XML property list.
pub(crate) struct TopLevelPlistValues {
    pub(crate) all_keys: BTreeSet<String>,
    pub(crate) strings: BTreeMap<String, String>,
    pub(crate) integers: BTreeMap<String, i64>,
    pub(crate) ns_extension_point: Option<String>,
}

/// Parses top-level `<key>...</key><string>...</string>` pairs from an XML property list while
/// rejecting duplicate `<key>` entries at every `<dict>` depth and extracting nested
/// `NSExtension.NSExtensionPointIdentifier` when present.
pub(crate) fn parse_top_level_plist_strings(
    xml: &str,
) -> Result<BTreeMap<String, String>, ActionError> {
    parse_top_level_plist_values(xml).map(|values| values.strings)
}

fn contains_xml_entity_declaration(xml: &str) -> bool {
    let bytes = xml.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'<' && bytes[i + 1] == b'!' {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes
                .get(j..j + 6)
                .is_some_and(|w| w.eq_ignore_ascii_case(b"entity"))
                && bytes
                    .get(j + 6)
                    .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'%')
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

pub(crate) fn parse_top_level_plist_values(xml: &str) -> Result<TopLevelPlistValues, ActionError> {
    if contains_xml_entity_declaration(xml) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Info.plist contains forbidden XML ENTITY declaration",
        ));
    }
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

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Frame {
        Dict,
        Array,
    }

    let mut cursor = 0usize;
    let mut frames: Vec<Frame> = Vec::new();
    let mut dict_key_stacks: Vec<BTreeSet<String>> = Vec::new();
    let mut seen_root_dict = false;
    let mut pending_key: Option<String> = None;
    let mut in_ns_extension = false;
    let mut ns_extension_key: Option<String> = None;
    let mut ns_extension_point: Option<String> = None;
    let mut seen_top_keys = BTreeSet::new();
    let mut strings = BTreeMap::new();
    let mut integers = BTreeMap::new();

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
        let depth = frames.len();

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
                    if pending_key.as_deref() == Some("NSExtension") {
                        in_ns_extension = true;
                    }
                    pending_key.take();
                } else if in_ns_extension && depth == 2 {
                    ns_extension_key.take();
                }
                frames.push(Frame::Dict);
                dict_key_stacks.push(BTreeSet::new());
            }
            "/dict" => {
                if frames.pop() != Some(Frame::Dict) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unbalanced </dict> in Info.plist",
                    ));
                }
                dict_key_stacks.pop();
                if in_ns_extension && frames.len() == 1 {
                    in_ns_extension = false;
                    ns_extension_key = None;
                }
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
                } else if in_ns_extension && depth == 2 {
                    ns_extension_key.take();
                }
                frames.push(Frame::Array);
            }
            "/array" => {
                if frames.len() <= 1 || frames.pop() != Some(Frame::Array) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unbalanced </array> in Info.plist",
                    ));
                }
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
                } else if in_ns_extension && depth == 2 {
                    ns_extension_key.take();
                }
            }
            "key" => {
                if frames.last() != Some(&Frame::Dict) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "unexpected <key> outside <dict> in Info.plist",
                    ));
                }
                let (content, next) = read_xml_text_until(s, cursor, "</key>")?;
                cursor = next;
                let key = unescape_xml(content)?;
                if let Some(current_keys) = dict_key_stacks.last_mut()
                    && !current_keys.insert(key.clone())
                {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        if depth == 1 {
                            "Info.plist lists a duplicate top-level key"
                        } else {
                            "Info.plist lists a duplicate nested dict key"
                        },
                    ));
                }
                if depth == 1 {
                    seen_top_keys.insert(key.clone());
                    pending_key = Some(key);
                } else if in_ns_extension && depth == 2 {
                    ns_extension_key = Some(key);
                }
            }
            "string" => {
                let (content, next) = read_xml_text_until(s, cursor, "</string>")?;
                cursor = next;
                if depth == 1
                    && let Some(key) = pending_key.take()
                {
                    strings.insert(key, unescape_xml(content)?);
                } else if in_ns_extension
                    && depth == 2
                    && ns_extension_key.take().as_deref() == Some("NSExtensionPointIdentifier")
                {
                    ns_extension_point = Some(unescape_xml(content)?);
                }
            }
            "string/" => {
                if depth == 1
                    && let Some(key) = pending_key.take()
                {
                    strings.insert(key, String::new());
                } else if in_ns_extension
                    && depth == 2
                    && ns_extension_key.take().as_deref() == Some("NSExtensionPointIdentifier")
                {
                    ns_extension_point = Some(String::new());
                }
            }
            "integer" => {
                let (content, next) = read_xml_text_until(s, cursor, "</integer>")?;
                cursor = next;
                if depth == 1
                    && let Some(key) = pending_key.take()
                {
                    let parsed = content.trim().parse::<i64>().map_err(|_| {
                        ActionError::coded(
                            error_code::POLICY_VIOLATION,
                            "Info.plist contains invalid integer value",
                        )
                    })?;
                    integers.insert(key, parsed);
                } else if in_ns_extension && depth == 2 {
                    ns_extension_key.take();
                }
            }
            "real" | "data" | "date" => {
                let closing = format!("</{tag}>");
                let (_, next) = read_xml_text_until(s, cursor, &closing)?;
                cursor = next;
                if depth == 1 {
                    pending_key.take();
                } else if in_ns_extension && depth == 2 {
                    ns_extension_key.take();
                }
            }
            _ => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "unexpected XML tag in Info.plist",
                ));
            }
        }
    }

    if !seen_root_dict || !frames.is_empty() {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Info.plist has unbalanced structure",
        ));
    }
    Ok(TopLevelPlistValues {
        all_keys: seen_top_keys,
        strings,
        integers,
        ns_extension_point,
    })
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
                    "unsupported XML entity in Info.plist",
                ));
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Verifies `codesign -dvv` output for `expected_team_id`, Developer ID Application chain,
/// hardened runtime, secure timestamp, and exact `Identifier`.
pub(crate) fn verify_signature_details(
    details: &str,
    expected_identifier: &str,
    expected_team_id: &str,
) -> Result<(), ActionError> {
    verify_signature_details_inner(details, Some(expected_identifier), expected_team_id)
}

/// Verifies `codesign -dvv` output for `expected_team_id`, Developer ID Application chain,
/// hardened runtime, secure timestamp, and a single non-empty `Identifier` (used for nested
/// helpers and Mach-O binaries in Team-ID trust-anchor mode).
pub(crate) fn verify_team_signature_details(
    details: &str,
    expected_team_id: &str,
) -> Result<(), ActionError> {
    verify_signature_details_inner(details, None, expected_team_id)
}

fn verify_signature_details_inner(
    details: &str,
    expected_identifier: Option<&str>,
    expected_team_id: &str,
) -> Result<(), ActionError> {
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
    match expected_identifier {
        Some(expected) => {
            if identifiers.len() != 1 || identifiers[0] != expected {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    format!("signed Identifier did not match expected {expected}"),
                ));
            }
        }
        None => {
            if identifiers.len() != 1 || identifiers[0].trim().is_empty() {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "signed target is missing a valid Identifier",
                ));
            }
        }
    }
    if teams.len() != 1 || teams[0] != expected_team_id {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("signed TeamIdentifier did not match trusted team {expected_team_id}"),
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
    let leaf_suffix = format!(" ({expected_team_id})");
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
                "unexpected Developer ID authority chain (expected Apple Developer ID Application chain for team {expected_team_id})"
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
            "embedded designated requirement did not match approved Developer ID requirement",
        ));
    }
    Ok(())
}

/// Builds the closed-policy entitlements XML plist for a signing target.
///
/// Only `[ALLOW_JIT_ENTITLEMENT]` (`com.apple.security.cs.allow-jit = true`, restricted to
/// `ApprovedHelper::ConnCefRenderer`) produces a plist; an empty slice returns `Ok(None)` so
/// `--entitlements` is omitted, and any other entitlement key is rejected fail-closed.
fn build_entitlements_plist(allowed_entitlements: &[&str]) -> Result<Option<Vec<u8>>, ActionError> {
    match allowed_entitlements {
        [] => Ok(None),
        [key] if *key == ALLOW_JIT_ENTITLEMENT => Ok(Some(
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>{ALLOW_JIT_ENTITLEMENT}</key>
    <true/>
</dict>
</plist>
"#
            )
            .into_bytes(),
        )),
        _ => Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "requested entitlement set is outside closed signing policy",
        )),
    }
}

/// Verifies `codesign -d --entitlements - --xml` stdout matches the exact closed entitlement set
/// for the signed target (either zero entitlements, or ONLY `com.apple.security.cs.allow-jit=true`
/// for `ApprovedHelper::ConnCefRenderer`). Library validation is never disabled.
fn verify_expected_entitlements(
    stdout: &str,
    expected_entitlements: &[&str],
) -> Result<(), ActionError> {
    match expected_entitlements {
        [] => verify_no_entitlements(stdout),
        [key] if *key == ALLOW_JIT_ENTITLEMENT => verify_allow_jit_only_entitlements(stdout),
        _ => Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "expected entitlement set is outside closed signing policy",
        )),
    }
}

/// Verifies `codesign -d --entitlements - --xml` stdout grants ONLY
/// `com.apple.security.cs.allow-jit = true` and zero other entitlements.
fn verify_allow_jit_only_entitlements(stdout: &str) -> Result<(), ActionError> {
    let text = stdout.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("signed binary is missing required {ALLOW_JIT_ENTITLEMENT} entitlement"),
        ));
    }
    let Some(plist_pos) = text.find("<plist") else {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "entitlements output is not an XML property list",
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
    let s = after_open[tag_end + 1..close_pos].trim();

    let mut cursor = 0usize;
    let mut depth = 0usize;
    let mut seen_root_dict = false;
    let mut pending_key: Option<String> = None;
    let mut entries: BTreeMap<String, bool> = BTreeMap::new();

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
                    error_code::VERIFY_FAILED,
                    "unterminated XML comment in entitlements property list",
                ));
            };
            cursor += end + 3;
            continue;
        }
        if !s[cursor..].starts_with('<') {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "unexpected character data in entitlements property list",
            ));
        }
        let Some(tag_end_rel) = s[cursor..].find('>') else {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                "unterminated XML tag in entitlements property list",
            ));
        };
        let tag = s[cursor + 1..cursor + tag_end_rel].trim();
        cursor += tag_end_rel + 1;

        match tag {
            "dict" => {
                if depth == 0 {
                    if seen_root_dict {
                        return Err(ActionError::coded(
                            error_code::VERIFY_FAILED,
                            "entitlements property list has multiple root dicts",
                        ));
                    }
                    seen_root_dict = true;
                } else {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "entitlements property list contains disallowed nested dict",
                    ));
                }
                depth += 1;
            }
            "/dict" => {
                if depth == 0 || pending_key.is_some() {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "malformed entitlements dict structure",
                    ));
                }
                depth -= 1;
            }
            "dict/" => {
                if depth == 0 {
                    seen_root_dict = true;
                } else {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "entitlements property list contains disallowed nested dict",
                    ));
                }
            }
            "key" => {
                if depth != 1 || pending_key.is_some() {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "unexpected <key> in entitlements property list",
                    ));
                }
                let (content, next) = read_xml_text_until(s, cursor, "</key>")
                    .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
                cursor = next;
                let key = unescape_xml(content)
                    .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
                if entries.contains_key(&key) {
                    return Err(ActionError::coded(
                        error_code::POLICY_VIOLATION,
                        "entitlements property list contains duplicate key",
                    ));
                }
                pending_key = Some(key);
            }
            "true/" => {
                let Some(key) = pending_key.take() else {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "unexpected <true/> without key in entitlements property list",
                    ));
                };
                entries.insert(key, true);
            }
            "false/" => {
                let Some(key) = pending_key.take() else {
                    return Err(ActionError::coded(
                        error_code::VERIFY_FAILED,
                        "unexpected <false/> without key in entitlements property list",
                    ));
                };
                entries.insert(key, false);
            }
            "string" | "integer" | "real" | "data" | "date" | "array" | "string/" | "array/" => {
                return Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    "signed binary carries non-boolean entitlement outside policy",
                ));
            }
            _ => {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "unexpected XML tag in entitlements property list",
                ));
            }
        }
    }

    if !seen_root_dict || depth != 0 || pending_key.is_some() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "entitlements property list has unbalanced structure",
        ));
    }

    if entries.len() == 1 && entries.get(ALLOW_JIT_ENTITLEMENT) == Some(&true) {
        Ok(())
    } else {
        Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("signed binary entitlements must contain only {ALLOW_JIT_ENTITLEMENT}=true"),
        ))
    }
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

/// Shared execution context for invoking fixed macOS system tools as `primary_user`
/// via mandatory privilege drop.
#[derive(Clone, Copy)]
struct ToolContext<'a> {
    runner: &'a dyn ToolRunner,
    user: &'a SigningUser,
    tmp_dir: &'a Path,
}

/// Detects macOS Security.framework non-interactive Keychain refusal patterns in captured tool
/// output without exposing the raw tool text in errors or logs.
pub(crate) fn is_keychain_interaction_refused(out: &ToolOutput) -> bool {
    let check = |text: &str| {
        let lower = text.to_ascii_lowercase();
        lower.contains("errsecinteractionnotallowed")
            || lower.contains("user interaction is not allowed")
            || lower.contains("no keychain is available")
            || lower.contains("keychain cannot be found")
            || lower.contains("errsecinternalcomponent")
    };
    check(&out.stderr) || check(&out.stdout)
}

impl ToolContext<'_> {
    fn run_raw(
        self,
        tool: &str,
        args: &[&str],
        timeout: Duration,
        failure_code: &'static str,
        context: &str,
    ) -> Result<ToolOutput, ActionError> {
        let argv = build_tool_argv(self.user, self.tmp_dir, tool, args);
        self.runner.run(&argv, timeout).map_err(|err| match err {
            ToolRunError::Cancelled => orbit_proto::rpc::cancelled(),
            ToolRunError::Failed(detail) => {
                ActionError::coded(failure_code, format!("{context}: {detail}"))
            }
        })
    }

    fn run(
        self,
        tool: &str,
        args: &[&str],
        timeout: Duration,
        failure_code: &'static str,
        context: &str,
    ) -> Result<ToolOutput, ActionError> {
        let out = self.run_raw(tool, args, timeout, failure_code, context)?;
        if out.success {
            Ok(out)
        } else {
            let code = out
                .code
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            if matches!(tool, SECURITY_PATH | CODESIGN_PATH)
                && is_keychain_interaction_refused(&out)
            {
                return Err(ActionError::coded(
                    error_code::SESSION_UNAVAILABLE,
                    format!(
                        "{context} failed: non-interactive keychain access unavailable (exit status {code})"
                    ),
                ));
            }
            // Never echo raw tool stdout/stderr into ActionError, receipts, or logs.
            Err(ActionError::coded(
                failure_code,
                format!("{context} failed (exit status {code})"),
            ))
        }
    }
}

fn verify_signed_target(
    tools: ToolContext<'_>,
    target: &Path,
    expected_identifier: &str,
    expected_team_id: &str,
    expected_requirement: &str,
    expected_entitlements: &[&str],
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
    verify_signature_details(&combined_details, expected_identifier, expected_team_id)?;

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
    verify_expected_entitlements(&ent_out.stdout, expected_entitlements)?;
    Ok(())
}

/// Checks whether this signing order has been cancelled via `operation.cancel` or expired.
pub(crate) fn check_not_fenced(controls: &RunControls) -> Result<(), ActionError> {
    if controls
        .cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Acquire))
    {
        return Err(orbit_proto::rpc::cancelled());
    }
    if controls
        .expires_at
        .is_some_and(|deadline| Utc::now() > deadline)
    {
        return Err(ActionError::coded(
            "operation.expired",
            "signing order expired before completion; send a fresh signing order",
        ));
    }
    Ok(())
}

/// Executes one sealed `macos.app_sign` order end-to-end with default fencing controls.
#[cfg(test)]
pub(crate) fn run(
    host: &HostState,
    objects: &dyn ObjectChannel,
    runner: &dyn ToolRunner,
    params: &Value,
) -> Result<Value, ActionError> {
    run_with_controls(host, objects, runner, params, &RunControls::default())
}

/// Executes one sealed `macos.app_sign` order end-to-end with cancellation/expiry fencing and
/// returns its serialized [`AppSignReceipt`]. Every error diagnostic is sanitized and strictly
/// bounded before leaving this boundary.
pub(crate) fn run_with_controls(
    host: &HostState,
    objects: &dyn ObjectChannel,
    runner: &dyn ToolRunner,
    params: &Value,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    run_with_controls_inner(host, objects, runner, params, controls).map_err(sanitize_error)
}

fn run_with_controls_inner(
    host: &HostState,
    objects: &dyn ObjectChannel,
    runner: &dyn ToolRunner,
    params: &Value,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    check_not_fenced(controls)?;

    let order: SignOrder = serde_json::from_value(params.clone()).map_err(|_| {
        ActionError::coded(
            error_code::VALIDATION_FAILED,
            "invalid macos.app_sign order parameters",
        )
    })?;
    order
        .validate()
        .map_err(|err| ActionError::coded(error_code::VALIDATION_FAILED, err))?;

    match &order {
        SignOrder::App(app_order) if !app_order.bundle.is_release_signing_enabled() => {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "release signing is disabled for the requested app bundle",
            ));
        }
        SignOrder::Binary(binary_order) if !binary_order.binary.is_release_signing_enabled() => {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "release signing is disabled for the requested standalone binary",
            ));
        }
        SignOrder::Chromium(chromium_order)
            if !chromium_order.chromium.is_release_signing_enabled() =>
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "release signing is disabled for the requested Chromium runtime",
            ));
        }
        _ => {}
    }

    let (user, policy) = authorize_host(host)?;
    let team_id = policy.identity.team_id.as_str();

    let _lock = SIGNING_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    check_not_fenced(controls)?;

    #[cfg(not(test))]
    let scratch = SigningScratch::new(user.clone())
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
    #[cfg(test)]
    let scratch = if host.simulate_unprivileged_fs {
        SigningScratch::new_simulated(user.clone())
    } else {
        SigningScratch::new(user.clone())
    }
    .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
    let tools = ToolContext {
        runner,
        user,
        tmp_dir: &scratch.tmp_dir,
    };

    // 1. Prove the privilege-dropped execution context is inside primary_user's live Aqua GUI
    // bootstrap session before touching Keychain, object storage, or codesign.
    let manager_out = tools.run(
        LAUNCHCTL_PATH,
        &["managername"],
        QUICK_TOOL_TIMEOUT,
        error_code::SESSION_UNAVAILABLE,
        "launchctl managername",
    )?;
    if manager_out.stdout.trim() != "Aqua" {
        return Err(ActionError::coded(
            error_code::SESSION_UNAVAILABLE,
            "primary_user does not have an active Aqua GUI signing session",
        ));
    }

    // 2. Prove the active user session exposes exactly one unambiguous Developer ID identity.
    let id_out = tools.run(
        SECURITY_PATH,
        &["find-identity", "-v", "-p", "codesigning"],
        QUICK_TOOL_TIMEOUT,
        error_code::IDENTITY_UNAVAILABLE,
        "security find-identity",
    )?;
    let identity = resolve_signing_identity(&id_out.stdout, team_id)?;

    match order {
        SignOrder::App(app_order) => {
            if let Some(bundle_policy) = policy.bundle(app_order.bundle.as_str()) {
                tracing::info!(
                    bundle = %app_order.bundle,
                    team_id = %team_id,
                    "resolved Developer ID signing identity (policy-driven)"
                );
                generic::run_policy_app_sign_body(
                    app_order,
                    bundle_policy,
                    objects,
                    &scratch,
                    tools,
                    &identity,
                    policy,
                    host,
                    controls,
                )
            } else if let Some(builtin_bundle) = app_order.bundle.as_builtin() {
                tracing::info!(
                    bundle = ?builtin_bundle,
                    team_id = %team_id,
                    "resolved Developer ID signing identity (legacy fallback)"
                );
                run_app_sign_body(
                    app_order,
                    builtin_bundle,
                    objects,
                    &scratch,
                    tools,
                    &identity,
                    team_id,
                    controls,
                )
            } else {
                Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "signing bundle target {:?} is not configured in local apple-signing.toml",
                        app_order.bundle.as_str()
                    ),
                ))
            }
        }
        SignOrder::Binary(binary_order) => {
            if let Some(binary_policy) = policy.binary(binary_order.binary.as_str()) {
                tracing::info!(
                    binary = %binary_order.binary,
                    team_id = %team_id,
                    "resolved Developer ID signing identity (policy-driven)"
                );
                generic::run_policy_binary_sign_body(
                    binary_order,
                    binary_policy,
                    objects,
                    &scratch,
                    tools,
                    &identity,
                    team_id,
                    controls,
                )
            } else if let Some(builtin_binary) = binary_order.binary.as_builtin() {
                tracing::info!(
                    binary = ?builtin_binary,
                    team_id = %team_id,
                    "resolved Developer ID signing identity (legacy fallback)"
                );
                run_binary_sign_body(
                    binary_order,
                    builtin_binary,
                    objects,
                    &scratch,
                    tools,
                    &identity,
                    team_id,
                    controls,
                )
            } else {
                Err(ActionError::coded(
                    error_code::POLICY_VIOLATION,
                    format!(
                        "signing binary target {:?} is not configured in local apple-signing.toml",
                        binary_order.binary.as_str()
                    ),
                ))
            }
        }
        SignOrder::Chromium(chromium_order) => {
            tracing::info!(
                chromium = ?chromium_order.chromium,
                cef_version = %chromium_order.cef_version,
                platform = %chromium_order.platform,
                team_id = %team_id,
                "resolved Developer ID signing identity"
            );
            chromium::run_chromium_sign_body(
                chromium_order,
                objects,
                &scratch,
                tools,
                team_id,
                controls,
                chromium::UpstreamPin::PRODUCTION,
            )
        }
    }
}

fn nested_helper_plist_targets(
    helpers: &[(ApprovedHelper, HelperIdentity)],
    prefix: &str,
) -> Vec<((ApprovedHelper, HelperIdentity), String, String)> {
    helpers
        .iter()
        .enumerate()
        .filter_map(|(idx, &(role, helper))| {
            helper.nested_bundle_path.map(|nested| {
                (
                    (role, helper),
                    format!("{nested}/Contents/Info.plist"),
                    format!("{prefix}-helper-plist-{idx}"),
                )
            })
        })
        .collect()
}

fn load_and_validate_nested_helper_plists(
    scratch: &SigningScratch,
    tools: &ToolContext<'_>,
    inventory: &BTreeMap<String, TreeEntry>,
    targets: &[((ApprovedHelper, HelperIdentity), String, String)],
    release_version: &str,
    err_code: &'static str,
) -> Result<(), ActionError> {
    for ((role, helper), plist_rel, in_name) in targets {
        let Some(nested) = helper.nested_bundle_path else {
            continue;
        };
        if !matches!(
            inventory.get(plist_rel.as_str()),
            Some(TreeEntry {
                kind: EntryKind::File { size, .. },
                ..
            }) if *size > 0
        ) {
            return Err(ActionError::coded(
                err_code,
                format!("{plist_rel}: required nested helper Info.plist is missing"),
            ));
        }
        let path = scratch.in_file_path(in_name);
        let path_s = path_str(&path, err_code)?;
        let out = tools.run(
            PLUTIL_PATH,
            &["-convert", "xml1", "-o", "-", path_s],
            QUICK_TOOL_TIMEOUT,
            err_code,
            "plutil convert helper Info.plist",
        )?;
        let parsed =
            parse_top_level_plist_values(&out.stdout).map_err(|err| err.with_code(err_code))?;
        let exec_name = helper.relative_path.rsplit('/').next().unwrap_or_default();
        let mut required = vec![
            ("CFBundleIdentifier", helper.identifier),
            ("CFBundleExecutable", exec_name),
            ("CFBundlePackageType", "APPL"),
        ];
        if role.is_launchd_helper_bundle() {
            required.push(("CFBundleShortVersionString", release_version));
        }
        for (key, want) in required {
            if parsed.strings.get(key).map(String::as_str) != Some(want) {
                return Err(ActionError::coded(
                    err_code,
                    format!("{plist_rel} {key} does not match expected policy value"),
                ));
            }
        }
        if !role.is_launchd_helper_bundle() {
            continue;
        }
        let launchd_plist = format!("{nested}/Contents/Resources/{}.plist", helper.identifier);
        if !matches!(
            inventory.get(launchd_plist.as_str()),
            Some(TreeEntry {
                kind: EntryKind::File { size, .. },
                ..
            }) if *size > 0
        ) {
            return Err(ActionError::coded(
                err_code,
                format!("{launchd_plist}: required nested helper resource is missing or empty"),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_app_sign_body(
    order: AppSignOrder,
    builtin_bundle: ApprovedBundle,
    objects: &dyn ObjectChannel,
    scratch: &SigningScratch,
    tools: ToolContext<'_>,
    identity: &SigningIdentity,
    team_id: &str,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    // 2b. Commander signing requires real physical Mac checks (not a VM, consistent LocalHostName
    // and hostname -s) before touching object storage or archives.
    if builtin_bundle.requires_signed_cef_runtime() {
        chromium::verify_physical_signing_host(tools)?;
    }

    // 3. Stream input ZIP into root-owned immutable `in/input.zip` and verify size + SHA-256.
    check_not_fenced(controls)?;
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
                "input archive digest/size mismatch (got {downloaded_bytes} bytes, expected {})",
                order.input.bytes
            ),
        ));
    }
    scratch
        .seal_in_file("input.zip")
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;

    // 4. Inspect immutable `in/input.zip` and build the authoritative baseline inventory +
    // immutable `baseline-Info.plist` + immutable baseline executables directly from the verified
    // archive (never from a user-writable directory).
    let layout = signing_layout(scratch, "input.zip", builtin_bundle, &order)?;
    let bundle_name = layout.root;
    let allowed_executables: Vec<String> = std::iter::once(layout.app.main_executable_path())
        .chain(
            layout
                .helpers
                .iter()
                .map(|(_, helper)| helper.relative_path),
        )
        .map(str::to_owned)
        .collect();
    let baseline_exe_names: Vec<String> = (0..allowed_executables.len())
        .map(|idx| format!("baseline-exe-{idx}"))
        .collect();
    let nested_helper_plists = nested_helper_plist_targets(&layout.helpers, "baseline");
    let mut baseline_captures: Vec<ZipCaptureTarget<'_>> =
        Vec::with_capacity(1 + allowed_executables.len() + nested_helper_plists.len());
    baseline_captures.push(ZipCaptureTarget {
        bundle_rel: "Contents/Info.plist",
        in_file_name: "baseline-Info.plist",
    });
    for (rel, in_name) in allowed_executables.iter().zip(&baseline_exe_names) {
        baseline_captures.push(ZipCaptureTarget {
            bundle_rel: rel.as_str(),
            in_file_name: in_name.as_str(),
        });
    }
    for (_, rel, in_name) in &nested_helper_plists {
        baseline_captures.push(ZipCaptureTarget {
            bundle_rel: rel.as_str(),
            in_file_name: in_name.as_str(),
        });
    }
    // Capture both installer templates from the sealed input. The signed tree comparison
    // below also requires their bytes to remain unchanged.
    let agents = if builtin_bundle == ApprovedBundle::RemoteControl {
        Some([
            (
                RemoteControlLaunchAgent::Service,
                "Contents/Resources/dev.hardimpact.orbit.remote-control.plist",
                "service-launchd.plist",
            ),
            (
                RemoteControlLaunchAgent::Helper,
                "Contents/Helpers/Orbit Remote Control Helper.app/Contents/Resources/dev.hardimpact.orbit.remote-control.helper.plist",
                "helper-launchd.plist",
            ),
        ])
    } else {
        None
    };
    for &(_, bundle_rel, in_file_name) in agents.iter().flatten() {
        baseline_captures.push(ZipCaptureTarget {
            bundle_rel,
            in_file_name,
        });
    }
    let baseline =
        inspect_and_baseline_zip(scratch, "input.zip", bundle_name, false, &baseline_captures)?;
    for &(role, _, name) in agents.iter().flatten() {
        if !scratch
            .read_in_file(name, RemoteControlLaunchAgent::MAX_BYTES)
            .is_ok_and(|bytes| role.accepts(&bytes))
        {
            return Err(ActionError::coded(
                error_code::POLICY_VIOLATION,
                "invalid Remote Control LaunchAgent template",
            ));
        }
    }
    if !matches!(
        baseline.get("Contents/Info.plist"),
        Some(TreeEntry {
            kind: EntryKind::File { .. },
            ..
        })
    ) {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "Contents/Info.plist is missing from bundle",
        ));
    }
    let baseline_plist_path = scratch.in_file_path("baseline-Info.plist");
    let baseline_plist_str = path_str(&baseline_plist_path, error_code::POLICY_VIOLATION)?;
    let plist_out = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", baseline_plist_str],
        QUICK_TOOL_TIMEOUT,
        error_code::POLICY_VIOLATION,
        "plutil convert Info.plist",
    )?;
    validate_bundle_policy(
        &baseline,
        builtin_bundle,
        &order,
        &layout,
        &plist_out.stdout,
        false,
    )?;
    load_and_validate_nested_helper_plists(
        scratch,
        &tools,
        &baseline,
        &nested_helper_plists,
        &order.release_version,
        error_code::POLICY_VIOLATION,
    )?;

    // 5. Create mutable subdirectories strictly as primary_user and extract immutable input ZIP.
    let work_dir_str = path_str(&scratch.work_dir, error_code::ARCHIVE_INVALID)?;
    let out_dir_str = path_str(&scratch.out_dir, error_code::SIGN_FAILED)?;
    let verify_dir_str = path_str(&scratch.verify_dir, error_code::VERIFY_FAILED)?;
    let compare_dir_str = path_str(&scratch.compare_dir, error_code::VERIFY_FAILED)?;
    tools.run(
        MKDIR_PATH,
        &[
            "-m",
            "0700",
            work_dir_str,
            out_dir_str,
            verify_dir_str,
            compare_dir_str,
        ],
        QUICK_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "create user signing directories",
    )?;

    let in_zip_str = path_str(&scratch.in_zip, error_code::ARCHIVE_INVALID)?;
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

    // 6. Sign permitted nested helpers inside-out first, then sign the outer app bundle.
    check_not_fenced(controls)?;
    let app_dir = scratch.work_dir.join(bundle_name);
    for (idx, (role, helper)) in layout.helpers.iter().enumerate() {
        let helper_path = app_dir.join(helper.nested_bundle_path.unwrap_or(helper.relative_path));
        let helper_str = path_str(&helper_path, error_code::SIGN_FAILED)?;
        let req_arg = format!(
            "=designated => {}",
            designated_requirement_for(helper.identifier, team_id)
        );
        let ent_path =
            if let Some(plist_bytes) = build_entitlements_plist(role.allowed_entitlements())? {
                let in_name = format!("entitlements-helper-{idx}.plist");
                let mut file = scratch
                    .create_in_file(&in_name)
                    .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
                file.write_all(&plist_bytes).map_err(|_| {
                    ActionError::coded(
                        error_code::SIGN_FAILED,
                        "failed to stage immutable helper entitlements plist",
                    )
                })?;
                scratch
                    .seal_in_file_fd(&file)
                    .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;
                Some(scratch.in_file_path(&in_name))
            } else {
                None
            };
        let mut sign_args = vec![
            "--force",
            "--sign",
            &identity.sha1,
            "--options",
            "runtime",
            "--timestamp",
            "--identifier",
            helper.identifier,
            "--requirements",
            &req_arg,
        ];
        if let Some(path) = ent_path.as_deref() {
            sign_args.push("--entitlements");
            sign_args.push(path_str(path, error_code::SIGN_FAILED)?);
        }
        sign_args.push(helper_str);
        tools.run(
            CODESIGN_PATH,
            &sign_args,
            SIGN_TOOL_TIMEOUT,
            error_code::SIGN_FAILED,
            &format!("codesign helper {}", helper.identifier),
        )?;
    }

    if !builtin_bundle.allowed_entitlements().is_empty() {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "outer app bundle must never carry signing entitlements",
        ));
    }
    let app_str = path_str(&app_dir, error_code::SIGN_FAILED)?;
    let bundle_req = designated_requirement_for(layout.app.bundle_id(), team_id);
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
            layout.app.bundle_id(),
            "--requirements",
            &bundle_req_arg,
            app_str,
        ],
        SIGN_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        &format!("codesign bundle {}", layout.app.bundle_id()),
    )?;

    // 7. Package final signed bundle into user/out/signed.zip as primary_user, then safely capture
    // it once (no symlinks, no hardlinks, owner-verified) into immutable root-owned `in/signed.zip`.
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

    let (final_bytes, final_sha) = scratch
        .seal_user_file_to_in(&["out", "signed.zip"], "signed.zip", MAX_ARCHIVE_BYTES)
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;

    // 8. Inspect immutable `in/signed.zip`, verify tree diff + policy + signature-normalized
    // executable bytes against the immutable input baseline, then re-extract immutable
    // `in/signed.zip` into `user/verify` and verify every signature + bind `user/verify` back to
    // `in/signed.zip`.
    let signed_exe_names: Vec<String> = (0..allowed_executables.len())
        .map(|idx| format!("signed-exe-{idx}"))
        .collect();
    let signed_nested_helper_plists = nested_helper_plist_targets(&layout.helpers, "signed");
    let mut signed_captures: Vec<ZipCaptureTarget<'_>> =
        Vec::with_capacity(1 + allowed_executables.len() + signed_nested_helper_plists.len());
    signed_captures.push(ZipCaptureTarget {
        bundle_rel: "Contents/Info.plist",
        in_file_name: "signed-Info.plist",
    });
    for (rel, in_name) in allowed_executables.iter().zip(&signed_exe_names) {
        signed_captures.push(ZipCaptureTarget {
            bundle_rel: rel.as_str(),
            in_file_name: in_name.as_str(),
        });
    }
    for (_, rel, in_name) in &signed_nested_helper_plists {
        signed_captures.push(ZipCaptureTarget {
            bundle_rel: rel.as_str(),
            in_file_name: in_name.as_str(),
        });
    }
    let verified_tree =
        inspect_and_baseline_zip(scratch, "signed.zip", bundle_name, true, &signed_captures)?;
    if !matches!(
        verified_tree.get("Contents/Info.plist"),
        Some(TreeEntry {
            kind: EntryKind::File { .. },
            ..
        })
    ) {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "Contents/Info.plist is missing from signed bundle",
        ));
    }
    let signed_plist_path = scratch.in_file_path("signed-Info.plist");
    let signed_plist_str = path_str(&signed_plist_path, error_code::VERIFY_FAILED)?;
    let verify_plist_out = tools.run(
        PLUTIL_PATH,
        &["-convert", "xml1", "-o", "-", signed_plist_str],
        QUICK_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        "plutil convert signed Info.plist",
    )?;
    validate_bundle_policy(
        &verified_tree,
        builtin_bundle,
        &order,
        &layout,
        &verify_plist_out.stdout,
        true,
    )
    .map_err(|err| err.with_code(error_code::VERIFY_FAILED))?;
    load_and_validate_nested_helper_plists(
        scratch,
        &tools,
        &verified_tree,
        &signed_nested_helper_plists,
        &order.release_version,
        error_code::VERIFY_FAILED,
    )?;
    verify_signed_tree_diff(&baseline, &verified_tree, &layout)?;
    verify_signed_executables(
        tools,
        scratch,
        &baseline,
        &verified_tree,
        &allowed_executables,
    )?;

    let sealed_out_zip_str = path_str(&scratch.sealed_out_zip, error_code::VERIFY_FAILED)?;
    tools.run(
        DITTO_PATH,
        &[
            "-x",
            "-k",
            "--norsrc",
            "--noextattr",
            "--noacl",
            sealed_out_zip_str,
            verify_dir_str,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        "ditto re-extract signed zip",
    )?;

    let verify_app = scratch.verify_dir.join(bundle_name);
    for (role, helper) in &layout.helpers {
        let verify_helper =
            verify_app.join(helper.nested_bundle_path.unwrap_or(helper.relative_path));
        verify_signed_target(
            tools,
            &verify_helper,
            helper.identifier,
            team_id,
            &designated_requirement_for(helper.identifier, team_id),
            role.allowed_entitlements(),
            helper.nested_bundle_path.is_some(),
        )?;
    }
    verify_signed_target(
        tools,
        &verify_app,
        layout.app.bundle_id(),
        team_id,
        &bundle_req,
        builtin_bundle.allowed_entitlements(),
        true,
    )?;

    // Bind the verified on-disk tree under `user/verify` back to immutable `in/signed.zip` using
    // symlink/hardlink/owner-safe fd traversal so a substituted `user/verify` tree cannot spoof
    // `codesign --verify` or alter the re-extracted `Contents/Info.plist` (including Commander's
    // pinned `OrbitCef*` metadata) relative to `in/signed-Info.plist`.
    let verified_on_disk = scan_user_extracted_bundle(scratch, "verify", bundle_name)?;
    if verified_on_disk != verified_tree {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "re-extracted signed bundle differed from sealed archive during verification",
        ));
    }

    // 9. Refuse upload if the order was cancelled or expired while signing/verifying.
    check_not_fenced(controls)?;

    // 10. Upload immutable verified `in/signed.zip` once (create-once) and confirm digest stability.
    let (uploaded_bytes, uploaded_sha) = objects
        .upload(
            order.output_object.as_str(),
            &scratch.sealed_out_zip,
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
        bundle: order.bundle.clone(),
        bundle_id: layout.app.bundle_id().to_owned(),
        team_id: team_id.to_owned(),
        signed_helpers: layout
            .helpers
            .iter()
            .map(|(role, _)| (*role).into())
            .collect(),
        signed_cef_runtime: order.signed_cef_runtime.clone(),
        sha256,
        bytes: uploaded_bytes,
        output: OutputObjectRef {
            bucket: objects.out_bucket(),
            object: order.output_object.clone(),
        },
    };
    receipt
        .validate_against(&order, &objects.out_bucket(), Some(team_id))
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;
    serde_json::to_value(receipt)
        .map_err(|_| ActionError::coded(error_code::OUTPUT_FAILED, "failed to serialize receipt"))
}

#[allow(clippy::too_many_arguments)]
fn run_binary_sign_body(
    order: BinarySignOrder,
    builtin_binary: orbit_proto::macos_signing::ApprovedBinary,
    objects: &dyn ObjectChannel,
    scratch: &SigningScratch,
    tools: ToolContext<'_>,
    identity: &SigningIdentity,
    team_id: &str,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    let binary_name = builtin_binary.binary_name();
    let in_tar = scratch.in_file_path("input.tar.gz");
    let sealed_out_tar = scratch.in_file_path("signed.tar.gz");
    let out_tar = scratch.out_dir.join("signed.tar.gz");

    // 3. Stream input tar.gz into root-owned immutable `in/input.tar.gz` and verify size + SHA-256.
    check_not_fenced(controls)?;
    let (downloaded_bytes, downloaded_sha) = objects
        .download(order.input.object.as_str(), &in_tar, order.input.bytes)
        .map_err(|err| ActionError::coded(error_code::INPUT_UNAVAILABLE, err))?;
    if downloaded_bytes != order.input.bytes || downloaded_sha != order.input.sha256.as_str() {
        return Err(ActionError::coded(
            error_code::INPUT_MISMATCH,
            format!(
                "input archive digest/size mismatch (got {downloaded_bytes} bytes, expected {})",
                order.input.bytes
            ),
        ));
    }
    scratch
        .seal_in_file("input.tar.gz")
        .map_err(|err| ActionError::coded(error_code::SIGN_FAILED, err))?;

    // 4. Inspect immutable `in/input.tar.gz` and capture immutable `in/baseline-exe-0` directly
    // from the verified archive (never from a user-writable directory).
    let baseline_bin = inspect_and_baseline_tar_gz(
        scratch,
        "input.tar.gz",
        binary_name,
        false,
        "baseline-exe-0",
    )?;
    if !baseline_bin.is_arm64_execute {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            format!("{binary_name}: approved executable is not a thin arm64 Mach-O executable"),
        ));
    }

    // 5. Create mutable subdirectories strictly as primary_user and extract immutable input tar.gz.
    let work_dir_str = path_str(&scratch.work_dir, error_code::ARCHIVE_INVALID)?;
    let out_dir_str = path_str(&scratch.out_dir, error_code::SIGN_FAILED)?;
    let verify_dir_str = path_str(&scratch.verify_dir, error_code::VERIFY_FAILED)?;
    let compare_dir_str = path_str(&scratch.compare_dir, error_code::VERIFY_FAILED)?;
    tools.run(
        MKDIR_PATH,
        &[
            "-m",
            "0700",
            work_dir_str,
            out_dir_str,
            verify_dir_str,
            compare_dir_str,
        ],
        QUICK_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "create user signing directories",
    )?;

    let in_tar_str = path_str(&in_tar, error_code::ARCHIVE_INVALID)?;
    tools.run(
        TAR_PATH,
        &[
            "-xzpf",
            in_tar_str,
            "-C",
            work_dir_str,
            "--no-same-owner",
            "--no-xattrs",
            "--no-mac-metadata",
            "--no-fflags",
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::ARCHIVE_INVALID,
        "tar extract input binary",
    )?;

    // 6. Sign the standalone arm64 executable as primary_user with hardened runtime, secure
    // timestamp, zero entitlements, and strict Developer ID designated requirement.
    check_not_fenced(controls)?;
    let work_bin = scratch.work_dir.join(binary_name);
    let work_bin_str = path_str(&work_bin, error_code::SIGN_FAILED)?;
    let binary_req = designated_requirement_for(&order.expected_identifier, team_id);
    let binary_req_arg = format!("=designated => {binary_req}");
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
            order.expected_identifier.as_str(),
            "--requirements",
            &binary_req_arg,
            work_bin_str,
        ],
        SIGN_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        &format!("codesign binary {}", order.expected_identifier.as_str()),
    )?;
    tools.run(
        CHMOD_PATH,
        &["0755", work_bin_str],
        QUICK_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "chmod signed binary",
    )?;

    // 7. Package final signed binary into user/out/signed.tar.gz as strict POSIX ustar (no PAX
    // headers, no xattrs, no AppleDouble) and capture once into immutable root-owned `in/signed.tar.gz`.
    let out_tar_str = path_str(&out_tar, error_code::SIGN_FAILED)?;
    tools.run(
        TAR_PATH,
        &[
            "--format",
            "ustar",
            "--no-xattrs",
            "--no-mac-metadata",
            "--no-fflags",
            "-czf",
            out_tar_str,
            "-C",
            work_dir_str,
            binary_name,
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::SIGN_FAILED,
        "tar package signed binary",
    )?;

    let (final_bytes, final_sha) = scratch
        .seal_user_file_to_in(
            &["out", "signed.tar.gz"],
            "signed.tar.gz",
            MAX_BINARY_ARCHIVE_BYTES,
        )
        .map_err(|err| ActionError::coded(error_code::VERIFY_FAILED, err))?;

    // 8. Inspect immutable `in/signed.tar.gz`, capture immutable `in/signed-exe-0`, prove
    // original-vs-stripped thin arm64 Mach-O code equality, then freshly re-extract into
    // `user/verify` and verify signature + requirements + zero entitlements + on-disk binding.
    let signed_bin =
        inspect_and_baseline_tar_gz(scratch, "signed.tar.gz", binary_name, true, "signed-exe-0")?;
    if !signed_bin.is_arm64_execute {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("{binary_name}: signed executable is no longer a thin arm64 Mach-O executable"),
        ));
    }
    if signed_bin.mode != baseline_bin.mode {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "{binary_name}: mode changed from 0o{:o} to 0o{:o}",
                baseline_bin.mode, signed_bin.mode
            ),
        ));
    }

    let baseline_map = BTreeMap::from([(
        binary_name.to_owned(),
        TreeEntry {
            kind: EntryKind::File {
                size: baseline_bin.size,
                sha256: baseline_bin.sha256.clone(),
                is_macho: true,
                is_arm64_macho: baseline_bin.is_arm64_execute,
            },
            mode: baseline_bin.mode,
        },
    )]);
    let signed_map = BTreeMap::from([(
        binary_name.to_owned(),
        TreeEntry {
            kind: EntryKind::File {
                size: signed_bin.size,
                sha256: signed_bin.sha256.clone(),
                is_macho: true,
                is_arm64_macho: signed_bin.is_arm64_execute,
            },
            mode: signed_bin.mode,
        },
    )]);
    verify_signed_executables(
        tools,
        scratch,
        &baseline_map,
        &signed_map,
        &[binary_name.to_owned()],
    )?;

    let sealed_out_tar_str = path_str(&sealed_out_tar, error_code::VERIFY_FAILED)?;
    tools.run(
        TAR_PATH,
        &[
            "-xzpf",
            sealed_out_tar_str,
            "-C",
            verify_dir_str,
            "--no-same-owner",
            "--no-xattrs",
            "--no-mac-metadata",
            "--no-fflags",
        ],
        ARCHIVE_TOOL_TIMEOUT,
        error_code::VERIFY_FAILED,
        "tar re-extract signed binary",
    )?;

    let verify_bin = scratch.verify_dir.join(binary_name);
    verify_signed_target(
        tools,
        &verify_bin,
        order.expected_identifier.as_str(),
        team_id,
        &binary_req,
        builtin_binary.allowed_entitlements(),
        false,
    )?;

    // Bind verified on-disk `user/verify/orbit-agent` back to immutable `in/signed.tar.gz`.
    let verified_on_disk = scan_user_extracted_binary(scratch, "verify", binary_name)?;
    if verified_on_disk != signed_bin {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            "re-extracted signed binary differed from sealed archive during verification",
        ));
    }

    // 9. Refuse upload if the order was cancelled or expired while signing/verifying.
    check_not_fenced(controls)?;

    // 10. Upload immutable verified `in/signed.tar.gz` once (create-once) and confirm digest stability.
    let (uploaded_bytes, uploaded_sha) = objects
        .upload(
            order.output_object.as_str(),
            &sealed_out_tar,
            MAX_BINARY_ARCHIVE_BYTES,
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
    let binary_sha256 = Sha256Hex::parse(&signed_bin.sha256).ok_or_else(|| {
        ActionError::coded(
            error_code::OUTPUT_FAILED,
            "computed invalid signed binary SHA-256 digest",
        )
    })?;
    let receipt = BinarySignReceipt {
        binary: order.binary,
        binary_name: binary_name.to_owned(),
        identifier: order.expected_identifier,
        team_id: team_id.to_owned(),
        source_commit: order.source_commit,
        binary_sha256,
        binary_bytes: signed_bin.size,
        sha256,
        bytes: uploaded_bytes,
        output: OutputObjectRef {
            bucket: objects.out_bucket(),
            object: order.output_object,
        },
    };
    serde_json::to_value(receipt)
        .map_err(|_| ActionError::coded(error_code::OUTPUT_FAILED, "failed to serialize receipt"))
}

/// Strips control characters and caps untrusted labels included in diagnostics.
pub(crate) fn bounded_label(raw: &str, max_bytes: usize) -> String {
    let clean: String = raw
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect();
    truncate_utf8(&clean, max_bytes)
}

/// Sanitizes and strictly bounds any error message leaving `macos.app_sign`.
pub(crate) fn sanitize_error(err: ActionError) -> ActionError {
    err.map_message(|text| {
        let redacted = orbit_redact::redact_credentials(&text);
        let single_line: String = redacted
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        truncate_utf8(single_line.trim(), MAX_DIAGNOSTIC_BYTES)
    })
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let suffix = "...";
    let budget = max_bytes.saturating_sub(suffix.len());
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let next = idx + ch.len_utf8();
        if next > budget {
            break;
        }
        end = next;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&text[..end]);
    out.push_str(suffix);
    out
}

fn path_str<'a>(path: &'a Path, code: &'static str) -> Result<&'a str, ActionError> {
    path.to_str()
        .ok_or_else(|| ActionError::coded(code, "workspace path is not valid UTF-8"))
}

pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(crate) fn u32_le(buf: &[u8], offset: usize) -> Option<u32> {
    let slice = buf.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn u32_be(buf: &[u8], offset: usize) -> Option<u32> {
    let slice = buf.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

pub(crate) fn u64_le(buf: &[u8], offset: usize) -> Option<u64> {
    let slice = buf.get(offset..offset + 8)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::io::Cursor;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::time::Instant;

    use flate2::Compression;
    use flate2::write::GzEncoder;
    use orbit_proto::macos_signing::{
        APP_RECEIPT_FIELDS, ApprovedBinary, BinarySignOrder, BinarySignReceipt,
        CEF_UPSTREAM_SHA256, CEF_VERSION, COMMANDER_APP_RECEIPT_FIELDS, COMMANDER_FLAT_CEF_HELPERS,
        COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS, COMMANDER_NESTED_CEF_HOST_HELPERS,
        COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS, InputArchive,
        MAX_CEF_SIGNED_ZIP_BYTES, MIN_CEF_SIGNED_ZIP_BYTES, ORBIT_AGENT_BINARY_NAME,
        ORBIT_AGENT_IDENTIFIER, ObjectKey, SignedCefRuntimeBinding,
    };
    use serde_json::json;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    use super::*;

    const SAMPLE_VERSION: &str = "1.2.3";
    const SAMPLE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const PAGE: usize = 16_384;

    /// Builds a structurally valid thin arm64 `MH_EXECUTE` Mach-O with `__TEXT`, `__LINKEDIT`,
    /// and a trailing `LC_CODE_SIGNATURE` SuperBlob (`0xfade_0cc0`), matching Apple's linker
    /// layout so both `same_executable_for` and `retained_layout_for` exercise real Mach-O parsing.
    fn build_arm64_macho(code_tag: &[u8], sig_payload: &[u8], extra_sig_pad: usize) -> Vec<u8> {
        build_arm64_macho_with_type(
            ExpectedMachoFileType::Execute,
            code_tag,
            sig_payload,
            extra_sig_pad,
        )
    }

    /// Builds a structurally valid thin arm64 Mach-O (`MH_EXECUTE` or `MH_DYLIB`) with `__TEXT`,
    /// `__LINKEDIT`, and a trailing `LC_CODE_SIGNATURE` SuperBlob (`0xfade_0cc0`).
    fn build_arm64_macho_with_type(
        filetype: ExpectedMachoFileType,
        code_tag: &[u8],
        sig_payload: &[u8],
        extra_sig_pad: usize,
    ) -> Vec<u8> {
        let linkedit_payload = b"linkedit-symtab-data";
        let stripped_len = PAGE + linkedit_payload.len();
        let sig_offset = (stripped_len + 15) & !15;
        let superblob_used = 12 + 8 + sig_payload.len();
        let sig_size = superblob_used + extra_sig_pad;
        let total_len = sig_offset + sig_size;
        let linkedit_filesize = total_len - PAGE;
        let linkedit_vmsize = linkedit_filesize.div_ceil(PAGE) * PAGE;
        let text_vmaddr: u64 = match filetype {
            ExpectedMachoFileType::Execute => 0x1_0000_0000,
            ExpectedMachoFileType::Dylib => 0,
        };

        let mut buf = vec![0u8; total_len];
        // mach_header_64 (32 bytes)
        buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
        buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
        buf[8..12].copy_from_slice(&0u32.to_le_bytes()); // CPU_SUBTYPE_ARM64_ALL
        buf[12..16].copy_from_slice(&filetype.raw().to_le_bytes());
        buf[16..20].copy_from_slice(&3u32.to_le_bytes()); // ncmds
        buf[20..24].copy_from_slice(&(72u32 + 72 + 16).to_le_bytes()); // sizeofcmds

        // LC_SEGMENT_64 __TEXT at offset 32 (72 bytes)
        let text_cmd = 32;
        buf[text_cmd..text_cmd + 4].copy_from_slice(&0x19u32.to_le_bytes());
        buf[text_cmd + 4..text_cmd + 8].copy_from_slice(&72u32.to_le_bytes());
        buf[text_cmd + 8..text_cmd + 14].copy_from_slice(b"__TEXT");
        buf[text_cmd + 24..text_cmd + 32].copy_from_slice(&text_vmaddr.to_le_bytes());
        buf[text_cmd + 32..text_cmd + 40].copy_from_slice(&(PAGE as u64).to_le_bytes());
        buf[text_cmd + 40..text_cmd + 48].copy_from_slice(&0u64.to_le_bytes());
        buf[text_cmd + 48..text_cmd + 56].copy_from_slice(&(PAGE as u64).to_le_bytes());
        buf[text_cmd + 56..text_cmd + 60].copy_from_slice(&5u32.to_le_bytes());
        buf[text_cmd + 60..text_cmd + 64].copy_from_slice(&5u32.to_le_bytes());

        // LC_SEGMENT_64 __LINKEDIT at offset 104 (72 bytes)
        let le_cmd = 104;
        buf[le_cmd..le_cmd + 4].copy_from_slice(&0x19u32.to_le_bytes());
        buf[le_cmd + 4..le_cmd + 8].copy_from_slice(&72u32.to_le_bytes());
        buf[le_cmd + 8..le_cmd + 18].copy_from_slice(b"__LINKEDIT");
        buf[le_cmd + 24..le_cmd + 32].copy_from_slice(&(text_vmaddr + PAGE as u64).to_le_bytes());
        buf[le_cmd + 32..le_cmd + 40].copy_from_slice(&(linkedit_vmsize as u64).to_le_bytes());
        buf[le_cmd + 40..le_cmd + 48].copy_from_slice(&(PAGE as u64).to_le_bytes());
        buf[le_cmd + 48..le_cmd + 56].copy_from_slice(&(linkedit_filesize as u64).to_le_bytes());
        buf[le_cmd + 56..le_cmd + 60].copy_from_slice(&1u32.to_le_bytes());
        buf[le_cmd + 60..le_cmd + 64].copy_from_slice(&1u32.to_le_bytes());

        // LC_CODE_SIGNATURE at offset 176 (16 bytes)
        let sig_cmd = 176;
        buf[sig_cmd..sig_cmd + 4].copy_from_slice(&0x1du32.to_le_bytes());
        buf[sig_cmd + 4..sig_cmd + 8].copy_from_slice(&16u32.to_le_bytes());
        buf[sig_cmd + 8..sig_cmd + 12].copy_from_slice(&(sig_offset as u32).to_le_bytes());
        buf[sig_cmd + 12..sig_cmd + 16].copy_from_slice(&(sig_size as u32).to_le_bytes());

        // Code bytes inside __TEXT page after load commands.
        let code_at = 256;
        buf[code_at..code_at + code_tag.len()].copy_from_slice(code_tag);
        // Linkedit data before signature slot.
        buf[PAGE..PAGE + linkedit_payload.len()].copy_from_slice(linkedit_payload);

        // Big-endian SuperBlob (CSMAGIC_EMBEDDED_SIGNATURE) at sig_offset.
        buf[sig_offset..sig_offset + 4].copy_from_slice(&0xfade_0cc0u32.to_be_bytes());
        buf[sig_offset + 4..sig_offset + 8].copy_from_slice(&(superblob_used as u32).to_be_bytes());
        buf[sig_offset + 8..sig_offset + 12].copy_from_slice(&1u32.to_be_bytes());
        buf[sig_offset + 12..sig_offset + 16].copy_from_slice(&0u32.to_be_bytes());
        buf[sig_offset + 16..sig_offset + 20].copy_from_slice(&20u32.to_be_bytes());
        buf[sig_offset + 20..sig_offset + 20 + sig_payload.len()].copy_from_slice(sig_payload);
        buf
    }

    /// Simulates `codesign --force`: replaces the trailing `LC_CODE_SIGNATURE` SuperBlob with a
    /// new signature (optionally crossing a 16 KiB page boundary to exercise `retained_layout`).
    fn resign_arm64_macho(original: &[u8], new_sig_payload: &[u8]) -> Vec<u8> {
        let stripped = strip_arm64_macho(original);
        let stripped_len = stripped.len();
        let sig_offset = (stripped_len + 15) & !15;
        let superblob_used = 12 + 8 + new_sig_payload.len();
        let total_len = sig_offset + superblob_used;
        let linkedit_filesize = total_len - PAGE;
        let linkedit_vmsize = linkedit_filesize.div_ceil(PAGE) * PAGE;

        let mut out = vec![0u8; total_len];
        out[..stripped_len].copy_from_slice(&stripped);
        // Restore ncmds = 3, sizeofcmds = 160, LC_CODE_SIGNATURE, and updated __LINKEDIT sizes.
        out[16..20].copy_from_slice(&3u32.to_le_bytes());
        out[20..24].copy_from_slice(&(72u32 + 72 + 16).to_le_bytes());
        let le_cmd = 104;
        out[le_cmd + 32..le_cmd + 40].copy_from_slice(&(linkedit_vmsize as u64).to_le_bytes());
        out[le_cmd + 48..le_cmd + 56].copy_from_slice(&(linkedit_filesize as u64).to_le_bytes());
        let sig_cmd = 176;
        out[sig_cmd..sig_cmd + 4].copy_from_slice(&0x1du32.to_le_bytes());
        out[sig_cmd + 4..sig_cmd + 8].copy_from_slice(&16u32.to_le_bytes());
        out[sig_cmd + 8..sig_cmd + 12].copy_from_slice(&(sig_offset as u32).to_le_bytes());
        out[sig_cmd + 12..sig_cmd + 16].copy_from_slice(&(superblob_used as u32).to_le_bytes());
        out[sig_offset..sig_offset + 4].copy_from_slice(&0xfade_0cc0u32.to_be_bytes());
        out[sig_offset + 4..sig_offset + 8].copy_from_slice(&(superblob_used as u32).to_be_bytes());
        out[sig_offset + 8..sig_offset + 12].copy_from_slice(&1u32.to_be_bytes());
        out[sig_offset + 12..sig_offset + 16].copy_from_slice(&0u32.to_be_bytes());
        out[sig_offset + 16..sig_offset + 20].copy_from_slice(&20u32.to_be_bytes());
        out[sig_offset + 20..sig_offset + 20 + new_sig_payload.len()]
            .copy_from_slice(new_sig_payload);
        out
    }

    /// Simulates `codesign --remove-signature`: strips `LC_CODE_SIGNATURE`, updates `ncmds`,
    /// `sizeofcmds`, and `__LINKEDIT.filesize`, and retains `__LINKEDIT.vmsize`.
    fn strip_arm64_macho(original: &[u8]) -> Vec<u8> {
        let count = u32_le(original, 16).expect("ncmds");
        let sizeofcmds = u32_le(original, 20).expect("sizeofcmds");
        let sig_cmd = 176;
        if u32_le(original, sig_cmd) != Some(0x1d) {
            return original.to_vec();
        }
        let sig_offset = usize::try_from(u32_le(original, sig_cmd + 8).expect("sig_off")).unwrap();
        let stripped_len = PAGE + b"linkedit-symtab-data".len();
        assert!(stripped_len <= sig_offset);
        let mut out = original[..stripped_len].to_vec();
        out[16..20].copy_from_slice(&(count - 1).to_le_bytes());
        out[20..24].copy_from_slice(&(sizeofcmds - 16).to_le_bytes());
        out[sig_cmd..sig_cmd + 16].fill(0);
        let le_cmd = 104;
        out[le_cmd + 48..le_cmd + 56]
            .copy_from_slice(&((stripped_len - PAGE) as u64).to_le_bytes());
        out
    }

    fn fake_macho(tag: &[u8]) -> Vec<u8> {
        build_arm64_macho(tag, b"linker-adhoc-sig", 0)
    }

    fn fake_dylib(tag: &[u8]) -> Vec<u8> {
        build_arm64_macho_with_type(ExpectedMachoFileType::Dylib, tag, b"linker-adhoc-sig", 0)
    }

    fn sha256_bytes(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        hex_digest(&h.finalize())
    }

    #[derive(Clone, Copy)]
    struct ZipFixtureEntry<'a> {
        path: &'a str,
        unix_mode: u32,
        data: &'a [u8],
    }

    /// Builds a valid PKZIP archive with Unix file modes using the workspace `zip` crate.
    fn build_zip(entries: &[ZipFixtureEntry<'_>]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            for entry in entries {
                let options = SimpleFileOptions::default()
                    .compression_method(CompressionMethod::Stored)
                    .unix_permissions(entry.unix_mode);
                if (entry.unix_mode & 0o170_000) == 0o040_000 {
                    writer
                        .add_directory(entry.path, options)
                        .expect("add zip dir");
                } else if (entry.unix_mode & 0o170_000) == 0o120_000 {
                    let target = std::str::from_utf8(entry.data).expect("utf8 symlink target");
                    writer
                        .add_symlink(entry.path, target, options)
                        .expect("add zip symlink");
                } else {
                    writer
                        .start_file(entry.path, options)
                        .expect("add zip file");
                    writer.write_all(entry.data).expect("write zip data");
                }
            }
            writer.finish().expect("finish zip");
        }
        cursor.into_inner()
    }

    /// Extracts a fixture ZIP into `dest` preserving Unix modes using the workspace `zip` crate.
    fn extract_stored_zip(zip_path: &Path, dest: &Path) -> Result<(), String> {
        let file = File::open(zip_path).map_err(|e| format!("open zip: {e}"))?;
        let mut archive = ZipArchive::new(file).map_err(|e| format!("parse zip: {e}"))?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| format!("zip entry: {e}"))?;
            let unix_mode = entry.unix_mode().unwrap_or(0o100_644);
            let file_type = unix_mode & 0o170_000;
            let perm = unix_mode & 0o7777;
            let name = entry.name().map_err(|e| e.to_string())?.into_owned();
            let target = dest.join(name.trim_end_matches('/'));
            if file_type == 0o040_000 {
                fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                fs::set_permissions(&target, fs::Permissions::from_mode(perm))
                    .map_err(|e| e.to_string())?;
            } else if file_type == 0o100_000 {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let mut data = Vec::new();
                entry.read_to_end(&mut data).map_err(|e| e.to_string())?;
                fs::write(&target, &data).map_err(|e| e.to_string())?;
                fs::set_permissions(&target, fs::Permissions::from_mode(perm))
                    .map_err(|e| e.to_string())?;
            } else if file_type == 0o120_000 {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                let mut data = Vec::new();
                entry.read_to_end(&mut data).map_err(|e| e.to_string())?;
                let link_target = String::from_utf8(data).map_err(|e| e.to_string())?;
                symlink(&link_target, &target).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// Packs `app_dir` (with `--keepParent`) into a ZIP at `out_zip`.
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
            } else if meta.file_type().is_symlink() {
                let link_target = fs::read_link(path).map_err(|e| e.to_string())?;
                out.push((
                    rel.to_owned(),
                    0o120_777,
                    link_target.to_string_lossy().into_owned().into_bytes(),
                ));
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
        station_plist_with_meta(bundle_id, SAMPLE_VERSION, Some(SAMPLE_COMMIT))
    }

    fn station_plist_with_meta(bundle_id: &str, version: &str, commit: Option<&str>) -> String {
        let commit_line = commit.map_or_else(String::new, |sha| {
            format!("\n  <key>ConnServerCommit</key><string>{sha}</string>")
        });
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>{bundle_id}</string>
  <key>CFBundleExecutable</key><string>conn-server</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleName</key><string>Conn Server</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{version}</string>{commit_line}
  <key>LSUIElement</key><true/>
</dict>
</plist>"#
        )
    }

    const SAMPLE_SIGNED_CEF_SHA: &str =
        "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    const SAMPLE_SIGNED_CEF_BYTES: i64 = 150_000_000;

    fn sample_signed_cef_binding() -> SignedCefRuntimeBinding {
        SignedCefRuntimeBinding::for_pinned(
            Sha256Hex::parse(SAMPLE_SIGNED_CEF_SHA).unwrap(),
            SAMPLE_SIGNED_CEF_BYTES as u64,
        )
        .expect("valid sample signed CEF runtime binding")
    }

    fn conn_gpui_helpers() -> Vec<ApprovedHelper> {
        vec![
            ApprovedHelper::ConnBrowserPanel,
            ApprovedHelper::ConnDatabaseHelper,
            ApprovedHelper::ConnCefHelper,
            ApprovedHelper::ConnCefRenderer,
        ]
    }

    fn conn_gpui_plist(version: &str, commit: Option<&str>) -> String {
        conn_gpui_plist_with_cef(
            version,
            commit,
            Some(CEF_VERSION),
            Some(SAMPLE_SIGNED_CEF_SHA),
            Some(SAMPLE_SIGNED_CEF_BYTES),
        )
    }

    fn conn_gpui_plist_with_cef(
        version: &str,
        commit: Option<&str>,
        cef_version: Option<&str>,
        cef_sha256: Option<&str>,
        cef_bytes: Option<i64>,
    ) -> String {
        let commit_line = commit.map_or_else(String::new, |sha| {
            format!("\n  <key>OrbitSourceCommit</key><string>{sha}</string>")
        });
        let cef_ver_line = cef_version.map_or_else(String::new, |v| {
            format!("\n  <key>OrbitCefVersion</key><string>{v}</string>")
        });
        let cef_sha_line = cef_sha256.map_or_else(String::new, |s| {
            format!("\n  <key>OrbitCefArchiveSha256</key><string>{s}</string>")
        });
        let cef_bytes_line = cef_bytes.map_or_else(String::new, |b| {
            format!("\n  <key>OrbitCefArchiveBytes</key><integer>{b}</integer>")
        });
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>conn-app</string>
  <key>CFBundleIconFile</key><string>Conn</string>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn</string>
  <key>CFBundleName</key><string>Commander</string>
  <key>CFBundleDisplayName</key><string>Commander</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>{commit_line}{cef_ver_line}{cef_sha_line}{cef_bytes_line}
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
        )
    }

    fn station_helpers() -> Vec<ApprovedHelper> {
        vec![ApprovedHelper::FactoryPortal]
    }

    fn factory_portal_plist(version: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDisplayName</key><string>Factory Portal</string>
  <key>CFBundleExecutable</key><string>ConnScreen</string>
  <key>CFBundleIdentifier</key><string>com.nckrtl.conn-screen</string>
  <key>CFBundleName</key><string>Factory Portal</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{version}</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>"#
        )
    }

    fn station_zip_with_plist(plist: &str) -> Vec<u8> {
        station_payload(plist, true)
    }

    fn station_payload(plist: &str, with_portal: bool) -> Vec<u8> {
        let exe = fake_macho(b"conn-server-bin");
        let portal_exe = fake_macho(b"factory-portal-bin");
        let portal_plist = factory_portal_plist(SAMPLE_VERSION);
        let mut entries = vec![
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
                path: "Conn Server.app/Contents/Helpers/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/MacOS/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Resources/",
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
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: portal_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/MacOS/ConnScreen",
                unix_mode: 0o100_755,
                data: &portal_exe,
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Resources/com.nckrtl.conn-screen.plist",
                unix_mode: 0o100_644,
                data: b"<plist><dict/></plist>\n",
            },
        ];
        if !with_portal {
            entries.retain(|entry| !entry.path.contains("/Helpers/"));
        }
        build_zip(&entries)
    }

    fn station_zip() -> Vec<u8> {
        station_zip_with_plist(&station_plist("com.nckrtl.conn-server"))
    }

    fn conn_gpui_zip(include_db_helper: bool) -> Vec<u8> {
        let cef_helper = fake_macho(b"conn-web-standalone-helper");
        conn_gpui_zip_with_helpers(
            &conn_gpui_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT)),
            include_db_helper,
            &cef_helper,
            &cef_helper,
        )
    }

    fn conn_gpui_zip_with_helpers(
        plist: &str,
        include_db_helper: bool,
        cef_helper_exe: &[u8],
        cef_renderer_exe: &[u8],
    ) -> Vec<u8> {
        conn_gpui_zip_rooted(
            ApprovedBundle::ConnGpui.bundle_name(),
            plist,
            include_db_helper,
            cef_helper_exe,
            cef_renderer_exe,
        )
    }

    /// Builds a Commander ZIP under an arbitrary top-level `root` directory so tests cover both
    /// the primary `Commander.app` and the legacy rename-transition `Conn GPUI.app` payloads.
    fn conn_gpui_zip_rooted(
        root: &str,
        plist: &str,
        include_db_helper: bool,
        cef_helper_exe: &[u8],
        cef_renderer_exe: &[u8],
    ) -> Vec<u8> {
        conn_gpui_zip_rooted_with_extra(
            root,
            plist,
            include_db_helper,
            cef_helper_exe,
            cef_renderer_exe,
            &[],
        )
    }

    /// [`conn_gpui_zip_rooted`] plus extra bundle-relative `(path, mode, bytes)` members.
    fn conn_gpui_zip_rooted_with_extra(
        root: &str,
        plist: &str,
        include_db_helper: bool,
        cef_helper_exe: &[u8],
        cef_renderer_exe: &[u8],
        extra: &[(&str, u32, &[u8])],
    ) -> Vec<u8> {
        let app_exe = fake_macho(b"conn-app-bin");
        let browser_exe = fake_macho(b"conn-browser-panel-bin");
        let db_exe = fake_macho(b"conn-database-helper-bin");
        let mut members: Vec<(String, u32, &[u8])> = vec![
            (format!("{root}/"), 0o040_755, &[]),
            (format!("{root}/Contents/"), 0o040_755, &[]),
            (format!("{root}/Contents/MacOS/"), 0o040_755, &[]),
            (format!("{root}/Contents/Resources/"), 0o040_755, &[]),
            (
                format!("{root}/Contents/Info.plist"),
                0o100_644,
                plist.as_bytes(),
            ),
            (
                format!("{root}/Contents/MacOS/conn-app"),
                0o100_755,
                &app_exe,
            ),
            (
                format!("{root}/Contents/MacOS/conn-browser-panel"),
                0o100_755,
                &browser_exe,
            ),
            (
                format!("{root}/Contents/MacOS/conn-cef-helper"),
                0o100_755,
                cef_helper_exe,
            ),
            (
                format!("{root}/Contents/MacOS/conn-cef-renderer"),
                0o100_755,
                cef_renderer_exe,
            ),
            (
                format!("{root}/Contents/Resources/Conn.icns"),
                0o100_644,
                b"icns",
            ),
        ];
        if include_db_helper {
            members.push((
                format!("{root}/Contents/MacOS/conn-database-helper"),
                0o100_755,
                &db_exe,
            ));
        }
        for &(rel, mode, data) in extra {
            members.push((format!("{root}/{rel}"), mode, data));
        }
        let entries: Vec<ZipFixtureEntry<'_>> = members
            .iter()
            .map(|(path, unix_mode, data)| ZipFixtureEntry {
                path: path.as_str(),
                unix_mode: *unix_mode,
                data,
            })
            .collect();
        build_zip(&entries)
    }

    const TEST_SIGNING_HOST: &str = "signer-mac";
    const TEST_TEAM_ID: &str = "TEAMID1234";

    fn test_signing_policy() -> policy_config::AppleSigningPolicy {
        policy_config::AppleSigningPolicy {
            schema: 1,
            identity: policy_config::AppleSigningIdentity {
                team_id: TEST_TEAM_ID.to_owned(),
                certificate_class: "Developer ID Application".to_owned(),
                notary_profiles: Vec::new(),
            },
            bundles: Vec::new(),
            binaries: Vec::new(),
        }
    }

    fn mini_root_host() -> HostState {
        HostState {
            node: TEST_SIGNING_HOST.to_owned(),
            is_macos: true,
            effective_uid: 0,
            console_uid: Some(501),
            primary_user: Some(SigningUser {
                name: "signer".to_owned(),
                uid: 501,
                gid: 20,
                home: PathBuf::from("/Users/signer"),
            }),
            signing_policy: Some(test_signing_policy()),
            state_dir: None,
            simulate_unprivileged_fs: true,
        }
    }

    struct FakeObjects {
        in_bucket: BTreeMap<String, Vec<u8>>,
        out_bucket: RefCell<BTreeMap<String, Vec<u8>>>,
        download_calls: RefCell<usize>,
    }

    impl FakeObjects {
        fn with_input(key: &str, bytes: Vec<u8>) -> Self {
            let mut in_bucket = BTreeMap::new();
            in_bucket.insert(key.to_owned(), bytes);
            Self {
                in_bucket,
                out_bucket: RefCell::new(BTreeMap::new()),
                download_calls: RefCell::new(0),
            }
        }
    }

    impl ObjectChannel for FakeObjects {
        fn out_bucket(&self) -> String {
            "orbit-out-mini".to_owned()
        }

        fn download(&self, object: &str, dest: &Path, limit: u64) -> Result<(u64, String), String> {
            *self.download_calls.borrow_mut() += 1;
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
            let mut bucket = self.out_bucket.borrow_mut();
            if bucket.contains_key(object) {
                return Err("output key already written; refusing append/overwrite".to_owned());
            }
            bucket.insert(object.to_owned(), data.clone());
            Ok((data.len() as u64, sha256_bytes(&data)))
        }
    }

    #[derive(Clone, Default)]
    struct Faults {
        managername_output: Option<String>,
        security_output: Option<String>,
        hv_vmm_present: Option<String>,
        local_hostname: Option<String>,
        short_hostname: Option<String>,
        codesign_sign_failure: Option<String>,
        grow_signature_past_page: bool,
        tamper_executable_code_on_sign: bool,
        tamper_resource_on_sign: bool,
        tamper_plist_commit_on_sign: bool,
        tamper_plist_cef_on_sign: bool,
        drop_extra_exec_on_sign: bool,
        override_details: Option<String>,
        override_requirement: Option<String>,
        override_entitlements: Option<String>,
        override_target_entitlements: BTreeMap<String, String>,
        cancel_on_sign: Option<Arc<AtomicBool>>,
        block_and_cancel_on_sign: Option<Arc<AtomicBool>>,
        substitute_work_resource_on_extract: bool,
        replace_out_zip_with_symlink: Option<PathBuf>,
        replace_out_dir_with_symlink: Option<PathBuf>,
        replace_out_zip_with_hardlink: Option<PathBuf>,
        replace_compare_strip_with_symlink: Option<PathBuf>,
        replace_compare_strip_with_hardlink: Option<PathBuf>,
        forge_signed_strip_from_unsigned: bool,
        substitute_verify_resource_on_extract: bool,
        substitute_verify_binary_on_extract: bool,
        inject_output_tar_pax: bool,
        inject_output_tar_extra_file: bool,
        inject_verify_symlink: Option<PathBuf>,
        inject_verify_hardlink: Option<PathBuf>,
    }

    struct FakeRunner {
        calls: RefCell<Vec<Vec<String>>>,
        signed_order: RefCell<Vec<(String, String)>>,
        signed_meta: RefCell<BTreeMap<String, (String, String)>>,
        signed_entitlements: RefCell<BTreeMap<String, Option<String>>>,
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
                signed_entitlements: RefCell::new(BTreeMap::new()),
                observed_scratch: RefCell::new(None),
                faults,
            }
        }

        fn strip_wrapper<'a>(&self, argv: &'a [String]) -> (&'a str, &'a [String]) {
            let env_idx = argv
                .iter()
                .position(|a| a == ENV_PATH)
                .expect("env -i wrapper in argv");
            let tool_idx = argv[env_idx + 1..]
                .iter()
                .position(|a| {
                    matches!(
                        a.as_str(),
                        LAUNCHCTL_PATH
                            | SECURITY_PATH
                            | chromium::SYSCTL_PATH
                            | chromium::SCUTIL_PATH
                            | chromium::HOSTNAME_PATH
                            | MKDIR_PATH
                            | CP_PATH
                            | CHMOD_PATH
                            | DITTO_PATH
                            | TAR_PATH
                            | PLUTIL_PATH
                            | CODESIGN_PATH
                    )
                })
                .map(|rel| env_idx + 1 + rel)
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

    fn sleep_binary_path() -> &'static str {
        if Path::new("/bin/sleep").exists() {
            "/bin/sleep"
        } else {
            "/usr/bin/sleep"
        }
    }

    impl ToolRunner for FakeRunner {
        fn run(&self, argv: &[String], _timeout: Duration) -> Result<ToolOutput, ToolRunError> {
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
            let fail = |msg: String| ToolRunError::Failed(msg);
            match tool {
                LAUNCHCTL_PATH => {
                    assert_eq!(args, ["managername"]);
                    let stdout = self
                        .faults
                        .managername_output
                        .clone()
                        .unwrap_or_else(|| "Aqua\n".to_owned());
                    ok(stdout, String::new())
                }
                SECURITY_PATH => {
                    if args.first().map(String::as_str) == Some("cms") {
                        let i_pos = args.iter().position(|a| a == "-i").expect("cms -i");
                        let raw = fs::read_to_string(&args[i_pos + 1])
                            .map_err(|e| fail(e.to_string()))?;
                        return ok(raw, String::new());
                    }
                    let stdout = self.faults.security_output.clone().unwrap_or_else(|| {
                        format!(
                            "  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Developer ID Application: Example Signer ({TEST_TEAM_ID})\"\n     1 valid identities found\n"
                        )
                    });
                    ok(stdout, String::new())
                }
                chromium::SYSCTL_PATH => {
                    assert_eq!(args, ["-n", "kern.hv_vmm_present"]);
                    let stdout = self
                        .faults
                        .hv_vmm_present
                        .clone()
                        .unwrap_or_else(|| "0\n".to_owned());
                    ok(stdout, String::new())
                }
                chromium::SCUTIL_PATH => {
                    assert_eq!(args, ["--get", "LocalHostName"]);
                    let stdout = self
                        .faults
                        .local_hostname
                        .clone()
                        .unwrap_or_else(|| format!("{TEST_SIGNING_HOST}\n"));
                    ok(stdout, String::new())
                }
                chromium::HOSTNAME_PATH => {
                    assert_eq!(args, ["-s"]);
                    let stdout = self
                        .faults
                        .short_hostname
                        .clone()
                        .unwrap_or_else(|| format!("{TEST_SIGNING_HOST}\n"));
                    ok(stdout, String::new())
                }
                MKDIR_PATH => {
                    let (mode, dirs) = if args.first().map(String::as_str) == Some("-m") {
                        let parsed =
                            u32::from_str_radix(&args[1], 8).map_err(|e| fail(e.to_string()))?;
                        (Some(parsed), &args[2..])
                    } else {
                        (None, args)
                    };
                    for dir in dirs {
                        fs::create_dir(dir).map_err(|e| fail(e.to_string()))?;
                        if let Some(m) = mode {
                            fs::set_permissions(dir, fs::Permissions::from_mode(m))
                                .map_err(|e| fail(e.to_string()))?;
                        }
                    }
                    ok(String::new(), String::new())
                }
                CP_PATH => {
                    let src = Path::new(&args[0]);
                    let dst = Path::new(&args[1]);
                    let data = fs::read(src).map_err(|e| fail(e.to_string()))?;
                    let mode = fs::metadata(src)
                        .map_err(|e| fail(e.to_string()))?
                        .permissions()
                        .mode()
                        & 0o7777;
                    fs::write(dst, data).map_err(|e| fail(e.to_string()))?;
                    // Mirror macOS BSD `cp`, which inherits read-only source mode onto new dst.
                    fs::set_permissions(dst, fs::Permissions::from_mode(mode))
                        .map_err(|e| fail(e.to_string()))?;
                    ok(String::new(), String::new())
                }
                CHMOD_PATH => {
                    let mode = u32::from_str_radix(&args[0], 8).map_err(|e| fail(e.to_string()))?;
                    for path in &args[1..] {
                        fs::set_permissions(path, fs::Permissions::from_mode(mode))
                            .map_err(|e| fail(e.to_string()))?;
                    }
                    ok(String::new(), String::new())
                }
                DITTO_PATH => {
                    if args.first().map(String::as_str) == Some("-x") {
                        let zip = Path::new(&args[args.len() - 2]);
                        let dest = Path::new(&args[args.len() - 1]);
                        extract_stored_zip(zip, dest).map_err(fail)?;
                        let is_work = dest.file_name().and_then(|n| n.to_str()) == Some("work");
                        let is_verify = dest.file_name().and_then(|n| n.to_str()) == Some("verify");
                        if is_work && self.faults.substitute_work_resource_on_extract {
                            fs::write(
                                dest.join("Conn Server.app/Contents/Resources/AppIcon.icns"),
                                b"substituted-before-signing",
                            )
                            .map_err(|e| fail(e.to_string()))?;
                        }
                        if is_verify && self.faults.substitute_verify_resource_on_extract {
                            fs::write(
                                dest.join("Conn Server.app/Contents/Resources/AppIcon.icns"),
                                b"substituted-verify-tree",
                            )
                            .map_err(|e| fail(e.to_string()))?;
                        }
                        if is_verify && let Some(target) = &self.faults.inject_verify_symlink {
                            let icon = dest.join("Conn Server.app/Contents/Resources/AppIcon.icns");
                            fs::remove_file(&icon).map_err(|e| fail(e.to_string()))?;
                            symlink(target, &icon).map_err(|e| fail(e.to_string()))?;
                        }
                        if is_verify && let Some(target) = &self.faults.inject_verify_hardlink {
                            let icon = dest.join("Conn Server.app/Contents/Resources/AppIcon.icns");
                            fs::remove_file(&icon).map_err(|e| fail(e.to_string()))?;
                            fs::hard_link(target, &icon).map_err(|e| fail(e.to_string()))?;
                        }
                        ok(String::new(), String::new())
                    } else if args.first().map(String::as_str) == Some("-c") {
                        let src = Path::new(&args[args.len() - 2]);
                        let out = Path::new(&args[args.len() - 1]);
                        pack_stored_zip(src, out).map_err(fail)?;
                        if let Some(target) = &self.faults.replace_out_zip_with_symlink {
                            fs::remove_file(out).map_err(|e| fail(e.to_string()))?;
                            symlink(target, out).map_err(|e| fail(e.to_string()))?;
                        } else if let Some(target_dir) = &self.faults.replace_out_dir_with_symlink {
                            let out_dir = out.parent().expect("out dir");
                            fs::remove_dir_all(out_dir).map_err(|e| fail(e.to_string()))?;
                            symlink(target_dir, out_dir).map_err(|e| fail(e.to_string()))?;
                        } else if let Some(target) = &self.faults.replace_out_zip_with_hardlink {
                            fs::remove_file(out).map_err(|e| fail(e.to_string()))?;
                            fs::hard_link(target, out).map_err(|e| fail(e.to_string()))?;
                        }
                        ok(String::new(), String::new())
                    } else {
                        Err(fail(format!("unexpected ditto args: {args:?}")))
                    }
                }
                TAR_PATH => {
                    if let Some(f_pos) = args.iter().position(|a| a == "-xzpf") {
                        let tar_path = Path::new(&args[f_pos + 1]);
                        let c_pos = args.iter().position(|a| a == "-C").expect("tar -C");
                        let dest = Path::new(&args[c_pos + 1]);
                        extract_tar_gz_for_test(tar_path, dest).map_err(fail)?;
                        let is_verify = dest.file_name().and_then(|n| n.to_str()) == Some("verify");
                        let bin_path = dest.join(ORBIT_AGENT_BINARY_NAME);
                        if is_verify && self.faults.substitute_verify_binary_on_extract {
                            let mut swapped =
                                fs::read(&bin_path).map_err(|e| fail(e.to_string()))?;
                            swapped[256] ^= 0xaa;
                            fs::write(&bin_path, swapped).map_err(|e| fail(e.to_string()))?;
                        }
                        if is_verify && let Some(target) = &self.faults.inject_verify_symlink {
                            fs::remove_file(&bin_path).map_err(|e| fail(e.to_string()))?;
                            symlink(target, &bin_path).map_err(|e| fail(e.to_string()))?;
                        }
                        if is_verify && let Some(target) = &self.faults.inject_verify_hardlink {
                            fs::remove_file(&bin_path).map_err(|e| fail(e.to_string()))?;
                            fs::hard_link(target, &bin_path).map_err(|e| fail(e.to_string()))?;
                        }
                        ok(String::new(), String::new())
                    } else if let Some(f_pos) = args.iter().position(|a| a == "-czf") {
                        let out_path = Path::new(&args[f_pos + 1]);
                        let c_pos = args.iter().position(|a| a == "-C").expect("tar -C");
                        let src_dir = Path::new(&args[c_pos + 1]);
                        let entry_name = &args[c_pos + 2];
                        let src_bin = src_dir.join(entry_name);
                        let bytes = fs::read(&src_bin).map_err(|e| fail(e.to_string()))?;
                        let mode = fs::metadata(&src_bin)
                            .map_err(|e| fail(e.to_string()))?
                            .permissions()
                            .mode()
                            & 0o7777;
                        let archive_bytes = if self.faults.inject_output_tar_pax {
                            build_tar_gz_with_pax(
                                entry_name,
                                &bytes,
                                mode,
                                b"20 mtime=1700000000\n",
                            )
                        } else if self.faults.inject_output_tar_extra_file {
                            build_tar_gz_entries(&[
                                (entry_name.as_str(), bytes.as_slice(), mode),
                                ("extra.txt", b"unexpected", 0o644),
                            ])
                        } else {
                            build_ustar_gz(entry_name, &bytes, mode)
                        };
                        fs::write(out_path, archive_bytes).map_err(|e| fail(e.to_string()))?;
                        if let Some(target) = &self.faults.replace_out_zip_with_symlink {
                            fs::remove_file(out_path).map_err(|e| fail(e.to_string()))?;
                            symlink(target, out_path).map_err(|e| fail(e.to_string()))?;
                        } else if let Some(target) = &self.faults.replace_out_zip_with_hardlink {
                            fs::remove_file(out_path).map_err(|e| fail(e.to_string()))?;
                            fs::hard_link(target, out_path).map_err(|e| fail(e.to_string()))?;
                        }
                        ok(String::new(), String::new())
                    } else {
                        Err(fail(format!("unexpected tar args: {args:?}")))
                    }
                }
                PLUTIL_PATH => {
                    let plist = Path::new(args.last().expect("plist path"));
                    let xml = fs::read_to_string(plist).map_err(|e| fail(e.to_string()))?;
                    ok(xml, String::new())
                }
                CODESIGN_PATH => {
                    if args.first().map(String::as_str) == Some("--force") {
                        if let Some(cancel) = &self.faults.block_and_cancel_on_sign {
                            let cancel_bg = Arc::clone(cancel);
                            let handle = std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_millis(30));
                                cancel_bg.store(true, Ordering::Release);
                            });
                            let real_runner = SystemToolRunner {
                                cancel: Some(Arc::clone(cancel)),
                            };
                            let sleep_argv = vec![sleep_binary_path().to_owned(), "30".to_owned()];
                            let res = real_runner.run(&sleep_argv, SIGN_TOOL_TIMEOUT);
                            let _ = handle.join();
                            return res;
                        }
                        if let Some(stderr) = &self.faults.codesign_sign_failure {
                            return Ok(ToolOutput {
                                success: false,
                                code: Some(1),
                                stdout: String::new(),
                                stderr: stderr.clone(),
                            });
                        }
                        if let Some(flag) = &self.faults.cancel_on_sign {
                            flag.store(true, Ordering::Release);
                        }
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
                        let ent_xml = if let Some(ent_pos) =
                            args.iter().position(|a| a == "--entitlements")
                        {
                            let ent_path = Path::new(&args[ent_pos + 1]);
                            assert!(
                                ent_path
                                    .parent()
                                    .and_then(|p| p.file_name())
                                    .and_then(|n| n.to_str())
                                    == Some("in"),
                                "entitlements plist must be staged in root-owned immutable in/"
                            );
                            Some(fs::read_to_string(ent_path).map_err(|e| fail(e.to_string()))?)
                        } else {
                            None
                        };
                        self.signed_order
                            .borrow_mut()
                            .push((key.clone(), id.clone()));
                        self.signed_meta.borrow_mut().insert(key.clone(), (id, req));
                        self.signed_entitlements.borrow_mut().insert(key, ent_xml);

                        let sig_payload = if self.faults.grow_signature_past_page {
                            vec![0x5Au8; PAGE + 128]
                        } else {
                            b"developer-id-signature-blob".to_vec()
                        };

                        if target.is_dir() {
                            let sig_dir = target.join("Contents/_CodeSignature");
                            fs::create_dir_all(&sig_dir).map_err(|e| fail(e.to_string()))?;
                            fs::set_permissions(&sig_dir, fs::Permissions::from_mode(0o755))
                                .map_err(|e| fail(e.to_string()))?;
                            let cr = sig_dir.join("CodeResources");
                            fs::write(&cr, b"<plist><dict/></plist>")
                                .map_err(|e| fail(e.to_string()))?;
                            fs::set_permissions(&cr, fs::Permissions::from_mode(0o644))
                                .map_err(|e| fail(e.to_string()))?;
                            let macos_dir = target.join("Contents/MacOS");
                            for entry in
                                fs::read_dir(&macos_dir).map_err(|e| fail(e.to_string()))?
                            {
                                let p = entry.map_err(|e| fail(e.to_string()))?.path();
                                if fs::symlink_metadata(&p)
                                    .map_err(|e| fail(e.to_string()))?
                                    .file_type()
                                    .is_symlink()
                                {
                                    continue;
                                }
                                let orig = fs::read(&p).map_err(|e| fail(e.to_string()))?;
                                let mut resigned = resign_arm64_macho(&orig, &sig_payload);
                                if self.faults.tamper_executable_code_on_sign {
                                    // Flip one byte inside __TEXT code while keeping valid Mach-O & signature layout.
                                    resigned[256] ^= 0xff;
                                }
                                fs::write(&p, resigned).map_err(|e| fail(e.to_string()))?;
                            }
                            let is_nested_helper = target.file_name().and_then(|n| n.to_str())
                                == Some("Factory Portal.app")
                                || target.ends_with("Orbit Remote Control Helper.app");
                            if !is_nested_helper && self.faults.tamper_resource_on_sign {
                                fs::write(
                                    target.join("Contents/Resources/AppIcon.icns"),
                                    b"tampered!",
                                )
                                .map_err(|e| fail(e.to_string()))?;
                            }
                            if !is_nested_helper && self.faults.tamper_plist_commit_on_sign {
                                fs::write(
                                    target.join("Contents/Info.plist"),
                                    station_plist_with_meta(
                                        "com.nckrtl.conn-server",
                                        SAMPLE_VERSION,
                                        Some("ffffffffffffffffffffffffffffffffffffffff"),
                                    ),
                                )
                                .map_err(|e| fail(e.to_string()))?;
                            }
                            if !is_nested_helper && self.faults.tamper_plist_cef_on_sign {
                                fs::write(
                                    target.join("Contents/Info.plist"),
                                    conn_gpui_plist_with_cef(
                                        SAMPLE_VERSION,
                                        Some(SAMPLE_COMMIT),
                                        Some(CEF_VERSION),
                                        Some(
                                            "102030405060708090a0b0c0d0e0f001102030405060708090a0b0c0d0e0f001",
                                        ),
                                        Some(SAMPLE_SIGNED_CEF_BYTES),
                                    ),
                                )
                                .map_err(|e| fail(e.to_string()))?;
                            }
                            if !is_nested_helper && self.faults.drop_extra_exec_on_sign {
                                let rogue = target.join("Contents/MacOS/rogue");
                                fs::write(&rogue, fake_macho(b"rogue"))
                                    .map_err(|e| fail(e.to_string()))?;
                                fs::set_permissions(&rogue, fs::Permissions::from_mode(0o755))
                                    .map_err(|e| fail(e.to_string()))?;
                            }
                        } else {
                            let orig = fs::read(target).map_err(|e| fail(e.to_string()))?;
                            let mut resigned = resign_arm64_macho(&orig, &sig_payload);
                            if self.faults.tamper_executable_code_on_sign {
                                resigned[256] ^= 0xff;
                            }
                            fs::write(target, resigned).map_err(|e| fail(e.to_string()))?;
                        }
                        ok(String::new(), String::new())
                    } else if args.first().map(String::as_str) == Some("--remove-signature") {
                        let target = Path::new(args.last().expect("target"));
                        let orig = fs::read(target).map_err(|e| fail(e.to_string()))?;
                        let stripped = strip_arm64_macho(&orig);
                        fs::write(target, stripped).map_err(|e| fail(e.to_string()))?;
                        if target
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("signed-strip-"))
                        {
                            if let Some(link_target) =
                                &self.faults.replace_compare_strip_with_symlink
                            {
                                fs::remove_file(target).map_err(|e| fail(e.to_string()))?;
                                symlink(link_target, target).map_err(|e| fail(e.to_string()))?;
                            } else if let Some(link_target) =
                                &self.faults.replace_compare_strip_with_hardlink
                            {
                                fs::remove_file(target).map_err(|e| fail(e.to_string()))?;
                                fs::hard_link(link_target, target)
                                    .map_err(|e| fail(e.to_string()))?;
                            } else if self.faults.forge_signed_strip_from_unsigned {
                                let unsigned_copy = target
                                    .parent()
                                    .expect("compare dir")
                                    .join("unsigned-strip-0");
                                let forged =
                                    fs::read(&unsigned_copy).map_err(|e| fail(e.to_string()))?;
                                fs::write(target, forged).map_err(|e| fail(e.to_string()))?;
                            }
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
                                "Executable={}\nIdentifier={id}\nCodeDirectory v=20500 size=100 flags=0x10000(runtime) hashes=1\nAuthority=Developer ID Application: Example Signer ({TEST_TEAM_ID})\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTimestamp=Dec 15, 2026 at 12:00:00 PM\nTeamIdentifier={TEST_TEAM_ID}\n",
                                target.display()
                            )
                        });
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
                        let target = Path::new(args.last().expect("target"));
                        let key = target.file_name().and_then(|n| n.to_str()).unwrap();
                        let stdout = self
                            .faults
                            .override_target_entitlements
                            .get(key)
                            .cloned()
                            .or_else(|| self.faults.override_entitlements.clone())
                            .or_else(|| {
                                self.signed_entitlements
                                    .borrow()
                                    .get(key)
                                    .cloned()
                                    .flatten()
                            })
                            .unwrap_or_else(|| {
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict/></plist>\n".to_owned()
                            });
                        ok(stdout, "Executable=/ignored/stderr\n".to_owned())
                    } else {
                        Err(fail(format!("unexpected codesign args: {args:?}")))
                    }
                }
                other => Err(fail(format!("unexpected tool {other}"))),
            }
        }
    }

    fn order_json(bundle: ApprovedBundle, helpers: Vec<ApprovedHelper>, zip_bytes: &[u8]) -> Value {
        let order = AppSignOrder {
            bundle: bundle.into(),
            helpers: helpers.into_iter().map(Into::into).collect(),
            expected_bundle_id: bundle.bundle_id().to_owned(),
            release_version: SAMPLE_VERSION.to_owned(),
            source_commit: SAMPLE_COMMIT.to_owned(),
            signed_cef_runtime: bundle
                .requires_signed_cef_runtime()
                .then(sample_signed_cef_binding),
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
    fn signs_remote_control_inside_out_and_refuses_mixed_identities() {
        let bundle = ApprovedBundle::RemoteControl;
        let helper = ApprovedHelper::RemoteControlHelper;
        let service = fake_macho(b"remote-control");
        let screen = fake_macho(b"remote-control-helper");
        let info = |id: &str, exe: &str, name: &str| {
            format!(
                r#"<?xml version="1.0"?>
<plist version="1.0"><dict>
<key>CFBundleName</key><string>{name}</string>
<key>CFBundleDisplayName</key><string>{name}</string>
<key>CFBundleIdentifier</key><string>{id}</string>
<key>CFBundleExecutable</key><string>{exe}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>{SAMPLE_VERSION}</string>
</dict></plist>"#
            )
        };
        let outer = info(
            bundle.bundle_id(),
            bundle.executable_name(),
            "Orbit Remote Control",
        );
        let inner = info(
            helper.identifier(),
            "orbit-remote-control-helper",
            "Orbit Remote Control Helper",
        );
        let service_agent = include_str!(
            "../../../../apps/remote-control/resources/dev.hardimpact.orbit.remote-control.plist"
        );
        let helper_agent = include_str!(
            "../../../../apps/remote-control/macos/Resources/dev.hardimpact.orbit.remote-control.helper.plist"
        );
        let wrong_helper = helper_agent.replace("orbit-remote-control-helper", "ConnScreen");
        let override_service = service_agent.replace(
            "<key>Label</key>",
            "<key>Program</key><string>synthetic-private-value</string><key>Label</key>",
        );
        for (outer, inner, service_agent, helper_agent, valid) in [
            (
                outer.clone(),
                inner.clone(),
                service_agent,
                helper_agent,
                true,
            ),
            (
                outer.clone(),
                inner.clone(),
                service_agent,
                wrong_helper.as_str(),
                false,
            ),
            (
                outer.clone(),
                inner.clone(),
                override_service.as_str(),
                helper_agent,
                false,
            ),
            (
                outer.replace(bundle.bundle_id(), "com.nckrtl.conn-server"),
                inner.clone(),
                service_agent,
                helper_agent,
                false,
            ),
            (
                outer.replace(bundle.executable_name(), "conn-server"),
                inner.clone(),
                service_agent,
                helper_agent,
                false,
            ),
            (
                outer.clone(),
                inner.replace(helper.identifier(), "com.nckrtl.conn-screen"),
                service_agent,
                helper_agent,
                false,
            ),
            (
                outer,
                inner.replace("orbit-remote-control-helper", "ConnScreen"),
                service_agent,
                helper_agent,
                false,
            ),
        ] {
            let zip = build_zip(&[
                ZipFixtureEntry {
                    path: "Orbit Remote Control.app/Contents/Info.plist",
                    unix_mode: 0o100_644,
                    data: outer.as_bytes(),
                },
                ZipFixtureEntry {
                    path: "Orbit Remote Control.app/Contents/MacOS/orbit-remote-control",
                    unix_mode: 0o100_755,
                    data: &service,
                },
                ZipFixtureEntry {
                    path: "Orbit Remote Control.app/Contents/Resources/dev.hardimpact.orbit.remote-control.plist",
                    unix_mode: 0o100_644,
                    data: service_agent.as_bytes(),
                },
                ZipFixtureEntry {
                    path: "Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app/Contents/Info.plist",
                    unix_mode: 0o100_644,
                    data: inner.as_bytes(),
                },
                ZipFixtureEntry {
                    path: "Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app/Contents/MacOS/orbit-remote-control-helper",
                    unix_mode: 0o100_755,
                    data: &screen,
                },
                ZipFixtureEntry {
                    path: "Orbit Remote Control.app/Contents/Helpers/Orbit Remote Control Helper.app/Contents/Resources/dev.hardimpact.orbit.remote-control.helper.plist",
                    unix_mode: 0o100_644,
                    data: helper_agent.as_bytes(),
                },
            ]);
            let params = order_json(bundle, vec![helper], &zip);
            if valid {
                let rejected = FakeRunner::with_faults(Faults {
                    codesign_sign_failure: Some("synthetic-private-value".into()),
                    ..Faults::default()
                });
                let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
                let err = run(&mini_root_host(), &objects, &rejected, &params).unwrap_err();
                assert_eq!(err.code(), error_code::SIGN_FAILED);
                assert!(!err.message().contains("synthetic-private-value"));
                assert!(objects.out_bucket.borrow().is_empty());
            }
            let objects = FakeObjects::with_input("sign-in-00000001", zip);
            let runner = FakeRunner::new();
            let result = run(&mini_root_host(), &objects, &runner, &params);
            if valid {
                let receipt: AppSignReceipt = serde_json::from_value(result.unwrap()).unwrap();
                assert_eq!(receipt.signed_helpers, [helper]);
                assert_eq!(receipt.team_id, TEST_TEAM_ID);
                let calls = runner.calls.borrow();
                assert!(
                    !calls
                        .iter()
                        .flatten()
                        .any(|arg| Path::new(arg).ends_with("xcrun")),
                    "Remote Control fleet signing must not invoke xcrun"
                );
                let count_calls = |flags: &[&str]| {
                    calls
                        .iter()
                        .filter(|call| call.windows(flags.len()).any(|args| args == flags))
                        .count()
                };
                assert_eq!(count_calls(&["--options", "runtime", "--timestamp"]), 2);
                assert_eq!(count_calls(&["--verify", "--strict", "--deep"]), 2);
                let uploaded = objects.out_bucket.borrow();
                let signed_zip = uploaded
                    .get(receipt.output.object.as_str())
                    .expect("uploaded ZIP");
                assert_eq!(receipt.sha256.as_str(), sha256_bytes(signed_zip));
                assert_eq!(
                    *runner.signed_order.borrow(),
                    vec![
                        (
                            "Orbit Remote Control Helper.app".into(),
                            helper.identifier().into()
                        ),
                        (bundle.bundle_name().into(), bundle.bundle_id().into()),
                    ]
                );
            } else {
                let err = result.unwrap_err();
                assert_eq!(err.code(), error_code::POLICY_VIOLATION);
                assert!(!err.message().contains("synthetic-private-value"));
                assert!(runner.signed_order.borrow().is_empty());
                assert!(objects.out_bucket.borrow().is_empty());
            }
        }
    }

    #[test]
    fn signs_station_and_verifies_reextracted_package_and_receipt() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        // Exercise __LINKEDIT.vmsize page rounding on signature replacement (Station retainedLayout).
        let runner = FakeRunner::with_faults(Faults {
            grow_signature_past_page: true,
            ..Faults::default()
        });

        let out = run(&mini_root_host(), &objects, &runner, &params).expect("station signed");
        let out_keys: BTreeSet<&str> = out
            .as_object()
            .expect("receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            out_keys,
            APP_RECEIPT_FIELDS.iter().copied().collect::<BTreeSet<_>>(),
            "Station receipt must omit signed_cef_runtime and preserve exact wire shape"
        );
        let receipt: AppSignReceipt = serde_json::from_value(out).expect("receipt");

        assert_eq!(receipt.bundle, ApprovedBundle::Station);
        assert_eq!(receipt.bundle_id, "com.nckrtl.conn-server");
        assert_eq!(receipt.team_id, TEST_TEAM_ID);
        assert_eq!(receipt.signed_helpers, vec![ApprovedHelper::FactoryPortal]);
        assert!(receipt.signed_cef_runtime.is_none());
        assert_eq!(receipt.output.bucket, "orbit-out-mini");
        assert_eq!(receipt.output.object.as_str(), "sign-out-0000001");
        assert_eq!(
            *runner.signed_order.borrow(),
            vec![
                (
                    "Factory Portal.app".to_owned(),
                    "com.nckrtl.conn-screen".to_owned(),
                ),
                (
                    "Conn Server.app".to_owned(),
                    "com.nckrtl.conn-server".to_owned(),
                ),
            ],
            "Factory Portal.app must be signed inside-out before Conn Server.app"
        );
        assert_eq!(
            runner
                .signed_entitlements
                .borrow()
                .get("Factory Portal.app"),
            Some(&None),
            "Factory Portal.app must receive zero entitlements"
        );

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

        // launchctl managername ran first, before security find-identity.
        assert_eq!(calls[0].last().map(String::as_str), Some("managername"));
        assert!(calls[1].contains(&SECURITY_PATH.to_owned()));

        // Verify signature-normalized comparison invoked `codesign --remove-signature` on both
        // baseline and signed copies of `conn-server` and nested `ConnScreen`.
        let strip_calls = calls
            .iter()
            .filter(|a| {
                a.contains(&CODESIGN_PATH.to_owned())
                    && a.contains(&"--remove-signature".to_owned())
            })
            .count();
        assert_eq!(strip_calls, 4);

        // Verify exact inside-out signing: Factory Portal.app first, then Conn Server.app, each
        // with hardened runtime, secure timestamp, strict designated requirement, zero entitlements.
        let sign_calls: Vec<&Vec<String>> = calls
            .iter()
            .filter(|a| a.contains(&CODESIGN_PATH.to_owned()) && a.contains(&"--force".to_owned()))
            .collect();
        assert_eq!(
            sign_calls.len(),
            2,
            "expected nested helper + outer bundle sign calls"
        );
        let helper_sign_call = sign_calls[0];
        assert!(helper_sign_call.contains(&"--options".to_owned()));
        assert!(helper_sign_call.contains(&"runtime".to_owned()));
        assert!(helper_sign_call.contains(&"--timestamp".to_owned()));
        assert!(!helper_sign_call.contains(&"--entitlements".to_owned()));
        assert!(!helper_sign_call.contains(&"--deep".to_owned()));
        assert!(helper_sign_call.contains(&format!(
            "=designated => {}",
            ApprovedHelper::FactoryPortal.designated_requirement(TEST_TEAM_ID)
        )));
        let sign_call = sign_calls[1];
        assert!(sign_call.contains(&"--options".to_owned()));
        assert!(sign_call.contains(&"runtime".to_owned()));
        assert!(sign_call.contains(&"--timestamp".to_owned()));
        assert!(!sign_call.contains(&"--entitlements".to_owned()));
        assert!(!sign_call.contains(&"--deep".to_owned()));
        assert!(sign_call.contains(&format!(
            "=designated => {}",
            ApprovedBundle::Station.designated_requirement(TEST_TEAM_ID)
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

        // Station must preserve its existing tool surface without adding physical-mini probes.
        assert!(
            !calls.iter().any(|a| {
                a.contains(&chromium::SYSCTL_PATH.to_owned())
                    || a.contains(&chromium::SCUTIL_PATH.to_owned())
                    || a.contains(&chromium::HOSTNAME_PATH.to_owned())
            }),
            "Station signing must not alter its existing tool invocation surface"
        );

        let scratch = runner.observed_scratch.borrow().clone().expect("scratch");
        assert!(
            !scratch.exists(),
            "temp workspace must be cleaned on success"
        );
    }

    #[test]
    fn signs_commander_and_verifies_cef_binding_physical_mini_entitlements_and_receipt() {
        let zip = conn_gpui_zip(true);
        let binding = sample_signed_cef_binding();
        let params = order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &zip);
        let order: AppSignOrder = serde_json::from_value(params.clone()).expect("order");
        order
            .validate()
            .expect("commander order with signed_cef_runtime must validate");

        let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
        let runner = FakeRunner::with_faults(Faults {
            grow_signature_past_page: true,
            ..Faults::default()
        });

        let out = run(&mini_root_host(), &objects, &runner, &params)
            .expect("Commander release signing must succeed on physical mini with valid CEF pin");
        let out_keys: BTreeSet<&str> = out
            .as_object()
            .expect("receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            out_keys,
            COMMANDER_APP_RECEIPT_FIELDS
                .iter()
                .copied()
                .collect::<BTreeSet<_>>(),
            "Commander receipt must match exact wire shape including signed_cef_runtime"
        );
        let receipt: AppSignReceipt = serde_json::from_value(out).expect("receipt");
        receipt
            .validate_against(&order, "orbit-out-mini", Some(TEST_TEAM_ID))
            .expect("Commander receipt must validate against order");
        assert_eq!(receipt.bundle, ApprovedBundle::ConnGpui);
        assert_eq!(receipt.bundle_id, "com.nckrtl.conn");
        assert_eq!(receipt.team_id, TEST_TEAM_ID);
        assert_eq!(receipt.signed_helpers, conn_gpui_helpers());
        assert_eq!(receipt.signed_cef_runtime.as_ref(), Some(&binding));

        let uploaded = objects.out_bucket.borrow();
        let final_zip = uploaded.get("sign-out-0000001").expect("uploaded zip");
        assert_eq!(receipt.bytes, final_zip.len() as u64);
        assert_eq!(receipt.sha256.as_str(), sha256_bytes(final_zip));

        // Physical mini checks ran immediately after identity resolution, before any download/extract.
        let calls = runner.calls.borrow();
        assert_eq!(calls[0].last().map(String::as_str), Some("managername"));
        assert!(calls[1].contains(&SECURITY_PATH.to_owned()));
        assert!(calls[2].contains(&chromium::SYSCTL_PATH.to_owned()));
        assert!(calls[3].contains(&chromium::SCUTIL_PATH.to_owned()));
        assert!(calls[4].contains(&chromium::HOSTNAME_PATH.to_owned()));

        // Exact inside-out 4-helper + app signing order.
        let signed_order = runner.signed_order.borrow().clone();
        assert_eq!(
            signed_order,
            vec![
                (
                    "conn-browser-panel".to_owned(),
                    "com.nckrtl.conn.browser-panel".to_owned(),
                ),
                (
                    "conn-database-helper".to_owned(),
                    "com.nckrtl.conn.database-helper".to_owned(),
                ),
                (
                    "conn-cef-helper".to_owned(),
                    "com.nckrtl.conn.cef-helper".to_owned(),
                ),
                (
                    "conn-cef-renderer".to_owned(),
                    "com.nckrtl.conn.cef-renderer".to_owned(),
                ),
                ("Commander.app".to_owned(), "com.nckrtl.conn".to_owned()),
            ]
        );

        // Closed per-target entitlements: ONLY conn-cef-renderer gets allow-jit=true; zero elsewhere.
        let ents = runner.signed_entitlements.borrow();
        assert!(ents.get("conn-browser-panel").unwrap().is_none());
        assert!(ents.get("conn-database-helper").unwrap().is_none());
        assert!(ents.get("conn-cef-helper").unwrap().is_none());
        assert!(ents.get("Commander.app").unwrap().is_none());
        let renderer_ent = ents
            .get("conn-cef-renderer")
            .unwrap()
            .as_deref()
            .expect("conn-cef-renderer must receive allow-jit entitlements plist");
        verify_allow_jit_only_entitlements(renderer_ent)
            .expect("staged renderer entitlements plist must be exact allow-jit=true");

        // All 5 executables underwent signature-normalized comparison (2x strip per target).
        let strip_calls = calls
            .iter()
            .filter(|a| {
                a.contains(&CODESIGN_PATH.to_owned())
                    && a.contains(&"--remove-signature".to_owned())
            })
            .count();
        assert_eq!(strip_calls, 10);

        let scratch = runner.observed_scratch.borrow().clone().expect("scratch");
        assert!(
            !scratch.exists(),
            "temp workspace must be cleaned on success"
        );
    }

    /// Top-level directory names present in an uploaded signed ZIP.
    fn zip_top_level_roots(zip_bytes: &[u8]) -> BTreeSet<String> {
        let archive = ZipArchive::new(Cursor::new(zip_bytes.to_vec())).expect("signed zip");
        archive
            .file_names()
            .map(|name| {
                let name = name.expect("utf-8 member name");
                name.split('/').next().unwrap_or_default().to_owned()
            })
            .collect()
    }

    fn sign_commander_zip(zip: Vec<u8>) -> (Result<Value, ActionError>, FakeObjects) {
        let params = order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &zip);
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::new();
        let out = run(&mini_root_host(), &objects, &runner, &params);
        (out, objects)
    }

    /// Rename transition: a new Hub emits `Commander.app` (`CFBundleName`/`CFBundleDisplayName`
    /// `Commander`) while a not-yet-upgraded Hub still emits `Conn GPUI.app`. This Technician
    /// signs both under the same `com.nckrtl.conn` / Team `9SVJ4SYB9B` policy and keeps the
    /// received root, and still refuses every other top-level name or a stale visible name.
    #[test]
    fn signs_commander_app_and_legacy_conn_gpui_app_during_rename_transition() {
        let cef_helper = fake_macho(b"conn-web-standalone-helper");
        let plist = conn_gpui_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT));

        // (a) New Hub: `Commander.app` with the renamed visible name.
        let (out, objects) = sign_commander_zip(conn_gpui_zip_rooted(
            "Commander.app",
            &plist,
            true,
            &cef_helper,
            &cef_helper,
        ));
        let receipt: AppSignReceipt =
            serde_json::from_value(out.expect("Commander.app must sign")).expect("receipt");
        assert_eq!(receipt.bundle, ApprovedBundle::ConnGpui);
        assert_eq!(receipt.bundle_id, "com.nckrtl.conn");
        assert_eq!(receipt.team_id, TEST_TEAM_ID);
        let uploaded = objects.out_bucket.borrow();
        assert_eq!(
            zip_top_level_roots(uploaded.get("sign-out-0000001").expect("uploaded")),
            BTreeSet::from(["Commander.app".to_owned()])
        );
        drop(uploaded);

        // (b) Legacy Hub (transition release only): `Conn GPUI.app` with either the pre-rename
        // or the renamed visible name signs under the identical identity policy and keeps its root.
        let legacy_root = orbit_proto::macos_signing::LEGACY_CONN_GPUI_BUNDLE_NAME;
        let legacy_plist =
            plist.replace("<string>Commander</string>", "<string>Conn GPUI</string>");
        for (label, legacy_plist) in [("pre-rename name", &legacy_plist), ("renamed", &plist)] {
            let (out, objects) = sign_commander_zip(conn_gpui_zip_rooted(
                legacy_root,
                legacy_plist,
                true,
                &cef_helper,
                &cef_helper,
            ));
            let receipt: AppSignReceipt =
                serde_json::from_value(out.unwrap_or_else(|err| {
                    panic!("legacy {legacy_root} ({label}) must sign: {err:?}")
                }))
                .expect("receipt");
            assert_eq!(receipt.bundle_id, "com.nckrtl.conn");
            assert_eq!(receipt.team_id, TEST_TEAM_ID);
            let uploaded = objects.out_bucket.borrow();
            assert_eq!(
                zip_top_level_roots(uploaded.get("sign-out-0000001").expect("uploaded")),
                BTreeSet::from([legacy_root.to_owned()])
            );
        }

        // Every other top-level name is still refused before signing.
        for bad_root in [
            "Commander Dev.app",
            "commander.app",
            "Conn.app",
            "Conn Server.app",
            "Conn GPUI Dev.app",
        ] {
            let (out, objects) = sign_commander_zip(conn_gpui_zip_rooted(
                bad_root,
                &plist,
                true,
                &cef_helper,
                &cef_helper,
            ));
            let err = out.expect_err(bad_root);
            assert_eq!(err.code(), error_code::ARCHIVE_INVALID, "{bad_root}");
            assert!(objects.out_bucket.borrow().is_empty(), "{bad_root}");
        }

        // `Commander.app` must carry the renamed visible name: stale or missing names are refused.
        let missing_display = plist.replace(
            "\n  <key>CFBundleDisplayName</key><string>Commander</string>",
            "",
        );
        assert_ne!(missing_display, plist);
        for (label, bad_plist) in [
            ("stale Conn GPUI CFBundleName", &legacy_plist),
            ("missing CFBundleDisplayName", &missing_display),
        ] {
            let (out, objects) = sign_commander_zip(conn_gpui_zip_rooted(
                "Commander.app",
                bad_plist,
                true,
                &cef_helper,
                &cef_helper,
            ));
            let err = out.expect_err(label);
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}");
            assert!(objects.out_bucket.borrow().is_empty(), "{label}");
        }

        // A mixed archive with members under both roots is refused.
        let mut mixed = conn_gpui_zip_rooted(legacy_root, &plist, true, &cef_helper, &cef_helper);
        {
            let mut writer = ZipWriter::new_append(Cursor::new(&mut mixed)).expect("append");
            writer
                .start_file(
                    "Commander.app/Contents/Resources/extra.txt",
                    SimpleFileOptions::default()
                        .compression_method(CompressionMethod::Stored)
                        .unix_permissions(0o644),
                )
                .unwrap();
            writer.write_all(b"x").unwrap();
            writer.finish().unwrap();
        }
        let (out, objects) = sign_commander_zip(mixed);
        assert_eq!(
            out.expect_err("mixed roots").code(),
            error_code::ARCHIVE_INVALID
        );
        assert!(objects.out_bucket.borrow().is_empty());

        // The legacy name is Commander-only: Station never accepts it.
        assert!(!ApprovedBundle::Station.accepts_bundle_name(legacy_root));
    }

    #[test]
    fn rejects_commander_physical_mini_binding_plist_framework_entitlement_and_helper_violations() {
        let zip = conn_gpui_zip(true);
        let binding = sample_signed_cef_binding();

        // 1. Order-level CEF binding validation: missing on Commander, forbidden on Station,
        //    upstream/placeholder digest, and out-of-bounds archive_bytes refuse before any tool.
        let mut missing_binding = order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &zip);
        missing_binding
            .as_object_mut()
            .unwrap()
            .remove("signed_cef_runtime");
        let mut station_with_binding =
            order_json(ApprovedBundle::Station, station_helpers(), &station_zip());
        station_with_binding.as_object_mut().unwrap().insert(
            "signed_cef_runtime".to_owned(),
            serde_json::to_value(&binding).unwrap(),
        );
        let mut upstream_digest_binding =
            order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &zip);
        upstream_digest_binding["signed_cef_runtime"]["archive_sha256"] =
            json!(CEF_UPSTREAM_SHA256);
        let mut undersized_binding =
            order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &zip);
        undersized_binding["signed_cef_runtime"]["archive_bytes"] =
            json!(MIN_CEF_SIGNED_ZIP_BYTES - 1);
        let mut oversized_binding = order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &zip);
        oversized_binding["signed_cef_runtime"]["archive_bytes"] =
            json!(MAX_CEF_SIGNED_ZIP_BYTES + 1);
        let incomplete_helpers = order_json(
            ApprovedBundle::ConnGpui,
            vec![
                ApprovedHelper::ConnBrowserPanel,
                ApprovedHelper::ConnDatabaseHelper,
            ],
            &zip,
        );

        for (params, label) in [
            (missing_binding, "Commander missing signed_cef_runtime"),
            (station_with_binding, "Station with signed_cef_runtime"),
            (
                upstream_digest_binding,
                "Commander binding pointing to unsigned upstream CEF digest",
            ),
            (
                undersized_binding,
                "Commander binding below min signed ZIP size",
            ),
            (
                oversized_binding,
                "Commander binding above max signed ZIP size",
            ),
            (incomplete_helpers, "Commander with incomplete helper set"),
        ] {
            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(err.code(), error_code::VALIDATION_FAILED, "{label}: {err}");
            assert!(runner.calls.borrow().is_empty(), "{label} ran tools");
            assert_eq!(*objects.download_calls.borrow(), 0, "{label} downloaded");
            assert!(objects.out_bucket.borrow().is_empty(), "{label} uploaded");
        }

        // 2. Physical mini checks refuse VMs and non-mini hostnames before touching archives.
        let valid_params = order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &zip);
        for (faults, label) in [
            (
                Faults {
                    hv_vmm_present: Some("1\n".to_owned()),
                    ..Faults::default()
                },
                "VM guest (kern.hv_vmm_present=1)",
            ),
            (
                Faults {
                    local_hostname: Some("macbook-pro\n".to_owned()),
                    ..Faults::default()
                },
                "wrong LocalHostName",
            ),
            (
                Faults {
                    short_hostname: Some("builder-1\n".to_owned()),
                    ..Faults::default()
                },
                "wrong hostname -s",
            ),
        ] {
            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let runner = FakeRunner::with_faults(faults);
            let err = run(&mini_root_host(), &objects, &runner, &valid_params).expect_err(label);
            assert_eq!(err.code(), error_code::HOST_REFUSED, "{label}: {err}");
            assert_eq!(*objects.download_calls.borrow(), 0, "{label} downloaded");
            assert!(objects.out_bucket.borrow().is_empty(), "{label} uploaded");
        }

        // 3. Pre-sign Info.plist vs approved SignedCefRuntimeBinding exact equality, no bootstrap,
        //    no unexpected Orbit/CEF/Chromium/bootstrap keys, and missing OrbitSourceCommit.
        let cef_helper_bin = fake_macho(b"conn-web-standalone-helper");
        let other_valid_sha = "102030405060708090a0b0c0d0e0f001102030405060708090a0b0c0d0e0f001";
        let string_bytes_plist = conn_gpui_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT)).replace(
            &format!("<integer>{SAMPLE_SIGNED_CEF_BYTES}</integer>"),
            &format!("<string>{SAMPLE_SIGNED_CEF_BYTES}</string>"),
        );
        let unexpected_orbit_key_plist = conn_gpui_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT))
            .replace(
                "<key>CFBundleURLTypes</key>",
                "<key>OrbitCefReleaseUrl</key><string>https://evil.example/cef.zip</string>\n  <key>CFBundleURLTypes</key>",
            );
        let bootstrap_key_plist = conn_gpui_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT)).replace(
            "<key>CFBundleURLTypes</key>",
            "<key>OrbitBootstrapMode</key><true/>\n  <key>CFBundleURLTypes</key>",
        );
        for (bad_plist, label) in [
            (
                conn_gpui_plist_with_cef(SAMPLE_VERSION, Some(SAMPLE_COMMIT), None, None, None),
                "unpinned-bootstrap bundle (no OrbitCef* keys)",
            ),
            (
                conn_gpui_plist(SAMPLE_VERSION, None),
                "missing OrbitSourceCommit",
            ),
            (
                conn_gpui_plist_with_cef(
                    SAMPLE_VERSION,
                    Some(SAMPLE_COMMIT),
                    Some("156.0.99"),
                    Some(SAMPLE_SIGNED_CEF_SHA),
                    Some(SAMPLE_SIGNED_CEF_BYTES),
                ),
                "mismatched OrbitCefVersion",
            ),
            (
                conn_gpui_plist_with_cef(
                    SAMPLE_VERSION,
                    Some(SAMPLE_COMMIT),
                    Some(CEF_VERSION),
                    Some(other_valid_sha),
                    Some(SAMPLE_SIGNED_CEF_BYTES),
                ),
                "mismatched OrbitCefArchiveSha256 vs Hub-approved binding",
            ),
            (
                conn_gpui_plist_with_cef(
                    SAMPLE_VERSION,
                    Some(SAMPLE_COMMIT),
                    Some(CEF_VERSION),
                    Some(SAMPLE_SIGNED_CEF_SHA),
                    Some(SAMPLE_SIGNED_CEF_BYTES + 1),
                ),
                "mismatched OrbitCefArchiveBytes vs Hub-approved binding",
            ),
            (
                conn_gpui_plist_with_cef(
                    SAMPLE_VERSION,
                    Some(SAMPLE_COMMIT),
                    Some(CEF_VERSION),
                    Some(CEF_UPSTREAM_SHA256),
                    Some(SAMPLE_SIGNED_CEF_BYTES),
                ),
                "OrbitCefArchiveSha256 pinned to unsigned upstream tarball",
            ),
            (
                string_bytes_plist,
                "OrbitCefArchiveBytes encoded as string instead of integer",
            ),
            (
                unexpected_orbit_key_plist,
                "unexpected OrbitCefReleaseUrl key in Commander Info.plist",
            ),
            (
                bootstrap_key_plist,
                "unexpected OrbitBootstrapMode key in Commander Info.plist",
            ),
        ] {
            let bad_zip =
                conn_gpui_zip_with_helpers(&bad_plist, true, &cef_helper_bin, &cef_helper_bin);
            let params = order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &bad_zip);
            let objects = FakeObjects::with_input("sign-in-00000001", bad_zip);
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
            assert!(objects.out_bucket.borrow().is_empty(), "{label} uploaded");
        }

        // Station also refuses unexpected Orbit*/CEF/bootstrap keys.
        let station_with_orbit_key = station_plist("com.nckrtl.conn-server").replace(
            "<key>LSUIElement</key><true/>",
            "<key>OrbitCefVersion</key><string>156.0.26</string>\n  <key>LSUIElement</key><true/>",
        );
        let station_bad_zip = station_zip_with_plist(&station_with_orbit_key);
        let station_bad_params =
            order_json(ApprovedBundle::Station, station_helpers(), &station_bad_zip);
        let objects = FakeObjects::with_input("sign-in-00000001", station_bad_zip);
        let runner = FakeRunner::new();
        let err = run(&mini_root_host(), &objects, &runner, &station_bad_params)
            .expect_err("Station must reject OrbitCef* keys");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert!(objects.out_bucket.borrow().is_empty());

        // 4. Rejects embedded Chromium Embedded Framework.framework inside Commander.app.
        let app_exe = fake_macho(b"conn-app-bin");
        let browser_exe = fake_macho(b"conn-browser-panel-bin");
        let db_exe = fake_macho(b"conn-database-helper-bin");
        let valid_plist = conn_gpui_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT));
        let embedded_fw_zip = build_zip(&[
            ZipFixtureEntry {
                path: "Commander.app/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/Frameworks/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/Frameworks/Chromium Embedded Framework.framework/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: valid_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-app",
                unix_mode: 0o100_755,
                data: &app_exe,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-browser-panel",
                unix_mode: 0o100_755,
                data: &browser_exe,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-database-helper",
                unix_mode: 0o100_755,
                data: &db_exe,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-cef-helper",
                unix_mode: 0o100_755,
                data: &cef_helper_bin,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-cef-renderer",
                unix_mode: 0o100_755,
                data: &cef_helper_bin,
            },
        ]);
        let embedded_fw_params = order_json(
            ApprovedBundle::ConnGpui,
            conn_gpui_helpers(),
            &embedded_fw_zip,
        );
        let objects = FakeObjects::with_input("sign-in-00000001", embedded_fw_zip);
        let runner = FakeRunner::new();
        let err = run(&mini_root_host(), &objects, &runner, &embedded_fw_params)
            .expect_err("embedded Chromium framework must be refused");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert!(objects.out_bucket.borrow().is_empty());

        // 5. Post-sign Info.plist OrbitCef* mutation is caught during post-extraction verification.
        let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
        let runner = FakeRunner::with_faults(Faults {
            tamper_plist_cef_on_sign: true,
            ..Faults::default()
        });
        let err = run(&mini_root_host(), &objects, &runner, &valid_params)
            .expect_err("post-sign OrbitCefArchiveSha256 mutation must fail verification");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(objects.out_bucket.borrow().is_empty());

        // 6. Rejects diverged pre-sign bytes between conn-cef-helper and conn-cef-renderer.
        let helper_a = fake_macho(b"conn-web-helper-a");
        let helper_b = fake_macho(b"conn-web-helper-b");
        let diverged_zip = conn_gpui_zip_with_helpers(&valid_plist, true, &helper_a, &helper_b);
        let diverged_params =
            order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &diverged_zip);
        let objects = FakeObjects::with_input("sign-in-00000001", diverged_zip);
        let runner = FakeRunner::new();
        let err = run(&mini_root_host(), &objects, &runner, &diverged_params)
            .expect_err("diverged pre-sign cef helper/renderer bytes must be refused");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert!(objects.out_bucket.borrow().is_empty());

        // 7. Rejects tampered entitlements on any target (missing allow-jit on renderer,
        //    disable-library-validation added on renderer, or allow-jit leaked onto non-renderer).
        for (target_key, bad_ent, label) in [
            (
                "conn-cef-renderer",
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict/></plist>",
                "renderer missing allow-jit",
            ),
            (
                "conn-cef-renderer",
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>com.apple.security.cs.allow-jit</key><false/></dict></plist>",
                "renderer allow-jit=false",
            ),
            (
                "conn-cef-renderer",
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>com.apple.security.cs.allow-jit</key><true/><key>com.apple.security.cs.disable-library-validation</key><true/></dict></plist>",
                "renderer disabling library validation",
            ),
            (
                "conn-cef-helper",
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>",
                "conn-cef-helper given allow-jit",
            ),
            (
                "Commander.app",
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>",
                "outer Commander.app given allow-jit",
            ),
        ] {
            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let mut override_map = BTreeMap::new();
            override_map.insert(target_key.to_owned(), bad_ent.to_owned());
            let runner = FakeRunner::with_faults(Faults {
                override_target_entitlements: override_map,
                ..Faults::default()
            });
            let err = run(&mini_root_host(), &objects, &runner, &valid_params).expect_err(label);
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
            assert!(objects.out_bucket.borrow().is_empty(), "{label} uploaded");
        }
    }

    #[derive(Default)]
    struct NestedCefHostFixture {
        harmonized: bool,
        /// Also ships the flat `Contents/MacOS/conn-cef-{helper,renderer}` (a mixed layout).
        mixed_flat_cef: bool,
        /// Omits `conn-cef-host` from the nested host bundle.
        omit_host_exe: bool,
        /// Ships diverged pre-sign bytes for the nested `conn-cef-renderer`.
        diverged_renderer: bool,
        /// Replaces the nested host `CFBundleIdentifier`.
        host_identifier: Option<&'static str>,
        /// Ships the optional outer `Contents/MacOS/conn-panel-service`.
        panel_service: bool,
        /// Ships `conn-panel-service` inside the nested host's `Contents/MacOS/` (misplaced).
        panel_service_in_host: bool,
    }

    /// Builds a Commander ZIP in the nested `Contents/Helpers/Commander CEF Host.app` layout.
    fn conn_gpui_nested_cef_host_zip(fixture: &NestedCefHostFixture) -> Vec<u8> {
        let (name, executable, id) = if fixture.harmonized {
            ("Conn", "conn", "dev.hardimpact.conn")
        } else {
            ("Commander", "conn-app", "com.nckrtl.conn")
        };
        let root = format!("{name}.app");
        let host = format!("{root}/Contents/Helpers/{name} CEF Host.app");
        let plist = conn_gpui_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT))
            .replace("Commander", name)
            .replace("com.nckrtl.conn", id)
            .replace("conn-app", executable);
        let host_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>conn-cef-host</string>
  <key>CFBundleIdentifier</key><string>{}</string>
  <key>CFBundleName</key><string>Commander CEF Host</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>"#,
            fixture.host_identifier.unwrap_or(&format!("{id}.cef-host"))
        );
        let app_exe = fake_macho(b"conn-app-bin");
        let browser_exe = fake_macho(b"conn-browser-panel-bin");
        let db_exe = fake_macho(b"conn-database-helper-bin");
        let host_exe = fake_macho(b"conn-cef-host-bin");
        let panel_service_exe = fake_macho(b"conn-panel-service-bin");
        let cef_helper = fake_macho(b"conn-web-standalone-helper");
        let cef_renderer = if fixture.diverged_renderer {
            fake_macho(b"conn-web-diverged-renderer")
        } else {
            cef_helper.clone()
        };
        let mut members: Vec<(String, u32, &[u8])> = vec![
            (format!("{root}/"), 0o040_755, &[]),
            (format!("{root}/Contents/"), 0o040_755, &[]),
            (format!("{root}/Contents/MacOS/"), 0o040_755, &[]),
            (format!("{root}/Contents/Resources/"), 0o040_755, &[]),
            (format!("{root}/Contents/Helpers/"), 0o040_755, &[]),
            (format!("{host}/"), 0o040_755, &[]),
            (format!("{host}/Contents/"), 0o040_755, &[]),
            (format!("{host}/Contents/MacOS/"), 0o040_755, &[]),
            (
                format!("{root}/Contents/Info.plist"),
                0o100_644,
                plist.as_bytes(),
            ),
            (
                format!("{root}/Contents/MacOS/{executable}"),
                0o100_755,
                &app_exe,
            ),
            (
                format!("{root}/Contents/MacOS/conn-browser-panel"),
                0o100_755,
                &browser_exe,
            ),
            (
                format!("{root}/Contents/MacOS/conn-database-helper"),
                0o100_755,
                &db_exe,
            ),
            (
                format!("{root}/Contents/Resources/Conn.icns"),
                0o100_644,
                b"icns",
            ),
            (
                format!("{host}/Contents/Info.plist"),
                0o100_644,
                host_plist.as_bytes(),
            ),
            (
                format!("{host}/Contents/MacOS/conn-cef-helper"),
                0o100_755,
                &cef_helper,
            ),
            (
                format!("{host}/Contents/MacOS/conn-cef-renderer"),
                0o100_755,
                &cef_renderer,
            ),
        ];
        if !fixture.omit_host_exe {
            members.push((
                format!("{host}/Contents/MacOS/conn-cef-host"),
                0o100_755,
                &host_exe,
            ));
        }
        if fixture.panel_service {
            members.push((
                format!("{root}/Contents/MacOS/conn-panel-service"),
                0o100_755,
                &panel_service_exe,
            ));
        }
        if fixture.panel_service_in_host {
            members.push((
                format!("{host}/Contents/MacOS/conn-panel-service"),
                0o100_755,
                &panel_service_exe,
            ));
        }
        if fixture.mixed_flat_cef {
            members.push((
                format!("{root}/Contents/MacOS/conn-cef-helper"),
                0o100_755,
                &cef_helper,
            ));
            members.push((
                format!("{root}/Contents/MacOS/conn-cef-renderer"),
                0o100_755,
                &cef_helper,
            ));
        }
        let entries: Vec<ZipFixtureEntry<'_>> = members
            .iter()
            .map(|(path, unix_mode, data)| ZipFixtureEntry {
                path: path.as_str(),
                unix_mode: *unix_mode,
                data,
            })
            .collect();
        build_zip(&entries)
    }

    #[test]
    fn signs_helper_free_servers_and_the_conn_nested_host_with_matching_ids() {
        for id in ["com.nckrtl.conn-server", "dev.hardimpact.conn.server"] {
            let zip = station_payload(&station_plist(id), false);
            let mut params = order_json(ApprovedBundle::Station, vec![], &zip);
            params["expected_bundle_id"] = id.into();
            let runner = FakeRunner::new();
            let receipt = run(
                &mini_root_host(),
                &FakeObjects::with_input("sign-in-00000001", zip),
                &runner,
                &params,
            )
            .unwrap();
            assert_eq!(receipt["bundle_id"], id);
            assert_eq!(
                runner.signed_order.borrow().as_slice(),
                &[signed("Conn Server.app", id)]
            );
        }
        for host_identifier in [None, Some("com.nckrtl.conn.cef-host")] {
            let zip = conn_gpui_nested_cef_host_zip(&NestedCefHostFixture {
                harmonized: true,
                host_identifier,
                ..Default::default()
            });
            let mut params = order_json(
                ApprovedBundle::ConnGpui,
                COMMANDER_NESTED_CEF_HOST_HELPERS.to_vec(),
                &zip,
            );
            params["expected_bundle_id"] = "dev.hardimpact.conn".into();
            let runner = FakeRunner::new();
            let result = run(
                &mini_root_host(),
                &FakeObjects::with_input("sign-in-00000001", zip),
                &runner,
                &params,
            );
            if host_identifier.is_some() {
                assert!(result.is_err());
                assert!(runner.signed_order.borrow().is_empty());
            } else {
                assert_eq!(result.unwrap()["bundle_id"], "dev.hardimpact.conn");
                let signed_order = runner.signed_order.borrow();
                assert!(
                    signed_order
                        .contains(&signed("Conn CEF Host.app", "dev.hardimpact.conn.cef-host"))
                );
                assert!(
                    signed_order
                        .iter()
                        .all(|(_, id)| id.starts_with("dev.hardimpact.conn"))
                );
            }
        }
    }

    #[test]
    fn signs_nested_cef_host_inside_out_with_closed_entitlements_and_rejects_mixed_layouts() {
        let nested_helpers = COMMANDER_NESTED_CEF_HOST_HELPERS.to_vec();
        let zip = conn_gpui_nested_cef_host_zip(&NestedCefHostFixture::default());
        let params = order_json(ApprovedBundle::ConnGpui, nested_helpers.clone(), &zip);
        let order: AppSignOrder = serde_json::from_value(params.clone()).expect("order");
        order.validate().expect("nested CEF host order validates");

        let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
        let runner = FakeRunner::new();
        let out = run(&mini_root_host(), &objects, &runner, &params)
            .expect("nested CEF host Commander must sign and verify");
        let receipt: AppSignReceipt = serde_json::from_value(out).expect("receipt");
        receipt
            .validate_against(&order, "orbit-out-mini", Some(TEST_TEAM_ID))
            .expect("nested receipt validates against its order");
        assert_eq!(receipt.signed_helpers, nested_helpers);

        // Strict inside-out order: outer flat helpers, then the CEF helpers inside the host, then
        // the sealed host bundle (`conn-cef-host` is its main executable), then Commander.app.
        assert_eq!(
            *runner.signed_order.borrow(),
            vec![
                (
                    "conn-browser-panel".to_owned(),
                    "com.nckrtl.conn.browser-panel".to_owned(),
                ),
                (
                    "conn-database-helper".to_owned(),
                    "com.nckrtl.conn.database-helper".to_owned(),
                ),
                (
                    "conn-cef-helper".to_owned(),
                    "com.nckrtl.conn.cef-helper".to_owned(),
                ),
                (
                    "conn-cef-renderer".to_owned(),
                    "com.nckrtl.conn.cef-renderer".to_owned(),
                ),
                (
                    "Commander CEF Host.app".to_owned(),
                    "com.nckrtl.conn.cef-host".to_owned(),
                ),
                ("Commander.app".to_owned(), "com.nckrtl.conn".to_owned()),
            ]
        );
        let ents = runner.signed_entitlements.borrow();
        assert!(ents.get("Commander CEF Host.app").unwrap().is_none());
        assert!(ents.get("conn-cef-helper").unwrap().is_none());
        assert!(ents.get("Commander.app").unwrap().is_none());
        verify_allow_jit_only_entitlements(
            ents.get("conn-cef-renderer")
                .unwrap()
                .as_deref()
                .expect("nested renderer receives allow-jit"),
        )
        .expect("nested renderer entitlements are exact allow-jit=true");
        drop(ents);

        // allow-jit leaked onto the nested host is refused after signing.
        let mut leak = BTreeMap::new();
        leak.insert(
            "Commander CEF Host.app".to_owned(),
            "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>".to_owned(),
        );
        let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
        let runner = FakeRunner::with_faults(Faults {
            override_target_entitlements: leak,
            ..Faults::default()
        });
        let err = run(&mini_root_host(), &objects, &runner, &params)
            .expect_err("allow-jit on conn-cef-host must be refused");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert!(objects.out_bucket.borrow().is_empty());

        // Layout/order mismatches and malformed nested bundles are refused before signing.
        let legacy_zip = conn_gpui_zip(true);
        let cases: Vec<(&str, Vec<u8>, Vec<ApprovedHelper>)> = vec![
            (
                "legacy order for nested bundle",
                zip.clone(),
                conn_gpui_helpers(),
            ),
            (
                "nested order for legacy bundle",
                legacy_zip,
                nested_helpers.clone(),
            ),
            (
                "mixed flat CEF helpers and nested host",
                conn_gpui_nested_cef_host_zip(&NestedCefHostFixture {
                    mixed_flat_cef: true,
                    ..Default::default()
                }),
                nested_helpers.clone(),
            ),
            (
                "nested host missing conn-cef-host",
                conn_gpui_nested_cef_host_zip(&NestedCefHostFixture {
                    omit_host_exe: true,
                    ..Default::default()
                }),
                nested_helpers.clone(),
            ),
            (
                "diverged nested conn-cef-renderer",
                conn_gpui_nested_cef_host_zip(&NestedCefHostFixture {
                    diverged_renderer: true,
                    ..Default::default()
                }),
                nested_helpers.clone(),
            ),
            (
                "wrong nested host identifier",
                conn_gpui_nested_cef_host_zip(&NestedCefHostFixture {
                    host_identifier: Some("com.nckrtl.conn"),
                    ..Default::default()
                }),
                nested_helpers.clone(),
            ),
        ];
        for (label, bad_zip, helpers) in cases {
            let params = order_json(ApprovedBundle::ConnGpui, helpers, &bad_zip);
            let objects = FakeObjects::with_input("sign-in-00000001", bad_zip);
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
            assert!(runner.signed_order.borrow().is_empty(), "{label} signed");
            assert!(objects.out_bucket.borrow().is_empty(), "{label} uploaded");
        }

        // A mixed helper set in the order itself never validates.
        let mixed_params = order_json(
            ApprovedBundle::ConnGpui,
            [conn_gpui_helpers(), vec![ApprovedHelper::ConnCefHost]].concat(),
            &zip,
        );
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let err = run(
            &mini_root_host(),
            &objects,
            &FakeRunner::new(),
            &mixed_params,
        )
        .expect_err("mixed order must be refused");
        assert!(objects.out_bucket.borrow().is_empty(), "{err}");
    }

    /// Builds a legacy flat-CEF Commander ZIP that also ships `Contents/MacOS/conn-panel-service`
    /// with `panel_service_exe` bytes.
    fn conn_gpui_flat_panel_service_zip(panel_service_exe: &[u8]) -> Vec<u8> {
        let cef_helper = fake_macho(b"conn-web-standalone-helper");
        conn_gpui_zip_rooted_with_extra(
            ApprovedBundle::ConnGpui.bundle_name(),
            &conn_gpui_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT)),
            true,
            &cef_helper,
            &cef_helper,
            &[(
                "Contents/MacOS/conn-panel-service",
                0o100_755,
                panel_service_exe,
            )],
        )
    }

    fn signed(name: &str, identifier: &str) -> (String, String) {
        (name.to_owned(), identifier.to_owned())
    }

    #[test]
    fn signs_optional_panel_service_in_documented_order_with_zero_entitlements_in_both_layouts() {
        let panel_service_exe = fake_macho(b"conn-panel-service-bin");
        let flat_zip = conn_gpui_flat_panel_service_zip(&panel_service_exe);
        let nested_zip = conn_gpui_nested_cef_host_zip(&NestedCefHostFixture {
            panel_service: true,
            ..Default::default()
        });
        let flat_order = vec![
            signed("conn-browser-panel", "com.nckrtl.conn.browser-panel"),
            signed("conn-database-helper", "com.nckrtl.conn.database-helper"),
            signed("conn-cef-helper", "com.nckrtl.conn.cef-helper"),
            signed("conn-cef-renderer", "com.nckrtl.conn.cef-renderer"),
            signed("conn-panel-service", "com.nckrtl.conn.panel-service"),
            signed("Commander.app", "com.nckrtl.conn"),
        ];
        let nested_order = vec![
            signed("conn-browser-panel", "com.nckrtl.conn.browser-panel"),
            signed("conn-database-helper", "com.nckrtl.conn.database-helper"),
            signed("conn-panel-service", "com.nckrtl.conn.panel-service"),
            signed("conn-cef-helper", "com.nckrtl.conn.cef-helper"),
            signed("conn-cef-renderer", "com.nckrtl.conn.cef-renderer"),
            signed("Commander CEF Host.app", "com.nckrtl.conn.cef-host"),
            signed("Commander.app", "com.nckrtl.conn"),
        ];
        for (label, zip, layout, expected_order) in [
            (
                "flat + panel service",
                &flat_zip,
                COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
                &flat_order,
            ),
            (
                "nested + panel service",
                &nested_zip,
                COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS,
                &nested_order,
            ),
        ] {
            // The order lists helpers in reverse; the Technician still signs inside-out.
            let mut order_helpers = layout.to_vec();
            order_helpers.reverse();
            let params = order_json(ApprovedBundle::ConnGpui, order_helpers, zip);
            let order: AppSignOrder = serde_json::from_value(params.clone()).expect("order");
            order.validate().expect("panel service order validates");

            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let runner = FakeRunner::new();
            let out = run(&mini_root_host(), &objects, &runner, &params)
                .unwrap_or_else(|err| panic!("{label}: must sign and verify: {err}"));
            let receipt: AppSignReceipt = serde_json::from_value(out).expect("receipt");
            receipt
                .validate_against(&order, "orbit-out-mini", Some(TEST_TEAM_ID))
                .unwrap_or_else(|err| panic!("{label}: receipt: {err}"));
            let mut receipt_helpers = receipt.signed_helpers.clone();
            receipt_helpers.sort();
            assert_eq!(receipt_helpers, layout, "{label}");
            assert_eq!(*runner.signed_order.borrow(), *expected_order, "{label}");

            let ents = runner.signed_entitlements.borrow();
            assert!(
                ents.get("conn-panel-service").unwrap().is_none(),
                "{label}: conn-panel-service is signed with zero entitlements"
            );
            assert!(ents.get("Commander.app").unwrap().is_none(), "{label}");
            drop(ents);

            // allow-jit leaked onto the panel service is refused after signing.
            let mut leak = BTreeMap::new();
            leak.insert(
                "conn-panel-service".to_owned(),
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>".to_owned(),
            );
            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let runner = FakeRunner::with_faults(Faults {
                override_target_entitlements: leak,
                ..Faults::default()
            });
            let err = run(&mini_root_host(), &objects, &runner, &params)
                .expect_err("allow-jit on conn-panel-service must be refused");
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
            assert!(objects.out_bucket.borrow().is_empty(), "{label} uploaded");
        }

        // Older bundles without conn-panel-service keep signing in both layouts.
        for (label, zip, layout) in [
            (
                "legacy flat",
                conn_gpui_zip(true),
                COMMANDER_FLAT_CEF_HELPERS,
            ),
            (
                "nested",
                conn_gpui_nested_cef_host_zip(&NestedCefHostFixture::default()),
                COMMANDER_NESTED_CEF_HOST_HELPERS,
            ),
        ] {
            let params = order_json(ApprovedBundle::ConnGpui, layout.to_vec(), &zip);
            let objects = FakeObjects::with_input("sign-in-00000001", zip);
            let runner = FakeRunner::new();
            run(&mini_root_host(), &objects, &runner, &params)
                .unwrap_or_else(|err| panic!("{label}: must sign without panel service: {err}"));
            assert!(
                runner
                    .signed_order
                    .borrow()
                    .iter()
                    .all(|(name, _)| name != "conn-panel-service"),
                "{label}"
            );
        }

        // Order/bundle mismatches and empty, misplaced, or mixed panel services are refused
        // before anything is signed.
        let flat_with = COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS.to_vec();
        let nested_with = COMMANDER_NESTED_CEF_HOST_WITH_PANEL_SERVICE_HELPERS.to_vec();
        let cases: Vec<(&str, Vec<u8>, Vec<ApprovedHelper>)> = vec![
            (
                "flat order without panel service for a bundle that ships one",
                flat_zip.clone(),
                COMMANDER_FLAT_CEF_HELPERS.to_vec(),
            ),
            (
                "nested order without panel service for a bundle that ships one",
                nested_zip.clone(),
                COMMANDER_NESTED_CEF_HOST_HELPERS.to_vec(),
            ),
            (
                "flat panel service order for a bundle without one",
                conn_gpui_zip(true),
                flat_with.clone(),
            ),
            (
                "nested panel service order for a bundle without one",
                conn_gpui_nested_cef_host_zip(&NestedCefHostFixture::default()),
                nested_with.clone(),
            ),
            (
                "nested panel service order for a flat bundle with panel service",
                flat_zip.clone(),
                nested_with.clone(),
            ),
            (
                "empty conn-panel-service",
                conn_gpui_flat_panel_service_zip(&[]),
                flat_with.clone(),
            ),
            (
                "non-Mach-O conn-panel-service",
                conn_gpui_flat_panel_service_zip(b"#!/bin/sh\nexit 0\n"),
                flat_with.clone(),
            ),
            (
                "conn-panel-service misplaced inside the nested host",
                conn_gpui_nested_cef_host_zip(&NestedCefHostFixture {
                    panel_service_in_host: true,
                    ..Default::default()
                }),
                nested_with.clone(),
            ),
            (
                "conn-panel-service in both the outer app and the nested host",
                conn_gpui_nested_cef_host_zip(&NestedCefHostFixture {
                    panel_service: true,
                    panel_service_in_host: true,
                    ..Default::default()
                }),
                nested_with.clone(),
            ),
            (
                "mixed flat CEF helpers, nested host, and panel service",
                conn_gpui_nested_cef_host_zip(&NestedCefHostFixture {
                    panel_service: true,
                    mixed_flat_cef: true,
                    ..Default::default()
                }),
                nested_with.clone(),
            ),
        ];
        for (label, bad_zip, helpers) in cases {
            let params = order_json(ApprovedBundle::ConnGpui, helpers, &bad_zip);
            let objects = FakeObjects::with_input("sign-in-00000001", bad_zip);
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
            assert!(runner.signed_order.borrow().is_empty(), "{label} signed");
            assert!(objects.out_bucket.borrow().is_empty(), "{label} uploaded");
        }

        // A panel service order that is not one complete approved layout never validates.
        for bad in [
            vec![ApprovedHelper::ConnPanelService],
            [
                COMMANDER_FLAT_CEF_WITH_PANEL_SERVICE_HELPERS,
                &[ApprovedHelper::ConnCefHost],
            ]
            .concat(),
        ] {
            let params = order_json(ApprovedBundle::ConnGpui, bad, &flat_zip);
            let objects = FakeObjects::with_input("sign-in-00000001", flat_zip.clone());
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params)
                .expect_err("partial panel service order must be refused");
            assert!(runner.signed_order.borrow().is_empty(), "{err}");
            assert!(objects.out_bucket.borrow().is_empty(), "{err}");
        }
    }

    #[test]
    fn rejects_changed_code_in_main_and_helper_executables_beyond_signature() {
        // 1. Offline negative fixture: Station main executable code byte flipped during signing,
        // while keeping valid arm64 Mach-O structure and passing `codesign --verify`.
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::with_faults(Faults {
            tamper_executable_code_on_sign: true,
            ..Faults::default()
        });
        let err = run(&mini_root_host(), &objects, &runner, &params)
            .expect_err("changed main executable code must fail verification");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(objects.out_bucket.borrow().is_empty());

        // 2. Offline negative fixture: helper executable code byte flipped during signing.
        let unsigned_helper = build_arm64_macho(b"conn-browser-panel-bin", b"linker-sig", 0);
        let mut signed_helper_tampered =
            resign_arm64_macho(&unsigned_helper, &vec![0x42u8; PAGE + 64]);
        signed_helper_tampered[256] ^= 0x01;
        let unsigned_stripped = strip_arm64_macho(&unsigned_helper);
        let signed_stripped_tampered = strip_arm64_macho(&signed_helper_tampered);
        assert!(
            !same_executable(
                ExecutablePair {
                    original: &unsigned_helper,
                    stripped: &unsigned_stripped,
                },
                ExecutablePair {
                    original: &signed_helper_tampered,
                    stripped: &signed_stripped_tampered,
                },
            ),
            "helper binary with 1 flipped __TEXT byte must be rejected"
        );

        // 3. Positive fixture for helper with __LINKEDIT.vmsize page rounding passes.
        let signed_helper_clean = resign_arm64_macho(&unsigned_helper, &vec![0x42u8; PAGE + 64]);
        let signed_stripped_clean = strip_arm64_macho(&signed_helper_clean);
        assert!(
            same_executable(
                ExecutablePair {
                    original: &unsigned_helper,
                    stripped: &unsigned_stripped,
                },
                ExecutablePair {
                    original: &signed_helper_clean,
                    stripped: &signed_stripped_clean,
                },
            ),
            "cleanly re-signed helper with __LINKEDIT page rounding must pass"
        );

        // 4. Negative fixture: forged non-zero SuperBlob trailing padding not present in baseline.
        let unsigned_padded = build_arm64_macho(b"conn-server-bin", b"linker-sig", 32);
        let mut signed_forged_pad = build_arm64_macho(b"conn-server-bin", &vec![0x77u8; PAGE], 32);
        let last = signed_forged_pad.len() - 1;
        signed_forged_pad[last] = 0xAA;
        assert!(
            !same_executable(
                ExecutablePair {
                    original: &unsigned_padded,
                    stripped: &strip_arm64_macho(&unsigned_padded),
                },
                ExecutablePair {
                    original: &signed_forged_pad,
                    stripped: &strip_arm64_macho(&signed_forged_pad),
                },
            ),
            "forged non-zero SuperBlob padding residue must be rejected"
        );

        // 5. Full verify_signed_executables check over a multi-executable bundle (main + helper)
        // rejects when the helper changed even if the main executable is clean.
        let host = mini_root_host();
        let user = host.primary_user.as_ref().unwrap();
        let scratch = SigningScratch::new_simulated(user.clone()).unwrap();
        fs::create_dir(&scratch.compare_dir).unwrap();
        let tools = ToolContext {
            runner: &FakeRunner::new(),
            user,
            tmp_dir: &scratch.tmp_dir,
        };
        let main_rel = ApprovedBundle::ConnGpui.main_executable_path();
        let helper_rel = ApprovedHelper::ConnBrowserPanel.relative_path();
        let main_orig = build_arm64_macho(b"conn-app-bin", b"linker-sig", 0);
        let main_signed = resign_arm64_macho(&main_orig, b"dev-id-sig");
        for (name, bytes) in [
            ("baseline-exe-0", main_orig.as_slice()),
            ("baseline-exe-1", unsigned_helper.as_slice()),
            ("signed-exe-0", main_signed.as_slice()),
            ("signed-exe-1", signed_helper_tampered.as_slice()),
        ] {
            let mut f = scratch.create_in_file(name).unwrap();
            f.write_all(bytes).unwrap();
            scratch.seal_in_file_fd(&f).unwrap();
        }

        let file_entry = |bytes: &[u8]| TreeEntry {
            kind: EntryKind::File {
                size: bytes.len() as u64,
                sha256: sha256_bytes(bytes),
                is_macho: true,
                is_arm64_macho: true,
            },
            mode: 0o755,
        };
        let baseline = BTreeMap::from([
            (main_rel.to_owned(), file_entry(&main_orig)),
            (helper_rel.to_owned(), file_entry(&unsigned_helper)),
        ]);
        let verified = BTreeMap::from([
            (main_rel.to_owned(), file_entry(&main_signed)),
            (helper_rel.to_owned(), file_entry(&signed_helper_tampered)),
        ]);
        let executables = vec![main_rel.to_owned(), helper_rel.to_owned()];
        let helper_err =
            verify_signed_executables(tools, &scratch, &baseline, &verified, &executables)
                .expect_err("tampered helper must fail verify_signed_executables");
        assert_eq!(helper_err.code(), error_code::VERIFY_FAILED);
    }

    #[test]
    fn rejects_mismatched_release_version_and_source_commit_pre_and_post_sign() {
        let wrong_version_zip = station_zip_with_plist(&station_plist_with_meta(
            "com.nckrtl.conn-server",
            "9.9.9",
            Some(SAMPLE_COMMIT),
        ));
        let wrong_commit_zip = station_zip_with_plist(&station_plist_with_meta(
            "com.nckrtl.conn-server",
            SAMPLE_VERSION,
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        ));
        let missing_commit_zip = station_zip_with_plist(&station_plist_with_meta(
            "com.nckrtl.conn-server",
            SAMPLE_VERSION,
            None,
        ));
        for (label, zip) in [
            ("wrong_version", wrong_version_zip),
            ("wrong_commit", wrong_commit_zip),
            ("missing_commit", missing_commit_zip),
        ] {
            let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
            let objects = FakeObjects::with_input("sign-in-00000001", zip);
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
            assert!(
                !runner
                    .calls
                    .borrow()
                    .iter()
                    .any(|c| c.contains(&CODESIGN_PATH.to_owned())),
                "codesign must not run on metadata mismatch ({label})"
            );
        }

        // Post-sign tampering of ConnServerCommit fails verification.
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::with_faults(Faults {
            tamper_plist_commit_on_sign: true,
            ..Faults::default()
        });
        let err = run(&mini_root_host(), &objects, &runner, &params)
            .expect_err("post-sign commit tamper");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(objects.out_bucket.borrow().is_empty());
    }

    #[test]
    fn refuses_non_aqua_session_and_maps_keychain_interaction_refusal() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);

        // 1. launchctl managername returns Background -> refused before security find-identity.
        let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
        let runner = FakeRunner::with_faults(Faults {
            managername_output: Some("Background\n".to_owned()),
            ..Faults::default()
        });
        let err = run(&mini_root_host(), &objects, &runner, &params).expect_err("non-Aqua refused");
        assert_eq!(err.code(), error_code::SESSION_UNAVAILABLE);
        assert_eq!(runner.calls.borrow().len(), 1);
        assert!(objects.out_bucket.borrow().is_empty());

        // 2. codesign fails with errSecInteractionNotAllowed -> mapped to SESSION_UNAVAILABLE
        // without echoing raw stderr.
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::with_faults(Faults {
            codesign_sign_failure: Some(
                "Warning: errSecInteractionNotAllowed: User interaction is not allowed for Developer ID Application: Private Person (9SVJ4SYB9B)\n"
                    .to_owned(),
            ),
            ..Faults::default()
        });
        let err = run(&mini_root_host(), &objects, &runner, &params)
            .expect_err("keychain interaction refused");
        assert_eq!(err.code(), error_code::SESSION_UNAVAILABLE);
        assert!(!err.message().contains("Private Person"), "{err}");
        assert!(err.message().len() <= MAX_DIAGNOSTIC_BYTES, "{err}");
        assert!(objects.out_bucket.borrow().is_empty());
    }

    #[test]
    fn bounds_diagnostics_and_never_leaks_raw_tool_output_or_personal_label() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
        let huge_stderr = format!(
            "Developer ID Application: Alice Personal (9SVJ4SYB9B) TOKEN=s3cr3t-token {}\n",
            "x".repeat(65_536)
        );
        let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
        let runner = FakeRunner::with_faults(Faults {
            codesign_sign_failure: Some(huge_stderr),
            ..Faults::default()
        });
        let err = run(&mini_root_host(), &objects, &runner, &params).expect_err("codesign failed");
        assert_eq!(err.code(), error_code::SIGN_FAILED);
        assert!(err.message().len() <= MAX_DIAGNOSTIC_BYTES, "{err}");
        assert!(!err.message().contains("Alice Personal"), "{err}");
        assert!(!err.message().contains("s3cr3t-token"), "{err}");
        assert!(!err.message().contains("xxxx"), "{err}");

        // Authority chain mismatch must not leak personal certificate names.
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::with_faults(Faults {
            override_details: Some(
                "Identifier=com.nckrtl.conn-server\nCodeDirectory v=20500 flags=0x10000(runtime)\nAuthority=Developer ID Application: Secret Person (OTHER12345)\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTimestamp=Dec 15, 2026\nTeamIdentifier=9SVJ4SYB9B\n"
                    .to_owned(),
            ),
            ..Faults::default()
        });
        let err = run(&mini_root_host(), &objects, &runner, &params).expect_err("bad authority");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(!err.message().contains("Secret Person"), "{err}");
        assert!(err.message().len() <= MAX_DIAGNOSTIC_BYTES, "{err}");
    }

    #[test]
    fn fences_cancelled_and_expired_orders_before_upload() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);

        // 1. Pre-cancelled order runs zero tools and uploads nothing.
        let cancel = Arc::new(AtomicBool::new(true));
        let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
        let runner = FakeRunner::new();
        let err = run_with_controls(
            &mini_root_host(),
            &objects,
            &runner,
            &params,
            &RunControls {
                cancel: Some(cancel),
                expires_at: None,
            },
        )
        .expect_err("cancelled order");
        assert_eq!(err.code(), "operation.cancelled");
        assert!(runner.calls.borrow().is_empty());
        assert!(objects.out_bucket.borrow().is_empty());

        // 2. Expired order runs zero tools and uploads nothing.
        let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
        let runner = FakeRunner::new();
        let err = run_with_controls(
            &mini_root_host(),
            &objects,
            &runner,
            &params,
            &RunControls {
                cancel: None,
                expires_at: Some(Utc::now() - chrono::TimeDelta::seconds(1)),
            },
        )
        .expect_err("expired order");
        assert_eq!(err.code(), "operation.expired");
        assert!(runner.calls.borrow().is_empty());
        assert!(objects.out_bucket.borrow().is_empty());

        // 3. Mid-run cancellation aborts before uploading output object.
        let mid_cancel = Arc::new(AtomicBool::new(false));
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::with_faults(Faults {
            cancel_on_sign: Some(Arc::clone(&mid_cancel)),
            ..Faults::default()
        });
        let err = run_with_controls(
            &mini_root_host(),
            &objects,
            &runner,
            &params,
            &RunControls {
                cancel: Some(mid_cancel),
                expires_at: None,
            },
        )
        .expect_err("mid-run cancelled");
        assert_eq!(err.code(), "operation.cancelled");
        assert!(objects.out_bucket.borrow().is_empty());
    }

    #[test]
    fn refuses_non_mini_host_non_macos_missing_user_and_inactive_console_session() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);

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
                    signing_policy: None,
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
            // Signing user's own UID (same-user path) MUST be refused to preserve root-owned
            // baseline immutability.
            (
                HostState {
                    effective_uid: 501,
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
            assert_eq!(
                *objects.download_calls.borrow(),
                0,
                "input object storage must not be read"
            );
            assert!(objects.out_bucket.borrow().is_empty());
        }

        // Live host state constructor enforces real OS effective UID 0 (and macOS).
        if current_effective_uid() != 0 {
            let tmp_state = tempfile::tempdir().unwrap();
            let live_user = mini_root_host().primary_user;
            let live_err = HostState::from_live_host(
                TEST_SIGNING_HOST.to_owned(),
                tmp_state.path(),
                Some(501),
                live_user.clone(),
            )
            .expect_err("live host construction without policy or non-root must fail closed");
            assert_eq!(live_err.code(), error_code::HOST_REFUSED);

            // Production root scratch constructor also fails closed when euid != 0.
            assert!(
                SigningScratch::new(live_user.unwrap()).is_err(),
                "production SigningScratch::new must refuse non-root execution"
            );
        }
    }

    #[test]
    fn refuses_missing_revoked_or_ambiguous_developer_id_identity() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);

        for bad_output in [
            "     0 valid identities found\n",
            "  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Developer ID Application: Other (OTHER12345)\"\n",
            "  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Developer ID Application: Example Signer (9SVJ4SYB9B)\" (CSSMERR_TP_CERT_REVOKED)\n",
            "  1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA \"Developer ID Application: Example Signer (9SVJ4SYB9B)\"\n  2) BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB \"Developer ID Application: Example Signer (9SVJ4SYB9B)\"\n",
        ] {
            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let runner = FakeRunner::with_faults(Faults {
                security_output: Some(bad_output.to_owned()),
                ..Faults::default()
            });
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err("refused");
            assert_eq!(err.code(), error_code::IDENTITY_UNAVAILABLE, "{bad_output}");
            assert_eq!(
                runner.calls.borrow().len(),
                2,
                "must run managername + find-identity and stop before ditto"
            );
            assert!(objects.out_bucket.borrow().is_empty());
        }
    }

    #[test]
    fn refuses_input_digest_and_size_mismatch_before_extraction() {
        let zip = station_zip();
        let mut params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
        params["input"]["sha256"] = json!("f".repeat(64));

        let objects = FakeObjects::with_input("sign-in-00000001", zip);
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
            ("setuid", {
                let mut raw = build_zip(&[ZipFixtureEntry {
                    path: "Conn Server.app/Contents/MacOS/conn-server",
                    unix_mode: 0o100_755,
                    data: &exe,
                }]);
                // ZipWriter intentionally strips special bits; patch the central directory
                // external_attr directly to simulate a hostile setuid ZIP entry.
                let cd = raw
                    .windows(4)
                    .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
                    .expect("central directory signature");
                raw[cd + 38..cd + 42].copy_from_slice(&(0o104_755u32 << 16).to_le_bytes());
                raw
            }),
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
            let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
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
    fn rejects_extra_executables_nested_bundles_and_plist_mismatch() {
        let good_plist = station_plist("com.nckrtl.conn-server");
        let wrong_plist = station_plist("com.example.spoof");
        let exe = fake_macho(b"main");
        let sneaky = fake_macho(b"sneaky");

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
            let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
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
    }

    #[test]
    fn rejects_station_factory_portal_policy_violations() {
        let good_plist = station_plist("com.nckrtl.conn-server");
        let good_portal_plist = factory_portal_plist(SAMPLE_VERSION);
        let spoof_portal_plist =
            good_portal_plist.replace("com.nckrtl.conn-screen", "com.example.spoof");
        let exe = fake_macho(b"conn-server-bin");
        let portal_exe = fake_macho(b"factory-portal-bin");

        let missing_portal = build_zip(&[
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
                path: "Conn Server.app/Contents/Resources/AppIcon.icns",
                unix_mode: 0o100_644,
                data: b"icns-data",
            },
        ]);
        let wrong_portal_id = build_zip(&[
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
                path: "Conn Server.app/Contents/Resources/AppIcon.icns",
                unix_mode: 0o100_644,
                data: b"icns-data",
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: spoof_portal_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/MacOS/ConnScreen",
                unix_mode: 0o100_755,
                data: &portal_exe,
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Resources/com.nckrtl.conn-screen.plist",
                unix_mode: 0o100_644,
                data: b"<plist><dict/></plist>\n",
            },
        ]);
        let missing_portal_launchd_plist = build_zip(&[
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
                path: "Conn Server.app/Contents/Resources/AppIcon.icns",
                unix_mode: 0o100_644,
                data: b"icns-data",
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_portal_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/MacOS/ConnScreen",
                unix_mode: 0o100_755,
                data: &portal_exe,
            },
        ]);
        let presigned_portal = build_zip(&[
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
                path: "Conn Server.app/Contents/Resources/AppIcon.icns",
                unix_mode: 0o100_644,
                data: b"icns-data",
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_portal_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/MacOS/ConnScreen",
                unix_mode: 0o100_755,
                data: &portal_exe,
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/Resources/com.nckrtl.conn-screen.plist",
                unix_mode: 0o100_644,
                data: b"<plist><dict/></plist>\n",
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Helpers/Factory Portal.app/Contents/_CodeSignature/CodeResources",
                unix_mode: 0o100_644,
                data: b"<plist/>",
            },
        ]);

        for (label, zip, expected_code) in [
            (
                "missing_portal",
                missing_portal,
                error_code::POLICY_VIOLATION,
            ),
            (
                "wrong_portal_id",
                wrong_portal_id,
                error_code::POLICY_VIOLATION,
            ),
            (
                "missing_portal_launchd_plist",
                missing_portal_launchd_plist,
                error_code::POLICY_VIOLATION,
            ),
            (
                "presigned_portal",
                presigned_portal,
                error_code::ARCHIVE_INVALID,
            ),
        ] {
            let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
            let objects = FakeObjects::with_input("sign-in-00000001", zip);
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(err.code(), expected_code, "case {label}: {err}");
            assert!(
                !runner
                    .calls
                    .borrow()
                    .iter()
                    .any(|c| c.contains(&CODESIGN_PATH.to_owned())),
                "codesign must not run on invalid Factory Portal ({label})"
            );
            assert!(objects.out_bucket.borrow().is_empty());
        }
    }

    #[test]
    fn rejects_post_sign_tampering_bad_signatures_entitlements_and_cleans_temp() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);

        let apple_default_req = r#"designated => anchor apple generic and identifier "com.nckrtl.conn-server" and (certificate leaf[field.1.2.840.113635.100.6.1.9] /* exists */ or certificate 1[field.1.2.840.113635.100.6.2.6] /* exists */ and certificate leaf[field.1.2.840.113635.100.6.1.13] /* exists */ and certificate leaf[subject.OU] = "9SVJ4SYB9B")"#;

        let cases = [
            (
                "tampered resource",
                Faults {
                    tamper_resource_on_sign: true,
                    ..Faults::default()
                },
                error_code::VERIFY_FAILED,
            ),
            (
                "extra executable added during signing",
                Faults {
                    drop_extra_exec_on_sign: true,
                    ..Faults::default()
                },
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
                    override_details: Some("Identifier=com.nckrtl.conn-server\nCodeDirectory v=20500 flags=0x0(none)\nAuthority=Developer ID Application: Example Signer (9SVJ4SYB9B)\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTimestamp=Dec 15, 2026\nTeamIdentifier=9SVJ4SYB9B\n".into()),
                    ..Faults::default()
                },
                error_code::VERIFY_FAILED,
            ),
            (
                "missing secure timestamp",
                Faults {
                    override_details: Some("Identifier=com.nckrtl.conn-server\nCodeDirectory v=20500 flags=0x10000(runtime)\nAuthority=Developer ID Application: Example Signer (9SVJ4SYB9B)\nAuthority=Developer ID Certification Authority\nAuthority=Apple Root CA\nTeamIdentifier=9SVJ4SYB9B\n".into()),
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

    #[test]
    fn workspace_hierarchy_keeps_input_immutable_and_cleanup_never_follows_symlinks() {
        // 1. Production permission policy keeps root + in/ strictly 0700/0400 root:wheel with
        // zero POSIX group or other bits (preventing primary-group `staff` gid 20 reads across
        // app_sign and Polar), granting access solely to the individual signing user via Darwin
        // extended ACLs, while keeping user/ and tmp/ private 0700.
        assert_eq!(ROOT_SCRATCH_PERMS.root_dir_mode, 0o700);
        assert_eq!(ROOT_SCRATCH_PERMS.in_dir_mode, 0o700);
        assert_eq!(ROOT_SCRATCH_PERMS.in_file_mode, 0o400);
        assert_eq!(ROOT_SCRATCH_PERMS.user_dir_mode, 0o700);
        for mode in [
            ROOT_SCRATCH_PERMS.root_dir_mode,
            ROOT_SCRATCH_PERMS.in_dir_mode,
            ROOT_SCRATCH_PERMS.in_file_mode,
            ROOT_SCRATCH_PERMS.user_dir_mode,
        ] {
            assert_eq!(
                mode & 0o077,
                0,
                "production scratch mode 0o{mode:o} must grant zero group/other bits"
            );
        }

        // Darwin per-UID ACL bitmasks must stay strictly least-privilege:
        // - directories: traverse + stat only (no list, no write, no delete, no chmod/chown)
        // - files: read + readattr + readextattr only (no write, append, exec, delete, chmod/chown)
        assert_eq!(DARWIN_ACL_TYPE_EXTENDED, 0x0000_0100);
        assert_eq!(DARWIN_ACL_EXTENDED_ALLOW, 1);
        let dir_perms = darwin_acl_perms(ScratchAclAccess::DirTraverseOnly);
        assert_eq!(dir_perms, &[DARWIN_ACL_SEARCH, DARWIN_ACL_READ_ATTRIBUTES]);
        assert!(!dir_perms.contains(&DARWIN_ACL_READ_DATA)); // never list directory
        let file_perms = darwin_acl_perms(ScratchAclAccess::FileReadOnly);
        assert_eq!(
            file_perms,
            &[
                DARWIN_ACL_READ_DATA,
                DARWIN_ACL_READ_ATTRIBUTES,
                DARWIN_ACL_READ_EXTATTRIBUTES,
            ]
        );
        assert!(!file_perms.contains(&DARWIN_ACL_SEARCH)); // never execute file
        // Prohibited write/mutate/admin KAUTH_VNODE bits: WRITE_DATA(1<<2), DELETE(1<<4),
        // APPEND_DATA(1<<5), DELETE_CHILD(1<<6), WRITE_ATTRIBUTES(1<<8), WRITE_EXTATTRIBUTES(1<<10),
        // WRITE_SECURITY(1<<12), TAKE_OWNERSHIP(1<<13).
        let forbidden_bits: &[libc::c_int] = &[
            1 << 2,
            1 << 4,
            1 << 5,
            1 << 6,
            1 << 8,
            1 << 10,
            1 << 12,
            1 << 13,
        ];
        for &perm in dir_perms.iter().chain(file_perms.iter()) {
            assert!(
                !forbidden_bits.contains(&perm),
                "Darwin ACL must never grant write/delete/admin bit 0x{perm:x}"
            );
        }

        // 2. Cleanup argv drops privileges non-interactively with sealed env and no shell.
        let host = mini_root_host();
        let user = host.primary_user.as_ref().unwrap();
        let cleanup_argv = build_cleanup_argv(user, RM_PATH, &["-rf", "/tmp/a", "/tmp/b"]);
        assert_eq!(
            &cleanup_argv[..8],
            [SUDO_PATH, "-n", "-H", "-u", "#501", "--", ENV_PATH, "-i"]
        );
        assert!(cleanup_argv.contains(&RM_PATH.to_owned()));
        assert!(!cleanup_argv.iter().any(|a| a.starts_with("TMPDIR=")));
        assert!(
            !cleanup_argv
                .iter()
                .any(|a| a.ends_with("/sh") || a.ends_with("/bash"))
        );

        // 3. Staged input file in `in/` is sealed read-only and rejects write opens; mutable
        // subdirs under `user/` are not pre-created by root.
        let external = tempfile::tempdir().unwrap();
        let external_protected = external.path().join("protected");
        fs::create_dir(&external_protected).unwrap();
        let sentinel = external_protected.join("sentinel.txt");
        fs::write(&sentinel, b"must-not-be-touched").unwrap();
        fs::set_permissions(&external_protected, fs::Permissions::from_mode(0o500)).unwrap();

        let scratch_root;
        {
            let scratch = SigningScratch::new_simulated(user.clone()).unwrap();
            scratch_root = scratch.root_path.clone();
            assert!(!scratch.work_dir.exists());
            assert!(!scratch.out_dir.exists());
            assert!(!scratch.verify_dir.exists());
            assert!(!scratch.compare_dir.exists());

            fs::write(&scratch.in_zip, b"approved-bytes").unwrap();
            scratch.seal_in_file("input.zip").unwrap();
            let in_mode = fs::symlink_metadata(&scratch.in_zip)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(in_mode, 0o400);
            assert!(
                fs::OpenOptions::new()
                    .write(true)
                    .open(&scratch.in_zip)
                    .is_err(),
                "sealed input.zip must refuse write opens"
            );

            // Place a symlink inside `user/` pointing to the read-only external directory, plus
            // a read-only nested directory inside `user/` to verify safe cleanup.
            symlink(&external_protected, scratch.user_dir.join("escape")).unwrap();
            let locked = scratch.user_dir.join("locked");
            fs::create_dir(&locked).unwrap();
            fs::write(locked.join("item"), b"x").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();

            // Safe fd helpers reject owner mismatches, symlinks, and hardlinks.
            let sample_file = scratch.user_dir.join("sample");
            fs::write(&sample_file, b"ok").unwrap();
            let my_uid = fstat_fd(scratch.user_fd.as_fd()).unwrap().st_uid;
            assert!(
                open_child_file_nofollow(scratch.user_fd.as_fd(), "sample", Some(my_uid + 1), true)
                    .is_err(),
                "owner mismatch must be refused"
            );
            assert!(
                open_child_dir_nofollow(scratch.user_fd.as_fd(), "locked", Some(my_uid + 1))
                    .is_err(),
                "directory owner mismatch must be refused"
            );
            assert!(
                open_child_dir_nofollow(scratch.user_fd.as_fd(), "escape", None).is_err(),
                "symlink directory must be refused"
            );
            fs::hard_link(&sample_file, scratch.user_dir.join("sample-hardlink")).unwrap();
            assert!(
                open_child_file_nofollow(scratch.user_fd.as_fd(), "sample-hardlink", None, true)
                    .is_err(),
                "hardlinked file (st_nlink > 1) must be refused"
            );
        }

        // Scratch is completely removed, while external symlink target is untouched and still 0500.
        assert!(!scratch_root.exists());
        assert_eq!(fs::read(&sentinel).unwrap(), b"must-not-be-touched");
        let ext_mode = fs::symlink_metadata(&external_protected)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(ext_mode, 0o500);
        // Restore mode so external tempdir cleans up cleanly.
        fs::set_permissions(&external_protected, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn rejects_workspace_substitution_and_symlink_or_hardlink_redirection() {
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);

        // External "private root file" on the same filesystem as `SCRATCH_PARENT` so hardlink
        // redirection tests exercise real `st_nlink > 1` checks rather than `EXDEV`.
        let private_dir = tempfile::Builder::new()
            .prefix("orbit-sign-ext-")
            .tempdir_in(SCRATCH_PARENT)
            .unwrap();
        let private_secret = private_dir.path().join("signed.zip");
        fs::write(&private_secret, b"PRIVATE-SECRET-DO-NOT-READ-OR-UPLOAD").unwrap();

        let cases: Vec<(&str, Faults)> = vec![
            (
                "substitute resource in user/work right after ditto extraction",
                Faults {
                    substitute_work_resource_on_extract: true,
                    ..Faults::default()
                },
            ),
            (
                "tamper executable in user/work and forge compare/signed-strip-0 = unsigned-strip-0",
                Faults {
                    tamper_executable_code_on_sign: true,
                    forge_signed_strip_from_unsigned: true,
                    ..Faults::default()
                },
            ),
            (
                "symlink user/out/signed.zip to private file",
                Faults {
                    replace_out_zip_with_symlink: Some(private_secret.clone()),
                    ..Faults::default()
                },
            ),
            (
                "symlink user/out directory to private directory",
                Faults {
                    replace_out_dir_with_symlink: Some(private_dir.path().to_path_buf()),
                    ..Faults::default()
                },
            ),
            (
                "hardlink user/out/signed.zip to external file",
                Faults {
                    replace_out_zip_with_hardlink: Some(private_secret.clone()),
                    ..Faults::default()
                },
            ),
            (
                "symlink user/compare/signed-strip-0 to private file",
                Faults {
                    replace_compare_strip_with_symlink: Some(private_secret.clone()),
                    ..Faults::default()
                },
            ),
            (
                "hardlink user/compare/signed-strip-0 to external file",
                Faults {
                    replace_compare_strip_with_hardlink: Some(private_secret.clone()),
                    ..Faults::default()
                },
            ),
            (
                "substitute resource in user/verify after re-extraction",
                Faults {
                    substitute_verify_resource_on_extract: true,
                    ..Faults::default()
                },
            ),
            (
                "inject symlink to private file inside user/verify",
                Faults {
                    inject_verify_symlink: Some(private_secret.clone()),
                    ..Faults::default()
                },
            ),
            (
                "inject hardlink to external file inside user/verify",
                Faults {
                    inject_verify_hardlink: Some(private_secret.clone()),
                    ..Faults::default()
                },
            ),
        ];

        for (label, faults) in cases {
            let objects = FakeObjects::with_input("sign-in-00000001", zip.clone());
            let runner = FakeRunner::with_faults(faults);
            let err = run(&mini_root_host(), &objects, &runner, &params).expect_err(label);
            assert_eq!(
                err.code(),
                error_code::VERIFY_FAILED,
                "case {label}: got {err}"
            );
            assert!(
                objects.out_bucket.borrow().is_empty(),
                "substitution/link attack must never upload ({label})"
            );
            assert!(
                !err.message().contains("PRIVATE-SECRET"),
                "private file content must never leak ({label}): {err}"
            );
            let scratch = runner.observed_scratch.borrow().clone().expect("scratch");
            assert!(
                !scratch.exists(),
                "temp workspace must be cleaned on failure ({label})"
            );
        }
        assert_eq!(
            fs::read(&private_secret).unwrap(),
            b"PRIVATE-SECRET-DO-NOT-READ-OR-UPLOAD"
        );
    }

    #[test]
    fn maps_in_flight_bounded_command_cancellation_to_rpc_cancelled() {
        // 1. Direct real `SystemToolRunner` + `ToolContext::run` regression: cancel a live running
        // `BoundedCommand` subprocess mid-flight and verify `ToolContext::run` always prepends
        // mandatory privilege drop and maps `ToolRunError::Cancelled` to
        // `orbit_proto::rpc::cancelled()` rather than `failure_code`.
        struct SleepCancelBridge {
            real: SystemToolRunner,
        }
        impl ToolRunner for SleepCancelBridge {
            fn run(&self, argv: &[String], timeout: Duration) -> Result<ToolOutput, ToolRunError> {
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
                    ]
                );
                let sleep_argv = vec![sleep_binary_path().to_owned(), "30".to_owned()];
                self.real.run(&sleep_argv, timeout)
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let bridge = SleepCancelBridge {
            real: SystemToolRunner {
                cancel: Some(Arc::clone(&cancel)),
            },
        };
        let host = mini_root_host();
        let user = host.primary_user.as_ref().unwrap();
        let scratch = SigningScratch::new_simulated(user.clone()).unwrap();
        let tools = ToolContext {
            runner: &bridge,
            user,
            tmp_dir: &scratch.tmp_dir,
        };

        let cancel_bg = Arc::clone(&cancel);
        let started = Instant::now();
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel_bg.store(true, Ordering::Release);
        });
        let direct_err = tools
            .run(
                CODESIGN_PATH,
                &["--force"],
                SIGN_TOOL_TIMEOUT,
                error_code::SIGN_FAILED,
                "codesign bundle",
            )
            .expect_err("in-flight command must abort on cancellation");
        trigger.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "cancelled subprocess should stop promptly, took {:?}",
            started.elapsed()
        );
        assert_eq!(direct_err.code(), orbit_proto::rpc::CANCELLED);
        assert_eq!(direct_err, orbit_proto::rpc::cancelled());

        // 2. End-to-end `run_with_controls` regression: an in-flight cancelled `BoundedCommand`
        // during `codesign --force` propagates as `operation.cancelled` (not `SIGN_FAILED`),
        // uploads nothing, and cleans up the workspace.
        let zip = station_zip();
        let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
        let e2e_cancel = Arc::new(AtomicBool::new(false));
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let fake_runner = FakeRunner::with_faults(Faults {
            block_and_cancel_on_sign: Some(Arc::clone(&e2e_cancel)),
            ..Faults::default()
        });
        let e2e_started = Instant::now();
        let err = run_with_controls(
            &mini_root_host(),
            &objects,
            &fake_runner,
            &params,
            &RunControls {
                cancel: Some(e2e_cancel),
                expires_at: None,
            },
        )
        .expect_err("in-flight cancelled order must return operation.cancelled");
        assert!(
            e2e_started.elapsed() < Duration::from_secs(15),
            "cancelled order should abort promptly, took {:?}",
            e2e_started.elapsed()
        );
        assert_eq!(err.code(), orbit_proto::rpc::CANCELLED);
        assert_eq!(err.message(), orbit_proto::rpc::cancelled().message());
        assert!(objects.out_bucket.borrow().is_empty());
        let observed = fake_runner
            .observed_scratch
            .borrow()
            .clone()
            .expect("scratch");
        assert!(
            !observed.exists(),
            "temp workspace must be cleaned on cancel"
        );
    }

    fn build_ustar_gz(name: &str, data: &[u8], mode: u32) -> Vec<u8> {
        build_tar_gz_entries(&[(name, data, mode)])
    }

    fn build_tar_gz_entries(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut gz);
            for &(name, data, mode) in entries {
                let mut header = tar::Header::new_ustar();
                header.set_size(data.len() as u64);
                header.set_mode(mode);
                header.set_entry_type(EntryType::Regular);
                header.set_mtime(1_700_000_000);
                header.set_cksum();
                builder.append_data(&mut header, name, data).unwrap();
            }
            builder.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    fn build_raw_ustar_gz(raw_name: &[u8], ustar_prefix: &[u8], data: &[u8], mode: u32) -> Vec<u8> {
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(mode);
        header.set_entry_type(EntryType::Regular);
        header.set_mtime(1_700_000_000);
        {
            let raw = header.as_mut_bytes();
            raw[..raw_name.len()].copy_from_slice(raw_name);
            raw[345..345 + ustar_prefix.len()].copy_from_slice(ustar_prefix);
        }
        header.set_cksum();

        let mut tar_bytes = Vec::new();
        tar_bytes.extend_from_slice(header.as_bytes());
        tar_bytes.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            tar_bytes.resize(tar_bytes.len() + (512 - rem), 0);
        }
        tar_bytes.resize(tar_bytes.len() + 1024, 0);

        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&tar_bytes).unwrap();
        gz.finish().unwrap()
    }

    fn build_tar_gz_with_pax(name: &str, data: &[u8], mode: u32, pax_payload: &[u8]) -> Vec<u8> {
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        {
            let mut builder = tar::Builder::new(&mut gz);
            let mut pax_hdr = tar::Header::new_ustar();
            pax_hdr.set_entry_type(EntryType::XHeader);
            pax_hdr.set_size(pax_payload.len() as u64);
            pax_hdr.set_mode(0o644);
            pax_hdr.set_cksum();
            builder
                .append_data(&mut pax_hdr, "PaxHeaders.0/orbit-agent", pax_payload)
                .unwrap();

            let mut header = tar::Header::new_ustar();
            header.set_size(data.len() as u64);
            header.set_mode(mode);
            header.set_entry_type(EntryType::Regular);
            header.set_mtime(1_700_000_000);
            header.set_cksum();
            builder.append_data(&mut header, name, data).unwrap();
            builder.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    fn extract_tar_gz_for_test(tar_path: &Path, dest: &Path) -> Result<(), String> {
        let file = File::open(tar_path).map_err(|e| e.to_string())?;
        let mut archive = tar::Archive::new(GzDecoder::new(BufReader::new(file)));
        for entry in archive.entries().map_err(|e| e.to_string())? {
            let mut entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path().map_err(|e| e.to_string())?.into_owned();
            let mode = entry.header().mode().map_err(|e| e.to_string())? & 0o7777;
            let out_path = dest.join(path);
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
            fs::write(&out_path, bytes).map_err(|e| e.to_string())?;
            fs::set_permissions(&out_path, fs::Permissions::from_mode(mode))
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn binary_order_json(tar_gz_bytes: &[u8]) -> Value {
        let order = BinarySignOrder {
            binary: ApprovedBinary::DarwinTechnician.into(),
            expected_identifier: ORBIT_AGENT_IDENTIFIER.to_owned(),
            source_commit: SAMPLE_COMMIT.to_owned(),
            input: InputArchive {
                object: ObjectKey::parse("sign-in-00000009").unwrap(),
                sha256: Sha256Hex::parse(&sha256_bytes(tar_gz_bytes)).unwrap(),
                bytes: tar_gz_bytes.len() as u64,
            },
            output_object: ObjectKey::parse("sign-out-0000009").unwrap(),
        };
        serde_json::to_value(order).unwrap()
    }

    fn darwin_technician_tar_gz() -> Vec<u8> {
        let macho = build_arm64_macho(b"orbit-agent-code", b"linker-adhoc-sig", 0);
        build_ustar_gz(ORBIT_AGENT_BINARY_NAME, &macho, 0o755)
    }

    #[test]
    fn signs_both_agent_forms_under_the_ordered_identity() {
        let id = "dev.hardimpact.orbit.agent";
        let tar = darwin_technician_tar_gz();
        let mut binary = binary_order_json(&tar);
        binary["expected_identifier"] = id.into();
        let plist = orbit_agent_plist_with_extra("").replace(ORBIT_AGENT_IDENTIFIER, id);
        let zip = orbit_agent_zip_with(&plist, Some(b"icns"));
        let mut app = order_json(ApprovedBundle::OrbitAgent, vec![], &zip);
        app["expected_bundle_id"] = id.into();
        for (input, bytes, params, key) in [
            ("sign-in-00000009", tar, binary, "identifier"),
            ("sign-in-00000001", zip, app, "bundle_id"),
        ] {
            let runner = FakeRunner::new();
            let receipt = run(
                &mini_root_host(),
                &FakeObjects::with_input(input, bytes),
                &runner,
                &params,
            )
            .unwrap();
            assert_eq!(receipt[key], id);
            assert_eq!(receipt["team_id"], TEST_TEAM_ID);
            assert_eq!(
                runner.signed_meta.borrow().values().next().unwrap(),
                &(id.to_owned(), designated_requirement_for(id, TEST_TEAM_ID))
            );
        }
    }

    #[test]
    fn signs_darwin_technician_and_verifies_reextracted_tarball_and_receipt() {
        let unsigned_bin = build_arm64_macho(b"orbit-agent-code", b"linker-adhoc-sig", 0);
        let tar_gz = build_ustar_gz(ORBIT_AGENT_BINARY_NAME, &unsigned_bin, 0o755);
        let params = binary_order_json(&tar_gz);
        let order: BinarySignOrder = serde_json::from_value(params.clone()).unwrap();
        let objects = FakeObjects::with_input("sign-in-00000009", tar_gz);
        // Exercise __LINKEDIT.vmsize page rounding on signature replacement.
        let runner = FakeRunner::with_faults(Faults {
            grow_signature_past_page: true,
            ..Faults::default()
        });

        let value = run(&mini_root_host(), &objects, &runner, &params)
            .expect("Darwin Technician signing must succeed");
        let receipt: BinarySignReceipt = serde_json::from_value(value).unwrap();
        receipt
            .validate_against(&order, "orbit-out-mini", Some(TEST_TEAM_ID))
            .expect("receipt matches order and policy");

        let uploaded = objects
            .out_bucket
            .borrow()
            .get("sign-out-0000009")
            .cloned()
            .expect("signed tar.gz uploaded");
        assert_eq!(uploaded.len() as u64, receipt.bytes);
        assert_eq!(sha256_bytes(&uploaded), receipt.sha256.as_str());

        // Verify uploaded signed tar.gz is single-member gzip with pure ustar single file `orbit-agent`.
        let mut raw_archive =
            tar::Archive::new(GzDecoder::new(BufReader::new(Cursor::new(&uploaded))));
        let mut entries = raw_archive.entries().unwrap().raw(true);
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.header().entry_type(), EntryType::Regular);
        assert_eq!(entry.path_bytes().as_ref(), b"orbit-agent");
        assert_eq!(entry.header().mode().unwrap() & 0o7777, 0o755);
        let mut signed_bin = Vec::new();
        entry.read_to_end(&mut signed_bin).unwrap();
        assert!(
            entries.next().is_none(),
            "signed tar.gz must have exactly one raw entry"
        );
        assert_eq!(signed_bin.len() as u64, receipt.binary_bytes);
        assert_eq!(sha256_bytes(&signed_bin), receipt.binary_sha256.as_str());
        assert_ne!(signed_bin, unsigned_bin, "binary must be newly signed");

        // Verify codesign invocation used exact flags, zero entitlements, and mandatory privilege drop.
        assert_eq!(
            *runner.signed_order.borrow(),
            vec![(
                ORBIT_AGENT_BINARY_NAME.to_owned(),
                ORBIT_AGENT_IDENTIFIER.to_owned()
            )]
        );
        let calls = runner.calls.borrow();
        let sign_call = calls
            .iter()
            .find(|argv| {
                argv.iter().any(|a| a == CODESIGN_PATH) && argv.iter().any(|a| a == "--force")
            })
            .expect("codesign --force call");
        assert!(sign_call.iter().any(|a| a == "--options"));
        assert!(sign_call.iter().any(|a| a == "runtime"));
        assert!(sign_call.iter().any(|a| a == "--timestamp"));
        assert!(!sign_call.iter().any(|a| a == "--entitlements"));
        assert!(calls.iter().all(|argv| {
            argv.first().map(String::as_str) == Some(LAUNCHCTL_PATH)
                && argv.get(1).map(String::as_str) == Some("asuser")
        }));

        let observed = runner.observed_scratch.borrow().clone().expect("scratch");
        assert!(!observed.exists(), "scratch workspace must be cleaned up");
    }

    fn pax_record(key: &str, value: &str) -> Vec<u8> {
        let body = format!(" {key}={value}\n");
        let mut len = body.len() + 1;
        while len.to_string().len() + body.len() != len {
            len = len.to_string().len() + body.len();
        }
        format!("{len}{body}").into_bytes()
    }

    #[test]
    fn signs_darwin_technician_with_benign_bsdtar_pax_and_strips_pax_on_output() {
        let macho = build_arm64_macho(b"orbit-agent-bsdtar", b"linker-adhoc-sig", 0);
        let mut pax = pax_record("mtime", "1700000000.1234");
        pax.extend_from_slice(&pax_record(
            "LIBARCHIVE.xattr.com.apple.provenance",
            "abc123456789012",
        ));
        let tar_gz = build_tar_gz_with_pax(ORBIT_AGENT_BINARY_NAME, &macho, 0o755, &pax);
        let params = binary_order_json(&tar_gz);
        let objects = FakeObjects::with_input("sign-in-00000009", tar_gz);
        let runner = FakeRunner::new();

        let value = run(&mini_root_host(), &objects, &runner, &params)
            .expect("benign bsdtar PAX header must be accepted on input");
        let receipt: BinarySignReceipt = serde_json::from_value(value).unwrap();
        let uploaded = objects
            .out_bucket
            .borrow()
            .get(receipt.output.object.as_str())
            .cloned()
            .unwrap();
        let mut raw_archive =
            tar::Archive::new(GzDecoder::new(BufReader::new(Cursor::new(&uploaded))));
        let mut entries = raw_archive.entries().unwrap().raw(true);
        let entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.header().entry_type(), EntryType::Regular);
        assert!(entries.next().is_none());
    }

    #[test]
    fn signs_darwin_technician_from_pure_unsigned_macho_baseline() {
        let signed_fixture = build_arm64_macho(b"orbit-agent-unsigned", b"tmp", 0);
        let pure_unsigned = strip_arm64_macho(&signed_fixture);
        let tar_gz = build_ustar_gz(ORBIT_AGENT_BINARY_NAME, &pure_unsigned, 0o755);
        let params = binary_order_json(&tar_gz);
        let objects = FakeObjects::with_input("sign-in-00000009", tar_gz);
        let runner = FakeRunner::new();

        let value = run(&mini_root_host(), &objects, &runner, &params)
            .expect("unsigned thin arm64 Mach-O baseline must succeed");
        let receipt: BinarySignReceipt = serde_json::from_value(value).unwrap();
        assert_eq!(receipt.identifier, ORBIT_AGENT_IDENTIFIER);
        assert_eq!(receipt.team_id, TEST_TEAM_ID);
    }

    #[test]
    fn rejects_malformed_and_tampered_binary_tar_gz_archives() {
        let macho = build_arm64_macho(b"orbit-agent-code", b"linker-adhoc-sig", 0);
        let valid_tar_gz = build_ustar_gz(ORBIT_AGENT_BINARY_NAME, &macho, 0o755);

        let expect_err = |bytes: Vec<u8>, want_code: &str, label: &str| {
            let params = binary_order_json(&bytes);
            let objects = FakeObjects::with_input("sign-in-00000009", bytes);
            let runner = FakeRunner::new();
            let err = run(&mini_root_host(), &objects, &runner, &params)
                .expect_err(&format!("{label} must fail"));
            assert_eq!(err.code(), want_code, "{label}: {err}");
            assert!(
                objects.out_bucket.borrow().is_empty(),
                "{label} uploaded output"
            );
        };

        // 1. Not gzip (ZIP archive / random garbage).
        expect_err(
            station_zip(),
            error_code::ARCHIVE_INVALID,
            "zip disguised as tar.gz",
        );
        expect_err(
            b"not-a-gzip-stream-at-all".to_vec(),
            error_code::ARCHIVE_INVALID,
            "non-gzip bytes",
        );

        // 2. Truncated gzip and corrupted CRC32.
        let mut truncated = valid_tar_gz.clone();
        truncated.truncate(truncated.len() - 6);
        expect_err(truncated, error_code::ARCHIVE_INVALID, "truncated gzip");
        let mut bad_crc = valid_tar_gz.clone();
        let crc_idx = bad_crc.len() - 6;
        bad_crc[crc_idx] ^= 0xff;
        expect_err(bad_crc, error_code::ARCHIVE_INVALID, "corrupt gzip crc");

        // 3. Concatenated multi-member gzip and trailing garbage bytes.
        let mut multi_gz = valid_tar_gz.clone();
        multi_gz.extend_from_slice(&valid_tar_gz);
        expect_err(
            multi_gz,
            error_code::ARCHIVE_INVALID,
            "concatenated multi-member gzip",
        );
        let mut trailing_gz = valid_tar_gz.clone();
        trailing_gz.extend_from_slice(b"extra");
        expect_err(
            trailing_gz,
            error_code::ARCHIVE_INVALID,
            "trailing bytes after gzip",
        );

        // 4. Non-zero trailing data after tar EOF blocks.
        let mut raw_tar = Vec::new();
        GzDecoder::new(BufReader::new(Cursor::new(&valid_tar_gz)))
            .read_to_end(&mut raw_tar)
            .unwrap();
        raw_tar.extend_from_slice(b"smuggled-trailing-tar-data");
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&raw_tar).unwrap();
        expect_err(
            gz.finish().unwrap(),
            error_code::ARCHIVE_INVALID,
            "non-zero tar trailer",
        );

        // 5. Extra entries (second file, AppleDouble).
        expect_err(
            build_tar_gz_entries(&[
                (ORBIT_AGENT_BINARY_NAME, &macho, 0o755),
                ("extra", b"evil", 0o644),
            ]),
            error_code::ARCHIVE_INVALID,
            "second file in tar.gz",
        );
        expect_err(
            build_tar_gz_entries(&[
                ("._orbit-agent", b"appledouble", 0o644),
                (ORBIT_AGENT_BINARY_NAME, &macho, 0o755),
            ]),
            error_code::ARCHIVE_INVALID,
            "AppleDouble member",
        );

        // 6. Path aliases (`./orbit-agent`, `/orbit-agent`, `../orbit-agent`, ustar prefix, wrong name).
        for (raw_name, prefix, label) in [
            (b"./orbit-agent".as_slice(), b"".as_slice(), "./orbit-agent"),
            (b"/orbit-agent".as_slice(), b"".as_slice(), "/orbit-agent"),
            (
                b"../orbit-agent".as_slice(),
                b"".as_slice(),
                "../orbit-agent",
            ),
            (b"orbit-agent".as_slice(), b"bin".as_slice(), "ustar prefix"),
            (b"Orbit.app".as_slice(), b"".as_slice(), "Orbit.app"),
        ] {
            expect_err(
                build_raw_ustar_gz(raw_name, prefix, &macho, 0o755),
                error_code::ARCHIVE_INVALID,
                label,
            );
        }

        // 7. Symlink and hardlink entries.
        for kind in [EntryType::Symlink, EntryType::Link] {
            let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
            {
                let mut builder = tar::Builder::new(&mut gz);
                let mut hdr = tar::Header::new_ustar();
                hdr.set_entry_type(kind);
                hdr.set_size(0);
                hdr.set_mode(0o755);
                hdr.set_cksum();
                builder
                    .append_link(&mut hdr, ORBIT_AGENT_BINARY_NAME, "/bin/sh")
                    .unwrap();
                builder.finish().unwrap();
            }
            expect_err(
                gz.finish().unwrap(),
                error_code::ARCHIVE_INVALID,
                "link entry",
            );
        }

        // 8. Disallowed PAX keys (`path`, `linkpath`, arbitrary xattr).
        for bad_pax in [
            pax_record("path", "./orbit-agent"),
            pax_record("linkpath", "/bin/sh"),
            pax_record("SCHILY.xattr.user.evil", "payload123"),
        ] {
            expect_err(
                build_tar_gz_with_pax(ORBIT_AGENT_BINARY_NAME, &macho, 0o755, &bad_pax),
                error_code::ARCHIVE_INVALID,
                "disallowed PAX header key",
            );
        }

        // 9. Unsafe Unix modes.
        for bad_mode in [0o4755, 0o2755, 0o1755, 0o775, 0o777, 0o644, 0o700] {
            expect_err(
                build_ustar_gz(ORBIT_AGENT_BINARY_NAME, &macho, bad_mode),
                error_code::ARCHIVE_INVALID,
                &format!("bad mode 0o{bad_mode:o}"),
            );
        }

        // 10. Non-Mach-O script, fat Mach-O, and arm64 dylib (non-MH_EXECUTE).
        expect_err(
            build_ustar_gz(ORBIT_AGENT_BINARY_NAME, b"#!/bin/sh\necho pwn\n", 0o755),
            error_code::POLICY_VIOLATION,
            "shell script disguised as orbit-agent",
        );
        let mut dylib = macho.clone();
        dylib[12..16].copy_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
        expect_err(
            build_ustar_gz(ORBIT_AGENT_BINARY_NAME, &dylib, 0o755),
            error_code::POLICY_VIOLATION,
            "arm64 dylib instead of MH_EXECUTE",
        );
        let mut fat = vec![0u8; 64];
        fat[0..4].copy_from_slice(&0xcafe_babeu32.to_be_bytes());
        fat[4..8].copy_from_slice(&2u32.to_be_bytes());
        expect_err(
            build_ustar_gz(ORBIT_AGENT_BINARY_NAME, &fat, 0o755),
            error_code::POLICY_VIOLATION,
            "universal fat Mach-O",
        );
    }

    #[test]
    fn rejects_altered_binary_tampered_output_and_wrong_team_or_session() {
        let tar_gz = darwin_technician_tar_gz();
        let params = binary_order_json(&tar_gz);

        // 1. Input digest mismatch.
        let mut bad_sha_params = params.clone();
        bad_sha_params["input"]["sha256"] = json!("0".repeat(64));
        let err = run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000009", tar_gz.clone()),
            &FakeRunner::new(),
            &bad_sha_params,
        )
        .expect_err("input digest mismatch must fail");
        assert_eq!(err.code(), error_code::INPUT_MISMATCH);

        // 2. Altered Mach-O code byte during signing -> VERIFY_FAILED, zero upload.
        let objects = FakeObjects::with_input("sign-in-00000009", tar_gz.clone());
        let err = run(
            &mini_root_host(),
            &objects,
            &FakeRunner::with_faults(Faults {
                tamper_executable_code_on_sign: true,
                ..Faults::default()
            }),
            &params,
        )
        .expect_err("code mutation during signing must fail");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(objects.out_bucket.borrow().is_empty());

        // 3. Tampered executable whose compare/signed-strip-0 is forged from unsigned -> VERIFY_FAILED.
        let objects = FakeObjects::with_input("sign-in-00000009", tar_gz.clone());
        let err = run(
            &mini_root_host(),
            &objects,
            &FakeRunner::with_faults(Faults {
                tamper_executable_code_on_sign: true,
                forge_signed_strip_from_unsigned: true,
                ..Faults::default()
            }),
            &params,
        )
        .expect_err("forged stripped compare file must fail");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(objects.out_bucket.borrow().is_empty());

        // 4. Re-extracted `user/verify/orbit-agent` swapped on disk or symlinked/hardlinked -> VERIFY_FAILED.
        let decoy = tempfile::NamedTempFile::new_in(SCRATCH_PARENT).unwrap();
        fs::write(decoy.path(), b"decoy-binary").unwrap();
        for faults in [
            Faults {
                substitute_verify_binary_on_extract: true,
                ..Faults::default()
            },
            Faults {
                inject_verify_symlink: Some(decoy.path().to_path_buf()),
                ..Faults::default()
            },
            Faults {
                inject_verify_hardlink: Some(decoy.path().to_path_buf()),
                ..Faults::default()
            },
            Faults {
                replace_out_zip_with_symlink: Some(decoy.path().to_path_buf()),
                ..Faults::default()
            },
            Faults {
                replace_out_zip_with_hardlink: Some(decoy.path().to_path_buf()),
                ..Faults::default()
            },
        ] {
            let objects = FakeObjects::with_input("sign-in-00000009", tar_gz.clone());
            let err = run(
                &mini_root_host(),
                &objects,
                &FakeRunner::with_faults(faults),
                &params,
            )
            .expect_err("symlink/hardlink/substitution attack must fail");
            assert_eq!(err.code(), error_code::VERIFY_FAILED);
            assert!(objects.out_bucket.borrow().is_empty());
        }

        // 5. Signed output tar.gz containing PAX header or extra file -> VERIFY_FAILED.
        for faults in [
            Faults {
                inject_output_tar_pax: true,
                ..Faults::default()
            },
            Faults {
                inject_output_tar_extra_file: true,
                ..Faults::default()
            },
        ] {
            let objects = FakeObjects::with_input("sign-in-00000009", tar_gz.clone());
            let err = run(
                &mini_root_host(),
                &objects,
                &FakeRunner::with_faults(faults),
                &params,
            )
            .expect_err("non-canonical signed tar.gz must fail");
            assert_eq!(err.code(), error_code::VERIFY_FAILED);
            assert!(objects.out_bucket.borrow().is_empty());
        }

        // 6. Unconfigured host / wrong session / wrong team / non-empty entitlements / wrong requirement.
        let mut unconfigured_host = mini_root_host();
        unconfigured_host.signing_policy = None;
        let err = run(
            &unconfigured_host,
            &FakeObjects::with_input("sign-in-00000009", tar_gz.clone()),
            &FakeRunner::new(),
            &params,
        )
        .expect_err("host without signing policy must fail");
        assert_eq!(err.code(), error_code::HOST_REFUSED);

        let err = run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000009", tar_gz.clone()),
            &FakeRunner::with_faults(Faults {
                managername_output: Some("Background\n".into()),
                ..Faults::default()
            }),
            &params,
        )
        .expect_err("non-Aqua session must fail");
        assert_eq!(err.code(), error_code::SESSION_UNAVAILABLE);

        let err = run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000009", tar_gz.clone()),
            &FakeRunner::with_faults(Faults {
                security_output: Some(
                    "  1) BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB \"Developer ID Application: Wrong Org (WRONGTEAM1)\"\n     1 valid identities found\n".into(),
                ),
                ..Faults::default()
            }),
            &params,
        )
        .expect_err("wrong team identity must fail");
        assert_eq!(err.code(), error_code::IDENTITY_UNAVAILABLE);

        let err = run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000009", tar_gz.clone()),
            &FakeRunner::with_faults(Faults {
                override_entitlements: Some(
                    "<?xml version=\"1.0\"?><plist><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>".into(),
                ),
                ..Faults::default()
            }),
            &params,
        )
        .expect_err("non-empty entitlements must fail");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        let err = run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000009", tar_gz),
            &FakeRunner::with_faults(Faults {
                override_requirement: Some(
                    "designated => identifier \"dev.hardimpact.orbit-agent\"\n".into(),
                ),
                ..Faults::default()
            }),
            &params,
        )
        .expect_err("weak designated requirement must fail");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
    }

    #[test]
    fn enforces_bundle_icon_plist_and_icns_file_for_station_and_commander() {
        // 1. Station accepts `AppIcon.icns` suffix in CFBundleIconFile.
        let station_suffix_plist = station_plist("com.nckrtl.conn-server").replace(
            "<key>CFBundleIconFile</key><string>AppIcon</string>",
            "<key>CFBundleIconFile</key><string>AppIcon.icns</string>",
        );
        let station_suffix_zip = station_zip_with_plist(&station_suffix_plist);
        let params = order_json(
            ApprovedBundle::Station,
            station_helpers(),
            &station_suffix_zip,
        );
        run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000001", station_suffix_zip),
            &FakeRunner::new(),
            &params,
        )
        .expect("Station with CFBundleIconFile=AppIcon.icns should succeed");

        // 2. Station rejects missing or wrong CFBundleIconFile and missing/empty AppIcon.icns.
        let station_missing_key =
            station_zip_with_plist(&station_plist("com.nckrtl.conn-server").replace(
                "\n  <key>CFBundleIconFile</key><string>AppIcon</string>",
                "",
            ));
        let station_wrong_key =
            station_zip_with_plist(&station_plist("com.nckrtl.conn-server").replace(
                "<key>CFBundleIconFile</key><string>AppIcon</string>",
                "<key>CFBundleIconFile</key><string>Conn</string>",
            ));
        let station_exe = fake_macho(b"conn-server-bin");
        let good_station_plist = station_plist("com.nckrtl.conn-server");
        let station_missing_icns = build_zip(&[
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_station_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/MacOS/conn-server",
                unix_mode: 0o100_755,
                data: &station_exe,
            },
        ]);
        let station_empty_icns = build_zip(&[
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_station_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/MacOS/conn-server",
                unix_mode: 0o100_755,
                data: &station_exe,
            },
            ZipFixtureEntry {
                path: "Conn Server.app/Contents/Resources/AppIcon.icns",
                unix_mode: 0o100_644,
                data: &[],
            },
        ]);
        for (label, zip) in [
            ("station_missing_icon_key", station_missing_key),
            ("station_wrong_icon_key", station_wrong_key),
            ("station_missing_icns", station_missing_icns),
            ("station_empty_icns", station_empty_icns),
        ] {
            let params = order_json(ApprovedBundle::Station, station_helpers(), &zip);
            let err = run(
                &mini_root_host(),
                &FakeObjects::with_input("sign-in-00000001", zip),
                &FakeRunner::new(),
                &params,
            )
            .expect_err(label);
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
        }

        // 3. Commander accepts `Conn.icns` suffix and rejects missing/wrong key or missing/empty Conn.icns.
        let cef = fake_macho(b"conn-web-standalone-helper");
        let good_gpui_plist = conn_gpui_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT));
        let gpui_suffix_zip = conn_gpui_zip_with_helpers(
            &good_gpui_plist.replace(
                "<key>CFBundleIconFile</key><string>Conn</string>",
                "<key>CFBundleIconFile</key><string>Conn.icns</string>",
            ),
            true,
            &cef,
            &cef,
        );
        let params = order_json(
            ApprovedBundle::ConnGpui,
            conn_gpui_helpers(),
            &gpui_suffix_zip,
        );
        run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000001", gpui_suffix_zip),
            &FakeRunner::new(),
            &params,
        )
        .expect("Commander with CFBundleIconFile=Conn.icns should succeed");

        let gpui_missing_key = conn_gpui_zip_with_helpers(
            &good_gpui_plist.replace("\n  <key>CFBundleIconFile</key><string>Conn</string>", ""),
            true,
            &cef,
            &cef,
        );
        let gpui_wrong_key = conn_gpui_zip_with_helpers(
            &good_gpui_plist.replace(
                "<key>CFBundleIconFile</key><string>Conn</string>",
                "<key>CFBundleIconFile</key><string>AppIcon</string>",
            ),
            true,
            &cef,
            &cef,
        );
        let app_exe = fake_macho(b"conn-app-bin");
        let browser_exe = fake_macho(b"conn-browser-panel-bin");
        let db_exe = fake_macho(b"conn-database-helper-bin");
        let gpui_missing_icns = build_zip(&[
            ZipFixtureEntry {
                path: "Commander.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_gpui_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-app",
                unix_mode: 0o100_755,
                data: &app_exe,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-browser-panel",
                unix_mode: 0o100_755,
                data: &browser_exe,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-database-helper",
                unix_mode: 0o100_755,
                data: &db_exe,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-cef-helper",
                unix_mode: 0o100_755,
                data: &cef,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-cef-renderer",
                unix_mode: 0o100_755,
                data: &cef,
            },
        ]);
        let gpui_empty_icns = build_zip(&[
            ZipFixtureEntry {
                path: "Commander.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: good_gpui_plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-app",
                unix_mode: 0o100_755,
                data: &app_exe,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-browser-panel",
                unix_mode: 0o100_755,
                data: &browser_exe,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-database-helper",
                unix_mode: 0o100_755,
                data: &db_exe,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-cef-helper",
                unix_mode: 0o100_755,
                data: &cef,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/MacOS/conn-cef-renderer",
                unix_mode: 0o100_755,
                data: &cef,
            },
            ZipFixtureEntry {
                path: "Commander.app/Contents/Resources/Conn.icns",
                unix_mode: 0o100_644,
                data: &[],
            },
        ]);
        for (label, zip) in [
            ("gpui_missing_icon_key", gpui_missing_key),
            ("gpui_wrong_icon_key", gpui_wrong_key),
            ("gpui_missing_icns", gpui_missing_icns),
            ("gpui_empty_icns", gpui_empty_icns),
        ] {
            let params = order_json(ApprovedBundle::ConnGpui, conn_gpui_helpers(), &zip);
            let err = run(
                &mini_root_host(),
                &FakeObjects::with_input("sign-in-00000001", zip),
                &FakeRunner::new(),
                &params,
            )
            .expect_err(label);
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
        }
    }

    fn orbit_agent_plist_with_extra(extra_keys: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.hardimpact.orbit-agent</string>
  <key>CFBundleExecutable</key><string>orbit-agent</string>
  <key>CFBundleIconFile</key><string>Orbit</string>
  <key>CFBundleName</key><string>Orbit Agent</string>
  <key>CFBundleDisplayName</key><string>Orbit Agent</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{SAMPLE_VERSION}</string>
  <key>CFBundleVersion</key><string>{SAMPLE_VERSION}</string>
  <key>OrbitAgentCommit</key><string>{SAMPLE_COMMIT}</string>
  <key>LSUIElement</key><true/>{extra_keys}
</dict>
</plist>"#
        )
    }

    fn orbit_agent_zip_with(plist: &str, icns: Option<&[u8]>) -> Vec<u8> {
        let exe = fake_macho(b"orbit-agent-app-bin");
        let mut entries = vec![
            ZipFixtureEntry {
                path: "Orbit Agent.app/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit Agent.app/Contents/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit Agent.app/Contents/MacOS/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit Agent.app/Contents/Resources/",
                unix_mode: 0o040_755,
                data: &[],
            },
            ZipFixtureEntry {
                path: "Orbit Agent.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: "Orbit Agent.app/Contents/MacOS/orbit-agent",
                unix_mode: 0o100_755,
                data: &exe,
            },
        ];
        if let Some(icon_bytes) = icns {
            entries.push(ZipFixtureEntry {
                path: "Orbit Agent.app/Contents/Resources/Orbit.icns",
                unix_mode: 0o100_644,
                data: icon_bytes,
            });
        }
        build_zip(&entries)
    }

    #[test]
    fn signs_orbit_agent_bundle_and_enforces_orbit_plist_and_icon_policy() {
        let valid_plist = orbit_agent_plist_with_extra("");
        let zip = orbit_agent_zip_with(&valid_plist, Some(b"icns-orbit-data"));
        let params = order_json(ApprovedBundle::OrbitAgent, Vec::new(), &zip);
        let objects = FakeObjects::with_input("sign-in-00000001", zip);
        let runner = FakeRunner::new();

        let out = run(&mini_root_host(), &objects, &runner, &params).expect("orbit_agent signed");
        let out_keys: BTreeSet<&str> = out
            .as_object()
            .expect("receipt object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            out_keys,
            APP_RECEIPT_FIELDS.iter().copied().collect::<BTreeSet<_>>(),
            "OrbitAgent receipt must omit signed_cef_runtime and preserve exact wire shape"
        );
        let receipt: AppSignReceipt = serde_json::from_value(out).expect("receipt");
        assert_eq!(receipt.bundle, ApprovedBundle::OrbitAgent);
        assert_eq!(receipt.bundle_id, "dev.hardimpact.orbit-agent");
        assert_eq!(receipt.team_id, TEST_TEAM_ID);
        assert!(receipt.signed_helpers.is_empty());
        assert!(receipt.signed_cef_runtime.is_none());

        let calls = runner.calls.borrow();
        let sign_call = calls
            .iter()
            .find(|a| a.contains(&CODESIGN_PATH.to_owned()) && a.contains(&"--force".to_owned()))
            .expect("codesign sign call");
        assert!(!sign_call.contains(&"--entitlements".to_owned()));
        assert!(sign_call.contains(&format!(
            "=designated => {}",
            ApprovedBundle::OrbitAgent.designated_requirement(TEST_TEAM_ID)
        )));
        let verify_call = calls
            .iter()
            .find(|a| a.contains(&CODESIGN_PATH.to_owned()) && a.contains(&"--verify".to_owned()))
            .expect("codesign verify call");
        assert!(
            verify_call
                .last()
                .unwrap()
                .contains("/verify/Orbit Agent.app")
        );

        // Missing or empty Orbit.icns must be rejected.
        for (label, icns) in [
            ("missing_orbit_icns", None),
            ("empty_orbit_icns", Some(&b""[..])),
        ] {
            let bad_zip = orbit_agent_zip_with(&valid_plist, icns);
            let bad_params = order_json(ApprovedBundle::OrbitAgent, Vec::new(), &bad_zip);
            let err = run(
                &mini_root_host(),
                &FakeObjects::with_input("sign-in-00000001", bad_zip),
                &FakeRunner::new(),
                &bad_params,
            )
            .expect_err(label);
            assert_eq!(err.code(), error_code::POLICY_VIOLATION, "{label}: {err}");
        }

        // Unexpected Orbit* plist keys (other than OrbitAgentCommit) must still be rejected.
        for unexpected_key in ["OrbitFoo", "OrbitSourceCommit", "OrbitBootstrap"] {
            let bad_plist = orbit_agent_plist_with_extra(&format!(
                "\n  <key>{unexpected_key}</key><string>bad</string>"
            ));
            let bad_zip = orbit_agent_zip_with(&bad_plist, Some(b"icns-orbit-data"));
            let bad_params = order_json(ApprovedBundle::OrbitAgent, Vec::new(), &bad_zip);
            let err = run(
                &mini_root_host(),
                &FakeObjects::with_input("sign-in-00000001", bad_zip),
                &FakeRunner::new(),
                &bad_params,
            )
            .expect_err(unexpected_key);
            assert_eq!(
                err.code(),
                error_code::POLICY_VIOLATION,
                "{unexpected_key}: {err}"
            );
        }
    }

    fn orbit_plist(version: &str, commit: Option<&str>, extra_entries: &str) -> String {
        let commit_line = commit.map_or_else(String::new, |sha| {
            format!("\n  <key>OrbitAppCommit</key><string>{sha}</string>")
        });
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.hardimpact.orbit</string>
  <key>CFBundleName</key><string>Orbit</string>
  <key>CFBundleDisplayName</key><string>Orbit</string>
  <key>CFBundleExecutable</key><string>OrbitApp</string>
  <key>CFBundleIconFile</key><string>Orbit</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{version}</string>
  <key>CFBundleVersion</key><string>{version}</string>{commit_line}{extra_entries}
  <key>LSMinimumSystemVersion</key><string>27.0</string>
  <key>LSUIElement</key><true/>
  <key>LSMultipleInstancesProhibited</key><true/>
</dict>
</plist>"#
        )
    }

    fn orbit_zip_with_plist(plist: &str) -> Vec<u8> {
        let exe = fake_macho(b"orbit-app-bin");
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
                path: "Orbit.app/Contents/Info.plist",
                unix_mode: 0o100_644,
                data: plist.as_bytes(),
            },
            ZipFixtureEntry {
                path: if plist.contains("<string>OrbitApp</string>") {
                    "Orbit.app/Contents/MacOS/OrbitApp"
                } else {
                    "Orbit.app/Contents/MacOS/Orbit"
                },
                unix_mode: 0o100_755,
                data: &exe,
            },
            ZipFixtureEntry {
                path: "Orbit.app/Contents/Resources/Orbit.icns",
                unix_mode: 0o100_644,
                data: b"icns-orbit-icon",
            },
        ])
    }

    #[test]
    fn signs_orbit_app_bundle_with_orbit_app_commit_and_rejects_extra_orbit_keys() {
        // 1. Valid Orbit.app with OrbitAppCommit, Orbit.icns, 0 helpers, 0 entitlements succeeds.
        let valid_plist = orbit_plist(SAMPLE_VERSION, Some(SAMPLE_COMMIT), "");
        let valid_zip = orbit_zip_with_plist(&valid_plist);
        let objects = FakeObjects::with_input("sign-in-00000001", valid_zip.clone());
        let runner = FakeRunner::new();
        let params = order_json(ApprovedBundle::Orbit, Vec::new(), &valid_zip);

        let result = run(&mini_root_host(), &objects, &runner, &params)
            .expect("Orbit.app signing must succeed");
        let receipt: AppSignReceipt = serde_json::from_value(result).expect("valid receipt");
        assert_eq!(receipt.bundle, ApprovedBundle::Orbit);
        assert_eq!(receipt.bundle_id, "dev.hardimpact.orbit");
        assert_eq!(receipt.team_id, TEST_TEAM_ID);
        assert!(receipt.signed_helpers.is_empty());
        assert!(receipt.signed_cef_runtime.is_none());
        assert!(objects.out_bucket.borrow().contains_key("sign-out-0000001"));

        let renamed = orbit_zip_with_plist(
            &valid_plist.replace("<string>OrbitApp</string>", "<string>Orbit</string>"),
        );
        let params = order_json(ApprovedBundle::Orbit, vec![], &renamed);
        run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000001", renamed),
            &FakeRunner::new(),
            &params,
        )
        .expect("Orbit executable with unchanged app ID");

        // 2. Extra unexpected Orbit* plist key on Orbit.app is still rejected fail-closed.
        let extra_orbit_plist = orbit_plist(
            SAMPLE_VERSION,
            Some(SAMPLE_COMMIT),
            "\n  <key>OrbitExtraSmuggled</key><string>bad</string>",
        );
        let extra_orbit_zip = orbit_zip_with_plist(&extra_orbit_plist);
        let err = run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000001", extra_orbit_zip.clone()),
            &FakeRunner::new(),
            &order_json(ApprovedBundle::Orbit, Vec::new(), &extra_orbit_zip),
        )
        .expect_err("extra Orbit* key on Orbit.app must fail policy validation");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 3. OrbitAppCommit is still rejected on Station (its commit key is ConnServerCommit).
        let station_with_orbit_app_commit = station_plist("com.nckrtl.conn-server").replace(
            "<key>LSUIElement</key><true/>",
            &format!(
                "<key>OrbitAppCommit</key><string>{SAMPLE_COMMIT}</string>\n  <key>LSUIElement</key><true/>"
            ),
        );
        let bad_station_zip = station_zip_with_plist(&station_with_orbit_app_commit);
        let err = run(
            &mini_root_host(),
            &FakeObjects::with_input("sign-in-00000001", bad_station_zip.clone()),
            &FakeRunner::new(),
            &order_json(ApprovedBundle::Station, station_helpers(), &bad_station_zip),
        )
        .expect_err("OrbitAppCommit on Station must still fail policy validation");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
    }

    fn generic_signing_host(
        policy: policy_config::AppleSigningPolicy,
        state_dir: Option<PathBuf>,
    ) -> HostState {
        HostState {
            node: "signing-mac".to_owned(),
            is_macos: true,
            effective_uid: 0,
            console_uid: Some(501),
            primary_user: Some(SigningUser {
                name: "builder".to_owned(),
                uid: 501,
                gid: 20,
                home: PathBuf::from("/Users/builder"),
            }),
            signing_policy: Some(policy),
            state_dir,
            simulate_unprivileged_fs: true,
        }
    }

    fn parse_signing_policy_fixture(toml_text: &str) -> policy_config::AppleSigningPolicy {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(policy_config::APPLE_SIGNING_POLICY_FILE);
        fs::write(&path, toml_text).expect("write policy");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod");
        policy_config::load_apple_signing_with_security(dir.path(), false)
            .expect("load policy")
            .expect("present")
    }

    fn sample_provision_profile_xml(uuid: &str, team_id: &str, app_id_pattern: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>UUID</key>
  <string>{uuid}</string>
  <key>TeamIdentifier</key>
  <array>
    <string>{team_id}</string>
  </array>
  <key>Entitlements</key>
  <dict>
    <key>com.apple.security.app-sandbox</key>
    <true/>
    <key>com.apple.application-identifier</key>
    <string>{app_id_pattern}</string>
    <key>com.apple.security.application-groups</key>
    <array>
      <string>{team_id}.com.example.acme.shared</string>
    </array>
  </dict>
</dict>
</plist>"#
        )
    }

    #[test]
    fn generic_entitlements_synthesis_xml_escaping_and_exact_map_verification() {
        let mut expected = BTreeMap::new();
        expected.insert(
            "com.apple.security.app-sandbox".to_owned(),
            policy_config::EntitlementValue::Bool(true),
        );
        expected.insert(
            "com.example.escaped".to_owned(),
            policy_config::EntitlementValue::String("a&b<c>\"d\"'e'".to_owned()),
        );
        expected.insert(
            "com.apple.security.application-groups".to_owned(),
            policy_config::EntitlementValue::Array(vec![
                "TEAM123456.com.example.acme.a".to_owned(),
                "TEAM123456.com.example.acme.b".to_owned(),
            ]),
        );

        let xml_bytes = generic::synthesize_entitlements_plist(&expected)
            .expect("synthesize")
            .expect("non-empty xml");
        let xml = String::from_utf8(xml_bytes).expect("utf8");
        assert!(xml.contains("a&amp;b&lt;c&gt;&quot;d&quot;&apos;e&apos;"));
        generic::verify_entitlements_map(&xml, &expected).expect("exact match verifies");

        // Missing key fails closed.
        let mut missing = expected.clone();
        missing.remove("com.example.escaped");
        let missing_xml = String::from_utf8(
            generic::synthesize_entitlements_plist(&missing)
                .expect("synth")
                .expect("xml"),
        )
        .expect("utf8");
        assert!(generic::verify_entitlements_map(&missing_xml, &expected).is_err());

        // Extra key fails closed.
        let mut extra = expected.clone();
        extra.insert(
            "com.example.extra".to_owned(),
            policy_config::EntitlementValue::Bool(false),
        );
        let extra_xml = String::from_utf8(
            generic::synthesize_entitlements_plist(&extra)
                .expect("synth")
                .expect("xml"),
        )
        .expect("utf8");
        assert!(generic::verify_entitlements_map(&extra_xml, &expected).is_err());

        // Duplicate <key> in entitlements plist fails closed.
        let dup_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>com.apple.security.app-sandbox</key><true/>
  <key>com.apple.security.app-sandbox</key><false/>
</dict></plist>"#;
        assert!(generic::parse_entitlements_plist(dup_xml).is_err());

        // Forbidden entitlement refused even if constructed directly in memory.
        for forbidden in policy_config::FORBIDDEN_ENTITLEMENTS {
            let mut bad = BTreeMap::new();
            bad.insert(
                (*forbidden).to_owned(),
                policy_config::EntitlementValue::Bool(true),
            );
            assert!(generic::synthesize_entitlements_plist(&bad).is_err());
        }
    }

    #[test]
    fn plist_parser_rejects_duplicate_keys_at_nested_depths_and_extracts_extension_point() {
        let valid_appex_plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.ext</string>
  <key>CFBundleExecutable</key><string>AcmeExt</string>
  <key>NSExtension</key>
  <dict>
    <key>NSExtensionPointIdentifier</key>
    <string>com.apple.Safari.web-extension</string>
  </dict>
</dict>
</plist>"#;
        let parsed = parse_top_level_plist_values(valid_appex_plist).expect("valid appex plist");
        assert_eq!(
            parsed.ns_extension_point.as_deref(),
            Some("com.apple.Safari.web-extension")
        );

        // Duplicate key inside nested NSExtension dict fails closed.
        let dup_nested = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.ext</string>
  <key>NSExtension</key>
  <dict>
    <key>NSExtensionPointIdentifier</key><string>com.apple.Safari.web-extension</string>
    <key>NSExtensionPointIdentifier</key><string>com.apple.evil</string>
  </dict>
</dict>
</plist>"#;
        assert!(parse_top_level_plist_values(dup_nested).is_err());

        // Duplicate key inside provisioning profile CMS plist fails closed.
        let dup_profile = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>UUID</key><string>11111111-2222-3333-4444-555555555555</string>
  <key>Entitlements</key>
  <dict>
    <key>com.apple.security.app-sandbox</key><true/>
    <key>com.apple.security.app-sandbox</key><false/>
  </dict>
</dict></plist>"#;
        assert!(generic::parse_provision_profile_plist(dup_profile).is_err());
    }

    #[test]
    fn provision_profile_file_security_and_cms_verification_fail_closed() {
        let state = tempfile::tempdir().expect("state dir");
        let profiles_dir = state.path().join("profiles");
        fs::create_dir_all(&profiles_dir).expect("mkdir profiles");
        fs::set_permissions(&profiles_dir, fs::Permissions::from_mode(0o700)).expect("chmod dir");

        let uuid = "11111111-2222-3333-4444-555555555555";
        let xml = sample_provision_profile_xml(uuid, "TEAM123456", "TEAM123456.*");
        let prof_path = profiles_dir.join("acme.provisionprofile");
        fs::write(&prof_path, xml.as_bytes()).expect("write profile");
        fs::set_permissions(&prof_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

        let policy_prof = policy_config::ProvisionProfilePolicy {
            path: "profiles/acme.provisionprofile".to_owned(),
            uuid: uuid.to_owned(),
            bundle_rel_dest: "Contents/embedded.provisionprofile".to_owned(),
        };

        // 1. Valid 0600 single-link file under profiles/ succeeds.
        let raw = policy_config::read_verified_provision_profile(state.path(), &policy_prof, false)
            .expect("valid profile file");
        assert_eq!(raw, xml.as_bytes());

        // 2. Group-readable (0640) fails closed.
        fs::set_permissions(&prof_path, fs::Permissions::from_mode(0o640)).expect("chmod 0640");
        assert!(
            policy_config::read_verified_provision_profile(state.path(), &policy_prof, false)
                .is_err()
        );
        fs::set_permissions(&prof_path, fs::Permissions::from_mode(0o600)).expect("restore 0600");

        // 3. Hardlink (nlink == 2) fails closed.
        let hardlink = profiles_dir.join("hardlink.provisionprofile");
        fs::hard_link(&prof_path, &hardlink).expect("hard link");
        assert!(
            policy_config::read_verified_provision_profile(state.path(), &policy_prof, false)
                .is_err()
        );
        fs::remove_file(&hardlink).expect("remove hardlink");

        // 4. Symlink fails closed (O_NOFOLLOW).
        let link_path = profiles_dir.join("link.provisionprofile");
        symlink(&prof_path, &link_path).expect("symlink");
        let link_prof = policy_config::ProvisionProfilePolicy {
            path: "profiles/link.provisionprofile".to_owned(),
            uuid: uuid.to_owned(),
            bundle_rel_dest: "Contents/embedded.provisionprofile".to_owned(),
        };
        assert!(
            policy_config::read_verified_provision_profile(state.path(), &link_prof, false)
                .is_err()
        );

        // 5. CMS verification checks UUID, TeamIdentifier, and wildcard/exact Entitlements coverage.
        let mut ents = BTreeMap::new();
        ents.insert(
            "com.apple.security.app-sandbox".to_owned(),
            policy_config::EntitlementValue::Bool(true),
        );
        ents.insert(
            "com.apple.application-identifier".to_owned(),
            policy_config::EntitlementValue::String("TEAM123456.com.example.acme".to_owned()),
        );
        ents.insert(
            "com.apple.security.application-groups".to_owned(),
            policy_config::EntitlementValue::Array(vec![
                "TEAM123456.com.example.acme.shared".to_owned(),
            ]),
        );
        generic::verify_provision_profile_cms(&xml, &policy_prof, "TEAM123456", &ents)
            .expect("matching CMS profile verifies");

        // Wrong Team ID fails closed.
        assert!(
            generic::verify_provision_profile_cms(&xml, &policy_prof, "OTHERTEAM9", &ents).is_err()
        );

        // Wrong UUID fails closed.
        let wrong_uuid = policy_config::ProvisionProfilePolicy {
            uuid: "99999999-2222-3333-4444-555555555555".to_owned(),
            ..policy_prof.clone()
        };
        assert!(
            generic::verify_provision_profile_cms(&xml, &wrong_uuid, "TEAM123456", &ents).is_err()
        );

        // Uncovered restricted entitlement key fails closed.
        let mut extra_ents = ents.clone();
        extra_ents.insert(
            "com.apple.developer.icloud-container-identifiers".to_owned(),
            policy_config::EntitlementValue::Array(vec!["iCloud.com.example.acme".to_owned()]),
        );
        assert!(
            generic::verify_provision_profile_cms(&xml, &policy_prof, "TEAM123456", &extra_ents)
                .is_err()
        );
    }

    #[test]
    fn provision_profile_cms_allows_unprovisioned_macos_sandbox_entitlements_and_fails_closed_on_restricted_keys()
     {
        let uuid = "33333333-4444-5555-6666-777777777777";
        let policy_prof = policy_config::ProvisionProfilePolicy {
            path: "profiles/acme-direct.provisionprofile".to_owned(),
            uuid: uuid.to_owned(),
            bundle_rel_dest: "Contents/embedded.provisionprofile".to_owned(),
        };
        // Real-style macOS Direct Distribution / Developer ID provisioning profile:
        // contains restricted/provisioned keys ONLY — never carries standard App Sandbox keys
        // such as `com.apple.security.app-sandbox`, `com.apple.security.network.client`, or
        // `com.apple.security.files.user-selected.read-only`.
        let realistic_profile_xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>UUID</key>
  <string>{uuid}</string>
  <key>TeamIdentifier</key>
  <array>
    <string>TEAM123456</string>
  </array>
  <key>Entitlements</key>
  <dict>
    <key>com.apple.application-identifier</key>
    <string>TEAM123456.com.example.acme</string>
    <key>com.apple.developer.team-identifier</key>
    <string>TEAM123456</string>
    <key>com.apple.security.application-groups</key>
    <array>
      <string>TEAM123456.com.example.acme.shared</string>
    </array>
    <key>keychain-access-groups</key>
    <array>
      <string>TEAM123456.*</string>
    </array>
    <key>com.apple.developer.authentication-services.autofill-credential-provider</key>
    <true/>
  </dict>
</dict>
</plist>"#
        );

        let mut declared = BTreeMap::new();
        declared.insert(
            "com.apple.application-identifier".to_owned(),
            policy_config::EntitlementValue::String("TEAM123456.com.example.acme".to_owned()),
        );
        declared.insert(
            "com.apple.developer.team-identifier".to_owned(),
            policy_config::EntitlementValue::String("TEAM123456".to_owned()),
        );
        declared.insert(
            "com.apple.security.application-groups".to_owned(),
            policy_config::EntitlementValue::Array(vec![
                "TEAM123456.com.example.acme.shared".to_owned(),
            ]),
        );
        declared.insert(
            "keychain-access-groups".to_owned(),
            policy_config::EntitlementValue::Array(vec![
                "TEAM123456.com.example.acme.shared".to_owned(),
            ]),
        );
        declared.insert(
            "com.apple.developer.authentication-services.autofill-credential-provider".to_owned(),
            policy_config::EntitlementValue::Bool(true),
        );
        declared.insert(
            "com.apple.security.app-sandbox".to_owned(),
            policy_config::EntitlementValue::Bool(true),
        );
        declared.insert(
            "com.apple.security.network.client".to_owned(),
            policy_config::EntitlementValue::Bool(true),
        );
        declared.insert(
            "com.apple.security.files.user-selected.read-only".to_owned(),
            policy_config::EntitlementValue::Bool(true),
        );
        declared.insert(
            "com.apple.security.cs.allow-jit".to_owned(),
            policy_config::EntitlementValue::Bool(true),
        );

        generic::verify_provision_profile_cms(
            &realistic_profile_xml,
            &policy_prof,
            "TEAM123456",
            &declared,
        )
        .expect("real-style profile without non-restricted sandbox keys must pass");

        // Post-sign exact verification STILL requires every declared key (including sandbox keys).
        let signed_xml_bytes = generic::synthesize_entitlements_plist(&declared)
            .expect("synthesize")
            .expect("non-empty");
        let signed_xml = String::from_utf8(signed_xml_bytes).expect("utf8");
        generic::verify_entitlements_map(&signed_xml, &declared)
            .expect("exact post-sign entitlements match");

        let mut missing_sandbox = declared.clone();
        missing_sandbox.remove("com.apple.security.app-sandbox");
        let missing_xml_bytes = generic::synthesize_entitlements_plist(&missing_sandbox)
            .expect("synthesize")
            .expect("non-empty");
        let missing_xml = String::from_utf8(missing_xml_bytes).expect("utf8");
        assert!(
            generic::verify_entitlements_map(&missing_xml, &declared).is_err(),
            "post-sign verification must fail if declared sandbox key is missing"
        );

        // Unprovisioned restricted key fails closed.
        let mut unprovisioned_restricted = declared.clone();
        unprovisioned_restricted.insert(
            "com.apple.developer.icloud-container-identifiers".to_owned(),
            policy_config::EntitlementValue::Array(vec!["iCloud.com.example.acme".to_owned()]),
        );
        assert!(
            generic::verify_provision_profile_cms(
                &realistic_profile_xml,
                &policy_prof,
                "TEAM123456",
                &unprovisioned_restricted,
            )
            .is_err(),
            "unprovisioned restricted entitlement must fail closed"
        );

        // Unknown / custom entitlement key fails closed.
        let mut unknown_key = declared.clone();
        unknown_key.insert(
            "com.example.acme.unprovisioned".to_owned(),
            policy_config::EntitlementValue::Bool(true),
        );
        assert!(
            generic::verify_provision_profile_cms(
                &realistic_profile_xml,
                &policy_prof,
                "TEAM123456",
                &unknown_key,
            )
            .is_err(),
            "unknown entitlement key must fail closed"
        );

        // Mismatched application-groups fails closed.
        let mut bad_group = declared.clone();
        bad_group.insert(
            "com.apple.security.application-groups".to_owned(),
            policy_config::EntitlementValue::Array(vec![
                "TEAM123456.com.example.acme.other".to_owned(),
            ]),
        );
        assert!(
            generic::verify_provision_profile_cms(
                &realistic_profile_xml,
                &policy_prof,
                "TEAM123456",
                &bad_group,
            )
            .is_err(),
            "mismatched application-groups must fail closed"
        );

        // Forbidden entitlements are never treated as unprovisioned.
        for forbidden in policy_config::FORBIDDEN_ENTITLEMENTS {
            assert!(
                !generic::is_unprovisioned_macos_entitlement(forbidden),
                "forbidden entitlement {forbidden} must never be allowlisted as unprovisioned"
            );
        }
    }

    #[test]
    fn generic_policy_signs_custom_bundle_with_appex_profile_resources_js_symlinks_and_binary() {
        let state = tempfile::tempdir().expect("state dir");
        let profiles_dir = state.path().join("profiles");
        fs::create_dir_all(&profiles_dir).expect("mkdir profiles");
        fs::set_permissions(&profiles_dir, fs::Permissions::from_mode(0o700)).expect("chmod dir");
        let uuid = "11111111-2222-3333-4444-555555555555";
        let prof_xml =
            sample_provision_profile_xml(uuid, TEST_TEAM_ID, &format!("{TEST_TEAM_ID}.*"));
        let prof_file = profiles_dir.join("acme.provisionprofile");
        fs::write(&prof_file, prof_xml.as_bytes()).expect("write profile");
        fs::set_permissions(&prof_file, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

        let policy_toml = format!(
            r#"
schema = 1
[identity]
team_id = "{TEST_TEAM_ID}"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_resource_bundles = ["Contents/Resources/AcmeResources.bundle"]
allowed_safari_js = ["content.js"]
helper_layouts = [["acme-ext"]]

[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"

[bundles.entitlements]
"com.apple.security.app-sandbox" = true
"com.apple.application-identifier" = "{TEST_TEAM_ID}.com.example.acme"
"com.apple.security.application-groups" = ["{TEST_TEAM_ID}.com.example.acme.shared"]

[bundles.provision_profile]
path = "profiles/acme.provisionprofile"
uuid = "{uuid}"

[[bundles.helpers]]
id = "acme-ext"
kind = "appex"
bundle_path = "Contents/PlugIns/AcmeExt.appex"
executable_rel_path = "Contents/PlugIns/AcmeExt.appex/Contents/MacOS/AcmeExt"
identifier = "com.example.acme.ext"
extension_point = "com.apple.Safari.web-extension"
allow_relative_resource_symlinks = true

[bundles.helpers.entitlements]
"com.apple.security.app-sandbox" = true

[[binaries]]
id = "acme-cli"
binary_name = "acme-cli"
identifiers = ["com.example.acme.cli"]
"#
        );
        let policy = parse_signing_policy_fixture(&policy_toml);
        let host = generic_signing_host(policy, Some(state.path().to_path_buf()));

        let app_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleExecutable</key><string>acme-app</string>
  <key>CFBundleIconFile</key><string>AcmeIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{SAMPLE_VERSION}</string>
  <key>AcmeSourceCommit</key><string>{SAMPLE_COMMIT}</string>
</dict></plist>"#
        );
        let ext_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.ext</string>
  <key>CFBundleExecutable</key><string>AcmeExt</string>
  <key>CFBundlePackageType</key><string>XPC!</string>
  <key>CFBundleShortVersionString</key><string>{SAMPLE_VERSION}</string>
  <key>NSExtension</key><dict>
    <key>NSExtensionPointIdentifier</key><string>com.apple.Safari.web-extension</string>
  </dict>
</dict></plist>"#
        );
        let main_exe = fake_macho(b"acme-main-bin");
        let ext_exe = fake_macho(b"acme-ext-bin");

        let build_acme_zip = |extra_entries: &[ZipFixtureEntry<'_>]| {
            let mut entries = vec![
                ZipFixtureEntry {
                    path: "Acme.app/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/MacOS/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/Resources/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/Resources/AcmeResources.bundle/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/AcmeExt.appex/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/MacOS/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/Resources/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/Info.plist",
                    unix_mode: 0o100_644,
                    data: app_plist.as_bytes(),
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/MacOS/acme-app",
                    unix_mode: 0o100_755,
                    data: &main_exe,
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/Resources/AcmeIcon.icns",
                    unix_mode: 0o100_644,
                    data: b"icns-acme",
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/Resources/AcmeResources.bundle/data.txt",
                    unix_mode: 0o100_644,
                    data: b"hello",
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/Info.plist",
                    unix_mode: 0o100_644,
                    data: ext_plist.as_bytes(),
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/MacOS/AcmeExt",
                    unix_mode: 0o100_755,
                    data: &ext_exe,
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/Resources/content.js",
                    unix_mode: 0o100_644,
                    data: b"console.log(1);",
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/Resources/config.txt",
                    unix_mode: 0o100_644,
                    data: b"cfg=1",
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/MacOS/config.txt",
                    unix_mode: 0o120_777,
                    data: b"../Resources/config.txt",
                },
            ];
            entries.extend_from_slice(extra_entries);
            build_zip(&entries)
        };

        let make_acme_order = |target_id: &str, zip_bytes: &[u8]| {
            serde_json::json!({
                "bundle": target_id,
                "helpers": ["acme-ext"],
                "expected_bundle_id": "com.example.acme",
                "release_version": SAMPLE_VERSION,
                "source_commit": SAMPLE_COMMIT,
                "input": {
                    "object": "sign-in-00000001",
                    "sha256": sha256_bytes(zip_bytes),
                    "bytes": zip_bytes.len(),
                },
                "output_object": "sign-out-0000001",
            })
        };

        // 1. Valid generic `acme-app` bundle signs inside-out with profile, entitlements, resource bundle, Safari JS, and bounded symlink.
        let valid_zip = build_acme_zip(&[]);
        let objects = FakeObjects::with_input("sign-in-00000001", valid_zip.clone());
        let runner = FakeRunner::new();
        let res = run(
            &host,
            &objects,
            &runner,
            &make_acme_order("acme-app", &valid_zip),
        )
        .expect("custom acme-app signing succeeds");
        let receipt: AppSignReceipt = serde_json::from_value(res).expect("valid receipt");
        assert_eq!(receipt.bundle.as_str(), "acme-app");
        assert_eq!(receipt.bundle_id, "com.example.acme");
        assert_eq!(receipt.signed_helpers.len(), 1);
        assert_eq!(receipt.signed_helpers[0].as_str(), "acme-ext");

        // 2. Unknown bundle target absent from apple-signing.toml and built-ins fails closed.
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", valid_zip.clone()),
            &FakeRunner::new(),
            &make_acme_order("unknown-app", &valid_zip),
        )
        .expect_err("unknown bundle target must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 3. Mach-O inside `allowed_resource_bundles` fails closed.
        let rogue_macho = fake_macho(b"smuggled");
        let macho_in_res_zip = build_acme_zip(&[ZipFixtureEntry {
            path: "Acme.app/Contents/Resources/AcmeResources.bundle/evil.bin",
            unix_mode: 0o100_644,
            data: &rogue_macho,
        }]);
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", macho_in_res_zip.clone()),
            &FakeRunner::new(),
            &make_acme_order("acme-app", &macho_in_res_zip),
        )
        .expect_err("Mach-O inside resource bundle must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 4. Undeclared Safari .js file fails closed.
        let rogue_js_zip = build_acme_zip(&[ZipFixtureEntry {
            path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/Resources/injected.js",
            unix_mode: 0o100_644,
            data: b"alert(1);",
        }]);
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", rogue_js_zip.clone()),
            &FakeRunner::new(),
            &make_acme_order("acme-app", &rogue_js_zip),
        )
        .expect_err("undeclared Safari .js must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 5. Escaping symlink inside opted-in appex fails closed.
        let escape_symlink_zip = build_acme_zip(&[ZipFixtureEntry {
            path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/MacOS/escape",
            unix_mode: 0o120_777,
            data: b"../../../../etc/passwd",
        }]);
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", escape_symlink_zip.clone()),
            &FakeRunner::new(),
            &make_acme_order("acme-app", &escape_symlink_zip),
        )
        .expect_err("escaping symlink must fail closed");
        assert_eq!(err.code(), error_code::ARCHIVE_INVALID);

        // 6. Embedded .provisionprofile carried in unsigned input ZIP is refused fail-closed.
        let smuggled_profile_zip = build_acme_zip(&[ZipFixtureEntry {
            path: "Acme.app/Contents/embedded.provisionprofile",
            unix_mode: 0o100_644,
            data: b"attacker-profile",
        }]);
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", smuggled_profile_zip.clone()),
            &FakeRunner::new(),
            &make_acme_order("acme-app", &smuggled_profile_zip),
        )
        .expect_err("unsigned input carrying embedded.provisionprofile must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // 7. Custom standalone binary target `acme-cli` signs cleanly, while unknown binary fails closed.
        let cli_bin = fake_macho(b"acme-cli-bin");
        let cli_tar = build_ustar_gz("acme-cli", &cli_bin, 0o755);
        let cli_order = serde_json::json!({
            "binary": "acme-cli",
            "expected_identifier": "com.example.acme.cli",
            "source_commit": SAMPLE_COMMIT,
            "input": {
                "object": "sign-in-00000001",
                "sha256": sha256_bytes(&cli_tar),
                "bytes": cli_tar.len(),
            },
            "output_object": "sign-out-0000001",
        });
        let cli_res = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", cli_tar.clone()),
            &FakeRunner::new(),
            &cli_order,
        )
        .expect("custom acme-cli binary signing succeeds");
        let cli_receipt: BinarySignReceipt =
            serde_json::from_value(cli_res).expect("binary receipt");
        assert_eq!(cli_receipt.binary.as_str(), "acme-cli");
        assert_eq!(cli_receipt.binary_name, "acme-cli");
        assert_eq!(cli_receipt.identifier, "com.example.acme.cli");

        let unknown_bin_order = serde_json::json!({
            "binary": "unknown-cli",
            "expected_identifier": "com.example.unknown.cli",
            "source_commit": SAMPLE_COMMIT,
            "input": {
                "object": "sign-in-00000001",
                "sha256": sha256_bytes(&cli_tar),
                "bytes": cli_tar.len(),
            },
            "output_object": "sign-out-0000001",
        });
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", cli_tar),
            &FakeRunner::new(),
            &unknown_bin_order,
        )
        .expect_err("unknown binary target must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
    }

    #[test]
    fn security_regressions_profile_index_wildcards_apfs_case_modes_and_pre_plutil_plist_checks() {
        // --- Regression 2a: bare "*" wildcard never matches arbitrary strings / foreign Team IDs ---
        let uuid = "11111111-2222-3333-4444-555555555555";
        let bare_wildcard_xml = sample_provision_profile_xml(uuid, TEST_TEAM_ID, "*");
        let prof_policy = policy_config::ProvisionProfilePolicy {
            path: "profiles/acme.provisionprofile".to_owned(),
            uuid: uuid.to_owned(),
            bundle_rel_dest: "Contents/embedded.provisionprofile".to_owned(),
        };
        let mut ents = BTreeMap::new();
        ents.insert(
            "com.apple.application-identifier".to_owned(),
            policy_config::EntitlementValue::String(format!("{TEST_TEAM_ID}.com.example.acme")),
        );
        assert!(
            generic::verify_provision_profile_cms(
                &bare_wildcard_xml,
                &prof_policy,
                TEST_TEAM_ID,
                &ents
            )
            .is_err(),
            "bare '*' wildcard in provisioning profile must never match arbitrary identifiers"
        );

        // --- Regression 2b: profile file mode must be exact 0400 or 0600 (reject 0500 / 0700) ---
        let state = tempfile::tempdir().expect("state dir");
        let profiles_dir = state.path().join("profiles");
        fs::create_dir_all(&profiles_dir).expect("mkdir profiles");
        fs::set_permissions(&profiles_dir, fs::Permissions::from_mode(0o700)).expect("chmod dir");
        let ext_uuid = "22222222-3333-4444-5555-666666666666";
        let ext_prof_xml = sample_provision_profile_xml(
            ext_uuid,
            TEST_TEAM_ID,
            &format!("{TEST_TEAM_ID}.com.example.acme.*"),
        );
        let ext_prof_path = profiles_dir.join("acme-ext.provisionprofile");
        fs::write(&ext_prof_path, ext_prof_xml.as_bytes()).expect("write ext profile");
        let ext_prof_policy = policy_config::ProvisionProfilePolicy {
            path: "profiles/acme-ext.provisionprofile".to_owned(),
            uuid: ext_uuid.to_owned(),
            bundle_rel_dest: "Contents/PlugIns/AcmeExt.appex/Contents/embedded.provisionprofile"
                .to_owned(),
        };
        for bad_mode in [0o700, 0o500] {
            fs::set_permissions(&ext_prof_path, fs::Permissions::from_mode(bad_mode))
                .expect("chmod bad mode");
            assert!(
                policy_config::read_verified_provision_profile(
                    state.path(),
                    &ext_prof_policy,
                    false
                )
                .is_err(),
                "executable profile mode {bad_mode:04o} must be rejected"
            );
        }
        for ok_mode in [0o400, 0o600] {
            fs::set_permissions(&ext_prof_path, fs::Permissions::from_mode(ok_mode))
                .expect("chmod ok mode");
            policy_config::read_verified_provision_profile(state.path(), &ext_prof_policy, false)
                .expect("0400 and 0600 profile modes must be accepted");
        }

        // --- Regression 3a: <key> inside <array> and non-string/nested <array> in Entitlements ---
        let key_in_array_info = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>BadArray</key><array><key>smuggled</key><string>v</string></array>
</dict></plist>"#;
        assert!(parse_top_level_plist_values(key_in_array_info).is_err());

        let key_in_array_profile = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>UUID</key><string>11111111-2222-3333-4444-555555555555</string>
  <key>TeamIdentifier</key><array><key>smuggled</key><string>TEAMID1234</string></array>
</dict></plist>"#;
        assert!(generic::parse_provision_profile_plist(key_in_array_profile).is_err());

        let nested_array_ent_profile = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>UUID</key><string>11111111-2222-3333-4444-555555555555</string>
  <key>Entitlements</key><dict>
    <key>com.apple.security.application-groups</key><array><array><string>x</string></array></array>
  </dict>
</dict></plist>"#;
        assert!(generic::parse_provision_profile_plist(nested_array_ent_profile).is_err());

        let bool_in_ent_array_profile = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>UUID</key><string>11111111-2222-3333-4444-555555555555</string>
  <key>Entitlements</key><dict>
    <key>com.apple.security.application-groups</key><array><true/></array>
  </dict>
</dict></plist>"#;
        assert!(generic::parse_provision_profile_plist(bool_in_ent_array_profile).is_err());

        // --- Regression 1 + 2c + 3b: non-profiled Dylib precedes profiled Appex in helper_layouts ---
        let policy_toml = format!(
            r#"
schema = 1
[identity]
team_id = "{TEST_TEAM_ID}"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
allowed_resource_bundles = ["Contents/Resources/AcmeResources.bundle"]
helper_layouts = [["acme-dylib", "acme-ext"]]

[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"

[[bundles.helpers]]
id = "acme-dylib"
kind = "dylib"
executable_rel_path = "Contents/Frameworks/libacme.dylib"
identifier = "com.example.acme.libacme"

[[bundles.helpers]]
id = "acme-ext"
kind = "appex"
bundle_path = "Contents/PlugIns/AcmeExt.appex"
executable_rel_path = "Contents/PlugIns/AcmeExt.appex/Contents/MacOS/AcmeExt"
identifier = "com.example.acme.ext"
extension_point = "com.apple.Safari.web-extension"

[bundles.helpers.entitlements]
"com.apple.security.app-sandbox" = true
"com.apple.application-identifier" = "{TEST_TEAM_ID}.com.example.acme.ext"

[bundles.helpers.provision_profile]
path = "profiles/acme-ext.provisionprofile"
uuid = "{ext_uuid}"
bundle_rel_dest = "Contents/PlugIns/AcmeExt.appex/Contents/embedded.provisionprofile"
"#
        );
        let policy = parse_signing_policy_fixture(&policy_toml);
        let host = generic_signing_host(policy, Some(state.path().to_path_buf()));

        let valid_app_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleExecutable</key><string>acme-app</string>
  <key>CFBundleIconFile</key><string>AcmeIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{SAMPLE_VERSION}</string>
  <key>AcmeSourceCommit</key><string>{SAMPLE_COMMIT}</string>
</dict></plist>"#
        );
        let valid_ext_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme.ext</string>
  <key>CFBundleExecutable</key><string>AcmeExt</string>
  <key>CFBundlePackageType</key><string>XPC!</string>
  <key>CFBundleShortVersionString</key><string>{SAMPLE_VERSION}</string>
  <key>NSExtension</key><dict>
    <key>NSExtensionPointIdentifier</key><string>com.apple.Safari.web-extension</string>
  </dict>
</dict></plist>"#
        );
        let main_exe = fake_macho(b"acme-main-bin");
        let dylib_bin = fake_dylib(b"acme-dylib-bin");
        let ext_exe = fake_macho(b"acme-ext-bin");

        let build_fixture =
            |app_plist_xml: &str, ext_plist_xml: &str, extra: &[ZipFixtureEntry<'_>]| {
                let mut entries = vec![
                    ZipFixtureEntry {
                        path: "Acme.app/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/MacOS/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Frameworks/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Resources/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Resources/AcmeResources.bundle/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/PlugIns/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/PlugIns/AcmeExt.appex/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/MacOS/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Info.plist",
                        unix_mode: 0o100_644,
                        data: app_plist_xml.as_bytes(),
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/MacOS/acme-app",
                        unix_mode: 0o100_755,
                        data: &main_exe,
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Frameworks/libacme.dylib",
                        unix_mode: 0o100_644,
                        data: &dylib_bin,
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Resources/AcmeIcon.icns",
                        unix_mode: 0o100_644,
                        data: b"icns-acme",
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Resources/AcmeResources.bundle/info.txt",
                        unix_mode: 0o100_644,
                        data: b"ok",
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/Info.plist",
                        unix_mode: 0o100_644,
                        data: ext_plist_xml.as_bytes(),
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/PlugIns/AcmeExt.appex/Contents/MacOS/AcmeExt",
                        unix_mode: 0o100_755,
                        data: &ext_exe,
                    },
                ];
                entries.extend_from_slice(extra);
                build_zip(&entries)
            };

        let make_order = |zip_bytes: &[u8]| {
            serde_json::json!({
                "bundle": "acme-app",
                "helpers": ["acme-dylib", "acme-ext"],
                "expected_bundle_id": "com.example.acme",
                "release_version": SAMPLE_VERSION,
                "source_commit": SAMPLE_COMMIT,
                "input": {
                    "object": "sign-in-00000001",
                    "sha256": sha256_bytes(zip_bytes),
                    "bytes": zip_bytes.len(),
                },
                "output_object": "sign-out-0000001",
            })
        };

        // Regression 1: non-profiled Dylib (idx=0) precedes profiled Appex (idx=1) -> succeeds!
        let valid_zip = build_fixture(&valid_app_plist, &valid_ext_plist, &[]);
        let objects = FakeObjects::with_input("sign-in-00000001", valid_zip.clone());
        let runner = FakeRunner::new();
        let res = run(&host, &objects, &runner, &make_order(&valid_zip)).expect(
            "non-profiled helper preceding profiled helper must install exact staged profile",
        );
        let receipt: AppSignReceipt = serde_json::from_value(res).expect("valid receipt");
        assert_eq!(receipt.signed_helpers.len(), 2);

        // Regression 2c: .mobileprovision in unsigned input ZIP is rejected fail-closed.
        let mobileprov_zip = build_fixture(
            &valid_app_plist,
            &valid_ext_plist,
            &[ZipFixtureEntry {
                path: "Acme.app/Contents/embedded.mobileprovision",
                unix_mode: 0o100_644,
                data: b"smuggled-mobileprovision",
            }],
        );
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", mobileprov_zip.clone()),
            &FakeRunner::new(),
            &make_order(&mobileprov_zip),
        )
        .expect_err(".mobileprovision in unsigned ZIP must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // Regression 2d: lowercase `_codesignature` in unsigned input ZIP is rejected fail-closed.
        let lower_codesig_zip = build_fixture(
            &valid_app_plist,
            &valid_ext_plist,
            &[
                ZipFixtureEntry {
                    path: "Acme.app/Contents/_codesignature/",
                    unix_mode: 0o040_755,
                    data: &[],
                },
                ZipFixtureEntry {
                    path: "Acme.app/Contents/_codesignature/CodeResources",
                    unix_mode: 0o100_644,
                    data: b"fake",
                },
            ],
        );
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", lower_codesig_zip.clone()),
            &FakeRunner::new(),
            &make_order(&lower_codesig_zip),
        )
        .expect_err("lowercase _codesignature in unsigned ZIP must fail closed");
        assert_eq!(err.code(), error_code::ARCHIVE_INVALID);

        // Regression 2e: mixed-case path under allowed resource bundle carrying Mach-O is rejected.
        let rogue_macho = fake_macho(b"mixed-case-macho");
        let mixed_case_rb_zip = build_fixture(
            &valid_app_plist,
            &valid_ext_plist,
            &[ZipFixtureEntry {
                path: "Acme.app/Contents/Resources/acmeresources.bundle/evil.bin",
                unix_mode: 0o100_644,
                data: &rogue_macho,
            }],
        );
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", mixed_case_rb_zip.clone()),
            &FakeRunner::new(),
            &make_order(&mixed_case_rb_zip),
        )
        .expect_err("mixed-case resource bundle Mach-O must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);

        // Regression 3b: duplicate <key> in outer XML Info.plist fails BEFORE `plutil` runs.
        let dup_outer_plist = valid_app_plist.replace(
            "<key>CFBundleIdentifier</key><string>com.example.acme</string>",
            "<key>CFBundleIdentifier</key><string>com.example.evil</string>\n  <key>CFBundleIdentifier</key><string>com.example.acme</string>",
        );
        let dup_outer_zip = build_fixture(&dup_outer_plist, &valid_ext_plist, &[]);
        let dup_outer_runner = FakeRunner::new();
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", dup_outer_zip.clone()),
            &dup_outer_runner,
            &make_order(&dup_outer_zip),
        )
        .expect_err("duplicate <key> in outer XML Info.plist must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert!(
            dup_outer_runner
                .calls
                .borrow()
                .iter()
                .all(|argv| !argv.iter().any(|a| a == PLUTIL_PATH)),
            "duplicate <key> outer Info.plist must be rejected BEFORE plutil is invoked"
        );

        // Regression 3c: duplicate <key> in nested helper XML Info.plist fails BEFORE helper `plutil` runs.
        let dup_ext_plist = valid_ext_plist.replace(
            "<key>CFBundleIdentifier</key><string>com.example.acme.ext</string>",
            "<key>CFBundleIdentifier</key><string>com.example.evil</string>\n  <key>CFBundleIdentifier</key><string>com.example.acme.ext</string>",
        );
        let dup_ext_zip = build_fixture(&valid_app_plist, &dup_ext_plist, &[]);
        let dup_ext_runner = FakeRunner::new();
        let err = run(
            &host,
            &FakeObjects::with_input("sign-in-00000001", dup_ext_zip.clone()),
            &dup_ext_runner,
            &make_order(&dup_ext_zip),
        )
        .expect_err("duplicate <key> in nested helper XML Info.plist must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert_eq!(
            dup_ext_runner
                .calls
                .borrow()
                .iter()
                .filter(|argv| argv.iter().any(|a| a == PLUTIL_PATH))
                .count(),
            1,
            "only outer valid Info.plist may invoke plutil; duplicate helper Info.plist must fail BEFORE plutil"
        );
    }

    #[test]
    fn same_executable_for_supports_arm64_dylib_and_enforces_filetype() {
        // 1. Ad-hoc linker-signed MH_DYLIB baseline re-signed across a 16 KiB __LINKEDIT.vmsize
        // page boundary passes when ExpectedMachoFileType::Dylib is expected.
        let linker_dylib =
            build_arm64_macho_with_type(ExpectedMachoFileType::Dylib, b"acme-dylib", b"adhoc", 0);
        let linker_dylib_stripped = strip_arm64_macho(&linker_dylib);
        let signed_dylib_page_bump = resign_arm64_macho(&linker_dylib, &vec![0x42u8; PAGE + 64]);
        let signed_dylib_stripped = strip_arm64_macho(&signed_dylib_page_bump);
        assert_ne!(
            linker_dylib_stripped, signed_dylib_stripped,
            "fixture must cross a 16 KiB __LINKEDIT.vmsize page boundary"
        );
        assert!(
            same_executable_for(
                ExecutablePair {
                    original: &linker_dylib,
                    stripped: &linker_dylib_stripped,
                },
                ExecutablePair {
                    original: &signed_dylib_page_bump,
                    stripped: &signed_dylib_stripped,
                },
                ExpectedMachoFileType::Dylib,
            ),
            "ad-hoc linker-signed MH_DYLIB with __LINKEDIT page rounding must pass"
        );

        // 2. Stripped-unsigned MH_DYLIB baseline (unsigned.original == unsigned.stripped) re-signed
        // cleanly, both within one page and across a 16 KiB __LINKEDIT.vmsize page boundary.
        let unsigned_dylib = linker_dylib_stripped.clone();
        let signed_from_unsigned_small = resign_arm64_macho(&unsigned_dylib, b"dev-id-sig");
        let signed_from_unsigned_large =
            resign_arm64_macho(&unsigned_dylib, &vec![0x55u8; PAGE + 128]);
        for (label, signed) in [
            ("same-page", signed_from_unsigned_small),
            ("page-boundary-bump", signed_from_unsigned_large),
        ] {
            let stripped = strip_arm64_macho(&signed);
            assert!(
                same_executable_for(
                    ExecutablePair {
                        original: &unsigned_dylib,
                        stripped: &unsigned_dylib,
                    },
                    ExecutablePair {
                        original: &signed,
                        stripped: &stripped,
                    },
                    ExpectedMachoFileType::Dylib,
                ),
                "stripped-unsigned MH_DYLIB ({label}) must pass"
            );
        }

        // 3. MH_DYLIB is rejected when MH_EXECUTE is expected.
        assert!(
            !same_executable_for(
                ExecutablePair {
                    original: &linker_dylib,
                    stripped: &linker_dylib_stripped,
                },
                ExecutablePair {
                    original: &signed_dylib_page_bump,
                    stripped: &signed_dylib_stripped,
                },
                ExpectedMachoFileType::Execute,
            ),
            "MH_DYLIB must be rejected when MH_EXECUTE is expected"
        );

        // 4. MH_EXECUTE is rejected when MH_DYLIB is expected.
        let linker_exe = build_arm64_macho(b"acme-exec", b"adhoc", 0);
        let signed_exe = resign_arm64_macho(&linker_exe, b"dev-id-sig");
        assert!(
            !same_executable_for(
                ExecutablePair {
                    original: &linker_exe,
                    stripped: &strip_arm64_macho(&linker_exe),
                },
                ExecutablePair {
                    original: &signed_exe,
                    stripped: &strip_arm64_macho(&signed_exe),
                },
                ExpectedMachoFileType::Dylib,
            ),
            "MH_EXECUTE must be rejected when MH_DYLIB is expected"
        );

        // 5. Byte tampering outside LC_CODE_SIGNATURE on an MH_DYLIB is rejected.
        let mut tampered_dylib = signed_dylib_page_bump.clone();
        tampered_dylib[256] ^= 0x01;
        assert!(
            !same_executable_for(
                ExecutablePair {
                    original: &linker_dylib,
                    stripped: &linker_dylib_stripped,
                },
                ExecutablePair {
                    original: &tampered_dylib,
                    stripped: &strip_arm64_macho(&tampered_dylib),
                },
                ExpectedMachoFileType::Dylib,
            ),
            "MH_DYLIB with a flipped __TEXT byte must be rejected"
        );

        // 6. Forged non-zero trailing SuperBlob padding on an MH_DYLIB is rejected.
        let padded_dylib =
            build_arm64_macho_with_type(ExpectedMachoFileType::Dylib, b"acme-dylib", b"adhoc", 32);
        let mut forged_pad_dylib = build_arm64_macho_with_type(
            ExpectedMachoFileType::Dylib,
            b"acme-dylib",
            &vec![0x77u8; PAGE],
            32,
        );
        let last = forged_pad_dylib.len() - 1;
        forged_pad_dylib[last] = 0xAA;
        assert!(
            !same_executable_for(
                ExecutablePair {
                    original: &padded_dylib,
                    stripped: &strip_arm64_macho(&padded_dylib),
                },
                ExecutablePair {
                    original: &forged_pad_dylib,
                    stripped: &strip_arm64_macho(&forged_pad_dylib),
                },
                ExpectedMachoFileType::Dylib,
            ),
            "MH_DYLIB with forged trailing SuperBlob padding must be rejected"
        );
    }

    #[test]
    fn generic_policy_signs_dylib_helper_and_rejects_macho_filetype_mismatch() {
        let policy_toml = format!(
            r#"
schema = 1
[identity]
team_id = "{TEST_TEAM_ID}"
certificate_class = "Developer ID Application"

[[bundles]]
id = "acme-app"
icon_name = "AcmeIcon"
commit_plist_key = "AcmeSourceCommit"
helper_layouts = [["acme-dylib", "acme-helper"]]

[[bundles.identities]]
bundle_names = ["Acme.app"]
bundle_id = "com.example.acme"
executable = "acme-app"

[[bundles.helpers]]
id = "acme-dylib"
kind = "dylib"
executable_rel_path = "Contents/Frameworks/libacme.dylib"
identifier = "com.example.acme.libacme"

[[bundles.helpers]]
id = "acme-helper"
kind = "macho"
executable_rel_path = "Contents/MacOS/acme-helper"
identifier = "com.example.acme.helper"
"#
        );
        let policy = parse_signing_policy_fixture(&policy_toml);
        let host = generic_signing_host(policy, None);

        let app_plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.example.acme</string>
  <key>CFBundleExecutable</key><string>acme-app</string>
  <key>CFBundleIconFile</key><string>AcmeIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{SAMPLE_VERSION}</string>
  <key>AcmeSourceCommit</key><string>{SAMPLE_COMMIT}</string>
</dict></plist>"#
        );

        let build_fixture =
            |main_bytes: &[u8], dylib_bytes: &[u8], dylib_mode: u32, helper_bytes: &[u8]| {
                build_zip(&[
                    ZipFixtureEntry {
                        path: "Acme.app/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/MacOS/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Frameworks/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Resources/",
                        unix_mode: 0o040_755,
                        data: &[],
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Info.plist",
                        unix_mode: 0o100_644,
                        data: app_plist.as_bytes(),
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Resources/AcmeIcon.icns",
                        unix_mode: 0o100_644,
                        data: b"icns-acme",
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/MacOS/acme-app",
                        unix_mode: 0o100_755,
                        data: main_bytes,
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/Frameworks/libacme.dylib",
                        unix_mode: dylib_mode,
                        data: dylib_bytes,
                    },
                    ZipFixtureEntry {
                        path: "Acme.app/Contents/MacOS/acme-helper",
                        unix_mode: 0o100_755,
                        data: helper_bytes,
                    },
                ])
            };

        let make_order = |zip_bytes: &[u8]| {
            serde_json::json!({
                "bundle": "acme-app",
                "helpers": ["acme-dylib", "acme-helper"],
                "expected_bundle_id": "com.example.acme",
                "release_version": SAMPLE_VERSION,
                "source_commit": SAMPLE_COMMIT,
                "input": {
                    "object": "sign-in-00000001",
                    "sha256": sha256_bytes(zip_bytes),
                    "bytes": zip_bytes.len(),
                },
                "output_object": "sign-out-0000001",
            })
        };

        let main_exe = fake_macho(b"acme-main");
        let helper_exe = fake_macho(b"acme-helper");
        let linker_dylib = fake_dylib(b"acme-dylib");
        let unsigned_dylib = strip_arm64_macho(&linker_dylib);

        // 1. Positive end-to-end signing + verification with both ad-hoc linker-signed (0o644) and
        // stripped-unsigned (0o755) MH_DYLIB helpers.
        for (label, dylib_bytes, mode) in [
            ("linker-signed 0o644", linker_dylib.as_slice(), 0o100_644),
            (
                "stripped-unsigned 0o755",
                unsigned_dylib.as_slice(),
                0o100_755,
            ),
        ] {
            let valid_zip = build_fixture(&main_exe, dylib_bytes, mode, &helper_exe);
            let objects = FakeObjects::with_input("sign-in-00000001", valid_zip.clone());
            let runner = FakeRunner::new();
            let res = run(&host, &objects, &runner, &make_order(&valid_zip))
                .unwrap_or_else(|e| panic!("valid MH_DYLIB fixture ({label}) must sign: {e}"));
            let receipt: AppSignReceipt = serde_json::from_value(res).expect("valid receipt");
            assert_eq!(receipt.signed_helpers.len(), 2);
            assert!(
                objects.out_bucket.borrow().contains_key("sign-out-0000001"),
                "signed archive must be uploaded ({label})"
            );
        }

        // 2. Negative: MH_EXECUTE placed in a `kind = "dylib"` slot fails closed before codesign.
        let wrong_dylib_zip = build_fixture(&main_exe, &helper_exe, 0o100_644, &helper_exe);
        let objects = FakeObjects::with_input("sign-in-00000001", wrong_dylib_zip.clone());
        let runner = FakeRunner::new();
        let err = run(&host, &objects, &runner, &make_order(&wrong_dylib_zip))
            .expect_err("MH_EXECUTE in kind=\"dylib\" slot must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert!(runner.signed_order.borrow().is_empty());
        assert!(objects.out_bucket.borrow().is_empty());

        // 3. Negative: MH_DYLIB placed in the main executable (`MH_EXECUTE`) slot fails closed.
        let dylib_as_main_zip = build_fixture(&linker_dylib, &linker_dylib, 0o100_644, &helper_exe);
        let objects = FakeObjects::with_input("sign-in-00000001", dylib_as_main_zip.clone());
        let runner = FakeRunner::new();
        let err = run(&host, &objects, &runner, &make_order(&dylib_as_main_zip))
            .expect_err("MH_DYLIB in main executable slot must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert!(runner.signed_order.borrow().is_empty());
        assert!(objects.out_bucket.borrow().is_empty());

        // 4. Negative: MH_DYLIB placed in a `kind = "macho"` (`MH_EXECUTE`) helper slot fails closed.
        let dylib_as_helper_zip = build_fixture(&main_exe, &linker_dylib, 0o100_644, &linker_dylib);
        let objects = FakeObjects::with_input("sign-in-00000001", dylib_as_helper_zip.clone());
        let runner = FakeRunner::new();
        let err = run(&host, &objects, &runner, &make_order(&dylib_as_helper_zip))
            .expect_err("MH_DYLIB in kind=\"macho\" slot must fail closed");
        assert_eq!(err.code(), error_code::POLICY_VIOLATION);
        assert!(runner.signed_order.borrow().is_empty());
        assert!(objects.out_bucket.borrow().is_empty());

        // 5. Negative: tampering executable bytes during signing on a dylib bundle fails post-sign.
        let valid_zip = build_fixture(&main_exe, &linker_dylib, 0o100_644, &helper_exe);
        let objects = FakeObjects::with_input("sign-in-00000001", valid_zip.clone());
        let runner = FakeRunner::with_faults(Faults {
            tamper_executable_code_on_sign: true,
            ..Faults::default()
        });
        let err = run(&host, &objects, &runner, &make_order(&valid_zip))
            .expect_err("tampered Mach-O during signing must fail verification");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(objects.out_bucket.borrow().is_empty());

        // 6. Direct post-sign defense-in-depth: `verify_signed_executables_typed` rejects swapped
        // filetypes even when both baseline and signed pairs are internally consistent.
        let user = host.primary_user.as_ref().unwrap();
        let scratch = SigningScratch::new_simulated(user.clone()).unwrap();
        fs::create_dir(&scratch.compare_dir).unwrap();
        let tools = ToolContext {
            runner: &FakeRunner::new(),
            user,
            tmp_dir: &scratch.tmp_dir,
        };
        let signed_main = resign_arm64_macho(&main_exe, b"dev-id-sig");
        let signed_dylib = resign_arm64_macho(&linker_dylib, &vec![0x42u8; PAGE + 64]);
        for (name, bytes) in [
            ("baseline-exe-0", main_exe.as_slice()),
            ("baseline-exe-1", linker_dylib.as_slice()),
            ("signed-exe-0", signed_main.as_slice()),
            ("signed-exe-1", signed_dylib.as_slice()),
        ] {
            let mut f = scratch.create_in_file(name).unwrap();
            f.write_all(bytes).unwrap();
            scratch.seal_in_file_fd(&f).unwrap();
        }
        let file_entry = |bytes: &[u8], mode: u32| TreeEntry {
            kind: EntryKind::File {
                size: bytes.len() as u64,
                sha256: sha256_bytes(bytes),
                is_macho: true,
                is_arm64_macho: true,
            },
            mode,
        };
        let main_rel = "Contents/MacOS/acme-app".to_owned();
        let dylib_rel = "Contents/Frameworks/libacme.dylib".to_owned();
        let baseline = BTreeMap::from([
            (main_rel.clone(), file_entry(&main_exe, 0o755)),
            (dylib_rel.clone(), file_entry(&linker_dylib, 0o644)),
        ]);
        let verified = BTreeMap::from([
            (main_rel.clone(), file_entry(&signed_main, 0o755)),
            (dylib_rel.clone(), file_entry(&signed_dylib, 0o644)),
        ]);

        // Matching types pass.
        verify_signed_executables_typed(
            tools,
            &scratch,
            &baseline,
            &verified,
            &[
                (main_rel.clone(), ExpectedMachoFileType::Execute),
                (dylib_rel.clone(), ExpectedMachoFileType::Dylib),
            ],
        )
        .expect("matching Execute + Dylib targets must verify");

        // Swapped types fail closed with VERIFY_FAILED.
        let swapped_err = verify_signed_executables_typed(
            tools,
            &scratch,
            &baseline,
            &verified,
            &[
                (main_rel.clone(), ExpectedMachoFileType::Execute),
                (dylib_rel.clone(), ExpectedMachoFileType::Execute),
            ],
        )
        .expect_err("MH_DYLIB verified as Execute must fail closed");
        assert_eq!(swapped_err.code(), error_code::VERIFY_FAILED);

        let swapped_err2 = verify_signed_executables_typed(
            tools,
            &scratch,
            &baseline,
            &verified,
            &[
                (main_rel, ExpectedMachoFileType::Dylib),
                (dylib_rel, ExpectedMachoFileType::Dylib),
            ],
        )
        .expect_err("MH_EXECUTE verified as Dylib must fail closed");
        assert_eq!(swapped_err2.code(), error_code::VERIFY_FAILED);
    }
}
