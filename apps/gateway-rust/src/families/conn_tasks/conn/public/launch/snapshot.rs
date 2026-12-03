use laravel::axum::http::StatusCode;
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::activity_http::Answer;

use super::InstanceAdmission;

const STAGES: &[&str] = &[
    "workspace_server",
    "first_message",
    "publication",
    "application_preview",
    "cleanup",
];
const CHILDREN: &[&str] = &[
    "create_operation_id",
    "wake_operation_id",
    "completion_operation_id",
    "destroy_operation_id",
];

pub(super) async fn response(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    request_id: &str,
    instances: &impl InstanceAdmission,
) -> laravel::Result<Answer> {
    let details = crate::firewall::operation_data(tx, id, false).await?;
    #[derive(laravel::db::FromRow)]
    struct LaunchState {
        node_id: Option<i64>,
        state: Option<String>,
    }
    let row = tx
        .query("select node_id, state from operations where id = ?")
        .bind(id)
        .select_one_as::<LaunchState>()
        .await?
        .ok_or_else(|| laravel::abort_with(500, "Conn launch vanished"))?;
    let state: Value = row
        .state
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or(Value::Null);
    let input = &details["input"];
    let mut snapshot = serde_json::Map::new();
    for field in [
        "id",
        "kind",
        "status",
        "created_at",
        "started_at",
        "finished_at",
        "cancel_requested",
        "poll_after_seconds",
        "error_code",
    ] {
        snapshot.insert(field.to_owned(), details[field].clone());
    }
    for field in ["launch_id", "project_id", "workspace_id", "source"] {
        snapshot.insert(field.to_owned(), input[field].clone());
    }
    let instance = input["instance_id"]
        .as_i64()
        .or_else(|| state["launch_instance_id"].as_i64());
    snapshot.insert("instance_id".into(), json!(instance));
    snapshot.insert("profile_id".into(), details["target_id"].clone());
    snapshot.insert("target_node_id".into(), json!(row.node_id));
    snapshot.insert(
        "initiator_node_id".into(),
        json!(input["caller_node_id"].as_i64()),
    );

    let mut children = serde_json::Map::new();
    for &name in CHILDREN {
        children.insert(
            name.to_owned(),
            json!(state["launch_children"][name]["id"].as_i64()),
        );
    }
    let mut stages = serde_json::Map::new();
    for &name in STAGES {
        stages.insert(
            name.to_owned(),
            recorded(name, &state["launch_stages"][name]),
        );
    }
    let cancelled = details["status"] == "cancelled";
    if !cancelled && stages["workspace_server"]["status"] != "succeeded" {
        let mut workspace = child(
            tx,
            row.node_id,
            instance,
            state["launch_children"]["wake_operation_id"]["id"].as_i64(),
            &["instance.wake", "instance.start"],
        )
        .await?;
        if workspace.is_none() {
            workspace = child(
                tx,
                row.node_id,
                instance,
                state["launch_children"]["create_operation_id"]["id"].as_i64(),
                &["instance.create"],
            )
            .await?;
        }
        if let Some(workspace) = workspace
            && !(workspace["kind"] == "instance.start" && workspace["status"] == "succeeded")
        {
            let registered = if workspace["status"] == "succeeded" {
                let code = workspace["result"]["t3"]["environment_id"]
                    .as_str()
                    .map(str::to_owned);
                tx.query(
                    "select id from conn_environments where instance_id = ? and node_id = ?
                and (? != 'instance.create' or environment_id = ?) limit 1",
                )
                .bind(instance)
                .bind(row.node_id)
                .bind(workspace["kind"].as_str().unwrap_or_default().to_owned())
                .bind(code)
                .scalar::<i64>()
                .await?
                .is_some()
            } else {
                false
            };
            let observed = child_stage("workspace_server", &workspace, registered);
            if observed["status"] == "succeeded"
                || matches!(
                    stages["workspace_server"]["status"].as_str(),
                    Some("pending" | "running")
                )
            {
                stages.insert("workspace_server".into(), observed);
            }
        }
    }

    let completion = child(
        tx,
        row.node_id,
        instance,
        state["launch_children"]["completion_operation_id"]["id"].as_i64(),
        &["instance.complete"],
    )
    .await?;
    if !state["launch_application_refusal"].is_null() {
        stages.insert(
            "application_preview".into(),
            recorded("application_preview", &state["launch_application_refusal"]),
        );
    } else if let Some(completion) = &completion
        && !cancelled
    {
        stages.insert(
            "application_preview".into(),
            child_stage(
                "application_preview",
                completion,
                completion["result"]["ready"] == true,
            ),
        );
    }
    if stages["cleanup"]["status"] != "succeeded"
        && let Some(destroy) = child(
            tx,
            row.node_id,
            instance,
            state["launch_children"]["destroy_operation_id"]["id"].as_i64(),
            &["instance.destroy"],
        )
        .await?
        && terminal(&destroy["status"])
        && destroy["status"] != "succeeded"
    {
        stages.insert(
            "cleanup".into(),
            fact(
                "cleanup",
                "failed",
                destroy["started_at"].clone(),
                destroy["finished_at"].clone(),
                destroy["error_code"].as_str(),
            ),
        );
    }

    let retry_launch = state["launch_retry_requests"].get("launch").is_some();
    let retry_application = state["launch_retry_requests"].get("application").is_some();
    let recorded_phase = state.get("launch_phase").filter(|phase| !phase.is_null());
    let phase = if cancelled {
        "cancelled"
    } else if details["cancel_requested"] == true {
        "cancelling"
    } else if recorded_phase.is_none_or(|phase| phase == "preparing")
        && !retry_launch
        && matches!(
            stages["workspace_server"]["status"].as_str(),
            Some("failed" | "cancelled")
        )
    {
        "needs_retry"
    } else {
        recorded_phase
            .and_then(Value::as_str)
            .unwrap_or("preparing")
    };
    if phase == "ready"
        && (retry_application
            || matches!(
                stages["application_preview"]["status"].as_str(),
                Some("pending" | "running")
            ))
    {
        snapshot.insert(
            "poll_after_seconds".into(),
            json!(
                completion
                    .as_ref()
                    .and_then(|value| value["poll_after_seconds"].as_i64())
                    .unwrap_or(2)
            ),
        );
    }
    let thread = state["launch_thread"].as_str();
    let readiness = json!({
        "workspace_server": ready(&stages["workspace_server"]),
        "first_message": thread.map(|_| true).or_else(|| (details["cancel_requested"] == true).then_some(false)),
        "application_preview": ready(&stages["application_preview"]),
    });
    let cancel = if !state["dispatch_committed_at"].is_null() {
        Some("The handoff is committed. Use the thread controls once it is accepted.")
    } else if details["cancel_requested"] == true {
        Some("Cancellation is already recorded.")
    } else if terminal(&details["status"]) {
        Some("The launch has ended.")
    } else {
        None
    };
    let launch = if retry_launch {
        Some("A launch retry is already recorded.")
    } else if phase != "needs_retry" {
        Some("The launch does not need a retry.")
    } else {
        None
    };
    let mut requires = None;
    let application = if phase != "ready" {
        Some("The thread must be ready before retrying the application.")
    } else if retry_application {
        Some("An application retry is already recorded.")
    } else if let Some(completion) = completion
        .as_ref()
        .filter(|completion| terminal(&completion["status"]) && completion["status"] != "succeeded")
    {
        #[derive(laravel::db::FromRow)]
        struct Target {
            id: i64,
            project_id: i64,
        }
        let target = tx
            .query("select id, project_id from instances where id = ? and node_id = ? and status = 'source_resolved'")
            .bind(instance)
            .bind(row.node_id)
            .select_one_as::<Target>()
            .await?;
        if let Some(target) = target {
            if completion["result"]["recovery"]["retry"]["requires"] == "project_process_definition"
                && !definition_changed(tx, target.id, target.project_id, completion, instances)
                    .await?
            {
                requires = Some("project_process_definition");
                Some("Update the failing Project process definition before retrying.")
            } else {
                None
            }
        } else {
            Some("The Instance no longer has an application to complete.")
        }
    } else {
        Some("The application does not need a retry.")
    };
    snapshot.insert("phase".into(), json!(phase));
    snapshot.insert("stages".into(), Value::Object(stages));
    snapshot.insert("readiness".into(), readiness);
    snapshot.insert("actions".into(), json!({
        "cancel": action(cancel, None), "retry_launch": action(launch, None), "retry_application": action(application, requires),
    }));
    snapshot.insert("children".into(), Value::Object(children));
    snapshot.insert(
        "thread".into(),
        thread
            .map(serde_json::from_str::<Value>)
            .transpose()?
            .unwrap_or(Value::Null),
    );
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": snapshot, "meta": {"request_id": request_id}}),
        None,
    ))
}

