//! Keyless public HTTP handlers for Metrics operations.
use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};

use super::analytics_admission::publication;
use super::metrics_admission::{admit_disable, admit_enable, admit_exporter, role_input};
use crate::{
    activity_http::{self, Answer, error, gateway_db},
    credential_admission::{self, Operation, Request},
    public_http::{self, CommandAudit, PublicInput, strict_body},
};

const DISABLE: &str = "metrics:disable";
const ENABLE: &str = "metrics:enable";
const EXPORTER_DISABLE: &str = "metrics:exporter:disable";
const EXPORTER_ENABLE: &str = "metrics:exporter:enable";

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
    if let Err(answer) = super::reject_multipart(headers) {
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

pub(super) async fn disable(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    mut headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    headers.remove("x-orbit-ingress-peer");
    let id = activity_http::request_id(&headers);
    laravel::task::spawn(run_disable(peer, uri, headers, bytes, id.clone()))
        .await
        .unwrap_or_else(|_| {
            activity_http::gateway_response(
                DISABLE,
                &id,
                Err(std::io::Error::other("Metrics disable admission task failed").into()),
            )
        })
}

async fn run_disable(
    peer: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    id: String,
) -> Response {
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let audit =
        match CommandAudit::start_for(DISABLE, &id, peer, &Method::DELETE, &uri, &input.fields)
            .await
        {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(DISABLE, &id, Err(error)),
        };
    let (status, body, _) = match prepare_disable(peer, &headers, &input.bytes, &id).await {
        Ok(answer) => answer,
        Err(cause) => {
            public_http::report_failure(
                &id,
                DISABLE,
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
        tracing::error!("Metrics disable Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

fn validate_disable_body(bytes: &[u8]) -> Result<(bool, bool), Answer> {
    let object = strict_body(bytes, &["force", "purge_data"], false)?;
    let mut details = serde_json::Map::new();
    let force = match object.get("force") {
        None => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => {
            details.insert(
                "force".into(),
                json!(["The force field must be true or false."]),
            );
            false
        }
    };
    let purge_data = match object.get("purge_data") {
        None => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => {
            details.insert(
                "purge_data".into(),
                json!(["The purge_data field must be true or false."]),
            );
            false
        }
    };
    if purge_data && !force {
        details
            .entry("force")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("array")
            .push(json!(
                "The force field must be true when purge data is requested."
            ));
    }
    if !details.is_empty() {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(details),
        ));
    }
    Ok((force, purge_data))
}

async fn prepare_disable(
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
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let replay = match public_http::operation_identity(headers, bytes, &json!([])) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = public_http::operation_replay_receipt(
            &mut tx,
            admit_disable::KIND,
            identity,
            request_id,
        )
        .await?
        {
            return Ok(answer);
        }
    }
    let (force, purge_data) = match validate_disable_body(bytes) {
        Ok(pair) => pair,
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
        operation: Operation::MetricsDisable {
            payload: admit_disable::Request {
                force,
                purge_data,
                caddy: caddy.into_iter().collect(),
                dns,
            },
        },
    })
    .await
    .unwrap_or_else(unavailable))
}

pub(super) async fn enable_exporter(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    uri: Uri,
    mut headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    headers.remove("x-orbit-ingress-peer");
    let id = activity_http::request_id(&headers);
    laravel::task::spawn(run_exporter(
        EXPORTER_ENABLE,
        Method::PUT,
        true,
        peer,
        node,
        uri,
        headers,
        bytes,
        id.clone(),
    ))
    .await
    .unwrap_or_else(|_| {
        activity_http::gateway_response(
            EXPORTER_ENABLE,
            &id,
            Err(std::io::Error::other("Metrics exporter admission task failed").into()),
        )
    })
}

pub(super) async fn disable_exporter(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    uri: Uri,
    mut headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    headers.remove("x-orbit-ingress-peer");
    let id = activity_http::request_id(&headers);
    laravel::task::spawn(run_exporter(
        EXPORTER_DISABLE,
        Method::DELETE,
        false,
        peer,
        node,
        uri,
        headers,
        bytes,
        id.clone(),
    ))
    .await
    .unwrap_or_else(|_| {
        activity_http::gateway_response(
            EXPORTER_DISABLE,
            &id,
            Err(std::io::Error::other("Metrics exporter admission task failed").into()),
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_exporter(
    command: &'static str,
    method: Method,
    enabled: bool,
    peer: SocketAddr,
    selector: String,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    id: String,
) -> Response {
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let audit =
        match CommandAudit::start_for(command, &id, peer, &method, &uri, &input.fields).await {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(command, &id, Err(error)),
        };
    let mut target_node = None;
    let (status, body, _) = match prepare_exporter(
        enabled,
        peer,
        &selector,
        &headers,
        &input.bytes,
        &id,
        &mut target_node,
    )
    .await
    {
        Ok(answer) => answer,
        Err(cause) => {
            public_http::report_failure(
                &id,
                command,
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
    if audit
        .finish(target_node, status.as_u16(), &body)
        .await
        .is_err()
    {
        tracing::error!("Metrics exporter Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

async fn prepare_exporter(
    enabled: bool,
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    bytes: &[u8],
    request_id: &str,
    target_node: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let consumer = match activity_http::active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(answer) => return Ok(answer),
    };
    let missing = || {
        error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )
    };
    if selector.is_empty() || !selector.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(missing());
    }
    let Ok(node_id) = selector.parse::<i64>() else {
        return Ok(missing());
    };
    let db = gateway_db()?;
    let node = {
        let mut tx = db.begin().await?;
        role_input::load_node(&mut tx, node_id).await?
    };
    let Some(node) = node else {
        return Ok(missing());
    };
    *target_node = Some(node.id);
    if let Some(answer) = activity_http::gateway_access(&consumer).await? {
        return Ok(answer);
    }
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let replay = match public_http::operation_identity(headers, bytes, &json!({"node": node.id})) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    let kind = if enabled {
        admit_exporter::ENABLE_KIND
    } else {
        admit_exporter::DISABLE_KIND
    };
    if let Some(identity) = &replay {
        let mut tx = db.begin().await?;
        if let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, kind, identity, request_id).await?
        {
            return Ok(answer);
        }
    }
    {
        let mut tx = db.begin().await?;
        if let Some(denied) = admit_exporter::check_eligibility(&mut tx, &node, enabled).await? {
            return Ok(denied);
        }
    }
    let unavailable = || {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "metrics.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    };
    let caddy = if admit_exporter::needs_caddy_contributions(node.id).await? {
        let mut nodes = std::collections::BTreeSet::new();
        nodes.insert(node.id);
        let Ok(map) = publication::contributions_from_worker(request_id, consumer.id, nodes).await
        else {
            return Ok(unavailable());
        };
        map.into_iter().collect()
    } else {
        Vec::new()
    };
    let payload = admit_exporter::Request {
        node_id: node.id,
        caddy,
    };
    let operation = if enabled {
        Operation::MetricsExporterEnable { payload }
    } else {
        Operation::MetricsExporterDisable { payload }
    };
    Ok(credential_admission::send(&Request {
        request_id: request_id.to_owned(),
        caller: consumer.id,
        replay,
        operation,
    })
    .await
    .unwrap_or_else(unavailable))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disable_validation_matches_php_remove_metrics_request() {
        assert_eq!(validate_disable_body(b"").unwrap(), (false, false));
        assert_eq!(validate_disable_body(b"{}").unwrap(), (false, false));
        assert_eq!(
            validate_disable_body(br#"{"force":true,"purge_data":true}"#).unwrap(),
            (true, true)
        );
        let (_, body, _) = validate_disable_body(br#"{"purge_data":true}"#).unwrap_err();
        assert_eq!(
            body["error"]["details"]["force"],
            json!(["The force field must be true when purge data is requested."])
        );
        let (_, body, _) = validate_disable_body(br#"{"force":"yes","purge_data":1}"#).unwrap_err();
        assert_eq!(
            body["error"]["details"],
            json!({
                "force": ["The force field must be true or false."],
                "purge_data": ["The purge_data field must be true or false."],
            })
        );
    }
}
