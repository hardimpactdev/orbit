//! Route routes: create, list, show, destroy and retarget Routes, and converge a node's Caddy.
//!
//! Fields, rules and refusal codes follow Orbit's StoreRouteRequest, SetRouteTargetRequest and
//! the route actions. A Route is served by one node's `<prefix>-caddy`: every change sends
//! that node `route.caddy_converge` with all Routes it serves; the agent changes Caddy through
//! its admin socket (one `PATCH` when only a Route's target changed, else one load).
//!
//! A Route Operation holds its Route (and its Instances) while it runs: another Operation on the
//! same Route is refused (`409 operation.target_busy`), and a converge any other Operation sends
//! names the held Routes in `keep`, so the node leaves them as it serves them. Operations on other
//! Routes of the same node run side by side. One send to a node runs at a time
//! ([`ResourceKind::RouteSend`]), so the node applies the sets in the order the Hub computed
//! them. Private Routes take their certificates from the node's intermediate under the Fleet Root
//! CA.

use std::collections::BTreeSet;

use crate::operations::JobError;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_extension::{RouteCreate, RoutePublication, RouteTarget};
use orbit_hub_core::firewall::paths;
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Value, json};

pub use crate::validation::domain::{
    CADDY_ROLES, PUBLIC_ROLES, assert_domain_available, domain_conflict, is_reserved_domain,
    normalize_domain, serves_public_routes, serves_routes, valid_dns_label,
};

use super::{
    ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, optional_json, page,
    page_limit,
};
use crate::locks::{Key, ResourceKind};
use crate::{
    AppState,
    db::{
        self, instances as idb,
        routes::{self as rdb, NewRoute, Route},
    },
    operations::{self, JobResult},
};

pub mod certificate;
pub mod github_webhook;
pub mod mailpit;

pub use orbit_hub_core::operations::kinds::routes::{self as kind, HOLDING_KINDS, route_key};

pub fn routes(route: &mut super::Api<'_>) {
    route.get("route:list", "/routes", list);
    route.post("route:create", "/routes", create);
    route.post("route:converge", "/routes/converge", converge_node);
    route.get("route:show", "/routes/{route}", show);
    route.patch("route:update", "/routes/{route}", update);
    route.delete("route:destroy", "/routes/{route}", destroy);
    route.put("route:target:set", "/routes/{route}/target", target_set);
    route.post(
        "route:cache:purge",
        "/routes/{route}/cache/purge",
        cache_purge,
    );
    route.get(
        "route:cache:token",
        "/routes/{route}/cache/token",
        cache_token,
    );
    route.http_only("route:cache:token");
    route.post(
        "route:cache:token:rotate",
        "/routes/{route}/cache/token/rotate",
        cache_token_rotate,
    );
    route.put(
        "route:certificate:set",
        "/routes/{route}/certificate",
        certificate::set,
    );
    super::acme_zones::routes(route);
}

fn view(r: Route) -> Value {
    let purge_url = r.edge_cache.then(|| {
        format!(
            "https://{}{}",
            r.domain,
            orbit_proto::ingress::EDGE_CACHE_PURGE_PATH
        )
    });
    let mut v = json!(r);
    v["targets"] = json!(r.instance_id.into_iter().collect::<Vec<_>>());
    v["edge_cache_purge_url"] = json!(purge_url);
    v
}

async fn find(id: &str) -> ApiResult<Route> {
    let not_found = || ApiError::not_found(format!("route {id} not found"));
    let id: i64 = id.parse().map_err(|_| not_found())?;
    rdb::get(id).await?.ok_or_else(not_found)
}

// ---- validation ----

/// Platform hostnames reserved under the Hub's private suffix (and `.orbit`), matching Orbit's
/// `ReservedPrivateHostname`.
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
/// node, target Instance, web root, upstream, and edge cache settings), matching Orbit's
/// `CreateRouteAction::assertIdenticalRetry` and `assertIdenticalCustomProxyRetry`.
fn same_create_intent(
    existing: &Route,
    new: &NewRoute,
    edge_cache: bool,
    purge_on_deploy: bool,
) -> bool {
    existing.domain == new.domain
        && existing.publication == new.publication
        && existing.node == new.node
        && existing.instance_id == new.instance_id
        && existing.web_root == new.web_root
        && existing.upstream == new.upstream
        && existing.edge_cache == edge_cache
        && existing.edge_cache_purge_on_deploy == purge_on_deploy
}

fn require_active_ingress(node: &db::Node) -> ApiResult<()> {
    if node
        .roles
        .iter()
        .any(|r| r.role == "ingress" && r.status == "active")
    {
        return Ok(());
    }
    Err(ApiError::conflict(
        "route.executor_unavailable",
        format!(
            "node {} has no active ingress role for edge caching",
            node.name
        ),
    ))
}

