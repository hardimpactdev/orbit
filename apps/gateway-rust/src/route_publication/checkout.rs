//! Stored material for a standalone development checkout's Route site.

use laravel::db::AnyTransaction;
use sha2::{Digest, Sha256};

use super::caddy::RouteSite;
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
    production_socket: Option<String>,
}

/// Project a private, standalone app-dev checkout site, including a prospective
/// site reserved by a caller in the same writer transaction.
pub async fn project(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
) -> laravel::Result<Option<RouteSite>> {
    let mut site = checkout(tx, route, instance, true).await?;
    if let Some(site) = &mut site {
        site.websocket = super::catalog_routes::websocket(tx, route).await?;
    }
    Ok(site)
}

// A composed Router pool uses the local checkout as its Unix upstream.
pub(super) enum WorkloadSite {
    Instance,
    RouterPool,
}

pub(super) async fn placed(
    tx: &mut AnyTransaction<'_>,
    route: i64,
    instance: i64,
    site: WorkloadSite,
) -> laravel::Result<Option<RouteSite>> {
    let role = tx
        .query(
            "select role from node_roles where node_id=(select node_id from instances where id=?)
          and role in ('app-dev','app-prod') order by id",
        )
        .bind(instance)
        .select_as::<AppRole>()
        .await?;
    match role.as_slice() {
        [role] if role.role == "app-prod" => production(tx, route, instance).await,
        [role] if role.role == "app-dev" => {
            if matches!(site, WorkloadSite::Instance)
                && let Some(site) = super::container_site::placed(tx, route, instance).await?
            {
                return Ok(Some(site));
            }
            checkout(tx, route, instance, false).await
        }
        _ => Ok(None),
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
            i.vite_port
         from routes r join route_targets t on t.route_id=r.id
         join instances i on i.id=t.instance_id join projects p on p.id=i.project_id
         where r.id=? and i.id=? and r.kind='app' and i.production_home is not null
           and not exists(select 1 from instance_runtimes runtime where runtime.instance_id=i.id)
         limit 1",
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
            production_socket: row.php_socket,
        })?;
        site.production = true;
        site.production_instance_id = Some(row.instance);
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
            i.vite_port, null as production_socket
         from routes r join route_targets t on t.route_id=r.id
         join instances i on i.id=t.instance_id join projects p on p.id=i.project_id
         join nodes n on n.id=i.node_id
         where r.id=? and i.id=? and r.kind='app'
           and (not ? or (r.publication='private' and r.cluster_id is null
               and r.node_id=n.id and n.cluster_id is null))
           and exists (select 1 from node_roles a where a.node_id=n.id and a.role='app-dev')
           and not exists (select 1 from node_roles a where a.node_id=n.id and a.role='app-prod')
           and (not ? or not exists (select 1 from instance_runtimes runtime where runtime.instance_id=i.id))
         limit 1",
        )
        .bind(route)
        .bind(instance)
        .bind(standalone)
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
                    null as production_socket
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
    let php_socket = match (row.php_version, row.production_socket, pool_suffix) {
        (None, _, _) => None,
        (Some(_), Some(socket), suffix) => {
            if !socket.starts_with('/')
                || socket
                    .bytes()
                    .any(|byte| byte.is_ascii_whitespace() || b"\"\\{}#".contains(&byte))
            {
                return Err(invalid("caddy.input_invalid"));
            }
            Some(match suffix {
                None => socket,
                Some(suffix) => {
                    let stem = socket
                        .strip_suffix(".sock")
                        .ok_or_else(|| invalid("caddy.input_invalid"))?;
                    format!("{stem}.{suffix}.sock")
                }
            })
        }
        (Some(_), None, suffix) => {
            let suffix = suffix.map_or_else(String::new, |suffix| format!("-{suffix}"));
            Some(format!("/run/php/orbit-{scope}{suffix}.sock"))
        }
    };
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
mod tests;
