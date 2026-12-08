//! Route routes: create, list, show, destroy and retarget Routes, and converge a node's Caddy.
//!
//! Fields, rules and refusal codes follow Orbit's StoreRouteRequest, SetRouteTargetRequest and
//! the route actions. A Route is served by one node's `<prefix>-caddy`: every change sends
//! that node `route.caddy_converge` with all Routes it serves; the agent writes one site file
//! per Route, validates the whole configuration, swaps it in and reloads Caddy. One per-node
//! Route publication hold serializes every Operation that publishes or withdraws Routes on a
//! node (`409 route.publication_held`), matching Orbit's `route_publication_holds`. Orbit's
//! certificate authority, private DNS and cluster Ingress are not part of this Gateway; a
//! private Route uses Caddy's internal certificate authority instead.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::{DateTime, Utc};
use laravel::{container::Inject, routing::Router};
use orbit_proto::action;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, optional_json, page,
    page_limit,
};
use crate::{
    AppState,
    db::{
        self, Operation,
        routes::{self as rdb, NewRoute, Route},
    },
    operations::{self, Job, JobResult},
};

/// Operation kinds.
pub mod kind {
    pub const CREATE: &str = "route.create";
    pub const DESTROY: &str = "route.destroy";
    pub const TARGET_SET: &str = "route.target_set";
    pub const CADDY_CONVERGE: &str = "route.caddy_converge";
    pub const UPDATE: &str = "route.update";
}

/// Roles that install Caddy, so a node with one of them can serve Routes.
const CADDY_ROLES: [&str; 4] = ["app-dev", "app-prod", "websocket", "ingress"];

pub fn routes(route: &mut Router) {
    route.get("/routes", list);
    route.post("/routes", create);
    route.post("/routes/converge", converge_node);
    route.get("/routes/{route}", show);
    route.patch("/routes/{route}", update);
    route.delete("/routes/{route}", destroy);
    route.put("/routes/{route}/target", target_set);
}

fn view(r: Route) -> Value {
    let mut v = json!(r);
    v["targets"] = json!(r.instance_id.into_iter().collect::<Vec<_>>());
    v
}

async fn find(id: &str) -> ApiResult<Route> {
    let not_found = || ApiError::not_found(format!("route {id} not found"));
    let id: i64 = id.parse().map_err(|_| not_found())?;
    rdb::get(id).await?.ok_or_else(not_found)
}

// ---- validation ----

/// Platform hostnames reserved under the Gateway's private suffix (and `.orbit`), matching Orbit's
/// `ReservedPrivateHostname`.
const RESERVED_PLATFORM_LABELS: [&str; 4] = ["gateway", "metrics", "reverb", "analytics"];

/// A single lowercase DNS label: 1 to 63 ASCII lowercase letters, digits or inner hyphens.
pub(crate) fn valid_dns_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

/// Normalizes a Route domain: trimmed, ASCII-lowercased, at most 253 bytes, at least two valid DNS
/// labels, and no wildcards (matching Orbit's `RouteDomain`).
pub fn normalize_domain(domain: &str) -> Option<String> {
    let d = domain.trim().to_ascii_lowercase();
    if d.is_empty() || d.len() > 253 {
        return None;
    }
    let mut labels = 0usize;
    for label in d.split('.') {
        if !valid_dns_label(label) {
            return None;
        }
        labels += 1;
    }
    (labels >= 2).then_some(d)
}

/// Whether a normalized domain is a reserved platform hostname (`gateway.`, `metrics.`, `reverb.`,
/// or `analytics.` under `suffix` or `.orbit`), matching Orbit's `ReservedPrivateHostname`.
pub fn is_reserved_domain(domain: &str, suffix: &str) -> bool {
    RESERVED_PLATFORM_LABELS.iter().any(|label| {
        let under = |s: &str| {
            domain.len() == label.len() + 1 + s.len()
                && domain.starts_with(label)
                && domain.as_bytes()[label.len()] == b'.'
                && domain.ends_with(s)
        };
        under(suffix) || (suffix != "orbit" && under("orbit"))
    })
}

/// Refuses a reserved platform hostname with `409 route.domain_conflict`.
pub(crate) fn assert_domain_available(domain: &str, suffix: &str) -> ApiResult<()> {
    if is_reserved_domain(domain, suffix) {
        return Err(ApiError::conflict(
            "route.domain_conflict",
            format!("Route domain {domain} is reserved"),
        ));
    }
    Ok(())
}

/// An upstream in the one form Caddy's `reverse_proxy` takes: `http://` or `https://`, a lowercase host (name, IPv4 or
/// bracketed IPv6) and an optional port, with no path. A single trailing `/` is dropped, as Orbit does before storing.
/// `None` for anything else, also for `http://` on port 443 and `https://` on port 80, which Caddy refuses as a
/// conflicting scheme and port.
pub fn normalize_upstream(upstream: &str) -> Option<String> {
    let (scheme, rest) = if let Some(rest) = upstream.strip_prefix("http://") {
        ("http", rest)
    } else {
        ("https", upstream.strip_prefix("https://")?)
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port, v6) = if let Some(v6) = rest.strip_prefix('[') {
        let (addr, after) = v6.split_once(']')?;
        if addr.is_empty() || !addr.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return None;
        }
        let port = match after {
            "" => None,
            a => Some(a.strip_prefix(':')?),
        };
        (addr, port, true)
    } else {
        match rest.split_once(':') {
            Some((h, p)) => (h, Some(p), false),
            None => (rest, None, false),
        }
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && (v6
            || host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'));
    if !host_ok {
        return None;
    }
    let port = match port {
        Some(p) => Some(p.parse::<u16>().ok().filter(|p| *p > 0)?),
        None => None,
    };
    if matches!((scheme, port), ("http", Some(443)) | ("https", Some(80))) {
        return None;
    }
    let host = host.to_ascii_lowercase();
    let host = if v6 { format!("[{host}]") } else { host };
    let url = match port {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    (url.len() <= 253).then_some(url)
}

/// Another Route holds the domain (Orbit's `route.domain_conflict`), for every path that records a Route.
pub(crate) fn domain_conflict(domain: &str) -> ApiError {
    ApiError::conflict(
        "route.domain_conflict",
        format!("another Route already serves {domain}"),
    )
}

/// Another Route holds the domain with conflicting create intent (Orbit's `route.retry_conflict`).
fn retry_conflict(domain: &str) -> ApiError {
    ApiError::conflict(
        "route.retry_conflict",
        format!("route domain {domain} already exists with conflicting intent"),
    )
}

/// Whether `existing` and `new` have the same Route kind (both app Routes or both custom proxies).
fn same_route_kind(existing: &Route, new: &NewRoute) -> bool {
    existing.instance_id.is_some() == new.instance_id.is_some()
        && existing.upstream.is_some() == new.upstream.is_some()
}

/// Whether `new` repeats `existing`'s create intent verbatim (same domain, publication, serving
/// node, target Instance, web root, and upstream), matching Orbit's
/// `CreateRouteAction::assertIdenticalRetry` and `assertIdenticalCustomProxyRetry`.
fn same_create_intent(existing: &Route, new: &NewRoute) -> bool {
    existing.domain == new.domain
        && existing.publication == new.publication
        && existing.node == new.node
        && existing.instance_id == new.instance_id
        && existing.web_root == new.web_root
        && existing.upstream == new.upstream
}

/// One Route per Instance (Orbit's `RouteAssociationGuard::assertTargetAssignable` and
/// `assertTargetUnassociated`): an Instance another Route already holds (including a `failed` or
/// `pending` Route, which can be restarted by an identical `route:create` or removed with
/// `route:destroy`) cannot take this one. `route` is the Route that would serve it, if it exists yet.
async fn assert_assignable(instance_id: i64, route: Option<i64>) -> ApiResult<()> {
    if let Some(other) = rdb::for_instance(instance_id)
        .await?
        .into_iter()
        .find(|r| Some(r.id) != route)
    {
        return Err(ApiError::conflict(
            "route.target_conflict",
            format!(
                "instance {instance_id} is already associated with route {}",
                other.id
            ),
        ));
    }
    Ok(())
}

/// The node must hold a Caddy role and be online.
async fn serving_node(state: &AppState, node: &str) -> ApiResult<db::Node> {
    let n = db::get_node(node)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {node} not found")))?;
    if !n
        .roles
        .iter()
        .any(|r| r.status == "active" && CADDY_ROLES.contains(&r.role.as_str()))
    {
        return Err(ApiError::conflict(
            "route.executor_unavailable",
            format!(
                "node {node} has no active app-dev, app-prod or websocket role, so it runs no Caddy"
            ),
        ));
    }
    super::require_online_at_request(state, &n, || {
        ApiError::conflict(
            "route.executor_unavailable",
            format!("node {node} is offline"),
        )
    })?;
    Ok(n)
}

/// Holds every node in `nodes` for a Route publication or withdrawal Operation, matching Orbit's
/// per-node `route_publication_holds` (`409 route.publication_held`).
pub(crate) fn claim_publication(
    state: &AppState,
    nodes: &[String],
) -> ApiResult<crate::converge::Claim> {
    state.route_locks.claim(nodes).map_err(|busy| {
        ApiError::conflict(
            "route.publication_held",
            format!("another Route publication is running on node {busy}"),
        )
    })
}

/// Refuses a Route publication or withdrawal Operation when SQLite already records a running
/// Route-publishing Operation on `node` (`409 route.publication_held`). Call inside the admission
/// transaction together with [`claim_publication`] and [`operations::record`].
pub(crate) async fn ensure_no_running_publication(node: &str) -> ApiResult<()> {
    if rdb::has_running_publication(node).await? {
        return Err(ApiError::conflict(
            "route.publication_held",
            format!("another Route publication is running on node {node}"),
        ));
    }
    Ok(())
}

/// The Route kinds that hold the Instances named by their input's `instance_id` and `previous_instance_id` while they
/// run: a deploy, rollback or another Instance change waits for them or is refused, as each Route change rewrites the
/// Instance's domain, `APP_URL`, `.env` and dev-server units, and converges its node's Caddy.
pub(crate) const HOLDING_KINDS: [&str; 4] =
    [kind::CREATE, kind::UPDATE, kind::TARGET_SET, kind::DESTROY];

/// Refuses a Route change while another Operation holds one of `instances` (`409 operation.target_busy`), as Orbit
/// admits each Route change under the lock of every Instance it touches. Call inside the admission transaction that
/// records the Route Operation, so an Instance Operation and a Route change cannot both pass their checks.
async fn ensure_instances_free(instances: &[i64]) -> ApiResult<()> {
    let kinds = operations::instances::busy_kinds();
    for &id in instances {
        if crate::db::instances::busy(id, &kinds).await? {
            return Err(ApiError::conflict(
                "operation.target_busy",
                format!("instance {id} is busy with another Operation"),
            ));
        }
    }
    Ok(())
}

// ---- create ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    domain: String,
    publication: Option<String>,
    instance_id: Option<i64>,
    web_root: Option<String>,
    node: Option<String>,
    upstream: Option<String>,
    process_id: Option<i64>,
    ingress_node_id: Option<i64>,
}

/// Checks the body's shape and returns the Route to record. An app Route's node comes from
/// its Instance, which the caller resolves.
fn validate_create(b: &CreateBody, suffix: &str) -> ApiResult<NewRoute> {
    let domain = normalize_domain(&b.domain).ok_or_else(|| {
        ApiError::validation(
            "domain",
            "domain must be a hostname of at least two labels (letters, digits and -), with no wildcards, at most 253",
        )
    })?;
    let publication = b.publication.as_deref().unwrap_or("private");
    if !["private", "public"].contains(&publication) {
        return Err(ApiError::validation(
            "publication",
            "publication must be private or public",
        ));
    }
    if publication == "private" && !domain.ends_with(&format!(".{suffix}")) {
        return Err(ApiError::validation(
            "domain",
            format!("a private domain must end in .{suffix}"),
        ));
    }
    if b.process_id.is_some() || b.ingress_node_id.is_some() {
        return Err(ApiError::validation(
            "body",
            "process_id and ingress_node_id are not supported: Routes to a Process come with the process family",
        ));
    }
    let route = |node: String, instance_id, web_root, upstream| NewRoute {
        domain: domain.clone(),
        publication: publication.into(),
        node,
        instance_id,
        web_root,
        upstream,
    };
    let new = match (b.instance_id, &b.node, &b.upstream) {
        (Some(id), None, None) => {
            if id < 1 {
                return Err(ApiError::validation(
                    "instance_id",
                    "instance_id must be a positive integer",
                ));
            }
            // Orbit's container site serves the container's FrankenPHP whatever the web root says; a Route that names
            // another root would serve the wrong pages.
            if b.web_root.is_some() {
                return Err(ApiError::validation(
                    "web_root",
                    "web_root is not supported: an Instance's FrankenPHP serves the Instance's own root",
                ));
            }
            route(String::new(), Some(id), None, None)
        }
        (Some(_), _, _) => {
            return Err(ApiError::validation(
                "instance_id",
                "instance_id cannot be combined with node or upstream",
            ));
        }
        (None, Some(node), Some(upstream)) => {
            if b.web_root.is_some() {
                return Err(ApiError::validation(
                    "web_root",
                    "web_root requires instance_id",
                ));
            }
            let upstream = normalize_upstream(upstream).ok_or_else(|| {
                ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "route.upstream_invalid",
                    "upstream must be an http:// or https:// URL with a host and an optional port, no path, and \
                     not http:// on port 443 or https:// on port 80",
                )
            })?;
            route(node.clone(), None, None, Some(upstream))
        }
        (None, Some(_), None) => {
            return Err(ApiError::validation(
                "upstream",
                "a custom proxy needs upstream",
            ));
        }
        (None, None, Some(_)) => {
            return Err(ApiError::validation("node", "upstream requires node"));
        }
        (None, None, None) => {
            return Err(ApiError::validation(
                "instance_id",
                "name the target: instance_id, or node with upstream",
            ));
        }
    };
    assert_domain_available(&new.domain, suffix)?;
    Ok(new)
}

