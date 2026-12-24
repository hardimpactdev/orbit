//! The private Mailpit UI Route `mailpit.<suffix>`, owned by the `mail-dev` role, and the withdrawal of an `app-dev`
//! node's own Route (`mailpit.<node>.<suffix>`) from before the fleet Mailpit.

use chrono::Utc;
use orbit_gateway_core::development_mail::{self, is_fleet_route};
use serde_json::Value;

use super::{CADDY_ROLES, claim_send, converge_locked, normalize_domain};
use crate::{
    AppState,
    db::{
        Node,
        routes::{self, NewRoute, Route},
    },
    operations::{JobError, db_err},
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
        .find(|route| is_fleet_route(route) != own))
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

    pub async fn needs_converge(&self) -> Result<bool, JobError> {
        Ok(!route_on(&self.node, false)
            .await?
            .is_some_and(|r| self.matches(&r)))
    }

    /// Publishes through the ordinary Caddy projection, then commits the acknowledged Route.
    pub async fn publish(self, state: &AppState, step: &str) -> Result<(), JobError> {
        let _send = claim_send(state, &self.node).await?;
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
                let id = routes::insert_mailpit(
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
        }
        let changed = !self.matches(&candidate);
        candidate.domain = self.domain;
        candidate.upstream = Some(self.upstream);
        converge_locked(
            state,
            &self.node,
            &[candidate.id],
            Some(&candidate),
            Some(step),
        )
        .await?;
        if changed {
            routes::activate_mailpit(&candidate, Utc::now())
                .await
                .map_err(db_err)?;
        }
        Ok(())
    }
}

/// Withdraws the Route `role` owned after the agent has removed the role: the holder's with `mail-dev`, a node's own
/// from before the fleet Mailpit with `app-dev`. When Caddy was removed with it, only the Route record remains to be
/// deleted.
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

/// Removes the fleet's Mailpit Route from the node, or (`own`) the node's from before it.
async fn remove(
    state: &AppState,
    node: &str,
    own: bool,
    caddy_remains: bool,
    step: &str,
) -> Result<(), JobError> {
    let _send = claim_send(state, node).await?;
    let Some(route) = route_on(node, own).await? else {
        return Ok(());
    };
    if caddy_remains {
        routes::set_status(route.id, "removing", Utc::now())
            .await
            .map_err(db_err)?;
        converge_locked(state, node, &[], None, Some(step)).await?;
    }
    routes::delete(route.id).await.map_err(db_err)?;
    Ok(())
}
