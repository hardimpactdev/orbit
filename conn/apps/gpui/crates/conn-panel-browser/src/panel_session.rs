//! The GPUI side of the persistent web-panel service: [`PanelSessions`], one per app, pairs each
//! bridge-backed [`WebPanelHost`] with its service session.
//!
//! - **Transport.** Commands go out and events come in through a [`ServiceTransport`]: the
//!   process's [`crate::panel_service::PanelServiceRuntime`] in the app, a scripted fake in
//!   tests. Events reach the main thread over one channel and are dispatched there.
//! - **Sessions.** A host asks for a session ([`PanelSessions::open`]); the hub starts the
//!   service only then, queues the request until it is connected, and hands the host its
//!   session. A host whose owner key the [`SessionLedger`] names first waits for the coalesced
//!   recovery pass and attaches to the session an earlier Conn left; when no service was
//!   left it creates one. Replies are matched to requests by id; `ForwardRequest` and
//!   `ApiResponseObserved` go to the session's host.
//! - **Fencing.** A session id means something only to the service (and the connection) that
//!   gave it out. Every session command goes out on one named connection
//!   ([`PanelSessions::request_on`], [`ServiceTransport::send_on`]) and is dropped, never queued,
//!   when that connection ended; an answer to a forwarded request goes back on the connection the
//!   request came on ([`ReplyHandle`]).
//! - **Link loss.** When the connection ends, the hosts' sessions are suspended, not dropped:
//!   the service may have survived, holding them through its grace. The hub reconnects once.
//!   When the same service answers, each suspended host attaches its session again in place
//!   (same session, same page, no new view); when another service answers (or none can start),
//!   only the bridge-backed hosts replace their views.
//! - **Recovery.** After a recovery pass found a service, the app is told which owners the
//!   ledger names ([`PanelSessions::on_recovered`]) so it can mount their panels, open and
//!   parked, before the sessions' grace ends; sessions no panel claims within
//!   [`UNCLAIMED_GRACE`] are closed.

