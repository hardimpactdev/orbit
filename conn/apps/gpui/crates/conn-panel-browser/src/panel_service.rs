//! Commander's side of the persistent web-panel service (`conn-panel-service`): the lazy
//! [`PanelServiceRuntime`], the session ledger a later Commander recovers from, the host
//! compatibility fingerprint, and the reattachment decisions.
//!
//! - **Lazy start.** Nothing runs until a panel that needs a bridge asks ([`request`], from a
//!   [`crate::web_panel::WebPanelConfig::needs_bridge`] panel). Plain Browser tabs, Radar, panels
//!   without a bridge, and quitting never start the service. The connection is made off the GPUI
//!   thread, cancellably.
//! - **Hold.** While another Commander still owns the service (an update handover), [`hold`]
//!   keeps this one from connecting at all: connecting would supersede the outgoing shell, and a
//!   cancelled or refused handover must leave that shell and its service untouched. Whatever was
//!   asked meanwhile runs on [`release_hold`].
//! - **Recovery.** After a restart ([`prepare_after_launch`]) and after a handover
//!   ([`release_hold`]) Commander looks for a service an earlier Commander left running, without
//!   ever starting one ([`PanelServiceClient::connect_existing`]). Both triggers coalesce into one
//!   pass, which raises the recovery generation once; the app then reattaches its open and parked
//!   panels ([`plan_recovery`]) before their sessions' disconnect grace ends.
//! - **Quit.** [`crate::runtime_warmup::HostQuitMode::apply`] detaches ([`detach_if_started`])
//!   for an update restart or a completed handover, and shuts the service down
//!   ([`shutdown_if_started`]) for every other quit. Neither starts anything.
//!
//! Release builds start only the verified `Contents/MacOS/conn-panel-service` of their own
//! official bundle. Development builds take `CONN_PANEL_SERVICE_BIN`, else the service beside
//! their executable, in a socket directory of their own for each executable and profile.

use conn_panel_service::client::{ClientError, ClientOptions, PanelServiceClient};
pub use conn_panel_service_proto::{
    BridgeSessionId, CefHostIncarnation, McpContextConfig, McpEditorScope, ServiceToShell,
    SessionConfig, ShellToService,
};
use conn_web::AppChannel;
use conn_web::ipc::ReadLimit;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

/// How long a recovery pass looks for a running service.
const RECOVERY_BUDGET: Duration = Duration::from_secs(3);
/// How long the link thread waits for a message before it sends what is queued.
const LINK_POLL: Duration = Duration::from_millis(20);
/// How long a quit waits for a connection under way to end.
const CANCEL_WAIT: Duration = Duration::from_secs(5);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------------------------------------
// Links and connectors
// ---------------------------------------------------------------------------------------------

/// Why a link's read ended.
#[derive(Debug, PartialEq, Eq)]
pub enum LinkError {
    /// Nothing arrived in time.
    Timeout,
    /// The service is gone.
    Closed(String),
}

/// One connection to a service.
pub trait ServiceLink: Send {
    /// Sends `command`.
    ///
    /// # Errors
    ///
    /// Why it could not be sent; the link is gone then.
    fn send(&mut self, command: &ShellToService) -> Result<(), String>;
    /// Receives the next message within `wait`.
    ///
    /// # Errors
    ///
    /// [`LinkError::Timeout`], or [`LinkError::Closed`] when the service is gone.
    fn recv(&mut self, wait: Duration) -> Result<ServiceToShell, LinkError>;
    /// The service's process id.
    fn service_pid(&self) -> u32;
    /// Lets go of the service and leaves it running.
    fn detach(self: Box<Self>);
    /// Stops the service.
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

impl ServiceLink for PanelServiceClient {
    fn send(&mut self, command: &ShellToService) -> Result<(), String> {
        PanelServiceClient::send(self, command).map_err(|err| err.to_string())
    }

    fn recv(&mut self, wait: Duration) -> Result<ServiceToShell, LinkError> {
        match PanelServiceClient::recv(self, ReadLimit::new(Instant::now() + wait, None)) {
            Ok(message) => Ok(message),
            Err(ClientError::TimedOut(_)) => Err(LinkError::Timeout),
            Err(err) => Err(LinkError::Closed(err.to_string())),
        }
    }

    fn service_pid(&self) -> u32 {
        PanelServiceClient::service_pid(self)
    }

    fn detach(self: Box<Self>) {
        PanelServiceClient::detach(*self);
    }

