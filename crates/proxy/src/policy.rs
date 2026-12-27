//! Policy and target validation for [`crate`]: client CIDR filtering, private TLD and
//! non-global IP blocking, upstream parent proxy parsing, and per-client domain allowlists.

use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, RwLock};

/// Default private routing TLDs rejected before DNS lookup.
pub const DEFAULT_PRIVATE_TLDS: &[&str] = &["orbit", "test", "prod"];

/// Non-global IPv4 ranges rejected at the socket boundary (RFC 1122, RFC 1918, RFC 6598,
/// RFC 3927, RFC 6890, RFC 5737, RFC 2544, RFC 5771, broadcast/reserved).
const BLOCKED_V4: &[(u32, u32)] = &[
    // 0.0.0.0/8 (this network)
    (0x0000_0000, 0xFF00_0000),
    // 10.0.0.0/8 (RFC 1918)
    (0x0A00_0000, 0xFF00_0000),
    // 100.64.0.0/10 (CGNAT / RFC 6598)
    (0x6440_0000, 0xFFC0_0000),
    // 127.0.0.0/8 (loopback)
    (0x7F00_0000, 0xFF00_0000),
    // 169.254.0.0/16 (link-local / cloud metadata)
    (0xA9FE_0000, 0xFFFF_0000),
    // 172.16.0.0/12 (RFC 1918)
    (0xAC10_0000, 0xFFF0_0000),
    // 192.0.0.0/24 (IETF protocol assignments)
    (0xC000_0000, 0xFFFF_FF00),
    // 192.0.2.0/24 (TEST-NET-1)
    (0xC000_0200, 0xFFFF_FF00),
    // 192.168.0.0/16 (RFC 1918)
    (0xC0A8_0000, 0xFFFF_0000),
    // 198.18.0.0/15 (benchmarking)
    (0xC612_0000, 0xFFFE_0000),
    // 198.51.100.0/24 (TEST-NET-2)
    (0xC633_6400, 0xFFFF_FF00),
    // 203.0.113.0/24 (TEST-NET-3)
    (0xCB00_7100, 0xFFFF_FF00),
    // 224.0.0.0/4 (multicast)
    (0xE000_0000, 0xF000_0000),
    // 240.0.0.0/4 (reserved + broadcast 255.255.255.255)
    (0xF000_0000, 0xF000_0000),
];

/// An IPv4 network prefix (`<network>/<prefix_len>`) used to restrict proxy clients to a bridge
/// subnet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Ipv4Cidr {
    network: Ipv4Addr,
    prefix_len: u8,
}

impl Ipv4Cidr {
    /// Builds a normalized IPv4 CIDR, masking host bits in `addr`.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidCidr`] when `prefix_len > 32`.
    pub fn new(addr: Ipv4Addr, prefix_len: u8) -> Result<Self, ConfigError> {
        if prefix_len > 32 {
            return Err(ConfigError::InvalidCidr(format!("{addr}/{prefix_len}")));
        }
        let mask = prefix_mask(prefix_len);
        let network = Ipv4Addr::from(u32::from(addr) & mask);
        Ok(Self {
            network,
            prefix_len,
        })
    }

    /// Returns the `/24` subnet containing `addr`.
    pub fn slash_24(addr: Ipv4Addr) -> Self {
        let mask = prefix_mask(24);
        Self {
            network: Ipv4Addr::from(u32::from(addr) & mask),
            prefix_len: 24,
        }
    }

    /// Returns the masked network address.
    pub const fn network(&self) -> Ipv4Addr {
        self.network
    }

    /// Returns the prefix length (`0..=32`).
    pub const fn prefix_len(&self) -> u8 {
        self.prefix_len
    }

    /// Returns `true` when `ip` is an IPv4 address within this subnet. IPv6 addresses always
    /// return `false`.
    pub fn contains(&self, ip: IpAddr) -> bool {
        let IpAddr::V4(v4) = ip else {
            return false;
        };
        let mask = prefix_mask(self.prefix_len);
        (u32::from(v4) & mask) == u32::from(self.network)
    }
}

impl fmt::Display for Ipv4Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix_len)
    }
}

