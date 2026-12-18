//! What `POST /api/send` refuses before it relays a panel's request.
//!
//! This Mac is an authorized Orbit node, so the Orbit Hub answers it with credentials it holds
//! for this node: held Conn Server sessions, GitHub tokens, enrollment and service credentials.
//! The bridge relays a panel's request as the panel wrote it and adds nothing of its own. It
//! refuses only a request that would bring one of those answers back to the page:
//!
//! - a request to a Hub endpoint in [`HUB_CREDENTIAL_ENDPOINTS`], by any method and any spelling
//!   of its path, when the Hub is addressed by one of its names (any letter case, with or without
//!   a trailing dot) or one of its addresses;
//! - any request to a host name other than the Hub's own that resolves to a Hub address. The
//!   relay's resolver checks this right before it connects, so a name cannot change its answer
//!   after the check.
//!
//! The Hub's names and addresses come from the desktop's Hub configuration
//! ([`conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL`]) and what those names resolve to.
//! The relay never follows a redirect, so an answer cannot bounce a request into or out of a Hub
//! endpoint either.
//!
//! The checks themselves are the shared `2P-2` guard in
//! [`conn_desktop::orbit::panels::bridge_guard`], which the iPhone's panel bridge applies too. This module
//! re-exports it and adapts it to the relay's [`ApiRequest`].

use conn_api_client::{ApiHeader, ApiRequest};
use conn_desktop::orbit::panels::bridge_guard::{Screening, is_routing_header, screen_destination};

pub use conn_desktop::orbit::panels::bridge_guard::{
    HUB_CREDENTIAL_ENDPOINTS, HubCredentialEndpoint, HubIdentity, Refusal, hub_credential_endpoint,
};

/// The desktop's Hub identity.
pub trait DesktopHubIdentity {
    /// The Hub the desktop is configured for, resolving its name on every relayed request.
    fn from_desktop_config() -> Self;
}

impl DesktopHubIdentity for HubIdentity {
    fn from_desktop_config() -> Self {
        Self::resolving(&[conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL])
    }
}

/// Prepares a relayed request: drops routing headers on a Hub request and refuses a Hub
/// credential endpoint. Nothing is added to the request.
///
/// # Errors
/// Returns the [`Refusal`] for a request to a Hub credential endpoint.
pub async fn screen(request: &mut ApiRequest, hub: &HubIdentity) -> Result<(), Refusal> {
    let headers = request
        .headers
        .iter()
        .map(|header| (header.name.as_str(), header.value.as_str()));
    match screen_destination(&request.url, headers, hub).await {
        Screening::Elsewhere => Ok(()),
        Screening::Hub(verdict) => {
            strip_hub_routing_headers(&mut request.headers);
            verdict
        }
    }
}

/// Drops caller headers that could change where a relayed Hub request is routed or what it
/// claims to come from, so `Host` always comes from the request URL.
pub fn strip_hub_routing_headers(headers: &mut Vec<ApiHeader>) {
    headers.retain(|header| !is_routing_header(&header.name));
}

#[cfg(test)]
#[path = "api_send_guard_tests.rs"]
mod tests;
