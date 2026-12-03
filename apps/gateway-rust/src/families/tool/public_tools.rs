//! Public HTTP pass-through handlers for Tool and APT repository Operations.
use std::{collections::BTreeSet, net::SocketAddr};

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use serde_json::{Map, Value, json};

use super::{repository_policy, worker::Request as WorkerRequest};
use crate::{
    activity_http::{
        Answer, active_peer, error, gateway_db, gateway_response, request_id, respond,
        target_access,
    },
    credential_admission::{self, Operation, Replay},
    engine,
    firewall::operation_data,
    public_http::{
        CommandAudit, PublicInput, idempotency_key, operation_fingerprint, operation_replay,
        strict_body,
    },
};

#[derive(laravel::db::FromRow)]
struct NodeRow {
    id: i64,
    name: String,
}

#[derive(laravel::db::FromRow)]
struct ToolRow {
    id: i64,
    node_id: i64,
    package: String,
    manager: String,
}

struct ToolAuditContext {
    node_id: i64,
    manager: String,
    package: String,
    version_constraint: Option<String>,
    is_install: bool,
}

pub(super) async fn add_apt_repository(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    run_public(
        "tool:apt-repository-add",
        Method::POST,
        peer,
        uri,
        headers,
        bytes,
        move |input, request_id, headers| async move {
            let answer = admit_apt_repository_add(peer, &input, headers, request_id).await?;
            let target = existing_node_id(&input.fields).await?;
            Ok((answer, None, target, None))
        },
    )
    .await
}

pub(super) async fn install_tool(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    run_public(
        "tool:install",
        Method::POST,
        peer,
        uri,
        headers,
        bytes,
        move |input, request_id, headers| async move {
            let (answer, ctx) = admit_install(peer, &input, headers, request_id).await?;
            let (subject, target, projection) =
                resolve_tool_audit(ctx.as_ref(), &answer.1, answer.0, &input.fields).await?;
            Ok((answer, subject, target, projection))
        },
    )
    .await
}

pub(super) async fn update_tool(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    run_public(
        "tool:update",
        Method::POST,
        peer,
        uri,
        headers,
        bytes,
        move |input, request_id, headers| async move {
            let (answer, ctx) =
                admit_tool_mutation(peer, &selector, true, &input, headers, request_id).await?;
            let (subject, target, projection) =
                resolve_tool_audit(ctx.as_ref(), &answer.1, answer.0, &input.fields).await?;
            Ok((answer, subject, target, projection))
        },
    )
    .await
}

pub(super) async fn remove_tool(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    run_public(
        "tool:remove",
        Method::DELETE,
        peer,
        uri,
        headers,
        bytes,
        move |input, request_id, headers| async move {
            let (answer, ctx) =
                admit_tool_mutation(peer, &selector, false, &input, headers, request_id).await?;
            let (subject, target, projection) =
                resolve_tool_audit(ctx.as_ref(), &answer.1, answer.0, &input.fields).await?;
            Ok((answer, subject, target, projection))
        },
    )
    .await
}

pub(super) async fn converge_tools(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    run_public(
        "tool:converge",
        Method::POST,
        peer,
        uri,
        headers,
        bytes,
        move |input, request_id, headers| async move {
            let answer = admit_converge(peer, &selector, &input, headers, request_id).await?;
            let target = existing_node_id(&input.fields).await?;
            Ok((answer, None, target, None))
        },
    )
    .await
}

async fn run_public<F, Fut>(
    command: &'static str,
    method: Method,
    peer: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    handler: F,
) -> Response
where
    F: FnOnce(PublicInput, String, HeaderMap) -> Fut + Send + 'static,
    Fut: std::future::Future<
            Output = laravel::Result<(
                Answer,
                Option<(&'static str, i64)>,
                Option<i64>,
                Option<Value>,
            )>,
        > + Send,
{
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
        let outcome = handler(input, id.clone(), headers).await;
        let ((status, body, _), subject, target, projection) = outcome.unwrap_or_else(|err| {
            tracing::error!(%err, command, "Tool public admission failed");
            (
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "gateway.unhandled",
                    "The gateway could not complete the request.",
                    json!({}),
                ),
                None,
                None,
                None,
            )
        });
        if let Err(err) = audit
            .finish_tool(subject, target, projection, status.as_u16(), &body)
            .await
        {
            tracing::error!(%err, command, "Tool Activity completion failed");
        }
        Ok::<_, laravel::Error>(respond(status, &id, body))
    });
    match task.await {
        Ok(Ok(response)) => response,
        Ok(Err(err)) => gateway_response(command, &response_id, Err(err)),
        Err(err) => {
            tracing::error!(%err, command, "Tool request task failed");
            gateway_response(
                command,
                &response_id,
                Err(engine::fail("Tool request task failed")),
            )
        }
    }
}

