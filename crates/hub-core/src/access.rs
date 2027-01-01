//! Who calls, and what the caller may reach.
//!
//! A caller is the node whose WireGuard address the connection comes from. A dev Instance container reaches the Hub
//! through its host's address, so it acts as its host node. A node reaches another node (the serving node) through an
//! access grant (`node_access`).
//!
//! Control-plane authority: only the Hub's serving host (`ORBIT_SERVING_NODE`, the machine the Hub runs on) acts
//! on every node without a grant, even when it holds no role and runs no agent. Node roles, `hub` included, confer
//! none. Hub authority: control-plane authority, or a grant to the Hub node (the serving host); it too reaches
//! every node. Otherwise a grant to the serving node itself is needed.

use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context;
use axum::http::Method;
use ipnet::IpNet;

use crate::AppState;
use crate::db::{self, access as adb};
use crate::node_id::NodeId;

pub mod instance_caller;

/// The node a request acts as, set by the admission middleware for every `/api/v1` handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// Who the node is. Its requests stay its own when it is renamed or moves to another address.
    pub node_id: NodeId,
    /// What the node is called now.
    pub node: String,
    /// `<node_id>`, or `<node_id> instance <id>` for an Instance its node vouches for.
    pub idempotency_scope: String,
    /// Which machine asked, as the message bus counts it: a ticket is only for the one that had the address then.
    pub generation: orbit_bus_proto::directory::Generation,
}

impl From<&Caller> for orbit_extension::Caller {
    fn from(caller: &Caller) -> Self {
        Self::Node {
            id: caller.node_id.to_string(),
            name: caller.node.clone(),
        }
    }
}

/// Canonicalizes a NATS callout's reported socket address for comparison with a signed grant.
pub fn canonical_address(raw: &str) -> Option<IpAddr> {
    let address = raw.trim().parse::<IpAddr>().ok()?.to_canonical();
    (!address.is_unspecified() && !address.is_multicast()).then_some(address)
}

fn unicast_address(address: IpAddr) -> Option<IpAddr> {
    let address = address.to_canonical();
    let local_or_broadcast = match address {
        IpAddr::V4(ip) => ip.is_link_local() || ip.is_broadcast(),
        IpAddr::V6(ip) => ip.is_unicast_link_local(),
    };
    (!address.is_unspecified()
        && !address.is_multicast()
        && !address.is_loopback()
        && !local_or_broadcast)
        .then_some(address)
}

/// The fleet subnet that can supply an authenticated identity to the API and MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireGuardNetwork(IpNet);

/// Local reverse-proxy socket addresses (for example `127.0.0.1` when host Caddy terminates TLS
/// for `https://hub.orbit`) allowed to supply the true WireGuard peer via `X-Forwarded-For`
/// and scheme via `X-Forwarded-Proto`. Empty by default so direct peer calls never trust headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedProxies(Vec<IpAddr>);

/// Request extension inserted when `identify_caller` resolved the peer through a trusted proxy.
#[derive(Debug, Clone, Copy)]
pub struct TrustedProxyForwarded;

impl TrustedProxies {
    pub fn from_env() -> anyhow::Result<Self> {
        match std::env::var("ORBIT_TRUSTED_PROXIES") {
            Ok(value) => Self::parse(&value),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(_) => anyhow::bail!("ORBIT_TRUSTED_PROXIES must be UTF-8"),
        }
    }

    pub fn parse(value: &str) -> anyhow::Result<Self> {
        let mut ips = Vec::new();
        for part in value.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let ip: IpAddr = trimmed
                .parse()
                .with_context(|| format!("ORBIT_TRUSTED_PROXIES contains invalid IP: {trimmed}"))?;
            ips.push(ip.to_canonical());
        }
        Ok(Self(ips))
    }

    pub fn configured() -> Self {
        laravel::config().section::<Self>().clone()
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.0.contains(&ip)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn addresses(&self) -> &[IpAddr] {
        &self.0
    }

    /// Resolves the caller IP from a socket peer and HTTP headers.
    /// Returns `(resolved_ip, via_trusted_proxy)`. Fails closed to `0.0.0.0` if a trusted proxy
    /// omits or sends a malformed `X-Forwarded-For` header.
    pub fn resolve_peer(
        &self,
        socket_ip: IpAddr,
        headers: &axum::http::HeaderMap,
    ) -> (IpAddr, bool) {
        if !self.contains(socket_ip) {
            return (socket_ip, false);
        }
        #[expect(clippy::double_ended_iterator_last)]
        let forwarded = headers
            .get_all("x-forwarded-for")
            .iter()
            .last()
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| raw.rsplit(',').next())
            .and_then(|last| last.trim().parse::<IpAddr>().ok())
            .map(|ip| ip.to_canonical())
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        (forwarded, true)
    }
}

pub fn resolve_peer_ip(socket_ip: IpAddr, headers: &axum::http::HeaderMap) -> (IpAddr, bool) {
    TrustedProxies::configured().resolve_peer(socket_ip, headers)
}

/// The DNS names the Hub answers to: `localhost`, `hub.<ORBIT_DOMAIN_SUFFIX>`, the older
/// `gateway.<ORBIT_DOMAIN_SUFFIX>` until every client has moved off it, the private names the zone gives the Hub
/// whatever the suffix ([`crate::vpn_zone::HUB_NAMES`]), the release origin's host and the names in `ORBIT_HUB_HOSTS`.
///
/// A browser sends the name in its address bar as `Host`. A page on another name that DNS rebinding points at the
/// Hub's address is same-origin to the browser, so its requests carry that foreign name. An IP literal cannot be
/// rebound: the page then came from the Hub's own address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubHosts(Vec<String>);

