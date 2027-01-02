//! Routes: a domain a node's Caddy serves, with what it forwards to.

use chrono::{DateTime, Utc};
use laravel::db::Row;

use super::{Encrypted, Result, sql, time, ts};
use crate::realtime::{self, Record};
use serde::Serialize;

/// A Route as the Hub stores it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Route {
    pub id: i64,
    pub domain: String,
    /// `private` (Orbit's own certificate authority; here Caddy's internal one) or `public` (ACME).
    pub publication: String,
    /// The node whose Caddy serves the Route.
    pub node: String,
    /// The Instance an app Route serves. The instance family sets it; null for a custom proxy.
    pub instance_id: Option<i64>,
    /// A folder inside the Instance's checkout to serve instead of its root.
    pub web_root: Option<String>,
    /// The http or https URL a custom proxy forwards to.
    pub upstream: Option<String>,
    /// `pending`, `active`, `removing` or `failed`.
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Whether a role owns this Route to a Mailpit's UI.
    #[serde(skip)]
    pub mailpit: bool,
    /// Whether that Mailpit is the fleet's, owned by `mail-dev`; otherwise an `app-dev` node's own from before it.
    #[serde(skip)]
    pub fleet_mailpit: bool,
    /// Path filter and TLS identity for a managed proxy.
    #[serde(skip)]
    pub restricted_proxy: Option<orbit_proto::ingress::RestrictedProxy>,
    /// Owned by the GitHub App webhook lifecycle, including unbound Routes awaiting cleanup.
    #[serde(skip)]
    pub github_webhook: bool,
    /// Whether Varnish HTTP edge caching fronts this public proxy Route on its ingress node.
    pub edge_cache: bool,
    /// Whether a successful production deploy to this Route's upstream soft-purges its edge cache.
    pub edge_cache_purge_on_deploy: bool,
    /// Per-Route purge token (encrypted with `APP_KEY`); never shown in Route views.
    #[serde(skip)]
    pub edge_cache_purge_token: Option<Encrypted<String>>,
    /// The publicly trusted certificate that clients of this private Route get, also until a node proved the way back from one.
    /// None: one from the node's authority, or ACME on the node for a public Route. Boxed: Routes lie on the stack of deeply nested jobs, and few have one.
    pub certificate: Option<Box<super::certificates::Shown>>,
}

fn row(r: &Row) -> Result<Route> {
    Ok(Route {
        id: r.try_get(0)?,
        domain: r.try_get(1)?,
        publication: r.try_get(2)?,
        node: r.try_get(3)?,
        instance_id: r.try_get(4)?,
        web_root: r.try_get(5)?,
        upstream: r.try_get(6)?,
        status: r.try_get(7)?,
        created_at: time(r, 8)?,
        updated_at: time(r, 9)?,
        mailpit: r.try_get::<i64>(10)? != 0,
        restricted_proxy: r
            .try_get::<Option<String>>(11)?
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|error| laravel::Error::msg(error.to_string()))?,
        github_webhook: r.try_get::<i64>(12)? != 0,
        edge_cache: r.try_get::<i64>(13)? != 0,
        edge_cache_purge_on_deploy: r.try_get::<i64>(14)? != 0,
        edge_cache_purge_token: r.try_get::<Option<Encrypted<String>>>(15)?,
        fleet_mailpit: r.try_get::<i64>(16)? != 0,
        certificate: super::certificates::shown(r, 17)?.map(Box::new),
    })
}

impl Route {
    /// Whether clients of this private Route are to get a publicly trusted certificate.
    pub fn has_public_certificate(&self) -> bool {
        let shown = self.certificate.as_ref();
        shown.is_some_and(|shown| shown.issuer == super::certificates::LETS_ENCRYPT)
    }
}

/// What a create stores. The Route starts `pending`.
#[derive(Debug, Clone, PartialEq)]
pub struct NewRoute {
    pub domain: String,
    pub publication: String,
    pub node: String,
    pub instance_id: Option<i64>,
    pub web_root: Option<String>,
    pub upstream: Option<String>,
}

/// A running route.update reserves its candidate domain until it can commit the Route change. The Route row reserves
/// the current domain. True when an update of a Route other than parameter `$except` (NULL: any Route) reserves `?1`.
macro_rules! reserved_by_update {
    ($except:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM operations WHERE status = 'running' AND kind = 'route.update'
             AND json_extract(params, '$.domain') = ?1
             AND (?",
            $except,
            " IS NULL OR json_extract(params, '$.route_id') != ?",
            $except,
            "))"
        )
    };
}

/// Inserts a pending Route. Returns None when the domain is taken or a running route.update reserves it.
pub async fn insert(r: &NewRoute, now: DateTime<Utc>) -> Result<Option<i64>> {
    insert_route(r, now, false, false).await
}

/// Inserts the pending Route of an `app-dev` node's own Mailpit.
pub async fn insert_mailpit(r: &NewRoute, now: DateTime<Utc>) -> Result<Option<i64>> {
    insert_route(r, now, true, false).await
}

/// Inserts the pending Route of the fleet's Mailpit.
pub async fn insert_fleet_mailpit(r: &NewRoute, now: DateTime<Utc>) -> Result<Option<i64>> {
    insert_route(r, now, true, true).await
}

