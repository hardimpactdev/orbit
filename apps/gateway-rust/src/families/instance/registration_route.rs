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

/// Captured files and leaf authority for the Route published within the registration.
#[allow(
    dead_code,
    reason = "The public registration transaction will record this publication"
)]
pub(super) struct Publication {
    pub(super) route: i64,
    pub(super) before: serde_json::Value,
    pub(super) after: serde_json::Value,
    pub(super) leaf: crate::route_publication::certificates::RouteLeaf,
}

#[allow(
    dead_code,
    reason = "The public registration transaction will supply the Node site catalog"
)]
pub(super) struct PublicationTarget<'a> {
    pub(super) listener: &'a crate::route_publication::CaddyNode<'a>,
    pub(super) certificate_node: &'a crate::route_publication::certificates::CertificateNode<'a>,
    pub(super) root: &'a crate::route_publication::certificates::PublicRoot,
    pub(super) current_catalog: &'a crate::route_publication::caddy::Catalog<'a>,
    pub(super) planned_catalog: &'a crate::route_publication::caddy::Catalog<'a>,
    pub(super) domain: &'a str,
}

/// Freeze publication in the Instance's admission transaction under its existing writer.
/// The caller provides the current Node catalog and the reserved Route's projected site.
/// The parent Operation holds the publication Node after its own Operation row exists.
#[allow(
    dead_code,
    reason = "The public registration transaction will record this publication"
)]
pub(super) async fn capture_publication(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    target: PublicationTarget<'_>,
) -> laravel::Result<Result<Publication, Answer>> {
    use crate::route_publication::{caddy, certificates};

    let node = target.certificate_node;
    let scope = format!("app-instance-{instance}");
    let domain = target.domain.trim().to_ascii_lowercase();
    let mut sites = target
        .planned_catalog
        .routes
        .iter()
        .filter(|site| site.domain == domain && site.node_id == node.id);
    let Some(site) = sites.next() else {
        return Err(crate::engine::fail("certificate.scope_invalid"));
    };
    if sites.next().is_some() || site.public_listener || site.leaf_scope() != Some(scope.as_str()) {
        return Err(crate::engine::fail("certificate.scope_invalid"));
    }
    let before =
        caddy::capture_catalog(tx, node.id, target.listener, target.current_catalog, None).await?;
    let route = match reserve_for_registration(tx, instance, &site.domain).await? {
        Ok(route) => route,
        Err(answer) => return Ok(Err(answer)),
    };
    let placement = tx
        .query("select node_id from instances where id=?")
        .bind(instance)
        .scalar::<i64>()
        .await?;
    if placement != Some(node.id) {
        return Err(crate::engine::fail("certificate.scope_invalid"));
    }

    let leaf = certificates::route_leaf(node, &scope, &site.domain, target.root)?;
    let after =
        caddy::capture_catalog(tx, node.id, target.listener, target.planned_catalog, None).await?;
    Ok(Ok(Publication {
        route,
        before,
        after,
        leaf,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::activity_http::gateway_db;

    #[tokio::test]
    async fn uses_the_registration_transaction_and_reuses_the_reserved_route() -> laravel::Result<()>
    {
        use crate::route_publication::{CaddyNode, caddy, certificates};

        let home = tempfile::tempdir()?;
        std::fs::create_dir(home.path().join("ca"))?;
        std::fs::write(
            home.path().join("ca/root.pem"),
            include_bytes!("../../../tests/fixtures/publication-root.pem"),
        )?;
        let root = certificates::PublicRoot::load(home.path()).await?;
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
                "create table route_publication_holds(node_id integer,operation_id integer)",
                "create table route_withdrawal_holds(node_id integer,operation_id integer)",
                "create table settings(key text,value text,scope_type text,scope_id integer)",
                "insert into instances values (4,1,2,'reserved'), (5,1,2,'reserved'), (6,1,2,'active')",
                "insert into nodes values (2,'dev.test','active','linux',null)",
                "insert into node_roles values (2,'app-dev','active')",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let node = certificates::CertificateNode {
                id: 2, platform: "linux", user: "orbit",
                agent_sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            };
            let listener = CaddyNode {
                wireguard: Some("10.80.0.2".parse().unwrap()),
                lan: None, bridge: None, vpn_subnet: "10.80.0.0/24", ingress: false, expects_caddy: true,
            };
            let sites = [caddy::RouteSite {
                node_id: 2, scope: "app-instance-4".to_owned(), domain: "fixture.dev.test".to_owned(),
                checkout_path: "/home/orbit/site".to_owned(), document_root: "/home/orbit/site/public".to_owned(),
                ..caddy::RouteSite::default()
            }];
            let current = caddy::Catalog::default();
            let planned = caddy::Catalog { routes: &sites, ..caddy::Catalog::default() };
            let captured = capture_publication(&mut tx, 4, PublicationTarget {
                listener: &listener, certificate_node: &node, root: &root,
                current_catalog: &current, planned_catalog: &planned, domain: "Fixture.dev.test",
            }).await?.unwrap();
            let route = captured.route;
            assert_eq!(captured.leaf.domain, "fixture.dev.test");
            assert_eq!(captured.leaf.placement.scope, "app-instance-4");
            assert_eq!(captured.leaf.root_hash, root.sha256());
            assert!(!captured.before.to_string().contains("fixture.dev.test"));
            assert!(captured.after["content"].as_str().unwrap().contains("fixture.dev.test"));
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