async fn mint_edge_cache_token() -> ApiResult<db::Encrypted<String>> {
    let token = crate::secret::random_hex(32).map_err(|err| {
        tracing::error!(%err, "generating edge cache purge token");
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "could not generate edge cache purge token",
        )
    })?;
    Ok(db::encrypt(token).await?)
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
    if !serves_routes(&n) {
        return Err(ApiError::conflict(
            "route.executor_unavailable",
            format!("node {node} has no active Caddy role, so it runs no Caddy"),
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

/// A public Route needs a node that admits visitors from every network. Caddy alone is not enough: `mail-dev` brings it
/// for private Routes only.
fn require_public_serving(node: &db::Node, publication: &str) -> ApiResult<()> {
    if publication == "public" && !serves_public_routes(node) {
        return Err(ApiError::conflict(
            "route.executor_unavailable",
            format!(
                "node {} serves only private Routes; a public one needs one of these roles active there: {}",
                node.name,
                PUBLIC_ROLES.join(", ")
            ),
        ));
    }
    Ok(())
}

/// Keeps the set of public sites being moved stable. A new private site can stay
/// on the source when another active role will continue serving it.
pub async fn guard_ingress_route_addition(node: &str, publication: &str) -> ApiResult<()> {
    if rdb::ingress_leaving(node).await?
        && (publication == "public"
            || !db::get_node(node).await?.is_some_and(|node| {
                node.roles.iter().any(|r| {
                    r.status == "active"
                        && r.role != "ingress"
                        && CADDY_ROLES.contains(&r.role.as_str())
                })
            }))
    {
        return Err(ApiError::conflict(
            "operation.target_busy",
            "The Route would change the sites moving with ingress.",
        ));
    }
    Ok(())
}

/// A Cluster member can serve its Cluster's private domain as well as the fleet suffix
/// (and any explicit multi-label private hostname carried over in `vpn.imported_domains`,
/// such as `executor.nckrtl.com`).
pub async fn private_domain(domain: &str, suffix: &str, node: &str) -> db::Result<bool> {
    let under = |suffix: &str| {
        domain
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.'))
    };
    if under(suffix)
        || db::clusters::for_member(node)
            .await?
            .and_then(|cluster| cluster.tld)
            .is_some_and(|suffix| under(&suffix))
    {
        return Ok(true);
    }
    Ok(db::vpn::settings().await?.is_some_and(|vpn| {
        vpn.imported_domains
            .iter()
            .any(|allowed| allowed.contains('.') && (domain == allowed || under(allowed)))
    }))
}

async fn require_private_domain(domain: &str, suffix: &str, node: &str) -> ApiResult<()> {
    if private_domain(domain, suffix, node).await? {
        return Ok(());
    }
    Err(ApiError::validation(
        "domain",
        format!("a private domain must end in .{suffix} or the Node's Cluster suffix"),
    ))
}

/// Keep the Router's private hostname and member set consistent with the Cluster record.
pub async fn guard_private_routing(node: &str) -> ApiResult<bool> {
    if db::clusters::membership_busy(node).await? {
        return Err(ApiError::conflict(
            "cluster.router_busy",
            "The Node's Cluster membership is changing.",
        ));
    }
    if let Some(cluster) = db::clusters::for_member(node).await? {
        if cluster
            .router_status
            .as_deref()
            .is_some_and(|status| status != "active")
            || db::clusters::router_busy(cluster.id).await?
        {
            return Err(ApiError::conflict(
                "cluster.router_busy",
                "The Cluster is changing.",
            ));
        }
        if cluster.state == db::clusters::State::Active
            && cluster.mode == db::clusters::Mode::Direct
        {
            // Direct answers publish only names proved at cutover: a new or changed name needs Router mode first.
            return Err(ApiError::conflict(
                "cluster.direct_mode_active",
                "The Cluster serves its private names directly. Switch it to Router mode with cluster:mode:set first.",
            ));
        }
        if cluster.state == db::clusters::State::Active && cluster.active_router().is_none() {
            return Err(ApiError::conflict(
                "route.router_required",
                "An active Cluster needs an active Router to change its private Routes.",
            ));
        }
        return Ok(cluster.active_router().is_some());
    }
    Ok(false)
}

/// Refuses a Route Operation while another one changes Route `id` (`409 operation.target_busy`). Call inside the
/// admission transaction that records the Operation, which then holds the Route ([`held_route`]).
fn ensure_route_free(state: &AppState, id: i64) -> ApiResult<()> {
    if state.locks.held(&route_key(id)) {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("route {id} is busy with another Operation"),
        ));
    }
    Ok(())
}

/// Refuses a Route change while another Operation holds one of `instances` (`409 operation.target_busy`), as Orbit
/// admits each Route change under the lock of every Instance it touches. Call inside the admission transaction that
/// records the Route Operation, so an Instance Operation and a Route change cannot both pass their checks.
async fn ensure_instances_free(instances: &[i64]) -> ApiResult<()> {
    let kinds = operations::instances::busy_kinds();
    for &id in instances {
        if crate::operations::instances::busy(id, &kinds).await {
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
    #[serde(default)]
    edge_cache: Option<bool>,
    #[serde(default)]
    edge_cache_purge_on_deploy: Option<bool>,
}

/// Checks the body's shape and returns the Route to record and its edge-cache settings. An app Route's node comes from
/// its Instance, which the caller resolves.
fn validate_create(b: &CreateBody) -> ApiResult<(NewRoute, bool, bool)> {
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
    if b.process_id.is_some() || b.ingress_node_id.is_some() {
        return Err(ApiError::validation(
            "body",
            "process_id and ingress_node_id are not supported: Routes to a Process come with the process family",
        ));
    }
    let edge_cache = b.edge_cache.unwrap_or(false);
    let purge_on_deploy = if edge_cache {
        b.edge_cache_purge_on_deploy.unwrap_or(true)
    } else if b.edge_cache_purge_on_deploy.is_some() {
        return Err(ApiError::validation(
            "edge_cache_purge_on_deploy",
            "edge_cache_purge_on_deploy requires edge_cache to be enabled",
        ));
    } else {
        false
    };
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
            if edge_cache {
                return Err(ApiError::validation(
                    "edge_cache",
                    "edge_cache is only supported on public custom proxy Routes",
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
            if edge_cache && publication != "public" {
                return Err(ApiError::validation(
                    "edge_cache",
                    "edge_cache is only supported on public custom proxy Routes",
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
    Ok((new, edge_cache, purge_on_deploy))
}

async fn create(
    state: Inject<AppState>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    let (_, operation) = create_operation(&state, body, RouteOwner::Standard, None).await?;
    Ok(accepted(operation))
}

pub async fn create_for_extension(
    state: &AppState,
    request: RouteCreate,
) -> ApiResult<(i64, db::Operation)> {
    let (instance_id, node, upstream, policy) = match request.target {
        RouteTarget::Instance(id) => (Some(id), None, None, None),
        RouteTarget::Proxy { node, upstream } => (None, Some(node), Some(upstream), None),
        RouteTarget::RestrictedProxy {
            node,
            upstream,
            policy,
        } => (None, Some(node), Some(upstream), Some(policy)),
    };
    let (publication, owner) = match request.publication {
        RoutePublication::Private => ("private", RouteOwner::Standard),
        RoutePublication::ExtensionPrivate(slug) => ("private", RouteOwner::Extension(slug)),
        RoutePublication::Public => ("public", RouteOwner::Standard),
    };
    create_operation(
        state,
        CreateBody {
            domain: request.domain,
            publication: Some(publication.into()),
            instance_id,
            node,
            upstream,
            web_root: None,
            process_id: None,
            ingress_node_id: None,
            edge_cache: None,
            edge_cache_purge_on_deploy: None,
        },
        owner,
        policy,
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RouteOwner<'a> {
    Standard,
    Extension(&'a str),
    GitHubWebhook,
}

async fn create_operation(
    state: &AppState,
    body: CreateBody,
    owner: RouteOwner<'_>,
    policy: Option<orbit_proto::ingress::RestrictedProxy>,
) -> ApiResult<(i64, db::Operation)> {
    let (mut new, edge_cache, purge_on_deploy) = validate_create(&body)?;
    if edge_cache && (owner != RouteOwner::Standard || policy.is_some()) {
        return Err(ApiError::validation(
            "edge_cache",
            "edge_cache is only supported on standard public custom proxy Routes",
        ));
    }
    if let RouteOwner::Extension(slug) = owner {
        let label = new
            .domain
            .strip_suffix(state.domain_suffix.as_ref())
            .and_then(|prefix| prefix.strip_suffix('.'));
        if !label.is_some_and(|label| {
            crate::extensions::registry()
                .find(slug)
                .is_some_and(|extension| extension.reserved_route_labels().contains(&label))
        }) {
            return Err(ApiError::conflict(
                "route.domain_conflict",
                "The Route domain is outside the extension's reservation.",
            ));
        }
    } else {
        assert_domain_available(&new.domain, &state.domain_suffix)?;
    }
    if let Some(id) = new.instance_id {
        let target = rdb::instance_target(id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("instance {id} not found")))?;
        servable(&target)?;
        new.node = target.node;
    }
    let encrypted_token = if edge_cache {
        Some(mint_edge_cache_token().await?)
    } else {
        None
    };
    let (route, routed, op) = super::transaction(async || {
        if new.publication == "private" {
            require_private_domain(&new.domain, &state.domain_suffix, &new.node).await?;
        }
        let serving = serving_node(state, &new.node).await?;
        require_public_serving(&serving, &new.publication)?;
        if owner == RouteOwner::GitHubWebhook {
            github_webhook::require_ingress(&serving)?;
        }
        if edge_cache {
            require_active_ingress(&serving)?;
        }
        guard_ingress_route_addition(&new.node, &new.publication).await?;
        let routed = new.publication == "private" && guard_private_routing(&new.node).await?;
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
                if !same_route_kind(&existing, &new)
                    || existing.restricted_proxy != policy
                    || existing.github_webhook != (owner == RouteOwner::GitHubWebhook)
                {
                    return Err(domain_conflict(&new.domain));
                }
                if !same_create_intent(&existing, &new, edge_cache, purge_on_deploy) {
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
                let id = rdb::insert(&new, now)
                    .await?
                    .ok_or_else(|| domain_conflict(&new.domain))?;
                if let Some(policy) = &policy {
                    rdb::restrict_proxy(id, policy).await?;
                }
                if owner == RouteOwner::GitHubWebhook {
                    rdb::mark_github_webhook(id).await?;
                }
                if let Some(token) = &encrypted_token {
                    rdb::set_edge_cache(id, purge_on_deploy, token).await?;
                }
                id
            }
        };
        ensure_route_free(state, id)?;
        let mut input = json!({"route_id": id, "domain": new.domain, "publication": new.publication,
            "instance_id": new.instance_id, "web_root": new.web_root, "upstream": new.upstream});
        if edge_cache {
            input["edge_cache"] = json!(true);
            input["edge_cache_purge_on_deploy"] = json!(purge_on_deploy);
        }
        let op = operations::record(&new.node, kind::CREATE, input).await?;
        let route = rdb::get(id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("route {id} not found")))?;
        Ok((route, routed, op))
    })
    .await?;
    let id = route.id;
    Change::Create.run(state, op.clone(), route, routed);
    Ok((id, op))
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
    let body = optional_json(&body)?;
    Ok(accepted(destroy_operation(&state, &id, body, None).await?))
}

pub async fn destroy_for_extension(state: &AppState, id: i64) -> ApiResult<db::Operation> {
    destroy_operation(
        state,
        &id.to_string(),
        DestroyBody::default(),
        Some(ExtensionRoute),
    )
    .await
}

struct ExtensionRoute;

async fn destroy_operation(
    state: &AppState,
    id: &str,
    DestroyBody { force }: DestroyBody,
    extension: Option<ExtensionRoute>,
) -> ApiResult<db::Operation> {
    let route = find(id).await?;
    assert_mutable(&route, extension.as_ref())?;
    if route.status == "removing" {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("route {} is already being removed", route.id),
        ));
    }
    assert_detachable(&route).await?;
    // Forced on an unavailable node: the record goes now; the node's next converge drops the site.
    let contact = match serving_node(state, &route.node).await {
        Ok(_) => true,
        Err(e) if force && e.code == "route.executor_unavailable" => false,
        Err(e) => return Err(e),
    };
    // Checked again with the write, so an Instance that became active meanwhile still keeps its Route
    // and another Operation on the Route cannot slip past admission.
    let (route, previous, op) = super::transaction(async || {
        let route = find(id).await?;
        assert_mutable(&route, extension.as_ref())?;
        if route.status == "removing" {
            return Err(ApiError::conflict(
                "operation.target_busy",
                format!("route {} is already being removed", route.id),
            ));
        }
        assert_detachable(&route).await?;
        if route.publication == "private" && route.status == "active" {
            guard_private_routing(&route.node).await?;
        }
        ensure_route_free(state, route.id)?;
        ensure_instances_free(route.instance_id.as_slice()).await?;
        let previous = route.status.clone();
        let input = json!({"route_id": route.id, "domain": route.domain, "force": force,
            "previous": previous, "contact": contact, "instance_id": route.instance_id});
        let op = operations::record(&route.node, kind::DESTROY, input).await?;
        Ok((route, previous, op))
    })
    .await?;
    operations::run(state, op.clone(), move |s| async move {
        destroy_job(s, route, previous, contact).await
    });
    Ok(op)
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

fn assert_user_managed(route: &Route) -> ApiResult<()> {
    assert_mutable(route, None)
}

fn assert_mutable(route: &Route, extension: Option<&ExtensionRoute>) -> ApiResult<()> {
    if (route.restricted_proxy.is_some() || route.github_webhook) && extension.is_none() {
        return Err(ApiError::conflict(
            "route.extension_managed",
            "Use the service that manages this Route to change or remove it.",
        ));
    }
    if route.mailpit {
        return Err(ApiError::conflict(
            "route.target_conflict",
            "The mail-dev role manages this Mailpit Route.",
        ));
    }
    Ok(())
}

async fn destroy_job(state: AppState, route: Route, previous: String, contact: bool) -> JobResult {
    let node = &route.node;
    let id = route.id;
    let member = (route.publication == "private" && previous == "active").then_some(node.as_str());
    let mut held = hold_withdrawal(&state, member, node, contact).await?;
    rdb::set_status(id, "removing", Utc::now())
        .await
        .map_err(db_err)?;
    let res = held.converge(&state, node, None).await;
    // The Cluster Router and DNS drop the Route while its row still reads `removing` (they publish only `active`
    // Routes), before the row goes: a failed refresh keeps the Route, so a retry of the destroy finishes it, instead
    // of a deleted Route the Router still sends visitors to.
    let res = match res {
        Ok(caddy) => held.cluster.refresh().await.map(|()| caddy),
        Err(error) => Err(error),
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

const UPDATE_KEYS: [&str; 6] = [
    "domain",
    "publication",
    "web_root",
    "upstream",
    "edge_cache",
    "edge_cache_purge_on_deploy",
];

/// route:update (Orbit's `UpdateRouteRequest`): a new domain, publication, upstream, or edge cache setting, then the
/// node's Caddy renders it again. `web_root` is accepted only as null: a Route serves its Instance's own root or its
/// upstream, as on create.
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
    let upstream = body
        .get("upstream")
        .map(|value| {
            value.as_str().and_then(normalize_upstream).ok_or_else(|| {
                ApiError::validation("upstream", "Use an HTTP or HTTPS upstream with no path.")
            })
        })
        .transpose()?;
    let edge_cache = body
        .get("edge_cache")
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| ApiError::validation("edge_cache", "edge_cache must be a boolean"))
        })
        .transpose()?;
    let edge_cache_purge_on_deploy = body
        .get("edge_cache_purge_on_deploy")
        .map(|value| {
            value.as_bool().ok_or_else(|| {
                ApiError::validation(
                    "edge_cache_purge_on_deploy",
                    "edge_cache_purge_on_deploy must be a boolean",
                )
            })
        })
        .transpose()?;
    let op = start_update_with_cache(
        &state,
        route,
        domain,
        publication,
        upstream,
        edge_cache,
        edge_cache_purge_on_deploy,
    )
    .await?;
    Ok(accepted(op))
}

/// Starts route.update of `route` to `domain` and `publication`. instance:rename uses it for its own Route's domain.
pub async fn start_update(
    state: &AppState,
    route: Route,
    domain: String,
    publication: String,
    upstream: Option<String>,
) -> ApiResult<db::Operation> {
    start_update_with_cache(state, route, domain, publication, upstream, None, None).await
}

async fn start_update_with_cache(
    state: &AppState,
    route: Route,
    domain: String,
    publication: String,
    upstream: Option<String>,
    edge_cache: Option<bool>,
    edge_cache_purge_on_deploy: Option<bool>,
) -> ApiResult<db::Operation> {
    assert_user_managed(&route)?;
    assert_domain_available(&domain, &state.domain_suffix)?;
    require_active(&route)?;
    let (route, next_edge_cache, next_purge_on_deploy, routed, op) = super::transaction(async || {
        let route = rdb::get(route.id)
            .await?
            .ok_or_else(|| ApiError::not_found(format!("route {} not found", route.id)))?;
        assert_user_managed(&route)?;
        require_active(&route)?;
        if route.has_public_certificate()
            && (route.domain != domain || route.publication != publication)
        {
            return Err(ApiError::conflict(
                "route.certificate_active",
                "Set the Route's certificate issuer back to orbit before changing its domain or publication.",
            ));
        }
        if upstream.is_some() && (route.instance_id.is_some() || route.upstream.is_none()) {
            return Err(ApiError::validation(
                "upstream",
                "Only a custom proxy Route can change its upstream.",
            ));
        }
        let next_edge_cache = edge_cache.unwrap_or(route.edge_cache);
        let next_purge_on_deploy = if next_edge_cache {
            edge_cache_purge_on_deploy.unwrap_or(if route.edge_cache {
                route.edge_cache_purge_on_deploy
            } else {
                true
            })
        } else if edge_cache_purge_on_deploy == Some(true) {
            return Err(ApiError::validation(
                "edge_cache_purge_on_deploy",
                "edge_cache_purge_on_deploy requires edge_cache to be enabled",
            ));
        } else {
            false
        };
        if next_edge_cache
            && (publication != "public" || route.instance_id.is_some() || route.upstream.is_none())
        {
            return Err(ApiError::validation(
                "edge_cache",
                "edge_cache is only supported on public custom proxy Routes",
            ));
        }
        if publication == "private" {
            require_private_domain(&domain, &state.domain_suffix, &route.node).await?;
        }
        let serving = serving_node(state, &route.node).await?;
        require_public_serving(&serving, &publication)?;
        if next_edge_cache {
            require_active_ingress(&serving)?;
        }
        let routed = (route.publication == "private" || publication == "private")
            && (route.domain != domain || route.publication != publication)
            && guard_private_routing(&route.node).await?;
        if publication == "public" && route.publication != "public" {
            guard_ingress_route_addition(&route.node, &publication).await?;
        }
        ensure_route_free(state, route.id)?;
        ensure_instances_free(route.instance_id.as_slice()).await?;
        if rdb::domain_taken(&domain, Some(route.id)).await? {
            return Err(domain_conflict(&domain));
        }
        let mut input = json!({"route_id": route.id, "domain": domain, "publication": publication,
            "instance_id": route.instance_id,
            "previous": {"domain": route.domain, "publication": route.publication}});
        if let Some(upstream) = &upstream {
            input["upstream"] = json!(upstream);
        }
        if edge_cache.is_some() || edge_cache_purge_on_deploy.is_some() {
            input["edge_cache"] = json!(next_edge_cache);
            input["edge_cache_purge_on_deploy"] = json!(next_purge_on_deploy);
        }
        let op = operations::record(&route.node, kind::UPDATE, input).await?;
        Ok((route, next_edge_cache, next_purge_on_deploy, routed, op))
    })
    .await?;
    let switch = route.domain == domain
        && route.publication == publication
        && route.edge_cache == next_edge_cache
        && route.edge_cache_purge_on_deploy == next_purge_on_deploy
        && upstream.is_some();
    let new_token = if next_edge_cache && route.edge_cache_purge_token.is_none() {
        Some(mint_edge_cache_token().await?)
    } else {
        None
    };
    let mut candidate = route;
    let previous_domain = std::mem::replace(&mut candidate.domain, domain);
    candidate.publication = publication;
    if upstream.is_some() {
        candidate.upstream = upstream;
    }
    candidate.edge_cache = next_edge_cache;
    candidate.edge_cache_purge_on_deploy = next_purge_on_deploy;
    if !next_edge_cache {
        candidate.edge_cache_purge_token = None;
    } else if let Some(token) = new_token {
        candidate.edge_cache_purge_token = Some(token);
    }
    candidate.web_root = None;
    Change::Update {
        previous_domain,
        switch,
    }
    .run(state, op.clone(), candidate, routed);
    Ok(op)
}

enum Change {
    Create,
    Update {
        previous_domain: String,
        switch: bool,
    },
    Target,
}

struct PublishedRoute {
    change: Change,
    route: Route,
    set_instance_domain: bool,
    caddy: Value,
    app_url_written: Option<bool>,
}

impl Change {
    fn run(self, state: &AppState, op: db::Operation, route: Route, routed: bool) {
        // An update can lose its domain at commit (`rdb::update` answers false): it then withdraws the candidate it
        // published, outside the commit's transaction, so it commits on its own rather than with the Operation.
        if routed || matches!(self, Self::Update { .. }) {
            operations::run(state, op, move |s| async move {
                let member = route.node.clone();
                let around = if routed {
                    Around::Cluster
                } else {
                    self.around()
                };
                let mut held = self.hold(&s, &member, &route, around).await?;
                let published = self.publish(&s, route, &mut held).await?;
                let cluster = &held.cluster;
                let committed = db::transaction(async |_| {
                    let committed = published.try_commit().await?;
                    if let (Some(_), Some(cluster)) = (&committed, cluster) {
                        cluster.record_pending().await?;
                    }
                    Ok(committed)
                })
                .await
                .map_err(db_err)?;
                let Some(result) = committed else {
                    return Err(published.withdraw(&s).await);
                };
                // The Routes committed: the Router and DNS must follow them even if the Operation is cancelled now.
                if let Some(cluster) = cluster {
                    operations::cancel::settling(cluster.refresh()).await?;
                }
                Ok(result)
            });
        } else {
            operations::run_committing(
                state,
                op,
                move |s| async move {
                    let member = route.node.clone();
                    let mut held = self.hold(&s, &member, &route, Around::Nothing).await?;
                    self.publish(&s, route, &mut held).await
                },
                PublishedRoute::commit,
            );
        }
    }

    /// Sends the in-flight candidate while SQLite still holds the previous Route and Instance values.
    async fn publish(
        self,
        state: &AppState,
        route: Route,
        held: &mut Publication<'_>,
    ) -> Result<PublishedRoute, JobError> {
        let routes = std::slice::from_ref(&route);
        let send = if matches!(self, Self::Update { switch: true, .. }) {
            let upstream = route.upstream.clone().ok_or("proxy upstream missing")?;
            let sent = operations::send_step(
                state,
                &route.node,
                action::ROUTE_CADDY_SWITCH,
                "forward",
                json!(orbit_proto::ingress::Switch {
                    id: route.id,
                    upstream
                }),
            )
            .await;
            held.send = None;
            sent
        } else {
            held.publish(state, &route.node, routes, "forward").await
        };
        let caddy = match send {
            Ok(caddy) => caddy,
            Err(error) => {
                self.fail_create(&route).await?;
                return Err(error);
            }
        };
        let mut published = PublishedRoute {
            change: self,
            route,
            set_instance_domain: false,
            caddy,
            app_url_written: None,
        };
        if let Some(id) = published.app_url_instance() {
            match published.write_app_url(state, id).await {
                Ok(written) => published.app_url_written = Some(written),
                Err(error) => return Err(published.rollback(state, id, error).await),
            }
        }
        Ok(published)
    }

    /// What a change that no Router follows holds beside its own send.
    fn around(&self) -> Around {
        match self {
            Self::Create => Around::Nothing,
            Self::Update { .. } | Self::Target => Around::Member,
        }
    }

    /// [`hold_publication`] for this change of `route`. A new Route that is refused is `failed`.
    async fn hold<'a>(
        &self,
        state: &'a AppState,
        node: &'a str,
        route: &Route,
        around: Around,
    ) -> Result<Publication<'a>, JobError> {
        match hold_publication(state, node, std::slice::from_ref(route), around).await {
            Ok(held) => Ok(held),
            Err(refused) => {
                self.fail_create(route).await?;
                Err(refused)
            }
        }
    }

    async fn fail_create(&self, route: &Route) -> Result<(), String> {
        if matches!(self, Self::Create) {
            rdb::set_status(route.id, "failed", Utc::now())
                .await
                .map_err(db_err)?;
        }
        Ok(())
    }
}

impl PublishedRoute {
    fn app_url_instance(&self) -> Option<i64> {
        if let Change::Update {
            previous_domain, ..
        } = &self.change
            && *previous_domain == self.route.domain
        {
            return None;
        }
        self.route.instance_id
    }

    async fn write_app_url(&mut self, state: &AppState, id: i64) -> Result<bool, JobError> {
        let Some(mut i) = idb::get(id).await.map_err(db_err)? else {
            return Ok(false);
        };
        self.set_instance_domain = match &self.change {
            Change::Update {
                previous_domain, ..
            } => i.domain.as_ref() == Some(previous_domain),
            Change::Create | Change::Target => true,
        };
        if i.status != idb::status::ACTIVE {
            return Ok(false);
        }
        let app_url = json!(format!("https://{}", self.route.domain));
        if i.is_production() {
            if i.release_live.is_none() {
                return Ok(false);
            }
            i.environment.insert("APP_URL".into(), app_url);
            operations::environment::sync_environment_step(state, &i, "env").await?;
            return Ok(true);
        }
        let awake = i.power == idb::power::AWAKE;
        if awake {
            let pending = serde_json::Map::from_iter([("APP_URL".into(), app_url)]);
            operations::environment::write_pending(state, id, &pending).await?;
        }
        // When the Instance has no explicit domain, its single Route supplies the domain.
        if self.set_instance_domain || i.domain.is_none() {
            i.domain = Some(self.route.domain.clone());
        }
        let pending_url = (!awake).then_some(self.route.domain.as_str());
        operations::environment::sync_dev_env(state, &i, "dev-env", pending_url).await?;
        Ok(awake)
    }

    /// Restores the previous publication and APP_URL. It finishes even when the Operation is cancelled during it.
    async fn rollback(&self, state: &AppState, id: i64, error: JobError) -> JobError {
        operations::cancel::settling(self.restore(state, id, error)).await
    }

    async fn restore(&self, state: &AppState, id: i64, error: JobError) -> JobError {
        let mut error = JobError::coded("route.app_url_failed", format_args!("{error}"));
        if let Err(again) = self.change.fail_create(&self.route).await {
            error = error.map_message(|text| format!("{text}; marking the Route failed: {again}"));
        }
        if let Err(again) = converge_step(state, &self.route.node, "rollback").await {
            tracing::warn!(route = self.route.id, error = %again, "restoring the Route publication failed");
        }
        if let Err(again) = restore_app_url(state, id, &self.route.domain).await {
            error = error.map_message(|text| {
                format!("{text}; writing the previous APP_URL back failed too: {again}")
            });
        }
        error
    }

    /// Commits the Route and its Instance's published environment in one transaction.
    async fn commit(self) -> db::Result<Value> {
        self.try_commit()
            .await?
            .ok_or_else(|| laravel::Error::msg("Route domain reservation lost"))
    }

    /// Withdraws an update whose domain another Route took before the commit: the node renders the Routes SQLite
    /// still holds again, and the Instance gets its previous `APP_URL` back. It finishes even when the Operation is
    /// cancelled during it.
    async fn withdraw(&self, state: &AppState) -> JobError {
        operations::cancel::settling(async {
            let mut error = JobError::coded(
                "route.domain_conflict",
                format_args!(
                    "Another Route took domain {} before the update committed; the Route keeps its previous domain.",
                    self.route.domain
                ),
            );
            if let Err(again) =
                converge_step(state, &self.route.node, "withdraw").await
            {
                error = error.map_message(|text| {
                    format!("{text} Rendering the previous Route again failed: {again}")
                });
            }
            if let Some(id) = self.app_url_instance()
                && self.app_url_written.is_some()
                && let Err(again) = restore_app_url(state, id, &self.route.domain).await
            {
                error = error.map_message(|text| {
                    format!("{text} Writing the previous APP_URL back failed: {again}")
                });
            }
            error
        })
        .await
    }

    /// [`Self::commit`], answering `None` and writing nothing when the update's domain was taken since its admission.
    async fn try_commit(&self) -> db::Result<Option<Value>> {
        let now = Utc::now();
        let route = &self.route;
        match self.change {
            Change::Create => rdb::set_status(route.id, "active", now).await?,
            Change::Update { .. } => {
                if !rdb::update(route, now).await? {
                    return Ok(None);
                }
            }
            Change::Target => {
                let id = route
                    .instance_id
                    .ok_or_else(|| laravel::Error::msg("Route target missing"))?;
                rdb::set_instance(route.id, id, now).await?;
            }
        }
        if let Some(id) = self.app_url_instance() {
            if self.set_instance_domain {
                idb::set_domain(id, Some(&route.domain), now).await?;
            }
            idb::put_environment(id, "APP_URL", &json!(format!("https://{}", route.domain)))
                .await?;
        }
        let caddy = &self.caddy;
        let written = self.app_url_written;
        if matches!(self.change, Change::Target) {
            Ok(Some(
                json!({"route_id": route.id, "changed": true, "caddy": caddy, "app_url_written": written}),
            ))
        } else {
            let route = rdb::get(route.id).await?.map(view);
            Ok(Some(
                json!({"route": route, "caddy": caddy, "app_url_written": written}),
            ))
        }
    }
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
    let (route, target_id, unchanged, op) = super::transaction(async || {
        let route = find(&id).await?;
        require_active(&route)?;
        let target = rdb::instance_target(body.instance_id)
            .await?
            .ok_or_else(|| {
                ApiError::not_found(format!("instance {} not found", body.instance_id))
            })?;
        check_target(&route, &target).await?;
        if route.publication == "private" {
            guard_private_routing(&route.node).await?;
        }
        ensure_route_free(&state, route.id)?;
        let mut touched = vec![target.id];
        touched.extend(route.instance_id.filter(|&previous| previous != target.id));
        ensure_instances_free(&touched).await?;
        let unchanged = route.instance_id == Some(target.id);
        let input = json!({"route_id": route.id, "instance_id": target.id, "changed": !unchanged,
            "previous_instance_id": route.instance_id});
        let op = operations::record(&route.node, kind::TARGET_SET, input).await?;
        Ok((route, target.id, unchanged, op))
    })
    .await?;
    if unchanged {
        operations::run(&state, op.clone(), move |_| async move {
            Ok(json!({"route_id": route.id, "changed": false}))
        });
    } else {
        operations::run_committing(
            &state,
            op.clone(),
            move |s| async move {
                let mut candidate = route;
                candidate.instance_id = Some(target_id);
                let node = candidate.node.clone();
                let change = Change::Target;
                let held = change.hold(&s, &node, &candidate, change.around()).await?;
                let (mut held, kept) = held.keeping_member();
                let published = change.publish(&s, candidate, &mut held).await?;
                Ok((published, kept))
            },
            |(published, _kept)| async move { published.commit().await },
        );
    }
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

/// Restores the Instance's stored `APP_URL` and dev env after a failed candidate write.
async fn restore_app_url(
    state: &AppState,
    id: i64,
    withdrawn: &str,
) -> Result<(), crate::operations::JobError> {
    let Some(i) = idb::get(id).await.map_err(db_err)? else {
        return Ok(());
    };
    if i.status != idb::status::ACTIVE {
        return Ok(());
    }
    if i.is_production() {
        if i.release_live.is_some() {
            operations::environment::sync_environment_step(state, &i, "rollback-env").await?;
        }
        return Ok(());
    }
    if i.power == idb::power::AWAKE {
        if i.environment.contains_key("APP_URL") {
            let keys = vec!["APP_URL".to_owned()];
            operations::environment::write_step(state, id, keys, "rollback-app-url").await?;
        } else {
            // The forward write may have reached .env. Remove only the specific line it would have added.
            let line = operations::instances::render_value(&json!(format!("https://{withdrawn}")));
            let lines = [("APP_URL".to_owned(), line)];
            operations::environment::remove_step(state, id, &lines, "rollback-app-url").await?;
        }
    }
    // A sleeping Instance also needs its saved dev env restored, for a local wake.
    operations::environment::sync_dev_env(state, &i, "rollback-dev-env", None).await?;
    Ok(())
}

// ---- edge cache ----

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct CachePurgeBody {
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    soft: bool,
}

async fn cache_purge(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let body: CachePurgeBody = optional_json(&body)?;
    if body.keys.len() > 100 {
        return Err(ApiError::validation(
            "keys",
            "at most 100 cache keys may be purged in one request",
        ));
    }
    let mut keys = Vec::with_capacity(body.keys.len());
    for raw in body.keys {
        let key = raw.trim();
        if key.is_empty()
            || key.len() > 256
            || key
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(ApiError::validation(
                "keys",
                "each cache key must be 1 to 256 non-whitespace printable characters",
            ));
        }
        keys.push(key.to_owned());
    }
    let route = find(&id).await?;
    require_active(&route)?;
    if !route.edge_cache {
        return Err(ApiError::conflict(
            "route.edge_cache_disabled",
            format!("edge caching is not enabled on route {}", route.id),
        ));
    }
    let serving = serving_node(&state, &route.node).await?;
    require_active_ingress(&serving)?;
    let input = json!({
        "route_id": route.id,
        "domain": route.domain,
        "keys": keys,
        "soft": body.soft,
    });
    let op = operations::record(&route.node, kind::CACHE_PURGE, input).await?;
    let route_id = route.id;
    let node = route.node;
    let domain = route.domain;
    let soft = body.soft;
    operations::run(&state, op.clone(), move |s| async move {
        let order = orbit_proto::ingress::CachePurge {
            domain: domain.clone(),
            keys: keys.clone(),
            soft,
        };
        let out =
            operations::send_action(&s, &node, action::ROUTE_CACHE_PURGE, json!(order)).await?;
        Ok(json!({
            "route_id": route_id,
            "domain": domain,
            "purged": out["purged"],
            "soft": soft,
            "keys": keys,
        }))
    });
    Ok(accepted(op))
}

async fn cache_token(Path(id): Path<String>) -> ApiResult<Response> {
    let route = find(&id).await?;
    let token = route
        .edge_cache_purge_token
        .as_ref()
        .filter(|_| route.edge_cache)
        .ok_or_else(|| {
            ApiError::conflict(
                "route.edge_cache_disabled",
                format!("edge caching is not enabled on route {}", route.id),
            )
        })?;
    let body = json!({
        "route_id": route.id,
        "domain": route.domain,
        "url": format!(
            "https://{}{}",
            route.domain,
            orbit_proto::ingress::EDGE_CACHE_PURGE_PATH
        ),
        "method": "POST",
        "header": orbit_proto::ingress::EDGE_CACHE_PURGE_TOKEN_HEADER,
        "token": token.as_ref(),
    });
    Ok(([(header::CACHE_CONTROL, "no-store")], data(body)).into_response())
}

async fn cache_token_rotate(
    state: Inject<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let route = find(&id).await?;
    assert_user_managed(&route)?;
    require_active(&route)?;
    if !route.edge_cache {
        return Err(ApiError::conflict(
            "route.edge_cache_disabled",
            format!("edge caching is not enabled on route {}", route.id),
        ));
    }
    let serving = serving_node(&state, &route.node).await?;
    require_active_ingress(&serving)?;
    let (route, op) = super::transaction(async || {
        let route = find(&id).await?;
        assert_user_managed(&route)?;
        require_active(&route)?;
        if !route.edge_cache {
            return Err(ApiError::conflict(
                "route.edge_cache_disabled",
                format!("edge caching is not enabled on route {}", route.id),
            ));
        }
        ensure_route_free(&state, route.id)?;
        let input = json!({"route_id": route.id, "domain": route.domain});
        let op = operations::record(&route.node, kind::CACHE_TOKEN_ROTATE, input).await?;
        Ok((route, op))
    })
    .await?;
    let encrypted = mint_edge_cache_token().await?;
    operations::run_committing(
        &state,
        op.clone(),
        move |s| async move {
            let mut candidate = route.clone();
            candidate.edge_cache_purge_token = Some(encrypted.clone());
            let routes = std::slice::from_ref(&candidate);
            let caddy = publish_step(&s, &candidate.node, routes, "forward").await?;
            Ok((candidate.id, candidate.domain, encrypted, caddy))
        },
        |(route_id, domain, encrypted, caddy)| async move {
            rdb::set_edge_cache_token(route_id, &encrypted, Utc::now()).await?;
            Ok(json!({
                "route_id": route_id,
                "domain": domain,
                "rotated": true,
                "caddy": caddy,
            }))
        },
    );
    Ok(accepted(op))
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
    let op =
        operations::record(&body.node, kind::CADDY_CONVERGE, json!({"node": body.node})).await?;
    let node = body.node.clone();
    operations::run(&state, op.clone(), move |s| async move {
        converge(&s, &node).await
    });
    Ok(accepted(op))
}

/// The nodes whose Caddy may have the candidate of a Route change that is still open. Read at a start, before
/// [`operations::resume`] ends those changes.
pub async fn unsettled_nodes() -> db::Result<BTreeSet<String>> {
    let changes = [
        kind::CREATE,
        kind::UPDATE,
        kind::TARGET_SET,
        kind::CACHE_TOKEN_ROTATE,
        kind::CERTIFICATE_SET,
        kind::CERTIFICATE_RENEW,
    ];
    let mut nodes = BTreeSet::new();
    for (_, op) in db::open_operations_ordered().await? {
        if !changes.contains(&op.kind.as_str()) {
            continue;
        }
        // The GitHub webhook moves between two nodes. Its record names the one it had.
        if let Some(id) = op.input["route_id"].as_i64()
            && let Some(route) = rdb::get(id).await?
        {
            nodes.insert(route.node);
        }
        nodes.insert(op.node);
    }
    Ok(nodes)
}

/// Has `nodes` serve what the records give them, after a restart ended the changes of [`unsettled_nodes`]: the paths that those
/// opened for a candidate are closed, and the previous sites still have theirs.
pub async fn restore_recorded(state: &AppState, nodes: BTreeSet<String>) {
    for node in nodes {
        let input = json!({"node": node});
        match operations::record(&node, kind::CADDY_CONVERGE, input).await {
            Ok(op) => operations::run(state, op, move |s| async move { converge(&s, &node).await }),
            Err(error) => {
                tracing::error!(%node, %error, "could not restore the Routes of a node after a restart");
            }
        }
    }
}

/// The site the agent serves for one Route: a custom proxy's upstream, or the FrankenPHP port of the Instance an app
/// Route serves (Orbit's container site: `<address>:8080` on the node's Instance bridge), with that Instance's id.
/// `None` while that Instance has no container yet. The node keeps a sleeping development Instance's sites on its own
/// `wake.sock` by `instance_id`, so a visit wakes it there.
pub fn site(r: &Route, target: Option<&rdb::InstanceTarget>) -> Result<Option<Value>, String> {
    // A production Instance's site follows its live release on the node, and answers 503 until the first release.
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
        // The node swaps the sites of a sleeping Instance by this id.
        site["instance_id"] = json!(id);
    }
    if let Some(policy) = &r.restricted_proxy {
        site["restricted_proxy"] = json!(policy);
    }
    if r.edge_cache {
        let token = r
            .edge_cache_purge_token
            .as_ref()
            .ok_or_else(|| format!("route {} is missing its edge cache purge token", r.id))?;
        site["edge_cache"] = json!(orbit_proto::ingress::EdgeCache {
            purge_token: token.as_ref().to_owned(),
        });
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

/// Sends the node every Route it serves by the records. The Routes another running Operation holds go in `keep`: the node
/// leaves them as it serves them, and their own Operation publishes or withdraws them.
pub async fn converge(state: &AppState, node: &str) -> JobResult {
    let _send = claim_cleared(state, node).await?;
    send_sites(state, node, &[], None).await
}

/// [`converge`] with an explicit order step name, so multi-step jobs and rollbacks never share or shift order ids on
/// resume.
pub async fn converge_step(state: &AppState, node: &str, step: &str) -> JobResult {
    let _send = claim_cleared(state, node).await?;
    send_sites(state, node, &[], Some(step)).await
}

/// [`converge_step`] that publishes the `candidates`: new Routes, still `pending`, and changed ones, which replace their stored
/// Routes for this send. Caddy gets none of them before every node they lead over lets them through.
///
/// # Errors
///
/// [`paths::NOT_OPEN`] when one does not. The node then serves what it did.
pub async fn publish_step(
    state: &AppState,
    node: &str,
    candidates: &[Route],
    step: &str,
) -> JobResult {
    let held = hold_publication(state, node, candidates, Around::Nothing).await;
    held?.publish(state, node, candidates, step).await
}

/// What a publication holds beside the node's Route sends.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Around {
    Nothing,
    /// The Cluster of a private Route on a node that has strict access, or is about to get it ([`hold_member`]).
    Member,
    /// The Cluster, whose Router and DNS follow the Route.
    Cluster,
}

/// The right to publish Routes on a node, and all that has to stay as it is until everything that follows them did.
pub struct Publication<'a> {
    pub cluster: Option<operations::cluster_routes::RouteChanges<'a>>,
    member: Option<crate::locks::Claim>,
    /// None once the sites are sent.
    send: Option<crate::locks::Claim>,
    _admission: paths::Admission,
}

impl Publication<'_> {
    /// Sends the node its sites with the `candidates` that this was held for. Other sends to it can follow then.
    ///
    /// # Errors
    ///
    /// Why the node did not take them.
    pub async fn publish(
        &mut self,
        state: &AppState,
        node: &str,
        candidates: &[Route],
        step: &str,
    ) -> JobResult {
        let _send = self.send.take();
        send_sites(state, node, candidates, Some(step)).await
    }

    /// Takes out what a commit after the job still needs: the member's Cluster.
    fn keeping_member(mut self) -> (Self, Option<crate::locks::Claim>) {
        let member = self.member.take();
        (self, member)
    }
}

/// Holds what the publication of `candidates` on `node` needs, `around` it, the node's Route sends and an admission, so nothing changes in
/// between where this Caddy dials, and no node on the way gets strict access. A private Route also has to be reached by the Router of the
/// node's Cluster. While a switch comes first it holds none of that ([`paths::unlocked`]).
///
/// # Errors
///
/// [`paths::NOT_OPEN`] when a node on the way does not let a candidate through, and when the Cluster is busy. Nothing is sent then.
pub async fn hold_publication<'a>(
    state: &'a AppState,
    node: &'a str,
    candidates: &[Route],
    around: Around,
) -> Result<Publication<'a>, JobError> {
    let private = candidates
        .iter()
        .any(|route| route.publication == "private");
    let held = paths::unlocked(state, move || async move {
        let cluster = match around {
            Around::Cluster => {
                Some(operations::cluster_routes::RouteChanges::lock(state, [node]).await?)
            }
            _ => None,
        };
        let member = match around {
            Around::Member if private => hold_member(state, node).await?,
            _ => None,
        };
        let send = claim_send(state, node).await?;
        clear_departed(state, node).await?;
        let admission = paths::open_routes(state, node, candidates, private);
        Ok(Publication {
            cluster,
            member,
            send: Some(send),
            _admission: Box::pin(admission).await?,
        })
    });
    // Callers nest this deep: its state stays off their stack.
    Box::pin(held).await
}

