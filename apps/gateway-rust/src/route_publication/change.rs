//! Whole-Node publication snapshots for Route operation planning on the worker.

use laravel::db::AnyTransaction;
use serde_json::Value;

use super::{
    caddy::RouteSite,
    catalog::{Config, StoredCatalog},
    ensure_available, validate_caddy_snapshot,
};

pub struct NodePublication {
    pub previous_sha256: String,
    pub desired: Value,
}

/// Render the stored and prospective Route sites with the same role, certificate
/// and extension snapshot. The caller holds the admission writer and acquires
/// the publication hold once it has an Operation ID.
pub async fn capture(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    config: Config<'_>,
    apply: impl FnOnce(&[RouteSite]) -> laravel::Result<Vec<RouteSite>>,
) -> laravel::Result<NodePublication> {
    ensure_available(tx, node_id).await?;
    let catalog = StoredCatalog::capture(tx, node_id, config).await?;
    let stored = catalog.render_stored()?;
    let (_, previous_sha256) = validate_caddy_snapshot(&stored)?;
    let routes = apply(catalog.routes())?;
    let desired = catalog.render(&routes, &catalog.certificates)?;
    validate_caddy_snapshot(&desired)?;

    Ok(NodePublication {
        previous_sha256,
        desired,
    })
}
