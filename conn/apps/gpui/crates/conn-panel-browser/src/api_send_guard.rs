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

use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use conn_api_client::{AddressGuard, ApiHeader, ApiRequest};

/// How long resolving the Hub's own names may take before a request goes on with the addresses
/// already known.
const HUB_LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);

/// A path segment that matches any one value, such as `{environment}`.
const ANY: &str = "{}";

/// The segments every Hub API path starts with.
const HUB_API_PREFIX: [&str; 2] = ["api", "v1"];

/// A Hub endpoint whose answer can carry a credential the Hub holds for this node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HubCredentialEndpoint {
    /// The Hub's `operationId` for the endpoint.
    pub operation: &'static str,
    /// The method the Hub serves it at. The bridge refuses the path by every method.
    pub method: &'static str,
    /// The path after [`HUB_API_PREFIX`]; [`ANY`] stands for one path parameter.
    pub path: &'static [&'static str],
}

/// The Hub endpoints whose answers can carry a credential: every endpoint whose documented answer
/// has a credential field, under the Hub's own rule for secret answers
/// (`crates/gateway/src/api/realtime.rs`, `exposes_secret`). The Hub serves each only over HTTP,
/// never as an MCP tool. `api_send_guard_tests` checks this list against `docs/openapi.json`,
/// which `contracts/gateway-inventory` checks against the Hub's route table.
pub const HUB_CREDENTIAL_ENDPOINTS: &[HubCredentialEndpoint] = &[
    // `crates/gateway/src/api/conn.rs`: the held Conn Server session, pending (202) or held (200).
    HubCredentialEndpoint {
        operation: "conn-environment-session",
        method: "GET",
        path: &["conn", "environments", ANY, "session"],
    },
    HubCredentialEndpoint {
        operation: "github-token",
        method: "GET",
        path: &["github", "token"],
    },
    HubCredentialEndpoint {
        operation: "github-app-register",
        method: "GET",
        path: &["github", "app", "register"],
    },
    HubCredentialEndpoint {
        operation: "github-app-callback",
        method: "GET",
        path: &["github", "app", "callback"],
    },
    HubCredentialEndpoint {
        operation: "github-app-webhook-set",
        method: "PUT",
        path: &["github", "app", "webhook"],
    },
    HubCredentialEndpoint {
        operation: "github-app-oauth-set",
        method: "PUT",
        path: &["github", "app", "oauth"],
    },
    HubCredentialEndpoint {
        operation: "github-oauth-start",
        method: "POST",
        path: &["github", "oauth", "start"],
    },
    HubCredentialEndpoint {
        operation: "github-oauth-callback",
        method: "GET",
        path: &["github", "oauth", "callback"],
    },
    HubCredentialEndpoint {
        operation: "github-oauth-disconnect",
        method: "DELETE",
        path: &["github", "oauth"],
    },
    HubCredentialEndpoint {
        operation: "github-personal-auth-set",
        method: "PUT",
        path: &["github", "personal-auth"],
    },
    HubCredentialEndpoint {
        operation: "node-credentials",
        method: "POST",
        path: &["nodes", ANY, "credentials"],
    },
    HubCredentialEndpoint {
        operation: "node-self-enroll",
        method: "POST",
        path: &["nodes", "whoami", "enroll"],
    },
    HubCredentialEndpoint {
        operation: "metrics-credentials",
        method: "GET",
        path: &["metrics", "credentials"],
    },
    HubCredentialEndpoint {
        operation: "realtime-auth",
        method: "POST",
        path: &["realtime", "auth"],
    },
    HubCredentialEndpoint {
        operation: "route-cache-token",
        method: "GET",
        path: &["routes", ANY, "cache", "token"],
    },
];

/// The Hub's names and addresses as this desktop knows them.
pub struct HubIdentity {
    /// Lower-case host names, without a trailing dot.
    names: Vec<String>,
    /// Literal addresses from the configuration plus what the names resolved to.
    addresses: Mutex<HashSet<IpAddr>>,
    /// Whether [`Self::refresh`] resolves the names (off for fixed test identities).
    resolve: bool,
}

impl fmt::Debug for HubIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HubIdentity")
            .field("names", &self.names)
            .finish_non_exhaustive()
    }
}

