//! `POST /api/v1/instances/{instance}/remote-control/token` (`remote-control:token`): a short-lived Remote Control
//! connect token for a macOS `VMPal` Instance ([`orbit_gateway_core::remote_control`]).
//!
//! Admission already required a grant to the Instance's node, or Gateway authority (`Scope::Instance`): such a grant
//! means full control, so every token carries `scope: "control"`. The handler checks only the Instance itself and
//! signs. No Operation, node contact or record: the guest verifies the token offline and enforces its single use.

use axum::{Extension, extract::Path, http::StatusCode, response::Response};
use laravel::container::Inject;
use orbit_gateway_operations::{
    RemoteControlToken,
    remote_control_token::{self as token_op, LIFECYCLE_CONFLICT, UNSUPPORTED_PLATFORM},
};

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
    if instance.status != idb::status::ACTIVE || instance.power != idb::power::AWAKE {
        return Err(ApiError::conflict(
            LIFECYCLE_CONFLICT.code,
            "The Instance is not active and awake.",
        ));
    }
    let wireguard_ip = db::get_node(&caller.node)
        .await?
        .and_then(|node| node.wireguard_ip)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::FORBIDDEN,
                "peer.identity_unknown",
                "Calling node is not registered.",
            )
        })?;
    let minted = state
        .nats_keys
        .mint_remote_control_token(
            instance.id,
            &caller.node,
            &wireguard_ip,
            chrono::Utc::now().timestamp(),
        )
        .map_err(|e| {
            tracing::error!(error = %e, "draw a Remote Control nonce");
            ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR)
        })?;
    let answer = RemoteControlToken {
        token: minted.token,
        expires_at: minted.expires_at,
    };
    Ok(defined_answer(
        &token_op::OPERATION,
        200,
        token_op::to_body(&answer),
    ))
}
