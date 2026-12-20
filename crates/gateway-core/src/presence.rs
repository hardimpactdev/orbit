//! Node presence and node state, read from the two JetStream KV buckets the agents put into ([`orbit_proto::kv`]).
//!
//! The Gateway makes both buckets at start, seeds its view from what they hold, then follows them with one watch each.
//! [`Presence`] is the view of the presence bucket and owns the Gateway's single liveness rule: a node is online from a
//! presence put until [`PRESENCE_MAX_AGE_SECS`] after it, unless another put comes first. The bucket's max age drops
//! the key at that time, but the server sends a watch nothing when it does, so the Gateway keeps every online node's
//! deadline itself ([`Deadlines`]) and one timer for the nearest. When it fires, the node goes offline and clients get
//! `node.updated`. Node states go into [`crate::converge::NodeStates`].
//!
//! Unchanged heartbeats do not write SQLite. Admission records the seal key once and records changes to the agent's
//! build or running runtime version ([`db::admit_presence`]).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_nats::jetstream::{
    self,
    kv::{Entry, Operation, Store},
    stream,
};
use chrono::{DateTime, Utc};
use futures::{StreamExt, TryStreamExt};
use orbit_proto::{
    Heartbeat, InstallOutcome,
    kv::{self, NODE_STATE_MAX_AGE_SECS, PRESENCE_MAX_AGE_SECS},
    seal,
    state::NodeState,
};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::{
    AppState,
    db::{self, SealKeyRecord},
};

/// How long a presence put keeps a node online.
const PRESENCE_WINDOW: Duration = Duration::from_secs(PRESENCE_MAX_AGE_SECS);

/// A node's agent presence, including operator nodes that run no agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// The node is registered without an agent.
    Agentless,
    /// A presence put arrived within the last [`PRESENCE_MAX_AGE_SECS`].
    Online,
    /// The node checked in before but has no live presence. `since` is its last put this Gateway saw, if any.
    Offline { since: Option<DateTime<Utc>> },
    /// The node never checked in: it has no seal key and this Gateway never saw a put from it.
    NotSeen,
}

