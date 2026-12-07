//! The VPN: the hub settings, the peers and the private DNS zone (`GET`, `PATCH /vpn`), a push of the whole state to the
//! vpn node (`POST /vpn/converge`), and the one-time import from the old Gateway (`POST /vpn/import`).
//!
//! Ported from Orbit's `VpnSettings`, `WireGuardAddressAllocator` and `PeerDnsPolicy`; the import maps what
//! `dev/vpn-import/vpn-import.py` gathers (`dev/vpn-contract.md`).

use axum::{Json, body::Bytes, response::Response};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use serde_json::{Map, Value, json};

use super::{ApiError, ApiResult, accepted, data, transaction};
use crate::{
    AppState,
    db::{self, node_settings as sdb, vpn as vdb},
    vpn::{self, address::HubAddress, import, zone},
};

pub fn routes(route: &mut Router) {
    route.get("/vpn", show);
    route.patch("/vpn", update);
    route.post("/vpn/converge", converge);
    route.post("/vpn/import", import_records);
}

fn internal(e: String) -> ApiError {
    tracing::error!(error = %e, "vpn read");
    ApiError::new(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "vpn state could not be read",
    )
}

async fn view() -> ApiResult<Value> {
    let settings = vdb::settings().await?;
    let hub = vpn::hub().await.map_err(internal)?;
    let nodes = db::list_nodes(None, usize::MAX >> 1).await?;
    let peers: Vec<Value> = nodes
        .iter()
        .filter(|n| Some(&n.name) != settings.hub_node.as_ref())
        .filter(|n| n.wireguard_ip.is_some())
        .map(|n| {
            json!({"name": n.name, "address": n.wireguard_ip, "public_key": n.wireguard_public_key,
                   "platform": n.platform, "node": true})
        })
        .chain(vdb::peers().await?.into_iter().map(|p| {
            json!({"name": p.name, "address": p.address, "public_key": p.public_key, "platform": null, "node": false})
        }))
        .collect();
    let domains = vpn::current_domains(&settings).await.map_err(internal)?;
    let zone = vpn::current_zone().await.map_err(internal)?;
    Ok(json!({
        "address": settings.address,
        "listen_port": settings.listen_port,
        "endpoint": hub.as_ref().map(vpn::Hub::endpoint).or(settings.endpoint.clone()),
        "domain": settings.domain,
        "hub": hub.as_ref().map(|h| json!({
            "node": h.node.name,
            "public_key": h.node.wireguard_public_key,
            "status": h.node.roles.iter().find(|r| r.role == "vpn").map(|r| r.status.clone()),
        })),
        "peers": peers,
        "peer_dns_domains": domains,
        "dns": zone,
        "zone_digest": settings.zone_digest,
        "converged_at": settings.converged_at,
    }))
}

async fn show() -> ApiResult {
    Ok(data(view().await?))
}

/// A JSON object body with only `allowed` keys.
fn object(body: &[u8], allowed: &[&str]) -> ApiResult<Map<String, Value>> {
    let Value::Object(map) =
        serde_json::from_slice(body).map_err(|e| ApiError::validation(format!("body: {e}")))?
    else {
        return Err(ApiError::validation("body: must be a JSON object"));
    };
    if let Some(key) = map.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(ApiError::validation(format!(
            "body: unknown field {key}; fields are {}",
            allowed.join(", ")
        )));
    }
    Ok(map)
}

/// `PATCH /vpn`: `address` (the hub's address with the VPN prefix), `listen_port`, `endpoint` (`host:port`, or null
/// for the vpn node's host) and `domain`. A new network must hold every address already given out. The vpn node gets
/// the new state; every other node takes it at its next converge.
async fn update(state: Inject<AppState>, body: Bytes) -> ApiResult<Response> {
    let body = object(&body, &["address", "listen_port", "endpoint", "domain"])?;
    let current = vdb::settings().await?;
    let address = match body.get("address") {
        None => current.address.clone(),
        Some(Value::String(a)) => a
            .parse::<HubAddress>()
            .map_err(|()| {
                ApiError::validation(
                    "The address field must be the hub's IPv4 address with the VPN prefix (8 to 30), such as 10.44.0.1/24.",
                )
            })?
            .to_string(),
        Some(_) => return Err(ApiError::validation("The address field must be a string.")),
    };
    let listen_port = match body.get("listen_port") {
        None => current.listen_port,
        Some(v) => v
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0)
            .ok_or_else(|| ApiError::validation("The listen_port field must be 1 to 65535."))?,
    };
    let endpoint = match body.get("endpoint") {
        None => current.endpoint.clone(),
        Some(Value::Null) => None,
        Some(Value::String(e)) if import::valid_endpoint(e) => Some(e.clone()),
        Some(_) => {
            return Err(ApiError::validation(
                "The endpoint field must be host:port, or null for the vpn node's host.",
            ));
        }
    };
    let domain = match body.get("domain") {
        None => current.domain.clone(),
        Some(Value::String(d)) if zone::valid_name(d) => d.clone(),
        Some(_) => {
            return Err(ApiError::validation(
                "The domain field must be a lowercase DNS name.",
            ));
        }
    };
    let hub: HubAddress = address.parse().expect("checked above");
    transaction(async || {
        if address != current.address {
            let nodes = db::list_nodes(None, usize::MAX >> 1).await?;
            let given = nodes
                .iter()
                .filter(|n| Some(&n.name) != current.hub_node.as_ref())
                .filter_map(|n| Some((n.name.clone(), n.wireguard_ip.as_deref()?.parse().ok()?)))
                .chain(vdb::peers().await?.into_iter().map(|p| (p.name, p.address)));
            for (name, a) in given {
                if !hub.subnet.usable(a) || a == hub.address {
                    return Err(ApiError::conflict(
                        "vpn.address_in_use",
                        format!(
                            "{name} has {a}, which the new network {} cannot keep",
                            hub.subnet
                        ),
                    ));
                }
            }
        }
        vdb::set_settings(
            &address,
            listen_port,
            endpoint.as_deref(),
            &domain,
            Utc::now(),
        )
        .await?;
        Ok(())
    })
    .await?;
    if let Some(h) = current.hub_node.as_deref()
        && db::get_role(h, "vpn").await?.is_some()
    {
        vpn::ensure_address(h)
            .await
            .map_err(|e| ApiError::conflict("vpn.peer_address_taken", e))?;
    }
    let op = vpn::request(&state).await?;
    let mut reply = json!({"data": view().await?});
    if let Some(op) = op {
        reply["meta"] = json!({"vpn_operation": super::operations::view(op)});
    }
    Ok(axum::response::IntoResponse::into_response(Json(reply)))
}

