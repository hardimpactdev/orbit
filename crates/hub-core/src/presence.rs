//! Node liveness and node state, driven by NATS connection events and the node state KV bucket
//! ([`orbit_proto::kv::node_state_bucket`]), and by the message bus beside them while the fleet moves there.
//!
//! A node is online while either transport has it ([`Presence::transport`] says which one reaches it: the bus, if both do).
//! So one that moves from NATS to the bus and is on both for a moment never counts as offline. Without a bus, or while it is
//! down, NATS alone decides, as described next.
//!
//! On the bus ([`follow_bus`]) a node is there while it has a connection to it, or until the Hub loses the bus, as nothing
//! tells then who is on it. Either way it is gone at once: what is left is NATS. That holds for the view in memory, before
//! anything is written or told of it.
//!
//! On NATS a node is there while it has at least one live **main** agent connection, tracked from
//! `$SYS.ACCOUNT.<account>.CONNECT` / `$SYS.ACCOUNT.<account>.DISCONNECT` advisories and seeded via
//! `$SYS.REQ.SERVER.<server_id>.CONNZ` on startup and every Hub NATS reconnect, in whichever NATS
//! account the node connects. When a node's last main connection closes, a one-shot
//! [`DISCONNECT_GRACE`] deadline starts; the node leaves NATS only if no main connection arrives
//! first.
//!
//! Transitions between online and offline persist `nodes.offline_since` in SQLite (cleared while
//! online), emit `node.updated`, and run the online-transition hooks. Agent facts (version,
//! runtime version, binary digest, seal key, pinned Hub key, and install record) come from `NodeState.agent` in
//! the node state KV bucket, or from the same report over the bus ([`ask::STATE`]), ordered by `(boot_id, seq)` and admitted
//! through [`db::admit_presence`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_nats::jetstream::{
    self,
    kv::{Entry, Operation, Store},
    stream,
};
use chrono::{DateTime, Utc};
use futures::{StreamExt, TryStreamExt};
use orbit_bus_client::client::{Event, Presence as OnBus, Status};
use orbit_bus_client::{Client, Error};
use orbit_bus_proto::Id;
use orbit_proto::{
    InstallOutcome, ask, kv, nats as nats_proto, seal,
    state::{AgentState, KnownRoles, NodeState},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, mpsc, watch};

use crate::{
    AppState,
    db::{self, SealKeyRecord},
    node_rename::GivenUp,
};

/// Grace period after a node's last main NATS connection closes before marking it offline.
/// Covers agent swaps and the hourly JWT expiry reconnect without flapping.
pub const DISCONNECT_GRACE: Duration = Duration::from_secs(10);

/// How long the Hub waits before it asks the bus again who is there, when the bus refused to tell.
const BUS_RETRY: Duration = Duration::from_secs(2);

/// Page size for `$SYS.REQ.SERVER.<server_id>.CONNZ` snapshots.
const CONNZ_PAGE_LIMIT: usize = 1024;

/// Identifies one live NATS client connection on one broker server.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConnId {
    pub server_id: String,
    pub cid: u64,
}

impl ConnId {
    #[must_use]
    pub fn new(server_id: impl Into<String>, cid: u64) -> Self {
        Self {
            server_id: server_id.into(),
            cid,
        }
    }
}

/// A way between the Hub and a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Nats,
    /// The message bus.
    Bus,
}

/// Over what a node's report came.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Over {
    Nats,
    /// The message bus, over the `connection` that the report names ([`ask::state_connection`]). The node may have another one
    /// by now, or the Hub may not have heard of this one yet.
    Bus {
        connection: Option<String>,
    },
}

/// One live connection of a node's agent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Connection {
    Nats(ConnId),
    Bus(Id),
}

impl Connection {
    /// Over what it is.
    #[must_use]
    pub const fn transport(&self) -> Transport {
        match self {
            Self::Nats(_) => Transport::Nats,
            Self::Bus(_) => Transport::Bus,
        }
    }
}

/// Whether `client_name` is the main agent NATS connection of the agent that is `node` on NATS ([`crate::db::node_wire`]):
/// `orbit-agent <node>` on Linux or `orbit-agent-<node>` on macOS.
///
/// Secondary connections opened by an agent (websocket apps, AI forwarder, replica/hub-switch
/// helpers) use other names and must not count toward node liveness.
#[must_use]
pub fn is_main_agent_connection(node: &str, client_name: &str) -> bool {
    client_name
        .strip_prefix("orbit-agent ")
        .or_else(|| client_name.strip_prefix("orbit-agent-"))
        == Some(node)
}

/// A node's agent presence, including operator nodes that run no agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The node is registered without an agent.
    Agentless,
    /// The node is on the message bus, or has a live main NATS connection (or is inside its [`DISCONNECT_GRACE`] window).
    Online,
    /// The node checked in before but is on neither transport. `since` is when it went offline,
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
    /// Live main NATS connections (`(server_id, cid)`), each with its start on the broker's clock.
    connections: Connections,
    /// Bumped on every connection-set change so a one-shot grace deadline only expires the
    /// disconnect it was armed for.
    conn_gen: u64,
    /// The last main NATS connection closed, and its [`DISCONNECT_GRACE`] deadline is pending.
    leaving: bool,
    /// The node's newest connection to the message bus.
    bus: Option<Id>,
    /// In-memory mirror of `nodes.offline_since` while offline.
    offline_since: Option<DateTime<Utc>>,
    /// Latest connect or `NodeState` put timestamp seen by this Hub.
    last_seen: Option<DateTime<Utc>>,
    /// Agent facts from the newest admitted `NodeState.agent`.
    agent: Option<AgentState>,
    /// When the broker stored the newest report over NATS with agent facts, and whether it said that the agent sends model
    /// requests straight to the AI router.
    reported: Option<(DateTime<Utc>, bool)>,
    /// The same of the newest report over the bus, and the connection it named.
    bus_reported: Option<(String, bool)>,
    /// The node's own time of the newest report over the bus.
    bus_observed_at: Option<DateTime<Utc>>,
}

/// A node's main connections by ID, each with its start on the broker's clock.
pub(crate) type Connections = HashMap<ConnId, DateTime<Utc>>;

impl NodePresence {
    /// Whether a transport has the node.
    fn online(&self) -> bool {
        self.bus.is_some() || !self.connections.is_empty() || self.leaving
    }

    /// Whether the agent reported that it sends model requests straight to the AI router, over its newest live connection
    /// on either transport, and says so still. An agent drops its router key with its connection, so what it said over another
    /// one says nothing about now. On NATS the broker's times tell the two apart, and on the bus a report names its connection:
    /// either way it does not matter which of the two the Hub hears of first, the report or the connection.
    fn ai_router_direct_ready(&self) -> bool {
        let over_nats = || {
            let (start, reported) = (self.connections.values().max(), self.reported);
            start.is_some_and(|start| reported.is_some_and(|(at, ready)| ready && at >= *start))
        };
        let over_bus = || {
            let id = self.bus.map(|id| id.to_string());
            id.is_some_and(|id| self.bus_reported == Some((id, true)))
        };
        self.agent
            .as_ref()
            .is_some_and(|agent| agent.ai_router_direct_ready)
            && (over_nats() || over_bus())
    }

    /// The connection that reaches the node: the one to the bus, or else the newest over NATS.
    fn connection(&self) -> Option<Connection> {
        let bus = self.bus.map(Connection::Bus);
        bus.or_else(|| self.nats_connection().map(Connection::Nats))
    }

    /// The newest main connection over NATS.
    fn nats_connection(&self) -> Option<ConnId> {
        let newest = self
            .connections
            .iter()
            .max_by_key(|(conn, start)| (**start, conn.cid));
        newest.map(|(conn, _)| conn.clone())
    }

    /// The node has no connection to the bus any more, as of `at`; none when it had none.
    fn leave_bus(&mut self, at: DateTime<Utc>) -> Option<Departure> {
        let was_ready = self.ai_router_direct_ready();
        self.bus.take()?;
        self.seen_at(at);
        if self.online() {
            return Some(Departure::Stays {
                readiness: self.ai_router_direct_ready() != was_ready,
            });
        }
        self.offline_since = Some(at);
        Some(Departure::Offline(at))
    }

    fn seen_at(&mut self, at: DateTime<Utc>) {
        self.last_seen = Some(self.last_seen.map_or(at, |before| before.max(at)));
    }
}

/// The Hub's live view of node presence (from NATS connection events and the message bus) and admitted agent facts
/// (from `NodeState.agent`). Every change bumps [`Presence::changes`].
#[derive(Clone)]
pub struct Presence {
    nodes: Arc<RwLock<HashMap<String, NodePresence>>>,
    grace: Arc<Mutex<HashMap<String, tokio::task::AbortHandle>>>,
    changed: Arc<watch::Sender<u64>>,
    /// Held from finding a node's name until what is known of the node is under it, and by a rename alone ([`Presence::names`]).
    names: Arc<tokio::sync::RwLock<()>>,
    /// Counts the renames.
    renamed: Arc<watch::Sender<u64>>,
    given_up: GivenUp,
}

/// While it lives no node gets another name.
pub type Names = OwnedRwLockReadGuard<()>;

impl Default for Presence {
    fn default() -> Self {
        Self {
            nodes: Arc::default(),
            grace: Arc::default(),
            changed: Arc::new(watch::channel(0).0),
            names: Arc::default(),
            renamed: Arc::new(watch::channel(0).0),
            given_up: GivenUp::default(),
        }
    }
}

/// What a node's leaving the bus did to it.
#[derive(Debug, PartialEq, Eq)]
enum Departure {
    /// NATS has it. `readiness` says whether [`Presence::ai_router_direct_ready`] changed.
    Stays { readiness: bool },
    /// Nobody has it since then.
    Offline(DateTime<Utc>),
}

/// What the bus said of a node, as it counts in memory already. The records and whoever listens learn it after that
/// ([`tell_bus_change`]), in the order it happened.
#[derive(Debug)]
struct BusChange {
    node: String,
    what: BusEvent,
}

#[derive(Debug)]
enum BusEvent {
    Joined {
        change: ConnectionChange,
        /// Whether [`Presence::ai_router_direct_ready`] changed.
        readiness: bool,
    },
    Left(Departure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionChange {
    Duplicate,
    Added,
    CameOnline,
}

#[derive(Default)]
struct Reconciliation {
    came_online: Vec<String>,
    gained: Vec<String>,
    need_grace: Vec<(String, u64)>,
    /// Nodes that stayed online and whose [`Presence::ai_router_direct_ready`] changed.
    readiness: Vec<String>,
}

impl Presence {
    /// Keeps every node's name as it is. An event names its node by its identity, its key or its connection: whoever takes one in
    /// holds this from before it reads the name until the event is in memory and in the records. It must not wait meanwhile for a
    /// claim on a node, which a rename holds, nor ask for this again, nor begin inside a transaction.
    pub async fn names(&self) -> Names {
        Arc::clone(&self.names).read_owned().await
    }

    /// Waits until nobody holds [`Self::names`], and keeps it so.
    pub(crate) async fn renaming(&self) -> OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.names).write_owned().await
    }

    /// The names that nodes gave up.
    pub(crate) fn given_up(&self) -> &GivenUp {
        &self.given_up
    }

    /// A receiver that changes with every rename, once [`Self::names`] can be had again.
    #[must_use]
    pub fn renames(&self) -> watch::Receiver<u64> {
        self.renamed.subscribe()
    }

