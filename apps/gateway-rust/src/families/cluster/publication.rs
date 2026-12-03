//! Caddy and certificate snapshots for a prospective Router transition.
use laravel::db::AnyTransaction;
use serde::Serialize;
use serde_json::Value;

use crate::route_publication::{
    caddy::{Catalog, RouteSite, capture_catalog},
    certificates::{
        CertificateNode, PublicRoot, RouteCertificateScope, RouteLeaf, capture_route_leaves,
        changed_route_leaves, withdrawn_route_scopes,
    },
    stored_node::StoredCaddyNode,
};

/// The topology owner supplies whole-file catalogs at the three stages of the transition.
pub(super) struct RouterCatalogs<'a> {
    pub(super) before: Catalog<'a>,
    pub(super) prepared: Catalog<'a>,
    pub(super) after: Catalog<'a>,
}

#[derive(Serialize)]
pub(super) struct RouterCaddy {
    pub(super) before: Value,
    pub(super) prepared: Value,
    pub(super) withdrawn: Value,
    pub(super) after: Value,
}

pub(super) async fn capture_caddy(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
    before_node: &StoredCaddyNode,
    prepared_node: &StoredCaddyNode,
    after_node: &StoredCaddyNode,
    catalogs: &RouterCatalogs<'_>,
) -> laravel::Result<RouterCaddy> {
    let before = capture_catalog(
        tx,
        node_id,
        &before_node.listeners(),
        &catalogs.before,
        None,
    )
    .await?;
    let prepared = capture_catalog(
        tx,
        node_id,
        &prepared_node.listeners(),
        &catalogs.prepared,
        None,
    )
    .await?;
    let after =
        capture_catalog(tx, node_id, &after_node.listeners(), &catalogs.after, None).await?;
    Ok(RouterCaddy {
        before,
        prepared,
        withdrawn: after.clone(),
        after,
    })
}

pub(super) struct RouterCertificates {
    previous: Vec<RouteLeaf>,
    desired: Vec<RouteLeaf>,
}

impl RouterCertificates {
    pub(super) fn capture(
        before: &[RouteSite],
        after: &[RouteSite],
        participants: &[CertificateNode<'_>],
        root: &PublicRoot,
    ) -> laravel::Result<Self> {
        Ok(Self {
            previous: capture_route_leaves(before, participants, root)?,
            desired: capture_route_leaves(after, participants, root)?,
        })
    }

    pub(super) fn forward(&self) -> CertificateDelta<'_> {
        CertificateDelta::new(&self.previous, &self.desired)
    }

    pub(super) fn restore(&self) -> CertificateDelta<'_> {
        CertificateDelta::new(&self.desired, &self.previous)
    }
}

#[derive(Serialize)]
pub(super) struct CertificateDelta<'a> {
    pub(super) leaves: Vec<&'a RouteLeaf>,
    pub(super) withdrawals: Vec<&'a RouteCertificateScope>,
}

impl<'a> CertificateDelta<'a> {
    fn new(before: &'a [RouteLeaf], after: &'a [RouteLeaf]) -> Self {
        Self {
            leaves: changed_route_leaves(after, before),
            withdrawals: withdrawn_route_scopes(before, after),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route_publication::certificates::RouteCertificateScope;

    fn leaf(node_id: i64, scope: &str, domain: &str) -> RouteLeaf {
        RouteLeaf {
            placement: RouteCertificateScope {
                node_id,
                user: "orbit".to_owned(),
                scope: scope.to_owned(),
                agent_sha256: "a".repeat(64),
            },
            domain: domain.to_owned(),
            version: "23".repeat(8),
            root_hash: "b".repeat(64),
        }
    }

    #[test]
    fn router_replacement_uses_distinct_forward_and_restore_scopes() {
        let certificates = RouterCertificates {
            previous: vec![
                leaf(2, "app-instance-1", "demo.orbit"),
                leaf(3, "route-7-router", "demo.orbit"),
            ],
            desired: vec![
                leaf(2, "app-instance-1", "demo.orbit"),
                leaf(4, "route-7-router", "demo.orbit"),
            ],
        };

        let forward = certificates.forward();
        assert_eq!(forward.leaves.len(), 1);
        assert_eq!(forward.leaves[0].placement.node_id, 4);
        assert_eq!(forward.withdrawals.len(), 1);
        assert_eq!(forward.withdrawals[0].node_id, 3);

        let restore = certificates.restore();
        assert_eq!(restore.leaves.len(), 1);
        assert_eq!(restore.leaves[0].placement.node_id, 3);
        assert_eq!(restore.withdrawals.len(), 1);
        assert_eq!(restore.withdrawals[0].node_id, 4);
    }
}