impl Default for HubHosts {
    /// The names of a Hub with the default domain suffix.
    fn default() -> Self {
        Self::for_suffix("orbit")
    }
}

impl HubHosts {
    /// `localhost`, the Hub's names under `domain_suffix` and its fixed private names.
    pub fn for_suffix(domain_suffix: &str) -> Self {
        let suffix = domain_suffix.to_ascii_lowercase();
        let hosts = Self(vec![
            "localhost".to_owned(),
            format!("hub.{suffix}"),
            format!("gateway.{suffix}"),
        ]);
        crate::vpn_zone::HUB_NAMES
            .into_iter()
            .fold(hosts, |hosts, name| hosts.with(name))
    }

    /// The names for `domain_suffix` and those `ORBIT_HUB_HOSTS` adds.
    pub fn from_env(domain_suffix: &str) -> anyhow::Result<Self> {
        let hosts = Self::for_suffix(domain_suffix);
        match std::env::var("ORBIT_HUB_HOSTS") {
            Ok(value) => hosts.with_names(&value),
            Err(std::env::VarError::NotPresent) => Ok(hosts),
            Err(_) => anyhow::bail!("ORBIT_HUB_HOSTS must be UTF-8"),
        }
    }

    /// Adds a comma-separated list of DNS names. A name has no scheme, port or wildcard.
    pub fn with_names(mut self, names: &str) -> anyhow::Result<Self> {
        for name in names.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            anyhow::ensure!(
                is_dns_name(name),
                "ORBIT_HUB_HOSTS contains {name}, which is not a DNS name such as hub.example.com"
            );
            self = self.with(name);
        }
        Ok(self)
    }

    /// Adds one DNS name the Hub is served at.
    #[must_use]
    pub fn with(mut self, name: &str) -> Self {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        if !self.0.contains(&name) {
            self.0.push(name);
        }
        self
    }

    pub fn configured() -> Self {
        laravel::config().section::<Self>().clone()
    }

    /// Whether `authority`, a `Host` header or request authority (`host` or `host:port`), names the Hub.
    pub fn allows(&self, authority: &str) -> bool {
        if authority.contains('@') {
            return false;
        }
        let Ok(authority) = authority.parse::<axum::http::uri::Authority>() else {
            return false;
        };
        let host = authority.host();
        if let Some(v6) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
            return v6.parse::<std::net::Ipv6Addr>().is_ok();
        }
        if host.parse::<std::net::Ipv4Addr>().is_ok() {
            return true;
        }
        let name = host.strip_suffix('.').unwrap_or(host);
        self.0.iter().any(|known| known.eq_ignore_ascii_case(name))
    }
}

