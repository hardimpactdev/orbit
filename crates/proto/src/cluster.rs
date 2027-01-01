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
    ///
    /// Caddy also trusts these sources' forwarded headers, so they name only the Router: never a direct client
    /// (see [`DirectClients`]).
    pub member_sources: Vec<String>,
    /// Source addresses allowed to visit the Router's proxies.
    pub router_sources: Vec<String>,
    pub proxies: Vec<Proxy>,
    /// The direct-HTTPS client policy of each of the node's private sites, by exact domain. A site without an entry
    /// keeps the [`Config::member_sources`] rule. Absent in older configurations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_clients: Vec<DirectClients>,
}

/// The response header that marks a refusal by a site's [`DirectClients`] policy, so a probe can tell it apart from
/// the application's own answers.
pub const DIRECT_ACCESS_HEADER: &str = "x-orbit-direct-access";
/// The value of [`DIRECT_ACCESS_HEADER`] on a refusal.
pub const DIRECT_ACCESS_DENIED: &str = "denied";

/// The clients allowed to reach one private site directly over HTTPS, without the Router.
///
/// Unlike [`Config::member_sources`], this policy fails closed: **an empty `clients` list denies every direct
/// client**, and so does any entry that is not an IP address or CIDR range. Only the site named by `domain` uses it,
/// and these clients are never trusted for forwarded headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectClients {
    /// The site's domain, exactly as its Route names it. A wildcard entry covers only the wildcard site.
    pub domain: String,
    /// IP addresses or CIDR ranges. Empty denies every direct client.
    #[serde(default)]
    pub clients: Vec<String>,
}

impl DirectClients {
    /// The ranges this policy admits: none when the list is empty or any entry is invalid (fail-closed).
    pub fn admitted(&self) -> Vec<String> {
        if self.clients.iter().all(|client| valid_range(client)) {
            self.clients.clone()
        } else {
            Vec::new()
        }
    }
}