/// Holds the Cluster of the private Routes on `node` for a change that its Router and DNS have nothing to follow in, such as another upstream
/// or Instance. Visitors come through the Router all the same, so a node that has strict access, or is about to get it, has to admit it.
/// One with legacy access does, and holds nothing up.
async fn hold_member(
    state: &AppState,
    node: &str,
) -> Result<Option<crate::locks::Claim>, JobError> {
    let record = db::get_node(node).await.map_err(db_err)?;
    if !record.is_some_and(|record| paths::may_be_strict(state, &record)) {
        return Ok(None);
    }
    // No admission check keeps every such change apart from those of the Cluster.
    let cluster = operations::cluster_routes::RouteChanges::lock_managed(state, node).await?;
    Ok(Some(cluster.into_claim()))
}

/// What the withdrawal of Routes from a node holds: the Cluster whose Router and DNS follow it, and the node's Route sends when it gets an
/// order.
pub struct Withdrawal<'a> {
    pub cluster: operations::cluster_routes::RouteChanges<'a>,
    send: Option<crate::locks::Claim>,
}

impl Withdrawal<'_> {
    /// Sends the node the sites that the records leave it, as `step` or as a counted order. Without its Route sends this sends nothing.
    ///
    /// # Errors
    ///
    /// Why the node did not take them.
    pub async fn converge(
        &mut self,
        state: &AppState,
        node: &str,
        step: Option<&str>,
    ) -> JobResult {
        match self.send.take() {
            Some(_send) => send_sites(state, node, &[], step).await,
            None => Ok(json!({"contacted": false})),
        }
    }
}

