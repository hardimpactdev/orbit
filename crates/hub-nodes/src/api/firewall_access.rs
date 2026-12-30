//! `node:firewall-access:show`: what strict access would open and close on one node. `node:firewall-access:set`: gives one node strict
//! or legacy access.
//!
//! `PUT /nodes/{node}/firewall-access` with `{access}` starts `firewall.access` in the node's firewall queue
//! ([`crate::firewall::snapshot::switch`]). It refuses what is still to resolve before it records anything.
//!
//! `GET /nodes/{node}/firewall-access` derives the node's source sets and exposures from the Hub's records, as its snapshot would
//! carry them under strict access, and reads its audit (`firewall.audit`) for the flows that strict access would end. It changes nothing. Without the
//! audit the rest still answers, and the flows are `unknown`.

use axum::{Extension, Json, body::Bytes, extract::Path, http::StatusCode, response::Response};
use laravel::container::Inject;
use orbit_proto::firewall::exposure::Access;
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, accepted, data, firewall_rules::not_busy, nodes::find_node};
use crate::access::{Caller, Scope};
use crate::firewall::snapshot::switch;
use crate::firewall::{exposures::Records, preview};
use crate::operations::{self, JobError, firewall as jobs};
use crate::{AppState, db};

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

/// The `access` that the body asks for.
fn input(body: &[u8]) -> ApiResult<Access> {
    let map: Map<String, Value> = match serde_json::from_slice(body) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Err(ApiError::validation("body", "must be a JSON object")),
        Err(e) => return Err(ApiError::validation("body", e.to_string())),
    };
    if let Some(key) = map.keys().find(|key| *key != "access") {
        return Err(ApiError::validation(
            key,
            "unknown field; the field is access",
        ));
    }
    match map.get("access").and_then(Value::as_str) {
        Some("legacy") => Ok(Access::Legacy),
        Some("strict") => Ok(Access::Strict),
        _ if !map.contains_key("access") => Err(ApiError::validation(
            "access",
            "The access field is required.",
        )),
        _ => Err(ApiError::validation(
            "access",
            "The selected access is invalid; it is strict or legacy.",
        )),
    }
}

/// `422` unless the Hub keeps the firewall of `n`.
fn keeps_firewall(n: &db::Node) -> ApiResult<()> {
    super::require_linux(n, "firewall_rule.platform_unsupported", "firewall access")?;
    if n.agent {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "node.agent_required",
        format!(
            "Node {} runs no agent, so Orbit keeps no firewall there.",
            n.name
        ),
    ))
}

/// What the switch would be refused for, as the answer to its request.
fn refused(error: &JobError) -> ApiError {
    let mut known = switch::REFUSALS.into_iter();
    let Some(code) = known.find(|code| *code == error.code()) else {
        return ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            error.to_string(),
        );
    };
    let text = error.message();
    let text = text.strip_prefix(&format!("{code}: ")).unwrap_or(text);
    let answer = ApiError::conflict(code, text);
    match error.details() {
        Some(details) => answer.with_details(details.clone()),
        None => answer,
    }
}

async fn set(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path(node): Path<String>,
    body: Bytes,
) -> ApiResult<Response> {
    // A grant to the node is not enough: it can close the node to everybody else.
    super::require_access(&state, &caller, &Scope::Hub).await?;
    let n = find_node(&node).await?;
    let access = input(&body)?;
    keeps_firewall(&n)?;
    not_busy(&node).await?;
    switch::refuse(&state, &n, access)
        .await
        .map_err(|error| refused(&error))?;
    let op = super::transaction(async || {
        // Another change can have come first while the records were read. The job checks everything again in its turn.
        not_busy(&node).await?;
        let input = json!({"access": access});
        operations::record(&node, jobs::ACCESS, input)
            .await
            .map_err(ApiError::from)
    })
    .await?;
    let change = op.clone();
    operations::run(&state, op.clone(), move |s| jobs::switch(s, change));
    Ok(accepted(op))
}

async fn show(state: Inject<AppState>, Path(node): Path<String>) -> ApiResult<Json<Value>> {
    let n = find_node(&node).await?;
    keeps_firewall(&n)?;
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
