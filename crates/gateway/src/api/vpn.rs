//! VPN configuration, state, and full convergence.

use axum::{body::Bytes, response::Response};
use chrono::Utc;
use laravel::container::Inject;
use serde::{Deserialize, Deserializer, Serialize};

use super::{Api, ApiError, ApiResult, accepted, data, transaction};
use crate::{
    AppState,
    db::{self, node_settings, vpn as store},
    vpn::{self, HubAddress, import, zone},
};

pub(super) fn routes(route: &mut Api<'_>) {
    route.get("vpn:show", "/vpn", show);
    route.patch("vpn:update", "/vpn", update);
    route.post("vpn:converge", "/vpn/converge", converge);
    route.post("vpn:import", "/vpn/import", import_records);
}

async fn show() -> ApiResult {
    Ok(data(vpn::view().await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    address: Option<String>,
    listen_port: Option<u16>,
    #[serde(default, deserialize_with = "present")]
    endpoint: Option<Option<String>>,
    domain: Option<String>,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> ApiResult<T> {
    serde_json::from_slice(body).map_err(|_| {
        ApiError::validation(
            "body",
            "Expected a JSON object with the documented fields and types.",
        )
    })
}

fn check_address(raw: &str) -> ApiResult<HubAddress> {
    raw.parse::<HubAddress>()
        .ok()
        .filter(|address| vpn::address_matches_network(*address))
        .ok_or_else(|| {
            ApiError::validation(
                "address",
                "Use an IPv4 host address with the prefix of ORBIT_WIREGUARD_CIDR.",
            )
        })
}

fn settings(state: &AppState, address: String) -> store::Settings {
    store::Settings {
        address,
        listen_port: state
            .firewall_ports
            .transport()
            .wireguard
            .expect("Gateway transport always has a WireGuard port")
            .get(),
        endpoint: None,
        domain: state.domain_suffix.to_string(),
        hub_node: None,
        imported_domains: Vec::new(),
        zone_digest: None,
        applied_input: None,
        peer_policy: None,
        converged_at: None,
    }
}

async fn update(state: Inject<AppState>, body: Bytes) -> ApiResult<Response> {
    let patch: Update = parse(&body)?;
    let address = patch.address.as_deref().map(check_address).transpose()?;
    if patch.listen_port == Some(0) {
        return Err(ApiError::validation(
            "listen_port",
            "Use a port from 1 to 65535.",
        ));
    }
    if patch
        .endpoint
        .as_ref()
        .and_then(Option::as_deref)
        .is_some_and(|endpoint| !import::valid_endpoint(endpoint))
    {
        return Err(ApiError::validation("endpoint", "Use host:port or null."));
    }
    if patch
        .domain
        .as_deref()
        .is_some_and(|domain| !zone::valid_name(domain))
    {
        return Err(ApiError::validation("domain", "Use a lowercase DNS name."));
    }
    let claim = vpn::claim(&state).await;
    transaction(async || {
        let mut next = match store::settings().await? {
            Some(current) => current,
            None => settings(
                &state,
                address
                    .ok_or_else(|| ApiError::validation("address", "Specify the hub address."))?
                    .to_string(),
            ),
        };
        if let Some(address) = address {
            let hub = store::active_hub().await?;
            let owner = store::node_by_wireguard_ip(address.address).await?;
            if store::peer_at(&address.address.to_string())
                .await?
                .is_some()
                || owner
                    .as_ref()
                    .is_some_and(|owner| Some(owner) != hub.as_ref())
                || (hub.is_some() && owner != hub)
            {
                return Err(ApiError::conflict(
                    "vpn.address_in_use",
                    "The hub address must belong to the hub Node.",
                ));
            }
            next.address = address.to_string();
        }
        next.listen_port = patch.listen_port.unwrap_or(next.listen_port);
        if let Some(endpoint) = patch.endpoint {
            next.endpoint = endpoint;
        }
        if let Some(domain) = patch.domain {
            next.domain = domain;
        }
        store::set_settings(&next, Utc::now()).await?;
        Ok(())
    })
    .await?;
    drop(claim);
    vpn::refresh(&state).await;
    Ok(axum::response::IntoResponse::into_response(data(
        vpn::view().await?,
    )))
}

async fn converge(state: Inject<AppState>) -> ApiResult<Response> {
    vpn::request(&state).await?.map(accepted).ok_or_else(|| {
        ApiError::conflict(
            "vpn.hub_missing",
            "Configure a VPN and enroll its hub Node.",
        )
    })
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ImportReport {
    pub hub_node: String,
    pub nodes_matched: Vec<String>,
    pub hub_peers: usize,
    pub dns_records: usize,
    pub dns_suffixes: usize,
    pub dns_overrides: usize,
    pub skipped: Vec<String>,
}

async fn import_records(state: Inject<AppState>, body: Bytes) -> ApiResult {
    let body: import::Body = parse(&body)?;
    let plan = import::plan(&body).map_err(|message| {
        ApiError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "vpn.import_invalid",
            message,
        )
    })?;
    if !vpn::address_matches_network(plan.hub_address) {
        return Err(ApiError::validation(
            "hub.address",
            "The source VPN network must match ORBIT_WIREGUARD_CIDR.",
        ));
    }
    let _claim = vpn::claim(&state).await;
    let report = transaction(async || stage(&state, plan).await).await?;
    Ok(data(report))
}

async fn stage(state: &AppState, plan: import::Plan) -> ApiResult<ImportReport> {
    let current = store::settings().await?;
    if current.as_ref().is_some_and(|s| s.converged_at.is_some()) {
        return Err(ApiError::conflict(
            "vpn.import_closed",
            "The VPN has already converged.",
        ));
    }
    if store::active_hub()
        .await?
        .is_some_and(|hub| hub != plan.hub_node)
    {
        return Err(ApiError::conflict(
            "vpn.import_conflict",
            "Another Node already holds the vpn role.",
        ));
    }
    let mut next = current.unwrap_or_else(|| settings(state, plan.hub_address.to_string()));
    next.address = plan.hub_address.to_string();
    next.listen_port = plan.listen_port;
    next.endpoint = Some(plan.endpoint);
    next.hub_node = Some(plan.hub_node.clone());
    next.imported_domains = plan.domains;
    store::set_settings(&next, Utc::now()).await?;
    store::delete_peers().await?;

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
        let conflict = || {
            ApiError::conflict(
                "vpn.import_conflict",
                format!(
                    "The recorded address or public key conflicts with the source entry for {name}."
                ),
            )
        };
        if store::node_by_wireguard_ip(address)
            .await?
            .is_some_and(|owner| owner != name)
        {
            return Err(conflict());
        }
        if let Some(key) = key
            && node_settings::node_by_wireguard_key(key)
                .await?
                .is_some_and(|owner| owner != name)
        {
            return Err(conflict());
        }
        if let Some(node) = db::get_node(name).await? {
            let ip = address.to_string();
            if node
                .wireguard_ip
                .as_ref()
                .is_some_and(|existing| existing != &ip)
                || key
                    .zip(node.wireguard_public_key.as_deref())
                    .is_some_and(|(a, b)| a != b)
                || db::node_removal::claimed(name).await?
            {
                return Err(conflict());
            }
            if node.wireguard_ip.is_none() {
                store::set_wireguard_ip(name, Some(address)).await?;
            }
            if let Some(key) = key.filter(|_| node.wireguard_public_key.is_none()) {
                node_settings::set_wireguard_key(name, key).await?;
            }
            matched.push(name.to_owned());
        } else if let Some(key) = key.filter(|_| name != plan.hub_node) {
            store::insert_peer(
                &store::Peer {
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
    store::replace_imported(&plan.records).await?;
    for route in store::private_routes().await? {
        store::retire_route_answer(&route.domain).await?;
    }
    let count = |kind: &str| {
        plan.records
            .iter()
            .filter(|r| r.kind == kind && r.requester.is_empty())
            .count()
    };
    Ok(ImportReport {
        hub_node: plan.hub_node,
        nodes_matched: matched,
        hub_peers,
        dns_records: count("record"),
        dns_suffixes: count("suffix"),
        dns_overrides: plan
            .records
            .iter()
            .filter(|r| !r.requester.is_empty())
            .count(),
        skipped: plan.skipped,
    })
}

#[cfg(test)]
#[path = "vpn_tests.rs"]
mod tests;