/// Holds the Cluster of `member`, when a private Route goes, and the Route sends of `node`, when that gets an order (`contact`). While a
/// switch to strict access comes first it holds neither ([`paths::unlocked`]).
///
/// # Errors
///
/// When the Cluster is busy, or `node` or its Router has to keep an earlier configuration of it.
pub async fn hold_withdrawal<'a>(
    state: &'a AppState,
    member: Option<&'a str>,
    node: &'a str,
    contact: bool,
) -> Result<Withdrawal<'a>, JobError> {
    let held = paths::unlocked(state, move || async move {
        let cluster = operations::cluster_routes::RouteChanges::lock(state, member).await?;
        let send = match contact {
            true => Some(claim_cleared(state, node).await?),
            false => None,
        };
        Ok(Withdrawal { cluster, send })
    });
    Box::pin(held).await
}

/// Holds the Route sends of `node` once it dropped what it left a Cluster with ([`clear_departed`]).
async fn claim_cleared(state: &AppState, node: &str) -> Result<crate::locks::Claim, JobError> {
    paths::unlocked(state, move || async move {
        let send = claim_send(state, node).await?;
        clear_departed(state, node).await?;
        Ok(send)
    })
    .await
}

pub async fn claim_send(state: &AppState, node: &str) -> Result<crate::locks::Claim, JobError> {
    // One send to the node at a time, computed under the same claim: the node applies the sets in the order they were
    // computed. Held only for this send.
    state
        .locks
        .claim([Key::new(ResourceKind::RouteSend, node)], None)
        .await
        .map_err(|busy| {
            JobError::coded(
                "route.send_failed",
                format_args!("{} stayed held", busy.name()),
            )
        })
}

