//! instance:sleep, instance:wake and the runtime activation a sleeping Instance's Route calls (Orbit's
//! `InstancePowerController` and `RuntimeActivationsController`, ADR 0261, ADR 0265).

use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::{ConnectInfo, Path},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use laravel::{container::Inject, routing::Router};
use serde_json::json;

use super::find;
use crate::{
    AppState,
    api::{ApiError, ApiResult, accepted},
    db::{
        self,
        instances::{self as idb, Instance, status},
    },
    operations::{
        self, instances as instance_ops,
        power::{self, ActivateOutcome, PROD_RETRY_AFTER_SECS},
    },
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

/// Admits `instance:sleep` or `instance:wake` on an active development Instance or an active production Instance
/// with a live release, provided no other lifecycle Operation holds it.
async fn settled_for_power(id: &str) -> ApiResult<Instance> {
    let i = find(id).await?;
    if idb::busy(i.id, &instance_ops::holding_kinds()).await? {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            "The Instance is busy with another lifecycle operation.",
        ));
    }
    if i.status != status::ACTIVE {
        return Err(ApiError::conflict(
            "instance.lifecycle_conflict",
            format!("instance {} is {}, not active", i.id, i.status),
        ));
    }
    if i.is_production() && i.release_live.is_none() {
        return Err(ApiError::conflict(
            "instance.no_live_release",
            format!("instance {} has no live release yet", i.id),
        ));
    }
    Ok(i)
}

async fn start(state: &AppState, id: &str, kind: &'static str) -> ApiResult<Response> {
    let i = crate::api::transaction(async || settled_for_power(id).await).await?;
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

/// Starts instance.sleep: the agent freezes the container (or stops a dev container when swap is full;
/// a production live container stays running on swap full).
async fn sleep(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    start(&state, &id, power::SLEEP).await
}

/// Starts instance.wake: the agent resumes or boots the container and waits until it serves.
async fn wake(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    start(&state, &id, power::WAKE).await
}

/// Caddy's `forward_auth` for a visit to a sleeping Instance.
/// - 204 lets Caddy immediately proxy the visitor's request to the awake Instance.
/// - For production Instances, waits up to 10 s, then answers 503 with `Retry-After: 30` while the wake continues
///   in the background. A failed wake answers 503 with `Retry-After: 30` and retries at most once every 30 s.
async fn activate(
    state: Inject<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
) -> Response {
    let refused = || failed("The Instance's own node must ask for its wake.", None);
    let Ok(i) = find(&id).await else {
        return refused();
    };
    let node = match db::get_node(&i.node).await {
        Ok(Some(n)) => n,
        Ok(None) => return refused(),
        Err(_) => return failed("The Gateway could not read the Instance.", None),
    };
    if !node_addresses(&node.host).await.contains(&peer.ip()) {
        return refused();
    }
    if i.status != status::ACTIVE {
        return failed(
            &format!("The Instance is {}, not active.", i.status),
            i.is_production().then_some(PROD_RETRY_AFTER_SECS),
        );
    }
    match power::activate(&state, &i).await {
        ActivateOutcome::Ready => (
            StatusCode::NO_CONTENT,
            [(header::CACHE_CONTROL, "no-store")],
        )
            .into_response(),
        ActivateOutcome::TimedOut => failed(
            &format!(
                "Instance {} is still waking up. Retry in {} seconds.",
                i.name, PROD_RETRY_AFTER_SECS
            ),
            Some(PROD_RETRY_AFTER_SECS),
        ),
        ActivateOutcome::Failed {
            error,
            retry_after_secs,
        } => {
            tracing::warn!(instance = i.id, error = %error, "runtime activation failed");
            let code = error
                .split_once(':')
                .map_or("instance.wake_failed", |(c, _)| c);
            failed(
                &format!("The wake failed ({code}). Reload the page to try again."),
                retry_after_secs,
            )
        }
    }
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

fn failed(message: &str, retry_after_secs: Option<u64>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=UTF-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, private"),
    );
    headers.insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex, nofollow"),
    );
    if let Some(secs) = retry_after_secs
        && let Ok(val) = HeaderValue::from_str(&secs.to_string())
    {
        headers.insert(header::RETRY_AFTER, val);
    }
    (
        StatusCode::SERVICE_UNAVAILABLE,
        headers,
        format!("{}\n", message.trim()),
    )
        .into_response()
}
