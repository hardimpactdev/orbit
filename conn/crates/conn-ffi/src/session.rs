//! The app's connection state machine, one per environment scope. It owns the current attempt
//! (its target, its connection and its status), decides which events still count, when a failure
//! re-pairs through Orbit, what Retry repeats, where a link belongs, and which thread is open.
//! Swift renders [`FfiSessionState`] and calls the actions.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::Value;

use crate::OfflineReader;
use crate::agent_links::FfiAgentLinkDisposition;
use crate::core::{ConnCore, CoreListener};
use crate::orbit::{
    FfiOrbitConnectFailure, FfiOrbitConnectOutcome, FfiOrbitSession, OrbitCore, SavedBearer,
    orbit_connect_failure,
};
use crate::project_sync::FfiProjectIdentityStatus;
use crate::types::{
    FfiConnectionStatus, FfiError, FfiOrbitErrorReason, FfiSavedSession, FfiShellSnapshot,
    FfiThreadSnapshot,
};

/// The cache directory's record of which server (identity) its contents belong to.
const IDENTITY_FILE: &str = "identity";

/// How long a link keeps trying an Instance that is still coming up: 12 tries, 5 s apart.
const LINK_TRIES: u32 = 12;
const LINK_RETRY_DELAY: Duration = Duration::from_secs(5);

/// The headline of a rejected sign-in: a definitive outcome, shown even while connecting.
const AUTH_REJECTED: &str = "The server rejected this iPhone's sign-in.";
/// A link reached an Instance Orbit lists asleep. Links never wake one.
const LINK_ASLEEP: &str =
    "That thread's Instance is asleep. Conn doesn't wake it from a link; start its task in Orbit.";
const IDENTITY_CHANGED: &str =
    "This server's identity changed. Sign out and connect again to replace its saved connection.";

/// What an attempt connects to; Retry repeats it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSessionTarget {
    /// The primary `agent`-role Node, found through Orbit.
    PrimaryAgent,
    /// One Orbit environment (a linked scope). `from_link`: a link opened it, so Orbit's fleet
    /// must list the environment awake now. A link never wakes an Instance: a task-agent link
    /// opens only once Hub confirmed it live, and a bare thread link only reaches one already up.
    Environment {
        environment_id: String,
        from_link: bool,
    },
}

/// Where a resolved link opens: [`FfiLinkRoute`], or nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAgentLinkRoute {
    /// In this session: the link's environment is this session's known identity.
    Here,
    /// In the link environment's own scope ([`ConnSession::connect_agent_link`]).
    Elsewhere,
    /// Nowhere: Hub answered history or refused the caller. Nothing was connected, woken or
    /// contacted.
    Held,
}

/// The environment a resolved link may connect, or `None` when it opens no Station at all.
///
/// Only a fresh Hub `Live` answer (its own environment, never the link's) or a bare thread link
/// that names no task ([`FfiAgentLinkDisposition::NotTaskAgent`]) connects. `History` and
/// `Revoked` never reach a session, so they never reach [`ConnSession::run_link`].
#[must_use]
pub(crate) fn agent_link_environment<'a>(
    link_environment_id: &'a str,
    disposition: &'a FfiAgentLinkDisposition,
) -> Option<&'a str> {
    match disposition {
        FfiAgentLinkDisposition::Live { link } => Some(link.environment_id.as_str()),
        FfiAgentLinkDisposition::NotTaskAgent => Some(link_environment_id),
        FfiAgentLinkDisposition::History { .. } | FfiAgentLinkDisposition::Revoked { .. } => None,
    }
}

/// Where a thread link opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiLinkRoute {
    /// In this session: the link's environment is this session's known identity.
    Here,
    /// In the link environment's own scope.
    Elsewhere,
}

/// What the app shows.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiSessionPhase {
    /// No attempt: signed out, or a start that failed with no attempt left, with its message.
    Idle {
        message: Option<String>,
    },
    /// Finding the server; no connection yet.
    Connecting {
        target: FfiSessionTarget,
    },
    /// A connection exists: the workspace, with its status.
    Live {
        status: FfiConnectionStatus,
    },
    /// The attempt ended. `retry` is what Try again repeats.
    Failed {
        message: String,
        detail: Option<String>,
        retry: FfiSessionTarget,
    },
    Suspended,
    /// A temporary task agent session got no grant. No server text or retry target
    /// crosses the bridge. A new attempt must resolve the agent again.
    AgentLinkFailed {
        reason: FfiOrbitConnectFailure,
    },
}

/// The device's copy of a saved server, drawn before its connection exists.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct FfiLaunchView {
    pub shell: Option<FfiShellSnapshot>,
    pub thread: Option<FfiThreadSnapshot>,
}

/// The one observable state. `revision` grows with every change, so an older state that
/// arrives late can be dropped.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiSessionState {
    pub revision: u64,
    /// The current attempt; snapshots carry it.
    pub connection_id: u64,
    pub phase: FfiSessionPhase,
    pub server_url: Option<String>,
    /// The connected server's Conn environment id, once known.
    pub environment_id: Option<String>,
    /// The connection's offline thread cache is open; read it with [`ConnSession::offline_reader`].
    pub offline_ready: bool,
    pub shows_offline: bool,
    /// This session has had a working connection since launch (or since the user last signed
    /// out). The app then keeps the workspace up through reconnects and re-pairs.
    pub has_connected: bool,
    /// Grows when this scope connects to a different server than before (an Orbit primary
    /// switch, say): the previous environment's threads are gone.
    pub identity_epoch: u64,
    /// Diagnostics for the app's log; nothing renders them. Connection tries that failed since
    /// the last handshake, start retries used, and whether the grace window is open.
    pub failed_tries: u32,
    pub start_retries: u32,
    pub in_grace: bool,
}

/// Implemented in Swift. Every method is called with no internal locks held.
#[uniffi::export(with_foreign)]
pub trait SessionListener: Send + Sync {
    fn on_state(&self, state: FfiSessionState);
    /// Store this session (or clear it with `None`) exactly as given.
    fn on_save(&self, session: Option<FfiSavedSession>);
    fn on_shell_changed(&self, connection_id: u64);
    fn on_thread(&self, connection_id: u64, snapshot: FfiThreadSnapshot);
    fn on_error(&self, message: String);
    fn on_providers_changed(&self);
    /// The thread's stream reported `thread.deleted` on this connection.
    fn on_thread_deleted(&self, connection_id: u64, thread_id: String);
}

// ---------------------------------------------------------------------------
// The state machine (no I/O)
// ---------------------------------------------------------------------------

/// What the machine needs to know about a live connection.
pub(crate) trait SessionCore: Clone {
    fn auth_rejected(&self) -> bool;
    fn reused_bearer(&self) -> bool;
    fn identity_changed(&self) -> bool;
}

impl SessionCore for Arc<ConnCore> {
    fn auth_rejected(&self) -> bool {
        ConnCore::auth_rejected(self)
    }
    fn reused_bearer(&self) -> bool {
        ConnCore::reused_bearer(self)
    }
    fn identity_changed(&self) -> bool {
        ConnCore::identity_changed(self)
    }
}

/// Side effects the runner carries out for the machine.
#[derive(Debug)]
pub(crate) enum Effect<C> {
    Start {
        id: u64,
        target: FfiSessionTarget,
        saved: Option<FfiSavedSession>,
    },
    Disconnect(C),
    Pause(C),
    Resume(C),
    Reconnect(C),
    Save(Option<FfiSavedSession>),
    /// Open the offline thread cache of the server identified by `identity`.
    PrepareOffline {
        id: u64,
        core: C,
        identity: String,
    },
    /// Delete the offline thread cache: the user signed out.
    WipeCache,
    OpenThread {
        core: C,
        thread_id: String,
    },
    CloseThread {
        core: C,
        thread_id: String,
    },
    /// After `after`, start attempt `id` again if it is still the current one.
    RetryStart {
        id: u64,
        after: Duration,
    },
    /// After `after`, end grace window `id` if it is still the current one.
    EndGrace {
        id: u64,
        after: Duration,
    },
}

/// A fresh first connection (launch, restore, foreground, retry) may show no offline state for
/// this long, or until it first connects. WireGuard and the network can stay down for several
/// seconds on a cold start, longer than the retries below.
const GRACE_WINDOW: Duration = Duration::from_secs(10);

/// Failed tries in a row before a reconnect counts as offline. Backoff waits 250, 500, then
/// 1000 ms, so three failures span about 1.75 s: long enough for a waking network to come up.
const OFFLINE_AFTER_FAILED_TRIES: u32 = 3;

/// A start that fails for a reason that may pass is tried again this many times, 500 ms, 1 s
/// and 2 s apart, before the attempt fails. The network is often still waking at launch.
const START_RETRIES: u32 = 3;
const START_RETRY_DELAY: Duration = Duration::from_millis(500);

struct Attempt<C> {
    id: u64,
    target: FfiSessionTarget,
    core: Option<C>,
    status: FfiConnectionStatus,
    /// A `Failed` status that arrived before the connection was handed over.
    early_failure: Option<String>,
    /// The connection completed a handshake at least once.
    connected_once: bool,
    /// Connection tries that failed since the last handshake, fresh try or foreground.
    failed_tries: u32,
    /// Starts that failed transiently and were scheduled again, since this attempt began.
    start_retries: u32,
    /// A rejected bearer may re-pair through Orbit. False for a re-pair attempt until it
    /// connects, so a fresh pairing that is rejected too can't loop.
    may_recover: bool,
    /// Dropping the attempt cancels the peek's pending hold. A new grant needs a
    /// new resolution, so this attempt cannot restart or re-pair itself.
    peek_lifetime: Option<tokio::sync::watch::Sender<()>>,
    /// Which server this is (its Orbit server id). The offline
    /// cache opens only once it is known, and belongs to it.
    identity: Option<String>,
    offline_requested: bool,
    offline_ready: bool,
}

pub(crate) struct Machine<C> {
    /// The app went to the background since the connection was last nudged, so its socket may
    /// have died: the next foreground reconnects. A launch's first foreground leaves a healthy
    /// connection alone.
    backgrounded: bool,
    revision: u64,
    next_id: u64,
    attempt: Option<Attempt<C>>,
    /// The phase while there is no attempt: `Idle` or `Failed`.
    rest: FfiSessionPhase,
    saved: Option<FfiSavedSession>,
    server_url: Option<String>,
    environment_id: Option<String>,
    /// The thread the user has open in this scope (one at a time, as the app shows it). It is
    /// subscribed on every connection this session attaches.
    open_thread: Option<String>,
    has_connected: bool,
    /// The server identity this scope last connected to, and how often it changed.
    last_identity: Option<String>,
    identity_epoch: u64,
    /// The open grace window, by its own id (not an attempt id: start retries replace those).
    /// While it is open, transient trouble does not show as offline.
    grace: Option<u64>,
    next_grace: u64,
    /// `rest` is a `Failed` or `Idle` that may pass (the network was down), not a definitive
    /// outcome such as a rejection or an identity change.
    rest_transient: bool,
}

impl<C> fmt::Debug for Machine<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Machine")
            .field("revision", &self.revision)
            .field("attempt", &self.attempt.as_ref().map(|a| a.id))
            .finish_non_exhaustive()
    }
}

type Effects<C> = Vec<Effect<C>>;

impl<C: SessionCore> Machine<C> {
    pub(crate) fn new() -> Self {
        Self {
            revision: 0,
            next_id: 1,
            attempt: None,
            rest: FfiSessionPhase::Idle { message: None },
            saved: None,
            server_url: None,
            environment_id: None,
            open_thread: None,
            has_connected: false,
            backgrounded: false,
            last_identity: None,
            identity_epoch: 0,
            grace: None,
            next_grace: 1,
            rest_transient: false,
        }
    }

    /// The offline pill. Connecting never shows it; trouble that may pass waits for three failed
    /// tries and for the grace window to close.
    fn shows_offline(&self, phase: &FfiSessionPhase) -> bool {
        // Connecting is never offline. While the launch or foreground grace window is open, the
        // tunnel, discovery and the first tries may all still fail or find nothing; only a failure
        // that outlasts the window is a connection error (Nick asked: no pill while connecting).
        // A changed server identity or a rejected sign-in won't pass by waiting: those show at once.
        if self.grace.is_some() {
            return matches!(
                phase,
                FfiSessionPhase::Failed { message, .. }
                    if message == IDENTITY_CHANGED || message == AUTH_REJECTED
            );
        }
        match phase {
            FfiSessionPhase::Suspended
            | FfiSessionPhase::Live {
                status: FfiConnectionStatus::Failed { .. },
            } => true,
            FfiSessionPhase::Failed { .. } | FfiSessionPhase::Idle { message: Some(_) } => true,
            // A drop, or a reconnect still in its first tries, is connecting, not offline.
            FfiSessionPhase::Live {
                status: FfiConnectionStatus::Reconnecting { .. },
            } => self
                .attempt
                .as_ref()
                .is_some_and(|a| a.failed_tries >= OFFLINE_AFTER_FAILED_TRIES),
            _ => false,
        }
    }

    /// Opens a fresh grace window, replacing any open one.
    fn begin_grace(&mut self, fx: &mut Effects<C>) {
        let id = self.next_grace;
        self.next_grace += 1;
        self.grace = Some(id);
        fx.push(Effect::EndGrace {
            id,
            after: GRACE_WINDOW,
        });
    }

    fn is_grace(&self, id: u64) -> bool {
        self.grace == Some(id)
    }

    /// The grace window is over. A stale `id` does nothing.
    pub(crate) fn end_grace(&mut self, id: u64) -> Effects<C> {
        if self.is_grace(id) {
            self.grace = None;
            self.bump();
        }
        Vec::new()
    }

    pub(crate) fn state(&self) -> FfiSessionState {
        let phase = match &self.attempt {
            None => self.rest.clone(),
            Some(a) if a.core.is_none() => FfiSessionPhase::Connecting {
                target: a.target.clone(),
            },
            Some(a) => FfiSessionPhase::Live {
                status: a.status.clone(),
            },
        };
        FfiSessionState {
            revision: self.revision,
            connection_id: self.attempt.as_ref().map_or(0, |a| a.id),
            shows_offline: self.shows_offline(&phase),
            phase,
            server_url: self.server_url.clone(),
            environment_id: self.environment_id.clone(),
            offline_ready: self.attempt.as_ref().is_some_and(|a| a.offline_ready),
            has_connected: self.has_connected,
            identity_epoch: self.identity_epoch,
            failed_tries: self.attempt.as_ref().map_or(0, |a| a.failed_tries),
            start_retries: self.attempt.as_ref().map_or(0, |a| a.start_retries),
            in_grace: self.grace.is_some(),
        }
    }

    fn is_current(&self, id: u64) -> bool {
        self.attempt.as_ref().is_some_and(|a| a.id == id)
    }

    fn core(&self) -> Option<C> {
        self.attempt.as_ref().and_then(|a| a.core.clone())
    }

    /// Ends the current attempt, if any.
    fn cancel(&mut self, fx: &mut Effects<C>) {
        if let Some(core) = self.attempt.take().and_then(|a| a.core) {
            fx.push(Effect::Disconnect(core));
        }
        self.server_url = None;
        self.environment_id = None;
    }

    fn begin(&mut self, target: FfiSessionTarget, may_recover: Recover) -> Effects<C> {
        let mut fx = Vec::new();
        self.cancel(&mut fx);
        let id = self.next_id;
        self.next_id += 1;
        self.attempt = Some(Attempt {
            id,
            target: target.clone(),
            core: None,
            status: FfiConnectionStatus::Connecting,
            early_failure: None,
            connected_once: false,
            failed_tries: 0,
            start_retries: 0,
            may_recover: may_recover == Recover::Allowed,
            peek_lifetime: None,
            identity: None,
            offline_requested: false,
            offline_ready: false,
        });
        fx.push(Effect::Start {
            id,
            target,
            saved: self.saved.clone(),
        });
        fx
    }

    /// The server identity this session already knows: its attempt's, the environment it
    /// targets (or failed to reach), or its saved session's.
    fn known_identity(&self) -> Option<String> {
        let attempt = self.attempt.as_ref();
        attempt
            .and_then(|a| a.identity.clone())
            .or_else(|| match attempt.map(|a| &a.target) {
                Some(FfiSessionTarget::Environment { environment_id, .. }) => {
                    Some(environment_id.clone())
                }
                _ => None,
            })
            .or_else(|| self.environment_id.clone())
            .or_else(|| match &self.rest {
                // A failed environment scope is still that environment.
                FfiSessionPhase::Failed {
                    retry: FfiSessionTarget::Environment { environment_id, .. },
                    ..
                } => Some(environment_id.clone()),
                _ => None,
            })
            .or_else(|| {
                self.saved
                    .as_ref()
                    .and_then(|s| s.environment_id.clone().or(s.orbit_server_id.clone()))
            })
    }

    // -- user actions -------------------------------------------------------

    /// At launch: the primary agent, through Orbit. A legacy manual session is discarded.
    pub(crate) fn launch(&mut self, saved: Option<FfiSavedSession>) -> Effects<C> {
        self.saved = hub_session(saved);
        let mut fx = self.begin(FfiSessionTarget::PrimaryAgent, Recover::Allowed);
        self.begin_grace(&mut fx);
        fx
    }

    /// A linked environment's session at launch: its saved Orbit environment. A legacy manual
    /// session is discarded and opens nothing.
    pub(crate) fn restore(&mut self, saved: Option<FfiSavedSession>) -> Effects<C> {
        self.saved = hub_session(saved);
        let Some(environment_id) = self.saved.as_ref().and_then(|s| s.orbit_server_id.clone())
        else {
            return Vec::new();
        };
        let mut fx = self.follow_environment(environment_id);
        self.begin_grace(&mut fx);
        fx
    }

    pub(crate) fn connect_primary_agent(&mut self) -> Effects<C> {
        self.begin(FfiSessionTarget::PrimaryAgent, Recover::Allowed)
    }

    /// A linked scope opened for an Orbit environment by a link. The fleet must list it awake;
    /// it is never woken.
    pub(crate) fn connect_environment(&mut self, environment_id: String) -> Effects<C> {
        self.begin(
            FfiSessionTarget::Environment {
                environment_id,
                from_link: true,
            },
            Recover::Allowed,
        )
    }

    fn follow_environment(&mut self, environment_id: String) -> Effects<C> {
        self.begin(
            FfiSessionTarget::Environment {
                environment_id,
                from_link: false,
            },
            Recover::Allowed,
        )
    }

    /// Discovery has no live target for this scope. Keep its identity, credential and open thread.
    fn suspend(&mut self) -> Effects<C> {
        self.rest = FfiSessionPhase::Suspended;
        self.attempt
            .take()
            .and_then(|a| a.core)
            .map(Effect::Disconnect)
            .into_iter()
            .collect()
    }

    /// Stops any attempt and forgets the saved session, its open thread and its cache.
    pub(crate) fn sign_out(&mut self) -> Effects<C> {
        self.identity_epoch += 1;
        let mut fx = Vec::new();
        self.cancel(&mut fx);
        self.has_connected = false;
        self.last_identity = None;
        self.rest = FfiSessionPhase::Idle { message: None };
        self.saved = None;
        self.open_thread = None;
        fx.push(Effect::Save(None));
        fx.push(Effect::WipeCache);
        fx
    }

    /// Try again: repeat a failed attempt's target, or nudge a live connection.
    pub(crate) fn retry(&mut self) -> Effects<C> {
        let mut fx = match &mut self.attempt {
            Some(a) => {
                // The nudge is a fresh try: connecting again until it fails too.
                a.failed_tries = 0;
                a.start_retries = 0;
                a.core.clone().map(Effect::Reconnect).into_iter().collect()
            }
            None => match self.rest.clone() {
                FfiSessionPhase::Failed { retry, .. } => self.begin(retry, Recover::Allowed),
                _ => return Vec::new(),
            },
        };
        // A fresh first connection: the network may still be waking.
        self.begin_grace(&mut fx);
        fx
    }