/// `POST /vpn/converge`: sends the vpn node the whole state again.
async fn converge(state: Inject<AppState>) -> ApiResult<Response> {
    match vpn::request(&state).await? {
        Some(op) => Ok(accepted(op)),
        None => Err(ApiError::conflict(
            "vpn.hub_missing",
            "no node holds the vpn role",
        )),
    }
}

/// `POST /vpn/import`: the old Gateway's hub settings, peers and private DNS, once. Nodes Omega already knows (by
/// name) take their address and key; every other old node becomes a hub peer. Closed once the vpn node took a zone
/// from this Gateway, so the import never overwrites live answers.
async fn import_records(body: Bytes) -> ApiResult {
    let body: import::Body =
        serde_json::from_slice(&body).map_err(|e| ApiError::validation(format!("body: {e}")))?;
    let plan = import::plan(&body).map_err(|e| {
        let message = e.split_once(": ").map_or(e.as_str(), |(_, m)| m).to_owned();
        ApiError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "vpn.import_invalid",
            message,
        )
    })?;
    let result = transaction(async || {
        let settings = vdb::settings().await?;
        if settings.converged_at.is_some() {
            return Err(ApiError::conflict(
                "vpn.import_closed",
                "the vpn node already serves this Gateway's zone; the import runs only before the switch",
            ));
        }
        let conflict = |what: String| Err(ApiError::conflict("vpn.import_conflict", what));
        vdb::set_settings(
            &plan.hub_address.to_string(),
            plan.listen_port,
            Some(&plan.endpoint),
            &settings.domain,
            Utc::now(),
        )
        .await?;
        vdb::set_hub_node(Some(&plan.hub_node), Utc::now()).await?;
        vdb::set_imported_domains(&plan.domains).await?;
        vdb::delete_peers().await?;
        let mut matched = Vec::new();
        let mut hub_peers = 0;
        let assignments = plan
            .peers
            .iter()
            .map(|p| (p.name.as_str(), p.address, Some(p.public_key.as_str())))
            .chain([(
                plan.hub_node.as_str(),
                plan.hub_address.address,
                plan.hub_public_key.as_deref(),
            )]);
        for (name, address, key) in assignments {
            if let Some(holder) = vdb::node_by_wireguard_ip(address).await?
                && holder != name
            {
                return conflict(format!("node {holder} already has {address}, which the old Gateway gave {name}"));
            }
            if let Some(k) = key
                && let Some(holder) = sdb::node_by_wireguard_key(k).await?
                && holder != name
            {
                return conflict(format!("node {holder} already has the key the old Gateway recorded for {name}"));
            }
            if db::get_node(name).await?.is_some() {
                vdb::set_wireguard_ip(name, Some(address)).await?;
                if let Some(k) = key {
                    sdb::set_wireguard_key(name, k).await?;
                }
                matched.push(name.to_owned());
            } else if name != plan.hub_node {
                let key = key.expect("every peer has a key");
                vdb::insert_peer(
                    &vdb::Peer {
                        name: name.to_owned(),
                        address,
                        public_key: key.to_owned(),
                    },
                    Utc::now(),
                )
                .await?;
                hub_peers += 1;
            }
        }
        vdb::replace_imported(&plan.records).await?;
        let count = |kind: &str, override_: bool| {
            plan.records
                .iter()
                .filter(|r| r.kind == kind && r.requester.is_empty() != override_)
                .count()
        };
        Ok(json!({
            "hub_node": plan.hub_node,
            "address": plan.hub_address.to_string(),
            "listen_port": plan.listen_port,
            "endpoint": plan.endpoint,
            "nodes_matched": matched,
            "hub_peers": hub_peers,
            "records": count("record", false),
            "suffixes": count("suffix", false),
            "overrides": count("record", true) + count("suffix", true),
            "domains": plan.domains,
            "skipped": plan.skipped,
        }))
    })
    .await?;
    Ok(data(result))
}

#[cfg(test)]
#[path = "vpn_tests.rs"]
mod tests;
