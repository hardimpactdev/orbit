//! One Route's site as the Hub sends it, and the upstream address (`dial`) Caddy proxies to.

use serde::{Deserialize, Serialize};

/// One Route on this node. The Hub checked it; [`Site::check`] still refuses anything the node cannot serve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Site {
    pub id: i64,
    pub domain: String,
    pub publication: Publication,
    /// A proxy to this URL (`http://` or `https://`, a host and an optional port). Exactly one of `upstream` and
    /// `release` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
    /// The production Instance whose live release serves the site.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<u64>,
    /// The development Instance an app Route serves. Its upstream is set to the agent's `wake.sock` during sleep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<u64>,
    /// A Hub check that must admit each request before it reaches a private proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization: Option<orbit_proto::ingress::Authorization>,
    /// The only networks whose visitors this private site answers, such as the fleet's WireGuard network. Checked on the
    /// visitor's own address, also behind a front web server on this host or a Cluster Router; a request without one is
    /// refused. A Cluster rule for the site narrows which connections may bring such a visitor, and never widens this.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clients: Vec<String>,
    /// A proxy that exposes only selected paths of a fleet HTTPS service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restricted_proxy: Option<orbit_proto::ingress::RestrictedProxy>,
    /// Varnish HTTP edge caching in front of a public proxy Route on an ingress node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_cache: Option<orbit_proto::ingress::EdgeCache>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Publication {
    /// A certificate from the node's own authority.
    Private,
    /// A certificate from a public ACME authority.
    Public,
}

/// Where Caddy sends a request: `host:port`, or `unix/<path>` for a Unix socket, with TLS to the upstream or not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dial {
    pub address: String,
    #[serde(default)]
    pub tls: bool,
}

impl Dial {
    /// The private production hostname to use for both Host and TLS SNI.
    pub fn production_host(&self) -> Option<&str> {
        let (host, _) = self.address.rsplit_once(':')?;
        orbit_proto::cluster::is_production_host(self.tls, host).then_some(host)
    }

    /// Whether this TLS dial targets an IP literal (which cannot carry a DNS name for SNI).
    pub fn is_tls_ip(&self) -> bool {
        if !self.tls {
            return false;
        }
        let Some((host, _)) = self.address.rsplit_once(':') else {
            return false;
        };
        let host = host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host);
        host.parse::<std::net::IpAddr>().is_ok()
    }

    /// A plain HTTP upstream at `host:port`.
    pub fn http(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            tls: false,
        }
    }

    /// A plain HTTP upstream on a Unix socket.
    pub fn unix(path: &str) -> Self {
        Self::http(format!("unix/{path}"))
    }

    /// The dial of an `http://` or `https://` URL with no path: its host and port, 80 or 443 by default.
    pub fn from_url(url: &str) -> Result<Self, String> {
        let (tls, rest) = match (url.strip_prefix("http://"), url.strip_prefix("https://")) {
            (Some(rest), _) => (false, rest),
            (_, Some(rest)) => (true, rest),
            _ => return Err(format!("{url:?} is not an http or https URL")),
        };
        let (host, port) = match rest.strip_prefix('[') {
            Some(v6) => {
                let (addr, after) = v6
                    .split_once(']')
                    .ok_or_else(|| format!("{url:?} has an open IPv6 bracket"))?;
                let port = match after {
                    "" => None,
                    a => Some(
                        a.strip_prefix(':')
                            .ok_or_else(|| format!("{url:?} has a path"))?,
                    ),
                };
                if addr.is_empty() || !addr.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
                    return Err(format!("{url:?} has an invalid IPv6 address"));
                }
                (format!("[{addr}]"), port)
            }
            None => {
                let (host, port) = match rest.split_once(':') {
                    Some((h, p)) => (h, Some(p)),
                    None => (rest, None),
                };
                let ok = !host.is_empty()
                    && host.len() <= 253
                    && host
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
                if !ok {
                    return Err(format!("{url:?} has an invalid host"));
                }
                (host.to_owned(), port)
            }
        };
        let port = match port {
            None => {
                if tls {
                    443
                } else {
                    80
                }
            }
            Some(p) => p
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| format!("{url:?} has an invalid port"))?,
        };
        Ok(Self {
            address: format!("{host}:{port}"),
            tls,
        })
    }
}

