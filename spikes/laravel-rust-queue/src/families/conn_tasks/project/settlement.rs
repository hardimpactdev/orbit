use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{DetectPrefix, RoutineIntent, Snapshot, configured, detect_capture, routine_capture};

#[derive(laravel::db::FromRow)]
struct Operation {
    kind: String,
    operation_version: i64,
    target_type: String,
    target_id: i64,
    input: String,
    state: String,
    status: String,
    sequence: i64,
    cancel_ms: Option<i64>,
    started_at: Option<String>,
}

#[derive(Deserialize)]
struct DetectIntent {
    project: Snapshot,
    open: bool,
}

#[derive(Deserialize)]
struct DetectEvidence {
    project: Snapshot,
    prefix: DetectPrefix,
}

fn mismatch() -> laravel::Error {
    laravel::abort_with(503, "project.plan_mismatch")
}

fn same_snapshot(left: &Snapshot, right: &Snapshot) -> bool {
    left.id == right.id
        && left.repository == right.repository
        && left.default_branch == right.default_branch
        && left.check == right.check
}

async fn inspect(
    tx: &mut AnyTransaction<'_>,
    project: i64,
    state: &Value,
    snapshot: &Snapshot,
    now: &str,
) -> laravel::Result<Value> {
    let evidence: DetectEvidence =
        serde_json::from_value(state["engine"]["project_detect"].clone())
            .map_err(|_| mismatch())?;
    if !same_snapshot(snapshot, &evidence.project) {
        return Err(mismatch());
    }
    let capture = detect_capture(evidence.prefix).ok_or_else(mismatch)?;
    let commit = capture["manifests"]["commit"]
        .as_str()
        .ok_or_else(mismatch)?;
    // The classified slice requires an existing inspection. Update only fields supplied by
    // the manifest capture, keeping the sources and registry findings current at projection.
    let changed = tx
        .query("update project_inspections set source_commit = ?, manifests = ?, inspected_at = ?, updated_at = ? where project_id = ?")
        .bind(commit)
        .bind(capture["manifests"]["manifests"].to_string())
        .bind(now)
        .bind(now)
        .bind(project)
        .statement().await?;
    if changed.rows_affected() != 1 {
        return Err(mismatch());
    }
    let (targets, blocked) = tx
        .query("select json_array_length(targets), json_array_length(blocked) from project_inspections where project_id = ?")
        .bind(project)
        .select_one_as::<(i64, i64)>().await?.ok_or_else(mismatch)?;
    Ok(json!({
        "project_id": project, "source_commit": commit, "changed_sources": 0,
        "targets": targets, "blocked": blocked, "requests": []
    }))
}

async fn project(
    tx: &mut AnyTransaction<'_>,
    row: &Operation,
    state: &Value,
    now: &str,
) -> laravel::Result<Value> {
    let (snapshot, mut result) = match row.kind.as_str() {
        "project.routine" => {
            let intent: RoutineIntent = serde_json::from_str(&row.input).map_err(|_| mismatch())?;
            if intent.project.id != row.target_id {
                return Err(mismatch());
            }
            let snapshot = Snapshot {
                id: intent.project.id,
                repository: intent.project.repository.clone(),
                default_branch: intent.project.default_branch.clone(),
                check: intent.project.check.clone(),
            };
            let capture = routine_capture(intent).ok_or_else(mismatch)?;
            (snapshot, capture["maintenance"].clone())
        }
        "project.detect" => {
            let intent: DetectIntent = serde_json::from_str(&row.input).map_err(|_| mismatch())?;
            if intent.open
                || intent.project.id != row.target_id
                || configured(&intent.project).is_none()
            {
                return Err(mismatch());
            }
            let result = inspect(tx, row.target_id, state, &intent.project, now).await?;
            (intent.project, result)
        }
        _ => return Err(mismatch()),
    };

    let (settings_match,) = tx
        .query("select coalesce(maintenance = 1 and repository_url = ? and default_branch = ? and task_check = ?, 0) from projects where id = ?")
        .bind(&snapshot.repository)
        .bind(&snapshot.default_branch)
        .bind(&snapshot.check)
        .bind(snapshot.id)
        .select_one_as::<(i64,)>().await?.ok_or_else(mismatch)?;
    result["admitted_group_ids"] = json!([]);
    if settings_match == 0 {
        result["admission_blocked"] = json!("project_settings_changed");
    }
    Ok(result)
}

