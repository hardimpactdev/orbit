//! Cluster records, Router transitions, and Node membership.

use std::net::Ipv4Addr;

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Path},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use serde_json::{Map, Value, json};

use super::{Api, ApiError, ApiResult, data, decode_unique_json, transaction};
use crate::{
    AppState,
    db::{
        self,
        clusters::{self, Cluster, Fields, Membership, State},
        idempotency::ClusterKey,
    },
    locks::{Claim, Key, ResourceKind},
    operations::{self, clusters as jobs},
    realtime::{self, ClusterChange},
};

pub fn routes(route: &mut Api<'_>) {
    route.post("cluster:create", "/clusters", create);
    route.get("cluster:list", "/clusters", list);
    route.get("cluster:show", "/clusters/{cluster}", show);
    route.patch("cluster:update", "/clusters/{cluster}", update);
    route.delete("cluster:destroy", "/clusters/{cluster}", destroy);
    route.post("cluster:activate", "/clusters/{cluster}/activate", activate);
    route.post(
        "cluster:deactivate",
        "/clusters/{cluster}/deactivate",
        deactivate,
    );
    route.put(
        "cluster:node:add",
        "/clusters/{cluster}/nodes/{node}",
        node_add,
    );
    route.delete(
        "cluster:node:remove",
        "/clusters/{cluster}/nodes/{node}",
        node_remove,
    );
    route.put(
        "cluster:router:set",
        "/clusters/{cluster}/router/{node}",
        router_set,
    );
    route.delete(
        "cluster:router:unset",
        "/clusters/{cluster}/router",
        router_unset,
    );
}

const FIELDS: &[&str] = &["name", "tld", "old_orbit_upstream"];

fn object(body: &[u8], allowed: &[&str]) -> ApiResult<Map<String, Value>> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    let Some(Value::Object(fields)) = decode_unique_json(body) else {
        return Err(ApiError::validation(
            "body",
            "Expected a JSON object with unique fields.",
        ));
    };
    if fields.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(ApiError::validation("body", "Unknown field."));
    }
    Ok(fields)
}

fn fields(body: &Map<String, Value>, current: Option<&Cluster>) -> ApiResult<Fields> {
    let mut fields = current.map(Fields::from).unwrap_or_default();
    if let Some(name) = body.get("name") {
        let name = name.as_str().map(str::trim).filter(|name| {
            !name.is_empty() && name.chars().count() <= 255 && !name.chars().any(char::is_control)
        });
        fields.name = name
            .ok_or_else(|| {
                ApiError::validation(
                    "name",
                    "Use 1 to 255 characters without control characters.",
                )
            })?
            .to_owned();
    } else if current.is_none() {
        return Err(ApiError::validation("name", "The name field is required."));
    }
    if let Some(value) = body.get("tld") {
        fields.tld = match value {
            Value::Null => None,
            Value::String(tld) if tld.trim().is_empty() => None,
            Value::String(tld) => {
                let tld = tld.trim().to_ascii_lowercase();
                if tld == "orbit" || !crate::validation::domain::valid_dns_label(&tld) {
                    return Err(ApiError::validation(
                        "tld",
                        "Use one DNS label other than orbit.",
                    ));
                }
                Some(tld)
            }
            _ => return Err(ApiError::validation("tld", "Expected a string or null.")),
        };
    }
    if let Some(value) = body.get("old_orbit_upstream") {
        fields.old_orbit_upstream = match value {
            Value::Null => None,
            Value::String(upstream) if upstream.is_empty() => None,
            Value::String(upstream) if valid_upstream(upstream) => Some(upstream.clone()),
            _ => {
                return Err(ApiError::validation(
                    "old_orbit_upstream",
                    "Use an IPv4 address or a DNS name followed by a port.",
                ));
            }
        };
    }
    if fields.old_orbit_upstream.is_some() && fields.tld.is_none() {
        return Err(ApiError::validation(
            "old_orbit_upstream",
            "The upstream requires a TLD.",
        ));
    }
    Ok(fields)
}

fn valid_upstream(upstream: &str) -> bool {
    let Some((host, port)) = upstream.rsplit_once(':') else {
        return false;
    };
    let host_ok = host.parse::<Ipv4Addr>().is_ok()
        || crate::validation::domain::normalize_domain(host).as_deref() == Some(host);
    host_ok
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port > 0)
}

