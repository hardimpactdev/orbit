//! The deployment history around each deploy and rollback Operation: [`tracked`] opens the run's row when its job
//! starts (a resumed job keeps it) and fills it in when the job ends, with the phase it stopped in, its error code and
//! the phases it went through. Ported from Orbit's `InstanceDeploymentRecorder`; Omega keeps no command output.

use std::{future::Future, time::Instant};

use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{JobResult, current_operation, db_err};
use crate::db::{
    activities::{self as adb, NewActivity},
    deployments::{self as ddb, Finish, Start},
};

/// What a run is: deploy or rollback, manual or automatic, on which node and branch, from which live commit.
#[derive(Debug, Clone)]
pub struct Run<'a> {
    pub instance_id: i64,
    pub node: &'a str,
    pub kind: &'a str,
    pub origin: &'a str,
    pub branch: Option<&'a str>,
    pub commit: Option<&'a str>,
    pub from_commit: Option<&'a str>,
}

/// Runs `job` as one row of the Instance's deployment history, and records an Activity entry when the run ends.
pub async fn tracked<Fut>(run: Run<'_>, job: Fut) -> JobResult
where
    Fut: Future<Output = JobResult>,
{
    let Some(operation) = current_operation().map(|o| o.to_string()) else {
        return job.await;
    };
    let started = Instant::now();
    let deployment_id = ddb::open(
        &Start {
            instance_id: run.instance_id,
            operation: &operation,
            kind: run.kind,
            origin: run.origin,
            branch: run.branch,
            commit: run.commit,
            from_commit: run.from_commit,
        },
        Utc::now(),
    )
    .await
    .map_err(db_err)?;
    let res = job.await;
    let finish = match &res {
        Ok(out) => Finish {
            succeeded: true,
            selected_release: out["live"].as_str().map(str::to_owned),
            events: events(&out["phases"]),
            best_effort_steps: best_effort(&out["best_effort_steps"])
                .or_else(|| best_effort(&out["best_effort_failed"])),
            ..Finish::default()
        },
        Err(e) => {
            let (failed_step, error_code) = outcome(e);
            Finish {
                succeeded: false,
                failed_step,
                error_code: Some(error_code),
                ..Finish::default()
            }
        }
    };
    if let Ok(out) = &res
        && let Some(c) = out["commit"].as_str()
    {
        ddb::set_commit(&operation, c).await.map_err(db_err)?;
    }
    let ended_at = Utc::now();
    ddb::finish(&operation, &finish, ended_at)
        .await
        .map_err(db_err)?;
    record_run_activity(
        &run,
        deployment_id,
        &operation,
        &finish,
        res.as_ref().err().map(String::as_str),
        started,
        ended_at,
    )
    .await;
    res
}

/// Records the deployment run's outcome in Activity (best effort: a lost row never fails the run).
async fn record_run_activity(
    run: &Run<'_>,
    deployment_id: i64,
    operation: &str,
    finish: &Finish,
    error: Option<&str>,
    started: Instant,
    created_at: chrono::DateTime<Utc>,
) {
    let commit = match ddb::get(deployment_id).await {
        Ok(Some(d)) => d.commit,
        _ => run.commit.map(str::to_owned),
    };
    let command = if run.kind == ddb::kind::ROLLBACK {
        super::production::ROLLBACK
    } else {
        super::instances::DEPLOY
    };
    let properties = crate::api::audit::sanitize(&json!({
        "deployment_id": deployment_id,
        "instance_id": run.instance_id,
        "kind": run.kind,
        "origin": run.origin,
        "branch": run.branch,
        "commit": commit,
        "from_commit": run.from_commit,
        "selected_release": finish.selected_release,
        "failed_step": finish.failed_step,
        "error_code": finish.error_code,
    }));
    let row = NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: command.to_owned(),
        method: "INTERNAL".to_owned(),
        path: format!("/api/v1/deployments/{deployment_id}"),
        status: if finish.succeeded {
            "succeeded"
        } else {
            "failed"
        },
        http_status: None,
        error_code: finish.error_code.clone(),
        message: error.map(orbit_redact::redact_text),
        caller_ip: None,
        target_node: Some(run.node.to_owned()),
        target_type: Some("instance".to_owned()),
        target_id: Some(run.instance_id.to_string()),
        operation_id: Some(operation.to_owned()),
        duration_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        properties,
        created_at,
    };
    if let Err(err) = adb::insert(&row).await {
        tracing::error!(%err, deployment_id, command, "record deployment run Activity");
    }
}

