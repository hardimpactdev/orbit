//! Routes: a domain a node's Caddy serves, with what it forwards to.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;

use super::{Result, sql, time, ts};
use crate::realtime::{self, Record};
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

/// A running route.update reserves the domain it moves its Route away from until it ends, so its rollback can always
/// take the domain back. True when such an update of a Route other than parameter `$except` (NULL: any Route) reserves
/// domain `?1`. A macro, so each query stays one static string.
macro_rules! reserved_by_update {
    ($except:literal) => {
        concat!(
            "EXISTS (SELECT 1 FROM operations WHERE status = 'running' AND kind = 'route.update'
             AND json_extract(params, '$.previous.domain') = ?1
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
    let id = sql(concat!(
        "INSERT INTO routes (domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7, ?7 WHERE NOT ",
        reserved_by_update!("8"),
        " ON CONFLICT (domain) DO NOTHING RETURNING id"
    ))?.bind(&r.domain).bind(&r.publication).bind(&r.node).bind(r.instance_id).bind(&r.web_root).bind(&r.upstream).bind(ts(now)).bind(None::<i64>).insert_returning_id().await?;
    if let Some(id) = id {
        realtime::created(Record::Route(id)).await?;
    }
    Ok(id)
}

pub async fn get(id: i64) -> Result<Option<Route>> {
    sql("SELECT id, domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at FROM routes WHERE id = ?1")?.bind(id).select_one().await?.as_ref().map(row).transpose()
}

pub async fn by_domain(domain: &str) -> Result<Option<Route>> {
    sql("SELECT id, domain, publication, node, instance_id, web_root, upstream, status, created_at, updated_at FROM routes WHERE domain = ?1")?.bind(domain).select_one().await?.as_ref().map(row).transpose()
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
    realtime::updated(Record::Route(id)).await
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
    realtime::updated(Record::Route(id)).await?;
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
    /// FrankenPHP's port in the container; none for a Project that serves no web pages.
    pub web_port: Option<u16>,
    /// The container's dev-server port (`5173`) when a development Instance runs a `vp-dev` or
    /// `vite` preset Process, so Caddy routes `/__orbit/vite/*` to it.
    pub vite_port: Option<u16>,
    /// A production Instance: its site imports the upstream file its release switch writes.
    pub production: bool,
}

/// FrankenPHP's port in every Instance container.
pub const WEB_PORT: u16 = 8080;

/// The Instance an app Route would serve, from the instances table.
pub async fn instance_target(id: i64) -> Result<Option<InstanceTarget>> {
    let row = sql(
        "SELECT i.id, i.project_id, i.node, i.status, i.address, i.domain, p.type, i.kind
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
    let web_port = crate::operations::instances::serves_web_kind(&kind).then_some(WEB_PORT);
    let vite_port = if !production && web_port.is_some() {
        crate::db::processes::dev_server_port(id).await?
    } else {
        None
    };
    Ok(Some(InstanceTarget {
        id: r.try_get(0)?,
        project_id: r.try_get(1)?,
        node: r.try_get(2)?,
        active: status == crate::db::instances::status::ACTIVE,
        address: r.try_get(4)?,
        domain: r.try_get(5)?,
        web_port,
        vite_port,
        production,
    }))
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

/// Records the dev-server upstream Caddy now serves for Route `id` (`None` when it serves none).
pub async fn set_published_vite(id: i64, vite: Option<&str>) -> Result<()> {
    sql("UPDATE routes SET published_vite = ?2, published_vite_known = 1 WHERE id = ?1")?
        .bind(id)
        .bind(vite)
        .update()
        .await?;
    Ok(())
}

/// The dev-server upstream Caddy last published for one Route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishedVite {
    /// No converge recorded it yet (a Route published before Orbit recorded it).
    Unknown,
    /// The upstream Caddy serves, `None` when it serves none.
    Known(Option<String>),
}

/// The dev-server upstream Caddy last published for each active app Route of Instance `instance_id`.
pub async fn published_vites(instance_id: i64) -> Result<Vec<PublishedVite>> {
    sql("SELECT published_vite, published_vite_known FROM routes
         WHERE instance_id = ?1 AND status = 'active' AND upstream IS NULL ORDER BY id")?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(if r.try_get::<i64>(1)? == 0 {
            PublishedVite::Unknown
        } else {
            PublishedVite::Known(r.try_get(0)?)
        })
    })
    .collect()
}

