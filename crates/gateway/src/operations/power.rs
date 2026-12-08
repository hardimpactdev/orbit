//! Development Instance power: `instance.sleep` and `instance.wake` (Orbit's `InstanceSleep` and `InstanceWake`).
//!
//! The agent freezes or stops the container and keeps its memory plan; a wake resumes or boots it and waits until the
//! web answers. Every app Route carries a wake handler, so a visit to a sleeping Instance starts an `instance.wake` through
//! the Gateway's runtime activation endpoint. Both actions are safe to repeat: the agent holds one lock per Instance.

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Value, json};

use super::{JobResult, db_err, load_step, record_step, require_online, send_action, send_step};
use crate::{
    AppState,
    db::{
        instances::{self as idb, Instance, power},
        projects as pdb,
    },
};

pub const SLEEP: &str = "instance.sleep";
pub const WAKE: &str = "instance.wake";

/// How long a wake waits for the web to answer: Orbit holds a visit 30 s.
pub const READY_SECONDS: u64 = 30;

async fn load(id: i64) -> Result<Instance, String> {
    idb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} was removed"))
}

/// Whether the Instance's Project serves web pages, so the wake waits for FrankenPHP.
async fn serves_web(i: &Instance) -> Result<bool, String> {
    Ok(pdb::get_project_by_id(i.project_id)
        .await
        .map_err(db_err)?
        .is_some_and(|p| super::instances::serves_web(&p)))
}

/// The agent's `instance.wake` params. `address` is the container's recorded upstream: a wake that boots the container
/// reserves it on the NIC first, so the site keeps reaching it. `dev_env` is the container's `instance.env`, which the
/// wake writes before it releases visitors, so a domain that changed while the Instance slept is the one it serves.
pub async fn wake_params(
    i: &Instance,
    ready_seconds: u64,
    address: Option<&str>,
) -> Result<Value, String> {
    let mut params = json!({
        "instance_id": i.id,
        "web": serves_web(i).await?,
        "ready_seconds": ready_seconds,
        "dev_env": super::processes::dev_env(i).await?,
    });
    if let Some(address) = address {
        params["address"] = json!(address);
    }
    Ok(params)
}

/// The agent's `instance.sleep` params. `route` says whether Caddy publishes a wake site for the Instance (an active
/// app Route): only then must Caddy's loaded configuration send a marked visit to the wake handler before the sleep.
/// An Instance without one (a package, or a copy without a domain) has no visit to wake it, so the agent skips that
/// check (Orbit's `InstanceSleep` `route`). `address` is the container's recorded upstream, which the sleep reserves on
/// the NIC, so a container the sleep stops boots with it again. `route` goes only when false: the agent checks the wake
/// handler without it.
pub async fn sleep_params(i: &Instance) -> Result<Value, String> {
    let route = crate::db::routes::publishes_wake(i.id)
        .await
        .map_err(db_err)?;
    let mut params = json!({"instance_id": i.id});
    if !route {
        params["route"] = json!(false);
    }
    if let Some(address) = i.address.as_deref() {
        params["address"] = json!(address);
    }
    Ok(params)
}

const STEP_SLEEP_ROUTE: &str = "forward.sleep_route";
const STEP_ROLLBACK_START: &str = "rollback.start";
const STEP_ROLLBACK_WAKE: &str = "rollback.wake";