async fn definition_changed(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    project: i64,
    completion: &Value,
    instances: &impl InstanceAdmission,
) -> laravel::Result<bool> {
    let Some(process_id) = completion["result"]["process_failure"]["process_id"].as_i64() else {
        return Ok(false);
    };
    let Some(failed) = completion["input"]["direct_provisioning"]["container"]["processes"]
        .as_array()
        .and_then(|units| {
            units
                .iter()
                .rev()
                .find(|unit| unit["id"].as_i64() == Some(process_id))
        })
        .and_then(Value::as_object)
    else {
        return Ok(false);
    };
    #[derive(laravel::db::FromRow)]
    struct Process {
        status: String,
        source_definition_id: Option<String>,
    }
    let record = tx
        .query(
            "select status, source_definition_id from processes
            where id = ? and owner_type = 'instance' and owner_id = ?",
        )
        .bind(process_id)
        .bind(instance)
        .select_one_as::<Process>()
        .await?;
    let Some(record) = record.filter(|record| record.status != "removing") else {
        return Ok(true);
    };
    let Some(definition) = record.source_definition_id else {
        return Ok(false);
    };
    let active = tx
        .query(
            "select id from process_definitions where id = ? and project_id = ?
            and exists (select 1 from json_each(environments) where value = 'development')",
        )
        .bind(&definition)
        .bind(project)
        .scalar::<String>()
        .await?;
    if active.is_none() {
        return Ok(true);
    }
    let expected = instances
        .development_retry_unit(tx, instance, process_id, &definition)
        .await?;
    Ok(expected
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|expected| expected.keys().eq(failed.keys()) && expected != failed))
}

