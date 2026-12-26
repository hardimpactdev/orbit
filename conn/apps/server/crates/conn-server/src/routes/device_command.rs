//! `POST /api/device-command`: one typed action of the command `device_open` gave an agent
//! (`conn_devices::command`). The bearer is the calling agent session's own device credential,
//! from its environment; it works only from this machine, and only here. The body names the
//! command, which grants nothing: the caller must be the session that opened it. The thread, the
//! Mac, the device and the session are the server's to know; a body that names one is refused.

use std::net::SocketAddr;

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{ConnectInfo, DefaultBodyLimit, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use conn_devices::{Action, command};
use conn_mcp::DeviceCommandError;
use serde::Deserialize;
use serde_json::json;

use crate::AppState;

/// The host's door takes 64 KiB.
const MAX_BODY_BYTES: usize = 64 * 1024;

pub(super) fn router() -> Router<AppState> {
    Router::new().route(
        command::PATH,
        post(run).layer(DefaultBodyLimit::max(MAX_BODY_BYTES)),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    command: String,
    action: Action,
}

fn answer(status: StatusCode, message: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(json!({ "message": message })),
    )
        .into_response()
}

async fn run(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(service) = state.deps.mcp.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let local = peer.is_some_and(|Extension(ConnectInfo(peer))| service.is_local_peer(peer.ip()));
    if !local || headers.contains_key(header::ORIGIN) {
        return answer(
            StatusCode::FORBIDDEN,
            "A device command runs only on the machine that opened the device.",
        );
    }
    let Some(credential) = super::mcp::bearer(&headers) else {
        return answer(StatusCode::UNAUTHORIZED, command::UNAUTHENTICATED);
    };
    let Ok(Command {
        command: id,
        action,
    }) = serde_json::from_slice(&body)
    else {
        return answer(
            StatusCode::BAD_REQUEST,
            "Not an action of a device command.",
        );
    };
    match service.run_device_command(credential, &id, action).await {
        Ok(()) => answer(StatusCode::OK, "done"),
        Err(error) => answer(
            match error {
                DeviceCommandError::Unauthenticated => StatusCode::UNAUTHORIZED,
                DeviceCommandError::Ended => StatusCode::GONE,
                DeviceCommandError::OtherThread | DeviceCommandError::Refused(_) => {
                    StatusCode::FORBIDDEN
                }
                DeviceCommandError::Failed(_) => StatusCode::CONFLICT,
            },
            error.message(),
        ),
    }
}
