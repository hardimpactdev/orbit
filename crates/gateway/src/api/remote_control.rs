//! Host tokens use `Scope::Node` admission and the target Mac’s explicit opt-in. `devices:node-token` issues the
//! device relay's tokens the same way, for a Mac with Simulators on, whether Screen is on or off.
//!
//! `POST /api/v1/instances/{instance}/remote-control/token` (`remote-control:token`): a short-lived Remote Control
//! connect token for a macOS `VMPal` Instance ([`orbit_gateway_core::remote_control`]).
//!
//! Admission already required a grant to the Instance's node, or Gateway authority (`Scope::Instance`): such a grant
//! means full control, so every token carries `scope: "control"`. The handler checks only the Instance itself and
//! signs, and answers where the viewer connects: the Instance's Remote Control private route on its node. A VM created
//! before Remote Control had its own port has no such route and is refused with `409 remote_control.unavailable`. No
//! Operation, node contact or record: the guest verifies the token offline and enforces its single use.

use axum::{
    Extension,
    extract::{Path, Query, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use laravel::container::Inject;
use orbit_hub_operations::{
    DeviceToken, RemoteControlToken, node_devices_token as devices_op,
    node_remote_control_token as node_op,
    remote_control_token::{
        self as token_op, LIFECYCLE_CONFLICT, UNAVAILABLE, UNSUPPORTED_PLATFORM,
    },
};

use orbit_gateway_core::remote_control::Token;
use orbit_proto::device_relay::DeviceScope;

use super::{ApiError, ApiResult, defined_answer};
use crate::{
    AppState,
    access::Caller,
    db::{self, instances as idb},
};

pub fn routes(route: &mut super::Api<'_>) {
    route.defined(&token_op::OPERATION, issue);
    // The answer carries a connect token no transcript may hold.
    route.http_only(token_op::OPERATION.name);
    route.defined(&node_op::OPERATION, issue_node);
    route.http_only(node_op::OPERATION.name);
    route.defined(&devices_op::OPERATION, issue_devices);
    route.http_only(devices_op::OPERATION.name);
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

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeviceQuery {
    scope: String,
}

/// A device token for a granted viewer. An `agent` token is only for an authenticated Instance, and no route vouches
/// for one here yet, so every caller is refused whatever the Mac's `devices_allow_agents` says.
async fn issue_devices(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path(name): Path<String>,
    query: Result<Query<DeviceQuery>, QueryRejection>,
) -> ApiResult<Response> {
    let scope = query
        .ok()
        .and_then(|Query(query)| DeviceScope::parse(&query.scope))
        .ok_or_else(|| ApiError::validation("scope", "Send one scope: read, operate or agent."))?;
    if scope == DeviceScope::Agent {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            devices_op::AGENT_REFUSED.code,
            "Only an authenticated Instance gets an agent token.",
        ));
    }
    let target = db::get_node(&name)
        .await?
        .ok_or_else(|| ApiError::not_found("No node matches this name."))?;
    if target.platform != "macos" {
        return Err(ApiError::conflict(
            UNSUPPORTED_PLATFORM.code,
            "Simulators require macOS.",
        ));
    }
    let offered = target.settings.offers_devices();
    let ip = target.wireguard_ip.filter(|_| offered).ok_or_else(|| {
        ApiError::conflict(
            devices_op::UNAVAILABLE.code,
            "The Mac needs Simulators enabled and a WireGuard address.",
        )
    })?;
    if !state.presence.is_online(&target.name) {
        return Err(ApiError::conflict(
            devices_op::OFFLINE.code,
            "The Mac is not online.",
        ));
    }
    let viewer = viewer_ip(&caller.node).await?;
    let minted = minted(state.nats_keys.mint_device_token(
        &target.name,
        &caller.node,
        &viewer,
        scope,
        chrono::Utc::now().timestamp(),
    ))?;
    let answer = DeviceToken {
        token: minted.token,
        expires_at: minted.expires_at,
        url: format!("http://{ip}:{}", orbit_proto::device_relay::PORT),
    };
    Ok(defined_answer(
        &devices_op::OPERATION,
        200,
        devices_op::to_body(&answer),
    ))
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

fn minted(result: std::io::Result<Token>) -> ApiResult<Token> {
    result.map_err(|e| {
        tracing::error!(error = %e, "draw a connect token nonce");
        ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR)
    })
}

fn answer(
    operation: &orbit_hub_shared_operations::Operation,
    url: String,
    result: std::io::Result<Token>,
) -> ApiResult<Response> {
    let minted = minted(result)?;
    let answer = RemoteControlToken {
        token: minted.token,
        expires_at: minted.expires_at,
        url,
    };
    Ok(defined_answer(operation, 200, token_op::to_body(&answer)))
}