impl Default for HubIdentity {
    fn default() -> Self {
        Self::from_desktop_config()
    }
}

impl HubIdentity {
    /// The Hub the desktop is configured for, resolving its name on every relayed request.
    #[must_use]
    pub fn from_desktop_config() -> Self {
        let mut hub = Self::from_urls(&[conn_desktop::orbit::gateway::DEFAULT_ORBIT_GATEWAY_URL]);
        hub.resolve = true;
        hub
    }

    /// A Hub known by the hosts of `urls` and by `addresses`, without resolving any name.
    #[must_use]
    pub fn fixed(urls: &[&str], addresses: &[IpAddr]) -> Self {
        let hub = Self::from_urls(urls);
        hub.addresses
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .extend(addresses.iter().map(|ip| ip.to_canonical()));
        hub
    }

    fn from_urls(urls: &[&str]) -> Self {
        let mut names = Vec::new();
        let mut addresses = HashSet::new();
        for url in urls {
            match url::Url::parse(url).ok().as_ref().and_then(url::Url::host) {
                Some(url::Host::Domain(name)) => names.push(normal_name(name)),
                Some(url::Host::Ipv4(ip)) => {
                    addresses.insert(IpAddr::V4(ip));
                }
                Some(url::Host::Ipv6(ip)) => {
                    addresses.insert(IpAddr::V6(ip).to_canonical());
                }
                None => {}
            }
        }
        Self {
            names,
            addresses: Mutex::new(addresses),
            resolve: false,
        }
    }

    /// The name pages should use for the Hub.
    fn display_name(&self) -> &str {
        self.names.first().map_or("the Orbit Hub", String::as_str)
    }

    /// Whether `host` is one of the Hub's names, in any letter case and with or without a
    /// trailing dot.
    #[must_use]
    pub fn is_name(&self, host: &str) -> bool {
        let host = normal_name(host);
        self.names.contains(&host)
    }

    /// Whether `ip` is a known Hub address.
    #[must_use]
    pub fn is_address(&self, ip: IpAddr) -> bool {
        self.addresses
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .contains(&ip.to_canonical())
    }

    /// Adds what the Hub's names resolve to now. Addresses learned earlier stay known.
    pub async fn refresh(&self) {
        if !self.resolve {
            return;
        }
        for name in &self.names {
            let lookup = tokio::net::lookup_host((name.as_str(), 0));
            if let Ok(Ok(found)) = tokio::time::timeout(HUB_LOOKUP_TIMEOUT, lookup).await {
                self.addresses
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .extend(found.map(|addr| addr.ip().to_canonical()));
            }
        }
    }

    /// The relay resolver's check: a host name other than the Hub's own that resolves to a Hub
    /// address is refused before anything is sent.
    #[must_use]
    pub fn address_guard(self: &Arc<Self>) -> AddressGuard {
        let hub = Arc::clone(self);
        Arc::new(move |name: &str, ips: &[IpAddr]| {
            if hub.is_name(name) || !ips.iter().any(|ip| hub.is_address(*ip)) {
                return Ok(());
            }
            log::warn!("api.send refused a host name that resolves to the Orbit Hub");
            Err(format!(
                "{name} resolves to the Orbit Hub. Send Hub requests to {}.",
                hub.display_name()
            ))
        })
    }
}

/// Why the bridge refused to relay a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The refused Hub endpoint's `operationId`.
    pub operation: &'static str,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Conn does not relay the Orbit Hub endpoint {} to a panel: its answer can carry a \
             credential the Hub holds for this Mac.",
            self.operation
        )
    }
}

