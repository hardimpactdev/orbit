//! Prepare role certificate and Caddy snapshots without moving signing keys.
use std::path::Path;

use laravel::db::AnyTransaction;
use serde::Serialize;
use serde_json::Value;

use crate::route_publication::{
    caddy::{Catalog, capture_catalog},
    certificates::{RoleCertificatePlan, capture_role_plan},
    stored_node::StoredCaddyNode,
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

#[derive(Serialize)]
pub(super) struct RoleCaddy {
    pub(super) before: Value,
    pub(super) after: Value,
}

/// The admitting action supplies a catalog for the Node before and after the role mutation.
pub(super) async fn capture_caddy(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    before_node: &StoredCaddyNode,
    before: &Catalog<'_>,
    after_node: &StoredCaddyNode,
    after: &Catalog<'_>,
    certificates: &RoleCertificatePlan,
) -> laravel::Result<RoleCaddy> {
    Ok(RoleCaddy {
        before: capture_catalog(tx, node_id, &before_node.listeners(), before, None).await?,
        after: capture_catalog(
            tx,
            node_id,
            &after_node.listeners(),
            after,
            Some(certificates),
        )
        .await?,
    })
}
