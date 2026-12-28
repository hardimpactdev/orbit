//! The `2P-2` panel bridge guard Conn Desktop and the iPhone share.
//!
//! A Conn device is an authorized Orbit node, so the Orbit Hub answers it with credentials it
//! holds for this node: held Conn Server sessions, GitHub tokens, enrollment and service
//! credentials. A panel bridge relays a panel's request as the panel wrote it and adds nothing of
//! its own. This module holds the pure checks every bridge applies before it relays:
//!
//! - **Grant and registration** ([`check_binding`]): the panel's registration holds the
//!   [`CAPABILITY_API_SEND`] switch, names the numeric `orbitProjectId` of its source Project, the
//!   page still runs the route the registration selects, that route is at the registered origin,
//!   and the page's committed origin is exactly that origin.
//! - **Destination** ([`screen_destination`]): a request to a Hub endpoint in
//!   [`HUB_CREDENTIAL_ENDPOINTS`] is refused by any method and any spelling of its path, when the
//!   Hub is addressed by one of its names (any letter case, with or without a trailing dot), one of
//!   its addresses, or a routing header naming either.
//! - **Hub address** ([`HubIdentity::address_guard`]): a host name other than the Hub's own that
//!   resolves to a Hub address is refused right before the connection is made, so a name cannot
//!   change its answer after the check.
//! - **Redirects** ([`bridge_redirect_policy`]): a relay never follows a redirect, so an answer
//!   cannot bounce a request into or out of a Hub endpoint.
//!
//! The Hub's names and addresses come from the client's Hub configuration
//! ([`crate::hub::DEFAULT_ORBIT_HUB_URL`] and the Hub the environment names), the host the Hub also
//! still answers at ([`FORMER_HUB_HOST`]) and what those names resolve to.

use std::collections::HashSet;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{OrbitPanelDescriptor, panel_url_origin};

/// The one bridge switch. Older capability names grant nothing.
pub const CAPABILITY_API_SEND: &str = "api.send";

/// How long resolving the Hub's own names may take before a request goes on with the addresses
/// already known.
const HUB_LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);

/// A path segment that matches any one value, such as `{environment}`.
const ANY: &str = "{}";

/// The host the Hub had before [`crate::hub::DEFAULT_ORBIT_HUB_URL`]. Every Hub still answers there, so every
/// [`HubIdentity`] knows it, whatever it is configured with and whatever resolves. Conn sends nothing there itself: this
/// only keeps a panel's request to it under the same checks. It goes when the Hub stops answering at it.
pub const FORMER_HUB_HOST: &str = "gateway.orbit";

/// The segments every Hub API path starts with.
const HUB_API_PREFIX: [&str; 2] = ["api", "v1"];

/// A Hub endpoint whose answer can carry a credential the Hub holds for this node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HubCredentialEndpoint {
    /// The Hub's `operationId` for the endpoint.
    pub operation: &'static str,
    /// The method the Hub serves it at. The bridge refuses the path by every method.
    pub method: &'static str,
    /// The path after the `api/v1` prefix; `{}` stands for one path parameter.
    pub path: &'static [&'static str],
}

/// The Hub endpoints whose answers can carry a credential: every endpoint whose documented answer
/// has a credential field, under the Hub's own rule for secret answers
/// (`crates/hub/src/api/realtime.rs`, `exposes_secret`). The Hub serves each only over HTTP,
/// never as an MCP tool. Conn Desktop's `api_send_guard_tests` checks this list against
/// `docs/openapi.json`, which `contracts/hub-inventory` checks against the Hub's route table.
pub const HUB_CREDENTIAL_ENDPOINTS: &[HubCredentialEndpoint] = &[
    // `crates/hub/src/api/conn.rs`: the held Conn Server session, pending (202) or held (200).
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
        operation: "node-bus-certificate",
        method: "POST",
        path: &["nodes", "bus-certificate"],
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
    // Device and Remote Control grants are for the native viewer only.
    HubCredentialEndpoint {
        operation: "devices-node-token",
        method: "POST",
        path: &["nodes", ANY, "devices", "token"],
    },
    HubCredentialEndpoint {
        operation: "remote-control-node-token",
        method: "POST",
        path: &["nodes", ANY, "remote-control", "token"],
    },
    HubCredentialEndpoint {
        operation: "remote-control-token",
        method: "POST",
        path: &["instances", ANY, "remote-control", "token"],
    },
];

