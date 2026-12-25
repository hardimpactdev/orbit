//! Orders for switching proxy targets and checking staged ingress Routes.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Check every hostname through public DNS for the marker installed by this relocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Watch {
    pub names: Vec<String>,
    pub check: Uuid,
}

/// Replace the upstream of one published proxy Route.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Switch {
    pub id: i64,
    pub upstream: String,
}

/// A private Route's Hub authorization endpoint, called with the original client address.
///
/// Written as `hub` only. `gateway` is read too: an earlier Hub sends it, also after a Hub rollback that leaves the
/// newer Agents in place, and an earlier Agent stored its sites with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Authorization {
    #[serde(alias = "gateway")]
    pub hub: std::net::SocketAddr,
    pub path: String,
}

/// A proxy that serves only the given paths and verifies its upstream against the fleet CA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RestrictedProxy {
    /// Caddy paths. A trailing `*` matches the remainder of a path.
    pub paths: Vec<String>,
    /// The hostname of the upstream certificate and HTTP virtual host.
    pub tls_server_name: String,
}

impl RestrictedProxy {
    /// Configures the allowed paths and the upstream's TLS identity.
    #[must_use]
    pub fn new(paths: Vec<String>, tls_server_name: String) -> Self {
        Self {
            paths,
            tls_server_name,
        }
    }
}

/// Varnish overwrites this advisory marker before every origin fetch.
pub const EDGE_REFRESH_HEADER: &str = "X-Orbit-Cache-Refresh";

pub const FORWARDED_PEER_HEADER: &str = "X-Orbit-Forwarded-Peer";

/// Path on a public edge-cached Route where the owning app purges its Varnish entries over HTTPS.
pub const EDGE_CACHE_PURGE_PATH: &str = "/_orbit/edge-cache/purge";

/// Header carrying the per-Route secret token on `POST /_orbit/edge-cache/purge`.
pub const EDGE_CACHE_PURGE_TOKEN_HEADER: &str = "X-Orbit-Cache-Purge-Token";

/// Loopback-only header Caddy and the agent set when forwarding an authorized purge to Varnish.
/// Untrusted client requests have this header stripped before reaching Varnish.
pub const EDGE_CACHE_INTERNAL_PURGE_HEADER: &str = "X-Orbit-Internal-Purge";

/// Header naming the Route domain whose Varnish xkey namespace a purge targets.
pub const EDGE_CACHE_SITE_HEADER: &str = "X-Orbit-Cache-Site";

/// Varnish edge caching configuration delivered to an ingress node's Caddy for one public proxy Route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeCache {
    /// Per-Route secret token authorizing HTTPS `POST /_orbit/edge-cache/purge` requests
    /// scoped strictly to this Route's domain.
    pub purge_token: String,
}

/// Order to purge cached Varnish objects for one Route domain on an ingress node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachePurge {
    pub domain: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    #[serde(default)]
    pub soft: bool,
}