/// Records the commit a run resolved once it knows it (a deploy without one takes its branch's head).
pub async fn resolved(commit: &str) -> Result<(), String> {
    if let Some(op) = current_operation() {
        ddb::set_commit(&op.to_string(), commit)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// The phases a result went through, as history events.
fn events(phases: &Value) -> Value {
    let Some(map) = phases.as_object() else {
        return json!([]);
    };
    map.iter()
        .map(|(phase, v)| json!({"type": "phase", "phase": phase, "state": v["state"], "seconds": v["seconds"]}))
        .collect()
}

/// Best-effort steps as history keeps them, `[{name, exit_code}]`: from a development deploy's exit codes by name, or a
/// release's failed step names (no exit code).
fn best_effort(steps: &Value) -> Option<Value> {
    match steps {
        Value::Object(codes) => Some(
            codes
                .iter()
                .map(|(name, code)| json!({"name": name, "exit_code": code}))
                .collect(),
        ),
        Value::Array(names) => Some(
            names
                .iter()
                .map(|n| json!({"name": n, "exit_code": null}))
                .collect(),
        ),
        _ => None,
    }
}

fn is_code(s: &str) -> bool {
    let mut parts = s.split('.');
    let ok = |p: Option<&str>| {
        p.is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
    };
    ok(parts.next()) && ok(parts.next()) && parts.next().is_none()
}

fn is_phase(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// The phase a failed run stopped in and its error code, from an error such as `build: deployment.step_failed: …`. An
/// error without a code is `deployment.failed`.
pub fn outcome(error: &str) -> (Option<String>, String) {
    let parts: Vec<&str> = error.split(": ").collect();
    let failed_step = parts
        .first()
        .filter(|p| is_phase(p) && parts.len() > 1)
        .map(|p| (*p).to_owned());
    let code = parts
        .iter()
        .map(|p| p.trim())
        .find(|p| is_code(p))
        .unwrap_or("deployment.failed")
        .to_owned();
    (failed_step, code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_names_its_phase_and_code() {
        assert_eq!(
            outcome("build: deployment.step_failed: build step 2 (migrate) failed: x"),
            (Some("build".into()), "deployment.step_failed".into())
        );
        assert_eq!(
            outcome("deployment.node_capacity: ram needs 1 bytes, 0 available"),
            (None, "deployment.node_capacity".into())
        );
        assert_eq!(
            outcome("node app-prod is offline"),
            (None, "deployment.failed".into())
        );
        assert_eq!(
            outcome("public: deployment.switch_failed: restored the previous selection: down"),
            (Some("public".into()), "deployment.switch_failed".into())
        );
    }

    #[test]
    fn phases_become_events_and_failed_best_effort_steps_are_named() {
        let e = events(&json!({"build": {"state": "done", "seconds": 1.5}}));
        assert_eq!(
            e,
            json!([{"type": "phase", "phase": "build", "state": "done", "seconds": 1.5}])
        );
        assert_eq!(
            best_effort(&json!(["warm"])),
            Some(json!([{"name": "warm", "exit_code": null}]))
        );
        assert_eq!(
            best_effort(&json!({"warm": 3})),
            Some(json!([{"name": "warm", "exit_code": 3}]))
        );
        assert_eq!(best_effort(&Value::Null), None);
    }
}