pub(super) async fn advance(id: i64, deadline_event: bool) -> laravel::Result<()> {
    let _writer = crate::engine::WRITER.lock().await;
    let db = crate::activity_http::gateway_db()?;
    let mut tx = db.begin().await?;
    settle(&mut tx, id, deadline_event).await?;
    tx.commit().await?;
    Ok(())
}

async fn settle(tx: &mut AnyTransaction<'_>, id: i64, deadline_event: bool) -> laravel::Result<()> {
    // Take the SQLite write lock before reading either the Operation or its projection rows.
    tx.query("update operations set id = id where id = ?")
        .bind(id)
        .statement()
        .await?;
    let row = tx.query("select kind, operation_version, target_type, target_id, input, state, status, sequence, started_at,
        cast(round(unixepoch(cancel_requested_at, 'subsec') * 1000) as integer) as cancel_ms from operations where id = ?")
        .bind(id).select_one_as::<Operation>().await?.ok_or_else(mismatch)?;
    if matches!(
        row.status.as_str(),
        "succeeded" | "failed" | "cancelled" | "interrupted"
    ) {
        return Ok(());
    }

    let mut state: Value = serde_json::from_str(&row.state).map_err(|_| mismatch())?;
    let engine = &state["engine"];
    if row.operation_version != 1
        || row.target_type != "project"
        || !matches!(row.status.as_str(), "queued" | "running")
        || engine["owner"] != "rust"
        || engine["local_plan"] != row.kind
        || engine["start_pending"] != true
        || state["swamp_run_id"] != format!("engine-{id}")
    {
        return Err(mismatch());
    }
    let deadline_ms = engine["deadline_ms"]
        .as_i64()
        .filter(|ms| *ms > 0)
        .ok_or_else(mismatch)?;
    let budget = engine["budget_seconds"]
        .as_i64()
        .filter(|seconds| *seconds > 0)
        .ok_or_else(mismatch)?;
    let now = laravel::time::Timestamp::now();
    let now_ms = now.as_millisecond();
    let now = now.strftime("%Y-%m-%d %H:%M:%S").to_string();
    let (status, error, result, start, cancel) = if row
        .cancel_ms
        .is_some_and(|cancel| cancel < deadline_ms)
    {
        ("cancelled", None, None, row.started_at, None)
    } else if now_ms >= deadline_ms {
        let code = "operation.timed_out";
        state["native_failure"] =
            json!({"detail": format!("The Operation exceeded its {budget}-second run budget.")});
        (
            "failed",
            Some(code),
            Some(json!({"error_code": code})),
            row.started_at,
            Some(&now),
        )
    } else if deadline_event {
        return Ok(());
    } else {
        let result = project(tx, &row, &state, &now).await?;
        (
            "succeeded",
            None,
            Some(result),
            row.started_at.or_else(|| Some(now.clone())),
            None,
        )
    };
    state["engine"]["start_pending"] = json!(false);
    state["engine"]["finished_ms"] = json!(now_ms);
    let updated = tx.query("update operations set status = ?, error_code = ?, result = ?, state = ?,
        started_at = ?, finished_at = ?, cancel_requested_at = coalesce(cancel_requested_at, ?),
        current_step = null, failed_step = null, lock_key = null, sequence = sequence + 1, updated_at = ?
        where id = ? and sequence = ?")
        .bind(status).bind(error).bind(result.map(|result| result.to_string())).bind(state.to_string())
        .bind(start).bind(&now).bind(cancel.map(String::as_str)).bind(&now)
        .bind(id).bind(row.sequence).statement().await?;
    if updated.rows_affected() != 1 {
        return Err(mismatch());
    }
    crate::firewall_notices::operation(tx, id, false, true).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::{
        config::database::{ConnectionConfig, Database},
        db::DatabaseManager,
    };

    #[tokio::test]
    async fn detect_projects_once_and_preserves_registry_data() -> laravel::Result<()> {
        let db = DatabaseManager::new(&Database::default(), ".")
            .connect(ConnectionConfig::new("sqlite::memory:"))?;
        let mut tx = db.begin().await?;
        for statement in [
            "create table operations (id integer primary key, kind text, operation_version integer,
             target_type text, target_id integer, input text, state text, status text, sequence integer,
             cancel_requested_at text, started_at text, finished_at text, error_code text, result text,
             current_step text, failed_step text, lock_key text, updated_at text)",
            "create table projects (id integer primary key, maintenance integer, repository_url text,
             default_branch text, task_check text)",
            "create table project_inspections (project_id integer primary key, source_commit text,
             manifests text, sources text, targets text, blocked text, registry_checked_at text,
             inspected_at text, updated_at text)",
            "create table rust_firewall_notices (type text, fleet integer, notice text)",
            "insert into project_inspections (project_id, source_commit, manifests, sources, targets, blocked, registry_checked_at)
             values (32, 'old', '{}', '[1]', '[2]', '[3]', 'registry-stamp')",
        ] {
            tx.query(statement).statement().await?;
        }
        let routine: Value = serde_json::from_str(include_str!(
            "../../../../swamp/project/routine/fulfilled-slot.json"
        ))
        .unwrap();
        let snapshot = &routine["project"];
        tx.query("insert into projects values (32, 1, ?, ?, ?)")
            .bind(snapshot["repository"].as_str())
            .bind(snapshot["default_branch"].as_str())
            .bind(snapshot["check"].as_str())
            .statement()
            .await?;
        let commit = "b".repeat(40);
        for (id, kind, input, cancelled) in [
            (
                1,
                "project.detect",
                json!({"project": snapshot, "open": false}),
                None,
            ),
            (
                2,
                "project.detect",
                json!({"project": snapshot, "open": false}),
                Some("2026-01-01 00:00:00"),
            ),
            (3, "project.routine", routine.clone(), None),
        ] {
            let state = json!({
                "swamp_run_id": format!("engine-{id}"),
                "engine": {"owner": "rust", "local_plan": kind, "start_pending": true,
                    "deadline_ms": crate::engine::now_ms() + 60_000, "budget_seconds": 60,
                    "project_detect": {"project": snapshot, "prefix": {
                        "commit": commit, "open": false, "check_due": false, "manifests": {},
                        "changed": [], "fetch": ""
                    }}
                }
            });
            tx.query("insert into operations (id, kind, operation_version, target_type, target_id, input,
                state, status, sequence, lock_key, cancel_requested_at) values (?, ?, 1, 'project', 32, ?, ?, 'queued', 0, 'project:32', ?)")
                .bind(id).bind(kind).bind(input.to_string()).bind(state.to_string()).bind(cancelled)
                .statement().await?;
        }

        for id in 1..=3 {
            settle(&mut tx, id, true).await?;
            settle(&mut tx, id, false).await?;
        }
        let (source, sources, stamp) = tx.query("select source_commit, sources, registry_checked_at from project_inspections where project_id = 32")
            .select_one_as::<(String, String, String)>().await?.unwrap();
        assert_eq!(
            (source, sources.as_str(), stamp.as_str()),
            (commit.clone(), "[1]", "registry-stamp")
        );
        // A replay must not reapply Detect projection over a newer inspection.
        tx.query("update project_inspections set source_commit = 'newer'")
            .statement()
            .await?;
        settle(&mut tx, 1, false).await?;
        let (source,) = tx
            .query("select source_commit from project_inspections")
            .select_one_as::<(String,)>()
            .await?
            .unwrap();
        assert_eq!(source, "newer");

        for (id, expected_status, expected_result) in [
            (
                1,
                "succeeded",
                Some(json!({
                    "project_id": 32, "source_commit": commit, "changed_sources": 0, "targets": 1,
                    "blocked": 1, "requests": [], "admitted_group_ids": []
                })),
            ),
            (2, "cancelled", None),
            (
                3,
                "succeeded",
                Some(json!({
                    "project_id": 32, "key": "32-routine-2026-11-16", "blocked": [],
                    "requests": [], "admitted_group_ids": []
                })),
            ),
        ] {
            let (status, result, sequence, lock) = tx
                .query("select status, result, sequence, lock_key from operations where id = ?")
                .bind(id)
                .select_one_as::<(String, Option<String>, i64, Option<String>)>()
                .await?
                .unwrap();
            assert_eq!(status, expected_status);
            assert_eq!(
                result.map(|text| serde_json::from_str::<Value>(&text).unwrap()),
                expected_result
            );
            assert_eq!(sequence, 1);
            assert_eq!(lock, None);
        }
        tx.commit().await?;
        Ok(())
    }
}