/// A lowercase DNS name of two or more labels, optionally a one-label wildcard (`*.old.test`), as Orbit's `DOMAIN`.
pub fn valid_domain(domain: &str) -> bool {
    let name = domain.strip_prefix("*.").unwrap_or(domain);
    let labels: Vec<&str> = name.split('.').collect();
    domain.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// A CIDR that does not cover every address.
fn is_network(network: &str) -> bool {
    network.split_once('/').is_some_and(|(address, prefix)| {
        let bits = match address.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V4(_)) => 32,
            Ok(std::net::IpAddr::V6(_)) => 128,
            Err(_) => return false,
        };
        prefix.parse::<u8>().is_ok_and(|p| (1..=bits).contains(&p))
    })
}

/// Whether `address` lies in the CIDR `network`.
pub(crate) fn within(network: &str, address: &str) -> bool {
    use std::net::IpAddr;
    let Some((base, prefix)) = network.split_once('/') else {
        return false;
    };
    let (Ok(base), Ok(address), Ok(prefix)) = (
        base.parse::<IpAddr>(),
        address.parse::<IpAddr>(),
        prefix.parse::<u32>(),
    ) else {
        return false;
    };
    match (base, address) {
        (IpAddr::V4(base), IpAddr::V4(address)) if prefix <= 32 => {
            (u32::from(base) ^ u32::from(address))
                .checked_shr(32 - prefix)
                .unwrap_or(0)
                == 0
        }
        (IpAddr::V6(base), IpAddr::V6(address)) if prefix <= 128 => {
            (u128::from(base) ^ u128::from(address))
                .checked_shr(128 - prefix)
                .unwrap_or(0)
                == 0
        }
        _ => false,
    }
}

impl Site {
    /// The Instance whose state (a sleeping swap, a live release) may change this site's upstream.
    pub fn instance(&self) -> Option<u64> {
        self.release.or(self.instance_id)
    }

    /// The development container's IPv4 address, for reserving it before an idle sleep.
    pub fn dev_address(&self, id: u64) -> Option<&str> {
        if self.instance_id != Some(id) {
            return None;
        }
        let address = self
            .upstream
            .as_deref()?
            .strip_prefix("http://")?
            .strip_suffix(":8080")?;
        address.parse::<std::net::Ipv4Addr>().ok().map(|_| address)
    }