async fn admit_apt_repository_add(
    peer: SocketAddr,
    input: &PublicInput,
    headers: HeaderMap,
    request_id: String,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if let Some(node_id) = positive_integer(&input.fields["node_id"]) {
        let Some(node) = find_node(node_id).await? else {
            return Ok(not_found());
        };
        if let Some(answer) = target_access(&caller, node.id, &node.name).await? {
            return Ok(answer);
        }
    }
    let replay = match check_replay(
        &headers,
        "tool.apt_repository_add",
        None,
        "[]",
        &input.bytes,
        &request_id,
    )
    .await?
    {
        ReplayOutcome::Replayed(answer) => return Ok(answer),
        ReplayOutcome::Proceed(replay) => replay,
    };

    let fields = match strict_body(&input.bytes, &["node_id", "name", "definition"], false) {
        Ok(fields) => fields,
        Err(answer) => return Ok(answer),
    };
    let Some(node_id) = strict_positive_int(fields.get("node_id")) else {
        return Ok(validation_error(
            "node_id",
            "The node id field must be a positive integer.",
        ));
    };
    if find_node(node_id).await?.is_none() {
        return Ok(validation_error(
            "node_id",
            "The selected node id is invalid.",
        ));
    }
    let Some(name) = trimmed_required_string(fields.get("name")).filter(|s| valid_repo_name(s))
    else {
        return Ok(validation_error(
            "name",
            "The name field format is invalid.",
        ));
    };
    let Some(def_value) = fields
        .get("definition")
        .filter(|v| repository_policy::valid_definition(v))
    else {
        return Ok(validation_error(
            "definition",
            "The definition field is invalid.",
        ));
    };
    let definition = def_value.as_object().cloned().unwrap_or_default();

    send_worker(
        request_id,
        caller.id,
        replay,
        WorkerRequest::AptRepositoryAdd {
            node_id,
            name,
            definition,
        },
    )
    .await
}

async fn admit_install(
    peer: SocketAddr,
    input: &PublicInput,
    headers: HeaderMap,
    request_id: String,
) -> laravel::Result<(Answer, Option<ToolAuditContext>)> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok((answer, None)),
    };
    if let Some(node_id) = positive_integer(&input.fields["node_id"]) {
        let Some(node) = find_node(node_id).await? else {
            return Ok((not_found(), None));
        };
        if let Some(answer) = target_access(&caller, node.id, &node.name).await? {
            return Ok((answer, None));
        }
    }
    let replay = match check_replay(
        &headers,
        "tool.install",
        Some("tool.release"),
        "[]",
        &input.bytes,
        &request_id,
    )
    .await?
    {
        ReplayOutcome::Replayed(answer) => return Ok((answer, None)),
        ReplayOutcome::Proceed(replay) => replay,
    };

    let fields = match strict_body(
        &input.bytes,
        &[
            "node_id",
            "manager",
            "package",
            "version_constraint",
            "repository",
            "desired_version",
        ],
        false,
    ) {
        Ok(fields) => fields,
        Err(answer) => return Ok((answer, None)),
    };
    let Some(node_id) = strict_positive_int(fields.get("node_id")) else {
        return Ok((
            validation_error("node_id", "The node id field must be a positive integer."),
            None,
        ));
    };
    if find_node(node_id).await?.is_none() {
        return Ok((
            validation_error("node_id", "The selected node id is invalid."),
            None,
        ));
    }
    let Some(manager) = trimmed_required_string(fields.get("manager")).filter(|s| s.len() <= 32)
    else {
        return Ok((
            validation_error("manager", "The manager field is required."),
            None,
        ));
    };
    let Some(package) = trimmed_required_string(fields.get("package")).filter(|s| s.len() <= 255)
    else {
        return Ok((
            validation_error("package", "The package field is required."),
            None,
        ));
    };
    let version_constraint = match optional_string(fields.get("version_constraint"), 255) {
        Ok(value) => value,
        Err(()) => {
            return Ok((
                validation_error(
                    "version_constraint",
                    "The version constraint field must be a string.",
                ),
                None,
            ));
        }
    };
    let desired_version = match optional_string(fields.get("desired_version"), 255) {
        Ok(value) => value,
        Err(()) => {
            return Ok((
                validation_error(
                    "desired_version",
                    "The desired version field must be a string.",
                ),
                None,
            ));
        }
    };
    let repository = match optional_repo_name(fields.get("repository")) {
        Ok(value) => value,
        Err(()) => {
            return Ok((
                validation_error("repository", "The repository field format is invalid."),
                None,
            ));
        }
    };

    let ctx = ToolAuditContext {
        node_id,
        manager: manager.clone(),
        package: package.clone(),
        version_constraint: version_constraint.clone(),
        is_install: true,
    };
    let answer = send_worker(
        request_id,
        caller.id,
        replay,
        WorkerRequest::Install {
            node_id,
            manager,
            package,
            version_constraint,
            repository,
            desired_version,
        },
    )
    .await?;
    Ok((answer, Some(ctx)))
}

