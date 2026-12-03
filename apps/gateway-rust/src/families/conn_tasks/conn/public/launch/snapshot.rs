use laravel::axum::http::StatusCode;
use laravel::db::AnyTransaction;
use serde_json::{Value, json};

use crate::activity_http::Answer;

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
) -> laravel::Result<Answer> {
    let details = crate::firewall::operation_data(tx, id, false).await?;
    let state: Value = tx
        .query("select state from operations where id = ?")
        .bind(id)
        .scalar::<String>()
        .await?
        .as_deref()
        .and_then(|state| serde_json::from_str(state).ok())
        .unwrap_or_default();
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
    snapshot.insert("target_node_id".into(), details["node_id"].clone());
    snapshot.insert("initiator_node_id".into(), input["caller_node_id"].clone());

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
            &details,
            instance,
            state["launch_children"]["wake_operation_id"]["id"].as_i64(),
            &["instance.wake", "instance.start"],
        )
        .await?;
        if workspace.is_none() {
            workspace = child(
                tx,
                &details,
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
                .bind(details["node_id"].as_i64())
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
        &details,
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
            &details,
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

    let recorded_phase = state["launch_phase"].as_str().unwrap_or("preparing");
    let phase = if cancelled {
        "cancelled"
    } else if details["cancel_requested"] == true {
        "cancelling"
    } else if recorded_phase == "preparing"
        && state["launch_retry_requests"]["launch"].is_null()
        && matches!(
            stages["workspace_server"]["status"].as_str(),
            Some("failed" | "cancelled")
        )
    {
        "needs_retry"
    } else {
        recorded_phase
    };
    let retry_application = !state["launch_retry_requests"]["application"].is_null();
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
    let launch = if !state["launch_retry_requests"]["launch"].is_null() {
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
        let status = tx
            .query("select status from instances where id = ? and node_id = ?")
            .bind(instance)
            .bind(details["node_id"].as_i64())
            .scalar::<String>()
            .await?;
        if status.as_deref() != Some("source_resolved") {
            Some("The Instance no longer has an application to complete.")
        } else if completion["result"]["recovery"]["retry"]["requires"]
            == "project_process_definition"
        {
            // The Instance admission module supplies the comparison against the live process definition.
            requires = Some("project_process_definition");
            Some("Update the failing Project process definition before retrying.")
        } else {
            None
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

async fn child(
    tx: &mut AnyTransaction<'_>,
    parent: &Value,
    instance: Option<i64>,
    operation: Option<i64>,
    kinds: &[&str],
) -> laravel::Result<Option<Value>> {
    let Some(id) = operation else {
        return Ok(None);
    };
    if tx.query("select id from operations where id = ? and target_type = 'instance' and target_id = ? and node_id = ?")
        .bind(id).bind(instance).bind(parent["node_id"].as_i64()).scalar::<i64>().await?.is_none() {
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
            (
                "application_preview" | "cleanup",
                Some(code @ ("operation.target_busy" | "instance.lifecycle_busy")),
            ) => (code, "The Instance still has lifecycle work to settle."),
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
