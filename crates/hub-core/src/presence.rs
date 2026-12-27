//! Node liveness and node state, as the message bus and the nodes report them.
//!
//! A node is online while the bus says so. The bus waits a moment itself before it counts a node out whose connection ended.
//! When the Hub's own connection to the bus was replaced, the nodes it no longer finds there get [`DISCONNECT_GRACE`] to come
//! back: a bus that restarted loses all of them at once.
//!
//! Transitions between online and offline persist `nodes.offline_since` in SQLite (cleared while
//! online), emit `node.updated`, and run the online-transition hooks.
//!
//! A node tells its whole [`NodeState`] when it connects, when the Hub came back, and on a change. The newest replaces the
//! one before, ordered by `(boot_id, seq)`. The Hub keeps it in memory: one that starts knows a node's state once the node
//! told it. Agent facts (version, runtime version, binary digest, seal key, and install record) come from
//! `NodeState.agent` and are admitted through [`db::admit_presence`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_bus_client::client::{Event, Presence as BusPresence};
use orbit_bus_client::{Client, Error};
use orbit_bus_proto::Id;
use orbit_bus_proto::directory::Generation;
use orbit_proto::{
    InstallOutcome, ask, seal,
    state::{AgentState, KnownRoles, NodeState},
};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::{
    AppState,
    db::{self, SealKeyRecord},
};

/// How long a node may take to come back to the bus after the Hub's own connection was replaced, before it is offline.
pub const DISCONNECT_GRACE: Duration = Duration::from_secs(10);

/// One live connection of a node to the bus.
pub type ConnId = Id;

/// The connection of a node in tests.
#[cfg(any(test, feature = "test-fixtures"))]
const TEST_CONNECTION: ConnId = Id([1; 16]);

/// A node's agent presence, including operator nodes that run no agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The node is registered without an agent.
    Agentless,
    /// The node is connected to the bus (or is inside its [`DISCONNECT_GRACE`] window).
    Online,
    /// The node checked in before but has no live main connection. `since` is when it went offline,
    /// persisted in SQLite across Hub restarts.
    Offline { since: Option<DateTime<Utc>> },
    /// The node never checked in: it has no seal key, no version, and no recorded offline time.
    NotSeen,
}

impl Liveness {
    /// Whether the node is online.
    #[must_use]
    pub const fn is_online(self) -> bool {
        matches!(self, Self::Online)
    }

    /// Whether the node is offline and its last reported state may be outdated since [`Self::since`].
    #[must_use]
    pub const fn is_offline(self) -> bool {
        matches!(self, Self::Offline { .. })
    }

    /// The state reported in the node's `agent` object.
    #[must_use]
    pub const fn state(self) -> &'static str {
        match self {
            Self::Agentless => "agentless",
            Self::Online => "online",
            Self::Offline { .. } => "offline",
            Self::NotSeen => "not_seen",
        }
    }

    /// When the node went offline, when known. `None` in every other state.
    #[must_use]
    pub const fn since(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Offline { since } => since,
            Self::Agentless | Self::Online | Self::NotSeen => None,
        }
    }

    /// The node's `agent` object: `{"state", "since"}`, `since` set only while offline.
    #[must_use]
    pub fn agent_json(self) -> Value {
        json!({"state": self.state(), "since": self.since()})
    }
}

/// Per-node live connection and agent-facts state held by [`Presence`].
#[derive(Debug, Clone, Default)]
struct NodePresence {
    /// Its newest connection to the bus.
    connection: Option<ConnId>,
    /// Bumped on every connection change so a one-shot grace deadline only expires the
    /// disconnect it was armed for.
    conn_gen: u64,
    /// True while there is a `connection` or a [`DISCONNECT_GRACE`] deadline is pending.
    online: bool,
    /// In-memory mirror of `nodes.offline_since` while offline.
    offline_since: Option<DateTime<Utc>>,
    /// Latest connect or `NodeState` put timestamp seen by this Hub.
    last_seen: Option<DateTime<Utc>>,
    /// Agent facts from the newest admitted `NodeState.agent`.
    agent: Option<AgentState>,
}

/// The Hub's live view of node presence (from the bus) and admitted agent facts
/// (from `NodeState.agent`). Every change bumps [`Presence::changes`].
#[derive(Clone)]
pub struct Presence {
    nodes: Arc<RwLock<HashMap<String, NodePresence>>>,
    grace: Arc<Mutex<HashMap<String, tokio::task::AbortHandle>>>,
    changed: Arc<watch::Sender<u64>>,
}

