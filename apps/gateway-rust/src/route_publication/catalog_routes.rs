//! Stored Route catalog on the same connection as the admission writer.

use laravel::db::AnyTransaction;

use super::{caddy::RouteSite, checkout, discover_route_ids};
use crate::route_engine::invalid;

#[derive(laravel::db::FromRow)]
struct CheckoutTarget {
    instance_id: i64,
    status: String,
}

/// Qualify every stored Route before a whole-Node publication. A Node with a Route
/// that the Rust projectors cannot resolve must retain its last published build.
pub(super) async fn capture(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
) -> laravel::Result<Vec<RouteSite>> {
    Ok(capture_tagged(tx, node_id)
        .await?
        .into_iter()
        .map(|(_, site)| site)
        .collect())
}

/// Keep the stored Route ID for withdrawal. Domains and scopes can be shared
/// during a replacement, so neither identifies the Route being removed.
pub(crate) async fn capture_tagged(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
) -> laravel::Result<Vec<(i64, RouteSite)>> {
    let mut sites = Vec::new();
    for route in discover_route_ids(tx, Some(node_id)).await? {
        let kind = tx
            .query("select kind from routes where id=?")
            .bind(route)
            .scalar::<String>()
            .await?;
        match kind.as_deref() {
            Some("analytics_tracking") => {
                sites.extend(
                    super::catalog_tracking::capture(tx, route, node_id)
                        .await?
                        .into_iter()
                        .map(|site| (route, site)),
                );
                continue;
            }
            Some("custom_proxy") => {
                sites.extend(
                    super::catalog_proxy::capture(tx, route, node_id)
                        .await?
                        .into_iter()
                        .map(|site| (route, site)),
                );
                continue;
            }
            _ => {}
        }
        let standalone = tx
            .query(
                "select id from routes where id=? and kind='app' and publication='private'
                 and status='active' and sites_published=1 and node_id=?
                 and cluster_id is null and transition_node_id is null
                 and transition_cluster_id is null and replaces_route_id is null
                 and replaced_by_route_id is null",
            )
            .bind(route)
            .bind(node_id)
            .scalar::<i64>()
            .await?;
        if standalone.is_none() {
            sites.extend(
                super::catalog_app::capture(tx, route, node_id)
                    .await?
                    .into_iter()
                    .map(|site| (route, site)),
            );
            continue;
        }
        let targets = tx.query(
            "select t.instance_id,i.status from route_targets t join instances i on i.id=t.instance_id
             where t.route_id=? order by t.position,t.id",
        ).bind(route).select_as::<CheckoutTarget>().await?;
        let [target] = targets.as_slice() else {
            return Err(invalid("caddy.route_catalog_unavailable"));
        };
        if !matches!(target.status.as_str(), "active" | "source_resolved") {
            return Err(invalid("caddy.route_catalog_unavailable"));
        }
        let site = checkout::placed(tx, route, target.instance_id)
            .await?
            .ok_or_else(|| invalid("caddy.route_catalog_unavailable"))?;
        sites.push((route, site));
    }
    Ok(sites)
}