async fn admit_tool_mutation(
    peer: SocketAddr,
    selector: &str,
    is_update: bool,
    input: &PublicInput,
    headers: HeaderMap,
    request_id: String,
) -> laravel::Result<(Answer, Option<ToolAuditContext>)> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok((answer, None)),
    };
    if selector.is_empty() || !selector.bytes().all(|b| b.is_ascii_digit()) {
        return Ok((not_found(), None));
    }
    let Ok(tool_id) = selector.parse::<i64>() else {
        return Ok((not_found(), None));
    };
    let kind = if is_update {
        "tool.update"
    } else {
        "tool.remove"
    };
    let tool = gateway_db()?
        .query(
            "select t.id, t.node_id, t.package, m.name as manager
             from tools t join tool_managers m on m.id = t.tool_manager_id
             where t.id = ?",
        )
        .bind(tool_id)
        .select_one_as::<ToolRow>()
        .await?;
    let node_id = match &tool {
        Some(row) => Some(row.node_id),
        None => {
            gateway_db()?
                .query(
                    "select node_id from operations where kind in (?, 'tool.release') and idempotency_key = ?
                     and json_extract(input, '$.tool_id') = ? limit 1",
                )
                .bind(kind)
                .bind(headers.get("Idempotency-Key").and_then(|v| v.to_str().ok()))
                .bind(tool_id)
                .scalar::<i64>()
                .await?
        }
    };
    let Some(node_id) = node_id else {
        return Ok((not_found(), None));
    };
    let Some(node) = find_node(node_id).await? else {
        return Ok((not_found(), None));
    };
    if let Some(answer) = target_access(&caller, node.id, &node.name).await? {
        return Ok((answer, None));
    }

    let target_json = format!(
        r#"{{"tool":{}}}"#,
        crate::php_json::encode(&json!(selector))
    );
    let replay = match check_replay(
        &headers,
        kind,
        Some("tool.release"),
        &target_json,
        &input.bytes,
        &request_id,
    )
    .await?
    {
        ReplayOutcome::Replayed(answer) => return Ok((answer, None)),
        ReplayOutcome::Proceed(replay) => replay,
    };

    let Some(tool) = tool else {
        return Ok((not_found(), None));
    };
    let ctx = ToolAuditContext {
        node_id: tool.node_id,
        manager: tool.manager.clone(),
        package: tool.package.clone(),
        version_constraint: None,
        is_install: false,
    };

    let worker_req = if is_update {
        let fields = match strict_body(&input.bytes, &["repository", "desired_version"], true) {
            Ok(fields) => fields,
            Err(answer) => return Ok((answer, None)),
        };
        let desired_version = match optional_string(fields.get("desired_version"), 255) {
            Ok(value) => value,
            Err(()) => {
                return Ok((
                    validation_error(
                        "desired_version",
                        "The desired version field must be a string.",
                    ),
                    None,
                ));
            }
        };
        let repository = match optional_repo_name(fields.get("repository")) {
            Ok(value) => value,
            Err(()) => {
                return Ok((
                    validation_error("repository", "The repository field format is invalid."),
                    None,
                ));
            }
        };
        WorkerRequest::Update {
            tool_id: tool.id,
            repository,
            desired_version,
        }
    } else {
        WorkerRequest::Remove { tool_id: tool.id }
    };

    let answer = send_worker(request_id, caller.id, replay, worker_req).await?;
    Ok((answer, Some(ctx)))
}