/// Decides whether a resolved host name may be reached: `Err` carries the message the request
/// fails with. Same shape as `conn_api_client::AddressGuard`.
pub type AddressGuard = Arc<dyn Fn(&str, &[IpAddr]) -> Result<(), String> + Send + Sync>;

/// The Hub's names and addresses as this client knows them.
pub struct HubIdentity {
    /// Lower-case host names, without a trailing dot. [`FORMER_HUB_HOST`] is known beside them.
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
    /// The Hub this process is configured for ([`crate::hub::configured_hub_origin`]) and the
    /// default Hub, resolving their names on every screened request.
    fn default() -> Self {
        Self::configured(crate::hub::configured_hub_origin().as_deref())
    }
}

impl HubIdentity {
    /// The Hub at `origin`, when one is configured, and always the default Hub: a panel may
    /// address either, and this device may be a node of both.
    #[must_use]
    pub fn configured(origin: Option<&str>) -> Self {
        let urls: Vec<&str> = origin
            .into_iter()
            .chain([crate::hub::DEFAULT_ORBIT_HUB_URL])
            .collect();
        Self::resolving(&urls)
    }

    /// A Hub known by the hosts of `urls`, resolving its names on every screened request.
    #[must_use]
    pub fn resolving(urls: &[&str]) -> Self {
        let mut hub = Self::from_urls(urls);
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
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.names.first().map_or("the Orbit Hub", String::as_str)
    }

    /// Whether `host` is one of the Hub's names, [`FORMER_HUB_HOST`] included, in any letter case
    /// and with or without a trailing dot. No lookup is needed.
    #[must_use]
    pub fn is_name(&self, host: &str) -> bool {
        let host = normal_name(host);
        host == FORMER_HUB_HOST || self.names.contains(&host)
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
        for name in self
            .names
            .iter()
            .map(String::as_str)
            .chain([FORMER_HUB_HOST])
        {
            let lookup = tokio::net::lookup_host((name, 0));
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

    fn is_host(&self, host: Option<url::Host<&str>>) -> bool {
        match host {
            Some(url::Host::Domain(name)) => self.is_name(name),
            Some(url::Host::Ipv4(ip)) => self.is_address(IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => self.is_address(IpAddr::V6(ip)),
            None => false,
        }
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

impl std::error::Error for Refusal {}

/// Where [`screen_destination`] found a request going.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screening {
    /// Not the Hub (or an unparsable URL the relay reports itself): relay it as written.
    Elsewhere,
    /// The Hub, by URL host or by a routing header naming it. The relay drops routing headers
    /// ([`is_routing_header`]) and sends it only when this holds `Ok`.
    Hub(Result<(), Refusal>),
}

/// Screens a request by its URL and headers (`(name, value)` pairs) against the Hub. Nothing is
/// added to the request.
pub async fn screen_destination<'a, I>(url: &str, headers: I, hub: &HubIdentity) -> Screening
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let Ok(url) = url::Url::parse(url.trim()) else {
        // The relay reports the bad URL itself.
        return Screening::Elsewhere;
    };
    hub.refresh().await;
    // A routing header naming the Hub could steer a proxy there: treat the request as the Hub's.
    if !hub.is_host(url.host()) && !names_hub_in_routing_headers(headers, hub) {
        return Screening::Elsewhere;
    }
    Screening::Hub(match hub_credential_endpoint(url.path()) {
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
    })
}

/// Whether a caller header named `name` could change where a relayed Hub request is routed or
/// what it claims to come from. A relay drops these from Hub requests, so `Host` always comes
/// from the request URL.
#[must_use]
pub fn is_routing_header(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    matches!(
        name.as_str(),
        "host" | ":authority" | "origin" | "referer" | "forwarded"
    ) || name.starts_with("x-forwarded-")
}

/// Whether a caller routing header names one of the Hub's names or addresses, in any of the
/// forms a proxy reads (`host[:port]`, `[v6]:port`, `Forwarded: host=...`, a URL).
fn names_hub_in_routing_headers<'a>(
    headers: impl IntoIterator<Item = (&'a str, &'a str)>,
    hub: &HubIdentity,
) -> bool {
    headers
        .into_iter()
        .filter(|(name, _)| is_routing_header(name))
        .flat_map(|(_, value)| value.split([',', ';', ' ']))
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
            hub.is_host(authority.as_ref().and_then(url::Url::host))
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

// ─── Grant, registered origin and numeric source ──────────────────────────────────────────────

/// Why a page may not use its panel's bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingRefusal {
    /// The registration does not hold [`CAPABILITY_API_SEND`].
    NotGranted,
    /// The registration names no numeric `orbitProjectId`.
    NoNumericSource,
    /// The page no longer runs the route the registration selects.
    RouteChanged,
    /// The selected route is not at the registered origin (the origin of the default `url`).
    UnregisteredOrigin,
    /// The page's committed origin is not the selected route's origin.
    OriginMismatch,
}

impl fmt::Display for BindingRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotGranted => "This panel's registration does not enable the Conn bridge.",
            Self::NoNumericSource => "This panel's registration names no numeric Orbit Project.",
            Self::RouteChanged => "This panel's selected route changed; reload the panel.",
            Self::UnregisteredOrigin => "This panel's route is not at its registered origin.",
            Self::OriginMismatch => "This page is not at its panel's registered origin.",
        })
    }
}

