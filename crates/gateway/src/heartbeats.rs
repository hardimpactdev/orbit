//! Records agent heartbeats for known nodes (`last_seen` and `version` in the `nodes` table),
//! keeps the newest heartbeat in memory ([`Agents`]), supervises the NATS heartbeat subscriber,
//! and owns the Gateway's single node liveness rule ([`Agents::liveness`]).
//!
//! Ported from Orbit's `Domain/NodeFacts/NodeAgentLiveness.php`,
//! `Domain/AgentView/AgentStateView.php`, and `Infrastructure/AgentView/AgentViewSubscriber.php`:
//! - A node is [`Liveness::Online`] when the heartbeat subscriber is current (updated within
//!   [`SUBSCRIBER_STALE_SECS`] and connected) and the node was heard within [`ONLINE_WINDOW_SECS`]
//!   (inclusive).
//! - While the subscriber is absent, disconnected, stale (> 30 s), or still within its 15 s
//!   startup/recovery listening window for a node without a fresh heartbeat, liveness is
//!   [`Liveness::Unknown`] rather than [`Liveness::Offline`].
//! - Once the subscriber is current and settled, a node with no fresh heartbeat is
//!   [`Liveness::NotSeen`] (never heard) or [`Liveness::Offline`] (heard before).

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use futures::StreamExt;
use orbit_proto::{Heartbeat, ONLINE_WINDOW_SECS, seal, subject};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    AppState,
    db::{self, SealKeyRecord},
};

/// Seconds after its last receive or NATS health confirmation during which the heartbeat
/// subscriber counts as current (Orbit's `AgentStateView::SubscriberSeconds`).
pub const SUBSCRIBER_STALE_SECS: i64 = 30;

/// How often the heartbeat subscriber confirms NATS health while idle (Orbit's
/// `AgentViewSubscriber::HealthSeconds`).
const SUBSCRIBER_HEALTH_INTERVAL: Duration = Duration::from_secs(5);

/// Maximum wait for a NATS ping/pong (`flush`) during a subscriber health check.
const SUBSCRIBER_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// Initial and maximum backoff when restarting a dropped or stalled heartbeat subscription
/// (Orbit's `AgentViewSubscriber::MaxBackoffSeconds`).
const RECONNECT_BASE: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// A node's agent liveness, matching Orbit's `NodeAgentState` and `NodeAgentData`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    /// Subscriber is current and a heartbeat arrived within [`ONLINE_WINDOW_SECS`] (15 s).
    Online,
    /// Subscriber is current and settled; the node was last heard at `since` (> 15 s ago).
    Offline { since: DateTime<Utc> },
    /// Subscriber is current and settled; the Gateway has never received a heartbeat from it.
    NotSeen,
    /// Subscriber is absent, disconnected, stale (> 30 s), or still settling after start/recovery.
    Unknown,
}

impl Liveness {
    /// Whether the node is confirmed online.
    #[must_use]
    pub const fn is_online(self) -> bool {
        matches!(self, Self::Online)
    }

    /// Orbit's `NodeAgentState` string value.
    #[must_use]
    pub const fn state(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline { .. } => "offline",
            Self::NotSeen => "not_seen",
            Self::Unknown => "unknown",
        }
    }

    /// The last heartbeat time while offline; `None` for every other state.
    #[must_use]
    pub const fn since(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Offline { since } => Some(since),
            Self::Online | Self::NotSeen | Self::Unknown => None,
        }
    }

    /// Orbit's `NodeAgentData` JSON object (`{"state": ..., "since": ...}`).
    #[must_use]
    pub fn agent_json(self) -> Value {
        json!({
            "state": self.state(),
            "since": self.since(),
        })
    }
}

