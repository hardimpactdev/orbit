//! What each node saw of its Processes at its last look ([`orbit_proto::process_states`]), in memory: a node looks once a minute,
//! and a Hub that starts asks it for everything again.
//!
//! A Process is known only while its node is online, looked lately and saw it. Everything else says why it is not
//! ([`Unknown`]).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, PoisonError, RwLock};

use axum::body::Bytes;
use chrono::{DateTime, TimeDelta, Utc};
use orbit_proto::process_states::{
    CAPABILITY, Key, MAX_PROCESSES, Observed, Reply, Report, State, subject,
};
use orbit_proto::{ask, process_states};
use serde::Serialize;
use uuid::Uuid;

use crate::AppState;
use crate::asks::{Failure, INVALID, Refusal};
use crate::db::processes::Process;
use crate::node_requests::NodeRequests;

/// How long a look counts: two looks and a half, so that one which got lost hides nothing.
const FRESH: TimeDelta = TimeDelta::seconds(process_states::EVERY_SECS as i64 * 5 / 2);
/// How long the Hub remembers when it saw a Process that is gone, as in an Instance that sleeps.
const REMEMBERED: TimeDelta = TimeDelta::days(30);

/// The last look of one node.
#[derive(Debug)]
struct Look {
    run: Uuid,
    seq: u64,
    looked_at: DateTime<Utc>,
    /// On the Hub's clock.
    received_at: DateTime<Utc>,
    seen: BTreeMap<Key, Observed>,
    /// When a Process that is not in [`Self::seen`] was there last.
    gone: BTreeMap<Key, DateTime<Utc>>,
}

/// The last look of every node, by name. A renamed node is asked for everything under its new one.
#[derive(Debug, Clone, Default)]
pub struct ProcessStates(Arc<RwLock<HashMap<String, Look>>>);

impl ProcessStates {
    /// Takes `report` of `node`, which came at `now`. One that is older than the last, or the same again, changes nothing.
    fn take(&self, node: &str, report: Report, now: DateTime<Utc>) -> Reply {
        let mut looks = self.0.write().unwrap_or_else(PoisonError::into_inner);
        let held = looks.get_mut(node);
        if let Some(held) = &held {
            let late = if held.run == report.run {
                report.seq <= held.seq
            } else {
                // Of an earlier run of the agent. Without a fresh look to protect, the node's clock may have been set back.
                report.looked_at < held.looked_at && now - held.received_at < FRESH
            };
            if late {
                return Reply { ok: true };
            }
        }
        let full = report.after.is_none();
        let continues = |held: &&mut Look| held.run == report.run && Some(held.seq) == report.after;
        if !full && !held.as_ref().is_some_and(continues) {
            return Reply { ok: false };
        }
        let (mut seen, mut gone, before) = held.map_or_else(Default::default, |held| {
            let (seen, gone) = (
                std::mem::take(&mut held.seen),
                std::mem::take(&mut held.gone),
            );
            (seen, gone, Some(held.looked_at))
        });
        if let Some(before) = before {
            let left: Vec<Key> = if full {
                seen.keys().copied().collect()
            } else {
                report.gone
            };
            for key in left {
                if seen.remove(&key).is_some() {
                    gone.insert(key, before);
                }
            }
        }
        for observed in report.changed {
            gone.remove(&observed.key());
            seen.insert(observed.key(), observed);
        }
        gone.retain(|_, at| report.looked_at - *at < REMEMBERED);
        while gone.len() > MAX_PROCESSES {
            gone.pop_first();
        }
        let look = Look {
            run: report.run,
            seq: report.seq,
            looked_at: report.looked_at,
            received_at: now,
            seen,
            gone,
        };
        looks.insert(node.to_owned(), look);
        Reply { ok: true }
    }

