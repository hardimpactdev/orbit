//! [`HostSession`]: Conn's launch of the persistent CEF host (`conn-cef-host`), with no CEF
//! in this process.
//!
//! - **Which host** ([`HostCommand::for_conn_mac`]). The Conn executable's channel decides
//!   ([`crate::AppChannel::for_exe`]); a bundle whose official markers do not verify stops the
//!   launch. An official Conn launches only its verified nested `Conn CEF Host.app`
//!   ([`crate::verify_official_cef_host`]) with the archive digest both bundles pin and the
//!   `release` channel, and accepts only that host's Developer ID signature with the verified
//!   code directory hash. A development Conn launches `CONN_CEF_HOST_BIN` (an absolute path
//!   to an executable), else the nested host beside it, else a sibling `conn-cef-host`, with
//!   [`crate::PINNED_CEF_ARCHIVE_SHA256`] and the `dev` channel.
//! - **Staging** ([`HostOptions::stage_dir`]). An official Conn, and a development Conn
//!   bundle (`Conn Dev.app`, whose host holds only `Info.plist` and `conn-cef-host`), stage
//!   their `Conn CEF Host.app` outside their own bundle and run it from there
//!   ([`crate::host_staging`]), so the host keeps spawning Chromium processes after Conn's
//!   bundle is replaced. An unbundled development host runs where it is.
//! - **Spawn** ([`crate::spawn`]). The host is `posix_spawn`ed detached: its own session,
//!   responsibility disclaimed, Conn's environment, only `stdin` (`/dev/null`), the
//!   `stdout`/`stderr` pipes and, when staged, the shared `staging.lock` descriptor
//!   (`--staging-lock-fd`) the host keeps until it exits. A cancel is checked again after
//!   staging, right before the spawn.
//! - **Socket.** A Conn's socket directory is stable and shared by every Conn of the
//!   same channel and profile ([`crate::host_runtime::conn_mac_socket_dir`]), so a host outlives
//!   the Conn that launched it and the next one attaches to it. The launcher never unlinks
//!   `host.sock` or removes the directory: the host's own bind clears a stale socket under its
//!   lock.
//! - **Connect or start** ([`HostSession::connect_or_start`], see [`attach`]). Conn first
//!   probes the socket and attaches to a host that proves it is Conn's host
//!   ([`HostCommand::attach_requirement`]) and sends the same `HELLO`; it replaces one that is
//!   its own but another build (a mismatch reboot), refuses anything else, and only then
//!   launches one, which must prove exactly the build it launched ([`HostCommand::requirement`]). Contention with another Conn doing the same
//!   (a lock held, a staged copy in use, a host that lost the lock race and exited
//!   [`crate::host_process::EXIT_ALREADY_RUNNING`]) is waited out within a bounded budget.
//! - **Start** ([`HostSession::start`]). The host's stdout is read line by line. A
//!   `DOWNLOADING <0..=100>` line reports [`WebRuntimeState::Downloading`] and, only when the
//!   percentage rises above every earlier one, restarts the stall deadline, so a host that
//!   repeats or goes back stalls out. `READY <socket>` is accepted only for exactly this
//!   session's socket; any other line, or the deadline, fails the launch. A host whose stdout
//!   ends before `READY` gets a moment to exit on its own before it is killed, so its own exit
//!   status ([`LaunchError::already_running`]) is not masked; the error adds the sanitized
//!   reason its stderr ends with ([`crate::diagnostics`]). Then the host is authenticated,
//!   must be the very child spawned (`peer.pid == child.id()`), and its `HELLO` must match
//!   exactly within a bounded, cancellable handshake. Its stderr is kept as a bounded tail.
//! - **Failure, shutdown and detach.** Every failure after the spawn reaps the child. A host
//!   that exits on its own turns the session [`WebRuntimeState::Failed`] (it is never
//!   respawned here) and is reaped when noticed. [`HostSession::shutdown`] is idempotent and
//!   serialized, for launched and attached hosts alike: it asks the host to shut down from a
//!   helper thread, so a sender wedged on the connection cannot hold it up, and waits for the
//!   exit until the grace deadline; a launched child is then killed and reaped. Dropping the
//!   session only detaches: the connection closes without the sender's lock
//!   ([`HostProxy::disconnect`]), nothing is sent and nothing killed, and a launched child is
//!   handed to a reaper thread ([`SpawnedChild::reap_eventually`]). The host keeps its pages for
//!   its disconnect grace, for the next Conn.

use crate::diagnostics::failure_reason;
use crate::host_staging::{self, StageCheck, StagedHost};
use crate::ipc::{self, PeerRequirement, PeerRole};
use crate::official::{CefHostPins, MacCodesignVerifier, ZipBounds, verify_official_cef_host_pins};
use crate::proxy::HostProxy;
use crate::spawn::{InheritFd, SpawnedChild, spawn_detached};
use crate::{
    AppChannel, OFFICIAL_CEF_HOST_APP_NAME, OFFICIAL_HOST_BIN_NAME, PINNED_CEF_ARCHIVE_SHA256,
    WebError, WebRuntimeState,
};

#[path = "host_attach.rs"]
pub mod attach;
use conn_web_proto::Hello;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Environment variable naming a development host executable (an absolute path).
pub const HOST_BIN_ENV: &str = "CONN_CEF_HOST_BIN";
/// How long the host may go without progress before [`HostSession::start`] gives up.
pub const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(90);
/// How long [`HostSession::shutdown`] waits for the host to exit before killing it.
pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
/// How much of the host's stderr a session keeps.
pub const STDERR_TAIL_BYTES: usize = 16 * 1024;
/// The host argument naming its inherited, shared `staging.lock` descriptor.
pub const STAGING_LOCK_FD_ARG: &str = "--staging-lock-fd";
/// The longest stdout line a host may print.
const MAX_STDOUT_LINE: usize = 4096;
/// What the host puts before each of its own stderr lines.
const HOST_STDERR_PREFIX: &str = "conn-cef-host: ";
/// How long the launcher waits for the rest of an exited host's stderr. A process that inherited
/// the pipe can hold it open longer.
const STDERR_DRAIN_WAIT: Duration = Duration::from_millis(250);
/// How long a host whose stdout ended before `READY` may take to exit on its own before it is
/// killed, so its exit status is read rather than masked by `SIGKILL`.
pub const NATURAL_EXIT_WAIT: Duration = Duration::from_secs(3);
/// How long the `HELLO` exchange may take once the host is ready.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long [`HostSession::connect_or_start`] waits out contention by default.
pub const DEFAULT_CONTENTION_BUDGET: Duration = Duration::from_secs(45);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The `Conn CEF Host.app` a launch stages before it runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum StageSource {
    /// Conn's verified official host, and what its staged copy must match.
    Release {
        bundle: PathBuf,
        pins: Box<CefHostPins>,
    },
    /// A development Conn bundle's host (`Info.plist` and `conn-cef-host`).
    Dev { bundle: PathBuf },
}

