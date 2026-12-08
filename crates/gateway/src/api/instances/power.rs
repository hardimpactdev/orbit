//! instance:sleep, instance:wake and the runtime activation a sleeping Instance's Route calls (Orbit's
//! `InstancePowerController` and `RuntimeActivationsController`).

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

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
    api::{ApiError, ApiResult, accepted},
    db::{
        self,
        instances::{self as idb, status},
    },
    operations::{self, instances as ops, power},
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
    // The check and the record share one transaction, so two requests cannot both pass the check.
    let op = crate::api::transaction(async || {
        let i = settled(id, "instance.lifecycle_conflict").await?;
        Ok(operations::record(&i.node, kind, json!({"instance_id": i.id})).await?)
    })
    .await?;
    let id = op.input["instance_id"]
        .as_i64()
        .expect("the recorded input names the Instance");
    operations::run(state, op.clone(), move |s| async move {
        if kind == power::SLEEP {
            power::sleep(s, id).await
        } else {
            power::wake(s, id).await
        }
    });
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

/// What a visit's admission found in one transaction.
enum Admission {
    /// The Instance is not active.
    Inactive(String),
    /// A lifecycle, Process or Schedule Operation holds the Instance.
    Busy,
    /// The Instance woke while the visit waited: nothing is left to do.
    Awake,
    /// The visit recorded this `instance.wake`.
    Started(Box<db::Operation>),
}

/// Orbit's `InstanceWake::activate`: a visit admits an `instance.wake` Operation the way `instance:wake` does, so it never
/// runs beside a transfer, sleep, deploy or other change of the Instance. While another Operation holds the Instance the
/// visit admits again until its wait ends; when that Operation left the Instance awake, the visit is let through. The
/// visit then waits for its wake to end.
fn unread() -> String {
    "The Gateway could not read the Instance.".to_owned()
}

async fn activation(state: &AppState, caller: IpAddr, id: &str) -> Result<(), String> {
    let refused = || "The Instance's own node must ask for its wake.".to_owned();
    let i = find(id).await.map_err(|_| refused())?;
    let node = db::get_node(&i.node)
        .await
        .map_err(|_| unread())?
        .ok_or_else(refused)?;
    if !node_addresses(&node.host).await.contains(&caller) {
        return Err(refused());
    }
    // Waits on the lock map: the end of the Operation holding the Instance wakes it to try again.
    let mut releases = state.locks.releases(Some(state.process_admission_wait));
    let mut waited = false;
    let op = loop {
        let admission = crate::api::transaction(async || {
            let i = find(id).await?;
            if i.status != status::ACTIVE {
                return Ok(Admission::Inactive(i.status));
            }
            if crate::operations::instances::busy(i.id, &ops::busy_kinds()).await {
                return Ok(Admission::Busy);
            }
            if waited && i.power == idb::power::AWAKE {
                return Ok(Admission::Awake);
            }
            let op = operations::record(&i.node, power::WAKE, json!({"instance_id": i.id})).await?;
            Ok(Admission::Started(Box::new(op)))
        })
        .await
        .map_err(|_| unread())?;
        match admission {
            Admission::Inactive(s) => return Err(format!("The Instance is {s}, not active.")),
            Admission::Awake => return Ok(()),
            Admission::Started(op) => break *op,
            Admission::Busy => {
                waited = true;
                if !releases.next().await {
                    return Err(
                        "The Instance is busy with other work. Try again shortly.".to_owned()
                    );
                }
            }
        }
    };
    let (op_id, instance) = (op.id, i.id);
    // The wake's own wait for the web, and time for its order to reach the node and answer. Its end is a release.
    let mut ended = state
        .locks
        .releases(Some(Duration::from_secs(power::READY_SECONDS + 15)));
    operations::run(state, op, move |s| power::wake(s, instance));
    loop {
        let op = db::get_operation(op_id)
            .await
            .map_err(|_| unread())?
            .ok_or_else(|| "The Gateway lost the wake.".to_owned())?;
        match op.status {
            db::Status::Succeeded => return Ok(()),
            db::Status::Failed => {
                let e = op.error.unwrap_or_default();
                tracing::warn!(instance, error = %e, "runtime activation failed");
                let code = e.split_once(':').map_or("instance.wake_failed", |(c, _)| c);
                return Err(format!(
                    "The wake failed ({code}). Reload the page to try again."
                ));
            }
            db::Status::Running => {
                if !ended.next().await {
                    return Err(
                        "The Instance is still waking. Reload the page in a moment.".to_owned()
                    );
                }
            }
        }
    }
}

/// Wakes sleeping development Instance `i` for a request that needs its container running (`instance:rename` with a
/// `branch` reads its checkout), as a visit does: an `instance.wake` Operation holds the Instance, so no sleep, visit or
/// other change of it runs beside the wake. `409 instance.lifecycle_busy` while another Operation holds it. Answers once
/// the wake ended, with the wake's error when it failed; an awake Instance needs none.
pub(super) async fn wake_held(
    state: &AppState,
    i: &idb::Instance,
) -> ApiResult<Result<(), String>> {
    let op = crate::api::transaction(async || {
        if crate::operations::instances::busy(i.id, &ops::busy_kinds()).await {
            return Err(ApiError::conflict(
                "instance.lifecycle_busy",
                "The Instance is busy with another lifecycle operation.",
            ));
        }
        let now = idb::get(i.id)
            .await?
            .ok_or_else(|| ApiError::not_found("No Instance matches this identifier."))?;
        if now.power != idb::power::ASLEEP {
            return Ok(None);
        }
        Ok(Some(
            operations::record(&now.node, power::WAKE, json!({"instance_id": now.id})).await?,
        ))
    })
    .await?;
    let Some(op) = op else {
        return Ok(Ok(()));
    };
    let (op_id, instance) = (op.id, i.id);
    // The wake's end is a release of the lock map.
    let mut ended = state
        .locks
        .releases(Some(Duration::from_secs(power::READY_SECONDS + 15)));
    operations::run(state, op, move |s| power::wake(s, instance));
    loop {
        let op = db::get_operation(op_id)
            .await?
            .ok_or_else(|| ApiError::not_found("The Gateway lost the wake Operation."))?;
        match op.status {
            db::Status::Succeeded => return Ok(Ok(())),
            db::Status::Failed => return Ok(Err(op.error.unwrap_or_default())),
            db::Status::Running => {
                if !ended.next().await {
                    return Ok(Err(format!(
                        "the wake (Operation {op_id}) is still running"
                    )));
                }
            }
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
