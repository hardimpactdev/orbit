//! Conn's side of the persistent web-panel service (`conn-panel-service`): the lazy
//! [`PanelServiceRuntime`], the session ledger a later Conn recovers from, the host
//! compatibility fingerprint, and the reattachment decisions.
//!
//! - **Lazy start.** Nothing runs until a panel that needs a bridge asks ([`request`], from a
//!   [`crate::web_panel::WebPanelConfig::needs_bridge`] panel). Plain Browser tabs, Radar, panels
//!   without a bridge, and quitting never start the service. The connection is made off the GPUI
//!   thread, cancellably.
//! - **Hold.** While another Conn still owns the service (an update handover), [`hold`]
//!   keeps this one from connecting at all: connecting would supersede the outgoing shell, and a
//!   cancelled or refused handover must leave that shell and its service untouched. Whatever was
//!   asked meanwhile runs on [`release_hold`].
//! - **Recovery.** After a restart ([`prepare_after_launch`]) and after a handover
//!   ([`release_hold`]) Conn looks for a service an earlier Conn left running, without
//!   ever starting one ([`PanelServiceClient::connect_existing`]). Both triggers coalesce into one
//!   pass, which raises the recovery generation once; the app then reattaches its open and parked
//!   panels ([`plan_recovery`]) before their sessions' disconnect grace ends.
//! - **Quit.** [`crate::runtime_warmup::HostQuitMode::apply`] detaches ([`detach_if_started`])
//!   for an update restart or a completed handover, and shuts the service down
//!   ([`shutdown_if_started`]) for every other quit. Neither starts anything.
//! - **Full duplex.** A connected link is split ([`ServiceLink::split`]): a reader thread blocks
//!   on the next whole message, with no deadline that could cut a frame, and a writer thread
//!   blocks on the outbound queue. Either one's failure closes the connection for both and is
//!   reported once, as [`RuntimeEvent::Lost`]. One event lock orders every event a connection
//!   produces: its `Connected` before its messages, no message after its `Lost`, and its `Lost`
//!   before the next connection's `Connected`.
//! - **Connection fencing.** Each connection has its own [`ConnectionId`]. `Connected` names it,
//!   and every message carries a [`ReplyHandle`] bound to the connection it was read from, taken
//!   before the message is queued for the app. [`PanelServiceRuntime::send_on`] sends only while
//!   that connection is the live one, so an answer or a session command never reaches a service
//!   (or a connection) it was not meant for.
//! - **Failures.** A spawning connection that fails (the service, its link, or a thread could not
//!   start) is reported as [`RuntimeEvent::ConnectFailed`], so whatever waits for it settles.
//! - **Diagnostics.** A service this process starts keeps its lifecycle log where
//!   [`PanelServiceRuntime::set_service_log_file`] says, and every lost connection is reported to
//!   the [`PanelServiceRuntime::set_lost_hook`] hook as fixed categories ([`LostReport`]).
//!
//! Release builds start only the verified `Contents/MacOS/conn-panel-service` of their own
//! official bundle. Development builds take `CONN_PANEL_SERVICE_BIN`, else the service beside
//! their executable, in a socket directory of their own for each executable and profile.

use conn_panel_service::client::{
    ClientControl, ClientError, ClientOptions, ClientReader, ClientWriter, PanelServiceClient,
    SplitClient,
};
use conn_panel_service::daemon::WRITE_TIMEOUT;
pub use conn_panel_service_proto::{
    BridgeSessionId, CefHostIncarnation, McpContextConfig, McpEditorScope, ServiceToShell,
    SessionCapabilities, SessionConfig, SessionSnapshot, ShellToService,
};
use conn_web::AppChannel;
use conn_web::ipc::{IpcError, ReadLimit};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// How long a recovery pass looks for a running service.
const RECOVERY_BUDGET: Duration = Duration::from_secs(3);
/// How long a quit waits for a connection under way to end.
const CANCEL_WAIT: Duration = Duration::from_secs(5);
/// How long a shutdown waits for the service to answer `ShutdownService` (`ServiceExiting`, or
/// the end of the stream) before it closes the connection and waits for the process.
const SHUTDOWN_ACK: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// Links and connectors
// ---------------------------------------------------------------------------------------------

/// A link failure, reduced to a fixed category that is safe to log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkErrorKind {
    /// The service closed the connection, or it was closed here.
    Disconnected,
    /// A deadline passed (a write the service did not take in time).
    TimedOut,
    /// A wait was cancelled.
    Cancelled,
    /// A message that could not be encoded or decoded.
    Codec,
    /// An ill-formed frame.
    Malformed,
    /// An operating-system error.
    Io,
    /// Anything else.
    Other,
}

impl LinkErrorKind {
    /// The fixed label a log line carries.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Codec => "codec",
            Self::Malformed => "malformed",
            Self::Io => "io",
            Self::Other => "other",
        }
    }
}

/// Why a link ended: the service is gone, or the connection to it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkError {
    /// What kind of failure; the only part that is ever logged.
    pub kind: LinkErrorKind,
    /// The failure's text, for [`PanelServiceRuntime::failure`] only.
    pub why: String,
}

impl LinkError {
    /// A failure of `kind`, described by `why`.
    #[must_use]
    pub fn new(kind: LinkErrorKind, why: impl Into<String>) -> Self {
        Self {
            kind,
            why: why.into(),
        }
    }
}

/// The receiving half of a split link, owned by the runtime's reader thread.
pub trait LinkReader: Send {
    /// Waits as long as it takes for the next whole message.
    ///
    /// # Errors
    ///
    /// Why the link ended: the connection is gone then, for both halves.
    fn recv(&mut self) -> Result<ServiceToShell, LinkError>;
}

/// The sending half of a split link, owned by the runtime's writer thread.
pub trait LinkWriter: Send {
    /// Sends `command`, written whole within the link's write timeout.
    ///
    /// # Errors
    ///
    /// Why it could not be sent; the link is gone then.
    fn send(&mut self, command: &ShellToService) -> Result<(), LinkError>;
}

/// What the runtime keeps of a split link besides its halves.
pub trait LinkControl: Send + Sync {
    /// Closes the connection both ways at once, from any thread: a blocked read or write ends.
    /// Idempotent.
    fn disconnect(&self);
    /// Closes the connection, then waits for a service asked to stop to exit (killing one this
    /// process spawned after its exit grace).
    fn wait_exit(&self);
}

/// A link split for its reader and writer threads ([`ServiceLink::split`]).
pub struct LinkHalves {
    /// For the reader thread.
    pub reader: Box<dyn LinkReader>,
    /// For the writer thread.
    pub writer: Box<dyn LinkWriter>,
    /// For the runtime.
    pub control: Box<dyn LinkControl>,
}

impl std::fmt::Debug for LinkHalves {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkHalves").finish_non_exhaustive()
    }
}