/// Which host executable to launch and what it must prove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCommand {
    exe: PathBuf,
    hello: Hello,
    /// What the host this command launches must prove ([`HostSession::launch`]).
    requirement: PeerRequirement,
    /// What a host already serving the socket must prove before its `HELLO` is read
    /// ([`HostSession::connect_or_start`], [`HostSession::connect_existing`]).
    attach_requirement: PeerRequirement,
    channel: AppChannel,
    stage: Option<StageSource>,
    /// The host's lifecycle log (`--log-file`), when its launcher keeps one.
    log_file: Option<PathBuf>,
}

/// What a host that already serves the socket must prove before its `HELLO` decides whether it
/// is kept: for Release the launch requirement without its code directory hash pin (any build of
/// Conn's Developer ID host; every build stamps its own commit into the host bundle, so a
/// pin would replace the host on every update), otherwise the launch requirement itself.
fn attach_requirement_for(requirement: &PeerRequirement, channel: AppChannel) -> PeerRequirement {
    match channel {
        AppChannel::Release => requirement.without_cdhash_pin(),
        AppChannel::Dev => requirement.clone(),
    }
}

impl HostCommand {
    /// The host the Conn executable at `conn_mac_exe` launches (see the module docs).
    ///
    /// # Errors
    ///
    /// [`WebError::Integrity`] when the bundle's official markers or its nested host do not
    /// verify, [`WebError::InvalidArgument`] for an unusable `CONN_CEF_HOST_BIN`, and
    /// [`WebError::NotInstalled`] when a development Conn finds no host.
    pub fn for_conn_mac(conn_mac_exe: &Path) -> Result<Self, WebError> {
        match AppChannel::for_exe(conn_mac_exe)? {
            AppChannel::Release => {
                let (host, pins) =
                    verify_official_cef_host_pins(conn_mac_exe)?.ok_or_else(|| {
                        WebError::Integrity("the official Conn has no verified CEF host".into())
                    })?;
                Ok(Self {
                    exe: host.host_exe,
                    hello: Hello::new(host.archive_sha256, AppChannel::Release.hello_channel()),
                    // The child this Conn spawns must be exactly its verified host build.
                    requirement: PeerRequirement::developer_id_pinned(
                        PeerRole::CefHost.signing_identifier(),
                        &host.host_cdhash,
                    ),
                    // A host already running may be any build of Conn's Developer ID
                    // host: its frozen `HELLO` decides whether it is kept or replaced.
                    attach_requirement: PeerRequirement::developer_id(
                        PeerRole::CefHost.signing_identifier(),
                    ),
                    channel: AppChannel::Release,
                    stage: Some(StageSource::Release {
                        bundle: host.app_bundle_dir,
                        pins: Box::new(pins),
                    }),
                    log_file: None,
                })
            }
            AppChannel::Dev => {
                let (exe, bundle) = dev_host_location(conn_mac_exe, |name| std::env::var_os(name))?;
                let mut command = Self::development(exe);
                command.stage = bundle.map(|bundle| StageSource::Dev { bundle });
                Ok(command)
            }
        }
    }

    /// A development host at `exe`: the pinned archive digest, the `dev` channel and this
    /// build's requirement for a CEF host.
    #[must_use]
    pub fn development(exe: PathBuf) -> Self {
        let requirement = PeerRequirement::for_role(PeerRole::CefHost);
        Self {
            exe,
            hello: Hello::new(PINNED_CEF_ARCHIVE_SHA256, AppChannel::Dev.hello_channel()),
            attach_requirement: attach_requirement_for(&requirement, AppChannel::Dev),
            requirement,
            channel: AppChannel::Dev,
            stage: None,
            log_file: None,
        }
    }

    /// A host at `exe` that must send exactly `hello` and, once launched, satisfy
    /// `requirement`. A Release host already serving the socket need only satisfy
    /// `requirement` without its code directory hash pin ([`HostCommand::attach_requirement`]).
    #[must_use]
    pub fn new(
        exe: PathBuf,
        hello: Hello,
        requirement: PeerRequirement,
        channel: AppChannel,
    ) -> Self {
        Self {
            exe,
            hello,
            attach_requirement: attach_requirement_for(&requirement, channel),
            requirement,
            channel,
            stage: None,
            log_file: None,
        }
    }

    /// This command with a development `Conn CEF Host.app` to stage and run, as a bundled
    /// development Conn has; `exe` should be its `Contents/MacOS/conn-cef-host`. For process
    /// tests of staged launches.
    #[doc(hidden)]
    #[must_use]
    pub fn with_dev_bundle(mut self, bundle: PathBuf) -> Self {
        self.stage = Some(StageSource::Dev { bundle });
        self
    }

    /// This command with the host's lifecycle log at `path` (`--log-file`): the launcher
    /// chooses where it goes; the host opens it privately and writes only sanitized lines.
    #[must_use]
    pub fn with_log_file(mut self, path: Option<PathBuf>) -> Self {
        self.log_file = path;
        self
    }

    /// The host's lifecycle log, if any.
    #[must_use]
    pub fn log_file(&self) -> Option<&Path> {
        self.log_file.as_deref()
    }

    /// The executable.
    #[must_use]
    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// The `HELLO` both peers must send.
    #[must_use]
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// What the host this command launches must prove: for Release, exactly the verified
    /// build ([`PeerRequirement::DeveloperIdPinned`]).
    #[must_use]
    pub fn requirement(&self) -> &PeerRequirement {
        &self.requirement
    }

    /// What a host already serving the socket must prove before its `HELLO` is read: for
    /// Release, any build of Conn's Developer ID host ([`PeerRequirement::DeveloperId`]).
    #[must_use]
    pub fn attach_requirement(&self) -> &PeerRequirement {
        &self.attach_requirement
    }

    /// The channel.
    #[must_use]
    pub fn channel(&self) -> AppChannel {
        self.channel
    }

    /// The `Conn CEF Host.app` a launch with [`HostOptions::stage_dir`] stages and runs
    /// instead of [`HostCommand::exe`]: Conn's nested host for an official or a bundled
    /// development Conn, `None` for an unbundled development host.
    #[must_use]
    pub fn staged_bundle(&self) -> Option<&Path> {
        match self.stage.as_ref()? {
            StageSource::Release { bundle, .. } | StageSource::Dev { bundle } => Some(bundle),
        }
    }
}

/// Whether `path` is a regular file someone may execute (following symlinks).
fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0)
}