impl Default for Presence {
    fn default() -> Self {
        Self {
            nodes: Arc::default(),
            grace: Arc::default(),
            changed: Arc::new(watch::channel(0).0),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ConnectionChange {
    /// It is the one that is known.
    Same,
    /// The node connected again.
    Replaced,
    CameOnline,
}

#[derive(Default)]
struct Reconciliation {
    came_online: Vec<String>,
    gained: Vec<String>,
    need_grace: Vec<(String, u64)>,
}

impl Presence {
    /// Records the connection `conn` for `node` at `at`, cancelling any pending disconnect
    /// grace deadline. The bus can repeat a connection.
    fn connect(&self, node: &str, conn: ConnId, at: DateTime<Utc>) -> ConnectionChange {
        self.cancel_grace(node);
        let change = {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            let entry = nodes.entry(node.to_owned()).or_default();
            let replaced = entry.connection.replace(conn) != Some(conn);
            entry.conn_gen = entry.conn_gen.wrapping_add(1);
            entry.last_seen = Some(entry.last_seen.map_or(at, |prev| prev.max(at)));
            entry.offline_since = None;
            if !std::mem::replace(&mut entry.online, true) {
                ConnectionChange::CameOnline
            } else if replaced {
                ConnectionChange::Replaced
            } else {
                ConnectionChange::Same
            }
        };
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        change
    }

    /// The bus counted `node` out. While the node is online this returns `Some(conn_gen)`, so the caller arms a deadline;
    /// the node stays online until that expires.
    fn leave(&self, node: &str) -> Option<u64> {
        let mut nodes = self.nodes.write().expect("presence lock poisoned");
        let entry = nodes.get_mut(node)?;
        if !entry.online {
            return None;
        }
        entry.connection = None;
        entry.conn_gen = entry.conn_gen.wrapping_add(1);
        Some(entry.conn_gen)
    }

    /// Expires a pending disconnect grace deadline if `expected_gen` still matches and no main
    /// connection reconnected in the meantime. Returns whether the node transitioned to offline.
    pub(crate) fn expire_grace(&self, node: &str, expected_gen: u64, at: DateTime<Utc>) -> bool {
        let went_offline = {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            let Some(entry) = nodes.get_mut(node) else {
                return false;
            };
            if entry.conn_gen != expected_gen || entry.connection.is_some() || !entry.online {
                return false;
            }
            entry.online = false;
            entry.offline_since = Some(at);
            true
        };
        if went_offline {
            self.grace
                .lock()
                .expect("presence grace lock poisoned")
                .remove(node);
            self.changed.send_modify(|n| *n = n.wrapping_add(1));
        }
        went_offline
    }

    /// Replaces the live connections with everything the bus had at `at`.
    fn reconcile(&self, snapshot: HashMap<String, ConnId>, at: DateTime<Utc>) -> Reconciliation {
        let mut changes = Reconciliation::default();
        {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            for (node, connection) in &snapshot {
                let entry = nodes.entry(node.clone()).or_default();
                if entry.connection.replace(*connection) != Some(*connection) {
                    changes.gained.push(node.clone());
                }
                entry.conn_gen = entry.conn_gen.wrapping_add(1);
                entry.last_seen = Some(entry.last_seen.map_or(at, |prev| prev.max(at)));
                entry.offline_since = None;
                if !std::mem::replace(&mut entry.online, true) {
                    changes.came_online.push(node.clone());
                }
            }
            for (node, entry) in nodes.iter_mut() {
                if entry.online && !snapshot.contains_key(node) {
                    entry.connection = None;
                    entry.conn_gen = entry.conn_gen.wrapping_add(1);
                    changes.need_grace.push((node.clone(), entry.conn_gen));
                }
            }
        }
        for node in snapshot.keys() {
            self.cancel_grace(node);
        }
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        changes
    }

    /// Stores admitted agent facts from a `NodeState.agent` put at `at`. Returns whether an online
    /// node's agent process restarted (`started_at` changed while staying online).
    pub(crate) fn record_agent(&self, node: &str, agent: AgentState, at: DateTime<Utc>) -> bool {
        let restarted = {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            let entry = nodes.entry(node.to_owned()).or_default();
            let restarted = entry.online
                && entry
                    .agent
                    .as_ref()
                    .is_some_and(|prev| prev.started_at != agent.started_at);
            entry.agent = Some(agent);
            entry.last_seen = Some(entry.last_seen.map_or(at, |prev| prev.max(at)));
            restarted
        };
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        restarted
    }

    /// Replaces any pending grace timer handle for `node`, aborting the previous one.
    fn install_grace_handle(&self, node: String, handle: tokio::task::AbortHandle) {
        if let Some(old) = self
            .grace
            .lock()
            .expect("presence grace lock poisoned")
            .insert(node, handle)
        {
            old.abort();
        }
    }

    /// Aborts any pending grace timer for `node`.
    fn cancel_grace(&self, node: &str) {
        if let Some(old) = self
            .grace
            .lock()
            .expect("presence grace lock poisoned")
            .remove(node)
        {
            old.abort();
        }
    }

    /// Forgets the node: it was removed, or got new credentials, so its next `NodeState` is
    /// admitted again.
    pub fn forget(&self, node: &str) {
        self.cancel_grace(node);
        self.nodes
            .write()
            .expect("presence lock poisoned")
            .remove(node);
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// The node's newest admitted agent facts, online or not.
    #[cfg(any(test, feature = "test-fixtures"))]
    #[must_use]
    pub fn newest(&self, node: &str) -> Option<AgentState> {
        self.seen(node).and_then(|s| s.agent)
    }

    /// The node's admitted agent facts, regardless of online state (for admission change detection
    /// and displaying last known state while offline).
    #[must_use]
    pub fn last_agent(&self, node: &str) -> Option<AgentState> {
        self.seen(node).and_then(|s| s.agent)
    }

    /// The agent facts of a node that is currently online.
    #[must_use]
    pub fn online_agent(&self, node: &str) -> Option<AgentState> {
        self.seen(node).filter(|s| s.online).and_then(|s| s.agent)
    }

    /// Latest connect or `NodeState` put timestamp seen by this Hub.
    #[must_use]
    pub fn last_seen(&self, node: &str) -> Option<DateTime<Utc>> {
        self.seen(node).and_then(|s| s.last_seen)
    }

    fn seen(&self, node: &str) -> Option<NodePresence> {
        self.nodes
            .read()
            .expect("presence lock poisoned")
            .get(node)
            .cloned()
    }

    /// Projects liveness from the node's registration, live presence, and persisted `offline_since`.
    ///
    /// `checked_in` is absent for an operator node. For a managed node, it records whether the
    /// agent has ever checked in.
    #[must_use]
    pub fn liveness_with_offline_since(
        &self,
        node: &str,
        checked_in: Option<bool>,
        persisted_offline_since: Option<DateTime<Utc>>,
    ) -> Liveness {
        let Some(checked_in) = checked_in else {
            return Liveness::Agentless;
        };
        match self.seen(node) {
            Some(s) if s.online => Liveness::Online,
            Some(s) if s.offline_since.is_some() || persisted_offline_since.is_some() => {
                Liveness::Offline {
                    since: s.offline_since.or(persisted_offline_since),
                }
            }
            Some(s) if s.last_seen.is_some() || checked_in => {
                Liveness::Offline { since: s.last_seen }
            }
            None if persisted_offline_since.is_some() || checked_in => Liveness::Offline {
                since: persisted_offline_since,
            },
            _ => Liveness::NotSeen,
        }
    }

    /// Projects liveness without a persisted `offline_since` fallback.
    #[must_use]
    pub fn liveness(&self, node: &str, checked_in: Option<bool>) -> Liveness {
        self.liveness_with_offline_since(node, checked_in, None)
    }

    /// [`Self::liveness_with_offline_since`] of a node record.
    #[must_use]
    pub fn of(&self, node: &db::Node) -> Liveness {
        self.liveness_with_offline_since(
            &node.name,
            node.agent.then(|| node.has_checked_in()),
            node.offline_since,
        )
    }

    /// Whether the node is online now.
    #[must_use]
    pub fn is_online(&self, node: &str) -> bool {
        self.seen(node).is_some_and(|s| s.online)
    }

    /// The nodes that are online now.
    #[must_use]
    pub fn online(&self) -> Vec<String> {
        let nodes = self.nodes.read().expect("presence lock poisoned");
        let online = nodes.iter().filter(|(_, node)| node.online);
        online.map(|(name, _)| name.clone()).collect()
    }

    /// A receiver that changes on every connection change, agent update, expiry, or forget.
    #[must_use]
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// The presence view of the test Hubs on database file `path`: every Hub started on
    /// that file shares it.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn bucket_for(path: &std::path::Path) -> Self {
        static BUCKETS: std::sync::LazyLock<
            std::sync::Mutex<HashMap<std::path::PathBuf, Presence>>,
        > = std::sync::LazyLock::new(Default::default);
        BUCKETS
            .lock()
            .expect("buckets lock poisoned")
            .entry(path.to_path_buf())
            .or_default()
            .clone()
    }

    /// Simulates a node coming online with agent facts at `at`, for tests: records a seal key when
    /// absent, sets version `"0.1.0"`, and marks online when `at` is within 15 s (else offline
    /// with `offline_since = Some(at)`).
    #[cfg(any(test, feature = "test-fixtures"))]
    pub async fn test_heartbeat(&self, node: &str, at: DateTime<Utc>) -> db::Result<bool> {
        let seal_key = seal::SealKey::generate().public();
        if db::record_seal_key(node, &seal_key).await? == SealKeyRecord::Unknown {
            return Ok(false);
        }
        db::record_version(node, "0.1.0").await?;
        self.test_put(test_beat(node), at);
        Ok(true)
    }

    /// Applies `heartbeat`'s agent facts at `at` in tests; marks online when `at` is within 15 s,
    /// otherwise offline with `offline_since = Some(at)`.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn test_put(&self, heartbeat: orbit_proto::Heartbeat, at: DateTime<Utc>) {
        let node = heartbeat.node;
        let agent = AgentState {
            version: heartbeat.version,
            started_at: heartbeat.started_at,
            runtime_version: heartbeat.runtime_version,
            sha256: heartbeat.sha256,
            install: heartbeat.install,
            seal_key: heartbeat.seal_key,
        };
        self.test_put_agent(&node, agent, at);
    }

    /// Applies `agent` facts for `node` at `at` in tests; marks online when `at` is within 15 s,
    /// otherwise offline with `offline_since = Some(at)`.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn test_put_agent(&self, node: &str, agent: AgentState, at: DateTime<Utc>) {
        let recent = Utc::now() - at <= chrono::TimeDelta::seconds(15);
        self.cancel_grace(node);
        {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            let entry = nodes.entry(node.to_owned()).or_default();
            entry.agent = Some(agent);
            entry.last_seen = Some(at);
            entry.conn_gen = entry.conn_gen.wrapping_add(1);
            if recent {
                entry.connection = Some(TEST_CONNECTION);
                entry.online = true;
                entry.offline_since = None;
            } else {
                entry.connection = None;
                entry.online = false;
                entry.offline_since = Some(at);
            }
        }
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// Simulates a node check-in in the test application ([`Presence::test_heartbeat`]).
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_heartbeat(node: &str, at: DateTime<Utc>) -> db::Result<bool> {
    let state = laravel::container::resolve::<AppState>().await?;
    state.presence.test_heartbeat(node, at).await
}

/// Simulates a node check-in with agent `version` at `at` in the test application; the node's seal
/// key stays as it is. False for a node the Hub does not record.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_seen(node: &str, version: &str, at: DateTime<Utc>) -> db::Result<bool> {
    if db::get_node(node).await?.is_none() {
        return Ok(false);
    }
    db::record_version(node, version).await?;
    let state = laravel::container::resolve::<AppState>().await?;
    let mut beat = test_beat(node);
    beat.version = version.into();
    state.presence.test_put(beat, at);
    Ok(true)
}

/// Drives the live online-transition path for `node` in tests (as when the bus
/// reports it), clearing `offline_since`, emitting `node.updated`, and firing ingress catch-up,
/// fleet rollout wake, task capacity/agent-return wake, replica retry, and macOS LAN peer sync.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_come_online(state: &AppState, node: &str, at: DateTime<Utc>) -> db::Result<bool> {
    if db::get_node(node).await?.is_none() {
        return Ok(false);
    }
    Ok(main_connected(state, node, TEST_CONNECTION, at).await)
}

/// A synthetic heartbeat for test fixtures that mutate agent facts via [`Presence::test_put`].
#[cfg(any(test, feature = "test-fixtures"))]
pub fn test_beat(node: &str) -> orbit_proto::Heartbeat {
    orbit_proto::Heartbeat {
        node: node.into(),
        version: "0.1.0".into(),
        started_at: Utc::now(),
        sent_at: Utc::now(),
        runtime_version: None,
        sha256: None,
        install: None,
        seal_key: seal::SealKey::generate().public(),
    }
}

/// Synthetic [`AgentState`] for tests.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn test_agent_state(seal_key: String) -> AgentState {
    AgentState {
        version: "0.1.0".into(),
        started_at: Utc::now(),
        runtime_version: None,
        sha256: None,
        install: None,
        seal_key,
    }
}