fn is_dns_name(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    name.len() <= 253
        && name.parse::<IpAddr>().is_err()
        && name.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl WireGuardNetwork {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::parse(
            &std::env::var("ORBIT_WIREGUARD_CIDR").context("ORBIT_WIREGUARD_CIDR is required")?,
        )
    }

    fn parse(value: &str) -> anyhow::Result<Self> {
        let invalid = "ORBIT_WIREGUARD_CIDR must be a network CIDR with a nonzero prefix, such as 10.44.0.0/24";
        let net: IpNet = value.trim().parse().context(invalid)?;
        anyhow::ensure!(net.prefix_len() != 0 && net == net.trunc(), "{invalid}");
        Ok(Self(net))
    }

    pub fn configured() -> Self {
        *laravel::config().section::<Self>()
    }

    pub fn cidr(self) -> String {
        self.0.to_string()
    }

    pub fn matches_vpn_subnet(self, subnet: ipnet::Ipv4Net) -> bool {
        self.0 == IpNet::V4(subnet)
    }

    pub fn address(self, raw: &str) -> Option<IpAddr> {
        self.peer(raw.trim().parse().ok()?)
    }

    fn peer(self, ip: IpAddr) -> Option<IpAddr> {
        unicast_address(ip).filter(|ip| self.contains(*ip))
    }

    fn contains(self, ip: IpAddr) -> bool {
        if !self.0.contains(&ip) {
            return false;
        }
        // /31 and /32 have only host addresses. Wider IPv4 subnets reserve both ends.
        match self.0 {
            IpNet::V4(net) if net.prefix_len() < 31 => {
                ip != IpAddr::V4(net.network()) && ip != IpAddr::V4(net.broadcast())
            }
            _ => true,
        }
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn testing() -> Self {
        Self::parse("10.44.0.0/24").expect("the test WireGuard subnet is a network CIDR")
    }

    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn testing_peer(peer: IpAddr) -> Self {
        Self(IpNet::from(peer))
    }
}

/// Resolves an HTTP or MCP socket peer within the configured WireGuard network.
pub async fn wireguard_caller(ip: IpAddr) -> db::Result<Option<Caller>> {
    let Some(ip) = WireGuardNetwork::configured().peer(ip) else {
        return Ok(None);
    };
    caller(ip).await
}

/// Looks up a registered peer. The NATS callout uses this to recheck a signed grant's node binding.
pub async fn caller(ip: IpAddr) -> db::Result<Option<Caller>> {
    let ip = ip.to_canonical();
    if ip.is_unspecified() {
        return Ok(None);
    }
    let address = ip.to_string();
    Ok(adb::node_at(&address).await?.map(|peer| Caller {
        generation: db::bus_access::machine_generation(
            peer.wireguard_public_key.as_deref(),
            Some(&address),
            &peer.created_at,
        ),
        node: peer.name,
        // A new node at this address, or with this name, starts a new scope.
        idempotency_scope: peer.id.to_string(),
        node_id: peer.id,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_proxies_resolves_only_configured_loopback_peers_and_fails_closed() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-forwarded-for", "1.2.3.4, 10.44.0.6".parse().unwrap());
        let untrusted = TrustedProxies::default();
        assert_eq!(
            untrusted.resolve_peer(std::net::Ipv4Addr::LOCALHOST.into(), &headers),
            (std::net::Ipv4Addr::LOCALHOST.into(), false)
        );
        let trusted = TrustedProxies::parse("127.0.0.1, ::1").unwrap();
        assert_eq!(
            trusted.resolve_peer(std::net::Ipv4Addr::new(10, 44, 0, 99).into(), &headers),
            (std::net::Ipv4Addr::new(10, 44, 0, 99).into(), false)
        );
        assert_eq!(
            trusted.resolve_peer(std::net::Ipv4Addr::LOCALHOST.into(), &headers),
            (std::net::Ipv4Addr::new(10, 44, 0, 6).into(), true)
        );
        // Missing or invalid X-Forwarded-For from a trusted proxy fails closed to 0.0.0.0.
        let empty = axum::http::HeaderMap::new();
        assert_eq!(
            trusted.resolve_peer(std::net::Ipv4Addr::LOCALHOST.into(), &empty),
            (std::net::Ipv4Addr::UNSPECIFIED.into(), true)
        );
    }

    #[test]
    fn trusted_proxy_uses_only_the_last_forwarded_for_entry() {
        use std::net::Ipv4Addr;

        let trusted = TrustedProxies::parse("127.0.0.1").unwrap();
        let socket = Ipv4Addr::LOCALHOST.into();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("x-orbit-forwarded-peer", "10.44.0.1".parse().unwrap());
        assert_eq!(
            trusted.resolve_peer(socket, &headers),
            (Ipv4Addr::UNSPECIFIED.into(), true)
        );

        headers.append("x-forwarded-for", "10.44.0.2".parse().unwrap());
        headers.append("x-forwarded-for", "10.44.0.3, 10.44.0.4".parse().unwrap());
        assert_eq!(
            trusted.resolve_peer(socket, &headers),
            (Ipv4Addr::new(10, 44, 0, 4).into(), true)
        );

        headers.append("x-forwarded-for", "invalid".parse().unwrap());
        assert_eq!(
            trusted.resolve_peer(socket, &headers),
            (Ipv4Addr::UNSPECIFIED.into(), true)
        );
    }

    #[test]
    fn hub_hosts_allow_configured_names_and_ip_literals_only() {
        let hosts = HubHosts::for_suffix("Orbit")
            .with_names("gw.example.com, Gateway.Example.org.")
            .unwrap();
        for allowed in [
            "hub.orbit",
            "HUB.ORBIT:8080",
            "hub.orbit.",
            "gateway.orbit",
            "GATEWAY.ORBIT:8080",
            "gateway.orbit.",
            "localhost:8080",
            "gw.example.com",
            "gateway.example.org:443",
            "10.44.0.1:8080",
            "127.0.0.1",
            "[::1]:8080",
            "[fd00::1]",
        ] {
            assert!(hosts.allows(allowed), "{allowed}");
        }
        for refused in [
            "attacker.example:8080",
            "hub.orbit.attacker.example",
            "nothub.orbit",
            "evil.hub.orbit",
            "gateway.orbit.attacker.example",
            "notgateway.orbit",
            "evil.gateway.orbit",
            "orbit",
            "10.44.0.1.attacker.example",
            "2130706433",
            "0x7f.0.0.1",
            "127.1",
            "user@gateway.orbit",
            "gateway.orbit@attacker.example",
            "[gateway.orbit]",
            "gateway.orbit:8080:1",
            "gateway.orbit/path",
            "",
        ] {
            assert!(!hosts.allows(refused), "{refused}");
        }
    }

    #[test]
    fn hub_host_names_are_dns_names() {
        for invalid in [
            "https://gateway.example.com",
            "gateway.example.com:8080",
            "*.example.com",
            "10.44.0.1",
            "-bad.example.com",
            "a..b",
        ] {
            assert!(
                HubHosts::default().with_names(invalid).is_err(),
                "{invalid}"
            );
        }
        assert_eq!(
            HubHosts::default().with_names(" , ").unwrap(),
            HubHosts::for_suffix("orbit")
        );
    }

    #[test]
    fn the_wireguard_cidr_must_name_a_network_with_a_prefix() {
        for value in [
            "",
            "10.44.0.7",
            "10.44.0.7/24",
            "10.44.0.0/33",
            "0.0.0.0/0",
            "::/0",
        ] {
            assert!(WireGuardNetwork::parse(value).is_err(), "{value}");
        }
        let network = WireGuardNetwork::parse("10.232.2.0/24").unwrap();
        assert!(network.address("10.232.2.11").is_some());
        assert!(network.address("10.44.0.7").is_none());
    }

    #[test]
    fn documented_registration_examples_use_wireguard_hosts() {
        let add = include_str!("../../../docs/api/node/add.mdx");
        let network = WireGuardNetwork::parse("10.44.0.0/24").unwrap();
        assert!(network.address("10.44.0.1").is_some());
        let examples: Vec<serde_json::Value> = add
            .split("```json\n")
            .skip(1)
            .filter_map(|block| block.split_once("\n```").map(|(body, _)| body))
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        assert_eq!(examples.len(), 2, "operator and managed node examples");
        let [operator, managed] = examples.as_slice() else {
            unreachable!();
        };
        for example in [operator, managed] {
            assert!(
                network
                    .address(example["wireguard_ip"].as_str().unwrap())
                    .is_some()
            );
        }
        assert_eq!(operator["agent"], false);
        assert_eq!(operator["platform"], "macos");
        assert_eq!(managed["name"], "app-dev");
    }

    #[test]
    fn special_addresses_are_invalid_even_before_the_subnet_check() {
        for address in [
            "0.0.0.0",
            "127.0.0.1",
            "169.254.1.2",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(
                unicast_address(address.parse().unwrap()).is_none(),
                "{address}"
            );
        }
    }
}

/// Whether `node` acts on every node without a grant: only the serving host (`ORBIT_SERVING_NODE`). Node roles,
/// including `hub`, confer no Hub authority.
pub async fn has_control_plane_authority(state: &AppState, node: &str) -> db::Result<bool> {
    Ok(state.serving_node.as_deref() == Some(node))
}

/// The node a grant must name to reach the Hub itself: the serving host (`ORBIT_SERVING_NODE`), even when it
/// holds no role and runs no agent. `None` when the Hub has no serving host configured.
pub async fn hub_node(state: &AppState) -> db::Result<Option<String>> {
    Ok(state.serving_node.as_deref().map(str::to_owned))
}

/// Whether `consumer` reaches the Hub, and through it every node.
pub async fn has_hub_authority(state: &AppState, consumer: &str) -> db::Result<bool> {
    if has_control_plane_authority(state, consumer).await? {
        return Ok(true);
    }
    match hub_node(state).await? {
        Some(hub) => adb::has_grant(consumer, &hub).await,
        None => Ok(false),
    }
}

/// What a request acts on, which decides the grant it needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope<'a> {
    /// The Hub itself: Hub authority.
    Hub,
    /// Fleet trust and API discovery: any authenticated peer.
    Peer,
    /// A collection read: any access.
    Collection,
    /// One node, named in the path: a grant to it.
    Node(String),
    /// Nodes resolved from the action's inputs or records: a grant to each.
    Nodes(&'a [&'a str]),
    /// One Instance: a grant to the node it lives on.
    Instance(i64),
    /// A Project-scoped extension route requires access to a node hosting one of its Instances.
    Project(String),
    /// A hold Operation can be read by the consumer that started it.
    Operation(uuid::Uuid),
    /// One deployment: what its Instance needs.
    Deployment(i64),
    /// One Conn environment: its own node or a consumer with a direct grant to it.
    Conn(String),
}

/// The top-level collections a `GET` lists.
const COLLECTIONS: &[&str] = &[
    "nodes",
    "instances",
    "projects",
    "egress",
    "operations",
    // Its handler limits it to the Processes that the caller may read.
    "processes",
    "routes",
    "schedules",
    "tools",
    "firewall-rules",
    "database-servers",
    "database-connections",
    // Its handler limits it to the Instances that the caller may read.
    "deployments",
];

/// Access needed for the matched API route. Changing grants, issuing NATS credentials, changing a node's settings
/// through their own route, switching its firewall access, retiring its `ufw`, assigning or removing roles,
/// removing a node and moving resources across nodes require Hub authority: a grant to one node does not decide
/// that node's place in the fleet. An action whose targets depend on validated inputs or records also admits a
/// `Scope::Nodes` before using those targets.
pub fn scope(method: &Method, route: &str, params: &[(String, String)]) -> Scope<'static> {
    let path = route.strip_prefix("/api/v1/").unwrap_or(route);
    let param = |name| {
        params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    match path {
        "ca/root" | "openapi.json" | "nodes/whoami"
            if matches!(*method, Method::GET | Method::HEAD) =>
        {
            Scope::Peer
        }
        "nodes/whoami/enroll" | "nodes/bus-certificate" if *method == Method::POST => Scope::Peer,
        collection
            if matches!(*method, Method::GET | Method::HEAD)
                && COLLECTIONS.contains(&collection) =>
        {
            Scope::Collection
        }
        "nodes/converge" | "nodes/{node}/roles" if method == Method::POST => Scope::Hub,
        "nodes/{node}" | "nodes/{node}/agent" | "nodes/{node}/roles/{role}"
            if *method == Method::DELETE =>
        {
            Scope::Hub
        }
        // A command in a container acts for the Hub, not for the container's node, and so does the run that has it.
        "instances/{instance}/exec"
        | "schedule-runs/{run}/complete"
        | "schedule-runs/{run}/publish"
        | "schedule-runs/{run}/repair"
        | "instances/{instance}/replicas"
        | "instances/{instance}/transfer"
        | "nodes/{node}/access/{consumer}"
        | "nodes/{node}/credentials"
        | "nodes/{node}/settings"
        | "nodes/{node}/roles/{role}/relocate" => Scope::Hub,
        // Its preview needs the node alone. The switch decides who in the fleet still reaches it.
        "nodes/{node}/firewall-access" if *method == Method::PUT => Scope::Hub,
        // It decides which rules on the node stop applying, and who in the fleet reaches it then.
        "nodes/{node}/ufw/retire" => Scope::Hub,
        "operations/{id}" if matches!(*method, Method::GET | Method::HEAD) => param("id")
            .and_then(|id| id.parse().ok())
            .map_or(Scope::Hub, Scope::Operation),
        "deployments/{deployment}" if matches!(*method, Method::GET | Method::HEAD) => {
            param("deployment")
                .and_then(|id| id.parse().ok())
                .map_or(Scope::Hub, Scope::Deployment)
        }
        // The Dashboard holds only what the caller reaches: the handler resolves that once for all of its sources.
        "insights/dashboard" if matches!(*method, Method::GET | Method::HEAD) => Scope::Collection,
        // So does the read of the requests to Routes, which holds only the Routes that the caller reaches.
        "insights/routes" if matches!(*method, Method::GET | Method::HEAD) => Scope::Collection,
        // And the read of the runs of schedules, which holds only the schedules that the caller reaches.
        "insights/schedules" if matches!(*method, Method::GET | Method::HEAD) => Scope::Collection,
        // And the read of the database servers, which holds only those on the nodes that the caller reaches.
        "insights/databases" if matches!(*method, Method::GET | Method::HEAD) => Scope::Collection,
        // And the read of Processes over time, which holds only the Processes that the caller reaches.
        "insights/processes" if matches!(*method, Method::GET | Method::HEAD) => Scope::Collection,
        // And the read of pull requests over time, which holds only the repositories of the Projects that the caller reaches.
        "insights/pull-requests" if matches!(*method, Method::GET | Method::HEAD) => {
            Scope::Collection
        }
        // And the two reads of CI jobs, which hold only the repositories of the Projects that the caller reaches.
        "ci/jobs" | "insights/ci" if matches!(*method, Method::GET | Method::HEAD) => {
            Scope::Collection
        }
        // Nobody else may list all commands (`activity:list`), and a part of their counts would tell of the rest.
        "insights/activity" => Scope::Hub,
        // A host name names no Instance before the lookup: admission needs any access, then the handler checks the
        // resolved Instance's own scope.
        "instances/resolve" if matches!(*method, Method::GET | Method::HEAD) => Scope::Collection,
        // An environment ID names no Instance before the lookup either: the handler checks the Instance that holds it.
        "project-destinations/resolve" if matches!(*method, Method::GET | Method::HEAD) => {
            Scope::Collection
        }
        // A captured origin names no Project or Instance before the lookup: admission needs any access, then the
        // handler checks the resolved Project and Instance in its read transaction. Only POST: no GET or HEAD rule.
        "annotations/resolve-target" if *method == Method::POST => Scope::Collection,
        // Hub annotations belong to a thread of a Conn environment named in the body or query, not the path:
        // admission needs any access, then the handler checks the environment's direct access edge, the resolved or
        // stored destination Project, and filters every row by its owner thread.
        "annotations" if matches!(*method, Method::GET | Method::HEAD | Method::POST) => {
            Scope::Collection
        }
        "annotations/{annotation}/claim"
        | "annotations/{annotation}/reassign"
        | "annotations/{annotation}/complete"
        | "annotations/{annotation}/release"
            if *method == Method::POST =>
        {
            Scope::Collection
        }
        "annotations/{annotation}" if matches!(*method, Method::DELETE | Method::PATCH) => {
            Scope::Collection
        }
        "annotations/{annotation}/screenshot"
            if matches!(*method, Method::GET | Method::HEAD | Method::PUT) =>
        {
            Scope::Collection
        }
        // The bulk sync snapshot holds only what the caller reaches: the handler filters every row by the caller's own
        // node and grants, so admission needs only an authenticated peer.
        "project-sync" if matches!(*method, Method::GET | Method::HEAD) => Scope::Peer,
        // Only a vouched Instance gets an answer, and it holds the Macs its host has a direct grant to.
        "devices/nodes" if matches!(*method, Method::GET | Method::HEAD) => Scope::Peer,
        "conn/environments" if *method == Method::POST => Scope::Peer,
        "conn/environments/{environment}" if *method == Method::DELETE => Scope::Peer,
        // Thread filings act on one environment: admission needs its serving node, and the handler also checks the
        // destination Project of a filing ([`thread_filing_access`]).
        "conn/environments/{environment}/session"
        | "conn/environments/{environment}/thread-filings"
        | "conn/environments/{environment}/thread-filings/{thread}" => param("environment")
            .cloned()
            .map_or(Scope::Hub, Scope::Conn),
        // Profiles sync one user's devices. Listing and creating them is fleet administration; a device reads its own
        // binding and its bound profile, which the `conn` extension checks against the caller.
        "conn/profiles" => Scope::Hub,
        "conn/me" | "conn/me/profile" | "conn/profiles/{profile}/settings" => Scope::Collection,
        path if path.starts_with("nodes/{node}") => {
            param("node").cloned().map_or(Scope::Hub, Scope::Node)
        }
        path if path.starts_with("instances/{instance}") => param("instance")
            .and_then(|id| id.parse().ok())
            .map_or(Scope::Hub, Scope::Instance),
        _ => Scope::Hub,
    }
}

/// A session belongs to its consumer until the direct grant to the serving node ends.
pub async fn allows(consumer: &str, serving: &str) -> db::Result<bool> {
    if consumer == serving {
        return Ok(true);
    }
    adb::has_grant(consumer, serving).await
}

/// Whether `consumer` may read or change the thread filings of Conn environment `environment`.
#[derive(Debug, PartialEq, Eq)]
pub enum EnvironmentAccess {
    /// No Instance or host Node registers `environment`: refused whoever asks.
    Missing,
    /// The environment exists; `consumer` lacks the direct grant to its serving node.
    Refused { serving: String },
    /// `consumer` is the serving node or holds a direct grant to it.
    Allowed { serving: String },
}

/// The access a thread filing request has to its environment. The environment is resolved in both registries (an
/// Instance's Conn Server and a host Node's), and the same direct access edge as a held session decides: Hub
/// authority alone does not reach another node's threads.
pub async fn thread_filing_access(
    consumer: &str,
    environment: &str,
) -> db::Result<EnvironmentAccess> {
    let Some(serving) = db::conn::serving_node(environment).await? else {
        return Ok(EnvironmentAccess::Missing);
    };
    Ok(if allows(consumer, &serving).await? {
        EnvironmentAccess::Allowed { serving }
    } else {
        EnvironmentAccess::Refused { serving }
    })
}

/// Whether `consumer` reaches Project `project_id`, the destination of a filing: Hub authority, the project's own
/// node, or a node hosting one of its Instances (being that node, or a direct grant to it). A Project with neither needs
/// Hub authority.
pub async fn allows_project(state: &AppState, consumer: &str, project_id: i64) -> db::Result<bool> {
    if has_hub_authority(state, consumer).await? {
        return Ok(true);
    }
    let allowed = db::sql(
        "SELECT EXISTS (
            SELECT 1 FROM (
                SELECT node FROM instances WHERE project_id = ?1
                UNION SELECT node FROM projects WHERE id = ?1 AND node IS NOT NULL
            ) n
            WHERE n.node = (SELECT id FROM nodes WHERE name = ?2)
               OR EXISTS (SELECT 1 FROM node_access a WHERE a.consumer = (SELECT id FROM nodes WHERE name = ?2) AND a.serving = n.node)
        )",
    )?
    .bind(project_id)
    .bind(consumer)
    .scalar::<bool>()
    .await?;
    Ok(allowed.unwrap_or(false))
}