/// One connection to a service.
pub trait ServiceLink: Send {
    /// The service's process id.
    fn service_pid(&self) -> u32;
    /// Splits the link for a dedicated reader thread and a dedicated writer thread.
    ///
    /// # Errors
    ///
    /// Why it could not be split; the link is closed then.
    fn split(self: Box<Self>) -> Result<LinkHalves, LinkError>;
    /// Lets go of the service and leaves it running. For a link that was never split (a
    /// connection that settled after a quit).
    fn detach(self: Box<Self>);
    /// Stops the service. For a link that was never split.
    fn shutdown(self: Box<Self>);
}

/// How a runtime reaches a service.
pub trait Connector: Send + Sync {
    /// Attaches to the service, or starts one.
    ///
    /// # Errors
    ///
    /// Why no service could be reached.
    fn connect_or_start(&self, cancel: &AtomicBool) -> Result<Box<dyn ServiceLink>, String>;
    /// Attaches to a service that runs already, never starting or replacing one.
    ///
    /// # Errors
    ///
    /// Why the probe failed; `Ok(None)` when none runs.
    fn connect_existing(&self, cancel: &AtomicBool)
    -> Result<Option<Box<dyn ServiceLink>>, String>;
}

/// A client failure as a [`LinkError`].
fn link_error(err: &ClientError) -> LinkError {
    let kind = match err {
        ClientError::Disconnected => LinkErrorKind::Disconnected,
        ClientError::TimedOut(_) => LinkErrorKind::TimedOut,
        ClientError::Cancelled => LinkErrorKind::Cancelled,
        ClientError::Codec(_) => LinkErrorKind::Codec,
        ClientError::Ipc(IpcError::Malformed(_)) => LinkErrorKind::Malformed,
        ClientError::Ipc(IpcError::Codec(_)) => LinkErrorKind::Codec,
        ClientError::Ipc(IpcError::Io(_)) => LinkErrorKind::Io,
        _ => LinkErrorKind::Other,
    };
    LinkError::new(kind, err.to_string())
}

impl LinkReader for ClientReader {
    fn recv(&mut self) -> Result<ServiceToShell, LinkError> {
        ClientReader::recv(self).map_err(|err| link_error(&err))
    }
}

impl LinkWriter for ClientWriter {
    fn send(&mut self, command: &ShellToService) -> Result<(), LinkError> {
        ClientWriter::send(self, command).map_err(|err| link_error(&err))
    }
}

impl LinkControl for ClientControl {
    fn disconnect(&self) {
        ClientControl::disconnect(self);
    }

    fn wait_exit(&self) {
        if let Err(err) = ClientControl::wait_exit(self) {
            log::warn!(
                "the panel service did not shut down cleanly ({})",
                link_error(&err).kind.label()
            );
        }
    }
}

impl ServiceLink for PanelServiceClient {
    fn service_pid(&self) -> u32 {
        PanelServiceClient::service_pid(self)
    }

    fn split(self: Box<Self>) -> Result<LinkHalves, LinkError> {
        let SplitClient {
            reader,
            writer,
            control,
        } = PanelServiceClient::split(*self).map_err(|err| link_error(&err))?;
        Ok(LinkHalves {
            reader: Box::new(reader),
            writer: Box::new(writer),
            control: Box::new(control),
        })
    }

    fn detach(self: Box<Self>) {
        PanelServiceClient::detach(*self);
    }

    fn shutdown(self: Box<Self>) {
        if let Err(err) =
            PanelServiceClient::shutdown(*self, ReadLimit::new(Instant::now() + SHUTDOWN_ACK, None))
        {
            log::warn!(
                "the panel service did not shut down cleanly ({})",
                link_error(&err).kind.label()
            );
        }
    }
}

/// The real service: [`ClientOptions`] for this Conn's executable.
#[derive(Debug)]
pub struct ClientConnector {
    options: ClientOptions,
}

impl ClientConnector {
    /// The service this Conn, running from `exe`, may use; `Ok(None)` when it has none (an
    /// official bundle from before the service, or a development build without one beside it).
    ///
    /// # Errors
    ///
    /// Why the bundle's service does not verify, or its socket directory can't be used.
    pub fn for_conn_mac(exe: &Path) -> Result<Option<Self>, String> {
        let channel = AppChannel::for_build();
        let Some(executable) = service_executable(exe, channel, &|name| std::env::var_os(name))?
        else {
            return Ok(None);
        };
        let socket_dir = match channel {
            AppChannel::Release => {
                conn_panel_service::channel::default_socket_dir(channel, &executable)
                    .map_err(|err| err.to_string())?
            }
            AppChannel::Dev => {
                let profile = channel.profile_dir().map_err(|err| err.to_string())?;
                dev_socket_dir(&executable, &profile, conn_web::ipc::own_euid())?
            }
        };
        Ok(Some(Self {
            options: ClientOptions::with_socket_dir(executable, socket_dir, channel),
        }))
    }

    /// The options it connects with.
    #[must_use]
    pub fn options(&self) -> &ClientOptions {
        &self.options
    }

    /// This connector with a service it starts keeping its lifecycle log at `path`.
    #[must_use]
    pub fn with_log_file(mut self, path: Option<PathBuf>) -> Self {
        self.options.log_file = path;
        self
    }
}

impl Connector for ClientConnector {
    fn connect_or_start(&self, cancel: &AtomicBool) -> Result<Box<dyn ServiceLink>, String> {
        PanelServiceClient::connect_or_start(
            &self.options,
            ReadLimit::new(
                Instant::now() + conn_panel_service::client::DEFAULT_CONNECT_BUDGET,
                Some(cancel),
            ),
        )
        .map(|client| Box::new(client) as Box<dyn ServiceLink>)
        .map_err(|err| err.to_string())
    }

    fn connect_existing(
        &self,
        cancel: &AtomicBool,
    ) -> Result<Option<Box<dyn ServiceLink>>, String> {
        PanelServiceClient::connect_existing(
            &self.options,
            ReadLimit::new(Instant::now() + RECOVERY_BUDGET, Some(cancel)),
        )
        .map(|client| client.map(|client| Box::new(client) as Box<dyn ServiceLink>))
        .map_err(|err| err.to_string())
    }
}

/// The service executable a Conn running from `exe` uses in `channel`:
///
/// - **Release:** only the verified `Contents/MacOS/conn-panel-service` of its own official
///   bundle (`None` for an official bundle from before the service, and for anything that is not
///   an official bundle);
/// - **Dev:** `CONN_PANEL_SERVICE_BIN` when it names a file, else `conn-panel-service` beside
///   `exe`, else `None`.
///
/// # Errors
///
/// Why an official bundle's service does not verify.
pub fn service_executable(
    exe: &Path,
    channel: AppChannel,
    env: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<Option<PathBuf>, String> {
    match channel {
        AppChannel::Release => release_service_executable(exe),
        AppChannel::Dev => {
            if let Some(path) = env("CONN_PANEL_SERVICE_BIN").map(PathBuf::from)
                && path.is_file()
            {
                return Ok(Some(path));
            }
            let beside = exe.with_file_name(conn_panel_service_bin_name());
            Ok(beside.is_file().then_some(beside))
        }
    }
}

const fn conn_panel_service_bin_name() -> &'static str {
    "conn-panel-service"
}

