//! The private Mailpit UI Route `mailpit.<suffix>`, owned by the `mail-dev` role, and the withdrawal of an `app-dev`
//! node's own Route (`mailpit.<node>.<suffix>`) from before the fleet Mailpit.

use chrono::Utc;
use orbit_hub_core::development_mail;
use serde_json::Value;

use super::{CADDY_ROLES, claim_send, clear_departed, normalize_domain, paths, send_sites};
use crate::{
    AppState,
    db::{
        Node, clusters,
        routes::{self, NewRoute, Route},
        vpn,
    },
    operations::{JobError, cluster_routes::RouteChanges, db_err},
};

pub struct Desired {
    domain: String,
    node: String,
    upstream: String,
}

/// The node's Mailpit Route that is the fleet's, or (`own`) the node's from before it.
async fn route_on(node: &str, own: bool) -> Result<Option<Route>, JobError> {
    Ok(routes::mailpit_on(node)
        .await
        .map_err(db_err)?
        .into_iter()
        .find(|route| route.fleet_mailpit != own))
}

impl Desired {
    pub fn new(state: &AppState, holder: &Node) -> Result<Self, JobError> {
        let domain = normalize_domain(&format!("mailpit.{}", state.domain_suffix))
            .ok_or_else(|| JobError::coded("route.domain_conflict", "Invalid Mailpit hostname."))?;
        Ok(Self {
            domain,
            node: holder.name.clone(),
            upstream: development_mail::ui_upstream(),
        })
    }

    fn matches(&self, route: &Route) -> bool {
        route.status == "active"
            && route.domain == self.domain
            && route.upstream.as_ref() == Some(&self.upstream)
    }

    pub async fn needs_converge(&self, state: &AppState) -> Result<bool, JobError> {
        let published = route_on(&self.node, false)
            .await?
            .is_some_and(|r| self.matches(&r));
        Ok(!published || !self.routed(state).await.map_err(db_err)?)
    }

    /// Whether private DNS already sends the Route's visitors to the active Router of the holder's Cluster, if it has
    /// one. It does not after a refresh that failed, or when the Route is older than its place in the Cluster. A stored
    /// answer alone is no proof: it is saved before the `dns` holder takes it.
    async fn routed(&self, state: &AppState) -> crate::db::Result<bool> {
        let Some(cluster) = clusters::for_member(&self.node)
            .await?
            .filter(|cluster| cluster.active_router().is_some())
        else {
            return Ok(true);
        };
        let answers = vpn::cluster_answers().await?;
        let stored = answers
            .iter()
            .any(|a| a.cluster_id == cluster.id && a.names.contains(&self.domain));
        Ok(stored
            && match state.hooks.dns_outstanding {
                Some(outstanding) => !outstanding(state).await?,
                None => true,
            })
    }

    /// Publishes through the ordinary Caddy projection, commits the acknowledged Route, then has the holder's Cluster
    /// Router and private DNS follow it.
    pub async fn publish(self, state: &AppState, step: &str) -> Result<(), JobError> {
        // The Cluster before the node's send, as every Route change takes them.
        let node = self.node.as_str();
        let held = paths::unlocked(state, move || async move {
            let cluster = RouteChanges::lock_managed(state, node).await?;
            let send = claim_send(state, node).await?;
            clear_departed(state, node).await?;
            // The inbox itself is on the node. Its visitors come through the Router.
            let admission = Box::pin(paths::open_routes(state, node, &[], true)).await?;
            Ok((cluster, send, admission))
        });
        let (cluster, send, _admission) = Box::pin(held).await?;
        let conflict = || {
            JobError::coded(
                "route.domain_conflict",
                format!("Route domain {} is already in use.", self.domain),
            )
        };
        let mut candidate = match route_on(&self.node, false).await? {
            Some(route) => {
                if route.domain != self.domain
                    && routes::domain_taken(&self.domain, Some(route.id))
                        .await
                        .map_err(db_err)?
                {
                    return Err(conflict());
                }
                route
            }
            None => {
                let id = routes::insert_fleet_mailpit(
                    &NewRoute {
                        domain: self.domain.clone(),
                        publication: "private".into(),
                        node: self.node.clone(),
                        instance_id: None,
                        web_root: None,
                        upstream: Some(self.upstream.clone()),
                    },
                    Utc::now(),
                )
                .await
                .map_err(db_err)?
                .ok_or_else(conflict)?;
                routes::get(id)
                    .await
                    .map_err(db_err)?
                    .ok_or("the Mailpit Route was removed")?
            }
        };
        if candidate.status != "active" && candidate.status != "pending" {
            routes::set_status(candidate.id, "pending", Utc::now())
                .await
                .map_err(db_err)?;
            candidate.status = "pending".into();
        }
        let changed = !self.matches(&candidate);
        candidate.domain = self.domain;
        candidate.upstream = Some(self.upstream);
        let candidates = std::slice::from_ref(&candidate);
        send_sites(state, &self.node, candidates, Some(step)).await?;
        if changed {
            routes::activate_mailpit(&candidate, Utc::now())
                .await
                .map_err(db_err)?;
        }
        drop(send);
        cluster.refresh().await
    }
}

/// Withdraws the Route `role` owned after the agent has removed the role: the holder's with `mail-dev`, a node's own
/// from before the fleet Mailpit with `app-dev`. When Caddy was removed with it, only the Cluster Router, private DNS and
/// the Route record are left to clear.
pub async fn withdraw(
    state: &AppState,
    node: &str,
    role: &str,
    removed: &Value,
) -> Result<(), JobError> {
    let caddy_remains = removed["kept_for"].as_array().is_some_and(|roles| {
        roles
            .iter()
            .filter_map(Value::as_str)
            .any(|role| CADDY_ROLES.contains(&role))
    });
    remove(
        state,
        node,
        role != development_mail::ROLE,
        caddy_remains,
        "mailpit-withdraw",
    )
    .await
}

/// Whether `node` still has its own Mailpit's Route from before the fleet Mailpit.
pub async fn has_node_route(node: &str) -> Result<bool, JobError> {
    Ok(route_on(node, true).await?.is_some())
}

/// Withdraws `node`'s own Mailpit Route once its development mail goes to the fleet's Mailpit.
pub async fn retire_node_route(state: &AppState, node: &str, step: &str) -> Result<(), JobError> {
    remove(state, node, true, true, step).await
}

/// Removes the fleet's Mailpit Route from the node, or (`own`) the node's from before it. The Cluster's Router or
/// direct proof and DNS drop it while its row reads `removing`, before the row goes. A failure leaves the row `removing`:
/// nothing publishes it again, since its Mailpit is gone, and a retry finishes it.
async fn remove(
    state: &AppState,
    node: &str,
    own: bool,
    caddy_remains: bool,
    step: &str,
) -> Result<(), JobError> {
    let held = paths::unlocked(state, move || async move {
        let cluster = RouteChanges::lock_managed(state, node).await?;
        let send = claim_send(state, node).await?;
        if caddy_remains {
            clear_departed(state, node).await?;
        }
        Ok((cluster, send))
    });
    let (mut cluster, send) = Box::pin(held).await?;
    let Some(route) = route_on(node, own).await? else {
        return Ok(());
    };
    routes::set_status(route.id, "removing", Utc::now())
        .await
        .map_err(db_err)?;
    if caddy_remains {
        send_sites(state, node, &[], Some(step)).await?;
    } else {
        cluster = cluster.without_member_caddies();
    }
    drop(send);
    cluster.refresh().await?;
    routes::delete(route.id).await.map_err(db_err)?;
    Ok(())
}