async fn child(
    tx: &mut AnyTransaction<'_>,
    node_id: Option<i64>,
    instance: Option<i64>,
    operation: Option<i64>,
    kinds: &[&str],
) -> laravel::Result<Option<Value>> {
    let Some(id) = operation else {
        return Ok(None);
    };
    if tx.query("select id from operations where id = ? and target_type = 'instance' and target_id = ? and node_id = ?")
        .bind(id).bind(instance).bind(node_id).scalar::<i64>().await?.is_none() {
        return Ok(None);
    }
    let row = crate::firewall::operation_data(tx, id, false).await?;
    Ok(row["kind"]
        .as_str()
        .filter(|kind| kinds.contains(kind))
        .map(|_| row.clone()))
}

fn ready(stage: &Value) -> Option<bool> {
    match stage["status"].as_str() {
        Some("succeeded") => Some(true),
        Some("failed" | "cancelled") => Some(false),
        _ => None,
    }
}

fn action(reason: Option<&str>, requires: Option<&str>) -> Value {
    json!({"available": reason.is_none(), "reason": reason, "requires": requires})
}

fn terminal(status: &Value) -> bool {
    matches!(
        status.as_str(),
        Some("succeeded" | "failed" | "cancelled" | "interrupted")
    )
}

fn recorded(name: &str, value: &Value) -> Value {
    let Some(status @ ("pending" | "running" | "succeeded" | "failed" | "cancelled" | "skipped")) =
        value["status"].as_str()
    else {
        return fact(name, "pending", Value::Null, Value::Null, None);
    };
    let timestamp = |field: &str| {
        value[field]
            .as_str()
            .filter(|text| text.parse::<laravel::time::Timestamp>().is_ok())
            .map_or(Value::Null, |text| json!(text))
    };
    fact(
        name,
        status,
        timestamp("started_at"),
        timestamp("finished_at"),
        value["error"]["code"].as_str(),
    )
}

fn child_stage(name: &str, child: &Value, ready: bool) -> Value {
    let status = match child["status"].as_str() {
        Some("queued" | "waiting") if child["started_at"].is_null() => "pending",
        Some("queued" | "waiting" | "running") => "running",
        Some("succeeded") if ready => "succeeded",
        Some("cancelled") => "cancelled",
        _ => "failed",
    };
    fact(
        name,
        status,
        child["started_at"].clone(),
        child["finished_at"].clone(),
        child["error_code"].as_str(),
    )
}

fn fact(name: &str, status: &str, started: Value, finished: Value, code: Option<&str>) -> Value {
    let error = if status == "failed" {
        let (code, message) = match (name, code) {
            (_, Some("operation.timed_out")) => (
                "operation.timed_out",
                "The admitted work did not finish in time.",
            ),
            ("workspace_server", Some("instance.t3_unready")) => (
                "instance.t3_unready",
                "The Instance did not report a ready T3 server.",
            ),
            ("application_preview", Some("instance.container_process_inactive")) => (
                "instance.container_process_inactive",
                "An application process did not become active.",
            ),
            ("application_preview", Some("instance.complete_unavailable")) => (
                "instance.complete_unavailable",
                "The Instance cannot currently be completed.",
            ),
            ("application_preview" | "cleanup", Some(code @ "operation.target_busy")) => {
                (code, "The Instance still has lifecycle work to settle.")
            }
            ("cleanup", Some(code @ "instance.lifecycle_busy")) => {
                (code, "The Instance still has lifecycle work to settle.")
            }
            ("cleanup", Some("instance.unsaved_work")) => (
                "instance.unsaved_work",
                "The Instance has work that teardown must preserve.",
            ),
            ("cleanup", Some("conn.launch_wake_restore_unproven")) => (
                "conn.launch_wake_restore_unproven",
                "Orbit has not verified whether the woken Instance can safely sleep.",
            ),
            ("cleanup", Some("swamp.start_uncertain")) => (
                "swamp.start_uncertain",
                "Swamp has not confirmed whether the owned work ended.",
            ),
            ("workspace_server", _) => (
                "conn.launch_workspace_failed",
                "Workspace server preparation did not complete.",
            ),
            ("first_message", _) => (
                "conn.launch_first_message_unconfirmed",
                "The original T3 server has not confirmed acceptance of the first message.",
            ),
            ("publication", _) => (
                "conn.launch_publication_failed",
                "The accepted thread has not been attached to the Conn profile.",
            ),
            ("application_preview", _) => (
                "conn.launch_application_failed",
                "Application completion did not succeed.",
            ),
            _ => (
                "conn.launch_cleanup_pending",
                "Launch cleanup is not verified. Orbit will resume cleanup.",
            ),
        };
        json!({"code": code, "detail": message})
    } else {
        Value::Null
    };
    json!({"status": status, "started_at": started, "finished_at": finished, "error": error})
}
