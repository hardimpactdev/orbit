//! Development Instance power: `instance.sleep` and `instance.wake` (Orbit's `InstanceSleep` and `InstanceWake`).
//!
//! The agent points the Instance's sites at its own `wake.sock`, then freezes or stops the container and keeps its
//! memory plan; a wake resumes or boots it, waits until the web answers and points the sites back. A visit to a sleeping
//! Instance wakes it on its node without the Hub, which only records the agent's notice
//! ([`crate::power_notices`]). Both actions are safe to repeat: the agent holds one lock per Instance.

use std::time::Instant;

use chrono::Utc;
use orbit_proto::{
    PowerState, action,
    instance::{AgentHomeFile, INSTANCE_AGENT_UPGRADE_REQUIRED},
    phases::{Phases, millis, seconds},
};
use serde_json::{Map, Value, json};

use super::{JobResult, db_err, load_step, record_step, require_online, send_action, send_step};
use crate::{
    AppState,
    api::{ApiError, ApiResult},
    db::{
        instances::{self as idb, Instance, power},
        projects as pdb,
    },
};

pub use super::kinds::INSTANCE_SLEEP as SLEEP;
pub use super::kinds::INSTANCE_WAKE as WAKE;

/// How long a wake waits for the web to answer: Orbit holds a visit 30 s.
pub const READY_SECONDS: u64 = 30;

/// Only Tasks can reserve the pinned host's slot before starting a restricted Mac VM.
/// Check even an apparently awake VM on an unconditional wake: the recorded power can lag the node.
pub async fn guard_external_wake(id: i64) -> ApiResult<()> {
    if idb::vm_template(id).await?.is_some() && idb::restricted_guest(id).await? {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            "Use task:wake to reserve a slot on this task VM's Mac before waking it.",
        ));
    }
    Ok(())
}

async fn load(id: i64) -> Result<Instance, String> {
    idb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} was removed"))
}

/// Whether the Instance runs FrankenPHP, so the wake waits for it: a web type with a web root, not the checkout root `.`.
async fn serves_web(i: &Instance) -> Result<bool, String> {
    Ok(pdb::get_project_by_id(i.project_id)
        .await
        .map_err(db_err)?
        .is_some_and(|p| super::instances::instance_serves_web(i, &p)))
}

/// The agent's `instance.wake` params. `address` is the container's recorded upstream: a wake that boots the container
/// reserves it on the NIC first, so the site keeps reaching it. `dev_env` is the container's `instance.env`, which the
/// wake writes before it releases visitors, so a domain that changed while the Instance slept is the one it serves.
pub async fn wake_params(
    i: &Instance,
    suffix: &str,
    ready_seconds: u64,
    address: Option<&str>,
) -> Result<Value, String> {
    if i.is_production() {
        return Ok(json!({
            "instance_id": i.id,
            "production": true,
            "ready_seconds": ready_seconds,
        }));
    }
    let mut params = json!({
        "instance_id": i.id,
        "web": serves_web(i).await?,
        "ready_seconds": ready_seconds,
        "dev_env": super::instances::dev_env(i).await?,
    });
    if let Some(env) = attached_websocket_environment(i, suffix).await? {
        params["websocket_env"] = json!(env);
    }
    if let Some(address) = address {
        params["address"] = json!(address);
    }
    if i.has_own_seed() && i.never_sleep {
        params["restore_autostart"] = json!(true);
    }
    Ok(params)
}