/// instance.sleep. When the node's Caddy does not yet send a visit to the wake handler, its Routes are rendered again
/// and the sleep tried once more. A sleep the agent could not finish leaves the container unavailable, so it is woken;
/// the rollback start and wake step are recorded in `operation_steps` so a restart mid-rollback continues the wake.
pub async fn sleep(state: AppState, id: i64) -> JobResult {
    if let Some(rollback) = load_step(STEP_ROLLBACK_START).await? {
        return finish_sleep_rollback(&state, id, &rollback).await;
    }
    let i = load(id).await?;
    require_online(&state, &i.node).await?;
    let params = sleep_params(&i).await?;
    let res = if load_step(STEP_SLEEP_ROUTE).await?.is_some() {
        send_step(
            &state,
            &i.node,
            action::INSTANCE_SLEEP,
            "sleep-retry",
            params,
        )
        .await
    } else {
        let first = send_step(
            &state,
            &i.node,
            action::INSTANCE_SLEEP,
            "sleep",
            params.clone(),
        )
        .await;
        if first
            .as_ref()
            .is_err_and(|e| e.starts_with("instance.sleep_route_unready"))
        {
            let claim = state
                .locks
                .try_claim_all(crate::locks::ResourceKind::RoutePublication, std::slice::from_ref(&i.node))
                .map_err(|busy| {
                    format!(
                        "route.publication_held: another Route publication is running on node {busy}"
                    )
                })?;
            if crate::db::routes::has_running_publication(&i.node)
                .await
                .map_err(db_err)?
            {
                return Err(format!(
                    "route.publication_held: another Route publication is running on node {}",
                    i.node
                ));
            }
            let converged =
                crate::api::routes::converge_step(&state, &i.node, &[], None, "sleep-route")
                    .await
                    .map_err(|e| format!("route: {e}"));
            drop(claim);
            converged?;
            record_step(STEP_SLEEP_ROUTE, &json!({})).await?;
            send_step(
                &state,
                &i.node,
                action::INSTANCE_SLEEP,
                "sleep-retry",
                params,
            )
            .await
        } else {
            first
        }
    };
    match res {
        Ok(out) => {
            idb::set_power(id, power::ASLEEP, Utc::now())
                .await
                .map_err(db_err)?;
            Ok(json!({"instance_id": id, "power": power::ASLEEP, "sleep": out}))
        }
        Err(e) if e.starts_with("instance.container_sleep_incomplete") => {
            let rollback = json!({"error": e});
            record_step(STEP_ROLLBACK_START, &rollback).await?;
            finish_sleep_rollback(&state, id, &rollback).await
        }
        Err(e) => Err(e),
    }
}

async fn finish_sleep_rollback(state: &AppState, id: i64, rollback: &Value) -> JobResult {
    let error = rollback["error"]
        .as_str()
        .unwrap_or("instance.container_sleep_incomplete")
        .to_owned();
    if load_step(STEP_ROLLBACK_WAKE).await?.is_none() {
        let i = load(id).await?;
        let woken = send_step(
            state,
            &i.node,
            action::INSTANCE_WAKE,
            "rollback-wake",
            wake_params(&i, READY_SECONDS, i.address.as_deref()).await?,
        )
        .await;
        match woken {
            Ok(_) => record_step(STEP_ROLLBACK_WAKE, &json!({})).await?,
            Err(w) => return Err(format!("{error}; the wake that followed failed too: {w}")),
        }
    }
    Err(error)
}

/// instance.wake: resumes or boots the container, writes its `instance.env`, then waits for the web. Only then is the
/// Instance recorded `awake`: a failed wake keeps it asleep with its asleep marker, so the next visit wakes it again.
pub async fn wake(state: AppState, id: i64) -> JobResult {
    let i = load(id).await?;
    require_online(&state, &i.node).await?;
    let params = wake_params(&i, READY_SECONDS, i.address.as_deref()).await?;
    let out = send_action(&state, &i.node, action::INSTANCE_WAKE, params).await?;
    idb::set_power(id, power::AWAKE, Utc::now())
        .await
        .map_err(db_err)?;
    Ok(json!({"instance_id": id, "power": power::AWAKE, "wake": out}))
}

/// Wakes a sleeping development Instance through the power path before an action that needs its container running
/// (`deploy`, `setup`, `clone`, or `destroy` with teardown steps) and updates its recorded `power` to
/// `awake`. Sends `web: false` because the caller needs the container awake rather than an HTTP app readiness probe.
/// When `step` is named, the wake uses that step id within the current Operation. As [`wake`], it writes the
/// container's `instance.env` before it records the Instance `awake`.
pub async fn ensure_awake(
    state: &AppState,
    i: &Instance,
    step: Option<&str>,
) -> Result<(), String> {
    if i.is_production() || i.power != power::ASLEEP {
        return Ok(());
    }
    require_online(state, &i.node).await?;
    let mut params = json!({
        "instance_id": i.id,
        "web": false,
        "dev_env": super::processes::dev_env(i).await?,
    });
    if let Some(address) = i.address.as_deref() {
        params["address"] = json!(address);
    }
    match step {
        Some(step) => send_step(state, &i.node, action::INSTANCE_WAKE, step, params).await?,
        None => send_action(state, &i.node, action::INSTANCE_WAKE, params).await?,
    };
    idb::set_power(i.id, power::AWAKE, Utc::now())
        .await
        .map_err(db_err)
}
