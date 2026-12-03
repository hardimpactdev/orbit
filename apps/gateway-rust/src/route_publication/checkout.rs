//! Stored material for a standalone development checkout's Route site.

use laravel::db::AnyTransaction;
use sha2::{Digest, Sha256};

use super::caddy::{RouteSite, WebSocketAttachment};
use crate::route_engine::{invalid, valid_domain};

#[derive(laravel::db::FromRow)]
struct Checkout {
    route: i64,
    instance: i64,
    node: i64,
    domain: String,
    path: String,
    root: Option<String>,
    web_root: Option<String>,
    php_version: Option<String>,
    release_layout: bool,
    vite_port: Option<i64>,
    websocket_key: Option<String>,
    websocket_id: Option<String>,
}

/// Project a private, standalone app-dev checkout site, including a prospective
/// site reserved by a caller in the same writer transaction.
pub async fn project(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
) -> laravel::Result<Option<RouteSite>> {
    checkout(tx, route, instance, true).await
}

pub(super) async fn placed(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
) -> laravel::Result<Option<RouteSite>> {
    let role = tx
        .query(
            "select role from node_roles where node_id=(select node_id from instances where id=?)
          and role in ('app-dev','app-prod') order by id",
        )
        .bind(instance)
        .select_as::<AppRole>()
        .await?;
    let [role] = role.as_slice() else {
        return Ok(None);
    };
    let development = role.role == "app-dev";
    if let Some(site) = super::catalog_container::capture(tx, route, instance, development).await? {
        return Ok(Some(site));
    }
    if development {
        checkout(tx, route, instance, false).await
    } else {
        production(tx, route, instance).await
    }
}

#[derive(laravel::db::FromRow)]
struct AppRole {
    role: String,
}

#[derive(laravel::db::FromRow)]
struct ProductionCheckout {
    route: i64,
    instance: i64,
    node: i64,
    domain: String,
    path: String,
    root: Option<String>,
    web_root: Option<String>,
    php_version: Option<String>,
    php_socket: Option<String>,
    has_unselected_clone: bool,
    vite_port: Option<i64>,
    websocket_key: Option<String>,
    websocket_id: Option<String>,
}

async fn production(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
) -> laravel::Result<Option<RouteSite>> {
    let row = tx.query(
        "select r.id as route,i.id as instance,i.node_id as node,r.domain,
            i.production_home||'/current' as path,coalesce(i.root,p.root) as root,r.web_root,
            i.selected_php_version as php_version,i.production_php_socket as php_socket,
            i.clone_candidate_id is not null and i.production_release is null as has_unselected_clone,
            i.vite_port,app.key as websocket_key,app.app_id as websocket_id
         from routes r join route_targets t on t.route_id=r.id
         join instances i on i.id=t.instance_id join projects p on p.id=i.project_id
         left join websocket_app_targets wa on wa.route_id=r.id left join websocket_apps app on app.id=wa.websocket_app_id
         where r.id=? and i.id=? and r.kind='app' and i.production_home is not null
           and not exists(select 1 from instance_runtimes runtime where runtime.instance_id=i.id)
         order by wa.id limit 1",
    ).bind(route).bind(instance).select_one_as::<ProductionCheckout>().await?;
    row.map(|row| {
        if row.has_unselected_clone {
            return Err(invalid("caddy.route_catalog_unavailable"));
        }
        let mut site = material(Checkout {
            route: row.route,
            instance: row.instance,
            node: row.node,
            domain: row.domain,
            path: row.path,
            root: row.root,
            web_root: row.web_root,
            php_version: row.php_version,
            release_layout: false,
            vite_port: row.vite_port,
            websocket_key: row.websocket_key,
            websocket_id: row.websocket_id,
        })?;
        site.production = true;
        site.production_instance_id = Some(row.instance);
        if let Some(socket) = row.php_socket.filter(|_| site.php_socket.is_some()) {
            if !socket.starts_with('/')
                || socket
                    .bytes()
                    .any(|byte| byte.is_ascii_whitespace() || b"\"\\{}#".contains(&byte))
            {
                return Err(invalid("caddy.input_invalid"));
            }
            site.php_socket = Some(socket);
        }
        Ok(site)
    })
    .transpose()
}

async fn checkout(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
    standalone: bool,
) -> laravel::Result<Option<RouteSite>> {
    let row = tx
        .query(
            "select r.id as route, i.id as instance, i.node_id as node, r.domain,
            i.checkout_path as path, coalesce(i.root,p.root) as root, r.web_root,
            i.selected_php_version as php_version, i.development_release_layout as release_layout,
            i.vite_port, app.key as websocket_key, app.app_id as websocket_id
         from routes r join route_targets t on t.route_id=r.id
         join instances i on i.id=t.instance_id join projects p on p.id=i.project_id
         join nodes n on n.id=i.node_id
         left join websocket_app_targets wa on wa.route_id=r.id
         left join websocket_apps app on app.id=wa.websocket_app_id
         where r.id=? and i.id=? and r.kind='app'
           and (not ? or (r.publication='private' and r.cluster_id is null
               and r.node_id=n.id and n.cluster_id is null))
           and exists (select 1 from node_roles a where a.node_id=n.id and a.role='app-dev')
           and not exists (select 1 from node_roles a where a.node_id=n.id and a.role='app-prod')
           and not exists (select 1 from instance_runtimes runtime where runtime.instance_id=i.id)
         order by wa.id limit 1",
        )
        .bind(route)
        .bind(instance)
        .bind(standalone)
        .select_one_as::<Checkout>()
        .await?;
    row.map(material).transpose()
}