/// The development host for `conn_mac_exe`, reading the environment through `env`:
/// `CONN_CEF_HOST_BIN`, else `../Helpers/Conn CEF Host.app/Contents/MacOS/conn-cef-host`
/// beside Conn's executable, else a sibling `conn-cef-host`.
///
/// # Errors
///
/// [`WebError::InvalidArgument`] when `CONN_CEF_HOST_BIN` is set but is not an absolute path to an
/// executable file (there is no fallback then), [`WebError::NotInstalled`] when nothing is found.
pub fn dev_host_exe(
    conn_mac_exe: &Path,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, WebError> {
    dev_host_location(conn_mac_exe, env).map(|(exe, _)| exe)
}

/// [`dev_host_exe`] and, when it is the host nested in a development Conn bundle, that
/// `Conn CEF Host.app` (the one a launch stages).
fn dev_host_location(
    conn_mac_exe: &Path,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<(PathBuf, Option<PathBuf>), WebError> {
    if let Some(value) = env(HOST_BIN_ENV).filter(|value| !value.is_empty()) {
        let path = PathBuf::from(value);
        if path.is_absolute() && is_executable_file(&path) {
            return Ok((path, None));
        }
        return Err(WebError::InvalidArgument(format!(
            "{HOST_BIN_ENV} must be an absolute path to an executable ({})",
            path.display()
        )));
    }
    let dir = conn_mac_exe.parent().ok_or(WebError::NotInstalled)?;
    // `<app>/Contents/MacOS/<exe>` -> `<app>/Contents/Helpers/Conn CEF Host.app`.
    let in_bundle = dir.file_name().is_some_and(|name| name == "MacOS")
        && dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "Contents");
    let nested_bundle = if in_bundle {
        dir.parent()
            .map(|contents| contents.join("Helpers").join(OFFICIAL_CEF_HOST_APP_NAME))
    } else {
        None
    };
    let nested = dir
        .join("../Helpers")
        .join(OFFICIAL_CEF_HOST_APP_NAME)
        .join("Contents/MacOS")
        .join(OFFICIAL_HOST_BIN_NAME);
    if is_executable_file(&nested) {
        return Ok((nested, nested_bundle));
    }
    let sibling = dir.join(OFFICIAL_HOST_BIN_NAME);
    if is_executable_file(&sibling) {
        return Ok((sibling, None));
    }
    Err(WebError::NotInstalled)
}

/// The host that sent HostExiting. If either start time is unavailable, the same PID
/// cannot be proved to be a successor.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DepartingHost {
    pub(crate) pid: u32,
    pub(crate) start_time_us: Option<u64>,
}

impl DepartingHost {
    fn matches(self, pid: i32) -> bool {
        u32::try_from(pid) == Ok(self.pid)
            && self.start_time_us.is_none_or(|start| {
                ipc::process_incarnation(self.pid).is_none_or(|now| now.start_time_us == start)
            })
    }
}

/// How a session launches its host.
#[derive(Clone, Debug)]
pub struct HostOptions {
    /// The session's private socket directory.
    pub socket_dir: PathBuf,
    /// The host's Chromium profile directory.
    pub profile_dir: PathBuf,
    /// Install the pinned CEF runtime first when it is missing (`--install-if-missing`).
    pub install_if_missing: bool,
    /// More arguments for the host, after the launcher's own.
    pub extra_args: Vec<OsString>,
    /// How long the host may go without rising progress or `READY`.
    pub stall_timeout: Duration,
    /// How long [`HostSession::shutdown`] waits before `SIGKILL`.
    pub shutdown_grace: Duration,
    /// Set from another thread to abandon a start under way: the launch kills and reaps the
    /// child it spawned and fails, so a quit during a start leaves no host behind.
    pub cancel: Option<Arc<AtomicBool>>,
    /// The host's disconnect grace (`--disconnect-grace-ms`): how long it waits with no client
    /// before it exits, and how long a page may stay unattached while clients are connected.
    /// `None` keeps the host's default (20 s); `Some(0)` disables it.
    pub disconnect_grace_ms: Option<u64>,
    /// The host's idle exit (`--idle-exit-ms`): how long it waits with clients connected but no
    /// page before it exits. `None` keeps the host's default (300 s); `Some(0)` disables it.
    pub idle_exit_ms: Option<u64>,
    /// Where the command's `Conn CEF Host.app` is staged and run from
    /// ([`crate::AppChannel::staged_host_dir`]; see [`crate::host_staging`]). `None` runs
    /// [`HostCommand::exe`] where it is. A Release host stages only in the release directory.
    pub stage_dir: Option<PathBuf>,
    /// How long [`HostSession::connect_or_start`] keeps waiting out contention (a host starting
    /// or leaving, a staged copy in use, a launch that lost the lock race, a replaced host
    /// exiting) before it gives up. A launch's own stall timeout comes on top.
    pub contention_budget: Duration,
    /// Never adopt a final handshake from the session that just said goodbye.
    pub(crate) departing: Option<DepartingHost>,
}

impl HostOptions {
    /// Options for a host on `socket_dir` and `profile_dir` that installs a missing runtime, with
    /// the default timeouts.
    #[must_use]
    pub fn new(socket_dir: PathBuf, profile_dir: PathBuf) -> Self {
        Self {
            socket_dir,
            profile_dir,
            install_if_missing: true,
            extra_args: Vec::new(),
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
            cancel: None,
            disconnect_grace_ms: None,
            idle_exit_ms: None,
            stage_dir: None,
            contention_budget: DEFAULT_CONTENTION_BUDGET,
            departing: None,
        }
    }

    /// The host arguments for [`HostOptions::disconnect_grace_ms`] and
    /// [`HostOptions::idle_exit_ms`].
    #[must_use]
    pub fn timer_args(&self) -> Vec<OsString> {
        let mut args = Vec::new();
        for (flag, value) in [
            ("--disconnect-grace-ms", self.disconnect_grace_ms),
            ("--idle-exit-ms", self.idle_exit_ms),
        ] {
            if let Some(ms) = value {
                args.push(flag.into());
                args.push(ms.to_string().into());
            }
        }
        args
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Acquire))
    }
}

/// The host's arguments for `command` and `options`: backend, identity, directories, install,
/// timers, `--log-file` when the command keeps a log, then the caller's extras.
#[must_use]
pub fn launch_args(command: &HostCommand, options: &HostOptions) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        "--backend".into(),
        "cef".into(),
        "--cef-archive-sha256".into(),
        command.hello.cef_archive_sha256.clone().into(),
        "--channel".into(),
        command.hello.channel.clone().into(),
        "--socket-dir".into(),
        options.socket_dir.clone().into(),
        "--profile-dir".into(),
        options.profile_dir.clone().into(),
    ];
    if options.install_if_missing {
        args.push("--install-if-missing".into());
    }
    args.extend(options.timer_args());
    if let Some(path) = &command.log_file {
        args.push("--log-file".into());
        args.push(path.clone().into());
    }
    args.extend(options.extra_args.iter().cloned());
    args
}

/// How often a start under way looks at [`HostOptions::cancel`].
const CANCEL_POLL: Duration = Duration::from_millis(25);

/// A launch that failed. The child, if one was spawned, is already killed and reaped.
#[derive(Debug, Error)]
#[error("{error}")]
pub struct LaunchError {
    error: WebError,
    pid: Option<u32>,
    stderr: String,
    exit: Option<ExitStatus>,
    lost_race: bool,
}

impl LaunchError {
    fn before_spawn(error: WebError) -> Self {
        Self {
            error,
            pid: None,
            stderr: String::new(),
            exit: None,
            lost_race: false,
        }
    }

    fn cancelled() -> Self {
        Self::before_spawn(WebError::Runtime("the CEF host start was cancelled".into()))
    }

    /// The reaped child's exit status, when it had one.
    #[must_use]
    pub fn exit_status(&self) -> Option<ExitStatus> {
        self.exit
    }

    /// Whether the child exited on its own with
    /// [`crate::host_process::EXIT_ALREADY_RUNNING`]: another host held the socket directory's
    /// lock first, so the caller should attach to that host.
    #[must_use]
    pub fn already_running(&self) -> bool {
        self.exit.and_then(|status| status.code())
            == Some(i32::from(crate::host_process::EXIT_ALREADY_RUNNING))
    }

