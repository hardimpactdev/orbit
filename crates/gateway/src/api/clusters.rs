//! The cluster family: `cluster:create`, `list`, `show`, `update`, `destroy`, `activate`, `deactivate`,
//! `cluster:node:add`, `cluster:node:remove`, `cluster:router:set` and `cluster:router:unset`, and `gateway:trust`
//! (`GET /ca/root`, the Orbit root CA every node and machine trusts).
//!
//! Paths, fields, rules and error codes follow Orbit's `routes/api/cluster.php`, `StoreClusterRequest`,
//! `UpdateClusterRequest`, `ClusterDestructiveRequest` (`force: true` for detach and Router unset) and the
//! `docs/cli/cluster` pages. A change that moves no traffic (an inactive Cluster, a name) is recorded at once and
//! answers 200 with the Cluster; one that moves Routes answers 202 with its Operation
//! ([`crate::operations::clusters`]). Every node change runs Gateway → NATS → agent.
//!
//! Not ported: Node TLDs and their conflicts (`node.tld_*`, `cluster.tld_conflict`: Omega nodes have no TLD), the
//! 30-second wait before `cluster.router_busy` (refused at once), node access grants (bearer authentication), the
//! `ingress` role (slice 6), LAN firewall rules (the Router admits its sources in its own sites), and generated Route
//! domains (Omega Routes have explicit domains, so a TLD names the zone the Router answers, not new domains).

use axum::{
    Json,
    body::Bytes,
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, accepted, data};
use crate::{
    AppState, ca,
    db::{
        self,
        clusters::{self as cdb, Cluster, Fields},
    },
    operations::{self, clusters as jobs},
    private_dns::{self, is_cluster_route},
};

pub fn routes(route: &mut Router) {
    route.get("/clusters", list);
    route.post("/clusters", create);
    route.get("/clusters/{cluster}", show);
    route.patch("/clusters/{cluster}", update);
    route.delete("/clusters/{cluster}", destroy);
    route.post("/clusters/{cluster}/activate", activate);
    route.post("/clusters/{cluster}/deactivate", deactivate);
    route.put("/clusters/{cluster}/nodes/{node}", node_add);
    route.delete("/clusters/{cluster}/nodes/{node}", node_remove);
    route.put("/clusters/{cluster}/router/{node}", router_set);
    route.delete("/clusters/{cluster}/router", router_unset);
    route.get("/ca/root", ca_root);
}

/// Names a Cluster TLD may not cover: Orbit's private space.
const RESERVED_TLDS: [&str; 1] = ["orbit"];

pub fn view(c: &Cluster) -> Value {
    json!({
        "id": c.id,
        "name": c.name,
        "tld": c.tld,
        "state": c.state,
        "router": c.router,
        "router_status": c.router_status,
        "retiring_router": c.retiring_router,
        "old_orbit": c.old_orbit_upstream.as_ref().zip(c.tld.as_ref()).map(|(upstream, tld)| {
            json!({"domain": format!("*.old.{tld}"), "upstream": upstream})
        }),
        "nodes": c.nodes,
        "transition": c.transition,
        "created_at": c.created_at,
        "updated_at": c.updated_at,
    })
}

fn cluster_data(c: &Cluster) -> Json<Value> {
    data(view(c))
}

/// 200 with the Cluster and why nothing ran, as Orbit's `Skipped — ... (<code>)`.
fn skipped(c: &Cluster, code: &str) -> Json<Value> {
    Json(json!({"data": view(c), "meta": {"skipped": code}}))
}

async fn find(id: &str) -> ApiResult<Cluster> {
    let missing = || ApiError::not_found(format!("cluster {id} not found"));
    let id: i64 = id.parse().ok().filter(|id| *id > 0).ok_or_else(missing)?;
    cdb::get(id).await?.ok_or_else(missing)
}

async fn find_node(name: &str) -> ApiResult<db::Node> {
    db::get_node(name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {name} not found")))
}

/// A JSON object body with only `allowed` keys; an empty body is an empty object.
fn object(body: &[u8], allowed: &[&str]) -> ApiResult<Map<String, Value>> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    let Value::Object(map) =
        serde_json::from_slice(body).map_err(|e| ApiError::validation(format!("body: {e}")))?
    else {
        return Err(ApiError::validation("body: must be a JSON object"));
    };
    if let Some(key) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(ApiError::validation(format!(
            "body: unknown field {key}; fields are {}",
            allowed.join(", ")
        )));
    }
    Ok(map)
}

