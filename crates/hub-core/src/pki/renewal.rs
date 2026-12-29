//! The Hub renews each node's intermediate CA on its own, so a node that no one converges keeps private TLS.
//!
//! One task keeps one deadline in memory: the earliest [`super::renew_at`] (the end of an intermediate less
//! [`super::RENEW_DAYS`] days) across `node_pki`. It sleeps until that deadline and plans again when it passes, when a
//! node's intermediate is written ([`db::pki::writes`]), when a renewal ends, and at the Hub's start, so a deadline
//! that passed while the Hub was down renews at once. Nothing polls.
//!
//! A due node is renewed under its node lock ([`renew`]): the Hub issues a new intermediate under the same root
//! and sends it in one sealed `pki.renew` order. The agent writes it into Caddy's storage and has Caddy read it again;
//! nothing else on the node runs. The Hub stores the new intermediate only once the node took it, so a node that
//! did not stays due. A due node that is offline waits for its next presence put ([`crate::presence::Presence::changes`]);
//! a renewal that failed on an online node is tried again after [`RETRY`].

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_proto::action;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::{Renewal, SERVING_ROLES};
use crate::AppState;
use crate::db;
use crate::locks::Key;

/// How long the Hub waits before it tries again a renewal that failed on an online node, or one it cannot make.
pub const RETRY: Duration = Duration::from_secs(60 * 60);

/// What one renewal of a node did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The node took a new intermediate, and the Hub stored it.
    Renewed,
    /// Nothing to renew: the node holds none, has more time left, or serves no sites now.
    NotDue,
    /// The node is offline; it renews when it comes back.
    Offline,
    /// The root or the private domain changed: only a converge moves the node.
    Moved,
    /// The renewal failed.
    Failed(String),
}

/// Renews `node`'s intermediate when it is due, holding the node's lock: no converge or role change of the node runs
/// at the same time.
pub async fn renew(state: &AppState, node: &str) -> Outcome {
    let id = match db::node_ids::find(node).await {
        Ok(Some(id)) => id,
        Ok(None) => return Outcome::NotDue,
        Err(error) => return Outcome::Failed(error.to_string()),
    };
    let _claim = match state.locks.claim([Key::node(id)], None).await {
        Ok(claim) => claim,
        Err(_) => return Outcome::Failed(format!("node {node} is held")),
    };
    match renew_held(state, node).await {
        Ok(outcome) => outcome,
        Err(_) if !state.presence.is_online(node) => Outcome::Offline,
        Err(error) => Outcome::Failed(error),
    }
}

async fn renew_held(state: &AppState, node: &str) -> Result<Outcome, String> {
    let Some(record) = db::get_node(node).await.map_err(|e| e.to_string())? else {
        return Ok(Outcome::NotDue);
    };
    let serves = record
        .roles
        .iter()
        .any(|r| r.status == "active" && SERVING_ROLES.contains(&r.role.as_str()));
    if !serves
        && !db::clusters::for_member(node)
            .await
            .map_err(|e| e.to_string())?
            .is_some_and(|c| {
                c.router.as_deref() == Some(node) || c.retiring_router.as_deref() == Some(node)
            })
    {
        return Ok(Outcome::NotDue);
    }
    if !state.presence.is_online(node) {
        return Ok(Outcome::Offline);
    }
    let (pki, intermediate) = match super::renewal(node, &state.domain_suffix, Utc::now())
        .await
        .map_err(|e| e.to_string())?
    {
        Renewal::NotDue => return Ok(Outcome::NotDue),
        Renewal::Moved => return Ok(Outcome::Moved),
        Renewal::Due(pki, intermediate) => (pki, intermediate),
    };
    crate::operations::send_action(state, node, action::PKI_RENEW, json!({ "pki": pki }))
        .await
        .map_err(|error| error.to_string())?;
    db::pki::put_intermediate(&intermediate)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Outcome::Renewed)
}

/// The timer's view between plans: renewals in flight, due nodes that wait to come online, and nodes to try again
/// later.
#[derive(Debug, Default)]
struct Timer {
    running: HashSet<String>,
    offline: HashSet<String>,
    retry_at: HashMap<String, DateTime<Utc>>,
}

impl Timer {
    /// Splits the stored intermediates' `ends` at `now`: the due nodes to renew now (online ones; offline ones join
    /// [`Self::offline`]), and the nearest later deadline.
    fn plan(
        &mut self,
        ends: &[(String, DateTime<Utc>)],
        now: DateTime<Utc>,
        online: impl Fn(&str) -> bool,
    ) -> (Vec<String>, Option<DateTime<Utc>>) {
        let stored: HashSet<&str> = ends.iter().map(|(n, _)| n.as_str()).collect();
        self.offline.retain(|n| stored.contains(n.as_str()));
        self.retry_at.retain(|n, _| stored.contains(n.as_str()));
        let mut due = Vec::new();
        let mut next: Option<DateTime<Utc>> = None;
        for (node, end) in ends {
            if self.running.contains(node) || self.offline.contains(node) {
                continue;
            }
            let at = self
                .retry_at
                .get(node)
                .map_or(super::renew_at(*end), |r| (*r).max(super::renew_at(*end)));
            if at > now {
                next = Some(next.map_or(at, |n| n.min(at)));
            } else if online(node) {
                self.running.insert(node.clone());
                due.push(node.clone());
            } else {
                self.offline.insert(node.clone());
            }
        }
        (due, next)
    }