    /// Releasing the driver's pause probes the path with a fresh handshake.
    /// Queuing a second probe or retry here would dial an unreachable Node twice.
    pub(crate) fn foreground(&mut self) -> Effects<C> {
        let was_backgrounded = std::mem::take(&mut self.backgrounded);
        let Some(attempt) = self.attempt.as_mut() else {
            return self.retry();
        };
        if !was_backgrounded {
            return match attempt.status {
                FfiConnectionStatus::Connected | FfiConnectionStatus::Connecting => Vec::new(),
                _ => self.retry(),
            };
        }
        attempt.failed_tries = 0;
        attempt.start_retries = 0;
        let mut fx = attempt
            .core
            .clone()
            .map(Effect::Resume)
            .into_iter()
            .collect();
        self.begin_grace(&mut fx);
        fx
    }

    /// Stop the transport without losing the desired streams, session or outbox.
    pub(crate) fn background(&mut self) -> Effects<C> {
        self.backgrounded = true;
        self.core().map(Effect::Pause).into_iter().collect()
    }

    /// Where a link opens. Only a link for this session's already known identity stays here;
    /// any other opens in its environment's own scope. A link never changes this session.
    pub(crate) fn route_link(&self, environment_id: &str) -> FfiLinkRoute {
        if self.known_identity().as_deref() == Some(environment_id) {
            FfiLinkRoute::Here
        } else {
            FfiLinkRoute::Elsewhere
        }
    }

    /// A link arrived. Like [`Self::route_link`]; a link for this session while its last attempt
    /// failed tries again.
    pub(crate) fn open_link(&mut self, environment_id: &str) -> (FfiLinkRoute, Effects<C>) {
        let route = self.route_link(environment_id);
        let fx = if route == FfiLinkRoute::Here && self.attempt.is_none() {
            self.retry()
        } else {
            Vec::new()
        };
        (route, fx)
    }

    /// A link Hub resolved (or a bare thread link) arrived: [`Self::open_link`] for the
    /// environment [`agent_link_environment`] allows, and nothing at all for history or a refusal.
    pub(crate) fn follow_agent_link(
        &mut self,
        environment_id: &str,
        disposition: &FfiAgentLinkDisposition,
    ) -> (FfiAgentLinkRoute, Effects<C>) {
        let Some(environment_id) = agent_link_environment(environment_id, disposition) else {
            return (FfiAgentLinkRoute::Held, Vec::new());
        };
        let (route, fx) = self.open_link(environment_id);
        let route = match route {
            FfiLinkRoute::Here => FfiAgentLinkRoute::Here,
            FfiLinkRoute::Elsewhere => FfiAgentLinkRoute::Elsewhere,
        };
        (route, fx)
    }

    /// A linked scope opened for a resolved link: [`Self::connect_environment`] for the
    /// environment [`agent_link_environment`] allows, and nothing for history or a refusal.
    pub(crate) fn connect_agent_link(
        &mut self,
        environment_id: &str,
        disposition: &FfiAgentLinkDisposition,
    ) -> Effects<C> {
        agent_link_environment(environment_id, disposition)
            .map(|environment_id| self.connect_environment(environment_id.to_owned()))
            .unwrap_or_default()
    }

    /// The user opened a thread. Like the app, a scope shows one thread at a time, so another
    /// open thread is closed. It is subscribed now if connected, and on every later connection.
    pub(crate) fn open_thread(&mut self, thread_id: String) -> Effects<C> {
        let mut fx = Vec::new();
        let previous = self.open_thread.replace(thread_id.clone());
        fx.extend(self.prepare_if_needed());
        if let Some(core) = self.core() {
            if let Some(previous) = previous.filter(|p| *p != thread_id) {
                fx.push(Effect::CloseThread {
                    core: core.clone(),
                    thread_id: previous,
                });
            }
            fx.push(Effect::OpenThread { core, thread_id });
        }
        fx
    }

    /// The user left a thread: unsubscribe it.
    pub(crate) fn close_thread(&mut self, thread_id: String) -> Effects<C> {
        if self.open_thread.as_deref() == Some(thread_id.as_str()) {
            self.open_thread = None;
        }
        self.core()
            .map(|core| Effect::CloseThread { core, thread_id })
            .into_iter()
            .collect()
    }

    // -- events -------------------------------------------------------------

    /// The attempt's connection exists. `environment_id` is its Orbit server id, else the one
    /// its saved session names.
    pub(crate) fn attached(
        &mut self,
        id: u64,
        core: C,
        server_url: String,
        environment_id: Option<String>,
    ) -> Effects<C> {
        if !self.is_current(id) {
            return vec![Effect::Disconnect(core)];
        }
        let saved_identity = self
            .saved
            .as_ref()
            .filter(|s| s.server_url == server_url)
            .and_then(|s| s.environment_id.clone());
        let Some(attempt) = self.attempt.as_mut() else {
            return Vec::new();
        };
        attempt.core = Some(core.clone());
        if let Some(message) = attempt.early_failure.take() {
            return self.failed(id, message);
        }
        self.server_url = Some(server_url);
        // Identify first: another server than before drops the open thread.
        let mut fx = self.identified(id, environment_id.or(saved_identity));
        if self.backgrounded {
            fx.push(Effect::Pause(core.clone()));
        }
        fx.extend(
            self.open_thread
                .clone()
                .map(|thread_id| Effect::OpenThread { core, thread_id }),
        );
        fx
    }

    /// The attempt could not produce a connection, for a reason that may pass: the network is
    /// waking, the Gateway didn't answer. An Orbit target stays connecting and starts again after
    /// a pause, a few times; then it fails like [`Self::start_failed`].
    pub(crate) fn start_failed_transient(
        &mut self,
        id: u64,
        message: String,
        detail: Option<String>,
    ) -> Effects<C> {
        match self.start_again_later(id) {
            Some(fx) => fx,
            None => self.fail_start(id, message, detail, true),
        }
    }

    /// Takes the attempt back to connecting under a new id, so nothing a dropped connection or
    /// an older timer reports counts. `None` when the tries are used up.
    fn start_again_later(&mut self, id: u64) -> Option<Effects<C>> {
        let next_id = self.next_id;
        let attempt = self.attempt.as_mut().filter(|a| a.id == id)?;
        if attempt.peek_lifetime.is_some() || attempt.start_retries >= START_RETRIES {
            return None;
        }
        let after = START_RETRY_DELAY * 2u32.pow(attempt.start_retries);
        attempt.start_retries += 1;
        attempt.id = next_id;
        attempt.status = FfiConnectionStatus::Connecting;
        attempt.early_failure = None;
        attempt.failed_tries = 0;
        attempt.offline_requested = false;
        attempt.offline_ready = false;
        let mut fx: Effects<C> = attempt
            .core
            .take()
            .map(Effect::Disconnect)
            .into_iter()
            .collect();
        self.next_id += 1;
        fx.push(Effect::RetryStart { id: next_id, after });
        Some(fx)
    }

    /// The pause before a start retry is over.
    pub(crate) fn restart(&mut self, id: u64) -> Effects<C> {
        let Some(attempt) = self
            .attempt
            .as_ref()
            .filter(|a| a.id == id && a.core.is_none())
        else {
            return Vec::new();
        };
        vec![Effect::Start {
            id,
            target: attempt.target.clone(),
            saved: self.saved.clone(),
        }]
    }

    /// The attempt could not produce a connection, for good.
    pub(crate) fn start_failed(
        &mut self,
        id: u64,
        message: String,
        detail: Option<String>,
    ) -> Effects<C> {
        self.fail_start(id, message, detail, false)
    }

    fn peek_failed(&mut self, id: u64, reason: FfiOrbitConnectFailure) -> Effects<C> {
        if !self.is_current(id) {
            return Vec::new();
        }
        let mut fx = Vec::new();
        self.cancel(&mut fx);
        self.open_thread = None;
        self.rest = FfiSessionPhase::AgentLinkFailed { reason };
        fx
    }

    /// Ends the attempt as failed. `transient`: the cause may pass, so an open grace window
    /// still hides the offline state.
    fn fail_start(
        &mut self,
        id: u64,
        message: String,
        detail: Option<String>,
        transient: bool,
    ) -> Effects<C> {
        if !self.is_current(id) {
            return Vec::new();
        }
        let mut fx = Vec::new();
        let target = self.attempt.as_ref().map(|a| a.target.clone());
        self.rest_transient = transient;
        self.cancel(&mut fx);
        self.rest = match target {
            None => FfiSessionPhase::Idle {
                message: Some(detail.unwrap_or(message)),
            },
            Some(retry) => FfiSessionPhase::Failed {
                message,
                detail,
                retry,
            },
        };
        fx
    }

    pub(crate) fn status(&mut self, id: u64, status: FfiConnectionStatus) -> Effects<C> {
        if !self.is_current(id) {
            return Vec::new();
        }
        let Some(attempt) = self.attempt.as_mut() else {
            return Vec::new();
        };
        if let FfiConnectionStatus::Failed { message } = status {
            if attempt.core.is_none() {
                attempt.early_failure = Some(message);
                return Vec::new();
            }
            return self.failed(id, message);
        }
        match status {
            FfiConnectionStatus::Connected | FfiConnectionStatus::Connecting => {
                attempt.failed_tries = 0;
            }
            // Straight from Connected it is a drop; otherwise the try before it failed.
            FfiConnectionStatus::Reconnecting { .. }
                if attempt.status != FfiConnectionStatus::Connected =>
            {
                attempt.failed_tries = attempt.failed_tries.saturating_add(1);
            }
            _ => {}
        }
        if status == FfiConnectionStatus::Connected {
            attempt.connected_once = true;
            attempt.start_retries = 0;
            attempt.may_recover = true;
            self.has_connected = true;
            // The first connection worked: from here on, the tries rule decides.
            self.grace = None;
        }
        attempt.status = status;
        self.prepare_if_needed().into_iter().collect()
    }

    /// The live connection ended for good.
    fn failed(&mut self, id: u64, message: String) -> Effects<C> {
        let Some(attempt) = self.attempt.as_ref() else {
            return Vec::new();
        };
        let target = attempt.target.clone();
        if attempt
            .core
            .as_ref()
            .is_some_and(SessionCore::identity_changed)
        {
            return self.identity_changed(message);
        }
        let rejected = attempt
            .core
            .as_ref()
            .is_some_and(SessionCore::auth_rejected);
        let reused = attempt
            .core
            .as_ref()
            .is_some_and(SessionCore::reused_bearer);
        let never_connected = !attempt.connected_once;
        let recover = attempt.peek_lifetime.is_none()
            && attempt.may_recover
            && (attempt.connected_once || reused);
        if rejected && recover {
            // The bearer is dead: forget it and pair again through Orbit, once.
            self.saved = None;
            let mut fx = vec![Effect::Save(None)];
            fx.extend(self.begin(target, Recover::AfterConnecting));
            return fx;
        }
        // The first connection of an attempt may fail for a reason that passes (a pairing the
        // server wasn't ready for). A rejection or a changed identity never does.
        if !rejected
            && never_connected
            && let Some(fx) = self.start_again_later(id)
        {
            return fx;
        }
        let headline = if rejected {
            AUTH_REJECTED
        } else {
            "The connection to the server failed."
        };
        self.fail_start(id, headline.to_owned(), Some(message), !rejected)
    }

    pub(crate) fn bearer(&mut self, id: u64, mut session: FfiSavedSession) -> Effects<C> {
        if !self.is_current(id) {
            return Vec::new();
        }
        if session.environment_id.is_none() {
            session.environment_id = self.attempt.as_ref().and_then(|a| a.identity.clone());
        }
        self.saved = Some(session.clone());
        vec![Effect::Save(Some(session))]
    }

    /// Another server answers at this URL. Keep the saved identity and its cache; only signing
    /// out may replace them.
    fn identity_changed(&mut self, detail: String) -> Effects<C> {
        let mut fx = Vec::new();
        let target = self.attempt.as_ref().map(|a| a.target.clone());
        self.cancel(&mut fx);
        self.rest_transient = false;
        if let Some(retry) = target {
            self.rest = FfiSessionPhase::Failed {
                message: IDENTITY_CHANGED.to_owned(),
                detail: Some(detail),
                retry,
            };
        }
        fx
    }

    /// The server is now known. Only a connected or visible scope needs a cache.
    fn identified(&mut self, id: u64, identity: Option<String>) -> Effects<C> {
        let Some(identity) = identity else {
            return Vec::new();
        };
        let Some(attempt) = self.attempt.as_mut().filter(|a| a.id == id) else {
            return Vec::new();
        };
        attempt.identity = Some(identity.clone());
        let core = attempt.core.clone();
        self.environment_id = Some(identity.clone());
        let mut fx = Vec::new();
        if self
            .last_identity
            .as_ref()
            .is_some_and(|last| *last != identity)
        {
            // Another server than this scope had: its threads and workspace don't carry over.
            self.has_connected = false;
            self.identity_epoch += 1;
            if let (Some(thread_id), Some(core)) = (self.open_thread.take(), core) {
                fx.push(Effect::CloseThread { core, thread_id });
            }
        }
        self.last_identity = Some(identity);
        fx.extend(self.prepare_if_needed());
        fx
    }

    /// The launch peek already supplies saved rows. A failed automatic dial
    /// should not create a set of permanent SQLite workers.
    fn prepare_if_needed(&mut self) -> Option<Effect<C>> {
        let attempt = self.attempt.as_mut()?;
        if attempt.offline_requested || (!attempt.connected_once && self.open_thread.is_none()) {
            return None;
        }
        let core = attempt.core.clone()?;
        let identity = attempt.identity.clone()?;
        attempt.offline_requested = true;
        Some(Effect::PrepareOffline {
            id: attempt.id,
            core,
            identity,
        })
    }

    pub(crate) fn offline_ready(&mut self, id: u64) -> Effects<C> {
        if let Some(attempt) = self.attempt.as_mut().filter(|a| a.id == id) {
            attempt.offline_ready = true;
        }
        Vec::new()
    }

    fn bump(&mut self) {
        self.revision += 1;
    }
}

/// A saved session this build can use: one Orbit (the Hub) issued. A manual session saved before
/// manual pairing was removed (no Orbit server id) is read and dropped, never connected.
fn hub_session(saved: Option<FfiSavedSession>) -> Option<FfiSavedSession> {
    saved.filter(|s| s.orbit_server_id.is_some())
}

/// A Hub answer a sign-out or an identity switch superseded: the caller keeps what it shows.
fn superseded() -> FfiError {
    FfiError::Orbit {
        message: "the Hub or account changed while Projects were read".to_owned(),
        reason: FfiOrbitErrorReason::Unreachable,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recover {
    Allowed,
    AfterConnecting,
}

// ---------------------------------------------------------------------------
// The runner: ConnSession
// ---------------------------------------------------------------------------

#[derive(Debug, uniffi::Record)]
pub struct FfiLinkedDiscovery {
    /// This device's Orbit node name (e.g. `polar`), from `GET /api/v1/conn/me`.
    pub orbit_node_name: Option<String>,
    /// Display label of the primary connected server in Orbit (e.g. `agent`), if listed.
    pub primary_label: Option<String>,
    pub targets: Vec<crate::orbit::FfiOrbitEnvironment>,
    pub unresolved_endpoints: Vec<String>,
    pub unresolved_server_ids: Vec<String>,
    /// Saved Instance sessions absent from the complete inventory.
    pub gone_server_ids: Vec<String>,
    /// Every Conn Server Node in the fleet, the connected primary included and no Instances: the
    /// machines a new General thread can start on. Read from the same fleet list as `targets`.
    pub nodes: Vec<FfiNodeChoice>,
    /// The fleet's primary agent (`select_primary_agent_node(None)`), where a fresh draft starts.
    /// `None` when no Node is the agent entry point; the app then offers no machine choice.
    pub primary_agent_id: Option<String>,
    /// The Instance and Project registries answered too. When either failed, `nodes` and
    /// `primary_agent_id` still come from the Node registry, but there is no linked plan
    /// (`targets` and the id lists are empty): a missing inventory is never read as removals.
    pub inventory_complete: bool,
}

/// One machine a new thread can start on.
#[derive(Debug, uniffi::Record)]
pub struct FfiNodeChoice {
    pub node: crate::orbit::FfiOrbitEnvironment,
    /// Orbit lists the Node as registered and not being removed. A Node that is not can't be
    /// picked; whether its server answers is the app's connection state.
    pub usable: bool,
}

/// UniFFI handle to the app's connection: one state machine plus the Orbit client it uses.
#[derive(uniffi::Object)]
pub struct ConnSession {
    orbit: Arc<OrbitCore>,
    listener: Arc<dyn SessionListener>,
    machine: Mutex<Machine<Arc<ConnCore>>>,
    /// Where this session keeps its offline thread cache, if anywhere.
    cache_dir: Option<PathBuf>,
    /// The current attempt's offline reader.
    offline: Mutex<Option<(u64, Arc<OfflineReader>)>>,
    /// The Hub Project identity this session's connections resolve threads with.
    hub: Mutex<crate::project_sync::HubProjection>,
    drains: Mutex<Option<[tokio::sync::oneshot::Receiver<()>; 2]>>,
    this: Weak<ConnSession>,
}

impl fmt::Debug for ConnSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnSession").finish_non_exhaustive()
    }
}

impl ConnSession {
    pub(crate) fn with_orbit(
        orbit: Arc<OrbitCore>,
        cache_dir: Option<PathBuf>,
        listener: Arc<dyn SessionListener>,
    ) -> Arc<Self> {
        Arc::new_cyclic(|this| Self {
            orbit,
            listener,
            machine: Mutex::new(Machine::new()),
            cache_dir,
            offline: Mutex::new(None),
            hub: Mutex::default(),
            drains: Mutex::default(),
            this: this.clone(),
        })
    }

    /// Hands an attempt's new connection to the machine, in the app's current phase.
    fn attach_core(
        &self,
        id: u64,
        core: Arc<ConnCore>,
        server_url: String,
        environment_id: Option<String>,
    ) {
        conn_client::perf::mark("session.attached");
        core.set_hub_filings(self.hub().filings());
        self.step(|m| m.attached(id, core, server_url, environment_id));
    }

    fn hub(&self) -> std::sync::MutexGuard<'_, crate::project_sync::HubProjection> {
        self.hub.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hands what a projection step did to the live connection's shell.
    fn project(&self, projected: crate::project_sync::Projected) {
        let hub = match projected {
            crate::project_sync::Projected::Kept => return,
            crate::project_sync::Projected::Shown(filings) => Some(filings),
            crate::project_sync::Projected::Cleared => None,
        };
        if let Some(core) = self.core() {
            core.set_hub_filings(hub);
        }
    }

    /// Runs one machine step, carries out its effects, then publishes the new state.
    fn step(&self, f: impl FnOnce(&mut Machine<Arc<ConnCore>>) -> Effects<Arc<ConnCore>>) {
        let (fx, state) = {
            let mut machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
            let fx = f(&mut machine);
            machine.bump();
            (fx, machine.state())
        };
        for effect in fx {
            self.apply(effect);
        }
        self.listener.on_state(state);
    }

    fn is_current(&self, id: u64) -> bool {
        self.machine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_current(id)
    }

    fn is_grace(&self, id: u64) -> bool {
        self.machine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_grace(id)
    }

