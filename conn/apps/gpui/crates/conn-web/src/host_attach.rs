//! [`HostSession::connect_or_start`]: Conn attaches to the host that already serves its
//! socket, replaces one of another build, or launches one.
//!
//! - **Probe.** Nothing on the socket (no `host.sock`, or nobody accepts) is *absent*. Anything
//!   that answers is authenticated before a byte of protocol is read, and classified:
//!   - **Release** requires the command's attach requirement
//!     ([`HostCommand::attach_requirement`]): the Developer ID requirement for
//!     `dev.hardimpact.conn.cef-host` of Conn's team under the hardened runtime, with no code
//!     directory hash pin. Every build stamps its commit into the host bundle's `Info.plist`, so
//!     the hash differs between builds that are otherwise compatible; the frozen `HELLO`
//!     (protocol version, CEF archive digest, channel) decides whether a running host is kept.
//!     A peer that fails the requirement is an imposter, and the start fails closed. An imposter
//!     is never sent `Replaced`. A host this Conn launches itself must still be exactly its
//!     verified build ([`HostCommand::requirement`], pinned; see [`HostSession::launch`]).
//!   - **Dev** requires the command's own requirement (same user), then *all* of: the peer's
//!     executable (`proc_pidpath`) is exactly, canonically, the staged host
//!     (`<stage dir>/Conn CEF Host.app/Contents/MacOS/conn-cef-host`) or the command's
//!     executable; the peer holds the expected profile's `conn-app.lock`
//!     ([`crate::profile_lock::held_by`]: one non-blocking, no-follow open of a regular file of
//!     this user, held, holding the peer's pid); and both the peer's running code directory hash
//!     and the command executable's are known (never a hash of a path name). With a verified
//!     path and identical hashes, an unheld profile permits only a retry. Other proof failures
//!     are refused. Equal hashes, and for a bundled host a staged copy that still matches its
//!     source ([`host_staging::staged_bundle_matches_source`]), are a match; anything else a
//!     mismatch.
//!
//!   A matching peer then gets the bounded, cancellable `HELLO` exchange: a match attaches; a
//!   protocol, archive or channel mismatch is a mismatch too; a host that says it is exiting or
//!   replaced, or ends the connection, is looked at again shortly. A host that already sent
//!   `HostExiting` on the previous session can still answer one last `HELLO`. It counts as
//!   contention until the socket is free or a different incarnation answers.
//! - **Mismatch reboot.** A fresh authenticated connection first revalidates the target (the
//!   same process, still Conn's host and not a match; a successor that matches is attached
//!   to instead, an imposter refused), then sends `SHUTDOWN` (`replaced`) as its first frame and
//!   reads until the host's `SHUTDOWN` (`host_exiting`) or the end of the stream under a
//!   cancellable deadline. Then it waits until `host.lock` is free, the old process is gone and
//!   the staging lock is free, probing the socket throughout so a matching successor another
//!   Conn started is attached to at once.
//! - **Outcome.** Each probe that decides what happens to a running host is reported to the
//!   process's [`set_attach_observer`] observer as an [`AttachNote`]: kept (attached), skipped
//!   (left alone by [`HostSession::connect_existing`]), replaced, launched or absent, with the
//!   host's pid and why. Nothing secret is in it.
//! - **Launch and contention.** With nothing on the socket and its lock free, the host is
//!   staged and launched ([`HostSession::launch`]). A held lock with no socket (a host starting
//!   or leaving), a staged copy another host still runs from ([`host_staging::is_contention`]),
//!   and a launch that lost the lock race (its host exited
//!   [`crate::host_process::EXIT_ALREADY_RUNNING`], or another process answered its socket) send
//!   it back to the probe, which finds the winner, or launches again when the locks are free and
//!   nobody won. All of it within [`HostOptions::contention_budget`].

