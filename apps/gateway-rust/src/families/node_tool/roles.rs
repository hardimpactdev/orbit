use std::net::SocketAddr;

use laravel::axum::body::Bytes;
use laravel::axum::extract::{ConnectInfo, Extension, Path};
use laravel::axum::http::{HeaderMap, Method, StatusCode, Uri};
use laravel::axum::response::Response;
use laravel::db::AnyTransaction;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::activity_http::{
    Answer, NodeRow, active_peer, error, gateway_access, gateway_db, gateway_response, request_id,
    target_access,
};
use crate::firewall::{now, operation_data};
use crate::firewall_ingress::PhpIngress;
use crate::public_http::{
    CommandAudit, PublicInput, idempotency_key, operation_fingerprint, operation_replay,
};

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

pub(super) async fn add_or_converge(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(ingress): Extension<PhpIngress>,
    Path(node): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(peer, ingress, node, None, headers, body).await
}

pub(super) async fn remove(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Extension(ingress): Extension<PhpIngress>,
    Path((node, role)): Path<(i64, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(peer, ingress, node, Some(&role), headers, body).await
}

pub(super) async fn public_add(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(node): Path<i64>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    public(peer, node, None, uri, headers, body).await
}

pub(super) async fn public_remove(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((node, role)): Path<(i64, String)>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    public(peer, node, Some(role), uri, headers, body).await
}

async fn public(
    peer: SocketAddr,
    node: i64,
    role: Option<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let (method, command) = if role.is_some() {
        (Method::DELETE, "node:role:remove")
    } else {
        (Method::POST, "node:role:add")
    };
    let request_id = request_id(&headers);
    let response_id = request_id.clone();
    let task = laravel::task::spawn(async move {
        let input = PublicInput::from_http(&headers, &uri, bytes);
        let audit =
            CommandAudit::start_for(command, &request_id, peer, &method, &uri, &input.fields)
                .await?;
        let mut target = None;
        let result = async {
            if let Some(denied) = authorize_scope(peer, node, role.as_deref(), &mut target).await? {
                return Ok(denied);
            }
            let parameters = match &role {
                Some(role) => format!(
                    r#"{{"node":{node},"role":{}}}"#,
                    crate::php_json::encode(&json!(role))
                ),
                None => format!(r#"{{"node":{node}}}"#),
            };
            let fingerprint = headers
                .contains_key("Idempotency-Key")
                .then(|| operation_fingerprint(None, &parameters, &input.bytes));
            let (status, mut body, code) = admit(
                fingerprint,
                node,
                role.as_deref(),
                &headers,
                &input.bytes,
                &request_id,
            )
            .await?;
            if status == StatusCode::ACCEPTED {
                body["meta"] = json!({"request_id": request_id});
            }
            Ok((status, body, code))
        }
        .await;
        let (status, body, _) = result.unwrap_or_else(|error: laravel::Error| {
            tracing::error!(%error, command, "Node role admission failed");
            crate::activity_http::error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        });
        if let Err(error) = audit.finish(target, status.as_u16(), &body).await {
            tracing::error!(%error, command, "Node role Activity completion failed");
        }
        Ok::<_, laravel::Error>(crate::activity_http::respond(status, &request_id, body))
    });
    match task.await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => gateway_response(command, &response_id, Err(error)),
        Err(error) => {
            tracing::error!(%error, command, "Node role request task failed");
            gateway_response(
                command,
                &response_id,
                Err(crate::engine::fail("Node role request task failed")),
            )
        }
    }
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
    authorize_scope(peer, node, None, &mut None).await
}

async fn authorize_scope(
    peer: SocketAddr,
    node: i64,
    role: Option<&str>,
    activity_target: &mut Option<i64>,
) -> laravel::Result<Option<Answer>> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(denied) => return Ok(Some(denied)),
    };
    let target = gateway_db()?
        .query("select id, name from nodes where id = ?")
        .bind(node)
        .select_one_as::<NodeRow>()
        .await?;
    match target {
        Some(target) => {
            *activity_target = Some(target.id);
            if role == Some("metrics") {
                gateway_access(&caller).await
            } else {
                target_access(&caller, target.id, &target.name).await
            }
        }
        None => Ok(Some(error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        ))),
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
    error(StatusCode::NOT_FOUND, "http.404", "Not found.", json!({}))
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
