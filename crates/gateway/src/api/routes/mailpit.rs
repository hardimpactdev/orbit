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

/// Reserves the node-specific Mailpit hostname under the private suffix.
pub(super) fn reserved_domain(domain: &str, suffix: &str) -> bool {
    let Some(rest) = domain.strip_prefix("mailpit.") else {
        return false;
    };
    rest.split_once('.')
        .is_some_and(|(node, tail)| valid_dns_label(node) && (tail == suffix || tail == "orbit"))
}

pub(crate) struct Desired {
    domain: String,
    node: String,
    upstream: String,
}

impl Desired {
    pub(crate) fn new(state: &AppState, node: &Node) -> Result<Self, JobError> {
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

    pub(crate) async fn needs_converge(&self) -> Result<bool, JobError> {
        Ok(!routes::mailpit_on(&self.node)
            .await
            .map_err(db_err)?
            .is_some_and(|r| self.matches(&r)))
    }

    /// Publishes through the ordinary Caddy projection, then commits the acknowledged Route.
    pub(crate) async fn publish(self, state: &AppState, step: &str) -> Result<(), JobError> {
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

#[cfg(test)]
pub(crate) async fn seed_ready_route(state: &AppState, node: &str) {
    let node = crate::db::get_node(node).await.unwrap().unwrap();
    let desired = Desired::new(state, &node).unwrap();
    let id = routes::insert_mailpit(
        &NewRoute {
            domain: desired.domain,
            publication: "private".into(),
            node: node.name,
            instance_id: None,
            web_root: None,
            upstream: Some(desired.upstream),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    routes::set_status(id, "active", Utc::now()).await.unwrap();
}

/// Withdraws the Route after the agent has removed app-dev. When Caddy was removed with it,
/// only the Route record remains to be deleted.
pub(crate) async fn withdraw(
    state: &AppState,
    node: &str,
    removed: &Value,
) -> Result<(), JobError> {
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

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use laravel::Application;
    use orbit_proto::action;
    use serde_json::json;

    use super::*;
    use crate::{
        api::tests::{call, finished, state},
        bus::{Bus, fake::Agent},
        db,
    };

    fn route_agent() -> Application {
        crate::app::testing_with(|s| {
            let agent = Agent::new(|kind, _| {
                Ok(match kind {
                    action::ROLE_REMOVE => json!({"kept_for": ["websocket"]}),
                    action::NODE_CONVERGE => json!({"roles": {"app-dev": {"status": "converged"}}}),
                    _ => json!({}),
                })
            });
            s.bus =
                std::sync::Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
    }

    #[laravel::test(app = route_agent)]
    async fn app_dev_owns_a_private_route_through_add_converge_and_remove(app: Application) {
        let s = state(&app).await;
        db::insert_node("dev", "10.44.0.5", &[], Utc::now())
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        crate::presence::test_seen("dev", "0.1.0", Utc::now())
            .await
            .unwrap();
        let domain = format!("mailpit.dev.{}", s.domain_suffix);
        db::vpn::replace_imported(&[crate::vpn::zone::Imported {
            kind: "record".into(),
            name: domain.clone(),
            address: "10.44.0.8".parse().unwrap(),
            requester: String::new(),
        }])
        .await
        .unwrap();
        let (status, body) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/dev/roles",
            Some(json!({
                "role": "app-dev",
                "settings": {"mailpit_ui_port": 8125},
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let route = routes::mailpit_on("dev").await.unwrap().unwrap();
        assert_eq!(route.status, "active");
        assert_eq!(route.domain, domain);
        assert!(db::vpn::imported().await.unwrap().is_empty());
        assert!(
            db::node_removal::role_refusal("dev", "app-dev")
                .await
                .unwrap()
                .is_none()
        );
        let (status, body) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{}", route.id),
            Some(json!({
                "domain": "other.orbit",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "route.target_conflict");

        let (status, body) = call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/dev/settings",
            Some(json!({"mailpit_ui_port": 8225})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call(
            &s,
            Method::POST,
            "/api/v1/nodes/dev/converge",
            Some(json!({
                "roles": ["app-dev"],
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let updated = routes::mailpit_on("dev").await.unwrap().unwrap();
        assert_eq!(updated.id, route.id);
        assert_eq!(updated.upstream.as_deref(), Some("http://127.0.0.1:8225"));

        db::set_role("dev", "websocket", "active", Utc::now())
            .await
            .unwrap();
        let (status, body) = call(
            &s,
            Method::DELETE,
            "/api/v1/nodes/dev/roles/app-dev",
            Some(json!({
                "force": true,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(routes::mailpit_on("dev").await.unwrap().is_none());
        let sent: Vec<Value> = agent
            .runs()
            .into_iter()
            .filter(|run| run.kind == action::ROUTE_CADDY_CONVERGE)
            .map(|run| run.params["sites"].clone())
            .collect();
        let site = |port| {
            json!([{
                "id": route.id,
                "domain": route.domain,
                "publication": "private",
                "upstream": format!("http://127.0.0.1:{port}"),
            }])
        };
        assert_eq!(sent, [site(8125), site(8225), json!([])]);
    }
}