/// Prepares a relayed request: drops routing headers on a Hub request and refuses a Hub
/// credential endpoint. Nothing is added to the request.
///
/// # Errors
/// Returns the [`Refusal`] for a request to a Hub credential endpoint.
pub async fn screen(request: &mut ApiRequest, hub: &HubIdentity) -> Result<(), Refusal> {
    let Ok(url) = url::Url::parse(request.url.trim()) else {
        // The relay reports the bad URL itself.
        return Ok(());
    };
    hub.refresh().await;
    let to_hub = match url.host() {
        Some(url::Host::Domain(name)) => hub.is_name(name),
        Some(url::Host::Ipv4(ip)) => hub.is_address(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => hub.is_address(IpAddr::V6(ip)),
        None => false,
    };
    // A routing header naming the Hub could steer a proxy there: treat the request as the Hub's.
    if !to_hub && !names_hub_in_routing_headers(&request.headers, hub) {
        return Ok(());
    }
    strip_hub_routing_headers(&mut request.headers);
    match hub_credential_endpoint(url.path()) {
        Some(endpoint) => {
            log::warn!(
                "api.send refused the Orbit Hub credential endpoint {}",
                endpoint.operation
            );
            Err(Refusal {
                operation: endpoint.operation,
            })
        }
        None => Ok(()),
    }
}

/// Drops caller headers that could change where a relayed Hub request is routed or what it
/// claims to come from, so `Host` always comes from the request URL.
pub fn strip_hub_routing_headers(headers: &mut Vec<ApiHeader>) {
    headers.retain(|header| !is_routing_header(&header.name.trim().to_ascii_lowercase()));
}

fn is_routing_header(name: &str) -> bool {
    matches!(
        name,
        "host" | ":authority" | "origin" | "referer" | "forwarded"
    ) || name.starts_with("x-forwarded-")
}

/// Whether a caller routing header names one of the Hub's names or addresses, in any of the
/// forms a proxy reads (`host[:port]`, `[v6]:port`, `Forwarded: host=...`, a URL).
fn names_hub_in_routing_headers(headers: &[ApiHeader], hub: &HubIdentity) -> bool {
    headers
        .iter()
        .filter(|header| is_routing_header(&header.name.trim().to_ascii_lowercase()))
        .flat_map(|header| header.value.split([',', ';', ' ']))
        .map(|part| {
            let part = part.trim().trim_matches('"');
            part.split_once('=')
                .map_or(part, |(_, value)| value.trim_matches('"'))
        })
        .filter(|part| !part.is_empty())
        .any(|part| {
            let authority = if part.contains("://") {
                url::Url::parse(part)
            } else {
                url::Url::parse(&format!("http://{part}"))
            }
            .ok();
            match authority.as_ref().and_then(url::Url::host) {
                Some(url::Host::Domain(name)) => hub.is_name(name),
                Some(url::Host::Ipv4(ip)) => hub.is_address(IpAddr::V4(ip)),
                Some(url::Host::Ipv6(ip)) => hub.is_address(IpAddr::V6(ip)),
                None => false,
            }
        })
}

/// The listed endpoint `path` reaches, for every spelling of it: percent-encoding, letter case,
/// repeated or trailing slashes and dot segments.
#[must_use]
pub fn hub_credential_endpoint(path: &str) -> Option<&'static HubCredentialEndpoint> {
    let decoded = percent_decode(path).to_lowercase();
    let mut segments: Vec<&str> = Vec::new();
    for segment in decoded.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let rest = segments.strip_prefix(&HUB_API_PREFIX[..])?;
    HUB_CREDENTIAL_ENDPOINTS.iter().find(|endpoint| {
        endpoint.path.len() == rest.len()
            && endpoint
                .path
                .iter()
                .zip(rest)
                .all(|(want, got)| *want == ANY || want == got)
    })
}

/// Decodes `%XX` escapes as many times as they nest, keeping invalid escapes as they are.
fn percent_decode(raw: &str) -> String {
    let mut current = raw.to_owned();
    for _ in 0..4 {
        let bytes = current.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            let hex = |offset: usize| {
                bytes
                    .get(index + offset)
                    .and_then(|byte| char::from(*byte).to_digit(16))
            };
            match (bytes[index], hex(1), hex(2)) {
                (b'%', Some(high), Some(low)) => {
                    out.push(u8::try_from(high * 16 + low).unwrap_or(b'%'));
                    index += 3;
                }
                (byte, _, _) => {
                    out.push(byte);
                    index += 1;
                }
            }
        }
        let next = String::from_utf8_lossy(&out).into_owned();
        if next == current {
            break;
        }
        current = next;
    }
    current
}

/// A host name in lower case without trailing dots.
fn normal_name(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

#[cfg(test)]
#[path = "api_send_guard_tests.rs"]
mod tests;
