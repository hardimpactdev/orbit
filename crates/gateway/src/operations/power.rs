//! Development Instance power: `instance.sleep` and `instance.wake` (Orbit's `InstanceSleep` and `InstanceWake`).
//!
//! The agent freezes or stops the container and keeps its memory plan; a wake resumes or boots it and waits until the
//! web answers. Every app Route carries a wake handler, so a visit to a sleeping Instance wakes it through the Gateway's
//! runtime activation endpoint ([`activate`]). Both actions are safe to repeat: the agent holds one lock per Instance.

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Value, json};

use super::{JobResult, db_err, require_online, send_action};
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

/// The agent's `instance.wake` params.
pub async fn wake_params(i: &Instance, ready_seconds: u64) -> Result<Value, String> {
    Ok(json!({"instance_id": i.id, "web": serves_web(i).await?, "ready_seconds": ready_seconds}))
}

/// instance.sleep. When the node's Caddy does not yet send a visit to the wake handler, its Routes are rendered again
/// and the sleep tried once more. A sleep the agent could not finish leaves the container unavailable, so it is woken.
pub async fn sleep(state: AppState, id: i64) -> JobResult {
    let i = load(id).await?;
    require_online(&state, &i.node).await?;
    let params = json!({"instance_id": i.id});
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
            idb::set_power(id, power::ASLEEP, Utc::now())
                .await
                .map_err(db_err)?;
            Ok(json!({"instance_id": id, "power": power::ASLEEP, "sleep": out}))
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

/// instance.wake: resumes or boots the container and waits for the web.
pub async fn wake(state: AppState, id: i64) -> JobResult {
    let i = load(id).await?;
    require_online(&state, &i.node).await?;
    let out = send_action(
        &state,
        &i.node,
        action::INSTANCE_WAKE,
        wake_params(&i, READY_SECONDS).await?,
    )
    .await?;
    idb::set_power(id, power::AWAKE, Utc::now())
        .await
        .map_err(db_err)?;
    Ok(json!({"instance_id": id, "power": power::AWAKE, "wake": out}))
}

/// The runtime activation a Route's wake handler asks for: wakes the Instance and answers once it serves. Starts no
/// Operation; the visit waits for the answer.
pub async fn activate(state: &AppState, i: &Instance) -> Result<(), String> {
    require_online(state, &i.node).await?;
    send_action(
        state,
        &i.node,
        action::INSTANCE_WAKE,
        wake_params(i, READY_SECONDS).await?,
    )
    .await?;
    idb::set_power(i.id, power::AWAKE, Utc::now())
        .await
        .map_err(db_err)
}
