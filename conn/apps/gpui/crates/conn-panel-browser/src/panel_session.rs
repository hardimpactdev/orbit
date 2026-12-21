//! The GPUI side of the persistent web-panel service: [`PanelSessions`], one per app, pairs each
//! bridge-backed [`WebPanelHost`] with its service session.
//!
//! - **Transport.** Commands go out and events come in through a [`ServiceTransport`]: the
//!   process's [`crate::panel_service::PanelServiceRuntime`] in the app, a scripted fake in
//!   tests. Events reach the main thread over one channel and are dispatched there.
//! - **Sessions.** A host asks for a session ([`PanelSessions::open`]); the hub starts the
//!   service only then, queues the request until it is connected, and hands the host its
//!   session. A host whose owner key the [`SessionLedger`] names first waits for the coalesced
//!   recovery pass and attaches to the session an earlier Commander left; when no service was
//!   left it creates one. Replies are matched to requests by id; `ForwardRequest` and
//!   `ApiResponseObserved` go to the session's host.
//! - **Loss.** When the service dies or closes a session on its own, only the hosts of those
//!   sessions replace their views; nothing else is touched.
//! - **Recovery.** After a recovery pass found a service, the app is told which owners the
//!   ledger names ([`PanelSessions::on_recovered`]) so it can mount their panels, open and
//!   parked, before the sessions' grace ends; sessions no panel claims within
//!   [`UNCLAIMED_GRACE`] are closed.

use crate::panel_service::{
    BridgeSessionId, RuntimeEvent, ServiceToShell, SessionConfig, SessionLedger, ShellToService,
};
use crate::web_panel::WebPanelHost;
use conn_panel_service_proto::{ErrorCode, RequestId, SessionSnapshot};
use futures::StreamExt as _;
use gpui_kit::{App, BorrowAppContext as _, Global, WeakEntity};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// How long recovered sessions wait for a panel to claim them before they are closed.
pub const UNCLAIMED_GRACE: Duration = Duration::from_secs(20);

/// Where commands go and events come from.
pub trait ServiceTransport: Send + Sync {
    /// Calls `listener` with every event from now on, on any thread.
    fn listen(&self, listener: Box<dyn Fn(&RuntimeEvent) + Send + Sync>);
    /// Sends `command`.
    ///
    /// # Errors
    ///
    /// When no service is connected.
    fn send(&self, command: ShellToService) -> Result<(), String>;
    /// Connects, starting the service if none runs.
    fn request(&self);
    /// Looks for a service an earlier Commander left, never starting one.
    fn recover(&self);
    /// Whether a service is connected now.
    fn connected(&self) -> bool;
    /// Whether this process detached from the service for the next Commander.
    fn detaching(&self) -> bool;
    /// The connected service process, when one is connected.
    fn service_identity(&self) -> Option<crate::panel_service::ServiceIdentity>;
}

/// The process's runtime.
struct RuntimeTransport;

impl ServiceTransport for RuntimeTransport {
    fn listen(&self, listener: Box<dyn Fn(&RuntimeEvent) + Send + Sync>) {
        crate::panel_service::runtime().listen(listener);
    }

    fn send(&self, command: ShellToService) -> Result<(), String> {
        crate::panel_service::runtime().send(command)
    }

    fn request(&self) {
        crate::panel_service::request();
    }

    fn recover(&self) {
        crate::panel_service::prepare_after_launch();
    }

    fn connected(&self) -> bool {
        crate::panel_service::runtime().is_running()
    }

    fn detaching(&self) -> bool {
        crate::panel_service::runtime().quit_mode()
            == Some(crate::panel_service::ServiceQuit::Detach)
    }

    fn service_identity(&self) -> Option<crate::panel_service::ServiceIdentity> {
        crate::panel_service::runtime()
            .service_pid()
            .and_then(crate::panel_service::ServiceIdentity::of_pid)
    }
}

/// A session id together with the connection it was valid on; see
/// [`PanelSessions::close_lease`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionLease {
    session_id: BridgeSessionId,
    epoch: u64,
    service: Option<crate::panel_service::ServiceIdentity>,
}

