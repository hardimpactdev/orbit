//! Public HTTP pass-through handlers for Fleet rollout, reboot, CLI converge, and Conn Server rollout.
use std::{collections::BTreeSet, net::SocketAddr};

use laravel::axum::{
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use serde_json::{Map, Value, json};

use super::worker::Request as WorkerRequest;
use crate::{
    activity_http::{
        Answer, active_peer, error, gateway_access, gateway_db, gateway_response, request_id,
        respond,
    },
    credential_admission::{self, Operation, Replay},
    engine,
    firewall::operation_data,
    public_http::{
        CommandAudit, PublicInput, idempotency_key, operation_fingerprint, operation_replay,
    },
};

#[derive(Clone, Copy)]
enum Endpoint {
    Rollout,
    Reboot,
    Cli,
    ConnServer,
}

impl Endpoint {
    fn command(self) -> &'static str {
        match self {
            Self::Rollout => "fleet:rollout",
            Self::Reboot => "fleet:reboot",
            Self::Cli => "fleet:cli:converge",
            Self::ConnServer => "fleet:conn-server:rollout",
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Self::Rollout => "fleet.rollout",
            Self::Reboot => "fleet.reboot",
            Self::Cli => "fleet.cli_converge",
            Self::ConnServer => "fleet.conn_server_rollout",
        }
    }
}

pub(super) async fn rollout(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    handle(Endpoint::Rollout, peer, uri, headers, bytes).await
}

pub(super) async fn reboot(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    handle(Endpoint::Reboot, peer, uri, headers, bytes).await
}

pub(super) async fn cli(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    handle(Endpoint::Cli, peer, uri, headers, bytes).await
}

pub(super) async fn conn_server(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    handle(Endpoint::ConnServer, peer, uri, headers, bytes).await
}

async fn handle(
    endpoint: Endpoint,
    peer: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let command = endpoint.command();
    let id = request_id(&headers);
    let response_id = id.clone();
    let task = laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, bytes) {
            Ok(input) => input,
            Err(answer) => {
                return Ok(CommandAudit::refuse_unparsed(
                    command,
                    &id,
                    peer,
                    &Method::POST,
                    &uri,
                    answer,
                )
                .await);
            }
        };
        let audit =
            CommandAudit::start_for(command, &id, peer, &Method::POST, &uri, &input.fields).await?;
        let result = admit(endpoint, peer, &headers, &input, &id).await;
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
        if let Err(err) = audit.finish(None, status.as_u16(), &body).await {
            tracing::error!(%err, command, "Fleet Activity completion failed");
        }
        Ok::<_, laravel::Error>(respond(status, &id, body))
    });
    match task.await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => gateway_response(command, &response_id, Err(err)),
        Err(_) => gateway_response(
            command,
            &response_id,
            Err(engine::fail("Fleet request task failed")),
        ),
    }
}

async fn admit(
    endpoint: Endpoint,
    peer: SocketAddr,
    headers: &HeaderMap,
    input: &PublicInput,
    request_id: &str,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = gateway_access(&caller).await? {
        return Ok(answer);
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let kind = endpoint.kind();
    let fingerprint = key.map(|_| operation_fingerprint(None, "[]", &input.bytes));
    if let Some((key, fp)) = key.zip(fingerprint.as_deref()) {
        let mut tx = gateway_db()?.begin().await?;
        match operation_replay(&mut tx, kind, key, fp).await? {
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

    let worker_req = match endpoint {
        Endpoint::Rollout | Endpoint::Reboot | Endpoint::Cli => {
            let node_ids = match validate_release_nodes(&input.fields).await? {
                Ok(ids) => ids,
                Err(answer) => return Ok(answer),
            };
            match endpoint {
                Endpoint::Rollout => WorkerRequest::Rollout { node_ids },
                Endpoint::Reboot => WorkerRequest::Reboot { node_ids },
                Endpoint::Cli => WorkerRequest::Cli { node_ids },
                Endpoint::ConnServer => unreachable!(),
            }
        }
        Endpoint::ConnServer => {
            match validate_conn_server(&input.fields, Some(caller.name.clone())).await? {
                Ok(req) => req,
                Err(answer) => return Ok(answer),
            }
        }
    };

    let replay = key.zip(fingerprint).map(|(k, fp)| Replay {
        key: k.to_owned(),
        fingerprint: fp,
    });
    let answer = credential_admission::send(&credential_admission::Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::Fleet { input: worker_req },
    })
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "fleet.gateway_unavailable",
            "The private Gateway worker is unavailable.",
            json!({}),
        )
    });
    Ok(answer)
}

