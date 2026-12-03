//! Keyless public HTTP handlers for Metrics operations.
use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};

use super::analytics_admission::publication;
use super::metrics_admission::{admit_enable, role_input};
use crate::{
    activity_http::{self, Answer, error, gateway_db},
    credential_admission::{self, Operation, Request},
    public_http::{self, CommandAudit, PublicInput, strict_body},
};

const ENABLE: &str = "metrics:enable";

pub(super) async fn enable(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    mut headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    headers.remove("x-orbit-ingress-peer");
    let id = activity_http::request_id(&headers);
    laravel::task::spawn(run_enable(peer, uri, headers, bytes, id.clone()))
        .await
        .unwrap_or_else(|_| {
            activity_http::gateway_response(
                ENABLE,
                &id,
                Err(std::io::Error::other("Metrics enable admission task failed").into()),
            )
        })
}

async fn run_enable(
    peer: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    id: String,
) -> Response {
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let audit = match CommandAudit::start(ENABLE, &id, peer, &uri, &input.fields).await {
        Ok(audit) => audit,
        Err(error) => return activity_http::gateway_response(ENABLE, &id, Err(error)),
    };
    let (status, body, _) = match prepare_enable(peer, &headers, &input.bytes, &id).await {
        Ok(answer) => answer,
        Err(cause) => {
            public_http::report_failure(
                &id,
                ENABLE,
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("gateway.unhandled"),
                Some(&cause),
            );
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        }
    };
    if audit.finish(None, status.as_u16(), &body).await.is_err() {
        tracing::error!("Metrics enable Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

async fn validate_enable_node_id(bytes: &[u8]) -> laravel::Result<Result<i64, Answer>> {
    let object = match strict_body(bytes, &["node_id"], false) {
        Ok(object) => object,
        Err(answer) => return Ok(Err(answer)),
    };
    let Some(raw) = object.get("node_id") else {
        return Ok(Err(public_http::validation_error(
            "node_id",
            "The node id field is required.",
        )));
    };
    let empty = raw.is_null()
        || raw.as_str().is_some_and(|s| s.trim().is_empty())
        || raw.as_array().is_some_and(Vec::is_empty)
        || raw.as_object().is_some_and(serde_json::Map::is_empty);
    if empty {
        return Ok(Err(public_http::validation_error(
            "node_id",
            "The node id field is required.",
        )));
    }
    let Some(node_id) = raw.as_i64() else {
        let mut messages = vec!["The node_id field must be an integer."];
        if raw == &Value::Bool(false) {
            messages.push("The node id field must be at least 1 characters.");
        }
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"node_id": messages}),
        )));
    };
    let exists = node_id >= 1
        && gateway_db()?
            .query("select id from nodes where id = ?")
            .bind(node_id)
            .scalar::<i64>()
            .await?
            .is_some();
    if !exists {
        return Ok(Err(public_http::validation_error(
            "node_id",
            "The selected node id is invalid.",
        )));
    }
    Ok(Ok(node_id))
}

async fn prepare_enable(
    peer: SocketAddr,
    headers: &HeaderMap,
    bytes: &[u8],
    request_id: &str,
) -> laravel::Result<Answer> {
    let consumer = match activity_http::active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&consumer).await? {
        return Ok(answer);
    }
    let replay = match public_http::operation_identity(headers, bytes, &json!([])) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, admit_enable::KIND, identity, request_id)
                .await?
        {
            return Ok(answer);
        }
    }
    let node_id = match validate_enable_node_id(bytes).await? {
        Ok(node_id) => node_id,
        Err(answer) => return Ok(answer),
    };
    let unavailable = || {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "metrics.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    };
    let (nodes, needs_dns) = role_input::role_requirements().await?;
    let Ok(caddy) = publication::contributions_from_worker(request_id, consumer.id, nodes).await
    else {
        return Ok(unavailable());
    };
    let dns = if needs_dns {
        let Ok(hostnames) = credential_admission::dns_contributions(request_id, consumer.id).await
        else {
            return Ok(unavailable());
        };
        Some(hostnames)
    } else {
        None
    };
    Ok(credential_admission::send(&Request {
        request_id: request_id.to_owned(),
        caller: consumer.id,
        replay,
        operation: Operation::MetricsEnable {
            payload: admit_enable::Request {
                node_id,
                caddy: caddy.into_iter().collect(),
                dns,
            },
        },
    })
    .await
    .unwrap_or_else(unavailable))
}