/// A rule left from a Cluster the node is no member of any more would refuse the visitors of a new site. A former Router whose
/// sites still need the proxies it kept goes on with them.
async fn clear_departed(state: &AppState, node: &str) -> Result<(), JobError> {
    match state.hooks.clear_departed_clusters {
        Some(clear) => clear(state, node).await,
        None => Ok(()),
    }
}

async fn send_sites(
    state: &AppState,
    node: &str,
    candidates: &[Route],
    step: Option<&str>,
) -> JobResult {
    let candidate = |id: i64| candidates.iter().find(|next| next.id == id);
    let pending = candidates.iter().filter(|next| next.status == "pending");
    let publishing: Vec<i64> = pending.map(|next| next.id).collect();
    let current = operations::current_operation();
    let (sites, keep) = {
        // After a stage drops out, its sites are gone or already in the committed Routes.
        let staged = rdb::staged_ingress_routes(node).await.map_err(db_err)?;
        let all = rdb::on_node(node).await.map_err(db_err)?;
        // Another running Operation changes these Routes: the node keeps them as it serves them.
        let held = |r: &Route| {
            staged.contains(&r.id)
                || state.locks.held_by_other(&route_key(r.id), current)
                || r.instance_id.is_some_and(|i| {
                    state
                        .locks
                        .held_by_other(&operations::instances::instance_key(i), current)
                })
        };
        let (kept, own): (Vec<Route>, Vec<Route>) = all
            .into_iter()
            .partition(|r| candidate(r.id).is_none() && held(r));
        let mut keep: Vec<i64> = kept.iter().map(|r| r.id).collect();
        // Staged ingress sites live on the destination before their Route rows move there.
        keep.extend(staged);
        keep.sort_unstable();
        keep.dedup();
        let routes = published(own, &publishing);
        // Callers nest this deep: what few Routes need stays off their stack.
        let answers = Box::pin(certificate::presented_by(node));
        let answers = answers.await.map_err(db_err)?;
        let mut sites = Vec::with_capacity(routes.len());
        for stored in &routes {
            let r = candidate(stored.id).unwrap_or(stored);
            let target = match r.instance_id {
                Some(id) => rdb::instance_target(id).await.map_err(db_err)?,
                None => None,
            };
            if let Some(mut site) = site(r, target.as_ref())? {
                if r.publication == "private"
                    && let Some(label) = r
                        .domain
                        .strip_suffix(state.domain_suffix.as_ref())
                        .and_then(|prefix| prefix.strip_suffix('.'))
                    && let Some(path) = crate::extensions::registry()
                        .iter()
                        .find_map(|extension| extension.private_route_authorization(label))
                {
                    let hub = state
                        .node_http_address
                        .ok_or("private Route authorization needs the Hub's WireGuard listener")?;
                    site["authorization"] = json!(orbit_proto::ingress::Authorization {
                        hub,
                        path: format!("{}{path}", super::PREFIX)
                    });
                }
                // Behind a Cluster Router the clients get it from there, and the Router a certificate under the Fleet Root CA.
                if answers
                    && r.has_public_certificate()
                    && let Some(certificate) = Box::pin(certificate::of(r)).await.map_err(db_err)?
                {
                    site["certificate"] = json!(certificate);
                    // The node's web ports can be open to the internet, where a trusted certificate would pass for a public
                    // site. A Router has the same rule for what it proxies.
                    site["clients"] = json!([crate::access::WireGuardNetwork::configured().cidr()]);
                }
                // The fleet's inbox is for WireGuard peers only, whatever else opens the holder's Caddy ports. Behind a
                // Cluster Router the holder's Caddy admits the Router instead, for as long as it holds that rule.
                if r.fleet_mailpit {
                    site["clients"] = json!([crate::access::WireGuardNetwork::configured().cidr()]);
                }
                sites.push(site);
            }
        }
        (sites, keep)
    };
    let params = json!({"sites": &sites, "keep": keep});
    let out = match step {
        Some(step) => {
            operations::send_step(state, node, action::ROUTE_CADDY_CONVERGE, step, params).await?
        }
        None => operations::send_action(state, node, action::ROUTE_CADDY_CONVERGE, params).await?,
    };
    Ok(out)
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
        assert!(crate::api::valid_domain_suffix("alt"));
        assert!(crate::api::valid_domain_suffix("dev.orbit"));
        for bad_suffix in ["", "*.orbit", "Orbit", "a..b", "-a", "a-"] {
            assert!(
                !crate::api::valid_domain_suffix(bad_suffix),
                "{bad_suffix:?}"
            );
        }
        for label in ["gateway", "reverb"] {
            assert!(is_reserved_domain(&format!("{label}.orbit"), "orbit"));
            assert!(is_reserved_domain(&format!("{label}.alt"), "alt"));
            assert!(is_reserved_domain(&format!("{label}.orbit"), "alt"));
            assert!(!is_reserved_domain(&format!("sub.{label}.orbit"), "orbit"));
        }
        assert!(!is_reserved_domain("shop.orbit", "orbit"));
        assert!(!is_reserved_domain("shop.alt", "alt"));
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
            crate::presence::test_heartbeat("web", Utc::now())
                .await
                .unwrap();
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
        assert_eq!(res["error"]["code"], "route.domain_conflict");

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
        let i = orbit_hub_test_support::instance_on("web", "shop", "laravel-app", "active").await;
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
            mailpit: false,
            fleet_mailpit: false,
            restricted_proxy: None,
            github_webhook: false,
            edge_cache: false,
            edge_cache_purge_on_deploy: false,
            edge_cache_purge_token: None,
            certificate: None,
        };
        let routes = vec![route(1, "active"), route(2, "pending"), route(3, "pending")];
        let ids = |rs: Vec<Route>| rs.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(published(routes.clone(), &[])), vec![1]);
        assert_eq!(ids(published(routes, &[3])), vec![1, 3]);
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
        let id = orbit_hub_test_support::instance_on("web", "app", "laravel-app", "active").await;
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
            orbit_hub_test_support::instance_on("web", "app", "laravel-app", "active").await;
        let failed =
            orbit_hub_test_support::instance_on("web", "old", "laravel-app", "failed").await;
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
        // The republish holds the Route.
        let (status, res) = call(&s, Method::PATCH, &uri, Some(json!({"domain": "c.orbit"}))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "operation.target_busy");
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
            mailpit: false,
            fleet_mailpit: false,
            restricted_proxy: None,
            github_webhook: false,
            edge_cache: false,
            edge_cache_purge_on_deploy: false,
            edge_cache_purge_token: None,
            certificate: None,
        };
        assert_eq!(
            site(&r, None).unwrap(),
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
            production: false,
        };
        // Node Caddy sends the whole site to the container's FrankenPHP, which owns /__orbit/vite.
        let app = site(&r, Some(&t)).unwrap().unwrap();
        assert_eq!(app["upstream"], "http://10.253.0.20:8080");
        assert_eq!(app["instance_id"], 1);
        assert!(!app.to_string().contains("vite"), "{app}");
        // A sleeping Instance's visits wake it on its node: no Hub endpoint goes along.
        assert!(app.get("wake").is_none(), "{app}");
        // A production Instance's site follows its live release, also before its first release has an address.
        let mut prod = t.clone();
        prod.production = true;
        prod.address = None;
        assert_eq!(
            site(&r, Some(&prod)).unwrap(),
            Some(json!({"id": 4, "domain": "a.orbit", "publication": "private", "release": 1}))
        );
        // Not served before the container exists; refused when the Instance is gone or serves no web.
        t.address = None;
        assert_eq!(site(&r, Some(&t)).unwrap(), None);
        assert!(site(&r, None).is_err());
        t.address = Some("10.253.0.20".into());
        t.web_port = None;
        assert!(site(&r, Some(&t)).is_err());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn app_routes_need_an_active_instance_that_serves_web(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        let id =
            orbit_hub_test_support::instance_on("web", "shop", "laravel-app", "creating").await;
        let (status, res) = post_route(&s, json!({"domain": "a.orbit", "instance_id": id})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "route.target_inactive");
        let id =
            orbit_hub_test_support::instance_on("web", "pkg", "laravel-package", "active").await;
        let (_, res) = post_route(&s, json!({"domain": "b.orbit", "instance_id": id})).await;
        assert_eq!(res["error"]["code"], "route.target_conflict");
        // A monorepo Instance that inherits the checkout root `.` serves no web pages either.
        let id = orbit_hub_test_support::instance_on("web", "mono", "monorepo", "active").await;
        crate::db::sql(
            "UPDATE projects SET root = '.' WHERE id = (SELECT project_id FROM instances WHERE id = ?1)",
        )
        .unwrap()
        .bind(id)
        .update()
        .await
        .unwrap();
        let (_, res) = post_route(&s, json!({"domain": "m.orbit", "instance_id": id})).await;
        assert_eq!(res["error"]["code"], "route.target_conflict", "{res}");
        let id = orbit_hub_test_support::instance_on("web", "app", "laravel-app", "active").await;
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
    async fn target_set_refuses_detaching_an_active_instance(app: Application) {
        let s = state(&app).await;
        web_node("app-dev", true).await;
        let first =
            orbit_hub_test_support::instance_on("web", "shop", "laravel-app", "active").await;
        let project_id = crate::db::instances::get(first)
            .await
            .unwrap()
            .unwrap()
            .project_id;
        let second = crate::db::instances::insert(
            &crate::db::instances::NewInstance {
                project_id,
                node: "web".into(),
                worker_node: None,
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