/// A reply to one request.
#[derive(Clone, Debug)]
pub enum Reply {
    /// `SessionCreated` or `SessionAttached`.
    Session(SessionSnapshot),
    /// `RequestsCloseBegun`.
    CloseBegun {
        /// Whether the page used its saved requests.
        used: bool,
    },
    /// `SessionClosed` for this request.
    Closed,
    /// `Error`, or the connection ended first.
    Error {
        /// What kind of failure.
        code: Option<ErrorCode>,
        /// What failed.
        message: String,
    },
}

type Waiter = Box<dyn FnOnce(Reply, &mut App)>;
type Queued = Box<dyn FnOnce(&mut App)>;
type RecoveredObserver = Box<dyn Fn(&BTreeSet<String>, &mut App)>;

/// The app's sessions.
pub struct PanelSessions {
    transport: Arc<dyn ServiceTransport>,
    next_request: u64,
    waiters: HashMap<u64, Waiter>,
    hosts: HashMap<BridgeSessionId, WeakEntity<WebPanelHost>>,
    /// What waits for a connection.
    queued: Vec<Queued>,
    /// What waits for the recovery pass to settle.
    awaiting_recovery: Vec<Queued>,
    /// Whether a recovery pass settled (found a service, or none).
    recovery_settled: bool,
    /// Whether a recovery pass was asked for.
    recovery_asked: bool,
    ledger: SessionLedger,
    ledger_path: Option<PathBuf>,
    /// Owner keys the recovered ledger named that no panel claimed yet.
    unclaimed: BTreeSet<String>,
    recovered_observers: Vec<RecoveredObserver>,
    /// Bumped whenever the connection ends or a different service connects: session ids from
    /// an older epoch may name another panel's session now.
    epoch: u64,
    /// Every command sent, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub sent: Vec<ShellToService>,
}

impl Global for PanelSessions {}

impl std::fmt::Debug for PanelSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PanelSessions")
            .field("sessions", &self.hosts.len())
            .field("waiters", &self.waiters.len())
            .finish_non_exhaustive()
    }
}

impl PanelSessions {
    fn new(transport: Arc<dyn ServiceTransport>, ledger_path: Option<PathBuf>) -> Self {
        let ledger = ledger_path
            .as_deref()
            .map(SessionLedger::load)
            .unwrap_or_default();
        Self {
            transport,
            next_request: 1,
            waiters: HashMap::new(),
            hosts: HashMap::new(),
            queued: Vec::new(),
            awaiting_recovery: Vec::new(),
            recovery_settled: false,
            recovery_asked: false,
            ledger,
            ledger_path,
            unclaimed: BTreeSet::new(),
            recovered_observers: Vec::new(),
            epoch: 0,
            #[cfg(any(test, feature = "test-support"))]
            sent: Vec::new(),
        }
    }

    /// Installs the hub with `transport`, replacing one installed before, and starts its event
    /// loop.
    pub fn install(
        transport: Arc<dyn ServiceTransport>,
        ledger_path: Option<PathBuf>,
        cx: &mut App,
    ) {
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<RuntimeEvent>();
        transport.listen(Box::new(move |event| {
            let _ = tx.unbounded_send(event.clone());
        }));
        cx.set_global(Self::new(transport, ledger_path));
        cx.spawn(async move |cx| {
            while let Some(event) = rx.next().await {
                cx.update(|cx| Self::on_event(event, cx));
            }
        })
        .detach();
    }

    /// The hub, installed on first use: the process runtime and its ledger in the app, the
    /// auto-answering fake in tests.
    fn ensure(cx: &mut App) {
        if cx.has_global::<Self>() {
            return;
        }
        #[cfg(any(test, feature = "test-support"))]
        if conn_ui::in_test() {
            Self::install(Arc::new(AutoService::default()), None, cx);
            return;
        }
        let ledger = conn_web::AppChannel::for_build()
            .profile_dir()
            .ok()
            .map(|dir| dir.join("panel-sessions.json"));
        Self::install(Arc::new(RuntimeTransport), ledger, cx);
    }

    fn with<R>(cx: &mut App, f: impl FnOnce(&mut Self) -> R) -> R {
        Self::ensure(cx);
        cx.update_global::<Self, R>(|hub, _| f(hub))
    }

