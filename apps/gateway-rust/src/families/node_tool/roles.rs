use std::net::SocketAddr;

use laravel::axum::body::Bytes;
use laravel::axum::extract::{ConnectInfo, Extension, Path};
use laravel::axum::http::{HeaderMap, Method, StatusCode, Uri};
use laravel::axum::response::Response;
use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::role_worker::{self, AnalyticsInput};
use crate::activity_http::{
    Answer, NodeRow, active_peer, error, gateway_access, gateway_db, gateway_response, request_id,
    target_access,
};
use crate::credential_admission::{self, Operation, Replay, Request};
use crate::firewall::{now, operation_data};
use crate::firewall_ingress::PhpIngress;
use crate::public_http::{
    CommandAudit, idempotency_key, operation_fingerprint, operation_replay, strict_body,
};

const VALID_ROLES: &[&str] = &[
    "gateway",
    "vpn",
    "router",
    "ingress",
    "app-dev",
    "app-prod",
    "metrics",
    "database",
    "websocket",
    "analytics",
    "ci-runner",
    "swamp",
    "agent",
];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    role: String,
    #[serde(default)]
    converge_existing: bool,
    #[serde(default)]
    full: Option<bool>,
    #[serde(default)]
    clients: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Remove {
    #[serde(default)]
    force: bool,
    #[serde(default)]
    purge_data: bool,
    #[serde(default)]
    offline: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Add,
    Converge,
    Remove,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Add => "node.role_add",
            Self::Converge => "node.role_converge",
            Self::Remove => "node.role_remove",
        }
    }

    fn from_request(removing: bool, input: &Value) -> Self {
        if removing {
            Self::Remove
        } else if input["converge_existing"] == true {
            Self::Converge
        } else {
            Self::Add
        }
    }
}

enum Change {
    Add(Option<Vec<String>>),
    Converge(Vec<String>),
    Remove { purge_data: bool },
}

#[derive(laravel::db::FromRow)]
struct Assignment {
    id: i64,
    status: String,
    claim_busy: i64,
}

pub(super) async fn dispatch_add(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ingress: Option<Extension<PhpIngress>>,
    Path(node): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(Extension(ingress)) = ingress {
        let Ok(node_id) = node.parse::<i64>() else {
            let id = request_id(&headers);
            return crate::activity_http::respond(StatusCode::NOT_FOUND, &id, not_found().1);
        };
        return handle(peer, ingress, node_id, None, headers, body).await;
    }
    public_add_inner(peer, node, uri, headers, body).await
}