impl FromStr for Ipv4Cidr {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (ip_str, len_str) = s
            .split_once('/')
            .ok_or_else(|| ConfigError::InvalidCidr(s.to_owned()))?;
        let ip: Ipv4Addr = ip_str
            .parse()
            .map_err(|_| ConfigError::InvalidCidr(s.to_owned()))?;
        let prefix_len: u8 = len_str
            .parse()
            .map_err(|_| ConfigError::InvalidCidr(s.to_owned()))?;
        Self::new(ip, prefix_len)
    }
}

fn prefix_mask(prefix_len: u8) -> u32 {
    if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix_len))
    }
}

/// An optional plain HTTP parent proxy (`http://<host>:<port>`) for nested nodes without direct
/// WAN access.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UpstreamProxy {
    host: String,
    port: u16,
}

impl UpstreamProxy {
    /// Parses a plain HTTP parent proxy URL (`http://<host>:<port>`, with optional trailing `/`,
    /// no credentials, no path or query, and port `1..=65535`).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidUpstreamProxy`] when `raw` does not match that form.
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        let invalid = || ConfigError::InvalidUpstreamProxy(raw.to_owned());
        let trimmed = raw.strip_suffix('/').unwrap_or(raw);
        let rest = trimmed.strip_prefix("http://").ok_or_else(invalid)?;
        if rest.contains(['@', '/', '?', '#']) || rest.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(invalid());
        }
        let (host, port_str) = rest.rsplit_once(':').ok_or_else(invalid)?;
        if host.is_empty()
            || host.len() > 253
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        {
            return Err(invalid());
        }
        let port: u16 = port_str
            .parse()
            .ok()
            .filter(|p| *p > 0)
            .ok_or_else(invalid)?;
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }

    /// Returns the parent proxy host (IPv4 literal or hostname).
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Returns the parent proxy TCP port.
    pub const fn port(&self) -> u16 {
        self.port
    }
}

impl fmt::Display for UpstreamProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "http://{}:{}", self.host, self.port)
    }
}

impl FromStr for UpstreamProxy {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Configuration validation error for [`Ipv4Cidr`] and [`UpstreamProxy`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigError {
    /// Invalid IPv4 CIDR string.
    InvalidCidr(String),
    /// Invalid upstream proxy URL.
    InvalidUpstreamProxy(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCidr(v) => write!(f, "invalid IPv4 CIDR: {v}"),
            Self::InvalidUpstreamProxy(v) => {
                write!(
                    f,
                    "invalid upstream proxy (expected http://<host>:<port>): {v}"
                )
            }
        }
    }
}

impl std::error::Error for ConfigError {}

/// Per-container outbound domain policy evaluated before DNS lookup or forwarding.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DomainPolicy {
    /// Allow all non-private public destinations.
    AllowAll,
    /// Allow only destinations whose normalized hostname matches an entry.
    ///
    /// A rule without a leading dot (`"api.github.com"`) matches that exact hostname.
    /// A wildcard (`*.npmjs.org`) matches only subdomains.
    /// A rule with a leading dot (`".npmjs.org"`) matches that domain and any subdomain
    /// (`"npmjs.org"`, `"registry.npmjs.org"`).
    AllowList(Vec<String>),
}

impl DomainPolicy {
    /// Returns `true` when `host` is permitted by this policy.
    pub fn allows(&self, host: &str) -> bool {
        let host = normalize_host(host);
        if host.is_empty() {
            return false;
        }
        match self {
            Self::AllowAll => true,
            Self::AllowList(rules) => rules.iter().any(|rule| domain_matches(&host, rule)),
        }
    }
}

/// Shared in-memory per-Instance policy map.
pub type PolicyMap = Arc<RwLock<HashMap<u64, DomainPolicy>>>;

/// Creates an empty [`PolicyMap`].
pub fn empty_policy_map() -> PolicyMap {
    Arc::new(RwLock::new(HashMap::new()))
}

/// Why a proxy request was rejected by policy or SSRF validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DenyReason {
    /// Peer IP is outside the configured bridge subnet CIDR.
    ClientNotInCidr,
    /// Target hostname belongs to a blocked private TLD or `localhost`.
    PrivateTld,
    /// Target host or resolved IP is a non-global IPv4 address.
    PrivateIp,
    /// Target host is IPv6 or resolved only to IPv6 addresses.
    Ipv6Blocked,
    /// Instance has a [`DomainPolicy::AllowList`] that does not include this target host.
    DomainPolicyDenied,
}