    /// Whether another process answered on the socket the child announced: the launch lost a
    /// race and the caller should look again.
    #[must_use]
    pub fn lost_race(&self) -> bool {
        self.lost_race
    }

    /// A launch cancelled before anything was spawned, for tests of its callers.
    #[doc(hidden)]
    #[must_use]
    pub fn cancelled_for_test() -> Self {
        Self::cancelled()
    }

    /// Why.
    #[must_use]
    pub fn error(&self) -> &WebError {
        &self.error
    }

    /// The reaped child's pid, when one was spawned.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// The end of the child's stderr.
    #[must_use]
    pub fn stderr_tail(&self) -> &str {
        &self.stderr
    }

    /// The error itself.
    #[must_use]
    pub fn into_error(self) -> WebError {
        self.error
    }
}

impl From<WebError> for LaunchError {
    /// A launch that failed before anything was spawned.
    fn from(error: WebError) -> Self {
        Self::before_spawn(error)
    }
}

/// A bounded tail of a stream.
#[derive(Debug, Default)]
struct Tail(VecDeque<u8>);

impl Tail {
    fn push(&mut self, bytes: &[u8]) {
        self.0.extend(bytes);
        let excess = self.0.len().saturating_sub(STDERR_TAIL_BYTES);
        self.0.drain(..excess);
    }

    fn text(&self) -> String {
        let (a, b) = self.0.as_slices();
        let mut bytes = a.to_vec();
        bytes.extend_from_slice(b);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Why a host that exited says it did: its own last line in `tail`, the end of its stderr, else
/// the last line there is, sanitized. `None` when it said nothing.
fn stderr_reason(tail: &str) -> Option<String> {
    // The first line of a full tail may have lost its start, and with it what marks a secret.
    let tail = if tail.len() < STDERR_TAIL_BYTES {
        tail
    } else {
        tail.split_once('\n').map_or("", |(_, rest)| rest)
    };
    let line = tail
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(HOST_STDERR_PREFIX))
        .or_else(|| tail.lines().rev().find(|line| !line.trim().is_empty()))?;
    let reason = failure_reason(line);
    (!reason.is_empty()).then_some(reason)
}

/// Keeps the end of `stderr` in `tail` from a thread of its own. The returned channel disconnects
/// once the stream ended.
fn keep_tail(mut stderr: File, tail: Arc<Mutex<Tail>>) -> mpsc::Receiver<()> {
    let (open, ended) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("conn-cef-host-stderr".into())
        .spawn(move || {
            let _open = open;
            let mut chunk = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                lock(&tail).push(&chunk[..n]);
            }
        });
    ended
}

/// One line of the host's stdout.
#[derive(Debug, PartialEq, Eq)]
enum StdoutLine {
    Downloading(u8),
    Ready(PathBuf),
}

/// Parses one stdout line (without its newline): exactly `DOWNLOADING <0..=100>` in canonical
/// decimal, or `READY <path>`.
fn parse_stdout_line(line: &str) -> Option<StdoutLine> {
    if let Some(pct) = line.strip_prefix("DOWNLOADING ") {
        let value: u8 = pct.parse().ok()?;
        return (value <= 100 && value.to_string() == pct)
            .then_some(StdoutLine::Downloading(value));
    }
    let path = line.strip_prefix("READY ")?;
    (!path.is_empty()).then(|| StdoutLine::Ready(PathBuf::from(path)))
}

/// What the stdout reader saw.
enum Out {
    Line(String),
    Malformed,
    Eof,
}

fn read_stdout(stdout: File, lines: mpsc::Sender<Out>) {
    let _ = std::thread::Builder::new()
        .name("conn-cef-host-stdout".into())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut report = true;
            loop {
                let mut line = Vec::new();
                let read = reader
                    .by_ref()
                    .take(MAX_STDOUT_LINE as u64 + 1)
                    .read_until(b'\n', &mut line);
                let message = match read {
                    Ok(0) | Err(_) => Out::Eof,
                    Ok(_) if line.last() != Some(&b'\n') && line.len() > MAX_STDOUT_LINE => {
                        Out::Malformed
                    }
                    Ok(_) => {
                        if line.last() == Some(&b'\n') {
                            line.pop();
                        }
                        match String::from_utf8(line) {
                            Ok(text) => Out::Line(text),
                            Err(_) => Out::Malformed,
                        }
                    }
                };
                let eof = matches!(message, Out::Eof);
                // After READY nobody listens; keep draining so the host never blocks on stdout.
                if report && lines.send(message).is_err() {
                    report = false;
                }
                if eof {
                    break;
                }
            }
        });
}

/// Makes `dir` this user's private directory and refuses one where a host still answers.
///
/// The directory is created as `0700` when it is absent; an existing one must already be a real
/// directory of this user with exactly mode `0700` and is never repaired. A directory whose
/// `host.lock` a host holds, or whose socket still accepts, is refused. A stale socket file is
/// left alone: only the host's bind, under the directory's lock, removes one.
fn prepare_socket_dir(dir: &Path) -> Result<(), WebError> {
    let insecure = |err: ipc::IpcError| match err {
        ipc::IpcError::Io(err) => WebError::Io(err),
        other => WebError::InvalidArgument(other.to_string()),
    };
    ipc::ensure_private_dir(dir).map_err(insecure)?;
    if ipc::host_lock_is_held(dir).map_err(insecure)? {
        return Err(WebError::Runtime(format!(
            "a CEF host already serves {} (it holds the directory's lock)",
            dir.display()
        )));
    }
    let socket = dir.join(ipc::SOCKET_FILE);
    if std::fs::symlink_metadata(&socket).is_ok()
        && std::os::unix::net::UnixStream::connect(&socket).is_ok()
    {
        return Err(WebError::Runtime(format!(
            "a CEF host already serves {}",
            dir.display()
        )));
    }
    Ok(())
}

/// The child and what became of it.
#[derive(Debug)]
struct Life {
    child: Option<SpawnedChild>,
    state: WebRuntimeState,
    exit: Option<ExitStatus>,
    shut_down: bool,
}

/// A running `conn-cef-host` this process launched, and the authenticated connection to it.
pub struct HostSession {
    proxy: HostProxy,
    socket_dir: PathBuf,
    pid: u32,
    life: Mutex<Life>,
    stderr: Arc<Mutex<Tail>>,
    shutdown_grace: Duration,
    /// Whether this session attached to a host another process launched (no child here).
    attached: bool,
}

impl std::fmt::Debug for HostSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostSession")
            .field("pid", &self.pid)
            .field("socket_dir", &self.socket_dir)
            .field("attached", &self.attached)
            .finish_non_exhaustive()
    }
}

