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
    /// The member or old Orbit HTTPS listener.
    pub upstream: String,
    /// For `*.old.<tld>`, the suffix to append to the first label for upstream Host and SNI.
    pub forward_tld: Option<String>,
}

impl Proxy {
    pub fn upstream_name(&self) -> String {
        match &self.forward_tld {
            Some(tld) => format!("{{http.request.host.labels.2}}.{tld}"),
            None if self.domain.starts_with("*.") => "{http.request.host}".into(),
            None => self.domain.clone(),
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
    fn old_orbit_rewrites_host_and_sni_to_the_original_name() {
        let proxy = Proxy {
            domain: "*.old.test".into(),
            upstream: "192.168.6.20:443".into(),
            forward_tld: Some("test".into()),
        };
        assert_eq!(proxy.upstream_name(), "{http.request.host.labels.2}.test");
    }
}