async fn validate_release_nodes(
    fields: &Value,
) -> laravel::Result<Result<Option<Vec<i64>>, Answer>> {
    let Some(map) = fields.as_object() else {
        return Ok(Ok(None));
    };
    let Some(raw) = map.get("node_ids") else {
        return Ok(Ok(None));
    };
    let mut errors: Map<String, Value> = Map::new();
    let Some(items) = raw.as_array() else {
        errors.insert(
            "node_ids".into(),
            json!(["The node ids field must be an array."]),
        );
        return Ok(Err(validation_failed(errors)));
    };
    if items.is_empty() {
        errors.insert(
            "node_ids".into(),
            json!(["The node ids field must have at least 1 items."]),
        );
        return Ok(Err(validation_failed(errors)));
    }
    if items.len() > 1000 {
        errors.insert(
            "node_ids".into(),
            json!(["The node ids field must not have more than 1000 items."]),
        );
        return Ok(Err(validation_failed(errors)));
    }
    let db = gateway_db()?;
    let mut seen = BTreeSet::new();
    let mut parsed = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(id) = parse_laravel_int(item) else {
            errors.insert(
                format!("node_ids.{idx}"),
                json!([format!("The node_ids.{idx} field must be an integer.")]),
            );
            continue;
        };
        if !seen.insert(id) {
            errors.insert(
                format!("node_ids.{idx}"),
                json!([format!("The node_ids.{idx} field has a duplicate value.")]),
            );
            continue;
        }
        let exists = db
            .query("select 1 from nodes where id = ?")
            .bind(id)
            .scalar::<i64>()
            .await?
            .is_some();
        if !exists {
            errors.insert(
                format!("node_ids.{idx}"),
                json!([format!("The selected node_ids.{idx} is invalid.")]),
            );
            continue;
        }
        parsed.push(id);
    }
    if !errors.is_empty() {
        return Ok(Err(validation_failed(errors)));
    }
    Ok(Ok(Some(parsed)))
}