    fn shutdown(self: Box<Self>) {
        if let Err(err) = PanelServiceClient::shutdown(
            *self,
            ReadLimit::new(Instant::now() + Duration::from_secs(5), None),
        ) {
            log::warn!("the panel service did not shut down cleanly: {err}");
        }
    }
}

/// The real service: [`ClientOptions`] for this Commander's executable.
#[derive(Debug)]
pub struct ClientConnector {
    options: ClientOptions,
}

impl ClientConnector {
    /// The service this Commander, running from `exe`, may use; `Ok(None)` when it has none (an
    /// official bundle from before the service, or a development build without one beside it).
    ///
    /// # Errors
    ///
    /// Why the bundle's service does not verify, or its socket directory can't be used.
    pub fn for_commander(exe: &Path) -> Result<Option<Self>, String> {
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

/// The service executable a Commander running from `exe` uses in `channel`:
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

/// What the runtime tells its listeners.
#[derive(Clone, Debug, PartialEq)]
pub enum RuntimeEvent {
    /// A service is connected: one this process started (`recovered == false`), or one an
    /// earlier Commander left running that a recovery pass found (`recovered == true`).
    Connected {
        /// Whether a recovery pass found it.
        recovered: bool,
    },
    /// A recovery pass found no service: nothing is left to reattach.
    NothingToRecover,
    /// The connection ended (the service died or exited): every session is gone.
    Lost,
    /// A message from the service.
    Message(ServiceToShell),
}

type Listener = Arc<dyn Fn(&RuntimeEvent) + Send + Sync>;

/// How this process leaves the service when it quits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceQuit {
    /// Stop it: an explicit quit.
    Shutdown,
    /// Leave it for the next Commander: an update restart or a completed handover.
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
}

impl std::fmt::Debug for PanelServiceRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PanelServiceRuntime")
            .field("running", &self.is_running())
            .field("recovery_generation", &self.recovery_generation())
            .finish_non_exhaustive()
    }
}

