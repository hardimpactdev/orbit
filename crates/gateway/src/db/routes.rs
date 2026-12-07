//! Routes: a domain a node's Caddy serves, with what it forwards to.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;

use super::{Result, sql, time, ts};
use serde::Serialize;

/// A Route as the Gateway stores it.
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
}

fn row(r: &AnyRow) -> Result<Route> {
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
    })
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

/// Inserts a pending Route. Returns None when the domain is taken.
pub async fn insert(r: &NewRoute, now: DateTime<Utc>) -> Result<Option<i64>> {
    sql("INSERT INTO routes (domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?7) ON CONFLICT (domain) DO NOTHING RETURNING id")?.bind(&r.domain).bind(&r.publication).bind(&r.node).bind(r.instance_id).bind(&r.web_root).bind(&r.upstream).bind(ts(now)).insert_returning_id().await
}

pub async fn get(id: i64) -> Result<Option<Route>> {
    sql("SELECT id, domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at FROM routes WHERE id = ?1")?.bind(id).select_one().await?.as_ref().map(row).transpose()
}

/// Newest first, starting below `before`.
/// Newest first, on one node or for one Instance when given.
pub async fn list(
    node: Option<&str>,
    instance: Option<i64>,
    before: Option<i64>,
    limit: usize,
) -> Result<Vec<Route>> {
    sql("SELECT id, domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at FROM routes
         WHERE (?1 IS NULL OR id < ?1) AND (?3 IS NULL OR node = ?3) AND (?4 IS NULL OR instance_id = ?4)
         ORDER BY id DESC LIMIT ?2")?.bind(before).bind(limit as i64).bind(node).bind(instance).select().await?.iter().map(row).collect()
}

/// The Routes a node's Caddy serves: every Route on the node that is not being removed and
/// did not fail, by domain.
pub async fn served_on(node: &str) -> Result<Vec<Route>> {
    sql("SELECT id, domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at FROM routes WHERE node = ?1 AND status IN ('pending', 'active') ORDER BY domain")?.bind(node).select().await?.iter().map(row).collect()
}

pub async fn set_status(id: i64, status: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE routes SET status = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(status)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn set_instance(id: i64, instance_id: i64, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE routes SET instance_id = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(instance_id)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Records route:update's new domain, publication and web root. Returns false when another Route serves the domain.
pub async fn update(
    id: i64,
    domain: &str,
    publication: &str,
    web_root: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    if domain_taken(domain, Some(id)).await? {
        return Ok(false);
    }
    sql("UPDATE routes SET domain = ?2, publication = ?3, web_root = ?4, updated_at = ?5 WHERE id = ?1")?
        .bind(id)
        .bind(domain)
        .bind(publication)
        .bind(web_root)
        .bind(ts(now))
        .update()
        .await?;
    Ok(true)
}

/// Whether any Route other than `except` serves `domain`.
pub async fn domain_taken(domain: &str, except: Option<i64>) -> Result<bool> {
    Ok(
        sql("SELECT EXISTS (SELECT 1 FROM routes WHERE domain = ?1 AND (?2 IS NULL OR id != ?2))")?
            .bind(domain)
            .bind(except)
            .scalar()
            .await?
            .unwrap_or(false),
    )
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
    /// FrankenPHP's port in the container; none for a Project that serves no web pages.
    pub web_port: Option<u16>,
    /// A production Instance: its site imports the upstream file its release switch writes.
    pub production: bool,
}

/// FrankenPHP's port in every Instance container.
pub const WEB_PORT: u16 = 8080;

/// The Instance an app Route would serve, from the instances table.
pub async fn instance_target(id: i64) -> Result<Option<InstanceTarget>> {
    sql(
        "SELECT i.id, i.project_id, i.node, i.status, i.address, i.domain, p.type, i.kind
         FROM instances i JOIN projects p ON p.id = i.project_id WHERE i.id = ?1",
    )?
    .bind(id)
    .select_one()
    .await?
    .as_ref()
    .map(|r| {
        let status: String = r.try_get(3)?;
        let kind: String = r.try_get(6)?;
        Ok(InstanceTarget {
            id: r.try_get(0)?,
            project_id: r.try_get(1)?,
            node: r.try_get(2)?,
            active: status == crate::db::instances::status::ACTIVE,
            address: r.try_get(4)?,
            domain: r.try_get(5)?,
            web_port: crate::operations::instances::serves_web_kind(&kind).then_some(WEB_PORT),
            production: r.try_get::<String>(7)? == crate::db::instances::kind::PRODUCTION,
        })
    })
    .transpose()
}

/// Every Route that serves the Instance.
pub async fn for_instance(instance_id: i64) -> Result<Vec<Route>> {
    sql("SELECT id, domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at
         FROM routes WHERE instance_id = ?1 ORDER BY id")?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// Whether `node` runs a target of a public Route (either as the Route's node or as the node of its target Instance).
pub async fn node_serves_public_route(node: &str) -> Result<bool> {
    Ok(sql("SELECT 1 FROM routes r
         LEFT JOIN instances i ON i.id = r.instance_id
         WHERE r.publication = 'public' AND r.status NOT IN ('removing', 'failed')
           AND (r.node = ?1 OR i.node = ?1)
         LIMIT 1")?
    .bind(node)
    .scalar::<i64>()
    .await?
    .is_some())
}

pub async fn delete(id: i64) -> Result<()> {
    sql("DELETE FROM routes WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[laravel::test(app = crate::app::testing)]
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
        // A removed node takes its Routes along.
        db::delete_node("n1").await.unwrap();
        assert!(get(a).await.unwrap().is_none());
    }
}