impl std::error::Error for BindingRefusal {}

/// The registered origin of `panel`: the origin of its default `url`.
#[must_use]
pub fn registered_origin(panel: &OrbitPanelDescriptor) -> Option<String> {
    panel_url_origin(&panel.url)
}

/// Whether `panel`'s registration holds the bridge switch. Only [`CAPABILITY_API_SEND`] counts.
#[must_use]
pub fn bridge_granted(panel: &OrbitPanelDescriptor) -> bool {
    panel
        .capabilities
        .iter()
        .any(|capability| capability == CAPABILITY_API_SEND)
}

/// Binds a page to its panel's bridge: `route` is the route the page was loaded at and
/// `committed_origin` the origin its browser committed. Returns the origin the bridge serves.
///
/// # Errors
/// Returns the first [`BindingRefusal`] that applies, in the order of its variants.
pub fn check_binding(
    panel: &OrbitPanelDescriptor,
    route: &str,
    committed_origin: &str,
) -> Result<String, BindingRefusal> {
    if !bridge_granted(panel) {
        return Err(BindingRefusal::NotGranted);
    }
    if !panel.orbit_project_id.is_some_and(|id| id > 0) {
        return Err(BindingRefusal::NoNumericSource);
    }
    let selected = panel.effective_url();
    if route.trim() != selected {
        return Err(BindingRefusal::RouteChanged);
    }
    let origin = panel_url_origin(selected)
        .filter(|origin| registered_origin(panel).as_deref() == Some(origin.as_str()))
        .ok_or(BindingRefusal::UnregisteredOrigin)?;
    if committed_origin != origin {
        return Err(BindingRefusal::OriginMismatch);
    }
    Ok(origin)
}

// ─── Transport ────────────────────────────────────────────────────────────────────────────────

/// A relay never follows a redirect: a 3xx answer comes back as it is.
#[must_use]
pub fn bridge_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::none()
}

/// The refusal [`HubIdentity::address_guard`] fails a connection with, findable in a
/// `reqwest::Error` source chain with [`is_hub_alias_refusal`].
#[derive(Debug)]
struct HubAliasRefusal(String);

impl fmt::Display for HubAliasRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HubAliasRefusal {}

/// Whether `error` failed because the resolver guard refused a Hub alias.
#[must_use]
pub fn is_hub_alias_refusal(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(error) = current {
        if error.is::<HubAliasRefusal>() {
            return true;
        }
        current = error.source();
    }
    false
}

/// The system resolver, with an [`AddressGuard`] between the answer and the connection.
struct GuardedResolver {
    guard: AddressGuard,
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let guard = Arc::clone(&self.guard);
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let ips: Vec<IpAddr> = addrs.iter().map(SocketAddr::ip).collect();
            guard(&host, &ips).map_err(|refusal| -> Box<dyn std::error::Error + Send + Sync> {
                Box::new(HubAliasRefusal(refusal))
            })?;
            let addrs: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

/// The HTTP client a panel bridge relays with: platform TLS verification, no redirects, no
/// cookie store, no proxy and `hub`'s resolver guard on every name it connects to.
///
/// # Errors
/// Returns the TLS or HTTP client setup failure as text.
pub fn bridge_http_client(hub: &Arc<HubIdentity>) -> Result<reqwest::Client, String> {
    let tls = crate::hub::http_tls_config().map_err(|error| error.to_string())?;
    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .redirect(bridge_redirect_policy())
        .no_proxy()
        .dns_resolver(Arc::new(GuardedResolver {
            guard: hub.address_guard(),
        }))
        .build()
        .map_err(|error| error.to_string())
}

#[cfg(test)]
#[path = "bridge_guard_tests.rs"]
mod tests;