/// Drives the live `NodeState` intake path (including `node_key` check, `(boot_id, seq)`
/// ordering, `NodeState.agent` admission, and `record_state`) AND ensures `node` is online if
/// `connect` is true, for tests.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_node_state_put(
    state: &AppState,
    observed: NodeState,
    at: DateTime<Utc>,
    connect: bool,
) -> bool {
    let node = observed.node.clone();
    let payload = serde_json::to_vec(&observed).expect("NodeState serializes");
    let record = db::get_node(&node).await.ok().flatten();
    let key = record.and_then(|record| record.node_key);
    if connect && key.is_some() {
        main_connected(state, &node, TEST_CONNECTION, at).await;
    }
    let generation = db::bus_access::node_generation(&key.unwrap_or_default());
    apply_node_state_bytes(state, &node, &generation, &payload, at, true).await
}

/// Arms a one-shot [`DISCONNECT_GRACE`] deadline for `node`. When it fires, if `conn_gen` still
/// matches (no main connection reconnected), marks `node` offline, persists `offline_since` to
/// SQLite, and emits `node.updated`.
fn schedule_grace(presence: Presence, node: String, conn_gen: u64, delay: Duration) {
    let presence_for_task = presence.clone();
    let node_for_task = node.clone();
    let handle = laravel::task::spawn(async move {
        tokio::time::sleep(delay).await;
        let at = Utc::now();
        if presence_for_task.expire_grace(&node_for_task, conn_gen, at) {
            if let Err(err) = db::set_offline_since(&node_for_task, Some(at)).await {
                tracing::warn!(node = %node_for_task, %err, "persist offline_since");
            }
            node_updated(&node_for_task).await;
        }
    })
    .abort_handle();
    presence.install_grace_handle(node, handle);
}

/// Takes everything the bus has as the truth.
async fn apply_all(
    state: &AppState,
    live: HashMap<String, ConnId>,
    queue_events: bool,
    grace: Duration,
) {
    let now = Utc::now();
    let Reconciliation {
        came_online,
        gained,
        need_grace,
    } = state.presence.reconcile(live, now);
    // It can be the only indication of an existing connection.
    for node in gained {
        state.catalog_ready.node(&node);
        db::annotations::Resend::Node(node).after_commit().await;
    }
    for node in came_online {
        if let Err(err) = db::set_offline_since(&node, None).await {
            tracing::warn!(%node, %err, "clear offline_since on seed");
        }
        if queue_events {
            on_came_online(state, &node).await;
        }
    }
    for (node, conn_gen) in need_grace {
        schedule_grace(state.presence.clone(), node, conn_gen, grace);
    }
}

/// Tests: the bus says that `node` has the connection `id`, or none any more.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_connection(state: &AppState, node: &str, id: Option<u8>) {
    let change = BusPresence {
        node: node.into(),
        connection_id: id.map(|id| Id([id; 16])),
    };
    apply_one(state, change).await;
}

/// Tests: the bus told everybody who is there, as it does first on each connection.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_snapshot(state: &AppState, live: &[(&str, u8)]) {
    let live = live
        .iter()
        .map(|(node, id)| ((*node).to_owned(), Id([*id; 16])))
        .collect();
    apply_all(state, live, false, DISCONNECT_GRACE).await;
}

/// Takes one change the bus reports.
async fn apply_one(state: &AppState, change: BusPresence) {
    let node = change.node;
    match change.connection_id {
        Some(connection) => {
            main_connected(state, &node, connection, Utc::now()).await;
        }
        // The bus waited for it already.
        None => {
            if let Some(conn_gen) = state.presence.leave(&node) {
                schedule_grace(state.presence.clone(), node, conn_gen, Duration::ZERO);
            }
        }
    }
}

/// A new connection can restore delivery during grace without changing liveness.
async fn main_connected(state: &AppState, node: &str, conn: ConnId, at: DateTime<Utc>) -> bool {
    let change = state.presence.connect(node, conn, at);
    if change != ConnectionChange::Same {
        state.catalog_ready.node(node);
        db::annotations::Resend::Node(node.to_owned())
            .after_commit()
            .await;
    }
    if change == ConnectionChange::CameOnline {
        if let Err(err) = db::set_offline_since(node, None).await {
            tracing::warn!(%node, %err, "clear offline_since");
        }
        on_came_online(state, node).await;
    }
    change == ConnectionChange::CameOnline
}