use super::{ExistingHost, HostCommand, HostOptions, HostSession, LaunchError, StageSource};
use crate::host_staging;
use crate::ipc::{self, Connection, IpcError, PeerRequirement, ReadLimit};
use crate::profile_lock::ProfileError;
use crate::proxy::HostProxy;
use crate::spawn::process_path;
use crate::{
    AppChannel, OFFICIAL_CEF_HOST_APP_NAME, OFFICIAL_HOST_BIN_NAME, WebError, WebRuntimeState,
};
use conn_web_proto::{Preamble, ShutdownReason};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often a wait looks again.
const PROBE_POLL: Duration = Duration::from_millis(50);
/// How long a replaced host may take to acknowledge `Replaced` (or end the connection).
const REPLACE_ACK_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the `SHUTDOWN` (`replaced`) frame may take to write.
const REPLACE_SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// Which attach entry point reported an [`AttachNote`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttachCall {
    /// [`HostSession::connect_existing`]: observe a running host, never disturb it.
    ConnectExisting,
    /// [`HostSession::connect_or_start`]: attach, replace or launch.
    ConnectOrStart,
}

impl AttachCall {
    fn as_str(self) -> &'static str {
        match self {
            Self::ConnectExisting => "connect_existing",
            Self::ConnectOrStart => "connect_or_start",
        }
    }
}

/// What an attach did with the host on the socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachOutcome {
    /// The running host proved itself and sent the expected `HELLO`: it is kept and attached.
    Keep {
        /// The host's process id.
        pid: i32,
    },
    /// A running host was left alone ([`HostSession::connect_existing`] never replaces one).
    Skip {
        /// The host's process id, when it was identified.
        pid: Option<i32>,
        /// Why it was not attached.
        why: String,
    },
    /// Conn's host of another build (another `HELLO`) is being replaced.
    Replace {
        /// The replaced host's process id.
        pid: i32,
        /// Why it is replaced.
        why: String,
    },
    /// Nobody served the socket and a host was launched.
    Launched {
        /// The new host's process id.
        pid: u32,
    },
    /// Nobody served the socket ([`HostSession::connect_existing`]).
    Absent,
}

/// One attach decision, for a log line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachNote {
    /// Which entry point decided.
    pub call: AttachCall,
    /// What it decided.
    pub outcome: AttachOutcome,
}

impl std::fmt::Display for AttachNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let call = self.call.as_str();
        match &self.outcome {
            AttachOutcome::Keep { pid } => {
                write!(f, "cef_host_attach call={call} outcome=keep pid={pid}")
            }
            AttachOutcome::Skip { pid, why } => match pid {
                Some(pid) => write!(
                    f,
                    "cef_host_attach call={call} outcome=skip pid={pid} why={why:?}"
                ),
                None => write!(f, "cef_host_attach call={call} outcome=skip why={why:?}"),
            },
            AttachOutcome::Replace { pid, why } => write!(
                f,
                "cef_host_attach call={call} outcome=replace pid={pid} why={why:?}"
            ),
            AttachOutcome::Launched { pid } => {
                write!(f, "cef_host_attach call={call} outcome=launched pid={pid}")
            }
            AttachOutcome::Absent => write!(f, "cef_host_attach call={call} outcome=absent"),
        }
    }
}

/// Receives every [`AttachNote`] of this process.
pub type AttachObserver = fn(&AttachNote);

static ATTACH_OBSERVER: std::sync::RwLock<Option<AttachObserver>> = std::sync::RwLock::new(None);

/// Sets the function that receives every [`AttachNote`] of this process (Conn logs them to
/// its `handover.log`); `None` stops reporting.
pub fn set_attach_observer(observer: Option<AttachObserver>) {
    *ATTACH_OBSERVER
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = observer;
}

fn report(call: AttachCall, outcome: AttachOutcome) {
    let observer = *ATTACH_OBSERVER
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(observer) = observer {
        observer(&AttachNote { call, outcome });
    }
}

/// What an authenticated peer on the socket is.
enum Auth {
    /// A peer that proved the attach requirement (Release) or every development proof: go on to
    /// the `HELLO`.
    Match(Connection),
    /// Conn's development host of another build.
    Mismatch(Connection, String),
    /// No proven profile holder. Drop the connection without sending a frame.
    Busy(String),
}