/// Stages the command's host bundle in `stage_dir`, when it has one.
fn stage(
    command: &HostCommand,
    stage_dir: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<Option<StagedHost>, WebError> {
    match &command.stage {
        None => Ok(None),
        Some(StageSource::Dev { bundle }) => {
            host_staging::stage_host_bundle(bundle, stage_dir, &StageCheck::Dev, cancel).map(Some)
        }
        Some(StageSource::Release { bundle, pins }) => {
            // The staged host runs only from the one path its own runtime mode allows.
            let allowed = AppChannel::Release.staged_host_dir()?;
            if stage_dir != allowed {
                return Err(WebError::Integrity(format!(
                    "an official CEF host stages only in {}, not {}",
                    allowed.display(),
                    stage_dir.display()
                )));
            }
            let check = StageCheck::Release {
                pins,
                bounds: ZipBounds::PRODUCTION,
                verifier: &MacCodesignVerifier,
            };
            host_staging::stage_host_bundle(bundle, stage_dir, &check, cancel).map(Some)
        }
    }
}

/// Gives `child` until `wait` to exit on its own, then kills and reaps it.
fn reap_after(child: &mut SpawnedChild, wait: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + wait;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) | Err(_) => return reap(child),
        }
    }
}

/// Kills and reaps `child`.
fn reap(child: &mut SpawnedChild) -> Option<ExitStatus> {
    if let Ok(Some(status)) = child.try_wait() {
        return Some(status);
    }
    let _ = child.kill();
    child.wait().ok()
}

/// What one look at the host's socket found ([`HostSession::connect_existing`]). A host that could
/// not be asked is told apart from one that is not there: it may well hold pages.
#[derive(Debug, PartialEq, Eq)]
pub enum ExistingHost<T> {
    /// Attached to it.
    Attached(T),
    /// Nobody serves the socket.
    Absent,
    /// A host of another build serves it, which this one cannot talk to.
    OtherBuild,
    /// Something serves it and did not answer: a host that is busy, starting or leaving.
    Busy(String),
}

impl HostSession {
    /// Launches a fresh host and connects to it (see the module docs). The socket directory must
    /// have no host: one that holds its lock or answers is refused. Blocking: run it off the UI
    /// thread. Conn uses [`HostSession::connect_or_start`].
    ///
    /// # Errors
    ///
    /// A [`LaunchError`]; any child is reaped first.
    pub fn start(command: &HostCommand, options: &HostOptions) -> Result<Self, LaunchError> {
        Self::start_with_progress(command, options, &mut |_| {})
    }

    /// [`HostSession::start`], reporting each state it passes through: rising
    /// [`WebRuntimeState::Downloading`] values, then [`WebRuntimeState::Starting`] once the host
    /// is ready and [`WebRuntimeState::Running`] once it is authenticated.
    ///
    /// # Errors
    ///
    /// As [`HostSession::start`].
    pub fn start_with_progress(
        command: &HostCommand,
        options: &HostOptions,
        progress: &mut dyn FnMut(WebRuntimeState),
    ) -> Result<Self, LaunchError> {
        if options.cancelled() {
            return Err(LaunchError::cancelled());
        }
        prepare_socket_dir(&options.socket_dir).map_err(LaunchError::before_spawn)?;
        Self::launch(command, options, progress)
    }

    /// Attaches to the host that serves `options.socket_dir` when it proves
    /// [`HostCommand::attach_requirement`] and sends `command`'s `HELLO`, replaces it when it is
    /// Conn's own host of another build (another `HELLO`), and
    /// launches one when none serves; contention is waited out within
    /// [`HostOptions::contention_budget`] (see [`attach`]). Blocking: run it off the UI thread.
    /// [`HostOptions::cancel`] ends it at any step.
    ///
    /// # Errors
    ///
    /// [`WebError::Integrity`] (fail closed) for a peer on the socket that is not Conn's
    /// host, a launch's own [`LaunchError`], or a timeout once the budget is spent.
    pub fn connect_or_start(
        command: &HostCommand,
        options: &HostOptions,
        progress: &mut dyn FnMut(WebRuntimeState),
    ) -> Result<Self, LaunchError> {
        attach::connect_or_start(command, options, progress)
    }

    /// Connects to the host that already serves `options.socket_dir` when it proves
    /// [`HostCommand::attach_requirement`] and sends `command`'s `HELLO`, and says otherwise what
    /// is there ([`ExistingHost`]). It never launches, replaces or shuts down a host, never creates the socket directory and never touches its lock:
    /// what an observer that must not disturb a running host uses. Blocking.
    ///
    /// # Errors
    ///
    /// [`WebError::Integrity`] (fail closed) for a peer on the socket that is not Conn's
    /// host, or a cancelled probe.
    pub fn connect_existing(
        command: &HostCommand,
        options: &HostOptions,
    ) -> Result<ExistingHost<Self>, LaunchError> {
        attach::connect_existing(command, options)
    }