async fn check_unique(fields: &Fields, except: Option<i64>) -> ApiResult<()> {
    match clusters::conflicts(fields, except).await? {
        (true, _) => Err(ApiError::validation(
            "name",
            "The name has already been taken.",
        )),
        (_, true) => Err(ApiError::validation(
            "tld",
            "The TLD has already been taken.",
        )),
        _ => Ok(()),
    }
}

fn cluster_id(raw: &str) -> ApiResult<i64> {
    raw.parse()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| ApiError::not_found("Cluster not found."))
}

async fn find(id: i64) -> ApiResult<Cluster> {
    clusters::get(id)
        .await?
        .ok_or_else(|| ApiError::not_found("Cluster not found."))
}

async fn find_node(node: &str) -> ApiResult<Membership> {
    clusters::membership(node)
        .await?
        .ok_or_else(|| ApiError::not_found("Node not found."))
}

fn claim(state: &AppState, id: i64, node: Option<&str>) -> ApiResult<Claim> {
    let keys = std::iter::once(Key::new(ResourceKind::Cluster, id.to_string()))
        .chain(node.map(|node| Key::new(ResourceKind::Node, node)));
    state.locks.try_claim(keys).map_err(|key| match key.0 {
        ResourceKind::Node => {
            ApiError::conflict("node.busy", "Another change is running on the Node.")
        }
        _ => ApiError::conflict(
            "cluster.router_busy",
            "Another change is running on the Cluster.",
        ),
    })
}

async fn mutate(
    receipt: Option<Extension<ClusterKey>>,
    work: impl AsyncFnOnce() -> ApiResult<Json<Value>>,
) -> ApiResult {
    transaction(async || {
        let response = work().await?;
        if let Some(Extension(key)) = receipt {
            key.save(&response.0).await?;
        }
        Ok(response)
    })
    .await
}

async fn changed(id: i64, change: ClusterChange) -> ApiResult {
    let cluster = find(id).await?;
    realtime::cluster_changed(&cluster, change).await?;
    crate::vpn::refresh_after_commit().await?;
    Ok(data(cluster))
}

fn skipped(cluster: Cluster, code: &str) -> Json<Value> {
    Json(json!({"data": cluster, "meta": {"skipped": code}}))
}

async fn list() -> ApiResult {
    Ok(data(clusters::list().await?))
}

async fn show(Path(id): Path<String>) -> ApiResult {
    Ok(data(find(cluster_id(&id)?).await?))
}

async fn create(
    receipt: Option<Extension<ClusterKey>>,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let fields = fields(&object(&body, FIELDS)?, None)?;
    // The writer transaction serializes name and TLD admission before a Cluster id exists.
    let response = mutate(receipt, async || {
        check_unique(&fields, None).await?;
        let id = clusters::insert(&fields, Utc::now()).await?;
        changed(id, ClusterChange::Created).await
    })
    .await?;
    Ok((StatusCode::CREATED, response))
}

async fn update(
    state: Inject<AppState>,
    Path(id): Path<String>,
    receipt: Option<Extension<ClusterKey>>,
    body: Bytes,
) -> ApiResult {
    let id = cluster_id(&id)?;
    let _held = claim(&state, id, None)?;
    mutate(receipt, async || {
        let cluster = find(id).await?;
        if cluster
            .router_status
            .as_deref()
            .is_some_and(|status| status != "active")
        {
            return Err(transition_conflict());
        }
        let body = object(&body, FIELDS)?;
        if body.is_empty() {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "cluster.update_required",
                "Give at least one of name, tld or old_orbit_upstream.",
            ));
        }
        let fields = fields(&body, Some(&cluster))?;
        let previous = Fields::from(&cluster);
        if fields == previous {
            return Ok(skipped(cluster, "cluster.update_unchanged"));
        }
        check_unique(&fields, Some(id)).await?;
        if cluster.state == State::Active
            && (fields.tld != previous.tld
                || fields.old_orbit_upstream != previous.old_orbit_upstream)
        {
            refuse_router_change(&cluster)?;
            require_no_tld(fields.tld.as_deref())?;
        }
        clusters::update(id, &fields, Utc::now()).await?;
        changed(id, ClusterChange::Updated).await
    })
    .await
}