pub(super) async fn dispatch_remove(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ingress: Option<Extension<PhpIngress>>,
    Path((node, role)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(Extension(ingress)) = ingress {
        let Ok(node_id) = node.parse::<i64>() else {
            let id = request_id(&headers);
            return crate::activity_http::respond(StatusCode::NOT_FOUND, &id, not_found().1);
        };
        return handle(peer, ingress, node_id, Some(&role), headers, body).await;
    }
    public_remove_inner(peer, node, role, uri, headers, body).await
}

pub(super) async fn public_add(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    public_add_inner(peer, node, uri, headers, body).await
}

pub(super) async fn public_remove(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((node, role)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    public_remove_inner(peer, node, role, uri, headers, body).await
}

pub(super) async fn public_relocate(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((node, role)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let command = "node:role:relocate";
    let req_id = request_id(&headers);
    let response_id = req_id.clone();
    let task = laravel::task::spawn(async move {
        if let Err(answer) = crate::public_http::parse_body(&headers, &body) {
            return Ok(CommandAudit::refuse_unparsed(
                command,
                &req_id,
                peer,
                &Method::POST,
                &uri,
                answer,
            )
            .await);
        }
        let activity_fields = relocate_activity_input(&body, &role);
        let audit = CommandAudit::start_for(
            command,
            &req_id,
            peer,
            &Method::POST,
            &uri,
            &activity_fields,
        )
        .await?;
        let mut target = None;
        let result = run_public_relocate(peer, &node, &role, &headers, &body, &req_id, &mut target)
            .await
            .unwrap_or_else(|err| {
                tracing::error!(%err, command, "Node role relocation failed");
                internal_error()
            });
        if let Err(err) = audit.finish(target, result.0.as_u16(), &result.1).await {
            tracing::error!(%err, command, "Node role Activity completion failed");
        }
        Ok::<_, laravel::Error>(crate::activity_http::respond(result.0, &req_id, result.1))
    });
    finish_task(command, &response_id, task.await)
}

async fn public_add_inner(
    peer: SocketAddr,
    node: String,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let command = "node:role:add";
    let req_id = request_id(&headers);
    let response_id = req_id.clone();
    let task = laravel::task::spawn(async move {
        if let Err(answer) = crate::public_http::parse_body(&headers, &body) {
            return Ok(CommandAudit::refuse_unparsed(
                command,
                &req_id,
                peer,
                &Method::POST,
                &uri,
                answer,
            )
            .await);
        }
        let activity_fields = add_activity_input(&body);
        let audit = CommandAudit::start_for(
            command,
            &req_id,
            peer,
            &Method::POST,
            &uri,
            &activity_fields,
        )
        .await?;
        let mut target = None;
        let result = run_public_add(peer, &node, &headers, &body, &req_id, &mut target)
            .await
            .unwrap_or_else(|err| {
                tracing::error!(%err, command, "Node role admission failed");
                internal_error()
            });
        if let Err(err) = audit.finish(target, result.0.as_u16(), &result.1).await {
            tracing::error!(%err, command, "Node role Activity completion failed");
        }
        Ok::<_, laravel::Error>(crate::activity_http::respond(result.0, &req_id, result.1))
    });
    finish_task(command, &response_id, task.await)
}

async fn public_remove_inner(
    peer: SocketAddr,
    node: String,
    role: String,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let command = "node:role:remove";
    let req_id = request_id(&headers);
    let response_id = req_id.clone();
    let task = laravel::task::spawn(async move {
        if let Err(answer) = crate::public_http::parse_body(&headers, &body) {
            return Ok(CommandAudit::refuse_unparsed(
                command,
                &req_id,
                peer,
                &Method::DELETE,
                &uri,
                answer,
            )
            .await);
        }
        let activity_fields = remove_activity_input(&body, &role);
        let audit = CommandAudit::start_for(
            command,
            &req_id,
            peer,
            &Method::DELETE,
            &uri,
            &activity_fields,
        )
        .await?;
        let mut target = None;
        let result = run_public_remove(peer, &node, &role, &headers, &body, &req_id, &mut target)
            .await
            .unwrap_or_else(|err| {
                tracing::error!(%err, command, "Node role removal failed");
                internal_error()
            });
        if let Err(err) = audit.finish(target, result.0.as_u16(), &result.1).await {
            tracing::error!(%err, command, "Node role Activity completion failed");
        }
        Ok::<_, laravel::Error>(crate::activity_http::respond(result.0, &req_id, result.1))
    });
    finish_task(command, &response_id, task.await)
}

async fn run_public_add(
    peer: SocketAddr,
    node_selector: &str,
    headers: &HeaderMap,
    body: &[u8],
    req_id: &str,
    activity_target: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(denied) => return Ok(denied),
    };
    let Some(node_id) = parse_positive_id(node_selector) else {
        return Ok(not_found());
    };
    let Some(target) = find_node(node_id).await? else {
        return Ok(not_found());
    };
    *activity_target = Some(target.id);
    if let Some(denied) = target_access(&caller, target.id, &target.name).await? {
        return Ok(denied);
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint =
        key.map(|_| operation_fingerprint(None, &format!(r#"{{"node":{node_id}}}"#), body));
    let raw_value = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    let kind_name = if raw_value["converge_existing"] == true {
        "node.role_converge"
    } else {
        "node.role_add"
    };
    if let Some((key, fp)) = key.zip(fingerprint.as_deref()) {
        let mut tx = gateway_db()?.begin().await?;
        match operation_replay(&mut tx, kind_name, key, fp).await? {
            Ok(Some(id)) => return public_accepted(&mut tx, id, req_id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
        tx.commit().await?;
    }

    let parsed = match validate_public_add(body) {
        Ok(parsed) => parsed,
        Err(answer) => return Ok(answer),
    };
    if matches!(parsed.role.as_str(), "vpn" | "router") {
        return Ok(validation(
            &format!("Role [{}] is protected from generic mutation.", parsed.role),
            json!({"field": "role", "role": parsed.role}),
        ));
    }

    if parsed.role == "agent" {
        let (status, mut payload, code) =
            admit(fingerprint, node_id, None, headers, body, req_id).await?;
        if status == StatusCode::ACCEPTED {
            payload["meta"] = json!({"request_id": req_id});
        }
        return Ok((status, payload, code));
    }

    let replay = key.zip(fingerprint).map(|(key, fingerprint)| Replay {
        key: key.to_owned(),
        fingerprint,
    });
    Ok(credential_admission::send(&Request {
        request_id: req_id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::NodeRole {
            input: role_worker::Request::Add {
                node_id,
                role: parsed.role,
                converge: parsed.converge_existing,
                full: parsed.full,
                analytics: parsed.analytics,
            },
        },
    })
    .await
    .unwrap_or_else(worker_unavailable))
}

async fn run_public_remove(
    peer: SocketAddr,
    node_selector: &str,
    role: &str,
    headers: &HeaderMap,
    body: &[u8],
    req_id: &str,
    activity_target: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(denied) => return Ok(denied),
    };
    let Some(node_id) = parse_positive_id(node_selector) else {
        return Ok(not_found());
    };
    let Some(target) = find_node(node_id).await? else {
        return Ok(not_found());
    };
    *activity_target = Some(target.id);
    let access_denied = if role == "metrics" {
        gateway_access(&caller).await?
    } else {
        target_access(&caller, target.id, &target.name).await?
    };
    if let Some(denied) = access_denied {
        return Ok(denied);
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let parameters = format!(
        r#"{{"node":{node_id},"role":{}}}"#,
        crate::php_json::encode(&json!(role))
    );
    let fingerprint = key.map(|_| operation_fingerprint(None, &parameters, body));
    if let Some((key, fp)) = key.zip(fingerprint.as_deref()) {
        let mut tx = gateway_db()?.begin().await?;
        match operation_replay(&mut tx, "node.role_remove", key, fp).await? {
            Ok(Some(id)) => return public_accepted(&mut tx, id, req_id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
        tx.commit().await?;
    }

    let parsed = match validate_public_remove(role, body) {
        Ok(parsed) => parsed,
        Err(answer) => return Ok(answer),
    };
    if role == "vpn" {
        return Ok(validation(
            "Role [vpn] is protected from generic mutation.",
            json!({"field": "role", "role": "vpn"}),
        ));
    }
    if !parsed.force {
        return Ok(validation(
            "Use --force to remove this node role.",
            json!({"field": "force", "reason": "destructive_consent_required", "role": role}),
        ));
    }

    if role == "agent" {
        let (status, mut payload, code) =
            admit(fingerprint, node_id, Some("agent"), headers, body, req_id).await?;
        if status == StatusCode::ACCEPTED {
            payload["meta"] = json!({"request_id": req_id});
        }
        return Ok((status, payload, code));
    }

    let replay = key.zip(fingerprint).map(|(key, fingerprint)| Replay {
        key: key.to_owned(),
        fingerprint,
    });
    Ok(credential_admission::send(&Request {
        request_id: req_id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::NodeRole {
            input: role_worker::Request::Remove {
                node_id,
                role: role.to_owned(),
                force: parsed.force,
                purge_data: parsed.purge_data,
                offline: parsed.offline,
            },
        },
    })
    .await
    .unwrap_or_else(worker_unavailable))
}

async fn run_public_relocate(
    peer: SocketAddr,
    node_selector: &str,
    role: &str,
    headers: &HeaderMap,
    body: &[u8],
    req_id: &str,
    activity_target: &mut Option<i64>,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(denied) => return Ok(denied),
    };
    let Some(node_id) = parse_positive_id(node_selector) else {
        return Ok(not_found());
    };
    let Some(target) = find_node(node_id).await? else {
        return Ok(not_found());
    };
    *activity_target = Some(target.id);
    if let Some(denied) = gateway_access(&caller).await? {
        return Ok(denied);
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let parameters = format!(
        r#"{{"node":{node_id},"role":{}}}"#,
        crate::php_json::encode(&json!(role))
    );
    let fingerprint = key.map(|_| operation_fingerprint(None, &parameters, body));
    if let Some((key, fp)) = key.zip(fingerprint.as_deref()) {
        let mut tx = gateway_db()?.begin().await?;
        match operation_replay(&mut tx, "node.role_relocate", key, fp).await? {
            Ok(Some(id)) => return public_accepted(&mut tx, id, req_id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
        tx.commit().await?;
    }

    let parsed = match validate_public_relocate(role, body).await? {
        Ok(parsed) => parsed,
        Err(answer) => return Ok(answer),
    };

    let replay = key.zip(fingerprint).map(|(key, fingerprint)| Replay {
        key: key.to_owned(),
        fingerprint,
    });
    Ok(credential_admission::send(&Request {
        request_id: req_id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::NodeRole {
            input: role_worker::Request::Relocate {
                node_id,
                role: role.to_owned(),
                force: parsed.force,
                from: parsed.from,
            },
        },
    })
    .await
    .unwrap_or_else(worker_unavailable))
}

struct ParsedAdd {
    role: String,
    converge_existing: bool,
    full: bool,
    analytics: Option<AnalyticsInput>,
}

fn validate_public_add(body: &[u8]) -> Result<ParsedAdd, Answer> {
    let fields = strict_body(
        body,
        &[
            "role",
            "converge_existing",
            "full",
            "postgres_process_id",
            "clickhouse_process_id",
            "clients",
        ],
        false,
    )?;
    let mut errors = Map::new();
    let role_str = match fields.get("role") {
        None | Some(Value::Null) => {
            errors.insert("role".into(), json!(["The role field is required."]));
            None
        }
        Some(Value::String(value)) if value.trim().is_empty() => {
            errors.insert("role".into(), json!(["The role field is required."]));
            None
        }
        Some(Value::String(value)) if VALID_ROLES.contains(&value.as_str()) => Some(value.as_str()),
        Some(Value::String(_)) => {
            errors.insert("role".into(), json!(["The selected role is invalid."]));
            None
        }
        Some(_) => {
            errors.insert(
                "role".into(),
                json!([
                    "The role field must be a string.",
                    "The selected role is invalid."
                ]),
            );
            None
        }
    };

    let mut converge_existing = false;
    if let Some(value) = fields.get("converge_existing") {
        match value.as_bool() {
            Some(flag) => converge_existing = flag,
            None => {
                errors.insert(
                    "converge_existing".into(),
                    json!(["The converge_existing field must be true or false."]),
                );
            }
        }
    }

    let mut full = false;
    if let Some(value) = fields.get("full") {
        let mut field_errors = Vec::new();
        if !converge_existing {
            field_errors.push("The full field is prohibited unless converge existing is in true.");
        }
        match value.as_bool() {
            Some(flag) => full = flag,
            None => field_errors.push("The full field must be true or false."),
        }
        if !field_errors.is_empty() {
            errors.insert("full".into(), json!(field_errors));
        }
    }

    let is_analytics = role_str == Some("analytics");
    let mut pg_id = None;
    let mut ch_id = None;
    for (name, slot) in [
        ("postgres_process_id", &mut pg_id),
        ("clickhouse_process_id", &mut ch_id),
    ] {
        match fields.get(name) {
            None => {
                if is_analytics {
                    errors.insert(
                        name.into(),
                        json!([format!(
                            "The {} field is required when role is analytics.",
                            name.replace('_', " ")
                        )]),
                    );
                }
            }
            Some(value) => {
                let mut field_errors = Vec::new();
                if !is_analytics {
                    field_errors.push(format!(
                        "The {} field is prohibited unless role is in analytics.",
                        name.replace('_', " ")
                    ));
                }
                match value.as_i64().filter(|v| *v >= 1) {
                    Some(v) => *slot = Some(v),
                    None => {
                        field_errors.push(format!("The {name} field must be a positive integer."))
                    }
                }
                if !field_errors.is_empty() {
                    errors.insert(name.into(), json!(field_errors));
                }
            }
        }
    }

    if let Some(value) = fields.get("clients") {
        let mut field_errors: Vec<&str> = Vec::new();
        if role_str != Some("agent") {
            field_errors.push("The clients field is prohibited unless role is in agent.");
        }
        match value.as_array() {
            None => field_errors.push("The clients field must be an array."),
            Some(items) => {
                if items.len() > 4 {
                    field_errors.push("The clients field must not have more than 4 items.");
                }
                let mut seen = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    let key = format!("clients.{index}");
                    match item.as_str() {
                        None => {
                            errors.insert(key, json!(["The clients item must be a string."]));
                        }
                        Some(client) => {
                            if !matches!(client, "claude" | "codex" | "antigravity" | "grok") {
                                errors
                                    .insert(key, json!(["The selected clients item is invalid."]));
                            } else if seen.contains(&client) {
                                errors.insert(
                                    key,
                                    json!(["The clients field has a duplicate value."]),
                                );
                            } else {
                                seen.push(client);
                            }
                        }
                    }
                }
            }
        }
        if !field_errors.is_empty() {
            errors.insert("clients".into(), json!(field_errors));
        }
    }

    if !errors.is_empty() {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }

    Ok(ParsedAdd {
        role: role_str.unwrap_or_default().to_owned(),
        converge_existing,
        full,
        analytics: pg_id
            .zip(ch_id)
            .map(
                |(postgres_process_id, clickhouse_process_id)| AnalyticsInput {
                    postgres_process_id,
                    clickhouse_process_id,
                },
            ),
    })
}

struct ParsedRemove {
    force: bool,
    purge_data: bool,
    offline: bool,
}

fn validate_public_remove(role: &str, body: &[u8]) -> Result<ParsedRemove, Answer> {
    let fields = strict_body(body, &["force", "purge_data", "offline"], false)?;
    let mut errors = Map::new();
    if !VALID_ROLES.contains(&role) {
        errors.insert("role".into(), json!(["The selected role is invalid."]));
    }
    let mut force = false;
    let mut purge_data = false;
    let mut offline = false;
    for (name, slot) in [
        ("force", &mut force),
        ("purge_data", &mut purge_data),
        ("offline", &mut offline),
    ] {
        if let Some(value) = fields.get(name) {
            match value.as_bool() {
                Some(flag) => *slot = flag,
                None => {
                    errors.insert(
                        name.into(),
                        json!([format!("The {name} field must be true or false.")]),
                    );
                }
            }
        }
    }
    let mut force_after = Vec::new();
    if purge_data && !force {
        force_after.push("The force field must be true when purge data is requested.");
    }
    if offline && !force {
        force_after.push("The force field must be true when offline removal is requested.");
    }
    if !force_after.is_empty() {
        errors
            .entry("force")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .unwrap()
            .extend(force_after.into_iter().map(Value::from));
    }
    if !errors.is_empty() {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        ));
    }
    Ok(ParsedRemove {
        force,
        purge_data,
        offline,
    })
}

struct ParsedRelocate {
    force: bool,
    from: Option<i64>,
}

async fn validate_public_relocate(
    role: &str,
    body: &[u8],
) -> laravel::Result<Result<ParsedRelocate, Answer>> {
    let fields = match strict_body(body, &["force", "from"], false) {
        Ok(fields) => fields,
        Err(answer) => return Ok(Err(answer)),
    };
    let mut errors = Map::new();
    if !VALID_ROLES.contains(&role) {
        errors.insert("role".into(), json!(["The selected role is invalid."]));
    }
    let mut force = false;
    if let Some(value) = fields.get("force") {
        match value.as_bool() {
            Some(flag) => force = flag,
            None => {
                errors.insert(
                    "force".into(),
                    json!(["The force field must be true or false."]),
                );
            }
        }
    }
    let mut from = None;
    if let Some(value) = fields.get("from") {
        match value.as_i64() {
            None => {
                errors.insert("from".into(), json!(["The from field must be an integer."]));
            }
            Some(id) if id < 1 => {
                errors.insert("from".into(), json!(["The from field must be at least 1."]));
            }
            Some(id) => {
                let exists = gateway_db()?
                    .query("select id from nodes where id = ?")
                    .bind(id)
                    .scalar::<i64>()
                    .await?
                    .is_some();
                if exists {
                    from = Some(id);
                } else {
                    errors.insert("from".into(), json!(["The selected from is invalid."]));
                }
            }
        }
    }
    if !errors.is_empty() {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            Value::Object(errors),
        )));
    }
    Ok(Ok(ParsedRelocate { force, from }))
}

fn add_activity_input(body: &[u8]) -> Value {
    let Ok(fields) = strict_body(
        body,
        &[
            "role",
            "converge_existing",
            "postgres_process_id",
            "clickhouse_process_id",
            "clients",
        ],
        false,
    ) else {
        return json!([]);
    };
    let valid = fields
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|role| VALID_ROLES.contains(&role))
        && fields
            .get("converge_existing")
            .is_none_or(Value::is_boolean)
        && fields
            .get("postgres_process_id")
            .is_none_or(|v| v.as_i64().is_some())
        && fields
            .get("clickhouse_process_id")
            .is_none_or(|v| v.as_i64().is_some())
        && fields.get("clients").is_none_or(Value::is_array);
    if valid {
        Value::Object(fields)
    } else {
        json!([])
    }
}

fn remove_activity_input(body: &[u8], role: &str) -> Value {
    let Ok(mut fields) = strict_body(body, &["force", "purge_data", "offline"], false) else {
        return json!([]);
    };
    fields.insert("role".into(), json!(role));
    let valid = VALID_ROLES.contains(&role)
        && fields.get("force").is_none_or(Value::is_boolean)
        && fields.get("purge_data").is_none_or(Value::is_boolean)
        && fields.get("offline").is_none_or(Value::is_boolean);
    if valid {
        Value::Object(fields)
    } else {
        json!([])
    }
}

fn relocate_activity_input(body: &[u8], role: &str) -> Value {
    let Ok(mut fields) = strict_body(body, &["force", "from"], false) else {
        return json!([]);
    };
    fields.insert("role".into(), json!(role));
    let valid = VALID_ROLES.contains(&role)
        && fields.get("force").is_none_or(Value::is_boolean)
        && fields
            .get("from")
            .is_none_or(|v| v.as_i64().is_some_and(|id| id >= 1));
    if valid {
        Value::Object(fields)
    } else {
        json!([])
    }
}

fn parse_positive_id(selector: &str) -> Option<i64> {
    (!selector.is_empty() && selector.bytes().all(|b| b.is_ascii_digit()))
        .then(|| selector.parse::<i64>().ok())
        .flatten()
        .filter(|id| *id >= 1)
}

async fn find_node(id: i64) -> laravel::Result<Option<NodeRow>> {
    gateway_db()?
        .query("select id, name from nodes where id = ?")
        .bind(id)
        .select_one_as::<NodeRow>()
        .await
}

async fn public_accepted(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    req_id: &str,
) -> laravel::Result<Answer> {
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": operation_data(tx, id, true).await?, "meta": {"request_id": req_id}}),
        None,
    ))
}

fn finish_task(
    command: &str,
    response_id: &str,
    joined: Result<laravel::Result<Response>, tokio::task::JoinError>,
) -> Response {
    match joined {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => gateway_response(command, response_id, Err(err)),
        Err(err) => {
            tracing::error!(%err, command, "Node role request task failed");
            gateway_response(
                command,
                response_id,
                Err(crate::engine::fail("Node role request task failed")),
            )
        }
    }
}

fn internal_error() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!({}),
    )
}

fn worker_unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "node_roles.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

async fn handle(
    peer: SocketAddr,
    ingress: PhpIngress,
    node: i64,
    role: Option<&str>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let response = match authorize(peer, node).await {
        Ok(None) => {
            admit(
                ingress.fingerprint,
                node,
                role,
                &headers,
                &body,
                &request_id,
            )
            .await
        }
        Ok(Some(denied)) => Ok(denied),
        Err(error) => Err(error),
    };
    gateway_response("node role", &request_id, response)
}

async fn authorize(peer: SocketAddr, node: i64) -> laravel::Result<Option<Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(denied) => return Ok(Some(denied)),
    };
    let target = find_node(node).await?;
    match target {
        Some(target) => target_access(&caller, target.id, &target.name).await,
        None => Ok(Some(not_found())),
    }
}