/// Fires the online-transition side effects (`node.updated` + ingress catch-up + fleet rollout
/// wake + task capacity/agent-return wake + replica retry + macOS LAN peer sync).
async fn on_came_online(state: &AppState, node: &str) {
    node_updated(node).await;
    ingress_came_online(state, node).await;
    if let Some(wake) = state.hooks.wake_fleet_rollout {
        wake().await;
    }
    task_node_came_online(node).await;
    retry_replicas(state, node);
    sync_cluster_lan(state, node);
    reconcile_mac(state, node);
}

/// Applies the settings a Mac missed while it was away.
fn reconcile_mac(state: &AppState, node: &str) {
    if let Some(reconcile) = state.hooks.reconcile_mac {
        reconcile(state.clone(), node.to_owned());
    }
}

fn sync_cluster_lan(state: &AppState, node: &str) {
    let Some(sync) = state.hooks.sync_cluster_lan else {
        return;
    };
    let state = state.clone();
    let node = node.to_owned();
    laravel::task::spawn(async move {
        sync(&state, &node).await;
    });
}

/// Whether a Mac reports device platforms that are still starting.
fn devices_starting(report: Option<&NodeState>) -> bool {
    use orbit_proto::state::DevicePlatformStatus::Starting;
    report
        .and_then(|report| report.devices)
        .is_some_and(|devices| [devices.ios, devices.android].contains(&Some(Starting)))
}

/// What the Hub knew of a node before a report, and whether the report changed it.
struct Noted {
    observed: NodeState,
    previous: Option<NodeState>,
    was_on_lan: bool,
    changed: bool,
}

/// The LAN address of a machine that moves between networks.
fn roaming_lan_ip(node: &db::Node) -> Option<std::net::Ipv4Addr> {
    (node.platform != "linux")
        .then(|| node.lan_ip.as_deref().and_then(crate::lan::private_host))
        .flatten()
}

/// Remembers `observed`, the state report of `node` stored at `at`. It waits for nothing.
fn note(state: &AppState, node: &db::Node, observed: NodeState, at: DateTime<Utc>) -> Noted {
    Noted {
        previous: state.node_states.reported(&node.name),
        was_on_lan: roaming_lan_ip(node)
            .is_some_and(|ip| state.node_states.has_lan_address(&node.name, ip)),
        changed: state.node_states.record(observed.clone(), at),
        observed,
    }
}

/// Does what a report that was [noted](note) asks for. A report that shows the node's
/// settings applied when its last report did not retries the replica refreshes that waited on it,
/// unless it comes from a seed. It compares reports only: a converge receipt that showed them
/// applied first does not hide the change.
async fn act_on(state: &AppState, node: &db::Node, noted: Noted, queue_events: bool) {
    let Noted {
        observed,
        previous,
        was_on_lan,
        changed,
    } = noted;
    if queue_events {
        state.catalog_ready.reported(previous.as_ref(), &observed);
    }
    let applied = crate::converge::settings_applied(&observed, node)
        && !previous
            .as_ref()
            .is_some_and(|before| crate::converge::settings_applied(before, node));
    let now_on_lan = roaming_lan_ip(node).is_some_and(|ip| observed.lan_addresses.contains(&ip));
    let templates_changed = node.platform == "macos"
        && previous.as_ref().is_none_or(|before| {
            before.vm_templates != observed.vm_templates
                || before.vm_template_clis != observed.vm_template_clis
        });
    let clis_failed = |state: &NodeState| {
        state
            .provider_clis
            .as_ref()
            .is_some_and(|report| report.failed.is_some())
    };
    let clis_recovered = !clis_failed(&observed) && previous.as_ref().is_some_and(clis_failed);
    let wake_conn_server = queue_events
        && node.agent
        && node.platform == "linux"
        && state.presence.is_online(&node.name)
        && crate::converge::host_conn_server_wake(previous.as_ref(), &observed);
    // The first report after a restart, or after the last one expired. A report between them never starts work, so a
    // Mac that cannot apply its settings is asked once each time it returns.
    let returned = queue_events
        && node.platform == "macos"
        && node.agent
        && previous
            .as_ref()
            .is_none_or(|before| before.boot_id != observed.boot_id);
    // Its Orbit user logged in: the Mac installed the device Tools it answered `waiting` for, which a converge adopts.
    let devices_came_up = queue_events
        && node.platform == "macos"
        && node.agent
        && devices_starting(previous.as_ref())
        && !devices_starting(Some(&observed));
    if returned || devices_came_up {
        reconcile_mac(state, &node.name);
    }
    if wake_conn_server && let Some(wake) = state.hooks.wake_conn_server_rollout {
        wake(state.clone()).await;
    }
    if changed && queue_events {
        if templates_changed
            && let Err(error) = crate::extensions::vm_capacity_raised(&node.name).await
        {
            tracing::warn!(%error, "could not signal Mac template change");
        }
        if clis_recovered
            && node.platform == "linux"
            && let Err(error) = crate::extensions::linux_task_capacity_changed().await
        {
            tracing::warn!(%error, "could not signal a node's recovered provider CLIs");
        }
        node_updated(&node.name).await;
    }
    if applied && queue_events {
        retry_replicas(state, &node.name);
    }
    if queue_events && was_on_lan != now_on_lan {
        refresh_cluster_lan_peers(state, &node.name);
    }
}

/// Reconciles the fleet's desired Cluster LAN peer policy once.
/// Digest comparison in `vpn::refresh_peers` suppresses delivery when nothing changed.
fn reconcile_vpn_peers(state: &AppState) {
    let Some(refresh) = state.hooks.refresh_vpn_peers else {
        return;
    };
    let state = state.clone();
    laravel::task::spawn(async move {
        refresh(&state).await;
    });
}

/// Marks `node` offline immediately in tests (simulating a disconnected agent after grace expiry)
/// without disturbing any other node's connections.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_go_offline(state: &AppState, node: &str, at: DateTime<Utc>) {
    let conn_gen = {
        let mut nodes = state
            .presence
            .nodes
            .write()
            .expect("presence lock poisoned");
        let Some(entry) = nodes.get_mut(node) else {
            return;
        };
        entry.connection = None;
        entry.conn_gen = entry.conn_gen.wrapping_add(1);
        entry.conn_gen
    };
    if state.presence.expire_grace(node, conn_gen, at) {
        let _ = db::set_offline_since(node, Some(at)).await;
    }
}

/// Simulates reports that arrive while the Hub starts in tests: records `states` with `queue_events = false`
///, then reconciles desired peer policy once.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_reseed_node_states(
    state: &AppState,
    states: Vec<NodeState>,
    at: DateTime<Utc>,
) -> db::Result<()> {
    for observed in states {
        if let Some(node) = db::get_node(&observed.node).await? {
            let noted = note(state, &node, observed, at);
            act_on(state, &node, noted, false).await;
        }
    }
    reconcile_vpn_peers(state);
    Ok(())
}

/// Drives the live node state path for `observed` in tests (matching a node's report without
/// requiring a `node_key`).
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_report(
    state: &AppState,
    observed: NodeState,
    at: DateTime<Utc>,
) -> db::Result<()> {
    if let Some(node) = db::get_node(&observed.node).await? {
        let noted = note(state, &node, observed, at);
        act_on(state, &node, noted, true).await;
    }
    Ok(())
}

/// A replica refresh that failed because `node` was not ready runs again now that it is.
fn retry_replicas(state: &AppState, node: &str) {
    if let Some(retry) = state.hooks.retry_replicas {
        retry(state.clone(), node.to_owned());
    }
}

