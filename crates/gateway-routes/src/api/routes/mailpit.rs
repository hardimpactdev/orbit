//! The private Mailpit UI Route owned by a node's app-dev role.

use chrono::Utc;
use orbit_proto::role_settings::DEFAULT_MAILPIT_UI_PORT;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{CADDY_ROLES, claim_send, converge_locked, normalize_domain, valid_dns_label};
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
        // Node names are NATS tokens. Names that are not DNS labels get a stable label.
        let label = if valid_dns_label(&node.name) {
            node.name.clone()
        } else {
            let digest = Sha256::digest(node.name.as_bytes());
            format!("node-{}", data_encoding::HEXLOWER.encode(&digest[..12]))
        };
        let domain = format!("mailpit.{label}.{}", state.domain_suffix);
        let domain = normalize_domain(&domain)
            .ok_or_else(|| JobError::coded("route.domain_conflict", "Invalid Mailpit hostname."))?;
        let port = node
            .settings
            .mailpit_ui_port
            .unwrap_or(DEFAULT_MAILPIT_UI_PORT);
        Ok(Self {
            domain,
            node: node.name.clone(),
            upstream: format!("http://127.0.0.1:{port}"),
        })
    }

    fn matches(&self, route: &Route) -> bool {
        route.status == "active"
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

/// Withdraws the Route after the agent has removed app-dev. When Caddy was removed with it,
/// only the Route record remains to be deleted.
pub async fn withdraw(state: &AppState, node: &str, removed: &Value) -> Result<(), JobError> {
    let _send = claim_send(state, node).await?;
    let Some(route) = routes::mailpit_on(node).await.map_err(db_err)? else {
        return Ok(());
    };
    let caddy_remains = removed["kept_for"].as_array().is_some_and(|roles| {
        roles
            .iter()
            .filter_map(Value::as_str)
            .any(|role| CADDY_ROLES.contains(&role))
    });
    if caddy_remains {
        routes::set_status(route.id, "removing", Utc::now())
            .await
            .map_err(db_err)?;
        converge_locked(state, node, &[], None, Some("mailpit-withdraw")).await?;
    }
    routes::delete(route.id).await.map_err(db_err)?;
    Ok(())
}