impl DenyReason {
    /// Returns a stable machine-readable reason tag for structured audit logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ClientNotInCidr => "client_not_in_cidr",
            Self::PrivateTld => "private_tld",
            Self::PrivateIp => "private_ip",
            Self::Ipv6Blocked => "ipv6_blocked",
            Self::DomainPolicyDenied => "egress.domain_not_allowed",
        }
    }
}

impl fmt::Display for DenyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalizes a hostname by trimming brackets (for IPv6 literals), trailing dots, and ASCII
/// case-folding to lowercase.
pub fn normalize_host(raw: &str) -> String {
    let trimmed = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    trimmed.trim_end_matches('.').to_ascii_lowercase()
}

/// Returns `true` when `ip` is a globally routable public IPv4 address (not in any blocked
/// private, loopback, CGNAT, link-local, documentation, benchmark, multicast, or reserved range).
pub fn is_global_ipv4(ip: Ipv4Addr) -> bool {
    let bits = u32::from(ip);
    !BLOCKED_V4.iter().any(|(net, mask)| (bits & mask) == *net)
}

/// Returns `true` when `host` is `localhost`, a subdomain of `.localhost`, or matches any of
/// `private_tlds` (either bare `<tld>` or `*.<tld>`).
pub fn is_private_tld(host: &str, private_tlds: &[String]) -> bool {
    let norm = normalize_host(host);
    if norm.is_empty() {
        return true;
    }
    if norm == "localhost" || norm.ends_with(".localhost") {
        return true;
    }
    private_tlds.iter().any(|tld| {
        let tld = tld
            .trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if tld.is_empty() {
            return false;
        }
        norm == tld
            || (norm.len() > tld.len()
                && norm.ends_with(&tld)
                && norm.as_bytes()[norm.len() - tld.len() - 1] == b'.')
    })
}

/// How to handle hosts outside an Instance's domain allow list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DomainMode {
    /// Refuse before DNS resolution.
    Enforce,
    /// Audit the mismatch once the destination passes address validation.
    LogOnly,
}

pub(crate) struct CheckedHost {
    pub literal: Option<Ipv4Addr>,
    pub unlisted: bool,
}

/// Domain mode never changes the literal address or private name checks.
pub(crate) fn check_target_host(
    policy: &DomainPolicy,
    mode: DomainMode,
    raw_host: &str,
    private_tlds: &[String],
) -> Result<CheckedHost, DenyReason> {
    let host = normalize_host(raw_host);
    if host.is_empty() {
        return Err(DenyReason::PrivateTld);
    }

    let unlisted = !policy.allows(&host);
    if unlisted && mode == DomainMode::Enforce {
        return Err(DenyReason::DomainPolicyDenied);
    }

    // Check literal IP addresses first.
    if let Ok(ip) = host.parse::<IpAddr>() {
        match ip {
            IpAddr::V6(_) => return Err(DenyReason::Ipv6Blocked),
            IpAddr::V4(v4) if !is_global_ipv4(v4) => return Err(DenyReason::PrivateIp),
            IpAddr::V4(v4) => {
                return Ok(CheckedHost {
                    literal: Some(v4),
                    unlisted,
                });
            }
        }
    }

    // Reject private TLDs and localhost before any DNS query.
    if is_private_tld(&host, private_tlds) {
        return Err(DenyReason::PrivateTld);
    }

    Ok(CheckedHost {
        literal: None,
        unlisted,
    })
}

/// Validates the result of a single DNS lookup and extracts only globally routable IPv4 socket
/// addresses.
///
/// - If any resolved IPv4 address is non-global, the entire lookup is rejected with
///   [`DenyReason::PrivateIp`] to defeat split-horizon and DNS-rebinding tricks.
/// - IPv6 addresses (`AAAA` records) are never dialed; if a hostname resolves exclusively to IPv6
///   addresses, the lookup is rejected with [`DenyReason::Ipv6Blocked`].
pub(crate) fn filter_resolved_addrs(addrs: &[SocketAddr]) -> Result<Vec<SocketAddr>, DenyReason> {
    let mut allowed_v4 = Vec::new();
    let mut saw_v6 = false;
    for addr in addrs {
        match addr {
            SocketAddr::V4(v4) => {
                if !is_global_ipv4(*v4.ip()) {
                    return Err(DenyReason::PrivateIp);
                }
                allowed_v4.push(*addr);
            }
            SocketAddr::V6(_) => {
                saw_v6 = true;
            }
        }
    }
    if allowed_v4.is_empty() && saw_v6 {
        return Err(DenyReason::Ipv6Blocked);
    }
    Ok(allowed_v4)
}

