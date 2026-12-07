//! The Gateway's firewall rules: what it checks before it sends a rule to a node, and how it reads the node's answer.
//!
//! - Input in canonical form: [`normalize_port`] (`80:80` is `80`, no leading zeros), [`normalize_source`] (host bits
//!   masked, no `/32` or `/128` on a host), an omitted protocol is `any`. The agent refuses any other form.
//! - [`protected`]: the ports Orbit keeps open on a node. A deny never covers one ([`guard`]); an allow inside one is
//!   Orbit's own access and needs no rule ([`repeats`]).
//! - [`drift`] and [`unmatched`]: a rule compared with the table the agent read back (`firewall.list`).
//! - [`error`]: the agent's `firewall.*` codes as the API's `firewall_rule.*` codes.
//!
//! Ported from the old Rust Gateway (`firewall.rs`: `validated`, `normalize_port`, `normalize_source`, `within`;
//! `firewall_deny.rs`: `guard`, `overlaps`; `firewall_policy.rs`: `order`, `overlap`, `contains`; `firewall_desired.rs`:
//! `protected`) and Orbit's `FirewallPort`, `FirewallSource`, `FirewallProtectedPorts`, `FirewallRuleOrder` and
//! `NodeFirewallRuleCatalog::ownedByRole`, on `main` and branch `feat/gateway-rust-migration` (`e3644ad`) of
//! hardimpactdev/orbit.

use std::net::IpAddr;

use serde::Serialize;
use serde_json::{Value, json};

use crate::db::firewall::{Rule, drift};

/// The longest label, as Orbit.
pub const LABEL_MAX: usize = 255;

/// `FirewallPort::normalize`, then one port for a range of one: `08000:08100` is `8000:8100`, `80:80` is `80`. `None`
/// for a port outside 1 to 65535 or a range that is not ordered.
pub fn normalize_port(port: &str) -> Option<String> {
    let number = |d: &str| {
        (!d.is_empty() && d.len() <= 5 && d.bytes().all(|b| b.is_ascii_digit()))
            .then(|| d.parse::<u32>().ok())
            .flatten()
            .filter(|n| (1..=65_535).contains(n))
    };
    let (start, end) = match port.split_once(':') {
        None => (number(port)?, None),
        Some((a, b)) => (number(a)?, Some(number(b)?)),
    };
    match end {
        None => Some(start.to_string()),
        Some(end) if end == start => Some(start.to_string()),
        Some(end) if end > start => Some(format!("{start}:{end}")),
        Some(_) => None,
    }
}

/// `FirewallSource::normalize`: `any`, a canonical address, or a network with its host bits masked. `None` otherwise.
pub fn normalize_source(source: &str) -> Option<String> {
    if source == "any" {
        return Some(source.to_owned());
    }
    let (address, prefix) = source
        .split_once('/')
        .map_or((source, None), |(a, p)| (a, Some(p)));
    let address: IpAddr = address.parse().ok()?;
    let width: u32 = if address.is_ipv4() { 32 } else { 128 };
    let Some(prefix) = prefix else {
        return Some(address.to_string());
    };
    if prefix.is_empty()
        || prefix.len() > 3
        || (prefix.len() > 1 && prefix.starts_with('0'))
        || !prefix.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let bits: u32 = prefix.parse().ok()?;
    if bits > width {
        return None;
    }
    let network = masked(address, bits);
    Some(if bits == width {
        network.to_string()
    } else {
        format!("{network}/{bits}")
    })
}

fn masked(address: IpAddr, bits: u32) -> IpAddr {
    match address {
        IpAddr::V4(a) => {
            let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
            IpAddr::V4((u32::from(a) & mask).into())
        }
        IpAddr::V6(a) => {
            let mask = u128::MAX.checked_shl(128 - bits).unwrap_or(0);
            IpAddr::V6((u128::from(a) & mask).into())
        }
    }
}

/// `tcp`, `udp` or `any`; an omitted protocol is `any`.
pub fn normalize_protocol(protocol: Option<&str>) -> Option<&'static str> {
    match protocol {
        None | Some("any") => Some("any"),
        Some("tcp") => Some("tcp"),
        Some("udp") => Some("udp"),
        Some(_) => None,
    }
}

/// One port Orbit keeps open on a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Protected {
    /// What keeps it open, such as `ssh` or `nats`.
    pub name: &'static str,
    /// The role that needs it, or none for every node.
    pub role: Option<String>,
    pub port: String,
    pub protocol: &'static str,
    /// Always `any`.
    pub source: &'static str,
}

