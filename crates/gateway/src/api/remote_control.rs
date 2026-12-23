//! Host tokens use `Scope::Node` admission and the target Mac’s explicit opt-in.
//! `POST /api/v1/instances/{instance}/remote-control/token` (`remote-control:token`): a short-lived Remote Control
//! connect token for a macOS `VMPal` Instance ([`orbit_gateway_core::remote_control`]).
//!
//! Admission already required a grant to the Instance's node, or Gateway authority (`Scope::Instance`): such a grant
//! means full control, so every token carries `scope: "control"`. The handler checks only the Instance itself and
//! signs, and answers where the viewer connects: the Instance's Remote Control private route on its node. A VM created
//! before Remote Control had its own port has no such route and is refused with `409 remote_control.unavailable`. No
//! Operation, node contact or record: the guest verifies the token offline and enforces its single use.

use std::net::SocketAddr;

use axum::{
    Extension,
    extract::{ConnectInfo, Path},
    http::StatusCode,
    response::Response,
};
use laravel::container::Inject;
use orbit_hub_operations::{
    RemoteControlToken, devices, node_remote_control_token as node_op,
    remote_control_token::{
        self as token_op, LIFECYCLE_CONFLICT, UNAVAILABLE, UNSUPPORTED_PLATFORM,
    },
};

use super::{ApiError, ApiResult, defined_answer};
use crate::{
    AppState,
    access::{self, Caller},
    db::{self, instances as idb},
};

pub fn routes(route: &mut super::Api<'_>) {
    route.defined(&token_op::OPERATION, issue);
    // The answer carries a connect token no transcript may hold.
    route.http_only(token_op::OPERATION.name);
    route.defined(&node_op::OPERATION, issue_node);
    route.http_only(node_op::OPERATION.name);
    route.defined(&devices::OPERATION, issue_device);
    route.http_only(devices::OPERATION.name);
}

async fn issue(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let not_found = || ApiError::not_found("No Instance matches this identifier.");
    let id: i64 = id.parse().map_err(|_| not_found())?;
    let instance = idb::get(id).await?.ok_or_else(not_found)?;
    if idb::vm_template(instance.id).await?.is_none() {
        return Err(ApiError::conflict(
            UNSUPPORTED_PLATFORM.code,
            "Remote Control serves only a macOS VMPal Instance.",
        ));
    }
    // Only a clone created with its own Remote Control port has a route to connect to; an older one never gains it.
    let url = db::conn::get(instance.id)
        .await?
        .and_then(|conn| conn.remote_control_url())
        .ok_or_else(|| {
            ApiError::conflict(
                UNAVAILABLE.code,
                "The Instance was created before Remote Control had its own port: create it again to use Remote Control.",
            )
        })?;
    if instance.status != idb::status::ACTIVE || instance.power != idb::power::AWAKE {
        return Err(ApiError::conflict(
            LIFECYCLE_CONFLICT.code,
            "The Instance is not active and awake.",
        ));
    }
    let ip = viewer_ip(&caller.node).await?;
    answer(
        &token_op::OPERATION,
        url,
        state.nats_keys.mint_remote_control_token(
            instance.id,
            &caller.node,
            &ip,
            chrono::Utc::now().timestamp(),
        ),
    )
}

async fn issue_node(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let target = db::get_node(&name)
        .await?
        .ok_or_else(|| ApiError::not_found("No node matches this name."))?;
    if target.platform != "macos" {
        return Err(ApiError::conflict(
            UNSUPPORTED_PLATFORM.code,
            "Host Remote Control requires macOS.",
        ));
    }
    let ip = target
        .wireguard_ip
        .filter(|_| target.settings.remote_control == Some(true))
        .ok_or_else(|| {
            ApiError::conflict(
                UNAVAILABLE.code,
                "The Mac needs Remote Control enabled and a WireGuard address.",
            )
        })?;
    let viewer = viewer_ip(&caller.node).await?;
    let url = format!("http://{ip}:{}", orbit_proto::remote_control::HOST_PORT);
    answer(
        &node_op::OPERATION,
        url,
        state.nats_keys.mint_node_remote_control_token(
            &target.name,
            &caller.node,
            &viewer,
            chrono::Utc::now().timestamp(),
        ),
    )
}

async fn issue_device(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(name): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let request: devices::DeviceTokenRequest = serde_json::from_slice(&body)
        .map_err(|_| ApiError::validation("scope", "Supply a device scope."))?;
    if request.scope == devices::DeviceScope::DevicesAgent {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Agent access requires a vouched Instance.",
        ));
    }
    // Admission precedes body extraction. Serialize the fresh checks and signing
    // with changes to either node's identity, grants and revocations.
    let _claim = state
        .locks
        .claim_node_access([caller.node.as_str(), name.as_str()])
        .await;
    let viewer = peer.ip().to_canonical();
    if access::wireguard_caller(viewer).await?.as_ref() != Some(&caller) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        ));
    }
    super::require_access(&state, &caller, &access::Scope::Node(name.clone())).await?;
    let target = db::get_node(&name)
        .await?
        .ok_or_else(|| ApiError::not_found("No node matches this name."))?;
    if target.platform != "macos" {
        return Err(ApiError::conflict(
            UNSUPPORTED_PLATFORM.code,
            "Devices require a Mac.",
        ));
    }
    let ip = target
        .wireguard_ip
        .as_deref()
        .and_then(|ip| ip.parse::<std::net::Ipv4Addr>().ok())
        .filter(|_| target.settings.devices == Some(true) && state.presence.of(&target).is_online())
        .ok_or_else(|| {
            ApiError::conflict(
                devices::UNAVAILABLE.code,
                "Devices require an online Mac with Simulators enabled and a WireGuard address.",
            )
        })?;
    let url = format!("http://{ip}:{}", orbit_proto::devices::RELAY_PORT);
    answer(
        &devices::OPERATION,
        url,
        state.nats_keys.mint_device_token(
            &target.name,
            &caller.node,
            &viewer.to_string(),
            request.scope,
            chrono::Utc::now().timestamp(),
        ),
    )
}

async fn viewer_ip(name: &str) -> ApiResult<String> {
    db::get_node(name)
        .await?
        .and_then(|node| node.wireguard_ip)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::FORBIDDEN,
                "peer.identity_unknown",
                "Calling node is not registered.",
            )
        })
}

fn answer(
    operation: &orbit_gateway_operations::Operation,
    url: String,
    result: std::io::Result<orbit_gateway_core::remote_control::Token>,
) -> ApiResult<Response> {
    let minted = result.map_err(|e| {
        tracing::error!(error = %e, "draw a Remote Control nonce");
        ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR)
    })?;
    let answer = RemoteControlToken {
        token: minted.token,
        expires_at: minted.expires_at,
        url,
    };
    Ok(defined_answer(operation, 200, token_op::to_body(&answer)))
}