/// Whether Caddy publishes a site with a wake handler for Instance `instance_id`: an active app Route serves it.
pub async fn publishes_wake(instance_id: i64) -> Result<bool> {
    let rows = sql("SELECT 1 FROM routes
         WHERE instance_id = ?1 AND status = 'active' AND upstream IS NULL LIMIT 1")?
    .bind(instance_id)
    .select()
    .await?;
    Ok(!rows.is_empty())
}

pub async fn delete(id: i64) -> Result<()> {
    // One transaction, so a failed delete drops its queued event.
    laravel::db::transaction(async |_| {
        realtime::deleted(Record::Route(id)).await?;
        sql("DELETE FROM routes WHERE id = ?1")?
            .bind(id)
            .update()
            .await?;
        Ok(())
    })
    .await
}

/// Whether a running Operation already holds Route publication on `node`:
/// any Route-family Operation on `node`, `instance.clone` on `node`, `instance.create` on `node`
/// that reserved a Route, `instance.destroy` on `node` with a pending/active/removing Route, or
/// `instance.transfer` whose source or destination is `node`.
///
/// `instance.deploy`, `process.destroy` and Process start and stop never hold the node for their
/// whole run: they converge Caddy through `api::routes::converge_held_step`, which holds the node
/// only while that converge runs.
pub async fn has_running_publication(node: &str) -> Result<bool> {
    has_running_publication_except(node, None).await
}

/// Same as [`has_running_publication`], ignoring Operation `except` when given (so a running
/// Operation that converges Caddy does not block itself).
pub async fn has_running_publication_except(
    node: &str,
    except: Option<uuid::Uuid>,
) -> Result<bool> {
    let except = except.map(|id| id.to_string());
    Ok(sql(
        "SELECT 1 FROM operations
         WHERE status = 'running'
           AND (?2 IS NULL OR id != ?2)
           AND (
             (kind IN ('route.create', 'route.destroy', 'route.target_set', 'route.caddy_converge', 'route.update', 'instance.clone')
              AND node = ?1)
             OR (kind = 'instance.create' AND node = ?1
                 AND EXISTS (SELECT 1 FROM routes r WHERE r.instance_id = json_extract(operations.params, '$.instance_id')))
             OR (kind = 'instance.destroy' AND node = ?1
                 AND EXISTS (SELECT 1 FROM routes r WHERE r.instance_id = json_extract(operations.params, '$.instance_id')
                             AND r.status IN ('pending', 'active', 'removing')))
             OR (kind = 'instance.transfer'
                 AND (node = ?1 OR json_extract(operations.params, '$.destination') = ?1))
           )
         LIMIT 1",
    )?
    .bind(node)
    .bind(except)
    .scalar::<i64>()
    .await?
    .is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    #[laravel::test(app = crate::app::testing)]
    async fn a_running_update_reserves_its_previous_domain() {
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
        let a = insert(&new("new.orbit"), now).await.unwrap().unwrap();
        let op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: "route.update".into(),
            input: serde_json::json!({"route_id": a, "domain": "new.orbit",
                "previous": {"domain": "old.orbit", "publication": "private"}}),
            status: db::Status::Running,
            result: None,
            error: None,
            created_at: now,
            finished_at: None,
        };
        db::insert_operation(&op).await.unwrap();
        // No other Route takes the old domain while the update may still roll back to it.
        assert!(insert(&new("old.orbit"), now).await.unwrap().is_none());
        assert!(domain_taken("old.orbit", None).await.unwrap());
        // The updating Route itself takes it back.
        assert!(!domain_taken("old.orbit", Some(a)).await.unwrap());
        assert!(update(a, "old.orbit", "private", None, now).await.unwrap());
        assert!(update(a, "new.orbit", "private", None, now).await.unwrap());
        // Once the update ends, the domain is free.
        sql("UPDATE operations SET status = 'succeeded'")
            .unwrap()
            .update()
            .await
            .unwrap();
        assert!(!domain_taken("old.orbit", None).await.unwrap());
        assert!(insert(&new("old.orbit"), now).await.unwrap().is_some());
    }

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

    #[laravel::test(app = crate::app::testing)]
    async fn has_running_publication_matches_route_and_caddy_instance_operations() {
        let now = Utc::now();
        db::insert_node("n1", "h1", &[], now).await.unwrap();
        db::insert_node("n2", "h2", &[], now).await.unwrap();
        assert!(!has_running_publication("n1").await.unwrap());

        async fn record_running(node: &str, kind: &str, input: serde_json::Value) -> uuid::Uuid {
            crate::operations::record(node, kind, input)
                .await
                .unwrap()
                .id
        }
        async fn finish(id: uuid::Uuid) {
            let mut op = db::get_operation(id).await.unwrap().unwrap();
            op.status = db::Status::Succeeded;
            op.finished_at = Some(Utc::now());
            db::finish_operation(&op).await.unwrap();
        }

        // Route-family ops and instance.clone hold their node.
        for kind in [
            "route.create",
            "route.destroy",
            "route.target_set",
            "route.caddy_converge",
            "route.update",
            "instance.clone",
        ] {
            let id = record_running("n1", kind, serde_json::json!({})).await;
            assert!(has_running_publication("n1").await.unwrap(), "{kind}");
            assert!(!has_running_publication("n2").await.unwrap(), "{kind}");
            finish(id).await;
            assert!(!has_running_publication("n1").await.unwrap(), "{kind}");
        }

        // instance.transfer holds both source (node) and destination (params.destination).
        let transfer = record_running(
            "n1",
            "instance.transfer",
            serde_json::json!({"instance_id": 1, "source": "n1", "destination": "n2"}),
        )
        .await;
        assert!(has_running_publication("n1").await.unwrap());
        assert!(has_running_publication("n2").await.unwrap());
        finish(transfer).await;
        assert!(!has_running_publication("n1").await.unwrap());
        assert!(!has_running_publication("n2").await.unwrap());

        // instance.create holds only when the Instance has a Route.
        let create_no_route = record_running(
            "n1",
            "instance.create",
            serde_json::json!({"instance_id": 10}),
        )
        .await;
        assert!(!has_running_publication("n1").await.unwrap());
        let route_id = insert(
            &NewRoute {
                domain: "a.orbit".into(),
                publication: "private".into(),
                node: "n1".into(),
                instance_id: Some(10),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(has_running_publication("n1").await.unwrap());
        finish(create_no_route).await;

        // instance.destroy holds for pending/active/removing Routes, not for failed Routes.
        let destroy_op = record_running(
            "n1",
            "instance.destroy",
            serde_json::json!({"instance_id": 10}),
        )
        .await;
        assert!(has_running_publication("n1").await.unwrap());
        set_status(route_id, "active", now).await.unwrap();
        assert!(has_running_publication("n1").await.unwrap());
        set_status(route_id, "removing", now).await.unwrap();
        assert!(has_running_publication("n1").await.unwrap());
        set_status(route_id, "failed", now).await.unwrap();
        assert!(!has_running_publication("n1").await.unwrap());
        finish(destroy_op).await;

        // instance.deploy and process.destroy never hold the node for their run, even with an
        // active Route: they hold it only while their own converge runs.
        set_status(route_id, "active", now).await.unwrap();
        for kind in ["instance.deploy", "process.destroy"] {
            let op_id = record_running("n1", kind, serde_json::json!({"instance_id": 10})).await;
            assert!(!has_running_publication("n1").await.unwrap(), "{kind}");
            finish(op_id).await;
        }
    }
}