/// The stored websocket lines, used both for a live update and when a development guest wakes.
pub async fn websocket_environment(
    i: &Instance,
    generation: i64,
    values: &Map<String, Value>,
) -> Result<orbit_proto::websocket_apps::InstanceEnv, String> {
    let application = super::instances::application_of(i.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {} has no project", i.id))?;
    let values = values
        .iter()
        .map(|(key, value)| (key.clone(), super::instances::render_value(value)))
        .collect();
    Ok(orbit_proto::websocket_apps::InstanceEnv {
        generation,
        application,
        values,
    })
}

async fn attached_websocket_environment(
    i: &Instance,
    suffix: &str,
) -> Result<Option<orbit_proto::websocket_apps::InstanceEnv>, String> {
    if i.is_production() {
        return Ok(None);
    }
    let Some(app) = crate::db::websockets::target(i.id).await.map_err(db_err)? else {
        return Ok(None);
    };
    // Read the app and its generation together, even if a rotation just changed the stored env.
    let values = super::attach::reverb_values(&app, suffix);
    websocket_environment(i, app.credential_generation, &values)
        .await
        .map(Some)
}

/// The agent's `instance.sleep` params. `address` is the container's recorded upstream, which the sleep reserves on the
/// NIC, so a container the sleep stops boots with it again.
pub fn sleep_params(i: &Instance) -> Value {
    if i.is_production() {
        return json!({"instance_id": i.id, "production": true});
    }
    let mut params = json!({"instance_id": i.id});
    if let Some(address) = i.address.as_deref() {
        params["address"] = json!(address);
    }
    if i.has_own_seed() && !i.never_sleep {
        params["disable_autostart"] = json!(true);
    }
    params
}

/// The agent's automatic `instance.sleep` params for an active authoritative development `default`.
pub fn auto_sleep_params(i: &Instance, respect_recent_activity: bool) -> Value {
    let mut params = sleep_params(i);
    params["automatic"] = json!(true);
    params["disable_autostart"] = json!(true);
    params["respect_recent_activity"] = json!(respect_recent_activity);
    params
}

/// Puts an active authoritative Linux development `default` to sleep automatically inside its lifecycle Operation
/// (`instance.create` or `instance.deploy`), honoring `never_sleep`, node-side `ORBIT_HIBERNATION_CONTAINER_NEVER_SLEEP`,
/// and (when `respect_recent_activity` is true) recent website or explicit-wake activity.
///
/// Never fails the caller's already-committed seed or masks a deploy failure: returns `Ok(None)` when the Instance is
/// not an active Linux development `default`, or `Ok(Some({"power": ..., "sleep": ...}))` describing the outcome. On
/// `instance.container_sleep_incomplete`, runs a rollback wake so the container is not left unavailable.
pub async fn auto_sleep_default(
    state: &AppState,
    id: i64,
    step: &str,
    respect_recent_activity: bool,
) -> Result<Option<Value>, String> {
    let Some(i) = idb::get(id).await.map_err(db_err)? else {
        return Ok(None);
    };
    if !i.has_own_seed() || i.status != idb::status::ACTIVE {
        return Ok(None);
    }
    if idb::vm_template(id).await.map_err(db_err)?.is_some() {
        return Ok(None);
    }
    if !idb::allows_default_auto_sleep(i.id, &i.node)
        .await
        .map_err(db_err)?
    {
        return Ok(Some(json!({
            "power": i.power,
            "sleep": {"skipped": true, "reason": "never_sleep"},
        })));
    }
    if super::online(state, &i.node).await.ok().flatten() != Some(true) {
        tracing::warn!(instance_id = i.id, node = %i.node, step, "skip automatic default sleep: node is offline");
        return Ok(Some(json!({
            "power": i.power,
            "sleep": {"error": format!("node {} is offline", i.node)},
        })));
    }
    let res = send_step(
        state,
        &i.node,
        action::INSTANCE_SLEEP,
        step,
        auto_sleep_params(&i, respect_recent_activity),
    )
    .await;
    match res {
        Ok(out) if out["skipped"].as_bool() == Some(true) => Ok(Some(json!({
            "power": i.power,
            "sleep": out,
        }))),
        Ok(out) => {
            idb::set_power(i.id, power::ASLEEP, Utc::now())
                .await
                .map_err(db_err)?;
            Ok(Some(json!({
                "power": power::ASLEEP,
                "sleep": out,
            })))
        }
        Err(e) if e.code() == "instance.container_sleep_incomplete" => {
            let reason = orbit_redact::redact_credentials(&e.to_string());
            tracing::warn!(
                instance_id = i.id,
                node = %i.node,
                step,
                error = %reason,
                "automatic default sleep was incomplete; waking container to recover"
            );
            let rollback_step = format!("{step}-rollback-wake");
            let rolled_back = match wake_params(
                &i,
                &state.domain_suffix,
                READY_SECONDS,
                i.address.as_deref(),
            )
            .await
            {
                Ok(params) => match send_step(
                    state,
                    &i.node,
                    action::INSTANCE_WAKE,
                    &rollback_step,
                    params,
                )
                .await
                {
                    Ok(_) => match super::conn::revoke_pending(state, &i).await {
                        Ok(()) => true,
                        Err(revoke) => {
                            tracing::warn!(
                                instance_id = i.id,
                                error = %revoke,
                                "Conn revocation after automatic sleep rollback failed"
                            );
                            false
                        }
                    },
                    Err(w) => {
                        tracing::warn!(
                            instance_id = i.id,
                            error = %w,
                            "rollback wake after incomplete automatic default sleep failed"
                        );
                        false
                    }
                },
                Err(p) => {
                    tracing::warn!(
                        instance_id = i.id,
                        error = %p,
                        "build rollback wake params after incomplete automatic default sleep failed"
                    );
                    false
                }
            };
            Ok(Some(json!({
                "power": power::AWAKE,
                "sleep": {"error": reason, "rolled_back": rolled_back},
            })))
        }
        Err(e) => {
            let reason = orbit_redact::redact_credentials(&e.to_string());
            tracing::warn!(
                instance_id = i.id,
                node = %i.node,
                step,
                error = %reason,
                "automatic default sleep failed"
            );
            Ok(Some(json!({
                "power": power::AWAKE,
                "sleep": {"error": reason},
            })))
        }
    }
}

const STEP_ROLLBACK_START: &str = "rollback.start";
const STEP_ROLLBACK_WAKE: &str = "rollback.wake";

/// instance.sleep. A sleep the agent could not finish leaves the container unavailable, so it is woken; the rollback
/// start and wake step are recorded in `operation_steps` so a restart mid-rollback continues the wake.
pub async fn sleep(state: AppState, id: i64) -> JobResult {
    sleep_with(state, id, action::INSTANCE_SLEEP).await
}

/// instance.sleep for a task instance (`task/park-and-wake`), through the agent's `instance.sleep_frozen`: the
/// container is frozen, or the sleep fails with `instance.sleep_would_stop` and the container runs on, never stopped.
/// A node agent without that action refuses it (`action.unknown`). Otherwise as [`sleep`].
pub async fn sleep_frozen(state: AppState, id: i64) -> JobResult {
    sleep_with(state, id, action::INSTANCE_SLEEP_FROZEN).await
}

/// The input of a task instance's freeze-only `instance.sleep` ([`sleep_frozen`]): `freeze_only` tells a Hub restart
/// to resume it.
pub fn frozen_input(id: i64) -> Value {
    json!({"instance_id": id, "freeze_only": true})
}

/// Finishes a power Operation. Its result keeps the phases around the agent's order (`prep`, `agent`, `post_agent`), with
/// the agent's own, taken out of its answer `out[key]`, beside them: an older agent and a Mac answer none. A failed
/// Operation has no result, so they are logged with the error's code; never its text.
fn with_phases(
    mut result: JobResult,
    key: &str,
    instance_id: i64,
    kind: &str,
    started: Instant,
    phases: &Phases,
) -> JobResult {
    let ms = millis(started.elapsed());
    match &mut result {
        Ok(out) => {
            if let Some(inner) = out[key].as_object_mut().and_then(|o| o.remove("phases")) {
                phases.merge(&inner);
            }
            out["phases"] = phases.to_value();
            out["seconds"] = json!(seconds(ms));
        }
        Err(error) => tracing::info!(
            instance_id,
            kind,
            code = error.code(),
            total_ms = ms,
            phases = %phases.to_value(),
            "instance power operation failed"
        ),
    }
    result
}

async fn sleep_with(state: AppState, id: i64, kind: &str) -> JobResult {
    if let Some(rollback) = load_step(STEP_ROLLBACK_START).await? {
        return finish_sleep_rollback(&state, id, &rollback).await;
    }
    let started = Instant::now();
    let phases = Phases::default();
    let result = sleep_phases(&state, id, kind, &phases).await;
    with_phases(result, "sleep", id, kind, started, &phases)
}

async fn sleep_phases(state: &AppState, id: i64, kind: &str, phases: &Phases) -> JobResult {
    let i = phases
        .run_async("prep", async {
            let i = load(id).await?;
            require_online(state, &i.node).await?;
            Ok::<_, super::JobError>(i)
        })
        .await?;
    let sent = send_step(state, &i.node, kind, "sleep", sleep_params(&i));
    match phases.run_async("agent", sent).await {
        Ok(out) => {
            phases
                .run_async("post_agent", idb::set_power(id, power::ASLEEP, Utc::now()))
                .await
                .map_err(db_err)?;
            Ok(json!({"instance_id": id, "power": power::ASLEEP, "sleep": out}))
        }
        Err(e) if e.code() == "instance.container_sleep_incomplete" => {
            let rollback = json!(e.map_message(|text| orbit_redact::redact_credentials(&text)));
            phases
                .run_async("post_agent", async {
                    record_step(STEP_ROLLBACK_START, &rollback).await?;
                    finish_sleep_rollback(state, id, &rollback).await
                })
                .await
        }
        Err(e) => Err(e),
    }
}

/// Wakes the Instance again after an incomplete sleep. It finishes even when the Operation is cancelled during it
/// ([`super::cancel::settling`]).
async fn finish_sleep_rollback(state: &AppState, id: i64, rollback: &Value) -> JobResult {
    super::cancel::settling(sleep_rollback(state, id, rollback)).await
}

async fn sleep_rollback(state: &AppState, id: i64, rollback: &Value) -> JobResult {
    let error: super::JobError = serde_json::from_value(rollback.clone())
        .map_err(|e| format!("read the recorded sleep failure: {e}"))?;
    if load_step(STEP_ROLLBACK_WAKE).await?.is_none() {
        let i = load(id).await?;
        let woken = send_step(
            state,
            &i.node,
            action::INSTANCE_WAKE,
            "rollback-wake",
            wake_params(
                &i,
                &state.domain_suffix,
                READY_SECONDS,
                i.address.as_deref(),
            )
            .await?,
        )
        .await;
        match woken {
            Ok(_) => {
                if let Err(revoke) = super::conn::revoke_pending(state, &i).await {
                    return Err(error.map_message(|text| {
                        format!("{text}; Conn revocation after rollback failed: {revoke}")
                    }));
                }
                record_step(STEP_ROLLBACK_WAKE, &json!({})).await?;
            }
            Err(w) => {
                return Err(error.map_message(|text| {
                    format!("{text}; the wake that followed failed too: {w}")
                }));
            }
        }
    }
    Err(error)
}

/// instance.wake: resumes or boots the container, writes its `instance.env`, and waits for the web. With `task`, for a
/// task step that talks to the Instance's Conn Server next, the wake also waits until that server answers
/// (`conn.unready` when it does not). `task` holds the current agent home files: a macOS VM keeps those it was created
/// with, so it is woken with [`action::INSTANCE_WAKE_TASK`], which brings them and Conn Server up to date. An agent
/// without that action refuses before it starts the VM (`instance.agent_upgrade_required`), and the VM stays recorded
/// asleep, so the next wake asks again. The Hub records it awake after pending Conn revocations have completed.
pub async fn wake(state: AppState, id: i64, task: Option<Vec<AgentHomeFile>>) -> JobResult {
    let started = Instant::now();
    let phases = Phases::default();
    let result = wake_phases(&state, id, task, &phases).await;
    with_phases(result, "wake", id, WAKE, started, &phases)
}

async fn wake_phases(
    state: &AppState,
    id: i64,
    task: Option<Vec<AgentHomeFile>>,
    phases: &Phases,
) -> JobResult {
    let (i, kind, params) = phases
        .run_async("prep", async {
            let i = load(id).await?;
            require_online(state, &i.node).await?;
            let mut params = wake_params(
                &i,
                &state.domain_suffix,
                READY_SECONDS,
                i.address.as_deref(),
            )
            .await?;
            let mut kind = action::INSTANCE_WAKE;
            if let Some(files) = task {
                params["conn"] = json!(true);
                if !files.is_empty() && idb::vm_template(id).await.map_err(db_err)?.is_some() {
                    kind = action::INSTANCE_WAKE_TASK;
                    params["agent_home_files"] = json!(files);
                }
            }
            Ok::<_, super::JobError>((i, kind, params))
        })
        .await?;
    let sent = send_action(state, &i.node, kind, params);
    let out = phases.run_async("agent", sent).await.map_err(|error| {
        let outdated = kind == action::INSTANCE_WAKE_TASK
            && matches!(error.code(), "action.unknown" | "node.unsupported_platform");
        if !outdated {
            return error;
        }
        super::JobError::coded(
            INSTANCE_AGENT_UPGRADE_REQUIRED,
            format!(
                "Orbit Agent on {} is too old to bring this task VM's review tools up to date, so \
                 the VM was not started. Update the node's orbit-agent Tool first.",
                i.node
            ),
        )
    })?;
    phases
        .run_async("post_agent", record_awake(state, &i))
        .await?;
    Ok(json!({"instance_id": id, "power": power::AWAKE, "wake": out}))
}

/// Wakes a sleeping development Instance through the power path before an action that needs its container running
/// (`deploy`, `setup`, `clone`, or `destroy` with teardown steps) and updates its recorded `power` to
/// `awake`. Sends `web: false` because the caller needs the container awake rather than an HTTP app readiness probe.
/// When `step` is named, the wake uses that step id within the current Operation. As [`wake`], it writes the
/// container's `instance.env` before it records the Instance `awake`.
///
/// Answers `Ok(true)` when a wake ran and the running agent positively signaled `automatic_sleep: true` in its receipt,
/// or `Ok(false)` when no wake was needed or an older agent answered without `automatic_sleep`.
pub async fn ensure_awake(
    state: &AppState,
    i: &Instance,
    step: Option<&str>,
) -> Result<bool, super::JobError> {
    if i.is_production() || i.power != power::ASLEEP {
        return Ok(false);
    }
    guard_external_wake(i.id)
        .await
        .map_err(|error| super::JobError::coded(error.code, error.message))?;
    require_online(state, &i.node).await?;
    let mut params = json!({
        "instance_id": i.id,
        "web": false,
        "internal": true,
        "dev_env": super::instances::dev_env(i).await?,
    });
    if let Some(env) = attached_websocket_environment(i, &state.domain_suffix).await? {
        params["websocket_env"] = json!(env);
    }
    if let Some(address) = i.address.as_deref() {
        params["address"] = json!(address);
    }
    if i.has_own_seed() && i.never_sleep {
        params["restore_autostart"] = json!(true);
    }
    let out = match step {
        Some(step) => send_step(state, &i.node, action::INSTANCE_WAKE, step, params).await?,
        None => send_action(state, &i.node, action::INSTANCE_WAKE, params).await?,
    };
    record_awake(state, i).await?;
    Ok(out["automatic_sleep"].as_bool() == Some(true))
}

/// Publish the awake state only once the node confirms every pending Conn revoke.
pub async fn record_awake(state: &AppState, i: &Instance) -> Result<(), String> {
    super::conn::revoke_pending(state, i).await?;
    idb::set_power(i.id, power::AWAKE, Utc::now())
        .await
        .map_err(db_err)?;
    state.catalog_ready.instance(i.id).await;
    crate::db::annotations::Resend::Instance(i.id)
        .after_commit()
        .await;
    Ok(())
}

/// Follow the current node's observation after serializing it with Instance Operations and Conn holds.
pub async fn follow_node(
    state: &AppState,
    id: i64,
    node: &str,
    observed: PowerState,
    observed_at: chrono::DateTime<Utc>,
) -> Result<(), String> {
    let _claim = state
        .locks
        .try_claim([super::instances::instance_key(id)])
        .map_err(|_| format!("instance {id} is busy"))?;
    let Some(i) = idb::get(id).await.map_err(db_err)? else {
        return Ok(());
    };
    if i.node != node {
        tracing::warn!(%node, instance = id, "a node that does not host the Instance reported its power");
        return Ok(());
    }
    if i.status != idb::status::ACTIVE || i.updated_at > observed_at {
        return Ok(());
    }
    // A newer notice can confirm the stored power before an older notice reporting the opposite
    // arrives. Advance the timestamp even when the value already agrees.
    match observed {
        PowerState::Awake => record_awake(state, &i).await,
        PowerState::Asleep => idb::set_power(id, power::ASLEEP, Utc::now())
            .await
            .map_err(db_err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed power Operation answers its own error and logs what its phases took, never the error's text.
    #[test]
    fn a_failed_power_operation_logs_its_phases_and_keeps_its_error() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(log.reopen().unwrap()))
            .finish();
        let phases = Phases::default();
        phases.run("prep", || Ok::<_, ()>(())).unwrap();
        phases.run("agent", || Err::<(), _>(())).unwrap_err();
        let failed = Err(super::super::JobError::coded(
            "instance.sleep_failed",
            "output with synthetic-secret",
        ));
        let result = tracing::subscriber::with_default(subscriber, || {
            with_phases(failed, "sleep", 7, SLEEP, Instant::now(), &phases)
        });
        assert_eq!(result.unwrap_err().code(), "instance.sleep_failed");
        let logged = std::fs::read_to_string(log.path()).unwrap();
        for part in [
            "instance.sleep_failed",
            "prep",
            "\"state\":\"failed\"",
            "total_ms",
        ] {
            assert!(logged.contains(part), "{part}: {logged}");
        }
        assert!(!logged.contains("synthetic-secret"), "{logged}");
    }

    /// A wake waits for FrankenPHP only where it runs: a monorepo Instance at the checkout root `.` has none.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_wake_waits_for_the_web_only_at_a_web_root() {
        crate::db::insert_node("web", "h", &[], Utc::now())
            .await
            .unwrap();
        let id = crate::testing::instance_on("web", "mono", "monorepo", "active").await;
        let web = || async {
            let i = load(id).await.unwrap();
            wake_params(&i, "orbit", READY_SECONDS, None).await.unwrap()["web"].clone()
        };
        assert_eq!(web().await, json!(true));
        crate::db::sql(
            "UPDATE projects SET root = '.' WHERE id = (SELECT project_id FROM instances WHERE id = ?1)",
        )
        .unwrap()
        .bind(id)
        .update()
        .await
        .unwrap();
        assert_eq!(web().await, json!(false));
    }
}