/// Why a caller may not go on: the node it acts as, and the serving node it lacks a grant to (none when the scope has no
/// single serving node).
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub serving: Option<String>,
}

/// Admits `caller` to `scope` by who it is, not by what it is called. An Instance or node that does not exist needs Hub
/// authority, so the handler's 404 reaches only callers who could see it.
pub async fn admit(
    state: &AppState,
    caller: &Caller,
    scope: &Scope<'_>,
) -> db::Result<Result<(), Refused>> {
    if *scope == Scope::Peer {
        return Ok(Ok(()));
    }
    // Conn sessions outlive the request, so admission and revocation use the same direct access edge.
    if let Scope::Conn(environment) = scope
        && let Some(serving) = db::conn::serving_node(environment).await?
    {
        return Ok(if reaches(caller, &serving).await? {
            Ok(())
        } else {
            Err(Refused {
                serving: Some(serving),
            })
        });
    }
    let hub = hub_node(state).await?;
    if let Some(hub) = &hub
        && reaches(caller, hub).await?
    {
        return Ok(Ok(()));
    }
    let serving = match scope {
        Scope::Nodes(nodes) => return require_grants(caller, nodes).await,
        Scope::Collection => {
            return Ok(if adb::holds_any_grant(caller.node_id).await? {
                Ok(())
            } else {
                Err(Refused { serving: None })
            });
        }
        Scope::Project(slug) => {
            let node = db::sql(
                "SELECT (SELECT name FROM nodes WHERE id = i.node),
                    EXISTS (SELECT 1 FROM node_access a WHERE a.consumer = ?2 AND a.serving = i.node) AS allowed
                 FROM instances i JOIN projects p ON p.id = i.project_id WHERE p.slug = ?1
                 ORDER BY allowed DESC, (SELECT name FROM nodes WHERE id = i.node) LIMIT 1",
            )?
            .bind(slug)
            .bind(caller.node_id.to_string())
            .select_one()
            .await?;
            if let Some(node) = node {
                return Ok(if node.try_get::<bool>(1)? {
                    Ok(())
                } else {
                    Err(Refused {
                        serving: Some(node.try_get(0)?),
                    })
                });
            }
            None
        }
        Scope::Operation(id) => {
            // A hold holds its consumer's identity, as its scope is.
            if let Some(op) = db::get_operation(*id).await?
                && op.kind == crate::operations::conn::HOLD
                && op.input["consumer_identity"].as_str() == Some(&caller.idempotency_scope)
                && reaches(caller, &op.node).await?
            {
                return Ok(Ok(()));
            }
            None
        }
        Scope::Deployment(id) => {
            if let Some(instance) = db::deployments::instance_of(*id).await?
                && let Some(instance) = db::instances::get(instance).await?
                && instance_grants(caller, &instance).await?.is_ok()
            {
                return Ok(Ok(()));
            }
            // Naming the Instance's node here would tell that there is such a deployment.
            None
        }
        Scope::Hub | Scope::Conn(_) | Scope::Peer => None,
        Scope::Node(node) => db::get_node(node).await?.map(|n| n.name),
        Scope::Instance(id) => {
            if let Some(i) = db::instances::get(*id).await? {
                return instance_grants(caller, &i).await;
            }
            None
        }
    };
    match serving {
        Some(serving) => require_grants(caller, &[&serving]).await,
        None => Ok(Err(Refused { serving: hub })),
    }
}