    /// Calls `observer` after each recovery pass that found a service, with the owner keys the
    /// ledger names: the app mounts their panels (open and parked) so they reattach in time.
    pub fn on_recovered(cx: &mut App, observer: impl Fn(&BTreeSet<String>, &mut App) + 'static) {
        Self::with(cx, |hub| hub.recovered_observers.push(Box::new(observer)));
    }

    /// Whether this process detached from the service for the next Commander.
    pub fn detaching(cx: &mut App) -> bool {
        Self::with(cx, |hub| hub.transport.detaching())
    }

    /// The transport, for a host that must send from its `Drop`.
    pub fn transport(cx: &mut App) -> Arc<dyn ServiceTransport> {
        Self::with(cx, |hub| Arc::clone(&hub.transport))
    }

    /// The session the ledger records for `owner`, if any.
    pub fn recorded(owner: &str, cx: &mut App) -> Option<BridgeSessionId> {
        Self::with(cx, |hub| hub.ledger.sessions.get(owner).copied())
    }

    /// Sends `command` now when connected; drops it otherwise (a session's commands mean nothing
    /// to a service that does not hold it).
    pub fn send(command: ShellToService, cx: &mut App) {
        Self::with(cx, |hub| hub.send_now(command));
    }

    fn send_now(&mut self, command: ShellToService) {
        #[cfg(any(test, feature = "test-support"))]
        self.sent.push(command.clone());
        if let Err(err) = self.transport.send(command) {
            log::debug!("a panel service command was not sent: {err}");
        }
    }

    /// Sends the command `make` builds with a fresh request id and calls `then` with its reply.
    /// Waits for a connection first (and asks for one, starting the service if needed).
    pub fn request(
        make: impl FnOnce(RequestId) -> ShellToService + 'static,
        then: impl FnOnce(Reply, &mut App) + 'static,
        cx: &mut App,
    ) {
        let send = move |cx: &mut App| {
            Self::with(cx, |hub| {
                let id = hub.next_request;
                hub.next_request += 1;
                hub.waiters.insert(id, Box::new(then));
                hub.send_now(make(RequestId(id)));
            });
        };
        let connected = Self::with(cx, |hub| hub.transport.connected());
        if connected {
            send(cx);
        } else {
            Self::with(cx, |hub| {
                hub.queued.push(Box::new(send));
                hub.transport.request();
            });
        }
    }

    /// Opens a session for `host` under `config.owner_panel_key`: attaches to the one the ledger
    /// records (once the recovery pass settled), else creates one. `then` gets the snapshot and
    /// whether it was recovered, or the failure.
    pub fn open(
        config: SessionConfig,
        host: WeakEntity<WebPanelHost>,
        then: impl FnOnce(Result<(SessionSnapshot, bool), String>, &mut App) + 'static,
        cx: &mut App,
    ) {
        let owner = config.owner_panel_key.clone().unwrap_or_default();
        let recorded = Self::with(cx, |hub| hub.ledger.sessions.get(&owner).copied());
        if recorded.is_none() {
            Self::create(config, host, then, cx);
            return;
        }
        let attach = move |cx: &mut App| {
            let connected = Self::with(cx, |hub| hub.transport.connected());
            // Read again: the ledger is dropped when the connected service is not the one it
            // was recorded with.
            let recorded = Self::with(cx, |hub| hub.ledger.sessions.get(&owner).copied());
            let Some(session_id) = recorded.filter(|_| connected) else {
                Self::create(config, host, then, cx);
                return;
            };
            Self::with(cx, |hub| {
                hub.unclaimed.remove(&owner);
            });
            let retry_config = config.clone();
            let retry_host = host.clone();
            let owner_for_reply = owner.clone();
            Self::request(
                move |request_id| ShellToService::AttachSession {
                    request_id,
                    session_id,
                    config: None,
                },
                move |reply, cx| match reply {
                    Reply::Session(snapshot)
                        if snapshot.config.owner_panel_key.as_deref()
                            == Some(owner_for_reply.as_str()) =>
                    {
                        Self::with(cx, |hub| {
                            hub.hosts.insert(snapshot.session_id, retry_host);
                        });
                        then(Ok((snapshot, true)), cx);
                    }
                    Reply::Session(_) => {
                        // Another owner's session (a stale record): never take it over, and never
                        // close it, it is someone else's. Only the record goes.
                        Self::forget_owner(&owner_for_reply, cx);
                        Self::create(retry_config, retry_host, then, cx);
                    }
                    _ => {
                        Self::forget_owner(&owner_for_reply, cx);
                        Self::create(retry_config, retry_host, then, cx);
                    }
                },
                cx,
            );
        };
        let settled = Self::with(cx, |hub| hub.recovery_settled);
        if settled {
            attach(cx);
        } else {
            Self::with(cx, |hub| {
                hub.awaiting_recovery.push(Box::new(attach));
                if !hub.recovery_asked {
                    hub.recovery_asked = true;
                    hub.transport.recover();
                }
            });
        }
    }