/// Recomputes and pushes Cluster LAN WireGuard peers when a roaming member's LAN presence changes.
fn refresh_cluster_lan_peers(state: &AppState, node: &str) {
    let Some(refresh) = state.hooks.refresh_vpn_peers else {
        return;
    };
    let state = state.clone();
    let node = node.to_owned();
    laravel::task::spawn(async move {
        match db::clusters::list().await {
            Ok(clusters) if clusters.iter().any(|c| c.nodes.iter().any(|m| m == &node)) => {
                refresh(&state).await;
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(%node, %err, "check Cluster membership after LAN presence change");
            }
        }
    });
}

/// Takes the raw `NodeState` that node `key` told at `at` with its credentials of `generation`. Returns whether it
/// was accepted (false if invalid, unknown node, credentials that a new key ended, or stale `(boot_id, seq)`).
async fn apply_node_state_bytes(
    state: &AppState,
    key: &str,
    generation: &Generation,
    value: &[u8],
    at: DateTime<Utc>,
    queue_events: bool,
) -> bool {
    let observed: NodeState = match serde_json::from_slice(value) {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(node = %key, line = err.line(), column = err.column(), "bad node state");
            return false;
        }
    };
    if observed.node != key {
        tracing::warn!(key = %key, node = %observed.node, "state node does not match its key");
        return false;
    }
    let known_roles = serde_json::from_slice::<KnownRoles>(value).unwrap_or_default();
    // A new key is committed, and then what its node said before is forgotten. All of a report is taken in one transaction,
    // which holds that commit up, so a report of the former agent is either forgotten too or finds the new key. It is boxed
    // because it holds the whole report, and debug builds would keep that on the stack several times.
    let take = db::transaction(async |_| {
        let node = db::get_node(&observed.node).await?.filter(|node| {
            let own = node
                .node_key
                .as_deref()
                .map(db::bus_access::node_generation);
            own.as_ref() == Some(generation)
        });
        let Some(node) = node else {
            return Ok(None);
        };
        if !state
            .node_states
            .accept_order(&observed.node, observed.boot_id, observed.seq)
        {
            return Ok(None);
        }
        let admitted = match observed.agent.clone() {
            Some(agent) => admit_agent(state, &node, agent, at).await?,
            None => None,
        };
        state
            .node_states
            .record_known_roles(&node.name, known_roles);
        let noted = note(state, &node, observed, at);
        Ok(Some((node, admitted, noted)))
    });
    let (node_record, admitted, noted) = match Box::pin(take).await {
        Ok(Some(taken)) => taken,
        Ok(None) => return false,
        Err(err) => {
            tracing::error!(%err, node = %key, "take a node's state");
            return false;
        }
    };
    if let Some(admitted) = admitted {
        agent_admitted(state, &node_record, admitted, queue_events);
    }
    let observed = &noted.observed;
    if !observed.instance_power.is_empty() || !observed.vm_observations.is_empty() {
        let state = state.clone();
        let report = observed.clone();
        // An observed wake can wait for Conn revocations. Do not hold up the node.
        laravel::task::spawn(async move { crate::power_notices::reconcile(&state, &report).await });
    }
    if node_record.platform == "macos" && node_record.agent && !observed.tools.is_empty() {
        let node_name = observed.node.clone();
        let tools = observed.tools.clone();
        let tool_names = observed.tool_names.clone();
        let tool_updates = observed.tool_updates.clone();
        let tool_updates_checked_at = observed.tool_updates_checked_at;
        laravel::task::spawn(async move {
            match db::tools::refresh_macos_observed(
                &node_name,
                &tools,
                &tool_names,
                &tool_updates,
                tool_updates_checked_at,
                Utc::now(),
            )
            .await
            {
                Ok(true) => node_updated(&node_name).await,
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(node = %node_name, %err, "macos tool refresh failed");
                }
            }
        });
    }
    act_on(state, &node_record, noted, queue_events).await;
    true
}

/// What a node's agent facts were to the Hub.
struct Admitted {
    seal: SealKeyRecord,
    /// The agent runs anew.
    restarted: bool,
}

/// Admits `agent` facts from `NodeState.agent` for `node`, updating SQLite only on first check-in or when seal key, version, or
/// stable runtime version changes.
async fn admit_agent(
    state: &AppState,
    node: &db::Node,
    agent: AgentState,
    at: DateTime<Utc>,
) -> db::Result<Option<Admitted>> {
    if !seal::contributory(&agent.seal_key) {
        tracing::warn!(node = %node.name, "node state with an unusable seal key ignored");
        return Ok(None);
    }
    let known = node.seal_key.is_some()
        && state.presence.last_agent(&node.name).is_some_and(|k| {
            k.seal_key == agent.seal_key
                && k.version == agent.version
                && (stable_runtime(&agent).is_none()
                    || stable_runtime(&k) == stable_runtime(&agent))
        });
    let seal = if known {
        SealKeyRecord::Same
    } else {
        let Some(seal) = admit(&node.name, &agent).await? else {
            return Ok(None);
        };
        seal
    };
    let restarted = state.presence.record_agent(&node.name, agent, at);
    Ok(Some(Admitted { seal, restarted }))
}

/// Does what an agent that checked in for the first time, or runs anew, asks for.
fn agent_admitted(state: &AppState, node: &db::Node, admitted: Admitted, queue_events: bool) {
    let Admitted { seal, restarted } = admitted;
    if restarted || seal == SealKeyRecord::Recorded {
        state.catalog_ready.node(&node.name);
    }
    if restarted && queue_events {
        let node = node.name.clone();
        laravel::task::spawn(async move {
            if task_node(&node).await.is_some() {
                crate::extensions::spawn_node_agent_returned(node).await;
            }
        });
    }
    if seal == SealKeyRecord::Recorded && node.platform == "macos" && node.agent {
        // Linux dispatches convergence after setup and role application.
        let node = node.name.clone();
        laravel::task::spawn(async move { crate::extensions::node_converged(&node).await });
    }
}

fn stable_runtime(agent: &AgentState) -> Option<&str> {
    agent
        .install
        .as_ref()
        .is_none_or(|install| install.outcome != InstallOutcome::Swapping)
        .then_some(agent.runtime_version.as_deref())
        .flatten()
}

/// Admits known nodes that hold a key and records their initial seal key and changed agent version.
async fn admit(node: &str, agent: &AgentState) -> db::Result<Option<SealKeyRecord>> {
    let seal =
        db::admit_presence(node, &agent.seal_key, &agent.version, stable_runtime(agent)).await?;
    match &seal {
        Some(SealKeyRecord::Recorded) => tracing::info!(node, "seal key recorded"),
        Some(SealKeyRecord::Different) => tracing::warn!(
            node,
            "node state carries another seal key than the one recorded; what others seal for it keeps going to the recorded key (issue new credentials to change it)"
        ),
        _ => {}
    }
    Ok(seal)
}

async fn node_updated(node: &str) {
    if let Err(err) = crate::realtime::updated(crate::realtime::Record::Node(node)).await {
        tracing::error!(%err, node, "queue node.updated");
    }
}

async fn ingress_came_online(state: &AppState, node: &str) {
    let Some(catchup) = state.hooks.catchup_github_webhooks else {
        return;
    };
    match db::access::has_active_role(node, "ingress").await {
        Ok(true) => catchup(state.clone()),
        Ok(false) => {}
        Err(_) => tracing::warn!("Could not check ingress role for GitHub webhook catch-up"),
    }
}