/// `ClusterDestructiveRequest`: `force` must be `true`.
fn require_force(body: &[u8]) -> ApiResult<()> {
    match object(body, &["force"])?.get("force") {
        Some(Value::Bool(true)) => Ok(()),
        _ => Err(ApiError::validation("The force field must be true.")),
    }
}

/// Orbit's `ClusterTld`: one lowercase DNS label (trimmed and lowercased first) that covers no private name. An
/// empty value is no TLD.
pub fn normalize_tld(tld: &str) -> Result<Option<String>, String> {
    let tld = tld.trim().to_lowercase();
    if tld.is_empty() {
        return Ok(None);
    }
    let label_ok = tld.len() <= 63
        && !tld.starts_with('-')
        && !tld.ends_with('-')
        && tld
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !label_ok || RESERVED_TLDS.contains(&tld.as_str()) {
        return Err("The tld field must be one DNS label that covers no private names.".into());
    }
    Ok(Some(tld))
}

/// `host:port` of the old Orbit's Caddy: an IPv4 address or a DNS name, and a port.
fn valid_upstream(upstream: &str) -> bool {
    let Some((host, port)) = upstream.rsplit_once(':') else {
        return false;
    };
    let host_ok = host.parse::<std::net::Ipv4Addr>().is_ok()
        || super::routes::normalize_domain(host).as_deref() == Some(host) && !host.starts_with('*');
    host_ok && port.parse::<u16>().is_ok_and(|p| p > 0)
}

/// The create or update fields of a body, over `current`.
async fn fields(body: &Map<String, Value>, current: Option<&Cluster>) -> ApiResult<Fields> {
    let mut f = Fields {
        name: current.map(|c| c.name.clone()).unwrap_or_default(),
        tld: current.and_then(|c| c.tld.clone()),
        old_orbit_upstream: current.and_then(|c| c.old_orbit_upstream.clone()),
    };
    match body.get("name") {
        None if current.is_none() => {
            return Err(ApiError::validation("The name field is required."));
        }
        None => {}
        Some(Value::String(name)) if !name.trim().is_empty() && name.chars().count() <= 255 => {
            f.name = name.trim().to_owned();
        }
        Some(_) => {
            return Err(ApiError::validation(
                "The name field must be a string of 1 to 255 characters.",
            ));
        }
    }
    match body.get("tld") {
        None => {}
        Some(Value::Null) => f.tld = None,
        Some(Value::String(tld)) => f.tld = normalize_tld(tld).map_err(ApiError::validation)?,
        Some(_) => return Err(ApiError::validation("The tld field must be a string.")),
    }
    match body.get("old_orbit_upstream") {
        None => {}
        Some(Value::Null) => f.old_orbit_upstream = None,
        Some(Value::String(u)) if u.is_empty() => f.old_orbit_upstream = None,
        Some(Value::String(u)) if valid_upstream(u) => f.old_orbit_upstream = Some(u.clone()),
        Some(_) => {
            return Err(ApiError::validation(
                "The old_orbit_upstream field must be host:port of the old Orbit's Caddy.",
            ));
        }
    }
    if f.old_orbit_upstream.is_some() && f.tld.is_none() {
        return Err(ApiError::validation(
            "The old_orbit_upstream field needs a tld: the old Orbit's names are *.old.<tld>.",
        ));
    }
    let except = current.map(|c| c.id);
    if cdb::name_taken(&f.name, except).await? {
        return Err(ApiError::validation("The name has already been taken."));
    }
    if let Some(tld) = &f.tld
        && cdb::tld_taken(tld, except).await?
    {
        return Err(ApiError::validation("The tld has already been taken."));
    }
    Ok(f)
}

async fn list() -> ApiResult {
    Ok(data(
        cdb::list().await?.iter().map(view).collect::<Vec<_>>(),
    ))
}

async fn show(Path(id): Path<String>) -> ApiResult {
    Ok(cluster_data(&find(&id).await?))
}

