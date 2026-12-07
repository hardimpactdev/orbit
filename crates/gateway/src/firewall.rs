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
//! `firewall_deny.rs`: `guard`, `overlaps`; `firewall_policy.rs`: `order`, `overlap`, `contains`) and Orbit's
//! `FirewallPort`, `FirewallSource`, `FirewallProtectedPorts` and `FirewallRuleOrder`, all on branch
//! `feat/gateway-rust-migration` (`e3644ad`) of hardimpactdev/orbit.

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

/// The NATS client port on the gateway node, which every agent connects to.
pub const NATS_PORT: u16 = 4222;
/// The WireGuard port: every node's tunnel and the vpn node's hub.
pub const WIREGUARD_PORT: u16 = 51820;

/// The ports node add recorded for a node: its SSH port and the ports Caddy serves HTTP and HTTPS on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodePorts {
    pub ssh: u16,
    pub http: u16,
    pub https: u16,
}

impl Default for NodePorts {
    fn default() -> Self {
        Self {
            ssh: 22,
            http: 80,
            https: 443,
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
        }
    }
}

/// The ports Orbit keeps open on a node with these roles: SSH (22, and the node's own SSH port) and WireGuard
/// everywhere, NATS on the gateway node, the hub and private DNS on the vpn node, Caddy's HTTP and HTTPS ports where a
/// role serves sites, and each database server's published port.
pub fn protected(roles: &[String], ports: NodePorts, database_ports: &[u16]) -> Vec<Protected> {
    let mut out = vec![entry("ssh", None, 22, "tcp")];
    if ports.ssh != 22 {
        out.push(entry("ssh", None, ports.ssh, "tcp"));
    }
    out.push(entry("wireguard", None, WIREGUARD_PORT, "udp"));
    for role in roles {
        let r = Some(role.as_str());
        match role.as_str() {
            "gateway" => out.push(entry("nats", r, NATS_PORT, "tcp")),
            "vpn" => {
                out.push(entry("wireguard-hub", r, WIREGUARD_PORT, "udp"));
                out.push(entry("private-dns", r, 53, "any"));
            }
            "app-dev" | "app-prod" | "websocket" => {
                out.push(entry("http", r, ports.http, "tcp"));
                out.push(entry("https", r, ports.https, "tcp"));
            }
            "database" => {
                out.extend(
                    database_ports
                        .iter()
                        .map(|p| entry("database-server", r, *p, "tcp")),
                );
            }
            _ => {}
        }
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

/// One Orbit-marked UFW mirror rule, as `firewall.list` reads it back when UFW is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UfwLiveLine {
    pub rule_id: i64,
    pub action: String,
    pub protocol: String,
    pub port: String,
    pub source: String,
    pub family: String,
    pub comment: String,
}

/// What `firewall.list` answered: whether the table exists, its input rules, and UFW's owned mirror rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub present: bool,
    pub lines: Vec<LiveLine>,
    pub ufw_active: bool,
    pub ufw_ipv6: bool,
    pub ufw_lines: Vec<UfwLiveLine>,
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
        let ufw = out["ufw"].as_object()?;
        let ufw_active = ufw.get("active")?.as_bool()?;
        let ufw_ipv6 = ufw.get("ipv6")?.as_bool()?;
        let ufw_lines = ufw
            .get("live")?
            .as_array()?
            .iter()
            .map(|l| {
                Some(UfwLiveLine {
                    rule_id: l["rule_id"].as_i64()?,
                    action: l["action"].as_str()?.to_owned(),
                    protocol: l["protocol"].as_str()?.to_owned(),
                    port: l["port"].as_str()?.to_owned(),
                    source: l["source"].as_str()?.to_owned(),
                    family: l["family"].as_str()?.to_owned(),
                    comment: l["comment"].as_str()?.to_owned(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            present,
            lines,
            ufw_active,
            ufw_ipv6,
            ufw_lines,
        })
    }
}

/// The table's name for a rule (the agent's `FirewallRule::comment`).
fn comment(id: i64) -> String {
    format!("orbit:rule-{id}")
}

/// How the node's table (and UFW mirror when UFW is active) compares with a rule: `in_sync` when both match,
/// `missing_on_node` when the rule or its UFW mirror is absent, `changed_on_node` when they differ.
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
    let nft_drift = if live.is_empty() {
        drift::MISSING_ON_NODE
    } else if live == want {
        drift::IN_SYNC
    } else {
        drift::CHANGED_ON_NODE
    };
    if !listed.ufw_active {
        return nft_drift;
    }
    let mut ufw_live: Vec<(&str, &str, &str, &str, &str)> = listed
        .ufw_lines
        .iter()
        .filter(|l| l.rule_id == rule.id)
        .map(|l| {
            (
                l.action.as_str(),
                l.protocol.as_str(),
                l.port.as_str(),
                l.source.as_str(),
                l.family.as_str(),
            )
        })
        .collect();
    if rule.action == "deny" {
        return if ufw_live.is_empty() {
            nft_drift
        } else {
            drift::CHANGED_ON_NODE
        };
    }
    let mut families: Vec<(&str, &str)> = Vec::new();
    if rule.source == "any" {
        families.push(("0.0.0.0/0", "v4"));
        if listed.ufw_ipv6 {
            families.push(("::/0", "v6"));
        }
    } else if rule.source.contains(':') {
        families.push((rule.source.as_str(), "v6"));
    } else {
        families.push((rule.source.as_str(), "v4"));
    }
    let mut ufw_want: Vec<(&str, &str, &str, &str, &str)> = protocols
        .iter()
        .flat_map(|p| {
            families
                .iter()
                .map(move |(src, fam)| ("allow", *p, rule.port.as_str(), *src, *fam))
        })
        .collect();
    ufw_live.sort_unstable();
    ufw_want.sort_unstable();
    if nft_drift == drift::IN_SYNC && ufw_live == ufw_want {
        drift::IN_SYNC
    } else if ufw_live.is_empty()
        && (nft_drift == drift::IN_SYNC || nft_drift == drift::MISSING_ON_NODE)
    {
        drift::MISSING_ON_NODE
    } else {
        drift::CHANGED_ON_NODE
    }
}

/// The table's input rules (and stray Orbit-marked UFW mirrors) no Gateway rule explains, each `unmanaged_on_node`.
pub fn unmatched(rules: &[Rule], listed: &Listed) -> Vec<Value> {
    let mut out: Vec<Value> = listed
        .lines
        .iter()
        .filter(|l| !rules.iter().any(|r| comment(r.id) == l.comment))
        .map(|l| {
            json!({"comment": l.comment, "action": l.action, "protocol": l.protocol, "port": l.port,
                   "source": l.source, "drift": drift::UNMANAGED_ON_NODE})
        })
        .collect();
    if listed.ufw_active {
        for l in &listed.ufw_lines {
            let known = rules.iter().any(|r| r.id == l.rule_id);
            let already_in_nft = listed.lines.iter().any(|n| n.comment == comment(l.rule_id));
            if !known && !already_in_nft {
                out.push(json!({
                    "comment": l.comment,
                    "action": l.action,
                    "protocol": l.protocol,
                    "port": l.port,
                    "source": l.source,
                    "drift": drift::UNMANAGED_ON_NODE,
                }));
            }
        }
    }
    out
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
    fn a_deny_never_covers_ssh_wireguard_nats_or_a_role_port() {
        let p = protected(
            &["gateway".into(), "app-dev".into(), "database".into()],
            NodePorts::default(),
            &[15432],
        );
        let hit = |port: &str| guard(&p, port).map(|e| e.name);
        assert_eq!(hit("22"), Some("ssh"));
        assert_eq!(hit("20:30"), Some("ssh"));
        assert_eq!(hit("51820"), Some("wireguard"));
        assert_eq!(hit("4222"), Some("nats"));
        assert_eq!(hit("443"), Some("https"));
        assert_eq!(hit("15000:16000"), Some("database-server"));
        assert_eq!(hit("1:65535"), Some("ssh"));
        assert_eq!(hit("8443"), None);
        // NATS is protected only where the gateway role is.
        assert_eq!(
            guard(&protected(&[], NodePorts::default(), &[]), "4222"),
            None
        );
        // The node's own SSH, HTTP and HTTPS ports, as node add recorded them.
        let ports = NodePorts::from_node_add(
            &json!({"ssh_port": 2222, "http_port": 8480, "https_port": 8443}),
        );
        let p = protected(&["app-dev".into()], ports, &[]);
        assert_eq!(guard(&p, "2222").map(|e| e.name), Some("ssh"));
        assert_eq!(guard(&p, "8443").map(|e| e.name), Some("https"));
        assert_eq!(guard(&p, "8480").map(|e| e.name), Some("http"));
        assert_eq!(guard(&p, "443"), None);
        assert_eq!(NodePorts::from_node_add(&json!({})), NodePorts::default());
        assert!(overlaps("ssh", "8443"));
    }

    #[test]
    fn an_allow_inside_orbits_own_access_repeats_it() {
        let p = protected(&["app-dev".into()], NodePorts::default(), &[]);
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
        ], "ufw": {"active": false, "ipv6": false, "live": []}});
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
            error("firewall.ufw_read_failed: permission denied"),
            (
                "firewall_rule.ufw_read_failed".into(),
                "firewall_rule.ufw_read_failed: permission denied".into()
            )
        );
        assert_eq!(
            error("firewall.rule_foreign: ufw has another rule"),
            (
                "firewall_rule.foreign".into(),
                "firewall_rule.foreign: ufw has another rule".into()
            )
        );
        assert_eq!(
            error("no answer from node a within 30s").0,
            "firewall_rule.agent_failed"
        );
    }

    #[test]
    fn drift_sees_a_missing_or_changed_ufw_mirror_when_ufw_is_active() {
        let ufw_line = |id: i64, protocol: &str, port: &str, source: &str, family: &str| {
            json!({
                "rule_id": id,
                "action": "allow",
                "protocol": protocol,
                "port": port,
                "source": source,
                "family": family,
                "comment": format!("orbit-omega:rule-{id}"),
            })
        };
        let out = json!({
            "table": "orbit_omega_firewall",
            "present": true,
            "in_sync": false,
            "rules": [],
            "live": [
                line(1, "allow", "tcp", "5173", "10.6.0.0/24"),
                line(2, "allow", "tcp", "5174", "10.6.0.0/24"),
                line(3, "allow", "tcp", "5175", "10.6.0.0/24"),
                line(3, "allow", "udp", "5175", "10.6.0.0/24"),
                line(4, "allow", "tcp", "5176", "any"),
                line(5, "deny", "tcp", "5432", "any"),
            ],
            "ufw": {
                "active": true,
                "ipv6": true,
                "live": [
                    ufw_line(1, "tcp", "5173", "10.6.0.0/24", "v4"),
                    // rule 2 has NO ufw mirror at all -> missing_on_node
                    // rule 3 (protocol any) has only tcp in ufw -> changed_on_node
                    ufw_line(3, "tcp", "5175", "10.6.0.0/24", "v4"),
                    // rule 4 (source any, ipv6 on) has only v4 in ufw -> changed_on_node
                    ufw_line(4, "tcp", "5176", "0.0.0.0/0", "v4"),
                    // stray ufw mirror for unknown rule 99 -> unmatched
                    ufw_line(99, "tcp", "9999", "10.6.0.0/24", "v4"),
                ]
            }
        });
        let listed = Listed::parse(&out).unwrap();
        let rules = [
            rule(1, "allow", "tcp", "5173", "10.6.0.0/24"),
            rule(2, "allow", "tcp", "5174", "10.6.0.0/24"),
            rule(3, "allow", "any", "5175", "10.6.0.0/24"),
            rule(4, "allow", "tcp", "5176", "any"),
            rule(5, "deny", "tcp", "5432", "any"),
        ];
        let drifts: Vec<_> = rules.iter().map(|r| drift(r, &listed)).collect();
        assert_eq!(
            drifts,
            [
                drift::IN_SYNC,
                drift::MISSING_ON_NODE,
                drift::CHANGED_ON_NODE,
                drift::CHANGED_ON_NODE,
                drift::IN_SYNC,
            ]
        );
        let extra = unmatched(&rules, &listed);
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0]["comment"], "orbit-omega:rule-99");
        assert_eq!(extra[0]["drift"], drift::UNMANAGED_ON_NODE);
    }
}