fn domain_matches(normalized_host: &str, rule: &str) -> bool {
    let rule = rule.trim().trim_end_matches('.').to_ascii_lowercase();
    if rule.is_empty() {
        return false;
    }
    if let Some(suffix) = rule.strip_prefix("*.") {
        return !suffix.is_empty()
            && normalized_host
                .strip_suffix(suffix)
                .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.'));
    }
    if let Some(suffix) = rule.strip_prefix('.') {
        if suffix.is_empty() {
            return false;
        }
        normalized_host == suffix
            || (normalized_host.len() > suffix.len()
                && normalized_host.ends_with(suffix)
                && normalized_host.as_bytes()[normalized_host.len() - suffix.len() - 1] == b'.')
    } else {
        normalized_host == rule
    }
}

/// The agent publishes by atomic rename. Holding the old file open prevents inode reuse.
#[derive(Default)]
pub(crate) struct Loaded {
    revision: u64,
    file: Option<std::fs::File>,
}

impl Loaded {
    /// Select from a single policy snapshot, including the node-wide refusal rule.
    pub(crate) fn policy_for(
        &self,
        policies: &PolicyMap,
        identity: crate::identity::Identity,
    ) -> Option<DomainPolicy> {
        let policies = policies.read().ok()?;
        match identity {
            crate::identity::Identity::Instance(id) => {
                // An explicit empty list authorizes public access. A missing member
                // of a received snapshot has no such grant, even during placement changes.
                policies
                    .get(&id)
                    .cloned()
                    .or_else(|| (self.revision == 0).then_some(DomainPolicy::AllowAll))
            }
            // The agent admitted this container for one image build. No allow list applies to it; the destination checks do.
            crate::identity::Identity::Builder => Some(DomainPolicy::AllowAll),
            _ if policies.values().all(|p| *p == DomainPolicy::AllowAll) => {
                Some(DomainPolicy::AllowAll)
            }
            _ => None,
        }
    }