/// The nodes whose records `caller` finds in a list that is limited to what it reaches: `None` is every node, and what is on
/// several of them.
pub async fn reached_nodes(
    state: &AppState,
    caller: &Caller,
) -> db::Result<Option<Vec<uuid::Uuid>>> {
    if admit(state, caller, &Scope::Hub).await?.is_ok() {
        return Ok(None);
    }
    let reach = adb::reach(caller.node_id, false).await?;
    Ok(Some(reach.machines.iter().map(|one| one.id).collect()))
}

/// Whose Processes a list for `caller` is limited to ([`db::processes::list_readable`]): `None` has every one.
pub async fn process_reader(state: &AppState, caller: &Caller) -> db::Result<Option<NodeId>> {
    let fleet = admit(state, caller, &Scope::Hub).await?.is_ok();
    Ok((!fleet).then_some(caller.node_id))
}

/// The Routes whose requests `caller` may read, and whether that is all of them ([`adb::routes`]).
pub async fn reached_routes(
    state: &AppState,
    caller: &Caller,
) -> db::Result<(bool, Vec<(orbit_proto::dashboard::routes::Route, String)>)> {
    let fleet = admit(state, caller, &Scope::Hub).await?.is_ok();
    Ok((fleet, adb::routes(caller.node_id, fleet).await?))
}