async fn admit_converge(
    peer: SocketAddr,
    selector: &str,
    input: &PublicInput,
    headers: HeaderMap,
    request_id: String,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if selector.is_empty() || !selector.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(not_found());
    }
    let Ok(node_id) = selector.parse::<i64>() else {
        return Ok(not_found());
    };
    let Some(node) = find_node(node_id).await? else {
        return Ok(not_found());
    };
    if let Some(answer) = target_access(&caller, node.id, &node.name).await? {
        return Ok(answer);
    }

    let target_json = format!(r#"{{"node":{node_id}}}"#);
    let replay = match check_replay(
        &headers,
        "tool.converge",
        None,
        &target_json,
        &input.bytes,
        &request_id,
    )
    .await?
    {
        ReplayOutcome::Replayed(answer) => return Ok(answer),
        ReplayOutcome::Proceed(replay) => replay,
    };

    let tool_ids = match parse_tool_ids(&input.fields) {
        Ok(ids) => ids,
        Err(answer) => return Ok(answer),
    };

    send_worker(
        request_id,
        caller.id,
        replay,
        WorkerRequest::Converge { node_id, tool_ids },
    )
    .await
}

enum ReplayOutcome {
    Replayed(Answer),
    Proceed(Option<Replay>),
}

async fn check_replay(
    headers: &HeaderMap,
    kind: &str,
    alt_kind: Option<&str>,
    target_json: &str,
    body: &[u8],
    request_id: &str,
) -> laravel::Result<ReplayOutcome> {
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(ReplayOutcome::Replayed(answer)),
    };
    let Some(key) = key else {
        return Ok(ReplayOutcome::Proceed(None));
    };
    let fingerprint = operation_fingerprint(None, target_json, body);
    let mut tx = gateway_db()?.begin().await?;
    for candidate in std::iter::once(kind).chain(alt_kind) {
        match operation_replay(&mut tx, candidate, key, &fingerprint).await? {
            Ok(Some(id)) => {
                let data = operation_data(&mut tx, id, true).await?;
                return Ok(ReplayOutcome::Replayed((
                    StatusCode::ACCEPTED,
                    json!({"data": data, "meta": {"request_id": request_id}}),
                    None,
                )));
            }
            Ok(None) => {}
            Err(answer) => return Ok(ReplayOutcome::Replayed(answer)),
        }
    }
    Ok(ReplayOutcome::Proceed(Some(Replay {
        key: key.to_owned(),
        fingerprint,
    })))
}

async fn send_worker(
    request_id: String,
    caller: i64,
    replay: Option<Replay>,
    request: WorkerRequest,
) -> laravel::Result<Answer> {
    let worker_req = credential_admission::Request {
        request_id,
        caller,
        replay,
        operation: Operation::Tool { input: request },
    };
    Ok(credential_admission::send(&worker_req)
        .await
        .unwrap_or_else(|| {
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "tool.gateway_unavailable",
                "The Gateway could not reach the handler for this family.",
                json!({}),
            )
        }))
}