fn entry(name: &'static str, role: Option<&str>, port: u16, protocol: &'static str) -> Protected {
    Protected {
        name,
        role: role.map(str::to_owned),
        port: port.to_string(),
        protocol,
        source: "any",
    }
}

/// The default NATS client port when `ORBIT_NATS_URL` omits one.
pub const DEFAULT_NATS_PORT: u16 = 4222;
/// The default Gateway HTTP API listen port when `ORBIT_LISTEN` is not set.
pub const DEFAULT_API_PORT: u16 = 8080;
/// The default WireGuard port when `ORBIT_WIREGUARD_PORT` is not set.
pub const DEFAULT_WIREGUARD_PORT: u16 = 51820;

fn parse_nonzero_port(text: &str) -> Option<u16> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse::<u16>().ok())
        .flatten()
        .filter(|p| *p > 0)
}

/// Extracts the TCP port from a URL such as `nats://10.44.0.7:4252`, `wss://gateway.omega:4223`,
/// `nats://[::1]:4252`, or bare `10.44.0.7:4252`. When the URL omits a port, returns the scheme's
/// default (`4222` for `nats`, `tls` or no scheme; `443` for `wss`/`https`; `80` for `ws`/`http`).
/// Returns `None` for an empty host, unbracketed IPv6, or a port outside `1..=65535`.
pub fn url_port(url: &str) -> Option<u16> {
    let first = url.trim().split(',').next()?.trim();
    if first.is_empty() {
        return None;
    }
    let (scheme, rest) = match first.split_once("://") {
        Some((s, r)) => (Some(s.to_ascii_lowercase()), r),
        None => (None, first),
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if hostport.is_empty() {
        return None;
    }
    let default_port = match scheme.as_deref() {
        None | Some("nats" | "tls") => Some(DEFAULT_NATS_PORT),
        Some("wss" | "https") => Some(443),
        Some("ws" | "http") => Some(80),
        Some(_) => None,
    };
    if let Some(after_bracket) = hostport.strip_prefix('[') {
        let (host, tail) = after_bracket.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        if tail.is_empty() {
            return default_port;
        }
        return parse_nonzero_port(tail.strip_prefix(':')?);
    }
    match hostport.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && !host.contains(':') => parse_nonzero_port(port),
        Some(_) => None,
        None => default_port,
    }
}

/// The ports derived from the Gateway's live configuration:
/// - `api`: the Gateway HTTP API listen port from `ORBIT_LISTEN` (`0` when ephemeral/unset),
/// - `nats`: the NATS client port from `ORBIT_NATS_URL`,
/// - `agent_nats`: the NATS port from `ORBIT_AGENT_NATS_URL` when it differs from `nats`,
/// - `nats_ws`: the NATS WebSocket port from `ORBIT_REALTIME_URL` when configured,
/// - `wireguard`: the WireGuard tunnel and hub port from `ORBIT_WIREGUARD_PORT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayPorts {
    pub api: u16,
    pub nats: u16,
    pub agent_nats: Option<u16>,
    pub nats_ws: Option<u16>,
    pub wireguard: u16,
}

impl Default for GatewayPorts {
    fn default() -> Self {
        Self {
            api: DEFAULT_API_PORT,
            nats: DEFAULT_NATS_PORT,
            agent_nats: None,
            nats_ws: None,
            wireguard: DEFAULT_WIREGUARD_PORT,
        }
    }
}

impl GatewayPorts {
    /// Derives the Gateway's protected ports from `ORBIT_LISTEN`, `ORBIT_NATS_URL`,
    /// `ORBIT_AGENT_NATS_URL`, `ORBIT_REALTIME_URL` and `ORBIT_WIREGUARD_PORT`.
    pub fn from_config(
        listen: &str,
        nats_url: &str,
        agent_nats_url: &str,
        realtime_url: Option<&str>,
        wireguard_port: u16,
    ) -> Self {
        let api = crate::app::listen_address(listen)
            .map(|(_, port)| port)
            .unwrap_or(DEFAULT_API_PORT);
        let nats = url_port(nats_url).unwrap_or(DEFAULT_NATS_PORT);
        let agent_nats = url_port(agent_nats_url).filter(|&p| p != nats);
        let nats_ws = realtime_url.and_then(url_port);
        let wireguard = if wireguard_port > 0 {
            wireguard_port
        } else {
            DEFAULT_WIREGUARD_PORT
        };
        Self {
            api,
            nats,
            agent_nats,
            nats_ws,
            wireguard,
        }
    }
}

