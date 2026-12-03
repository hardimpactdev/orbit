//! Public HTTP pass-through handlers for Cluster Router set and unset.
use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use serde_json::json;

use super::{admission::Mutation, worker::Request as WorkerRequest};
use crate::{
    activity_http::{
        Answer, active_peer, error, gateway_db, gateway_response, request_id, respond,
    },
    credential_admission::{self, Operation, Replay},
    engine,
    firewall::operation_data,
    public_http::{CommandAudit, PublicInput, idempotency_key, operation_replay},
};

pub(super) async fn set(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((cluster, node)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    handle(
        "cluster:router:set",
        Method::PUT,
        peer,
        cluster,
        Some(node),
        uri,
        headers,
        bytes,
    )
    .await
}

pub(super) async fn unset(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(cluster): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    handle(
        "cluster:router:unset",
        Method::DELETE,
        peer,
        cluster,
        None,
        uri,
        headers,
        bytes,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle(
    command: &'static str,
    method: Method,
    peer: SocketAddr,
    cluster_selector: String,
    node_selector: Option<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let id = request_id(&headers);
    let response_id = id.clone();
    let task = laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, bytes) {
            Ok(input) => input,
            Err(answer) => {
                return Ok(CommandAudit::refuse_unparsed(
                    command, &id, peer, &method, &uri, answer,
                )
                .await);
            }
        };
        let audit =
            CommandAudit::start_for(command, &id, peer, &method, &uri, &input.fields).await?;
        let mut target = None;
        let result = admit(
            peer,
            &cluster_selector,
            node_selector.as_deref(),
            &headers,
            &input,
            &id,
            &mut target,
        )
        .await;
        let (status, body, _) = result.unwrap_or_else(|err| {
            crate::public_http::report_failure(
                &id,
                command,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("gateway.unhandled"),
                Some(&err),
            );
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        });
        if let Err(err) = audit.finish(target, status.as_u16(), &body).await {
            tracing::error!(%err, command, "Cluster Router Activity completion failed");
        }
        Ok::<_, laravel::Error>(respond(status, &id, body))
    });
    match task.await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => gateway_response(command, &response_id, Err(err)),
        Err(_) => gateway_response(
            command,
            &response_id,
            Err(engine::fail("Cluster Router request task failed")),
        ),
    }
}

async fn admit(
    peer: SocketAddr,
    cluster_selector: &str,
    node_selector: Option<&str>,
    headers: &HeaderMap,
    input: &PublicInput,
    request_id: &str,
    target: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    let Ok(cluster_id) = cluster_selector.parse::<i64>() else {
        return Ok(not_found());
    };
    let mutation = match node_selector {
        Some(node_sel) => {
            let Ok(node_id) = node_sel.parse::<i64>() else {
                return Ok(not_found());
            };
            Mutation::Set {
                cluster: cluster_id,
                node: node_id,
            }
        }
        None => Mutation::Unset {
            cluster: cluster_id,
        },
    };
    let db = gateway_db()?;
    // Populate Activity target_node_id for `cluster:router:set` once the cluster & node bind,
    // matching Laravel route model binding + CommandActivityTargetResolver.
    if let Mutation::Set { cluster, node } = mutation
        && db
            .query("select id from clusters where id = ?")
            .bind(cluster)
            .scalar::<i64>()
            .await?
            .is_some()
        && db
            .query("select id from nodes where id = ?")
            .bind(node)
            .scalar::<i64>()
            .await?
            .is_some()
    {
        *target = Some(node);
    }
    if let Some(answer) = mutation.authorize(peer).await? {
        return Ok(answer);
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let kind = match mutation {
        Mutation::Set { .. } => "cluster.router_set",
        Mutation::Unset { .. } => "cluster.router_unset",
    };
    let fingerprint = key.map(|_| mutation.fingerprint(&input.bytes));
    if let Some((key, fp)) = key.zip(fingerprint.as_deref()) {
        let mut tx = db.begin().await?;
        let replayed = operation_replay(&mut tx, kind, key, fp).await?;
        match replayed {
            Ok(Some(id)) => {
                let data = operation_data(&mut tx, id, true).await?;
                tx.commit().await?;
                return Ok((
                    StatusCode::ACCEPTED,
                    json!({"data": data, "meta": {"request_id": request_id}}),
                    None,
                ));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
        tx.commit().await?;
    }

    if let Err(answer) = mutation.validate(&input.fields) {
        return Ok(answer);
    }

    let replay = key.zip(fingerprint).map(|(k, fp)| Replay {
        key: k.to_owned(),
        fingerprint: fp,
    });
    let worker_req = match mutation {
        Mutation::Set { cluster, node } => WorkerRequest::Set {
            cluster_id: cluster,
            node_id: node,
        },
        Mutation::Unset { cluster } => WorkerRequest::Unset {
            cluster_id: cluster,
        },
    };
    let answer = credential_admission::send(&credential_admission::Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::ClusterRouter { input: worker_req },
    })
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "cluster.gateway_unavailable",
            "The private Gateway worker is unavailable.",
            json!({}),
        )
    });
    Ok(answer)
}

fn not_found() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}
