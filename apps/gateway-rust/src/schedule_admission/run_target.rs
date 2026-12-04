use std::{process::Stdio, time::Duration};

use laravel::axum::{Json, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::activity_http::{Answer, error};

pub(crate) const PATH: &str = "/engine/schedule/run-target";

#[derive(Deserialize, Serialize)]
pub(crate) struct Query {
    pub(crate) schedule: Uuid,
    pub(crate) caller_node_id: i64,
}

#[derive(Deserialize)]
struct Reply {
    status: u16,
    body: Value,
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum Target {
    Container {
        project: String,
        name: String,
        directory: String,
        environment: String,
        path: String,
        budget_seconds: i64,
    },
    DeferredMigration {
        migration_id: i64,
        node_id: i64,
        target_id: i64,
    },
    RustTransient {
        owner: String,
        node_id: i64,
        target_id: i64,
        operation_input: Value,
        boot_id: String,
        user: String,
        uid: i64,
        gid: i64,
        shell: String,
        working_directory: String,
        login_shell: bool,
        profile_sha256: String,
        recipient_digest: String,
        recipient_public_b64: String,
        budget_seconds: i64,
        native_cron: bool,
    },
    SwampRun {
        owner: String,
        node_id: i64,
        target_id: i64,
        workflow: String,
        operation_input: Value,
        fence_key: String,
    },
}

pub(crate) async fn fetch(schedule: Uuid, caller_node_id: i64) -> Result<Target, Answer> {
    let query = Query {
        schedule,
        caller_node_id,
    };
    let reply = crate::credential_admission::post(PATH, &query, Duration::from_secs(20))
        .await
        .ok_or_else(unavailable)?;
    let status = reply.status();
    let body: Value = reply.json().await.map_err(|_| unavailable())?;
    if status != StatusCode::OK {
        return Err((status, body, None));
    }
    serde_json::from_value(body).map_err(|_| unavailable())
}

pub(crate) async fn qualify(Json(query): Json<Query>) -> (StatusCode, Json<Value>) {
    match provider(&query).await {
        Some(reply) => match StatusCode::from_u16(reply.status) {
            Ok(status) => (status, Json(reply.body)),
            Err(_) => failed(),
        },
        None => failed(),
    }
}

async fn provider(query: &Query) -> Option<Reply> {
    let php = std::env::var_os("ORBIT_RUST_PROVIDER_PHP")?;
    let output = tokio::time::timeout(
        Duration::from_secs(18),
        tokio::process::Command::new(php)
            .arg("artisan")
            .arg("orbit:engine-schedule-run-target")
            .arg(query.schedule.to_string())
            .arg(query.caller_node_id.to_string())
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

fn failed() -> (StatusCode, Json<Value>) {
    let (status, body, _) = unavailable();
    (status, Json(body))
}

fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "schedule.target_unavailable",
        "The Schedule target is unavailable.",
        json!({}),
    )
}