impl Liveness {
    /// Whether the node is online.
    #[must_use]
    pub const fn is_online(self) -> bool {
        matches!(self, Self::Online)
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

    /// The node's last presence put while offline, when this Gateway saw one.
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

/// The newest presence put of one node.
#[derive(Debug, Clone)]
struct Seen {
    heartbeat: Heartbeat,
    /// When the bucket stored the put.
    at: DateTime<Utc>,
    online: bool,
}

/// The Gateway's view of the presence bucket: each node's newest heartbeat, when it was put, and whether it is still
/// online. Every change bumps [`Presence::changes`].
#[derive(Clone)]
pub struct Presence {
    nodes: Arc<RwLock<HashMap<String, Seen>>>,
    changed: Arc<watch::Sender<u64>>,
}

impl Default for Presence {
    fn default() -> Self {
        Self {
            nodes: Arc::default(),
            changed: Arc::new(watch::channel(0).0),
        }
    }
}

impl Presence {
    /// Takes a put of `heartbeat` stored at `at`: the node is online. Answers whether it was not online before.
    fn put(&self, heartbeat: Heartbeat, at: DateTime<Utc>) -> bool {
        let came_online = {
            let mut nodes = self.nodes.write().expect("presence lock poisoned");
            let was = nodes.get(&heartbeat.node).is_some_and(|s| s.online);
            nodes.insert(
                heartbeat.node.clone(),
                Seen {
                    heartbeat,
                    at,
                    online: true,
                },
            );
            !was
        };
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
        came_online
    }

    /// The node's presence ran out: it is offline. Answers whether it was online.
    fn expire(&self, node: &str) -> bool {
        let went_offline = self
            .nodes
            .write()
            .expect("presence lock poisoned")
            .get_mut(node)
            .is_some_and(|s| std::mem::replace(&mut s.online, false));
        if went_offline {
            self.changed.send_modify(|n| *n = n.wrapping_add(1));
        }
        went_offline
    }

    /// Forgets the node: it was removed, or got new credentials, so its next put is admitted again.
    pub fn forget(&self, node: &str) {
        self.nodes
            .write()
            .expect("presence lock poisoned")
            .remove(node);
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// The node's newest heartbeat, online or not.
    #[cfg(any(test, feature = "test-fixtures"))]
    #[must_use]
    pub fn newest(&self, node: &str) -> Option<Heartbeat> {
        self.seen(node).map(|s| s.heartbeat)
    }

    /// The heartbeat of a node whose presence has yet to expire.
    pub fn online_heartbeat(&self, node: &str) -> Option<Heartbeat> {
        self.seen(node).filter(|s| s.online).map(|s| s.heartbeat)
    }

    /// When the bucket stored the node's newest put.
    #[must_use]
    pub fn last_seen(&self, node: &str) -> Option<DateTime<Utc>> {
        self.seen(node).map(|s| s.at)
    }

    fn seen(&self, node: &str) -> Option<Seen> {
        self.nodes
            .read()
            .expect("presence lock poisoned")
            .get(node)
            .cloned()
    }

    /// Projects liveness from the node's registration and presence.
    ///
    /// `checked_in` is absent for an operator node. For a managed node, it records whether the
    /// agent has ever checked in.
    #[must_use]
    pub fn liveness(&self, node: &str, checked_in: Option<bool>) -> Liveness {
        let Some(checked_in) = checked_in else {
            return Liveness::Agentless;
        };
        match self.seen(node) {
            Some(s) if s.online => Liveness::Online,
            Some(s) => Liveness::Offline { since: Some(s.at) },
            None if checked_in => Liveness::Offline { since: None },
            None => Liveness::NotSeen,
        }
    }

    /// [`Self::liveness`] of a node record.
    #[must_use]
    pub fn of(&self, node: &db::Node) -> Liveness {
        self.liveness(&node.name, node.agent.then(|| node.has_checked_in()))
    }

    /// Whether the node is online now.
    #[must_use]
    pub fn is_online(&self, node: &str) -> bool {
        self.seen(node).is_some_and(|s| s.online)
    }

    /// A receiver that changes on every put, expiry or forget, for a job that waits on the view.
    #[must_use]
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// The view of the presence bucket of the test Gateways on database file `path`: every Gateway started on that file
    /// shares it, as Gateways share the bucket.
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

    /// A put as the agent makes it, for tests: records a seal key for the node when it has none, and takes a
    /// heartbeat stored at `at`; online when `at` is within the presence window.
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

    /// Takes `heartbeat` as a put stored at `at`, for tests; online when `at` is within the presence window.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn test_put(&self, heartbeat: Heartbeat, at: DateTime<Utc>) {
        let node = heartbeat.node.clone();
        self.put(heartbeat, at);
        if Utc::now() - at > chrono::TimeDelta::seconds(PRESENCE_MAX_AGE_SECS as i64) {
            self.expire(&node);
        }
    }
}

/// A put as the agent makes it, into the presence view of the test's application ([`Presence::test_heartbeat`]).
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_heartbeat(node: &str, at: DateTime<Utc>) -> db::Result<bool> {
    let state = laravel::container::resolve::<AppState>().await?;
    state.presence.test_heartbeat(node, at).await
}

/// A put of agent `version` stored at `at` from a recorded node, into the presence view of the test's application; the
/// node's seal key stays as it is. False for a node the Gateway does not record.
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

/// Drives the live online-transition path for `node` in tests (matching a presence KV put), firing
/// `node.updated`, ingress catch-up, fleet rollout wake, and Linux task capacity wakeup when the
/// node transitions from offline to online.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn test_come_online(state: &AppState, node: &str, at: DateTime<Utc>) -> db::Result<bool> {
    if db::get_node(node).await?.is_none() {
        return Ok(false);
    }
    let came_online = state.presence.put(test_beat(node), at);
    if came_online {
        node_updated(node).await;
        ingress_came_online(state, node).await;
        if let Some(wake) = state.hooks.wake_fleet_rollout {
            wake().await;
        }
        task_node_came_online(node).await;
        retry_replicas(state, node);
    }
    Ok(came_online)
}

/// A heartbeat of node `node` as an agent sends it, for tests.
#[cfg(any(test, feature = "test-fixtures"))]
pub fn test_beat(node: &str) -> Heartbeat {
    Heartbeat {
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

/// Each online node's presence deadline, nearest first. The watch task sleeps until [`Deadlines::next`] and takes
/// [`Deadlines::expired`] when it wakes; nothing polls.
#[derive(Debug, Default)]
pub struct Deadlines {
    by_node: HashMap<String, Instant>,
    order: BTreeSet<(Instant, String)>,
}

impl Deadlines {
    /// Sets `node`'s deadline to `at`, replacing the one it had.
    pub fn set(&mut self, node: &str, at: Instant) {
        if let Some(old) = self.by_node.insert(node.to_owned(), at) {
            self.order.remove(&(old, node.to_owned()));
        }
        self.order.insert((at, node.to_owned()));
    }

    /// Drops `node`'s deadline.
    pub fn remove(&mut self, node: &str) {
        if let Some(old) = self.by_node.remove(node) {
            self.order.remove(&(old, node.to_owned()));
        }
    }

    /// The nearest deadline.
    pub fn next(&self) -> Option<Instant> {
        self.order.first().map(|(at, _)| *at)
    }

    /// Takes every node whose deadline is at or before `now`, nearest first.
    pub fn expired(&mut self, now: Instant) -> Vec<String> {
        let mut out = Vec::new();
        while let Some((at, _)) = self.order.first() {
            if *at > now {
                break;
            }
            let (_, node) = self.order.pop_first().expect("a first deadline");
            self.by_node.remove(&node);
            out.push(node);
        }
        out
    }
}

/// The stream config of a node KV bucket: one value per key that lives `max_age`. No rollups, so a node's put can
/// never purge another node's key, and no per-message TTL, so a node cannot make its own key outlive `max_age`.
fn bucket_config(bucket: &str, max_age: Duration) -> stream::Config {
    stream::Config {
        name: format!("KV_{bucket}"),
        subjects: vec![kv::key_subject(bucket, ">")],
        max_messages_per_subject: 1,
        max_age,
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

/// Makes (or brings up to date) the presence and node state buckets.
pub async fn buckets(nats: &async_nats::Client, prefix: &str) -> anyhow::Result<(Store, Store)> {
    let js = jetstream::new(nats.clone());
    let mut stores = Vec::new();
    for (bucket, max_age) in [
        (kv::presence_bucket(prefix), PRESENCE_WINDOW),
        (
            kv::node_state_bucket(prefix),
            Duration::from_secs(NODE_STATE_MAX_AGE_SECS),
        ),
    ] {
        js.create_or_update_stream(bucket_config(&bucket, max_age))
            .await
            .map_err(|e| anyhow::anyhow!("make KV bucket {bucket}: {e}"))?;
        stores.push(
            js.get_key_value(&bucket)
                .await
                .map_err(|e| anyhow::anyhow!("open KV bucket {bucket}: {e}"))?,
        );
    }
    let node_states = stores.pop().expect("two buckets");
    let presence = stores.pop().expect("two buckets");
    Ok((presence, node_states))
}

/// A bucket's current values and the stream sequence they were read at: a watch from the next sequence misses nothing.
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

/// The stored time of an entry on the Gateway's clock: never later than now, so a server clock ahead of the
/// Gateway's cannot stretch a node's presence.
fn stored_at(entry: &Entry, now: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp(entry.created.unix_timestamp(), entry.created.nanosecond())
        .map_or(now, |at| at.min(now))
}

/// Follows both buckets for the Gateway's life.
struct Follower {
    state: AppState,
    presence: Store,
    node_states: Store,
    deadlines: Deadlines,
}

/// Applies a KV entry to the presence view. Initial snapshots suppress transition side effects.
async fn apply_presence(
    state: &AppState,
    deadlines: &mut Deadlines,
    entry: Entry,
    queue_events: bool,
) {
    let now = Utc::now();
    if entry.operation != Operation::Put {
        deadlines.remove(&entry.key);
        if state.presence.expire(&entry.key) && queue_events {
            node_updated(&entry.key).await;
        }
        return;
    }
    let at = stored_at(&entry, now);
    let Some((node, left, came_online)) = take_put(state, &entry.key, &entry.value, at, now).await
    else {
        return;
    };
    deadlines.set(&node, Instant::now() + left);
    if came_online && queue_events {
        node_updated(&node).await;
        ingress_came_online(state, &node).await;
        if let Some(wake) = state.hooks.wake_fleet_rollout {
            wake().await;
        }
        task_node_came_online(&node).await;
        retry_replicas(state, &node);
    }
}

/// Records `observed`, the state report of `node` stored at `at`. A report that shows the node's settings applied when
/// its last report did not retries the replica refreshes that waited on it, unless it comes from a seed. It compares
/// reports only: a converge receipt that showed them applied first does not hide the change.
async fn record_state(
    state: &AppState,
    node: &db::Node,
    observed: NodeState,
    at: DateTime<Utc>,
    queue_events: bool,
) {
    let applied = crate::converge::settings_applied(&observed, node)
        && !state
            .node_states
            .reported(&node.name, at)
            .is_some_and(|before| crate::converge::settings_applied(&before, node));
    if state.node_states.record(observed, at) {
        node_updated(&node.name).await;
    }
    if applied && queue_events {
        retry_replicas(state, &node.name);
    }
}

/// Drives the live node state path for `observed` in tests (matching a node state KV put).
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

impl Follower {
    /// Takes one node state entry from a node the Gateway knows. A seed (`queue_events` false) wakes nothing.
    async fn node_state(&self, entry: Entry, queue_events: bool) {
        if entry.operation != Operation::Put {
            self.state.node_states.forget(&entry.key);
            return;
        }
        let observed: NodeState = match serde_json::from_slice(&entry.value) {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(node = %entry.key, %err, "bad node state");
                return;
            }
        };
        if observed.node != entry.key {
            tracing::warn!(key = %entry.key, node = %observed.node, "state node does not match its key");
            return;
        }
        // The same bytes say which roles the agent accepts; an older agent says nothing.
        let known_roles = serde_json::from_slice::<orbit_proto::state::KnownRoles>(&entry.value)
            .unwrap_or_default();
        let node_record = match db::get_node(&observed.node).await {
            Ok(Some(n)) if n.nats_key.is_some() => n,
            Ok(_) => return,
            Err(err) => {
                tracing::error!(%err, "read node for state");
                return;
            }
        };
        let at = stored_at(&entry, Utc::now());
        if !observed.instance_power.is_empty() {
            let state = self.state.clone();
            let report = observed.clone();
            // An observed wake can wait for Conn revocations. Do not block the presence watch.
            laravel::task::spawn(
                async move { crate::power_notices::reconcile(&state, &report).await },
            );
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
        self.state
            .node_states
            .record_known_roles(&node_record.name, known_roles);
        record_state(&self.state, &node_record, observed, at, queue_events).await;
    }

    /// Seeds the view from both buckets: a node whose presence is in the bucket is online at once.
    async fn seed(&mut self) -> anyhow::Result<(u64, u64)> {
        let (entries, presence_seq) = snapshot(&self.presence).await?;
        for entry in entries {
            apply_presence(&self.state, &mut self.deadlines, entry, false).await;
        }
        let (entries, state_seq) = snapshot(&self.node_states).await?;
        for entry in entries {
            self.node_state(entry, false).await;
        }
        Ok((presence_seq, state_seq))
    }

    /// Follows both buckets from the sequences after a seed, and takes each presence deadline as it passes.
    async fn follow(&mut self, (presence_seq, state_seq): (u64, u64)) -> anyhow::Result<()> {
        let mut presence = self
            .presence
            .watch_all_from_revision(presence_seq + 1)
            .await?;
        let mut states = self
            .node_states
            .watch_all_from_revision(state_seq + 1)
            .await?;
        loop {
            let next = self.deadlines.next();
            tokio::select! {
                entry = presence.next() => {
                    let entry = entry.ok_or_else(|| anyhow::anyhow!("presence watch ended"))??;
                    apply_presence(&self.state, &mut self.deadlines, entry, true).await;
                }
                entry = states.next() => {
                    let entry = entry.ok_or_else(|| anyhow::anyhow!("node state watch ended"))??;
                    self.node_state(entry, true).await;
                }
                () = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
                    for node in self.deadlines.expired(Instant::now()) {
                        if self.state.presence.expire(&node) {
                            node_updated(&node).await;
                        }
                    }
                }
            }
        }
    }
}

/// Takes the presence put `value` of key `key`, stored at `at`, into the view: the node, how long its presence still
/// lasts at `now`, and whether it came online. `None` for a put the Gateway does not take: a bad heartbeat, one that
/// names another node than its key, one from a node the Gateway does not know or whose NATS key was revoked, or one
/// already past the presence window. The first put the Gateway takes from a node records its seal key.
pub async fn take_put(
    state: &AppState,
    key: &str,
    value: &[u8],
    at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<(String, Duration, bool)> {
    let hb: Heartbeat = match serde_json::from_slice(value) {
        Ok(hb) => hb,
        Err(err) => {
            tracing::warn!(node = %key, %err, "bad heartbeat");
            return None;
        }
    };
    // The key names the node: only that node may put it.
    if hb.node != key {
        tracing::warn!(key, node = %hb.node, "heartbeat node does not match its key");
        return None;
    }
    if !seal::contributory(&hb.seal_key) {
        tracing::warn!(node = %hb.node, "heartbeat with an unusable seal key ignored");
        return None;
    }
    let left = PRESENCE_WINDOW.saturating_sub((now - at).to_std().unwrap_or_default());
    if left.is_zero() {
        return None;
    }
    // Unchanged presence does not touch SQLite. A swap only updates the Tool's running
    // version after it finishes.
    let admitted = state.presence.online_heartbeat(&hb.node).is_some_and(|k| {
        k.seal_key == hb.seal_key
            && k.version == hb.version
            && (stable_runtime(&hb).is_none() || stable_runtime(&k) == stable_runtime(&hb))
    });
    let seal = if admitted {
        SealKeyRecord::Same
    } else {
        admit(&hb).await?
    };
    let node = hb.node.clone();
    // A new agent process on a node that stayed online: an update or any restart fits inside the presence window, and
    // every agent reports the same `version`, so the process's own start time is what changes.
    let restarted = state
        .presence
        .online_heartbeat(&node)
        .is_some_and(|known| known.started_at != hb.started_at);
    let came_online = state.presence.put(hb, at);
    if restarted && !came_online {
        let node = node.clone();
        laravel::task::spawn(async move {
            if task_node(&node).await.is_some() {
                crate::extensions::spawn_node_agent_returned(node).await;
            }
        });
    }
    if seal == SealKeyRecord::Recorded {
        match db::get_node(&node).await {
            Ok(Some(record)) if record.platform == "macos" && record.agent => {
                // Linux dispatches convergence after setup and role application.
                let node = node.clone();
                laravel::task::spawn(async move { crate::extensions::node_converged(&node).await });
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(%node, %err, "read node after first check-in"),
        }
    }
    Some((node, left, came_online))
}

fn stable_runtime(hb: &Heartbeat) -> Option<&str> {
    hb.install
        .as_ref()
        .is_none_or(|install| install.outcome != InstallOutcome::Swapping)
        .then_some(hb.runtime_version.as_deref())
        .flatten()
}

/// Admits known nodes with a NATS key and records their initial seal key and changed agent version.
async fn admit(hb: &Heartbeat) -> Option<SealKeyRecord> {
    match db::admit_presence(&hb.node, &hb.seal_key, &hb.version, stable_runtime(hb)).await {
        Ok(Some(SealKeyRecord::Recorded)) => {
            tracing::info!(node = %hb.node, "seal key recorded");
            Some(SealKeyRecord::Recorded)
        }
        Ok(Some(SealKeyRecord::Different)) => {
            tracing::warn!(
                node = %hb.node,
                "heartbeat carries another seal key than the one recorded; orders stay sealed to the recorded key (issue new credentials to change it)"
            );
            Some(SealKeyRecord::Different)
        }
        Ok(Some(seal)) => Some(seal),
        Ok(None) => {
            tracing::debug!(node = %hb.node, "heartbeat from unknown or unkeyed node ignored");
            None
        }
        Err(err) => {
            tracing::error!(%err, node = %hb.node, "admit heartbeat");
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

/// A task node's agent is back: a Linux one frees task capacity, and either kind tells extensions, so a macOS task start
/// that failed while its runner node was offline retries.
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

/// Whether `node` runs task instances, and which kind of node it is. Only an agent reports presence, so a macOS node
/// that came online runs one.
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

/// Makes both buckets and seeds the view from them, so the Gateway answers with every node's presence from its first
/// request. Then follows the buckets until the Gateway stops; a watch that ends is opened again after a fresh seed.
pub async fn start(state: &AppState) -> anyhow::Result<()> {
    let (presence, node_states) = buckets(&state.nats, &state.subject_prefix).await?;
    let mut follower = Follower {
        state: state.clone(),
        presence,
        node_states,
        deadlines: Deadlines::default(),
    };
    let seeded = follower.seed().await?;
    laravel::task::spawn(async move {
        let mut from = seeded;
        loop {
            if let Err(err) = follower.follow(from).await {
                tracing::warn!(%err, "KV watch lost; seeding again");
            }
            from = loop {
                match follower.seed().await {
                    Ok(from) => break from,
                    Err(err) => {
                        tracing::warn!(%err, "seed from KV failed");
                        // NATS reconnects by itself; this only paces the retry.
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            };
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadlines_come_nearest_first_and_a_new_put_moves_one() {
        let t0 = Instant::now();
        let mut d = Deadlines::default();
        assert_eq!(d.next(), None);
        d.set("a", t0 + Duration::from_secs(15));
        d.set("b", t0 + Duration::from_secs(10));
        assert_eq!(d.next(), Some(t0 + Duration::from_secs(10)));
        // b puts again: its deadline moves past a's.
        d.set("b", t0 + Duration::from_secs(20));
        assert_eq!(d.next(), Some(t0 + Duration::from_secs(15)));
        assert!(d.expired(t0 + Duration::from_secs(14)).is_empty());
        assert_eq!(d.expired(t0 + Duration::from_secs(15)), vec!["a"]);
        assert_eq!(d.next(), Some(t0 + Duration::from_secs(20)));
        d.remove("b");
        assert_eq!(d.next(), None);
        assert!(d.expired(t0 + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn every_passed_deadline_expires_at_once() {
        let t0 = Instant::now();
        let mut d = Deadlines::default();
        for (node, secs) in [("c", 3), ("a", 1), ("b", 2), ("d", 9)] {
            d.set(node, t0 + Duration::from_secs(secs));
        }
        assert_eq!(d.expired(t0 + Duration::from_secs(5)), vec!["a", "b", "c"]);
        assert_eq!(d.next(), Some(t0 + Duration::from_secs(9)));
    }

    #[test]
    fn liveness_follows_puts_and_expiry() {
        let p = Presence::default();
        assert_eq!(p.liveness("a", Some(false)), Liveness::NotSeen);
        assert_eq!(
            p.liveness("a", Some(true)),
            Liveness::Offline { since: None }
        );
        let at = Utc::now();
        let mut changes = p.changes();
        assert!(p.put(test_beat("a"), at));
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        assert_eq!(p.liveness("a", Some(true)), Liveness::Online);
        assert_eq!(p.liveness("a", None), Liveness::Agentless);
        assert!(
            !p.put(test_beat("a"), at),
            "a second put is no change of liveness"
        );
        assert!(p.expire("a"));
        assert!(changes.has_changed().unwrap());
        assert!(!p.expire("a"), "offline once");
        assert_eq!(
            p.liveness("a", Some(true)),
            Liveness::Offline { since: Some(at) }
        );
        assert_eq!(
            p.liveness("a", Some(true)).agent_json(),
            json!({"state": "offline", "since": at})
        );
        p.forget("a");
        assert_eq!(p.liveness("a", Some(false)), Liveness::NotSeen);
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
            db::set_role(node, role, "active", now).await.unwrap();
        }
        let entry = |node: &str, operation| Entry {
            bucket: "presence".into(),
            key: node.into(),
            value: serde_json::to_vec(&test_beat(node)).unwrap().into(),
            revision: 1,
            delta: 0,
            created: time::OffsetDateTime::now_utc(),
            operation,
            seen_current: true,
        };
        let mut deadlines = Deadlines::default();
        apply_presence(&state, &mut deadlines, entry("edge", Operation::Put), false).await;
        assert!(state.presence.is_online("edge"));
        apply_presence(&state, &mut deadlines, entry("edge", Operation::Put), true).await;
        apply_presence(&state, &mut deadlines, entry("other", Operation::Put), true).await;
        assert_eq!(TRIGGERS.load(Ordering::Relaxed), 0);
        apply_presence(
            &state,
            &mut deadlines,
            entry("edge", Operation::Delete),
            true,
        )
        .await;
        assert!(!state.presence.is_online("edge"));
        apply_presence(&state, &mut deadlines, entry("edge", Operation::Put), true).await;
        apply_presence(&state, &mut deadlines, entry("edge", Operation::Put), true).await;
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
        let templates = |state: &AppState| {
            state
                .node_states
                .reported("studio", now)
                .unwrap()
                .vm_templates
        };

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

    /// The live tests: a real `nats-server` with the Gateway's auth callout and two nodes, `a` and `b`.
    mod live {
        use std::time::Duration;

        use laravel::Application;
        use nkeys::KeyPair;
        use orbit_proto::kv;
        use serde_json::{Value, json};

        use super::super::*;
        use crate::api::tests::state;
        use crate::nats_auth::tests::Live;

        /// A heartbeat node `node` puts, as its agent does.
        fn beat(node: &str) -> Vec<u8> {
            serde_json::to_vec(&test_beat(node)).unwrap()
        }

        /// A node state node `node` puts.
        fn node_state(node: &str) -> Vec<u8> {
            serde_json::to_vec(&json!({
                "node": node, "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "s",
            }))
            .unwrap()
        }

        /// The Gateway's state on `live`, with nodes `a` and `b` recorded and keyed, and an empty view.
        async fn gateway(app: &Application, live: &Live) -> AppState {
            let mut s = (*state(app).await).clone();
            s.nats = live.gateway.clone();
            s.subject_prefix = "alt".into();
            s.presence = Presence::default();
            s.node_states = crate::converge::NodeStates::default();
            for node in ["a", "b"] {
                db::insert_node(node, "10.0.0.1", &[], Utc::now())
                    .await
                    .unwrap();
                db::set_nats_key(node, &format!("key-{node}"))
                    .await
                    .unwrap();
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

        /// The `node.updated` events of node `a` that arrive within a moment: the view changes before its event is
        /// queued.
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

        /// A node puts its own presence and state keys and nothing else: not another node's key, no rollup that would
        /// purge another node's key, no TTL that would outlive the bucket's max age, and no JetStream API to read a
        /// bucket or have stored bytes sent anywhere.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_a_node_puts_only_its_own_keys_and_reads_none(_app: Application) {
            let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
            let live = Live::start(&[("a", &a), ("b", &b)]).await;
            let (presence, node_states) = buckets(&live.gateway, "alt").await.unwrap();
            let (node_a, node_b) = (live.node("a", &a).await, live.node("b", &b).await);
            let (js_a, js_b) = (
                jetstream::new(node_a.clone()),
                jetstream::new(node_b.clone()),
            );
            kv::put(&js_a, kv::presence_subject("alt", "a"), beat("a"))
                .await
                .unwrap();
            kv::put(&js_a, kv::node_state_subject("alt", "a"), node_state("a"))
                .await
                .unwrap();
            kv::put(&js_b, kv::presence_subject("alt", "b"), beat("b"))
                .await
                .unwrap();
            assert!(presence.entry("a").await.unwrap().is_some());
            assert!(node_states.entry("a").await.unwrap().is_some());

            // Another node's keys.
            for subject in [
                kv::presence_subject("alt", "b"),
                kv::node_state_subject("alt", "b"),
                kv::presence_subject("alt", "c"),
            ] {
                let put = tokio::time::timeout(
                    Duration::from_secs(2),
                    kv::put(&js_a, subject.clone(), beat("b")),
                )
                .await;
                assert!(!matches!(put, Ok(Ok(()))), "{subject}");
            }
            // Its own key with a rollup or a TTL: the bucket refuses both.
            for (header, value) in [
                ("Nats-Rollup", "all"),
                ("Nats-Rollup", "sub"),
                ("Nats-TTL", "never"),
            ] {
                let mut headers = async_nats::HeaderMap::new();
                headers.insert(header, value);
                let put = js_a
                    .publish_with_headers(
                        kv::presence_subject("alt", "a"),
                        headers,
                        beat("a").into(),
                    )
                    .await
                    .unwrap()
                    .await;
                assert!(put.is_err(), "{header}: {value}");
            }
            assert_eq!(
                presence.entry("b").await.unwrap().unwrap().operation,
                Operation::Put
            );

            // No JetStream API on either bucket, its own keys included.
            let quick = Duration::from_secs(1);
            let request = async |api: String, body: Value| {
                let answer =
                    tokio::time::timeout(quick, node_a.request(api, body.to_string().into()))
                        .await
                        .ok()?
                        .ok()?;
                serde_json::from_slice::<Value>(&answer.payload)
                    .ok()
                    .filter(|v| v.get("error").is_none())
            };
            for bucket in [kv::presence_bucket("alt"), kv::node_state_bucket("alt")] {
                let stream = format!("KV_{bucket}");
                for (api, body) in [
                    (format!("$JS.API.STREAM.INFO.{stream}"), json!({})),
                    (
                        format!("$JS.API.DIRECT.GET.{stream}"),
                        json!({"last_by_subj": format!("$KV.{bucket}.a")}),
                    ),
                    (
                        format!("$JS.API.DIRECT.GET.{stream}.$KV.{bucket}.a"),
                        json!({}),
                    ),
                    (
                        format!("$JS.API.STREAM.MSG.GET.{stream}"),
                        json!({"seq": 1}),
                    ),
                    (
                        format!("$JS.API.CONSUMER.CREATE.{stream}"),
                        json!({"stream_name": stream}),
                    ),
                    (format!("$JS.API.STREAM.PURGE.{stream}"), json!({})),
                    (format!("$JS.API.STREAM.DELETE.{stream}"), json!({})),
                    (
                        format!("$JS.API.STREAM.UPDATE.{stream}"),
                        json!({"name": stream}),
                    ),
                ] {
                    assert_eq!(request(api.clone(), body).await, None, "{api}");
                }
            }
            assert!(
                !matches!(
                    tokio::time::timeout(quick, js_a.get_key_value(kv::presence_bucket("alt")))
                        .await,
                    Ok(Ok(_))
                ),
                "a node opened the presence bucket"
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
            let violations = live.violations();
            assert!(
                violations.iter().any(|v| v.contains("$KV.alt_presence.b")),
                "{violations:?}"
            );
            assert!(
                violations
                    .iter()
                    .any(|v| v.contains("$JS.API.STREAM.INFO.KV_alt_presence")),
                "{violations:?}"
            );
        }

        /// The Gateway sees a node's puts at once, takes it offline when its presence runs out (one `node.updated`
        /// each way), and a Gateway that starts again sees every node that still puts, and its state, before it
        /// serves anything.
        #[laravel::test(app = crate::testing::testing)]
        #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
        async fn live_nats_the_gateway_follows_presence_and_a_restart_sees_nodes_at_once(
            app: Application,
        ) {
            let (a, b) = (KeyPair::new_user(), KeyPair::new_user());
            let live = Live::start(&[("a", &a), ("b", &b)]).await;
            let s = gateway(&app, &live).await;
            start(&s).await.unwrap();
            let (node_a, node_b) = (live.node("a", &a).await, live.node("b", &b).await);
            let (js_a, js_b) = (jetstream::new(node_a), jetstream::new(node_b));
            node_updates(&s).await;

            let a_beat = beat("a");
            kv::put(&js_a, kv::presence_subject("alt", "a"), a_beat.clone())
                .await
                .unwrap();
            kv::put(&js_a, kv::node_state_subject("alt", "a"), node_state("a"))
                .await
                .unwrap();
            until(&s.presence, Duration::from_secs(5), |p| p.is_online("a")).await;
            let a_node = db::get_node("a").await.unwrap().unwrap();
            assert!(
                a_node.seal_key.is_some(),
                "the first put recorded the seal key"
            );
            assert_eq!(a_node.version.as_deref(), Some("0.1.0"));
            assert!(
                arriving_updates(&s).await >= 1,
                "no node.updated when a came online"
            );

            // The next put changes nothing in the database: no event, no write.
            let first_seen = s.presence.last_seen("a");
            kv::put(&js_a, kv::presence_subject("alt", "a"), a_beat)
                .await
                .unwrap();
            until(&s.presence, Duration::from_secs(5), |p| {
                p.last_seen("a") != first_seen
            })
            .await;
            let last_put = std::time::Instant::now();
            assert_eq!(node_updates(&s).await, 0);
            let started = std::time::Instant::now();
            while s.node_states.fresh("a", Utc::now()).is_none() {
                assert!(started.elapsed() < Duration::from_secs(5), "no node state");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            // b keeps putting; a stops. a goes offline at its deadline, b stays online.
            let putting = tokio::spawn(async move {
                loop {
                    kv::put(&js_b, kv::presence_subject("alt", "b"), beat("b"))
                        .await
                        .unwrap();
                    kv::put(&js_b, kv::node_state_subject("alt", "b"), node_state("b"))
                        .await
                        .unwrap();
                    tokio::time::sleep(Duration::from_secs(orbit_proto::HEARTBEAT_INTERVAL_SECS))
                        .await;
                }
            });
            until(&s.presence, Duration::from_secs(20), |p| !p.is_online("a")).await;
            let offline_after = last_put.elapsed();
            assert!(
                offline_after >= Duration::from_secs(14)
                    && offline_after <= Duration::from_secs(16),
                "offline {offline_after:?} after the last put"
            );
            assert!(matches!(
                s.presence.liveness("a", Some(true)),
                Liveness::Offline { since: Some(_) }
            ));
            assert_eq!(
                arriving_updates(&s).await,
                1,
                "one node.updated when a went offline"
            );
            assert!(s.presence.is_online("b"));

            // A Gateway that starts again: its view comes from the buckets before start answers.
            let mut again = s.clone();
            again.presence = Presence::default();
            again.node_states = crate::converge::NodeStates::default();
            start(&again).await.unwrap();
            assert!(again.presence.is_online("b"));
            assert!(again.node_states.fresh("b", Utc::now()).is_some());
            assert_eq!(
                again.presence.liveness("a", Some(true)),
                Liveness::Offline { since: None }
            );
            putting.abort();
        }
    }
}