    fn create(
        config: SessionConfig,
        host: WeakEntity<WebPanelHost>,
        then: impl FnOnce(Result<(SessionSnapshot, bool), String>, &mut App) + 'static,
        cx: &mut App,
    ) {
        Self::request(
            move |request_id| ShellToService::CreateSession { request_id, config },
            move |reply, cx| match reply {
                Reply::Session(snapshot) => {
                    Self::with(cx, |hub| {
                        hub.hosts.insert(snapshot.session_id, host);
                        if let Some(owner) = snapshot.config.owner_panel_key.clone() {
                            hub.ledger.sessions.insert(owner, snapshot.session_id);
                            hub.save_ledger();
                        }
                    });
                    then(Ok((snapshot, false)), cx);
                }
                Reply::Error { message, .. } => then(Err(message), cx),
                other => then(Err(format!("unexpected reply: {other:?}")), cx),
            },
            cx,
        );
    }

    /// Records that `session_id` now belongs to `host` (after an attach the host accepted).
    pub fn adopt(session_id: BridgeSessionId, owner: Option<&str>, cx: &mut App) {
        Self::with(cx, |hub| {
            if let Some(owner) = owner {
                hub.ledger.sessions.insert(owner.to_owned(), session_id);
                hub.save_ledger();
            }
        });
    }

    /// What a deferred close needs to know that `session_id` still names the same session.
    pub fn lease(session_id: BridgeSessionId, cx: &mut App) -> SessionLease {
        Self::with(cx, |hub| SessionLease {
            session_id,
            epoch: hub.epoch,
            service: hub.transport.service_identity(),
        })
    }

    /// Closes the leased session, unless the connection ended or another service connected
    /// since: a restarted service numbers its sessions from 1 again, so the id may name another
    /// panel's session (the leased one ended with its service).
    pub fn close_lease(lease: SessionLease, cx: &mut App) {
        let current = Self::with(cx, |hub| {
            hub.epoch == lease.epoch
                || (lease.service.is_some() && hub.transport.service_identity() == lease.service)
        });
        if current {
            Self::close(lease.session_id, cx);
        } else {
            log::debug!(
                "panel session {:?} ended with its service; nothing to close",
                lease.session_id
            );
        }
    }

    /// Closes `session_id` and forgets it.
    pub fn close(session_id: BridgeSessionId, cx: &mut App) {
        Self::forget_session(session_id, cx);
        Self::close_detached(session_id, cx);
    }

    fn close_detached(session_id: BridgeSessionId, cx: &mut App) {
        Self::request(
            move |request_id| ShellToService::CloseSession {
                request_id,
                session_id,
            },
            |_, _| {},
            cx,
        );
    }

    /// Forgets `session_id` without closing it (it is gone, or closed already).
    pub fn forget_session(session_id: BridgeSessionId, cx: &mut App) {
        Self::with(cx, |hub| {
            hub.hosts.remove(&session_id);
            let before = hub.ledger.sessions.len();
            hub.ledger.sessions.retain(|_, id| *id != session_id);
            if hub.ledger.sessions.len() != before {
                hub.save_ledger();
            }
        });
    }

    fn forget_owner(owner: &str, cx: &mut App) {
        Self::with(cx, |hub| {
            if hub.ledger.sessions.remove(owner).is_some() {
                hub.save_ledger();
            }
            hub.unclaimed.remove(owner);
        });
    }

