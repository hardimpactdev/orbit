//! `node:firewall-access:show`: what strict access would open and close on one node.
//!
//! `GET /nodes/{node}/firewall-access` derives the node's source sets and exposures from the Hub's records, as its snapshot would
//! carry them under strict access, and reads its audit (`firewall.audit`) for the flows that strict access would end. It changes nothing. Without the
//! audit the rest still answers, and the flows are `unknown`.

use axum::{Json, extract::Path, http::StatusCode};
use laravel::container::Inject;
use serde_json::{Value, json};

use super::{ApiError, ApiResult, data, nodes::find_node};
use crate::firewall::{exposures::Records, preview};
use crate::{AppState, db, operations::firewall as jobs};

pub fn routes(route: &mut super::Api<'_>) {
    route.get(
        "node:firewall-access:show",
        "/nodes/{node}/firewall-access",
        show,
    );
    // It writes nothing, not even that somebody asked.
    route.quiet_read("node:firewall-access:show");
}

async fn show(state: Inject<AppState>, Path(node): Path<String>) -> ApiResult<Json<Value>> {
    let n = find_node(&node).await?;
    super::require_linux(&n, "firewall_rule.platform_unsupported", "firewall access")?;
    if !n.agent {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "node.agent_required",
            format!(
                "Node {} runs no agent, so Orbit keeps no firewall there.",
                n.name
            ),
        ));
    }
    let internal =
        |error: String| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", error);
    let audit = jobs::audit(&state, &n.name).await.map_err(internal)?;
    // After the node answered, so that a slow one does not make the records old.
    let records = Records::load(&state, None)
        .await
        .map_err(|e| internal(e.to_string()))?;
    let rules = db::firewall::list(Some(&n.name)).await?;
    // What is derived is as if. The node itself, and what the answer says of its access, stays as it is on record.
    let derived = records.derive_strict(&n.name);
    let Some((n, derived)) = records.node(&n.name).zip(derived) else {
        return Err(ApiError::not_found(format!("Node {} not found.", n.name)));
    };
    let reported = state.node_states.latest(&n.name);
    let reported = reported.and_then(|report| report.firewall);
    let listeners = [
        state.firewall_ports.transport().wireguard,
        reported.as_ref().and_then(|f| f.wireguard_listen_port),
    ];
    let context = preview::Context {
        ssh: reported.as_ref().and_then(|f| f.ssh_ports.clone()),
        wireguard_ports: listeners.into_iter().flatten().map(|p| p.get()).collect(),
        network: crate::access::WireGuardNetwork::configured().cidr(),
        names: records.names(),
        audit: audit.as_ref().map_err(String::as_str),
    };
    let mut out = preview::of(&derived, rules, &context);
    let numbered = &n.firewall;
    let applied = reported.as_ref().and_then(|f| f.applied);
    out["node"] = json!(n.name);
    out["agent"] = state.presence.of(n).agent_json();
    out["access"] = json!({
        "current": numbered.access,
        "mode": reported.as_ref().map(|f| f.mode),
        "wanted_revision": numbered.wanted.map(|wanted| wanted.revision),
        "applied_revision": applied.map(|applied| applied.revision),
        "in_sync": numbered.wanted.is_some() && applied == numbered.wanted && !numbered.stale,
    });
    Ok(data(out))
}

#[cfg(test)]
#[path = "firewall_access_tests.rs"]
mod tests;
