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

/// A private Route's Gateway authorization endpoint, called with the original client address.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Authorization {
    pub gateway: std::net::SocketAddr,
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

pub const FORWARDED_PEER_HEADER: &str = "X-Orbit-Forwarded-Peer";