/// The counted schedules whose runs `caller` may read, and whether that is all of them ([`adb::schedules`]).
pub async fn reached_schedules(
    state: &AppState,
    caller: &Caller,
) -> db::Result<(bool, Vec<adb::Scheduled>)> {
    let fleet = admit(state, caller, &Scope::Hub).await?.is_ok();
    Ok((fleet, adb::schedules(caller.node_id, fleet).await?))
}

/// The measured database servers that `caller` may read, the databases on them, and whether these are all ([`adb::database_servers`]).
pub async fn reached_databases(
    state: &AppState,
    caller: &Caller,
) -> db::Result<(bool, Vec<adb::DatabaseServer>, Vec<adb::ServedDatabase>)> {
    let fleet = admit(state, caller, &Scope::Hub).await?.is_ok();
    let (servers, databases) = adb::database_servers(caller.node_id, fleet).await?;
    Ok((fleet, servers, databases))
}

/// The Processes that `caller` may read, as a list of them has, and whether that is all of them ([`adb::processes`]).
pub async fn reached_processes(
    state: &AppState,
    caller: &Caller,
) -> db::Result<(bool, Vec<adb::ReachedProcess>)> {
    let reader = process_reader(state, caller).await?;
    Ok((reader.is_none(), adb::processes(reader).await?))
}