/// The ports node add recorded for a node: its SSH port, the ports Caddy serves HTTP and HTTPS on,
/// and the HTTPS port of any adopted Caddy on the node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodePorts {
    pub ssh: u16,
    pub http: u16,
    pub https: u16,
    pub adopted_https: Option<u16>,
}

impl Default for NodePorts {
    fn default() -> Self {
        Self {
            ssh: 22,
            http: 80,
            https: 443,
            adopted_https: None,
        }
    }
}

impl NodePorts {
    /// The ports in a `node.add` Operation's input; each one it lacks keeps its default.
    pub fn from_node_add(input: &Value) -> Self {
        let port = |key: &str, default: u16| {
            input[key]
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p > 0)
                .unwrap_or(default)
        };
        let d = Self::default();
        Self {
            ssh: port("ssh_port", d.ssh),
            http: port("http_port", d.http),
            https: port("https_port", d.https),
            adopted_https: None,
        }
    }
}

/// The ports owned by one role on a node, ported from Orbit's `NodeFirewallRuleCatalog::ownedByRole`
/// and Omega's Gateway and role configuration.
fn owned_by_role(
    role: &str,
    gateway: GatewayPorts,
    ports: NodePorts,
    database_ports: &[u16],
) -> Vec<Protected> {
    let r = Some(role);
    match role {
        "gateway" => {
            let mut out = vec![entry("gateway-https", r, 443, "tcp")];
            if gateway.api > 0 && gateway.api != 443 {
                out.push(entry("gateway-api", r, gateway.api, "tcp"));
            }
            out.push(entry("nats", r, gateway.nats, "tcp"));
            if let Some(port) = gateway.agent_nats {
                out.push(entry("nats-agent", r, port, "tcp"));
            }
            if let Some(port) = gateway.nats_ws
                && port != gateway.nats
                && Some(port) != gateway.agent_nats
                && port != gateway.api
                && port != 443
            {
                out.push(entry("nats-ws", r, port, "tcp"));
            }
            out
        }
        "vpn" => vec![
            entry("wireguard-hub", r, gateway.wireguard, "udp"),
            entry("private-dns", r, 53, "any"),
        ],
        // Orbit's `NodeFirewallRuleCatalog::ownedByRole` (`firewall_desired.rs::ingress_rules`):
        // ingress always owns 80 and 443, plus any non-default Caddy ports from `node.add`.
        "ingress" => {
            let mut out = vec![entry("http", r, 80, "tcp"), entry("https", r, 443, "tcp")];
            if ports.http != 80 {
                out.push(entry("http", r, ports.http, "tcp"));
            }
            if ports.https != 443 {
                out.push(entry("https", r, ports.https, "tcp"));
            }
            out
        }
        "app-dev" | "app-prod" => vec![
            entry("http", r, ports.http, "tcp"),
            entry("https", r, ports.https, "tcp"),
        ],
        "websocket" => {
            let mut out = vec![
                entry("http", r, ports.http, "tcp"),
                entry("https", r, ports.https, "tcp"),
            ];
            let reverb = crate::operations::attach::REVERB_PORT;
            if ports.https != reverb {
                out.push(entry("reverb", r, reverb, "tcp"));
            }
            out
        }
        "database" => database_ports
            .iter()
            .map(|p| entry("database-server", r, *p, "tcp"))
            .collect(),
        // Orbit's `NodeFirewallRuleCatalog::forRole` (`RouterLanIngressPolicy::Families`).
        "router" => vec![
            entry("router-https", r, 443, "tcp"),
            entry("router-dns", r, 53, "any"),
        ],
        // Orbit's `NodeFirewallRuleCatalog::forRole` (`orbit:analytics-https`).
        "analytics" => vec![entry("analytics-https", r, 443, "tcp")],
        _ => Vec::new(),
    }
}