#[cfg(target_os = "macos")]
fn release_service_executable(exe: &Path) -> Result<Option<PathBuf>, String> {
    match conn_web::verify_official_panel_service(exe) {
        Ok(conn_web::OfficialPanelService::Verified { exe, .. }) => Ok(Some(exe)),
        Ok(conn_web::OfficialPanelService::Absent | conn_web::OfficialPanelService::Dev) => {
            Ok(None)
        }
        Err(err) => Err(err.to_string()),
    }
}

#[cfg(not(target_os = "macos"))]
fn release_service_executable(_exe: &Path) -> Result<Option<PathBuf>, String> {
    Ok(None)
}

/// A development service's socket directory: `/tmp/cps-<uid>-<16 hex>`, the hex taken from the
/// SHA-256 of the executable's canonical path and the profile directory, so each checkout and
/// each development profile gets a service of its own.
///
/// # Errors
///
/// When the executable does not resolve or the socket path would be too long.
pub fn dev_socket_dir(executable: &Path, profile: &Path, uid: u32) -> Result<PathBuf, String> {
    let canonical = std::fs::canonicalize(executable).map_err(|err| err.to_string())?;
    let profile =
        conn_web::host_runtime::normalize_unborn(profile).map_err(|err| err.to_string())?;
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_os_str().as_encoded_bytes());
    hasher.update([0]);
    hasher.update(profile.as_os_str().as_encoded_bytes());
    let tag: String = hasher
        .finalize()
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let dir = PathBuf::from(format!("/tmp/cps-{uid}-{tag}"));
    conn_panel_service::channel::check_socket_path(&dir).map_err(|err| err.to_string())?;
    Ok(dir)
}

// ---------------------------------------------------------------------------------------------
// The runtime
// ---------------------------------------------------------------------------------------------

/// One connection to the service, numbered by the transport that made it. A new connection,
/// to the same service or another, always gets a new id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionId(pub u64);

/// Where the answer to one message goes: the connection the message was read from, bound when
/// it was read (before it was queued for the app). An answer sent after that connection ended
/// is dropped, never delivered to a later connection or another service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReplyHandle {
    connection: ConnectionId,
}

impl ReplyHandle {
    /// The handle of a message read from `connection`.
    #[must_use]
    pub const fn on(connection: ConnectionId) -> Self {
        Self { connection }
    }

    /// The connection answers go to.
    #[must_use]
    pub const fn connection(self) -> ConnectionId {
        self.connection
    }
}

/// What the runtime tells its listeners.
#[derive(Clone, Debug, PartialEq)]
pub enum RuntimeEvent {
    /// A service is connected: one this process started (`recovered == false`), or one an
    /// earlier Conn left running that a recovery pass found (`recovered == true`).
    Connected {
        /// Whether a recovery pass found it.
        recovered: bool,
        /// The connection.
        connection: ConnectionId,
    },
    /// A recovery pass found no service: nothing is left to reattach.
    NothingToRecover,
    /// A connection that would have started the service failed: nothing is connected, and
    /// what waited for a connection must settle.
    ConnectFailed,
    /// The connection ended. The service may have died, or only the connection: sessions of a
    /// service that survives wait out their grace for this shell to attach them again.
    Lost,
    /// A message from the service, with where its answer goes.
    Message(ServiceToShell, ReplyHandle),
}

type Listener = Arc<dyn Fn(&RuntimeEvent) + Send + Sync>;

/// Which half of a connection ended it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LostSide {
    /// The reader: the service closed the connection or sent something malformed.
    ReaderEnded,
    /// The writer: a command could not be written in time.
    WriterFailed,
}

impl LostSide {
    /// The fixed label a log line carries.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ReaderEnded => "reader_ended",
            Self::WriterFailed => "writer_failed",
        }
    }
}

/// A lost connection, as fixed categories only: nothing the service sent, no path, no URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LostReport {
    /// The service's process id.
    pub pid: u32,
    /// Which half ended it.
    pub side: LostSide,
    /// The failure's category.
    pub kind: LinkErrorKind,
}

/// Told of every connection the runtime lost ([`PanelServiceRuntime::set_lost_hook`]).
pub type LostHook = Arc<dyn Fn(&LostReport) + Send + Sync>;

/// How this process leaves the service when it quits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceQuit {
    /// Stop it: an explicit quit.
    Shutdown,
    /// Leave it for the next Conn: an update restart or a completed handover.
    Detach,
}

enum Phase {
    Idle,
    Connecting {
        cancel: Arc<AtomicBool>,
        spawning: bool,
    },
    Running(Arc<Live>),
    Failed(String),
}

struct State {
    phase: Phase,
    held: bool,
    /// A panel asked for the service while held.
    wanted: bool,
    /// A recovery pass was asked for while held, or while a connection was under way.
    recovery_wanted: bool,
    quitting: Option<ServiceQuit>,
}

/// The process's one connection to the service.
pub struct PanelServiceRuntime {
    state: Mutex<State>,
    changed: Condvar,
    connector: Mutex<Option<Arc<dyn Connector>>>,
    /// Raised by one each time a recovery pass found a service and the app should reattach.
    recovery_generation: AtomicU64,
    /// How many spawning connections were begun.
    spawn_attempts: AtomicU64,
    /// How many recovery passes were begun.
    recovery_attempts: AtomicU64,
    /// Listeners of every runtime event.
    listeners: Mutex<Vec<Listener>>,
    /// Orders every event: taken before `state` by whatever emits, and held across the emit.
    events: Mutex<()>,
    /// The lifecycle log of a service this process starts.
    service_log_file: Mutex<Option<PathBuf>>,
    /// Told of every lost connection.
    lost_hook: Mutex<Option<LostHook>>,
    /// Link reader and writer threads running now.
    link_threads: AtomicUsize,
    /// The next connection's id.
    next_connection: AtomicU64,
}

impl std::fmt::Debug for PanelServiceRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PanelServiceRuntime")
            .field("running", &self.is_running())
            .field("recovery_generation", &self.recovery_generation())
            .finish_non_exhaustive()
    }
}

/// A connected service: its split link, a reader thread and a writer thread.
struct Live {
    /// The writer thread's queue; taken (dropped) on a quit and on the loss, so a writer blocked
    /// on it always ends.
    outbound: Mutex<Option<mpsc::Sender<ShellToService>>>,
    /// Closes the connection under both threads; owns the service process.
    control: Box<dyn LinkControl>,
    /// Set by a quit: the threads report nothing from now on.
    stop: AtomicBool,
    /// Set once the loss of this connection was handled.
    lost: AtomicBool,
    /// Whether the reader saw `ServiceExiting` during a quit, or the end of the stream.
    exit_seen: Mutex<bool>,
    exit_changed: Condvar,
    /// Whether the writer is inside a send: a connection that ends then is the writer's to
    /// report, since a write cut part-way closes the socket under the reader too.
    writing: Mutex<bool>,
    writing_changed: Condvar,
    pid: u32,
    /// Which connection this is.
    connection: ConnectionId,
}

static GLOBAL: PanelServiceRuntime = PanelServiceRuntime::new();