async fn create(body: Bytes) -> ApiResult<Response> {
    let body = object(&body, &["name", "tld", "old_orbit_upstream"])?;
    let c = super::transaction(async || {
        let f = fields(&body, None).await?;
        let id = cdb::insert(&f, Utc::now()).await?;
        Ok(cdb::get(id).await?)
    })
    .await?
    .ok_or_else(|| ApiError::not_found("cluster not found"))?;
    Ok((StatusCode::CREATED, cluster_data(&c)).into_response())
}

/// Refuses a Cluster another cluster Operation is changing.
async fn refuse_busy(c: &Cluster) -> ApiResult<()> {
    if let Some(kind) = cdb::running_operation(c.id).await? {
        return Err(ApiError::conflict(
            "cluster.router_busy",
            format!("another Cluster change ({kind}) runs on cluster {}", c.id),
        ));
    }
    Ok(())
}

/// What a move onto the Router needs: the Orbit root CA to sign with, and a vpn node to answer the names.
async fn require_serving_tools(state: &AppState) -> ApiResult<()> {
    if ca::root_certificate().await?.is_none() {
        return Err(ApiError::conflict(
            ca::code::UNAVAILABLE,
            "no Orbit root CA is stored; load it with `orbit-gateway ca:import`",
        ));
    }
    let fleet = private_dns::Fleet::load().await?;
    if let Err(e) = fleet.hub() {
        let message = e.split_once(": ").map_or(e.as_str(), |(_, m)| m).to_owned();
        return Err(ApiError::conflict("private_dns.unavailable", message));
    }
    let _ = state;
    Ok(())
}

/// Whether any member of `plan` serves a Route that `plan` would move onto a Router.
async fn would_move_routes(plan: &Cluster) -> ApiResult<bool> {
    let mut probe = plan.clone();
    probe.state = cdb::state::ACTIVE.into();
    probe.router = Some(String::new());
    probe.router_status = Some("active".into());
    Ok(cdb::private_routes()
        .await?
        .iter()
        .any(|r| is_cluster_route(r, &probe)))
}

/// Records a cluster Operation and its transition in one transaction after the busy check, then runs its job.
async fn start(
    state: &AppState,
    c: &Cluster,
    node: &str,
    kind: &'static str,
    input: Value,
    transition: Option<String>,
) -> ApiResult<Response> {
    let id = c.id;
    let op = super::transaction(async || {
        if let Some(kind) = cdb::running_operation(id).await? {
            return Err(ApiError::conflict(
                "cluster.router_busy",
                format!("another Cluster change ({kind}) runs on cluster {id}"),
            ));
        }
        if let Some(t) = &transition {
            cdb::set_transition(id, Some(t)).await?;
        }
        Ok(operations::record(node, kind, input.clone()).await?)
    })
    .await?;
    let job = jobs::job(state.clone(), kind, &op.input)
        .ok_or_else(|| ApiError::validation("the Operation input is incomplete"))?;
    operations::run(state, op.clone(), move |_| job);
    Ok(accepted(op))
}

async fn update(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let c = find(&id).await?;
    let body = object(&body, &["name", "tld", "old_orbit_upstream"])?;
    if body.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "cluster.update_required",
            "Give at least one of name, tld or old_orbit_upstream.",
        ));
    }
    let f = fields(&body, Some(&c)).await?;
    let moves = f.tld != c.tld || f.old_orbit_upstream != c.old_orbit_upstream;
    let unfinished = c.transition.as_deref() == Some("update");
    if f.name == c.name && !moves && !unfinished {
        return Ok(skipped(&c, "cluster.update_unchanged").into_response());
    }
    if !c.is_active() || c.serving_router().is_none() || (!moves && !unfinished) {
        refuse_busy(&c).await?;
        if c.is_active() && f.tld.is_some() && c.serving_router().is_none() {
            return Err(ApiError::conflict(
                "cluster.router_required",
                "an active Cluster with a TLD needs an active Router",
            ));
        }
        cdb::update(c.id, &f, Utc::now()).await?;
        return Ok(cluster_data(&find(&id).await?).into_response());
    }
    require_serving_tools(&state).await?;
    let router = c.serving_router().unwrap_or_default().to_owned();
    start(
        &state,
        &c,
        &router,
        jobs::UPDATE,
        json!({"cluster_id": c.id, "name": f.name, "tld": f.tld, "old_orbit_upstream": f.old_orbit_upstream}),
        Some("update".into()),
    )
    .await
}