async fn create(
    state: Inject<AppState>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let mut new = validate_create(&body, &state.domain_suffix)?;
    if let Some(id) = new.instance_id {
        let target = rdb::instance_target(id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("instance {id} not found")))?;
        servable(&target)?;
        new.node = target.node;
    }
    serving_node(&state, &new.node).await?;
    let (id, op, claim) = super::transaction(async || {
        let claim = claim_publication(&state, std::slice::from_ref(&new.node))?;
        ensure_no_running_publication(&new.node).await?;
        if let Some(instance) = new.instance_id {
            ensure_instances_free(&[instance]).await?;
            let target = rdb::instance_target(instance)
                .await?
                .ok_or_else(|| ApiError::not_found(format!("instance {instance} not found")))?;
            servable(&target)?;
            if target.node != new.node {
                return Err(ApiError::conflict(
                    "route.target_conflict",
                    format!("instance {instance} moved to another node"),
                ));
            }
        }
        let now = Utc::now();
        let id = match rdb::by_domain(&new.domain).await? {
            Some(existing) if existing.status == "failed" => {
                if !same_route_kind(&existing, &new) {
                    return Err(domain_conflict(&new.domain));
                }
                if !same_create_intent(&existing, &new) {
                    return Err(retry_conflict(&new.domain));
                }
                if let Some(instance) = new.instance_id {
                    assert_assignable(instance, Some(existing.id)).await?;
                }
                rdb::set_status(existing.id, "pending", now).await?;
                existing.id
            }
            Some(_) => return Err(domain_conflict(&new.domain)),
            None => {
                if let Some(instance) = new.instance_id {
                    assert_assignable(instance, None).await?;
                }
                rdb::insert(&new, now)
                    .await?
                    .ok_or_else(|| domain_conflict(&new.domain))?
            }
        };
        let input = json!({"route_id": id, "domain": new.domain, "publication": new.publication,
            "instance_id": new.instance_id, "web_root": new.web_root, "upstream": new.upstream});
        let op = operations::record(&new.node, kind::CREATE, input).await?;
        Ok((id, op, claim))
    })
    .await?;
    let node = new.node.clone();
    operations::run(&state, op.clone(), move |s| async move {
        let res = create_job(s, node, id).await;
        drop(claim);
        res
    });
    Ok(accepted(op))
}

/// The Operations of this family that can run again after a Gateway restart. Routes hold no secret: each job renders
/// the node's sites from the records when it starts.
pub(crate) fn resume(state: &AppState, op: &Operation) -> Option<Job> {
    let (s, node) = (state.clone(), op.node.clone());
    let id = op.input["route_id"].as_i64();
    let job: Job = match op.kind.as_str() {
        kind::CREATE => {
            let id = id?;
            let claim = state
                .route_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            Box::pin(async move {
                let res = create_job(s, node, id).await;
                drop(claim);
                res
            })
        }
        kind::DESTROY => {
            let id = id?;
            let previous = op.input["previous"].as_str()?.to_owned();
            let contact = op.input["contact"].as_bool()?;
            let claim = state
                .route_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            Box::pin(async move {
                let res = destroy_job(s, node, id, previous, contact).await;
                drop(claim);
                res
            })
        }
        kind::TARGET_SET => {
            let id = id?;
            let instance_id = op.input["instance_id"].as_i64()?;
            let unchanged = !op.input["changed"].as_bool()?;
            let claim = state
                .route_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            Box::pin(async move {
                let res = target_job(s, node, id, instance_id, unchanged).await;
                drop(claim);
                res
            })
        }
        kind::CADDY_CONVERGE => {
            let claim = state
                .route_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            Box::pin(async move {
                let res = converge(&s, &node, &[], None).await;
                drop(claim);
                res
            })
        }
        kind::UPDATE => {
            let (domain, publication) = (
                op.input["domain"].as_str()?.to_owned(),
                op.input["publication"].as_str()?.to_owned(),
            );
            let previous = (
                op.input["previous"]["domain"].as_str()?.to_owned(),
                op.input["previous"]["publication"].as_str()?.to_owned(),
            );
            let id = id?;
            let claim = state
                .route_locks
                .claim(std::slice::from_ref(&op.node))
                .ok()?;
            Box::pin(async move {
                // The record may already hold the new values: the job starts again from the previous ones.
                let res = async {
                    let mut route = rdb::get(id)
                        .await
                        .map_err(db_err)?
                        .ok_or(format!("route {id} was removed"))?;
                    (route.domain, route.publication) = previous;
                    update_job(s, route, domain, publication).await
                }
                .await;
                drop(claim);
                res
            })
        }
        _ => return None,
    };
    Some(job)
}

async fn create_job(state: AppState, node: String, id: i64) -> JobResult {
    let route = rdb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("route {id} was removed"))?;
    if let Some(rollback) = operations::load_step(STEP_ROLLBACK_START).await? {
        return finish_create_rollback(&state, &route, &rollback).await;
    }
    let caddy = match operations::load_step(STEP_CONVERGE).await? {
        Some(done) => done,
        None => match converge_step(&state, &node, &[id], None, "forward").await {
            Ok(caddy) => {
                operations::record_step(STEP_CONVERGE, &caddy).await?;
                caddy
            }
            Err(e) => {
                rdb::set_status(id, "failed", Utc::now())
                    .await
                    .map_err(db_err)?;
                return Err(e);
            }
        },
    };
    let written = match route.instance_id {
        Some(instance_id) => {
            if operations::load_step(STEP_RECORD).await?.is_none() {
                let domain = route.domain.clone();
                laravel::db::transaction(async |_| {
                    let now = Utc::now();
                    let snapshot = capture_instance_url(instance_id).await?;
                    apply_instance_url(instance_id, &domain, now).await?;
                    record_step_in_tx(STEP_RECORD, &json!({"snapshot": snapshot}), now).await
                })
                .await
                .map_err(db_err)?;
            }
            match operations::load_step(STEP_APP_URL).await? {
                Some(done) => done["written"].as_bool(),
                None => match write_app_url(&state, instance_id).await {
                    Ok(written) => {
                        operations::record_step(STEP_APP_URL, &json!({"written": written})).await?;
                        Some(written)
                    }
                    Err(e) => {
                        let rollback = json!({"error": format!("route.app_url_failed: {e}")});
                        operations::record_step(STEP_ROLLBACK_START, &rollback).await?;
                        return finish_create_rollback(&state, &route, &rollback).await;
                    }
                },
            }
        }
        None => None,
    };
    rdb::set_status(id, "active", Utc::now())
        .await
        .map_err(db_err)?;
    let route = rdb::get(id).await.map_err(db_err)?.map(view);
    Ok(json!({"route": route, "caddy": caddy, "app_url_written": written}))
}