    pub(crate) fn refresh(
        &mut self,
        directory: &std::path::Path,
        policies: &PolicyMap,
    ) -> std::io::Result<()> {
        use std::{
            fs::File,
            io::{Error, ErrorKind, Read as _},
        };
        let mut file = match File::open(directory.join("egress.json")) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        #[cfg(unix)]
        if let Some(old) = &self.file {
            use std::os::unix::fs::MetadataExt as _;
            let before = old.metadata()?;
            let after = file.metadata()?;
            if (before.dev(), before.ino()) == (after.dev(), after.ino()) {
                return Ok(());
            }
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let snapshot = orbit_proto::egress::Snapshot::decode(&bytes)?;
        if snapshot.revision > self.revision {
            let replacement = snapshot
                .instances
                .into_iter()
                .map(|(id, entry)| {
                    let policy = if entry.allow.is_empty() {
                        DomainPolicy::AllowAll
                    } else {
                        DomainPolicy::AllowList(entry.allow)
                    };
                    (id, policy)
                })
                .collect();
            *policies
                .write()
                .map_err(|_| Error::other("policy lock poisoned"))? = replacement;
            self.revision = snapshot.revision;
        }
        self.file = Some(file);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_tlds() -> Vec<String> {
        DEFAULT_PRIVATE_TLDS
            .iter()
            .map(|t| (*t).to_owned())
            .collect()
    }

    #[test]
    fn ipv4_cidr_parses_masks_and_matches_correctly() {
        let cidr: Ipv4Cidr = "10.253.2.1/24".parse().expect("valid cidr");
        assert_eq!(cidr.to_string(), "10.253.2.0/24");
        assert!(cidr.contains(IpAddr::V4(Ipv4Addr::new(10, 253, 2, 1))));
        assert!(cidr.contains(IpAddr::V4(Ipv4Addr::new(10, 253, 2, 42))));
        assert!(!cidr.contains(IpAddr::V4(Ipv4Addr::new(10, 253, 3, 1))));
        assert!(!cidr.contains(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!cidr.contains("::1".parse().expect("ipv6")));

        assert!("10.253.2.0/33".parse::<Ipv4Cidr>().is_err());
        assert!("10.253.2.0".parse::<Ipv4Cidr>().is_err());
        assert!("::1/64".parse::<Ipv4Cidr>().is_err());
    }

    #[test]
    fn upstream_proxy_parser_validates_plain_http_only() {
        let p = UpstreamProxy::parse("http://10.253.0.1:3128").expect("valid");
        assert_eq!(p.host(), "10.253.0.1");
        assert_eq!(p.port(), 3128);
        assert_eq!(p.to_string(), "http://10.253.0.1:3128");

        let p2 = UpstreamProxy::parse("http://relay.internal:8080/").expect("valid host");
        assert_eq!(p2.host(), "relay.internal");
        assert_eq!(p2.port(), 8080);

        for bad in [
            "",
            "https://10.253.0.1:3128",
            "http://user:pass@10.253.0.1:3128",
            "http://10.253.0.1:3128/path",
            "http://10.253.0.1:3128?q=1",
            "http://10.253.0.1:0",
            "http://10.253.0.1",
            "http://10.253.0.1:3128\nfoo",
        ] {
            assert!(UpstreamProxy::parse(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn global_ipv4_blocks_all_private_and_special_ranges() {
        for blocked in [
            "0.0.0.0",
            "0.255.255.255",
            "10.0.0.1",
            "10.255.255.254",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "192.168.0.1",
            "192.168.255.254",
            "198.18.0.1",
            "198.19.255.254",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            let ip: Ipv4Addr = blocked.parse().expect("valid ipv4");
            assert!(!is_global_ipv4(ip), "{blocked} must be rejected");
        }

        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "9.255.255.255",
            "11.0.0.1",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "140.82.121.4",
            "172.15.255.255",
            "172.32.0.1",
            "192.167.255.255",
            "192.169.0.1",
            "198.17.255.255",
            "198.20.0.1",
            "223.255.255.254",
        ] {
            let ip: Ipv4Addr = allowed.parse().expect("valid ipv4");
            assert!(is_global_ipv4(ip), "{allowed} must be allowed");
        }
    }

    #[test]
    fn private_tlds_and_localhost_rejected_case_insensitively_with_trailing_dots() {
        let tlds = default_tlds();
        for blocked in [
            "app.orbit",
            "APP.ORBIT.",
            "reverb.test",
            "db.internal.prod.",
            "site.test",
            "api.prod",
            "orbit",
            "localhost",
            "sub.localhost.",
        ] {
            assert!(is_private_tld(blocked, &tlds), "{blocked} must be blocked");
        }

        for allowed in [
            "github.com",
            "orbit.com",
            "myorbit.io",
            "testing.example.com",
            "prod.example.org",
            "registry.npmjs.org",
        ] {
            assert!(!is_private_tld(allowed, &tlds), "{allowed} must be allowed");
        }
    }

    #[test]
    fn resolved_addr_filter_drops_aaaa_when_global_v4_present_and_rejects_mixed_private() {
        let dual_stack = vec![
            "[2606:2800:220:1:248:1893:25c8:1946]:443"
                .parse()
                .expect("v6"),
            "93.184.216.34:443".parse().expect("v4"),
        ];
        assert_eq!(
            filter_resolved_addrs(&dual_stack),
            Ok(vec!["93.184.216.34:443".parse().expect("v4")])
        );

        let ipv6_only = vec!["[2606:4700:4700::1111]:443".parse().expect("v6")];
        assert_eq!(
            filter_resolved_addrs(&ipv6_only),
            Err(DenyReason::Ipv6Blocked)
        );

        let rebinding = vec![
            "93.184.216.34:443".parse().expect("v4"),
            "127.0.0.1:443".parse().expect("loopback"),
        ];
        assert_eq!(
            filter_resolved_addrs(&rebinding),
            Err(DenyReason::PrivateIp)
        );
    }

    #[test]
    fn domain_policy_enforces_exact_and_suffix_rules() {
        assert!(DomainPolicy::AllowAll.allows("anything.example.com"));

        let policy = DomainPolicy::AllowList(vec!["api.github.com".into(), ".npmjs.org".into()]);
        assert!(policy.allows("api.github.com"));
        assert!(policy.allows("API.GITHUB.COM."));
        assert!(!policy.allows("raw.github.com"));
        assert!(!policy.allows("evil-api.github.com"));

        assert!(policy.allows("npmjs.org"));
        assert!(policy.allows("registry.npmjs.org"));
        assert!(policy.allows("a.b.npmjs.org."));
        assert!(!policy.allows("evilnpmjs.org"));
    }
}