    /// The node called `old` is called `new` now. It keeps its connections: it stays online, or as long in its grace as if it had
    /// just begun. The caller holds [`Self::renaming`].
    pub(crate) fn rename(&self, old: &str, new: &str) {
        self.cancel_grace(old);
        self.cancel_grace(new);
        let leaving = {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            nodes.remove(new);
            nodes.remove(old).and_then(|entry| {
                let leaving = entry.leaving.then_some(entry.conn_gen);
                nodes.insert(new.to_owned(), entry);
                leaving
            })
        };
        if let Some(conn_gen) = leaving {
            schedule_grace(self.clone(), new.to_owned(), conn_gen, DISCONNECT_GRACE);
        }
        self.renamed.send_modify(|n| *n = n.wrapping_add(1));
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Records a main NATS connection `conn` of `node` that started at `at`, cancelling any pending disconnect
    /// grace deadline. A buffered advisory can repeat a connection already seen in CONNZ.
    fn connect(&self, node: &str, conn: ConnId, at: DateTime<Utc>) -> ConnectionChange {
        self.cancel_grace(node);
        let change = {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            let entry = nodes.entry(node.to_owned()).or_default();
            let was_online = entry.online();
            let added = entry.connections.insert(conn, at).is_none();
            entry.leaving = false;
            entry.conn_gen = entry.conn_gen.wrapping_add(1);
            entry.seen_at(at);
            entry.offline_since = None;
            if !was_online {
                ConnectionChange::CameOnline
            } else if added {
                ConnectionChange::Added
            } else {
                ConnectionChange::Duplicate
            }
        };
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        change
    }

    /// The node whose main NATS connection `conn` is. The broker names a connection that ended by the token its agent had
    /// then, which may be nobody's by now.
    fn of_connection(&self, conn: &ConnId) -> Option<String> {
        let nodes = self.nodes.read().expect("presence lock poisoned");
        let found = nodes
            .iter()
            .find(|(_, seen)| seen.connections.contains_key(conn));
        found.map(|(node, _)| node.clone())
    }

    /// Removes a main NATS connection `conn` for `node`. When the last main connection closes, returns
    /// `Some(conn_gen)` so the caller arms a one-shot [`DISCONNECT_GRACE`] deadline; the node stays on NATS until that
    /// deadline expires, also if it leaves the bus meanwhile.
    pub(crate) fn disconnect(&self, node: &str, conn: &ConnId) -> Option<u64> {
        let mut nodes = self.nodes.write().expect("presence lock poisoned");
        let entry = nodes.get_mut(node)?;
        entry.connections.remove(conn)?;
        if !entry.connections.is_empty() {
            return None;
        }
        entry.leaving = true;
        entry.conn_gen = entry.conn_gen.wrapping_add(1);
        Some(entry.conn_gen)
    }

    /// Records the connection `id` of `node` to the message bus, which the Hub heard of at `at`. The bus can repeat one.
    fn join_bus(&self, node: &str, id: Id, at: DateTime<Utc>) -> ConnectionChange {
        let change = {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            let entry = nodes.entry(node.to_owned()).or_default();
            if entry.bus == Some(id) {
                return ConnectionChange::Duplicate;
            }
            let was_online = entry.online();
            entry.bus = Some(id);
            entry.seen_at(at);
            entry.offline_since = None;
            if was_online {
                ConnectionChange::Added
            } else {
                ConnectionChange::CameOnline
            }
        };
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        change
    }

    /// `node` is not on the message bus any more, as of `at`; none when it was not.
    fn leave_bus(&self, node: &str, at: DateTime<Utc>) -> Option<Departure> {
        let mut nodes = self.nodes.write().expect("presence lock poisoned");
        let departure = nodes.get_mut(node)?.leave_bus(at)?;
        drop(nodes);
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        Some(departure)
    }

    /// No node is on the message bus any more, as of `at`, except those that `stay`. All of them go at once.
    fn clear_bus(
        &self,
        at: DateTime<Utc>,
        stay: impl Fn(&str) -> bool,
    ) -> Vec<(String, Departure)> {
        let mut nodes = self.nodes.write().expect("presence lock poisoned");
        let gone: Vec<_> = nodes
            .iter_mut()
            .filter(|(node, _)| !stay(node))
            .filter_map(|(node, entry)| Some((node.clone(), entry.leave_bus(at)?)))
            .collect();
        drop(nodes);
        if !gone.is_empty() {
            self.changed.send_modify(|n| *n = n.wrapping_add(1));
        }
        gone
    }

    /// Whether `node` went offline at `at` and nothing brought it back since.
    fn offline_as_of(&self, node: &str, at: DateTime<Utc>) -> bool {
        self.seen(node)
            .is_some_and(|seen| !seen.online() && seen.offline_since == Some(at))
    }

    /// Expires a pending disconnect grace deadline if `expected_gen` still matches and no main
    /// connection reconnected in the meantime. Returns whether the node transitioned to offline: one that is on the
    /// message bus did not.
    pub(crate) fn expire_grace(&self, node: &str, expected_gen: u64, at: DateTime<Utc>) -> bool {
        let went_offline = {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            let Some(entry) = nodes.get_mut(node) else {
                return false;
            };
            if entry.conn_gen != expected_gen || !entry.connections.is_empty() || !entry.leaving {
                return false;
            }
            entry.leaving = false;
            if entry.online() {
                return false;
            }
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

    /// Replaces the live connections from a CONNZ snapshot taken at `at`.
    fn reconcile_connz(
        &self,
        snapshot: HashMap<String, Connections>,
        at: DateTime<Utc>,
    ) -> Reconciliation {
        let mut changes = Reconciliation::default();
        {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            for (node, conns) in &snapshot {
                if conns.is_empty() {
                    continue;
                }
                let entry = nodes.entry(node.clone()).or_default();
                let (was_online, was_ready) = (entry.online(), entry.ai_router_direct_ready());
                changes.gained.extend(
                    conns
                        .keys()
                        .filter(|conn| !entry.connections.contains_key(conn))
                        .map(|_| node.clone()),
                );
                entry.connections.clone_from(conns);
                entry.leaving = false;
                entry.conn_gen = entry.conn_gen.wrapping_add(1);
                entry.seen_at(at);
                entry.offline_since = None;
                if !was_online {
                    changes.came_online.push(node.clone());
                } else if entry.ai_router_direct_ready() != was_ready {
                    changes.readiness.push(node.clone());
                }
            }
            for (node, entry) in nodes.iter_mut() {
                // One that is on the message bus alone has nothing to lose on NATS.
                let on_nats = !entry.connections.is_empty() || entry.leaving;
                if on_nats && !snapshot.get(node).is_some_and(|conns| !conns.is_empty()) {
                    let was_ready = entry.ai_router_direct_ready();
                    entry.connections.clear();
                    if entry.ai_router_direct_ready() != was_ready {
                        changes.readiness.push(node.clone());
                    }
                    entry.leaving = true;
                    entry.conn_gen = entry.conn_gen.wrapping_add(1);
                    changes.need_grace.push((node.clone(), entry.conn_gen));
                }
            }
        }
        for (node, conns) in &snapshot {
            if !conns.is_empty() {
                self.cancel_grace(node);
            }
        }
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        changes
    }

    /// Stores admitted agent facts from a `NodeState.agent` that the broker stored, or the bus brought, at `at`. Returns
    /// whether an online node's agent process restarted (`started_at` changed while staying online).
    pub(crate) fn record_agent(
        &self,
        node: &str,
        agent: AgentState,
        at: DateTime<Utc>,
        over: Over,
    ) -> bool {
        let restarted = {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            let entry = nodes.entry(node.to_owned()).or_default();
            let restarted = entry.online()
                && entry
                    .agent
                    .as_ref()
                    .is_some_and(|prev| prev.started_at != agent.started_at);
            let ready = agent.ai_router_direct_ready;
            entry.agent = Some(agent);
            match over {
                Over::Nats => entry.reported = Some((at, ready)),
                Over::Bus { connection } => {
                    entry.bus_reported = connection.map(|connection| (connection, ready));
                }
            }
            // The broker's clock can be ahead of the Hub's.
            entry.seen_at(at.min(Utc::now()));
            restarted
        };
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        restarted
    }

    /// Notes that `node` made a report over the bus at `observed`, on its own clock.
    fn reported_over_bus(&self, node: &str, observed: DateTime<Utc>) {
        let mut nodes = self.nodes.write().expect("presence lock poisoned");
        nodes.entry(node.to_owned()).or_default().bus_observed_at = Some(observed);
    }

    /// Whether `node` made a report over the bus after `observed`, on its own clock.
    fn reported_later_over_bus(&self, node: &str, observed: DateTime<Utc>) -> bool {
        self.seen(node)
            .and_then(|seen| seen.bus_observed_at)
            .is_some_and(|newest| observed < newest)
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

    /// Number of currently tracked live main connections for `node`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn connection_count(&self, node: &str) -> usize {
        self.nodes
            .read()
            .expect("presence lock poisoned")
            .get(node)
            .map_or(0, |s| s.connections.len())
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

    /// Whether the node's agent reported over its present connection that it sends model requests straight to the AI
    /// router. What it said before it lost a connection is no evidence of what it does now, so this is false during the
    /// disconnect grace, and after a reconnect until the next report.
    #[must_use]
    pub fn ai_router_direct_ready(&self, node: &str) -> bool {
        self.seen(node)
            .is_some_and(|presence| presence.ai_router_direct_ready())
    }

    /// The agent facts of a node that is currently online.
    #[must_use]
    pub fn online_agent(&self, node: &str) -> Option<AgentState> {
        self.seen(node).filter(|s| s.online()).and_then(|s| s.agent)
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
            Some(s) if s.online() => Liveness::Online,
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
        self.seen(node).is_some_and(|s| s.online())
    }

    /// The connection of the node's agent that reaches it: the one to the message bus while it is there, or else its newest
    /// main connection over NATS. Another one after every reconnect, also within the disconnect grace; none within it.
    #[must_use]
    pub fn connection(&self, node: &str) -> Option<Connection> {
        self.seen(node)?.connection()
    }

    /// The transport that reaches the node: the message bus while the node is there, whatever NATS has, or else NATS while it
    /// has a live connection of the node. None for a node that is offline, or within its disconnect grace.
    #[must_use]
    pub fn transport(&self, node: &str) -> Option<Transport> {
        self.connection(node)
            .map(|connection| connection.transport())
    }

    /// Whether NATS reaches the node now, whatever the bus has: it has a live main connection there. Not within the disconnect
    /// grace, as a node that moves to the bus does not come back.
    #[must_use]
    pub fn on_nats(&self, node: &str) -> bool {
        self.seen(node)
            .is_some_and(|seen| !seen.connections.is_empty())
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
            ai_router_direct_ready: heartbeat.ai_router_direct_ready,
            hub_public_key: heartbeat.hub_public_key,
            hub_url: None,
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
            entry.reported = Some((at, agent.ai_router_direct_ready));
            entry.agent = Some(agent);
            entry.last_seen = Some(at);
            entry.conn_gen = entry.conn_gen.wrapping_add(1);
            entry.leaving = false;
            if recent {
                entry.connections.insert(ConnId::new("test", 1), at);
                entry.offline_since = None;
            } else {
                entry.connections.clear();
                entry.bus = None;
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

/// Drives the live online-transition path for `node` in tests (matching a main NATS CONNECT
/// advisory), clearing `offline_since`, emitting `node.updated`, and firing ingress catch-up,
/// fleet rollout wake, task capacity/agent-return wake, replica retry, and macOS LAN peer sync.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_come_online(state: &AppState, node: &str, at: DateTime<Utc>) -> db::Result<bool> {
    if db::get_node(node).await?.is_none() {
        return Ok(false);
    }
    Ok(main_connected(state, node, ConnId::new("test", 1), at).await)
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
        ai_router_direct_ready: false,
        hub_public_key: None,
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
        ai_router_direct_ready: false,
        hub_public_key: None,
        hub_url: None,
    }
}

/// Drives the live `NodeState` KV intake path (including `nats_key` check, `(boot_id, seq)`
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
    if connect
        && let Ok(Some(record)) = db::get_node(&node).await
        && record.nats_key.is_some()
    {
        main_connected(state, &node, ConnId::new("test", 1), at).await;
    }
    apply_node_state_bytes(state, (&node, &node), &payload, at, true, Over::Nats).await
}

/// The stream config of the node state KV bucket: one value per key with no max age, so a quiet
/// online node's state stays current and an offline node's last state remains visible until it
/// reconnects or is forgotten. No rollups, so a node's put can never purge another node's key, and
/// no per-message TTL.
fn bucket_config(bucket: &str) -> stream::Config {
    stream::Config {
        name: format!("KV_{bucket}"),
        subjects: vec![kv::key_subject(bucket, ">")],
        max_messages_per_subject: 1,
        max_age: Duration::ZERO,
        storage: stream::StorageType::File,
        num_replicas: 1,
        discard: stream::DiscardPolicy::New,
        allow_direct: true,
        deny_delete: true,
        deny_purge: false,
        allow_rollup: false,
        ..Default::default()
    }
}

/// Makes (or brings up to date) the node state KV bucket.
pub async fn bucket(nats: &async_nats::Client, prefix: &str) -> anyhow::Result<Store> {
    let js = jetstream::new(nats.clone());
    let name = kv::node_state_bucket(prefix);
    js.create_or_update_stream(bucket_config(&name))
        .await
        .map_err(|e| anyhow::anyhow!("make KV bucket {name}: {e}"))?;
    js.get_key_value(&name)
        .await
        .map_err(|e| anyhow::anyhow!("open KV bucket {name}: {e}"))
}

/// Purges what a removed, revoked, or rekeyed node put into the `orbit_node_state` JetStream KV bucket under any of its
/// `tokens` ([`crate::db::node_wire::Wire::ever`]), so its old `NodeState` (including its `seal_key`) cannot be reseeded later.
pub async fn purge_node_state(state: &AppState, tokens: &[String]) -> anyhow::Result<()> {
    let purge = async {
        for token in tokens {
            purge_node_state_on(&state.nats, &state.subject_prefix, token).await?;
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(15), purge)
        .await
        .map_err(|_| anyhow::anyhow!("NATS node state purge timed out"))?
}

pub(crate) async fn purge_node_state_on(
    nats: &async_nats::Client,
    prefix: &str,
    node: &str,
) -> anyhow::Result<()> {
    let server = nats.server_info().server_id;
    anyhow::ensure!(!server.is_empty(), "NATS server is not connected");
    let js = jetstream::new(nats.clone());
    // An earlier Hub also kept the heartbeats that agents from then put.
    for (bucket, subject) in [
        (
            kv::node_state_bucket(prefix),
            kv::node_state_subject(prefix, node),
        ),
        (
            kv::presence_bucket(prefix),
            kv::presence_subject(prefix, node),
        ),
    ] {
        purge_key(&js, &format!("KV_{bucket}"), &subject).await?;
    }
    Ok(())
}

async fn purge_key(
    js: &jetstream::Context,
    stream_name: &str,
    subject: &str,
) -> anyhow::Result<()> {
    let stream = match js.get_stream(stream_name).await {
        Ok(stream) => stream,
        Err(err)
            if matches!(
                err.kind(),
                jetstream::context::GetStreamErrorKind::JetStream(e)
                    if e.error_code() == jetstream::ErrorCode::STREAM_NOT_FOUND
            ) =>
        {
            return Ok(());
        }
        Err(err) => {
            return Err(anyhow::anyhow!("open stream {stream_name}: {err}"));
        }
    };
    stream
        .purge()
        .filter(subject)
        .await
        .map_err(|e| anyhow::anyhow!("purge key {subject}: {e}"))?;
    Ok(())
}

/// A bucket's current values and the stream sequence they were read at: a watch from the next
/// sequence misses nothing.
async fn snapshot(store: &Store) -> anyhow::Result<(Vec<Entry>, u64)> {
    let mut stream = store.stream.clone();
    let last = stream.info().await?.state.last_sequence;
    let keys: Vec<String> = store.keys().await?.try_collect().await?;
    let mut entries = Vec::new();
    for key in keys {
        if let Some(entry) = store.entry(key).await? {
            entries.push(entry);
        }
    }
    Ok((entries, last))
}

/// When the broker stored an entry, on its clock.
fn stored_at(entry: &Entry, now: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp(entry.created.unix_timestamp(), entry.created.nanosecond())
        .unwrap_or(now)
}

// ---- NATS advisory & CONNZ wire payloads ----

#[derive(Debug, Deserialize)]
struct Advisory {
    server: AdvisoryServer,
    client: AdvisoryClient,
}

#[derive(Debug, Deserialize)]
struct AdvisoryServer {
    id: String,
}

#[derive(Debug, Deserialize)]
struct AdvisoryClient {
    id: u64,
    /// When the connection started, on the broker's clock.
    #[serde(default)]
    start: Option<DateTime<Utc>>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Serialize)]
struct ConnzQuery {
    auth: bool,
    offset: usize,
    limit: usize,
}

#[derive(Deserialize)]
struct SystemReply<T> {
    data: Option<T>,
    error: Option<SystemError>,
}

#[derive(Deserialize)]
struct SystemError {
    code: u16,
    description: String,
}

#[derive(Deserialize)]
struct ConnzData {
    #[serde(default)]
    total: usize,
    #[serde(default)]
    connections: Vec<ConnzConnection>,
}

#[derive(Deserialize)]
struct ConnzConnection {
    cid: u64,
    /// When the connection started, on the broker's clock.
    #[serde(default)]
    start: Option<DateTime<Utc>>,
    #[serde(default)]
    name: Option<String>,
    /// The account the connection was admitted to; none while it waits for the auth callout.
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    authorized_user: Option<String>,
    #[serde(default)]
    user: Option<String>,
}

impl ConnzConnection {
    fn nkey(&self) -> Option<&str> {
        self.authorized_user
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| self.user.as_deref().filter(|s| !s.is_empty()))
    }
}

/// Fetches every admitted connection of the broker, in every account, from `$SYS.REQ.SERVER.<server_id>.CONNZ` in pages of
/// `page` (at least 2): its ID, its user, its client name, empty for a client that gave none, and its start.
///
/// The server ID is the one Hub is connected to now: a restarted broker has another.
pub(crate) async fn fetch_connz(
    nats: &async_nats::Client,
    page: usize,
) -> anyhow::Result<Vec<(ConnId, String, String, DateTime<Utc>)>> {
    let server_id = nats.server_info().server_id;
    anyhow::ensure!(!server_id.is_empty(), "NATS server is not connected");
    let subject = format!("{}.{server_id}.CONNZ", nats_proto::SERVER_REQUEST);
    let mut out = Vec::new();
    let mut offset = 0usize;
    let mut last_cid = None;
    loop {
        let payload = serde_json::to_vec(&ConnzQuery {
            auth: true,
            offset,
            limit: page,
        })?;
        let response = nats
            .request(subject.clone(), payload.into())
            .await
            .map_err(|e| anyhow::anyhow!("request {subject}: {e}"))?;
        let reply: SystemReply<ConnzData> = serde_json::from_slice(&response.payload)?;
        if let Some(error) = reply.error {
            anyhow::bail!("NATS CONNZ failed ({}): {}", error.code, error.description);
        }
        let Some(data) = reply.data else {
            anyhow::bail!("NATS CONNZ reply carried no data");
        };
        // Connections come sorted by ID, and each page starts with the last one of the page before. When it does not, a
        // connection closed in between and moved the ones after it, so this page may have skipped one: start over.
        if last_cid.is_some() && data.connections.first().map(|conn| conn.cid) != last_cid {
            out.clear();
            offset = 0;
            last_cid = None;
            continue;
        }
        let end = offset + data.connections.len();
        let repeated = usize::from(last_cid.is_some());
        last_cid = data.connections.last().map(|conn| conn.cid);
        for conn in data.connections.into_iter().skip(repeated) {
            // Before the auth callout admits a connection, its nkey is only a claim.
            if conn.account.as_deref().is_none_or(str::is_empty) {
                continue;
            }
            let Some(nkey) = conn.nkey() else {
                continue;
            };
            out.push((
                ConnId::new(server_id.clone(), conn.cid),
                nkey.to_owned(),
                conn.name.clone().unwrap_or_default(),
                conn.start.unwrap_or_else(Utc::now),
            ));
        }
        if last_cid.is_none() || end >= data.total {
            break;
        }
        offset = end - 1;
    }
    Ok(out)
}

/// Waits until the main agent connection of the node that is one of `tokens` ([`crate::db::node_wire::Wire::ever`]) and whose
/// nkey is `nats_key` is live, at most `within`. It subscribes to the connect advisories before it reads the live connections,
/// so it misses none in between.
///
/// # Errors
/// Fails when the broker does not answer, or the agent does not connect in time.
pub async fn await_agent(
    nats: &async_nats::Client,
    tokens: &[String],
    nats_key: &str,
    within: Duration,
) -> anyhow::Result<()> {
    let wait = async {
        let mut connects = nats.subscribe(nats_proto::CONNECT_ADVISORY).await?;
        nats.flush().await?;
        loop {
            if agent_connected(nats, tokens, nats_key).await? {
                return Ok(());
            }
            anyhow::ensure!(
                connects.next().await.is_some(),
                "the NATS connect advisories ended"
            );
        }
    };
    tokio::time::timeout(within, wait).await.map_err(|_| {
        anyhow::anyhow!(
            "the agent did not connect to NATS as {} within {}s",
            tokens.join(" or "),
            within.as_secs()
        )
    })?
}

/// Whether the main agent connection of the node that is one of `tokens` and whose nkey is `nats_key` is live at the moment.
///
/// # Errors
/// Fails when the broker does not answer.
pub async fn agent_connected(
    nats: &async_nats::Client,
    tokens: &[String],
    nats_key: &str,
) -> anyhow::Result<bool> {
    Ok(fetch_connz(nats, CONNZ_PAGE_LIMIT)
        .await?
        .iter()
        .any(|(_, admitted, name, _)| {
            tokens.iter().any(|token| {
                // The callout names an admitted agent after its token.
                (admitted.strip_prefix("node-") == Some(token) || admitted == nats_key)
                    && is_main_agent_connection(token, name)
            })
        }))
}

/// The client names of the live connections admitted as the user `nkey`, `(unnamed)` for a client that gave none.
///
/// # Errors
/// Fails when the broker does not answer.
pub async fn connected_as(nats: &async_nats::Client, nkey: &str) -> anyhow::Result<Vec<String>> {
    Ok(fetch_connz(nats, CONNZ_PAGE_LIMIT)
        .await?
        .into_iter()
        .filter(|(_, user, _, _)| user == nkey)
        .map(|(_, _, name, _)| {
            if name.is_empty() {
                "(unnamed)".to_owned()
            } else {
                name
            }
        })
        .collect())
}

/// The node whose main agent connection a `(user, client_name)` pair from a NATS advisory or CONNZ record is.
///
/// Hub's auth callout (`crate::nats_auth`) finds each agent's node by its key and stamps `name = "node-<token>"`
/// (`sub = <nkey>`) on the issued user JWT, with the token the node has ([`db::node_wire`]); `nats-server` reports that
/// authenticated username in `client.user` / `authorized_user` (or the `U...` nkey when no `name` claim is set). Both forms
/// are resolved here. A token that is nobody's now, and an unkeyed node, are refused.
async fn resolve_main_node(user: &str, client_name: &str) -> Option<String> {
    let wire = match user.strip_prefix("node-") {
        Some(token) => db::node_wire::named(token).await,
        None => db::node_wire::of_key(user).await,
    };
    let wire = match wire {
        Ok(wire) => wire?,
        Err(err) => {
            tracing::warn!(%err, "lookup node for NATS connection");
            return None;
        }
    };
    if !is_main_agent_connection(&wire.token()?, client_name) {
        return None;
    }
    match db::get_node(&wire.name).await {
        Ok(Some(record)) if record.nats_key.is_some() => Some(record.name),
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(node = %wire.name, %err, "lookup node for NATS connection");
            None
        }
    }
}

/// Arms a one-shot [`DISCONNECT_GRACE`] deadline for `node`. When it fires, if `conn_gen` still
/// matches (no main connection reconnected), marks `node` offline, persists `offline_since` to
/// SQLite, and emits `node.updated`.
fn schedule_grace(presence: Presence, node: String, conn_gen: u64, delay: Duration) {
    let presence_for_task = presence.clone();
    let node_for_task = node.clone();
    let handle = laravel::task::spawn(async move {
        tokio::time::sleep(delay).await;
        // A rename in between ends this task, and begins another under the new name.
        let _names = presence_for_task.names().await;
        let at = Utc::now();
        if presence_for_task.expire_grace(&node_for_task, conn_gen, at) {
            went_offline(&node_for_task, at).await;
        }
    })
    .abort_handle();
    presence.install_grace_handle(node, handle);
}

/// Records that `node` is offline and tells whoever counts on it: clients, and task starts that wait for a Linux node.
async fn went_offline(node: &str, at: DateTime<Utc>) {
    if let Err(err) = db::set_offline_since(node, Some(at)).await {
        tracing::warn!(%node, %err, "persist offline_since");
    }
    node_updated(node).await;
    if instance_node(node).await == Some(InstanceNode::Linux) {
        crate::extensions::spawn_linux_task_capacity_signal().await;
    }
}

pub(crate) async fn apply_connz(
    state: &AppState,
    live: HashMap<String, Connections>,
    queue_events: bool,
    grace: Duration,
) {
    let now = Utc::now();
    let Reconciliation {
        came_online,
        gained,
        need_grace,
        readiness,
    } = state.presence.reconcile_connz(live, now);
    // The startup snapshot can be the only indication of an existing connection.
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
    if queue_events {
        for node in readiness {
            node_updated(&node).await;
        }
    }
}

/// Whether `subject` is exactly `$SYS.ACCOUNT.<account>.CONNECT` (`true`) or
/// `$SYS.ACCOUNT.<account>.DISCONNECT` (`false`); `None` for any other subject.
fn advisory_connects(subject: &str) -> Option<bool> {
    let (account, event) = subject.strip_prefix("$SYS.ACCOUNT.")?.split_once('.')?;
    if !orbit_proto::is_subject_token(account) {
        return None;
    }
    match event {
        "CONNECT" => Some(true),
        "DISCONNECT" => Some(false),
        _ => None,
    }
}

/// Handles one connect or disconnect advisory message of any account.
pub(crate) async fn apply_advisory(
    state: &AppState,
    subject: &str,
    payload: &[u8],
    grace: Duration,
) {
    let Some(is_connect) = advisory_connects(subject) else {
        return;
    };
    let advisory: Advisory = match serde_json::from_slice(payload) {
        Ok(a) => a,
        Err(err) => {
            tracing::warn!(subject, %err, "bad NATS connection advisory");
            return;
        }
    };
    let (Some(user), Some(client_name)) = (
        advisory.client.user.as_deref(),
        advisory.client.name.as_deref(),
    ) else {
        return;
    };
    let conn = ConnId::new(advisory.server.id, advisory.client.id);
    let _names = state.presence.names().await;
    let node = if is_connect {
        resolve_main_node(user, client_name).await
    } else {
        state.presence.of_connection(&conn)
    };
    let Some(node) = node else {
        return;
    };
    let was_ready = state.presence.ai_router_direct_ready(&node);
    let came_online = if is_connect {
        let start = advisory.client.start.unwrap_or_else(Utc::now);
        main_connected(state, &node, conn, start).await
    } else {
        if let Some(conn_gen) = state.presence.disconnect(&node, &conn) {
            schedule_grace(state.presence.clone(), node.clone(), conn_gen, grace);
        }
        false
    };
    // Liveness has its own events. This changes at once, while the node stays online.
    if !came_online && state.presence.ai_router_direct_ready(&node) != was_ready {
        node_updated(&node).await;
    }
}

/// A new connection can restore delivery during grace without changing liveness.
async fn main_connected(state: &AppState, node: &str, conn: ConnId, at: DateTime<Utc>) -> bool {
    let change = state.presence.connect(node, conn, at);
    connected(state, node, change).await
}

/// Does what a new connection of `node` asks for. Answers whether the node came online with it.
async fn connected(state: &AppState, node: &str, change: ConnectionChange) -> bool {
    if change != ConnectionChange::Duplicate {
        state.catalog_ready.node(node);
        db::annotations::Resend::Node(node.to_owned())
            .after_commit()
            .await;
    }
    if change == ConnectionChange::CameOnline && state.presence.is_online(node) {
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
    instance_node_came_online(node).await;
    retry_replicas(state, node);
    sync_cluster_lan(state, node);
    reconcile_mac(state, node);
    state.reconcile_terminals(Some(node));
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

/// Follows NATS connection advisories and the node state KV bucket for the Hub's life.
struct Follower {
    state: AppState,
    node_states: Store,
    grace: Duration,
    connz_page: usize,
}

/// Whether a Mac reports device platforms that are still starting.
fn devices_starting(report: Option<&NodeState>) -> bool {
    use orbit_proto::state::DevicePlatformStatus::Starting;
    report
        .and_then(|report| report.devices)
        .is_some_and(|devices| [devices.ios, devices.android].contains(&Some(Starting)))
}

/// Records `observed`, the state report of `node` stored at `at`. A report that shows the node's
/// settings applied when its last report did not retries the replica refreshes that waited on it,
/// unless it comes from a seed. It compares reports only: a converge receipt that showed them
/// applied first does not hide the change. Answers whether clients were told of a change.
async fn record_state(
    state: &AppState,
    node: &db::Node,
    observed: NodeState,
    at: DateTime<Utc>,
    queue_events: bool,
) -> bool {
    let previous = state.node_states.reported(&node.name);
    if queue_events {
        state.catalog_ready.reported(previous.as_ref(), &observed);
    }
    let applied = crate::converge::settings_applied(&observed, node)
        && !previous
            .as_ref()
            .is_some_and(|before| crate::converge::settings_applied(before, node));
    let lan_ip = (node.platform != "linux")
        .then(|| node.lan_ip.as_deref().and_then(crate::lan::private_host))
        .flatten();
    let was_on_lan = lan_ip.is_some_and(|ip| state.node_states.has_lan_address(&node.name, ip));
    let now_on_lan = lan_ip.is_some_and(|ip| observed.lan_addresses.contains(&ip));
    let templates_changed = node.platform == "macos"
        && previous.as_ref().is_none_or(|before| {
            before.vm_templates != observed.vm_templates
                || before.running_vm_templates != observed.running_vm_templates
                || before.vm_template_clis != observed.vm_template_clis
        });
    let clis_failed = |state: &NodeState| {
        state
            .provider_clis
            .as_ref()
            .is_some_and(|report| report.failed.is_some())
    };
    // A node whose approved provider CLIs fail takes no new copy, and takes them again once they work.
    let clis_changed = clis_failed(&observed) != previous.as_ref().is_some_and(clis_failed);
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
    let unsettled = observed
        .firewall
        .as_ref()
        .map(|held| held.unsettled.clone());
    let changed = state.node_states.record(observed, at);
    if queue_events {
        crate::firewall::snapshot::reported(state, node);
        state.reconcile_terminals(Some(&node.name));
        if let Some(instances) = unsettled.filter(|instances| !instances.is_empty())
            && let Some(settle) = state.hooks.settle_split_grants
        {
            settle(state.clone(), node.name.clone(), instances);
        }
    }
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
        if clis_changed
            && node.platform == "linux"
            && let Err(error) = crate::extensions::linux_task_capacity_changed().await
        {
            tracing::warn!(%error, "could not signal a node's changed provider CLIs");
        }
        node_updated(&node.name).await;
    }
    if applied && queue_events {
        retry_replicas(state, &node.name);
    }
    if queue_events && was_on_lan != now_on_lan {
        refresh_cluster_lan_peers(state, &node.name);
    }
    changed && queue_events
}

/// Reconciles the fleet's desired Cluster LAN peer policy once after a KV seed.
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

/// Connects `node`'s main agent over `conn` in tests, as a connect advisory does, also while it is online.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_connect(state: &AppState, node: &str, conn: ConnId, at: DateTime<Utc>) -> bool {
    main_connected(state, node, conn, at).await
}

/// Ends `node`'s main connection `conn` over NATS in tests. When it was the last one the node is within its disconnect grace,
/// which never ends here.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn test_disconnect(state: &AppState, node: &str, conn: &ConnId) {
    state.presence.disconnect(node, conn);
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
        entry.connections.clear();
        entry.bus = None;
        entry.leaving = true;
        entry.conn_gen = entry.conn_gen.wrapping_add(1);
        entry.conn_gen
    };
    if state.presence.expire_grace(node, conn_gen, at) {
        went_offline(node, at).await;
    }
}