/// What the socket holds.
enum Probe {
    /// Nobody serves it.
    Absent,
    /// A matching host, attached.
    Attached(HostSession),
    /// Conn's host of another build, with its process id.
    Mismatch { pid: i32, why: String },
    /// A host is starting, leaving or answered nothing usable: look again shortly.
    Busy(String),
}

/// Whether an I/O failure to reach the socket means nobody serves it.
fn is_absent(err: &IpcError) -> bool {
    match err {
        IpcError::Io(err) => {
            matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) || err.raw_os_error() == Some(libc::ECONNREFUSED)
                || err.raw_os_error() == Some(libc::ENOENT)
        }
        IpcError::Disconnected => true,
        // A peer that left before it could be identified (`LOCAL_PEERTOKEN` on a dead socket).
        IpcError::PeerRejected(ipc::PeerRejection::Credentials(_)) => true,
        _ => false,
    }
}

fn integrity(why: impl Into<String>) -> LaunchError {
    LaunchError::before_spawn(WebError::Integrity(why.into()))
}

fn ipc_error(err: IpcError) -> LaunchError {
    match err {
        IpcError::Cancelled => LaunchError::cancelled(),
        IpcError::InsecureDirectory(why) => {
            LaunchError::before_spawn(WebError::InvalidArgument(why))
        }
        IpcError::Io(err) => LaunchError::before_spawn(WebError::Io(err)),
        other => LaunchError::before_spawn(WebError::Runtime(other.to_string())),
    }
}

/// The staged executable a launch of `command` with `options` runs, when it stages.
fn staged_exe(command: &HostCommand, options: &HostOptions) -> Option<PathBuf> {
    command.stage.as_ref()?;
    let stage_dir = options.stage_dir.as_ref()?;
    Some(
        stage_dir
            .join(OFFICIAL_CEF_HOST_APP_NAME)
            .join("Contents")
            .join("MacOS")
            .join(OFFICIAL_HOST_BIN_NAME),
    )
}

/// Connects to the socket and authenticates and classifies the peer (see the module docs).
/// `Ok(None)`: nobody serves it.
/// `leaving` is a host already sent `Replaced` (see [`authenticate_with`]).
fn authenticate(
    command: &HostCommand,
    options: &HostOptions,
    leaving: Option<i32>,
) -> Result<Option<Auth>, LaunchError> {
    authenticate_with(command, options, leaving, &|requirement| {
        ipc::connect(&options.socket_dir, requirement)
    })
}

/// A connection attempt against a requirement (`ipc::connect` on the socket; tests script it).
type Connector<'a> = dyn Fn(&PeerRequirement) -> Result<Connection, IpcError> + 'a;

/// [`authenticate`] with the connection attempts injected.
///
/// `leaving` is the process id of a host this Conn already authenticated and sent
/// `Replaced`. While it leaves it lets go of its socket, profile and lock in turn, so a
/// connection that reached it just before it stopped accepting can find it no longer holding
/// the profile (or already gone): a development peer with that pid that fails a proof is that
/// host leaving, reported as absent, never an imposter and never attached to.
fn authenticate_with(
    command: &HostCommand,
    options: &HostOptions,
    leaving: Option<i32>,
    connect: &Connector<'_>,
) -> Result<Option<Auth>, LaunchError> {
    match command.channel {
        // Any build of Conn's Developer ID host: its `HELLO` decides (see the module docs).
        AppChannel::Release => match connect(&command.attach_requirement) {
            Ok(conn) => Ok(Some(Auth::Match(conn))),
            Err(err) if is_absent(&err) => Ok(None),
            Err(IpcError::PeerRejected(why)) => Err(integrity(format!(
                "the process on the CEF host socket is not Conn's host: {why}"
            ))),
            Err(err) => Err(ipc_error(err)),
        },
        AppChannel::Dev => {
            let conn = match connect(&command.requirement) {
                Ok(conn) => conn,
                Err(err) if is_absent(&err) => return Ok(None),
                Err(IpcError::PeerRejected(why)) => {
                    return Err(integrity(format!(
                        "the process on the CEF host socket is not Conn's host: {why}"
                    )));
                }
                Err(err) => return Err(ipc_error(err)),
            };
            let mut facts = DevFacts::gather(command, options, conn.peer());
            // Hashing the staged copy is the costly check: only for a peer that proved the rest.
            if facts.verdict() == Ok(DevVerdict::Match) {
                facts.staged_fresh = staged_freshness(command, options);
            }
            // The outgoing process may have dropped its profile lock or executable
            // during the proof. Never replace it or send a frame on a failed proof.
            let pid = conn.peer().pid;
            let auth = facts.authenticate(conn, leaving);
            if !matches!(auth, Ok(Some(Auth::Match(_))))
                && options.departing.is_some_and(|host| host.matches(pid))
            {
                return Ok(Some(Auth::Busy(format!("CEF host {pid} is exiting"))));
            }
            auth
        }
    }
}

