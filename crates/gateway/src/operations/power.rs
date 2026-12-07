//! Development and production Instance power: `instance.sleep`, `instance.wake`, runtime activation,
//! and due-Schedule wake (Orbit's `InstanceSleep`, `InstanceWake`, ADR 0261, ADR 0265, ADR 0266).
//!
//! The agent freezes or stops the container and keeps its memory plan; a wake resumes or boots it and waits until the
//! web answers. Every app Route (development and production) carries a wake handler, so a visit to a sleeping Instance
//! wakes it through the Gateway's runtime activation endpoint ([`activate`]).
//!
//! For production Instances (ADR 0265):
//! - Concurrent visits join one in-flight wake.
//! - Caddy holds a visit for up to [`PROD_HOLD`] (10 s), then returns 503 with `Retry-After: 30` while the wake
//!   continues in the background.
//! - A failed wake is retried at most once every [`PROD_RETRY_AFTER_SECS`] (30 s); visits within that window receive
//!   503 with `Retry-After: 30` immediately. Manual `instance:wake` clears the cooldown and retries immediately.
//! - A due Schedule wakes a sleeping production live without advancing `last_woken_at`, so idle sleep resumes at the
//!   next sweep when no visitor traffic keeps it awake.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{JobResult, db_err, require_online, send_action};
use crate::{
    AppState,
    db::{
        instances::{self as idb, Instance, WakeActivity, power},
        projects as pdb,
    },
};

pub const SLEEP: &str = "instance.sleep";
pub const WAKE: &str = "instance.wake";

/// How long the agent's wake waits for the web port to answer (also the dev activation hold).
pub const READY_SECONDS: u64 = 30;
/// How long Caddy holds a visitor request for a sleeping production Instance before answering 503 (ADR 0265).
pub const PROD_HOLD: Duration = Duration::from_secs(10);
/// `Retry-After` seconds and failed-wake retry cooldown for production Instances (ADR 0265).
pub const PROD_RETRY_AFTER_SECS: u64 = 30;

/// Outcome of a Route wake handler activation request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivateOutcome {
    /// The Instance is awake and serving; answer 204 so Caddy proxies the original request.
    Ready,
    /// Production wake exceeded [`PROD_HOLD`] (10 s) and continues in the background; answer 503 with `Retry-After: 30`.
    TimedOut,
    /// Wake failed or is within its 30 s failed-wake retry cooldown.
    Failed {
        error: String,
        retry_after_secs: Option<u64>,
    },
}

struct InstanceWakeState {
    in_flight: Option<watch::Receiver<Option<Result<(), String>>>>,
    last_failed: Option<(Instant, String)>,
}

/// Deduplicates concurrent wakes per Instance and enforces production's 10 s hold / 30 s failed-wake cooldown.
#[derive(Clone)]
pub struct WakeTracker {
    entries: Arc<Mutex<HashMap<i64, InstanceWakeState>>>,
    prod_hold: Duration,
    retry_cooldown: Duration,
}

impl Default for WakeTracker {
    fn default() -> Self {
        Self::new(PROD_HOLD, Duration::from_secs(PROD_RETRY_AFTER_SECS))
    }
}

impl WakeTracker {
    pub fn new(prod_hold: Duration, retry_cooldown: Duration) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            prod_hold,
            retry_cooldown,
        }
    }

    /// Clears any recorded failed-wake cooldown (called on manual `instance:wake` and successful deploy/rollback).
    pub fn clear_failure(&self, instance_id: i64) {
        if let Some(entry) = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(&instance_id)
        {
            entry.last_failed = None;
        }
    }

    /// Runs or joins an activation wake for `i`.
    pub async fn activate(&self, state: &AppState, i: &Instance) -> ActivateOutcome {
        let is_prod = i.is_production();
        let rx = {
            let mut map = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = map.entry(i.id).or_insert(InstanceWakeState {
                in_flight: None,
                last_failed: None,
            });
            if let Some(existing) = &entry.in_flight {
                existing.clone()
            } else if is_prod
                && let Some((failed_at, err)) = &entry.last_failed
                && failed_at.elapsed() < self.retry_cooldown
            {
                return ActivateOutcome::Failed {
                    error: err.clone(),
                    retry_after_secs: Some(PROD_RETRY_AFTER_SECS),
                };
            } else {
                let (tx, rx) = watch::channel(None);
                entry.in_flight = Some(rx.clone());
                let tracker = self.clone();
                let state = state.clone();
                let instance = i.clone();
                laravel::task::spawn(async move {
                    let res =
                        wake_direct(&state, &instance, READY_SECONDS, WakeActivity::Count).await;
                    {
                        let mut map = tracker
                            .entries
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(entry) = map.get_mut(&instance.id) {
                            entry.in_flight = None;
                            match &res {
                                Ok(_) => entry.last_failed = None,
                                Err(e) => entry.last_failed = Some((Instant::now(), e.clone())),
                            }
                        }
                    }
                    let _ = tx.send(Some(res.map(|_| ())));
                });
                rx
            }
        };

        let mut rx = rx;
        let wait = async move {
            loop {
                if let Some(result) = rx.borrow().clone() {
                    return result;
                }
                if rx.changed().await.is_err() {
                    return Err("instance.wake_failed: wake task ended unexpectedly".to_owned());
                }
            }
        };

        if is_prod {
            match tokio::time::timeout(self.prod_hold, wait).await {
                Ok(Ok(())) => ActivateOutcome::Ready,
                Ok(Err(error)) => ActivateOutcome::Failed {
                    error,
                    retry_after_secs: Some(PROD_RETRY_AFTER_SECS),
                },
                Err(_) => ActivateOutcome::TimedOut,
            }
        } else {
            match wait.await {
                Ok(()) => ActivateOutcome::Ready,
                Err(error) => ActivateOutcome::Failed {
                    error,
                    retry_after_secs: None,
                },
            }
        }
    }
}