/// The Projects that `caller` reaches ([`allows_project`]), and whether that is all of them.
pub async fn reached_projects(state: &AppState, caller: &Caller) -> db::Result<(bool, Vec<i64>)> {
    let fleet = admit(state, caller, &Scope::Hub).await?.is_ok();
    Ok((fleet, adb::reach(caller.node_id, fleet).await?.projects))
}

/// Whether `caller` is the node `serving` or holds a grant to it.
async fn reaches(caller: &Caller, serving: &str) -> db::Result<bool> {
    let Some(serving) = db::node_ids::find(serving).await? else {
        return Ok(false);
    };
    Ok(serving == caller.node_id || adb::holds_grant(caller.node_id, serving).await?)
}

/// An Instance needs a grant to each node it is on: its own and that of its worker. Being one of them is none.
/// [`instance_nodes`] says the same of a list.
async fn instance_grants(
    caller: &Caller,
    instance: &db::instances::Instance,
) -> db::Result<Result<(), Refused>> {
    let mut nodes = vec![instance.node.as_str()];
    nodes.extend(instance.worker_node.as_deref());
    require_grants(caller, &nodes).await
}

/// The nodes whose Instances `caller` may read: `None` is every node. An Instance counts when each node it is on does.
pub async fn instance_nodes(
    state: &AppState,
    caller: &Caller,
) -> db::Result<Option<Vec<uuid::Uuid>>> {
    if admit(state, caller, &Scope::Hub).await?.is_ok() {
        return Ok(None);
    }
    Ok(Some(adb::granted(caller.node_id).await?))
}

async fn require_grants(caller: &Caller, nodes: &[&str]) -> db::Result<Result<(), Refused>> {
    for &serving in nodes {
        let granted = match db::node_ids::find(serving).await? {
            Some(serving) => adb::holds_grant(caller.node_id, serving).await?,
            None => false,
        };
        if !granted {
            return Ok(Err(Refused {
                serving: Some(serving.to_owned()),
            }));
        }
    }
    Ok(Ok(()))
}

/// Records the serving host at startup or verifies its existing identity.
pub async fn record_serving(serving: &crate::Serving) -> laravel::Result<()> {
    let address = serving.address.to_string();
    db::transaction(async |_| {
        let holder = adb::node_at(&address).await?.map(|peer| peer.name);
        if holder.is_none() {
            db::address_waits::refuse_held(&address, &serving.node).await?;
        }
        match (db::get_node(&serving.node).await?, holder) {
            (None, None) => {
                adb::insert_operator_node(&serving.node, &address, "linux", chrono::Utc::now())
                    .await?;
                Ok(())
            }
            (Some(_), Some(holder)) if holder == serving.node => Ok(()),
            (_, Some(holder)) => Err(laravel::Error::msg(format!(
                "ORBIT_SERVING_ADDRESS {address} belongs to node {holder}, not {}",
                serving.node
            ))),
            (Some(node), None)
                if node
                    .wireguard_ip
                    .as_deref()
                    .and_then(|ip| WireGuardNetwork::configured().address(ip))
                    .is_none() =>
            {
                adb::set_address(&node.name, Some(&address)).await
            }
            (Some(node), None) => Err(laravel::Error::msg(format!(
                "node {} has WireGuard address {}, not ORBIT_SERVING_ADDRESS {address}",
                node.name,
                node.wireguard_ip.as_deref().unwrap_or("(none)")
            ))),
        }
    })
    .await
}

/// A future a removal hook returns.
pub type HookFuture<'a> = Pin<Box<dyn Future<Output = db::Result<()>> + Send + 'a>>;