use crate::panel_service::{
    BridgeSessionId, ConnectionId, ReplyHandle, RuntimeEvent, ServiceToShell, SessionConfig,
    SessionLedger, ShellToService,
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
    /// Sends `command` on `connection`, only while it is the live connection.
    ///
    /// # Errors
    ///
    /// When `connection` ended (or another took its place): nothing is sent.
    fn send_on(&self, connection: ConnectionId, command: ShellToService) -> Result<(), String>;
    /// Connects, starting the service if none runs.
    fn request(&self);
    /// Looks for a service an earlier Conn left, never starting one.
    fn recover(&self);
    /// Whether a service is connected now.
    fn connected(&self) -> bool;
    /// Whether this process detached from the service for the next Conn.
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

    fn send_on(&self, connection: ConnectionId, command: ShellToService) -> Result<(), String> {
        crate::panel_service::runtime().send_on(connection, command)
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
    connection: Option<ConnectionId>,
}

impl SessionLease {
    /// `session_id`, valid on `connection` (`None`: on none, so nothing is ever sent for it).
    #[must_use]
    pub const fn new(session_id: BridgeSessionId, connection: Option<ConnectionId>) -> Self {
        Self {
            session_id,
            connection,
        }
    }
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
    /// `Error`, or the connection ended first (`code: None`).
    Error {
        /// What kind of failure.
        code: Option<ErrorCode>,
        /// What failed.
        message: String,
    },
}

impl Reply {
    /// The connection ended before the answer came.
    fn connection_ended() -> Self {
        Self::Error {
            code: None,
            message: "the panel service connection ended".into(),
        }
    }
}

type Waiter = Box<dyn FnOnce(Reply, &mut App)>;
type Queued = Box<dyn FnOnce(&mut App)>;
type RecoveredObserver = Box<dyn Fn(&BTreeSet<String>, &mut App)>;

/// A request waiting for a connection. Only requests that name no session wait: a session's
/// commands mean nothing to another connection's service.
struct Pending {
    id: u64,
    command: ShellToService,
    then: Waiter,
}

/// The app's sessions.
pub struct PanelSessions {
    transport: Arc<dyn ServiceTransport>,
    next_request: u64,
    waiters: HashMap<u64, Waiter>,
    hosts: HashMap<BridgeSessionId, WeakEntity<WebPanelHost>>,
    /// Sessions whose connection ended, by id, with the host that held them: attached again in
    /// place when the same service answers, else replaced.
    reattaching: HashMap<BridgeSessionId, WeakEntity<WebPanelHost>>,
    /// The connection the hub last heard connect, until it heard it end.
    connection: Option<ConnectionId>,
    /// What waits for a connection.
    queued: Vec<Pending>,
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
    /// Bumped whenever the connection ends or a different service connects.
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
            .field("reattaching", &self.reattaching.len())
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
            reattaching: HashMap::new(),
            connection: None,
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
        // Each message keeps the reply handle the transport bound when it read it.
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

    /// The Conn before this one has exited: what it recorded last is the truth. This process read
    /// the ledger when it started, and a pre-warmed one did that long ago. Call it before a panel
    /// asks for its session.
    pub fn reload_ledger(cx: &mut App) {
        Self::with(cx, |hub| {
            if let Some(path) = &hub.ledger_path {
                hub.ledger = SessionLedger::load(path);
            }
        });
    }

    /// Whether this process detached from the service for the next Conn.
    pub fn detaching(cx: &mut App) -> bool {
        Self::with(cx, |hub| hub.transport.detaching())
    }

    /// The transport, for a host that must send from its `Drop` or off the main thread.
    pub fn transport(cx: &mut App) -> Arc<dyn ServiceTransport> {
        Self::with(cx, |hub| Arc::clone(&hub.transport))
    }

    /// The connection the hub last heard connect, until it heard it end: the one a reply being
    /// handled now came on.
    pub fn connection(cx: &mut App) -> Option<ConnectionId> {
        Self::with(cx, |hub| hub.connection)
    }

    /// How many times the connection ended or a different service connected.
    pub fn epoch(cx: &mut App) -> u64 {
        Self::with(cx, |hub| hub.epoch)
    }

    /// The session the ledger records for `owner`, if any.
    pub fn recorded(owner: &str, cx: &mut App) -> Option<BridgeSessionId> {
        Self::with(cx, |hub| hub.ledger.sessions.get(owner).copied())
    }

    /// Records whether the page of `session_id` holds typed text, for the Conn that takes it over.
    pub(crate) fn note_typed(session_id: BridgeSessionId, typed: bool, cx: &mut App) {
        Self::with(cx, |hub| {
            let changed = if typed {
                hub.ledger.typed.insert(session_id)
            } else {
                hub.ledger.typed.remove(&session_id)
            };
            if changed {
                hub.save_ledger();
            }
        });
    }

    /// Whether text was typed into the page of `session_id`, by this Conn or an earlier one.
    pub(crate) fn typed(session_id: BridgeSessionId, cx: &mut App) -> bool {
        Self::with(cx, |hub| hub.ledger.typed.contains(&session_id))
    }

    /// Whether the page recorded for `owner` holds typed text, taken over yet or not.
    pub fn holds_text(owner: &str, cx: &mut App) -> bool {
        Self::any_holds_text(|key| key == owner, cx)
    }

    /// As [`Self::holds_text`], for every owner key that `is_owner` names.
    pub fn any_holds_text(is_owner: impl Fn(&str) -> bool, cx: &mut App) -> bool {
        Self::with(cx, |hub| {
            let mut sessions = hub.ledger.sessions.iter();
            sessions.any(|(owner, session)| hub.ledger.typed.contains(session) && is_owner(owner))
        })
    }

    /// Sends `command` on `connection` when it is still the live connection; drops it otherwise
    /// (a session's commands mean nothing to another connection's service).
    pub fn send_on(connection: Option<ConnectionId>, command: ShellToService, cx: &mut App) {
        Self::with(cx, |hub| {
            if let Some(connection) = connection {
                // A dropped command is expected after the link ended.
                let _ = hub.send_now(connection, command);
            }
        });
    }

    fn send_now(&mut self, connection: ConnectionId, command: ShellToService) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        let recorded = command.clone();
        match self.transport.send_on(connection, command) {
            Ok(()) => {
                #[cfg(any(test, feature = "test-support"))]
                self.sent.push(recorded);
                true
            }
            Err(err) => {
                log::debug!("a panel service command was not sent: {err}");
                false
            }
        }
    }

    /// Sends the command `make` builds with a fresh request id and calls `then` with its reply.
    /// For requests that name no session: it waits for a connection first (and asks for one,
    /// starting the service if needed).
    pub fn request(
        make: impl FnOnce(RequestId) -> ShellToService + 'static,
        then: impl FnOnce(Reply, &mut App) + 'static,
        cx: &mut App,
    ) {
        Self::with(cx, |hub| {
            let id = hub.next_request;
            hub.next_request += 1;
            let pending = Pending {
                id,
                command: make(RequestId(id)),
                then: Box::new(then),
            };
            hub.request_or_queue(pending);
        });
    }

    /// Sends `pending` on the connection the hub knows, else queues it for the next one.
    fn request_or_queue(&mut self, pending: Pending) {
        let Some(connection) = self.connection else {
            self.queued.push(pending);
            if !self.transport.connected() {
                self.transport.request();
            }
            return;
        };
        if self.send_now(connection, pending.command.clone()) {
            self.waiters.insert(pending.id, pending.then);
        } else {
            // The connection ended before the hub heard: the next one sends it.
            self.queued.push(pending);
            self.transport.request();
        }
    }

    /// Sends the command `make` builds on `connection` only, never queued across a disconnect,
    /// and calls `then` with its reply. Hands `then` back when nothing was sent (the connection
    /// ended, or none was named); the caller is then answered by the next `Lost` or `Connected`.
    ///
    /// # Errors
    ///
    /// `then`, when nothing was sent.
    pub fn request_on<T>(
        connection: Option<ConnectionId>,
        make: impl FnOnce(RequestId) -> ShellToService + 'static,
        then: T,
        cx: &mut App,
    ) -> Result<(), T>
    where
        T: FnOnce(Reply, &mut App) + 'static,
    {
        let Some(connection) = connection else {
            return Err(then);
        };
        Self::with(cx, |hub| {
            let id = hub.next_request;
            hub.next_request += 1;
            if hub.send_now(connection, make(RequestId(id))) {
                hub.waiters.insert(id, Box::new(then));
                Ok(())
            } else {
                Err(then)
            }
        })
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
            let connection = Self::with(cx, |hub| hub.connection);
            // Read again: the ledger is dropped when the connected service is not the one it
            // was recorded with.
            let recorded = Self::with(cx, |hub| hub.ledger.sessions.get(&owner).copied());
            let Some(session_id) = recorded.filter(|_| connection.is_some()) else {
                Self::create(config, host, then, cx);
                return;
            };
            Self::with(cx, |hub| {
                hub.unclaimed.remove(&owner);
            });
            let retry_config = config.clone();
            let retry_host = host.clone();
            let owner_for_reply = owner.clone();
            let answered = Self::request_on(
                connection,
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
            // The connection ended under it: the record cannot be checked; start afresh.
            if let Err(then) = answered {
                then(Reply::connection_ended(), cx);
            }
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

    /// `host` holds `session_id` again, on the live connection (a reattachment it accepted).
    pub(crate) fn register(
        session_id: BridgeSessionId,
        host: WeakEntity<WebPanelHost>,
        cx: &mut App,
    ) {
        Self::with(cx, |hub| {
            hub.reattaching.remove(&session_id);
            hub.hosts.insert(session_id, host);
        });
    }

    /// `session_id` waits for the next connection to be attached (or closed) again: its
    /// attachment could not be sent, or the connection ended before the answer.
    pub(crate) fn reattach_later(
        session_id: BridgeSessionId,
        host: WeakEntity<WebPanelHost>,
        cx: &mut App,
    ) {
        Self::with(cx, |hub| {
            hub.hosts.remove(&session_id);
            hub.reattaching.insert(session_id, host);
        });
    }

    /// Closes the leased session on the connection it was valid on; nothing is sent once that
    /// connection ended (a restarted service numbers its sessions from 1 again, so the id may
    /// name another panel's session). A session whose service survived is closed when the link
    /// comes back ([`PanelSessions::on_event`]).
    pub fn close_lease(lease: SessionLease, cx: &mut App) {
        Self::close_on(lease.connection, lease.session_id, None, cx);
    }

    /// Closes `session_id` on the live connection (one a reply handled now came on) and forgets
    /// it.
    pub fn close(session_id: BridgeSessionId, cx: &mut App) {
        let connection = Self::with(cx, |hub| hub.connection);
        Self::close_on(connection, session_id, None, cx);
    }

    /// Closes `session_id` on `connection` only. Sent: the session is forgotten. Not sent (that
    /// connection ended): its record goes, and `host`, when given, keeps it registered so the
    /// next link closes it on the same service (never on another).
    pub(crate) fn close_on(
        connection: Option<ConnectionId>,
        session_id: BridgeSessionId,
        host: Option<WeakEntity<WebPanelHost>>,
        cx: &mut App,
    ) {
        let sent = Self::request_on(
            connection,
            move |request_id| ShellToService::CloseSession {
                request_id,
                session_id,
            },
            |_, _| {},
            cx,
        )
        .is_ok();
        Self::forget_session(session_id, cx);
        if !sent {
            log::debug!(
                "panel session {:?}: its connection ended; not closed there",
                session_id
            );
            if let Some(host) = host {
                Self::with(cx, |hub| {
                    // Registered only while that connection is the one the hub knows: its `Lost`
                    // moves it to the sessions to reattach.
                    if connection.is_some() && hub.connection == connection {
                        hub.hosts.insert(session_id, host);
                    }
                });
            }
        }
    }

    /// Forgets `session_id` without closing it (it is gone, or closed already).
    pub fn forget_session(session_id: BridgeSessionId, cx: &mut App) {
        Self::with(cx, |hub| {
            hub.hosts.remove(&session_id);
            let before = hub.ledger.sessions.len();
            hub.ledger.sessions.retain(|_, id| *id != session_id);
            if hub.ledger.typed.remove(&session_id) || hub.ledger.sessions.len() != before {
                hub.save_ledger();
            }
        });
    }

    fn forget_owner(owner: &str, cx: &mut App) {
        Self::with(cx, |hub| {
            if let Some(session) = hub.ledger.sessions.remove(owner) {
                hub.ledger.typed.remove(&session);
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
            self.ledger.typed.clear();
            self.unclaimed.clear();
        } else if let Some(path) = &self.ledger_path {
            // The Conn before this one had the service until now, and wrote what was typed last.
            self.ledger.typed = SessionLedger::load(path).typed;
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
            RuntimeEvent::Connected {
                recovered,
                connection,
            } => Self::connected(recovered, connection, cx),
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
            RuntimeEvent::ConnectFailed => Self::connect_failed(cx),
            RuntimeEvent::Lost => Self::lost(cx),
            RuntimeEvent::Message(message, reply) => Self::dispatch(message, reply, cx),
        }
    }

    fn connected(recovered: bool, connection: ConnectionId, cx: &mut App) {
        let (queued, awaiting, owners, observers, reattaching, same_service) = cx
            .update_global::<Self, _>(|hub, _| {
                // Decided before the ledger is reconciled: whether the sessions held when the
                // link ended are this service's.
                let current = hub.transport.service_identity();
                let same_service = current.is_some() && hub.ledger.service == current;
                hub.connection = Some(connection);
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
                let reattaching: Vec<(BridgeSessionId, WeakEntity<WebPanelHost>)> =
                    hub.reattaching.drain().collect();
                (
                    queued,
                    awaiting,
                    owners,
                    observers,
                    reattaching,
                    same_service,
                )
            });
        for pending in queued {
            Self::with(cx, |hub| hub.request_or_queue(pending));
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
        for (session_id, host) in reattaching {
            match host.upgrade() {
                // The panel went while its link was down: its session is an orphan, closed on
                // the service that holds it and nowhere else.
                None if same_service => Self::close_on(Some(connection), session_id, None, cx),
                None => Self::forget_session(session_id, cx),
                Some(entity) if same_service => {
                    entity.update(cx, |host, cx| {
                        host.reattach(session_id, connection, cx);
                    });
                }
                // Another service: the session went with the old one.
                Some(entity) => {
                    Self::forget_session(session_id, cx);
                    entity.update(cx, |host, cx| host.session_lost(cx));
                }
            }
        }
    }

    fn connect_failed(cx: &mut App) {
        let (queued, reattaching) = cx.update_global::<Self, _>(|hub, _| {
            let queued = std::mem::take(&mut hub.queued);
            let reattaching: Vec<(BridgeSessionId, WeakEntity<WebPanelHost>)> =
                hub.reattaching.drain().collect();
            (queued, reattaching)
        });
        for pending in queued {
            (pending.then)(
                Reply::Error {
                    code: None,
                    message: "the panel service could not start".into(),
                },
                cx,
            );
        }
        // No service holds the suspended sessions for this shell now: each host starts over
        // (which asks for the service once more, and fails its own request if it cannot).
        for (session_id, host) in reattaching {
            Self::forget_session(session_id, cx);
            if let Some(entity) = host.upgrade() {
                entity.update(cx, |host, cx| host.session_lost(cx));
            }
        }
    }

    fn lost(cx: &mut App) {
        let (waiters, hosts) = cx.update_global::<Self, _>(|hub, _| {
            let waiters: Vec<Waiter> = hub.waiters.drain().map(|(_, w)| w).collect();
            hub.connection = None;
            hub.epoch += 1;
            // The ledger stays: the service may have survived, holding every session.
            let hosts: Vec<(BridgeSessionId, WeakEntity<WebPanelHost>)> =
                hub.hosts.drain().collect();
            hub.reattaching.extend(hosts.iter().cloned());
            (waiters, hosts)
        });
        // Only bridge-backed hosts hold sessions: only they are suspended. Their views stay.
        for (_, host) in hosts {
            let _ = host.update(cx, |host, cx| host.link_lost(cx));
        }
        for waiter in waiters {
            waiter(Reply::connection_ended(), cx);
        }
        let reconnect = Self::with(cx, |hub| {
            !hub.reattaching.is_empty() || !hub.queued.is_empty()
        });
        if reconnect {
            Self::with(cx, |hub| hub.transport.request());
        }
    }

    fn close_unclaimed_later(cx: &mut App) {
        cx.spawn(async move |cx| {
            cx.background_executor().timer(UNCLAIMED_GRACE).await;
            cx.update(|cx| {
                let (stale, connection) = cx.update_global::<Self, _>(|hub, _| {
                    let owners = std::mem::take(&mut hub.unclaimed);
                    let stale: Vec<BridgeSessionId> = owners
                        .iter()
                        .filter_map(|owner| hub.ledger.sessions.remove(owner))
                        .collect();
                    hub.save_ledger();
                    (stale, hub.connection)
                });
                for session_id in stale {
                    Self::close_on(connection, session_id, None, cx);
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

    fn dispatch(message: ServiceToShell, reply: ReplyHandle, cx: &mut App) {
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
                upstream_key,
                context_key,
                request,
            } => {
                let outcome = Self::host(session_id, cx).and_then(|host| {
                    host.update(cx, |host, cx| {
                        host.forward(
                            forward_id,
                            crate::web_panel::ForwardKeys {
                                upstream_key,
                                context_key,
                            },
                            request,
                            reply,
                            cx,
                        );
                    })
                    .ok()
                });
                if outcome.is_none() {
                    // Answered on the connection it came on, or not at all.
                    let transport = Self::transport(cx);
                    let _ = transport.send_on(
                        reply.connection(),
                        ShellToService::ForwardReply {
                            forward_id,
                            outcome: conn_panel_service_proto::ForwardOutcome::Forbidden {
                                message: "The panel is gone".into(),
                            },
                        },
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
/// records what it was sent. It models one service process (an incarnation) reached over
/// numbered connections: a link drop keeps the process and its sessions (detached, in their
/// grace), a loss ([`AutoService::inject`] of `Lost`) ends the process.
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

/// A `/conn/*` call a page made while no shell held its session, waiting in the grace queue
/// with the keys it was made under.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Debug)]
struct GraceCall {
    session_id: BridgeSessionId,
    upstream_key: Option<String>,
    context_key: Option<String>,
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
struct AutoState {
    listeners: Vec<Arc<dyn Fn(&RuntimeEvent) + Send + Sync>>,
    connected: bool,
    detaching: bool,
    /// Whether replies are held for the test to release.
    manual: bool,
    /// Whether a connection that would start the service fails.
    connect_fails: bool,
    /// Whether connections wait for [`AutoService::release_connect`].
    connect_held: bool,
    /// A connection was asked for while held.
    connect_pending: bool,
    /// Commands held unanswered in manual mode, with where their answers go.
    held: Vec<(ShellToService, ReplyHandle)>,
    next_session: u64,
    sessions: HashMap<BridgeSessionId, SessionSnapshot>,
    /// Sessions no shell holds since the link dropped: they take no updates until attached.
    detached: std::collections::HashSet<BridgeSessionId>,
    sent: Vec<ShellToService>,
    /// What each incarnation was sent.
    sent_by_incarnation: Vec<(u64, ShellToService)>,
    requests: usize,
    recoveries: usize,
    /// What a recovery pass finds.
    left_running: bool,
    /// Which run of the service this is: a fresh start is a new one, whose session ids start
    /// again at 1.
    incarnation: u64,
    /// The live connection's number (each connection gets a new one).
    connection: u64,
    grace: Vec<GraceCall>,
    /// How each grace-queued call ended: `(session, status, kind)`.
    grace_outcomes: Vec<(BridgeSessionId, u16, String)>,
    next_forward: u64,
}

#[cfg(any(test, feature = "test-support"))]
impl AutoState {
    fn connect(&mut self) {
        self.connected = true;
        self.connection += 1;
    }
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

    /// Every command the service run `incarnation` was sent.
    #[must_use]
    pub fn sent_to(&self, incarnation: u64) -> Vec<ShellToService> {
        self.lock()
            .sent_by_incarnation
            .iter()
            .filter(|(run, _)| *run == incarnation)
            .map(|(_, command)| command.clone())
            .collect()
    }

    /// Which run of the service this is.
    #[must_use]
    pub fn incarnation(&self) -> u64 {
        self.lock().incarnation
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

    /// Makes a recovery pass find a service holding `sessions` (an earlier Conn's).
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

    /// Makes every connection that would start the service fail (`ConnectFailed`).
    pub fn set_connect_fails(&self, fails: bool) {
        self.lock().connect_fails = fails;
    }

    /// Holds every connection asked for until [`AutoService::release_connect`].
    pub fn hold_connect(&self) {
        self.lock().connect_held = true;
    }

    /// Ends [`AutoService::hold_connect`], connecting now when one was asked for meanwhile.
    pub fn release_connect(&self) {
        let pending = {
            let mut state = self.lock();
            state.connect_held = false;
            std::mem::take(&mut state.connect_pending)
        };
        if pending {
            self.connect_now();
        }
    }

    /// Answers the commands manual mode held, in order, on the connections they came on (an
    /// answer whose connection ended is never delivered).
    pub fn release_held(&self) {
        let held = std::mem::take(&mut self.lock().held);
        for (command, handle) in held {
            let live = {
                let state = self.lock();
                state.connected && state.connection == handle.connection().0
            };
            if !live {
                continue;
            }
            let replies = Self::answer_now(&mut self.lock(), &command);
            for reply in replies {
                self.emit(&RuntimeEvent::Message(reply, handle));
            }
        }
    }

    /// Changes what the service holds for `session_id`.
    pub fn edit_session(
        &self,
        session_id: BridgeSessionId,
        edit: impl FnOnce(&mut SessionSnapshot),
    ) {
        if let Some(session) = self.lock().sessions.get_mut(&session_id) {
            edit(session);
        }
    }

    fn connect_now(&self) {
        let connection = {
            let mut state = self.lock();
            if state.connected {
                return;
            }
            if state.connect_fails {
                None
            } else {
                if !state.left_running {
                    // A fresh service: a new process, numbering its sessions from 1 again.
                    state.incarnation += 1;
                    state.sessions.clear();
                    state.detached.clear();
                    state.grace.clear();
                    state.next_session = 0;
                }
                state.left_running = false;
                state.connect();
                Some(ConnectionId(state.connection))
            }
        };
        self.emit(&match connection {
            Some(connection) => RuntimeEvent::Connected {
                recovered: false,
                connection,
            },
            None => RuntimeEvent::ConnectFailed,
        });
    }

    /// Delivers `event` as the runtime would. `Lost` is the service's death: its sessions end
    /// with it, and the next connection starts a fresh one.
    pub fn inject(&self, event: &RuntimeEvent) {
        if matches!(event, RuntimeEvent::Lost) {
            let mut state = self.lock();
            state.connected = false;
            state.left_running = false;
            state.sessions.clear();
            state.detached.clear();
            state.grace.clear();
        }
        self.emit(event);
    }

    /// Drops the connection while the service survives: its sessions wait, detached, for this
    /// shell to attach them again, and the next connection reaches the same service.
    pub fn inject_link_drop(&self) {
        {
            let mut state = self.lock();
            state.connected = false;
            state.left_running = true;
            let ids: Vec<BridgeSessionId> = state.sessions.keys().copied().collect();
            state.detached.extend(ids);
        }
        self.emit(&RuntimeEvent::Lost);
    }

    /// Where an answer to a message sent on the live connection goes.
    #[must_use]
    pub fn reply_handle(&self) -> ReplyHandle {
        ReplyHandle::on(ConnectionId(self.lock().connection))
    }

    /// A page of `session_id` calls `/conn/rpc` while no shell holds it: the call waits in the
    /// grace queue under the session's keys as they are now.
    pub fn queue_grace_call(&self, session_id: BridgeSessionId) {
        let mut state = self.lock();
        let Some(session) = state.sessions.get(&session_id) else {
            return;
        };
        let call = GraceCall {
            session_id,
            upstream_key: session.config.upstream_key.clone(),
            context_key: session.config.context_key.clone(),
        };
        state.grace.push(call);
    }

    /// How each grace-queued call ended: `(session, status, kind)`; a dispatched one is
    /// `(session, 200, "forwarded")`.
    #[must_use]
    pub fn grace_outcomes(&self) -> Vec<(BridgeSessionId, u16, String)> {
        self.lock().grace_outcomes.clone()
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

    /// Runs the grace queue of `session_id` against the configuration it holds now, as the
    /// daemon does once the session is attached: a call whose keys changed gets `409
    /// context_changed`, the others are forwarded.
    fn drain_grace(state: &mut AutoState, session_id: BridgeSessionId) -> Vec<ServiceToShell> {
        let Some(config) = state
            .sessions
            .get(&session_id)
            .map(|session| session.config.clone())
        else {
            return Vec::new();
        };
        let (mine, rest): (Vec<GraceCall>, Vec<GraceCall>) = std::mem::take(&mut state.grace)
            .into_iter()
            .partition(|call| call.session_id == session_id);
        state.grace = rest;
        let mut forwards = Vec::new();
        for call in mine {
            if call.upstream_key != config.upstream_key || call.context_key != config.context_key {
                state
                    .grace_outcomes
                    .push((session_id, 409, "context_changed".into()));
                continue;
            }
            state.next_forward += 1;
            state
                .grace_outcomes
                .push((session_id, 200, "forwarded".into()));
            forwards.push(ServiceToShell::ForwardRequest {
                forward_id: conn_panel_service_proto::ForwardedRequestId(state.next_forward),
                session_id,
                upstream_key: call.upstream_key,
                context_key: call.context_key,
                request: conn_panel_service_proto::ForwardKind::Rpc {
                    method: "pullRequests.list".into(),
                    payload: serde_json::Value::Null,
                },
            });
        }
        forwards
    }

    fn answer(&self, command: &ShellToService, handle: ReplyHandle) -> Vec<ServiceToShell> {
        let mut state = self.lock();
        if state.manual {
            if !matches!(command, ShellToService::ForwardReply { .. }) {
                state.held.push((command.clone(), handle));
            }
            return Vec::new();
        }
        Self::answer_now(&mut state, command)
    }

    fn answer_now(state: &mut AutoState, command: &ShellToService) -> Vec<ServiceToShell> {
        let attached_only = |state: &AutoState, request_id, session_id| {
            state
                .detached
                .contains(&session_id)
                .then(|| ServiceToShell::Error {
                    request_id: Some(request_id),
                    code: Some(ErrorCode::NotAttached),
                    message: format!("attach session {} first", session_id.0),
                })
        };
        let reply = match command.clone() {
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
                    // The configuration first, then the grace queue: as the daemon does.
                    if let Some(config) = config {
                        session.config = config;
                    }
                    let session = session.clone();
                    state.detached.remove(&session_id);
                    let mut replies = vec![ServiceToShell::SessionAttached {
                        request_id,
                        session,
                    }];
                    replies.extend(Self::drain_grace(state, session_id));
                    return replies;
                }
                None => unknown(request_id, session_id),
            },
            ShellToService::UpdateSession {
                request_id,
                session_id,
                config,
            } => {
                if let Some(refused) = attached_only(state, request_id, session_id) {
                    return vec![refused];
                }
                match state.sessions.get_mut(&session_id) {
                    Some(session) => {
                        session.config = config;
                        ServiceToShell::SessionAttached {
                            request_id,
                            session: session.clone(),
                        }
                    }
                    None => unknown(request_id, session_id),
                }
            }
            ShellToService::UpdateRequestsScope {
                request_id,
                session_id,
                scope,
            } => {
                if let Some(refused) = attached_only(state, request_id, session_id) {
                    return vec![refused];
                }
                match state.sessions.get_mut(&session_id) {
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
                }
            }
            ShellToService::SetMcpContext {
                request_id,
                session_id,
                context,
            } => {
                if let Some(refused) = attached_only(state, request_id, session_id) {
                    return vec![refused];
                }
                match state.sessions.get_mut(&session_id) {
                    Some(session) => {
                        session.config.mcp_context = context;
                        ServiceToShell::SessionAttached {
                            request_id,
                            session: session.clone(),
                        }
                    }
                    None => unknown(request_id, session_id),
                }
            }
            ShellToService::SetMcpEditorVisible {
                request_id,
                session_id,
                visible,
            } => {
                if let Some(refused) = attached_only(state, request_id, session_id) {
                    return vec![refused];
                }
                match state.sessions.get_mut(&session_id) {
                    Some(session) => {
                        session.config.mcp_editor_visible = visible;
                        ServiceToShell::SessionAttached {
                            request_id,
                            session: session.clone(),
                        }
                    }
                    None => unknown(request_id, session_id),
                }
            }
            ShellToService::CloseSession {
                request_id,
                session_id,
            } => match state.sessions.remove(&session_id) {
                Some(_) => {
                    state.detached.remove(&session_id);
                    ServiceToShell::SessionClosed {
                        request_id: Some(request_id),
                        session_id,
                        reason: conn_panel_service_proto::CloseReason::Requested,
                    }
                }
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
            _ => return Vec::new(),
        };
        vec![reply]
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

    fn send_on(&self, connection: ConnectionId, command: ShellToService) -> Result<(), String> {
        let handle = {
            let mut state = self.lock();
            if !state.connected || state.connection != connection.0 {
                return Err("that connection ended".into());
            }
            state.sent.push(command.clone());
            let incarnation = state.incarnation;
            state
                .sent_by_incarnation
                .push((incarnation, command.clone()));
            ReplyHandle::on(connection)
        };
        for reply in self.answer(&command, handle) {
            self.emit(&RuntimeEvent::Message(reply, handle));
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
            if state.connect_held {
                state.connect_pending = true;
                return;
            }
        }
        self.connect_now();
    }

    fn recover(&self) {
        let found = {
            let mut state = self.lock();
            state.recoveries += 1;
            if state.connected {
                return;
            }
            if state.left_running {
                state.connect();
                Some(ConnectionId(state.connection))
            } else {
                None
            }
        };
        self.emit(&match found {
            Some(connection) => RuntimeEvent::Connected {
                recovered: true,
                connection,
            },
            None => RuntimeEvent::NothingToRecover,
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
