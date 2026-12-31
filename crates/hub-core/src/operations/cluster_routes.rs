//! Locks shared by Route jobs and Cluster router changes.
use super::JobError;
use crate::{
    AppState,
    db::{Node, clusters},
    firewall::paths,
    locks::{Claim, Key, ResourceKind},
    state::ClusterRoutesStep,
};
use orbit_proto::role_settings::DEFAULT_CADDY_HTTPS_PORT;
use std::collections::BTreeMap;
use std::sync::Mutex;

fn db_error(err: laravel::Error) -> JobError {
    tracing::error!(%err, "Cluster Router database error");
    JobError::coded(
        "cluster.store_failed",
        "Could not read or record Cluster routing.",
    )
}

/// Where a Cluster's Router reaches the sites of `member`: at its LAN address when both have one, else at its WireGuard
/// address, on the member's own HTTPS port, a `caddy_https_port` override included. None when it has no such address.
#[must_use]
pub fn member_upstream(router: &Node, member: &Node) -> Option<String> {
    let lan = member.lan_ip.as_deref().filter(|_| router.lan_ip.is_some());
    let host = lan.or(member.wireguard_ip.as_deref())?;
    let port = member.settings.caddy_https_port;
    let port = port.unwrap_or(DEFAULT_CADDY_HTTPS_PORT);
    Some(format!("{host}:{port}"))
}

/// Serializes private Route publication with other Route changes and Router cutovers.
///
/// The change that holds it can count on the Cluster's Router and the changed members: one that missed an earlier configuration or
/// rule took it before [`Self::lock`] answers, or the lock is refused. Nothing of the change is published or committed by then.
///
/// Whoever waits for a switch of a node to strict access does not hold it meanwhile ([`paths::unlocked`]): somebody whom that switch waits
/// for can need it.
pub struct RouteChanges<'a> {
    state: &'a AppState,
    members: BTreeMap<i64, Vec<&'a str>>,
    /// The active Router of each Cluster that has one.
    routers: Vec<(i64, String)>,
    /// None only while [`Self::follow`] waits.
    claim: Mutex<Option<Claim>>,
    /// The switches to strict access that it waited for so far.
    awaited: Mutex<paths::Awaited>,
}

impl<'a> RouteChanges<'a> {
    pub async fn lock(
        state: &'a AppState,
        nodes: impl IntoIterator<Item = &'a str>,
    ) -> Result<Self, JobError> {
        // Moves of an Instance nest this deep: its state stays off their stack.
        Box::pin(Self::lock_where(state, nodes, |cluster| {
            cluster.active_router().is_some()
        }))
        .await
    }

    /// [`Self::lock`] for a Route a role manages, which no admission check keeps apart from Cluster changes: also waits
    /// out a change of the Router or the mode, and holds a Cluster in `direct` mode, whose proofs of Routes that now read
    /// `removing` [`Self::refresh`] retires.
    pub async fn lock_managed(state: &'a AppState, node: &'a str) -> Result<Self, JobError> {
        Box::pin(Self::lock_where(state, [node], |_| true)).await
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
        let claimed = &members;
        let mut awaited = paths::Awaited::default();
        let locked = paths::unlocked_since(state, &mut awaited, move || async move {
            let claim = claim(state, claimed).await?;
            // Read under the claim: a Router change can have ended while this waited.
            let mut routers = Vec::new();
            for &id in claimed.keys() {
                let cluster = clusters::get(id).await.map_err(db_error)?;
                let router = cluster.as_ref().and_then(clusters::Cluster::active_router);
                routers.extend(router.map(|router| (id, router.to_owned())));
            }
            if let Some(follow) = state.hooks.cluster_routes {
                follow(state, ClusterRoutesStep::Settle, claimed).await?;
            }
            Ok((routers, claim))
        });
        let (routers, claim) = locked.await?;
        Ok(Self {
            state,
            members,
            routers,
            claim: Mutex::new(Some(claim)),
            awaited: Mutex::new(awaited),
        })
    }

    /// Records that the Routers, and the rules of the changed members, have yet to follow the Routes, in the transaction that commits
    /// those: after a restart before [`Self::refresh`] ended, they still do.
    pub async fn record_pending(&self) -> crate::db::Result<()> {
        let now = chrono::Utc::now();
        for (id, router) in &self.routers {
            clusters::router_pending(*id, router, now).await?;
            let changed = self.members.get(id).into_iter().flatten();
            for member in changed.filter(|member| **member != router) {
                clusters::rule_owed(*id, member, now).await?;
            }
        }
        Ok(())
    }

    /// Keeps the Clusters for a change that nothing of them follows ([`Self::refresh`]).
    #[must_use]
    pub fn into_claim(self) -> Claim {
        let claim = self.claim.into_inner().expect("a Cluster claim");
        claim.expect("only a refresh lets go of the Cluster")
    }

    /// Leaves the changed nodes' own Caddies out of [`Self::refresh`]: they are gone, with the Cluster configuration they
    /// held. The Router and DNS still drop the nodes' Routes.
    pub fn without_member_caddies(mut self) -> Self {
        self.members.values_mut().for_each(Vec::clear);
        self
    }

    /// Reads the committed Routes after the member Caddies are ready, then publishes the Router and DNS.
    pub async fn refresh(&self) -> Result<(), JobError> {
        let Some(follow) = self.state.hooks.cluster_routes else {
            return Ok(());
        };
        let step = ClusterRoutesStep::Refresh;
        self.follow(|| follow(self.state, step, &self.members))
            .await
    }

    /// Runs `work`, which has nodes of the Cluster follow what is committed. Until that is done it is on record what they have yet to do. So
    /// this lets go of the Cluster, too, while a switch to strict access comes first, and runs `work` again.
    ///
    /// # Errors
    ///
    /// Those of `work`, and a cancel while it waits.
    pub async fn follow<T, F>(&self, work: impl Fn() -> F) -> Result<T, JobError>
    where
        F: Future<Output = Result<T, JobError>>,
    {
        let mut awaited = std::mem::take(&mut *self.awaited.lock().expect("awaited switches"));
        loop {
            let (out, behind) = paths::without_waiting(&mut awaited, Box::pin(work())).await;
            if behind.is_empty() {
                *self.awaited.lock().expect("awaited switches") = awaited;
                return out;
            }
            drop(self.claim.lock().expect("a Cluster claim").take());
            behind.resolved(self.state).await?;
            let again = claim(self.state, &self.members).await?;
            *self.claim.lock().expect("a Cluster claim") = Some(again);
        }
    }
}

/// Holds the Clusters of `members`.
async fn claim(state: &AppState, members: &BTreeMap<i64, Vec<&str>>) -> Result<Claim, JobError> {
    let ids = members.keys();
    let keys = ids.map(|id| Key::new(ResourceKind::Cluster, id.to_string()));
    let claim = state.locks.claim(keys, None).await;
    claim.map_err(|_| JobError::coded("cluster.router_busy", "The Cluster is changing."))
}