/// What the heartbeat subscriber last recorded about itself, reported on `/gateway/status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubscriberStatus {
    /// One of `"healthy"`, `"settling"`, `"stale"`, `"disconnected"`, or `"stopped"`.
    pub state: &'static str,
    /// Whether the subscriber is connected and updated within [`SUBSCRIBER_STALE_SECS`].
    pub current: bool,
    /// Whether the heartbeat subscription is currently connected to NATS.
    pub connected: bool,
    /// Last time the subscriber received a heartbeat or passed a NATS health check.
    pub updated_at: Option<DateTime<Utc>>,
    /// Last time a heartbeat message arrived on the subscription.
    pub last_received_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SubscriberState {
    /// When the current uninterrupted connected listening stretch started.
    listening_since: DateTime<Utc>,
    /// Last time the subscriber proved current (a heartbeat arrived or a NATS health check passed).
    updated_at: DateTime<Utc>,
    /// Last time a heartbeat message arrived on the subscription, if any.
    last_received_at: Option<DateTime<Utc>>,
    /// Whether the heartbeat subscription is currently active and connected.
    connected: bool,
}

/// The error code of an order that needs an optional input the node's agent does not take.
pub const AGENT_OUTDATED: &str = "node.agent_outdated";

/// The optional order inputs a node's agent takes ([`orbit_proto::feature`]), as its newest heartbeat names them. A node
/// whose agent sent no heartbeat since the Gateway started, or an agent from before the features, takes none: the
/// Gateway then sends only the fields such an agent knows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Features {
    node: String,
    names: BTreeSet<String>,
}

impl Features {
    /// The features `node`'s heartbeat `newest` names.
    #[must_use]
    pub fn of(node: &str, newest: Option<&Heartbeat>) -> Self {
        Self {
            node: node.to_owned(),
            names: newest
                .map(|hb| hb.features.iter().cloned().collect())
                .unwrap_or_default(),
        }
    }

    /// An agent that takes every feature of this build.
    #[must_use]
    pub fn all(node: &str) -> Self {
        Self {
            node: node.to_owned(),
            names: orbit_proto::feature::ALL
                .iter()
                .map(|f| (*f).to_owned())
                .collect(),
        }
    }

    /// Whether the agent takes `feature`.
    #[must_use]
    pub fn has(&self, feature: &str) -> bool {
        self.names.contains(feature)
    }

    /// `node.agent_outdated` unless the agent takes `feature`: the order needs it and the agent would refuse it.
    pub fn require(&self, feature: &str) -> Result<(), String> {
        if self.has(feature) {
            return Ok(());
        }
        Err(format!("{AGENT_OUTDATED}: {}", self.outdated(feature)))
    }

    /// Why an order that needs `feature` cannot go to this agent.
    #[must_use]
    pub fn outdated(&self, feature: &str) -> String {
        format!(
            "the agent on node {} does not take {feature}; converge the node's agent first",
            self.node
        )
    }
}

impl AppState {
    /// The optional order inputs `node`'s agent takes ([`Features`]).
    #[must_use]
    pub fn features(&self, node: &str) -> Features {
        // Tests: the fake agent says, or a current agent where there is none.
        #[cfg(test)]
        return self
            .bus
            .agent()
            .map_or_else(|| Features::all(node), |agent| agent.features(node));
        #[cfg(not(test))]
        Features::of(node, self.agents.newest(node).as_ref())
    }
}

/// The newest heartbeat each known node sent (its runtime version, binary digest and last agent
/// swap) together with the heartbeat subscriber's own health, which decides every node's liveness.
#[derive(Clone, Default)]
pub struct Agents {
    newest: Arc<RwLock<HashMap<String, Heartbeat>>>,
    subscriber: Arc<RwLock<Option<SubscriberState>>>,
}

impl Agents {
    /// Agents whose heartbeat intake began at `at` and is currently healthy.
    #[must_use]
    pub fn listening_since(at: DateTime<Utc>) -> Self {
        let agents = Self::default();
        let now = Utc::now().max(at);
        *agents.subscriber.write().expect("subscriber lock poisoned") = Some(SubscriberState {
            listening_since: at,
            updated_at: now,
            last_received_at: None,
            connected: true,
        });
        agents
    }

    pub fn record(&self, heartbeat: Heartbeat) {
        self.newest
            .write()
            .expect("agents lock poisoned")
            .insert(heartbeat.node.clone(), heartbeat);
    }

    pub fn forget(&self, node: &str) {
        self.newest
            .write()
            .expect("agents lock poisoned")
            .remove(node);
    }

