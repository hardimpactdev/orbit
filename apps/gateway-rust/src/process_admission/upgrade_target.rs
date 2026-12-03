use std::{process::Stdio, time::Duration};

use laravel::axum::{Json, http::StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;

use crate::{
    activity_http::{Answer, error},
    process_admission::stage::OrderedStep,
};

pub(crate) const PATH: &str = "/engine/process/upgrade-target";

#[derive(Deserialize, Serialize)]
pub(crate) struct Query {
    pub(crate) process_id: i64,
    pub(crate) version: String,
    pub(crate) caller_node_id: i64,
}

#[derive(Deserialize)]
struct Reply {
    status: u16,
    body: Value,
}

#[derive(Deserialize)]
pub(crate) struct ExpectedArtifact {
    pub(crate) id: i64,
    pub(crate) repository: String,
    pub(crate) asset: String,
    pub(crate) binary: String,
    pub(crate) checksums: Option<String>,
    pub(crate) version_args: Option<Value>,
    pub(crate) version: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Target {
    pub(crate) mode: String,
    pub(crate) node_id: i64,
    pub(crate) owner_type: String,
    pub(crate) owner_id: i64,
    pub(crate) workflow: String,
    pub(crate) budget_seconds: i64,
    pub(crate) expected_command: Option<Value>,
    pub(crate) expected_artifact: ExpectedArtifact,
    pub(crate) operation_input: Value,
    pub(crate) result: Option<Value>,
    pub(crate) steps: Option<Vec<OrderedStep>>,
}

pub(crate) async fn fetch(
    process_id: i64,
    version: &str,
    caller_node_id: i64,
) -> Result<Target, Answer> {
    let query = Query {
        process_id,
        version: version.to_owned(),
        caller_node_id,
    };
    let reply = crate::credential_admission::post(PATH, &query, Duration::from_secs(36))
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
        .arg("orbit:engine-process-upgrade-target")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&payload).await.ok()?;
    }
    let output = tokio::time::timeout(Duration::from_secs(34), child.wait_with_output())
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

pub(crate) fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "process.target_unavailable",
        "The Process target is unavailable.",
        json!({}),
    )
}