async fn load(id: i64) -> Result<Instance, String> {
    idb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} was removed"))
}

/// Whether the Instance's Project serves web pages, so the wake waits for FrankenPHP.
async fn serves_web(i: &Instance) -> Result<bool, String> {
    if i.is_production() {
        return Ok(true);
    }
    Ok(pdb::get_project_by_id(i.project_id)
        .await
        .map_err(db_err)?
        .is_some_and(|p| super::instances::serves_web(&p)))
}

/// The agent's `instance.sleep` params.
pub fn sleep_params(i: &Instance) -> Value {
    if i.is_production() {
        json!({"instance_id": i.id, "flavor": "production"})
    } else {
        json!({"instance_id": i.id})
    }
}

/// The agent's `instance.wake` params.
pub async fn wake_params(i: &Instance, ready_seconds: u64) -> Result<Value, String> {
    let mut params = json!({
        "instance_id": i.id,
        "web": serves_web(i).await?,
        "ready_seconds": ready_seconds,
    });
    if i.is_production() {
        params["flavor"] = json!("production");
    }
    Ok(params)
}

async fn wake_direct(
    state: &AppState,
    i: &Instance,
    ready_seconds: u64,
    activity: WakeActivity,
) -> Result<Value, String> {
    require_online(state, &i.node).await?;
    let out = send_action(
        state,
        &i.node,
        action::INSTANCE_WAKE,
        wake_params(i, ready_seconds).await?,
    )
    .await?;
    idb::set_power_state(i.id, power::AWAKE, Utc::now(), activity)
        .await
        .map_err(db_err)?;
    Ok(out)
}

/// instance.sleep. When the node's Caddy does not yet send a visit to the wake handler, its Routes are rendered again
/// and the sleep tried once more. A sleep the agent could not finish leaves the container unavailable, so it is woken.
/// For production live containers, swap full keeps the container running and records a cooldown for one idle window.
pub async fn sleep(state: AppState, id: i64) -> JobResult {
    let i = load(id).await?;
    require_online(&state, &i.node).await?;
    let params = sleep_params(&i);
    let mut res = send_action(&state, &i.node, action::INSTANCE_SLEEP, params.clone()).await;
    if res
        .as_ref()
        .is_err_and(|e| e.starts_with("instance.sleep_route_unready"))
    {
        crate::api::routes::converge(&state, &i.node, &[], None)
            .await
            .map_err(|e| format!("route: {e}"))?;
        res = send_action(&state, &i.node, action::INSTANCE_SLEEP, params).await;
    }
    match res {
        Ok(out) => {
            state.hibernation.clear_swap_full(id);
            idb::set_power_state(id, power::ASLEEP, Utc::now(), WakeActivity::Preserve)
                .await
                .map_err(db_err)?;
            Ok(json!({"instance_id": id, "power": power::ASLEEP, "sleep": out}))
        }
        Err(e) if e.contains("swap_full") => {
            state.hibernation.record_swap_full(id, Utc::now());
            Err(e)
        }
        Err(e) if e.starts_with("instance.container_sleep_incomplete") => {
            let woken = send_action(
                &state,
                &i.node,
                action::INSTANCE_WAKE,
                wake_params(&i, READY_SECONDS).await?,
            )
            .await;
            Err(match woken {
                Ok(_) => e,
                Err(w) => format!("{e}; the wake that followed failed too: {w}"),
            })
        }
        Err(e) => Err(e),
    }
}

/// instance.wake: resumes or boots the container and waits for the web. Clears any failed-wake cooldown immediately.
pub async fn wake(state: AppState, id: i64) -> JobResult {
    let i = load(id).await?;
    state.wakes.clear_failure(id);
    let out = wake_direct(&state, &i, READY_SECONDS, WakeActivity::Count).await?;
    Ok(json!({"instance_id": id, "power": power::AWAKE, "wake": out}))
}

/// Wakes a sleeping production live release for a due Schedule without advancing `last_woken_at`.
pub async fn wake_for_schedule(state: &AppState, i: &Instance) -> Result<Value, String> {
    let out = wake_direct(state, i, READY_SECONDS, WakeActivity::Preserve).await?;
    state.wakes.clear_failure(i.id);
    Ok(out)
}

/// The runtime activation a Route's wake handler asks for: wakes the Instance and answers once it serves
/// (or after 10 s for a production Instance, with background wake continuing).
pub async fn activate(state: &AppState, i: &Instance) -> ActivateOutcome {
    state.wakes.activate(state, i).await
}