    /// Takes a renewal's outcome at `now`.
    fn done(&mut self, node: &str, outcome: &Outcome, now: DateTime<Utc>) {
        self.running.remove(node);
        match outcome {
            Outcome::Renewed => {
                self.retry_at.remove(node);
            }
            Outcome::Offline => {
                self.offline.insert(node.to_owned());
            }
            Outcome::NotDue | Outcome::Moved | Outcome::Failed(_) => {
                let retry = chrono::TimeDelta::from_std(RETRY).expect("RETRY fits");
                self.retry_at.insert(node.to_owned(), now + retry);
            }
        }
    }

    /// Drops every waiting node that is online now; answers whether any was.
    fn back_online(&mut self, online: impl Fn(&str) -> bool) -> bool {
        let before = self.offline.len();
        self.offline.retain(|n| !online(n));
        self.offline.len() != before
    }
}

/// Renews every node's intermediate when it is due, until the Hub stops.
pub async fn run(state: AppState) {
    let mut writes = db::pki::writes();
    let mut presence = state.presence.changes();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<(String, Outcome)>();
    let mut timer = Timer::default();
    loop {
        writes.mark_unchanged();
        let now = Utc::now();
        let next = match db::pki::ends().await {
            Ok(ends) => {
                let (due, next) = timer.plan(&ends, now, |n| state.presence.is_online(n));
                for node in due {
                    let (state, tx) = (state.clone(), done_tx.clone());
                    laravel::task::spawn(async move {
                        let outcome = renew(&state, &node).await;
                        // The receiver lives as long as this loop.
                        let _ = tx.send((node, outcome));
                    });
                }
                next
            }
            Err(err) => {
                tracing::error!(%err, "read the node intermediates to renew");
                Some(now + chrono::TimeDelta::from_std(RETRY).expect("RETRY fits"))
            }
        };
        let deadline = next.map(|at| Instant::now() + (at - now).to_std().unwrap_or_default());
        loop {
            presence.mark_unchanged();
            tokio::select! {
                () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => break,
                _ = writes.changed() => break,
                Some((node, outcome)) = done_rx.recv() => {
                    log(&node, &outcome);
                    timer.done(&node, &outcome, Utc::now());
                    break;
                }
                _ = presence.changed(), if !timer.offline.is_empty() => {
                    if timer.back_online(|n| state.presence.is_online(n)) {
                        break;
                    }
                }
            }
        }
    }
}

fn log(node: &str, outcome: &Outcome) {
    match outcome {
        Outcome::Renewed => tracing::info!(node, "renewed the node's intermediate CA"),
        Outcome::NotDue => {}
        Outcome::Offline => {
            tracing::info!(
                node,
                "the node's intermediate CA is due; renewing when it is online"
            );
        }
        Outcome::Moved => tracing::warn!(
            node,
            "the node's intermediate CA is due, but the Fleet Root CA or the private domain changed: converge the node"
        ),
        Outcome::Failed(error) => {
            tracing::warn!(node, %error, "renewing the node's intermediate CA failed; trying again in an hour");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn ends(now: DateTime<Utc>, days: &[(&str, i64)]) -> Vec<(String, DateTime<Utc>)> {
        days.iter()
            .map(|(n, d)| ((*n).to_owned(), now + TimeDelta::days(*d)))
            .collect()
    }

    #[test]
    fn the_timer_renews_due_online_nodes_and_arms_the_nearest_later_deadline() {
        let now = Utc::now();
        let mut t = Timer::default();
        // a is past its deadline, b is offline and past it, c renews in 10 days, d in 200.
        let stored = ends(now, &[("a", 30), ("b", 89), ("c", 100), ("d", 290)]);
        let (due, next) = t.plan(&stored, now, |n| n != "b");
        assert_eq!(due, ["a"]);
        assert_eq!(next, Some(now + TimeDelta::days(10)));
        assert!(t.offline.contains("b"));
        // A renewal in flight or a node waiting to come online is never started twice.
        assert_eq!(t.plan(&stored, now, |_| true).0, Vec::<String>::new());
        assert!(t.back_online(|n| n == "b"));
        assert_eq!(t.plan(&stored, now, |_| true).0, ["b"]);
    }

    #[test]
    fn a_failed_renewal_waits_an_hour_and_an_offline_one_waits_for_presence() {
        let now = Utc::now();
        let mut t = Timer::default();
        let stored = ends(now, &[("a", 1)]);
        assert_eq!(t.plan(&stored, now, |_| true).0, ["a"]);
        t.done("a", &Outcome::Failed("x".into()), now);
        let retry = now + TimeDelta::from_std(RETRY).unwrap();
        assert_eq!(t.plan(&stored, now, |_| true), (vec![], Some(retry)));
        assert_eq!(t.plan(&stored, retry, |_| true).0, ["a"]);
        t.done("a", &Outcome::Offline, retry);
        assert_eq!(t.plan(&stored, retry, |_| true), (vec![], None));
        assert!(!t.back_online(|_| false));
        assert!(t.back_online(|_| true));
        assert_eq!(t.plan(&stored, retry, |_| true).0, ["a"]);
        // Renewed: the new end alone sets the deadline.
        t.done("a", &Outcome::Renewed, retry);
        let renewed = ends(now, &[("a", 365)]);
        assert_eq!(
            t.plan(&renewed, retry, |_| true),
            (vec![], Some(now + TimeDelta::days(275)))
        );
        // A removed node's state goes with its row.
        t.done("a", &Outcome::Failed("x".into()), retry);
        t.plan(&[], retry, |_| true);
        assert!(t.retry_at.is_empty());
    }
}
