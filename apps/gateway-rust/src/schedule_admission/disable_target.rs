use std::{process::Stdio, time::Duration};

use laravel::axum::{Json, http::StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::activity_http::{Answer, error};

pub(crate) const PATH: &str = "/engine/schedule/disable-target";

#[derive(Deserialize)]
struct Reply {
    status: u16,
    body: Value,
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum Target {
    Cron,
    Swamp,
    Container {
        project: String,
        name: String,
        directory: String,
        environment: String,
        path: String,
        budget_seconds: i64,
    },
}

pub(crate) async fn fetch(id: Uuid) -> Result<Target, Answer> {
    let reply = crate::credential_admission::post(PATH, &id, Duration::from_secs(8))
        .await
        .ok_or_else(unavailable)?;
    let status = reply.status();
    let body: Value = reply.json().await.map_err(|_| unavailable())?;
    if status != StatusCode::OK {
        return Err((status, body, None));
    }
    serde_json::from_value(body).map_err(|_| unavailable())
}

pub(crate) async fn qualify(Json(id): Json<Uuid>) -> (StatusCode, Json<Value>) {
    match provider(id).await {
        Some(reply) => match StatusCode::from_u16(reply.status) {
            Ok(status) => (status, Json(reply.body)),
            Err(_) => failed(),
        },
        None => failed(),
    }
}

async fn provider(id: Uuid) -> Option<Reply> {
    let php = std::env::var_os("ORBIT_RUST_PROVIDER_PHP")?;
    let output = tokio::time::timeout(
        Duration::from_secs(7),
        tokio::process::Command::new(php)
            .arg("artisan")
            .arg("orbit:engine-schedule-disable-target")
            .arg(id.to_string())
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