    /// Keeps the ledger only when it was recorded with the service connected now; any other
    /// service's session ids would name its own, unrelated sessions.
    fn reconcile_ledger(&mut self) {
        let current = self.transport.service_identity();
        if self.ledger.service != current {
            self.epoch += 1;
        }
        if self.ledger.service != current || current.is_none() {
            self.ledger.sessions.clear();
            self.unclaimed.clear();
        }
        self.ledger.service = current;
        self.save_ledger();
    }

    fn drop_ledger(&mut self) {
        self.ledger = SessionLedger::default();
        self.unclaimed.clear();
        self.save_ledger();
    }

    fn save_ledger(&self) {
        if let Some(path) = &self.ledger_path
            && let Err(err) = self.ledger.save(path)
        {
            log::warn!("could not record the panel sessions: {err}");
        }
    }

    /// Handles one runtime event on the main thread.
    pub fn on_event(event: RuntimeEvent, cx: &mut App) {
        Self::ensure(cx);
        match event {
            RuntimeEvent::Connected { recovered } => {
                let (queued, awaiting, owners, observers) =
                    cx.update_global::<Self, _>(|hub, _| {
                        hub.reconcile_ledger();
                        let queued = std::mem::take(&mut hub.queued);
                        let awaiting = if recovered || !hub.recovery_settled {
                            hub.recovery_settled = true;
                            std::mem::take(&mut hub.awaiting_recovery)
                        } else {
                            Vec::new()
                        };
                        let owners: BTreeSet<String> = if recovered {
                            hub.ledger.sessions.keys().cloned().collect()
                        } else {
                            BTreeSet::new()
                        };
                        if recovered {
                            hub.unclaimed = owners.clone();
                        }
                        let observers = std::mem::take(&mut hub.recovered_observers);
                        (queued, awaiting, owners, observers)
                    });
                for run in queued {
                    run(cx);
                }
                for run in awaiting {
                    run(cx);
                }
                if recovered && !owners.is_empty() {
                    for observer in &observers {
                        observer(&owners, cx);
                    }
                    Self::close_unclaimed_later(cx);
                }
                cx.update_global::<Self, _>(|hub, _| {
                    let added = std::mem::replace(&mut hub.recovered_observers, observers);
                    hub.recovered_observers.extend(added);
                });
            }
            RuntimeEvent::NothingToRecover => {
                let awaiting = cx.update_global::<Self, _>(|hub, _| {
                    // No service was left: every recorded session went with it.
                    hub.drop_ledger();
                    hub.recovery_settled = true;
                    std::mem::take(&mut hub.awaiting_recovery)
                });
                for run in awaiting {
                    run(cx);
                }
            }
            RuntimeEvent::Lost => {
                let (waiters, hosts) = cx.update_global::<Self, _>(|hub, _| {
                    let waiters: Vec<Waiter> = hub.waiters.drain().map(|(_, w)| w).collect();
                    let hosts: Vec<WeakEntity<WebPanelHost>> =
                        hub.hosts.drain().map(|(_, h)| h).collect();
                    hub.ledger.sessions.clear();
                    hub.save_ledger();
                    hub.epoch += 1;
                    (waiters, hosts)
                });
                for waiter in waiters {
                    waiter(
                        Reply::Error {
                            code: None,
                            message: "the panel service connection ended".into(),
                        },
                        cx,
                    );
                }
                // Only bridge-backed hosts hold sessions: only they replace their views.
                for host in hosts {
                    let _ = host.update(cx, |host, cx| host.session_lost(cx));
                }
            }
            RuntimeEvent::Message(message) => Self::dispatch(message, cx),
        }
    }

    fn close_unclaimed_later(cx: &mut App) {
        cx.spawn(async move |cx| {
            cx.background_executor().timer(UNCLAIMED_GRACE).await;
            cx.update(|cx| {
                let stale: Vec<BridgeSessionId> = cx.update_global::<Self, _>(|hub, _| {
                    let owners = std::mem::take(&mut hub.unclaimed);
                    let stale = owners
                        .iter()
                        .filter_map(|owner| hub.ledger.sessions.remove(owner))
                        .collect();
                    hub.save_ledger();
                    stale
                });
                for session_id in stale {
                    Self::close_detached(session_id, cx);
                }
            });
        })
        .detach();
    }