/// Project the site for an ordinary private checkout before its Route is reserved.
pub async fn prospective(
    tx: &mut AnyTransaction<'_>,
    instance: i64,
    domain: &str,
) -> laravel::Result<Option<RouteSite>> {
    let row = tx
        .query(
            "select 0 as route, i.id as instance, i.node_id as node, ? as domain,
                    i.checkout_path as path, coalesce(i.root,p.root) as root,
                    null as web_root, i.selected_php_version as php_version,
                    i.development_release_layout as release_layout, i.vite_port,
                    null as websocket_key, null as websocket_id
             from instances i join projects p on p.id=i.project_id
             join nodes n on n.id=i.node_id
             where i.id=? and n.cluster_id is null
               and exists (select 1 from node_roles a where a.node_id=n.id and a.role='app-dev')
               and not exists (select 1 from node_roles a where a.node_id=n.id and a.role='app-prod')
               and not exists (select 1 from instance_runtimes runtime where runtime.instance_id=i.id)",
        )
        .bind(domain)
        .bind(instance)
        .select_one_as::<Checkout>()
        .await?;
    row.map(material).transpose()
}

fn material(row: Checkout) -> laravel::Result<RouteSite> {
    if !valid_domain(&row.domain)
        || !row.path.starts_with('/')
        || row
            .path
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || b"\"\\{}#".contains(&byte))
        || row
            .web_root
            .as_ref()
            .or(row.root.as_ref())
            .is_some_and(|root| {
                root.starts_with('/')
                    || root
                        .bytes()
                        .any(|byte| byte.is_ascii_whitespace() || b"\"\\{}#".contains(&byte))
                    || root.split('/').any(|part| part == "..")
            })
    {
        return Err(invalid("caddy.input_invalid"));
    }
    let scope = format!("app-instance-{}", row.instance);
    let served_root = row
        .web_root
        .as_deref()
        .or(row.root.as_deref())
        .unwrap_or_default();
    let pool_suffix = (row.web_root.is_some()
        && application_directory(served_root)
            != application_directory(row.root.as_deref().unwrap_or_default()))
    .then(|| {
        hex::encode(Sha256::digest(
            application_directory(served_root).as_bytes(),
        ))[..8]
            .to_owned()
    });
    let php_socket = row.php_version.map(|_| {
        let suffix = pool_suffix.map_or_else(String::new, |suffix| format!("-{suffix}"));
        format!("/run/php/orbit-{scope}{suffix}.sock")
    });
    let websocket = row
        .websocket_key
        .zip(row.websocket_id)
        .map(|(key, app_id)| WebSocketAttachment { key, app_id });
    Ok(RouteSite {
        node_id: row.node,
        scope,
        domain: row.domain,
        checkout_path: if row.release_layout {
            format!("{}/current", row.path)
        } else {
            row.path
        },
        document_root: served_root.to_owned(),
        certificate_scope: row.web_root.map(|_| format!("route-{}", row.route)),
        php_socket,
        vite_port: row
            .vite_port
            .map(u16::try_from)
            .transpose()
            .map_err(|_| invalid("caddy.input_invalid"))?,
        websocket,
        ..RouteSite::default()
    })
}

fn application_directory(root: &str) -> &str {
    match root {
        "public" | "." => "",
        _ => root.strip_suffix("/public").unwrap_or(root),
    }
}

#[cfg(test)]
mod tests {
    use crate::route_publication::{
        CaddyNode,
        caddy::{Catalog, render_catalog},
        certificates::CertificateMarkers,
    };

