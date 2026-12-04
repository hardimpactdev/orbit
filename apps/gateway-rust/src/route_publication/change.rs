//! Whole-Node publication snapshots for Route operation planning.

use laravel::db::AnyTransaction;
use serde_json::Value;

use super::{
    caddy::RouteSite,
    catalog::{Config, StoredCatalog},
    contributions::Contributions,
    ensure_available, validate_caddy_snapshot,
};

pub struct NodePublication {
    pub previous_sha256: String,
    pub desired: Value,
}

/// Render the stored and prospective Route sites with the same role, certificate
/// and extension snapshot. The caller fetches contribution facts before taking
/// the admission writer, then acquires the hold once it has an Operation ID.
pub async fn capture(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    config: Config<'_>,
    contributions: Contributions,
    previous_domain: Option<&str>,
    desired_sites: Vec<RouteSite>,
) -> laravel::Result<NodePublication> {
    ensure_available(tx, node_id).await?;
    let catalog =
        StoredCatalog::capture_with_contributions(tx, node_id, config, contributions).await?;
    let stored = catalog.render_stored()?;
    let (_, previous_sha256) = validate_caddy_snapshot(&stored)?;
    let routes = project_change(catalog.routes(), previous_domain, desired_sites);
    let desired = catalog.render(&routes, &catalog.certificates)?;
    validate_caddy_snapshot(&desired)?;

    Ok(NodePublication {
        previous_sha256,
        desired,
    })
}

fn project_change(
    stored: &[RouteSite],
    previous_domain: Option<&str>,
    desired_sites: Vec<RouteSite>,
) -> Vec<RouteSite> {
    stored
        .iter()
        .filter(|site| previous_domain != Some(site.domain.as_str()))
        .cloned()
        .chain(desired_sites)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_all_sites_for_one_route_and_preserves_unrelated_sites() {
        let site = |domain: &str, scope: &str| RouteSite {
            domain: domain.to_owned(),
            scope: scope.to_owned(),
            ..RouteSite::default()
        };
        let stored = [
            site("old.orbit", "route-8"),
            site("old.orbit", "route-8-router"),
            site("other.orbit", "app-instance-3"),
        ];
        let sites = project_change(
            &stored,
            Some("old.orbit"),
            vec![site("new.orbit", "route-8")],
        );
        let domains: Vec<_> = sites.iter().map(|site| site.domain.as_str()).collect();
        assert_eq!(domains, ["other.orbit", "new.orbit"]);
        assert_eq!(stored[0].domain, "old.orbit");
    }
}