async fn finish_create_rollback(state: &AppState, route: &Route, rollback: &Value) -> JobResult {
    let error = rollback["error"]
        .as_str()
        .unwrap_or("route.create failed")
        .to_owned();
    if operations::load_step(STEP_ROLLBACK_RECORD).await?.is_none() {
        let snapshot: InstanceUrlSnapshot = operations::load_step(STEP_RECORD)
            .await?
            .and_then(|v| serde_json::from_value(v["snapshot"].clone()).ok())
            .unwrap_or_default();
        laravel::db::transaction(async |_| {
            let now = Utc::now();
            rdb::set_status(route.id, "failed", now).await?;
            if let Some(instance_id) = route.instance_id {
                restore_instance_url(instance_id, &snapshot, now).await?;
            }
            record_step_in_tx(STEP_ROLLBACK_RECORD, &json!({}), now).await
        })
        .await
        .map_err(db_err)?;
    }
    if operations::load_step(STEP_ROLLBACK_CONVERGE)
        .await?
        .is_none()
    {
        if let Err(again) = converge_step(state, &route.node, &[], None, "rollback").await {
            tracing::warn!(
                route = route.id,
                error = %again,
                "withdrawing the failed Route after APP_URL error failed"
            );
        }
        operations::record_step(STEP_ROLLBACK_CONVERGE, &json!({})).await?;
    }
    match route.instance_id {
        Some(instance_id) => Err(rollback_app_url(state, instance_id, &route.domain, error).await?),
        None => Err(error),
    }
}

// ---- list and show ----

#[derive(Deserialize)]
struct ListQuery {
    node: Option<String>,
    instance: Option<String>,
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let before = q
        .cursor
        .as_deref()
        .map(|c| {
            decode_cursor(c)?
                .parse::<i64>()
                .map_err(|_| ApiError::validation("cursor", "invalid cursor"))
        })
        .transpose()?;
    let instance = q
        .instance
        .as_deref()
        .map(|i| {
            i.parse::<i64>()
                .map_err(|_| ApiError::validation("instance", "instance must be an Instance id"))
        })
        .transpose()?;
    let mut routes = rdb::list(q.node.as_deref(), instance, before, limit + 1).await?;
    let next = if routes.len() > limit {
        routes.truncate(limit);
        routes.last().map(|r| encode_cursor(&r.id.to_string()))
    } else {
        None
    };
    Ok(page(routes.into_iter().map(view).collect::<Vec<_>>(), next))
}

async fn show(Path(id): Path<String>) -> ApiResult {
    Ok(data(record(&id).await?))
}

/// The Route as route:show shows it, also for a record event.
async fn record(id: &str) -> ApiResult<Value> {
    Ok(view(find(id).await?))
}

// ---- destroy ----

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DestroyBody {
    #[serde(default)]
    force: bool,
}

async fn destroy(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let DestroyBody { force } = optional_json(&body)?;
    let route = find(&id).await?;
    if route.status == "removing" {
        return Err(ApiError::conflict(
            "route.publication_held",
            format!("route {} is already being removed", route.id),
        ));
    }
    assert_detachable(&route).await?;
    // Forced on an unavailable node: the record goes now; the node's next converge drops the site.
    let contact = match serving_node(&state, &route.node).await {
        Ok(_) => true,
        Err(e) if force && e.code == "route.executor_unavailable" => false,
        Err(e) => return Err(e),
    };
    // Checked again with the write, so an Instance that became active meanwhile still keeps its Route
    // and concurrent Route publications on the node cannot slip past admission.
    let (route, previous, op, claim) = super::transaction(async || {
        let route = find(&id).await?;
        if route.status == "removing" {
            return Err(ApiError::conflict(
                "route.publication_held",
                format!("route {} is already being removed", route.id),
            ));
        }
        assert_detachable(&route).await?;
        let claim = claim_publication(&state, std::slice::from_ref(&route.node))?;
        ensure_no_running_publication(&route.node).await?;
        ensure_instances_free(route.instance_id.as_slice()).await?;
        let previous = route.status.clone();
        rdb::set_status(route.id, "removing", Utc::now()).await?;
        let input = json!({"route_id": route.id, "domain": route.domain, "force": force,
            "previous": previous, "contact": contact, "instance_id": route.instance_id});
        let op = operations::record(&route.node, kind::DESTROY, input).await?;
        Ok((route, previous, op, claim))
    })
    .await?;
    let node = route.node.clone();
    operations::run(&state, op.clone(), move |s| async move {
        let res = destroy_job(s, node, route.id, previous, contact).await;
        drop(claim);
        res
    });
    Ok(accepted(op))
}

/// Orbit's `route_destroy::project_success` and `RouteAssociationGuard::assertTargetsDetachable`:
/// an active Instance keeps its live (`active` or `activating`) Route, even when forced. Its
/// domain, `APP_URL` and every later release need it; destroy the Instance first. A `pending` or
/// `failed` Route was never activated and can be destroyed.
async fn assert_detachable(route: &Route) -> ApiResult<()> {
    if !matches!(route.status.as_str(), "active" | "activating") {
        return Ok(());
    }
    let Some(id) = route.instance_id else {
        return Ok(());
    };
    if rdb::instance_target(id).await?.is_some_and(|t| t.active) {
        return Err(ApiError::conflict(
            "route.target_conflict",
            format!(
                "active instance {id} must remain associated with route {}",
                route.id
            ),
        ));
    }
    Ok(())
}

async fn destroy_job(
    state: AppState,
    node: String,
    id: i64,
    previous: String,
    contact: bool,
) -> JobResult {
    let res = if contact {
        converge(&state, &node, &[], None).await
    } else {
        Ok(json!({"contacted": false}))
    };
    match &res {
        Ok(_) => rdb::delete(id).await.map_err(db_err)?,
        Err(_) => rdb::set_status(id, &previous, Utc::now())
            .await
            .map_err(db_err)?,
    }
    res.map(|caddy| json!({"route_id": id, "caddy": caddy}))
}

// ---- update ----

const UPDATE_KEYS: [&str; 3] = ["domain", "publication", "web_root"];

/// route:update (Orbit's `UpdateRouteRequest`): a new domain or publication, then the node's Caddy renders it again.
/// `web_root` is accepted only as null: a Route serves its Instance's own root or its upstream, as on create.
async fn update(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let Value::Object(body) = body else {
        return Err(ApiError::validation(
            "body",
            "the request body must be a JSON object",
        ));
    };
    if let Some(k) = body.keys().find(|k| !UPDATE_KEYS.contains(&k.as_str())) {
        return Err(ApiError::validation(k, "is not a supported member"));
    }
    if body.is_empty() {
        return Err(ApiError::validation(
            "body",
            "Provide at least one Route update.",
        ));
    }
    if body.get("web_root").is_some_and(|v| !v.is_null()) {
        return Err(ApiError::validation(
            "web_root",
            "web_root is not supported: an Instance's FrankenPHP serves the Instance's own root",
        ));
    }
    let route = find(&id).await?;
    let domain = match body.get("domain") {
        None => route.domain.clone(),
        Some(d) => d.as_str().and_then(normalize_domain).ok_or_else(|| {
            ApiError::validation(
                "domain",
                "domain must be a hostname of at least two labels (letters, digits and -), with no wildcards, at most 253",
            )
        })?,
    };
    let publication = match body.get("publication") {
        None => route.publication.clone(),
        Some(p) => p
            .as_str()
            .filter(|p| ["private", "public"].contains(p))
            .ok_or_else(|| {
                ApiError::validation("publication", "publication must be private or public")
            })?
            .to_owned(),
    };
    let op = start_update(&state, route, domain, publication).await?;
    Ok(accepted(op))
}

/// Starts route.update of `route` to `domain` and `publication`. instance:rename uses it for its own Route's domain.
pub(crate) async fn start_update(
    state: &AppState,
    route: Route,
    domain: String,
    publication: String,
) -> ApiResult<db::Operation> {
    if publication == "private" && !domain.ends_with(&format!(".{}", state.domain_suffix)) {
        return Err(ApiError::validation(
            "domain",
            format!("a private domain must end in .{}", state.domain_suffix),
        ));
    }
    assert_domain_available(&domain, &state.domain_suffix)?;
    require_active(&route)?;
    serving_node(state, &route.node).await?;
    let (route, op, claim) = super::transaction(async || {
        let route = rdb::get(route.id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("route {} not found", route.id)))?;
        require_active(&route)?;
        let claim = claim_publication(state, std::slice::from_ref(&route.node))?;
        ensure_no_running_publication(&route.node).await?;
        ensure_instances_free(route.instance_id.as_slice()).await?;
        if rdb::domain_taken(&domain, Some(route.id)).await? {
            return Err(domain_conflict(&domain));
        }
        let input = json!({"route_id": route.id, "domain": domain, "publication": publication,
            "instance_id": route.instance_id,
            "previous": {"domain": route.domain, "publication": route.publication}});
        let op = operations::record(&route.node, kind::UPDATE, input).await?;
        Ok((route, op, claim))
    })
    .await?;
    operations::run(state, op.clone(), move |s| async move {
        let res = update_job(s, route, domain, publication).await;
        drop(claim);
        res
    });
    Ok(op)
}

const STEP_RECORD: &str = "forward.record";
const STEP_CONVERGE: &str = "forward.converge";
const STEP_APP_URL: &str = "forward.app_url";
const STEP_ROLLBACK_START: &str = "rollback.start";
const STEP_ROLLBACK_RECORD: &str = "rollback.record";
const STEP_ROLLBACK_CONVERGE: &str = "rollback.converge";
const STEP_ROLLBACK_APP_URL: &str = "rollback.app_url";