/// The ports Orbit keeps open on a node with these roles, used by both the deny guard and the
/// `managed=true` list: SSH (22 and the node's own SSH port) and WireGuard everywhere, every role's
/// owned ports (from the Gateway's live configuration and `NodeFirewallRuleCatalog::ownedByRole`),
/// any adopted Caddy's HTTPS port, and each database server's published port.
pub fn protected(
    roles: &[String],
    gateway: GatewayPorts,
    ports: NodePorts,
    database_ports: &[u16],
) -> Vec<Protected> {
    let mut out = vec![entry("ssh", None, 22, "tcp")];
    if ports.ssh != 22 {
        out.push(entry("ssh", None, ports.ssh, "tcp"));
    }
    out.push(entry("wireguard", None, gateway.wireguard, "udp"));
    for role in roles {
        out.extend(owned_by_role(role, gateway, ports, database_ports));
    }
    if let Some(adopted) = ports.adopted_https
        && !out
            .iter()
            .any(|e| e.port == adopted.to_string() && matches!(e.protocol, "tcp" | "any"))
    {
        out.push(entry("adopted-https", None, adopted, "tcp"));
    }
    out
}

fn bounds(port: &str) -> Option<(u32, u32)> {
    let (start, end) = port.split_once(':').unwrap_or((port, port));
    Some((start.parse().ok()?, end.parse().ok()?))
}

/// `FirewallProtectedPorts::overlaps`: two ports or ranges share a port. A side that does not parse counts as
/// overlapping, so a malformed entry refuses the deny instead of turning the guard off.
fn overlaps(left: &str, right: &str) -> bool {
    match (bounds(left), bounds(right)) {
        (Some(a), Some(b)) => a.0 <= b.1 && b.0 <= a.1,
        _ => true,
    }
}

/// `FirewallProtectedPorts::guard`: the first protected entry a deny on `port` would cover, whatever its source and
/// protocol.
pub fn guard<'a>(protected: &'a [Protected], port: &str) -> Option<&'a Protected> {
    protected.iter().find(|p| overlaps(&p.port, port))
}

/// `FirewallProtectedPorts::repeats`: an allow whose ports lie inside one protected entry. Every entry is open to `any`
/// source, which holds every source the allow can name.
pub fn repeats(protected: &[Protected], port: &str) -> bool {
    let Some((a0, a1)) = bounds(port) else {
        return false;
    };
    protected
        .iter()
        .any(|p| bounds(&p.port).is_some_and(|(b0, b1)| b0 <= a0 && a1 <= b1))
}

/// Whether two rules can match the same packet by protocol and port.
fn overlap(a_protocol: &str, a_port: &str, b_protocol: &str, b_port: &str) -> bool {
    if a_protocol != "any" && b_protocol != "any" && a_protocol != b_protocol {
        return false;
    }
    if a_port == "any" || b_port == "any" {
        return true;
    }
    match (bounds(a_port), bounds(b_port)) {
        (Some(a), Some(b)) => a.0 <= b.1 && b.0 <= a.1,
        _ => false,
    }
}

fn network(source: &str) -> Option<(Vec<u8>, u32)> {
    let (address, bits) = source
        .split_once('/')
        .map_or((source, None), |(a, b)| (a, Some(b)));
    let ip: IpAddr = address.parse().ok()?;
    let bytes = match ip {
        IpAddr::V4(v4) => v4.octets().to_vec(),
        IpAddr::V6(v6) => v6.octets().to_vec(),
    };
    let max = u32::try_from(bytes.len() * 8).ok()?;
    let bits = bits.map_or(Some(max), |b| b.parse().ok())?;
    Some((bytes, bits))
}

/// `FirewallRuleOrder::contains`: whether `wide` strictly contains `narrow`.
pub fn contains(wide: &str, narrow: &str) -> bool {
    if wide == narrow {
        return false;
    }
    if wide == "any" {
        return true;
    }
    if narrow == "any" {
        return false;
    }
    let (Some((wide, wide_bits)), Some((narrow, narrow_bits))) = (network(wide), network(narrow))
    else {
        return false;
    };
    if wide.len() != narrow.len() || narrow_bits < wide_bits {
        return false;
    }
    let whole = usize::try_from(wide_bits / 8).unwrap_or(usize::MAX);
    let rest = wide_bits % 8;
    if wide.get(..whole) != narrow.get(..whole) {
        return false;
    }
    if rest == 0 {
        return true;
    }
    let mask = 0xFFu8 << (8 - rest);
    wide.get(whole)
        .zip(narrow.get(whole))
        .is_some_and(|(w, n)| w & mask == n & mask)
}