/// Simulates a KV reseed after a watch outage in tests: records `states` with `queue_events = false`
/// (exact same path as `Follower::seed`), then reconciles desired peer policy once.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_reseed_node_states(
    state: &AppState,
    states: Vec<NodeState>,
    at: DateTime<Utc>,
) -> db::Result<()> {
    for observed in states {
        if let Some(node) = db::get_node(&observed.node).await? {
            record_state(state, &node, observed, at, false).await;
        }
    }
    reconcile_vpn_peers(state);
    Ok(())
}

/// Drives the live node state path for `observed` in tests (matching a node state KV put without
/// requiring a `nats_key`).
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_report(
    state: &AppState,
    observed: NodeState,
    at: DateTime<Utc>,
) -> db::Result<()> {
    if let Some(node) = db::get_node(&observed.node).await? {
        record_state(state, &node, observed, at, true).await;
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

/// Processes one raw `NodeState` payload of `from`, a node's name and who the node is to its agent: a KV put the broker stored
/// at `stored`, or a report the bus brought then. Returns whether it was accepted (false if invalid, unknown/unkeyed node, or stale `(boot_id, seq)`).
///
/// The bucket keeps the last put of a node that moved to the bus, and the Hub reads it again whenever it comes back to NATS.
/// That one is from another boot perhaps, which `(boot_id, seq)` takes for a newer one, but never newer than what the node
/// said over the bus.
async fn apply_node_state_bytes(
    state: &AppState,
    from: (&str, &str),
    value: &[u8],
    stored: DateTime<Utc>,
    queue_events: bool,
    over: Over,
) -> bool {
    let taken = take_node_state(state, from, value, stored, queue_events, over).await;
    taken.unwrap_or_else(|err| {
        tracing::error!(%err, "read node for state");
        false
    })
}

/// [`apply_node_state_bytes`].
///
/// # Errors
/// The node's record could not be read, and nothing of the report was taken.
async fn take_node_state(
    state: &AppState,
    (name, key): (&str, &str),
    value: &[u8],
    stored: DateTime<Utc>,
    queue_events: bool,
    over: Over,
) -> db::Result<bool> {
    let mut observed: NodeState = match serde_json::from_slice(value) {
        Ok(s) => s,
        Err(err) => {
            // Its text can quote the report.
            tracing::warn!(node = %key, line = err.line(), column = err.column(), "bad node state");
            return Ok(false);
        }
    };
    if observed.node != key {
        tracing::warn!(key = %key, node = %observed.node, "state node does not match its key");
        return Ok(false);
    }
    // From here on it is about the node by its name, as everything in the Hub.
    name.clone_into(&mut observed.node);
    let known_roles = serde_json::from_slice::<KnownRoles>(value).unwrap_or_default();
    let node_record = match db::get_node(&observed.node).await? {
        Some(n) if n.nats_key.is_some() => n,
        _ => return Ok(false),
    };
    let (presence, observed_at) = (&state.presence, observed.observed_at);
    if over == Over::Nats && presence.reported_later_over_bus(&node_record.name, observed_at) {
        return Ok(false);
    }
    if !state
        .node_states
        .accept_order(&observed.node, observed.boot_id, observed.seq)
    {
        return Ok(false);
    }
    if over != Over::Nats {
        presence.reported_over_bus(&node_record.name, observed_at);
    }
    // Before the seal key, which lets the first orders go out: they carry what the agent says it can take.
    state
        .node_states
        .record_known_roles(&node_record.name, known_roles);
    // The same report over a new connection is news: it confirms what the last connection took along.
    let was_ready = state.presence.ai_router_direct_ready(&node_record.name);
    if let Some(agent) = observed.agent.clone() {
        apply_agent_state(state, &node_record, agent, stored, queue_events, over).await;
    }
    let readiness = state.presence.ai_router_direct_ready(&node_record.name) != was_ready;
    if !observed.instance_power.is_empty() || !observed.vm_observations.is_empty() {
        let state = state.clone();
        let report = observed.clone();
        // An observed wake can wait for Conn revocations. Do not block the presence watch.
        laravel::task::spawn(async move { crate::power_notices::reconcile(&state, &report).await });
    }
    if node_record.platform == "macos" && node_record.agent && !observed.tools.is_empty() {
        let node_name = observed.node.clone();
        let tools = observed.tools.clone();
        let packages = observed.packages.clone();
        let tool_names = observed.tool_names.clone();
        let tool_updates = observed.tool_updates.clone();
        let tool_updates_checked_at = observed.tool_updates_checked_at;
        laravel::task::spawn(async move {
            match db::tools::refresh_macos_observed(
                &node_name,
                &tools,
                &packages,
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
    // The broker's clock can be ahead of the Hub's.
    let at = stored.min(Utc::now());
    let updated = record_state(state, &node_record, observed, at, queue_events).await;
    if readiness && queue_events && !updated {
        node_updated(&node_record.name).await;
    }
    Ok(true)
}

/// Admits `agent` facts from `NodeState.agent` for `node_record`, updating SQLite only on first
/// check-in or when seal key, version, or stable runtime version changes.
async fn apply_agent_state(
    state: &AppState,
    node_record: &db::Node,
    agent: AgentState,
    at: DateTime<Utc>,
    queue_events: bool,
    over: Over,
) {
    if !seal::contributory(&agent.seal_key) {
        tracing::warn!(node = %node_record.name, "node state with an unusable seal key ignored");
        return;
    }
    let admitted = node_record.seal_key.is_some()
        && state
            .presence
            .last_agent(&node_record.name)
            .is_some_and(|k| {
                k.seal_key == agent.seal_key
                    && k.version == agent.version
                    && (stable_runtime(&agent).is_none()
                        || stable_runtime(&k) == stable_runtime(&agent))
            });
    let seal = if admitted {
        SealKeyRecord::Same
    } else {
        let Some(seal) = admit(&node_record.name, &agent).await else {
            return;
        };
        seal
    };
    let restarted = state
        .presence
        .record_agent(&node_record.name, agent, at, over);
    if restarted || seal == SealKeyRecord::Recorded {
        state.catalog_ready.node(&node_record.name);
    }
    if restarted && queue_events {
        let node = node_record.name.clone();
        laravel::task::spawn(async move {
            if instance_node(&node).await.is_some() {
                crate::extensions::spawn_node_agent_returned(node).await;
            }
        });
    }
    if seal == SealKeyRecord::Recorded && node_record.platform == "macos" && node_record.agent {
        // Linux dispatches convergence after setup and role application.
        let node = node_record.name.clone();
        laravel::task::spawn(async move { crate::extensions::node_converged(&node).await });
    }
}

impl Follower {
    /// Takes one node state entry from a node the Hub knows. A seed (`queue_events` false)
    /// wakes nothing.
    async fn node_state(&self, entry: Entry, queue_events: bool) {
        let _names = self.state.presence.names().await;
        let node = match db::node_wire::named(&entry.key).await {
            Ok(Some(node)) => node.name,
            // Left by a node that is gone, or that is somebody else on NATS now.
            Ok(None) => return,
            Err(err) => {
                tracing::error!(%err, key = %entry.key, "read node for state");
                return;
            }
        };
        if entry.operation != Operation::Put {
            let was_on_lan = if queue_events {
                match db::get_node(&node).await {
                    Ok(Some(node)) if node.platform != "linux" => node
                        .lan_ip
                        .as_deref()
                        .and_then(crate::lan::private_host)
                        .is_some_and(|ip| self.state.node_states.has_lan_address(&node.name, ip)),
                    _ => false,
                }
            } else {
                false
            };
            self.state.node_states.forget(&node);
            if was_on_lan {
                refresh_cluster_lan_peers(&self.state, &node);
            }
            return;
        }
        let at = stored_at(&entry, Utc::now());
        let (from, value) = ((node.as_str(), entry.key.as_str()), &entry.value);
        apply_node_state_bytes(&self.state, from, value, at, queue_events, Over::Nats).await;
    }

    /// Subscribes to NATS connection advisories FIRST, then takes a CONNZ snapshot and reconciles
    /// the online set from it, then seeds `NodeState` from KV.
    async fn seed(&mut self, queue_events: bool) -> anyhow::Result<(async_nats::Subscriber, u64)> {
        // Subscribe BEFORE CONNZ so no connect/disconnect occurring during the snapshot is missed.
        let advisories = self
            .state
            .nats
            .subscribe(nats_proto::ACCOUNT_ADVISORY_WILDCARD)
            .await?;
        self.state.nats.flush().await?;

        let raw = fetch_connz(&self.state.nats, self.connz_page).await?;
        let names = self.state.presence.names().await;
        let mut live: HashMap<String, Connections> = HashMap::new();
        for (conn, user, client_name, start) in raw {
            if let Some(node) = resolve_main_node(&user, &client_name).await {
                live.entry(node).or_default().insert(conn, start);
            }
        }
        apply_connz(&self.state, live, queue_events, self.grace).await;
        drop(names);

        let (entries, state_seq) = snapshot(&self.node_states).await?;
        for entry in entries {
            self.node_state(entry, queue_events).await;
        }
        if queue_events {
            reconcile_vpn_peers(&self.state);
        }
        Ok((advisories, state_seq))
    }

    /// Follows NATS connection advisories and the node state KV bucket until a stream ends or Hub
    /// reconnects to NATS.
    async fn follow(
        &mut self,
        mut advisories: async_nats::Subscriber,
        state_seq: u64,
        nats_connection: &mut watch::Receiver<(u64, bool)>,
    ) -> anyhow::Result<()> {
        let mut states = self
            .node_states
            .watch_all_from_revision(state_seq + 1)
            .await?;
        loop {
            tokio::select! {
                msg = advisories.next() => {
                    let msg = msg.ok_or_else(|| anyhow::anyhow!("NATS advisory subscription ended"))?;
                    apply_advisory(&self.state, &msg.subject, &msg.payload, self.grace).await;
                }
                entry = states.next() => {
                    let entry = entry.ok_or_else(|| anyhow::anyhow!("node state watch ended"))??;
                    self.node_state(entry, true).await;
                }
                changed = nats_connection.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    let (_, connected) = *nats_connection.borrow_and_update();
                    if connected {
                        tracing::info!("Hub NATS reconnected; reseeding presence and node state");
                        return Ok(());
                    }
                }
            }
        }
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

/// Admits known nodes with a NATS key and records their initial seal key and changed agent version.
async fn admit(node: &str, agent: &AgentState) -> Option<SealKeyRecord> {
    match db::admit_presence(node, &agent.seal_key, &agent.version, stable_runtime(agent)).await {
        Ok(Some(SealKeyRecord::Recorded)) => {
            tracing::info!(node, "seal key recorded");
            Some(SealKeyRecord::Recorded)
        }
        Ok(Some(SealKeyRecord::Different)) => {
            tracing::warn!(
                node,
                "node state carries another seal key than the one recorded; orders stay sealed to the recorded key (issue new credentials to change it)"
            );
            Some(SealKeyRecord::Different)
        }
        Ok(Some(seal)) => Some(seal),
        Ok(None) => {
            tracing::debug!(node, "node state from unknown or unkeyed node ignored");
            None
        }
        Err(err) => {
            tracing::error!(%err, node, "admit node state");
            None
        }
    }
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

/// The agent of a node with Instances is back: a Linux task node frees task capacity, and every kind tells extensions, so what
/// failed on it while it was offline retries, such as a macOS task start or the read of a production release.
async fn instance_node_came_online(node: &str) {
    match instance_node(node).await {
        Some(InstanceNode::Linux) => {
            crate::extensions::spawn_linux_task_capacity_signal().await;
            crate::extensions::spawn_node_agent_returned(node.to_owned()).await;
        }
        Some(InstanceNode::Mac | InstanceNode::Production) => {
            crate::extensions::spawn_node_agent_returned(node.to_owned()).await;
        }
        None => {}
    }
}

/// Where Instances run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstanceNode {
    /// A Linux node with an agent and an active `app-dev` role, which runs task Instances.
    Linux,
    /// A Linux node with an agent and an active `app-prod` role alone. No task Instance runs there.
    Production,
    /// A macOS node, a task runner's host.
    Mac,
}

/// Whether `node` runs Instances, and which kind of node it is.
async fn instance_node(node: &str) -> Option<InstanceNode> {
    match db::get_node(node).await {
        Ok(Some(n)) if n.platform == "macos" => Some(InstanceNode::Mac),
        Ok(Some(n)) if n.agent && n.platform == "linux" => {
            let serves = |role: &str| {
                let mut roles = n.roles.iter();
                roles.any(|r| r.role == role && r.status == "active")
            };
            if serves("app-dev") {
                Some(InstanceNode::Linux)
            } else {
                serves("app-prod").then_some(InstanceNode::Production)
            }
        }
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(%node, %err, "read node after coming online");
            None
        }
    }
}

/// Short backoff for retrying presence/state seeding on transient failure (0.5, 1, 2, 4, 8 s).
const RETRY_BACKOFF: &[Duration] = &[
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// Maximum time [`start`] spends retrying the initial advisory subscribe + CONNZ seed before
/// failing startup (kept inside the release swap's 30 s health deadline so a misordered rollout
/// fails `/health` and rolls back instead of booting with every node offline).
const STARTUP_SEED_TIMEOUT: Duration = Duration::from_secs(20);

/// How long to wait before the next try after `attempt` failed ones.
#[must_use]
pub fn retry_delay(attempt: usize) -> Duration {
    RETRY_BACKOFF[attempt.min(RETRY_BACKOFF.len() - 1)]
}

/// Waits for `delay` before the next try, waking early if Hub's NATS connection reconnects.
/// Returns `false` if the connection watch sender was dropped.
pub async fn wait_retry(
    delay: Duration,
    nats_connection: &mut watch::Receiver<(u64, bool)>,
) -> bool {
    let deadline = tokio::time::Instant::now() + delay;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => return true,
            changed = nats_connection.changed() => {
                if changed.is_err() {
                    return false;
                }
                let (_, connected) = *nats_connection.borrow_and_update();
                if connected {
                    return true;
                }
            }
        }
    }
}

/// Creates the node state KV bucket, subscribes to NATS connection advisories, and seeds live
/// presence from CONNZ and node states from KV before answering, then follows both until the
/// Hub stops.
///
/// Retries the initial subscribe + CONNZ seed with short backoff (`0.5, 1, 2, 4, 8 s`) for up to
/// [`STARTUP_SEED_TIMEOUT`]; if seeding still fails, returns the error so the Hub fails
/// `/health` and the release rolls back. After startup succeeds, re-subscribes and re-seeds on
/// every Hub NATS reconnect or stream interruption using the same short backoff.
pub async fn start(state: &AppState) -> anyhow::Result<()> {
    start_with(state, DISCONNECT_GRACE, CONNZ_PAGE_LIMIT).await
}

async fn start_with(state: &AppState, grace: Duration, connz_page: usize) -> anyhow::Result<()> {
    let node_states = bucket(&state.nats, &state.subject_prefix).await?;
    let mut nats_connection = state.nats_connection.subscribe();
    let mut follower = Follower {
        state: state.clone(),
        node_states,
        grace,
        connz_page,
    };
    let initial = {
        let deadline = tokio::time::Instant::now() + STARTUP_SEED_TIMEOUT;
        let mut attempt = 0usize;
        loop {
            // Mark the current connection state seen before seeding so a reconnect during or after
            // seed triggers a fresh CONNZ snapshot.
            let _ = nats_connection.borrow_and_update();
            let seeded = match tokio::time::timeout_at(deadline, follower.seed(false)).await {
                Ok(result) => result,
                Err(_) => Err(anyhow::anyhow!(
                    "presence advisory/CONNZ seed timed out after {}s",
                    STARTUP_SEED_TIMEOUT.as_secs()
                )),
            };
            match seeded {
                Ok(seeded) => break seeded,
                Err(err) => {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let delay = retry_delay(attempt);
                    if delay >= remaining {
                        return Err(err);
                    }
                    attempt = attempt.saturating_add(1);
                    tracing::warn!(
                        %err,
                        retry_secs = delay.as_secs_f64(),
                        "presence advisory/CONNZ seed failed at startup; retrying"
                    );
                    if !wait_retry(delay, &mut nats_connection).await {
                        return Err(err);
                    }
                }
            }
        }
    };
    laravel::task::spawn(async move {
        let mut from = Some(initial);
        loop {
            if let Some((advisories, state_seq)) = from.take()
                && let Err(err) = follower
                    .follow(advisories, state_seq, &mut nats_connection)
                    .await
            {
                tracing::warn!(%err, "presence/state watch lost; seeding again");
            }
            let mut attempt = 0usize;
            from = Some(loop {
                let _ = nats_connection.borrow_and_update();
                match follower.seed(true).await {
                    Ok(seeded) => break seeded,
                    Err(err) => {
                        let delay = retry_delay(attempt);
                        attempt = attempt.saturating_add(1);
                        tracing::warn!(
                            %err,
                            retry_secs = delay.as_secs_f64(),
                            "seed from NATS CONNZ/KV failed; retrying"
                        );
                        if !wait_retry(delay, &mut nats_connection).await {
                            return;
                        }
                    }
                }
            });
        }
    });
    Ok(())
}

/// Takes the nodes' states over the message bus from now on.
pub fn answer_nodes(state: &AppState) {
    let app = state.clone();
    state.asks.on(ask::STATE, move |node: String, payload| {
        let state = app.clone();
        async move {
            let report: NodeState = crate::asks::read(&payload)?;
            // A node that was renamed since it was found by its identity is not found here, and tells it again.
            let _names = state.presence.names().await;
            let id = db::node_ids::require(&node).await?.to_string();
            if report.node != id {
                let why = "the report is about another node";
                return Err(orbit_bus_proto::Refusal::new(crate::asks::INVALID, why).into());
            }
            // An older report than the one the Hub has is no error of the node. One the Hub could not take comes again: unlike
            // NATS, the bus keeps no copy.
            let over = Over::Bus {
                connection: ask::state_connection(&payload),
            };
            take_node_state(&state, (&node, &id), &payload, Utc::now(), true, over).await?;
            Ok::<_, crate::asks::Failure>(())
        }
    });
}

/// Notes that `node` connected to the message bus with `id`.
fn join_bus(presence: &Presence, node: String, id: Id) -> BusChange {
    let was_ready = presence.ai_router_direct_ready(&node);
    let change = presence.join_bus(&node, id, Utc::now());
    let readiness = presence.ai_router_direct_ready(&node) != was_ready;
    let what = BusEvent::Joined { change, readiness };
    BusChange { node, what }
}

/// Notes that nobody is on the message bus any more, except those that `stay`.
fn clear_bus(presence: &Presence, stay: impl Fn(&str) -> bool) -> Vec<BusChange> {
    let gone = presence.clear_bus(Utc::now(), stay).into_iter();
    gone.map(|(node, departure)| BusChange {
        node,
        what: BusEvent::Left(departure),
    })
    .collect()
}

/// Writes down what the bus said of a node, and tells it. By then it may be over: a node that is back is not written down as
/// offline, and one that is gone again brings nobody work.
async fn tell_bus_change(state: &AppState, BusChange { node, what }: BusChange) {
    let node = node.as_str();
    let readiness = match what {
        BusEvent::Joined { change, readiness } => {
            match db::get_node(node).await {
                Ok(Some(record)) if record.nats_key.is_some() => {}
                // The bus lets in only whom the Hub names, so the node lost its place since. It is nobody's connection.
                Ok(_) => {
                    state.presence.leave_bus(node, Utc::now());
                    return;
                }
                Err(error) => {
                    // Left out, it would be offline until it connects again.
                    tracing::warn!(%node, %error, "cannot look up a node on the message bus");
                }
            }
            !connected(state, node, change).await && readiness
        }
        BusEvent::Left(Departure::Offline(at)) => {
            if state.presence.offline_as_of(node, at) {
                went_offline(node, at).await;
            }
            false
        }
        BusEvent::Left(Departure::Stays { readiness }) => readiness,
    };
    if readiness {
        node_updated(node).await;
    }
}

/// What the bus tells of who is there, over one connection of the Hub after another. It takes all of it at once in memory, and
/// answers what is left to do. The caller holds [`Presence::names`].
struct BusView {
    /// The Hub's connection that the view is about.
    over: Option<Id>,
    /// Everybody who is there, while the bus still tells it.
    all: Option<HashMap<String, Id>>,
    /// The connection ended, and what still comes is from before.
    stale: bool,
}

impl BusView {
    /// A view that begins anew over the connection `over`. Without one that connection ended already.
    fn new(over: Option<Id>) -> Self {
        Self {
            over,
            all: Some(HashMap::new()),
            stale: over.is_none(),
        }
    }

    /// Nodes have other names now, by the ones they had.
    fn renamed(&mut self, names: &HashMap<String, String>) {
        if let Some(all) = self.all.take() {
            let now = |node: String| names.get(&node).cloned().unwrap_or(node);
            self.all = Some(all.into_iter().map(|(node, id)| (now(node), id)).collect());
        }
    }

    /// Takes that the Hub's connection is `now`. When that is another one than the view is about, everybody in it is gone.
    fn connection(&mut self, presence: &Presence, now: Option<Id>) -> Vec<BusChange> {
        if self.stale || now == self.over {
            return Vec::new();
        }
        self.stale = true;
        clear_bus(presence, |_| false)
    }

    fn take(
        &mut self,
        presence: &Presence,
        event: Event<OnBus>,
        now: Option<Id>,
    ) -> Vec<BusChange> {
        match event {
            Event::Interrupted => *self = Self::new(now),
            _ if self.stale => {}
            Event::Item(OnBus {
                node,
                connection_id,
            }) => match (&mut self.all, connection_id) {
                (Some(all), Some(id)) => drop(all.insert(node, id)),
                (Some(all), None) => drop(all.remove(&node)),
                (None, Some(id)) => return vec![join_bus(presence, node, id)],
                (None, None) => {
                    let departure = presence.leave_bus(&node, Utc::now());
                    let left = departure.map(|departure| BusChange {
                        node,
                        what: BusEvent::Left(departure),
                    });
                    return left.into_iter().collect();
                }
            },
            Event::Current => {
                if let Some(all) = self.all.take() {
                    let mut changes = clear_bus(presence, |node| all.contains_key(node));
                    let there = all.into_iter();
                    changes.extend(there.map(|(node, id)| join_bus(presence, node, id)));
                    return changes;
                }
            }
        }
        Vec::new()
    }
}

/// Follows who is on the message bus until the caller gives `bus` up with `stop`. Then nobody counts as being there any more.
/// Only the bus's part of the view depends on it.
///
/// Wait for its end instead of dropping it: a node that came or went is recorded and told to everybody, or neither.
pub async fn follow_bus(state: &AppState, bus: &Client, stop: impl Future<Output = ()>) {
    let (changes, mut queued) = mpsc::unbounded_channel();
    // The view never waits for the records or for whoever hears of a change. Otherwise a connection that is gone would count
    // until everything before it is written down.
    let tell = async {
        while let Some((change, _names)) = queued.recv().await {
            tell_bus_change(state, change).await;
        }
    };
    let follow = async move {
        let mut stop = std::pin::pin!(stop);
        // A node keeps its name until everything is told of it.
        let tell = |new: Vec<BusChange>, names: Names| {
            let names = Arc::new(names);
            for change in new {
                // Its end outlives this.
                let _ = changes.send((change, Arc::clone(&names)));
            }
        };
        loop {
            let ended = follow_feed(&state.presence, bus, stop.as_mut(), &tell).await;
            let names = state.presence.names().await;
            tell(clear_bus(&state.presence, |_| false), names);
            let Err(error) = ended else { return };
            tracing::warn!(%error, "the message bus does not tell who is there; asking again");
            tokio::select! {
                () = &mut stop => return,
                () = tokio::time::sleep(BUS_RETRY) => {}
            }
        }
    };
    tokio::join!(follow, tell);
}

/// `event` with the node's name in place of its identity, by which the bus knows it. `names` keeps that of each node that came,
/// so one that goes, or loses its place in the records first, goes at once. None for a node that is not in the records: the
/// bus lets in only whom the Hub names, so it lost its place since.
///
/// # Errors
/// The records cannot be read. The caller asks the bus anew, as the node would be left out otherwise.
async fn named(
    names: &mut HashMap<String, String>,
    event: Event<OnBus>,
) -> Result<Option<Event<OnBus>>, Error> {
    let Event::Item(OnBus {
        node: id,
        connection_id,
    }) = event
    else {
        return Ok(Some(event));
    };
    let node = match (connection_id, names.get(&id)) {
        (None, Some(name)) => name.clone(),
        (None, None) => return Ok(None),
        (Some(_), _) => {
            let name = match id.parse() {
                Ok(id) => db::node_ids::name(id).await,
                Err(_) => Ok(None),
            };
            let name = name.map_err(|error| {
                tracing::warn!(node = %id, %error, "cannot look up a node on the message bus");
                Error::Lost("the Hub cannot read its records".into())
            })?;
            let Some(name) = name else { return Ok(None) };
            names.insert(id, name.clone());
            name
        }
    };
    Ok(Some(Event::Item(OnBus {
        node,
        connection_id,
    })))
}

/// Gives the nodes in `names` and `view` the names they have now, once any node was renamed. The caller holds [`Presence::names`].
///
/// # Errors
/// As [`named`].
async fn follow_renames(
    renames: &mut watch::Receiver<u64>,
    names: &mut HashMap<String, String>,
    view: &mut BusView,
) -> Result<(), Error> {
    if !renames.has_changed().unwrap_or(false) {
        return Ok(());
    }
    let mut renamed = HashMap::new();
    for (id, name) in names.iter_mut() {
        let Ok(node) = id.parse() else { continue };
        let now = db::node_ids::name(node).await.map_err(|error| {
            tracing::warn!(node = %id, %error, "cannot look up a node on the message bus");
            Error::Lost("the Hub cannot read its records".into())
        })?;
        // One that is gone from the records keeps its last name, under which it leaves.
        if let Some(now) = now.filter(|now| now != name) {
            renamed.insert(std::mem::replace(name, now.clone()), now);
        }
    }
    view.renamed(&renamed);
    renames.mark_unchanged();
    Ok(())
}

/// Follows until `stop`.
async fn follow_feed(
    presence: &Presence,
    bus: &Client,
    mut stop: std::pin::Pin<&mut impl Future<Output = ()>>,
    tell: &impl Fn(Vec<BusChange>, Names),
) -> Result<(), Error> {
    let connection = |status: &Status| status.connected.as_ref().map(|c| c.connection_id);
    let mut status = bus.status();
    let mut feed = tokio::select! {
        () = &mut stop => return Ok(()),
        feed = bus.watch_presence() => feed?,
    };
    let mut view = BusView::new(connection(&status.borrow_and_update()));
    let mut names = HashMap::new();
    let mut renames = presence.renames();
    loop {
        tokio::select! {
            // The Hub learns that it lost the bus before it learns anything over the next connection.
            biased;
            () = &mut stop => return Ok(()),
            changed = status.changed() => {
                changed.map_err(|_| Error::Lost("the client ended".into()))?;
                let held = presence.names().await;
                let now = connection(&status.borrow_and_update());
                tell(view.connection(presence, now), held);
            }
            event = feed.next() => {
                let event = event?;
                let held = presence.names().await;
                follow_renames(&mut renames, &mut names, &mut view).await?;
                let Some(event) = named(&mut names, event).await? else {
                    continue;
                };
                let now = connection(&status.borrow());
                tell(view.take(presence, event, now), held);
            }
        }
    }
}

/// Tests: the bus says that `node` has the connection `id`, or none any more.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_bus(state: &AppState, node: &str, id: Option<u8>) {
    let change = match id {
        Some(id) => Some(join_bus(&state.presence, node.to_owned(), Id([id; 16]))),
        None => {
            let departure = state.presence.leave_bus(node, Utc::now());
            departure.map(|departure| BusChange {
                node: node.to_owned(),
                what: BusEvent::Left(departure),
            })
        }
    };
    if let Some(change) = change {
        tell_bus_change(state, change).await;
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
            broker: None,
            dns_resolution: None,
            node: node.into(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tool_names: BTreeMap::new(),
            tool_updates: BTreeMap::new(),
            tool_updates_checked_at: None,
            packages: Default::default(),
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
            remote_control_terminal: None,
            remote_control_terminal_digest: None,
            vm_templates: Vec::new(),
            database_sizes: None,
            running_vm_templates: Vec::new(),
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
    fn retry_backoff_is_short_and_bounded() {
        let got: Vec<u128> = (0..7)
            .map(|attempt| retry_delay(attempt).as_millis())
            .collect();
        assert_eq!(got, vec![500, 1000, 2000, 4000, 8000, 8000, 8000]);
        assert!(STARTUP_SEED_TIMEOUT <= Duration::from_secs(20));
    }

    #[test]
    fn advisories_of_any_account_have_exactly_four_tokens() {
        for account in ["ORBIT", "NODE_a"] {
            for (event, connects) in [("CONNECT", true), ("DISCONNECT", false)] {
                assert_eq!(
                    advisory_connects(&format!("$SYS.ACCOUNT.{account}.{event}")),
                    Some(connects)
                );
            }
        }
        for malformed in [
            "",
            "$SYS.ACCOUNT",
            "$SYS.ACCOUNT.CONNECT",
            "$SYS.ACCOUNT..CONNECT",
            "$SYS.ACCOUNT.*.CONNECT",
            "$SYS.ACCOUNT.>.CONNECT",
            "$SYS.ACCOUNT.NODE a.CONNECT",
            "$SYS.ACCOUNT.NODE_a.",
            "$SYS.ACCOUNT.NODE_a.CONNECT.",
            "$SYS.ACCOUNT.NODE_a.CONNECT.x",
            "$SYS.ACCOUNT.NODE_a.x.CONNECT",
            "$SYS.ACCOUNT.NODE_a.CONNS",
            "$SYS.ACCOUNT.NODE_a.connect",
            "$SYS.SERVER.NODE_a.CONNECT",
            "x.$SYS.ACCOUNT.NODE_a.CONNECT",
        ] {
            assert_eq!(advisory_connects(malformed), None, "{malformed:?}");
        }
    }

    #[test]
    fn main_connection_filter_and_counting() {
        // Linux and macOS main agent client names match only their own node.
        assert!(is_main_agent_connection("beast", "orbit-agent beast"));
        assert!(is_main_agent_connection("nick", "orbit-agent-nick"));
        assert!(!is_main_agent_connection("beast", "orbit-agent shark"));
        assert!(!is_main_agent_connection("nick", "orbit-agent-mini"));
        // Secondary connections opened by the agent never count.
        assert!(!is_main_agent_connection(
            "beast",
            "orbit-agent model forwarder"
        ));
        assert!(!is_main_agent_connection(
            "beast",
            "orbit-agent websocket-apps"
        ));
        assert!(!is_main_agent_connection("beast", "orbit-agent-switch"));
        // A token has no space, so no other connection of the agent can be taken for a node's main one.
        for purpose in orbit_proto::identity::PURPOSES {
            let side = orbit_proto::identity::side_client("beast", purpose);
            assert!(!is_main_agent_connection("beast", &side));
            let named = side.strip_prefix("orbit-agent ").unwrap();
            assert!(!orbit_proto::is_subject_token(named));
        }
        for side in orbit_proto::identity::UNNAMED_CLIENTS {
            assert!(!is_main_agent_connection("beast", side));
        }
        assert!(!is_main_agent_connection("beast", "orbit-hub"));
        assert!(!is_main_agent_connection("beast", ""));

        // Multiple overlapping main connections keep the node online until the last one closes.
        let p = Presence::default();
        let now = Utc::now();
        let c1 = ConnId::new("S1", 1);
        let c2 = ConnId::new("S1", 2);
        assert_eq!(
            p.connect("beast", c1.clone(), now),
            ConnectionChange::CameOnline
        );
        assert_eq!(p.connection_count("beast"), 1);
        assert_eq!(p.connect("beast", c2.clone(), now), ConnectionChange::Added);
        assert_eq!(p.connection_count("beast"), 2);
        // Duplicate connect for same cid is idempotent.
        assert_eq!(
            p.connect("beast", c2.clone(), now),
            ConnectionChange::Duplicate
        );
        assert_eq!(p.connection_count("beast"), 2);
        // Closing one of two does not arm grace.
        assert_eq!(p.disconnect("beast", &c1), None);
        assert!(p.is_online("beast"));
        assert_eq!(p.connection_count("beast"), 1);
        // Closing an unknown cid is a no-op.
        assert_eq!(p.disconnect("beast", &ConnId::new("S1", 99)), None);
        // Closing the last main connection arms grace, keeping the node online until expiry.
        let generation = p
            .disconnect("beast", &c2)
            .expect("last connection arms grace");
        assert!(p.is_online("beast"));
        assert_eq!(p.connection_count("beast"), 0);
        // Expiring with the matching generation transitions to offline.
        assert!(p.expire_grace("beast", generation, now));
        assert!(!p.is_online("beast"));
        assert_eq!(
            p.liveness("beast", Some(true)),
            Liveness::Offline { since: Some(now) }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ten_second_grace_is_cancelled_by_a_reconnect() {
        let p = Presence::default();
        let now = Utc::now();
        let c1 = ConnId::new("S1", 10);
        let c2 = ConnId::new("S1", 11);

        assert_eq!(
            p.connect("a", c1.clone(), now),
            ConnectionChange::CameOnline
        );
        let generation = p.disconnect("a", &c1).expect("grace armed");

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
        assert_eq!(
            p.connect("a", c2.clone(), Utc::now()),
            ConnectionChange::Added
        );

        // Advance well past the original 10 s deadline: node remains online, and stale gen is rejected.
        tokio::time::advance(Duration::from_secs(15)).await;
        tokio::task::yield_now().await;
        assert!(p.is_online("a"));
        assert!(!p.expire_grace("a", generation, Utc::now()));
        assert!(p.is_online("a"));

        // Now disconnect c2 and let the full 10 s elapse without reconnecting: goes offline once.
        let gen2 = p.disconnect("a", &c2).expect("second grace armed");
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

    /// A node that is renamed between two connections of its agent waits for the next one under its new name, and is offline
    /// under that when none comes. The deadline under its former name never meets the node that has that by then.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_rename_takes_the_grace_along() {
        let p = Presence::default();
        let conn = ConnId::new("S1", 10);
        p.connect("a", conn.clone(), Utc::now());
        let conn_gen = p.disconnect("a", &conn).expect("grace armed");
        let renaming = p.renaming().await;
        // It is over while the rename runs, and waits for that.
        schedule_grace(p.clone(), "a".into(), conn_gen, Duration::ZERO);
        tokio::time::sleep(Duration::from_millis(50)).await;
        p.rename("a", "b");
        p.connect("a", ConnId::new("S1", 11), Utc::now());
        drop(renaming);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(p.is_online("a") && p.is_online("b"));
        let armed: Vec<String> = p.grace.lock().unwrap().keys().cloned().collect();
        assert_eq!(armed, ["b"]);
        assert!(p.expire_grace("b", conn_gen, Utc::now()));
        assert!(p.is_online("a") && !p.is_online("b"));
    }

    const NATS: Option<Transport> = Some(Transport::Nats);
    const BUS: Option<Transport> = Some(Transport::Bus);

    #[test]
    fn a_node_is_online_on_either_transport_and_the_bus_reaches_it_first() {
        let (p, now) = (Presence::default(), Utc::now());
        let nats = ConnId::new("S1", 1);
        let [first, second] = [Id([1; 16]), Id([2; 16])];
        assert_eq!((p.is_online("a"), p.transport("a")), (false, None));

        // The bus alone.
        assert_eq!(p.join_bus("a", first, now), ConnectionChange::CameOnline);
        assert_eq!(p.join_bus("a", first, now), ConnectionChange::Duplicate);
        assert_eq!((p.is_online("a"), p.transport("a")), (true, BUS));
        // Both, in whichever order they came.
        assert_eq!(
            p.connect("a", nats.clone(), now),
            ConnectionChange::Added,
            "it was online"
        );
        assert_eq!(p.transport("a"), BUS);
        assert_eq!(p.join_bus("a", second, now), ConnectionChange::Added);
        assert_eq!(p.connection("a"), Some(Connection::Bus(second)));
        // The bus goes: NATS has it still, at once.
        let stays = Some(Departure::Stays { readiness: false });
        assert_eq!(p.leave_bus("a", now), stays);
        assert_eq!((p.is_online("a"), p.transport("a")), (true, NATS));
        assert_eq!(p.connection("a"), Some(Connection::Nats(nats.clone())));
        assert_eq!(p.leave_bus("a", now), None, "it is not there any more");
        // NATS alone, and then the bus takes over.
        assert_eq!(p.join_bus("a", first, now), ConnectionChange::Added);
        assert_eq!(p.transport("a"), BUS);
        // NATS goes, and its grace ends: the node never was offline.
        let generation = p.disconnect("a", &nats).unwrap();
        assert!(!p.expire_grace("a", generation, now));
        assert_eq!((p.is_online("a"), p.transport("a")), (true, BUS));
        // The bus goes too: nobody has it, and it waits for nothing.
        assert_eq!(p.leave_bus("a", now), Some(Departure::Offline(now)));
        assert_eq!((p.is_online("a"), p.transport("a")), (false, None));
        let offline = Liveness::Offline { since: Some(now) };
        assert_eq!(p.liveness("a", Some(true)), offline);
    }

    /// An agent's NATS connection starts anew each hour. The bus going at that moment does not take the node offline.
    #[test]
    fn a_node_that_leaves_the_bus_keeps_its_grace_on_nats() {
        let (p, now) = (Presence::default(), Utc::now());
        let conn = ConnId::new("S1", 1);
        p.connect("a", conn.clone(), now);
        p.join_bus("a", Id([1; 16]), now);
        let generation = p.disconnect("a", &conn).unwrap();
        let stays = Some(Departure::Stays { readiness: false });
        assert_eq!(p.leave_bus("a", now), stays);
        assert_eq!((p.is_online("a"), p.transport("a")), (true, None));
        assert!(p.expire_grace("a", generation, now));
        assert!(!p.is_online("a"));
    }

    /// The Hub comes back to NATS and reads who is there: that says nothing about a node on the bus.
    #[test]
    fn a_nats_snapshot_leaves_the_bus_alone() {
        let (p, now) = (Presence::default(), Utc::now());
        p.join_bus("moved", Id([1; 16]), now);
        p.join_bus("both", Id([2; 16]), now);
        p.connect("both", ConnId::new("S1", 1), now);
        let changes = p.reconcile_connz(HashMap::new(), now);
        let [(node, generation)] = &changes.need_grace[..] else {
            panic!("only one of them was on NATS");
        };
        assert_eq!(node, "both");
        assert!(!p.expire_grace("both", *generation, now));
        assert!(p.is_online("both") && p.is_online("moved"));
        let live = Connections::from([(ConnId::new("S1", 2), now)]);
        let live = HashMap::from([("moved".to_owned(), live)]);
        assert!(p.reconcile_connz(live, now).came_online.is_empty());
        assert_eq!(p.transport("moved"), BUS);
    }

    async fn fleet(state: &AppState, nodes: &[&str]) {
        for node in nodes {
            db::insert_node(node, node, &[], Utc::now()).await.unwrap();
            let key = format!("key of {node}");
            db::set_nats_key(node, &key).await.unwrap();
            // On NATS its agent knows itself by the name. On the bus nobody does.
            db::node_wire::test_legacy(node, None).await;
        }
        let _ = updates(state).await;
    }

    /// The `node.updated` events since the last call.
    async fn updates(state: &AppState) -> usize {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        crate::realtime::drain(state, move |subject, _| {
            let update = subject.ends_with(".events.node.updated");
            seen.fetch_add(usize::from(update), std::sync::atomic::Ordering::SeqCst);
            std::future::ready(true)
        })
        .await;
        count.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn offline_since(node: &str) -> Option<DateTime<Utc>> {
        db::get_node(node).await.unwrap().unwrap().offline_since
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_moves_to_the_bus_and_back_without_counting_as_offline() {
        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        fleet(&state, &["a"]).await;
        let grace = Duration::from_millis(20);
        let advisory = async |event: &str| {
            let payload = json!({
                "server": {"id": "S1"},
                "client": {"id": 1, "user": "key of a", "name": "orbit-agent a"}
            });
            let payload = serde_json::to_vec(&payload).unwrap();
            apply_advisory(
                &state,
                &format!("$SYS.ACCOUNT.NODE_a.{event}"),
                &payload,
                grace,
            )
            .await;
        };
        advisory("CONNECT").await;
        assert_eq!(updates(&state).await, 1, "it came online");
        test_bus(&state, "a", Some(1)).await;
        advisory("DISCONNECT").await;
        tokio::time::sleep(grace * 5).await;
        assert_eq!(state.presence.transport("a"), BUS);
        advisory("CONNECT").await;
        test_bus(&state, "a", None).await;
        assert_eq!(state.presence.transport("a"), NATS);
        assert_eq!(updates(&state).await, 0, "nobody heard of any change");
        assert_eq!(offline_since("a").await, None);

        test_bus(&state, "a", Some(2)).await;
        advisory("DISCONNECT").await;
        tokio::time::sleep(grace * 5).await;
        test_bus(&state, "a", None).await;
        assert!(!state.presence.is_online("a"));
        assert!(offline_since("a").await.is_some());
        assert_eq!(updates(&state).await, 1);
        test_bus(&state, "a", Some(3)).await;
        assert_eq!(offline_since("a").await, None);
        assert_eq!(updates(&state).await, 1);
        // One that the records do not name, or without a key, is nobody.
        db::insert_node("keyless", "k", &[], Utc::now())
            .await
            .unwrap();
        for nobody in ["keyless", "stranger"] {
            test_bus(&state, nobody, Some(4)).await;
            assert!(!state.presence.is_online(nobody));
        }
    }

    /// The Hub loses the bus: nobody is there from then on, whatever still comes over the former connection. The next one
    /// tells everything anew.
    #[laravel::test(app = crate::testing::testing)]
    async fn what_the_bus_said_ends_with_the_hubs_connection() {
        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        fleet(&state, &["a", "b", "c"]).await;
        main_connected(&state, "b", ConnId::new("S1", 1), Utc::now()).await;
        let [first, second] = [Some(Id([1; 16])), Some(Id([2; 16]))];
        let item = |node: &str, id: Option<u8>| {
            Event::Item(OnBus {
                node: node.into(),
                connection_id: id.map(|id| Id([id; 16])),
            })
        };
        let online = || ["a", "b", "c"].map(|node| state.presence.transport(node));
        let mut view = BusView::new(first);
        // What the view takes counts at once; `told` is what comes of it for everybody else.
        let mut told = Vec::new();
        let presence = &state.presence;
        for event in [item("a", Some(1)), item("b", Some(1)), item("c", Some(1))] {
            told.extend(view.take(presence, event, first));
        }
        told.extend(view.take(presence, item("c", None), first));
        assert_eq!(online(), [None, NATS, None], "it is not all yet");
        told.extend(view.take(presence, Event::Current, first));
        assert_eq!(online(), [BUS, BUS, None]);
        told.extend(view.take(presence, item("c", Some(1)), first));
        assert_eq!(online(), [BUS, BUS, BUS]);
        assert!(view.connection(presence, first).is_empty());
        assert_eq!(told.len(), 3);
        for change in told {
            tell_bus_change(&state, change).await;
        }
        let _ = updates(&state).await;

        let gone = view.connection(presence, None);
        assert_eq!(online(), [None, NATS, None]);
        for change in gone {
            tell_bus_change(&state, change).await;
        }
        assert!(offline_since("a").await.is_some());
        assert_eq!(offline_since("b").await, None);
        assert_eq!(updates(&state).await, 2, "a and c, which nobody has now");
        // Both of these were on their way.
        assert!(view.take(presence, item("a", Some(1)), None).is_empty());
        assert!(view.take(presence, Event::Current, None).is_empty());
        assert_eq!(online(), [None, NATS, None]);
        let known = view.connection(presence, second);
        assert!(known.is_empty(), "it knows that already");

        view.take(presence, Event::Interrupted, second);
        view.take(presence, item("a", Some(2)), second);
        assert_eq!(view.take(presence, Event::Current, second).len(), 1);
        assert_eq!(online(), [BUS, NATS, None]);
        assert!(view.connection(presence, second).is_empty());
        // The connection of this news is over by now, so another one follows.
        view.take(presence, Event::Interrupted, None);
        view.take(presence, item("c", Some(2)), None);
        view.take(presence, Event::Current, None);
        assert_eq!(state.presence.transport("c"), None);
    }

    /// Writing down who left takes its time, and a node can be back by then: it was never away for whoever asks now.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_that_is_back_is_not_written_down_as_offline() {
        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        fleet(&state, &["a", "b"]).await;
        for node in ["a", "b"] {
            test_bus(&state, node, Some(1)).await;
        }
        let _ = updates(&state).await;
        let gone = clear_bus(&state.presence, |_| false);
        assert_eq!(gone.len(), 2);
        assert!(!state.presence.is_online("a") && !state.presence.is_online("b"));
        main_connected(&state, "a", ConnId::new("S1", 1), Utc::now()).await;
        let _ = updates(&state).await;
        for change in gone {
            tell_bus_change(&state, change).await;
        }
        assert_eq!(offline_since("a").await, None);
        assert!(offline_since("b").await.is_some());
        assert_eq!(updates(&state).await, 1);

        // And one that came and went meanwhile brings nobody work.
        let came = join_bus(&state.presence, "b".into(), Id([2; 16]));
        let went = clear_bus(&state.presence, |_| false);
        tell_bus_change(&state, came).await;
        assert!(offline_since("b").await.is_some());
        for change in went {
            tell_bus_change(&state, change).await;
        }
        assert_eq!(updates(&state).await, 1);
    }

    /// An agent drops its router key with its connection. So what it said over one says nothing about the next, however soon
    /// that follows, and a report can be here before the news of the connection it came over.
    #[laravel::test(app = crate::testing::testing)]
    async fn readiness_over_the_bus_needs_a_report_over_the_present_connection() {
        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        fleet(&state, &["a"]).await;
        answer_nodes(&state);
        let mut agent = test_agent_state(seal::SealKey::generate().public());
        agent.ai_router_direct_ready = true;
        let id = db::node_ids::require("a").await.unwrap().to_string();
        let mut report = minimal_state(&id, Some(uuid::Uuid::new_v4()), 0, Some(agent));
        let mut tell = async |over: Option<u8>, ready: bool| {
            report.seq += 1;
            report.observed_at = Utc::now();
            report.agent.as_mut().unwrap().ai_router_direct_ready = ready;
            let payload = match over {
                Some(id) => ask::state_report(&report, &Id([id; 16]).to_string()),
                None => serde_json::to_vec(&report),
            };
            let answer = state.asks.test_ask(ask::STATE, "a", payload.unwrap());
            answer.await.unwrap();
        };
        let ready = || state.presence.ai_router_direct_ready("a");
        test_bus(&state, "a", Some(1)).await;
        tell(Some(1), true).await;
        assert!(ready());
        // Replaced at once.
        let _ = updates(&state).await;
        test_bus(&state, "a", Some(2)).await;
        assert!(!ready());
        assert_eq!(updates(&state).await, 1, "clients hear of it");
        tell(Some(1), true).await;
        assert!(!ready(), "it was on its way since before");
        tell(None, true).await;
        assert!(!ready(), "it does not say over which");
        tell(Some(2), true).await;
        assert!(ready());
        // Away and back.
        test_bus(&state, "a", None).await;
        assert!(!ready());
        test_bus(&state, "a", Some(3)).await;
        assert!(!ready());
        tell(Some(3), false).await;
        assert!(!ready());
        // The report comes before the news of its connection, on both ways to a new one.
        tell(Some(4), true).await;
        assert!(!ready());
        test_bus(&state, "a", Some(4)).await;
        assert!(ready());
        test_bus(&state, "a", None).await;
        tell(Some(5), true).await;
        assert!(!ready());
        test_bus(&state, "a", Some(5)).await;
        assert!(ready());

        // NATS had no such report, so it is no evidence for the connection there once the bus is gone.
        let start = Utc::now() - chrono::TimeDelta::minutes(1);
        main_connected(&state, "a", ConnId::new("S1", 1), start).await;
        test_bus(&state, "a", None).await;
        assert_eq!(state.presence.transport("a"), NATS);
        assert!(!ready());
        report.seq += 1;
        report.observed_at = Utc::now();
        report.agent.as_mut().unwrap().ai_router_direct_ready = true;
        report.node = "a".into();
        let payload = serde_json::to_vec(&report).unwrap();
        assert!(
            apply_node_state_bytes(&state, ("a", "a"), &payload, Utc::now(), true, Over::Nats)
                .await
        );
        assert!(ready());
        // Another live connection keeps what was said over it.
        test_bus(&state, "a", Some(6)).await;
        assert!(ready());
    }

    /// The agent's own way to the Hub, over a real bus. After its connection was lost, the first report of the same run is above all
    /// that the Hub took before, so the Hub takes what it says. An answer alone proves nothing: a report that is no newer gets the
    /// same one, and changes nothing.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_that_reconnects_to_the_bus_is_taken_at_its_word_again() {
        use crate::live_bus::{LiveBus, eventually, identity};
        use orbit_ai_forwarder::Uplink;

        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        let mut bus = LiveBus::serving(&state).await;
        let now = Utc::now();
        db::insert_node("new", "new", &[], now).await.unwrap();
        db::access::set_address("new", Some("10.44.0.33"))
            .await
            .unwrap();
        let agent = bus.join(&state, "new").await;
        answer_nodes(&state);
        let id = identity("new").await;
        let uplink = Uplink::over_bus(agent.clone(), &id);
        let sequence = orbit_proto::state::Sequence::default();
        let seal_key = seal::SealKey::generate().public();
        let report = |version: &str| {
            let mut agent = test_agent_state(seal_key.clone());
            agent.version = version.into();
            agent.ai_router_direct_ready = true;
            minimal_state(&id, None, 0, Some(agent))
        };
        let version = || state.presence.last_agent("new").map(|agent| agent.version);
        let ready = || state.presence.ai_router_direct_ready("new");
        let mut high = report("1");
        for _ in 0..5 {
            sequence.stamp(&mut high);
            uplink.report_state(&high).await.unwrap();
        }
        assert_eq!((high.seq, version()), (5, Some("1".into())));
        eventually(async || ready()).await;

        bus.stop().await;
        eventually(async || state.presence.transport("new").is_none()).await;
        assert!(uplink.report_state(&high).await.is_err());
        assert!(!ready());
        bus.start().await;
        let on_bus = Some(Transport::Bus);
        eventually(async || state.presence.transport("new") == on_bus).await;
        agent.connected().await;

        // One that starts to count anew is answered, and says nothing to the Hub.
        let mut anew = report("2");
        (anew.boot_id, anew.seq) = (high.boot_id, 1);
        let answered = async || {
            eventually(async || uplink.report_state(&anew).await.is_ok()).await;
        };
        answered().await;
        assert_eq!(version(), Some("1".into()), "a receipt is no proof");
        assert!(!ready());
        // The agent's own next one.
        let mut next = report("2");
        sequence.stamp(&mut next);
        assert_eq!((next.boot_id, next.seq), (high.boot_id, 6));
        uplink.report_state(&next).await.unwrap();
        assert_eq!(version(), Some("2".into()));
        eventually(async || ready()).await;
    }

    /// A report over the bus counts as one over NATS. The bucket keeps the last put from before the node moved, which the Hub
    /// reads again each time it comes back to NATS.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_reports_over_the_bus_and_its_former_put_never_comes_back() {
        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        fleet(&state, &["a", "b"]).await;
        answer_nodes(&state);
        let seal_key = seal::SealKey::generate().public();
        let report = |version: &str, seconds: i64, ready: bool| {
            let mut agent = test_agent_state(seal_key.clone());
            agent.version = version.into();
            agent.ai_router_direct_ready = ready;
            let mut report = minimal_state("a", Some(uuid::Uuid::new_v4()), 1, Some(agent));
            report.observed_at = Utc::now() + chrono::TimeDelta::seconds(seconds);
            report
        };
        let put = async |report: &NodeState| {
            let payload = serde_json::to_vec(report).unwrap();
            apply_node_state_bytes(&state, ("a", "a"), &payload, Utc::now(), true, Over::Nats).await
        };
        let tell = async |node: &str, payload: Vec<u8>| {
            let answer = state.asks.test_ask(ask::STATE, node, payload).await;
            answer.map(drop).map_err(|refusal| refusal.code)
        };
        let version = || state.presence.last_agent("a").unwrap().version;

        let former = report("former", -60, true);
        assert!(put(&former).await);
        test_bus(&state, "a", Some(1)).await;
        assert!(
            !state.presence.ai_router_direct_ready("a"),
            "not over the bus"
        );
        let mut over_bus = report("over bus", 0, true);
        let named = ask::state_report(&over_bus, &Id([1; 16]).to_string()).unwrap();
        let refused = tell("a", named).await;
        assert_eq!(refused, Err(crate::asks::INVALID.to_owned()), "by its name");
        over_bus.node = db::node_ids::require("a").await.unwrap().to_string();
        let payload = ask::state_report(&over_bus, &Id([1; 16]).to_string()).unwrap();
        assert_eq!(tell("a", payload.clone()).await, Ok(()));
        assert_eq!(version(), "over bus");
        assert!(state.presence.ai_router_direct_ready("a"));
        // Again, and the one of before.
        let _ = updates(&state).await;
        assert_eq!(tell("a", payload.clone()).await, Ok(()));
        assert_eq!(updates(&state).await, 0);
        assert!(!put(&former).await);
        assert_eq!(version(), "over bus");
        // An agent that went back to NATS is heard.
        assert!(put(&report("back", 60, false)).await);
        assert_eq!(version(), "back");

        let invalid = Err(crate::asks::INVALID.to_owned());
        assert_eq!(tell("b", payload).await, invalid, "it is about a");
        assert_eq!(tell("a", b"synthetic-secret".to_vec()).await, invalid);
        let unknown = Err(crate::asks::UNKNOWN_NODE.to_owned());
        assert_eq!(tell("stranger", b"{}".to_vec()).await, unknown);
        assert_eq!(version(), "back");
    }

    #[test]
    fn connz_seed_racing_advisories_stays_consistent() {
        let p = Presence::default();
        let now = Utc::now();
        let c10 = ConnId::new("S1", 10);
        let c11 = ConnId::new("S1", 11);

        // Race 1: cid 10 connected between subscribe and CONNZ, so BOTH CONNZ and the buffered
        // CONNECT(10) advisory carry cid 10. It must count once so DISCONNECT(10) drops to 0.
        let snapshot = HashMap::from([("a".to_owned(), Connections::from([(c10.clone(), now)]))]);
        let Reconciliation {
            came_online,
            need_grace,
            gained,
            ..
        } = p.reconcile_connz(snapshot.clone(), now);
        assert_eq!(gained, vec!["a"]);
        assert!(p.reconcile_connz(snapshot, now).gained.is_empty());
        assert_eq!(came_online, vec!["a"]);
        assert!(need_grace.is_empty());
        assert_eq!(p.connection_count("a"), 1);

        // Buffered duplicate CONNECT(10) arrives after CONNZ.
        assert_eq!(
            p.connect("a", c10.clone(), now),
            ConnectionChange::Duplicate
        );
        assert_eq!(p.connection_count("a"), 1);

        // DISCONNECT(10) arrives: drops cleanly to 0 and arms grace (not stuck at 1).
        let generation = p
            .disconnect("a", &c10)
            .expect("grace armed after single disconnect");
        assert_eq!(p.connection_count("a"), 0);

        // Race 2: DISCONNECT for a cid that already closed before CONNZ (not in snapshot) is a no-op.
        assert_eq!(p.disconnect("b", &ConnId::new("S1", 99)), None);
        assert!(!p.is_online("b"));

        // Race 3: CONNECT(11) arrives after CONNZ while grace for c10 is pending -> cancels grace.
        assert_eq!(p.connect("a", c11.clone(), now), ConnectionChange::Added);
        assert!(!p.expire_grace("a", generation, now));
        assert!(p.is_online("a"));
        assert_eq!(p.connection_count("a"), 1);

        // Race 4: Hub reconnects and new CONNZ snapshot no longer lists "a" -> arms grace for "a".
        let Reconciliation {
            came_online,
            need_grace,
            ..
        } = p.reconcile_connz(HashMap::new(), now);
        assert!(came_online.is_empty());
        assert_eq!(need_grace.len(), 1);
        assert_eq!(need_grace[0].0, "a");
        assert!(p.expire_grace("a", need_grace[0].1, now));
        assert!(!p.is_online("a"));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn boot_id_and_seq_ordering_and_doctor_receipt_isolation() {
        let state = AppState::offline().await;
        let now = Utc::now();
        db::insert_node("n1", "192.0.2.1", &[], now).await.unwrap();
        db::set_nats_key("n1", "key-n1").await.unwrap();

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

    #[laravel::test(app = crate::testing::testing)]
    async fn offline_since_persists_across_hub_restart_and_clears_on_reconnect() {
        let state = AppState::offline().await;
        let now = Utc::now();
        db::insert_node("n1", "192.0.2.1", &[], now).await.unwrap();
        db::set_nats_key("n1", "UKEY1").await.unwrap();
        db::node_wire::test_legacy("n1", None).await;

        let connect_payload = serde_json::to_vec(&json!({
            "server": {"id": "S1"},
            "client": {"id": 42, "user": "UKEY1", "name": "orbit-agent n1"}
        }))
        .unwrap();
        let disconnect_payload = serde_json::to_vec(&json!({
            "server": {"id": "S1"},
            "client": {"id": 42, "user": "UKEY1", "name": "orbit-agent n1"}
        }))
        .unwrap();

        // Connect -> online, offline_since null.
        apply_advisory(
            &state,
            "$SYS.ACCOUNT.NODE_n1.CONNECT",
            &connect_payload,
            Duration::from_millis(20),
        )
        .await;
        assert!(state.presence.is_online("n1"));
        assert_eq!(
            db::get_node("n1").await.unwrap().unwrap().offline_since,
            None
        );

        // Disconnect -> grace expires -> offline and persisted in SQLite.
        apply_advisory(
            &state,
            "$SYS.ACCOUNT.NODE_n1.DISCONNECT",
            &disconnect_payload,
            Duration::from_millis(20),
        )
        .await;
        assert!(
            state.presence.is_online("n1"),
            "still in grace immediately after disconnect"
        );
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
        apply_advisory(
            &state,
            "$SYS.ACCOUNT.NODE_n1.CONNECT",
            &connect_payload,
            Duration::from_millis(20),
        )
        .await;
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
            db::set_nats_key(node, &format!("key-{node}"))
                .await
                .unwrap();
            db::node_wire::test_legacy(node, None).await;
            db::set_role(node, role, "active", now).await.unwrap();
        }
        let advisory = |node: &str, cid: u64| {
            serde_json::to_vec(&json!({
                "server": {"id": "S1"},
                "client": {"id": cid, "user": format!("key-{node}"), "name": format!("orbit-agent {node}")}
            }))
            .unwrap()
        };
        let grace = Duration::from_millis(20);
        // Seed "edge" online without firing transition hooks.
        let snapshot = HashMap::from([(
            "edge".to_owned(),
            Connections::from([(ConnId::new("S1", 1), now)]),
        )]);
        state.presence.reconcile_connz(snapshot, now);
        assert!(state.presence.is_online("edge"));
        // Duplicate connect on already-online edge and connect on non-ingress "other" do not trigger.
        apply_advisory(
            &state,
            "$SYS.ACCOUNT.NODE_edge.CONNECT",
            &advisory("edge", 1),
            grace,
        )
        .await;
        apply_advisory(
            &state,
            "$SYS.ACCOUNT.NODE_edge.CONNECT",
            &advisory("other", 2),
            grace,
        )
        .await;
        assert_eq!(TRIGGERS.load(Ordering::Relaxed), 0);
        // Disconnect edge and wait past grace -> offline.
        apply_advisory(
            &state,
            "$SYS.ACCOUNT.NODE_edge.DISCONNECT",
            &advisory("edge", 1),
            grace,
        )
        .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!state.presence.is_online("edge"));
        // Reconnect edge -> triggers once; a second connection while online does not trigger again.
        apply_advisory(
            &state,
            "$SYS.ACCOUNT.NODE_edge.CONNECT",
            &advisory("edge", 3),
            grace,
        )
        .await;
        apply_advisory(
            &state,
            "$SYS.ACCOUNT.NODE_edge.CONNECT",
            &advisory("edge", 4),
            grace,
        )
        .await;
        assert_eq!(TRIGGERS.load(Ordering::Relaxed), 1);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn the_view_keeps_each_reports_vm_templates_and_older_reports_have_none() {
        let state = AppState::offline().await;
        let now = Utc::now();
        db::insert_node("studio", "192.0.2.1", &[], now)
            .await
            .unwrap();
        db::set_nats_key("studio", "key-studio").await.unwrap();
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
        test_report(
            &state,
            report(json!({"running_vm_templates": ["studio-vm"]})),
            now,
        )
        .await
        .unwrap();
        assert!(templates(&state).is_empty());
        assert_eq!(
            state
                .node_states
                .reported("studio")
                .unwrap()
                .running_vm_templates,
            ["studio-vm"]
        );
    }

    #[test]
    fn node_state_bucket_config_has_no_max_age() {
        let cfg = bucket_config("orbit_node_state");
        assert_eq!(cfg.max_age, Duration::ZERO);
        assert_eq!(cfg.max_messages_per_subject, 1);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_state_report_carries_the_pinned_hub_key_and_that_the_agent_can_pin() {
        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        let now = Utc::now();
        db::insert_node("n1", "10.0.0.5", &[], now).await.unwrap();
        db::set_nats_key("n1", "key-n1").await.unwrap();
        let mut agent = test_agent_state(seal::SealKey::generate().public());
        let boot = Uuid::new_v4();
        let seen = |state: &AppState| {
            let can = state.node_states.known_roles("n1");
            (
                can.supports(orbit_proto::HUB_KEY_PIN_CAPABILITY),
                state.presence.online_agent("n1").unwrap().hub_public_key,
            )
        };

        // An agent from before the pin names neither.
        let old = minimal_state("n1", Some(boot), 1, Some(agent.clone()));
        assert!(test_node_state_put(&state, old.clone(), now, true).await);
        let mut old = serde_json::to_value(old).unwrap();
        old["seq"] = json!(2);
        old["capabilities"] = json!([orbit_proto::PRESENT_NAMES_CAPABILITY]);
        let old = serde_json::to_vec(&old).unwrap();
        assert!(apply_node_state_bytes(&state, ("n1", "n1"), &old, now, true, Over::Nats).await);
        assert_eq!(seen(&state), (false, None));

        // The updated agent can, and has yet to. Then an order pins the key while the agent runs on.
        for (seq, pinned) in [(3, None), (4, Some("A".repeat(43)))] {
            agent.hub_public_key.clone_from(&pinned);
            let report = minimal_state("n1", Some(boot), seq, Some(agent.clone()));
            assert!(test_node_state_put(&state, report, now, false).await);
            assert_eq!(seen(&state), (true, pinned));
        }
    }

    /// An agent drops its router key when it loses its connection, and says so only once it is back. Until then the Hub must
    /// not count the node as one that needs no relay, whichever of the broker's messages arrives first.
    #[laravel::test(app = crate::testing::testing)]
    async fn direct_readiness_needs_a_report_over_the_present_connection() {
        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        let start = Utc::now() - chrono::TimeDelta::minutes(1);
        let at = |seconds: i64| start + chrono::TimeDelta::seconds(seconds);
        db::insert_node("n1", "10.0.0.5", &[], start).await.unwrap();
        db::set_nats_key("n1", "key-n1").await.unwrap();
        db::node_wire::test_legacy("n1", None).await;
        let mut agent = test_agent_state(seal::SealKey::generate().public());
        agent.ai_router_direct_ready = true;
        agent.version = "last-known".into();
        let mut report = minimal_state("n1", Some(uuid::Uuid::new_v4()), 0, Some(agent));
        // The same report every time: only the connection it came over differs.
        let mut reported = async |stored: DateTime<Utc>| {
            report.seq += 1;
            assert!(test_node_state_put(&state, report.clone(), stored, false).await);
        };
        let advisory = async |event: &str, cid: u64, started: DateTime<Utc>| {
            let payload = json!({
                "server": {"id": "S1"},
                "client": {"id": cid, "start": started, "user": "key-n1", "name": "orbit-agent n1"}
            });
            let subject = format!("$SYS.ACCOUNT.NODE_n1.{event}");
            let payload = serde_json::to_vec(&payload).unwrap();
            // The test ends each grace itself.
            apply_advisory(&state, &subject, &payload, Duration::from_hours(1)).await;
        };
        let connz = async |connections: &[(u64, DateTime<Utc>)]| {
            let connections: Connections = connections
                .iter()
                .map(|(cid, started)| (ConnId::new("S1", *cid), *started))
                .collect();
            let live = HashMap::from([("n1".to_owned(), connections)]);
            apply_connz(&state, live, true, Duration::from_hours(1)).await;
        };
        let expire = |stamp| {
            let generation = state.presence.nodes.read().unwrap()["n1"].conn_gen;
            assert!(state.presence.expire_grace("n1", generation, stamp));
        };
        let events = async || {
            let count = std::sync::atomic::AtomicUsize::new(0);
            let count = Arc::new(count);
            let seen = Arc::clone(&count);
            crate::realtime::drain(&state, move |subject, _| {
                if subject.ends_with(".events.node.updated") {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                std::future::ready(true)
            })
            .await;
            count.load(std::sync::atomic::Ordering::SeqCst)
        };
        let shows = |online: bool, ready: bool| {
            assert_eq!(state.presence.is_online("n1"), online);
            assert_eq!(state.presence.ai_router_direct_ready("n1"), ready);
        };

        advisory("CONNECT", 1, at(0)).await;
        shows(true, false);
        reported(at(1)).await;
        shows(true, true);
        events().await;

        // Back within the grace. The node stays online throughout, and clients hear of each change of readiness.
        advisory("DISCONNECT", 1, at(0)).await;
        shows(true, false);
        assert_eq!(events().await, 1);
        advisory("CONNECT", 2, at(10)).await;
        shows(true, false);
        assert_eq!(events().await, 0);
        // The last report of the connection before arrives late.
        reported(at(9)).await;
        shows(true, false);
        reported(at(11)).await;
        shows(true, true);
        assert_eq!(events().await, 1);

        // Back after the grace. What the Hub knew of the agent stays.
        advisory("DISCONNECT", 2, at(10)).await;
        expire(at(20));
        shows(false, false);
        let known = state.presence.last_agent("n1").unwrap();
        assert_eq!(known.version, "last-known");
        advisory("CONNECT", 3, at(21)).await;
        shows(true, false);
        reported(at(22)).await;
        shows(true, true);

        // The report over the next connection can arrive before the news of that connection, and the news of its start
        // before that of the last one's end.
        reported(at(31)).await;
        advisory("DISCONNECT", 3, at(21)).await;
        advisory("CONNECT", 4, at(30)).await;
        shows(true, true);
        events().await;
        advisory("CONNECT", 5, at(40)).await;
        shows(true, false);
        assert_eq!(events().await, 1);
        advisory("DISCONNECT", 4, at(30)).await;
        shows(true, false);
        reported(at(41)).await;
        shows(true, true);

        // The Hub missed the advisories and reads the broker's connections instead: the same one, another within the
        // grace, none, and another after the grace.
        events().await;
        connz(&[(5, at(40))]).await;
        shows(true, true);
        assert_eq!(events().await, 0);
        connz(&[(6, at(50))]).await;
        shows(true, false);
        assert_eq!(events().await, 1);
        reported(at(51)).await;
        shows(true, true);
        connz(&[]).await;
        shows(true, false);
        connz(&[(7, at(52))]).await;
        shows(true, false);
        reported(at(53)).await;
        shows(true, true);
        connz(&[]).await;
        expire(at(54));
        shows(false, false);
        connz(&[(8, at(55))]).await;
        shows(true, false);
        reported(at(56)).await;
        shows(true, true);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn node_updated_emits_on_state_changes_and_not_keepalive() {
        let state = (*laravel::container::resolve::<AppState>().await.unwrap()).clone();
        let now = Utc::now();
        db::insert_node("n1", "10.0.0.5", &[], now).await.unwrap();
        db::set_nats_key("n1", "key-n1").await.unwrap();
        let seal_key = seal::SealKey::generate().public();
        let agent = test_agent_state(seal_key);
        let boot = uuid::Uuid::new_v4();

        let drain_node_updates = |state: &AppState| {
            let state = state.clone();
            async move {
                let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let seen = Arc::clone(&count);
                crate::realtime::drain(&state, move |subject, _| {
                    if subject.ends_with(".events.node.updated") {
                        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    std::future::ready(true)
                })
                .await;
                count.load(std::sync::atomic::Ordering::SeqCst)
            }
        };

        // Bring node online and apply initial state.
        let mut s = minimal_state("n1", Some(boot), 1, Some(agent.clone()));
        assert!(test_node_state_put(&state, s.clone(), now, true).await);
        assert!(drain_node_updates(&state).await >= 1);

        // Unchanged keepalive put (later observed_at, higher seq, >75 s later) emits nothing.
        s.observed_at = now + chrono::TimeDelta::minutes(5);
        s.seq = 2;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(
            drain_node_updates(&state).await,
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
        assert_eq!(drain_node_updates(&state).await, 1);

        // Tools change emits node.updated.
        s.tools
            .entry("apt".into())
            .or_default()
            .insert("jq".into(), "1.7".into());
        s.seq = 4;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state).await, 1);

        // Firewall change emits node.updated.
        s.firewall = Some(orbit_proto::firewall::FirewallState {
            mode: orbit_proto::firewall::PolicyMode::Enforce,
            detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
            transport_ports: None,
            in_sync: Some(true),
            unconfirmed: None,
            emergency_open: None,
            unsettled: Default::default(),
            revoking: false,
            ssh_ports: None,
            boot: Some(orbit_proto::firewall::BootUnitState::Enabled.into()),
            access: None,
            switch: None,
            retirement: None,
            wireguard_listen_port: None,
            applied: None,
        });
        s.seq = 5;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state).await, 1);

        // The node starts to send model requests straight to the AI router, and stops again.
        assert!(!state.presence.ai_router_direct_ready("n1"));
        for (seq, ready) in [(6, true), (7, false), (8, true)] {
            s.agent.as_mut().unwrap().ai_router_direct_ready = ready;
            s.seq = seq;
            assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
            assert_eq!(drain_node_updates(&state).await, 1);
            assert_eq!(state.presence.ai_router_direct_ready("n1"), ready);
        }

        // vm_templates change emits node.updated.
        s.vm_templates = vec!["orbit-macos-base".into()];
        s.seq = 9;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state).await, 1);

        // running_vm_templates change emits node.updated.
        s.running_vm_templates = vec!["studio-vm".into()];
        s.seq = 10;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state).await, 1);

        // instance_power change emits node.updated.
        s.instance_power.insert(7, orbit_proto::PowerState::Asleep);
        s.seq = 11;
        assert!(test_node_state_put(&state, s.clone(), s.observed_at, false).await);
        assert_eq!(drain_node_updates(&state).await, 1);

        // What an offline node last reported is no evidence of what it does now.
        test_go_offline(&state, "n1", now).await;
        assert!(!state.presence.ai_router_direct_ready("n1"));
    }

    /// The live tests: a real `nats-server` with the Hub's auth callout and two nodes, `a` and `b`.
    mod live {
        use std::time::Duration;

        use laravel::Application;
        use nkeys::KeyPair;
        use orbit_proto::{kv, subject};
        use serde_json::{Value, json};

        use super::super::*;
        use crate::api::tests::state;
        use crate::nats_auth::tests::Live;

        /// A node state carrying `agent`, `boot_id`, and `seq`.
        fn node_state_bytes(node: &str, boot_id: uuid::Uuid, seq: u64) -> Vec<u8> {
            serde_json::to_vec(&json!({
                "node": node,
                "observed_at": Utc::now(),
                "roles": {},
                "tools": {},
                "settings": "s",
                "agent": {
                    "version": "0.1.0",
                    "started_at": Utc::now(),
                    "runtime_version": "rev-1",
                    "seal_key": seal::SealKey::generate().public(),
                },
                "boot_id": boot_id,
                "seq": seq,
            }))
            .unwrap()
        }

        /// Connects a main agent client for `node` (`orbit-agent <node>`).
        async fn connect_main(live: &Live, node: &str, key: &KeyPair) -> async_nats::Client {
            async_nats::ConnectOptions::with_nkey(key.seed().expect("node seed"))
                .custom_inbox_prefix(subject::inbox(node))
                .name(format!("orbit-agent {node}"))
                .connect(&live.url)
                .await
                .expect("connect main agent")
        }

        /// Connects a secondary (non-main) client for `node`.
        async fn connect_secondary(live: &Live, node: &str, key: &KeyPair) -> async_nats::Client {
            async_nats::ConnectOptions::with_nkey(key.seed().expect("node seed"))
                .custom_inbox_prefix(subject::inbox(node))
                .name("orbit-agent model forwarder")
                .connect(&live.url)
                .await
                .expect("connect secondary client")
        }

        /// The broker half of `orbit-hub hub-rename`: during the rotation a real `nats-server` lets both of the Hub's
        /// users in directly, tells which connections still use the former one, sees the Agent under its node's name,
        /// and forgets a name nothing uses any more. A reload alone never changes the users.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_rotates_the_hub_user_and_forgets_a_renamed_node() {
            use crate::{bus::Bus, db::nats_user::Phase, nats_auth::tests::keys};
            let connect = async |live: &Live, phase: Phase| {
                async_nats::ConnectOptions::with_nkey(keys().in_phase(phase).connect_seed())
                    .name(format!("hub-{}", phase.as_str()))
                    .connect(&live.url)
                    .await
            };
            let a = KeyPair::new_user();
            for node in ["a", "b"] {
                crate::testing::ensure_node(node).await;
                db::node_wire::test_legacy(node, None).await;
            }
            let legacy = Live::start(&[("a", &a)]).await;
            legacy.reload_authorization(&keys().in_phase(Phase::Admitted).server_config());
            assert!(connect(&legacy, Phase::Active).await.is_err());

            let both = keys().in_phase(Phase::Admitted).server_config();
            let live = Live::start_with_authorization(&[("a", &a)], &both).await;
            let hub = connect(&live, Phase::Active).await.unwrap();
            let former = connect(&live, Phase::Legacy).await.unwrap();
            let names = connected_as(&hub, &keys().legacy_user()).await.unwrap();
            assert!(names.contains(&"hub-legacy".to_owned()), "{names:?}");
            assert!(!names.contains(&"hub-active".to_owned()), "{names:?}");
            drop(former);

            let key = a.public_key();
            let absent = await_agent(&hub, &["a".into()], &key, Duration::from_millis(300)).await;
            assert!(absent.is_err());
            let a_tokens = ["a".into()];
            let (connected, _agent) = tokio::join!(
                await_agent(&hub, &a_tokens, &key, Duration::from_secs(10)),
                connect_main(&live, "a", &a)
            );
            connected.unwrap();
            // The same Agent under another name is not the renamed one.
            let other = await_agent(&hub, &["b".into()], &key, Duration::from_millis(300)).await;
            assert!(other.is_err());

            let bus = Bus::new(hub.clone(), "alt");
            bus.setup().await.unwrap();
            assert_eq!(bus.unfinished_orders("a").await.unwrap(), (0, 0));
            bus.ensure_node("a").await.unwrap();
            let js = jetstream::new(hub.clone());
            js.publish(subject::orders("alt", "a"), "order".into())
                .await
                .unwrap()
                .await
                .unwrap();
            assert_eq!(bus.unfinished_orders("a").await.unwrap(), (1, 0));
            let own = [
                orbit_proto::object::in_bucket("alt", "a"),
                orbit_proto::object::out_bucket("alt", "a"),
            ];
            let other = orbit_proto::object::in_bucket("alt", "b");
            for name in own.iter().chain([&other]) {
                crate::objects::bucket(&hub, name.clone()).await.unwrap();
            }
            let state = bucket(&hub, "alt").await.unwrap();
            for node in ["a", "b"] {
                state.put(node, "{}".into()).await.unwrap();
            }
            for _ in 0..2 {
                bus.forget_node(&hub, "a").await.unwrap();
                assert_eq!(bus.unfinished_orders("a").await.unwrap(), (0, 0));
                for name in &own {
                    assert!(js.get_object_store(name).await.is_err(), "{name}");
                }
                assert!(js.get_object_store(&other).await.is_ok());
                assert!(state.entry("a").await.unwrap().is_none());
                assert!(state.entry("b").await.unwrap().is_some());
            }
            // A node that takes the name later gets none of its orders.
            bus.ensure_node("a").await.unwrap();
            assert_eq!(bus.unfinished_orders("a").await.unwrap(), (0, 0));
        }

        /// The Hub's state on `live`, with nodes `a` and `b` recorded with their real NATS keys.
        async fn hub(app: &Application, live: &Live, keys: &[(&str, &KeyPair)]) -> AppState {
            let mut s = (*state(app).await).clone();
            s.nats = live.hub.clone();
            s.subject_prefix = "alt".into();
            s.presence = Presence::default();
            s.node_states = crate::converge::NodeStates::default();
            for (node, key) in keys {
                db::insert_node(node, "10.0.0.1", &[], Utc::now())
                    .await
                    .unwrap();
                db::set_nats_key(node, &key.public_key()).await.unwrap();
                db::node_wire::test_legacy(node, None).await;
            }
            s
        }

        /// How many `node.updated` events of node `a` were queued since the last call.
        async fn node_updates(s: &AppState) -> usize {
            let mut n = 0;
            crate::realtime::drain(s, |subject, payload| {
                let event: Value = serde_json::from_slice(&payload).unwrap();
                if subject.ends_with(".node.updated") && event["id"] == "a" {
                    n += 1;
                }
                std::future::ready(true)
            })
            .await;
            n
        }

        /// The `node.updated` events of node `a` that arrive within a moment.
        async fn arriving_updates(s: &AppState) -> usize {
            let started = std::time::Instant::now();
            let mut n = 0;
            while n == 0 && started.elapsed() < Duration::from_secs(2) {
                tokio::time::sleep(Duration::from_millis(20)).await;
                n += node_updates(s).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            n + node_updates(s).await
        }

        /// Waits until `done` holds on the view, at most `limit`; answers how long it took.
        async fn until(
            p: &Presence,
            limit: Duration,
            done: impl Fn(&Presence) -> bool,
        ) -> Duration {
            let started = std::time::Instant::now();
            let mut changes = p.changes();
            while !done(p) {
                changes.mark_unchanged();
                tokio::time::timeout(limit.saturating_sub(started.elapsed()), changes.changed())
                    .await
                    .expect("the view changed in time")
                    .unwrap();
            }
            started.elapsed()
        }

        /// A node puts only its own state key, cannot read buckets, and cannot subscribe to SYS
        /// advisories or request CONNZ. Putting to the now-missing presence bucket never errors Hub.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_a_node_puts_only_its_own_keys_and_cannot_read_sys_advisories(
            _app: Application,
        ) {
            let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
            let live = Live::start(&[("a", &a), ("b", &b)]).await;
            let node_states = bucket(&live.hub, "alt").await.unwrap();
            let (node_a, node_b) = (live.node("a", &a).await, live.node("b", &b).await);
            let (js_a, js_b) = (
                jetstream::new(node_a.clone()),
                jetstream::new(node_b.clone()),
            );
            let boot_a = uuid::Uuid::new_v4();
            let boot_b = uuid::Uuid::new_v4();
            kv::put(
                &js_a,
                kv::node_state_subject("alt", "a"),
                node_state_bytes("a", boot_a, 1),
            )
            .await
            .unwrap();
            kv::put(
                &js_b,
                kv::node_state_subject("alt", "b"),
                node_state_bytes("b", boot_b, 1),
            )
            .await
            .unwrap();
            assert!(node_states.entry("a").await.unwrap().is_some());

            // Legacy heartbeat put into the now-missing presence bucket fails on the agent side
            // with no stream, without causing a NATS permission violation.
            let legacy_hb = kv::put(
                &js_a,
                kv::presence_subject("alt", "a"),
                serde_json::to_vec(&test_beat("a")).unwrap(),
            )
            .await;
            assert!(legacy_hb.is_err(), "presence bucket no longer exists");

            // Another node's key is refused.
            let other = tokio::time::timeout(
                Duration::from_secs(2),
                kv::put(
                    &js_a,
                    kv::node_state_subject("alt", "b"),
                    node_state_bytes("b", boot_b, 2),
                ),
            )
            .await;
            assert!(!matches!(other, Ok(Ok(()))));

            // Rollup and TTL headers are refused by the bucket.
            for (header, value) in [
                ("Nats-Rollup", "all"),
                ("Nats-Rollup", "sub"),
                ("Nats-TTL", "never"),
            ] {
                let mut headers = async_nats::HeaderMap::new();
                headers.insert(header, value);
                let put = js_a
                    .publish_with_headers(
                        kv::node_state_subject("alt", "a"),
                        headers,
                        node_state_bytes("a", boot_a, 2).into(),
                    )
                    .await
                    .unwrap()
                    .await;
                assert!(put.is_err(), "{header}: {value}");
            }
            assert_eq!(
                node_states.entry("b").await.unwrap().unwrap().operation,
                Operation::Put
            );

            // Node users cannot subscribe to SYS advisories or call ACCOUNT CONNZ.
            let mut sub_conn = node_a
                .subscribe(nats_proto::CONNECT_ADVISORY)
                .await
                .unwrap();
            let mut sub_disc = node_a
                .subscribe(nats_proto::DISCONNECT_ADVISORY)
                .await
                .unwrap();
            let _ = node_a.flush().await;
            let connz = tokio::time::timeout(
                Duration::from_millis(500),
                node_a.request(nats_proto::ACCOUNT_CONNZ, "{}".into()),
            )
            .await;
            assert!(!matches!(connz, Ok(Ok(_))), "node must not call CONNZ");
            // Connect a new client to trigger advisories; node_a must receive none.
            let _c = connect_main(&live, "b", &b).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(300), sub_conn.next())
                    .await
                    .is_err()
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(100), sub_disc.next())
                    .await
                    .is_err()
            );

            tokio::time::sleep(Duration::from_millis(300)).await;
            let violations = live.violations();
            assert!(
                violations
                    .iter()
                    .any(|v| v.contains("$KV.alt_node_state.b")),
                "{violations:?}"
            );
            assert!(
                violations
                    .iter()
                    .any(|v| v.contains(nats_proto::CONNECT_ADVISORY)),
                "{violations:?}"
            );
            assert!(
                violations
                    .iter()
                    .any(|v| v.contains(nats_proto::ACCOUNT_CONNZ)),
                "{violations:?}"
            );
        }

        /// Hub tracks node liveness from live NATS advisories (ignoring secondary connections),
        /// applies the grace deadline, persists `offline_since`, admits agent facts from
        /// `NodeState.agent`, and seeds existing connections from CONNZ on restart.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_hub_tracks_liveness_from_connection_events_and_connz(app: Application) {
            let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
            let live = Live::start(&[("a", &a), ("b", &b)]).await;
            let s = hub(&app, &live, &[("a", &a), ("b", &b)]).await;
            start_with(&s, Duration::from_secs(2), CONNZ_PAGE_LIMIT)
                .await
                .unwrap();
            node_updates(&s).await;

            // A secondary connection for `a` never brings `a` online.
            let _secondary = connect_secondary(&live, "a", &a).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!s.presence.is_online("a"));

            // Main connection for `a` brings `a` online at once; NodeState admits its agent facts.
            let main_a = connect_main(&live, "a", &a).await;
            until(&s.presence, Duration::from_secs(5), |p| p.is_online("a")).await;
            assert!(
                arriving_updates(&s).await >= 1,
                "expected node.updated when a came online"
            );

            let js_a = jetstream::new(main_a.clone());
            let boot_a = uuid::Uuid::new_v4();
            kv::put(
                &js_a,
                kv::node_state_subject("alt", "a"),
                node_state_bytes("a", boot_a, 1),
            )
            .await
            .unwrap();
            until(&s.presence, Duration::from_secs(5), |p| {
                p.online_agent("a").is_some()
            })
            .await;
            let a_node = db::get_node("a").await.unwrap().unwrap();
            assert!(
                a_node.seal_key.is_some(),
                "NodeState.agent recorded seal key"
            );
            assert_eq!(a_node.version.as_deref(), Some("0.1.0"));
            assert_eq!(a_node.offline_since, None);

            // Connect `b` as well, then close `a`'s main connection (keeping secondary open).
            let _main_b = connect_main(&live, "b", &b).await;
            until(&s.presence, Duration::from_secs(5), |p| p.is_online("b")).await;
            node_updates(&s).await;

            let closed_at = std::time::Instant::now();
            drop((js_a, main_a));
            until(&s.presence, Duration::from_secs(6), |p| !p.is_online("a")).await;
            let elapsed = closed_at.elapsed();
            assert!(
                elapsed >= Duration::from_millis(1800) && elapsed <= Duration::from_secs(4),
                "grace expired after {elapsed:?}"
            );
            assert!(s.presence.is_online("b"));
            assert_eq!(arriving_updates(&s).await, 1);

            let a_offline = db::get_node("a").await.unwrap().unwrap();
            let since = a_offline.offline_since.expect("offline_since persisted");
            assert_eq!(
                s.presence.of(&a_offline),
                Liveness::Offline { since: Some(since) }
            );

            // A restarted Hub seeds `b` online from CONNZ and retains `a`'s offline_since from SQLite.
            let mut again = s.clone();
            again.presence = Presence::default();
            again.node_states = crate::converge::NodeStates::default();
            start_with(&again, Duration::from_secs(2), CONNZ_PAGE_LIMIT)
                .await
                .unwrap();
            assert!(again.presence.is_online("b"));
            assert!(!again.presence.is_online("a"));
            assert_eq!(
                again.presence.of(&a_offline),
                Liveness::Offline { since: Some(since) }
            );
        }

        /// Whether Hub tracks exactly one connection of `node`, on the broker `server_id`.
        fn tracked_on(p: &Presence, node: &str, server_id: &str) -> bool {
            p.nodes.read().unwrap().get(node).is_some_and(|seen| {
                seen.online()
                    && seen.connections.len() == 1
                    && seen.connections.keys().all(|c| c.server_id == server_id)
            })
        }

        /// Hub seeds, follows and awaits a node in its own account as it does one in `ORBIT`, with their connections past
        /// the first `CONNZ` page, and seeds from the restarted broker's own ID after a reconnect.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_hub_tracks_nodes_in_every_account(app: Application) {
            const PAGE: usize = 2;
            let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
            let (mut live, authorization) =
                Live::start_in_accounts(&[("a", &a, "NODE_a"), ("b", &b, nats_proto::ACCOUNT)])
                    .await;
            let s = hub(&app, &live, &[("a", &a), ("b", &b)]).await;

            // The Hub's own connections and a secondary one of each node fill the first pages.
            let _hub = (live.hub_again().await, live.hub_again().await);
            let _secondary = (
                connect_secondary(&live, "a", &a).await,
                connect_secondary(&live, "b", &b).await,
            );
            let mut main_a = connect_main(&live, "a", &a).await;
            let main_b = connect_main(&live, "b", &b).await;
            let paged = fetch_connz(&live.hub, PAGE).await.unwrap();
            assert_eq!(paged.len(), 7, "{paged:?}");
            assert_eq!(
                paged,
                fetch_connz(&live.hub, CONNZ_PAGE_LIMIT).await.unwrap()
            );

            start_with(&s, Duration::from_secs(1), PAGE).await.unwrap();
            let server = live.hub.server_info().server_id;
            for node in ["a", "b"] {
                assert!(tracked_on(&s.presence, node, &server), "{node} is seeded");
            }
            assert_eq!(s.presence.nodes.read().unwrap().len(), 2);

            // The advisories follow each node through a disconnect and a connect, and leave the other alone.
            drop(main_a);
            until(&s.presence, Duration::from_secs(5), |p| !p.is_online("a")).await;
            assert!(s.presence.is_online("b"));
            let key = a.public_key();
            let absent =
                await_agent(&live.hub, &["a".into()], &key, Duration::from_millis(300)).await;
            assert!(absent.is_err());
            let a_tokens = ["a".into()];
            let connected;
            (connected, main_a) = tokio::join!(
                await_agent(&live.hub, &a_tokens, &key, Duration::from_secs(10)),
                connect_main(&live, "a", &a)
            );
            connected.unwrap();
            until(&s.presence, Duration::from_secs(5), |p| p.is_online("a")).await;
            drop(main_b);
            until(&s.presence, Duration::from_secs(5), |p| !p.is_online("b")).await;
            assert!(s.presence.is_online("a"));
            let _main_b = connect_main(&live, "b", &b).await;
            until(&s.presence, Duration::from_secs(5), |p| p.is_online("b")).await;

            live.restart(&authorization).await;
            let restarted = live.hub.server_info().server_id;
            assert_ne!(restarted, server);
            for (node, key) in [("a", &a), ("b", &b)] {
                await_agent(
                    &live.hub,
                    &[(*node).to_string()],
                    &key.public_key(),
                    Duration::from_secs(20),
                )
                .await
                .unwrap();
            }
            // As the Hub's own client reports its reconnect.
            s.nats_connection.send_replace((1, true));
            until(&s.presence, Duration::from_secs(10), |p| {
                ["a", "b"]
                    .iter()
                    .all(|node| tracked_on(p, node, &restarted))
            })
            .await;
            drop(main_a);
        }

        /// A connection that claims a node's nkey is not that node's Agent until the auth callout admits it.
        #[tokio::test]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_a_connection_waiting_for_the_callout_is_not_live() {
            let a = KeyPair::new_user();
            let live = Live::boot().await;
            // Takes the callout's requests and answers none.
            let mut requests = crate::nats_auth::subscribe(&live.hub).await.unwrap();
            let connecting = async_nats::ConnectOptions::with_nkey(a.seed().unwrap())
                .name("orbit-agent a")
                .connect(&live.url);
            let read = async {
                requests.next().await.unwrap();
                fetch_connz(&live.hub, CONNZ_PAGE_LIMIT).await.unwrap()
            };
            let connections = tokio::select! {
                connections = read => connections,
                _ = connecting => panic!("the connection was answered without the callout"),
            };
            assert_eq!(connections.len(), 1, "{connections:?}");
            assert_ne!(connections[0].1, a.public_key());
        }

        /// A Hub rolled back to a release that knows only `ORBIT` gets each of its advisories once and none of another
        /// account, and still reads `ORBIT`'s connections.
        #[tokio::test]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_an_orbit_only_hub_gets_each_advisory_once() {
            let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
            let (live, _) =
                Live::start_in_accounts(&[("a", &a, "NODE_a"), ("b", &b, nats_proto::ACCOUNT)])
                    .await;
            let mut every = live
                .hub
                .subscribe(nats_proto::ACCOUNT_ADVISORY_WILDCARD)
                .await
                .unwrap();
            let mut orbit = live.hub.subscribe("$SYS.ACCOUNT.ORBIT.*").await.unwrap();
            // The broker answers after it has taken the subscriptions sent before.
            let connz = live
                .hub
                .request(nats_proto::ACCOUNT_CONNZ, "{}".into())
                .await
                .unwrap();
            let connz: SystemReply<ConnzData> = serde_json::from_slice(&connz.payload).unwrap();
            assert!(!connz.data.unwrap().connections.is_empty());

            drop(connect_main(&live, "b", &b).await);
            drop(connect_main(&live, "a", &a).await);
            let subjects = async |messages: &mut async_nats::Subscriber| {
                let mut subjects = Vec::new();
                while let Ok(Some(message)) =
                    tokio::time::timeout(Duration::from_secs(1), messages.next()).await
                {
                    subjects.push(message.subject.to_string());
                }
                subjects.sort();
                subjects
            };
            let of = |account: &str| {
                ["CONNECT", "DISCONNECT"].map(|event| format!("$SYS.ACCOUNT.{account}.{event}"))
            };
            assert_eq!(subjects(&mut orbit).await, of("ORBIT"));
            assert_eq!(
                subjects(&mut every).await,
                [of("NODE_a"), of("ORBIT")].concat()
            );
        }

        fn authorization_without_connz(keys: &crate::nats_auth::Keys) -> String {
            let auth = keys.authorization();
            format!(
                "system_account: SYS\n\
                 accounts {{\n\
                   SYS {{ exports: [\n\
                     {{ service: \"$SYS.REQ.SERVER.*.KICK\", accounts: [ORBIT] }}\n\
                   ] }}\n\
                   ORBIT {{ jetstream: enabled, users: [ {{ nkey: {}, allowed_connection_types: [ STANDARD ] }} ]\n\
                     imports: [\n\
                       {{ service: {{ account: SYS, subject: \"$SYS.REQ.SERVER.*.KICK\" }} }}\n\
                     ]\n\
                   }}\n\
                 }}\n\
                 authorization {{ auth_callout {{ issuer: {}, account: ORBIT, auth_users: [ {} ] }} }}\n",
                keys.legacy_user(),
                auth.issuer,
                keys.legacy_user()
            )
        }

        /// Starting Hub against a broker whose authorization exports no `CONNZ` retries briefly and
        /// returns an error within ~20 s so `/health` fails and the release rolls back to the
        /// previous Hub instead of booting with every node offline.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_hub_start_fails_within_budget_without_connz(app: Application) {
            let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
            let keys = crate::nats_auth::tests::keys();
            let without_connz = authorization_without_connz(&keys);
            let live =
                Live::start_with_authorization(&[("a", &a), ("b", &b)], &without_connz).await;
            let s = hub(&app, &live, &[("a", &a), ("b", &b)]).await;

            let _main_b = connect_main(&live, "b", &b).await;

            let started = std::time::Instant::now();
            let err = start(&s)
                .await
                .expect_err("presence::start must fail when CONNZ never responds");
            let elapsed = started.elapsed();
            assert!(
                elapsed >= Duration::from_secs(14) && elapsed <= Duration::from_secs(21),
                "expected bounded startup retry within ~20 s, took {elapsed:?} ({err:#})"
            );
            assert!(
                err.to_string().contains("no responders"),
                "expected CONNZ no responders error, got: {err:#}"
            );
        }

        /// When `$SYS.REQ.SERVER.<server_id>.CONNZ` becomes available after a short delay during
        /// startup (e.g. a concurrent broker reload), `presence::start` retries, returns `Ok(())`,
        /// seeds already-connected nodes from CONNZ, and receives subsequent connect advisories.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_hub_start_retries_and_seeds_when_connz_recovers(app: Application) {
            let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
            let keys = crate::nats_auth::tests::keys();
            let without_connz = authorization_without_connz(&keys);
            let live =
                Live::start_with_authorization(&[("a", &a), ("b", &b)], &without_connz).await;
            let s = hub(&app, &live, &[("a", &a), ("b", &b)]).await;

            // Connect `b` before Hub starts so CONNZ seeding after the reload picks it up.
            let _main_b = connect_main(&live, "b", &b).await;

            let (start_result, ()) = tokio::join!(start(&s), async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                live.reload_authorization(&keys.server_config());
            });
            start_result.expect("presence::start succeeds once CONNZ responds");
            assert!(
                s.presence.is_online("b"),
                "expected CONNZ seed to mark already-connected b online before start returned"
            );
            assert!(!s.presence.is_online("a"));

            // A subsequent main agent connect for `a` arrives via CONNECT advisory and marks `a` online.
            let _main_a = connect_main(&live, "a", &a).await;
            until(&s.presence, Duration::from_secs(5), |p| p.is_online("a")).await;
        }

        /// Updating an existing `orbit_node_state` stream that has `max_age = 75 s` via
        /// `bucket()` drops `max_age` to zero in place without losing stored node entries.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_bucket_drops_existing_max_age_without_losing_entries(_app: Application) {
            let (a,) = (KeyPair::new_user(),);
            let live = Live::start(&[("a", &a)]).await;
            let js = jetstream::new(live.hub.clone());
            let name = kv::node_state_bucket("alt");
            let mut old_cfg = bucket_config(&name);
            old_cfg.max_age = Duration::from_secs(75);
            js.create_stream(old_cfg).await.unwrap();

            let node_a = live.node("a", &a).await;
            let js_a = jetstream::new(node_a.clone());
            kv::put(
                &js_a,
                kv::node_state_subject("alt", "a"),
                node_state_bytes("a", uuid::Uuid::new_v4(), 1),
            )
            .await
            .unwrap();

            let store = bucket(&live.hub, "alt").await.unwrap();
            let mut stream = store.stream.clone();
            let info = stream.info().await.unwrap();
            assert_eq!(info.config.max_age, Duration::ZERO);
            assert!(
                store.entry("a").await.unwrap().is_some(),
                "existing entry must survive max_age update"
            );
        }

        /// `purge_node_state` removes only the target node's KV key (`get` returns `None`) while
        /// leaving sibling nodes' entries intact.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_purge_node_state_removes_only_target_key(app: Application) {
            let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
            let live = Live::start(&[("a", &a), ("b", &b)]).await;
            let s = hub(&app, &live, &[("a", &a), ("b", &b)]).await;
            let store = bucket(&live.hub, &s.subject_prefix).await.unwrap();

            for (name, kp) in [("a", &a), ("b", &b)] {
                let conn = live.node(name, kp).await;
                let js = jetstream::new(conn);
                kv::put(
                    &js,
                    kv::node_state_subject(&s.subject_prefix, name),
                    node_state_bytes(name, uuid::Uuid::new_v4(), 1),
                )
                .await
                .unwrap();
            }
            assert!(store.get("a").await.unwrap().is_some());
            assert!(store.get("b").await.unwrap().is_some());

            purge_node_state(&s, &["a".into()]).await.unwrap();
            assert!(
                store.get("a").await.unwrap().is_none(),
                "purged node key must return nothing"
            );
            assert!(
                store.get("b").await.unwrap().is_some(),
                "sibling node key must remain intact"
            );
        }
    }
}
