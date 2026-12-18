//! VPN configuration, state, and full convergence.

use axum::{body::Bytes, response::Response};
use chrono::Utc;
use laravel::container::Inject;
use serde::{Deserialize, Deserializer};

use super::{Api, ApiError, ApiResult, accepted, data, transaction};
use crate::{
    AppState,
    db::vpn as store,
    vpn::{self, HubAddress, valid_endpoint, zone},
};

pub fn routes(route: &mut Api<'_>) {
    route.get("vpn:show", "/vpn", show);
    route.patch("vpn:update", "/vpn", update);
    route.post("vpn:converge", "/vpn/converge", converge);
}

async fn show(state: Inject<AppState>) -> ApiResult {
    Ok(data(vpn::view(&state).await?))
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
        .is_some_and(|endpoint| !valid_endpoint(endpoint))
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
    // Keep provider I/O outside the SQLite transaction. The hub claim serializes
    // endpoint changes and enrollment in a policy that depends on this path.
    if (patch.endpoint.is_some() || patch.listen_port.is_some())
        && let Some(current) = store::settings().await?
    {
        let endpoint = patch.endpoint.as_ref().unwrap_or(&current.endpoint);
        let port = patch.listen_port.unwrap_or(current.listen_port);
        if endpoint != &current.endpoint || port != current.listen_port {
            for slug in crate::db::extensions::enabled().await? {
                if let Some(extension) = crate::extensions::registry().find(&slug) {
                    extension
                        .prepare_vpn_endpoint(endpoint.as_deref(), port)
                        .await?;
                }
            }
        }
    }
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
        vpn::view(&state).await?,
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

#[cfg(test)]
#[path = "vpn_tests.rs"]
mod tests;
