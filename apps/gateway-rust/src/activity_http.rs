//! `GET /api/v1/activities/{activity}` (route `activity:show`, MCP tool `activity-show`) ported from the PHP Gateway
//! for a coexistence probe. It reproduces the response contract of these PHP pieces, in their order:
//!
//! 1. EnsureRequestId: keep a valid `X-Orbit-Request-Id` (UUID versions 1–8), else a new UUID v4; echo it.
//! 2. RequireActiveWireGuardPeer: the peer address must be an active Node's `wireguard_ip`, else 403
//!    `peer.identity_unknown`.
//! 3. SubstituteBindings: a missing Activity is 404 `http.404` (before node access, as in PHP's priority list).
//! 4. RequireNodeAccess with `ServingNode::Gateway`: exactly one active Gateway node, and the consumer is that node,
//!    the remembered serving host, or holds an access edge to it; else 403 `node_access.required`.
//! 5. ActivitiesController::show / ActivityData::toArray, with `meta.request_id`.
//!
//! `properties` go through crate::sanitizer (CommandActivityInputSanitizer), and the route is wrapped in
//! crate::read_audit (RecordCommandActivity for reads). Not reproduced (see README): GuardBrowserOrigins, AnnounceDesiredCliVersion, encrypted settings, and PHP's JSON escaping flags.

use laravel::axum::extract::{ConnectInfo, Path, RawQuery};
use laravel::axum::http::{HeaderMap, HeaderValue, StatusCode};
use laravel::axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::net::SocketAddr;

pub fn request_id(headers: &HeaderMap) -> String {
    let sent = headers
        .get("x-orbit-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let valid = uuid::Uuid::parse_str(sent).ok().filter(|u| {
        let b = u.as_bytes();
        sent.len() == 36 && (1..=8).contains(&(b[6] >> 4)) && (0x8..=0xb).contains(&(b[8] >> 4))
    });
    valid.map_or_else(|| uuid::Uuid::new_v4().to_string(), |_| sent.to_owned())
}

pub fn respond(status: StatusCode, request_id: &str, body: Value) -> Response {
    let mut response = (status, laravel::axum::Json(body)).into_response();
    if let Ok(value) = HeaderValue::from_str(request_id) {
        response.headers_mut().insert("x-orbit-request-id", value);
    }
    response
}

/// A status, the API's JSON body, and the error code PHP's RecordCommandActivity takes from `orbit.error_code`.
pub type Answer = (StatusCode, Value, Option<&'static str>);

pub fn error(status: StatusCode, code: &'static str, message: &str, details: Value) -> Answer {
    (
        status,
        json!({"error": {"code": code, "message": message, "details": details}}),
        Some(code),
    )
}

#[derive(laravel::db::FromRow)]
pub struct NodeRow {
    pub id: i64,
    pub name: String,
}

#[derive(laravel::db::FromRow)]
pub struct ActivityRow {
    id: i64,
    request_id: String,
    command: String,
    caller_node_id: Option<i64>,
    target_node_id: Option<i64>,
    caller_ip: Option<String>,
    status: String,
    duration_ms: Option<i64>,
    exit_code: Option<i64>,
    error_code: Option<String>,
    subject_type: Option<String>,
    subject_id: Option<i64>,
    properties: Option<String>,
    created_at: Option<String>,
}

#[derive(laravel::db::FromRow)]
pub struct One {
    value: Option<String>,
}

pub fn gateway_db() -> laravel::Result<laravel::db::AnyConnection> {
    laravel::db::connection("gateway")
}

/// The HTTP route: the audited operation, answered with its request id header.
pub async fn show(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(activity): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let request_id = request_id(&headers);
    let (status, body) = audited(peer, activity, &request_id, query.as_deref()).await;
    respond(status, &request_id, body)
}

/// The operation wrapped in the read audit (crate::read_audit), as PHP's RecordCommandActivity wraps the route. Both
/// the HTTP route and the MCP tool (crate::mcp) run it. Database errors become a 500 with PHP's envelope and the
/// audit code `gateway.unhandled`, PHP's API catch-all.
pub async fn audited(
    peer: SocketAddr,
    activity: String,
    request_id: &str,
    query: Option<&str>,
) -> (StatusCode, Value) {
    let audit = crate::read_audit::Read::start(
        "activity:show",
        request_id,
        peer,
        format!("api/v1/activities/{activity}"),
        query,
    );
    let (status, body, code) = match show_inner(peer, activity, request_id).await {
        Ok(answer) => answer,
        Err(e) => {
            tracing::error!(error = %e, "activity:show failed");
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        }
    };
    audit.finish(status.as_u16(), code).await;
    (status, body)
}

async fn show_inner(
    peer: SocketAddr,
    activity: String,
    request_id: &str,
) -> laravel::Result<Answer> {
    let consumer = match active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(denied) => return Ok(denied),
    };

    let Some(row) = find_activity(activity).await? else {
        return Ok(missing_activity());
    };
    if let Some(denied) = gateway_access(&consumer).await? {
        return Ok(denied);
    }
    Ok(show_activity(&row, request_id))
}

