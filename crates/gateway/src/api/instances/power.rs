//! instance:sleep, instance:wake and the runtime activation a sleeping Instance's Route calls (Orbit's
//! `InstancePowerController` and `RuntimeActivationsController`).

use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{ConnectInfo, Path},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use laravel::{container::Inject, routing::Router};
use serde_json::json;

use super::{find, settled};
use crate::{
    AppState,
    api::{ApiResult, accepted},
    db::{self, instances::status},
    operations::{self, power},
};

pub fn routes(route: &mut Router) {
    route.post("/instances/{instance}/sleep", sleep);
    route.post("/instances/{instance}/wake", wake);
}

/// The activation endpoint sits outside the bearer token: Caddy on the Instance's node calls it, and only that node may.
pub fn activation_routes(route: &mut Router) {
    route.get(
        "/api/v1/runtime-activations/app-instance/{instance}",
        activate,
    );
}

async fn start(state: &AppState, id: &str, kind: &'static str) -> ApiResult<Response> {
    let i =
        crate::api::transaction(async || settled(id, "instance.lifecycle_conflict").await).await?;
    let id = i.id;
    let op = operations::start(
        state,
        &i.node,
        kind,
        json!({"instance_id": id}),
        move |s| async move {
            if kind == power::SLEEP {
                power::sleep(s, id).await
            } else {
                power::wake(s, id).await
            }
        },
    )
    .await?;
    Ok(accepted(op))
}

/// Starts instance.sleep: the agent freezes the container, or stops it when its memory does not fit in swap.
async fn sleep(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    start(&state, &id, power::SLEEP).await
}

/// Starts instance.wake: the agent resumes or boots the container and waits until it serves.
async fn wake(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    start(&state, &id, power::WAKE).await
}

/// Caddy's `forward_auth` for a visit to a sleeping Instance. The visit waits while the Instance wakes; 204 lets Caddy
/// proxy it. Any failure answers a plain 503 with a short text, which Caddy returns to the visitor as it is.
async fn activate(
    state: Inject<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
) -> Response {
    match activation(&state, peer.ip(), &id).await {
        Ok(()) => (
            StatusCode::NO_CONTENT,
            [(header::CACHE_CONTROL, "no-store")],
        )
            .into_response(),
        Err(message) => failed(&message),
    }
}

async fn activation(state: &AppState, caller: IpAddr, id: &str) -> Result<(), String> {
    let refused = || "The Instance's own node must ask for its wake.".to_owned();
    let i = find(id).await.map_err(|_| refused())?;
    let node = db::get_node(&i.node)
        .await
        .map_err(|_| "The Gateway could not read the Instance.".to_owned())?
        .ok_or_else(refused)?;
    if !node_addresses(&node.host).await.contains(&caller) {
        return Err(refused());
    }
    if i.status != status::ACTIVE {
        return Err(format!("The Instance is {}, not active.", i.status));
    }
    power::activate(state, &i).await.map_err(|e| {
        tracing::warn!(instance = i.id, error = %e, "runtime activation failed");
        let code = e.split_once(':').map_or("instance.wake_failed", |(c, _)| c);
        format!("The wake failed ({code}). Reload the page to try again.")
    })
}

/// The addresses a node's `host` names: the address itself, or what the name resolves to.
async fn node_addresses(host: &str) -> Vec<IpAddr> {
    if let Ok(ip) = host.trim_start_matches('[').trim_end_matches(']').parse() {
        return vec![ip];
    }
    tokio::net::lookup_host((host, 0))
        .await
        .map(|addrs| addrs.map(|a| a.ip()).collect())
        .unwrap_or_default()
}

fn failed(message: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [
            (header::CONTENT_TYPE, "text/plain; charset=UTF-8"),
            (header::CACHE_CONTROL, "no-store, private"),
            (
                header::HeaderName::from_static("x-robots-tag"),
                "noindex, nofollow",
            ),
        ],
        format!("{}\n", message.trim()),
    )
        .into_response()
}