    /// What `node` saw of `key` at its last look if that still counts at `now`, and when it saw it last.
    fn last(
        &self,
        node: &str,
        key: Key,
        now: DateTime<Utc>,
    ) -> (Option<Observed>, Option<DateTime<Utc>>) {
        let looks = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let Some(look) = looks.get(node) else {
            return (None, None);
        };
        match look.seen.get(&key) {
            Some(seen) => {
                let fresh = now - look.received_at < FRESH;
                (fresh.then(|| seen.clone()), Some(look.looked_at))
            }
            None => (None, look.gone.get(&key).copied()),
        }
    }
}

/// Why nobody knows whether a Process runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Unknown {
    NodeOffline,
    /// The node's agent is from before it looked at Processes.
    AgentOutdated,
    InstanceAsleep,
    /// The node did not look lately, or did not find the Process.
    NotSeen,
}

/// The `observed` of a Process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct View {
    /// None when it is not known.
    pub state: Option<State>,
    pub since: Option<DateTime<Utc>>,
    pub restarts: Option<u64>,
    pub exit_code: Option<i32>,
    /// When the node saw the Process last.
    pub observed_at: Option<DateTime<Utc>>,
    pub unknown: Option<Unknown>,
}

/// What is known of `process` at `now`. `asleep` is whether the Instance that it is in sleeps.
#[must_use]
pub fn view(state: &AppState, process: &Process, asleep: bool, now: DateTime<Utc>) -> View {
    let key = (
        process.instance_id.map(i64::unsigned_abs),
        process.id.unsigned_abs(),
    );
    let (seen, observed_at) = state.process_states.last(&process.node, key, now);
    let unknown = if !state.presence.is_online(&process.node) {
        Unknown::NodeOffline
    } else if state
        .node_states
        .reported_without(&process.node, CAPABILITY)
    {
        Unknown::AgentOutdated
    } else if asleep {
        Unknown::InstanceAsleep
    } else if let Some(seen) = seen {
        // Docker does not tell who stopped a container, and many a program ends with an error when it is told to stop.
        let stopped = process.desired_state == "stopped" && seen.state == State::Failed;
        return View {
            state: Some(if stopped { State::Stopped } else { seen.state }),
            since: seen.since,
            restarts: Some(seen.restarts),
            exit_code: seen.exit_code,
            observed_at,
            unknown: None,
        };
    } else {
        Unknown::NotSeen
    };
    View {
        state: None,
        since: None,
        restarts: None,
        exit_code: None,
        observed_at,
        unknown: Some(unknown),
    }
}

/// Takes one report of `node`.
fn answer(state: &AppState, node: &str, payload: &[u8]) -> Result<Reply, Refusal> {
    let report: Report = crate::asks::read(payload)?;
    if report.changed.len() + report.gone.len() > MAX_PROCESSES {
        return Err(Refusal::new(INVALID, "the report names too many Processes"));
    }
    Ok(state.process_states.take(node, report, Utc::now()))
}

/// Takes the nodes' reports over NATS once `ready` starts.
///
/// # Errors
/// NATS refused the subscription.
pub async fn register(
    state: &AppState,
    ready: &mut crate::ready::ReadySubscribers,
) -> anyhow::Result<()> {
    let mut requests =
        NodeRequests::subscribe(&state.nats, subject(&state.subject_prefix, "*")).await?;
    let state = state.clone();
    ready.listen("Process states", async move {
        requests
            .serve(1, |request| {
                let reply = answer(&state, &request.node, &request.payload);
                async move { request.reply.json(&reply?).await }
            })
            .await;
    });
    Ok(())
}

/// Takes the nodes' reports over the message bus from now on.
pub fn answer_nodes(state: &AppState) {
    let states = state.clone();
    state
        .asks
        .on(ask::PROCESS_STATES, move |node: String, payload: Bytes| {
            let reply = answer(&states, &node, &payload).map_err(Failure::from);
            async move { reply }
        });
}

#[cfg(test)]
mod tests;
