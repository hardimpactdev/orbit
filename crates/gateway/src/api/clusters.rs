//! Cluster records and node membership. Changes that need a Router are refused before writing.

use std::net::Ipv4Addr;

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Path},
    http::StatusCode,
};
use chrono::Utc;
use laravel::container::Inject;
use serde_json::{Map, Value, json};

use super::{Api, ApiError, ApiResult, data, idempotency::decode_unique_json, transaction};
use crate::{
    AppState,
    db::{
        self,
        clusters::{self, Cluster, Fields, Membership, State},
        idempotency::ClusterKey,
    },
    locks::{Claim, Key, ResourceKind},
    realtime::{self, ClusterChange},
};

pub(super) fn routes(route: &mut Api<'_>) {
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
                if tld == "orbit" || !super::routes::valid_dns_label(&tld) {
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
        || super::routes::normalize_domain(host).as_deref() == Some(host);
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
) -> ApiResult {
    set_state(&state, cluster_id(&id)?, State::Active, receipt).await
}

async fn deactivate(
    state: Inject<AppState>,
    Path(id): Path<String>,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult {
    set_state(&state, cluster_id(&id)?, State::Inactive, receipt).await
}

async fn set_state(
    state: &AppState,
    id: i64,
    desired: State,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult {
    let _held = claim(state, id, None)?;
    mutate(receipt, async || {
        let cluster = find(id).await?;
        if cluster.state == desired {
            return Ok(skipped(cluster, "cluster.state_unchanged"));
        }
        refuse_router_change(&cluster)?;
        if desired == State::Active {
            require_no_tld(cluster.tld.as_deref())?;
            require_no_private_routes(id, None).await?;
        }
        clusters::set_state(id, desired, Utc::now()).await?;
        if desired == State::Inactive {
            db::vpn::delete_cluster_answer(id).await?;
        }
        changed(id, ClusterChange::Updated).await
    })
    .await
}

async fn node_add(
    state: Inject<AppState>,
    Path((id, node)): Path<(String, String)>,
    receipt: Option<Extension<ClusterKey>>,
) -> ApiResult {
    let id = cluster_id(&id)?;
    let _held = claim(&state, id, Some(&node))?;
    mutate(receipt, async || {
        let cluster = find(id).await?;
        let member = find_node(&node).await?;
        if let Some(other) = member.cluster_id {
            if other == id {
                return Ok(data(cluster));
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
        if cluster.state == State::Active {
            refuse_router_change(&cluster)?;
            require_no_tld(cluster.tld.as_deref())?;
            require_no_private_routes(id, Some(&node)).await?;
        }
        clusters::add_member(id, &node, Utc::now()).await?;
        changed(id, ClusterChange::Updated).await
    })
    .await
}

async fn node_remove(
    state: Inject<AppState>,
    Path((id, node)): Path<(String, String)>,
    receipt: Option<Extension<ClusterKey>>,
    body: Bytes,
) -> ApiResult {
    let id = cluster_id(&id)?;
    let _held = claim(&state, id, Some(&node))?;
    mutate(receipt, async || {
        let cluster = find(id).await?;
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
        if cluster.router.as_deref() == Some(&node)
            || cluster.retiring_router.as_deref() == Some(&node)
        {
            return Err(ApiError::conflict(
                "cluster.router_detach_forbidden",
                "Clear the Cluster Router before detaching its Node.",
            ));
        }
        if cluster.state == State::Active {
            refuse_router_change(&cluster)?;
        }
        clusters::remove_member(id, &node, Utc::now()).await?;
        changed(id, ClusterChange::Updated).await
    })
    .await
}

#[cfg(test)]
#[path = "clusters_tests.rs"]
mod tests;
