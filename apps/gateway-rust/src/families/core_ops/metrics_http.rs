//! Keyless public HTTP handlers for Metrics operations.
use super::publication_http::{Action, Admission};
use std::net::SocketAddr;

use laravel::axum::{
    extract::{ConnectInfo, Path, Request as HttpRequest},
    http::StatusCode,
    response::Response,
};
use serde_json::{Value, json};

use super::analytics_admission::publication;
use super::metrics_admission::{admit_disable, admit_enable, admit_exporter, role_input};
use crate::{
    activity_http::{self, Answer, error, gateway_db},
    credential_admission::{self, Operation, Request},
    public_http::{self, strict_body},
};

pub(super) async fn enable(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: HttpRequest,
) -> Response {
    Action::MetricsEnable.serve(peer, request).await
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

pub(super) async fn prepare_enable(
    admission: Admission<'_>,
    bytes: &[u8],
) -> laravel::Result<Answer> {
    let Admission {
        peer,
        headers,
        id: request_id,
        deadline,
    } = admission;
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
                deadline,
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
    request: HttpRequest,
) -> Response {
    Action::MetricsDisable.serve(peer, request).await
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

pub(super) async fn prepare_disable(
    admission: Admission<'_>,
    bytes: &[u8],
) -> laravel::Result<Answer> {
    let Admission {
        peer,
        headers,
        id: request_id,
        deadline,
    } = admission;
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
                deadline,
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
    request: HttpRequest,
) -> Response {
    Action::ExporterEnable(node).serve(peer, request).await
}

pub(super) async fn disable_exporter(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    request: HttpRequest,
) -> Response {
    Action::ExporterDisable(node).serve(peer, request).await
}

pub(super) async fn prepare_exporter(
    admission: Admission<'_>,
    enabled: bool,
    selector: &str,
    bytes: &[u8],
    target_node: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let Admission {
        peer,
        headers,
        id: request_id,
        deadline,
    } = admission;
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
        deadline,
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