    fn take_waiter(request_id: RequestId, cx: &mut App) -> Option<Waiter> {
        cx.update_global::<Self, _>(|hub, _| hub.waiters.remove(&request_id.0))
    }

    fn host(session_id: BridgeSessionId, cx: &mut App) -> Option<WeakEntity<WebPanelHost>> {
        cx.update_global::<Self, _>(|hub, _| hub.hosts.get(&session_id).cloned())
    }

    fn dispatch(message: ServiceToShell, cx: &mut App) {
        match message {
            ServiceToShell::SessionCreated {
                request_id,
                session,
            }
            | ServiceToShell::SessionAttached {
                request_id,
                session,
            } => {
                if let Some(waiter) = Self::take_waiter(request_id, cx) {
                    waiter(Reply::Session(session), cx);
                }
            }
            ServiceToShell::RequestsCloseBegun {
                request_id, used, ..
            } => {
                if let Some(waiter) = Self::take_waiter(request_id, cx) {
                    waiter(Reply::CloseBegun { used }, cx);
                }
            }
            ServiceToShell::Error {
                request_id: Some(request_id),
                code,
                message,
            } => {
                if let Some(waiter) = Self::take_waiter(request_id, cx) {
                    waiter(Reply::Error { code, message }, cx);
                }
            }
            ServiceToShell::Error {
                request_id: None,
                message,
                ..
            } => log::warn!("the panel service reported: {message}"),
            ServiceToShell::SessionClosed {
                request_id: Some(request_id),
                session_id,
                ..
            } => {
                let host = Self::host(session_id, cx);
                Self::forget_session(session_id, cx);
                if let Some(waiter) = Self::take_waiter(request_id, cx) {
                    waiter(Reply::Closed, cx);
                }
                // A host closing its own session gave it up first; one that still holds it lost
                // it, and gets a new session and view.
                if let Some(host) = host {
                    let _ = host.update(cx, |host, cx| {
                        if host.session_id() == Some(session_id) {
                            host.session_lost(cx);
                        }
                    });
                }
            }
            ServiceToShell::SessionClosed {
                request_id: None,
                session_id,
                ..
            } => {
                // The service ended it (its grace ran out, or it is exiting): only its host
                // replaces its view.
                let host = Self::host(session_id, cx);
                Self::forget_session(session_id, cx);
                if let Some(host) = host {
                    let _ = host.update(cx, |host, cx| host.session_lost(cx));
                }
            }
            ServiceToShell::ServiceExiting => {}
            ServiceToShell::ForwardRequest {
                forward_id,
                session_id,
                request,
                ..
            } => {
                let outcome = Self::host(session_id, cx).and_then(|host| {
                    host.update(cx, |host, cx| host.forward(forward_id, request, cx))
                        .ok()
                });
                if outcome.is_none() {
                    Self::send(
                        ShellToService::ForwardReply {
                            forward_id,
                            outcome: conn_panel_service_proto::ForwardOutcome::Forbidden {
                                message: "The panel is gone".into(),
                            },
                        },
                        cx,
                    );
                }
            }
            ServiceToShell::ApiResponseObserved {
                session_id,
                method,
                url,
                response,
            } => {
                if let Some(host) = Self::host(session_id, cx) {
                    let _ = host.update(cx, |host, cx| {
                        host.api_response_observed(method, url, response, cx);
                    });
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The test service
// ---------------------------------------------------------------------------------------------

/// A pretend service for tests: it answers every request at once, as the real one would, and
/// records what it was sent.
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct AutoService {
    state: std::sync::Mutex<AutoState>,
}

#[cfg(any(test, feature = "test-support"))]
impl std::fmt::Debug for AutoService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutoService").finish_non_exhaustive()
    }
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct AutoState {
    listeners: Vec<Arc<dyn Fn(&RuntimeEvent) + Send + Sync>>,
    connected: bool,
    detaching: bool,
    /// Whether replies are held for the test to release.
    manual: bool,
    next_session: u64,
    sessions: HashMap<BridgeSessionId, SessionSnapshot>,
    sent: Vec<ShellToService>,
    requests: usize,
    recoveries: usize,
    /// What a recovery pass finds.
    left_running: bool,
    /// Which run of the service this is: a fresh start is a new one, whose session ids start
    /// again at 1.
    incarnation: u64,
}

#[cfg(any(test, feature = "test-support"))]
impl AutoService {
    /// A service that is not running yet; it starts when asked.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, AutoState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn emit(&self, event: &RuntimeEvent) {
        let listeners = self.lock().listeners.clone();
        for listener in listeners {
            listener(event);
        }
    }

    /// Every command sent so far.
    #[must_use]
    pub fn sent(&self) -> Vec<ShellToService> {
        self.lock().sent.clone()
    }

    /// How many times a connection (with a start) was asked for.
    #[must_use]
    pub fn requests(&self) -> usize {
        self.lock().requests
    }

    /// How many recovery passes were asked for.
    #[must_use]
    pub fn recoveries(&self) -> usize {
        self.lock().recoveries
    }

    /// Makes a recovery pass find a service holding `sessions` (an earlier Commander's).
    pub fn leave_running(&self, sessions: Vec<SessionSnapshot>) {
        let mut state = self.lock();
        state.left_running = true;
        for session in sessions {
            state.next_session = state.next_session.max(session.session_id.0);
            state.sessions.insert(session.session_id, session);
        }
    }

    /// The identity of the service process as it runs now.
    #[must_use]
    pub fn identity(&self) -> crate::panel_service::ServiceIdentity {
        crate::panel_service::ServiceIdentity {
            pid: 4_000,
            start_time_us: self.lock().incarnation,
        }
    }

    /// Marks this process as detaching (an update restart or handover).
    pub fn set_detaching(&self, detaching: bool) {
        self.lock().detaching = detaching;
    }

    /// Delivers `event` as the runtime would.
    pub fn inject(&self, event: &RuntimeEvent) {
        if matches!(event, RuntimeEvent::Lost) {
            let mut state = self.lock();
            state.connected = false;
            state.left_running = false;
            state.sessions.clear();
        }
        self.emit(event);
    }

    /// The session snapshot the service holds for `session_id`.
    #[must_use]
    pub fn session(&self, session_id: BridgeSessionId) -> Option<SessionSnapshot> {
        self.lock().sessions.get(&session_id).cloned()
    }

    /// Holds replies to `CreateSession` and friends until the test answers them itself.
    pub fn set_manual(&self, manual: bool) {
        self.lock().manual = manual;
    }

    fn answer(&self, command: &ShellToService) -> Option<ServiceToShell> {
        let mut state = self.lock();
        if state.manual {
            return None;
        }
        Some(match command.clone() {
            ShellToService::CreateSession { request_id, config } => {
                state.next_session += 1;
                let id = BridgeSessionId(state.next_session);
                let session = SessionSnapshot {
                    session_id: id,
                    port: u16::try_from(41_000 + state.next_session).unwrap_or(41_000),
                    bearer_token: format!("{:064x}", state.next_session),
                    config,
                };
                state.sessions.insert(id, session.clone());
                ServiceToShell::SessionCreated {
                    request_id,
                    session,
                }
            }
            ShellToService::AttachSession {
                request_id,
                session_id,
                config,
            } => match state.sessions.get_mut(&session_id) {
                Some(session) => {
                    if let Some(config) = config {
                        session.config = config;
                    }
                    ServiceToShell::SessionAttached {
                        request_id,
                        session: session.clone(),
                    }
                }
                None => unknown(request_id, session_id),
            },
            ShellToService::UpdateSession {
                request_id,
                session_id,
                config,
            } => match state.sessions.get_mut(&session_id) {
                Some(session) => {
                    session.config = config;
                    ServiceToShell::SessionAttached {
                        request_id,
                        session: session.clone(),
                    }
                }
                None => unknown(request_id, session_id),
            },
            ShellToService::UpdateRequestsScope {
                request_id,
                session_id,
                scope,
            } => match state.sessions.get_mut(&session_id) {
                Some(session) => {
                    let ambiguous = matches!(
                        (&session.config.requests_scope, &scope),
                        (Some(old), Some(new))
                            if old.project == new.project && old.environment != new.environment
                    );
                    if ambiguous {
                        ServiceToShell::Error {
                            request_id: Some(request_id),
                            code: Some(ErrorCode::RequestsScopeAmbiguous),
                            message: "ambiguous".into(),
                        }
                    } else {
                        session.config.requests_scope = scope;
                        ServiceToShell::SessionAttached {
                            request_id,
                            session: session.clone(),
                        }
                    }
                }
                None => unknown(request_id, session_id),
            },
            ShellToService::SetMcpContext {
                request_id,
                session_id,
                context,
            } => match state.sessions.get_mut(&session_id) {
                Some(session) => {
                    session.config.mcp_context = context;
                    ServiceToShell::SessionAttached {
                        request_id,
                        session: session.clone(),
                    }
                }
                None => unknown(request_id, session_id),
            },
            ShellToService::SetMcpEditorVisible {
                request_id,
                session_id,
                visible,
            } => match state.sessions.get_mut(&session_id) {
                Some(session) => {
                    session.config.mcp_editor_visible = visible;
                    ServiceToShell::SessionAttached {
                        request_id,
                        session: session.clone(),
                    }
                }
                None => unknown(request_id, session_id),
            },
            ShellToService::CloseSession {
                request_id,
                session_id,
            } => match state.sessions.remove(&session_id) {
                Some(_) => ServiceToShell::SessionClosed {
                    request_id: Some(request_id),
                    session_id,
                    reason: conn_panel_service_proto::CloseReason::Requested,
                },
                None => unknown(request_id, session_id),
            },
            ShellToService::BeginRequestsClose {
                request_id,
                session_id,
            } => ServiceToShell::RequestsCloseBegun {
                request_id,
                session_id,
                used: state
                    .sessions
                    .get(&session_id)
                    .is_some_and(|session| session.config.requests_store_trusted),
            },
            _ => return None,
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
fn unknown(request_id: RequestId, session_id: BridgeSessionId) -> ServiceToShell {
    ServiceToShell::Error {
        request_id: Some(request_id),
        code: Some(ErrorCode::UnknownSession),
        message: format!("no session {}", session_id.0),
    }
}

#[cfg(any(test, feature = "test-support"))]
impl ServiceTransport for AutoService {
    fn listen(&self, listener: Box<dyn Fn(&RuntimeEvent) + Send + Sync>) {
        self.lock().listeners.push(Arc::from(listener));
    }

    fn send(&self, command: ShellToService) -> Result<(), String> {
        {
            let mut state = self.lock();
            if !state.connected {
                return Err("not connected".into());
            }
            state.sent.push(command.clone());
        }
        if let Some(reply) = self.answer(&command) {
            self.emit(&RuntimeEvent::Message(reply));
        }
        Ok(())
    }

    fn request(&self) {
        {
            let mut state = self.lock();
            state.requests += 1;
            if state.connected {
                return;
            }
            state.connected = true;
            if !state.left_running {
                // A fresh service: a new process, numbering its sessions from 1 again.
                state.incarnation += 1;
                state.sessions.clear();
                state.next_session = 0;
            }
            state.left_running = false;
        }
        self.emit(&RuntimeEvent::Connected { recovered: false });
    }

    fn recover(&self) {
        let found = {
            let mut state = self.lock();
            state.recoveries += 1;
            if state.connected {
                return;
            }
            if state.left_running {
                state.connected = true;
            }
            state.left_running
        };
        self.emit(&if found {
            RuntimeEvent::Connected { recovered: true }
        } else {
            RuntimeEvent::NothingToRecover
        });
    }

    fn connected(&self) -> bool {
        self.lock().connected
    }

    fn detaching(&self) -> bool {
        self.lock().detaching
    }

    fn service_identity(&self) -> Option<crate::panel_service::ServiceIdentity> {
        let state = self.lock();
        state
            .connected
            .then_some(crate::panel_service::ServiceIdentity {
                pid: 4_000,
                start_time_us: state.incarnation,
            })
    }
}