/// The canonical form of `path`, when it exists.
fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// What a development peer proved, gathered once and judged by [`DevFacts::verdict`].
#[derive(Debug)]
struct DevFacts {
    pid: i32,
    /// The peer's executable, canonical.
    running: Option<PathBuf>,
    /// The executables it may run, canonical: the staged copy and the command's own.
    allowed: Vec<PathBuf>,
    /// Whether it holds the expected profile's lock, or why not.
    profile: Result<(), ProfileError>,
    /// The code directory hash of the peer's running code.
    peer_cdhash: Option<Vec<u8>>,
    /// The code directory hash of the command's executable on disk.
    expected_cdhash: Option<Vec<u8>>,
    /// For a bundled host: whether the staged copy still matches its source.
    staged_fresh: Option<Result<bool, String>>,
}

/// For a bundled development host: whether its staged copy still matches its source.
fn staged_freshness(command: &HostCommand, options: &HostOptions) -> Option<Result<bool, String>> {
    match (command.stage.as_ref(), options.stage_dir.as_ref()) {
        (Some(StageSource::Dev { bundle }), Some(stage_dir)) => Some(
            host_staging::staged_bundle_matches_source(bundle, stage_dir)
                .map_err(|err| err.to_string()),
        ),
        _ => None,
    }
}

/// What the development proofs permit. Only a verified holder can match or mismatch.
#[derive(Debug, PartialEq, Eq)]
enum DevVerdict {
    Match,
    Mismatch(&'static str),
    Busy(String),
}

impl DevFacts {
    fn gather(command: &HostCommand, options: &HostOptions, peer: &ipc::PeerIdentity) -> Self {
        let pid = u32::try_from(peer.pid).ok();
        Self {
            pid: peer.pid,
            running: pid.and_then(process_path).and_then(|path| canonical(&path)),
            allowed: staged_exe(command, options)
                .into_iter()
                .chain(std::iter::once(command.exe.clone()))
                .filter_map(|path| canonical(&path))
                .collect(),
            profile: pid.map_or_else(
                || Err(ProfileError::Invalid("no valid pid".to_owned())),
                |pid| crate::profile_lock::held_by(&options.profile_dir, pid),
            ),
            peer_cdhash: peer.cdhash.clone(),
            expected_cdhash: ipc::executable_cdhash(&command.exe),
            // Filled in only once everything else matched (see `authenticate_with`).
            staged_fresh: None,
        }
    }

    fn authenticate(
        &self,
        conn: Connection,
        leaving: Option<i32>,
    ) -> Result<Option<Auth>, LaunchError> {
        match self.verdict() {
            Ok(DevVerdict::Busy(why)) => Ok(Some(Auth::Busy(why))),
            Ok(DevVerdict::Match) => Ok(Some(Auth::Match(conn))),
            Ok(DevVerdict::Mismatch(why)) => Ok(Some(Auth::Mismatch(conn, why.to_owned()))),
            Err(_) if leaving == Some(conn.peer().pid) => Ok(None),
            Err(why) => Err(integrity(why)),
        }
    }