/// `FirewallRuleOrder::sort`: the node's rules in the order its table checks them. By id, each placed above the first
/// earlier rule that overlaps it with a broader source, so one address sits above a CIDR above `any`, allow or deny
/// alike. The agent renders the table in the same order.
pub fn ordered(rules: Vec<Rule>) -> Vec<Rule> {
    let mut created = rules;
    created.sort_by_key(|r| r.id);
    let mut placed: Vec<Rule> = Vec::with_capacity(created.len());
    for rule in created {
        let at = placed
            .iter()
            .position(|other| {
                overlap(&rule.protocol, &rule.port, &other.protocol, &other.port)
                    && contains(&other.source, &rule.source)
            })
            .unwrap_or(placed.len());
        placed.insert(at, rule);
    }
    placed
}

/// One input rule of the table, as `firewall.list` reads it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveLine {
    pub action: String,
    pub protocol: String,
    pub port: String,
    pub source: String,
    pub comment: String,
}

/// What `firewall.list` answered: whether the table exists and its input rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub present: bool,
    pub lines: Vec<LiveLine>,
}

impl Listed {
    /// Reads the agent's answer; `None` when it is not the shape the contract gives.
    pub fn parse(out: &Value) -> Option<Self> {
        let present = out["present"].as_bool()?;
        let lines = out["live"]
            .as_array()?
            .iter()
            .filter(|l| l["direction"] == "in")
            .map(|l| {
                Some(LiveLine {
                    action: l["action"].as_str()?.to_owned(),
                    protocol: l["protocol"].as_str()?.to_owned(),
                    port: l["port"].as_str()?.to_owned(),
                    source: l["source"].as_str()?.to_owned(),
                    comment: l["comment"].as_str()?.to_owned(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { present, lines })
    }
}

/// The table's name for a rule (the agent's `FirewallRule::comment`).
fn comment(id: i64) -> String {
    format!("orbit:rule-{id}")
}

/// How the table compares with a rule: `in_sync` when its lines are exactly the rule's (one per protocol),
/// `missing_on_node` when it has none, `changed_on_node` when they differ.
pub fn drift(rule: &Rule, listed: &Listed) -> &'static str {
    let name = comment(rule.id);
    let mut live: Vec<(&str, &str, &str, &str)> = listed
        .lines
        .iter()
        .filter(|l| l.comment == name)
        .map(|l| {
            (
                l.action.as_str(),
                l.protocol.as_str(),
                l.port.as_str(),
                l.source.as_str(),
            )
        })
        .collect();
    if live.is_empty() {
        return drift::MISSING_ON_NODE;
    }
    let protocols: &[&str] = match rule.protocol.as_str() {
        "any" => &["tcp", "udp"],
        "tcp" => &["tcp"],
        _ => &["udp"],
    };
    let mut want: Vec<(&str, &str, &str, &str)> = protocols
        .iter()
        .map(|p| {
            (
                rule.action.as_str(),
                *p,
                rule.port.as_str(),
                rule.source.as_str(),
            )
        })
        .collect();
    live.sort_unstable();
    want.sort_unstable();
    if live == want {
        drift::IN_SYNC
    } else {
        drift::CHANGED_ON_NODE
    }
}

/// The table's input rules no Gateway rule explains, each `unmanaged_on_node`.
pub fn unmatched(rules: &[Rule], listed: &Listed) -> Vec<Value> {
    listed
        .lines
        .iter()
        .filter(|l| !rules.iter().any(|r| comment(r.id) == l.comment))
        .map(|l| {
            json!({"comment": l.comment, "action": l.action, "protocol": l.protocol, "port": l.port,
                   "source": l.source, "drift": drift::UNMANAGED_ON_NODE})
        })
        .collect()
}

/// The agent's error (`<code>: <detail>` or `<code>`) as the Operation's: a `firewall.*` code becomes
/// `firewall_rule.*` (`firewall.rule_conflict` is `firewall_rule.conflict`); an error without a code is
/// `firewall_rule.agent_failed`. Answers the code and the whole error text.
pub fn error(agent: &str) -> (String, String) {
    let (code, detail) = agent.split_once(": ").unwrap_or((agent, ""));
    let is_code = !code.is_empty()
        && code.contains('.')
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_');
    let code = match code.strip_prefix("firewall.") {
        Some(rest) if is_code => {
            format!(
                "firewall_rule.{}",
                rest.strip_prefix("rule_").unwrap_or(rest)
            )
        }
        _ if is_code => code.to_owned(),
        _ => {
            return (
                "firewall_rule.agent_failed".into(),
                format!("firewall_rule.agent_failed: {agent}"),
            );
        }
    };
    let text = if detail.is_empty() {
        code.clone()
    } else {
        format!("{code}: {detail}")
    };
    (code, text)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    #[test]
    fn ports_normalize_to_the_agents_form() {
        assert_eq!(normalize_port("443").as_deref(), Some("443"));
        assert_eq!(normalize_port("08000:08100").as_deref(), Some("8000:8100"));
        assert_eq!(normalize_port("80:80").as_deref(), Some("80"));
        for bad in ["0", "65536", "10:9", "1:", ":2", "a", "", "1:2:3", "123456"] {
            assert_eq!(normalize_port(bad), None, "{bad}");
        }
    }

    #[test]
    fn sources_normalize_as_orbit() {
        for (source, expected) in [
            ("10.0.0.1/", None),
            ("10.0.0.1/+8", None),
            ("10.0.0.1/08", None),
            ("10.0.0.1/33", None),
            ("::1/129", None),
            (" any", None),
            ("10.0.0.300", None),
            ("any", Some("any")),
            ("10.0.0.1", Some("10.0.0.1")),
            ("10.0.0.1/0", Some("0.0.0.0/0")),
            ("10.0.0.1/32", Some("10.0.0.1")),
            ("192.0.2.99/24", Some("192.0.2.0/24")),
            ("2001:0db8::1/64", Some("2001:db8::/64")),
            ("2001:0db8::1/128", Some("2001:db8::1")),
        ] {
            assert_eq!(normalize_source(source).as_deref(), expected, "{source}");
        }
    }

    #[test]
    fn an_omitted_protocol_is_any() {
        assert_eq!(normalize_protocol(None), Some("any"));
        assert_eq!(normalize_protocol(Some("any")), Some("any"));
        assert_eq!(normalize_protocol(Some("tcp")), Some("tcp"));
        assert_eq!(normalize_protocol(Some("icmp")), None);
    }

    #[test]
    fn url_port_extracts_explicit_and_default_ports() {
        assert_eq!(url_port("nats://10.44.0.7:4252"), Some(4252));
        assert_eq!(url_port("nats://127.0.0.1:4222"), Some(4222));
        assert_eq!(url_port("nats://10.44.0.7"), Some(4222));
        assert_eq!(url_port("tls://gateway.omega:4252"), Some(4252));
        assert_eq!(url_port("tls://gateway.omega"), Some(4222));
        assert_eq!(url_port("nats://[::1]:4252"), Some(4252));
        assert_eq!(url_port("nats://[::1]"), Some(4222));
        assert_eq!(url_port("nats://user:pw@10.44.0.7:4252/path"), Some(4252));
        assert_eq!(url_port("wss://gateway.omega:4223"), Some(4223));
        assert_eq!(url_port("wss://gateway.omega"), Some(443));
        assert_eq!(url_port("ws://gateway.omega"), Some(80));
        assert_eq!(url_port("10.44.0.7:4252"), Some(4252));
        assert_eq!(
            url_port("nats://10.44.0.7:4252,nats://10.44.0.8:4253"),
            Some(4252)
        );
        for bad in [
            "",
            "nats://10.44.0.7:0",
            "nats://10.44.0.7:99999",
            "nats://10.44.0.7:abc",
            "::1",
            "nats://:4222",
        ] {
            assert_eq!(url_port(bad), None, "{bad}");
        }
    }

    #[test]
    fn gateway_ports_follow_live_configuration() {
        let standing = GatewayPorts::from_config(
            "10.44.0.7:8452",
            "nats://10.44.0.7:4252",
            "nats://10.44.0.7:4252",
            Some("wss://gateway.omega:4223"),
            51821,
        );
        assert_eq!(
            standing,
            GatewayPorts {
                api: 8452,
                nats: 4252,
                agent_nats: None,
                nats_ws: Some(4223),
                wireguard: 51821,
            }
        );
        let p = protected(&["gateway".into()], standing, NodePorts::default(), &[]);
        let hit = |port: &str| guard(&p, port).map(|e| (e.name, e.port.as_str()));
        assert_eq!(hit("4252"), Some(("nats", "4252")));
        assert_eq!(hit("4000:5000"), Some(("nats", "4252")));
        assert_eq!(hit("8452"), Some(("gateway-api", "8452")));
        assert_eq!(hit("8400:8500"), Some(("gateway-api", "8452")));
        assert_eq!(hit("4223"), Some(("nats-ws", "4223")));
        assert_eq!(hit("443"), Some(("gateway-https", "443")));
        assert_eq!(hit("51821"), Some(("wireguard", "51821")));
        // The old hard-coded defaults are not protected once configured elsewhere.
        assert_eq!(hit("4222"), None);
        assert_eq!(hit("8080"), None);
        assert_eq!(hit("51820"), None);
    }

    #[test]
    fn a_deny_never_covers_ssh_wireguard_nats_or_a_role_port() {
        let gw = GatewayPorts::default();
        let p = protected(
            &["gateway".into(), "app-dev".into(), "database".into()],
            gw,
            NodePorts::default(),
            &[15432],
        );
        let hit = |port: &str| guard(&p, port).map(|e| e.name);
        assert_eq!(hit("22"), Some("ssh"));
        assert_eq!(hit("20:30"), Some("ssh"));
        assert_eq!(hit("51820"), Some("wireguard"));
        assert_eq!(hit("8080"), Some("gateway-api"));
        assert_eq!(hit("4222"), Some("nats"));
        assert_eq!(hit("443"), Some("gateway-https"));
        assert_eq!(hit("80"), Some("http"));
        assert_eq!(hit("15000:16000"), Some("database-server"));
        assert_eq!(hit("1:65535"), Some("ssh"));
        assert_eq!(hit("8443"), None);
        // NATS and the Gateway API are protected only where the gateway role is.
        assert_eq!(
            guard(&protected(&[], gw, NodePorts::default(), &[]), "4222"),
            None
        );
        assert_eq!(
            guard(&protected(&[], gw, NodePorts::default(), &[]), "8080"),
            None
        );
        // Ingress owns HTTP (80) and HTTPS (443), and adopted Caddy HTTPS when distinct.
        let p = protected(&["ingress".into()], gw, NodePorts::default(), &[]);
        assert_eq!(guard(&p, "80").map(|e| e.name), Some("http"));
        assert_eq!(guard(&p, "443").map(|e| e.name), Some("https"));
        assert_eq!(guard(&p, "400:500").map(|e| e.name), Some("https"));
        // Websocket owns HTTP, HTTPS and Reverb's private listener (8443).
        let p = protected(&["websocket".into()], gw, NodePorts::default(), &[]);
        assert_eq!(guard(&p, "8443").map(|e| e.name), Some("reverb"));
        // Router and analytics roles carry Orbit's owned ports.
        let p = protected(&["router".into()], gw, NodePorts::default(), &[]);
        assert_eq!(guard(&p, "443").map(|e| e.name), Some("router-https"));
        assert_eq!(guard(&p, "53").map(|e| e.name), Some("router-dns"));
        let p = protected(&["analytics".into()], gw, NodePorts::default(), &[]);
        assert_eq!(guard(&p, "443").map(|e| e.name), Some("analytics-https"));
        // The node's own SSH, HTTP and HTTPS ports, as node add recorded them, plus adopted Caddy.
        let mut ports = NodePorts::from_node_add(
            &json!({"ssh_port": 2222, "http_port": 8480, "https_port": 8443}),
        );
        let p = protected(&["app-dev".into()], gw, ports, &[]);
        assert_eq!(guard(&p, "2222").map(|e| e.name), Some("ssh"));
        assert_eq!(guard(&p, "8443").map(|e| e.name), Some("https"));
        assert_eq!(guard(&p, "8480").map(|e| e.name), Some("http"));
        assert_eq!(guard(&p, "443"), None);
        // Ingress always owns 80 and 443 (firewall_desired.rs::ingress_rules), even with custom node.add ports.
        let p = protected(&["ingress".into()], gw, ports, &[]);
        assert_eq!(guard(&p, "80").map(|e| e.name), Some("http"));
        assert_eq!(guard(&p, "443").map(|e| e.name), Some("https"));
        assert_eq!(guard(&p, "8480").map(|e| e.name), Some("http"));
        assert_eq!(guard(&p, "8443").map(|e| e.name), Some("https"));
        // An adopted Caddy on another HTTPS port is also protected on any node.
        ports.adopted_https = Some(9443);
        let p = protected(&["ingress".into()], gw, ports, &[]);
        assert_eq!(guard(&p, "9443").map(|e| e.name), Some("adopted-https"));
        assert_eq!(NodePorts::from_node_add(&json!({})), NodePorts::default());
        assert!(overlaps("ssh", "8443"));
    }

    #[test]
    fn an_allow_inside_orbits_own_access_repeats_it() {
        let p = protected(
            &["app-dev".into()],
            GatewayPorts::default(),
            NodePorts::default(),
            &[],
        );
        assert!(repeats(&p, "443"));
        assert!(repeats(&p, "22"));
        assert!(!repeats(&p, "442:443"));
        assert!(!repeats(&p, "8443"));
    }

    fn rule(id: i64, action: &str, protocol: &str, port: &str, source: &str) -> Rule {
        Rule {
            id,
            node: "n".into(),
            label: None,
            action: action.into(),
            source: source.into(),
            protocol: protocol.into(),
            port: port.into(),
            status: "active".into(),
            error_code: None,
            drift: drift::UNVERIFIABLE.into(),
            drift_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn line(id: i64, action: &str, protocol: &str, port: &str, source: &str) -> Value {
        json!({"action": action, "protocol": protocol, "port": port, "destination": "any", "source_port": "any",
               "source": source, "direction": "in", "in_interface": null, "out_interface": null, "family": null,
               "comment": format!("orbit:rule-{id}")})
    }

    #[test]
    fn drift_compares_each_rule_with_its_lines() {
        let out = json!({"table": "orbit_firewall", "present": true, "in_sync": true, "rules": [], "live": [
            line(1, "allow", "tcp", "443", "10.0.0.0/8"),
            line(2, "deny", "tcp", "5432", "any"),
            line(2, "deny", "udp", "5432", "any"),
            line(3, "allow", "tcp", "8080", "any"),
            // The forward twin is not an input rule.
            {"action": "allow", "protocol": "tcp", "port": "9000", "source": "any", "direction": "fwd", "comment": "orbit:rule-9"},
            line(7, "allow", "tcp", "9000", "any"),
        ]});
        let listed = Listed::parse(&out).unwrap();
        let rules = [
            rule(1, "allow", "tcp", "443", "10.0.0.0/8"),
            rule(2, "deny", "any", "5432", "any"),
            rule(3, "allow", "tcp", "8081", "any"),
            rule(4, "allow", "udp", "53", "any"),
        ];
        let drifts: Vec<_> = rules.iter().map(|r| drift(r, &listed)).collect();
        assert_eq!(
            drifts,
            [
                drift::IN_SYNC,
                drift::IN_SYNC,
                drift::CHANGED_ON_NODE,
                drift::MISSING_ON_NODE
            ]
        );
        let extra = unmatched(&rules, &listed);
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0]["comment"], "orbit:rule-7");
        assert_eq!(extra[0]["drift"], drift::UNMANAGED_ON_NODE);
        assert_eq!(Listed::parse(&json!({"present": true})), None);
    }

    #[test]
    fn the_rule_order_is_the_agents() {
        let rules = vec![
            rule(1, "deny", "tcp", "5432", "any"),
            rule(2, "allow", "tcp", "5432", "10.0.0.0/8"),
            rule(3, "allow", "tcp", "5432", "10.1.2.3"),
        ];
        let ids: Vec<i64> = ordered(rules).iter().map(|r| r.id).collect();
        assert_eq!(ids, [3, 2, 1]);
        // Rules that cannot meet keep creation order: other protocol, other port.
        let rules = vec![
            rule(1, "deny", "udp", "53", "any"),
            rule(2, "allow", "tcp", "53", "10.0.0.1"),
            rule(3, "allow", "udp", "54", "10.0.0.1"),
        ];
        let ids: Vec<i64> = ordered(rules).iter().map(|r| r.id).collect();
        assert_eq!(ids, [1, 2, 3]);
        assert!(contains("10.0.0.0/8", "10.1.2.3") && !contains("10.0.0.0/8", "any"));
        assert!(contains("any", "::1") && !contains("10.0.0.0/8", "11.0.0.1"));
    }

    #[test]
    fn agent_codes_become_firewall_rule_codes() {
        assert_eq!(
            error("firewall.rule_conflict"),
            (
                "firewall_rule.conflict".into(),
                "firewall_rule.conflict".into()
            )
        );
        assert_eq!(
            error("firewall.apply_failed: EPERM"),
            (
                "firewall_rule.apply_failed".into(),
                "firewall_rule.apply_failed: EPERM".into()
            )
        );
        assert_eq!(error("node.offline: node a is offline").0, "node.offline");
        assert_eq!(
            error("no answer from node a within 30s").0,
            "firewall_rule.agent_failed"
        );
    }
}