async fn admit(
    fingerprint: Option<String>,
    node: i64,
    role: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> laravel::Result<Answer> {
    if role.is_some_and(|role| role != "agent") {
        return Ok(unavailable("Only the record-only agent role is available."));
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let input = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
    let kind = Kind::from_request(role.is_some(), &input);

    let mut tx = gateway_db()?.begin().await?;
    // Claim the SQLite writer before reading the replay key, Node hold or assignment generation.
    tx.query("update operations set sequence = sequence where 0")
        .statement()
        .await?;
    let answer = settle(&mut tx, kind, node, key, fingerprint, request_id, body).await?;
    tx.commit().await?;
    Ok(answer)
}

async fn settle(
    tx: &mut AnyTransaction<'_>,
    kind: Kind,
    node: i64,
    key: Option<&str>,
    fingerprint: Option<String>,
    request_id: &str,
    body: &[u8],
) -> laravel::Result<Answer> {
    if let Some((key, fingerprint)) = key.zip(fingerprint.as_deref()) {
        match operation_replay(tx, kind.name(), key, fingerprint).await? {
            Ok(Some(id)) => return accepted(tx, id).await,
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }
    let change = match validate(kind, body) {
        Ok(change) => change,
        Err(answer) => return Ok(answer),
    };
    let status = tx
        .query("select status from nodes where id = ?")
        .bind(node)
        .scalar::<String>()
        .await?;
    match status.as_deref() {
        None => return Ok(not_found()),
        Some("active") => {}
        _ if kind == Kind::Remove => {
            return Ok(validation(
                "Roles can be changed only on an active node.",
                json!({}),
            ));
        }
        _ => return Ok(unavailable("Roles can be changed only on an active node.")),
    }
    let assignment = tx.query("select id, status, cast(coalesce(datetime(updated_at) > datetime('now', '-660 seconds'), 0) as integer) as claim_busy
        from node_roles where node_id = ? and role = 'agent'")
        .bind(node).select_one_as::<Assignment>().await?;
    let role_details = json!({"field": "role", "role": "agent"});
    match (&change, &assignment) {
        (Change::Add(_), Some(_)) => {
            return Ok(validation(
                "Role [agent] is already assigned; explicit convergence is required.",
                role_details,
            ));
        }
        (Change::Converge(_), None) => {
            return Ok(validation(
                "Role [agent] is not assigned; add it before convergence.",
                role_details,
            ));
        }
        (Change::Converge(_), Some(row)) if row.status != "active" => {
            return Ok(validation(
                &format!("Role [agent] cannot converge from status [{}].", row.status),
                role_details,
            ));
        }
        (Change::Remove { .. }, None) => return Ok(not_found()),
        (Change::Remove { .. }, Some(row))
            if matches!(row.status.as_str(), "provisioning" | "removing")
                && row.claim_busy == 1 =>
        {
            return Ok(error(
                StatusCode::CONFLICT,
                "node_role.claim_busy",
                &format!(
                    "Role [agent] is {}; remove it once that work ends or its claim is stale.",
                    row.status
                ),
                json!({"role": "agent", "reason": "claim_active", "status": row.status}),
            ));
        }
        _ => {}
    }
    let hold = format!("node:{node}");
    if tx
        .query("select id from operations where lock_key = ?")
        .bind(&hold)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation owns this target.",
            json!({}),
        ));
    }
    let input = match &change {
        Change::Add(_) => json!({"node_id": node, "role": "agent", "converge": false}),
        Change::Converge(clients) => {
            json!({"node_id": node, "role": "agent", "converge": true, "clients": clients})
        }
        Change::Remove { purge_data } => {
            json!({"node_id": node, "role": "agent", "purge_data": purge_data, "offline": false})
        }
    };
    let at = now();
    let id = tx.query("insert into operations (operation_version, child_versions, kind, target_type, target_id, node_id, lock_key, input, state,
        status, sequence, attempts, triggered_by, request_id, idempotency_key, idempotency_fingerprint, created_at, updated_at)
        values (1, '[]', ?, 'node', ?, ?, ?, ?, '{\"owner\":\"rust\"}', 'queued', 1, 0, 'operator', ?, ?, ?, ?, ?) returning id")
        .bind(kind.name()).bind(node).bind(node).bind(hold).bind(input.to_string())
        .bind(request_id).bind(key).bind(fingerprint).bind(&at).bind(&at)
        .insert_returning_id().await?.ok_or_else(missing_write)?;
    crate::firewall_notices::operation(tx, id, true, true).await?;
    tx.query("update nodes set converge_digests = null, converge_digests_full = 0, updated_at = ? where id = ?")
        .bind(&at).bind(node).statement().await?;
    let result = apply(tx, change, node, assignment, &at).await?;
    tx.query(
        "update operations set status = 'succeeded', sequence = 2, result = ?, lock_key = null,
        started_at = ?, finished_at = ?, updated_at = ? where id = ?",
    )
    .bind(result.to_string())
    .bind(&at)
    .bind(&at)
    .bind(&at)
    .bind(id)
    .statement()
    .await?;
    crate::firewall_notices::operation(tx, id, false, true).await?;
    if kind != Kind::Converge {
        let snapshot = tx.query("select json_object('id', nodes.id, 'primary_agent', primary_agent,
                'assignments', json((select json_group_array(json_object(
                    'id', id, 'role', role, 'status', status, 'failed_step', failed_step, 'error_code', error_code))
                    from node_roles where node_id = nodes.id)))
            from nodes where id = ?")
            .bind(node).scalar::<String>().await?.ok_or_else(missing_write)?;
        if crate::broadcast_stage::enabled() {
            tx.query("insert into rust_broadcast_outbox (event, channel, snapshot) values ('node.updated', 'orbit', ?)")
                .bind(snapshot).statement().await?;
        } else {
            tx.query("insert into rust_firewall_notices (type, fleet, notice) values ('node.updated', 1, ?)")
                .bind(snapshot).statement().await?;
        }
    }
    accepted(tx, id).await
}

async fn apply(
    tx: &mut AnyTransaction<'_>,
    change: Change,
    node: i64,
    assignment: Option<Assignment>,
    at: &str,
) -> laravel::Result<Value> {
    match change {
        Change::Add(clients) => {
            let assignment = tx.query("insert into node_roles (node_id, role, status, node_untouched, created_at, updated_at)
                values (?, 'agent', 'active', 0, ?, ?) returning id")
                .bind(node).bind(at).bind(at).insert_returning_id().await?.ok_or_else(missing_write)?;
            if let Some(clients) = clients {
                record_clients(tx, node, &clients, at).await?;
            }
            Ok(
                json!({"node_id": node, "role": "agent", "assignment_id": assignment, "role_added": true}),
            )
        }
        Change::Converge(clients) => {
            record_clients(tx, node, &clients, at).await?;
            Ok(json!({"node_id": node, "role": "agent", "clients": clients}))
        }
        Change::Remove { .. } => {
            let assignment = assignment.ok_or_else(missing_write)?.id;
            tx.query("update nodes set primary_agent = 0, updated_at = ? where id = ? and primary_agent = 1")
                .bind(at).bind(node).statement().await?;
            record_clients(tx, node, &[], at).await?;
            tx.query("delete from node_roles where id = ?")
                .bind(assignment)
                .statement()
                .await?;
            Ok(
                json!({"node_id": node, "role": "agent", "assignment_id": assignment, "role_removed": true, "offline": false}),
            )
        }
    }
}

async fn record_clients(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    clients: &[String],
    at: &str,
) -> laravel::Result<()> {
    if clients.is_empty() {
        tx.query("delete from settings where scope_type = 'node' and scope_id = ? and key = 'agent.clients'")
            .bind(node).statement().await?;
    } else {
        tx.query("insert into settings (scope_type, scope_id, key, value, is_secret, created_at, updated_at)
            values ('node', ?, 'agent.clients', ?, 0, ?, ?)
            on conflict (scope_type, scope_id, key) do update set value = excluded.value, is_secret = 0, updated_at = excluded.updated_at")
            .bind(node).bind(json!(clients).to_string()).bind(at).bind(at).statement().await?;
    }
    Ok(())
}

fn validate(kind: Kind, body: &[u8]) -> Result<Change, Answer> {
    if kind == Kind::Remove {
        let input: Remove = serde_json::from_slice(if body.is_empty() { b"{}" } else { body })
            .map_err(|_| invalid_body())?;
        if !input.force {
            return Err(validation(
                "Use --force to remove this node role.",
                json!({"field": "force", "reason": "destructive_consent_required", "role": "agent"}),
            ));
        }
        if input.offline {
            return Err(unavailable(
                "Role removal requires its admitted online Node.",
            ));
        }
        return Ok(Change::Remove {
            purge_data: input.purge_data,
        });
    }
    let input: Add = serde_json::from_slice(body).map_err(|_| invalid_body())?;
    if input.role != "agent" {
        return Err(unavailable("Only the record-only agent role is available."));
    }
    if input.full.is_some() && !input.converge_existing {
        return Err(invalid_body());
    }
    if input.clients.as_ref().is_some_and(|clients| {
        clients.len() > 4
            || clients.iter().enumerate().any(|(index, client)| {
                !matches!(client.as_str(), "claude" | "codex" | "antigravity" | "grok")
                    || clients[..index].contains(client)
            })
    }) {
        return Err(invalid_body());
    }
    match (kind, input.clients) {
        (Kind::Converge, Some(clients)) => Ok(Change::Converge(clients)),
        (Kind::Converge, None) => Err(validation(
            "Role [agent] is only recorded by the Gateway and has no host work to converge.",
            json!({}),
        )),
        (_, clients) => Ok(Change::Add(clients)),
    }
}

async fn accepted(tx: &mut AnyTransaction<'_>, id: i64) -> laravel::Result<Answer> {
    Ok((
        StatusCode::ACCEPTED,
        json!({"data": operation_data(tx, id, true).await?}),
        None,
    ))
}

fn not_found() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}

fn invalid_body() -> Answer {
    validation("The request body is invalid.", json!({}))
}

fn validation(message: &str, details: Value) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        message,
        details,
    )
}

fn unavailable(message: &str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "operation.kind_unavailable",
        message,
        json!({}),
    )
}

fn missing_write() -> laravel::Error {
    laravel::abort_with(500, "Node role write was not confirmed")
}
