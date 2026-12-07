//! Node routes: nodes, their roles, and a debug route to send an agent an action.

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::JsonRejection, rejection::QueryRejection},
    response::Response,
    routing::{delete, get, post},
};
use chrono::Utc;
use orbit_proto::{ROLES, action, is_role};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit};
use crate::{
    AppState,
    db::{self, OperationFilter, Status},
    operations::{self, is_online, kind},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/nodes", get(list).post(add))
        .route("/nodes/{node}", get(show).delete(remove))
        .route("/nodes/{node}/roles", get(role_list).post(role_add))
        .route("/nodes/{node}/roles/{role}", delete(role_remove))
        .route("/nodes/{node}/actions", post(run_action))
}

/// A node as the API shows it.
fn view(n: db::Node) -> Value {
    let online = is_online(n.last_seen, Utc::now());
    json!({
        "name": n.name,
        "host": n.host,
        "roles": n.roles,
        "online": online,
        "last_seen": n.last_seen,
        "version": n.version,
        "created_at": n.created_at,
    })
}

fn find_node(state: &AppState, name: &str) -> ApiResult<db::Node> {
    db::get_node(&state.db.lock().unwrap(), name)?
        .ok_or_else(|| ApiError::not_found(format!("node {name} not found")))
}

/// Node names are one NATS subject token: letters, digits, `-` and `_`, at most 63.
fn valid_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn check_role(role: &str) -> ApiResult<()> {
    if is_role(role) {
        Ok(())
    } else {
        Err(ApiError::validation(format!(
            "unknown role {role}; roles are {}",
            ROLES.join(", ")
        )))
    }
}

#[derive(Deserialize)]
struct AddBody {
    name: String,
    host: String,
    #[serde(default)]
    roles: Vec<String>,
}

async fn add(
    State(state): State<AppState>,
    body: Result<Json<AddBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(mut body) = body?;
    if !valid_name(&body.name) {
        return Err(ApiError::validation(
            "name must be 1 to 63 letters, digits, - or _",
        ));
    }
    let host = body.host.trim();
    if host.is_empty() || host.len() > 255 || host.contains(char::is_whitespace) {
        return Err(ApiError::validation(
            "host must be a hostname or address, at most 255 characters",
        ));
    }
    for role in &body.roles {
        check_role(role)?;
    }
    body.roles.sort();
    body.roles.dedup();

    let now = Utc::now();
    let added = db::insert_node(
        &state.db.lock().unwrap(),
        &body.name,
        host,
        &body.roles,
        now,
    )?;
    if !added {
        return Err(ApiError::conflict(
            "node.exists",
            format!("node {} already exists", body.name),
        ));
    }
    let deadline = now + state.node_add_timeout;
    let input = json!({"name": body.name, "host": host, "roles": body.roles});
    let name = body.name.clone();
    let op = operations::start(&state, &body.name, kind::NODE_ADD, input, move |s| {
        operations::node_add(s, name, deadline)
    })?;
    Ok(accepted(op))
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list(
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let mut nodes = db::list_nodes(&state.db.lock().unwrap(), after.as_deref(), limit + 1)?;
    let next = if nodes.len() > limit {
        nodes.truncate(limit);
        nodes.last().map(|n| encode_cursor(&n.name))
    } else {
        None
    };
    Ok(page(nodes.into_iter().map(view).collect::<Vec<_>>(), next))
}

async fn show(State(state): State<AppState>, Path(node): Path<String>) -> ApiResult {
    Ok(data(view(find_node(&state, &node)?)))
}

async fn remove(State(state): State<AppState>, Path(node): Path<String>) -> ApiResult<Response> {
    find_node(&state, &node)?;
    let busy = db::list_operations(
        &state.db.lock().unwrap(),
        &OperationFilter {
            node: Some(&node),
            kind: Some(kind::NODE_REMOVE),
            status: Some(Status::Running),
            before: None,
        },
        1,
    )?;
    if !busy.is_empty() {
        return Err(ApiError::conflict(
            "node.busy",
            format!("node {node} is already being removed"),
        ));
    }
    let name = node.clone();
    let op = operations::start(&state, &node, kind::NODE_REMOVE, json!({}), move |s| {
        operations::node_remove(s, name)
    })?;
    Ok(accepted(op))
}

async fn role_list(State(state): State<AppState>, Path(node): Path<String>) -> ApiResult {
    Ok(data(find_node(&state, &node)?.roles))
}

#[derive(Deserialize)]
struct RoleBody {
    role: String,
}

async fn role_add(
    State(state): State<AppState>,
    Path(node): Path<String>,
    body: Result<Json<RoleBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    check_role(&body.role)?;
    let n = find_node(&state, &node)?;
    let role = body.role;
    match n
        .roles
        .iter()
        .find(|r| r.role == role)
        .map(|r| r.status.as_str())
    {
        Some("active") => {
            return Err(ApiError::conflict(
                "role.exists",
                format!("node {node} already has role {role}"),
            ));
        }
        Some("pending" | "removing") => {
            return Err(ApiError::conflict(
                "role.busy",
                format!("role {role} on node {node} is changing"),
            ));
        }
        _ => {}
    }
    db::set_role(
        &state.db.lock().unwrap(),
        &node,
        &role,
        "pending",
        Utc::now(),
    )?;
    let (n2, r2) = (node.clone(), role.clone());
    let op = operations::start(
        &state,
        &node,
        kind::ROLE_ADD,
        json!({"role": role}),
        move |s| operations::role_add(s, n2, r2),
    )?;
    Ok(accepted(op))
}

async fn role_remove(
    State(state): State<AppState>,
    Path((node, role)): Path<(String, String)>,
) -> ApiResult<Response> {
    find_node(&state, &node)?;
    let current = db::get_role(&state.db.lock().unwrap(), &node, &role)?
        .ok_or_else(|| ApiError::not_found(format!("node {node} has no role {role}")))?;
    if matches!(current.status.as_str(), "pending" | "removing") {
        return Err(ApiError::conflict(
            "role.busy",
            format!("role {role} on node {node} is changing"),
        ));
    }
    db::set_role(
        &state.db.lock().unwrap(),
        &node,
        &role,
        "removing",
        Utc::now(),
    )?;
    let (n2, r2) = (node.clone(), role.clone());
    let op = operations::start(
        &state,
        &node,
        kind::ROLE_REMOVE,
        json!({"role": role}),
        move |s| operations::role_remove(s, n2, r2, current.status),
    )?;
    Ok(accepted(op))
}

#[derive(Deserialize)]
struct ActionBody {
    kind: String,
    #[serde(default)]
    params: Value,
}

/// Debugging: sends the agent an action (such as `ping`) as Operation `node.action`.
/// Kinds with their own endpoint are refused so the Gateway's records stay right; Process
/// actions also carry environment secrets, which an Operation input would show.
async fn run_action(
    State(state): State<AppState>,
    Path(node): Path<String>,
    body: Result<Json<ActionBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    if [action::NODE_REMOVE, action::ROLE_ADD, action::ROLE_REMOVE].contains(&body.kind.as_str())
        || body.kind.starts_with("process.")
    {
        return Err(ApiError::validation(format!(
            "{} has its own endpoint",
            body.kind
        )));
    }
    find_node(&state, &node)?;
    let input = json!({"kind": body.kind, "params": body.params});
    let n2 = node.clone();
    let op = operations::start(&state, &node, kind::ACTION, input, move |s| {
        operations::node_action(s, n2, body.kind, body.params)
    })?;
    Ok(accepted(op))
}
