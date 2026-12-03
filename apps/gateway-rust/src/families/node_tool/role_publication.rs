//! Prepare role certificate and Caddy snapshots without moving signing keys.
use std::path::Path;

use laravel::db::AnyTransaction;
use serde::Serialize;
use serde_json::Value;

use crate::route_publication::{
    catalog::{Config, StoredCatalog},
    certificates::{RoleCertificatePlan, capture_role_plan},
    contributions::Contributions,
};

pub(super) struct RoleChange<'a> {
    pub(super) node_id: i64,
    pub(super) role: &'a str,
    pub(super) removing: bool,
}

impl RoleChange<'_> {
    /// Capture after the caller has claimed the desired role state in its writer transaction.
    pub(super) async fn certificates(
        &self,
        tx: &mut AnyTransaction<'_>,
        orbit_home: &Path,
    ) -> laravel::Result<RoleCertificatePlan> {
        capture_role_plan(tx, orbit_home, self.node_id, self.role, None, self.removing).await
    }
}

#[allow(dead_code, reason = "retained for unit and listener catalog callers")]
#[derive(Serialize)]
pub(super) struct RoleCaddy {
    pub(super) before: Value,
    pub(super) after: Value,
}

/// Fetch extension facts before the transaction that claims the role.
#[allow(dead_code, reason = "retained for listener catalog callers")]
pub(super) async fn contributions(
    request_id: &str,
    caller: i64,
    node: i64,
) -> laravel::Result<Contributions> {
    crate::credential_admission::caddy_contributions(request_id, caller, node).await
}

pub(super) async fn catalog<'a>(
    tx: &mut AnyTransaction<'_>,
    node: i64,
    config: Config<'a>,
    contributions: Contributions,
) -> laravel::Result<StoredCatalog<'a>> {
    StoredCatalog::capture_with_contributions(tx, node, config, contributions).await
}

/// The writer captures both stored views around the assignment change.
#[allow(dead_code, reason = "retained for unit and listener catalog callers")]
pub(super) fn capture_caddy(
    before: &StoredCatalog<'_>,
    after: &StoredCatalog<'_>,
    certificates: &RoleCertificatePlan,
) -> laravel::Result<RoleCaddy> {
    Ok(RoleCaddy {
        before: before.render_stored()?,
        after: after.render(
            after.routes(),
            &after.certificates.prospective(certificates),
        )?,
    })
}