fn missing_activity() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!({}),
    )
}

fn show_activity(row: &ActivityRow, request_id: &str) -> Answer {
    (
        StatusCode::OK,
        json!({"data": activity_data(row), "meta": {"request_id": request_id}}),
        None,
    )
}

/// The private Activity listener accepts only requests already authorized and audited by PHP.
pub async fn from_gateway(Path(activity): Path<String>, headers: HeaderMap) -> Response {
    let request_id = request_id(&headers);
    let result = find_activity(activity).await.map(|row| match row {
        Some(row) => show_activity(&row, &request_id),
        None => missing_activity(),
    });
    gateway_response("activity:show", &request_id, result)
}

pub fn gateway_response(
    command: &str,
    request_id: &str,
    result: laravel::Result<Answer>,
) -> Response {
    let (status, body, _) = result.unwrap_or_else(|e| {
        tracing::error!(error = %e, command, "Activity read failed");
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "gateway.unhandled",
            "The gateway could not complete the request.",
            json!({}),
        )
    });
    respond(status, request_id, body)
}

async fn find_activity(activity: String) -> laravel::Result<Option<ActivityRow>> {
    // Implicit binding: Activity::where('id', $value)->first(), so a non-numeric value simply finds nothing.
    gateway_db()?
        .query(
            "select id, request_id, command, caller_node_id, target_node_id, caller_ip, status, duration_ms, exit_code,
                    error_code, subject_type, subject_id, properties, created_at from activity_log where id = ? limit 1",
        )
        .bind(activity)
        .select_one_as::<ActivityRow>()
        .await
}

/// RequireActiveWireGuardPeer: the active Node at the peer address, or the 403 answer.
pub async fn active_peer(peer: SocketAddr) -> laravel::Result<Result<NodeRow, Answer>> {
    let consumer = gateway_db()?
        .query("select id, name from nodes where wireguard_ip = ? and status = 'active' limit 1")
        .bind(peer.ip().to_canonical().to_string())
        .select_one_as::<NodeRow>()
        .await?;
    Ok(consumer.ok_or_else(unknown_peer))
}

pub(crate) async fn active_caller(id: i64) -> laravel::Result<Result<NodeRow, Answer>> {
    let caller = gateway_db()?
        .query("select id, name from nodes where id = ? and status = 'active'")
        .bind(id)
        .select_one_as::<NodeRow>()
        .await?;
    Ok(caller.ok_or_else(unknown_peer))
}

fn unknown_peer() -> Answer {
    error(
        StatusCode::FORBIDDEN,
        "peer.identity_unknown",
        "Active WireGuard peer identity required.",
        json!({}),
    )
}

/// RequireNodeAccess with ServingNode::Gateway: None when allowed, else the 403 answer.
pub async fn gateway_access(consumer: &NodeRow) -> laravel::Result<Option<Answer>> {
    gateway_nodes_access(consumer).await
}

/// ServingNodeResolver::gateway() and the RequireNodeAccess loop over it: exactly one active Gateway node, which the
/// consumer must be allowed to reach; else the 403 answer (serving node null when there is not exactly one).
pub async fn gateway_nodes_access(consumer: &NodeRow) -> laravel::Result<Option<Answer>> {
    let gateways = gateway_db()?
        .query(
            "select n.id, n.name from nodes n where n.status = 'active' and exists (select 1 from node_roles r
               where r.node_id = n.id and r.role = 'gateway' and r.status = 'active') order by n.id limit 2",
        )
        .select_as::<NodeRow>()
        .await?;
    let consumer_ref = json!({"id": consumer.id, "name": consumer.name});
    if gateways.len() != 1 {
        return Ok(Some(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({"consumer_node": consumer_ref, "serving_node": null}),
        )));
    }
    let gateway = &gateways[0];
    target_access(consumer, gateway.id, &gateway.name).await
}

