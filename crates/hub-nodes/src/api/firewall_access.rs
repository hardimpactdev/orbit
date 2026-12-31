//! `node:firewall-access:show`: what strict access would open and close on one node, and `node:firewall-access:set`, which switches it.
//!
//! `GET /nodes/{node}/firewall-access` derives the node's source sets and exposures from the Hub's records, as its snapshot would
//! carry them under strict access, and reads its audit (`firewall.audit`) for the flows that strict access would end. It changes nothing. Without the
//! audit the rest still answers, and the flows are `unknown`.
//!
//! `PUT /nodes/{node}/firewall-access` with `{access}` starts `firewall.access`, or says why the node cannot be switched
//! ([`crate::firewall::snapshot::switch`]).

use axum::{Json, body::Bytes, extract::Path, http::StatusCode, response::Response};
use laravel::container::Inject;
use orbit_proto::firewall::exposure::Access;
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, accepted, data, nodes::find_node};
use crate::firewall::snapshot::switch::{self, NotReady, Refusal};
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
    route.put(
        "node:firewall-access:set",
        "/nodes/{node}/firewall-access",
        set,
    );
}

/// The node, whose firewall Orbit keeps.
pub(super) async fn find(node: &str) -> ApiResult<db::Node> {
    let n = find_node(node).await?;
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
    Ok(n)
}

fn wanted(body: &[u8]) -> ApiResult<Access> {
    let map: Map<String, Value> = match serde_json::from_slice(body) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Err(ApiError::validation("body", "must be a JSON object")),
        Err(e) => return Err(ApiError::validation("body", e.to_string())),
    };
    if let Some(key) = map.keys().find(|key| *key != "access") {
        let why = "unknown field; the only field is access";
        return Err(ApiError::validation(key, why));
    }
    match map.get("access").and_then(Value::as_str) {
        Some("strict") => Ok(Access::Strict),
        Some("legacy") => Ok(Access::Legacy),
        _ => Err(ApiError::validation(
            "access",
            "The access field is required; it is strict or legacy.",
        )),
    }
}

async fn set(
    state: Inject<AppState>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    let n = find(&node).await?;
    let access = wanted(&body)?;
    started(switch::start(&state, &n, access).await)
}

/// The Operation of a switch that `started`, or why the node refuses it.
pub(super) fn started(started: Result<db::Operation, NotReady>) -> ApiResult<Response> {
    match started {
        Ok(operation) => Ok(accepted(operation)),
        Err(NotReady::Refused(Refusal { code, why, details })) => {
            let refused = ApiError::conflict(code, why);
            Err(match details {
                Some(details) => refused.with_details(details),
                None => refused,
            })
        }
        Err(NotReady::Failed(error)) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            error.to_string(),
        )),
    }
}

async fn show(state: Inject<AppState>, Path(node): Path<String>) -> ApiResult<Json<Value>> {
    let n = find(&node).await?;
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