    /// Stages (when the command has a bundle and the options a staging directory), spawns the
    /// host detached, waits for its `READY` and connects. The socket directory is not checked
    /// here: a host that finds another one holding the directory's lock exits with
    /// [`crate::host_process::EXIT_ALREADY_RUNNING`] ([`LaunchError::already_running`]).
    pub(crate) fn launch(
        command: &HostCommand,
        options: &HostOptions,
        progress: &mut dyn FnMut(WebRuntimeState),
    ) -> Result<Self, LaunchError> {
        let socket = options.socket_dir.join(ipc::SOCKET_FILE);
        let staged = match &options.stage_dir {
            Some(stage_dir) => stage(command, stage_dir, options.cancel.as_deref())?,
            None => None,
        };
        #[cfg(test)]
        tests::AFTER_STAGE.with(|hook| {
            if let Some(hook) = hook.borrow().as_ref() {
                hook();
            }
        });
        // Staging can take a while: a quit meanwhile spawns nothing.
        if options.cancelled() {
            return Err(LaunchError::cancelled());
        }
        let exe = staged
            .as_ref()
            .map_or(command.exe.as_path(), |staged| &staged.exe);
        let args = launch_args(command, options);
        let inherit = staged.as_ref().map(|staged| InheritFd {
            fd: staged.lock.as_fd(),
            flag: STAGING_LOCK_FD_ARG,
        });
        let spawned = spawn_detached(exe, &args, inherit)
            .map_err(|err| LaunchError::before_spawn(WebError::Io(err)))?;
        // The host holds the shared staging lock now, through the same open file description.
        drop(staged);
        let mut child = spawned.child;
        let pid = child.id();
        let stderr = Arc::new(Mutex::new(Tail::default()));
        let stderr_ended = keep_tail(spawned.stderr, Arc::clone(&stderr));
        let fail = |child: &mut SpawnedChild, error: WebError| {
            let exit = reap(child);
            LaunchError {
                error,
                pid: Some(pid),
                stderr: lock(&stderr).text(),
                exit,
                lost_race: false,
            }
        };
        let (tx, lines) = mpsc::channel();
        read_stdout(spawned.stdout, tx);

        let mut deadline = Instant::now() + options.stall_timeout;
        let mut high: Option<u8> = None;
        loop {
            if options.cancelled() {
                return Err(fail(
                    &mut child,
                    WebError::Runtime("the CEF host start was cancelled".into()),
                ));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let line = match lines.recv_timeout(left.min(CANCEL_POLL)) {
                Ok(Out::Line(line)) => line,
                Ok(Out::Malformed) => {
                    return Err(fail(
                        &mut child,
                        WebError::Runtime("the CEF host printed a malformed line".into()),
                    ));
                }
                Ok(Out::Eof) | Err(RecvTimeoutError::Disconnected) => {
                    // A host that gives up closes its stdout as it exits: let it, so its own
                    // status (`EXIT_ALREADY_RUNNING` above all) is what is reported.
                    let status = reap_after(&mut child, NATURAL_EXIT_WAIT);
                    let _ = stderr_ended.recv_timeout(STDERR_DRAIN_WAIT);
                    let stderr = lock(&stderr).text();
                    let reason = stderr_reason(&stderr)
                        .map_or_else(String::new, |reason| format!(": {reason}"));
                    return Err(LaunchError {
                        error: WebError::Runtime(format!(
                            "the CEF host exited before READY ({}){reason}",
                            status.map_or_else(|| "unknown status".into(), |s| s.to_string())
                        )),
                        pid: Some(pid),
                        stderr,
                        exit: status,
                        lost_race: false,
                    });
                }
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => continue,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(fail(
                        &mut child,
                        WebError::Runtime(format!(
                            "the CEF host made no progress in {:?}",
                            options.stall_timeout
                        )),
                    ));
                }
            };
            match parse_stdout_line(&line) {
                Some(StdoutLine::Downloading(pct)) => {
                    // Only progress moves the deadline: a repeated or lower value never does.
                    if high.is_none_or(|high| pct > high) {
                        high = Some(pct);
                        deadline = Instant::now() + options.stall_timeout;
                        progress(WebRuntimeState::Downloading {
                            progress_percent: pct,
                        });
                    }
                }
                Some(StdoutLine::Ready(path)) if path == socket => break,
                Some(StdoutLine::Ready(_)) => {
                    return Err(fail(
                        &mut child,
                        WebError::Runtime("the CEF host is ready on another socket".into()),
                    ));
                }
                None => {
                    return Err(fail(
                        &mut child,
                        WebError::Runtime(format!(
                            "the CEF host printed an unexpected line ({} bytes)",
                            line.len()
                        )),
                    ));
                }
            }
        }
        progress(WebRuntimeState::Starting);
        if options.cancelled() {
            return Err(fail(
                &mut child,
                WebError::Runtime("the CEF host start was cancelled".into()),
            ));
        }
        let mut conn = match ipc::connect(&options.socket_dir, &command.requirement) {
            Ok(conn) => conn,
            Err(err) => {
                return Err(fail(
                    &mut child,
                    WebError::Runtime(format!("the CEF host failed its handshake: {err}")),
                ));
            }
        };
        // The very child spawned here, and no process that answered in its place.
        if u32::try_from(conn.peer().pid).ok() != Some(pid) {
            let other = conn.peer().pid;
            drop(conn);
            let mut lost = fail(
                &mut child,
                WebError::Runtime(format!(
                    "process {other}, not the launched host {pid}, answered on the socket"
                )),
            );
            lost.lost_race = true;
            return Err(lost);
        }
        let limit = ipc::ReadLimit::new(
            Instant::now() + HANDSHAKE_TIMEOUT,
            options.cancel.as_deref(),
        );
        let handshake = conn
            .handshake_limited(&command.hello, limit)
            .map_err(crate::proxy::ProxyError::from)
            .and_then(|()| HostProxy::from_connection(conn));
        let proxy = match handshake {
            Ok(proxy) => proxy,
            Err(err) => {
                return Err(fail(
                    &mut child,
                    WebError::Runtime(format!("the CEF host failed its handshake: {err}")),
                ));
            }
        };
        progress(WebRuntimeState::Running);
        Ok(Self {
            proxy,
            socket_dir: options.socket_dir.clone(),
            pid,
            life: Mutex::new(Life {
                child: Some(child),
                state: WebRuntimeState::Running,
                exit: None,
                shut_down: false,
            }),
            stderr,
            shutdown_grace: options.shutdown_grace,
            attached: false,
        })
    }

    /// A session on a host another process launched, through an authenticated connection that
    /// completed its handshake.
    pub(crate) fn attached(proxy: HostProxy, options: &HostOptions) -> Self {
        let pid = proxy.peer().pid.unsigned_abs();
        Self {
            proxy,
            socket_dir: options.socket_dir.clone(),
            pid,
            life: Mutex::new(Life {
                child: None,
                state: WebRuntimeState::Running,
                exit: None,
                shut_down: false,
            }),
            stderr: Arc::new(Mutex::new(Tail::default())),
            shutdown_grace: options.shutdown_grace,
            attached: true,
        }
    }

    /// The authenticated connection to the host.
    #[must_use]
    pub fn proxy(&self) -> &HostProxy {
        &self.proxy
    }

    /// The host's process id.
    #[must_use]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether this session attached to a host another process launched, rather than launching
    /// it.
    #[must_use]
    pub fn is_attached(&self) -> bool {
        self.attached
    }

    /// The session's socket directory.
    #[must_use]
    pub fn socket_dir(&self) -> &Path {
        &self.socket_dir
    }

    /// The end of the host's stderr (empty for an attached host).
    #[must_use]
    pub fn stderr_tail(&self) -> String {
        lock(&self.stderr).text()
    }

    /// The session's state: [`WebRuntimeState::Running`] while the host runs, and
    /// [`WebRuntimeState::Failed`] once it exited on its own (a launched child is reaped here),
    /// its connection closed, or it was shut down.
    #[must_use]
    pub fn state(&self) -> WebRuntimeState {
        let mut life = lock(&self.life);
        if !life.shut_down {
            if let Some(child) = life.child.as_mut()
                && let Ok(Some(status)) = child.try_wait()
            {
                life.child = None;
                life.exit = Some(status);
                life.state =
                    WebRuntimeState::Failed(format!("the CEF host exited unexpectedly ({status})"));
            } else if self.attached
                && matches!(life.state, WebRuntimeState::Running)
                && let Some(closed) = self.proxy.closed()
            {
                life.state =
                    WebRuntimeState::Failed(format!("the CEF host connection ended: {closed}"));
            }
        }
        life.state.clone()
    }

    /// Shuts the host down, once; later calls return the same result. It asks the host with
    /// `ShutdownHost` (sent from a helper thread, so a sender wedged on the connection cannot
    /// block it) and waits until the grace deadline. A launched child is then killed if it still
    /// runs, and reaped; for an attached host it waits for the connection to end and the process
    /// to go, and returns `None` (its exit status belongs to its own parent).
    pub fn shutdown(&self) -> Option<ExitStatus> {
        let mut life = lock(&self.life);
        if life.shut_down {
            return life.exit;
        }
        life.shut_down = true;
        let deadline = Instant::now() + self.shutdown_grace;
        let child_running = life
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)));
        let attached_running = self.attached && self.proxy.closed().is_none();
        if child_running || attached_running {
            let proxy = self.proxy.clone();
            let (sent_tx, sent) = mpsc::channel();
            let asked = std::thread::Builder::new()
                .name("conn-cef-host-shutdown".into())
                .spawn(move || {
                    let _ = sent_tx.send(proxy.shutdown_host().is_ok());
                });
            if asked.is_ok() {
                let _ = sent.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            }
        }
        if let Some(mut child) = life.child.take() {
            let status = loop {
                match child.try_wait() {
                    Ok(Some(status)) => break Some(status),
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Ok(None) | Err(_) => break reap(&mut child),
                }
            };
            life.exit = status;
        } else if self.attached {
            while Instant::now() < deadline
                && (self.proxy.closed().is_none() || crate::spawn::process_path(self.pid).is_some())
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        self.proxy.disconnect();
        life.state = WebRuntimeState::Failed("the CEF host session was shut down".into());
        life.exit
    }

    /// Detaches from the host without asking it for anything: what dropping the session does.
    /// The connection closes through [`HostProxy::disconnect`] (no lock, nothing sent), and a
    /// launched child is handed to a reaper, so it never lingers as a zombie while the host
    /// keeps its pages for the next Conn. Idempotent.
    pub fn detach(&self) {
        self.proxy.disconnect();
        let child = {
            let mut life = lock(&self.life);
            if !life.shut_down {
                life.shut_down = true;
                life.state = WebRuntimeState::Failed("the CEF host session was detached".into());
            }
            life.child.take()
        };
        if let Some(child) = child {
            child.reap_eventually();
        }
    }
}