    /// A profile can become free between connecting and checking its lock. Only retry
    /// that case for the exact executable with both hashes known and equal.
    fn verdict(&self) -> Result<DevVerdict, String> {
        let pid = self.pid;
        let Some(running) = &self.running else {
            return Err(format!("the CEF host peer {pid} has no executable path"));
        };
        if !self.allowed.contains(running) {
            return Err(format!(
                "the CEF host peer {pid} runs {}, not this Conn's host",
                running.display()
            ));
        }
        // Never a hash of a path name: an unknown hash is no proof.
        let (Some(peer), Some(expected)) = (&self.peer_cdhash, &self.expected_cdhash) else {
            return Err(format!(
                "the code directory hash of the CEF host peer {pid} or of its executable is \
                 unknown"
            ));
        };
        if let Err(why) = &self.profile {
            let message =
                format!("the CEF host peer {pid} does not hold the expected profile: {why}");
            return if peer == expected && matches!(why, ProfileError::Unheld(_)) {
                Ok(DevVerdict::Busy(message))
            } else {
                Err(message)
            };
        }
        if peer != expected {
            return Ok(DevVerdict::Mismatch("the CEF host runs another build"));
        }
        match &self.staged_fresh {
            None | Some(Ok(true)) => Ok(DevVerdict::Match),
            Some(Ok(false)) => Ok(DevVerdict::Mismatch("the staged CEF host is stale")),
            Some(Err(why)) => Err(format!("the staged CEF host cannot be checked: {why}")),
        }
    }
}

/// Whether a `HELLO` refusal means another build.
fn is_build_mismatch(reason: ShutdownReason) -> bool {
    matches!(
        reason,
        ShutdownReason::ProtocolMismatch
            | ShutdownReason::ArchiveMismatch
            | ShutdownReason::ChannelMismatch
    )
}

/// Looks at the socket once. `leaving` is a host already sent `Replaced` (see
/// [`authenticate_with`]).
fn probe(
    command: &HostCommand,
    options: &HostOptions,
    leaving: Option<i32>,
    budget: Instant,
) -> Result<Probe, LaunchError> {
    probe_with(command, options, leaving, budget, &|requirement| {
        ipc::connect(&options.socket_dir, requirement)
    })
}

/// [`probe`] with the connection attempts injected.
fn probe_with(
    command: &HostCommand,
    options: &HostOptions,
    leaving: Option<i32>,
    budget: Instant,
    connect: &Connector<'_>,
) -> Result<Probe, LaunchError> {
    if options.cancelled() {
        return Err(LaunchError::cancelled());
    }
    let mut conn = match authenticate_with(command, options, leaving, connect)? {
        None => return Ok(Probe::Absent),
        Some(Auth::Busy(why)) => return Ok(Probe::Busy(why)),
        Some(Auth::Mismatch(conn, why)) => {
            return Ok(Probe::Mismatch {
                pid: conn.peer().pid,
                why,
            });
        }
        Some(Auth::Match(conn)) => conn,
    };
    let pid = conn.peer().pid;
    // Capture identity before the handshake. The old acceptor can answer HELLO
    // and exit before we read the reply. Never turn that socket into a proxy.
    let departing = options.departing.is_some_and(|host| host.matches(pid));
    let deadline = if departing {
        budget.min(Instant::now() + PROBE_POLL)
    } else {
        (Instant::now() + super::HANDSHAKE_TIMEOUT).min(budget)
    };
    let limit = ReadLimit::new(deadline, options.cancel.as_deref());
    match conn.handshake_limited(&command.hello, limit) {
        Err(IpcError::Cancelled) => Err(LaunchError::cancelled()),
        _ if departing => Ok(Probe::Busy(format!("CEF host {pid} is exiting"))),
        Ok(()) => {
            let proxy = HostProxy::from_connection(conn)
                .map_err(|err| LaunchError::before_spawn(WebError::Runtime(err.to_string())))?;
            Ok(Probe::Attached(HostSession::attached(proxy, options)))
        }
        Err(IpcError::Handshake(reason) | IpcError::PeerShutdown(reason))
            if is_build_mismatch(reason) =>
        {
            Ok(Probe::Mismatch {
                pid,
                why: format!("the CEF host speaks another HELLO ({reason:?})"),
            })
        }
        Err(err) => Ok(Probe::Busy(format!("the CEF host did not attach: {err}"))),
    }
}

/// How a mismatch reboot ended.
enum Reboot {
    /// A matching successor serves, attached.
    Attached(HostSession),
    /// The old host is gone and the locks are free (or something else now serves): probe again.
    Again,
    /// Revalidation found no proven holder. Retry under the original contention budget.
    Busy(String),
}

/// Replaces the mismatched host `target` (see the module docs).
fn reboot(
    command: &HostCommand,
    options: &HostOptions,
    target: i32,
    budget: Instant,
) -> Result<Reboot, LaunchError> {
    // A fresh connection: is it still the same mismatched host?
    match authenticate(command, options, None)? {
        None => {}
        Some(Auth::Busy(why)) => return Ok(Reboot::Busy(why)),
        Some(Auth::Mismatch(conn, _) | Auth::Match(conn)) if conn.peer().pid != target => {
            // Someone else serves now: look at it afresh.
            return Ok(Reboot::Again);
        }
        Some(Auth::Match(conn) | Auth::Mismatch(conn, _)) => replace(conn, options)?,
    }
    wait_for_exit(command, options, target, budget)
}

/// Sends the first-frame `SHUTDOWN` (`replaced`) on `conn` and reads until the host acknowledges
/// with its own `SHUTDOWN` or ends the connection, under a cancellable deadline.
fn replace(mut conn: Connection, options: &HostOptions) -> Result<(), LaunchError> {
    conn.set_write_timeout(Some(REPLACE_SEND_TIMEOUT));
    if conn.send_shutdown(ShutdownReason::Replaced).is_err() {
        // Gone already; the wait below finds out.
        return Ok(());
    }
    let limit = ReadLimit::new(
        Instant::now() + REPLACE_ACK_TIMEOUT,
        options.cancel.as_deref(),
    );
    loop {
        match conn.recv_limited(limit) {
            Ok(received) => {
                if let Ok(Preamble::Shutdown { .. }) =
                    conn_web_proto::decode::<Preamble>(&received.payload)
                {
                    return Ok(());
                }
            }
            Err(IpcError::Cancelled) => return Err(LaunchError::cancelled()),
            // The end of the stream, a timeout or a broken frame: the wait decides.
            Err(_) => return Ok(()),
        }
    }
}

/// Whether process `pid` still exists.
fn alive(pid: i32) -> bool {
    u32::try_from(pid).is_ok_and(|pid| process_path(pid).is_some())
}

/// Waits until the replaced host `target` is gone: `host.lock` free, the process gone, and the
/// staging lock free, probing the socket throughout so a matching successor is attached to at
/// once.
fn wait_for_exit(
    command: &HostCommand,
    options: &HostOptions,
    target: i32,
    budget: Instant,
) -> Result<Reboot, LaunchError> {
    loop {
        match probe(command, options, Some(target), budget)? {
            Probe::Attached(session) => return Ok(Reboot::Attached(session)),
            Probe::Mismatch { pid, .. } if pid != target => return Ok(Reboot::Again),
            Probe::Absent | Probe::Busy(_) | Probe::Mismatch { .. } => {}
        }
        let lock_free = !ipc::host_lock_is_held(&options.socket_dir).map_err(ipc_error)?;
        let staging_free = match &options.stage_dir {
            Some(stage_dir) if command.stage.is_some() => {
                host_staging::staging_lock_is_free(stage_dir).map_err(LaunchError::before_spawn)?
            }
            _ => true,
        };
        if lock_free && !alive(target) && staging_free {
            return Ok(Reboot::Again);
        }
        if Instant::now() >= budget {
            return Err(LaunchError::before_spawn(WebError::Runtime(format!(
                "the replaced CEF host {target} did not exit in time"
            ))));
        }
        std::thread::sleep(PROBE_POLL);
    }
}

/// See [`HostSession::connect_or_start`] and the module docs.
pub(super) fn connect_or_start(
    command: &HostCommand,
    options: &HostOptions,
    progress: &mut dyn FnMut(WebRuntimeState),
) -> Result<HostSession, LaunchError> {
    let budget = Instant::now() + options.contention_budget;
    loop {
        let last: String;
        if options.cancelled() {
            return Err(LaunchError::cancelled());
        }
        ipc::ensure_private_dir(&options.socket_dir).map_err(ipc_error)?;
        match probe(command, options, None, budget)? {
            Probe::Attached(session) => {
                report(
                    AttachCall::ConnectOrStart,
                    AttachOutcome::Keep {
                        pid: session.proxy().peer().pid,
                    },
                );
                progress(WebRuntimeState::Running);
                return Ok(session);
            }
            Probe::Mismatch { pid, why } => {
                tracing::info!(pid, "replacing the CEF host: {why}");
                report(
                    AttachCall::ConnectOrStart,
                    AttachOutcome::Replace { pid, why },
                );
                match reboot(command, options, pid, budget)? {
                    Reboot::Attached(session) => {
                        report(
                            AttachCall::ConnectOrStart,
                            AttachOutcome::Keep {
                                pid: session.proxy().peer().pid,
                            },
                        );
                        progress(WebRuntimeState::Running);
                        return Ok(session);
                    }
                    Reboot::Again => continue,
                    Reboot::Busy(why) => last = why,
                }
            }
            Probe::Busy(why) => last = why,
            Probe::Absent => {
                if ipc::host_lock_is_held(&options.socket_dir).map_err(ipc_error)? {
                    last = "a CEF host holds the socket directory but does not answer yet".into();
                } else {
                    match HostSession::launch(command, options, progress) {
                        Ok(session) => {
                            report(
                                AttachCall::ConnectOrStart,
                                AttachOutcome::Launched { pid: session.pid() },
                            );
                            return Ok(session);
                        }
                        Err(err) if err.already_running() || err.lost_race() => {
                            last = err.to_string();
                        }
                        Err(err) if host_staging::is_contention(err.error()) => {
                            last = err.to_string();
                        }
                        Err(err) => return Err(err),
                    }
                    // Look for the winner at once.
                    if Instant::now() < budget {
                        continue;
                    }
                }
            }
        }
        if Instant::now() >= budget {
            return Err(LaunchError::before_spawn(WebError::Runtime(format!(
                "the CEF host could not be reached or started in {:?}: {last}",
                options.contention_budget
            ))));
        }
        std::thread::sleep(PROBE_POLL.min(budget.saturating_duration_since(Instant::now())));
    }
}

/// See [`HostSession::connect_existing`]: one probe, never a launch or a replacement.
pub(super) fn connect_existing(
    command: &HostCommand,
    options: &HostOptions,
) -> Result<ExistingHost<HostSession>, LaunchError> {
    if options.cancelled() {
        return Err(LaunchError::cancelled());
    }
    let call = AttachCall::ConnectExisting;
    match probe(
        command,
        options,
        None,
        Instant::now() + super::HANDSHAKE_TIMEOUT,
    )? {
        Probe::Attached(session) => {
            report(
                call,
                AttachOutcome::Keep {
                    pid: session.proxy().peer().pid,
                },
            );
            Ok(ExistingHost::Attached(session))
        }
        // A mismatched host is never sent `Replaced`; its connection only closes.
        Probe::Mismatch { pid, why } => {
            report(
                call,
                AttachOutcome::Skip {
                    pid: Some(pid),
                    why,
                },
            );
            Ok(ExistingHost::OtherBuild)
        }
        Probe::Busy(why) => {
            report(
                call,
                AttachOutcome::Skip {
                    pid: None,
                    why: why.clone(),
                },
            );
            Ok(ExistingHost::Busy(why))
        }
        Probe::Absent => {
            report(call, AttachOutcome::Absent);
            Ok(ExistingHost::Absent)
        }
    }
}

#[cfg(test)]
#[path = "host_attach_tests.rs"]
mod tests;