async fn destroy(Path(id): Path<String>) -> ApiResult {
    let c = find(&id).await?;
    refuse_busy(&c).await?;
    if !c.nodes.is_empty() {
        return Err(ApiError::conflict(
            "cluster.not_empty",
            format!(
                "cluster {} still has member nodes: {}",
                c.id,
                c.nodes.join(", ")
            ),
        ));
    }
    cdb::delete(c.id).await?;
    Ok(cluster_data(&c))
}

async fn activate(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let c = find(&id).await?;
    refuse_busy(&c).await?;
    let Some(router) = c.serving_router().map(str::to_owned) else {
        if c.tld.is_some() {
            return Err(ApiError::conflict(
                "cluster.router_required",
                "the Cluster has a TLD but no active Router",
            ));
        }
        if would_move_routes(&c).await? {
            return Err(ApiError::conflict(
                "route.router_required",
                "the members serve Routes that would take Cluster scope, and the Cluster has no active Router",
            ));
        }
        cdb::set_state(c.id, cdb::state::ACTIVE, Utc::now()).await?;
        return Ok(cluster_data(&find(&id).await?).into_response());
    };
    require_serving_tools(&state).await?;
    start(
        &state,
        &c,
        &router,
        jobs::ACTIVATE,
        json!({"cluster_id": c.id}),
        Some("activate".into()),
    )
    .await
}

async fn deactivate(state: Inject<AppState>, Path(id): Path<String>) -> ApiResult<Response> {
    let c = find(&id).await?;
    if !c.is_active() && c.transition.as_deref() != Some("deactivate") {
        return Ok(skipped(&c, "cluster.state_unchanged").into_response());
    }
    refuse_busy(&c).await?;
    let Some(router) = c.serving_router().map(str::to_owned) else {
        cdb::set_state(c.id, cdb::state::INACTIVE, Utc::now()).await?;
        cdb::set_transition(c.id, None).await?;
        return Ok(cluster_data(&find(&id).await?).into_response());
    };
    require_serving_tools(&state).await?;
    start(
        &state,
        &c,
        &router,
        jobs::DEACTIVATE,
        json!({"cluster_id": c.id}),
        Some("deactivate".into()),
    )
    .await
}

async fn node_add(
    state: Inject<AppState>,
    Path((id, node)): Path<(String, String)>,
) -> ApiResult<Response> {
    let c = find(&id).await?;
    let n = find_node(&node).await?;
    if let Some(other) = cdb::cluster_of(&n.name).await?
        && other != c.id
    {
        return Err(ApiError::conflict(
            "cluster.membership_conflict",
            format!("node {node} already belongs to cluster {other}"),
        ));
    }
    if let Some(ip) = &n.lan_ip
        && let Some(holder) = cdb::lan_ip_holder(ip, &n.name, Some(c.id)).await?
    {
        return Err(ApiError::conflict(
            "cluster.lan_ip_conflict",
            format!("node {holder} of the Cluster already has the LAN address {ip}"),
        ));
    }
    refuse_busy(&c).await?;
    let member = c.nodes.contains(&n.name);
    let mut plan = c.clone();
    if !member {
        plan.nodes.push(n.name.clone());
    }
    if !c.is_active() || c.serving_router().is_none() {
        if c.is_active() && would_move_routes(&plan).await? {
            return Err(ApiError::conflict(
                "route.router_required",
                format!(
                    "node {node} serves Routes that would take Cluster scope, and the Cluster has no active Router"
                ),
            ));
        }
        cdb::add_member(c.id, &n.name, Utc::now()).await?;
        return Ok(cluster_data(&find(&id).await?).into_response());
    }
    require_serving_tools(&state).await?;
    start(
        &state,
        &c,
        &n.name,
        jobs::NODE_ADD,
        json!({"cluster_id": c.id, "node": n.name}),
        Some(format!("node_add:{}", n.name)),
    )
    .await
}