    /// Refuses a site the node cannot serve as sent.
    pub fn check(&self) -> Result<(), String> {
        let domain = &self.domain;
        if !valid_domain(domain) {
            return Err(format!("site {domain:?} has an invalid domain"));
        }
        match (&self.upstream, self.release) {
            (Some(url), None) => {
                Dial::from_url(url).map_err(|e| format!("site {domain}: upstream {e}"))?;
            }
            (None, Some(id)) if id > 0 => {}
            _ => {
                return Err(format!(
                    "site {domain} needs either upstream or release, a positive Instance id"
                ));
            }
        }
        if let Some(auth) = &self.authorization
            && (self.publication != Publication::Private
                || self.instance().is_some()
                || auth.hub.ip().is_unspecified()
                || auth.hub.port() == 0
                || !auth.path.starts_with("/api/v1/")
                || !auth
                    .path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/-_".contains(&b)))
        {
            return Err(format!(
                "site {domain}: invalid private Route authorization"
            ));
        }
        if !self.clients.is_empty()
            && (self.publication != Publication::Private
                || self.instance().is_some()
                || !self.clients.iter().all(|network| is_network(network)))
        {
            return Err(format!("site {domain}: invalid client networks"));
        }
        if let Some(policy) = &self.restricted_proxy
            && (self.instance().is_some()
                || self
                    .upstream
                    .as_ref()
                    .is_none_or(|url| !url.starts_with("https://"))
                || !valid_domain(&policy.tls_server_name)
                || policy.tls_server_name.starts_with("*.")
                || policy.paths.is_empty()
                || policy
                    .paths
                    .iter()
                    .any(|path| !path.starts_with('/') || path == "/*"))
        {
            return Err(format!("site {domain}: invalid restricted proxy"));
        }
        if let Some(edge_cache) = &self.edge_cache {
            let token = &edge_cache.purge_token;
            if self.publication != Publication::Public
                || self.domain.starts_with("*.")
                || self.instance().is_some()
                || self.upstream.is_none()
                || self.authorization.is_some()
                || self.restricted_proxy.is_some()
                || token.len() < 16
                || token.len() > 256
                || !token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(format!("site {domain}: invalid edge cache configuration"));
            }
        }
        if let Some(id) = self.instance_id {
            if id == 0 || self.release.is_some() {
                return Err(format!(
                    "site {domain}: instance_id names a development Instance by a positive id"
                ));
            }
            // A sleeping Instance's site proxies to the agent's plain `wake.sock`, over the same transport.
            if self
                .upstream
                .as_deref()
                .is_some_and(|u| !u.starts_with("http://"))
            {
                return Err(format!(
                    "site {domain}: a development Instance's upstream is plain http"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn site(v: serde_json::Value) -> Result<Site, String> {
        let site: Site = serde_json::from_value(v).map_err(|e| e.to_string())?;
        site.check().map(|()| site)
    }

    #[test]
    fn urls_become_dials() {
        assert_eq!(
            Dial::from_url("http://10.0.3.7:8080").unwrap(),
            Dial::http("10.0.3.7:8080")
        );
        assert_eq!(
            Dial::from_url("https://api.example").unwrap(),
            Dial {
                address: "api.example:443".into(),
                tls: true
            }
        );
        assert_eq!(
            Dial::from_url("http://[fd00::1]").unwrap().address,
            "[fd00::1]:80"
        );
        assert_eq!(
            Dial::unix("/run/orbit/wake.sock").address,
            "unix//run/orbit/wake.sock"
        );
        for bad in [
            "ftp://x",
            "http://x/path",
            "http://x:0",
            "http://x:99999",
            "http://a b",
            "http://[zz]",
            "http://",
        ] {
            assert!(Dial::from_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sites_are_checked() {
        let ok = site(
            json!({"id": 1, "domain": "a.orbit", "publication": "private",
            "upstream": "http://127.0.0.1:1", "some_later_field": true}),
        )
        .unwrap();
        assert_eq!(ok.publication, Publication::Private);
        let release =
            site(json!({"id": 9, "domain": "shop.orbit", "publication": "public", "release": 12}))
                .unwrap();
        assert_eq!(release.instance(), Some(12));
        // A field the agent no longer reads (an older Hub's wake handler) is ignored.
        let dev = site(
            json!({"id": 2, "domain": "b.orbit", "publication": "private",
            "upstream": "http://10.0.0.5:8080", "instance_id": 7,
            "wake": {"instance_id": 7, "activation_origin": "http://x"}}),
        )
        .unwrap();
        assert_eq!(dev.instance(), Some(7));
        let cached = site(json!({
            "id": 10, "domain": "shop.example", "publication": "public",
            "upstream": "https://shop.prod",
            "edge_cache": {"purge_token": "0123456789abcdef0123456789abcdef"}
        }))
        .unwrap();
        assert!(cached.edge_cache.is_some());
        for bad in [
            json!({"id": 1, "domain": "a.orbit", "publication": "open", "upstream": "http://x"}),
            json!({"id": 1, "domain": "A.orbit", "publication": "private", "upstream": "http://x"}),
            json!({"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://x\nrespond 1"}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private", "release": 0}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private", "release": 3, "upstream": "http://x"}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private"}),
            json!({"id": 9, "domain": "a.orbit", "publication": "private", "release": 3,
                "instance_id": 3}),
            json!({"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "http://x",
                "instance_id": 0}),
            json!({"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "https://x",
                "instance_id": 7}),
            json!({"id": 1, "domain": "a.orbit", "publication": "private", "upstream": "https://x",
                "edge_cache": {"purge_token": "0123456789abcdef0123456789abcdef"}}),
            json!({"id": 1, "domain": "*.example.com", "publication": "public", "upstream": "https://x",
                "edge_cache": {"purge_token": "0123456789abcdef0123456789abcdef"}}),
            json!({"id": 1, "domain": "shop.example", "publication": "public", "release": 5,
                "edge_cache": {"purge_token": "0123456789abcdef0123456789abcdef"}}),
            json!({"id": 1, "domain": "shop.example", "publication": "public", "upstream": "https://x",
                "edge_cache": {"purge_token": "short"}}),
            json!({"id": 1, "domain": "shop.example", "publication": "public", "upstream": "https://x",
                "edge_cache": {"purge_token": "0123456789abcdef*"}}),
        ] {
            assert!(site(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn domains_follow_orbit_shapes() {
        for good in ["shop.test", "*.old.test", "a-1.b.test"] {
            assert!(valid_domain(good), "{good}");
        }
        for bad in [
            "test",
            "Shop.test",
            "*.test",
            "a..test",
            "-a.test",
            "a.test {",
            "a.*.test",
            "",
        ] {
            assert!(!valid_domain(bad), "{bad}");
        }
    }
}