    fn apply(&self, effect: Effect<Arc<ConnCore>>) {
        match effect {
            Effect::Disconnect(core) => core.disconnect(),
            Effect::Pause(core) => {
                *self.drains.lock().unwrap_or_else(|e| e.into_inner()) = Some(core.pause());
            }
            Effect::Resume(core) => core.resume(),
            Effect::Reconnect(core) => core.reconnect(),
            Effect::Save(session) => self.listener.on_save(session),
            Effect::Start { id, target, saved } => {
                let Some(this) = self.this.upgrade() else {
                    return;
                };
                conn_client::perf::mark("session.start");
                self.orbit.handle().spawn(async move {
                    conn_client::perf::mark("session.attempt_runs");
                    this.run_attempt(id, target, saved).await;
                });
            }
            Effect::PrepareOffline { id, core, identity } => {
                core.name_environment(identity.clone());
                let Some(this) = self.this.upgrade() else {
                    return;
                };
                let dir = match &self.cache_dir {
                    Some(dir) => {
                        let Some(claimed) = self.claim_cache(id, dir, &identity) else {
                            return;
                        };
                        Some(claimed)
                    }
                    None => None,
                };
                self.orbit.handle().spawn(async move {
                    this.open_offline(id, &core, dir, identity).await;
                });
            }
            Effect::RetryStart { id, after } => {
                let Some(this) = self.this.upgrade() else {
                    return;
                };
                self.orbit.handle().spawn(async move {
                    tokio::time::sleep(after).await;
                    // A newer attempt or a cancel replaced this one meanwhile.
                    if this.is_current(id) {
                        this.step(|m| m.restart(id));
                    }
                });
            }
            Effect::EndGrace { id, after } => {
                let Some(this) = self.this.upgrade() else {
                    return;
                };
                self.orbit.handle().spawn(async move {
                    tokio::time::sleep(after).await;
                    // A later window or the first connection ended this one already.
                    if this.is_grace(id) {
                        this.step(|m| m.end_grace(id));
                    }
                });
            }
            Effect::OpenThread { core, thread_id } => core.open_thread(thread_id),
            Effect::CloseThread { core, thread_id } => core.close_thread(thread_id),
            Effect::WipeCache => {
                self.offline
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(dir) = &self.cache_dir {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
    }

    /// Makes the cache directory this attempt's server's, emptying it when it held another
    /// server's. Runs under the machine lock, so only the current attempt writes it.
    fn claim_cache(&self, id: u64, dir: &std::path::Path, identity: &str) -> Option<PathBuf> {
        let machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
        if !machine.is_current(id) {
            return None;
        }
        claim_cache_dir(dir, identity).ok()
    }

    async fn open_offline(&self, id: u64, core: &ConnCore, dir: Option<PathBuf>, identity: String) {
        conn_client::perf::mark("offline.open_start");
        let opened = match dir {
            Some(dir) => {
                core.prepare_offline(dir.to_string_lossy().into_owned(), identity)
                    .await
            }
            None => core.prepare_transient(identity).await,
        };
        conn_client::perf::mark("offline.open_done");
        match opened {
            Ok(reader) if self.is_current(id) => {
                *self.offline.lock().unwrap_or_else(|e| e.into_inner()) = Some((id, reader));
                self.step(|m| m.offline_ready(id));
            }
            Ok(_) => {}
            Err(err) => {
                if self.is_current(id) {
                    self.listener.on_error(err.to_string());
                }
            }
        }
    }

    fn listener_for(&self, id: u64, instance_id: Option<i64>) -> Arc<dyn CoreListener> {
        Arc::new(AttemptListener {
            session: self.this.clone(),
            id,
            instance_id,
        })
    }

    async fn run_attempt(
        self: Arc<Self>,
        id: u64,
        target: FfiSessionTarget,
        saved: Option<FfiSavedSession>,
    ) {
        let instance_id = match &target {
            FfiSessionTarget::Environment { environment_id, .. } => saved
                .as_ref()
                .filter(|saved| saved.orbit_server_id.as_ref() == Some(environment_id))
                .and_then(|saved| saved.orbit_instance_id),
            _ => None,
        };
        let listener = self.listener_for(id, instance_id);
        match target {
            FfiSessionTarget::PrimaryAgent => {
                // Only a session saved for an Orbit environment can be reused here.
                let saved = saved
                    .filter(|session| !session.is_orbit_instance())
                    .and_then(|s| {
                        s.orbit_server_id.map(|server_id| FfiOrbitSession {
                            server_id,
                            server_url: s.server_url,
                            bearer: s.bearer,
                        })
                    });
                match self.orbit.connect_primary_agent(saved, listener).await {
                    FfiOrbitConnectOutcome::Connected {
                        core,
                        server_id,
                        server_url,
                        ..
                    } => self.attach_core(id, core, server_url, Some(server_id)),
                    FfiOrbitConnectOutcome::Failed {
                        reason,
                        message,
                        detail,
                    } if reason.is_transient() => {
                        self.step(|m| m.start_failed_transient(id, message, detail));
                    }
                    FfiOrbitConnectOutcome::Failed {
                        message, detail, ..
                    } => self.step(|m| m.start_failed(id, message, detail)),
                }
            }
            FfiSessionTarget::Environment {
                environment_id,
                from_link,
            } => {
                if from_link {
                    self.run_link(id, environment_id).await;
                } else {
                    // A saved Orbit session reconnects with the held session the Hub confirms
                    // now. When the Hub can't confirm for a reason that may pass (unreachable,
                    // TLS, a hold that ran out of time, a server error), its saved bearer
                    // reconnects over WireGuard if its server still answers as this
                    // environment. A Hub that refuses, or no longer knows it, opens nothing.
                    let saved = saved
                        .filter(|s| s.orbit_server_id.as_ref() == Some(&environment_id))
                        .map(|s| SavedBearer {
                            server_url: s.server_url,
                            bearer: s.bearer,
                        });
                    let result = self
                        .orbit
                        .connect_environment_or_saved(
                            environment_id.clone(),
                            instance_id,
                            saved,
                            listener,
                        )
                        .await;
                    match result {
                        Ok(core) => {
                            let url = core.server_url();
                            self.attach_core(id, core, url, Some(environment_id));
                        }
                        Err(err) => {
                            let transient = err.is_transient();
                            let (message, detail) = err.describe();
                            self.step(|m| {
                                if transient {
                                    m.start_failed_transient(id, message, detail)
                                } else {
                                    m.start_failed(id, message, detail)
                                }
                            });
                        }
                    }
                }
            }
        }
    }

    /// Only a fresh Hub `Live` answer or a bare thread link reaches here.
    async fn run_link(&self, id: u64, environment_id: String) {
        let peek = {
            let machine = self.machine.lock().unwrap_or_else(|e| e.into_inner());
            let Some(attempt) = machine.attempt.as_ref().filter(|a| a.id == id) else {
                return;
            };
            attempt
                .peek_lifetime
                .as_ref()
                .map(tokio::sync::watch::Sender::subscribe)
        };
        let Some(mut lifetime) = peek else {
            return self.connect_link(id, environment_id).await;
        };
        // The resolver already checked this task's readiness. Ask only for its
        // environment's held session, without a fleet scan or a saved credential.
        let result = tokio::select! {
            biased;
            _ = lifetime.changed() => return,
            result = self.orbit.connect_environment_or_saved(
                environment_id.clone(), None, None, self.listener_for(id, None),
            ) => result,
        };
        match result {
            Ok(core) => {
                let url = core.server_url();
                self.attach_core(id, core, url, Some(environment_id));
            }
            Err(error) => self.step(|m| m.peek_failed(id, error.failure)),
        }
    }

    /// Ordinary links still need the fleet's Instance identity and sleep check.
    async fn connect_link(&self, id: u64, environment_id: String) {
        let fail = |err: &FfiError| match orbit_connect_failure(
            err,
            FfiOrbitConnectFailure::PairingRefused,
        ) {
            FfiOrbitConnectOutcome::Failed {
                message, detail, ..
            } => (message, detail),
            FfiOrbitConnectOutcome::Connected { core, .. } => {
                core.disconnect();
                (String::new(), None)
            }
        };
        let fleet = match self.orbit.fleet().await {
            Ok(fleet) => fleet,
            Err(err) => {
                let (message, detail) = fail(&err);
                self.step(|m| {
                    if is_transient(&err) {
                        m.start_failed_transient(id, message, detail)
                    } else {
                        m.start_failed(id, message, detail)
                    }
                });
                return;
            }
        };
        let Some(target) = fleet.into_iter().find(|t| t.server_id == environment_id) else {
            // The Hub no longer lists it: a saved bearer is no grant.
            self.step(|m| {
                m.start_failed(
                    id,
                    "Orbit doesn't list the environment of that thread.".to_owned(),
                    None,
                )
            });
            return;
        };
        if target.power_state == Some(crate::orbit::FfiOrbitPowerState::Stopped) {
            // A link is no grant to wake it: Hub's Live answer would have said it was awake.
            self.step(|m| m.start_failed(id, LINK_ASLEEP.to_owned(), None));
            return;
        }
        let listener = self.listener_for(id, target.instance_id);
        let mut last = None;
        for _ in 0..LINK_TRIES {
            if !self.is_current(id) {
                return;
            }
            match self
                .orbit
                .connect_environment_for(
                    environment_id.clone(),
                    target.instance_id,
                    Arc::clone(&listener),
                )
                .await
            {
                Ok(core) => {
                    let url = core.server_url();
                    let env = environment_id.clone();
                    self.attach_core(id, core, url, Some(env));
                    return;
                }
                Err(err) => {
                    let retry = is_transient(&err);
                    last = Some(err);
                    if !retry {
                        break;
                    }
                    // A woken Instance takes a little while to serve.
                    tokio::time::sleep(LINK_RETRY_DELAY).await;
                }
            }
        }
        if let Some(err) = last {
            let (_, detail) = fail(&err);
            self.step(|m| {
                m.start_failed(
                    id,
                    "Couldn't open that thread through Orbit.".to_owned(),
                    detail,
                )
            });
        }
    }
}

#[uniffi::export]
impl ConnSession {
    /// Creates the session over an Orbit Gateway client (`gateway_url`, or the default).
    ///
    /// # Errors
    ///
    /// Returns the [`FfiError`] of [`OrbitCore::new`].
    #[uniffi::constructor]
    pub fn new(
        gateway_url: Option<String>,
        cache_directory: Option<String>,
        listener: Arc<dyn SessionListener>,
    ) -> Result<Arc<Self>, FfiError> {
        Ok(Self::with_orbit(
            OrbitCore::new(gateway_url)?,
            cache_directory.map(PathBuf::from),
            listener,
        ))
    }

    /// The app's main session at launch: the primary agent, reusing a saved Orbit session.
    pub fn launch(&self, saved: Option<FfiSavedSession>) {
        conn_client::perf::mark("session.launch");
        self.step(|m| m.launch(saved));
    }

    /// What the device holds for the saved server `identity`, drawn at launch while its
    /// connection is still being found: the thread list and the thread `thread_id`. Neither is
    /// current; the connection's own snapshots replace them.
    pub async fn launch_view(&self, identity: String, thread_id: Option<String>) -> FfiLaunchView {
        let Some(dir) = self.cache_dir.clone() else {
            return FfiLaunchView::default();
        };
        self.orbit
            .handle()
            .spawn(async move {
                // Another server's leftovers are not this one's threads.
                if std::fs::read_to_string(dir.join(IDENTITY_FILE)).ok()? != identity {
                    return None;
                }
                let path = cache_files(&dir).ok()?.join(crate::core::LOCAL_DATABASE);
                let peek = conn_cache::peek(&path, &identity, thread_id.as_deref()).await;
                let catalog = conn_state::providers::ModelCatalog::default();
                let thread = peek.thread.map(|thread| {
                    // The saved list is not current; nothing is lost before the connection is
                    // even looked for.
                    let meta = crate::types::ThreadSnapshotMeta::resolve(
                        peek.shell
                            .as_ref()
                            .unwrap_or(&conn_state::ShellState::default()),
                        Some(&thread),
                        &thread.thread_id,
                        true,
                    );
                    crate::types::build_thread_snapshot(&thread, Some(&meta), &catalog)
                });
                Some(FfiLaunchView {
                    shell: peek
                        .shell
                        .as_ref()
                        .map(|shell| crate::types::build_shell_snapshot(shell, |_| None)),
                    thread,
                })
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// A linked environment's session at launch: its saved Orbit environment, if any.
    pub fn restore(&self, saved: Option<FfiSavedSession>) {
        conn_client::perf::mark("session.restore");
        self.step(|m| m.restore(saved));
    }

    /// The current connection's offline thread cache, once open.
    #[must_use]
    pub fn offline_reader(&self) -> Option<Arc<OfflineReader>> {
        let slot = self.offline.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .filter(|(id, _)| self.is_current(*id))
            .map(|(_, reader)| Arc::clone(reader))
    }

    pub fn follow_environment(&self, environment_id: String, saved: Option<FfiSavedSession>) {
        self.step(|m| {
            m.saved = saved.filter(|s| s.orbit_server_id.as_deref() == Some(&environment_id));
            m.follow_environment(environment_id)
        });
    }

    /// Orbit environment IDs of remote subagents currently running under open threads on this
    /// connection, used to drive work-driven on-demand Instance connections.
    pub async fn active_remote_child_environments(&self) -> Vec<String> {
        match self.core() {
            Some(core) => core.active_remote_child_environments().await,
            None => Vec::new(),
        }
    }

    /// Reads this device's Orbit node name from `GET /api/v1/conn/me` (if reachable on WireGuard).
    pub async fn orbit_node_name(&self) -> Option<String> {
        self.orbit.me().await.ok().map(|me| me.name)
    }

    pub async fn linked_nodes(
        &self,
        primary_id: String,
        saved_sessions: Vec<FfiSavedSession>,
        disabled: Vec<String>,
        demand: Vec<String>,
        instance_opt_in: Vec<String>,
    ) -> Result<FfiLinkedDiscovery, FfiError> {
        use conn_orbit::linked::{LinkedPlanInput, plan_linked_environments};
        use std::collections::HashSet;
        let state = self.state();
        let is_connected_primary = state.environment_id.as_deref() == Some(&primary_id)
            && matches!(
                state.phase,
                FfiSessionPhase::Live {
                    status: FfiConnectionStatus::Connected
                }
            );
        let me = self.orbit.me().await?;
        let orbit_node_name = Some(me.name);
        let client = self.orbit.fleet_client();
        self.orbit
            .spawn_on_rt(async move {
                // Only the Node registry decides the machine choices. An Instance or Project
                // registry outage (a 503, a timeout) leaves its answer standing.
                let (fleet, inventory_complete) = match client.list_fleet(None).await {
                    Ok(fleet) => (fleet, true),
                    Err(_) => (
                        client.list_nodes(None).await.map_err(FfiError::from)?,
                        false,
                    ),
                };
                let primary_label = fleet
                    .find_by_server_id(&primary_id)
                    .map(conn_orbit::fleet::OrbitServerTarget::display_title);
                if !is_connected_primary && primary_label.is_none() {
                    return Err(FfiError::Connection {
                        message: "The connected server is not registered in this Orbit fleet."
                            .into(),
                    });
                }
                let primary_agent_id = conn_orbit::select_primary_agent_node(&fleet.nodes, None)
                    .map(|node| node.server_id.clone());
                let nodes: Vec<_> = fleet
                    .nodes
                    .iter()
                    .filter(|node| node.is_node())
                    .map(|node| FfiNodeChoice {
                        node: crate::orbit::map_orbit_environment(node, false),
                        usable: !node.cleanup_pending
                            && node.status == conn_orbit::fleet::OrbitTargetStatus::Registered,
                    })
                    .collect();
                if !inventory_complete {
                    return Ok(FfiLinkedDiscovery {
                        orbit_node_name,
                        primary_label,
                        targets: Vec::new(),
                        unresolved_endpoints: Vec::new(),
                        unresolved_server_ids: Vec::new(),
                        gone_server_ids: Vec::new(),
                        nodes,
                        primary_agent_id,
                        inventory_complete,
                    });
                }
                // Reachability only gates automatic iPhone fanout. Keep the registration
                // selectable and never treat an offline host as a stopped Instance.
                let offline: HashSet<_> = fleet
                    .registry_nodes
                    .iter()
                    .filter(|n| n.confirmed_offline)
                    .map(|n| n.name.as_str())
                    .collect();
                let targets: Vec<_> = fleet.nodes.into_iter().chain(fleet.instances).collect();
                let saved = saved_sessions
                    .iter()
                    .filter_map(|saved| saved.orbit_server_id.clone())
                    .collect();
                let disabled = disabled.into_iter().collect();
                let demand_set: HashSet<String> = demand.into_iter().collect();
                let opt_in_set: HashSet<String> = instance_opt_in.into_iter().collect();
                let plan = plan_linked_environments(&LinkedPlanInput {
                    targets: &targets,
                    primary_id: Some(&primary_id),
                    saved: &saved,
                    held: &HashSet::new(),
                    disabled: &disabled,
                    instance_opt_in: &opt_in_set,
                    demand: Some(&demand_set),
                    pair_attempted_at_ms: &Default::default(),
                    now_ms: 0,
                });
                let wanted: HashSet<_> = plan.connect.into_iter().chain(plan.pair).collect();
                let mut deferred = Vec::new();
                let mut endpoints = std::collections::BTreeMap::<String, Vec<_>>::new();
                for target in &targets {
                    if target.is_node() && target.node_name().is_some_and(|n| offline.contains(n)) {
                        if wanted.contains(&target.server_id) {
                            let mut node = crate::orbit::map_orbit_environment(target, false);
                            node.is_awake = false;
                            deferred.push(node);
                        }
                        continue;
                    }
                    let url = url::Url::parse(&target.url)
                        .map(|u| u.to_string())
                        .unwrap_or_else(|_| target.url.clone());
                    endpoints
                        .entry(url.trim_end_matches('/').to_owned())
                        .or_default()
                        .push(target);
                }
                // A saved, registered sleeping instance still owns its offline inventory only when
                // explicitly opted in or currently in demand.
                let mut linked: Vec<_> = targets
                    .iter()
                    .filter(|t| {
                        !t.is_awake()
                            && t.server_id != primary_id
                            && t.status == conn_orbit::fleet::OrbitTargetStatus::Registered
                            && saved.contains(&t.server_id)
                            && !disabled.contains(&t.server_id)
                            && (!t.is_instance()
                                || opt_in_set.contains(&t.server_id)
                                || demand_set.contains(&t.server_id))
                    })
                    .map(|t| crate::orbit::map_orbit_environment(t, false))
                    .collect();
                linked.extend(deferred);
                let mut unresolved_endpoints = Vec::new();
                let mut unresolved_server_ids = Vec::new();
                let mut gone_server_ids = Vec::new();
                for session in &saved_sessions {
                    let Some(id) = &session.orbit_server_id else {
                        continue;
                    };
                    if id == &primary_id || targets.iter().any(|target| &target.server_id == id) {
                        continue;
                    }
                    if session.is_orbit_instance()
                        && fleet
                            .instance_environment_ids
                            .as_ref()
                            .is_some_and(|listed| !listed.contains(id))
                    {
                        gone_server_ids.push(id.clone());
                    } else if !disabled.contains(id) {
                        unresolved_server_ids.push(id.clone());
                    }
                }
                unresolved_server_ids.sort();
                gone_server_ids.sort();
                gone_server_ids.dedup();
                let mut included = HashSet::new();
                for (url, registrations) in endpoints {
                    if !registrations.iter().any(|t| wanted.contains(&t.server_id)) {
                        continue;
                    }
                    // Several Orbit registrations can point at one socket after a host reinstall.
                    let target = if registrations.len() == 1 {
                        registrations.first().copied()
                    } else {
                        let actual = fetch_environment_id(&url).await;
                        registrations
                            .iter()
                            .copied()
                            .find(|t| Some(t.server_id.as_str()) == actual.as_deref())
                    };
                    match target {
                        Some(t)
                            if wanted.contains(&t.server_id)
                                && included.insert(t.server_id.clone()) =>
                        {
                            linked.push(crate::orbit::map_orbit_environment(t, false))
                        }
                        None => {
                            unresolved_endpoints.push(url);
                            unresolved_server_ids.extend(
                                registrations
                                    .iter()
                                    .filter(|t| wanted.contains(&t.server_id))
                                    .map(|t| t.server_id.clone()),
                            );
                        }
                        _ => {}
                    }
                }
                Ok(FfiLinkedDiscovery {
                    orbit_node_name,
                    primary_label,
                    targets: linked,
                    unresolved_endpoints,
                    unresolved_server_ids,
                    gone_server_ids,
                    nodes,
                    primary_agent_id,
                    inventory_complete,
                })
            })
            .await
    }

    pub fn connect_primary_agent(&self) {
        self.step(Machine::connect_primary_agent);
    }

    /// Signs out: the connection ends and the Hub Project identity it showed is withdrawn; the
    /// Project identity cache reads and writes nothing until a Hub answer confirms an account
    /// again.
    pub fn sign_out(&self) {
        let projected = self.hub().sign_out(&self.orbit.project_sync);
        self.project(projected);
        self.step(Machine::sign_out);
    }

    /// Persists the confirmed Project identity cache in `directory`, an absolute path in the
    /// host's application-support folder ([`OrbitCore::set_project_cache_directory`]). Call it
    /// before the first [`Self::refresh_project_identity`].
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::InvalidInput`] when `directory` is empty or not absolute.
    pub fn set_project_cache_directory(&self, directory: String) -> Result<(), FfiError> {
        self.orbit.set_project_cache_directory(directory)
    }

    /// Confirms the Hub and account through a live `GET /conn/me` answer, shows that scope's
    /// cached Project identity until a live read replaces it, then reads `project-sync` and
    /// projects it into the connection's thread list (labels, icons and groups). Call it at
    /// launch and on foreground.
    ///
    /// The scope is only ever the Hub that answered (its verified Fleet Root) and the Node it
    /// named: never a Project id, a display name or a saved session. Another account or Hub than
    /// before withdraws what was shown at once. A `401`/`403` on either read withdraws it and the
    /// cached entry. A transient failure keeps what is shown. An answer that a sign-out, an
    /// identity switch or a newer read superseded changes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`FfiError::Orbit`] with the mapped [`FfiOrbitErrorReason`]: `Unreachable` for a
    /// superseded answer.
    pub async fn refresh_project_identity(&self) -> Result<FfiProjectIdentityStatus, FfiError> {
        let started = self.hub().generation();
        let scope = match self.orbit.confirmed_scope().await {
            Ok(scope) => scope,
            Err(error) => {
                if crate::project_sync::access_withdrawn(&error) {
                    let mut hub = self.hub();
                    if hub.generation() == started {
                        let projected = hub.sign_out(&self.orbit.project_sync);
                        drop(hub);
                        self.project(projected);
                    }
                }
                return Err(error.into());
            }
        };
        let generation = {
            let mut hub = self.hub();
            if hub.generation() != started {
                return Err(superseded());
            }
            if let Some(scope) = &scope {
                let projected = hub.confirm(&self.orbit.project_sync, scope);
                self.project(projected);
            }
            hub.generation()
        };
        let sync = self.orbit.project_sync.clone();
        let read = self
            .orbit
            .handle()
            .spawn(async move { sync.sync().await })
            .await
            .map_err(|_| FfiError::Closed)?;
        let status = {
            let mut hub = self.hub();
            let projected = hub.apply(generation, &self.orbit.project_sync, &read);
            self.project(projected);
            hub.status()
        };
        read.map_err(crate::project_sync::sync_error)?;
        Ok(status)
    }

    /// Sets (`Some`) or clears (`None`) the shared icon of Hub Project `slug`, compare-and-set on
    /// `expected_icon_revision` ([`OrbitCore::write_project_icon`]), through the Hub and account
    /// this session confirmed. An answer that arrives after [`Self::sign_out`], a reset or an
    /// account switch is [`crate::orbit::FfiOrbitProjectIconWriteOutcome::Superseded`]. Nothing
    /// is shown until [`Self::refresh_project_identity`] reads the Hub's answer; call it after
    /// every outcome, a conflict included.
    ///
    /// # Errors
    ///
    /// As [`OrbitCore::write_project_icon`].
    pub async fn write_project_icon(
        &self,
        slug: String,
        icon: Option<crate::orbit::FfiOrbitProjectIcon>,
        expected_icon_revision: Option<i64>,
    ) -> Result<crate::orbit::FfiOrbitProjectIconWriteOutcome, FfiError> {
        self.orbit
            .write_project_icon(slug, icon, expected_icon_revision)
            .await
    }

    /// The host left the Hub (disconnected from it or replaced it): the Hub Project identity is
    /// withdrawn and the cache forgets the Hub and the account.
    pub fn reset_project_identity(&self) {
        let projected = self.hub().reset(&self.orbit.project_sync);
        self.project(projected);
    }

    /// The Hub Project identity this session projects now.
    #[must_use]
    pub fn project_identity_status(&self) -> FfiProjectIdentityStatus {
        self.hub().status()
    }

    /// The Hub Projects whose icon this session may edit with [`Self::write_project_icon`]: the
    /// Projects of the live `project-sync` read it shows for the Hub and account it confirmed,
    /// each with its confirmed `icon_revision`. Empty before the first live read, while only the
    /// cache is shown, and after a sign-out, a reset or a withdrawal: an edit is then refused
    /// rather than sent with a guessed revision.
    #[must_use]
    pub fn editable_project_icons(&self) -> Vec<crate::orbit::FfiOrbitSyncProject> {
        self.hub().editable_projects()
    }

    /// The account (the held session's subject) the Hub confirmed for this session, or `None`
    /// while none is confirmed: before the first live `GET /conn/me`, after a sign-out, a reset
    /// or a withdrawal. Hosts key local per-account state with it, such as pull request review
    /// drafts. It is an identifier, never a credential, and is not for web content.
    #[must_use]
    pub fn confirmed_account(&self) -> Option<String> {
        self.orbit
            .project_sync
            .with_cache(|cache| cache.scope())
            .map(|scope| scope.account_identity)
    }

    pub fn retry(&self) {
        self.step(Machine::retry);
    }

    pub fn suspend(&self) {
        self.step(Machine::suspend);
    }

    pub fn foreground(&self) {
        self.step(Machine::foreground);
    }

    /// Stop delivery and flush the thread cache before suspension.
    pub fn background(&self) {
        self.step(Machine::background);
    }

    /// Wait for this session's background transport and cache drains, off the UI thread.
    pub async fn finish_background(&self) {
        let receipts = self.drains.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(receipts) = receipts {
            for receipt in receipts {
                let _ = receipt.await;
            }
        }
    }

    /// Where a link resolved by [`OrbitCore::resolve_agent_link`] opens, for the link's
    /// `environment_id`: here only when the environment it may connect is this session's already
    /// known server (trying again if its last attempt failed); otherwise in that environment's own
    /// scope ([`Self::connect_agent_link`]). `History` and `Revoked` are
    /// [`FfiAgentLinkRoute::Held`]: nothing is connected, woken or contacted.
    pub fn follow_agent_link(
        &self,
        environment_id: String,
        disposition: FfiAgentLinkDisposition,
    ) -> FfiAgentLinkRoute {
        let mut route = FfiAgentLinkRoute::Held;
        self.step(|m| {
            let (r, fx) = m.follow_agent_link(&environment_id, &disposition);
            route = r;
            fx
        });
        route
    }

    /// A linked scope's session connects to the environment a resolved link may connect. It
    /// never wakes an Instance, and does nothing for `History` or `Revoked`. Returns whether it
    /// started connecting.
    pub fn connect_agent_link(
        &self,
        environment_id: String,
        disposition: FfiAgentLinkDisposition,
    ) -> bool {
        let mut started = false;
        self.step(|m| {
            let fx = m.connect_agent_link(&environment_id, &disposition);
            started = !fx.is_empty();
            if started
                && self.cache_dir.is_none()
                && matches!(disposition, FfiAgentLinkDisposition::Live { .. })
                && let Some(attempt) = &mut m.attempt
            {
                attempt.peek_lifetime = Some(tokio::sync::watch::Sender::new(()));
            }
            fx
        });
        started
    }

    /// The user opened this thread (closing the scope's other one); it stays subscribed across
    /// this session's connections.
    pub fn open_thread(&self, thread_id: String) {
        self.step(|m| m.open_thread(thread_id));
    }

    /// The user left this thread: unsubscribe it.
    pub fn close_thread(&self, thread_id: String) {
        self.step(|m| m.close_thread(thread_id));
    }

    /// Read at presentation time: a callback queued before a socket retry carries no stale rows.
    #[must_use]
    pub fn published_shell(&self, connection_id: u64) -> Option<FfiShellSnapshot> {
        let machine = self.machine.lock().ok()?;
        let attempt = machine.attempt.as_ref().filter(|a| a.id == connection_id)?;
        attempt.core.as_ref()?.published_shell()
    }

    /// The live connection, for thread and command calls.
    #[must_use]
    pub fn core(&self) -> Option<Arc<ConnCore>> {
        self.machine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .attempt
            .as_ref()
            .and_then(|a| a.core.clone())
    }

    #[must_use]
    pub fn state(&self) -> FfiSessionState {
        self.machine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .state()
    }
}

/// Feeds one attempt's connection events into the session; events of an older attempt are
/// dropped there.
struct AttemptListener {
    session: Weak<ConnSession>,
    id: u64,
    instance_id: Option<i64>,
}

impl AttemptListener {
    fn current(&self) -> Option<Arc<ConnSession>> {
        self.session.upgrade().filter(|s| s.is_current(self.id))
    }
}

impl CoreListener for AttemptListener {
    fn on_status(&self, status: FfiConnectionStatus) {
        if let Some(session) = self.session.upgrade() {
            session.step(|m| m.status(self.id, status));
        }
    }

    fn on_bearer_issued(&self, mut session: FfiSavedSession) {
        session.orbit_instance_id = self.instance_id;
        if let Some(s) = self.session.upgrade() {
            s.step(|m| m.bearer(self.id, session));
        }
    }

    fn on_shell(&self, _: FfiShellSnapshot) {
        if let Some(s) = self.current() {
            s.listener.on_shell_changed(self.id);
        }
    }

    fn on_thread(&self, snapshot: FfiThreadSnapshot) {
        if let Some(s) = self.current() {
            s.listener.on_thread(self.id, snapshot);
        }
    }

    fn on_error(&self, message: String) {
        if let Some(s) = self.current() {
            s.listener.on_error(message);
        }
    }

    fn on_providers_changed(&self) {
        if let Some(s) = self.current() {
            s.listener.on_providers_changed();
        }
    }

    fn on_thread_deleted(&self, thread_id: String) {
        if let Some(s) = self.current() {
            s.listener.on_thread_deleted(self.id, thread_id);
        }
    }
}

/// A start error that may pass with time: no route yet, a timeout, a proxy that answers nonsense
/// while a host wakes. Everything else (auth, a missing environment, a bad URL) will not.
fn is_transient(err: &FfiError) -> bool {
    matches!(
        err,
        FfiError::Connection { .. }
            | FfiError::Orbit {
                reason: FfiOrbitErrorReason::Unreachable | FfiOrbitErrorReason::InvalidResponse,
                ..
            }
    )
}

/// Empties `dir` unless it already belongs to `identity`, then marks it as `identity`'s.
fn claim_cache_dir(dir: &std::path::Path, identity: &str) -> std::io::Result<PathBuf> {
    let marker = dir.join(IDENTITY_FILE);
    if std::fs::read_to_string(&marker).ok().as_deref() == Some(identity) {
        return cache_files(dir);
    }
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)?;
    let files = tempfile::Builder::new()
        .prefix("pairing-")
        .tempdir_in(dir)?
        .keep();
    std::fs::write(
        dir.join("generation"),
        files
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(std::io::ErrorKind::InvalidData)?,
    )?;
    std::fs::write(marker, identity)?;
    Ok(files)
}

fn cache_files(dir: &std::path::Path) -> std::io::Result<PathBuf> {
    match std::fs::read_to_string(dir.join("generation")) {
        Ok(name)
            if name.strip_prefix("pairing-").is_some_and(|id| {
                !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
            }) =>
        {
            Ok(dir.join(name))
        }
        Ok(_) => Err(std::io::ErrorKind::InvalidData.into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(dir.to_owned()),
        Err(error) => Err(error),
    }
}

/// Reads a server's Conn environment id (`/.well-known/conn/environment`).
pub(crate) async fn fetch_environment_id(server_url: &str) -> Option<String> {
    let url = url::Url::parse(server_url)
        .ok()?
        .join(".well-known/conn/environment")
        .ok()?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let body: Value = client.get(url).send().await.ok()?.json().await.ok()?;
    body.get("environmentId")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use std::sync::Condvar;

    use conn_orbit::gateway::GatewayResponse;
    use serde_json::json;

    use super::*;
    use crate::orbit::tests::{MockGateway, spawn_mock_conn_server};

    const AUTH: &str = "The server rejected this device's sign-in.";

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test uses assert! for diffs while propagating setup errors with ?"
    )]
    async fn image_cache_reset_isolates_pairings_with_the_same_environment()
    -> Result<(), Box<dyn std::error::Error>> {
        let parent = tempfile::tempdir()?;
        let root = parent.path().join("cache");
        let original = claim_cache_dir(&root, "env")?;
        let config = conn_client::ServerConfig {
            http_base_url: url::Url::parse("http://127.0.0.1:9")?,
            credential: conn_client::Credential::Bearer("test".into()),
        };
        let connection =
            conn_client::Connection::start(config, &tokio::runtime::Handle::current()).0;
        let open = |dir: PathBuf| {
            let connection = connection.clone();
            async move {
                conn_cache::Engine::open(
                    &dir.join("local.sqlite3"),
                    "env",
                    connection,
                    conn_cache::Settings::default(),
                )
                .await
            }
        };
        open(original.clone())
            .await?
            .images()
            .save("thread", "version", b"old")
            .await?;
        assert_eq!(claim_cache_dir(&root, "env")?, original);
        std::fs::remove_dir_all(&root)?;
        let replacement = claim_cache_dir(&root, "env")?;
        assert_ne!(original, replacement);
        let fresh = open(replacement).await?;
        assert!(fresh.images().get("thread", "version").await?.is_none());
        Ok(())
    }

    #[derive(Clone, Debug, Default)]
    struct FakeCore {
        rejected: bool,
        reused: bool,
        mismatch: bool,
    }

    impl SessionCore for FakeCore {
        fn auth_rejected(&self) -> bool {
            self.rejected
        }
        fn reused_bearer(&self) -> bool {
            self.reused
        }
        fn identity_changed(&self) -> bool {
            self.mismatch
        }
    }

    fn rejected() -> FakeCore {
        FakeCore {
            rejected: true,
            ..FakeCore::default()
        }
    }

    fn failed(message: &str) -> FfiConnectionStatus {
        FfiConnectionStatus::Failed {
            message: message.to_owned(),
        }
    }

    fn starts(fx: &[Effect<FakeCore>]) -> Vec<(u64, FfiSessionTarget)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Start { id, target, .. } => Some((*id, target.clone())),
                _ => None,
            })
            .collect()
    }

    fn link() -> FfiSessionTarget {
        FfiSessionTarget::Environment {
            environment_id: "inst-7".to_owned(),
            from_link: true,
        }
    }

    fn opens(fx: &[Effect<FakeCore>]) -> Vec<String> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::OpenThread { thread_id, .. } => Some(thread_id.clone()),
                _ => None,
            })
            .collect()
    }

    fn closes(fx: &[Effect<FakeCore>]) -> Vec<String> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::CloseThread { thread_id, .. } => Some(thread_id.clone()),
                _ => None,
            })
            .collect()
    }

    fn saved(url: &str, orbit: Option<&str>, env: Option<&str>) -> FfiSavedSession {
        FfiSavedSession {
            server_url: url.to_owned(),
            bearer: "bearer".to_owned(),
            orbit_server_id: orbit.map(str::to_owned),
            orbit_instance_id: None,
            environment_id: env.map(str::to_owned),
        }
    }

    #[test]
    fn cache_waits_for_a_connection_or_an_open_thread_and_starts_once() {
        for open_first in [true, false] {
            let mut m = Machine::<FakeCore>::new();
            m.launch(None);
            let prepares = |fx: Effects<FakeCore>| {
                fx.iter()
                    .filter(|e| matches!(e, Effect::PrepareOffline { .. }))
                    .count()
            };
            assert_eq!(
                prepares(m.attached(
                    1,
                    FakeCore::default(),
                    "http://agent/".into(),
                    Some("agent".into())
                )),
                0
            );
            if open_first {
                assert_eq!(prepares(m.open_thread("thread".into())), 1);
            }
            assert_eq!(
                prepares(m.status(1, FfiConnectionStatus::Connected)),
                usize::from(!open_first)
            );
            assert_eq!(prepares(m.status(1, FfiConnectionStatus::Connected)), 0);
        }
    }

    #[test]
    fn a_rejection_before_the_connection_is_handed_over_still_ends_the_attempt() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_primary_agent();
        assert!(
            m.status(1, failed(AUTH)).is_empty(),
            "nothing to do before the handover"
        );
        let fx = m.attached(
            1,
            rejected(),
            "http://agent/".to_owned(),
            Some("node-agent".to_owned()),
        );
        assert!(
            starts(&fx).is_empty(),
            "a fresh pairing that is rejected doesn't re-pair"
        );
        assert!(
            matches!(
                m.state().phase,
                FfiSessionPhase::Failed {
                    retry: FfiSessionTarget::PrimaryAgent,
                    ..
                }
            ),
            "the handover doesn't turn the failure back into connecting: {:?}",
            m.state().phase
        );

        // The same early rejection of a reused bearer re-pairs at once.
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_primary_agent();
        let _ = m.status(1, failed(AUTH));
        let reused = FakeCore {
            rejected: true,
            reused: true,
            ..FakeCore::default()
        };
        let fx = m.attached(1, reused, "http://agent/".to_owned(), None);
        assert_eq!(
            starts(&fx),
            vec![(2, FfiSessionTarget::PrimaryAgent)],
            "a rejected reused bearer re-pairs through Orbit"
        );
    }

    #[test]
    fn a_new_attempt_supersedes_a_pending_environment_which_never_saves() {
        let mut m = Machine::<FakeCore>::new();
        assert_eq!(
            starts(&m.connect_environment("inst-7".to_owned())),
            vec![(1, link())],
            "the linked environment starts an attempt"
        );
        let fx = m.connect_primary_agent();
        assert_eq!(
            starts(&fx),
            vec![(2, FfiSessionTarget::PrimaryAgent)],
            "the primary agent starts its own attempt"
        );
        let fx = m.attached(
            1,
            rejected(),
            "http://inst/".to_owned(),
            Some("inst-7".to_owned()),
        );
        assert!(
            matches!(fx.as_slice(), [Effect::Disconnect(_)]),
            "the late connection is closed, not taken over"
        );
        assert!(
            m.bearer(1, saved("http://inst/", Some("inst-7"), Some("inst-7")))
                .is_empty(),
            "the late attempt never saves a bearer"
        );
        assert!(
            m.status(1, FfiConnectionStatus::Connected).is_empty(),
            "nor changes the status"
        );
        assert_eq!(
            m.state().connection_id,
            2,
            "the primary attempt stays current"
        );
    }

    #[test]
    fn retry_after_a_failed_environment_repeats_it_and_reopens_the_thread() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_environment("inst-7".to_owned());
        let _ = m.open_thread("thread-1".to_owned());
        let _ = m.start_failed(1, "Couldn't reach it.".to_owned(), None);
        assert!(
            matches!(&m.state().phase, FfiSessionPhase::Failed { retry, .. } if *retry == link()),
            "the failure keeps the environment as its retry target"
        );
        assert_eq!(
            starts(&m.retry()),
            vec![(2, link())],
            "Try again opens the same Instance"
        );
        let fx = m.attached(
            2,
            rejected(),
            "http://inst/".to_owned(),
            Some("inst-7".to_owned()),
        );
        assert_eq!(
            opens(&fx),
            vec!["thread-1"],
            "the thread is subscribed once connected"
        );
    }

    #[test]
    fn connection_progress_is_not_an_offline_state() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(Some(saved("http://node/", None, Some("node"))));
        assert!(!m.state().shows_offline);
        let _ = m.attached(1, FakeCore::default(), "http://node/".into(), None);
        assert!(!m.state().shows_offline);
        let reconnecting = |attempt| FfiConnectionStatus::Reconnecting { attempt };
        // Cold launch: the first try fails while the network wakes, the second connects.
        let _ = m.status(1, FfiConnectionStatus::Connecting);
        let _ = m.status(1, reconnecting(1));
        assert!(
            !m.state().shows_offline,
            "one failed try is still connecting"
        );
        let _ = m.status(1, FfiConnectionStatus::Connected);
        assert!(!m.state().shows_offline);
        // A drop (back from the background, say) reconnects without showing offline.
        let _ = m.status(1, reconnecting(1));
        assert!(!m.state().shows_offline, "a drop is not offline");
        let _ = m.status(1, reconnecting(2));
        assert!(
            !m.state().shows_offline,
            "one failed retry is still connecting"
        );
        let _ = m.status(1, reconnecting(3));
        assert!(
            !m.state().shows_offline,
            "two failed retries are still connecting"
        );
        let _ = m.status(1, reconnecting(4));
        assert!(
            m.state().shows_offline,
            "three failed retries confirm offline"
        );
        // Foreground nudges a fresh try: connecting again until it fails three more times and
        // its grace window has closed.
        let (window, _) = grace_window(&m.foreground()).expect("foreground opens a window");
        assert!(!m.state().shows_offline, "a foreground retry is connecting");
        let _ = m.status(1, reconnecting(1));
        let _ = m.status(1, reconnecting(2));
        assert!(!m.state().shows_offline);
        let _ = m.status(1, reconnecting(3));
        assert!(
            !m.state().shows_offline,
            "the window hides three failed tries"
        );
        let _ = m.end_grace(window);
        assert!(m.state().shows_offline);
        let _ = m.status(1, FfiConnectionStatus::Connected);
        assert!(!m.state().shows_offline);
        let _ = m.status(1, failed("Lost connection"));
        assert!(m.state().shows_offline);
    }

    /// The `(id, delay)` of the grace window `fx` opens, if it opens one.
    fn grace_window(fx: &[Effect<FakeCore>]) -> Option<(u64, Duration)> {
        fx.iter().find_map(|e| match e {
            Effect::EndGrace { id, after } => Some((*id, *after)),
            _ => None,
        })
    }

    fn reconnecting(attempt: u32) -> FfiConnectionStatus {
        FfiConnectionStatus::Reconnecting { attempt }
    }

    #[test]
    fn a_cold_launch_shows_offline_only_after_the_grace_window_ends() {
        let mut m = Machine::<FakeCore>::new();
        let fx = m.launch(Some(saved("http://node/", None, Some("node"))));
        let (window, after) = grace_window(&fx).expect("a launch opens a window");
        assert_eq!(after, GRACE_WINDOW);
        let _ = m.attached(1, FakeCore::default(), "http://node/".into(), None);
        for attempt in 1..=OFFLINE_AFTER_FAILED_TRIES {
            let _ = m.status(1, reconnecting(attempt));
            assert!(
                !m.state().shows_offline,
                "failed try {attempt} at a cold launch is still the first connection"
            );
        }
        let revision = m.state().revision;
        let _ = m.end_grace(window);
        assert!(m.state().revision > revision, "the UI re-reads the state");
        assert!(
            m.state().shows_offline,
            "three failed tries confirm offline once the window is over"
        );
    }

    #[test]
    fn a_window_that_ends_before_three_failed_tries_still_waits_for_them() {
        let mut m = Machine::<FakeCore>::new();
        let (window, _) = grace_window(&m.launch(None)).expect("window");
        let _ = m.attached(1, FakeCore::default(), "http://agent/".into(), None);
        let _ = m.status(1, reconnecting(1));
        let _ = m.status(1, reconnecting(2));
        let _ = m.end_grace(window);
        assert!(!m.state().shows_offline, "two failed tries are connecting");
        let _ = m.status(1, reconnecting(3));
        assert!(m.state().shows_offline);
    }

    #[test]
    fn a_start_that_exhausts_its_retries_inside_the_window_shows_offline_after_it_ends() {
        let mut m = Machine::<FakeCore>::new();
        let (window, _) = grace_window(&m.launch(None)).expect("window");
        let mut id = 1;
        for _ in 0..START_RETRIES {
            let fx = m.start_failed_transient(id, "Can't reach the Orbit Gateway.".into(), None);
            id = retry_start(&fx).expect("retry").0;
        }
        let fx = m.start_failed_transient(id, "Can't reach the Orbit Gateway.".into(), None);
        assert!(retry_start(&fx).is_none(), "the tries are used up");
        assert!(matches!(m.state().phase, FfiSessionPhase::Failed { .. }));
        assert!(
            !m.state().shows_offline,
            "the network may still be waking: the window holds the pill back"
        );
        let _ = m.end_grace(window);
        assert!(m.state().shows_offline);
    }

    #[test]
    fn restore_and_foreground_start_a_new_window() {
        let mut m = Machine::<FakeCore>::new();
        assert!(
            grace_window(&m.restore(None)).is_none(),
            "nothing to connect, nothing to wait for"
        );
        let fx = m.restore(Some(saved("http://inst/", Some("inst-7"), Some("inst-7"))));
        let (restored, _) = grace_window(&fx).expect("a restore opens a window");

        let (first, _) = grace_window(&m.launch(None)).expect("window");
        let _ = m.attached(2, FakeCore::default(), "http://agent/".into(), None);
        let _ = m.status(2, FfiConnectionStatus::Connected);
        for attempt in 1..=OFFLINE_AFTER_FAILED_TRIES + 1 {
            let _ = m.status(2, reconnecting(attempt));
        }
        assert!(m.state().shows_offline, "the window ended at Connected");

        let (second, after) = grace_window(&m.foreground()).expect("foreground opens a window");
        assert_eq!(after, GRACE_WINDOW);
        assert!(second != first && second != restored, "a window of its own");
        assert!(!m.state().shows_offline);
        for attempt in 1..=OFFLINE_AFTER_FAILED_TRIES {
            let _ = m.status(2, reconnecting(attempt));
        }
        assert!(!m.state().shows_offline, "the new window holds");
        let _ = m.end_grace(second);
        assert!(m.state().shows_offline);
    }

    #[test]
    fn foreground_resumes_once_without_a_second_dial() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(None);
        let _ = m.attached(1, FakeCore::default(), "http://agent/".into(), None);
        let _ = m.status(1, FfiConnectionStatus::Connected);
        assert!(m.foreground().is_empty(), "keep the launch connection");
        for status in [FfiConnectionStatus::Connected, reconnecting(1)] {
            let _ = m.status(1, status);
            assert!(matches!(m.background().as_slice(), [Effect::Pause(_)]));
            let fx = m.foreground();
            assert!(matches!(fx.first(), Some(Effect::Resume(_))));
            assert!(!fx.iter().any(|e| matches!(e, Effect::Reconnect(_))));
            assert!(grace_window(&fx).is_some());
        }
        assert!(
            m.foreground()
                .iter()
                .any(|e| matches!(e, Effect::Reconnect(_))),
            "a retry without a pause still interrupts backoff"
        );
    }

    #[test]
    fn connecting_ends_the_window_and_a_later_drop_follows_the_tries_rule() {
        let mut m = Machine::<FakeCore>::new();
        let (window, _) = grace_window(&m.launch(None)).expect("window");
        let _ = m.attached(1, FakeCore::default(), "http://agent/".into(), None);
        let _ = m.status(1, reconnecting(1));
        let _ = m.status(1, FfiConnectionStatus::Connected);
        let revision = m.state().revision;
        assert!(
            m.end_grace(window).is_empty() && m.state().revision == revision,
            "Connected already ended it: the timer finds nothing to do"
        );
        // The network drops: the first try after a drop is the drop itself.
        for attempt in 1..=OFFLINE_AFTER_FAILED_TRIES {
            let fx = m.status(1, reconnecting(attempt));
            assert!(grace_window(&fx).is_none(), "a drop opens no new window");
            assert!(
                !m.state().shows_offline,
                "try {attempt} is still connecting"
            );
        }
        let _ = m.status(1, reconnecting(OFFLINE_AFTER_FAILED_TRIES + 1));
        assert!(
            m.state().shows_offline,
            "three failed tries confirm offline"
        );
    }

    #[test]
    fn only_identity_and_sign_in_outcomes_show_inside_the_window() {
        // An identity change.
        let mut m = Machine::<FakeCore>::new();
        let fx = m.launch(None);
        assert!(grace_window(&fx).is_some());
        let changed = FakeCore {
            mismatch: true,
            ..FakeCore::default()
        };
        let _ = m.status(1, failed("Another server answers"));
        let _ = m.attached(1, changed, "http://agent/".into(), Some("a".into()));
        assert!(matches!(
            m.state().phase,
            FfiSessionPhase::Failed { message, .. } if message == IDENTITY_CHANGED
        ));
        assert!(m.state().shows_offline, "identity change");

        // A rejected sign-in.
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(None);
        let _ = m.status(1, failed(AUTH));
        let _ = m.attached(1, rejected(), "http://agent/".into(), Some("a".into()));
        assert!(m.state().shows_offline, "auth rejected");

        // A rejection after the connection was handed over.
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(None);
        let _ = m.attached(1, rejected(), "http://agent/".into(), Some("a".into()));
        let _ = m.status(1, failed(AUTH));
        assert!(m.state().shows_offline, "auth rejected after the handover");

        // A definitive start error, such as a machine Orbit doesn't list.
        let mut m = Machine::<FakeCore>::new();
        let _ = m.restore(Some(saved("http://inst/", Some("inst-7"), Some("inst-7"))));
        let _ = m.start_failed(
            1,
            "Orbit doesn't list the environment of that thread.".into(),
            None,
        );
        assert!(
            !m.state().shows_offline,
            "not listed yet may be discovery catching up at launch: wait for the window"
        );
    }

    #[test]
    fn a_stale_end_grace_does_nothing() {
        let mut m = Machine::<FakeCore>::new();
        let (first, _) = grace_window(&m.launch(None)).expect("window");
        let _ = m.attached(1, FakeCore::default(), "http://agent/".into(), None);
        for attempt in 1..=OFFLINE_AFTER_FAILED_TRIES {
            let _ = m.status(1, reconnecting(attempt));
        }
        let (second, _) = grace_window(&m.foreground()).expect("window");
        assert_ne!(first, second);
        let revision = m.state().revision;
        assert!(m.end_grace(first).is_empty(), "the older window's timer");
        assert!(m.end_grace(second + 100).is_empty(), "an unknown id");
        assert_eq!(m.state().revision, revision, "nothing changed");
        for attempt in 1..=OFFLINE_AFTER_FAILED_TRIES {
            let _ = m.status(1, reconnecting(attempt));
        }
        assert!(!m.state().shows_offline, "the current window still holds");
        let _ = m.end_grace(second);
        assert!(m.state().shows_offline);
        let revision = m.state().revision;
        let _ = m.end_grace(second);
        assert_eq!(m.state().revision, revision, "a window ends once");
    }

    #[test]
    fn suspending_inside_a_window_waits_for_the_window() {
        let mut m = Machine::<FakeCore>::new();
        let (window, _) = grace_window(&m.launch(None)).expect("window");
        let fx = m.suspend();
        assert!(grace_window(&fx).is_none(), "suspend opens no window");
        assert!(matches!(m.state().phase, FfiSessionPhase::Suspended));
        assert!(
            !m.state().shows_offline,
            "discovery may find nothing while the app starts"
        );
        let _ = m.end_grace(window);
        assert!(
            m.state().shows_offline,
            "still suspended once the window ends"
        );
    }

    /// The `(id, delay)` of the start retry in `fx`, if it holds one.
    fn retry_start(fx: &[Effect<FakeCore>]) -> Option<(u64, Duration)> {
        fx.iter().find_map(|e| match e {
            Effect::RetryStart { id, after } => Some((*id, *after)),
            _ => None,
        })
    }

    #[test]
    fn a_cold_launch_whose_discovery_fails_twice_then_connects_never_shows_offline() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(None);
        let mut id = 1;
        for expected in [500, 1000] {
            let fx = m.start_failed_transient(id, "Can't reach the Orbit Gateway.".into(), None);
            let (next, after) = retry_start(&fx).expect("a transient failure schedules a retry");
            assert_eq!(after, Duration::from_millis(expected));
            assert!(!m.state().shows_offline, "waiting to retry is connecting");
            assert!(
                matches!(m.state().phase, FfiSessionPhase::Connecting { .. }),
                "{:?}",
                m.state().phase
            );
            assert_eq!(m.state().connection_id, next);
            assert_eq!(
                starts(&m.restart(next)),
                vec![(next, FfiSessionTarget::PrimaryAgent)],
                "the timer starts the attempt again"
            );
            assert!(!m.state().shows_offline);
            id = next;
        }
        let _ = m.attached(id, FakeCore::default(), "http://agent/".into(), None);
        let _ = m.status(id, FfiConnectionStatus::Connected);
        assert!(!m.state().shows_offline);
        assert!(m.state().has_connected);
    }

    #[test]
    fn three_start_failures_in_a_row_are_retried_and_the_fourth_shows_offline() {
        let mut m = Machine::<FakeCore>::new();
        let (window, _) = grace_window(&m.launch(None)).expect("window");
        let mut id = 1;
        let mut delays = Vec::new();
        for _ in 0..START_RETRIES {
            let fx = m.start_failed_transient(id, "Can't reach the Orbit Gateway.".into(), None);
            let (next, after) = retry_start(&fx).expect("retry");
            delays.push(after);
            assert!(!m.state().shows_offline);
            id = next;
        }
        assert_eq!(
            delays,
            [500, 1000, 2000].map(Duration::from_millis),
            "the pause doubles"
        );
        let fx = m.start_failed_transient(id, "Can't reach the Orbit Gateway.".into(), None);
        assert!(retry_start(&fx).is_none(), "the tries are used up");
        // The launch window is still open; a later test covers what it hides.
        let _ = m.end_grace(window);
        assert!(m.state().shows_offline);
        assert!(matches!(
            m.state().phase,
            FfiSessionPhase::Failed {
                retry: FfiSessionTarget::PrimaryAgent,
                ..
            }
        ));
        // Try again starts over with a full set of retries.
        assert_eq!(
            starts(&m.retry()),
            vec![(id + 1, FfiSessionTarget::PrimaryAgent)]
        );
        let fx = m.start_failed_transient(id + 1, "Can't reach the Orbit Gateway.".into(), None);
        assert_eq!(
            retry_start(&fx).map(|(_, after)| after),
            Some(START_RETRY_DELAY)
        );
        assert!(!m.state().shows_offline);
    }

    #[test]
    fn a_definitive_failure_shows_at_once_without_retries() {
        // An identity change after the handover, before any connection.
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_environment("inst-7".to_owned());
        let changed = FakeCore {
            mismatch: true,
            ..FakeCore::default()
        };
        let _ = m.status(1, failed("Another server answers"));
        let fx = m.attached(
            1,
            changed,
            "http://inst/".to_owned(),
            Some("inst-7".to_owned()),
        );
        assert!(retry_start(&fx).is_none());
        assert!(m.state().shows_offline);
        assert!(matches!(
            m.state().phase,
            FfiSessionPhase::Failed { message, .. } if message == IDENTITY_CHANGED
        ));

        // A rejected sign-in.
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_primary_agent();
        let _ = m.status(1, failed(AUTH));
        let fx = m.attached(1, rejected(), "http://agent/".into(), Some("a".into()));
        assert!(retry_start(&fx).is_none());
        assert!(m.state().shows_offline);

        // A definitive start error (the executor calls `start_failed`).
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_primary_agent();
        let fx = m.start_failed(1, "Orbit couldn't pair this iPhone.".into(), None);
        assert!(fx.is_empty());
        assert!(m.state().shows_offline);
    }

    #[test]
    fn a_first_connection_failure_that_is_not_a_rejection_is_retried() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_primary_agent();
        let _ = m.status(1, failed("The server closed the pairing."));
        let fx = m.attached(
            1,
            FakeCore::default(),
            "http://agent/".into(),
            Some("a".into()),
        );
        let (next, after) = retry_start(&fx).expect("retry");
        assert_eq!(after, START_RETRY_DELAY);
        assert!(fx.iter().any(|e| matches!(e, Effect::Disconnect(_))));
        assert!(!m.state().shows_offline);
        assert_eq!(m.state().connection_id, next);
        assert!(matches!(
            m.state().phase,
            FfiSessionPhase::Connecting { .. }
        ));

        // A connection that worked once and then ended for good is not a start failure.
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_primary_agent();
        let _ = m.attached(
            1,
            FakeCore::default(),
            "http://agent/".into(),
            Some("a".into()),
        );
        let _ = m.status(1, FfiConnectionStatus::Connected);
        let fx = m.status(1, failed("Lost connection"));
        assert!(retry_start(&fx).is_none());
        assert!(m.state().shows_offline);
    }

    #[test]
    fn a_retry_timer_for_a_replaced_or_cancelled_attempt_does_nothing() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(None);
        let fx = m.start_failed_transient(1, "Can't reach the Orbit Gateway.".into(), None);
        let (pending, _) = retry_start(&fx).expect("retry");

        // The user signs out while the timer runs.
        let _ = m.sign_out();
        let revision = m.state().revision;
        assert!(m.restart(pending).is_empty(), "cancelled");
        assert!(!m.is_current(pending));
        assert_eq!(m.state().revision, revision);

        // A foreground starts a new attempt while an older timer is pending.
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(None);
        let fx = m.start_failed_transient(1, "Can't reach the Orbit Gateway.".into(), None);
        let (pending, _) = retry_start(&fx).expect("retry");
        let _ = m.connect_environment("inst-7".into());
        assert!(m.restart(pending).is_empty(), "replaced");
        assert!(matches!(
            m.state().phase,
            FfiSessionPhase::Connecting {
                target: FfiSessionTarget::Environment { .. }
            }
        ));

        // A late failure of a start the retry replaced is dropped too.
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(None);
        let fx = m.start_failed_transient(1, "Can't reach the Orbit Gateway.".into(), None);
        assert!(retry_start(&fx).is_some());
        assert!(
            m.start_failed_transient(1, "late".into(), None).is_empty(),
            "id 1 is no longer current"
        );
    }

    #[test]
    fn a_successful_connect_resets_the_start_retries() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(None);
        let mut id = 1;
        for _ in 0..START_RETRIES {
            let fx = m.start_failed_transient(id, "x".into(), None);
            id = retry_start(&fx).expect("retry").0;
        }
        let _ = m.attached(
            id,
            FakeCore::default(),
            "http://agent/".into(),
            Some("a".into()),
        );
        let _ = m.status(id, FfiConnectionStatus::Connected);
        // A later start failure of the same attempt has the full set of retries again.
        let fx = m.start_failed_transient(id, "x".into(), None);
        assert_eq!(retry_start(&fx).map(|(_, a)| a), Some(START_RETRY_DELAY));
    }

    #[test]
    fn a_saved_primary_discovers_other_registered_nodes_and_refuses_an_unknown_primary() {
        use conn_orbit::gateway::GatewayResponse;
        let gateway = MockGateway::new(|req| {
            let data = match req.path.as_str() {
                "/me" => json!({"id":1,"name":"phone","wireguard_ip":"10.0.0.2"}),
                "/nodes" | "/projects" => json!([]),
                "/instances" => json!([
                    ["primary", "awake"], ["desktop", "awake"], ["sleeping", "asleep"],
                    ["unsaved", "awake"], ["disabled", "awake"], ["expired", "failed"],
                    ["cleanup", "destroying"]
                ].into_iter().enumerate().map(|(index, [id, power])| json!({
                    "id": index + 1, "name": id, "status": if matches!(power, "failed" | "destroying") { power } else { "active" },
                    "power": power, "conn": {"environment_id":id,"url":format!("http://{id}/")},
                })).collect::<Vec<_>>()),
                other => panic!("Unexpected discovery request: {other}"),
            };
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data":data}).to_string(),
            })
        });
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).unwrap(),
            None,
            Arc::new(Recorder::default()),
        );
        let discover = |id: &str| {
            futures::executor::block_on(
                session.linked_nodes(
                    id.to_owned(),
                    [
                        "desktop", "sleeping", "disabled", "expired", "cleanup", "removed",
                    ]
                    .map(|id| saved(&format!("http://{id}/"), Some(id), Some(id)))
                    .to_vec(),
                    vec!["disabled".into()],
                    vec!["desktop".into(), "sleeping".into()],
                    vec![],
                ),
            )
        };
        let targets = discover("primary").unwrap().targets;
        assert_eq!(
            targets
                .iter()
                .map(|t| (t.server_id.as_str(), t.is_awake))
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([("desktop", true), ("sleeping", false)])
        );
        assert!(discover("other").is_err());
    }

    #[test]
    fn discovery_auto_connects_granted_host_nodes_and_connects_instances_only_on_demand() {
        use conn_orbit::gateway::GatewayResponse;
        let gateway = MockGateway::new(|request| {
            let data = match request.path.as_str() {
                "/me" => json!({"name": "polar", "profile": null}),
                "/nodes" => json!([
                    {
                        "name": "agent",
                        "host": "10.44.0.17",
                        "wireguard_ip": "10.44.0.17",
                        "online": false,
                        "roles": [],
                        "conn": {
                            "environment_id": "env-agent",
                            "label": "agent",
                            "url": "http://10.44.0.17:3773",
                            "is_primary_agent": true
                        }
                    },
                    {
                        "name": "nick",
                        "host": "10.44.0.6",
                        "wireguard_ip": "10.44.0.6",
                        "online": false,
                        "roles": [],
                        "conn": {
                            "environment_id": "env-nick",
                            "label": "nick",
                            "url": "http://10.44.0.6:3773",
                            "is_primary_agent": false
                        }
                    },
                    {
                        "name": "mini",
                        "host": "10.44.0.9",
                        "wireguard_ip": "10.44.0.9",
                        "online": false,
                        "roles": [],
                        "conn": {
                            "environment_id": "env-mini",
                            "label": "mini",
                            "url": "http://10.44.0.9:3773",
                            "is_primary_agent": false
                        }
                    },
                    {
                        "name": "vpn",
                        "host": "10.44.0.1",
                        "wireguard_ip": "10.44.0.1",
                        "online": true,
                        "roles": [{"role": "vpn", "status": "active"}],
                        "conn": null
                    }
                ]),
                "/instances" => json!([
                    {
                        "id": 10,
                        "project_id": 1,
                        "project": "orbit",
                        "node": "beast",
                        "name": "default",
                        "status": "active",
                        "power": "awake",
                        "conn": {
                            "environment_id": "env-inst-idle",
                            "url": "http://10.44.0.7:3800"
                        }
                    },
                    {
                        "id": 11,
                        "project_id": 1,
                        "project": "orbit",
                        "node": "beast",
                        "name": "subagent-task",
                        "status": "active",
                        "power": "awake",
                        "conn": {
                            "environment_id": "env-inst-active",
                            "url": "http://10.44.0.7:3801"
                        }
                    }
                ]),
                "/projects" => json!([{"id": 1, "name": "Orbit"}]),
                other => panic!("unexpected path: {other}"),
            };
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data": data}).to_string(),
            })
        });
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).unwrap(),
            None,
            Arc::new(Recorder::default()),
        );
        // Offline hosts stay listed for explicit selection, without automatic dials.
        let idle = futures::executor::block_on(session.linked_nodes(
            "env-agent".into(),
            vec![],
            vec![],
            vec![],
            vec![],
        ))
        .unwrap();
        assert!(idle.targets.iter().all(|target| !target.is_awake));
        let ids: std::collections::BTreeSet<_> = idle
            .targets
            .iter()
            .map(|t| (t.server_id.as_str(), t.is_node))
            .collect();
        assert_eq!(
            ids,
            std::collections::BTreeSet::from([("env-mini", true), ("env-nick", true)])
        );

        // Even with a previously saved Instance credential, idle Instances stay unconnected without demand.
        let saved_idle = saved(
            "http://10.44.0.7:3800",
            Some("env-inst-idle"),
            Some("env-inst-idle"),
        );
        let still_idle = futures::executor::block_on(session.linked_nodes(
            "env-agent".into(),
            vec![saved_idle],
            vec![],
            vec![],
            vec![],
        ))
        .unwrap();
        assert_eq!(
            still_idle
                .targets
                .iter()
                .map(|t| t.server_id.as_str())
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["env-mini", "env-nick"])
        );

        // Once a host orchestrator delegates a live subagent into `env-inst-active`, demand connects it immediately.
        let active = futures::executor::block_on(session.linked_nodes(
            "env-agent".into(),
            vec![],
            vec![],
            vec!["env-inst-active".into()],
            vec![],
        ))
        .unwrap();
        assert_eq!(
            active
                .targets
                .iter()
                .map(|t| (t.server_id.as_str(), t.is_node))
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from([
                ("env-inst-active", false),
                ("env-mini", true),
                ("env-nick", true),
            ])
        );
    }

    /// The machine chip lists every Conn Server Node by server ID, the connected primary too,
    /// and never an Instance. A disabled Node is still a choice (the app shows it turned off), a
    /// Node without a saved session is too, and the primary agent comes from the same fleet read.
    #[test]
    fn draft_picker_machine_choices_list_every_node_and_the_primary_agent() {
        use conn_orbit::gateway::GatewayResponse;
        use std::sync::atomic::{AtomicBool, Ordering};
        let agent_marked = Arc::new(AtomicBool::new(true));
        let marked = agent_marked.clone();
        let gateway = MockGateway::new(move |request| {
            let node = |name: &str, primary: bool| {
                json!({
                    "name": name, "host": "10.44.0.17", "wireguard_ip": "10.44.0.17",
                    "online": true, "roles": [],
                    "conn": {"environment_id": format!("env-{name}"), "label": name,
                             "url": format!("http://{name}.test:3773"), "is_primary_agent": primary}
                })
            };
            let data = match request.path.as_str() {
                "/me" => json!({"name": "phone", "profile": null}),
                "/nodes" => json!([
                    node("primary", false),
                    node("agent", marked.load(Ordering::SeqCst)),
                    node("unlinked", false),
                    {"name": "vpn", "host": "10.44.0.1", "wireguard_ip": "10.44.0.1",
                     "online": true, "roles": [], "conn": null}
                ]),
                "/instances" => json!([{
                    "id": 10, "project_id": 1, "project": "orbit", "node": "agent",
                    "name": "default", "status": "active", "power": "awake",
                    "conn": {"environment_id": "env-instance", "url": "http://instance.test:3800"}
                }]),
                "/projects" => json!([{"id": 1, "name": "Orbit"}]),
                other => panic!("unexpected path: {other}"),
            };
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data": data}).to_string(),
            })
        });
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).unwrap(),
            None,
            Arc::new(Recorder::default()),
        );
        let discover = || {
            futures::executor::block_on(session.linked_nodes(
                "env-primary".into(),
                vec![saved(
                    "http://agent.test:3773",
                    Some("env-agent"),
                    Some("env-agent"),
                )],
                vec!["env-unlinked".into()],
                vec![],
                vec![],
            ))
            .expect("discovery")
        };
        let discovery = discover();
        let choices: Vec<_> = discovery
            .nodes
            .iter()
            .map(|choice| {
                (
                    choice.node.server_id.as_str(),
                    choice.node.is_node,
                    choice.usable,
                )
            })
            .collect();
        assert_eq!(
            choices,
            [
                ("env-agent", true, true),
                ("env-primary", true, true),
                ("env-unlinked", true, true),
            ],
            "every Conn Server Node, self included, no Instance and no Node without a server"
        );
        assert_eq!(discovery.primary_agent_id.as_deref(), Some("env-agent"));
        assert!(discovery.inventory_complete);
        // Linked discovery is unchanged: the disabled Node is a choice but not a link.
        assert_eq!(
            discovery
                .targets
                .iter()
                .map(|t| t.server_id.as_str())
                .collect::<Vec<_>>(),
            ["env-agent"]
        );

        // Without an agent entry point the app keeps today's primary connection.
        agent_marked.store(false, Ordering::SeqCst);
        let unmarked = discover();
        assert_eq!(unmarked.nodes.len(), 3);
        assert_eq!(unmarked.primary_agent_id, None);
    }

    /// A Project or Instance registry outage (a 503, a timeout) leaves the Node answer standing:
    /// the machine choices and the primary agent come from it, and with no linked plan nothing
    /// missing from the inventory reads as removed.
    #[test]
    fn draft_picker_machine_choices_survive_a_sibling_registry_outage() {
        use conn_orbit::gateway::{GatewayError, GatewayResponse};
        for sibling in ["/projects", "/instances"] {
            for timeout in [false, true] {
                let gateway = MockGateway::new(move |request| {
                    let path = request.path;
                    if path == sibling {
                        return if timeout {
                            Err(GatewayError::Timeout)
                        } else {
                            Ok(GatewayResponse {
                                status: 503,
                                body:
                                    json!({"error": {"code": "http.503", "message": "Unavailable"}})
                                        .to_string(),
                            })
                        };
                    }
                    let data = match path.as_str() {
                        "/me" => json!({"name": "phone", "profile": null}),
                        "/nodes" => json!(["home", "agent"].map(|name| json!({
                            "name": name, "host": "10.44.0.17", "wireguard_ip": "10.44.0.17",
                            "online": true, "roles": [],
                            "conn": {"environment_id": format!("env-{name}"), "label": name,
                                     "url": format!("http://{name}.test:3773"),
                                     "is_primary_agent": name == "agent"}
                        }))),
                        "/instances" | "/projects" => json!([]),
                        other => panic!("unexpected path: {other}"),
                    };
                    Ok(GatewayResponse {
                        status: 200,
                        body: json!({"data": data}).to_string(),
                    })
                });
                let session = ConnSession::with_orbit(
                    OrbitCore::with_transport(gateway).unwrap(),
                    None,
                    Arc::new(Recorder::default()),
                );
                let mut instance = saved(
                    "http://instance.test:3800",
                    Some("env-inst"),
                    Some("env-inst"),
                );
                instance.orbit_instance_id = Some(7);
                let discovery = futures::executor::block_on(session.linked_nodes(
                    "env-home".into(),
                    vec![instance],
                    vec![],
                    vec![],
                    vec![],
                ))
                .unwrap_or_else(|error| panic!("{sibling} timeout={timeout}: {error:?}"));
                assert_eq!(
                    discovery
                        .nodes
                        .iter()
                        .map(|c| c.node.server_id.as_str())
                        .collect::<Vec<_>>(),
                    ["env-agent", "env-home"]
                );
                assert_eq!(discovery.primary_agent_id.as_deref(), Some("env-agent"));
                assert!(!discovery.inventory_complete);
                assert!(discovery.targets.is_empty());
                assert!(
                    discovery.gone_server_ids.is_empty(),
                    "no Instance reads as destroyed"
                );
                assert!(discovery.unresolved_server_ids.is_empty());
            }
        }
    }

    #[test]
    fn discovery_forgets_destroyed_instance_sessions_and_preserves_a_saved_node() {
        use conn_orbit::gateway::GatewayResponse;
        let gateway = MockGateway::new(|request| {
            let data = match request.path.as_str() {
                "/me" => json!({"name":"phone","profile":null}),
                "/nodes" | "/projects" => json!([]),
                "/instances" => json!([
                    {"id": 6, "name":"current", "status":"active","power":"awake",
                     "conn":{"environment_id":"primary","url":"http://10.44.0.5:3800"}},
                    {"id": 8, "name":"retiring", "status":"destroying","power":"awake",
                     "conn":{"environment_id":"retiring","url":"http://10.44.0.5:3808"}}
                ]),
                other => panic!("unexpected discovery path: {other}"),
            };
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data":data}).to_string(),
            })
        });
        let orbit = OrbitCore::with_transport(gateway).unwrap();
        let primary = ConnSession::with_orbit(orbit.clone(), None, Arc::new(Recorder::default()));
        let mut tagged = saved(
            "http://10.44.0.5:4900",
            Some("gone-tagged"),
            Some("gone-tagged"),
        );
        tagged.orbit_instance_id = Some(7);
        let old = saved(
            "http://10.44.0.5:3801",
            Some("gone-legacy"),
            Some("gone-legacy"),
        );
        let node = saved("http://10.44.0.5:3773", Some("node"), Some("node"));
        let retiring = saved("http://10.44.0.5:3808", Some("retiring"), Some("retiring"));
        let discovery = futures::executor::block_on(primary.linked_nodes(
            "primary".to_owned(),
            vec![tagged.clone(), old.clone(), node.clone(), retiring],
            vec![],
            vec![],
            vec![],
        ))
        .unwrap();
        assert_eq!(discovery.gone_server_ids, ["gone-legacy", "gone-tagged"]);
        assert_eq!(discovery.unresolved_server_ids, ["node", "retiring"]);

        // Swift forgets only the gone scopes and signs their ConnSessions out, which clears
        // their persisted bearer through SessionListener::on_save.
        for saved in [tagged, old, node] {
            let listener = Arc::new(Recorder::default());
            let session = ConnSession::with_orbit(orbit.clone(), None, listener.clone());
            let id = saved.orbit_server_id.clone().unwrap();
            session.step(|machine| {
                machine.saved = Some(saved);
                Vec::new()
            });
            let gone = discovery.gone_server_ids.contains(&id);
            if gone {
                session.sign_out();
            }
            assert_eq!(session.machine.lock().unwrap().saved.is_none(), gone);
            assert_eq!(listener.saves.lock().unwrap().last(), gone.then_some(&None));
        }
    }

    #[test]
    fn duplicate_registrations_create_only_the_scope_named_by_the_descriptor() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (url, saw_bearer) = runtime.block_on(server_named("current"));
        let gateway = MockGateway::new(move |req| {
            let data = match req.path.as_str() {
                "/me" => json!({"id":1,"name":"phone","wireguard_ip":"10.0.0.2"}),
                "/nodes" | "/projects" => json!([]),
                "/instances" => {
                    json!(
                        ["primary", "stale", "current", "ambiguous-a", "ambiguous-b"]
                            .into_iter()
                            .enumerate()
                            .map(|(index, id)| {
                                let endpoint = match id {
                                    "primary" => "http://primary/",
                                    "current" => &url,
                                    "stale" => url.trim_end_matches('/'),
                                    _ => "http://127.0.0.1:0/",
                                };
                                json!({"id":index + 1,"name":id,"status":"active","power":"awake",
                            "conn":{"environment_id":id,"url":endpoint}})
                            })
                            .collect::<Vec<_>>()
                    )
                }
                other => panic!("Discovery must not mint pairings: {other}"),
            };
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data":data}).to_string(),
            })
        });
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).unwrap(),
            None,
            Arc::new(Recorder::default()),
        );
        let plan = futures::executor::block_on(
            session.linked_nodes(
                "primary".into(),
                ["stale", "current", "removed", "ambiguous-a", "ambiguous-b"]
                    .map(|id| saved(&format!("http://{id}/"), Some(id), Some(id)))
                    .to_vec(),
                vec![],
                vec![
                    "stale".into(),
                    "current".into(),
                    "ambiguous-a".into(),
                    "ambiguous-b".into(),
                ],
                vec![],
            ),
        )
        .unwrap();
        assert_eq!(
            plan.targets
                .iter()
                .map(|t| t.server_id.as_str())
                .collect::<Vec<_>>(),
            ["current"]
        );
        assert_eq!(plan.unresolved_endpoints, ["http://127.0.0.1:0"]);
        assert_eq!(
            plan.unresolved_server_ids,
            ["removed", "ambiguous-a", "ambiguous-b"]
        );
        assert!(!saw_bearer.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_suspended_environment_stops_its_driver_and_reopens_its_cached_thread_on_wake() {
        let mut machine = Machine::<FakeCore>::new();
        let credential = saved("http://inst/", Some("inst-7"), Some("inst-7"));
        let _ = machine.restore(Some(credential.clone()));
        let _ = machine.attached(
            1,
            FakeCore::default(),
            "http://inst/".into(),
            Some("inst-7".into()),
        );
        let _ = machine.status(1, FfiConnectionStatus::Reconnecting { attempt: 1 });
        assert!(matches!(
            machine.suspend().as_slice(),
            [Effect::Disconnect(_)]
        ));
        assert_eq!(machine.state().environment_id.as_deref(), Some("inst-7"));
        assert_eq!(machine.saved, Some(credential));
        assert_eq!(machine.route_link("inst-7"), FfiLinkRoute::Here);
        assert!(machine.foreground().is_empty());
        assert!(machine.open_thread("cached".into()).is_empty());
        assert!(machine.status(1, failed("late failure")).is_empty());
        assert!(matches!(machine.state().phase, FfiSessionPhase::Suspended));
        assert!(machine.suspend().is_empty());
        assert_eq!(starts(&machine.follow_environment("inst-7".into()))[0].0, 2);
        assert_eq!(
            opens(&machine.attached(
                2,
                FakeCore::default(),
                "http://inst/".into(),
                Some("inst-7".into())
            )),
            ["cached"]
        );
    }

    #[test]
    fn a_linked_environment_restores_its_own_target() {
        let mut m = Machine::<FakeCore>::new();
        assert_eq!(
            starts(&m.restore(Some(saved("http://inst/", Some("inst-7"), Some("inst-7"))))),
            vec![(
                1,
                FfiSessionTarget::Environment {
                    environment_id: "inst-7".to_owned(),
                    from_link: false
                }
            )],
            "a linked environment reconnects to itself, not the primary agent"
        );
    }

    #[test]
    fn a_link_for_b_while_a_connects_and_fails_leaves_a_alone() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(Some(saved("http://agent/", Some("node-a"), Some("node-a"))));
        assert_eq!(
            m.route_link("env-b"),
            FfiLinkRoute::Elsewhere,
            "B opens in its own scope while A is still connecting"
        );
        assert_eq!(
            m.route_link("node-a"),
            FfiLinkRoute::Here,
            "A's own link stays"
        );
        let fx = m.start_failed(1, "Gateway down".to_owned(), None);
        assert!(starts(&fx).is_empty(), "A's failure doesn't turn into B");
        assert!(
            !fx.iter()
                .any(|e| matches!(e, Effect::Save(_) | Effect::WipeCache)),
            "A's bearer and cache are untouched"
        );
        assert!(
            matches!(
                m.state().phase,
                FfiSessionPhase::Failed {
                    retry: FfiSessionTarget::PrimaryAgent,
                    ..
                }
            ),
            "A fails as itself"
        );

        // B's scope has its own session.
        let mut b = Machine::<FakeCore>::new();
        assert_eq!(
            starts(&b.connect_environment("env-b".to_owned())),
            vec![(
                1,
                FfiSessionTarget::Environment {
                    environment_id: "env-b".to_owned(),
                    from_link: true
                }
            )],
            "B connects in its own scope"
        );
        assert_eq!(
            b.route_link("env-b"),
            FfiLinkRoute::Here,
            "and keeps B's links"
        );
    }

    #[test]
    fn links_still_open_for_a_legacy_session_without_an_environment_id() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.launch(Some(saved("http://agent/", Some("node-a"), None)));
        assert_eq!(
            m.route_link("node-a"),
            FfiLinkRoute::Here,
            "an Orbit session is known by its server id"
        );
        let mut legacy = Machine::<FakeCore>::new();
        let _ = legacy.launch(Some(saved("http://mac:3773/", None, Some("env-x"))));
        assert_eq!(
            legacy.route_link("env-x"),
            FfiLinkRoute::Elsewhere,
            "a discarded legacy manual session claims no links"
        );
    }

    #[test]
    fn closing_the_visible_thread_leaves_nothing_subscribed() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_environment("inst-7".to_owned());
        let _ = m.attached(
            1,
            rejected(),
            "http://inst/".to_owned(),
            Some("inst-7".to_owned()),
        );
        assert_eq!(
            opens(&m.open_thread("t1".to_owned())),
            vec!["t1"],
            "t1 opens"
        );
        let fx = m.open_thread("t2".to_owned());
        assert_eq!(
            closes(&fx),
            vec!["t1"],
            "a second link's thread replaces the first"
        );
        assert_eq!(opens(&fx), vec!["t2"], "and is subscribed");
        assert_eq!(
            closes(&m.close_thread("t2".to_owned())),
            vec!["t2"],
            "closing unsubscribes it"
        );

        // A later connection subscribes nothing.
        let _ = m.status(1, failed("lost"));
        let _ = m.retry();
        let fx = m.attached(
            2,
            rejected(),
            "http://inst/".to_owned(),
            Some("inst-7".to_owned()),
        );
        assert!(opens(&fx).is_empty(), "no thread is left subscribed");
    }

    #[test]
    fn a_link_to_a_sleeping_environment_subscribes_its_thread_once_connected() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_environment("inst-7".to_owned());
        assert!(
            opens(&m.open_thread("thread-1".to_owned())).is_empty(),
            "nothing to subscribe while the Instance wakes"
        );
        let fx = m.attached(
            1,
            rejected(),
            "http://inst/".to_owned(),
            Some("inst-7".to_owned()),
        );
        assert_eq!(
            opens(&fx),
            vec!["thread-1"],
            "subscribed as soon as it connects"
        );
    }

    #[test]
    fn a_bearer_revoked_after_success_re_pairs_exactly_once() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_primary_agent();
        let _ = m.attached(
            1,
            rejected(),
            "http://agent/".to_owned(),
            Some("node-agent".to_owned()),
        );
        let _ = m.status(1, FfiConnectionStatus::Connected);

        // The bearer is revoked: the reconnect handshake gets 401.
        let fx = m.status(1, failed(AUTH));
        assert!(
            fx.iter().any(|e| matches!(e, Effect::Save(None))),
            "the dead bearer is forgotten"
        );
        assert!(
            fx.iter().any(|e| matches!(
                e,
                Effect::Start {
                    id: 2,
                    saved: None,
                    ..
                }
            )),
            "it pairs again through Orbit without the dead bearer"
        );

        // The fresh pairing is rejected too, before it ever connects: no second re-pair.
        let _ = m.attached(
            2,
            rejected(),
            "http://agent/".to_owned(),
            Some("node-agent".to_owned()),
        );
        assert!(
            starts(&m.status(2, failed(AUTH))).is_empty(),
            "no mint-then-reject loop"
        );
        assert!(
            matches!(m.state().phase, FfiSessionPhase::Failed { .. }),
            "it ends as failed, with Try again"
        );
    }

    #[derive(Default)]
    struct Recorder {
        states: Mutex<Vec<FfiSessionState>>,
        shell_connection: Mutex<u64>,
        threads: Option<std::sync::mpsc::Sender<FfiThreadSnapshot>>,
        deleted: Mutex<Vec<(u64, String)>>,
        saves: Mutex<Vec<Option<FfiSavedSession>>>,
        notify: Condvar,
    }

    impl Recorder {
        fn wait_for(&self, pred: impl Fn(&FfiSessionState) -> bool) -> bool {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut guard = self.states.lock().expect("states");
            loop {
                if guard.iter().any(&pred) {
                    return true;
                }
                let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                    return false;
                };
                guard = self.notify.wait_timeout(guard, rem).expect("wait").0;
            }
        }
    }

    impl SessionListener for Recorder {
        fn on_state(&self, state: FfiSessionState) {
            self.states.lock().expect("states").push(state);
            self.notify.notify_all();
        }
        fn on_save(&self, session: Option<FfiSavedSession>) {
            self.saves.lock().expect("saves").push(session);
        }
        fn on_shell_changed(&self, id: u64) {
            *self.shell_connection.lock().unwrap() = id;
            self.notify.notify_all();
        }
        fn on_thread(&self, _: u64, snapshot: FfiThreadSnapshot) {
            if let Some(tx) = &self.threads
                && snapshot.synchronized
                && !snapshot.entries.is_empty()
            {
                let _ = tx.send(snapshot);
            }
        }
        fn on_error(&self, _message: String) {}
        fn on_providers_changed(&self) {}
        fn on_thread_deleted(&self, connection_id: u64, thread_id: String) {
            self.deleted
                .lock()
                .expect("deleted")
                .push((connection_id, thread_id));
        }
    }

    #[test]
    #[ignore = "requires an authorized Orbit gateway and CONN_TEST_DESKTOP_ENV"]
    fn live_saved_primary_and_distinct_desktop_shell() {
        let desktop_id = std::env::var("CONN_TEST_DESKTOP_ENV").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let start = |scope: &str| {
            let recorder = Arc::new(Recorder::default());
            let session = ConnSession::new(
                None,
                Some(tmp.path().join(scope).display().to_string()),
                recorder.clone(),
            )
            .unwrap();
            (session, recorder)
        };
        fn read(
            session: &ConnSession,
            rec: &Recorder,
            more_than: Option<usize>,
        ) -> FfiShellSnapshot {
            assert!(rec.wait_for(|state| matches!(state.phase, FfiSessionPhase::Live { .. })));
            let (id, result) = rec
                .notify
                .wait_timeout_while(
                    rec.shell_connection.lock().unwrap(),
                    Duration::from_secs(90),
                    |id| {
                        session
                            .published_shell(*id)
                            .is_none_or(|s| more_than.is_some_and(|n| s.threads.len() <= n))
                    },
                )
                .unwrap();
            assert!(!result.timed_out(), "expected published shell");
            session.published_shell(*id).unwrap()
        }
        let (primary, events) = start("primary");
        primary.launch(None);
        let shell = read(&primary, &events, None);
        let credential = events
            .saves
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .last()
            .cloned()
            .expect("primary credential");
        let primary_id = credential.environment_id.clone().unwrap();
        assert_ne!(primary_id, desktop_id);
        eprintln!(
            "primary {primary_id}: {} projects, {} loaded threads",
            shell.projects.len(),
            shell.threads.len()
        );
        drop(primary);
        let (restored, events) = start("primary");
        restored.launch(Some(credential.clone()));
        read(&restored, &events, None);
        let targets = futures::executor::block_on(restored.linked_nodes(
            primary_id,
            vec![],
            vec![],
            vec![],
            vec![],
        ))
        .unwrap();
        assert!(targets.targets.iter().any(|t| t.server_id == desktop_id));
        assert!(targets.unresolved_endpoints.is_empty());
        eprintln!(
            "discovered {} distinct linked servers",
            targets.targets.len()
        );
        let (desktop, child) = start("desktop");
        desktop.follow_environment(desktop_id.clone(), None);
        let shell = read(&desktop, &child, None);
        let child_credential = child
            .saves
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .last()
            .cloned()
            .unwrap();
        assert!(child_credential.bearer != credential.bearer);
        assert_eq!(
            child_credential.environment_id.as_deref(),
            Some(desktop_id.as_str())
        );
        let active = shell.threads.iter().filter(|t| !t.settled).count();
        assert!(active > 0);
        eprintln!(
            "desktop {desktop_id}: {} projects, {active} active, {} loaded settled, {} older",
            shell.projects.len(),
            shell.threads.iter().filter(|t| t.settled).count(),
            shell.older_settled_count
        );
        if shell.older_settled_count > 0 {
            futures::executor::block_on(desktop.core().unwrap().load_older_settled()).unwrap();
            read(&desktop, &child, Some(shell.threads.len()));
        }
        drop(desktop);
        let (resumed, events) = start("desktop");
        resumed.follow_environment(desktop_id, Some(child_credential));
        assert!(
            read(&resumed, &events, None)
                .threads
                .iter()
                .any(|t| !t.settled)
        );
    }

    #[test]
    fn a_delete_from_a_superseded_attempt_clears_nothing() {
        // The Gateway holds every request until the test ends, so neither attempt finishes.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let gateway = MockGateway::new(move |_| {
            let _ = held.recv();
            Err(conn_orbit::gateway::GatewayError::Network(
                "offline".to_owned(),
            ))
        });
        let recorder = Arc::new(Recorder::default());
        let cache = tempfile::tempdir().expect("cache dir");
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).expect("orbit"),
            Some(cache.path().join("thread-cache")),
            recorder.clone(),
        );
        session.connect_primary_agent();
        let old = session.state().connection_id;
        session.connect_primary_agent();
        let new = session.state().connection_id;
        assert_ne!(old, new, "the second connect is a new attempt");

        let listener_of = |id| AttemptListener {
            instance_id: None,
            session: Arc::downgrade(&session),
            id,
        };
        listener_of(old).on_thread_deleted("thread-1".to_owned());
        assert!(
            recorder.deleted.lock().expect("deleted").is_empty(),
            "a late delete from the old connection clears no draft"
        );
        listener_of(new).on_thread_deleted("thread-1".to_owned());
        assert_eq!(
            *recorder.deleted.lock().expect("deleted"),
            vec![(new, "thread-1".to_owned())],
            "the current connection's delete reaches its store, with its id"
        );
        drop(release);
    }

    #[test]
    fn a_session_whose_server_refuses_ends_failed_not_connecting() {
        let gateway = MockGateway::new(move |req| match req.path.as_str() {
            "/nodes" | "/projects" => Ok(conn_orbit::gateway::GatewayResponse {
                status: 200,
                body: json!({"data":[]}).to_string(),
            }),
            "/instances" => Ok(conn_orbit::gateway::GatewayResponse {
                status: 200,
                body: json!({"data":[{
                    "id":42,"name":"refused","status":"active","power":"awake",
                    "conn":{"environment_id":"env-refused","url":"http://127.0.0.1:9"},
                }]})
                .to_string(),
            }),
            "/environments/env-refused/session" => {
                crate::orbit::tests::gateway_error(403, "node_access.required")
            }
            other => panic!("unexpected route: {other}"),
        });
        let recorder = Arc::new(Recorder::default());
        let cache = tempfile::tempdir().expect("cache dir");
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).expect("orbit"),
            Some(cache.path().join("thread-cache")),
            recorder.clone(),
        );
        assert!(session.connect_agent_link(
            "env-refused".to_owned(),
            FfiAgentLinkDisposition::NotTaskAgent
        ));
        assert!(
            recorder.wait_for(|s| matches!(s.phase, FfiSessionPhase::Failed { .. })),
            "a refused held session ends as failed"
        );
        let last = session.state();
        assert!(
            matches!(
                last.phase,
                FfiSessionPhase::Failed {
                    retry: FfiSessionTarget::Environment { .. },
                    ..
                }
            ),
            "and stays failed, with Try again: {last:?}"
        );
        assert!(session.core().is_none(), "no connection is left behind");
    }

    fn awake_node(gw_url: String) -> Arc<MockGateway> {
        MockGateway::new(move |req| {
            assert_eq!(req.method, conn_orbit::gateway::GatewayMethod::Get);
            let data = match req.path.as_str() {
                "/nodes" | "/projects" => json!([]),
                "/instances" => json!([{
                    "id":42,"name":"new","status":"active","power":"awake",
                    "conn":{"environment_id":"node-new","url":gw_url},
                }]),
                "/environments/node-new/session" => json!({
                    "environment_id":"node-new","url":gw_url,"token_type":"Bearer","access_token":"good","expires_at":null
                }),
                other => panic!("unexpected route: {other}"),
            };
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data":data}).to_string(),
            })
        })
    }

    /// Once the resolver says Live, the only request for these fixtures is the
    /// authorized environment's grant. No registry reads, wakes or retries.
    fn peek_gateway(reply: GatewayResponse) -> Arc<MockGateway> {
        let mut reply = Some(reply);
        MockGateway::new(move |req| {
            assert_eq!(req.method, conn_orbit::gateway::GatewayMethod::Get);
            assert_eq!(req.path, "/environments/node-new/session");
            Ok(reply.take().expect("only one grant request per resolution"))
        })
    }

    #[test]
    fn agent_links_transient_session_streams_the_open_thread_without_a_cache_directory() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let (url, server) = rt.block_on(spawn_mock_conn_server(
            "node-new",
            "good",
            "code",
            "fresh",
            "/srv/workspace",
        ));
        let (tx, rx) = std::sync::mpsc::channel();
        let recorder = Arc::new(Recorder {
            threads: Some(tx),
            ..Recorder::default()
        });
        let gateway = peek_gateway(GatewayResponse {
            status: 200,
            body: json!({"data":{
                "environment_id":"node-new","url":url,"token_type":"Bearer",
                "access_token":"good","expires_at":null
            }})
            .to_string(),
        });
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).expect("orbit"),
            None,
            recorder,
        );
        assert!(session.connect_agent_link("stale".into(), live_disposition("node-new")));
        session.open_thread("thread-impl".into());
        let snapshot = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("live thread snapshot");
        assert_eq!(snapshot.thread_id, "thread-impl");
        session.sign_out();
        server.abort();
    }

    #[test]
    fn agent_links_live_session_denied_has_no_raw_detail_retry_or_station_contact() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let (url, connections) = rt.block_on(station_counter());
        let gateway = peek_gateway(GatewayResponse {
            status: 403,
            body: json!({"error":{
                "code":"node_access.required","message":"synthetic-private-value",
                "details":{"url":url}
            }})
            .to_string(),
        });
        let recorder = Arc::new(Recorder::default());
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).expect("orbit"),
            None,
            recorder.clone(),
        );
        assert!(session.connect_agent_link("stale".into(), live_disposition("node-new")));
        session.open_thread("thread-impl".into());
        let denied = FfiSessionPhase::AgentLinkFailed {
            reason: FfiOrbitConnectFailure::AccessDenied,
        };
        assert!(recorder.wait_for(|state| state.phase == denied));
        session.retry();
        assert_eq!(session.state().phase, denied);
        let states = recorder.states.lock().expect("states");
        assert!(!format!("{states:?}").contains("synthetic-private-value"));
        assert!(
            states
                .iter()
                .all(|s| !matches!(s.phase, FfiSessionPhase::Live { .. }))
        );
        assert!(recorder.saves.lock().expect("saves").is_empty());
        assert!(session.core().is_none());
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn a_new_node_at_the_same_url_starts_with_an_empty_cache() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test tokio rt");
        let (gw_url, server) = rt.block_on(spawn_mock_conn_server(
            "node-new",
            "good",
            "code",
            "fresh",
            "/srv/workspace",
        ));
        let gateway = awake_node(gw_url);
        // The old Node at this URL left its cache behind.
        let cache = tempfile::tempdir().expect("cache dir");
        let dir = cache.path().join("thread-cache");
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(dir.join(IDENTITY_FILE), "node-old").expect("marker");
        std::fs::write(dir.join("shell.json"), "old node's inbox").expect("old shell");

        let recorder = Arc::new(Recorder::default());
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).expect("orbit"),
            Some(dir.clone()),
            recorder.clone(),
        );
        assert!(
            session
                .connect_agent_link("node-new".to_owned(), FfiAgentLinkDisposition::NotTaskAgent)
        );
        assert!(
            recorder.wait_for(|s| s.offline_ready),
            "the new Node's cache opens"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(IDENTITY_FILE))
                .expect("marker")
                .as_str(),
            "node-new",
            "the cache now belongs to the new Node"
        );
        let files = cache_files(&dir).expect("cache generation");
        assert!(
            !files.join("shell.json").exists(),
            "the old Node's inbox is gone"
        );
        assert!(
            files.join("conn-local-v1.sqlite3").is_file(),
            "the new Node's thread database is open"
        );
        if let Some(core) = session.core() {
            core.disconnect();
        }
        server.abort();
    }

    /// Answers its environment descriptor with `env` and anything else with 401; records whether
    /// any request carried an `Authorization` header.
    async fn server_named(env: &'static str) -> (String, Arc<std::sync::atomic::AtomicBool>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let saw_bearer = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&saw_bearer);
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = tcp.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                if head.contains("\r\nauthorization:") {
                    seen.store(true, Ordering::SeqCst);
                }
                let reply = if head.starts_with("get /.well-known/conn/environment") {
                    let body = format!(r#"{{"environmentId":"{env}"}}"#);
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                };
                let _ = tcp.write_all(reply.as_bytes()).await;
            }
        });
        (format!("http://{addr}/"), saw_bearer)
    }

    /// A Station that only counts the connections it receives.
    async fn station_counter() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&accepted);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                drop(tcp);
            }
        });
        (format!("http://{addr}/"), accepted)
    }

    #[test]
    fn a_saved_manual_session_beside_a_hub_session_restores_only_the_hub_session() {
        use std::sync::atomic::Ordering;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test tokio rt");
        let (station_url, station_connections) = rt.block_on(station_counter());
        let (hub_url, hub_server) = rt.block_on(spawn_mock_conn_server(
            "node-hub",
            "held",
            "unused",
            "unused",
            "/srv/workspace",
        ));
        let gateway = MockGateway::new(move |req| {
            let data = match req.path.as_str() {
                "/environments/node-hub/session" => json!({
                    "environment_id":"node-hub","url":hub_url,"token_type":"Bearer",
                    "access_token":"held","expires_at":null
                }),
                path if path.starts_with("/environments/") => {
                    return crate::orbit::tests::gateway_error(404, "conn.environment_not_found");
                }
                _ => json!([]),
            };
            Ok(GatewayResponse {
                status: 200,
                body: json!({"data":data}).to_string(),
            })
        });
        let cache = tempfile::tempdir().expect("cache dir");
        let start = |scope: &str| {
            let recorder = Arc::new(Recorder::default());
            let session = ConnSession::with_orbit(
                OrbitCore::with_transport(gateway.clone()).expect("orbit"),
                Some(cache.path().join(scope)),
                recorder.clone(),
            );
            (session, recorder)
        };
        // Saved before manual pairing was removed: a Station paired by URL, no Orbit server id.
        let manual = saved(&station_url, None, Some("env-station"));

        // A linked scope whose saved session is the manual one restores nothing.
        let (legacy, legacy_events) = start("legacy");
        legacy.restore(Some(manual.clone()));
        assert!(
            matches!(
                legacy.state().phase,
                FfiSessionPhase::Idle { message: None }
            ),
            "the legacy session opens nothing: {:?}",
            legacy.state().phase
        );
        assert!(legacy.core().is_none());

        // The Hub scope restores through the Hub's held session.
        let (hub, hub_events) = start("hub");
        hub.restore(Some(saved(
            "http://stale/",
            Some("node-hub"),
            Some("node-hub"),
        )));
        assert!(
            hub_events.wait_for(|s| s.environment_id.as_deref() == Some("node-hub")
                && matches!(s.phase, FfiSessionPhase::Live { .. })),
            "the Hub session restores"
        );

        // The primary scope's legacy manual session is discarded too: it goes through Orbit.
        let (primary, primary_events) = start("primary");
        primary.launch(Some(manual));
        assert!(
            primary_events.wait_for(|s| matches!(
                &s.phase,
                FfiSessionPhase::Connecting {
                    target: FfiSessionTarget::PrimaryAgent
                }
            )),
            "the primary scope looks for the primary agent"
        );

        assert_eq!(
            station_connections.load(Ordering::SeqCst),
            0,
            "the manual Station received no connection"
        );
        for events in [&legacy_events, &hub_events, &primary_events] {
            assert!(
                events
                    .saves
                    .lock()
                    .expect("saves")
                    .iter()
                    .all(|saved| saved.as_ref().is_none_or(|s| s.orbit_server_id.is_some())),
                "nothing saves the manual session again"
            );
        }
        for session in [&legacy, &hub, &primary] {
            if let Some(core) = session.core() {
                core.disconnect();
            }
        }
        hub_server.abort();
    }

    /// A Gateway that lists no environment and has no held session for any.
    fn gateway_without_environments() -> Arc<MockGateway> {
        MockGateway::new(|req| match req.path.as_str() {
            "/nodes" | "/instances" | "/projects" => Ok(GatewayResponse {
                status: 200,
                body: json!({"data":[]}).to_string(),
            }),
            path if path.starts_with("/environments/") => {
                crate::orbit::tests::gateway_error(404, "conn.environment_not_found")
            }
            other => panic!("unexpected route: {other}"),
        })
    }

    #[test]
    fn a_restored_environment_the_hub_cannot_find_opens_nothing() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test tokio rt");
        let (url, saw_bearer) = rt.block_on(server_named("env-b"));
        let recorder = Arc::new(Recorder::default());
        let cache = tempfile::tempdir().expect("cache dir");
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway_without_environments()).expect("orbit"),
            Some(cache.path().join("thread-cache")),
            recorder.clone(),
        );
        // A saved Orbit session for B, at B's address, with its old bearer.
        session.restore(Some(saved(&url, Some("env-b"), Some("env-b"))));
        assert!(
            recorder.wait_for(|s| matches!(s.phase, FfiSessionPhase::Failed { .. })),
            "a 404 from the Hub ends the restore as failed"
        );
        assert!(
            !saw_bearer.load(std::sync::atomic::Ordering::SeqCst),
            "the saved bearer never reached B"
        );
        assert!(session.core().is_none(), "no connection was opened");
    }

    #[test]
    fn a_linked_environment_missing_from_the_fleet_opens_nothing() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test tokio rt");
        let (url, saw_bearer) = rt.block_on(server_named("env-b"));
        let recorder = Arc::new(Recorder::default());
        let cache = tempfile::tempdir().expect("cache dir");
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway_without_environments()).expect("orbit"),
            Some(cache.path().join("thread-cache")),
            recorder.clone(),
        );
        session.restore(Some(saved(&url, Some("env-b"), Some("env-b"))));
        assert!(recorder.wait_for(|s| matches!(s.phase, FfiSessionPhase::Failed { .. })));
        // Following a link to B, which the Hub no longer lists, keeps the saved bearer home.
        assert!(
            session.connect_agent_link("env-b".to_owned(), FfiAgentLinkDisposition::NotTaskAgent)
        );
        assert!(
            recorder.wait_for(|s| matches!(
                &s.phase,
                FfiSessionPhase::Failed { message, .. } if message.contains("doesn't list")
            )),
            "the link fails because Orbit doesn't list B"
        );
        assert!(
            !saw_bearer.load(std::sync::atomic::Ordering::SeqCst),
            "the saved bearer never reached B"
        );
        assert!(session.core().is_none(), "no connection was opened");
    }

    /// A Gateway whose held-session read for every environment ends with `answer`.
    fn gateway_holding(
        answer: impl Fn() -> Result<GatewayResponse, conn_orbit::GatewayError> + Send + Sync + 'static,
    ) -> Arc<MockGateway> {
        MockGateway::new(move |req| match req.path.as_str() {
            path if path.starts_with("/environments/") => answer(),
            "/nodes" | "/instances" | "/projects" => Ok(GatewayResponse {
                status: 200,
                body: json!({"data":[]}).to_string(),
            }),
            other => panic!("unexpected route: {other}"),
        })
    }

    #[test]
    fn a_restored_environment_reconnects_on_its_saved_bearer_when_the_hub_cannot_confirm() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test tokio rt");
        let (url, server) = rt.block_on(spawn_mock_conn_server(
            "env-b",
            "saved-bearer",
            "unused",
            "unused",
            "/srv/workspace",
        ));
        let cases: Vec<(&str, Arc<MockGateway>)> = vec![
            (
                "Gateway unreachable",
                gateway_holding(|| {
                    Err(conn_orbit::GatewayError::Network(
                        "connection refused".to_owned(),
                    ))
                }),
            ),
            (
                "TLS failure",
                gateway_holding(|| {
                    Err(conn_orbit::GatewayError::Network(
                        "invalid peer certificate: UnknownIssuer".to_owned(),
                    ))
                }),
            ),
            (
                "server error",
                gateway_holding(|| crate::orbit::tests::gateway_error(502, "conn.session_failed")),
            ),
        ];
        for (name, gateway) in cases {
            let recorder = Arc::new(Recorder::default());
            let cache = tempfile::tempdir().expect("cache dir");
            let session = ConnSession::with_orbit(
                OrbitCore::with_transport(gateway).expect("orbit"),
                Some(cache.path().join("thread-cache")),
                recorder.clone(),
            );
            let mut saved = saved(&url, Some("env-b"), Some("env-b"));
            saved.bearer = "saved-bearer".to_owned();
            session.restore(Some(saved));
            assert!(
                recorder.wait_for(|s| s.environment_id.as_deref() == Some("env-b")
                    && matches!(
                        s.phase,
                        FfiSessionPhase::Live {
                            status: FfiConnectionStatus::Connected
                        }
                    )),
                "{name}: the saved session reconnects over WireGuard"
            );
            assert!(
                recorder
                    .states
                    .lock()
                    .expect("states")
                    .iter()
                    .all(|s| !s.shows_offline),
                "{name}: the workspace never showed offline"
            );
            if let Some(core) = session.core() {
                core.disconnect();
            }
        }
        server.abort();
    }

    #[test]
    fn a_hub_that_refuses_is_not_bypassed_by_a_saved_bearer() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test tokio rt");
        let (url, saw_bearer) = rt.block_on(server_named("env-b"));
        for (code, status, expected) in [
            ("node_access.required", 403, "denied"),
            ("peer.identity_unknown", 403, "isn't an Orbit Node"),
        ] {
            let recorder = Arc::new(Recorder::default());
            let cache = tempfile::tempdir().expect("cache dir");
            let session = ConnSession::with_orbit(
                OrbitCore::with_transport(gateway_holding(move || {
                    crate::orbit::tests::gateway_error(status, code)
                }))
                .expect("orbit"),
                Some(cache.path().join("thread-cache")),
                recorder.clone(),
            );
            session.restore(Some(saved(&url, Some("env-b"), Some("env-b"))));
            assert!(
                recorder.wait_for(|s| matches!(
                    &s.phase,
                    FfiSessionPhase::Failed { message, .. } if message.contains(expected)
                )),
                "{code}: the restore fails and says why"
            );
            assert!(session.core().is_none(), "{code}: no connection was opened");
        }
        assert!(
            !saw_bearer.load(std::sync::atomic::Ordering::SeqCst),
            "the saved bearer never reached B"
        );
    }

    /// A live Gateway that denies (401/403/404) but whose body is cut short is still a denial:
    /// the restore fails and the saved bearer never reaches the Station.
    #[test]
    fn a_denial_cut_short_on_the_wire_is_not_bypassed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test tokio rt");
        let (url, saw_bearer) = rt.block_on(server_named("env-b"));
        for head in [
            "HTTP/1.1 401 Unauthorized",
            "HTTP/1.1 403 Forbidden",
            "HTTP/1.1 404 Not Found",
        ] {
            let gateway = rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                let addr = listener.local_addr().expect("addr");
                tokio::spawn(async move {
                    while let Ok((mut tcp, _)) = listener.accept().await {
                        let mut buf = [0u8; 4096];
                        let _ = tcp.read(&mut buf).await;
                        let reply = format!(
                            "{head}\r\nContent-Length: 400\r\nConnection: close\r\n\r\n{{\"error\""
                        );
                        let _ = tcp.write_all(reply.as_bytes()).await;
                        let _ = tcp.shutdown().await;
                    }
                });
                format!("http://{addr}")
            });
            let recorder = Arc::new(Recorder::default());
            let cache = tempfile::tempdir().expect("cache dir");
            let session = ConnSession::with_orbit(
                OrbitCore::new(Some(gateway)).expect("orbit"),
                Some(cache.path().join("thread-cache")),
                recorder.clone(),
            );
            session.restore(Some(saved(&url, Some("env-b"), Some("env-b"))));
            assert!(
                recorder.wait_for(|s| matches!(s.phase, FfiSessionPhase::Failed { .. })),
                "{head}: the restore fails: {:?}",
                session.state().phase
            );
            assert!(session.core().is_none(), "{head}: no connection was opened");
        }
        assert!(
            !saw_bearer.load(std::sync::atomic::Ordering::SeqCst),
            "the saved bearer never reached the Station"
        );
    }

    #[test]
    fn a_hub_failure_says_what_failed_rather_than_unreachable() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("test tokio rt");
        // A saved server that no longer answers as this environment is not used either.
        let (url, saw_bearer) = rt.block_on(server_named("env-other"));
        let recorder = Arc::new(Recorder::default());
        let cache = tempfile::tempdir().expect("cache dir");
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway_holding(|| {
                Err(conn_orbit::GatewayError::Network(
                    "invalid peer certificate: UnknownIssuer".to_owned(),
                ))
            }))
            .expect("orbit"),
            Some(cache.path().join("thread-cache")),
            recorder.clone(),
        );
        session.restore(Some(saved(&url, Some("env-b"), Some("env-b"))));
        assert!(
            recorder.wait_for(|s| matches!(
                &s.phase,
                FfiSessionPhase::Failed { message, detail: Some(detail), .. }
                    if message.contains("certificate") && detail.contains("UnknownIssuer")
            )),
            "the failure names the TLS trouble and keeps its detail: {:?}",
            session.state().phase
        );
        assert!(
            !saw_bearer.load(std::sync::atomic::Ordering::SeqCst),
            "a server answering as another environment never saw the bearer"
        );
        assert!(session.core().is_none());
    }

    #[test]
    fn a_re_pair_after_connecting_keeps_the_workspace_and_the_open_thread() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_primary_agent();
        let _ = m.attached(
            1,
            rejected(),
            "http://agent/".to_owned(),
            Some("node-a".to_owned()),
        );
        let _ = m.status(1, FfiConnectionStatus::Connected);
        let _ = m.open_thread("t1".to_owned());
        assert!(
            m.state().has_connected,
            "the scope has connected this launch"
        );

        // The bearer is revoked: the session re-pairs on its own.
        let fx = m.status(1, failed(AUTH));
        assert_eq!(starts(&fx).len(), 1, "a re-pair starts");
        let state = m.state();
        assert!(
            matches!(state.phase, FfiSessionPhase::Connecting { .. }),
            "connecting again"
        );
        assert!(
            state.has_connected,
            "the workspace stays up: the scope connected before"
        );
        let fx = m.attached(
            2,
            rejected(),
            "http://agent/".to_owned(),
            Some("node-a".to_owned()),
        );
        assert_eq!(
            opens(&fx),
            vec!["t1"],
            "the visible thread is subscribed again"
        );

        // Signing out starts the scope over.
        let _ = m.sign_out();
        assert!(!m.state().has_connected, "the sign-in screen shows again");
    }

    #[test]
    fn a_second_link_to_a_failed_environment_tries_again() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_environment("inst-7".to_owned());
        let _ = m.start_failed(1, "Couldn't reach it.".to_owned(), None);
        let (route, fx) = m.open_link("inst-7");
        assert_eq!(route, FfiLinkRoute::Here, "the link belongs to this scope");
        assert_eq!(
            starts(&fx),
            vec![(2, link())],
            "and starts a new attempt for it"
        );
        let (_, fx) = m.open_link("inst-7");
        assert!(
            starts(&fx).is_empty(),
            "an attempt in progress is left alone"
        );
    }

    #[test]
    fn a_switch_to_another_server_drops_the_old_thread_and_workspace() {
        let mut m = Machine::<FakeCore>::new();
        let _ = m.connect_primary_agent();
        let _ = m.attached(
            1,
            rejected(),
            "http://agent-a/".to_owned(),
            Some("node-a".to_owned()),
        );
        let _ = m.status(1, FfiConnectionStatus::Connected);
        let _ = m.open_thread("t1".to_owned());
        assert!(m.state().has_connected, "A connected");

        // A re-pair resolves to another primary Node.
        let _ = m.status(1, failed(AUTH));
        let fx = m.attached(
            2,
            rejected(),
            "http://agent-b/".to_owned(),
            Some("node-b".to_owned()),
        );
        assert!(opens(&fx).is_empty(), "A's thread is not subscribed on B");
        assert_eq!(m.open_thread, None, "the open thread is cleared");
        let state = m.state();
        assert!(
            !state.has_connected,
            "the connecting screen shows until B connects"
        );
        assert_eq!(state.identity_epoch, 1, "the app sees the switch");

        // The same Node again changes nothing.
        let _ = m.status(2, FfiConnectionStatus::Connected);
        let _ = m.open_thread("t2".to_owned());
        let _ = m.status(2, failed(AUTH));
        let fx = m.attached(
            3,
            rejected(),
            "http://agent-b/".to_owned(),
            Some("node-b".to_owned()),
        );
        assert_eq!(opens(&fx), vec!["t2"], "same server: the thread stays");
        assert!(m.state().has_connected, "and so does the workspace");
    }

    // -- resolved task-agent links (4D-3) ------------------------------------

    use crate::agent_links::{
        FfiAgentLinkHistory, FfiAgentLinkHistoryReason, FfiAgentLinkHistoryState,
        FfiAgentLinkRevocation, FfiAgentLinkRevocationReason, FfiAgentLinkRole, FfiLiveAgentLink,
    };

    fn history_disposition(state: FfiAgentLinkHistoryState) -> FfiAgentLinkDisposition {
        FfiAgentLinkDisposition::History {
            history: FfiAgentLinkHistory {
                task_id: 42,
                reason: FfiAgentLinkHistoryReason::Asleep,
                agent_id: Some(7),
                attempt_id: Some(3),
                conversation: None,
                state,
                detail: None,
                transcript: None,
            },
        }
    }

    fn revoked_disposition() -> FfiAgentLinkDisposition {
        FfiAgentLinkDisposition::Revoked {
            revocation: FfiAgentLinkRevocation {
                task_id: 42,
                reason: FfiAgentLinkRevocationReason::AccessRequired,
                message: "Access to this Instance was revoked.".to_owned(),
            },
        }
    }

    fn live_disposition(environment_id: &str) -> FfiAgentLinkDisposition {
        FfiAgentLinkDisposition::Live {
            link: FfiLiveAgentLink {
                task_id: 42,
                agent_id: Some(7),
                role: Some(FfiAgentLinkRole::Implementer),
                environment_id: environment_id.to_owned(),
                thread_id: "thread-impl".to_owned(),
            },
        }
    }

    /// Every History state and Revoked: the dispositions that must never reach a Station.
    fn held_dispositions() -> Vec<FfiAgentLinkDisposition> {
        vec![
            history_disposition(FfiAgentLinkHistoryState::Available),
            history_disposition(FfiAgentLinkHistoryState::Incomplete),
            history_disposition(FfiAgentLinkHistoryState::Unavailable),
            history_disposition(FfiAgentLinkHistoryState::Archived),
            revoked_disposition(),
        ]
    }

    #[test]
    fn history_and_revoked_links_never_start_a_link_attempt() {
        for disposition in held_dispositions() {
            // A session that already knows the link's environment, and failed its last attempt:
            // an ordinary link would retry it here.
            let mut known = Machine::<FakeCore>::new();
            let _ = known.connect_environment("inst-7".to_owned());
            let _ = known.start_failed(1, "lost".to_owned(), None);
            let (route, fx) = known.follow_agent_link("inst-7", &disposition);
            assert_eq!(route, FfiAgentLinkRoute::Held, "{disposition:?}");
            assert!(fx.is_empty(), "{disposition:?} retries nothing: {fx:?}");

            // A fresh linked scope: nothing starts, so `run_link` never runs.
            let mut scope = Machine::<FakeCore>::new();
            assert!(
                scope.connect_agent_link("inst-7", &disposition).is_empty(),
                "{disposition:?} starts no attempt"
            );
            assert!(
                matches!(scope.state().phase, FfiSessionPhase::Idle { .. }),
                "{disposition:?} leaves the scope idle"
            );
        }
    }

    #[test]
    fn a_live_link_connects_hubs_environment_and_a_bare_link_its_own() {
        let mut scope = Machine::<FakeCore>::new();
        assert_eq!(
            starts(&scope.connect_agent_link("env-stale", &live_disposition("env-hub"))),
            vec![(
                1,
                FfiSessionTarget::Environment {
                    environment_id: "env-hub".to_owned(),
                    from_link: true,
                }
            )],
            "Live connects the environment Hub confirmed, never the link's own"
        );
        assert_eq!(
            scope
                .follow_agent_link("env-hub", &live_disposition("env-hub"))
                .0,
            FfiAgentLinkRoute::Here,
            "and keeps its later links"
        );

        let mut bare = Machine::<FakeCore>::new();
        assert_eq!(
            starts(&bare.connect_agent_link("env-b", &FfiAgentLinkDisposition::NotTaskAgent)),
            vec![(
                1,
                FfiSessionTarget::Environment {
                    environment_id: "env-b".to_owned(),
                    from_link: true,
                }
            )],
            "a bare thread link opens as an ordinary thread link"
        );
        assert_eq!(
            Machine::<FakeCore>::new()
                .follow_agent_link("env-b", &FfiAgentLinkDisposition::NotTaskAgent)
                .0,
            FfiAgentLinkRoute::Elsewhere
        );
    }

    /// A Gateway that records every request and answers none of them: any request at all means
    /// a link reached the fleet, a wake or a Station session.
    fn recording_gateway() -> (Arc<MockGateway>, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let gateway = MockGateway::new(move |req| {
            log.lock()
                .expect("seen")
                .push(format!("{:?} {}", req.method, req.path));
            Err(conn_orbit::gateway::GatewayError::Network(
                "ECONNREFUSED".to_owned(),
            ))
        });
        (gateway, seen)
    }

    #[test]
    fn history_and_revoked_links_send_nothing_through_a_session() {
        let (gateway, seen) = recording_gateway();
        let recorder = Arc::new(Recorder::default());
        let cache = tempfile::tempdir().expect("cache dir");
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).expect("orbit"),
            Some(cache.path().join("thread-cache")),
            recorder.clone(),
        );
        for disposition in held_dispositions() {
            assert_eq!(
                session.follow_agent_link("inst-7".to_owned(), disposition.clone()),
                FfiAgentLinkRoute::Held,
                "{disposition:?}"
            );
            assert!(
                !session.connect_agent_link("inst-7".to_owned(), disposition.clone()),
                "{disposition:?} starts nothing"
            );
        }
        // `run_link` would read the fleet first; give a stray attempt time to show.
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            seen.lock().expect("seen").is_empty(),
            "no fleet read, wake or Station session: {:?}",
            seen.lock().expect("seen")
        );
        assert!(session.core().is_none(), "no connection");
        assert!(
            recorder
                .states
                .lock()
                .expect("states")
                .iter()
                .all(|s| !matches!(s.phase, FfiSessionPhase::Connecting { .. })),
            "the session never started connecting"
        );
    }

    #[test]
    fn a_link_to_an_asleep_instance_never_wakes_it() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let gateway = MockGateway::new(move |req| {
            log.lock()
                .expect("seen")
                .push(format!("{:?} {}", req.method, req.path));
            match req.path.as_str() {
                "/nodes" | "/projects" => Ok(GatewayResponse {
                    status: 200,
                    body: json!({"data":[]}).to_string(),
                }),
                "/instances" => Ok(GatewayResponse {
                    status: 200,
                    body: json!({"data":[{
                        "id":42,"name":"asleep","status":"active","power":"asleep",
                        "conn":{"environment_id":"env-asleep","url":"http://127.0.0.1:9"},
                    }]})
                    .to_string(),
                }),
                other => panic!("a link must not reach {other}"),
            }
        });
        let recorder = Arc::new(Recorder::default());
        let cache = tempfile::tempdir().expect("cache dir");
        let session = ConnSession::with_orbit(
            OrbitCore::with_transport(gateway).expect("orbit"),
            Some(cache.path().join("thread-cache")),
            recorder.clone(),
        );
        assert!(session.connect_agent_link(
            "env-asleep".to_owned(),
            FfiAgentLinkDisposition::NotTaskAgent
        ));
        assert!(
            recorder.wait_for(|s| matches!(
                &s.phase,
                FfiSessionPhase::Failed { message, .. } if message == LINK_ASLEEP
            )),
            "a bare link to an asleep Instance fails without waking it"
        );
        let seen = seen.lock().expect("seen");
        assert!(
            seen.iter()
                .all(|r| r.starts_with("Get ") && !r.contains("/wake") && !r.contains("/session")),
            "passive fleet reads only, no wake or Station session: {seen:?}"
        );
        assert!(session.core().is_none(), "no connection");
    }
}