async fn node_remove(
    state: Inject<AppState>,
    Path((id, node)): Path<(String, String)>,
    body: Bytes,
) -> ApiResult<Response> {
    let c = find(&id).await?;
    require_force(&body)?;
    let n = find_node(&node).await?;
    let unfinished = c.transition.as_deref() == Some(&format!("node_remove:{}", n.name));
    if !c.nodes.contains(&n.name) && !unfinished {
        return Err(ApiError::conflict(
            "cluster.membership_missing",
            format!("node {node} does not belong to cluster {}", c.id),
        ));
    }
    if c.router.as_deref() == Some(n.name.as_str())
        || c.retiring_router.as_deref() == Some(n.name.as_str())
    {
        return Err(ApiError::conflict(
            "cluster.router_detach_forbidden",
            format!("node {node} is the Cluster's Router; clear the Router first"),
        ));
    }
    refuse_busy(&c).await?;
    if !c.is_active() || c.serving_router().is_none() {
        cdb::remove_member(c.id, &n.name).await?;
        cdb::set_transition(c.id, None).await?;
        return Ok(cluster_data(&find(&id).await?).into_response());
    }
    require_serving_tools(&state).await?;
    start(
        &state,
        &c,
        &n.name,
        jobs::NODE_REMOVE,
        json!({"cluster_id": c.id, "node": n.name}),
        Some(format!("node_remove:{}", n.name)),
    )
    .await
}

async fn router_set(
    state: Inject<AppState>,
    Path((id, node)): Path<(String, String)>,
) -> ApiResult<Response> {
    let c = find(&id).await?;
    let n = find_node(&node).await?;
    if !c.nodes.contains(&n.name) || n.platform != "linux" {
        return Err(ApiError::conflict(
            "cluster.router_node_invalid",
            format!("node {node} is not a Linux member of cluster {}", c.id),
        ));
    }
    if n.wireguard_ip.is_none() {
        return Err(ApiError::conflict(
            "cluster.router_node_invalid",
            format!(
                "node {node} has no WireGuard address, which private DNS answers the Cluster's names with"
            ),
        ));
    }
    refuse_busy(&c).await?;
    if c.retiring_router.is_some() && c.router.as_deref() != Some(n.name.as_str()) {
        return Err(ApiError::conflict(
            "cluster.router_transition_conflict",
            format!(
                "the replacement of {} is unfinished; set {} again to finish it",
                c.retiring_router.as_deref().unwrap_or_default(),
                c.router.as_deref().unwrap_or_default()
            ),
        ));
    }
    if c.serving_router() == Some(n.name.as_str()) && c.retiring_router.is_none() {
        return Ok(skipped(&c, "cluster.router_unchanged").into_response());
    }
    if ca::root_certificate().await?.is_none() {
        return Err(ApiError::conflict(
            ca::code::UNAVAILABLE,
            "no Orbit root CA is stored; load it with `orbit-gateway ca:import`",
        ));
    }
    if c.is_active() {
        require_serving_tools(&state).await?;
    }
    start(
        &state,
        &c,
        &n.name,
        jobs::ROUTER_SET,
        json!({"cluster_id": c.id, "node": n.name}),
        None,
    )
    .await
}

async fn router_unset(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let c = find(&id).await?;
    require_force(&body)?;
    let Some(router) = c.router.clone() else {
        return Ok(skipped(&c, "cluster.router_unchanged").into_response());
    };
    if c.is_active() && c.tld.is_some() {
        return Err(ApiError::conflict(
            "cluster.active_router_required",
            "the Cluster is active with a TLD; deactivate it or remove its TLD first",
        ));
    }
    if c.is_active() && would_move_routes(&c).await? {
        return Err(ApiError::conflict(
            "cluster.routes_require_router",
            "the Cluster's Routes are served through its Router; deactivate it first",
        ));
    }
    refuse_busy(&c).await?;
    start(
        &state,
        &c,
        &router,
        jobs::ROUTER_UNSET,
        json!({"cluster_id": c.id, "node": router}),
        None,
    )
    .await
}

/// `gateway:trust`: the Orbit root CA certificate (public), for a machine to trust.
async fn ca_root() -> ApiResult {
    let certificate = ca::root_certificate()
        .await?
        .ok_or_else(|| ApiError::not_found("no Orbit root CA is stored"))?;
    let sha256 = cdb::authority_sha256().await?;
    Ok(data(json!({"certificate": certificate, "sha256": sha256})))
}
