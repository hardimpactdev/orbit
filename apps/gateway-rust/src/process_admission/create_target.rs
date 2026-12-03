use std::{process::Stdio, time::Duration};

use laravel::axum::{Json, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;

use crate::{
    activity_http::{Answer, error},
    process_admission::stage::{OrderedStep, UnitTemplate},
};

pub(crate) const PATH: &str = "/engine/process/create-target";

#[derive(Deserialize, Serialize)]
pub(crate) struct Query {
    pub(crate) raw_body: String,
    pub(crate) content_type: String,
    #[serde(default)]
    pub(crate) query_string: String,
    pub(crate) caller_node_id: i64,
    pub(crate) resolved_target_id: Option<i64>,
}

#[derive(Deserialize)]
struct Reply {
    status: u16,
    body: Value,
}

#[derive(Deserialize)]
pub(crate) struct ProcessAttributes {
    pub(crate) owner_type: String,
    pub(crate) owner_id: i64,
    pub(crate) name: String,
    pub(crate) runtime: String,
    pub(crate) working_directory: Option<String>,
    pub(crate) runtime_config: Value,
    pub(crate) restart_policy: String,
    pub(crate) desired_state: String,
    pub(crate) keep_alive: bool,
    pub(crate) restart_on_deploy: bool,
}

#[derive(Deserialize)]
pub(crate) struct Target {
    pub(crate) created: bool,
    pub(crate) existing_id: Option<i64>,
    pub(crate) node_id: i64,
    pub(crate) workflow: String,
    pub(crate) budget_seconds: i64,
    pub(crate) process_attributes: ProcessAttributes,
    pub(crate) operation_input: Value,
    pub(crate) unit_template: Option<UnitTemplate>,
    pub(crate) rust_lifecycle: bool,
    pub(crate) steps: Option<Vec<OrderedStep>>,
}

pub(crate) async fn fetch(
    raw_body: &str,
    content_type: &str,
    query_string: &str,
    caller_node_id: i64,
    resolved_target_id: Option<i64>,
) -> Result<Target, Answer> {
    let query = Query {
        raw_body: raw_body.to_owned(),
        content_type: content_type.to_owned(),
        query_string: query_string.to_owned(),
        caller_node_id,
        resolved_target_id,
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
        .arg("orbit:engine-process-create-target")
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
        "process.target_unavailable",
        "The Process target is unavailable.",
        json!({}),
    )
}
