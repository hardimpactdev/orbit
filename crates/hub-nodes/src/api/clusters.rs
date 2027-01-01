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
        clusters::{self, Cluster, Fields, Membership, Mode, State},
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
    route.put("cluster:mode:set", "/clusters/{cluster}/mode", mode_set);
}

const FIELDS: &[&str] = &["name", "tld"];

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
    Ok(fields)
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

async fn claim(state: &AppState, id: i64, node: Option<&str>) -> ApiResult<Claim> {
    let mut keys = vec![Key::new(ResourceKind::Cluster, id.to_string())];
    if let Some(node) = node {
        let node = db::node_ids::find(node)
            .await?
            .ok_or_else(|| ApiError::not_found("Node not found."))?;
        keys.push(Key::node(node));
    }
    state.locks.try_claim(keys).map_err(|key| match key.0 {
        ResourceKind::Node(_) => {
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
    let _held = claim(&state, id, None).await?;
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
                "Give at least one of name or tld.",
            ));
        }
        let fields = fields(&body, Some(&cluster))?;
        let previous = Fields::from(&cluster);
        if fields == previous {
            return Ok(skipped(cluster, "cluster.update_unchanged"));
        }
        check_unique(&fields, Some(id)).await?;
        if cluster.state == State::Active && fields.tld != previous.tld {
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
    let _held = claim(&state, id, None).await?;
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
    let claim = claim(state, id, None).await?;
    let cluster = find(id).await?;
    let status = cluster.router_status.as_deref();
    let allowed = match desired {
        State::Active => matches!(status, None | Some("active" | "staging" | "activating")),
        State::Inactive => matches!(status, None | Some("active" | "deactivating")),
    };
    if cluster.retiring_router.is_some() || !allowed {
        return Err(transition_conflict());
    }
    if cluster.mode == Mode::Direct {
        return Err(direct_mode_active());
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

/// Who answers the clients of a member's private Routes after a Cluster change.
#[derive(Clone, Copy)]
enum Answers<'a> {
    Router(&'a str),
    /// Each member its own.
    Members,
}

/// Refuses a change after which clients of a public certificate come to a member that did not answer them so far, or come from one to
/// a Router. A Router takes a member only for its certificate under the Fleet Root CA, so none can show its clients the public one
/// while the Router still leads to it: clients would lose the connection, or be led to a certificate that they do not trust. Another
/// Router is fine: it proves the certificate before any client comes ([`jobs::job`]).
async fn refuse_public_certificates(
    cluster: Option<&Cluster>,
    members: &[String],
    after: Answers<'_>,
) -> ApiResult<()> {
    for (route, owner) in db::certificates::owners().await? {
        if !members.contains(&owner) {
            continue;
        }
        let before = cluster.map_or(Some(owner.as_str()), |cluster| cluster.answering(&owner));
        let after = match after {
            Answers::Router(router) => router,
            Answers::Members => &owner,
        };
        if before != Some(after) && (before == Some(&owner) || after == owner) {
            return Err(ApiError::conflict(
                "cluster.public_certificate",
                format!(
                    "Set the certificate issuer of Route {route} back to orbit first. Node {after} would answer its clients without the public certificate."
                ),
            ));
        }
    }
    Ok(())
}

fn direct_mode_active() -> ApiError {
    ApiError::conflict(
        "cluster.direct_mode_active",
        "The Cluster serves its private names directly. Switch it to Router mode with cluster:mode:set first.",
    )
}

fn transition_conflict() -> ApiError {
    ApiError::conflict(
        "cluster.router_transition_conflict",
        "Retry the unfinished Router change before starting another change.",
    )
}

/// A Router must be a managed Linux member with a WireGuard IPv4 address.
async fn check_router_node(cluster: &Cluster, node: &str) -> ApiResult<()> {
    let router = super::nodes::find_node(node).await?;
    if !cluster.nodes.iter().any(|member| member == node)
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
    Ok(())
}

async fn router_set(
    state: Inject<AppState>,
    Path((id, node)): Path<(String, String)>,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult<Response> {
    let id = cluster_id(&id)?;
    let claim = claim(&state, id, None).await?;
    let cluster = find(id).await?;
    if cluster.mode == Mode::Direct {
        return Err(direct_mode_active());
    }
    check_router_node(&cluster, &node).await?;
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
    let claim = claim(&state, id, None).await?;
    let cluster = find(id).await?;
    // A Cluster stuck between Routers (a dead Router) recovers through a forced unset: it ends inactive without one.
    let stuck = jobs::stuck(&cluster);
    if !stuck
        && (cluster.retiring_router.is_some()
            || !matches!(cluster.router_status.as_deref(), None | Some("active")))
    {
        return Err(transition_conflict());
    }
    let Some(router) = cluster.router.clone() else {
        return skip_with_receipt(receipt, cluster, "cluster.router_unchanged").await;
    };
    if stuck {
        return start_router(&state, claim, cluster, router, jobs::Change::Unset, receipt).await;
    }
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
    // Withdrawing a Router is best-effort, so a dead Router can still be deactivated or cleared.
    if matches!(change, jobs::Change::Set | jobs::Change::Activate) {
        let candidate = super::nodes::find_node(&node).await?;
        super::require_online_at_request(state, &candidate, || {
            ApiError::conflict("node.unreachable", "The Router Node is offline.")
        })?;
    }
    let id = cluster.id;
    let params = json!({"cluster_id": id, "node": node});
    // A Router of an inactive Cluster answers nobody yet.
    let serves = match change {
        jobs::Change::Set => cluster.state == State::Active,
        jobs::Change::Activate => true,
        jobs::Change::Unset | jobs::Change::Deactivate => false,
    };
    let after = if serves {
        Answers::Router(&node)
    } else {
        Answers::Members
    };
    let op = admit(
        state,
        claim,
        &cluster,
        (&node, after),
        change.kind(),
        params,
        receipt,
    )
    .await?;
    let (op, held) = op;
    operations::run_held(state, op.clone(), held, move |state| {
        jobs::job(state, id, node, change)
    });
    Ok(super::accepted(op))
}

type Held = (Claim, Claim, db::certificates::Follow);

/// Records a Cluster-wide Operation on `node` once every member is free, holding the Cluster and its members. `after` is who answers
/// the clients of their private Routes once it ended.
async fn admit(
    state: &AppState,
    claim: Claim,
    cluster: &Cluster,
    (node, after): (&str, Answers<'_>),
    kind: &str,
    params: Value,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult<(db::Operation, Held)> {
    let nodes = super::nodes::claim_node_operation(state, &cluster.nodes).await?;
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
        Box::pin(refuse_public_certificates(
            Some(cluster),
            &cluster.nodes,
            after,
        ))
        .await?;
        let op = operations::record(node, kind, params.clone()).await?;
        if let Some(Extension(key)) = receipt {
            key.save(&json!({"data": super::operations::view(op.clone())}))
                .await?;
        }
        Ok(op)
    })
    .await?;
    Ok((op, (claim, nodes, db::certificates::Follow)))
}

/// `cluster:mode:set`: selects `direct` explicitly, or leaves it for an explicitly named Router. Never inferred from
/// a Router's state: a missing, failed or cleared Router leaves the mode as it is.
async fn mode_set(
    state: Inject<AppState>,
    Path(id): Path<String>,
    receipt: Option<Extension<ClusterKey>>,
    body: Bytes,
) -> ApiResult<Response> {
    let body = object(&body, &["mode", "router"])?;
    let target = match (body.get("mode").and_then(Value::as_str), body.get("router")) {
        (Some("direct"), None) => jobs::Target::Direct,
        (Some("direct"), Some(_)) => {
            return Err(ApiError::validation(
                "router",
                "Direct mode takes no Router.",
            ));
        }
        (Some("router"), Some(Value::String(node))) if !node.is_empty() => {
            jobs::Target::Router(node.clone())
        }
        (Some("router"), _) => {
            return Err(ApiError::validation(
                "router",
                "Name the Router Node explicitly when leaving direct mode.",
            ));
        }
        _ => {
            return Err(ApiError::validation(
                "mode",
                "The mode field must be router or direct.",
            ));
        }
    };
    let id = cluster_id(&id)?;
    let claim = claim(&state, id, None).await?;
    let cluster = find(id).await?;
    if cluster.state != State::Active {
        return Err(ApiError::conflict(
            "cluster.inactive",
            "Activate the Cluster before changing its routing mode.",
        ));
    }
    let status = cluster.router_status.as_deref();
    let settled = status.is_none() && cluster.retiring_router.is_none();
    let node = match &target {
        jobs::Target::Direct => {
            // A published cutover whose cleanup failed retries; anything else must start from settled Router mode.
            let retry = cluster.mode == Mode::Direct && status == Some("withdrawing");
            if cluster.mode == Mode::Direct && settled {
                return skip_with_receipt(receipt, cluster, "cluster.mode_unchanged").await;
            }
            if !retry
                && (cluster.mode != Mode::Router
                    || cluster.retiring_router.is_some()
                    || !matches!(status, None | Some("active")))
            {
                return Err(transition_conflict());
            }
            if cluster.tld.is_some() {
                return Err(ApiError::conflict(
                    "cluster.direct_tld_ambiguous",
                    "A Cluster TLD is a catch-all no single member owns. Clear it before selecting direct mode.",
                ));
            }
            // Every member must answer the capability probe.
            for member in &cluster.nodes {
                let node = super::nodes::find_node(member).await?;
                super::require_online_at_request(&state, &node, || {
                    ApiError::conflict("node.unreachable", "A member Node is offline.")
                })?;
            }
            cluster
                .router
                .clone()
                .or_else(|| cluster.retiring_router.clone())
                .or_else(|| cluster.nodes.first().cloned())
        }
        jobs::Target::Router(node) => {
            let same = cluster.router.as_deref() == Some(node.as_str());
            if cluster.mode == Mode::Router
                && same
                && status == Some("active")
                && cluster.retiring_router.is_none()
            {
                return skip_with_receipt(receipt, cluster, "cluster.mode_unchanged").await;
            }
            let retry = cluster.mode == Mode::Router && same && status == Some("activating");
            if !retry && !(cluster.mode == Mode::Direct && settled) {
                return Err(transition_conflict());
            }
            check_router_node(&cluster, node).await?;
            let candidate = super::nodes::find_node(node).await?;
            super::require_online_at_request(&state, &candidate, || {
                ApiError::conflict("node.unreachable", "The Router Node is offline.")
            })?;
            Some(node.clone())
        }
    };
    let Some(node) = node else {
        // A Cluster without members serves nothing: only the record changes.
        let response = mutate(receipt, async || {
            clusters::set_routing(id, Mode::Direct, None, None, None, Utc::now()).await?;
            changed(id, ClusterChange::Updated).await
        })
        .await?;
        return Ok(response.into_response());
    };
    let params = json!({
        "cluster_id": id,
        "node": node,
        "mode": match &target { jobs::Target::Direct => "direct", jobs::Target::Router(_) => "router" },
        "router": match &target { jobs::Target::Router(r) => Some(r.clone()), jobs::Target::Direct => None },
    });
    let after = match &target {
        jobs::Target::Router(router) => Answers::Router(router),
        jobs::Target::Direct => Answers::Members,
    };
    let (op, held) = admit(
        &state,
        claim,
        &cluster,
        (&node, after),
        jobs::MODE_SET,
        params,
        receipt,
    )
    .await?;
    operations::run_held(&state, op.clone(), held, move |state| {
        jobs::mode_job(state, id, target)
    });
    Ok(super::accepted(op))
}

fn check_membership_transition(cluster: &Cluster) -> ApiResult<()> {
    if cluster.mode == Mode::Direct {
        return Err(direct_mode_active());
    }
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
    let held = claim(&state, id, Some(&node)).await?;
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
    let held = claim(&state, id, Some(&node)).await?;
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
    crate::vpn::sync_cluster_lan_firewall_for(&state, &node).await;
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
    let router_claim =
        super::nodes::claim_node_operation(state, std::slice::from_ref(&router)).await?;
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
        let members = std::slice::from_ref(&node);
        let cluster = find(id).await?;
        let (before, after) = match change {
            jobs::MembershipChange::Add => (None, Answers::Router(&router)),
            jobs::MembershipChange::Remove => (Some(&cluster), Answers::Members),
        };
        Box::pin(refuse_public_certificates(before, members, after)).await?;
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
        (held, router_claim, db::certificates::Follow),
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
