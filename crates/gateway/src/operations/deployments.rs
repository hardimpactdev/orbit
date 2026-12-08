//! The deployment history around each deploy and rollback Operation: [`tracked`] opens the run's row when its job
//! starts (a resumed job keeps it) and fills it in when the job ends, with the phase it stopped in, its error code and
//! the phases it went through. Ported from Orbit's `InstanceDeploymentRecorder`; Omega keeps no command output.

use std::future::Future;

use chrono::Utc;
use serde_json::{Value, json};

use super::{JobResult, current_operation, db_err};
use crate::db::deployments::{self as ddb, Finish, Start};

/// What a run is: deploy or rollback, manual or automatic, on which branch, from which live commit.
#[derive(Debug, Clone)]
pub struct Run<'a> {
    pub instance_id: i64,
    pub kind: &'a str,
    pub origin: &'a str,
    pub branch: Option<&'a str>,
    pub commit: Option<&'a str>,
    pub from_commit: Option<&'a str>,
}

/// Runs `job` as one row of the Instance's deployment history.
pub async fn tracked<Fut>(run: Run<'_>, job: Fut) -> JobResult
where
    Fut: Future<Output = JobResult>,
{
    let Some(operation) = current_operation().map(|o| o.to_string()) else {
        return job.await;
    };
    ddb::open(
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
    let res = job.await.map_err(|error| {
        if error.code() == orbit_proto::ACTION_FAILED {
            error.with_code("deployment.failed")
        } else {
            error
        }
    });
    let finish = match &res {
        Ok(out) => Finish {
            succeeded: true,
            selected_release: out["live"].as_str().map(str::to_owned),
            events: events(&out["phases"]),
            best_effort_steps: best_effort(&out["best_effort_steps"])
                .or_else(|| best_effort(&out["best_effort_failed"])),
            ..Finish::default()
        },
        Err(e) => Finish {
            succeeded: false,
            failed_step: e.phase().map(str::to_owned),
            error_code: Some(e.code().to_owned()),
            ..Finish::default()
        },
    };
    if let Ok(out) = &res
        && let Some(c) = out["commit"].as_str()
    {
        ddb::set_commit(&operation, c).await.map_err(db_err)?;
    }
    ddb::finish(&operation, &finish, Utc::now())
        .await
        .map_err(db_err)?;
    res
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

/// The commit already recorded for the current Operation, if an earlier run before a restart resolved it.
pub async fn recorded_commit() -> Result<Option<String>, String> {
    let Some(op) = current_operation() else {
        return Ok(None);
    };
    ddb::commit_of(&op.to_string()).await.map_err(db_err)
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

#[cfg(test)]
mod tests {
    use super::*;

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