/// An IP address, or an address with a prefix length that fits its family.
fn valid_range(range: &str) -> bool {
    let (address, prefix) = match range.split_once('/') {
        Some((address, prefix)) => (address, Some(prefix)),
        None => (range, None),
    };
    let Ok(address) = address.parse::<std::net::IpAddr>() else {
        return false;
    };
    let max = if address.is_ipv4() { 32 } else { 128 };
    prefix.is_none_or(|prefix| {
        prefix.bytes().all(|b| b.is_ascii_digit()) && prefix.parse::<u8>().is_ok_and(|p| p <= max)
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proxy {
    pub domain: String,
    /// The member's HTTPS listener.
    pub upstream: String,
    /// The Route of the domain, for which the Router counts the requests. Absent in older configurations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<i64>,
    /// What the Router presents to clients for the domain in place of a certificate from its own authority. The member's
    /// certificate is checked against the Fleet Root CA all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate: Option<crate::pki::PublicCertificate>,
}

/// Whether a site that proxies to `host` goes to a private production name. Its Caddy then sends that name as Host and TLS
/// server name, and on the Router of the Cluster that serves the name it dials [`Proxy::upstream`] in place of the name's address.
#[must_use]
pub fn is_production_host(tls: bool, host: &str) -> bool {
    tls && host.ends_with(".prod")
}

/// The `http://` or `https://` URL of a proxy site as the node's Caddy takes it: a host and an optional port, no path. The
/// agent dials it, and the Hub judges by it where that leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamUrl {
    pub tls: bool,
    /// A name as it is written, an IPv4 address, or an IPv6 address in brackets.
    pub host: String,
    /// 80 or 443 by default.
    pub port: u16,
}

impl UpstreamUrl {
    /// # Errors
    ///
    /// What Caddy does not take, for the caller's error text.
    pub fn parse(url: &str) -> Result<Self, String> {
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
        Ok(Self { tls, host, port })
    }

    /// The private production name that is the Host and TLS server name ([`is_production_host`]).
    #[must_use]
    pub fn production_host(&self) -> Option<&str> {
        is_production_host(self.tls, &self.host).then_some(&self.host)
    }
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
    /// The HTTP decision the site's direct-client policy must give this Orbit Agent. Without it the probe checks TLS
    /// only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
    /// Which authorities the site's certificate may chain to.
    #[serde(default, skip_serializing_if = "Trust::is_fleet")]
    pub trust: Trust,
    /// SHA-256 of the DER of the one leaf the site has to present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf_sha256: Option<String>,
}

/// The authorities a [`Probe`] trusts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// The Fleet Root CA alone.
    #[default]
    Fleet,
    /// The public authorities that browsers trust, and never the Fleet Root CA.
    Public,
    /// Either: a site that is to present a public certificate, while the node that answers for it changes.
    Either,
}

impl Trust {
    #[must_use]
    pub fn is_fleet(&self) -> bool {
        *self == Self::Fleet
    }
}

/// A direct-client policy decision for one HTTPS request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// The request reaches the site.
    Allowed,
    /// The site's direct-client policy refuses the request.
    Denied,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Probes {
    pub probes: Vec<Probe>,
}

/// An Orbit Agent's answer to `route.cluster_probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeReport {
    pub probed: usize,
    /// The Orbit Agent verifies HTTP [`Access`] decisions and its Caddy enforces [`DirectClients`]. Older Orbit Agents
    /// omit it, so it reads as `false` and Hub refuses direct-HTTPS mode by capability, never by version.
    #[serde(default)]
    pub direct_client_policy: bool,
    /// The Orbit Agent presents a [`PublicCertificate`](crate::pki::PublicCertificate) and verifies [`Probe::trust`] and
    /// [`Probe::leaf_sha256`]. Older Orbit Agents omit it, so it reads as `false`.
    #[serde(default)]
    pub public_certificates: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wildcard_proxy_sends_the_requested_name() {
        let proxy = |domain: &str| Proxy {
            domain: domain.into(),
            upstream: "10.0.0.4:8443".into(),
            route: None,
            certificate: None,
        };
        assert_eq!(proxy("shop.prod").upstream_name(), "shop.prod");
        assert_eq!(proxy("*.prod").upstream_name(), "{http.request.host}");
    }

    #[test]
    fn only_a_tls_upstream_as_written_has_a_production_host() {
        let host = |url: &str| {
            let url = UpstreamUrl::parse(url).unwrap();
            url.production_host().map(str::to_owned)
        };
        for url in ["https://shop.prod", "https://shop.prod:9443"] {
            assert_eq!(host(url).as_deref(), Some("shop.prod"), "{url}");
        }
        for url in [
            "http://shop.prod",
            "https://shop.prod.",
            "https://shop.PROD",
            "https://shop.prod.example.test",
            "https://192.0.2.7",
            "https://[2001:db8::7]",
        ] {
            assert_eq!(host(url), None, "{url}");
        }
    }

    #[test]
    fn a_cluster_config_without_direct_clients_reads_and_writes_as_before() {
        let legacy = serde_json::json!({"member_sources": [], "router_sources": ["10.0.0.1"], "proxies": []});
        let config: Config = serde_json::from_value(legacy.clone()).unwrap();
        assert!(config.member_sources.is_empty());
        assert!(config.direct_clients.is_empty());
        assert_eq!(serde_json::to_value(&config).unwrap(), legacy);
    }

    #[test]
    fn empty_or_invalid_direct_clients_admit_nobody() {
        let policy = |clients: &[&str]| DirectClients {
            domain: "shop.orbit".into(),
            clients: clients.iter().map(|c| (*c).into()).collect(),
        };
        assert!(policy(&[]).admitted().is_empty());
        assert!(policy(&["10.0.0.0/33"]).admitted().is_empty());
        assert!(policy(&["10.0.0.7", "not-an-ip"]).admitted().is_empty());
        assert!(policy(&["10.0.0.7", "10.0.0.0/+8"]).admitted().is_empty());
        assert_eq!(
            policy(&["10.0.0.7", "fd00::/8", "192.168.1.0/24"]).admitted(),
            vec!["10.0.0.7", "fd00::/8", "192.168.1.0/24"]
        );
        let missing: DirectClients =
            serde_json::from_value(serde_json::json!({"domain": "a.orbit"})).unwrap();
        assert!(missing.admitted().is_empty());
    }

    #[test]
    fn an_older_agent_report_lacks_the_direct_client_capability() {
        let old: ProbeReport = serde_json::from_value(serde_json::json!({"probed": 2})).unwrap();
        assert!(!old.direct_client_policy);
        assert!(!old.public_certificates);
    }
}