impl Default for PanelServiceRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl PanelServiceRuntime {
    /// A runtime with no connection and no connector. The process uses [`runtime`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                phase: Phase::Idle,
                held: false,
                wanted: false,
                recovery_wanted: false,
                quitting: None,
            }),
            changed: Condvar::new(),
            connector: Mutex::new(None),
            recovery_generation: AtomicU64::new(0),
            spawn_attempts: AtomicU64::new(0),
            recovery_attempts: AtomicU64::new(0),
            listeners: Mutex::new(Vec::new()),
            events: Mutex::new(()),
            service_log_file: Mutex::new(None),
            lost_hook: Mutex::new(None),
            link_threads: AtomicUsize::new(0),
            next_connection: AtomicU64::new(1),
        }
    }

    /// How many link reader and writer threads run now: two per connection, none once it ended.
    #[must_use]
    pub fn link_threads(&self) -> usize {
        self.link_threads.load(Ordering::Acquire)
    }

    /// Where a service this runtime starts keeps its lifecycle log; `None` keeps none. Applies
    /// to connectors configured afterwards ([`ClientConnector::with_log_file`]).
    pub fn set_service_log_file(&self, path: Option<PathBuf>) {
        *lock(&self.service_log_file) = path;
    }

    /// See [`PanelServiceRuntime::set_service_log_file`].
    #[must_use]
    pub fn service_log_file(&self) -> Option<PathBuf> {
        lock(&self.service_log_file).clone()
    }

    /// Sets the hook told of every lost connection, as fixed categories ([`LostReport`]).
    pub fn set_lost_hook(&self, hook: Option<LostHook>) {
        *lock(&self.lost_hook) = hook;
    }

    /// Sets how the runtime reaches a service. Without a connector nothing ever connects.
    pub fn set_connector(&self, connector: Arc<dyn Connector>) {
        *lock(&self.connector) = Some(connector);
    }

    fn connector(&self) -> Option<Arc<dyn Connector>> {
        lock(&self.connector).clone()
    }

    /// Whether a connection runs now.
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(lock(&self.state).phase, Phase::Running(_))
    }

    /// Whether a connection is being made.
    #[must_use]
    pub fn is_connecting(&self) -> bool {
        matches!(lock(&self.state).phase, Phase::Connecting { .. })
    }

    /// Why the last connection failed, if it did.
    #[must_use]
    pub fn failure(&self) -> Option<String> {
        match &lock(&self.state).phase {
            Phase::Failed(why) => Some(why.clone()),
            _ => None,
        }
    }

    /// Whether anything was ever started or attached to.
    #[must_use]
    pub fn started(&self) -> bool {
        !matches!(lock(&self.state).phase, Phase::Idle)
    }

    /// How this process quit the service, once it did.
    #[must_use]
    pub fn quit_mode(&self) -> Option<ServiceQuit> {
        lock(&self.state).quitting
    }

    /// Whether [`PanelServiceRuntime::hold`] is in force.
    #[must_use]
    pub fn is_held(&self) -> bool {
        lock(&self.state).held
    }

    /// The recovery generation: raised once per recovery pass that found a service.
    #[must_use]
    pub fn recovery_generation(&self) -> u64 {
        self.recovery_generation.load(Ordering::Acquire)
    }

    /// How many spawning connections were begun.
    #[must_use]
    pub fn spawn_attempts(&self) -> u64 {
        self.spawn_attempts.load(Ordering::Acquire)
    }

    /// How many recovery passes were begun.
    #[must_use]
    pub fn recovery_attempts(&self) -> u64 {
        self.recovery_attempts.load(Ordering::Acquire)
    }

    /// The connected service's process id.
    #[must_use]
    pub fn service_pid(&self) -> Option<u32> {
        match &lock(&self.state).phase {
            Phase::Running(live) => Some(live.pid),
            _ => None,
        }
    }

    /// The live connection, while there is one.
    #[must_use]
    pub fn connection(&self) -> Option<ConnectionId> {
        match &lock(&self.state).phase {
            Phase::Running(live) => Some(live.connection),
            _ => None,
        }
    }

    /// A receiver of every message the service sends from now on.
    pub fn subscribe(&self) -> mpsc::Receiver<ServiceToShell> {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        self.listen(move |event| {
            if let RuntimeEvent::Message(message, _) = event {
                let _ = lock(&tx).send(message.clone());
            }
        });
        rx
    }

    /// Calls `listener` with every runtime event from now on, on the runtime's threads.
    pub fn listen(&self, listener: impl Fn(&RuntimeEvent) + Send + Sync + 'static) {
        lock(&self.listeners).push(Arc::new(listener));
    }

    fn emit(&self, event: &RuntimeEvent) {
        let listeners: Vec<Listener> = lock(&self.listeners).clone();
        for listener in listeners {
            listener(event);
        }
    }

    /// Queues `command` for the service.
    ///
    /// # Errors
    ///
    /// When no service is connected.
    pub fn send(&self, command: ShellToService) -> Result<(), String> {
        let live = match &lock(&self.state).phase {
            Phase::Running(live) => Arc::clone(live),
            _ => return Err("the panel service is not connected".into()),
        };
        live.queue(command)
    }

    /// Queues `command` on `connection` only: while it is the live connection.
    ///
    /// # Errors
    ///
    /// When `connection` is not the live connection (it ended, or another took its place).
    pub fn send_on(&self, connection: ConnectionId, command: ShellToService) -> Result<(), String> {
        let live = match &lock(&self.state).phase {
            Phase::Running(live) if live.connection == connection => Arc::clone(live),
            _ => return Err("that panel service connection ended".into()),
        };
        live.queue(command)
    }

    /// Holds every connection until [`PanelServiceRuntime::release_hold`]: another Conn
    /// still owns the service.
    pub fn hold(&self) {
        lock(&self.state).held = true;
    }

    /// Ends the hold. What was asked meanwhile runs now, as one pass: a start when a panel asked
    /// for the service, else a recovery look for a running one (never a start).
    pub fn release_hold(&'static self) {
        let (wanted, recovery) = {
            let mut state = lock(&self.state);
            if !std::mem::replace(&mut state.held, false) {
                return;
            }
            (
                std::mem::take(&mut state.wanted),
                std::mem::take(&mut state.recovery_wanted),
            )
        };
        if wanted {
            self.request();
        } else if recovery {
            self.try_connect_existing();
        }
        // Released with nothing asked: a handover still recovers what the last shell left.
        if !wanted && !recovery {
            self.try_connect_existing();
        }
    }

    /// A panel needs a bridge: connects to the service or starts one, off the calling thread.
    /// Does nothing while connected or connecting (a recovery look under way is upgraded when it
    /// finds nothing), while held (it runs on release), or once quit.
    pub fn request(&'static self) {
        let cancel = {
            let mut state = lock(&self.state);
            if state.quitting.is_some() {
                return;
            }
            if state.held {
                state.wanted = true;
                return;
            }
            match &state.phase {
                Phase::Running(_) => return,
                Phase::Connecting { spawning, .. } => {
                    if !*spawning {
                        state.wanted = true;
                    }
                    return;
                }
                Phase::Idle | Phase::Failed(_) => {}
            }
            if self.connector().is_none() {
                return;
            }
            let cancel = Arc::new(AtomicBool::new(false));
            state.phase = Phase::Connecting {
                cancel: Arc::clone(&cancel),
                spawning: true,
            };
            cancel
        };
        self.spawn_attempts.fetch_add(1, Ordering::AcqRel);
        self.connect_in_background(cancel, true);
    }

    /// Looks for a service an earlier Conn left running, off the calling thread, and never
    /// starts one. Coalesced: a look under way, a connection, or a hold absorbs it (a held one
    /// runs on release).
    pub fn try_connect_existing(&'static self) {
        let cancel = {
            let mut state = lock(&self.state);
            if state.quitting.is_some() {
                return;
            }
            if state.held {
                state.recovery_wanted = true;
                return;
            }
            match &state.phase {
                Phase::Running(_) | Phase::Connecting { .. } => return,
                Phase::Idle | Phase::Failed(_) => {}
            }
            if self.connector().is_none() {
                return;
            }
            let cancel = Arc::new(AtomicBool::new(false));
            state.phase = Phase::Connecting {
                cancel: Arc::clone(&cancel),
                spawning: false,
            };
            cancel
        };
        self.recovery_attempts.fetch_add(1, Ordering::AcqRel);
        self.connect_in_background(cancel, false);
    }

    fn connect_in_background(&'static self, cancel: Arc<AtomicBool>, spawning: bool) {
        let spawned = std::thread::Builder::new()
            .name("conn-panel-service-connect".into())
            .spawn(move || self.connect_now(&cancel, spawning));
        if let Err(err) = spawned {
            // This may run inside a listener (one asking for a connection from its `Lost`), which
            // holds the event lock: order the failure after it when it is free, else at once.
            let events = self.events.try_lock().ok();
            self.settle_with(
                events,
                Err(format!("could not start a thread: {err}")),
                spawning,
            );
        }
    }

    /// A connection could not even be begun (its thread did not start): reported as `failed`
    /// says, so whatever waits for it settles.
    pub fn report_unstarted(&self, failed: &RuntimeEvent) {
        let _events = lock(&self.events);
        self.emit(failed);
    }

    /// Makes the connection on this thread. Blocking: the runtime calls it on its own thread.
    fn connect_now(&'static self, cancel: &Arc<AtomicBool>, spawning: bool) {
        let Some(connector) = self.connector() else {
            self.settle(Err("no panel service connector".into()), spawning);
            return;
        };
        let result = if spawning {
            connector.connect_or_start(cancel).map(Some)
        } else {
            connector.connect_existing(cancel)
        };
        self.settle(result, spawning);
    }

    fn settle(&'static self, result: Result<Option<Box<dyn ServiceLink>>, String>, spawning: bool) {
        // Before `state`: a new connection's `Connected` waits for the last one's `Lost`, and
        // its reader's first message waits for its `Connected`.
        let events = lock(&self.events);
        self.settle_with(Some(events), result, spawning);
    }

    fn settle_with(
        &'static self,
        events: Option<MutexGuard<'_, ()>>,
        result: Result<Option<Box<dyn ServiceLink>>, String>,
        spawning: bool,
    ) {
        let mut state = lock(&self.state);
        let quitting = state.quitting;
        let upgrade = !spawning && std::mem::take(&mut state.wanted);
        let event;
        let outcome = match result {
            Ok(Some(link)) if quitting.is_some() => {
                state.phase = Phase::Failed("the panel service was quit".into());
                drop(state);
                drop(events);
                match quitting {
                    Some(ServiceQuit::Shutdown) => link.shutdown(),
                    _ => link.detach(),
                }
                self.changed.notify_all();
                return;
            }
            Ok(Some(link)) => match Live::start(link, self) {
                Ok(live) => {
                    let connection = live.connection;
                    state.phase = Phase::Running(live);
                    if !spawning {
                        self.recovery_generation.fetch_add(1, Ordering::AcqRel);
                    }
                    event = Some(RuntimeEvent::Connected {
                        recovered: !spawning,
                        connection,
                    });
                    None
                }
                Err(err) => {
                    // No `Running` is published for a link whose threads did not both start.
                    log::warn!(
                        "the panel service link could not start ({})",
                        err.kind.label()
                    );
                    state.phase = Phase::Failed(err.why);
                    event = Some(if spawning {
                        RuntimeEvent::ConnectFailed
                    } else {
                        RuntimeEvent::NothingToRecover
                    });
                    upgrade.then_some(())
                }
            },
            Ok(None) => {
                state.phase = Phase::Idle;
                event = Some(RuntimeEvent::NothingToRecover);
                upgrade.then_some(())
            }
            Err(why) => {
                log::warn!("the panel service is unavailable: {why}");
                state.phase = Phase::Failed(why);
                event = Some(if spawning {
                    RuntimeEvent::ConnectFailed
                } else {
                    RuntimeEvent::NothingToRecover
                });
                upgrade.then_some(())
            }
        };
        drop(state);
        self.changed.notify_all();
        if let Some(event) = event {
            self.emit(&event);
        }
        drop(events);
        if outcome.is_some() {
            // A panel asked while the recovery look ran and found nothing: start one now.
            self.request();
        }
    }

    /// Whether `live` is the running connection now.
    fn is_current(&self, live: &Arc<Live>) -> bool {
        matches!(&lock(&self.state).phase, Phase::Running(current) if Arc::ptr_eq(current, live))
    }

    /// A thread's report that `live` ended. Handled once per connection: both halves are closed
    /// and, unless a quit or a newer connection took its place, `Lost` is emitted.
    fn lost(&self, live: &Arc<Live>, side: LostSide, err: &LinkError) {
        let events = lock(&self.events);
        if live.lost.swap(true, Ordering::AcqRel) {
            return;
        }
        // The writer ends once its queue is drained; the reader once the socket is closed.
        live.close_outbound();
        live.control.disconnect();
        let mut state = lock(&self.state);
        let current = matches!(&state.phase, Phase::Running(current) if Arc::ptr_eq(current, live));
        if !current || live.stop.load(Ordering::Acquire) {
            drop(state);
            drop(events);
            self.changed.notify_all();
            return;
        }
        log::warn!(
            "the panel service connection ended ({}: {})",
            side.label(),
            err.kind.label()
        );
        state.phase = Phase::Failed(err.why.clone());
        drop(state);
        self.changed.notify_all();
        let report = LostReport {
            pid: live.pid,
            side,
            kind: err.kind,
        };
        let hook = lock(&self.lost_hook).clone();
        if let Some(hook) = hook {
            hook(&report);
        }
        self.emit(&RuntimeEvent::Lost);
        drop(events);
    }

    /// A message of `live`'s, emitted only while `live` is the running connection and not lost.
    fn deliver(&self, live: &Arc<Live>, message: ServiceToShell) {
        let _events = lock(&self.events);
        if live.lost.load(Ordering::Acquire) || !self.is_current(live) {
            return;
        }
        // Bound now, before the app queues it: its answer can only go back on this connection.
        self.emit(&RuntimeEvent::Message(
            message,
            ReplyHandle::on(live.connection),
        ));
    }

    /// For an update restart or a completed handover: lets go of the service and leaves it
    /// running for the next Conn. A connection under way is cancelled. Does nothing when
    /// nothing was started; never starts anything. Idempotent.
    pub fn detach_if_started(&self) {
        self.quit(ServiceQuit::Detach);
    }

    /// For every other quit: stops the service. A connection under way is cancelled (a service
    /// it still reaches is stopped). Does nothing when nothing was started; never starts
    /// anything. Idempotent.
    pub fn shutdown_if_started(&self) {
        self.quit(ServiceQuit::Shutdown);
    }

    fn quit(&self, mode: ServiceQuit) {
        let live = {
            let mut state = lock(&self.state);
            if state.quitting.is_some() {
                return;
            }
            state.quitting = Some(mode);
            state.wanted = false;
            state.recovery_wanted = false;
            if let Phase::Connecting { cancel, .. } = &state.phase {
                cancel.store(true, Ordering::Release);
                let deadline = Instant::now() + CANCEL_WAIT;
                while matches!(state.phase, Phase::Connecting { .. }) {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    state = self
                        .changed
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
            match std::mem::replace(
                &mut state.phase,
                Phase::Failed("the panel service was quit".into()),
            ) {
                Phase::Running(live) => Some(live),
                Phase::Idle => {
                    state.phase = Phase::Idle;
                    None
                }
                other @ Phase::Connecting { .. } => {
                    state.phase = other;
                    None
                }
                Phase::Failed(_) => None,
            }
        };
        self.changed.notify_all();
        if let Some(live) = live {
            live.stop(mode);
        }
    }
}

impl Live {
    /// Splits `link` and starts its reader and writer threads. Their first events wait for the
    /// caller's (`settle`'s) event lock.
    fn start(
        link: Box<dyn ServiceLink>,
        runtime: &'static PanelServiceRuntime,
    ) -> Result<Arc<Self>, LinkError> {
        let pid = link.service_pid();
        let LinkHalves {
            reader,
            writer,
            control,
        } = link.split()?;
        let (tx, rx) = mpsc::channel::<ShellToService>();
        let connection = ConnectionId(runtime.next_connection.fetch_add(1, Ordering::AcqRel));
        let live = Arc::new(Self {
            outbound: Mutex::new(Some(tx)),
            control,
            stop: AtomicBool::new(false),
            lost: AtomicBool::new(false),
            exit_seen: Mutex::new(false),
            exit_changed: Condvar::new(),
            writing: Mutex::new(false),
            writing_changed: Condvar::new(),
            pid,
            connection,
        });
        let spawn_failed = |err: std::io::Error| {
            live.close_outbound();
            live.control.disconnect();
            LinkError::new(
                LinkErrorKind::Other,
                format!("could not start the panel service link thread: {err}"),
            )
        };
        let writing = Arc::clone(&live);
        runtime.link_threads.fetch_add(1, Ordering::AcqRel);
        std::thread::Builder::new()
            .name("conn-panel-service-writer".into())
            .spawn(move || {
                writing.write_loop(writer, &rx, runtime);
                runtime.link_threads.fetch_sub(1, Ordering::AcqRel);
            })
            .map_err(|err| {
                runtime.link_threads.fetch_sub(1, Ordering::AcqRel);
                spawn_failed(err)
            })?;
        let reading = Arc::clone(&live);
        runtime.link_threads.fetch_add(1, Ordering::AcqRel);
        std::thread::Builder::new()
            .name("conn-panel-service-reader".into())
            .spawn(move || {
                reading.read_loop(reader, runtime);
                runtime.link_threads.fetch_sub(1, Ordering::AcqRel);
            })
            .map_err(|err| {
                runtime.link_threads.fetch_sub(1, Ordering::AcqRel);
                spawn_failed(err)
            })?;
        Ok(live)
    }

    /// Blocks on each message as long as it takes; delivers it unless a quit is under way.
    fn read_loop(self: Arc<Self>, mut reader: Box<dyn LinkReader>, runtime: &PanelServiceRuntime) {
        let err = loop {
            match reader.recv() {
                Ok(message) if self.stop.load(Ordering::Acquire) => {
                    // A shutdown waits for this answer; nothing is delivered after a quit.
                    if message == ServiceToShell::ServiceExiting {
                        self.saw_exit();
                    }
                }
                Ok(message) => runtime.deliver(&self, message),
                Err(err) => break err,
            }
        };
        self.saw_exit();
        // A send under way ends within its own deadline; if it fails, the loss is its to report.
        self.wait_not_writing(WRITE_TIMEOUT + Duration::from_secs(1));
        runtime.lost(&self, LostSide::ReaderEnded, &err);
    }

    /// Blocks on the queue; ends once it is dropped and drained, or on the first failed write.
    fn write_loop(
        self: Arc<Self>,
        mut writer: Box<dyn LinkWriter>,
        outbound: &mpsc::Receiver<ShellToService>,
        runtime: &PanelServiceRuntime,
    ) {
        while let Ok(command) = outbound.recv() {
            self.set_writing(true);
            let sent = writer.send(&command);
            if let Err(err) = sent {
                // The reader must not wait on a connection the writer gave up on.
                self.control.disconnect();
                runtime.lost(&self, LostSide::WriterFailed, &err);
                self.set_writing(false);
                return;
            }
            self.set_writing(false);
        }
    }

    fn set_writing(&self, writing: bool) {
        *lock(&self.writing) = writing;
        self.writing_changed.notify_all();
    }

    /// Waits up to `wait` for the writer to leave a send.
    fn wait_not_writing(&self, wait: Duration) {
        let deadline = Instant::now() + wait;
        let mut writing = lock(&self.writing);
        while *writing {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            writing = self
                .writing_changed
                .wait_timeout(writing, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Queues `command` for the writer, unless this connection ended.
    fn queue(&self, command: ShellToService) -> Result<(), String> {
        lock(&self.outbound)
            .as_ref()
            .ok_or(())
            .and_then(|outbound| outbound.send(command).map_err(|_| ()))
            .map_err(|()| "the panel service connection ended".to_owned())
    }

    /// Drops the writer's queue: the writer sends what is queued and ends.
    fn close_outbound(&self) {
        drop(lock(&self.outbound).take());
    }

    fn saw_exit(&self) {
        *lock(&self.exit_seen) = true;
        self.exit_changed.notify_all();
    }

    /// Waits up to `wait` for the reader to see `ServiceExiting` or the end of the stream.
    fn wait_exit_seen(&self, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        let mut seen = lock(&self.exit_seen);
        while !*seen {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            seen = self
                .exit_changed
                .wait_timeout(seen, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    fn stop(&self, mode: ServiceQuit) {
        // From here the reader delivers nothing and only watches for `ServiceExiting`: the
        // shutdown's waiter is in place before `ShutdownService` is queued.
        self.stop.store(true, Ordering::Release);
        match mode {
            ServiceQuit::Detach => {
                self.close_outbound();
                self.control.disconnect();
            }
            ServiceQuit::Shutdown => {
                let queued = lock(&self.outbound)
                    .take()
                    .is_some_and(|outbound| outbound.send(ShellToService::ShutdownService).is_ok());
                // The queue is dropped: the writer flushes `ShutdownService` and ends, while
                // both halves stay open for the answer.
                if queued && !self.wait_exit_seen(SHUTDOWN_ACK) {
                    log::warn!("the panel service did not acknowledge the shutdown in time");
                }
                self.control.disconnect();
                if queued {
                    self.control.wait_exit();
                }
            }
        }
    }
}

/// The process-wide runtime.
#[must_use]
pub fn runtime() -> &'static PanelServiceRuntime {
    &GLOBAL
}

/// Whether this process must never reach the service: tests and `CONN_GPUI_NO_PANEL_SERVICE=1`.
#[must_use]
pub fn disabled() -> bool {
    conn_ui::in_test() || std::env::var_os("CONN_GPUI_NO_PANEL_SERVICE").is_some()
}

static CONFIGURED: AtomicBool = AtomicBool::new(false);

/// Gives the global runtime its connector for this executable, once, off the calling thread's
/// critical path (verifying an official bundle runs `codesign`).
fn configure_global() {
    if disabled() || CONFIGURED.swap(true, Ordering::AcqRel) {
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            log::warn!("no panel service: {err}");
            return;
        }
    };
    match ClientConnector::for_conn_mac(&exe) {
        Ok(Some(connector)) => {
            let connector = connector.with_log_file(runtime().service_log_file());
            runtime().set_connector(Arc::new(connector));
        }
        Ok(None) => log::info!("this Conn has no panel service"),
        Err(why) => log::error!("the bundled panel service does not verify: {why}"),
    }
}

/// Runs `then` on a background thread once the global runtime is configured. When the thread
/// cannot start, the runtime reports `failed` instead, so whatever waits on it settles.
fn with_global(then: fn(&'static PanelServiceRuntime), failed: Option<RuntimeEvent>) {
    if disabled() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("conn-panel-service".into())
        .spawn(move || {
            configure_global();
            then(runtime());
        });
    if let Err(err) = spawned {
        log::warn!("could not start the panel service thread: {err}");
        if let Some(failed) = failed {
            runtime().report_unstarted(&failed);
        }
    }
}

/// A panel that needs a bridge is opening: start or attach to the service.
pub fn request() {
    with_global(
        |runtime| runtime.request(),
        Some(RuntimeEvent::ConnectFailed),
    );
}

/// After launch: look for a service an earlier Conn left (never start one).
pub fn prepare_after_launch() {
    with_global(
        |runtime| runtime.try_connect_existing(),
        Some(RuntimeEvent::NothingToRecover),
    );
}

/// Holds every connection while another Conn owns the service.
pub fn hold() {
    runtime().hold();
}

/// Ends [`hold`]: runs what was asked meanwhile, or a recovery look.
pub fn release_hold() {
    with_global(|runtime| runtime.release_hold(), None);
}

/// Detaches from the service if this process reached one.
pub fn detach_if_started() {
    runtime().detach_if_started();
}

/// Stops the service if this process reached one.
pub fn shutdown_if_started() {
    runtime().shutdown_if_started();
}

// ---------------------------------------------------------------------------------------------
// The session ledger
// ---------------------------------------------------------------------------------------------

/// Which bridge session each panel owns, so the next Conn can attach to them by id. It
/// holds no secret: the service hands an attaching shell the session's port and token.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionLedger {
    /// The service process the sessions belong to. Session ids mean nothing to any other: a new
    /// service numbers its sessions from 1 again.
    #[serde(default)]
    pub service: Option<ServiceIdentity>,
    /// Session ids by owner panel key.
    pub sessions: BTreeMap<String, BridgeSessionId>,
    /// Whether text that may not be sent went into the document of each session's page. The next Conn
    /// did not see the keys. A session of a Conn from before this was recorded is missing: nobody
    /// knows.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub text: BTreeMap<BridgeSessionId, bool>,
}

/// One run of the service process: its pid and start time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ServiceIdentity {
    /// The process id.
    pub pid: u32,
    /// When it started, in microseconds since the Unix epoch.
    pub start_time_us: u64,
}

impl ServiceIdentity {
    /// The identity of the running process `pid`, when it can be read.
    #[must_use]
    pub fn of_pid(pid: u32) -> Option<Self> {
        conn_web::ipc::process_incarnation(pid).map(|incarnation| Self {
            pid: incarnation.pid,
            start_time_us: incarnation.start_time_us,
        })
    }
}

impl SessionLedger {
    /// The ledger at `path`; an empty one when it is missing or unreadable.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes the ledger to `path` (`0600`), replacing it atomically.
    ///
    /// # Errors
    ///
    /// The I/O error.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let json = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    }
}

// ---------------------------------------------------------------------------------------------
// Host compatibility and reattachment
// ---------------------------------------------------------------------------------------------

/// Everything that decides whether a panel's host page can be kept across a Conn restart:
/// every axis of [`crate::addons::PanelAddon::same_host`], with the entry resolved against the
/// bridge origin that survives, and the Hub the page was told with its bridge. A kept page is told
/// nothing again, so what it holds must be what this Conn would tell it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostCompatInputs {
    /// The registration id.
    pub registration_id: String,
    /// Loaded from a packaged copy.
    pub bundled: bool,
    /// Loaded from the Orbit profile.
    pub synced: bool,
    /// The placeholder, if the entry is one.
    pub placeholder: Option<String>,
    /// The manifest settings, serialized.
    pub settings: Option<String>,
    /// Every registered origin.
    pub registered_origins: Vec<String>,
    /// The origin the page is mounted at.
    pub mounted_origin: Option<String>,
    /// The entry URL, resolved against the surviving bridge origin.
    pub entry_url: Option<String>,
    /// The static root.
    pub static_root: Option<PathBuf>,
    /// The entry, relative to the static root.
    pub entry_rel_path: Option<String>,
    /// The bridge switch.
    pub api_send: bool,
    /// The Nodes route.
    pub nodes_route: Option<(u64, u64)>,
    /// The Hub the page is told, when the environment names one.
    pub page_hub: Option<String>,
}

impl HostCompatInputs {
    /// The inputs of `addon` mounted at `bridge_origin` (the bridge's `http://127.0.0.1:<port>`).
    #[must_use]
    pub fn for_addon(addon: &crate::addons::PanelAddon, bridge_origin: Option<&str>) -> Self {
        Self::for_config(
            &crate::web_panel::WebPanelConfig::for_addon(addon),
            bridge_origin,
        )
    }

    /// The inputs of a mounted panel's `config` at `bridge_origin`.
    #[must_use]
    pub fn for_config(
        config: &crate::web_panel::WebPanelConfig,
        bridge_origin: Option<&str>,
    ) -> Self {
        let mut registered_origins: Vec<String> =
            config.registered_origins.iter().cloned().collect();
        registered_origins.sort();
        let bridge = config.bridge_config();
        let entry_url = match (&config.external_url, &config.static_root) {
            (Some(external), _) => Some(external.clone()),
            (None, Some(root)) => bridge_origin
                .map(|origin| format!("{origin}/panels/{}/{}", config.id, root.entry_rel_path)),
            (None, None) => None,
        };
        Self {
            registration_id: config.id.clone(),
            bundled: config.identity.bundled,
            synced: config.identity.synced,
            placeholder: config.identity.placeholder.clone(),
            settings: config.identity.settings.clone(),
            registered_origins,
            mounted_origin: config.credential_origin(bridge_origin),
            entry_url,
            static_root: config
                .static_root
                .as_ref()
                .map(|root| root.root_dir.clone()),
            entry_rel_path: config
                .static_root
                .as_ref()
                .map(|root| root.entry_rel_path.clone()),
            api_send: crate::web_host_bridge::bridge_enabled(&bridge.capabilities),
            nodes_route: config
                .orbit_route
                .map(|route| (route.project_id, route.instance_id)),
            page_hub: crate::web_panel::page_hub_origin(),
        }
    }

    /// The fingerprint: 64 lowercase hex digits of the SHA-256 of every input, each length-
    /// prefixed so no two input sets encode alike.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        fn field(hasher: &mut Sha256, bytes: &[u8]) {
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
        fn opt(hasher: &mut Sha256, value: Option<&[u8]>) {
            match value {
                Some(bytes) => {
                    hasher.update([1]);
                    field(hasher, bytes);
                }
                None => hasher.update([0]),
            }
        }
        let mut hasher = Sha256::new();
        // v1 recorded no Hub, and its pages may hold one that this Conn no longer reads: none of them fits.
        field(&mut hasher, b"conn-panel-host-compat-v2");
        field(&mut hasher, self.registration_id.as_bytes());
        hasher.update([u8::from(self.bundled), u8::from(self.synced)]);
        opt(&mut hasher, self.placeholder.as_deref().map(str::as_bytes));
        opt(&mut hasher, self.settings.as_deref().map(str::as_bytes));
        hasher.update((self.registered_origins.len() as u64).to_le_bytes());
        for origin in &self.registered_origins {
            field(&mut hasher, origin.as_bytes());
        }
        opt(
            &mut hasher,
            self.mounted_origin.as_deref().map(str::as_bytes),
        );
        opt(&mut hasher, self.entry_url.as_deref().map(str::as_bytes));
        opt(
            &mut hasher,
            self.static_root
                .as_deref()
                .map(|root| root.as_os_str().as_encoded_bytes()),
        );
        opt(
            &mut hasher,
            self.entry_rel_path.as_deref().map(str::as_bytes),
        );
        hasher.update([u8::from(self.api_send)]);
        match self.nodes_route {
            Some((project, instance)) => {
                hasher.update([1]);
                hasher.update(project.to_le_bytes());
                hasher.update(instance.to_le_bytes());
            }
            None => hasher.update([0]),
        }
        opt(&mut hasher, self.page_hub.as_deref().map(str::as_bytes));
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// A panel this Conn shows or keeps parked, as recovery sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoverablePanel {
    /// The panel's owner key.
    pub owner_panel_key: String,
    /// Its fingerprint now, against the recorded session's bridge origin.
    pub fingerprint: String,
}

/// What recovery does with one recorded session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Attach the session and its page for this panel.
    Reattach {
        /// The session.
        session_id: BridgeSessionId,
        /// The panel.
        owner_panel_key: String,
    },
    /// End the session: no open panel owns it, or its host no longer fits.
    Close {
        /// The session.
        session_id: BridgeSessionId,
        /// Why.
        reason: &'static str,
    },
}

/// Pairs the sessions the service holds (as `AttachSession` reported them) with the open and
/// parked panels. A session is reattached only for a panel of its exact owner key whose
/// fingerprint matches the one recorded; every other recorded session is closed. Panels without
/// a session start nothing here.
#[must_use]
pub fn plan_recovery(
    sessions: &[(BridgeSessionId, SessionConfig)],
    panels: &[RecoverablePanel],
) -> Vec<RecoveryAction> {
    let mut claimed = std::collections::BTreeSet::new();
    sessions
        .iter()
        .map(|(session_id, config)| {
            let Some(owner) = config.owner_panel_key.as_deref() else {
                return RecoveryAction::Close {
                    session_id: *session_id,
                    reason: "no owner",
                };
            };
            let Some(panel) = panels.iter().find(|panel| panel.owner_panel_key == owner) else {
                return RecoveryAction::Close {
                    session_id: *session_id,
                    reason: "no open panel owns it",
                };
            };
            if config.host_compat_fingerprint.as_deref() != Some(panel.fingerprint.as_str()) {
                return RecoveryAction::Close {
                    session_id: *session_id,
                    reason: "the panel's host changed",
                };
            }
            if !claimed.insert(owner.to_owned()) {
                return RecoveryAction::Close {
                    session_id: *session_id,
                    reason: "another session holds the panel",
                };
            }
            RecoveryAction::Reattach {
                session_id: *session_id,
                owner_panel_key: owner.to_owned(),
            }
        })
        .collect()
}

/// The recorded host page of a session, as the CEF host reports it on reattachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LivePage {
    /// The page's committed document.
    pub document: Option<u64>,
    /// The page's navigation sequence.
    pub nav_seq: u64,
}

/// How a reattached page's grants continue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageContinuity {
    /// The page shows the document recorded: Nodes stays live and WebMCP (prefix, key, catalog),
    /// theme and context are recovered with no synthesized `PageLoaded`.
    Unchanged,
    /// The page navigated or failed a load while detached: revoke Nodes and reset WebMCP at once.
    Navigated,
    /// The page is gone, or lives in another host process: replace the view.
    Replace,
}

/// Compares what the session recorded with the page the host has now.
#[must_use]
pub fn page_continuity(
    recorded: &SessionConfig,
    incarnation: Option<CefHostIncarnation>,
    live: Option<LivePage>,
) -> PageContinuity {
    let Some(live) = live else {
        return PageContinuity::Replace;
    };
    if recorded.cef_host_incarnation.is_none() || recorded.cef_host_incarnation != incarnation {
        return PageContinuity::Replace;
    }
    match (recorded.cef_document_id, recorded.cef_nav_seq) {
        (Some(document), Some(nav_seq))
            if live.document == Some(document) && live.nav_seq == nav_seq =>
        {
            PageContinuity::Unchanged
        }
        _ => PageContinuity::Navigated,
    }
}

/// The CEF host incarnation of `conn-web`'s process incarnation.
#[must_use]
pub fn cef_incarnation(incarnation: conn_web::ipc::ProcessIncarnation) -> CefHostIncarnation {
    CefHostIncarnation {
        pid: incarnation.pid,
        start_time_us: incarnation.start_time_us,
    }
}

#[cfg(test)]
#[path = "panel_service_tests.rs"]
mod tests;