async fn insert_route(
    r: &NewRoute,
    now: DateTime<Utc>,
    mailpit: bool,
    fleet: bool,
) -> Result<Option<i64>> {
    let id = sql(concat!(
        // After every ID that a Route ever had: what the machines counted for one is never another's.
        "INSERT INTO routes (id, domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at, mailpit, fleet_mailpit)
         SELECT 1 + MAX((SELECT COALESCE(MAX(id), 0) FROM routes), (SELECT deleted FROM route_ids)), ?1, ?2, (SELECT id FROM nodes WHERE name = ?3), ?4, ?5, ?6, 'pending', ?7, ?7, ?9, ?10 WHERE NOT ",
        reserved_by_update!("8"),
        " ON CONFLICT (domain) DO NOTHING RETURNING id"
    ))?.bind(&r.domain).bind(&r.publication).bind(&r.node).bind(r.instance_id).bind(&r.web_root).bind(&r.upstream).bind(ts(now)).bind(None::<i64>).bind(i64::from(mailpit)).bind(i64::from(fleet)).insert_returning_id().await?;
    if let Some(id) = id {
        realtime::created(Record::Route(id)).await?;
    }
    Ok(id)
}

/// Stores the policy during the transaction that creates the proxy Route.
pub async fn restrict_proxy(id: i64, policy: &orbit_proto::ingress::RestrictedProxy) -> Result<()> {
    let encoded =
        serde_json::to_string(policy).map_err(|error| laravel::Error::msg(error.to_string()))?;
    sql("UPDATE routes SET restricted_proxy = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(encoded)
        .statement()
        .await?;
    Ok(())
}

/// Marks a Route as owned by the GitHub App webhook, in the transaction that creates it.
pub async fn mark_github_webhook(id: i64) -> Result<()> {
    sql("UPDATE routes SET github_webhook = 1 WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

/// Lists Routes owned by the GitHub App webhook, including ones no longer referenced by the App.
pub async fn github_webhook_route_ids() -> Result<Vec<i64>> {
    sql("SELECT id FROM routes WHERE github_webhook = 1 ORDER BY id")?
        .select()
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect()
}

/// Enables or updates Varnish edge caching for `id` with its encrypted purge token.
pub async fn set_edge_cache(
    id: i64,
    purge_on_deploy: bool,
    token: &Encrypted<String>,
) -> Result<()> {
    sql(
        "INSERT INTO route_edge_caches (route_id, purge_on_deploy, purge_token)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (route_id) DO UPDATE SET
             purge_on_deploy = excluded.purge_on_deploy,
             purge_token = excluded.purge_token",
    )?
    .bind(id)
    .bind(i64::from(purge_on_deploy))
    .bind(token)
    .statement()
    .await?;
    Ok(())
}

/// Disables Varnish edge caching for `id`, dropping its stored purge token.
pub async fn clear_edge_cache(id: i64) -> Result<()> {
    sql("DELETE FROM route_edge_caches WHERE route_id = ?1")?
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// Replaces the encrypted purge token of an edge-cached Route after Caddy applies it.
pub async fn set_edge_cache_token(
    id: i64,
    token: &Encrypted<String>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE route_edge_caches SET purge_token = ?2 WHERE route_id = ?1")?
        .bind(id)
        .bind(token)
        .update()
        .await?;
    sql("UPDATE routes SET updated_at = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Route(id)).await
}

/// Keeps the projections that decode a Route in the same column order.
macro_rules! select_routes {
    ($($tail:tt)+) => {
        concat!(
            "SELECT routes.id, routes.domain, routes.publication, (SELECT name FROM nodes WHERE id = routes.node), routes.instance_id, routes.web_root, routes.upstream, routes.status, routes.created_at, routes.updated_at, routes.mailpit, routes.restricted_proxy, routes.github_webhook, ec.route_id IS NOT NULL, COALESCE(ec.purge_on_deploy, 0), ec.purge_token, routes.fleet_mailpit, rc.route_id, ci.not_before, ci.not_after, (SELECT name FROM nodes WHERE id = rc.served_by), rc.error_code, rc.retry_at FROM routes LEFT JOIN route_edge_caches ec ON ec.route_id = routes.id LEFT JOIN route_certificates rc ON rc.route_id = routes.id AND (rc.leaf_sha256 IS NOT NULL OR rc.served_by IS NULL) LEFT JOIN issued_certificates ci ON ci.leaf_sha256 = rc.leaf_sha256 ",
            $($tail)+
        )
    };
}

/// An active standard public custom proxy Route: public, no Instance, an upstream, and no managed ownership (restricted
/// proxy policy, GitHub webhook or Mailpit). Public ingress serves it in front of the host its upstream names.
macro_rules! public_proxy {
    () => {
        "routes.status = 'active' AND routes.publication = 'public' AND routes.instance_id IS NULL
         AND routes.upstream IS NOT NULL AND routes.restricted_proxy IS NULL AND routes.github_webhook = 0
         AND routes.mailpit = 0"
    };
}

/// Active edge-cached public proxy Routes whose upstream matches one of `upstreams`.
pub async fn edge_cached_for_upstreams(upstreams: &[String]) -> Result<Vec<Route>> {
    if upstreams.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sql(select_routes!(
        "WHERE routes.status = 'active' AND ec.route_id IS NOT NULL ORDER BY routes.id"
    ))?
    .select()
    .await?;
    let mut matched = Vec::new();
    for r in &rows {
        let route = row(r)?;
        if route
            .upstream
            .as_ref()
            .is_some_and(|u| upstreams.iter().any(|candidate| candidate == u))
        {
            matched.push(route);
        }
    }
    Ok(matched)
}

/// Active standard public custom proxy Routes whose HTTPS upstream names one of `domains`: the Routes public
/// ingress serves in front of those private hosts. Managed proxies (restricted or GitHub webhook) are not fronts.
pub async fn public_proxies_to(domains: &[String]) -> Result<Vec<Route>> {
    let upstreams: Vec<String> = domains
        .iter()
        .flat_map(|d| [format!("https://{d}"), format!("https://{d}:443")])
        .collect();
    if upstreams.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sql(select_routes!(
        "WHERE ",
        public_proxy!(),
        " ORDER BY routes.id"
    ))?
    .select()
    .await?;
    let mut matched = Vec::new();
    for r in &rows {
        let route = row(r)?;
        if route
            .upstream
            .as_ref()
            .is_some_and(|u| upstreams.contains(u))
        {
            matched.push(route);
        }
    }
    Ok(matched)
}

pub async fn get(id: i64) -> Result<Option<Route>> {
    sql(select_routes!("WHERE id = ?1"))?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(row)
        .transpose()
}

/// The private Mailpit UI Routes on the node: the fleet's on the `mail-dev` holder, and an `app-dev` node's own from
/// before the fleet one ([`Route::fleet_mailpit`]).
pub async fn mailpit_on(node: &str) -> Result<Vec<Route>> {
    sql(select_routes!(
        "WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND mailpit = 1 ORDER BY id"
    ))?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// Records a managed Route after Caddy acknowledges the site.
pub async fn activate_mailpit(r: &Route, now: DateTime<Utc>) -> Result<()> {
    crate::db::transaction(async |_| {
        if let Some(previous) = get(r.id).await?
            && previous.status == "active"
            && previous.domain != r.domain
        {
            super::vpn::retire_route_answer(&previous.domain).await?;
        }
        sql("UPDATE routes SET domain = ?2, upstream = ?3 WHERE id = ?1 AND mailpit = 1")?
            .bind(r.id)
            .bind(&r.domain)
            .bind(&r.upstream)
            .update()
            .await?;
        set_status(r.id, "active", now).await
    })
    .await
}

pub async fn by_domain(domain: &str) -> Result<Option<Route>> {
    sql(select_routes!("WHERE domain = ?1"))?
        .bind(domain)
        .select_one()
        .await?
        .as_ref()
        .map(row)
        .transpose()
}

/// The Routes of `domains`, in one query.
pub async fn by_domains(domains: &[String]) -> Result<Vec<Route>> {
    sql(select_routes!(
        "WHERE domain IN (SELECT value FROM json_each(?1))"
    ))?
    .bind(super::json_list(domains)?)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// Newest first, starting below `before`.
/// Newest first, on one node or for one Instance when given.
pub async fn list(
    node: Option<&str>,
    instance: Option<i64>,
    before: Option<i64>,
    limit: usize,
) -> Result<Vec<Route>> {
    sql(select_routes!("WHERE (?1 IS NULL OR id < ?1) AND (?3 IS NULL OR node = (SELECT id FROM nodes WHERE name = ?3)) AND (?4 IS NULL OR instance_id = ?4)
         ORDER BY id DESC LIMIT ?2"))?.bind(before).bind(limit as i64).bind(node).bind(instance).select().await?.iter().map(row).collect()
}

/// The Routes a node's Caddy serves: every Route on the node that is not being removed and
/// did not fail, by domain.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn served_on(node: &str) -> Result<Vec<Route>> {
    sql(select_routes!(
        "WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status IN ('pending', 'active') ORDER BY domain"
    ))?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// Every Route on `node`, whatever its status.
pub async fn on_node(node: &str) -> Result<Vec<Route>> {
    sql(select_routes!(
        "WHERE node = (SELECT id FROM nodes WHERE name = ?1) ORDER BY domain"
    ))?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// Whether a public Route would enter or leave the set being moved while it is being selected.
pub async fn public_operation_running(node: &str) -> Result<bool> {
    Ok(sql(
        "SELECT EXISTS (
            SELECT 1 FROM operations o LEFT JOIN routes r ON r.id = json_extract(o.params, '$.route_id')
            WHERE o.status = 'running' AND o.kind LIKE 'route.%' AND o.node = (SELECT id FROM nodes WHERE name = ?1)
            AND (r.publication = 'public' OR json_extract(o.params, '$.publication') = 'public')
        )",
    )?
    .bind(node)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// Whether this Node is the source of a running ingress relocation.
pub async fn ingress_leaving(node: &str) -> Result<bool> {
    Ok(sql("SELECT EXISTS (
        SELECT 1 FROM operations WHERE status = 'running' AND kind = 'node.role_relocate'
        AND json_extract(params, '$.role') = 'ingress' AND json_extract(params, '$.from') = (SELECT id FROM nodes WHERE name = ?1)
    )")?
    .bind(node)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// The destination sites to preserve while their owning Operation is running.
pub async fn staged_ingress_routes(node: &str) -> Result<Vec<i64>> {
    sql(
        "SELECT route.value FROM operations o, json_each(o.params, '$.route_ids') route
         WHERE o.node = (SELECT id FROM nodes WHERE name = ?1) AND o.status = 'running' AND o.kind = 'node.role_relocate'
           AND json_extract(o.params, '$.role') = 'ingress' AND route.type = 'integer'",
    )?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|row| row.try_get(0))
    .collect()
}

/// Whether a Node serves a public Route or runs the Instance it targets.
pub async fn serves_public_route(node: &str) -> Result<bool> {
    Ok(sql("SELECT EXISTS (
        SELECT 1 FROM routes r LEFT JOIN instances i ON i.id = r.instance_id
        WHERE r.publication = 'public' AND r.status IN ('pending', 'active')
          AND (r.node = (SELECT id FROM nodes WHERE name = ?1) OR i.node = (SELECT id FROM nodes WHERE name = ?1)))")?
    .bind(node)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// Transfers publication ownership once the destination Caddy serves the Route.
pub async fn move_to(id: i64, node: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE routes SET node = (SELECT id FROM nodes WHERE name = ?2), updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(node)
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Route(id)).await
}

pub async fn set_status(id: i64, status: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE routes SET status = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(status)
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Route(id)).await?;
    if status == "active" {
        if let Some(route) = get(id).await?.filter(|r| r.publication == "private") {
            super::vpn::retire_route_answer(&route.domain).await?;
        }
        crate::state::refresh_vpn_after_commit().await?;
    }
    Ok(())
}

pub async fn set_instance(id: i64, instance_id: i64, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE routes SET instance_id = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(instance_id)
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Route(id)).await
}

/// Records a Route after Caddy applies its update. Returns false when another Route serves the domain.
pub async fn update(route: &Route, now: DateTime<Utc>) -> Result<bool> {
    let Route {
        id,
        domain,
        publication,
        web_root,
        upstream,
        ..
    } = route;
    if domain_taken(domain, Some(*id)).await? {
        return Ok(false);
    }
    let previous = get(*id).await?;
    sql("UPDATE routes SET domain = ?2, publication = ?3, web_root = ?4, upstream = ?5, updated_at = ?6 WHERE id = ?1")?
        .bind(*id)
        .bind(domain)
        .bind(publication)
        .bind(web_root)
        .bind(upstream)
        .bind(ts(now))
        .update()
        .await?;
    if route.edge_cache {
        let token = route.edge_cache_purge_token.as_ref().ok_or_else(|| {
            laravel::Error::msg("edge-cached Route is missing its encrypted purge token")
        })?;
        set_edge_cache(*id, route.edge_cache_purge_on_deploy, token).await?;
    } else {
        clear_edge_cache(*id).await?;
    }
    realtime::updated(Record::Route(*id)).await?;
    if let Some(previous) = previous.filter(|r| r.status == "active") {
        if previous.publication == "private" {
            super::vpn::retire_route_answer(&previous.domain).await?;
        }
        if publication == "private"
            && (previous.publication != "private" || previous.domain != *domain)
        {
            super::vpn::retire_route_answer(domain).await?;
        }
    }
    crate::state::refresh_vpn_after_commit().await?;
    Ok(true)
}

/// Whether any Route other than `except` serves `domain`, or a running route.update of another Route reserves it.
pub async fn domain_taken(domain: &str, except: Option<i64>) -> Result<bool> {
    Ok(sql(concat!(
        "SELECT EXISTS (SELECT 1 FROM routes WHERE domain = ?1 AND (?2 IS NULL OR id != ?2)) OR ",
        reserved_by_update!("2")
    ))?
    .bind(domain)
    .bind(except)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// What an app Route needs from the Instance it serves.
#[derive(Debug, Clone, PartialEq)]
pub struct InstanceTarget {
    pub id: i64,
    pub project_id: i64,
    pub node: String,
    pub active: bool,
    /// The container's address on the node's Instance bridge, once the create made it.
    pub address: Option<String>,
    /// The Route domain the Instance was created with.
    pub domain: Option<String>,
    /// FrankenPHP's port in the container; none for an Instance that runs no FrankenPHP
    /// ([`crate::validation::instance::serves_web_at`]): a package, or an effective root of `.`.
    pub web_port: Option<u16>,
    /// A production Instance's Route follows the upstream set through Caddy's admin socket.
    pub production: bool,
}

/// FrankenPHP's port in every Instance container.
pub const WEB_PORT: u16 = 8080;

/// The Instance an app Route would serve, from the instances table.
pub async fn instance_target(id: i64) -> Result<Option<InstanceTarget>> {
    let row = sql(
        "SELECT i.id, i.project_id, (SELECT name FROM nodes WHERE id = i.node), i.status, i.address, i.domain, p.type, i.kind,
                COALESCE(i.root, p.root)
         FROM instances i JOIN projects p ON p.id = i.project_id WHERE i.id = ?1",
    )?
    .bind(id)
    .select_one()
    .await?;
    let Some(r) = row else {
        return Ok(None);
    };
    let status: String = r.try_get(3)?;
    let kind: String = r.try_get(6)?;
    let production = r.try_get::<String>(7)? == crate::db::instances::kind::PRODUCTION;
    let root: Option<String> = r.try_get(8)?;
    let web_port =
        crate::operations::instances::serves_web_at(&kind, root.as_deref()).then_some(WEB_PORT);
    Ok(Some(InstanceTarget {
        id: r.try_get(0)?,
        project_id: r.try_get(1)?,
        node: r.try_get(2)?,
        active: status == crate::db::instances::status::ACTIVE,
        address: r.try_get(4)?,
        domain: r.try_get(5)?,
        web_port,
        production,
    }))
}

/// What the Route that binds a host name serves, read in one statement so every fact comes from one view of the records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainBinding {
    /// The Route's ID.
    pub route_id: i64,
    /// The Route's status.
    pub route_status: String,
    /// The Instance the Route names, when it is an app Route.
    pub instance_id: Option<i64>,
    /// No upstream, proxy policy, Mailpit or webhook ownership: the Route forwards to its Instance and nothing else.
    pub app_route: bool,
    /// The Route sits on the node the Instance lives on.
    pub same_node: bool,
    /// The Instance's status, when the Instance exists.
    pub instance_status: Option<String>,
    /// The Instance runs FrankenPHP: its Project serves web pages and its effective root is a web root, not `.`.
    pub serves_web: bool,
    /// The Instance's node, and its worker node when it has one, are fleet nodes.
    pub placed: bool,
}

/// The Routes whose domain is exactly `domain`, with their Instance's state; at most two, so a caller can refuse more
/// than one.
pub async fn bindings(domain: &str) -> Result<Vec<DomainBinding>> {
    let rows = sql(
        "SELECT r.id, r.status, r.instance_id,
                r.upstream IS NULL AND r.restricted_proxy IS NULL AND r.mailpit = 0 AND r.github_webhook = 0,
                i.id IS NOT NULL AND r.node = i.node,
                i.status, p.type,
                i.id IS NOT NULL AND EXISTS (SELECT 1 FROM nodes n WHERE n.id = i.node)
                    AND (i.worker_node IS NULL OR EXISTS (SELECT 1 FROM nodes w WHERE w.id = i.worker_node)),
                COALESCE(i.root, p.root)
         FROM routes r
         LEFT JOIN instances i ON i.id = r.instance_id
         LEFT JOIN projects p ON p.id = i.project_id
         WHERE r.domain = ?1
         LIMIT 2",
    )?
    .bind(domain)
    .select()
    .await?;
    rows.iter()
        .map(|r| {
            let root: Option<String> = r.try_get(8)?;
            Ok(DomainBinding {
                route_id: r.try_get(0)?,
                route_status: r.try_get(1)?,
                instance_id: r.try_get(2)?,
                app_route: r.try_get::<i64>(3)? != 0,
                same_node: r.try_get::<i64>(4)? != 0,
                instance_status: r.try_get(5)?,
                serves_web: r.try_get::<Option<String>>(6)?.is_some_and(|kind| {
                    crate::operations::instances::serves_web_at(&kind, root.as_deref())
                }),
                placed: r.try_get::<i64>(7)? != 0,
            })
        })
        .collect()
}

impl DomainBinding {
    /// The Instance this binding serves as a direct managed website: an active app Route on its active, placed,
    /// web-serving Instance's own node. A sleeping Instance still counts; nothing here wakes it.
    pub fn served_instance(&self) -> Option<i64> {
        (self.route_status == "active"
            && self.app_route
            && self.same_node
            && self.instance_status.as_deref() == Some(crate::db::instances::status::ACTIVE)
            && self.serves_web
            && self.placed)
            .then_some(self.instance_id)
            .flatten()
    }
}

/// The Instance a host's bindings serve when they are the one safe match ([`DomainBinding::served_instance`]). More than
/// one binding is never a match.
pub fn served(bindings: &[DomainBinding]) -> Option<i64> {
    match bindings {
        [binding] => binding.served_instance(),
        _ => None,
    }
}

/// An active standard public custom proxy Route bound to a host, and the host its upstream forwards to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyForward {
    pub route_id: i64,
    /// The upstream's host when the upstream is exactly `https://HOST` or `https://HOST:443` with a valid lowercase host
    /// name; none for any other upstream (plain HTTP, another port, an address, a path or credentials).
    pub upstream_domain: Option<String>,
}

/// `host` when it is already a canonical Route host name: lowercase, at least two DNS labels, no wildcard, and not an
/// IPv4 address. Nothing is trimmed or rewritten, so a string with anything around the host is refused.
pub fn exact_host_name(host: &str) -> Option<&str> {
    (crate::validation::domain::normalize_domain(host).as_deref() == Some(host)
        && host.parse::<std::net::Ipv4Addr>().is_err())
    .then_some(host)
}

/// The upstream host of a supported public proxy upstream: the inverse of what [`public_proxies_to`] matches.
fn https_upstream_host(upstream: &str) -> Option<String> {
    let rest = upstream.strip_prefix("https://")?;
    exact_host_name(rest.strip_suffix(":443").unwrap_or(rest)).map(str::to_owned)
}

/// The active standard public custom proxy Routes bound to exactly `domain`; at most two, so a caller
/// can refuse more than one. Restricted proxies, GitHub webhook Routes, Mailpit and private proxies never match.
pub async fn public_proxies_from(domain: &str) -> Result<Vec<ProxyForward>> {
    sql(concat!(
        "SELECT routes.id, routes.upstream FROM routes WHERE routes.domain = ?1 AND ",
        public_proxy!(),
        " ORDER BY routes.id LIMIT 2"
    ))?
    .bind(domain)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(ProxyForward {
            route_id: r.try_get(0)?,
            upstream_domain: r
                .try_get::<Option<String>>(1)?
                .as_deref()
                .and_then(https_upstream_host),
        })
    })
    .collect()
}

/// Whether a running Route Operation changes one of `route_ids` or moves a Route onto one of `domains`: while it runs,
/// two states of the records could answer for the host.
pub async fn changing(route_ids: &[i64], domains: &[&str]) -> Result<bool> {
    let ids = serde_json::to_string(route_ids).map_err(|e| laravel::Error::msg(e.to_string()))?;
    let domains = serde_json::to_string(domains).map_err(|e| laravel::Error::msg(e.to_string()))?;
    Ok(sql(
        "SELECT EXISTS (SELECT 1 FROM operations WHERE status = 'running' AND kind LIKE 'route.%'
             AND (json_extract(params, '$.route_id') IN (SELECT value FROM json_each(?1))
                  OR json_extract(params, '$.domain') IN (SELECT value FROM json_each(?2))))",
    )?
    .bind(ids)
    .bind(domains)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// How a host reaches the Instance an annotation target names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetRoute {
    /// The host's own app Route serves the Instance.
    Direct,
    /// An active standard public custom proxy forwards the host to one direct app Route of the Instance.
    PublicProxy,
}

/// What a host names for an annotation, from the Route records alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationTarget {
    /// No direct managed website or supported single-hop public proxy serves the host.
    Unresolved,
    /// More than one Route could answer for the host, or a running Route change touches the match.
    Ambiguous,
    /// The one Instance the host serves.
    Instance { id: i64, via: TargetRoute },
}

/// The Instance a host serves for an annotation: its own direct app Route, or one active standard public custom proxy
/// whose HTTPS upstream is a direct app Route. A proxy whose upstream is another proxy (a chain or a cycle) or anything
/// but a served direct app Route does not resolve. Never `instances.domain`, a suffix or a name guess, and never more
/// than one hop. Run it in the caller's transaction so every read sees one state of the records.
pub async fn annotation_target(domain: &str) -> Result<AnnotationTarget> {
    let own = bindings(domain).await?;
    let binding = match own.as_slice() {
        [] => return Ok(AnnotationTarget::Unresolved),
        [binding] => binding,
        _ => return Ok(AnnotationTarget::Ambiguous),
    };
    if let Some(id) = binding.served_instance() {
        return Ok(if changing(&[binding.route_id], &[domain]).await? {
            AnnotationTarget::Ambiguous
        } else {
            AnnotationTarget::Instance {
                id,
                via: TargetRoute::Direct,
            }
        });
    }
    let proxy = match public_proxies_from(domain).await?.as_slice() {
        [] => return Ok(AnnotationTarget::Unresolved),
        [proxy] => proxy.clone(),
        _ => return Ok(AnnotationTarget::Ambiguous),
    };
    let Some(upstream) = proxy.upstream_domain else {
        return Ok(AnnotationTarget::Unresolved);
    };
    let next = bindings(&upstream).await?;
    let hop = match next.as_slice() {
        [] => return Ok(AnnotationTarget::Unresolved),
        [hop] => hop,
        _ => return Ok(AnnotationTarget::Ambiguous),
    };
    // Only a direct app Route ends the hop: a proxy upstream (a chain, or a cycle back to `domain`) does not resolve.
    let Some(id) = hop.served_instance() else {
        return Ok(AnnotationTarget::Unresolved);
    };
    Ok(
        if changing(&[proxy.route_id, hop.route_id], &[domain, &upstream]).await? {
            AnnotationTarget::Ambiguous
        } else {
            AnnotationTarget::Instance {
                id,
                via: TargetRoute::PublicProxy,
            }
        },
    )
}

/// The public hosts that are verified to end at an Instance.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PublicReach {
    /// Each with its Route and how it gets there.
    pub routes: Vec<(i64, String, TargetRoute)>,
    /// A host that may end there is [`AnnotationTarget::Ambiguous`] now.
    pub ambiguous: bool,
}

/// The active public Routes that [`annotation_target`] resolves to Instance `id`: its own, and the public proxies in front of any
/// of its own. What does not resolve is left out, which does not prove that nobody gets there another way. Run it in the caller's
/// transaction.
pub async fn public_reach(id: i64) -> Result<PublicReach> {
    let own = for_instance(id).await?;
    let domains: Vec<_> = own.iter().map(|route| route.domain.clone()).collect();
    let fronts = public_proxies_to(&domains).await?;
    let own = own.into_iter();
    let public = own.filter(|route| route.publication == "public" && route.status == "active");
    let mut reach = PublicReach::default();
    for route in public.chain(fronts) {
        match annotation_target(&route.domain).await? {
            AnnotationTarget::Instance { id: found, via } if found == id => {
                reach.routes.push((route.id, route.domain, via));
            }
            AnnotationTarget::Ambiguous => reach.ambiguous = true,
            AnnotationTarget::Instance { .. } | AnnotationTarget::Unresolved => {}
        }
    }
    Ok(reach)
}

/// Every Route that serves the Instance.
pub async fn for_instance(instance_id: i64) -> Result<Vec<Route>> {
    sql(select_routes!("WHERE instance_id = ?1 ORDER BY id"))?
        .bind(instance_id)
        .select()
        .await?
        .iter()
        .map(row)
        .collect()
}

pub async fn delete(id: i64) -> Result<()> {
    // One transaction, so a failed delete drops its queued event.
    crate::db::transaction(async |_| {
        realtime::deleted(Record::Route(id)).await?;
        sql("DELETE FROM routes WHERE id = ?1")?
            .bind(id)
            .update()
            .await?;
        crate::state::refresh_vpn_after_commit().await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[test]
    fn only_one_served_binding_is_a_match() {
        let binding = DomainBinding {
            route_id: 1,
            route_status: "active".into(),
            instance_id: Some(7),
            app_route: true,
            same_node: true,
            instance_status: Some(crate::db::instances::status::ACTIVE.into()),
            serves_web: true,
            placed: true,
        };
        assert_eq!(served(std::slice::from_ref(&binding)), Some(7));
        assert_eq!(served(&[binding.clone(), binding.clone()]), None);
        assert_eq!(served(&[]), None);
        assert_eq!(
            served(&[DomainBinding {
                placed: false,
                ..binding
            }]),
            None
        );
    }

    #[test]
    fn only_a_plain_https_host_upstream_is_forwarded() {
        assert_eq!(
            https_upstream_host("https://app.test").as_deref(),
            Some("app.test")
        );
        assert_eq!(
            https_upstream_host("https://app.test:443").as_deref(),
            Some("app.test")
        );
        for unsupported in [
            "http://app.test",
            "https://app.test:8443",
            "https://app.test/",
            "https://app.test/path",
            "https://user:pass@app.test",
            "https://APP.test",
            "https://10.0.0.9",
            "https://localhost",
            "https://app.test?x=1",
            "https://",
        ] {
            assert_eq!(https_upstream_host(unsupported), None, "{unsupported}");
        }
    }

    async fn route(
        domain: &str,
        instance: Option<i64>,
        publication: &str,
        upstream: Option<&str>,
    ) -> i64 {
        let id = insert(
            &NewRoute {
                domain: domain.into(),
                publication: publication.into(),
                node: "web".into(),
                instance_id: instance,
                web_root: None,
                upstream: upstream.map(str::to_owned),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        set_status(id, "active", Utc::now()).await.unwrap();
        id
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn annotation_targets_follow_direct_routes_and_one_public_proxy_hop() {
        let now = Utc::now();
        db::insert_node("web", "h", &[], now).await.unwrap();
        let app = crate::testing::instance_on("web", "site", "laravel-app", "active").await;
        let direct = route("site.test", Some(app), "private", None).await;
        let instance = |via| AnnotationTarget::Instance { id: app, via };
        assert_eq!(
            annotation_target("site.test").await.unwrap(),
            instance(TargetRoute::Direct)
        );
        // The public does not get to a private Route.
        assert_eq!(public_reach(app).await.unwrap(), PublicReach::default());
        route("www.site.test", None, "public", Some("https://site.test")).await;
        route(
            "port.site.test",
            None,
            "public",
            Some("https://site.test:443"),
        )
        .await;
        for host in ["www.site.test", "port.site.test"] {
            assert_eq!(
                annotation_target(host).await.unwrap(),
                instance(TargetRoute::PublicProxy),
                "{host}"
            );
        }
        // A private proxy, an HTTP upstream, a chain and a cycle never resolve.
        route(
            "private.site.test",
            None,
            "private",
            Some("https://site.test"),
        )
        .await;
        route("http.site.test", None, "public", Some("http://site.test")).await;
        route(
            "chain.site.test",
            None,
            "public",
            Some("https://www.site.test"),
        )
        .await;
        route(
            "loop.site.test",
            None,
            "public",
            Some("https://loop.site.test"),
        )
        .await;
        let restricted = route(
            "managed.site.test",
            None,
            "public",
            Some("https://site.test"),
        )
        .await;
        let policy =
            orbit_proto::ingress::RestrictedProxy::new(vec!["/hooks".into()], "site.test".into());
        restrict_proxy(restricted, &policy).await.unwrap();
        let hook = route("hook.site.test", None, "public", Some("https://site.test")).await;
        mark_github_webhook(hook).await.unwrap();
        for host in [
            "private.site.test",
            "http.site.test",
            "chain.site.test",
            "loop.site.test",
            "managed.site.test",
            "hook.site.test",
            "absent.test",
        ] {
            assert_eq!(
                annotation_target(host).await.unwrap(),
                AnnotationTarget::Unresolved,
                "{host}"
            );
        }
        // Of all these only the two public proxies with one hop are public ways in, and a direct public Route is another.
        let proxied = |host: &str| {
            let host = host.to_owned();
            async move {
                let id = by_domain(&host).await.unwrap().unwrap().id;
                (id, host, TargetRoute::PublicProxy)
            }
        };
        let (www, port) = (
            proxied("www.site.test").await,
            proxied("port.site.test").await,
        );
        let open = route("open.test", Some(app), "public", None).await;
        let direct_public = (open, "open.test".to_owned(), TargetRoute::Direct);
        let all = PublicReach {
            routes: vec![direct_public.clone(), www.clone(), port.clone()],
            ambiguous: false,
        };
        assert_eq!(public_reach(app).await.unwrap(), all);
        // Another Instance has none of them, and an inactive or removed Route is no way in.
        let other = crate::testing::instance_on("web", "other", "laravel-app", "active").await;
        assert_eq!(public_reach(other).await.unwrap(), PublicReach::default());
        set_status(open, "failed", now).await.unwrap();
        let proxies = PublicReach {
            routes: vec![www.clone(), port],
            ambiguous: false,
        };
        assert_eq!(public_reach(app).await.unwrap(), proxies);
        set_status(open, "active", now).await.unwrap();
        delete(open).await.unwrap();
        assert_eq!(public_reach(app).await.unwrap(), proxies);
        // A running change of the direct Route makes both the host and its proxy ambiguous until it ends.
        let op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "web".into(),
            kind: "route.update".into(),
            input: serde_json::json!({"route_id": direct, "domain": "renamed.test"}),
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: now,
            finished_at: None,
        };
        db::insert_operation(&op).await.unwrap();
        for host in ["site.test", "www.site.test"] {
            assert_eq!(
                annotation_target(host).await.unwrap(),
                AnnotationTarget::Ambiguous,
                "{host}"
            );
        }
        let unsure = PublicReach {
            routes: Vec::new(),
            ambiguous: true,
        };
        assert_eq!(public_reach(app).await.unwrap(), unsure);
        sql("UPDATE operations SET status = 'failed'")
            .unwrap()
            .update()
            .await
            .unwrap();
        assert_eq!(
            annotation_target("www.site.test").await.unwrap(),
            instance(TargetRoute::PublicProxy)
        );
        assert_eq!(public_reach(app).await.unwrap(), proxies);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_running_update_reserves_its_candidate_domain() {
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        let new = |domain: &str| NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: "n1".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:9000".into()),
        };
        let a = insert(&new("old.orbit"), now).await.unwrap().unwrap();
        let b = insert(&new("other.orbit"), now).await.unwrap().unwrap();
        let op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: "route.update".into(),
            input: serde_json::json!({"route_id": a, "domain": "new.orbit",
                "previous": {"domain": "old.orbit", "publication": "private"}}),
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: now,
            finished_at: None,
        };
        db::insert_operation(&op).await.unwrap();
        // The stored old name and the in-flight new name both stay reserved.
        assert!(insert(&new("old.orbit"), now).await.unwrap().is_none());
        assert!(insert(&new("new.orbit"), now).await.unwrap().is_none());
        let mut candidate = get(b).await.unwrap().unwrap();
        candidate.domain = "new.orbit".into();
        assert!(!update(&candidate, now).await.unwrap());
        assert!(!domain_taken("new.orbit", Some(a)).await.unwrap());
        // A failed update releases its candidate domain.
        sql("UPDATE operations SET status = 'failed'")
            .unwrap()
            .update()
            .await
            .unwrap();
        assert!(!domain_taken("new.orbit", None).await.unwrap());
        assert!(insert(&new("new.orbit"), now).await.unwrap().is_some());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_instance_target_at_the_checkout_root_serves_no_web() {
        db::insert_node("web", "h", &[], Utc::now()).await.unwrap();
        let id = crate::testing::instance_on("web", "mono", "monorepo", "active").await;
        let web_port = || async { instance_target(id).await.unwrap().unwrap().web_port };
        assert_eq!(web_port().await, Some(WEB_PORT));
        let set =
            |statement| async move { sql(statement).unwrap().bind(id).update().await.unwrap() };
        // The Project's `.` reaches the Instance that inherits it.
        set("UPDATE projects SET root = '.' WHERE id = (SELECT project_id FROM instances WHERE id = ?1)").await;
        assert_eq!(web_port().await, None);
        // The Instance's own web root overrides it.
        set("UPDATE instances SET root = 'public' WHERE id = ?1").await;
        assert_eq!(web_port().await, Some(WEB_PORT));
        set("UPDATE instances SET root = '.' WHERE id = ?1").await;
        assert_eq!(web_port().await, None);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn domains_are_unique_and_served_routes_skip_failed_and_removing() {
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        let new = |domain: &str| NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: "n1".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:9000".into()),
        };
        let a = insert(&new("b.orbit"), now).await.unwrap().unwrap();
        assert!(insert(&new("b.orbit"), now).await.unwrap().is_none());
        assert_eq!(by_domain("b.orbit").await.unwrap().map(|r| r.id), Some(a));
        assert!(by_domain("missing.orbit").await.unwrap().is_none());
        let b = insert(&new("a.orbit"), now).await.unwrap().unwrap();
        let c = insert(&new("c.orbit"), now).await.unwrap().unwrap();
        set_status(c, "failed", now).await.unwrap();
        set_status(a, "active", now).await.unwrap();
        let served: Vec<_> = served_on("n1")
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.domain)
            .collect();
        assert_eq!(served, ["a.orbit", "b.orbit"]);
        assert_eq!(list(None, None, None, 10).await.unwrap()[0].id, c);
        assert_eq!(list(None, None, Some(c), 10).await.unwrap()[0].id, b);
        // A node's Routes refuse its removal, and stay.
        let refused = db::node_removal::delete("n1", true).await;
        assert!(refused.unwrap_err().to_string().contains("node.has_routes"));
        assert!(get(a).await.unwrap().is_some());
    }
}