/// The access ending for an identity. A node change withdraws sessions on both sides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Revocation<'a> {
    /// One grant ends: the consumer's sessions on `serving` go.
    Grant { serving: &'a str },
    /// The node's identity changes (name, address or key): every session on either side goes, and so do its NATS
    /// connections.
    Identity,
    /// The node is being removed. Like [`Revocation::Identity`], except that an `offline` removal does not contact the
    /// node itself: the sessions its own Conn Server holds die with it and their records go with the node.
    Removal { offline: bool },
}

/// The route budget allows time for the claims, database work and the bounded revocation hooks.
pub const REVOKE_ROUTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Withdraws credentials that can outlive a change to the node or an access grant.
pub trait AccessRemovalHook: Send + Sync {
    /// Record the end of a grant in the same transaction that deletes it.
    fn removed<'a>(&'a self, consumer: &'a str, serving: &'a str) -> HookFuture<'a>;

    /// Finish revocation while the caller still owns the access claim. A failure names each target that still holds
    /// credentials; the targets it does not name are revoked.
    fn revoke<'a>(
        &'a self,
        state: &'a AppState,
        node: &'a str,
        change: Revocation<'a>,
    ) -> RevokeFuture<'a>;
}

/// A future a hook's [`AccessRemovalHook::revoke`] returns.
pub type RevokeFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(), Vec<RevokeFailure>>> + Send + 'a>>;

/// Where a revocation failed: a host Conn Server, an Instance's Conn Server, the NATS server, the message
/// bus, or a host's Remote Control: a Mac, or a node with Terminal on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RevokeTargetKind {
    ConnHost,
    ConnInstance,
    Nats,
    Bus,
    RemoteControl,
}

/// Why a revocation target failed, for clients to branch on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RevokeFailureCode {
    /// The target could not be reached.
    Unreachable,
    /// The target answered and refused, or answered something unusable.
    Rejected,
    /// The target did not answer in time.
    Timeout,
    /// The Hub failed on its own side, such as in its database.
    Internal,
}

/// One target whose credentials are not revoked yet: one entry of `error.details.failures[]`. Its `reason` is a fixed
/// text chosen by kind and code, so it never carries a token, credential, upstream body or URL.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RevokeFailure {
    pub kind: RevokeTargetKind,
    pub serving_node: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<i64>,
    pub code: RevokeFailureCode,
    pub reason: &'static str,
}

impl RevokeFailure {
    pub fn new(
        kind: RevokeTargetKind,
        serving_node: &str,
        instance_id: Option<i64>,
        code: RevokeFailureCode,
    ) -> Self {
        use RevokeFailureCode as C;
        use RevokeTargetKind as K;
        let reason = match (kind, code) {
            (K::ConnHost, C::Unreachable) => "The host Conn Server could not be reached.",
            (K::ConnHost, C::Rejected) => "The host Conn Server refused the revocation.",
            (K::ConnHost, C::Timeout) => "The host Conn Server did not answer in time.",
            (K::ConnInstance, C::Unreachable) => "The Instance's Conn Server could not be reached.",
            (K::ConnInstance, C::Rejected) => "The Instance's Conn Server refused the revocation.",
            (K::ConnInstance, C::Timeout) => "The Instance's Conn Server did not answer in time.",
            (K::Nats, C::Unreachable) => "The NATS server could not be reached.",
            (K::Nats, C::Rejected) => "The NATS server refused to end the connections.",
            (K::Nats, C::Timeout) => "The NATS server did not end the connections in time.",
            (K::Bus, C::Unreachable) => "The message bus could not be reached.",
            (K::Bus, C::Rejected) => "The message bus refused to end the connections.",
            (K::Bus, C::Timeout) => "The message bus did not end the connections in time.",
            (K::RemoteControl, C::Unreachable) => "The host's Remote Control could not be reached.",
            (K::RemoteControl, C::Rejected) => {
                "The host refused to end the Remote Control connections."
            }
            (K::RemoteControl, C::Timeout) => {
                "The host did not end the Remote Control connections in time."
            }
            (_, C::Internal) => "The Hub failed while revoking. See its log.",
        };
        Self {
            kind,
            serving_node: serving_node.to_owned(),
            instance_id,
            code,
            reason,
        }
    }
}

pub type AccessRemovalHooks = Arc<Vec<Arc<dyn AccessRemovalHook>>>;

/// Runs every hook outside the transaction while the caller holds the node access claim. A failure answers 502
/// `node_access.revoke_failed` with `details.failures[]`, one entry per target that still holds credentials.
pub async fn revoke_identity(
    state: &AppState,
    node: &str,
    change: Revocation<'_>,
) -> Result<(), crate::api::ApiError> {
    let mut failures: Vec<RevokeFailure> = Vec::new();
    for failure in futures::future::join_all(
        state
            .access_hooks
            .iter()
            .map(|hook| hook.revoke(state, node, change)),
    )
    .await
    .into_iter()
    .filter_map(Result::err)
    .flatten()
    {
        if !failures.contains(&failure) {
            failures.push(failure);
        }
    }
    if failures.is_empty() {
        return Ok(());
    }
    tracing::warn!(%node, ?change, ?failures, "node identity revocation failed");
    Err(crate::api::ApiError::new(
        axum::http::StatusCode::BAD_GATEWAY,
        "node_access.revoke_failed",
        "Revoking the node's credentials failed. Repeat the request to finish revocation.",
    )
    .with_details(serde_json::json!({ "failures": failures })))
}