impl Drop for HostSession {
    /// Detaches ([`HostSession::detach`]): never `ShutdownHost`, never a kill.
    fn drop(&mut self) {
        self.detach();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt as _;

    thread_local! {
        /// Runs right after staging, on the launching thread.
        pub(super) static AFTER_STAGE: RefCell<Option<Box<dyn Fn()>>> = RefCell::new(None);
    }

    fn dev_source(root: &Path) -> PathBuf {
        let bundle = root
            .join("Conn Dev.app/Contents/Helpers")
            .join(OFFICIAL_CEF_HOST_APP_NAME);
        let macos = bundle.join("Contents/MacOS");
        std::fs::create_dir_all(&macos).expect("dirs");
        std::fs::write(bundle.join("Contents/Info.plist"), b"<plist/>").expect("plist");
        let marker = root.join("ran");
        let host = macos.join(OFFICIAL_HOST_BIN_NAME);
        std::fs::write(&host, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).expect("host");
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        bundle
    }

    #[test]
    fn a_cancel_after_staging_spawns_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bundle = dev_source(tmp.path());
        let mut command = HostCommand::development(bundle.join("Contents/MacOS/conn-cef-host"));
        command.stage = Some(StageSource::Dev {
            bundle: bundle.clone(),
        });
        assert_eq!(command.staged_bundle(), Some(bundle.as_path()));
        let stage_dir = tmp.path().join("cef/host-staged-dev");
        let mut options = HostOptions::new(tmp.path().join("ns"), tmp.path().join("profile"));
        options.stage_dir = Some(stage_dir.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        options.cancel = Some(Arc::clone(&cancel));
        let flag = Arc::clone(&cancel);
        AFTER_STAGE.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || flag.store(true, Ordering::Release)));
        });
        let result = HostSession::start(&command, &options);
        AFTER_STAGE.with(|hook| hook.borrow_mut().take());
        let err = result.expect_err("cancelled");
        assert!(err.pid().is_none(), "nothing was spawned");
        assert!(
            err.error().to_string().contains("cancelled"),
            "{}",
            err.error()
        );
        assert!(
            stage_dir
                .join(OFFICIAL_CEF_HOST_APP_NAME)
                .join("Contents/MacOS")
                .join(OFFICIAL_HOST_BIN_NAME)
                .is_file(),
            "staging happened first"
        );
        assert!(!tmp.path().join("ran").exists(), "the host never ran");
        assert!(
            crate::spawn::without_test_spawns(|| {
                crate::host_staging::staging_lock_is_free(&stage_dir)
            })
            .expect("probe"),
            "and the launch let go of the staging lock"
        );
    }

    #[test]
    fn a_bundled_development_host_is_staged_and_an_unbundled_one_is_not() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bundle = dev_source(tmp.path());
        let conn_mac = tmp.path().join("Conn Dev.app/Contents/MacOS/conn");
        executable(&conn_mac);
        let none = |_: &str| None;
        let (exe, staged) = dev_host_location(&conn_mac, none).expect("nested");
        assert_eq!(
            staged.as_deref(),
            Some(bundle.as_path()),
            "the nested bundle"
        );
        assert!(
            exe.ends_with("Contents/MacOS/conn-cef-host"),
            "{}",
            exe.display()
        );
        // Unbundled: a sibling, or `CONN_CEF_HOST_BIN`, runs where it is.
        let bin = tmp.path().join("target/debug");
        let loose = bin.join("conn");
        executable(&loose);
        executable(&bin.join(OFFICIAL_HOST_BIN_NAME));
        assert_eq!(dev_host_location(&loose, none).expect("sibling").1, None);
        let custom = tmp.path().join("custom-host");
        executable(&custom);
        let env = |name: &str| (name == HOST_BIN_ENV).then(|| custom.clone().into_os_string());
        assert_eq!(dev_host_location(&conn_mac, env).expect("env").1, None);
    }

    #[test]
    fn stdout_lines_are_exact() {
        assert_eq!(
            parse_stdout_line("DOWNLOADING 0"),
            Some(StdoutLine::Downloading(0))
        );
        assert_eq!(
            parse_stdout_line("DOWNLOADING 100"),
            Some(StdoutLine::Downloading(100))
        );
        for bad in [
            "DOWNLOADING 101",
            "DOWNLOADING -1",
            "DOWNLOADING +5",
            "DOWNLOADING 05",
            "DOWNLOADING 5 ",
            "DOWNLOADING",
            "DOWNLOADING ",
            "downloading 5",
            "READY",
            "READY ",
            "",
            "hello",
        ] {
            assert_eq!(parse_stdout_line(bad), None, "{bad:?}");
        }
        assert_eq!(
            parse_stdout_line("READY /tmp/x/host.sock"),
            Some(StdoutLine::Ready(PathBuf::from("/tmp/x/host.sock")))
        );
    }

    #[test]
    fn the_stderr_tail_is_bounded() {
        let mut tail = Tail::default();
        tail.push(&vec![b'a'; STDERR_TAIL_BYTES]);
        tail.push(b"end");
        let text = tail.text();
        assert_eq!(text.len(), STDERR_TAIL_BYTES);
        assert!(text.ends_with("aend"));
    }

    #[test]
    fn the_stderr_reason_is_the_hosts_last_line_sanitized() {
        for (tail, reason) in [
            ("", None),
            (" \n\n", None),
            ("dyld: no library\n", Some("dyld: no library")),
            (
                "conn-cef-host: --log-file refused: x\nchromium noise\n\
                 conn-cef-host: start CEF: Info.plist was modified\nmore detail\n",
                Some("start CEF: Info.plist was modified"),
            ),
            (
                "conn-cef-host: get https://example.test/?sig=hunter2 token=hunter2\n",
                Some("get [url] [redacted]"),
            ),
        ] {
            assert_eq!(stderr_reason(tail).as_deref(), reason, "{tail:?}");
        }
        // A full tail starts mid-line: what is left of that line is never shown.
        let cut = format!("{}hunter2", "x ".repeat(STDERR_TAIL_BYTES / 2));
        assert_eq!(stderr_reason(&cut), None);
    }

    /// A launch of a host that runs `script` in place of serving.
    pub(crate) fn failed_launch(script: &str) -> LaunchError {
        let tmp = tempfile::tempdir().expect("tempdir");
        let host = tmp.path().join(OFFICIAL_HOST_BIN_NAME);
        executable(&host);
        std::fs::write(&host, format!("#!/bin/sh\n{script}\n")).expect("script");
        let options = HostOptions::new(tmp.path().join("ns"), tmp.path().join("profile"));
        HostSession::start(&HostCommand::development(host), &options).expect_err("no READY")
    }

    #[test]
    fn an_exit_before_ready_names_the_status_and_the_reason() {
        let err = failed_launch(
            "echo 'conn-cef-host: start CEF: token=hunter2' >&2; echo detail >&2; exit 2",
        );
        let want = "the CEF host exited before READY (exit status: 2): start CEF: [redacted]";
        assert!(err.to_string().ends_with(want), "{err}");
        assert!(!err.already_running());
        assert!(err.into_error().to_string().ends_with(want));

        let err = failed_launch("exit 2");
        assert!(
            err.to_string()
                .ends_with("the CEF host exited before READY (exit status: 2)"),
            "nothing is added without a reason: {err}"
        );

        let err = failed_launch("echo 'conn-cef-host: another CEF host' >&2; exit 75");
        assert!(err.already_running(), "{err}");
        assert_eq!(err.exit_status().and_then(|status| status.code()), Some(75));
    }

    fn executable(path: &Path) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, b"#!/bin/sh\n").expect("write");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    #[test]
    fn a_development_host_is_found_by_env_nested_then_sibling() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let macos = tmp.path().join("ConnDev.app/Contents/MacOS");
        let conn_mac = macos.join("conn");
        executable(&conn_mac);
        let none = |_: &str| None;
        assert!(matches!(
            dev_host_exe(&conn_mac, none),
            Err(WebError::NotInstalled)
        ));
        let sibling = macos.join(OFFICIAL_HOST_BIN_NAME);
        executable(&sibling);
        assert_eq!(dev_host_exe(&conn_mac, none).expect("sibling"), sibling);
        let nested = tmp
            .path()
            .join("ConnDev.app/Contents/Helpers")
            .join(OFFICIAL_CEF_HOST_APP_NAME)
            .join("Contents/MacOS")
            .join(OFFICIAL_HOST_BIN_NAME);
        executable(&nested);
        assert_eq!(
            dev_host_exe(&conn_mac, none)
                .expect("nested")
                .canonicalize()
                .expect("canonical"),
            nested.canonicalize().expect("canonical"),
            "the nested host wins over the sibling"
        );
        let custom = tmp.path().join("custom-host");
        executable(&custom);
        let env = |name: &str| (name == HOST_BIN_ENV).then(|| custom.clone().into_os_string());
        assert_eq!(dev_host_exe(&conn_mac, env).expect("env"), custom);
        // An unusable override fails closed, with no fallback.
        for bad in ["relative/host", "/nonexistent/conn-cef-host"] {
            let env = |name: &str| (name == HOST_BIN_ENV).then(|| OsString::from(bad));
            assert!(
                matches!(
                    dev_host_exe(&conn_mac, env),
                    Err(WebError::InvalidArgument(_))
                ),
                "{bad}"
            );
        }
        let plain = tmp.path().join("not-executable");
        std::fs::write(&plain, b"x").expect("write");
        let env = |name: &str| (name == HOST_BIN_ENV).then(|| plain.clone().into_os_string());
        assert!(dev_host_exe(&conn_mac, env).is_err());
    }

    #[test]
    fn a_development_command_carries_the_pinned_identity() {
        let command = HostCommand::development(PathBuf::from("/x/conn-cef-host"));
        assert_eq!(
            command.hello(),
            &Hello::new(PINNED_CEF_ARCHIVE_SHA256, "dev")
        );
        assert_eq!(
            command.requirement(),
            &PeerRequirement::for_role(PeerRole::CefHost)
        );
        assert_eq!(command.channel(), AppChannel::Dev);
    }

    #[test]
    fn a_live_socket_is_refused_and_a_stale_one_left_to_the_host() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("ns");
        prepare_socket_dir(&dir).expect("fresh");
        let mode = std::fs::metadata(&dir).expect("meta").mode() & 0o777;
        assert_eq!(mode, 0o700);
        let socket = dir.join(ipc::SOCKET_FILE);
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        assert!(matches!(
            prepare_socket_dir(&dir),
            Err(WebError::Runtime(_))
        ));
        drop(listener);
        assert!(socket.exists(), "a stale socket file stays behind");
        prepare_socket_dir(&dir).expect("stale");
        assert!(
            socket.exists(),
            "and the launcher never unlinks it: only the host's bind does, under its lock"
        );
        assert!(dir.is_dir(), "nor removes the directory");
    }

    #[test]
    fn a_socket_dir_is_never_repaired() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for mode in [0o755, 0o750, 0o701, 0o1700, 0o2700, 0o4700, 0o500] {
            let dir = tmp.path().join(format!("m{mode:o}"));
            std::fs::create_dir(&dir).expect("mkdir");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).expect("chmod");
            let actual = std::fs::metadata(&dir).expect("meta").mode() & 0o7777;
            if actual == 0o700 {
                // The file system dropped the special bit; nothing to refuse.
                continue;
            }
            assert!(
                matches!(prepare_socket_dir(&dir), Err(WebError::InvalidArgument(_))),
                "mode {actual:o} refused"
            );
            assert_eq!(
                std::fs::metadata(&dir).expect("meta").mode() & 0o7777,
                actual,
                "mode {actual:o} left as it was"
            );
        }
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        assert!(
            matches!(prepare_socket_dir(&link), Err(WebError::InvalidArgument(_))),
            "a symlinked directory is refused"
        );
    }

    #[test]
    fn a_held_host_lock_refuses_the_socket_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("ns");
        let lock = ipc::HostLock::acquire(&dir).expect("lock");
        assert!(
            matches!(prepare_socket_dir(&dir), Err(WebError::Runtime(_))),
            "a held lock means a host is there"
        );
        crate::spawn::drop_lock(lock);
        prepare_socket_dir(&dir).expect("free again");
    }

    #[test]
    fn a_configured_log_file_becomes_a_host_argument() {
        let options = HostOptions::new("/s".into(), "/p".into());
        let command = HostCommand::development("/bin/host".into());
        let flag = OsString::from("--log-file");
        assert!(
            !launch_args(&command, &options).contains(&flag),
            "no log unless configured"
        );
        let command = command.with_log_file(Some("/logs/cef-host.log".into()));
        assert_eq!(command.log_file(), Some(Path::new("/logs/cef-host.log")));
        let args = launch_args(&command, &options);
        let at = args
            .iter()
            .position(|arg| *arg == flag)
            .expect("--log-file");
        assert_eq!(args[at + 1], OsString::from("/logs/cef-host.log"));
        assert_eq!(args[..2], [OsString::from("--backend"), "cef".into()]);
    }

    #[test]
    fn timer_options_become_host_arguments() {
        let mut options = HostOptions::new("/s".into(), "/p".into());
        assert!(options.timer_args().is_empty(), "host defaults by default");
        options.disconnect_grace_ms = Some(250);
        options.idle_exit_ms = Some(0);
        assert_eq!(
            options.timer_args(),
            ["--disconnect-grace-ms", "250", "--idle-exit-ms", "0"]
                .map(OsString::from)
                .to_vec()
        );
    }
}
