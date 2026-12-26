//! Host tokens use `Scope::Node` admission and the target Mac’s explicit opt-in. `devices:node-token` issues the
//! device relay's tokens the same way, for a Mac with Simulators on, whether Screen is on or off. For a vouched Instance
//! it issues `agent` tokens only, and `devices:node-list` names the Macs that Instance's agents may use.
//!
//! `POST /api/v1/instances/{instance}/remote-control/token` (`remote-control:token`): a short-lived Remote Control
//! connect token for a macOS `VMPal` Instance ([`orbit_hub_core::remote_control`]).
//!
//! Admission already required a grant to the Instance's node, or Hub authority (`Scope::Instance`): such a grant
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
    AgentDeviceNode, AgentDeviceNodes, DeviceToken, RemoteControlToken,
    node_devices_list as devices_list_op, node_devices_token as devices_op,
    node_remote_control_token as node_op,
    remote_control_token::{
        self as token_op, LIFECYCLE_CONFLICT, UNAVAILABLE, UNSUPPORTED_PLATFORM,
    },
};

use orbit_hub_core::{converge, remote_control::Token};
use orbit_proto::device_relay::DeviceScope;

use super::{ApiError, ApiResult, defined_answer};
use crate::{
    AppState,
    access::{
        Caller,
        instance_caller::{self, InstanceCaller},
    },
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
    route.defined(&devices_list_op::OPERATION, list_agent_devices);
    route.http_only(devices_list_op::OPERATION.name);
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

fn agent_refused(detail: &str) -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        devices_op::AGENT_REFUSED.code,
        detail,
    )
}

/// A device token for a granted viewer, or an `agent` token for a vouched Instance. Neither gets the other's scope.
///
/// The Instance's host asks before every device operation, so the answer rests on the grant and the switches as they
/// are now. The token names the host and its address: the Instance never holds it.
async fn issue_devices(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
    Path(name): Path<String>,
    query: Result<Query<DeviceQuery>, QueryRejection>,
) -> ApiResult<Response> {
    let scope = query
        .ok()
        .and_then(|Query(query)| DeviceScope::parse(&query.scope))
        .ok_or_else(|| ApiError::validation("scope", "Send one scope: read, operate or agent."))?;
    let agent = scope == DeviceScope::Agent;
    if agent != instance.is_some() {
        return Err(if agent {
            agent_refused("Only an authenticated Instance gets an agent token.")
        } else {
            instance_caller::refused()
        });
    }
    // Admission also accepts Hub authority, which no Instance inherits. Checked before the target is read, so a node
    // the host has no grant to answers like one that does not exist.
    if agent && !db::access::has_grant(&caller.node, &name).await? {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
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
    if agent && !target.settings.offers_devices_to_agents() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            devices_op::AGENTS_NOT_ALLOWED.code,
            "The Mac does not allow agents to use its devices.",
        ));
    }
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

/// The Macs whose devices a vouched Instance's agents may use. Everything else about the fleet stays out of the answer.
async fn list_agent_devices(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    instance: Option<Extension<InstanceCaller>>,
) -> ApiResult<Response> {
    if instance.is_none() {
        return Err(agent_refused(
            "Only an authenticated Instance lists agent devices.",
        ));
    }
    let (granted, _) = db::access::grants_of(&caller.node).await?;
    let mut nodes = Vec::new();
    for name in granted {
        let Some(node) = db::get_node(&name).await? else {
            continue;
        };
        if node.platform != "macos"
            || node.wireguard_ip.is_none()
            || !node.settings.offers_devices_to_agents()
        {
            continue;
        }
        let reported = state.node_states.reported(&name);
        let platforms =
            converge::device_platforms(&node, state.presence.of(&node), reported.as_ref())
                .unwrap_or_default();
        nodes.push(AgentDeviceNode { name, platforms });
    }
    Ok(defined_answer(
        &devices_list_op::OPERATION,
        200,
        devices_list_op::to_body(&AgentDeviceNodes { nodes }),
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
