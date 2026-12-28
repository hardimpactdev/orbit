//! Locks shared by Route jobs and Cluster router changes.
use super::JobError;
use crate::{
    AppState,
    db::clusters,
    locks::{Claim, Key, ResourceKind},
};
use std::collections::BTreeMap;

fn db_error(err: laravel::Error) -> JobError {
    tracing::error!(%err, "Cluster Router database error");
    JobError::coded(
        "cluster.store_failed",
        "Could not read or record Cluster routing.",
    )
}
/// Serializes private Route publication with other Route changes and Router cutovers.
pub struct RouteChanges<'a> {
    state: &'a AppState,
    members: BTreeMap<i64, Vec<&'a str>>,
    _claim: Claim,
}

impl<'a> RouteChanges<'a> {
    pub async fn lock(
        state: &'a AppState,
        nodes: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, JobError> {
        Self::lock_where(state, nodes, |cluster| cluster.active_router().is_some()).await
    }

    /// [`Self::lock`] for a Route a role manages, which no admission check keeps apart from Cluster changes: also waits
    /// out a change of the Router or the mode, and holds a Cluster in `direct` mode, whose proofs of Routes that now read
    /// `removing` [`Self::refresh`] retires.
    pub async fn lock_managed(state: &'a AppState, node: &'a str) -> Result<Self, JobError> {
        Self::lock_where(state, [node], |_| true).await
    }

    async fn lock_where(
        state: &'a AppState,
        nodes: impl IntoIterator<Item = &'a str>,
        concerns: impl Fn(&clusters::Cluster) -> bool,
    ) -> Result<Self, JobError> {
        let mut members = BTreeMap::<i64, Vec<&str>>::new();
        for node in nodes {
            if let Some(cluster) = clusters::for_member(node).await.map_err(db_error)?
                && concerns(&cluster)
            {
                members.entry(cluster.id).or_default().push(node);
            }
        }
        let keys = members
            .keys()
            .map(|id| Key::new(ResourceKind::Cluster, id.to_string()));
        let claim = state
            .locks
            .claim(keys, None)
            .await
            .map_err(|_| JobError::coded("cluster.router_busy", "The Cluster is changing."))?;
        Ok(Self {
            state,
            members,
            _claim: claim,
        })
    }

    /// Leaves the changed nodes' own Caddies out of [`Self::refresh`]: they are gone, with the Cluster configuration they
    /// held. The Router and DNS still drop the nodes' Routes.
    pub fn without_member_caddies(mut self) -> Self {
        self.members.values_mut().for_each(Vec::clear);
        self
    }

    /// Reads the committed Routes after the member Caddies are ready, then publishes the Router and DNS.
    pub async fn refresh(&self) -> Result<(), JobError> {
        if let Some(refresh) = self.state.hooks.refresh_cluster_routes {
            refresh(self.state, &self.members).await?;
        }
        Ok(())
    }
}