/// A task node's agent is back: a Linux one frees task capacity, and either kind tells extensions,
/// so a macOS task start that failed while its runner node was offline retries.
async fn task_node_came_online(node: &str) {
    match task_node(node).await {
        Some(TaskNode::Linux) => {
            crate::extensions::spawn_linux_task_capacity_signal().await;
            crate::extensions::spawn_node_agent_returned(node.to_owned()).await;
        }
        Some(TaskNode::Mac) => {
            crate::extensions::spawn_node_agent_returned(node.to_owned()).await;
        }
        None => {}
    }
}

/// Where task instances run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskNode {
    /// A Linux node with an agent and an active `app-dev` role.
    Linux,
    /// A macOS node, a task runner's host.
    Mac,
}

/// Whether `node` runs task instances, and which kind of node it is.
async fn task_node(node: &str) -> Option<TaskNode> {
    match db::get_node(node).await {
        Ok(Some(n)) if n.platform == "macos" => Some(TaskNode::Mac),
        Ok(Some(n))
            if n.agent
                && n.platform == "linux"
                && n.roles
                    .iter()
                    .any(|r| r.role == "app-dev" && r.status == "active") =>
        {
            Some(TaskNode::Linux)
        }
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(%node, %err, "read node after coming online");
            None
        }
    }
}

/// Takes the nodes' states from now on.
pub fn answer(state: &AppState) {
    let app = state.clone();
    state
        .asks
        .on_credential(ask::STATE, move |node, generation, payload| {
            let state = app.clone();
            async move {
                // An older report than the one the Hub has is no error of the node.
                apply_node_state_bytes(&state, &node, &generation, &payload, Utc::now(), true)
                    .await;
                Ok::<_, crate::asks::Failure>(())
            }
        });
}

