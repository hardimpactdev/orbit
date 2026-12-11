//! The Cluster configuration a Node applies to its managed Caddy.
use serde::{Deserialize, Serialize};

/// The lifetime of a private DNS answer in seconds.
pub const DNS_TTL: u32 = 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Configure {
    pub cluster_id: i64,
    pub config: Option<Config>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    /// Source addresses allowed to visit the Node's own private Routes during or after cutover.
    /// Empty allows direct access.
    pub member_sources: Vec<String>,
    /// Source addresses allowed to visit the Router's proxies.
    pub router_sources: Vec<String>,
    pub proxies: Vec<Proxy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proxy {
    pub domain: String,
    /// The member's HTTPS listener.
    pub upstream: String,
}

impl Proxy {
    /// The Host and TLS server name the Router sends the member.
    pub fn upstream_name(&self) -> String {
        if self.domain.starts_with("*.") {
            "{http.request.host}".into()
        } else {
            self.domain.clone()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Probe {
    pub domain: String,
    pub address: String,
    pub allowed_sources: Vec<std::net::IpAddr>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Probes {
    pub probes: Vec<Probe>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_proxy_sends_the_requested_name() {
        let proxy = |domain: &str| Proxy {
            domain: domain.into(),
            upstream: "10.0.0.4:8443".into(),
        };
        assert_eq!(proxy("shop.prod").upstream_name(), "shop.prod");
        assert_eq!(proxy("*.prod").upstream_name(), "{http.request.host}");
    }
}
