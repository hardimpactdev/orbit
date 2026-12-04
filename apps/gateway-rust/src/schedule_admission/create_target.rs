use std::{process::Stdio, time::Duration};

use laravel::axum::{Json, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;

use crate::{
    activity_http::{Answer, error},
    schedule_admission::request::{Create, Target as RequestTarget},
};

pub(crate) const PATH: &str = "/engine/schedule/create-target";

#[derive(Deserialize, Serialize)]
pub(crate) struct Query {
    pub(crate) target_type: String,
    pub(crate) target_id: i64,
    pub(crate) name: String,
    pub(crate) calendar: String,
    pub(crate) command: String,
    pub(crate) timeout_seconds: i64,
    pub(crate) start: bool,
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
    Cron {
        node_id: i64,
        placement_hash: String,
    },
    Container {
        node_id: i64,
        instance_id: i64,
        project: String,
        name: String,
        directory: String,
        environment: String,
        path: String,
        compiled_command: String,
        budget_seconds: i64,
    },
    Swamp {
        node_id: i64,
        target_type: String,
        user: String,
        working_directory: String,
        shell: String,
        login_shell: bool,
        container: Option<Value>,
        production_control: Option<Value>,
        ssh_execution: Value,
    },
    Node {
        node_id: i64,
        target_type: String,
        existing_id: String,
        workflow: String,
        operation_input: Value,
    },
}

pub(crate) async fn fetch(create: &Create, caller_node_id: i64) -> Result<Target, Answer> {
    let query = Query {
        target_type: match create.target {
            RequestTarget::Node => "node".to_owned(),
            RequestTarget::Instance => "instance".to_owned(),
        },
        target_id: create.target_id,
        name: create.name.clone(),
        calendar: create.calendar.clone(),
        command: create.command.clone(),
        timeout_seconds: create.timeout_seconds,
        start: create.start,
        caller_node_id,
    };
    let reply = crate::credential_admission::post(PATH, &query, Duration::from_secs(16))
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
    let payload = serde_json::to_vec(query).ok()?;
    let mut child = tokio::process::Command::new(php)
        .arg("artisan")
        .arg("orbit:engine-schedule-create-target")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&payload).await.ok()?;
    }
    let output = tokio::time::timeout(Duration::from_secs(14), child.wait_with_output())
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