/// Records the new domain and publication (and an Instance's own domain with it), then renders the node's Caddy. A
/// new domain also becomes the target Instance's `APP_URL` (Orbit's route.update step "Write the new APP_URL"), stored
/// and written to the Instance's `.env`. A failed render or write records `rollback.start` in `operation_steps` and
/// puts the records (and Caddy, when already converged) back; a Gateway restart mid-rollback continues the rollback
/// and never replays the forward path. While the update runs it reserves the previous domain (`db::routes`), so no
/// other Route takes it before the rollback can.
async fn update_job(
    state: AppState,
    route: Route,
    domain: String,
    publication: String,
) -> JobResult {
    let own = match route.instance_id {
        Some(i) => crate::db::instances::get(i)
            .await
            .map_err(db_err)?
            // Its own Route: the Instance's domain is the Route's previous one, or already the new one when the job
            // runs again after a restart.
            .filter(|i| {
                i.domain.as_deref() == Some(route.domain.as_str())
                    || i.domain.as_deref() == Some(domain.as_str())
            })
            .map(|i| i.id),
        None => None,
    };
    let app_url = route.instance_id.filter(|_| domain != route.domain);
    if let Some(rollback) = operations::load_step(STEP_ROLLBACK_START).await? {
        return finish_update_rollback(&state, &route, &domain, app_url, &rollback).await;
    }
    if operations::load_step(STEP_RECORD).await?.is_none() {
        record_route_update(route.id, own, app_url, &domain, &publication).await?;
    }
    let caddy = match operations::load_step(STEP_CONVERGE).await? {
        Some(done) => done,
        None => match converge_step(&state, &route.node, &[], None, "forward").await {
            Ok(caddy) => {
                operations::record_step(STEP_CONVERGE, &caddy).await?;
                caddy
            }
            Err(e) => {
                let rollback = json!({"error": e, "converge": false});
                operations::record_step(STEP_ROLLBACK_START, &rollback).await?;
                return finish_update_rollback(&state, &route, &domain, app_url, &rollback).await;
            }
        },
    };
    let written = match app_url {
        Some(i) => match operations::load_step(STEP_APP_URL).await? {
            Some(done) => done["written"].as_bool(),
            None => match write_app_url(&state, i).await {
                Ok(written) => {
                    operations::record_step(STEP_APP_URL, &json!({"written": written})).await?;
                    Some(written)
                }
                Err(e) => {
                    let rollback = json!({
                        "error": format!("route.app_url_failed: {e}"),
                        "converge": true,
                    });
                    operations::record_step(STEP_ROLLBACK_START, &rollback).await?;
                    return finish_update_rollback(&state, &route, &domain, app_url, &rollback)
                        .await;
                }
            },
        },
        None => None,
    };
    let route = rdb::get(route.id).await.map_err(db_err)?.map(view);
    Ok(json!({"route": route, "caddy": caddy, "app_url_written": written}))
}

/// Records the new domain and publication, the own Instance's domain and the target Instance's new `APP_URL`, with
/// `forward.record` in one transaction. The step keeps a snapshot of the target Instance's `domain` and `APP_URL`
/// from before, so a rollback (also after a Gateway restart) restores a customized `APP_URL` verbatim.
async fn record_route_update(
    route_id: i64,
    own: Option<i64>,
    app_url: Option<i64>,
    domain: &str,
    publication: &str,
) -> Result<(), String> {
    let recorded = laravel::db::transaction(async |_| {
        let now = Utc::now();
        let snapshot = match app_url {
            Some(i) => capture_instance_url(i).await?,
            None => InstanceUrlSnapshot::default(),
        };
        if !rdb::update(route_id, domain, publication, None, now).await? {
            return Ok(false);
        }
        if let Some(i) = own {
            crate::db::instances::rename(i, None, Some(domain), now).await?;
        }
        if let Some(i) = app_url {
            let url = json!(format!("https://{domain}"));
            crate::db::instances::put_environment(i, "APP_URL", &url).await?;
        }
        record_step_in_tx(STEP_RECORD, &json!({"snapshot": snapshot}), now).await?;
        Ok(true)
    })
    .await
    .map_err(db_err)?;
    if recorded {
        Ok(())
    } else {
        Err(format!(
            "route.domain_conflict: another Route already serves {domain}"
        ))
    }
}

/// Puts the previous domain and publication back on the Route and restores the target Instance's `domain` and
/// `APP_URL` from `forward.record`'s snapshot (an own Instance's domain is in it), with `rollback.record`. The running
/// update reserved the previous domain, so no other Route took it meanwhile.
async fn restore_route_update(route: &Route, app_url: Option<i64>) -> Result<(), String> {
    let snapshot: Option<InstanceUrlSnapshot> = operations::load_step(STEP_RECORD)
        .await?
        .map(|v| serde_json::from_value(v["snapshot"].clone()).unwrap_or_default());
    let restored = laravel::db::transaction(async |_| {
        let now = Utc::now();
        if !rdb::update(route.id, &route.domain, &route.publication, None, now).await? {
            return Ok(false);
        }
        if let (Some(i), Some(snapshot)) = (app_url, &snapshot) {
            restore_instance_url(i, snapshot, now).await?;
        }
        record_step_in_tx(STEP_ROLLBACK_RECORD, &json!({}), now).await?;
        Ok(true)
    })
    .await
    .map_err(db_err)?;
    if restored {
        Ok(())
    } else {
        Err(format!(
            "route.domain_conflict: another Route already serves {}",
            route.domain
        ))
    }
}

async fn finish_update_rollback(
    state: &AppState,
    route: &Route,
    withdrawn: &str,
    app_url: Option<i64>,
    rollback: &Value,
) -> JobResult {
    let error = rollback["error"]
        .as_str()
        .unwrap_or("route.update failed")
        .to_owned();
    let revert_caddy = rollback["converge"].as_bool().unwrap_or(false);
    if operations::load_step(STEP_ROLLBACK_RECORD).await?.is_none() {
        restore_route_update(route, app_url).await?;
    }
    if revert_caddy
        && operations::load_step(STEP_ROLLBACK_CONVERGE)
            .await?
            .is_none()
    {
        if let Err(again) = converge_step(state, &route.node, &[], None, "rollback").await {
            tracing::warn!(
                route = route.id,
                error = %again,
                "putting the previous Route back failed"
            );
        }
        operations::record_step(STEP_ROLLBACK_CONVERGE, &json!({})).await?;
    }
    // Only a failed APP_URL write (after Caddy converged) can have reached the Instance's `.env` and units.
    match app_url.filter(|_| revert_caddy) {
        Some(instance_id) => Err(rollback_app_url(state, instance_id, withdrawn, error).await?),
        None => Err(error),
    }
}

/// Snapshot of an Instance's recorded `domain` and `APP_URL` before a Route Operation updates
/// them, so a rollback (also after a Gateway restart) restores them verbatim.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
struct InstanceUrlSnapshot {
    domain: Option<String>,
    app_url: Option<String>,
}

async fn capture_instance_url(instance_id: i64) -> db::Result<InstanceUrlSnapshot> {
    Ok(match crate::db::instances::get(instance_id).await? {
        Some(i) => InstanceUrlSnapshot {
            domain: i.domain,
            app_url: i
                .environment
                .get("APP_URL")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        None => InstanceUrlSnapshot::default(),
    })
}

async fn apply_instance_url(instance_id: i64, domain: &str, now: DateTime<Utc>) -> db::Result<()> {
    crate::db::instances::set_domain(instance_id, Some(domain), now).await?;
    crate::db::instances::put_environment(
        instance_id,
        "APP_URL",
        &json!(format!("https://{domain}")),
    )
    .await?;
    Ok(())
}

async fn restore_instance_url(
    instance_id: i64,
    snapshot: &InstanceUrlSnapshot,
    now: DateTime<Utc>,
) -> db::Result<()> {
    crate::db::instances::set_domain(instance_id, snapshot.domain.as_deref(), now).await?;
    match &snapshot.app_url {
        Some(url) => {
            crate::db::instances::put_environment(instance_id, "APP_URL", &json!(url)).await?;
        }
        None => {
            crate::db::instances::delete_environment(instance_id, "APP_URL").await?;
        }
    }
    Ok(())
}

async fn record_step_in_tx(step: &str, result: &Value, now: DateTime<Utc>) -> db::Result<()> {
    if let Some(op) = operations::current_operation() {
        db::put_operation_step(op, step, result, now).await?;
    }
    Ok(())
}

/// Writes the stored `APP_URL` to Instance `id`'s `.env` (and re-projects/restarts any dev-server
/// preset Processes on a development Instance so allowed hosts and dev-server origins follow the
/// new domain): the line itself on an active development Instance, the whole `.env` of a
/// production Instance's live release. `false` when the Instance has nothing to write to now (not
/// active, asleep, or no live release); its next deploy or `env:sync` writes the stored value.
async fn write_app_url(state: &AppState, id: i64) -> Result<bool, String> {
    use crate::db::instances as idb;
    let Some(i) = idb::get(id).await.map_err(db_err)? else {
        return Ok(false);
    };
    if i.status != idb::status::ACTIVE || (!i.is_production() && i.power != idb::power::AWAKE) {
        if !i.is_production() {
            operations::processes::sync_dev_server_environment(state, id, "dev-server-env").await?;
        }
        return Ok(false);
    }
    if i.is_production() {
        if i.release_live.is_none() {
            return Ok(false);
        }
        operations::production::sync_environment(state.clone(), id).await?;
    } else {
        let keys = vec!["APP_URL".to_owned()];
        operations::environment::job(state.clone(), id, "update".into(), keys, false).await?;
        operations::processes::sync_dev_server_environment(state, id, "dev-server-env").await?;
    }
    Ok(true)
}

// ---- target ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetBody {
    instance_id: i64,
}

async fn target_set(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<TargetBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let route = find(&id).await?;
    require_active(&route)?;
    let target = rdb::instance_target(body.instance_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("instance {} not found", body.instance_id)))?;
    check_target(&route, &target).await?;
    serving_node(&state, &route.node).await?;
    let (route, target_id, unchanged, op, claim) = super::transaction(async || {
        let route = find(&id).await?;
        require_active(&route)?;
        let target = rdb::instance_target(body.instance_id)
            .await?
            .ok_or_else(|| {
                ApiError::not_found(format!("instance {} not found", body.instance_id))
            })?;
        check_target(&route, &target).await?;
        let claim = claim_publication(&state, std::slice::from_ref(&route.node))?;
        ensure_no_running_publication(&route.node).await?;
        let mut touched = vec![target.id];
        touched.extend(route.instance_id.filter(|&previous| previous != target.id));
        ensure_instances_free(&touched).await?;
        let unchanged = route.instance_id == Some(target.id);
        let input = json!({"route_id": route.id, "instance_id": target.id, "changed": !unchanged,
            "previous_instance_id": route.instance_id});
        let op = operations::record(&route.node, kind::TARGET_SET, input).await?;
        Ok((route, target.id, unchanged, op, claim))
    })
    .await?;
    let node = route.node.clone();
    operations::run(&state, op.clone(), move |s| async move {
        let res = target_job(s, node, route.id, target_id, unchanged).await;
        drop(claim);
        res
    });
    Ok(accepted(op))
}