    #[must_use]
    pub fn newest(&self, node: &str) -> Option<Heartbeat> {
        self.newest
            .read()
            .expect("agents lock poisoned")
            .get(node)
            .cloned()
    }

    /// Marks the heartbeat subscription live from `at`, starting a new settling window.
    pub fn listening(&self, at: DateTime<Utc>) {
        let mut guard = self.subscriber.write().expect("subscriber lock poisoned");
        let last_received_at = guard.and_then(|s| s.last_received_at);
        *guard = Some(SubscriberState {
            listening_since: at,
            updated_at: at,
            last_received_at,
            connected: true,
        });
    }

    /// Records that a message arrived on the heartbeat subscription at `at`.
    pub fn record_received(&self, at: DateTime<Utc>) {
        let mut guard = self.subscriber.write().expect("subscriber lock poisoned");
        match guard.as_mut() {
            Some(sub) => {
                if !sub.connected || at - sub.updated_at > TimeDelta::seconds(ONLINE_WINDOW_SECS) {
                    sub.listening_since = at;
                }
                sub.updated_at = at;
                sub.last_received_at = Some(at);
                sub.connected = true;
            }
            None => {
                *guard = Some(SubscriberState {
                    listening_since: at,
                    updated_at: at,
                    last_received_at: Some(at),
                    connected: true,
                });
            }
        }
    }

    /// Records that the subscriber confirmed its NATS link is live at `at`.
    ///
    /// If the subscriber had been disconnected or silent for longer than [`ONLINE_WINDOW_SECS`],
    /// the settling window restarts at `at` so nodes get a full heartbeat window to report before
    /// any node can be judged offline.
    pub fn subscriber_heartbeat(&self, at: DateTime<Utc>) {
        let mut guard = self.subscriber.write().expect("subscriber lock poisoned");
        match guard.as_mut() {
            Some(sub) => {
                if !sub.connected || at - sub.updated_at > TimeDelta::seconds(ONLINE_WINDOW_SECS) {
                    sub.listening_since = at;
                }
                sub.updated_at = at;
                sub.connected = true;
            }
            None => {
                *guard = Some(SubscriberState {
                    listening_since: at,
                    updated_at: at,
                    last_received_at: None,
                    connected: true,
                });
            }
        }
    }

    /// Marks the heartbeat subscription disconnected without clearing its last update timestamps.
    pub fn mark_disconnected(&self) {
        if let Some(sub) = self
            .subscriber
            .write()
            .expect("subscriber lock poisoned")
            .as_mut()
        {
            sub.connected = false;
        }
    }

    /// Whether the subscriber has not confirmed health within [`SUBSCRIBER_STALE_SECS`] (30 s).
    #[must_use]
    pub fn subscriber_stale(&self, now: DateTime<Utc>) -> bool {
        match *self.subscriber.read().expect("subscriber lock poisoned") {
            None => true,
            Some(sub) => now - sub.updated_at > TimeDelta::seconds(SUBSCRIBER_STALE_SECS),
        }
    }

    /// The heartbeat subscriber's health snapshot at `now`.
    #[must_use]
    pub fn subscriber_status(&self, now: DateTime<Utc>) -> SubscriberStatus {
        match *self.subscriber.read().expect("subscriber lock poisoned") {
            None => SubscriberStatus {
                state: "stopped",
                current: false,
                connected: false,
                updated_at: None,
                last_received_at: None,
            },
            Some(sub) => {
                let stale = now - sub.updated_at > TimeDelta::seconds(SUBSCRIBER_STALE_SECS);
                let current = sub.connected && !stale;
                let state = if !sub.connected {
                    "disconnected"
                } else if stale {
                    "stale"
                } else if now - sub.listening_since < TimeDelta::seconds(ONLINE_WINDOW_SECS) {
                    "settling"
                } else {
                    "healthy"
                };
                SubscriberStatus {
                    state,
                    current,
                    connected: sub.connected,
                    updated_at: Some(sub.updated_at),
                    last_received_at: sub.last_received_at,
                }
            }
        }
    }