async fn validate_conn_server(
    fields: &Value,
    caller_name: Option<String>,
) -> laravel::Result<Result<WorkerRequest, Answer>> {
    let empty = Map::new();
    let map = fields.as_object().unwrap_or(&empty);
    let mut errors: Map<String, Value> = Map::new();

    let dry_run = match map.get("dry_run") {
        None | Some(Value::Null) => {
            errors.insert("dry_run".into(), json!(["The dry run field is required."]));
            false
        }
        Some(v) => match parse_laravel_bool(v) {
            Some(b) => b,
            None => {
                errors.insert(
                    "dry_run".into(),
                    json!(["The dry run field must be true or false."]),
                );
                false
            }
        },
    };

    let scope = match map.get("scope") {
        None | Some(Value::Null) => {
            errors.insert("scope".into(), json!(["The scope field is required."]));
            String::new()
        }
        Some(Value::String(s)) if matches!(s.as_str(), "canary" | "fleet" | "nodes") => s.clone(),
        _ => {
            errors.insert("scope".into(), json!(["The selected scope is invalid."]));
            String::new()
        }
    };

    let withdraw = match map.get("withdraw") {
        None => false,
        Some(v) => match parse_laravel_bool(v) {
            Some(b) => b,
            None => {
                errors.insert(
                    "withdraw".into(),
                    json!(["The withdraw field must be true or false."]),
                );
                false
            }
        },
    };

    let version = match map.get("version") {
        None => None,
        Some(Value::String(s)) if s.len() <= 40 && valid_semver(s) => Some(s.clone()),
        _ => {
            errors.insert(
                "version".into(),
                json!(["The version field format is invalid."]),
            );
            None
        }
    };

    let mut node_ids = None;
    let has_node_ids = map.contains_key("node_ids") && !map["node_ids"].is_null();
    if scope != "nodes" {
        if map.contains_key("node_ids") {
            errors.insert(
                "node_ids".into(),
                json!(["The node ids field is prohibited unless scope is in nodes."]),
            );
        }
    } else if !has_node_ids {
        errors.insert(
            "node_ids".into(),
            json!(["The node ids field is required when scope is nodes."]),
        );
    } else if let Some(items) = map["node_ids"].as_array() {
        if items.is_empty() || items.len() > 4 {
            errors.insert(
                "node_ids".into(),
                json!(["The node ids field must have between 1 and 4 items."]),
            );
        } else {
            let db = gateway_db()?;
            let mut seen = BTreeSet::new();
            let mut parsed = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let Some(id) = parse_laravel_int(item) else {
                    errors.insert(
                        format!("node_ids.{idx}"),
                        json!([format!("The node_ids.{idx} field must be an integer.")]),
                    );
                    continue;
                };
                if !seen.insert(id) {
                    errors.insert(
                        format!("node_ids.{idx}"),
                        json!([format!("The node_ids.{idx} field has a duplicate value.")]),
                    );
                    continue;
                }
                let exists = db
                    .query("select 1 from conn_server_nodes where node_id = ?")
                    .bind(id)
                    .scalar::<i64>()
                    .await?
                    .is_some();
                if !exists {
                    errors.insert(
                        format!("node_ids.{idx}"),
                        json!([format!("The selected node_ids.{idx} is invalid.")]),
                    );
                    continue;
                }
                parsed.push(id);
            }
            node_ids = Some(parsed);
        }
    } else {
        errors.insert(
            "node_ids".into(),
            json!(["The node ids field must be an array."]),
        );
    }

    let canary_operation_id = match map.get("canary_operation_id") {
        None | Some(Value::Null) => None,
        Some(v) => {
            if scope != "fleet" {
                errors.insert(
                    "canary_operation_id".into(),
                    json!([
                        "The canary operation id field is prohibited unless scope is in fleet."
                    ]),
                );
                None
            } else {
                match parse_laravel_int(v).filter(|&id| id >= 1) {
                    Some(id) => Some(id),
                    None => {
                        errors.insert(
                            "canary_operation_id".into(),
                            json!(["The canary operation id field must be an integer."]),
                        );
                        None
                    }
                }
            }
        }
    };

    let retry_operation_id = match map.get("retry_operation_id") {
        None | Some(Value::Null) => None,
        Some(v) => {
            if scope == "nodes" {
                errors.insert(
                    "retry_operation_id".into(),
                    json!(["The retry operation id field is prohibited when scope is nodes."]),
                );
                None
            } else {
                match parse_laravel_int(v).filter(|&id| id >= 1) {
                    Some(id) => Some(id),
                    None => {
                        errors.insert(
                            "retry_operation_id".into(),
                            json!(["The retry operation id field must be an integer."]),
                        );
                        None
                    }
                }
            }
        }
    };

    if !errors.is_empty() {
        return Ok(Err(validation_failed(errors)));
    }
    Ok(Ok(WorkerRequest::ConnServer {
        dry_run,
        scope,
        node_ids,
        caller_name,
        version,
        withdraw,
        canary_operation_id,
        retry_operation_id,
    }))
}

fn parse_laravel_int(v: &Value) -> Option<i64> {
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(s) = v.as_str() {
        return s.parse::<i64>().ok();
    }
    None
}

fn parse_laravel_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) if n.as_i64() == Some(1) => Some(true),
        Value::Number(n) if n.as_i64() == Some(0) => Some(false),
        Value::String(s) if s == "1" => Some(true),
        Value::String(s) if s == "0" => Some(false),
        _ => None,
    }
}

fn valid_semver(s: &str) -> bool {
    let mut parts = s.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(a), Some(b), Some(c), None) => [a, b, c]
            .into_iter()
            .all(|p| !p.is_empty() && p.bytes().all(|byte| byte.is_ascii_digit())),
        _ => false,
    }
}

fn validation_failed(details: Map<String, Value>) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        Value::Object(details),
    )
}