    #[tokio::test]
    async fn stored_secondary_checkout_uses_shared_caddy_renderer() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            for sql in [
                "create table routes (id integer primary key,node_id integer,domain text,kind text,publication text,cluster_id integer,web_root text, status text, sites_published integer, transition_node_id integer, transition_cluster_id integer, replaces_route_id integer, replaced_by_route_id integer, replacement_step text)",
                "create table route_targets (route_id integer,instance_id integer,position integer,id integer)",
                "create table projects (id integer,root text)",
                "create table instances (id integer,node_id integer,project_id integer,checkout_path text,root text,selected_php_version text,development_release_layout integer,vite_port integer,status text,clone_candidate_id integer,clone_completed_at text,ssr_port integer)",
                "create table nodes (id integer,cluster_id integer,status text,lan_ip text,wireguard_ip text)",
                "create table node_roles (node_id integer,role text,id integer,status text,cluster_id integer,failed_step text,error_code text)",
                "create table instance_runtimes (instance_id integer, clone_source_instance_id integer,bridge_address text,t3_port integer)",
                "create table websocket_app_targets (id integer,route_id integer,websocket_app_id integer)",
                "create table websocket_apps (id integer,key text,app_id text)",
                "create table settings (key text,scope_type text,scope_id integer,value text)",
                "create table instance_removal_members (route_id integer,node_id integer,row_deleted_at text,abandoned_at text)",
                "create table instance_transfers (source_route_id integer,destination_route_id integer,cutover_at text)",
                "insert into routes values (6,2,'secondary.test','app','private',null,'docs/public','active',1,null,null,null,null,null)",
                "insert into route_targets values (6,4,0,1)",
                "insert into projects values (1,'public')",
                "insert into instances values (4,2,1,'/srv/checkout',null,'8.5',1,null,'active',null,null,null)",
                "create table clusters (id integer,state text)",
                "insert into clusters values (1,'active')",
                "insert into nodes values (2,null,'active','192.0.2.2','10.44.0.2'), (9,1,'active','192.0.2.9','10.44.0.9')",
                "insert into node_roles values (2,'app-dev',1,'active',null,null,null)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut tx = db.begin().await?;
            let sites = crate::route_publication::catalog_routes::capture(&mut tx, 2).await?;
            let [site] = sites.as_slice() else { panic!("expected one checkout site") };
            let prospective = super::prospective(&mut tx, 4, "new.test")
                .await?
                .expect("prospective checkout site");
            assert_eq!(prospective.domain, "new.test");
            assert_eq!(prospective.document_root, "public");
            assert!(prospective.certificate_scope.is_none());
            let socket = site.php_socket.as_ref().unwrap().clone();
            assert!(socket.starts_with("/run/php/orbit-app-instance-4-"));
            let catalog = Catalog {
                routes: &sites,
                gateway: None,
                metrics: &[],
                service_metrics: None,
                websocket: None,
                analytics: false,
                activation: None,
                contributions: &[],
            };
            let node = CaddyNode {
                wireguard: Some("10.45.0.2".parse().unwrap()),
                lan: None,
                bridge: None,
                vpn_subnet: "10.45.0.0/24",
                ingress: false,
                expects_caddy: true,
            };
            let certificates = CertificateMarkers::capture(&mut tx, 2).await?;
            let caddy = render_catalog(&node, &catalog, &certificates)?;
            let bytes = caddy["content"].as_str().unwrap();
            assert!(bytes.contains("/etc/caddy/orbit-certificates/route-6/current/cert.pem"));
            assert!(bytes.contains("root * /srv/checkout/current/docs/public"));
            assert!(bytes.contains(&format!("php_fastcgi unix/{socket}")));
            assert!(bytes.contains("resolve_root_symlink"));
            tx.query("update routes set node_id=null,cluster_id=1 where id=6")
                .statement().await?;
            tx.query("insert into node_roles values (9,'router',2,'active',1,null,null)")
                .statement().await?;
            let router = crate::route_publication::catalog_routes::capture(&mut tx, 9).await?;
            assert_eq!(router.len(), 1);
            assert_eq!(router[0].scope, "route-6-router");
            assert_eq!(router[0].upstreams, ["192.0.2.2"]);

            for sql in [
                "alter table instances add column production_home text",
                "alter table instances add column production_php_socket text",
                "alter table instances add column production_release text",
                "update instances set production_home='/srv/production/app',production_php_socket='/run/php/production.sock' where id=4",
                "update node_roles set role='app-prod' where node_id=2",
            ] {
                tx.query(sql).statement().await?;
            }
            let prod = crate::route_publication::catalog_routes::capture(&mut tx, 2).await?;
            assert_eq!(prod[0].production_instance_id, Some(4));
            assert_eq!(prod[0].checkout_path, "/srv/production/app/current");
            assert_eq!(prod[0].php_socket.as_deref(), Some("/run/php/production.sock"));
            for sql in [
                "create table operations (id integer,kind text,target_type text,target_id integer,status text,result text)",
                "create table processes (id integer,owner_type text,owner_id integer,status text,runtime_config text)",
                "update node_roles set role='app-dev' where node_id=2",
                "insert into instance_runtimes values (4,null,'10.150.1.5',3773)",
                "update instances set vite_port=5174 where id=4",
                "insert into processes values (1,'instance',4,'active',json_object('preset','vp-dev'))",
            ] {
                tx.query(sql).statement().await?;
            }
            let container = crate::route_publication::catalog_routes::capture(&mut tx, 2).await?;
            assert_eq!(container[0].local_http_upstream.as_deref(), Some("10.150.1.5:8080"));
            assert_eq!(container[0].vite_upstream.as_deref(), Some("10.150.1.5:5174"));
            assert_eq!(container[0].asleep_marker.as_deref(), Some("/data/caddy/orbit/hibernation/app-instance-4.asleep"));
            tx.query("update routes set transition_node_id=9 where id=6").statement().await?;
            assert!(crate::route_publication::catalog_routes::capture(&mut tx, 2).await.is_err());
            Ok(())
        })
        .await
    }
}