    /// The Gateway's single node liveness rule (Orbit's `NodeAgentLiveness`).
    #[must_use]
    pub fn liveness(&self, last_seen: Option<DateTime<Utc>>, now: DateTime<Utc>) -> Liveness {
        let Some(sub) = *self.subscriber.read().expect("subscriber lock poisoned") else {
            return Liveness::Unknown;
        };
        if !sub.connected || now - sub.updated_at > TimeDelta::seconds(SUBSCRIBER_STALE_SECS) {
            return Liveness::Unknown;
        }
        if let Some(seen) = last_seen
            && now - seen <= TimeDelta::seconds(ONLINE_WINDOW_SECS)
        {
            return Liveness::Online;
        }
        if now - sub.listening_since < TimeDelta::seconds(ONLINE_WINDOW_SECS) {
            return Liveness::Unknown;
        }
        match last_seen {
            Some(since) => Liveness::Offline { since },
            None => Liveness::NotSeen,
        }
    }

    /// Sets the subscriber's listening window and last update timestamps directly for deterministic
    /// tests.
    #[cfg(test)]
    pub fn set_subscriber_state(&self, listening_since: DateTime<Utc>, updated_at: DateTime<Utc>) {
        let mut guard = self.subscriber.write().expect("subscriber lock poisoned");
        let last_received_at = guard.and_then(|s| s.last_received_at);
        *guard = Some(SubscriberState {
            listening_since,
            updated_at,
            last_received_at,
            connected: true,
        });
    }

    /// Sets the subscriber's last update timestamp directly for deterministic stall tests.
    #[cfg(test)]
    pub fn set_subscriber_updated_at(&self, at: DateTime<Utc>) {
        let mut guard = self.subscriber.write().expect("subscriber lock poisoned");
        match guard.as_mut() {
            Some(sub) => sub.updated_at = at,
            None => {
                *guard = Some(SubscriberState {
                    listening_since: at - TimeDelta::seconds(ONLINE_WINDOW_SECS),
                    updated_at: at,
                    last_received_at: None,
                    connected: true,
                });
            }
        }
    }
}