async fn destroy(
    state: Inject<AppState>,
    Path(id): Path<String>,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult {
    let id = cluster_id(&id)?;
    let _held = claim(&state, id, None)?;
    mutate(receipt, async || {
        let cluster = find(id).await?;
        if !cluster.nodes.is_empty() {
            return Err(ApiError::conflict(
                "cluster.not_empty",
                "The Cluster still has member Nodes.",
            ));
        }
        refuse_router_change(&cluster)?;
        clusters::delete(id).await?;
        realtime::cluster_changed(&cluster, ClusterChange::Deleted).await?;
        crate::vpn::refresh_after_commit().await?;
        Ok(data(cluster))
    })
    .await
}

fn refuse_router_change(cluster: &Cluster) -> ApiResult<()> {
    if cluster.has_router() {
        return Err(ApiError::conflict(
            "cluster.router_change_required",
            "This change requires Cluster Router coordination.",
        ));
    }
    Ok(())
}

fn require_no_tld(tld: Option<&str>) -> ApiResult<()> {
    if tld.is_some() {
        return Err(ApiError::conflict(
            "cluster.router_required",
            "An active Cluster with a TLD needs an active Router.",
        ));
    }
    Ok(())
}

async fn require_no_private_routes(id: i64, candidate: Option<&str>) -> ApiResult<()> {
    if clusters::has_private_routes(id, candidate).await? {
        return Err(ApiError::conflict(
            "route.router_required",
            "The member Nodes serve private Routes that require an active Cluster Router.",
        ));
    }
    Ok(())
}

async fn activate(
    state: Inject<AppState>,
    Path(id): Path<String>,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult<Response> {
    set_state(&state, cluster_id(&id)?, State::Active, receipt).await
}

async fn deactivate(
    state: Inject<AppState>,
    Path(id): Path<String>,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult<Response> {
    set_state(&state, cluster_id(&id)?, State::Inactive, receipt).await
}

async fn set_state(
    state: &AppState,
    id: i64,
    desired: State,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult<Response> {
    let claim = claim(state, id, None)?;
    let cluster = find(id).await?;
    let status = cluster.router_status.as_deref();
    let allowed = match desired {
        State::Active => matches!(status, None | Some("active" | "staging" | "activating")),
        State::Inactive => matches!(status, None | Some("active" | "deactivating")),
    };
    if cluster.retiring_router.is_some() || !allowed {
        return Err(transition_conflict());
    }
    if cluster.state == desired && matches!(status, None | Some("active")) {
        return skip_with_receipt(receipt, cluster, "cluster.state_unchanged").await;
    }
    if let Some(router) = cluster.router.clone() {
        let change = match desired {
            State::Active => jobs::Change::Activate,
            State::Inactive => jobs::Change::Deactivate,
        };
        return start_router(state, claim, cluster, router, change, receipt).await;
    }
    let response = mutate(receipt, async || {
        if desired == State::Active {
            require_no_tld(cluster.tld.as_deref())?;
            require_no_private_routes(id, None).await?;
        }
        clusters::set_state(id, desired, Utc::now()).await?;
        changed(id, ClusterChange::Updated).await
    })
    .await?;
    Ok(response.into_response())
}

async fn skip_with_receipt(
    receipt: Option<Extension<ClusterKey>>,
    cluster: Cluster,
    code: &str,
) -> ApiResult<Response> {
    let reply = mutate(receipt, async || Ok(skipped(cluster, code))).await?;
    Ok(reply.into_response())
}

fn transition_conflict() -> ApiError {
    ApiError::conflict(
        "cluster.router_transition_conflict",
        "Retry the unfinished Router change before starting another change.",
    )
}

async fn router_set(
    state: Inject<AppState>,
    Path((id, node)): Path<(String, String)>,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult<Response> {
    let id = cluster_id(&id)?;
    let claim = claim(&state, id, None)?;
    let cluster = find(id).await?;
    let router = super::nodes::find_node(&node).await?;
    if !cluster.nodes.contains(&node)
        || !router.agent
        || router.platform != "linux"
        || !router
            .wireguard_ip
            .as_deref()
            .is_some_and(|ip| ip.parse::<Ipv4Addr>().is_ok())
    {
        return Err(ApiError::conflict(
            "cluster.router_node_invalid",
            "The Router must be a managed Linux member with a WireGuard IPv4 address.",
        ));
    }
    let same = cluster.router.as_deref() == Some(&node);
    let allowed = match cluster.router_status.as_deref() {
        Some("staging") => cluster.retiring_router.as_deref() == Some(&node),
        Some("activating") => same,
        None | Some("active") => true,
        _ => false,
    };
    if !allowed {
        return Err(transition_conflict());
    }
    if same
        && cluster.router_status.as_deref() == Some("active")
        && cluster.retiring_router.is_none()
    {
        return skip_with_receipt(receipt, cluster, "cluster.router_unchanged").await;
    }
    start_router(&state, claim, cluster, node, jobs::Change::Set, receipt).await
}

async fn router_unset(
    state: Inject<AppState>,
    Path(id): Path<String>,
    receipt: Option<Extension<ClusterKey>>,
    body: Bytes,
) -> ApiResult<Response> {
    if object(&body, &["force"])?.get("force") != Some(&Value::Bool(true)) {
        return Err(ApiError::validation(
            "force",
            "The force field must be true.",
        ));
    }
    let id = cluster_id(&id)?;
    let claim = claim(&state, id, None)?;
    let cluster = find(id).await?;
    if cluster.retiring_router.is_some()
        || !matches!(cluster.router_status.as_deref(), None | Some("active"))
    {
        return Err(transition_conflict());
    }
    let Some(router) = cluster.router.clone() else {
        return skip_with_receipt(receipt, cluster, "cluster.router_unchanged").await;
    };
    if cluster.state == State::Active && cluster.tld.is_some() {
        return Err(ApiError::conflict(
            "cluster.active_router_required",
            "Deactivate the Cluster before clearing its Router.",
        ));
    }
    if cluster.state == State::Active && clusters::has_private_routes(id, None).await? {
        return Err(ApiError::conflict(
            "cluster.routes_require_router",
            "Deactivate the Cluster before clearing the Router for its private Routes.",
        ));
    }
    start_router(&state, claim, cluster, router, jobs::Change::Unset, receipt).await
}

async fn start_router(
    state: &AppState,
    claim: Claim,
    cluster: Cluster,
    node: String,
    change: jobs::Change,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult<Response> {
    let candidate = super::nodes::find_node(&node).await?;
    super::require_online_at_request(state, &candidate, || {
        ApiError::conflict("node.unreachable", "The Router Node is offline.")
    })?;
    let nodes = super::nodes::claim_node_operation(state, &cluster.nodes)?;
    let id = cluster.id;
    let op = transaction(async || {
        for member in &cluster.nodes {
            super::nodes::ensure_no_running_node_operation(member).await?;
            if db::node_removal::claimed(member).await? {
                return Err(ApiError::conflict(
                    "node.removing",
                    "A member Node is being removed.",
                ));
            }
        }
        if clusters::routing_busy(id, None).await? {
            return Err(ApiError::conflict(
                "cluster.router_busy",
                "A member's private Route publication is in progress.",
            ));
        }
        let op = operations::record(
            &node,
            change.kind(),
            json!({"cluster_id": id, "node": node}),
        )
        .await?;
        if let Some(Extension(key)) = receipt {
            key.save(&json!({"data": super::operations::view(op.clone())}))
                .await?;
        }
        Ok(op)
    })
    .await?;
    operations::run_held(state, op.clone(), (claim, nodes), move |state| {
        jobs::job(state, id, node, change)
    });
    Ok(super::accepted(op))
}

fn check_membership_transition(cluster: &Cluster) -> ApiResult<()> {
    let status = cluster.router_status.as_deref();
    if cluster.retiring_router.is_some()
        || !matches!(status, None | Some("active"))
        || (cluster.has_router() && status != Some("active"))
    {
        return Err(transition_conflict());
    }
    Ok(())
}

async fn node_add(
    state: Inject<AppState>,
    Path((id, node)): Path<(String, String)>,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult<Response> {
    let id = cluster_id(&id)?;
    let held = claim(&state, id, Some(&node))?;
    let cluster = find(id).await?;
    check_membership_transition(&cluster)?;
    let member = find_node(&node).await?;
    if let Some(other) = member.cluster_id {
        if other == id {
            let response = mutate(receipt, async || Ok(data(cluster))).await?;
            return Ok(response.into_response());
        }
        return Err(ApiError::conflict(
            "cluster.membership_conflict",
            format!("The Node already belongs to Cluster {other}."),
        ));
    }
    if db::node_removal::claimed(&node).await? {
        return Err(ApiError::conflict(
            "node.removing",
            "The Node is being removed.",
        ));
    }
    if let Some(ip) = member.lan_ip
        && clusters::lan_ip_holder(id, &node, &ip).await?.is_some()
    {
        return Err(ApiError::conflict(
            "cluster.lan_ip_conflict",
            "Another member of the Cluster has the same LAN address.",
        ));
    }
    if let Some(router) = cluster.active_router() {
        return start_membership(
            &state,
            held,
            id,
            router,
            node,
            jobs::MembershipChange::Add,
            receipt,
        )
        .await;
    }
    let response = mutate(receipt, async || {
        if cluster.state == State::Active {
            require_no_tld(cluster.tld.as_deref())?;
            require_no_private_routes(id, Some(&node)).await?;
        }
        clusters::add_member(id, &node, Utc::now()).await?;
        changed(id, ClusterChange::Updated).await
    })
    .await?;
    Ok(response.into_response())
}

async fn node_remove(
    state: Inject<AppState>,
    Path((id, node)): Path<(String, String)>,
    receipt: Option<Extension<ClusterKey>>,
    body: Bytes,
) -> ApiResult<Response> {
    let id = cluster_id(&id)?;
    let held = claim(&state, id, Some(&node))?;
    let cluster = find(id).await?;
    check_membership_transition(&cluster)?;
    if object(&body, &["force"])?.get("force") != Some(&Value::Bool(true)) {
        return Err(ApiError::validation(
            "force",
            "The force field must be true.",
        ));
    }
    if find_node(&node).await?.cluster_id != Some(id) {
        return Err(ApiError::conflict(
            "cluster.membership_missing",
            "The Node does not belong to this Cluster.",
        ));
    }
    if cluster.router.as_deref() == Some(&node) || cluster.retiring_router.as_deref() == Some(&node)
    {
        return Err(ApiError::conflict(
            "cluster.router_detach_forbidden",
            "Clear the Cluster Router before detaching its Node.",
        ));
    }
    if let Some(router) = cluster.active_router() {
        return start_membership(
            &state,
            held,
            id,
            router,
            node,
            jobs::MembershipChange::Remove,
            receipt,
        )
        .await;
    }
    let response = mutate(receipt, async || {
        clusters::remove_member(id, &node, Utc::now()).await?;
        changed(id, ClusterChange::Updated).await
    })
    .await?;
    Ok(response.into_response())
}

async fn start_membership(
    state: &AppState,
    held: Claim,
    id: i64,
    router: &str,
    node: String,
    change: jobs::MembershipChange,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult<Response> {
    // The Cluster and member are already locked. Keep the Router locked through cutover too.
    let router = router.to_owned();
    let router_claim = super::nodes::claim_node_operation(state, std::slice::from_ref(&router))?;
    let candidate = super::nodes::find_node(&router).await?;
    super::require_online_at_request(state, &candidate, || {
        ApiError::conflict("node.unreachable", "The Router Node is offline.")
    })?;
    let op = transaction(async || {
        super::nodes::ensure_no_running_node_operation(&router).await?;
        super::nodes::ensure_no_running_node_operation(&node).await?;
        if clusters::routing_busy(id, Some(&node)).await? || clusters::router_busy(id).await? {
            return Err(ApiError::conflict(
                "cluster.router_busy",
                "A Cluster or private Route change is in progress.",
            ));
        }
        if !clusters::node_private_routes(&node).await?.is_empty() {
            let member = super::nodes::find_node(&node).await?;
            super::require_online_at_request(state, &member, || {
                ApiError::conflict("node.unreachable", "The member Node is offline.")
            })?;
        }
        let op = operations::record(
            &router,
            change.kind(),
            json!({"cluster_id": id, "node": node}),
        )
        .await?;
        if let Some(Extension(key)) = receipt {
            key.save(&json!({"data": super::operations::view(op.clone())}))
                .await?;
        }
        Ok(op)
    })
    .await?;
    operations::run_held(
        state,
        op.clone(),
        (held, router_claim),
        move |state| async move {
            match change {
                jobs::MembershipChange::Add => jobs::node_add_job(state, id, router, node).await,
                jobs::MembershipChange::Remove => {
                    jobs::node_remove_job(state, id, router, node).await
                }
            }
        },
    );
    Ok(super::accepted(op))
}

#[cfg(test)]
#[path = "clusters_tests.rs"]
mod tests;
