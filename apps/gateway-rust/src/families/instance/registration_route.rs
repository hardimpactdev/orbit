//! Reserve a Route for publication within the parent Instance registration.

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct Placement {
    project: i64,
    node: i64,
    suffix: Option<String>,
}

#[derive(laravel::db::FromRow)]
struct Existing {
    id: i64,
    project_id: i64,
    domain: String,
    provenance: String,
    publication: String,
    web_root: Option<String>,
    targets: i64,
}

/// Reserve a private, explicit Route on the registered Instance's standalone Node.
/// The caller takes the writer reservation, checks access and hostname reservations, and uses
/// the returned Route ID to capture publication in its `instance.register` intent.
/// This function creates neither a Route Operation nor a publication event.
#[allow(
    dead_code,
    reason = "The registration endpoint will call this from its admission transaction"
)]
pub(crate) async fn reserve_for_registration(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    domain: &str,
) -> laravel::Result<Result<i64, Answer>> {
    let domain = domain.trim().to_ascii_lowercase();
    let invalid_domain = |message| {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "route.domain_invalid",
            message,
            json!({}),
        )
    };
    if !crate::route_engine::valid_domain(&domain) {
        return Ok(Err(invalid_domain("The Route domain is invalid.")));
    }
    let Some(placement) = tx
        .query(
            "select i.project_id as project, i.node_id as node, n.tld as suffix
         from instances i join nodes n on n.id=i.node_id
         where i.id=? and i.status='reserved' and n.status='active' and n.platform='linux'
           and n.cluster_id is null and exists (
               select 1 from node_roles where node_id=n.id and role='app-dev' and status='active'
           )",
        )
        .bind(instance)
        .select_one_as::<Placement>()
        .await?
    else {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "route.instance_inactive",
            "The Instance is not reserved on a standalone app-dev Node.",
            json!({}),
        )));
    };
    if !placement
        .suffix
        .is_some_and(|suffix| domain.ends_with(&format!(".{suffix}")))
    {
        return Ok(Err(invalid_domain(
            "The registration domain must be within the Node TLD.",
        )));
    }

    let existing = tx
        .query(
            "select r.id, r.project_id, r.domain, r.provenance, r.publication, r.web_root,
                (select count(*) from route_targets where route_id=r.id) as targets
         from routes r where exists (
             select 1 from route_targets where route_id=r.id and instance_id=?
         ) order by r.id limit 2",
        )
        .bind(instance)
        .select_as::<Existing>()
        .await?;
    if let [route] = existing.as_slice()
        && route.domain == domain
        && route.project_id == placement.project
        && route.targets == 1
        && route.provenance == "explicit"
        && route.publication == "private"
        && route.web_root.is_none()
    {
        return Ok(Ok(route.id));
    }
    if !existing.is_empty() {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "instance.registration_conflict",
            "Retry registration with its reserved Route domain.",
            json!({}),
        )));
    }
    let collision = tx
        .query("select id from routes where domain=?")
        .bind(&domain)
        .scalar::<i64>()
        .await?;
    if collision.is_some() {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "route.domain_conflict",
            "The Route domain is already owned.",
            json!({}),
        )));
    }

    let route = tx.query(
        "insert into routes (project_id,node_id,domain,provenance,publication,status,kind,sites_published,created_at,updated_at)
         values (?, ?, ?, 'explicit', 'private', 'pending', 'app', 0, datetime('now'), datetime('now'))
         returning id",
    ).bind(placement.project).bind(placement.node).bind(domain).insert_returning_id().await?
        .ok_or_else(|| crate::engine::fail("route.reserve_failed"))?;
    tx.query(
        "insert into route_targets (route_id,instance_id,position,created_at,updated_at)
         values (?, ?, 0, datetime('now'), datetime('now'))",
    )
    .bind(route)
    .bind(instance)
    .statement()
    .await?;
    Ok(Ok(route))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_http::gateway_db;

    #[tokio::test]
    async fn uses_the_registration_transaction_and_reuses_the_reserved_route() -> laravel::Result<()>
    {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table instances(id integer, project_id integer, node_id integer, status text)",
                "create table nodes(id integer, tld text, status text, platform text, cluster_id integer)",
                "create table node_roles(node_id integer, role text, status text)",
                "create table routes(id integer primary key, project_id integer, node_id integer, domain text unique,
                    provenance text, publication text, status text, kind text, sites_published integer,
                    web_root text, created_at text, updated_at text)",
                "create table route_targets(route_id integer, instance_id integer, position integer, created_at text, updated_at text)",
                "insert into instances values (4,1,2,'reserved'), (5,1,2,'reserved'), (6,1,2,'active')",
                "insert into nodes values (2,'dev.test','active','linux',null)",
                "insert into node_roles values (2,'app-dev','active')",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let route = reserve_for_registration(&mut tx, 4, "Fixture.dev.test").await?.unwrap();
            assert_eq!(reserve_for_registration(&mut tx, 4, "fixture.dev.test").await?.unwrap(), route);
            for (id, domain, code) in [
                (4, "other.dev.test", "instance.registration_conflict"),
                (5, "fixture.dev.test", "route.domain_conflict"),
                (5, "fixture.other.test", "route.domain_invalid"),
                (6, "fixture.dev.test", "route.instance_inactive"),
            ] {
                let (_, _, actual) = reserve_for_registration(&mut tx, id, domain).await?.unwrap_err();
                assert_eq!(actual, Some(code));
            }
            assert_eq!(tx.query("select status from routes").scalar::<String>().await?.as_deref(), Some("pending"));
            assert_eq!(tx.query("select instance_id from route_targets").scalar::<i64>().await?, Some(4));
            tx.rollback().await?;
            assert_eq!(db.query("select count(*) from routes").scalar::<i64>().await?, Some(0));
            Ok(())
        }).await
    }
}
