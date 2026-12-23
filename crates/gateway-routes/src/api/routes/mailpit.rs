//! The private Mailpit UI Route owned by the fleet mail-dev role.

use chrono::Utc;
use orbit_proto::role_settings::DEFAULT_MAILPIT_UI_PORT;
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

impl Desired {
    pub fn new(state: &AppState, node: &Node) -> Result<Self, JobError> {
        let domain = format!("mailpit.{}", state.domain_suffix);
        let domain = normalize_domain(&domain)
            .ok_or_else(|| JobError::coded("route.domain_conflict", "Invalid Mailpit hostname."))?;
        let port = DEFAULT_MAILPIT_UI_PORT;
        Ok(Self {
            domain,
            node: node.name.clone(),
            upstream: format!("http://127.0.0.1:{port}"),
        })
    }

    fn matches(&self, route: &Route) -> bool {
        route.status == "active"
            && route.publication == "private"
            && route.domain == self.domain
            && route.upstream.as_ref() == Some(&self.upstream)
    }

    pub async fn needs_converge(&self) -> Result<bool, JobError> {
        Ok(!routes::mailpit_on(&self.node)
            .await
            .map_err(db_err)?
            .is_some_and(|r| self.matches(&r)))
    }

    /// Publishes through the ordinary Caddy projection, then commits the acknowledged Route.
    pub async fn publish(self, state: &AppState, step: &str) -> Result<(), JobError> {
        // An interrupted retirement can leave the managed fleet name on a former holder.
        // Leave user Routes and Nodes that still hold the role to normal conflict handling.
        if let Some(old) = routes::by_domain(&self.domain).await.map_err(db_err)?
            && old.mailpit
            && old.node != self.node
            && let Some(previous) = crate::db::get_node(&old.node).await.map_err(db_err)?
            && !previous.roles.iter().any(|r| r.role == "mail-dev")
        {
            let caddy = previous
                .roles
                .iter()
                .any(|r| CADDY_ROLES.contains(&r.role.as_str()));
            withdraw_site(state, &old.node, caddy, &format!("{step}-previous")).await?;
        }
        let _send = claim_send(state, &self.node).await?;
        let conflict = || {
            JobError::coded(
                "route.domain_conflict",
                format!("Route domain {} is already in use.", self.domain),
            )
        };
        let mut candidate = match routes::mailpit_on(&self.node).await.map_err(db_err)? {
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
        candidate.publication = "private".into();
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

/// Withdraws the Route after the agent has removed Mailpit. When Caddy was removed with it,
/// only the Route record remains to be deleted.
pub async fn withdraw(state: &AppState, node: &str, removed: &Value) -> Result<(), JobError> {
    let caddy_remains = removed["kept_for"].as_array().is_some_and(|roles| {
        roles
            .iter()
            .filter_map(Value::as_str)
            .any(|role| CADDY_ROLES.contains(&role))
    });
    withdraw_site(state, node, caddy_remains, "mailpit-withdraw").await
}

/// Fleet converge sends one withdrawal per app-dev Node under a distinct order id.
pub async fn withdraw_site(
    state: &AppState,
    node: &str,
    caddy_remains: bool,
    step: &str,
) -> Result<(), JobError> {
    let _send = claim_send(state, node).await?;
    let Some(route) = routes::mailpit_on(node).await.map_err(db_err)? else {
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