/// Only an active Route changes target, domain or publication, as Orbit's `RouteTargetState` and route update plan: a
/// Route that never went live, or is being removed, is not on its node's Caddy, so the change would publish nothing. A
/// failed Route goes with route:destroy, or comes back with an identical route:create.
fn require_active(route: &Route) -> ApiResult<()> {
    if route.status == "active" {
        return Ok(());
    }
    Err(ApiError::conflict(
        "route.target_conflict",
        format!(
            "route {} is {}, not active; remove it with route:destroy",
            route.id, route.status
        ),
    ))
}

/// An app Route serves an active Instance whose Project serves web pages.
fn servable(target: &rdb::InstanceTarget) -> ApiResult<()> {
    if !target.active {
        return Err(ApiError::conflict(
            "route.target_inactive",
            format!("instance {} is not active", target.id),
        ));
    }
    if target.web_port.is_none() {
        return Err(ApiError::conflict(
            "route.target_conflict",
            format!("instance {} serves no web pages", target.id),
        ));
    }
    Ok(())
}

/// The target must be an active Instance of the Route's Project on the Route's node, and any
/// different prior Instance must be detachable (not active), matching Orbit's
/// `RouteAssociationGuard::assertTargetsDetachable`.
async fn check_target(route: &Route, target: &rdb::InstanceTarget) -> ApiResult<()> {
    let Some(current) = route.instance_id else {
        return Err(ApiError::conflict(
            "route.target_conflict",
            "a custom proxy Route has no Instance target",
        ));
    };
    let current_target = rdb::instance_target(current).await?;
    if current_target.is_some_and(|c| c.project_id != target.project_id) {
        return Err(ApiError::conflict(
            "route.target_app_conflict",
            format!("instance {} belongs to another Project", target.id),
        ));
    }
    servable(target)?;
    assert_assignable(target.id, Some(route.id)).await?;
    if target.node != route.node {
        return Err(ApiError::conflict(
            "route.target_conflict",
            format!("instance {} runs on another node", target.id),
        ));
    }
    if current != target.id {
        assert_detachable(route).await?;
    }
    Ok(())
}

async fn target_job(
    state: AppState,
    node: String,
    id: i64,
    instance_id: i64,
    unchanged: bool,
) -> JobResult {
    if unchanged {
        return Ok(json!({"route_id": id, "changed": false}));
    }
    let route = rdb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("route {id} was removed"))?;
    if let Some(rollback) = operations::load_step(STEP_ROLLBACK_START).await? {
        return finish_target_rollback(&state, &node, &route.domain, id, instance_id, &rollback)
            .await;
    }
    let caddy = match operations::load_step(STEP_CONVERGE).await? {
        Some(done) => done,
        None => {
            let caddy =
                converge_step(&state, &node, &[], Some((id, instance_id)), "forward").await?;
            operations::record_step(STEP_CONVERGE, &caddy).await?;
            caddy
        }
    };
    if operations::load_step(STEP_RECORD).await?.is_none() {
        let domain = route.domain.clone();
        let previous_instance_id = route.instance_id;
        laravel::db::transaction(async |_| {
            let now = Utc::now();
            let snapshot = capture_instance_url(instance_id).await?;
            rdb::set_instance(id, instance_id, now).await?;
            apply_instance_url(instance_id, &domain, now).await?;
            record_step_in_tx(
                STEP_RECORD,
                &json!({"previous_instance_id": previous_instance_id, "snapshot": snapshot}),
                now,
            )
            .await
        })
        .await
        .map_err(db_err)?;
    }
    let written = match operations::load_step(STEP_APP_URL).await? {
        Some(done) => done["written"].as_bool(),
        None => match write_app_url(&state, instance_id).await {
            Ok(written) => {
                operations::record_step(STEP_APP_URL, &json!({"written": written})).await?;
                Some(written)
            }
            Err(e) => {
                let rollback = json!({"error": format!("route.app_url_failed: {e}")});
                operations::record_step(STEP_ROLLBACK_START, &rollback).await?;
                return finish_target_rollback(
                    &state,
                    &node,
                    &route.domain,
                    id,
                    instance_id,
                    &rollback,
                )
                .await;
            }
        },
    };
    Ok(json!({
        "route_id": id,
        "changed": true,
        "caddy": caddy,
        "app_url_written": written,
    }))
}

async fn finish_target_rollback(
    state: &AppState,
    node: &str,
    withdrawn: &str,
    id: i64,
    instance_id: i64,
    rollback: &Value,
) -> JobResult {
    let error = rollback["error"]
        .as_str()
        .unwrap_or("route.target_set failed")
        .to_owned();
    if operations::load_step(STEP_ROLLBACK_RECORD).await?.is_none() {
        let recorded = operations::load_step(STEP_RECORD).await?;
        let previous_instance_id = recorded
            .as_ref()
            .and_then(|v| v["previous_instance_id"].as_i64());
        let snapshot: InstanceUrlSnapshot = recorded
            .as_ref()
            .and_then(|v| serde_json::from_value(v["snapshot"].clone()).ok())
            .unwrap_or_default();
        laravel::db::transaction(async |_| {
            let now = Utc::now();
            if let Some(prev) = previous_instance_id {
                rdb::set_instance(id, prev, now).await?;
            }
            restore_instance_url(instance_id, &snapshot, now).await?;
            record_step_in_tx(STEP_ROLLBACK_RECORD, &json!({}), now).await
        })
        .await
        .map_err(db_err)?;
    }
    if operations::load_step(STEP_ROLLBACK_CONVERGE)
        .await?
        .is_none()
    {
        if let Err(again) = converge_step(state, node, &[], None, "rollback").await {
            tracing::warn!(
                route = id,
                error = %again,
                "putting the previous Route target back failed"
            );
        }
        operations::record_step(STEP_ROLLBACK_CONVERGE, &json!({})).await?;
    }
    Err(rollback_app_url(state, instance_id, withdrawn, error).await?)
}

/// The last rollback step after a failed APP_URL write: the forward write may already have put the withdrawn domain in
/// the Instance's `.env` and units, so the restored `APP_URL` is written again and each unit rendered for the withdrawn
/// domain renders again. Recorded as `rollback.app_url`, with named orders, so a rollback that runs again after a
/// Gateway restart neither repeats it nor reuses a forward order's id. Answers the Operation's error, extended when
/// this write fails too.
async fn rollback_app_url(
    state: &AppState,
    instance_id: i64,
    withdrawn: &str,
    error: String,
) -> Result<String, String> {
    if operations::load_step(STEP_ROLLBACK_APP_URL)
        .await?
        .is_some()
    {
        return Ok(error);
    }
    let error = match restore_app_url(state, instance_id, withdrawn).await {
        Ok(()) => error,
        Err(again) => format!("{error}; writing the previous APP_URL back failed too: {again}"),
    };
    operations::record_step(STEP_ROLLBACK_APP_URL, &json!({})).await?;
    Ok(error)
}

/// Writes Instance `id`'s restored `APP_URL` to its `.env` and renders again its units rendered for another domain, as
/// [`write_app_url`] does forward. An Instance with nothing to write to now (not active, asleep, no live release) gets
/// them on its next deploy, `env:sync` or wake. A development Instance that stores no `APP_URL` loses the line the
/// forward write put there for the `withdrawn` domain; a production release's `.env` is rendered whole from the store,
/// so it has no `APP_URL` line either.
async fn restore_app_url(state: &AppState, id: i64, withdrawn: &str) -> Result<(), String> {
    use crate::db::instances as idb;
    let Some(i) = idb::get(id).await.map_err(db_err)? else {
        return Ok(());
    };
    if i.status != idb::status::ACTIVE || (!i.is_production() && i.power != idb::power::AWAKE) {
        return Ok(());
    }
    if i.is_production() {
        if i.release_live.is_some() {
            operations::production::sync_environment_step(state, id, "rollback-env").await?;
        }
        return Ok(());
    }
    if i.environment.contains_key("APP_URL") {
        let keys = vec!["APP_URL".to_owned()];
        operations::environment::write_step(state, id, keys, "rollback-app-url").await?;
    } else {
        let line = operations::instances::render_value(&json!(format!("https://{withdrawn}")));
        let lines = [("APP_URL".to_owned(), line)];
        operations::environment::remove_step(state, id, &lines, "rollback-app-url").await?;
    }
    operations::processes::sync_dev_server_environment(state, id, "rollback-dev-server-env")
        .await?;
    Ok(())
}

// ---- converge ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConvergeBody {
    node: String,
}

/// Renders a node's Routes again (Orbit's `orbit:caddy-build NODE`), for example after a failure.
async fn converge_node(
    state: Inject<AppState>,
    body: Result<Json<ConvergeBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    serving_node(&state, &body.node).await?;
    let (op, claim) = super::transaction(async || {
        let claim = claim_publication(&state, std::slice::from_ref(&body.node))?;
        ensure_no_running_publication(&body.node).await?;
        let op = operations::record(&body.node, kind::CADDY_CONVERGE, json!({"node": body.node}))
            .await?;
        Ok((op, claim))
    })
    .await?;
    let node = body.node.clone();
    operations::run(&state, op.clone(), move |s| async move {
        let res = converge(&s, &node, &[], None).await;
        drop(claim);
        res
    });
    Ok(accepted(op))
}

/// The site the agent renders for one Route: a custom proxy's upstream, or the FrankenPHP port of the Instance an app
/// Route serves (Orbit's container site: `<address>:8080` on the node's Instance bridge). `None` while that Instance has
/// no container yet. An app Route carries the wake handler (Orbit's `container_wake`): while its development Instance
/// sleeps, a visit first goes to `activation_origin`'s runtime activation endpoint.
pub fn site(
    r: &Route,
    target: Option<&rdb::InstanceTarget>,
    activation_origin: &str,
) -> Result<Option<Value>, String> {
    // A production Instance's site imports its upstream file, which serves 503 until the first release switches it.
    if let (None, Some(t)) = (&r.upstream, target)
        && t.production
    {
        return Ok(Some(json!({
            "id": r.id, "domain": r.domain, "publication": r.publication, "release": t.id,
        })));
    }
    let upstream = match (&r.upstream, r.instance_id) {
        (Some(upstream), _) => upstream.clone(),
        (None, Some(id)) => {
            let t = target
                .ok_or_else(|| format!("route {} serves instance {id}, which is gone", r.id))?;
            let Some(address) = &t.address else {
                return Ok(None);
            };
            let port = t.web_port.ok_or_else(|| {
                format!(
                    "route {} serves instance {id}, which serves no web pages",
                    r.id
                )
            })?;
            format!("http://{address}:{port}")
        }
        (None, None) => return Err(format!("route {} has no target", r.id)),
    };
    let mut site = json!({
        "id": r.id, "domain": r.domain, "publication": r.publication, "upstream": upstream,
    });
    if let (None, Some(id)) = (&r.upstream, r.instance_id) {
        site["wake"] = json!({"instance_id": id, "activation_origin": activation_origin});
        if let Some(vite) = target.and_then(wanted_vite) {
            site["vite_upstream"] = json!(vite);
        }
    }
    Ok(Some(site))
}