/// Supervises the NATS heartbeat subscription for the life of the Gateway, restarting it with
/// bounded backoff whenever the subscription ends or stalls past [`SUBSCRIBER_STALE_SECS`].
pub async fn run(state: AppState) {
    let mut backoff = RECONNECT_BASE;
    loop {
        match run_once(&state).await {
            Ok(()) => {
                tracing::warn!("heartbeat subscription ended; restarting");
                backoff = RECONNECT_BASE;
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    retry_secs = backoff.as_secs(),
                    "heartbeat subscriber lost; restarting"
                );
            }
        }
        state.agents.mark_disconnected();
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

async fn run_once(state: &AppState) -> anyhow::Result<()> {
    let all = subject::heartbeat_all(&state.subject_prefix);
    let mut sub = state.nats.subscribe(all.clone()).await?;
    tokio::time::timeout(SUBSCRIBER_FLUSH_TIMEOUT, state.nats.flush())
        .await
        .map_err(|_| anyhow::anyhow!("heartbeat subscribe flush timed out"))??;
    state.agents.listening(Utc::now());
    tracing::info!(subject = %all, "heartbeat subscriber listening");
    let mut tick = tokio::time::interval(SUBSCRIBER_HEALTH_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    loop {
        tokio::select! {
            msg = sub.next() => {
                let Some(msg) = msg else {
                    return Ok(());
                };
                let now = Utc::now();
                state.agents.record_received(now);
                handle_message(state, msg, now).await;
            }
            _ = tick.tick() => {
                let connected = state.nats.connection_state() == async_nats::connection::State::Connected;
                let flushed = connected
                    && matches!(
                        tokio::time::timeout(SUBSCRIBER_FLUSH_TIMEOUT, state.nats.flush()).await,
                        Ok(Ok(()))
                    );
                let now = Utc::now();
                if flushed {
                    state.agents.subscriber_heartbeat(now);
                } else {
                    tracing::warn!(connected, "heartbeat subscriber health check failed");
                    state.agents.mark_disconnected();
                    if state.agents.subscriber_stale(now) {
                        anyhow::bail!(
                            "heartbeat subscriber stale for more than {SUBSCRIBER_STALE_SECS}s"
                        );
                    }
                }
            }
        }
    }
}

pub(crate) async fn handle_message(state: &AppState, msg: async_nats::Message, now: DateTime<Utc>) {
    let hb: Heartbeat = match serde_json::from_slice(&msg.payload) {
        Ok(hb) => hb,
        Err(err) => {
            tracing::warn!(subject = %msg.subject, %err, "bad heartbeat");
            return;
        }
    };
    // The subject names the node; never trust a payload that claims another one.
    if msg.subject.as_str() != subject::heartbeat(&state.subject_prefix, &hb.node) {
        tracing::warn!(
            subject = %msg.subject,
            node = %hb.node,
            "heartbeat node does not match subject"
        );
        return;
    }
    // The seal key goes first: node add counts the node as joined at its first heartbeat, and
    // its first order must find the key.
    if !seal::contributory(&hb.seal_key) {
        tracing::warn!(node = %hb.node, "heartbeat with an unusable seal key ignored");
        return;
    }
    // last_seen uses the Gateway's clock so node clock skew cannot mark a node online.
    // Nodes join through node:add only; a heartbeat from an unknown node or a node whose NATS key
    // was revoked (or not yet issued) is ignored.
    match db::record_agent_heartbeat(&hb.node, &hb.seal_key, &hb.version, now).await {
        Ok(Some(SealKeyRecord::Recorded)) => {
            tracing::info!(node = %hb.node, "seal key recorded");
            state.agents.record(hb);
        }
        Ok(Some(SealKeyRecord::Different)) => {
            tracing::warn!(
                node = %hb.node,
                "heartbeat carries another seal key than the one recorded; orders stay sealed to the recorded key (issue new credentials to change it)"
            );
            state.agents.record(hb);
        }
        Ok(Some(SealKeyRecord::Same | SealKeyRecord::Unknown)) => {
            state.agents.record(hb);
        }
        Ok(None) => {
            tracing::debug!(
                node = %hb.node,
                "heartbeat from unknown or unkeyed node ignored"
            );
        }
        Err(err) => tracing::error!(%err, node = %hb.node, "store heartbeat"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node's features are what its newest heartbeat names: none from an agent before them, or before any heartbeat.
    #[test]
    fn features_come_from_the_newest_heartbeat() {
        let old: Heartbeat = serde_json::from_value(json!({
            "node": "n1", "version": "0.1.0", "seal_key": "k",
            "started_at": "2026-12-07T10:00:00Z", "sent_at": "2026-12-07T10:00:05Z"
        }))
        .unwrap();
        let features = Features::of("n1", Some(&old));
        assert!(!features.has(orbit_proto::feature::WAKE_HOLD_MARKER));
        assert_eq!(
            features.require(orbit_proto::feature::LOGS_FLAVOR),
            Err("node.agent_outdated: the agent on node n1 does not take instance.logs.flavor; converge the node's agent first".into())
        );
        assert_eq!(Features::of("n1", None), Features::of("n1", Some(&old)));

        let mut new = old;
        new.features = vec![orbit_proto::feature::WAKE_HOLD_MARKER.into()];
        let features = Features::of("n1", Some(&new));
        assert!(features.has(orbit_proto::feature::WAKE_HOLD_MARKER));
        assert!(!features.has(orbit_proto::feature::WAKE_ADDRESS));
        assert_eq!(
            features.require(orbit_proto::feature::WAKE_HOLD_MARKER),
            Ok(())
        );
    }

    fn settled_agents(now: DateTime<Utc>) -> Agents {
        let agents = Agents::default();
        agents.set_subscriber_state(now - TimeDelta::seconds(ONLINE_WINDOW_SECS + 10), now);
        agents
    }

    #[test]
    fn fresh_15s_rule_including_exact_boundary() {
        let now = Utc::now();
        let agents = settled_agents(now);

        assert_eq!(agents.liveness(Some(now), now), Liveness::Online);
        assert_eq!(
            agents.liveness(Some(now - TimeDelta::seconds(ONLINE_WINDOW_SECS)), now),
            Liveness::Online,
            "exact 15s boundary stays online"
        );
        let stale = now - TimeDelta::seconds(ONLINE_WINDOW_SECS + 1);
        assert_eq!(
            agents.liveness(Some(stale), now),
            Liveness::Offline { since: stale },
            "16s is offline"
        );
        assert_eq!(agents.liveness(None, now), Liveness::NotSeen);
    }

    #[test]
    fn stalled_or_absent_subscriber_reports_unknown_not_offline() {
        let now = Utc::now();

        // Subscriber never started.
        let unstarted = Agents::default();
        assert_eq!(unstarted.liveness(Some(now), now), Liveness::Unknown);
        assert_eq!(
            unstarted.liveness(Some(now - TimeDelta::seconds(120)), now),
            Liveness::Unknown
        );
        assert_eq!(unstarted.liveness(None, now), Liveness::Unknown);
        assert_eq!(unstarted.subscriber_status(now).state, "stopped");

        // Exact 30s boundary is still current.
        let agents = settled_agents(now);
        agents.set_subscriber_updated_at(now - TimeDelta::seconds(SUBSCRIBER_STALE_SECS));
        assert_eq!(agents.liveness(Some(now), now), Liveness::Online);
        let old = now - TimeDelta::seconds(60);
        assert_eq!(
            agents.liveness(Some(old), now),
            Liveness::Offline { since: old }
        );
        assert!(!agents.subscriber_stale(now));
        assert!(agents.subscriber_status(now).current);

        // 31s without subscriber update -> Unknown for every node (even fresh or old).
        agents.set_subscriber_updated_at(now - TimeDelta::seconds(SUBSCRIBER_STALE_SECS + 1));
        assert_eq!(agents.liveness(Some(now), now), Liveness::Unknown);
        assert_eq!(agents.liveness(Some(old), now), Liveness::Unknown);
        assert_eq!(agents.liveness(None, now), Liveness::Unknown);
        assert!(agents.subscriber_stale(now));
        let status = agents.subscriber_status(now);
        assert_eq!(status.state, "stale");
        assert!(!status.current);

        // Disconnected subscriber -> Unknown immediately.
        let disconnected = settled_agents(now);
        disconnected.mark_disconnected();
        assert_eq!(disconnected.liveness(Some(old), now), Liveness::Unknown);
        assert_eq!(disconnected.subscriber_status(now).state, "disconnected");
    }

    #[test]
    fn subscriber_recovery_gives_nodes_a_full_window_before_judging_offline() {
        let t0 = Utc::now();
        let agents = settled_agents(t0);
        let old_seen = t0 - TimeDelta::seconds(5);

        // Subscriber stalls for 35s.
        let t_stalled = t0 + TimeDelta::seconds(35);
        assert_eq!(
            agents.liveness(Some(old_seen), t_stalled),
            Liveness::Unknown
        );

        // Subscriber recovers at t_stalled + 1s (e.g. a heartbeat or health tick arrives).
        let t_recover = t_stalled + TimeDelta::seconds(1);
        agents.record_received(t_recover);
        assert_eq!(agents.subscriber_status(t_recover).state, "settling");
        assert_eq!(
            agents.subscriber_status(t_recover).last_received_at,
            Some(t_recover)
        );

        // Right after recovery: a node that sends a fresh heartbeat is Online immediately,
        // while a node that has not reported yet stays Unknown (not Offline).
        let t_check = t_recover + TimeDelta::seconds(2);
        assert_eq!(agents.liveness(Some(t_check), t_check), Liveness::Online);
        assert_eq!(
            agents.liveness(Some(old_seen), t_check),
            Liveness::Unknown,
            "silent node must not flap offline immediately on recovery"
        );

        // After 15s of healthy listening post-recovery, a still-silent node becomes Offline.
        let t_settled = t_recover + TimeDelta::seconds(ONLINE_WINDOW_SECS);
        agents.subscriber_heartbeat(t_settled);
        assert_eq!(agents.subscriber_status(t_settled).state, "healthy");
        assert_eq!(
            agents.liveness(Some(old_seen), t_settled),
            Liveness::Offline { since: old_seen }
        );
    }
}