/// RequireNodeAccess for a route with one identified serving Node.
pub async fn target_access(
    caller: &NodeRow,
    target_id: i64,
    target_name: &str,
) -> laravel::Result<Option<Answer>> {
    Ok((!allows_serving(caller.id, target_id).await?).then(|| {
        error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({
                "consumer_node": {"id": caller.id, "name": caller.name},
                "serving_node": {"id": target_id, "name": target_name}
            }),
        )
    }))
}

/// NodeAccessAuthorizer::allows(consumer, serving), for a consumer already found active. Ids come typed (i64) from
/// their rows, so a value of another type fails the row decode and the request answers 500 rather than granting access.
///
/// Control-plane authority (the active Gateway node, or the remembered serving host), then Gateway authority (an edge
/// to the active Gateway), then an edge to the serving node itself.
pub async fn allows_serving(consumer: i64, serving: i64) -> laravel::Result<bool> {
    if consumer <= 0 || serving <= 0 {
        return Ok(false);
    }
    if has_gateway_authority(consumer).await? {
        return Ok(true);
    }
    has_direct_edge(consumer, serving).await
}

/// Gateway authority for an active caller, independent of any particular target Node.
pub async fn has_gateway_authority(consumer: i64) -> laravel::Result<bool> {
    let gateway_role = gateway_db()?
        .query("select null as value from node_roles where node_id = ? and role = 'gateway' and status = 'active' limit 1")
        .bind(consumer)
        .select_one_as::<One>()
        .await?;
    if gateway_role.is_some() {
        return Ok(true); // isGatewayNode(): the consumer is active (checked by the caller) with an active gateway role
    }
    // GatewayServingHost::nodeId(): the Gateway-scope (scope_id 0) setting, a canonical positive decimal. An encrypted
    // (is_secret) value is not decrypted here, so it grants nothing: fails closed where PHP would decrypt it.
    let host = gateway_db()?
        .query("select value from settings where scope_type = 'gateway' and scope_id = 0 and key = 'gateway.serving_node_id' and is_secret = 0 limit 1")
        .select_one_as::<One>()
        .await?
        .and_then(|row| row.value)
        .filter(|v| v.as_bytes().first().is_some_and(|b| (b'1'..=b'9').contains(b)) && v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse::<i64>().ok());
    if host == Some(consumer) {
        return Ok(true);
    }
    // NodeAccessAuthorizer::activeGatewayId(): the first active Node with an active gateway role, by id (no
    // exactly-one check; that check belongs to ServingNodeResolver::gateway()).
    let active_gateway = gateway_db()?
        .query(
            "select n.id, n.name from nodes n where n.status = 'active' and exists (select 1 from node_roles r
               where r.node_id = n.id and r.role = 'gateway' and r.status = 'active') order by n.id limit 1",
        )
        .select_one_as::<NodeRow>()
        .await?;
    match active_gateway {
        Some(gateway) => has_direct_edge(consumer, gateway.id).await,
        None => Ok(false),
    }
}

async fn has_direct_edge(consumer: i64, serving: i64) -> laravel::Result<bool> {
    let edge = gateway_db()?
        .query("select null as value from node_access where consumer_node_id = ? and serving_node_id = ? limit 1")
        .bind(consumer)
        .bind(serving)
        .select_one_as::<One>()
        .await?;
    Ok(edge.is_some())
}

/// ActivityData::fromModel()->toArray(), with the properties sanitizer.
pub fn activity_data(row: &ActivityRow) -> Value {
    let subject_type = match row.subject_type.as_deref() {
        Some("App\\Models\\Node") => json!("node"),
        Some("App\\Models\\Project") => json!("project"),
        Some("instance") => json!("instance"),
        Some("App\\Models\\Process") => json!("process"),
        Some("App\\Models\\FirewallRule") => json!("firewall_rule"),
        Some("App\\Models\\Tool") => json!("tool"),
        _ => Value::Null,
    };
    let properties =
        crate::sanitizer::activity_properties(row.properties.as_deref().unwrap_or("[]"));
    // created_at is stored as "Y-m-d H:i:s" in UTC; PHP formats it with DateTimeInterface::ATOM.
    let occurred_at = row.created_at.as_deref().map_or_else(String::new, |c| {
        format!("{}+00:00", c.replacen(' ', "T", 1))
    });
    json!({
        "id": row.id, "request_id": row.request_id, "command": row.command,
        "caller_node_id": row.caller_node_id, "target_node_id": row.target_node_id, "caller_ip": row.caller_ip,
        "status": row.status, "duration_ms": row.duration_ms, "exit_code": row.exit_code,
        "error_code": row.error_code, "subject_type": subject_type, "subject_id": row.subject_id,
        "properties": properties, "occurred_at": occurred_at,
    })
}
