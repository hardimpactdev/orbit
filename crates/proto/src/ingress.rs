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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "AuthorizationWire", into = "AuthorizationWire")]
pub struct Authorization {
    pub hub: std::net::SocketAddr,
    pub path: String,
}

/// [`Authorization`] in an order and in an agent's stored sites. An agent from before the rename reads and has stored
/// only `gateway`, and an agent update never re-sends the sites, so the address travels under both names until every
/// fleet's agents write `hub`.
#[derive(Serialize, Deserialize)]
struct AuthorizationWire {
    #[serde(default)]
    hub: Option<std::net::SocketAddr>,
    #[serde(default)]
    gateway: Option<std::net::SocketAddr>,
    path: String,
}

impl TryFrom<AuthorizationWire> for Authorization {
    type Error = &'static str;

    fn try_from(wire: AuthorizationWire) -> Result<Self, Self::Error> {
        Ok(Self {
            hub: wire.hub.or(wire.gateway).ok_or("missing field `hub`")?,
            path: wire.path,
        })
    }
}

impl From<Authorization> for AuthorizationWire {
    fn from(authorization: Authorization) -> Self {
        Self {
            hub: Some(authorization.hub),
            gateway: Some(authorization.hub),
            path: authorization.path,
        }
    }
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Authorization;

    /// Agents and the Hub update one after the other, and an agent keeps its stored sites across its own update.
    #[test]
    fn an_authorization_is_read_under_both_names_and_written_for_older_agents() {
        let authorization = Authorization {
            hub: "10.44.0.7:8080".parse().unwrap(),
            path: "/api/v1/example/authorize".into(),
        };
        let wire = serde_json::to_value(&authorization).unwrap();
        assert_eq!(
            wire,
            json!({"hub": "10.44.0.7:8080", "gateway": "10.44.0.7:8080", "path": "/api/v1/example/authorize"})
        );
        for name in ["hub", "gateway"] {
            let read = json!({name: "10.44.0.7:8080", "path": "/api/v1/example/authorize"});
            assert_eq!(
                serde_json::from_value::<Authorization>(read).unwrap(),
                authorization
            );
        }
        assert_eq!(
            serde_json::from_value::<Authorization>(wire).unwrap(),
            authorization
        );
        assert!(serde_json::from_value::<Authorization>(json!({"path": "/api/v1/x"})).is_err());
    }
}