async fn resolve_tool_audit(
    ctx: Option<&ToolAuditContext>,
    body: &Value,
    status: StatusCode,
    fields: &Value,
) -> laravel::Result<(Option<(&'static str, i64)>, Option<i64>, Option<Value>)> {
    if status.as_u16() >= 400
        && let Some(ctx) = ctx
        && let Some(step) = body["error"]["details"]["step"].as_str()
        && let Some(outcome) = body["error"]["details"]["outcome"].as_str()
    {
        let code = body["error"]["code"].as_str().unwrap_or("");
        let projection = json!({
            "node_id": ctx.node_id,
            "manager": ctx.manager,
            "package": ctx.package,
            "operation": step,
            "outcome": outcome,
            "version_constraint": ctx.version_constraint,
            "error_code": code,
        });
        let subject = if ctx.is_install {
            body["error"]["details"]["id"]
                .as_i64()
                .map(|id| ("App\\Models\\Tool", id))
        } else {
            None
        };
        let target = find_node(ctx.node_id).await?.map(|node| node.id);
        return Ok((subject, target, Some(projection)));
    }
    let target = existing_node_id(fields).await?;
    Ok((None, target, None))
}

async fn find_node(id: i64) -> laravel::Result<Option<NodeRow>> {
    gateway_db()?
        .query("select id, name from nodes where id = ?")
        .bind(id)
        .select_one_as::<NodeRow>()
        .await
}

async fn existing_node_id(fields: &Value) -> laravel::Result<Option<i64>> {
    let Some(id) = fields["node_id"]
        .as_i64()
        .or_else(|| fields["node_id"].as_str()?.parse::<i64>().ok())
    else {
        return Ok(None);
    };
    if id < 1 {
        return Ok(None);
    }
    gateway_db()?
        .query("select id from nodes where id = ?")
        .bind(id)
        .scalar::<i64>()
        .await
}

fn positive_integer(value: &Value) -> Option<i64> {
    if let Some(id) = value.as_i64() {
        return (id > 0).then_some(id);
    }
    let s = value.as_str()?;
    if s.is_empty() || s.starts_with('0') || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok().filter(|&id| id > 0)
}

fn strict_positive_int(value: Option<&Value>) -> Option<i64> {
    value?.as_i64().filter(|&id| id >= 1)
}

fn trimmed_required_string(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn optional_string(value: Option<&Value>, max_len: usize) -> Result<Option<String>, ()> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else if trimmed.len() <= max_len {
                Ok(Some(trimmed.to_owned()))
            } else {
                Err(())
            }
        }
        _ => Err(()),
    }
}

fn optional_repo_name(value: Option<&Value>) -> Result<Option<String>, ()> {
    let Some(name) = optional_string(value, 63)? else {
        return Ok(None);
    };
    if valid_repo_name(&name) {
        Ok(Some(name))
    } else {
        Err(())
    }
}

fn valid_repo_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 63 || matches!(name, "caddy" | "php") {
        return false;
    }
    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    name.split('-').all(|segment| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

fn parse_tool_ids(fields: &Value) -> Result<Option<Vec<i64>>, Answer> {
    let Some(obj) = fields.as_object() else {
        return Ok(None);
    };
    let Some(raw) = obj.get("tool_ids") else {
        return Ok(None);
    };
    let Some(items) = raw.as_array() else {
        return Err(validation_error(
            "tool_ids",
            "The tool ids field must be an array.",
        ));
    };
    if items.is_empty() {
        return Err(validation_error(
            "tool_ids",
            "The tool ids field must have at least 1 items.",
        ));
    }
    let mut ids = Vec::with_capacity(items.len());
    let mut seen = BTreeSet::new();
    for (idx, item) in items.iter().enumerate() {
        let parsed = item.as_i64().or_else(|| {
            item.as_str().and_then(|s| {
                if s.is_empty() || s.starts_with('+') || s.trim() != s {
                    None
                } else {
                    s.parse::<i64>().ok()
                }
            })
        });
        let Some(id) = parsed.filter(|&v| v >= 1) else {
            return Err(validation_error(
                &format!("tool_ids.{idx}"),
                "The tool_ids field must contain integers of at least 1.",
            ));
        };
        if !seen.insert(id) {
            return Err(validation_error(
                &format!("tool_ids.{idx}"),
                "The tool_ids field has a duplicate value.",
            ));
        }
        ids.push(id);
    }
    Ok(Some(ids))
}

fn validation_error(field: &str, message: &str) -> Answer {
    let mut errors = Map::new();
    errors.insert(field.to_owned(), json!([message]));
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        message,
        json!({"errors": errors}),
    )
}

fn not_found() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}