/// Follows who is online on `bus` until the connection is given up. It first brings everybody who is there, and `ready` is
/// told then: every node that is online counts as online from the start.
///
/// # Errors
/// The bus refused it, or the client ended.
pub async fn follow(
    state: &AppState,
    bus: &Client,
    ready: tokio::sync::oneshot::Sender<()>,
) -> Result<(), Error> {
    let mut feed = bus.watch_presence().await?;
    let mut ready = Some(ready);
    // Everybody who is there, while the bus still tells it.
    let mut all = Some(HashMap::<String, ConnId>::new());
    loop {
        match feed.next().await? {
            Event::Item(change) => match &mut all {
                Some(all) => match change.connection_id {
                    Some(connection) => drop(all.insert(change.node, connection)),
                    None => drop(all.remove(&change.node)),
                },
                None => apply_one(state, change).await,
            },
            Event::Current => {
                if let Some(all) = all.take() {
                    // What comes online now wakes work, and is told to the apps, only once the Hub is up: it waits for this no
                    // more.
                    let up = ready
                        .as_ref()
                        .is_none_or(tokio::sync::oneshot::Sender::is_closed);
                    apply_all(state, all, up, DISCONNECT_GRACE).await;
                }
                match ready.take() {
                    Some(ready) => drop(ready.send(())),
                    None => reconcile_vpn_peers(state),
                }
            }
            Event::Interrupted => all = Some(HashMap::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use uuid::Uuid;

    use super::*;

    fn minimal_state(
        node: &str,
        boot_id: Option<Uuid>,
        seq: u64,
        agent: Option<AgentState>,
    ) -> NodeState {
        NodeState {
            provider_clis: None,
            apt_auto_upgrades_disabled: None,
            fleet_root_ca_sha256: None,
            reboot_required: false,
            kernel: None,
            time: None,
            dns: None,
            wireguard_peer: None,
            wireguard: None,
            dns_resolution: None,
            node: node.into(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tool_names: BTreeMap::new(),
            tool_updates: BTreeMap::new(),
            tool_updates_checked_at: None,
            tools: BTreeMap::new(),
            settings: "s".into(),
            reserved: BTreeMap::new(),
            apt_repositories: BTreeMap::new(),
            role_settings: None,
            pki: None,
            runtimes: None,
            development_mail: None,
            conn_server: None,
            conn_server_observation: None,
            bridge_address: None,
            firewall: None,
            instance_power: BTreeMap::new(),
            remote_control: None,
            vm_observations: Default::default(),
            devices: None,
            device_settings: None,
            vm_templates: Vec::new(),
            vm_template_clis: None,
            lan_addresses: Vec::new(),
            agent,
            boot_id,
            seq,
            extra_capabilities: Vec::new(),
            apple_signing_team_id: None,
            apple_signing_targets: Vec::new(),
            app_install_targets: Vec::new(),
            ios_delivery_targets: Default::default(),
        }
    }

    #[test]
    fn a_node_is_online_from_its_connection_until_its_deadline() {
        let (p, now) = (Presence::default(), Utc::now());
        let [first, second] = [Id([1; 16]), Id([2; 16])];
        assert_eq!(p.leave("beast"), None, "it was never there");
        assert_eq!(p.connect("beast", first, now), ConnectionChange::CameOnline);
        assert_eq!(p.connect("beast", first, now), ConnectionChange::Same);
        assert_eq!(p.connect("beast", second, now), ConnectionChange::Replaced);
        let generation = p.leave("beast").unwrap();
        assert!(p.is_online("beast"));
        assert!(p.expire_grace("beast", generation, now));
        assert!(!p.is_online("beast"));
        assert_eq!(
            p.liveness("beast", Some(true)),
            Liveness::Offline { since: Some(now) }
        );
        assert_eq!(p.leave("beast"), None, "it is offline already");
    }

    #[tokio::test(start_paused = true)]
    async fn ten_second_grace_is_cancelled_by_a_reconnect() {
        let p = Presence::default();
        let now = Utc::now();
        let [c1, c2] = [Id([1; 16]), Id([2; 16])];

        assert_eq!(p.connect("a", c1, now), ConnectionChange::CameOnline);
        let generation = p.leave("a").expect("grace armed");

        // Spawn a one-shot 10 s grace deadline and yield so the sleep registers at t = 0.
        let p_timer = p.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(DISCONNECT_GRACE).await;
            p_timer.expire_grace("a", generation, Utc::now());
        })
        .abort_handle();
        p.install_grace_handle("a".into(), handle);
        tokio::task::yield_now().await;

        // At 5 s: still online. Reconnect arrives and cancels the grace timer.
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(p.is_online("a"));
        assert_eq!(p.connect("a", c2, Utc::now()), ConnectionChange::Replaced);

        // Advance well past the original 10 s deadline: node remains online, and stale gen is rejected.
        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;
        assert!(p.is_online("a"));
        assert!(!p.expire_grace("a", generation, Utc::now()));
        assert!(p.is_online("a"));

        // Now disconnect c2 and let the full 10 s elapse without reconnecting: goes offline once.
        let gen2 = p.leave("a").expect("second grace armed");
        let p_timer2 = p.clone();
        let handle2 = tokio::spawn(async move {
            tokio::time::sleep(DISCONNECT_GRACE).await;
            p_timer2.expire_grace("a", gen2, Utc::now());
        })
        .abort_handle();
        p.install_grace_handle("a".into(), handle2);
        tokio::task::yield_now().await;

        tokio::time::advance(Duration::from_secs(9)).await;
        tokio::task::yield_now().await;
        assert!(p.is_online("a"), "still in 10 s grace at 9 s");

        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        assert!(!p.is_online("a"), "offline after 10 s grace");
    }

    /// The Hub's own connection was replaced: what the bus has now is the truth, and who is missing gets time to come back.
    #[test]
    fn everybody_the_bus_has_replaces_what_the_hub_knew() {
        let (p, now) = (Presence::default(), Utc::now());
        let [first, second] = [Id([1; 16]), Id([2; 16])];
        let there = HashMap::from([("a".to_owned(), first)]);
        let changes = p.reconcile(there.clone(), now);
        assert_eq!(
            (changes.came_online, changes.gained),
            (vec!["a".to_owned()], vec!["a".to_owned()])
        );
        assert!(changes.need_grace.is_empty());
        let same = p.reconcile(there, now);
        assert!(same.came_online.is_empty() && same.gained.is_empty());

        // The bus restarted, and the node is not back yet.
        let missing = p.reconcile(HashMap::new(), now);
        let [(node, generation)] = &missing.need_grace[..] else {
            panic!("one node is missing");
        };
        assert!(node == "a" && p.is_online("a"));
        // It comes back in time.
        assert_eq!(p.connect("a", second, now), ConnectionChange::Replaced);
        assert!(!p.expire_grace("a", *generation, now));
        // The next time it does not.
        let missing = p.reconcile(HashMap::new(), now);
        assert!(p.expire_grace("a", missing.need_grace[0].1, now));
        assert!(!p.is_online("a"));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn boot_id_and_seq_ordering_and_doctor_receipt_isolation() {
        let state = AppState::offline().await;
        let now = Utc::now();
        db::insert_node("n1", "192.0.2.1", &[], now).await.unwrap();
        db::set_node_key("n1", "key-n1").await.unwrap();

        let boot_a = Uuid::new_v4();
        let boot_b = Uuid::new_v4();
        let seal_pub = seal::SealKey::generate().public();
        let mut agent_v1 = test_agent_state(seal_pub.clone());
        agent_v1.runtime_version = Some("rev-1".into());
        let mut agent_v2 = test_agent_state(seal_pub.clone());
        agent_v2.runtime_version = Some("rev-2".into());

        // (boot_a, 2) applies and admits agent facts.
        let mut s2 = minimal_state("n1", Some(boot_a), 2, Some(agent_v1.clone()));
        s2.settings = "s2".into();
        assert!(test_node_state_put(&state, s2, now, true).await);
        assert_eq!(
            state
                .presence
                .online_agent("n1")
                .unwrap()
                .runtime_version
                .as_deref(),
            Some("rev-1")
        );
        assert_eq!(state.node_states.latest("n1").unwrap().settings, "s2");

        // Duplicate (boot_a, 2) and older (boot_a, 1) are rejected.
        let mut dup = minimal_state("n1", Some(boot_a), 2, Some(agent_v2.clone()));
        dup.settings = "dup".into();
        assert!(!test_node_state_put(&state, dup, now, false).await);
        let mut stale = minimal_state("n1", Some(boot_a), 1, Some(agent_v2.clone()));
        stale.settings = "stale".into();
        assert!(!test_node_state_put(&state, stale, now, false).await);
        assert_eq!(state.node_states.latest("n1").unwrap().settings, "s2");
        assert_eq!(
            state
                .presence
                .online_agent("n1")
                .unwrap()
                .runtime_version
                .as_deref(),
            Some("rev-1")
        );

        // Higher seq on same boot (boot_a, 3) applies.
        let mut s3 = minimal_state("n1", Some(boot_a), 3, Some(agent_v2.clone()));
        s3.settings = "s3".into();
        assert!(test_node_state_put(&state, s3, now, false).await);
        assert_eq!(state.node_states.latest("n1").unwrap().settings, "s3");
        assert_eq!(
            state
                .presence
                .online_agent("n1")
                .unwrap()
                .runtime_version
                .as_deref(),
            Some("rev-2")
        );

        // Doctor report (no agent, no boot_id, seq 0) via record_receipt must not overwrite agent
        // facts or break ordering.
        let mut doctor = minimal_state("n1", None, 0, None);
        doctor.observed_at = now + chrono::TimeDelta::seconds(1);
        doctor.settings = "doctor".into();
        state
            .node_states
            .record_receipt(doctor, now + chrono::TimeDelta::seconds(1));
        assert_eq!(
            state
                .presence
                .online_agent("n1")
                .unwrap()
                .runtime_version
                .as_deref(),
            Some("rev-2")
        );
        assert_eq!(
            state
                .node_states
                .newest("n1")
                .unwrap()
                .0
                .agent
                .as_ref()
                .and_then(|a| a.runtime_version.as_deref()),
            Some("rev-2")
        );
        // Stale (boot_a, 3) is still rejected after doctor report.
        assert!(
            !test_node_state_put(
                &state,
                minimal_state("n1", Some(boot_a), 3, None),
                now,
                false
            )
            .await
        );

        // Different boot_id always wins even with seq 1.
        let mut sb1 = minimal_state("n1", Some(boot_b), 1, Some(agent_v1.clone()));
        sb1.settings = "sb1".into();
        // Read after the doctor report, which holds back anything older.
        sb1.observed_at = now + chrono::TimeDelta::seconds(2);
        assert!(test_node_state_put(&state, sb1, now, false).await);
        assert_eq!(state.node_states.latest("n1").unwrap().settings, "sb1");
        assert_eq!(
            state
                .presence
                .online_agent("n1")
                .unwrap()
                .runtime_version
                .as_deref(),
            Some("rev-1")
        );

        // Legacy agent put (no boot_id) still applies and does not break subsequent boot_b ordering.
        let mut legacy = minimal_state("n1", None, 0, None);
        legacy.settings = "legacy".into();
        legacy.observed_at = now + chrono::TimeDelta::seconds(3);
        assert!(test_node_state_put(&state, legacy, now, false).await);
        assert_eq!(state.node_states.latest("n1").unwrap().settings, "legacy");
        assert!(
            !test_node_state_put(
                &state,
                minimal_state("n1", Some(boot_b), 1, None),
                now,
                false
            )
            .await
        );
        assert!(
            test_node_state_put(
                &state,
                minimal_state("n1", Some(boot_b), 2, None),
                now,
                false
            )
            .await
        );
    }

    /// A report that was on its way while its node got a new key says nothing about the node any more: the seal key in it is the
    /// former agent's, and the new agent's would count as another one.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_report_with_former_credentials_leaves_nothing() {
        let state = AppState::offline().await;
        let now = Utc::now();
        db::insert_node("n1", "192.0.2.1", &[], now).await.unwrap();
        db::set_node_key("n1", "former").await.unwrap();
        let report = |seal: &seal::SealKey, seq| {
            let agent = AgentState {
                version: "0.1.0".into(),
                started_at: now,
                runtime_version: None,
                sha256: None,
                install: None,
                seal_key: seal.public(),
            };
            let report = minimal_state("n1", Some(Uuid::from_u128(1)), seq, Some(agent));
            serde_json::to_vec(&report).unwrap()
        };
        let [former, new] = ["former", "new"].map(db::bus_access::node_generation);
        let [stolen, own] = [seal::SealKey::generate(), seal::SealKey::generate()];

        db::set_node_key("n1", "new").await.unwrap();
        state.presence.forget("n1");
        state.node_states.forget("n1");
        let late = report(&stolen, 9);
        assert!(!apply_node_state_bytes(&state, "n1", &former, &late, now, true).await);
        assert_eq!(db::node_seal_key("n1").await.unwrap(), Some(None));
        assert!(state.presence.last_agent("n1").is_none());
        assert!(state.node_states.newest("n1").is_none());

        let first = report(&own, 1);
        assert!(apply_node_state_bytes(&state, "n1", &new, &first, now, true).await);
        let recorded = db::node_seal_key("n1").await.unwrap().flatten();
        assert_eq!(recorded, Some(own.public()));
        assert!(!apply_node_state_bytes(&state, "n1", &former, &late, now, true).await);
        let known = state.presence.last_agent("n1").unwrap();
        assert_eq!(known.seal_key, own.public());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn offline_since_persists_across_hub_restart_and_clears_on_reconnect() {
        let state = AppState::offline().await;
        let now = Utc::now();
        db::insert_node("n1", "192.0.2.1", &[], now).await.unwrap();
        db::set_node_key("n1", "UKEY1").await.unwrap();

        let there = |connection_id| BusPresence {
            node: "n1".into(),
            connection_id,
        };

        // Connect -> online, offline_since null.
        apply_one(&state, there(Some(TEST_CONNECTION))).await;
        assert!(state.presence.is_online("n1"));
        assert_eq!(
            db::get_node("n1").await.unwrap().unwrap().offline_since,
            None
        );

        // The bus counts it out -> offline and persisted in SQLite.
        apply_one(&state, there(None)).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!state.presence.is_online("n1"));
        let persisted = db::get_node("n1").await.unwrap().unwrap();
        let since = persisted
            .offline_since
            .expect("offline_since persisted in SQLite");

        // Fresh Presence (simulating Hub restart): still reports offline since T from SQLite.
        let restarted = Presence::default();
        assert_eq!(
            restarted.of(&persisted),
            Liveness::Offline { since: Some(since) }
        );
        assert_eq!(
            restarted.of(&persisted).agent_json(),
            json!({"state": "offline", "since": since})
        );

        // Reconnect clears offline_since in SQLite and memory.
        apply_one(&state, there(Some(TEST_CONNECTION))).await;
        assert!(state.presence.is_online("n1"));
        let back = db::get_node("n1").await.unwrap().unwrap();
        assert_eq!(back.offline_since, None);
        assert_eq!(state.presence.of(&back), Liveness::Online);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn only_an_ingress_online_transition_triggers_webhook_catchup() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static TRIGGERS: AtomicUsize = AtomicUsize::new(0);
        let mut state = AppState::offline().await;
        state.hooks.catchup_github_webhooks = Some(|_| {
            TRIGGERS.fetch_add(1, Ordering::Relaxed);
        });
        let now = Utc::now();
        for (node, role) in [("edge", "ingress"), ("other", "app-prod")] {
            db::insert_node(node, "192.0.2.1", &[], now).await.unwrap();
            db::set_node_key(node, &format!("key-{node}"))
                .await
                .unwrap();
            db::set_role(node, role, "active", now).await.unwrap();
        }
        let there = |node: &str, connection: Option<u8>| BusPresence {
            node: node.into(),
            connection_id: connection.map(|byte| Id([byte; 16])),
        };
        // Seed "edge" online without firing transition hooks.
        let snapshot = HashMap::from([("edge".to_owned(), Id([1; 16]))]);
        state.presence.reconcile(snapshot, now);
        assert!(state.presence.is_online("edge"));
        // Duplicate connect on already-online edge and connect on non-ingress "other" do not trigger.
        apply_one(&state, there("edge", Some(1))).await;
        apply_one(&state, there("other", Some(2))).await;
        assert_eq!(TRIGGERS.load(Ordering::Relaxed), 0);
        // Disconnect edge and wait past grace -> offline.
        apply_one(&state, there("edge", None)).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!state.presence.is_online("edge"));
        // Reconnect edge -> triggers once; a second connection while online does not trigger again.
        apply_one(&state, there("edge", Some(3))).await;
        apply_one(&state, there("edge", Some(4))).await;
        assert_eq!(TRIGGERS.load(Ordering::Relaxed), 1);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn the_view_keeps_each_reports_vm_templates_and_older_reports_have_none() {
        let state = AppState::offline().await;
        let now = Utc::now();
        db::insert_node("studio", "192.0.2.1", &[], now)
            .await
            .unwrap();
        db::set_node_key("studio", "key-studio").await.unwrap();
        let report = |extra: Value| {
            let mut report = json!({
                "node": "studio", "observed_at": now, "roles": {}, "tools": {}, "settings": "s",
            });
            report
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<NodeState>(report).unwrap()
        };
        let templates =
            |state: &AppState| state.node_states.reported("studio").unwrap().vm_templates;

        test_report(&state, report(json!({})), now).await.unwrap();
        assert!(templates(&state).is_empty());
        test_report(
            &state,
            report(json!({"vm_templates": ["orbit-macos-a1"]})),
            now,
        )
        .await
        .unwrap();
        assert_eq!(templates(&state), ["orbit-macos-a1"]);
        test_report(
            &state,
            report(json!({"vm_templates": ["orbit-macos-a1", "orbit-macos-b2"]})),
            now,
        )
        .await
        .unwrap();
        assert_eq!(templates(&state), ["orbit-macos-a1", "orbit-macos-b2"]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn node_updated_emits_on_state_changes_and_not_keepalive() {
        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        let now = Utc::now();
        db::insert_node("n1", "10.0.0.5", &[], now).await.unwrap();
        db::set_node_key("n1", "key-n1").await.unwrap();
        let seal_key = seal::SealKey::generate().public();
        let agent = test_agent_state(seal_key);
        let boot = uuid::Uuid::new_v4();

        let drain_node_updates = |state: &AppState| {
            let events = crate::realtime::drain(state);
            events
                .iter()
                .filter(|event| event["type"] == "node.updated")
                .count()
        };

        // Bring node online and apply initial state.
        let mut s = minimal_state("n1", Some(boot), 1, Some(agent.clone()));
        assert!(test_node_state_put(&state, s.clone(), now, true).await);
        assert!(drain_node_updates(&state) >= 1);

        // Unchanged keepalive put (later observed_at, higher seq, >75 s later) emits nothing.
        s.observed_at = now + chrono::TimeDelta::minutes(5);
        s.seq = 2;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(
            drain_node_updates(&state),
            0,
            "unchanged keepalive must emit no node.updated"
        );

        // Roles change emits node.updated.
        s.roles.insert(
            "app-dev".into(),
            orbit_proto::state::RoleState {
                planned: "p".into(),
                applied: Some("p".into()),
                drift: vec![],
            },
        );
        s.seq = 3;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state), 1);

        // Tools change emits node.updated.
        s.tools
            .entry("apt".into())
            .or_default()
            .insert("jq".into(), "1.7".into());
        s.seq = 4;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state), 1);

        // Firewall change emits node.updated.
        s.firewall = Some(orbit_proto::firewall::FirewallState {
            mode: orbit_proto::firewall::PolicyMode::Enforce,
            detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
            transport_ports: None,
            in_sync: Some(true),
            wireguard_listen_port: None,
        });
        s.seq = 5;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state), 1);

        // vm_templates change emits node.updated.
        s.vm_templates = vec!["orbit-macos-base".into()];
        s.seq = 6;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state), 1);

        // instance_power change emits node.updated.
        s.instance_power.insert(7, orbit_proto::PowerState::Asleep);
        s.seq = 7;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state), 1);
    }
}
