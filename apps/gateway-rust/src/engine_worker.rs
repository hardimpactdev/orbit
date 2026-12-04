//! PHP is the machine bus subscriber. These routes exist only on the private worker socket.
use std::os::unix::fs::MetadataExt;

use laravel::axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use orbit_nats::subjects;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct Event {
    subject: String,
    operation: i64,
}

#[derive(Deserialize)]
pub struct NodeReceipt {
    /// PHP takes the node from the authenticated receipt subject.
    node: i64,
    line: serde_json::Value,
    message_id: Option<String>,
}

pub(crate) const PUBLISH_START: &str = "/engine/publish-start";

/// Publish the committed intent using the worker's authenticated bus connection.
/// Recovery republishes the same message ID if this acknowledgement is lost.
pub(crate) async fn request_start(operation: i64) {
    let reply = crate::credential_admission::post(
        PUBLISH_START,
        &operation,
        std::time::Duration::from_secs(2),
    )
    .await;
    if reply.is_none_or(|response| response.status() != StatusCode::NO_CONTENT) {
        tracing::warn!(operation, "Engine start publication is pending");
    }
}

pub(crate) async fn publish_start(Json(operation): Json<i64>) -> StatusCode {
    if operation <= 0 {
        return StatusCode::BAD_REQUEST;
    }
    settled(super::engine::publish_start(operation).await)
}

pub async fn event(Json(event): Json<Event>) -> StatusCode {
    if event.operation <= 0
        || !matches!(
            event.subject.as_str(),
            subjects::ENGINE_START | subjects::ENGINE_DEADLINE
        )
    {
        return StatusCode::BAD_REQUEST;
    }
    settled(
        super::engine::advance(event.operation, event.subject == subjects::ENGINE_DEADLINE).await,
    )
}

pub async fn receipt(Json(receipt): Json<NodeReceipt>) -> Response {
    if receipt.node <= 0 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    if !receipt.line.is_object() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({"error":{"code":"engine.receipt_invalid"}})),
        )
            .into_response();
    };
    settled(super::engine::on_receipt(receipt.node, receipt.line, receipt.message_id).await)
        .into_response()
}

fn settled(result: laravel::Result<()>) -> StatusCode {
    match result {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(error) => {
            tracing::error!(%error, "engine transition failed; subscriber must redeliver");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

/// Qualify the key-holding worker against this listener's Gateway file.
pub(crate) async fn supports_local_plan(plan: &str) -> bool {
    let Some(socket) = std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").filter(|path| !path.is_empty())
    else {
        return false;
    };
    let Ok(store) = std::fs::metadata(super::var("DB_DATABASE", "gateway.sqlite")) else {
        return false;
    };
    let Ok(client) = reqwest::Client::builder()
        .unix_socket(std::path::PathBuf::from(socket))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(1))
        .build()
    else {
        return false;
    };
    let Ok(reply) = client
        .get("http://127.0.0.1/engine/local-plans")
        .send()
        .await
    else {
        return false;
    };
    if !reply.status().is_success() {
        return false;
    }
    let Ok(bytes) = reply.bytes().await else {
        return false;
    };
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    body["store"]["device"].as_u64() == Some(store.dev())
        && body["store"]["inode"].as_u64() == Some(store.ino())
        && body["plans"]
            .as_array()
            .is_some_and(|plans| plans.iter().any(|entry| entry.as_str() == Some(plan)))
}

pub async fn local_plans() -> Result<Json<serde_json::Value>, StatusCode> {
    let store = std::fs::metadata(super::var("DB_DATABASE", "gateway.sqlite"))
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let plans = [
        "process.systemd-control",
        "schedule.first-timer-enable",
        "schedule.container.r1",
        crate::families::core_ops::schedule_install::PLAN,
        crate::families::core_ops::schedule_run::PLAN,
        crate::families::core_ops::metrics_exporter::METRICS_EXPORTER,
        "metrics.credentials_reset",
        "metrics.enable.r1",
        "metrics.disable.r1",
        "vault.setup.r1",
        "vault.sync.r1",
        "analytics.update.r1",
        "analytics.enable.r1",
        "ai_router.task_guard.r1",
        "ai_router.model_forwarder.r1",
        crate::families::instance_fleet::complete::PLAN,
        crate::families::instance_fleet::complete::SERVICES_PLAN,
        crate::families::instance_fleet::instance_destroy::PLAN,
        crate::families::instance_fleet::instance_fleet_worker::PLAN,
        crate::families::instance_fleet::instance_php_index::PLAN,
        crate::families::instance_fleet::instance_sync_environment::PLAN,
        crate::families::instance_fleet::instance_finalize::PLAN,
        crate::families::instance_fleet::peer_dns::PLAN,
        crate::families::fleet::rollout::PLAN,
        crate::families::gateway::release::PLAN,
        crate::families::fleet::cli_converge::PLAN,
        crate::families::fleet::conn_server_rollout::PLAN,
        crate::families::instance_fleet::reboot::PLAN,
        crate::families::instance::restore::PLAN,
        crate::families::instance::clone::PLAN,
        crate::families::instance::create::PLAN,
        crate::families::instance::migrate::PLAN,
        crate::families::instance::transfer::PLAN,
        crate::families::instance::seed_copy::PLAN,
        crate::families::node_tool::worker_known_hosts::PLAN,
        crate::families::node_tool::update::PLAN,
        crate::families::node_tool::agent_rekey::PLAN,
        crate::families::node_tool::converge::PLAN,
        crate::families::node_tool::remove::PLAN,
        crate::families::node_tool::role_relocate::worker::PLAN,
        "tool.apt_repository_add.r1",
        "tool.apt_repository_remove.r1",
        "tool.release.r1",
        "tool.install.r1",
        "tool.remove.r1",
        "tool.update.r1",
        "tool.converge.r1",
        "cluster.router_set.r2",
        "conn.launch_inspect.r1",
        "conn.launch_dispatch.r1",
        "conn.environment_renew.r1",
        "conn.environment_restart.r1",
        crate::families::conn_tasks::tasks_check::PLAN,
        crate::families::conn_tasks::tasks_copy_turn::PLAN,
        crate::families::conn_tasks::tasks_publish::PLAN,
    ]
    .into_iter()
    .chain(crate::families::node_tool::ssh_operations::plans())
    .chain(crate::families::instance::LOCAL_PLANS.iter().copied())
    .chain(
        crate::families::conn_tasks::project::LOCAL_PLANS
            .iter()
            .copied(),
    )
    .chain(
        crate::families::conn_tasks::tasks_pull_request::LOCAL_PLANS
            .iter()
            .copied(),
    )
    .chain(
        crate::families::core_ops::PROCESS_LIFECYCLE_PLANS
            .iter()
            .copied(),
    )
    .collect::<Vec<_>>();
    Ok(Json(serde_json::json!({
        "plans": plans,
        "store": {"device": store.dev(), "inode": store.ino()},
    })))
}