/// A connected service: its link, behind the thread that pumps it.
struct Live {
    link: Mutex<Option<Box<dyn ServiceLink>>>,
    outbound: Mutex<mpsc::Sender<ShellToService>>,
    stop: AtomicBool,
    pid: u32,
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
        }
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

    /// A receiver of every message the service sends from now on.
    pub fn subscribe(&self) -> mpsc::Receiver<ServiceToShell> {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        self.listen(move |event| {
            if let RuntimeEvent::Message(message) = event {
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
        lock(&live.outbound)
            .send(command)
            .map_err(|_| "the panel service connection ended".to_owned())
    }

    /// Holds every connection until [`PanelServiceRuntime::release_hold`]: another Commander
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

    /// Looks for a service an earlier Commander left running, off the calling thread, and never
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
            self.settle(Err(format!("could not start a thread: {err}")), false);
        }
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
        let mut state = lock(&self.state);
        let quitting = state.quitting;
        let upgrade = !spawning && std::mem::take(&mut state.wanted);
        let mut event = None;
        let outcome = match result {
            Ok(Some(link)) if quitting.is_some() => {
                state.phase = Phase::Failed("the panel service was quit".into());
                drop(state);
                match quitting {
                    Some(ServiceQuit::Shutdown) => link.shutdown(),
                    _ => link.detach(),
                }
                self.changed.notify_all();
                return;
            }
            Ok(Some(link)) => {
                let live = Live::start(link, self);
                state.phase = Phase::Running(live);
                if !spawning {
                    self.recovery_generation.fetch_add(1, Ordering::AcqRel);
                }
                event = Some(RuntimeEvent::Connected {
                    recovered: !spawning,
                });
                None
            }
            Ok(None) => {
                state.phase = Phase::Idle;
                event = Some(RuntimeEvent::NothingToRecover);
                upgrade.then_some(())
            }
            Err(why) => {
                log::warn!("the panel service is unavailable: {why}");
                state.phase = Phase::Failed(why);
                if !spawning {
                    event = Some(RuntimeEvent::NothingToRecover);
                }
                upgrade.then_some(())
            }
        };
        drop(state);
        self.changed.notify_all();
        if let Some(event) = event {
            self.emit(&event);
        }
        if outcome.is_some() {
            // A panel asked while the recovery look ran and found nothing: start one now.
            self.request();
        }
    }

    /// The link thread's report that the service is gone.
    fn lost(&self, live: &Arc<Live>, why: &str) {
        let mut state = lock(&self.state);
        if let Phase::Running(current) = &state.phase
            && Arc::ptr_eq(current, live)
        {
            log::warn!("the panel service connection ended: {why}");
            state.phase = Phase::Failed(why.to_owned());
            drop(state);
            self.changed.notify_all();
            self.emit(&RuntimeEvent::Lost);
            return;
        }
        drop(state);
        self.changed.notify_all();
    }

    fn deliver(&self, message: ServiceToShell) {
        self.emit(&RuntimeEvent::Message(message));
    }

    /// For an update restart or a completed handover: lets go of the service and leaves it
    /// running for the next Commander. A connection under way is cancelled. Does nothing when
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
    fn start(link: Box<dyn ServiceLink>, runtime: &'static PanelServiceRuntime) -> Arc<Self> {
        let (tx, rx) = mpsc::channel::<ShellToService>();
        let pid = link.service_pid();
        let live = Arc::new(Self {
            link: Mutex::new(Some(link)),
            outbound: Mutex::new(tx),
            stop: AtomicBool::new(false),
            pid,
        });
        let pump = Arc::clone(&live);
        let spawned = std::thread::Builder::new()
            .name("conn-panel-service-link".into())
            .spawn(move || pump.pump(&rx, runtime));
        if let Err(err) = spawned {
            log::warn!("could not start the panel service link thread: {err}");
        }
        live
    }

    fn pump(
        self: Arc<Self>,
        outbound: &mpsc::Receiver<ShellToService>,
        runtime: &PanelServiceRuntime,
    ) {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            let mut guard = lock(&self.link);
            let Some(link) = guard.as_mut() else {
                return;
            };
            let mut ended = None;
            while let Ok(command) = outbound.try_recv() {
                if let Err(why) = link.send(&command) {
                    ended = Some(why);
                    break;
                }
            }
            if ended.is_none() {
                match link.recv(LINK_POLL) {
                    Ok(message) => {
                        drop(guard);
                        runtime.deliver(message);
                        continue;
                    }
                    Err(LinkError::Timeout) => {}
                    Err(LinkError::Closed(why)) => ended = Some(why),
                }
            }
            drop(guard);
            if let Some(why) = ended {
                if !self.stop.load(Ordering::Acquire) {
                    runtime.lost(&self, &why);
                }
                return;
            }
        }
    }

    fn stop(&self, mode: ServiceQuit) {
        self.stop.store(true, Ordering::Release);
        let link = lock(&self.link).take();
        if let Some(link) = link {
            match mode {
                ServiceQuit::Detach => link.detach(),
                ServiceQuit::Shutdown => link.shutdown(),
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
    match ClientConnector::for_commander(&exe) {
        Ok(Some(connector)) => runtime().set_connector(Arc::new(connector)),
        Ok(None) => log::info!("this Commander has no panel service"),
        Err(why) => log::error!("the bundled panel service does not verify: {why}"),
    }
}

/// Runs `then` on a background thread once the global runtime is configured.
fn with_global(then: fn(&'static PanelServiceRuntime)) {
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
    }
}

/// A panel that needs a bridge is opening: start or attach to the service.
pub fn request() {
    with_global(|runtime| runtime.request());
}

/// After launch: look for a service an earlier Commander left (never start one).
pub fn prepare_after_launch() {
    with_global(|runtime| runtime.try_connect_existing());
}

/// Holds every connection while another Commander owns the service.
pub fn hold() {
    runtime().hold();
}

/// Ends [`hold`]: runs what was asked meanwhile, or a recovery look.
pub fn release_hold() {
    with_global(|runtime| runtime.release_hold());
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

/// Which bridge session each panel owns, so the next Commander can attach to them by id. It
/// holds no secret: the service hands an attaching shell the session's port and token.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionLedger {
    /// The service process the sessions belong to. Session ids mean nothing to any other: a new
    /// service numbers its sessions from 1 again.
    #[serde(default)]
    pub service: Option<ServiceIdentity>,
    /// Session ids by owner panel key.
    pub sessions: BTreeMap<String, BridgeSessionId>,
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

/// Everything that decides whether a panel's host page can be kept across a Commander restart:
/// every axis of [`crate::addons::PanelAddon::same_host`], with the entry resolved against the
/// bridge origin that survives.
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
        field(&mut hasher, b"conn-panel-host-compat-v1");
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
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// A panel this Commander shows or keeps parked, as recovery sees it.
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
