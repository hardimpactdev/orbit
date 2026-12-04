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
    let replay =
        match check_replay(&headers, "tool.install", "[]", &input.bytes, &request_id).await? {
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
        None => match headers.get("idempotency-key").and_then(|v| v.to_str().ok()) {
            Some(key) => {
                gateway_db()?
                    .query(
                        "select o.node_id from operations o
                         where o.kind = ? and o.idempotency_key = ?
                           and json_extract(o.input, '$.tool_id') = ?
                         union all
                         select o.node_id from operation_idempotency_aliases a
                         join operations o on o.id = a.operation_id
                         where a.kind = ? and a.key = ?
                           and json_extract(o.input, '$.tool_id') = ?
                         limit 1",
                    )
                    .bind(kind)
                    .bind(key)
                    .bind(tool_id)
                    .bind(kind)
                    .bind(key)
                    .bind(tool_id)
                    .scalar::<i64>()
                    .await?
            }
            None => None,
        },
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
    let replay = match check_replay(&headers, kind, &target_json, &input.bytes, &request_id).await?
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
    match operation_replay(&mut tx, kind, key, &fingerprint).await? {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::families::tool::worker::{CaptureMutations, CapturePlan, admit_captured};
    use laravel::{
        Application,
        config::{Env, database::ConnectionConfig},
        db::sqlx::{self, Connection as _, sqlite::SqliteConnectOptions},
    };

    async fn tool_test_app() -> (tempfile::TempDir, std::path::PathBuf, Application) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.sqlite");
        let opts = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let mut conn = sqlx::SqliteConnection::connect_with(&opts).await.unwrap();
        sqlx::raw_sql(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE nodes (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL,
                 wireguard_ip TEXT,
                 status TEXT,
                 user TEXT,
                 ssh_host_key_type TEXT,
                 ssh_host_key TEXT
             );
             CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
             CREATE TABLE node_access (source_node_id INTEGER, target_node_id INTEGER);
             CREATE TABLE tool_managers (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 node_id INTEGER NOT NULL,
                 name TEXT NOT NULL,
                 status TEXT NOT NULL,
                 created_at TEXT,
                 updated_at TEXT
             );
             CREATE TABLE tools (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 node_id INTEGER NOT NULL,
                 tool_manager_id INTEGER NOT NULL,
                 package TEXT NOT NULL,
                 version_constraint TEXT,
                 desired_version TEXT,
                 apt_repository_id INTEGER,
                 status TEXT NOT NULL,
                 created_at TEXT,
                 updated_at TEXT
             );
             CREATE TABLE deprecated_operation_versions (kind TEXT, version INTEGER);
             CREATE TABLE operations (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 operation_version INTEGER NOT NULL,
                 child_versions TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 target_type TEXT NOT NULL,
                 target_id INTEGER NOT NULL,
                 node_id INTEGER NOT NULL,
                 lock_key TEXT,
                 input TEXT NOT NULL,
                 state TEXT NOT NULL,
                 result TEXT,
                 status TEXT NOT NULL,
                 sequence INTEGER NOT NULL,
                 current_step TEXT,
                 failed_step TEXT,
                 error_code TEXT,
                 attempts INTEGER NOT NULL,
                 triggered_by TEXT NOT NULL,
                 request_id TEXT,
                 idempotency_key TEXT,
                 idempotency_fingerprint TEXT,
                 cancel_requested_at TEXT,
                 started_at TEXT,
                 finished_at TEXT,
                 created_at TEXT,
                 updated_at TEXT
             );
             CREATE TABLE operation_idempotency_aliases (
                 kind TEXT NOT NULL,
                 key TEXT NOT NULL,
                 fingerprint TEXT NOT NULL,
                 operation_id INTEGER NOT NULL REFERENCES operations(id) ON DELETE CASCADE,
                 PRIMARY KEY (kind, key)
             );
             CREATE TABLE rust_firewall_notices (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 type TEXT,
                 fleet INTEGER,
                 notice TEXT
             );
             CREATE TABLE rust_firewall_starts (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 operation_id INTEGER NOT NULL
             );
             INSERT INTO nodes VALUES (1, 'gateway', '10.44.0.1', 'active', 'orbit', 'ssh-ed25519', 'key');
             INSERT INTO node_roles VALUES (1, 'gateway', 'active');
             INSERT INTO node_roles VALUES (1, 'swamp', 'active');
             INSERT INTO tool_managers VALUES (10, 1, 'release', 'active', '2026-12-03 00:00:00', '2026-12-03 00:00:00');
             INSERT INTO tools VALUES (42, 1, 10, 'antigravity', NULL, NULL, NULL, 'installed', '2026-12-03 00:00:00', '2026-12-03 00:00:00');",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let db_path = path.clone();
        let app = Application::configure()
            .replace_env(Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    ConnectionConfig::sqlite(SqliteConnectOptions::new().filename(db_path)),
                );
                config.database.default = "gateway".into();
            })
            .create();
        (dir, path, app)
    }

    fn release_plan(verb: &str) -> CapturePlan {
        CapturePlan {
            kind: "tool.release".to_owned(),
            target_type: "node_tools".to_owned(),
            target_id: 1,
            node_id: 1,
            lock_key: None,
            triggered_by: "operator".to_owned(),
            swamp_workflow: Some("operation-tool-release".to_owned()),
            input: json!({
                "tool_id": 42,
                "manager": "release",
                "package": "antigravity",
                "verb": verb,
            }),
            rust_plan: None,
            budget_seconds: 1500,
            record_result: None,
            mutations: CaptureMutations::default(),
        }
    }

    #[tokio::test]
    async fn removing_release_tool_with_same_key_and_empty_body_does_not_replay_update_receipt() {
        let (_dir, path, app) = tool_test_app().await;
        let (update_id, remove_id) = app
            .scope(async || {
                let mut headers = HeaderMap::new();
                headers.insert("idempotency-key", "same-key-1".parse().unwrap());
                let target_json = r#"{"tool":"42"}"#;

                // 1. Update with empty body proceeds and admits a tool.release scoped under tool.update.
                let update_replay = match check_replay(
                    &headers,
                    "tool.update",
                    target_json,
                    b"",
                    "11111111-2222-4333-8444-555555555501",
                )
                .await
                .unwrap()
                {
                    ReplayOutcome::Proceed(Some(replay)) => replay,
                    _ => panic!("initial tool.update should proceed"),
                };
                let (status, body, _) = admit_captured(
                    "tool.update",
                    "11111111-2222-4333-8444-555555555501",
                    Some(&update_replay),
                    release_plan("update"),
                )
                .await
                .unwrap();
                assert_eq!(status, StatusCode::ACCEPTED);
                let update_id = body["data"]["id"].as_i64().unwrap();
                assert_eq!(body["data"]["kind"], "tool.release");

                // 2. Repeating tool.update with the same key and empty body replays the update receipt.
                match check_replay(
                    &headers,
                    "tool.update",
                    target_json,
                    b"",
                    "11111111-2222-4333-8444-555555555502",
                )
                .await
                .unwrap()
                {
                    ReplayOutcome::Replayed((status, body, _)) => {
                        assert_eq!(status, StatusCode::ACCEPTED);
                        assert_eq!(body["data"]["id"].as_i64(), Some(update_id));
                    }
                    ReplayOutcome::Proceed(_) => panic!("repeated tool.update must replay"),
                }

                // 3. Removing the same Tool with the SAME key and SAME empty body must NOT replay
                //    the update receipt; it must proceed and admit a distinct removal Operation.
                gateway_db()
                    .unwrap()
                    .query("update operations set status='succeeded', lock_key=null where id=?")
                    .bind(update_id)
                    .statement()
                    .await
                    .unwrap();
                let remove_replay = match check_replay(
                    &headers,
                    "tool.remove",
                    target_json,
                    b"",
                    "11111111-2222-4333-8444-555555555503",
                )
                .await
                .unwrap()
                {
                    ReplayOutcome::Proceed(Some(replay)) => replay,
                    ReplayOutcome::Replayed(_) => {
                        panic!("tool.remove must never replay a previous tool.update receipt")
                    }
                    ReplayOutcome::Proceed(None) => panic!("expected replay identity"),
                };
                let (status, body, _) = admit_captured(
                    "tool.remove",
                    "11111111-2222-4333-8444-555555555503",
                    Some(&remove_replay),
                    release_plan("remove"),
                )
                .await
                .unwrap();
                assert_eq!(status, StatusCode::ACCEPTED);
                let remove_id = body["data"]["id"].as_i64().unwrap();
                assert_ne!(remove_id, update_id);
                assert_eq!(body["data"]["kind"], "tool.release");
                assert_eq!(body["data"]["input"]["verb"], "remove");

                // 4. Repeating tool.remove replays the removal receipt, even after the tool row is deleted.
                gateway_db()
                    .unwrap()
                    .query("delete from tools where id = 42")
                    .statement()
                    .await
                    .unwrap();
                let peer: SocketAddr = "10.44.0.1:4000".parse().unwrap();
                let uri: Uri = "/api/v1/tools/42".parse().unwrap();
                let input = PublicInput::from_http(&headers, &uri, Bytes::new()).unwrap();
                let ((status, body, _), _) = admit_tool_mutation(
                    peer,
                    "42",
                    false,
                    &input,
                    headers.clone(),
                    "11111111-2222-4333-8444-555555555504".to_owned(),
                )
                .await
                .unwrap();
                assert_eq!(status, StatusCode::ACCEPTED);
                assert_eq!(body["data"]["id"].as_i64(), Some(remove_id));

                (update_id, remove_id)
            })
            .await;

        // Verify stored keys and aliases match PHP OperationIdempotency::as().
        let mut conn =
            sqlx::SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
                .await
                .unwrap();
        let ops: Vec<(i64, String, String)> =
            sqlx::query_as("SELECT id, kind, idempotency_key FROM operations ORDER BY id")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(
            ops,
            vec![
                (
                    update_id,
                    "tool.release".to_owned(),
                    "tool.update:same-key-1".to_owned(),
                ),
                (
                    remove_id,
                    "tool.release".to_owned(),
                    "tool.remove:same-key-1".to_owned(),
                ),
            ]
        );
        let aliases: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT kind, key, operation_id FROM operation_idempotency_aliases ORDER BY kind",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            aliases,
            vec![
                ("tool.remove".to_owned(), "same-key-1".to_owned(), remove_id),
                ("tool.update".to_owned(), "same-key-1".to_owned(), update_id),
            ]
        );
    }
}