/// The Routes a converge publishes: every active Route, and the pending ones the Operation publishes now. Another
/// pending Route (an Instance create or clone that has not reached its Route yet) and a failed one stay off Caddy.
pub fn published(routes: Vec<Route>, publishing: &[i64]) -> Vec<Route> {
    routes
        .into_iter()
        .filter(|r| r.status == "active" || (r.status == "pending" && publishing.contains(&r.id)))
        .collect()
}

/// Sends the node every Route it serves; `publishing` names the pending Routes this converge makes live, and
/// `retarget` points one Route at another Instance. The node skips a production site whose `upstream.caddy` is not
/// there yet and serves the rest; a skipped Route this converge must serve fails it.
pub async fn converge(
    state: &AppState,
    node: &str,
    publishing: &[i64],
    retarget: Option<(i64, i64)>,
) -> JobResult {
    converge_with(state, node, publishing, retarget, None).await
}

/// [`converge`] with an explicit order step name, so multi-step jobs and rollbacks never share or shift order ids on
/// resume.
pub async fn converge_step(
    state: &AppState,
    node: &str,
    publishing: &[i64],
    retarget: Option<(i64, i64)>,
    step: &str,
) -> JobResult {
    converge_with(state, node, publishing, retarget, Some(step)).await
}

/// Converges `node`'s Caddy for an out-of-band Operation (`instance.deploy`, a Process change) under the per-node
/// Route publication hold (`route_locks`, and no other running Route-publishing Operation on `node`). While another
/// publication holds the node it waits, as Orbit's Process admission lock does, up to `state.process_admission_wait`,
/// then fails `route.publication_held`. With `instance`, it reads under the hold whether Caddy still serves another
/// dev server than that Instance runs, and converges only then: the holder's own converge often published it already
/// (answers `null` then).
pub(crate) async fn converge_held_step(
    state: &AppState,
    node: &str,
    step: &str,
    instance: Option<i64>,
) -> JobResult {
    let deadline = tokio::time::Instant::now() + state.process_admission_wait;
    let claim = loop {
        let busy = match state
            .route_locks
            .claim(std::slice::from_ref(&node.to_owned()))
        {
            Ok(claim) => {
                if rdb::has_running_publication_except(node, operations::current_operation())
                    .await
                    .map_err(db_err)?
                {
                    node.to_owned()
                } else {
                    break claim;
                }
            }
            Err(busy) => busy,
        };
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(format!(
                "route.publication_held: another Route publication is running on node {busy}"
            ));
        }
        tokio::time::sleep(operations::instances::HOLD_POLL.min(deadline - now)).await;
    };
    if let Some(id) = instance
        && !dev_server_stale(id).await.map_err(db_err)?
    {
        return Ok(Value::Null);
    }
    let converged = converge_step(state, node, &[], None, step).await;
    drop(claim);
    converged.map_err(|e| format!("route: {e}"))
}

async fn converge_with(
    state: &AppState,
    node: &str,
    publishing: &[i64],
    retarget: Option<(i64, i64)>,
    step: Option<&str>,
) -> JobResult {
    let sites = {
        let mut routes = published(rdb::served_on(node).await.map_err(db_err)?, publishing);
        if let Some((id, instance)) = retarget {
            for r in routes.iter_mut().filter(|r| r.id == id) {
                r.instance_id = Some(instance);
            }
        }
        let mut sites = Vec::with_capacity(routes.len());
        for r in &routes {
            let target = match r.instance_id {
                Some(id) => rdb::instance_target(id).await.map_err(db_err)?,
                None => None,
            };
            sites.extend(site(r, target.as_ref(), &state.gateway_url)?);
        }
        sites
    };
    let out = match step {
        Some(step) => {
            operations::send_step(
                state,
                node,
                action::ROUTE_CADDY_CONVERGE,
                step,
                json!({"sites": &sites}),
            )
            .await?
        }
        None => {
            operations::send_action(
                state,
                node,
                action::ROUTE_CADDY_CONVERGE,
                json!({"sites": &sites}),
            )
            .await?
        }
    };
    let required: Vec<i64> = publishing
        .iter()
        .copied()
        .chain(retarget.map(|(id, _)| id))
        .collect();
    if let Some(id) = unserved(&out, &required) {
        return Err(format!(
            "route.target_not_ready: route {id}'s production Instance has no upstream.caddy on node {node}"
        ));
    }
    let skipped = |id: i64| unserved(&out, &[id]).is_some();
    for site in &sites {
        let Some(id) = site["id"].as_i64().filter(|id| !skipped(*id)) else {
            continue;
        };
        rdb::set_published_vite(id, site["vite_upstream"].as_str())
            .await
            .map_err(db_err)?;
    }
    Ok(out)
}

/// The dev-server upstream Caddy should serve for the app Routes of `target`, while it runs a dev server.
fn wanted_vite(target: &rdb::InstanceTarget) -> Option<String> {
    let (address, port) = (target.address.as_ref()?, target.vite_port?);
    Some(format!("http://{address}:{port}"))
}

/// Whether Caddy serves an active app Route of Instance `instance_id` with another dev-server upstream than the
/// Instance now runs: an Operation that changed its dev server must then converge the node. Comparing with what Caddy
/// last published, not with the Instance's state before the change, keeps a converge that failed earlier from being
/// lost on retry. A Route whose published upstream was never recorded counts as stale, so the first such Operation
/// converges and records it. A production Instance runs no dev server and Caddy never served one for it.
pub(crate) async fn dev_server_stale(instance_id: i64) -> laravel::Result<bool> {
    let published = rdb::published_vites(instance_id).await?;
    if published.is_empty() {
        return Ok(false);
    }
    let Some(target) = rdb::instance_target(instance_id).await? else {
        return Ok(false);
    };
    if target.production {
        return Ok(false);
    }
    let wanted = wanted_vite(&target);
    Ok(published.iter().any(|p| match p {
        rdb::PublishedVite::Unknown => true,
        rdb::PublishedVite::Known(vite) => *vite != wanted,
    }))
}

/// The first of `required` the node skipped.
fn unserved(out: &Value, required: &[i64]) -> Option<i64> {
    out["skipped"]
        .as_array()?
        .iter()
        .filter_map(Value::as_i64)
        .find(|id| required.contains(id))
}

fn db_err(err: laravel::Error) -> String {
    tracing::error!(%err, "database error in route operation");
    "database error".into()
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use laravel::Application;

    use super::*;
    use crate::api::tests::{TestState, call, state};

    #[test]
    fn domains_are_normalized_hostnames() {
        assert_eq!(
            normalize_domain(" Docs.Check.Orbit ").as_deref(),
            Some("docs.check.orbit")
        );
        assert_eq!(normalize_domain("a.orbit").as_deref(), Some("a.orbit"));
        assert_eq!(
            normalize_domain("a.example.com").as_deref(),
            Some("a.example.com")
        );
        for bad in [
            "",
            "localhost",
            "orbit",
            "*.orbit",
            "*.a.orbit",
            "*.com",
            "a..orbit",
            "-a.orbit",
            "a-.orbit",
            "a b.orbit",
            "a.orbit{",
            "a/b.orbit",
            "a.*.orbit",
        ] {
            assert!(normalize_domain(bad).is_none(), "{bad:?}");
        }
        assert!(crate::api::valid_domain_suffix("orbit"));
        assert!(crate::api::valid_domain_suffix("omega"));
        assert!(crate::api::valid_domain_suffix("dev.orbit"));
        for bad_suffix in ["", "*.orbit", "Orbit", "a..b", "-a", "a-"] {
            assert!(
                !crate::api::valid_domain_suffix(bad_suffix),
                "{bad_suffix:?}"
            );
        }
        for label in RESERVED_PLATFORM_LABELS {
            assert!(is_reserved_domain(&format!("{label}.orbit"), "orbit"));
            assert!(is_reserved_domain(&format!("{label}.omega"), "omega"));
            assert!(is_reserved_domain(&format!("{label}.orbit"), "omega"));
            assert!(!is_reserved_domain(&format!("sub.{label}.orbit"), "orbit"));
        }
        assert!(!is_reserved_domain("shop.orbit", "orbit"));
        assert!(!is_reserved_domain("shop.omega", "omega"));
    }

    #[test]
    fn upstreams_are_stored_in_the_form_caddy_takes() {
        for (raw, stored) in [
            ("http://127.0.0.1:8081", "http://127.0.0.1:8081"),
            ("https://example.com", "https://example.com"),
            ("https://example.com:443", "https://example.com:443"),
            ("http://[::1]:9000", "http://[::1]:9000"),
            ("http://[::1]:9000/", "http://[::1]:9000"),
            // Caddy refuses a path, even `/`: the slash goes before the Route is stored.
            ("http://app.internal:80/", "http://app.internal:80"),
            ("http://App.Internal:09000/", "http://app.internal:9000"),
            ("https://example.com/", "https://example.com"),
        ] {
            assert_eq!(normalize_upstream(raw).as_deref(), Some(stored), "{raw}");
        }
        for bad in [
            "127.0.0.1:80",
            "ftp://a",
            "HTTP://a",
            "http://",
            "http:///",
            "http://a:0",
            "http://a:99999",
            "http://a b",
            "http://a}\nrespond 200",
            "http://a/path",
            "http://a//",
            "http://[zz]:1",
            "http://[::1]x",
            // Caddy: conflicting scheme and port.
            "http://a:443",
            "https://a:80",
            "https://a:80/",
        ] {
            assert_eq!(normalize_upstream(bad), None, "{bad:?}");
        }
    }

    fn proxy(domain: &str) -> Value {
        json!({"domain": domain, "node": "web", "upstream": "http://127.0.0.1:9000"})
    }

    async fn web_node(role: &str, online: bool) {
        db::insert_node("web", "h", &[role.into()], Utc::now())
            .await
            .unwrap();
        db::set_role("web", role, "active", Utc::now())
            .await
            .unwrap();
        if online {
            db::test_heartbeat("web", Utc::now()).await.unwrap();
        }
    }

    async fn post_route(s: &TestState, body: Value) -> (StatusCode, Value) {
        call(s, Method::POST, "/api/v1/routes", Some(body)).await
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_validates_the_body(app: Application) {
        let s = state(&app).await;
        let x = "http://x";
        for (body, code) in [
            (
                json!({"domain": "a.example.com", "node": "web", "upstream": x}),
                "validation.failed",
            ),
            (
                json!({"domain": "a.orbit", "node": "web", "upstream": "x"}),
                "route.upstream_invalid",
            ),
            (
                json!({"domain": "a.orbit", "node": "web"}),
                "validation.failed",
            ),
            (
                json!({"domain": "a.orbit", "upstream": x}),
                "validation.failed",
            ),
            (
                json!({"domain": "a.orbit", "instance_id": 1, "node": "web"}),
                "validation.failed",
            ),
            (
                json!({"domain": "a.orbit", "node": "web", "upstream": x, "web_root": "p"}),
                "validation.failed",
            ),
            (
                json!({"domain": "a.orbit", "process_id": 1}),
                "validation.failed",
            ),
            (
                json!({"domain": "a.orbit", "publication": "open", "node": "web", "upstream": x}),
                "validation.failed",
            ),
            (
                json!({"domain": "a.orbit", "extra": 1}),
                "validation.failed",
            ),
        ] {
            let (status, res) = post_route(&s, body.clone()).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(res["error"]["code"], code, "{body}");
        }
        // A public Route may use any domain; this one stops later, at the unknown node.
        let (status, _) = post_route(
            &s,
            json!({"domain": "a.example.com", "publication": "public", "node": "web", "upstream": x}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // An app Route's Instance must exist.
        let (status, res) = post_route(&s, json!({"domain": "a.orbit", "instance_id": 7})).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(res["error"]["message"], "instance 7 not found");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_needs_an_online_node_with_caddy(app: Application) {
        let s = state(&app).await;
        web_node("database", true).await;
        let (status, res) = post_route(&s, proxy("a.orbit")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.executor_unavailable");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_needs_the_node_online(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", false).await;
        let (_, res) = post_route(&s, proxy("a.orbit")).await;
        assert_eq!(res["error"]["message"], "node web is offline");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_records_a_pending_route_and_refuses_a_taken_domain(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        let (status, res) = post_route(&s, proxy("A.Orbit")).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "route.create");
        assert_eq!(res["data"]["input"]["domain"], "a.orbit");

        let (status, res) = post_route(&s, proxy("a.orbit")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.publication_held");

        // The converge waits on NATS, which is down here; the Route stays pending meanwhile.
        let (_, r) = call(&s, Method::GET, "/api/v1/routes/1", None).await;
        assert_eq!(r["data"]["status"], "pending");
        assert_eq!(r["data"]["targets"], json!([]));
        assert_eq!(r["data"]["upstream"], "http://127.0.0.1:9000");

        let (_, list) = call(&s, Method::GET, "/api/v1/routes", None).await;
        assert_eq!(list["data"][0]["domain"], "a.orbit");
        let (status, _) = call(&s, Method::GET, "/api/v1/routes/nope", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn list_filters_by_node_and_instance(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", false).await;
        db::insert_node("other", "h", &[], Utc::now())
            .await
            .unwrap();
        for (domain, node, instance) in [("a.orbit", "web", Some(7)), ("b.orbit", "other", None)] {
            rdb::insert(
                &NewRoute {
                    domain: domain.into(),
                    publication: "private".into(),
                    node: node.into(),
                    instance_id: instance,
                    web_root: None,
                    upstream: None,
                },
                Utc::now(),
            )
            .await
            .unwrap();
        }
        let domains = |body: &Value| -> Vec<String> {
            body["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["domain"].as_str().unwrap().to_owned())
                .collect()
        };
        let (_, all) = call(&s, Method::GET, "/api/v1/routes", None).await;
        assert_eq!(domains(&all), ["b.orbit", "a.orbit"]);
        let (_, web) = call(&s, Method::GET, "/api/v1/routes?node=web", None).await;
        assert_eq!(domains(&web), ["a.orbit"]);
        let (_, seven) = call(&s, Method::GET, "/api/v1/routes?instance=7", None).await;
        assert_eq!(domains(&seven), ["a.orbit"]);
        let (status, _) = call(&s, Method::GET, "/api/v1/routes?instance=x", None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_refuses_a_domain_another_route_serves(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        rdb::insert(
            &NewRoute {
                domain: "a.orbit".into(),
                publication: "private".into(),
                node: "web".into(),
                instance_id: None,
                web_root: None,
                upstream: None,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let (status, res) = post_route(&s, proxy("a.orbit")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.domain_conflict");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn destroy_with_force_deletes_a_route_on_an_offline_node(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", false).await;
        let id = rdb::insert(
            &NewRoute {
                domain: "a.orbit".into(),
                publication: "private".into(),
                node: "web".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://127.0.0.1:1".into()),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        let uri = format!("/api/v1/routes/{id}");
        let (status, res) = call(&s, Method::DELETE, &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.executor_unavailable");
        let (status, _) = call(&s, Method::DELETE, &uri, Some(json!({"force": true}))).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        for _ in 0..100 {
            if rdb::get(id).await.unwrap().is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("route was not deleted");
    }

    /// A Route that is not active is not on its node's Caddy, so a new target would serve nothing.
    #[laravel::test(app = crate::app::testing)]
    async fn target_set_refuses_a_route_that_is_not_active(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        let i =
            crate::api::instances::tests::instance_on("web", "shop", "laravel-app", "active").await;
        let id = rdb::insert(
            &NewRoute {
                domain: "a.orbit".into(),
                publication: "private".into(),
                node: "web".into(),
                instance_id: Some(i),
                web_root: None,
                upstream: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        let uri = format!("/api/v1/routes/{id}/target");
        for status in ["failed", "pending"] {
            rdb::set_status(id, status, Utc::now()).await.unwrap();
            let (code, res) = call(&s, Method::PUT, &uri, Some(json!({"instance_id": i}))).await;
            assert_eq!(code, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "route.target_conflict");
        }
        rdb::set_status(id, "active", Utc::now()).await.unwrap();
        let (code, res) = call(&s, Method::PUT, &uri, Some(json!({"instance_id": i}))).await;
        assert_eq!(code, StatusCode::ACCEPTED, "{res}");
    }

    #[test]
    fn a_converge_publishes_active_routes_and_the_pending_ones_it_makes_live() {
        let route = |id: i64, status: &str| Route {
            id,
            domain: format!("r{id}.orbit"),
            publication: "private".into(),
            node: "web".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:9000".into()),
            status: status.into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let routes = vec![route(1, "active"), route(2, "pending"), route(3, "pending")];
        let ids = |rs: Vec<Route>| rs.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(published(routes.clone(), &[])), vec![1]);
        assert_eq!(ids(published(routes, &[3])), vec![1, 3]);
    }

    #[test]
    fn a_skipped_route_fails_only_the_converge_that_must_serve_it() {
        let out = json!({"reloaded": true, "skipped": [7]});
        assert_eq!(unserved(&out, &[7]), Some(7));
        assert_eq!(unserved(&out, &[8]), None);
        assert_eq!(unserved(&json!({}), &[7]), None);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_stores_the_upstream_without_a_trailing_slash(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        let body =
            json!({"domain": "a.orbit", "node": "web", "upstream": "http://App.Internal:9000/"});
        let (status, res) = post_route(&s, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["input"]["upstream"], "http://app.internal:9000");
        let (_, r) = call(&s, Method::GET, "/api/v1/routes/1", None).await;
        assert_eq!(r["data"]["upstream"], "http://app.internal:9000");
        for upstream in ["http://a:443", "https://a:80"] {
            let body = json!({"domain": "b.orbit", "node": "web", "upstream": upstream});
            let (status, res) = post_route(&s, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{upstream}");
            assert_eq!(res["error"]["code"], "route.upstream_invalid", "{upstream}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_refuses_a_second_route_for_an_instance(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        let id =
            crate::api::instances::tests::instance_on("web", "app", "laravel-app", "active").await;
        let first = rdb::insert(
            &NewRoute {
                domain: "a.orbit".into(),
                publication: "private".into(),
                node: "web".into(),
                instance_id: Some(id),
                web_root: None,
                upstream: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(first, "active", Utc::now()).await.unwrap();
        let (status, res) = post_route(&s, json!({"domain": "b.orbit", "instance_id": id})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.target_conflict");
        assert!(!rdb::domain_taken("b.orbit", None).await.unwrap());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn destroy_refuses_the_route_of_an_active_instance(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", false).await;
        let active =
            crate::api::instances::tests::instance_on("web", "app", "laravel-app", "active").await;
        let failed =
            crate::api::instances::tests::instance_on("web", "old", "laravel-app", "failed").await;
        let mut ids = Vec::new();
        for (domain, instance) in [("a.orbit", active), ("b.orbit", failed)] {
            let id = rdb::insert(
                &NewRoute {
                    domain: domain.into(),
                    publication: "private".into(),
                    node: "web".into(),
                    instance_id: Some(instance),
                    web_root: None,
                    upstream: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            ids.push(id);
        }
        // Only an active Route keeps its active Instance; pending and failed Routes can be destroyed.
        rdb::set_status(ids[0], "active", Utc::now()).await.unwrap();
        // Forced or not, an active Instance keeps its active Route, and the Route keeps its status.
        for body in [None, Some(json!({"force": true}))] {
            let uri = format!("/api/v1/routes/{}", ids[0]);
            let (status, res) = call(&s, Method::DELETE, &uri, body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "route.target_conflict");
            assert_eq!(rdb::get(ids[0]).await.unwrap().unwrap().status, "active");
        }
        // The Route of an Instance that is not active can go (also when the Route is active).
        rdb::set_status(ids[1], "active", Utc::now()).await.unwrap();
        let uri = format!("/api/v1/routes/{}", ids[1]);
        let (status, res) = call(&s, Method::DELETE, &uri, Some(json!({"force": true}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        for _ in 0..100 {
            if rdb::get(ids[1]).await.unwrap().is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // A failed or pending Route of an active Instance can be destroyed.
        for route_status in ["failed", "pending"] {
            let id = rdb::insert(
                &NewRoute {
                    domain: format!("{route_status}.orbit"),
                    publication: "private".into(),
                    node: "web".into(),
                    instance_id: Some(active),
                    web_root: None,
                    upstream: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            rdb::set_status(id, route_status, Utc::now()).await.unwrap();
            let uri = format!("/api/v1/routes/{id}");
            let (status, res) = call(&s, Method::DELETE, &uri, Some(json!({"force": true}))).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{route_status}: {res}");
            for _ in 0..100 {
                if rdb::get(id).await.unwrap().is_none() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert!(rdb::get(id).await.unwrap().is_none(), "{route_status}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn target_set_needs_an_instance(app: Application) {
        let s = state(&app).await;
        let (status, _) = call(
            &s,
            Method::PUT,
            "/api/v1/routes/1/target",
            Some(json!({"instance_id": 3})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn update_checks_the_body_and_starts_a_republish(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        let new = |domain: &str| NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: "web".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:9000".into()),
        };
        let id = rdb::insert(&new("a.orbit"), Utc::now())
            .await
            .unwrap()
            .unwrap();
        rdb::insert(&new("b.orbit"), Utc::now()).await.unwrap();
        let uri = format!("/api/v1/routes/{id}");
        // Only an active Route changes: a pending, failed or removing one is not on Caddy, so nothing would publish.
        for status in ["pending", "failed", "removing"] {
            rdb::set_status(id, status, Utc::now()).await.unwrap();
            let (code, res) =
                call(&s, Method::PATCH, &uri, Some(json!({"domain": "c.orbit"}))).await;
            assert_eq!(code, StatusCode::CONFLICT, "{status}: {res}");
            assert_eq!(res["error"]["code"], "route.target_conflict", "{status}");
        }
        assert_eq!(rdb::get(id).await.unwrap().unwrap().domain, "a.orbit");
        rdb::set_status(id, "active", Utc::now()).await.unwrap();
        for body in [
            json!({}),
            json!({"target": 1}),
            json!({"domain": "a b"}),
            json!({"publication": "open"}),
            json!({"web_root": "docs"}),
            json!({"domain": "a.example.com"}),
        ] {
            let (status, res) = call(&s, Method::PATCH, &uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
        }
        let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"domain": "b.orbit"}))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.domain_conflict");

        // A public Route may take any domain; web_root null is accepted.
        let (status, res) = call(
            &s,
            Method::PATCH,
            &uri,
            Some(json!({"domain": "A.Example.com", "publication": "public", "web_root": null})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "route.update");
        assert_eq!(res["data"]["input"]["domain"], "a.example.com");
        assert_eq!(res["data"]["input"]["publication"], "public");
        // The republish holds the node's Routes.
        let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"domain": "c.orbit"}))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.publication_held");
        assert_eq!(
            call(
                &s,
                Method::PATCH,
                "/api/v1/routes/99",
                Some(json!({"domain": "z.orbit"}))
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn sites_carry_what_the_agent_renders() {
        let mut r = Route {
            id: 4,
            domain: "a.orbit".into(),
            publication: "private".into(),
            node: "web".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:9000".into()),
            status: "active".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let origin = "http://10.0.0.1:8080";
        assert_eq!(
            site(&r, None, origin).unwrap(),
            Some(
                json!({"id": 4, "domain": "a.orbit", "publication": "private", "upstream": "http://127.0.0.1:9000"})
            )
        );
        // An app Route serves the Instance's FrankenPHP on its bridge address.
        r.upstream = None;
        r.instance_id = Some(1);
        let mut t = rdb::InstanceTarget {
            id: 1,
            project_id: 1,
            node: "web".into(),
            active: true,
            address: Some("10.253.0.20".into()),
            domain: Some("a.orbit".into()),
            web_port: Some(rdb::WEB_PORT),
            vite_port: None,
            production: false,
        };
        let app = site(&r, Some(&t), origin).unwrap().unwrap();
        assert_eq!(app["upstream"], "http://10.253.0.20:8080");
        assert!(app.get("vite_upstream").is_none());
        // Its visits wake the sleeping Instance through the Gateway first.
        assert_eq!(
            app["wake"],
            json!({"instance_id": 1, "activation_origin": "http://10.0.0.1:8080"})
        );
        // When the development Instance runs a dev-server preset, the site proxies /__orbit/vite/* to it.
        t.vite_port = Some(crate::presets::CONTAINER_PORT);
        let with_vite = site(&r, Some(&t), origin).unwrap().unwrap();
        assert_eq!(with_vite["vite_upstream"], "http://10.253.0.20:5173");
        // A production Instance's site imports its upstream file, also before its first release has an address.
        let mut prod = t.clone();
        prod.production = true;
        prod.address = None;
        prod.vite_port = None;
        assert_eq!(
            site(&r, Some(&prod), origin).unwrap(),
            Some(json!({"id": 4, "domain": "a.orbit", "publication": "private", "release": 1}))
        );
        // Not served before the container exists; refused when the Instance is gone or serves no web.
        t.address = None;
        assert_eq!(site(&r, Some(&t), origin).unwrap(), None);
        assert!(site(&r, None, origin).is_err());
        t.address = Some("10.253.0.20".into());
        t.web_port = None;
        assert!(site(&r, Some(&t), origin).is_err());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn app_routes_need_an_active_instance_that_serves_web(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        let id =
            crate::api::instances::tests::instance_on("web", "shop", "laravel-app", "creating")
                .await;
        let (status, res) = post_route(&s, json!({"domain": "a.orbit", "instance_id": id})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.target_inactive");
        let id =
            crate::api::instances::tests::instance_on("web", "pkg", "laravel-package", "active")
                .await;
        let (_, res) = post_route(&s, json!({"domain": "b.orbit", "instance_id": id})).await;
        assert_eq!(res["error"]["code"], "route.target_conflict");
        let id =
            crate::api::instances::tests::instance_on("web", "app", "laravel-app", "active").await;
        let (status, res) = post_route(
            &s,
            json!({"domain": "c.orbit", "instance_id": id, "web_root": "docs"}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        let (status, res) = post_route(&s, json!({"domain": "c.orbit", "instance_id": id})).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["node"], "web");
        assert_eq!(res["data"]["input"]["instance_id"], id);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_and_update_refuse_reserved_hostnames_wildcards_and_single_labels(
        app: Application,
    ) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        for reserved in [
            "gateway.orbit",
            "Gateway.Orbit",
            "metrics.orbit",
            "reverb.orbit",
            "analytics.orbit",
        ] {
            let (status, res) = post_route(&s, proxy(reserved)).await;
            assert_eq!(status, StatusCode::CONFLICT, "{reserved}: {res}");
            assert_eq!(res["error"]["code"], "route.domain_conflict", "{reserved}");
            let (status, res) = post_route(
                &s,
                json!({"domain": reserved, "publication": "public", "node": "web", "upstream": "http://127.0.0.1:9000"}),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "public {reserved}: {res}");
            assert_eq!(res["error"]["code"], "route.domain_conflict", "{reserved}");
        }
        for (body, label) in [
            (proxy("*.orbit"), "bare-tld wildcard"),
            (proxy("*.a.orbit"), "private wildcard"),
            (
                json!({"domain": "localhost", "publication": "public", "node": "web", "upstream": "http://127.0.0.1:9000"}),
                "single-label public",
            ),
            (
                json!({"domain": "*.com", "publication": "public", "node": "web", "upstream": "http://127.0.0.1:9000"}),
                "public wildcard",
            ),
        ] {
            let (status, res) = post_route(&s, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {res}");
            assert_eq!(res["error"]["code"], "validation.failed", "{label}");
        }
        // route:update enforces the same reserved and syntax rules.
        let id = rdb::insert(
            &NewRoute {
                domain: "a.orbit".into(),
                publication: "private".into(),
                node: "web".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://127.0.0.1:9000".into()),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        let uri = format!("/api/v1/routes/{id}");
        for reserved in [
            "gateway.orbit",
            "metrics.orbit",
            "reverb.orbit",
            "analytics.orbit",
        ] {
            let (status, res) =
                call(&s, Method::PATCH, &uri, Some(json!({"domain": reserved}))).await;
            assert_eq!(status, StatusCode::CONFLICT, "update {reserved}: {res}");
            assert_eq!(res["error"]["code"], "route.domain_conflict", "{reserved}");
        }
        for body in [
            json!({"domain": "*.orbit"}),
            json!({"domain": "*.a.orbit"}),
            json!({"domain": "localhost", "publication": "public"}),
            json!({"domain": "*.com", "publication": "public"}),
        ] {
            let (status, res) = call(&s, Method::PATCH, &uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
            assert_eq!(res["error"]["code"], "validation.failed", "{body}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn target_set_refuses_detaching_an_active_instance(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        let first =
            crate::api::instances::tests::instance_on("web", "shop", "laravel-app", "active").await;
        let project_id = crate::db::instances::get(first)
            .await
            .unwrap()
            .unwrap()
            .project_id;
        let second = crate::db::instances::insert(
            &crate::db::instances::NewInstance {
                project_id,
                node: "web".into(),
                name: "feature".into(),
                branch: Some("feature".into()),
                root: None,
                domain: None,
                source_instance_id: None,
                environment: serde_json::Map::new(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        crate::db::instances::set_status(
            second.id,
            crate::db::instances::status::ACTIVE,
            Utc::now(),
        )
        .await
        .unwrap();
        let route_id = rdb::insert(
            &NewRoute {
                domain: "shop.orbit".into(),
                publication: "private".into(),
                node: "web".into(),
                instance_id: Some(first),
                web_root: None,
                upstream: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route_id, "active", Utc::now())
            .await
            .unwrap();
        let uri = format!("/api/v1/routes/{route_id}/target");

        // Detaching an active prior Instance is refused (Orbit's assertTargetsDetachable).
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri,
            Some(json!({"instance_id": second.id})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.target_conflict");
        assert_eq!(
            rdb::get(route_id).await.unwrap().unwrap().instance_id,
            Some(first)
        );

        // Once the prior Instance is no longer active, moving the Route to `second` is admitted.
        crate::db::instances::set_status(first, crate::db::instances::status::FAILED, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri,
            Some(json!({"instance_id": second.id})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    }
}
