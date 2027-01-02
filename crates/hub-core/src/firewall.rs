//! The Hub's firewall rules: what it checks before it sends a rule to a node, and how it reads the node's answer.
//!
//! - Input in canonical form: [`normalize_port`] (`80:80` is `80`, no leading zeros), [`normalize_source`] (host bits
//!   masked, no `/32` or `/128` on a host), an omitted protocol is `any`. The agent refuses any other form.
//! - [`protected`]: the ports Orbit reserves on a node. A deny never covers one ([`guard`]).
//! - [`drift`] and [`unmatched`]: a rule compared with the table the agent read back (`firewall.list`).
//! - [`error`]: the agent's `firewall.*` codes as the API's `firewall_rule.*` codes.
//!
//! Ported from the old Rust Hub (`firewall.rs`: `validated`, `normalize_port`, `normalize_source`, `within`;
//! `firewall_deny.rs`: `guard`, `overlaps`; `firewall_policy.rs`: `order`, `overlap`, `contains`) and Orbit's
//! `FirewallPort`, `FirewallSource`, `FirewallProtectedPorts` and `FirewallRuleOrder`, all on
//! the Rust migration branch (`e3644ad`) of hardimpactdev/orbit.

pub mod admission;
pub mod exposures;
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fake;
pub mod paths;
pub mod preview;
pub mod snapshot;

use std::net::IpAddr;
use std::num::NonZeroU16;

use orbit_proto::firewall::{
    BULK_PEER_PORT, BUS_PORT, Report, SNAPSHOT_PARAM, Snapshot, TransportPorts,
};
use orbit_proto::{BUS_ROLE, HUB_ROLE, LEGACY_HUB_ROLE};

use orbit_proto::role_settings::{DEFAULT_CADDY_HTTP_PORT, DEFAULT_CADDY_HTTPS_PORT};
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
        role: role.map(|role| orbit_proto::ownership_name(role).to_owned()),
        port: port.to_string(),
        protocol,
        source: "any",
    }
}

/// The default UDP listen port of the WireGuard tunnel and hub.
pub const DEFAULT_WIREGUARD_PORT: u16 = 51820;

// `orbit-proto` names the message bus's port without its protocol crate; the two are one number.
const _: () = assert!(BUS_PORT.get() == orbit_bus_proto::PORT);

/// Whether an order of `kind` configures the node, its firewall with it.
fn configures(kind: &str) -> bool {
    use orbit_proto::action;

    matches!(
        kind,
        action::NODE_CONVERGE | action::ROLE_ADD | action::ROLE_REMOVE | action::VPN_CONVERGE
    )
}

/// The listen ports of the configured Hub and its transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HubPorts {
    api: u16,
    nats: NonZeroU16,
    agent_nats: NonZeroU16,
    realtime: Option<NonZeroU16>,
    wireguard: NonZeroU16,
    /// The broker runs apart from the Hub's host ([`crate::db::broker::BrokerOwner::External`]): the Hub's role keeps
    /// only the client `nats` port, and the `nats` node owns the agent and WebSocket ports.
    broker_external: bool,
    /// The TCP port the Hub serves its artifact store on. 0 is none.
    bulk: u16,
}

impl HubPorts {
    /// The transport floor sent with node configuration.
    pub fn transport(self) -> TransportPorts {
        TransportPorts {
            nats: self.nats,
            agent_nats: self.agent_nats,
            realtime: self.realtime,
            wireguard: Some(self.wireguard),
            broker_external: self.broker_external,
            bulk: Some(BULK_PEER_PORT),
            bus: Some(BUS_PORT),
        }
    }

    /// Attaches the transport ports to orders that configure the node, and beside them its `snapshot`, which an agent
    /// that takes one uses instead ([`snapshot::beside`]).
    pub fn configure_order(
        self,
        kind: &str,
        params: &mut Value,
        snapshot: Option<&Snapshot>,
    ) -> Result<(), orbit_proto::ActionError> {
        if !configures(kind) {
            return Ok(());
        }
        let params = params
            .as_object_mut()
            .ok_or("node configuration params must be an object")?;
        params.insert(
            "transport_ports".into(),
            serde_json::json!(self.transport()),
        );
        if let Some(snapshot) = snapshot {
            params.insert(SNAPSHOT_PARAM.into(), json!(snapshot));
        }
        Ok(())
    }

    /// Reads the API and transport ports using the same address parsers as their clients.
    ///
    /// # Errors
    /// Returns an error naming the configuration key when a listen or server address is invalid.
    pub fn from_config(
        listen: &str,
        nats: &str,
        agent_nats: &str,
        realtime: Option<&str>,
        wireguard: u16,
    ) -> anyhow::Result<Self> {
        let (_, api) = crate::app::listen_address(listen)?;
        let nats_port = |url: &str, name: &str| {
            url.parse::<async_nats::ServerAddr>()
                .ok()
                .filter(|addr| !addr.host().is_empty())
                .and_then(|addr| NonZeroU16::new(addr.port()))
                .ok_or_else(|| anyhow::anyhow!("{name} must name a valid NATS server address"))
        };
        let wireguard = NonZeroU16::new(wireguard).ok_or_else(|| {
            anyhow::anyhow!("ORBIT_WIREGUARD_PORT must be a port from 1 to 65535")
        })?;
        Ok(Self {
            api,
            nats: nats_port(nats, "ORBIT_NATS_URL")?,
            agent_nats: nats_port(agent_nats, "ORBIT_AGENT_NATS_URL")?,
            realtime: realtime
                .map(|url| nats_port(url, "ORBIT_REALTIME_URL"))
                .transpose()?,
            wireguard,
            broker_external: false,
            bulk: orbit_bulk::HUB_PORT,
        })
    }
}

impl HubPorts {
    /// The API and transport ports with the NATS ports taken from the resolved broker, so the firewall opens the ports
    /// the Hub and its agents actually dial.
    ///
    /// # Errors
    /// Returns an error naming the configuration key when an address is invalid.
    pub fn for_broker(
        listen: &str,
        broker: &crate::state::EffectiveBroker,
        realtime: Option<&str>,
        wireguard: u16,
    ) -> anyhow::Result<Self> {
        let mut ports = Self::from_config(
            listen,
            broker.hub_url(),
            broker.agent_url(),
            realtime,
            wireguard,
        )?;
        ports.broker_external = broker.owner() == crate::db::broker::BrokerOwner::External;
        Ok(ports)
    }

    /// These ports with the Hub's artifact store on `port`.
    #[must_use]
    pub fn with_bulk(self, port: u16) -> Self {
        Self { bulk: port, ..self }
    }

    /// Whether the broker runs apart from the Hub's host.
    pub fn broker_external(self) -> bool {
        self.broker_external
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
impl Default for HubPorts {
    fn default() -> Self {
        Self::from_config(
            "127.0.0.1:8080",
            "nats://127.0.0.1:4222",
            "nats://127.0.0.1:4222",
            None,
            DEFAULT_WIREGUARD_PORT,
        )
        .expect("default Hub firewall ports")
    }
}

/// The effective SSH, local WireGuard and Caddy ports of a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NodePorts {
    pub ssh: u16,
    pub wireguard: Option<NonZeroU16>,
    pub http: u16,
    pub https: u16,
}

impl Default for NodePorts {
    fn default() -> Self {
        Self {
            ssh: 22,
            wireguard: None,
            http: DEFAULT_CADDY_HTTP_PORT,
            https: DEFAULT_CADDY_HTTPS_PORT,
        }
    }
}

impl NodePorts {
    /// Reads SSH from `node.add` and role ports from current `RoleSettings`, including their defaults.
    pub fn for_node(node_add_input: &Value, settings: &orbit_proto::RoleSettings) -> Self {
        let d = Self::default();
        let ssh = node_add_input["ssh_port"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0)
            .unwrap_or(d.ssh);
        Self {
            ssh,
            wireguard: None,
            http: settings.caddy_http_port.unwrap_or(d.http),
            https: settings.caddy_https_port.unwrap_or(d.https),
        }
    }
}

/// The protected-port catalog used by deny admission and the `managed` list.
pub fn protected(
    roles: &[String],
    hub: HubPorts,
    ports: NodePorts,
    database_ports: &[u16],
) -> Vec<Protected> {
    let mut out = vec![entry("ssh", None, 22, "tcp")];
    if ports.ssh != 22 {
        out.push(entry("ssh", None, ports.ssh, "tcp"));
    }
    out.push(entry("wireguard", None, hub.wireguard.get(), "udp"));
    if let Some(port) = ports.wireguard
        && port != hub.wireguard
    {
        out.push(entry("wireguard", None, port.get(), "udp"));
    }
    // The agent opens it to one peer for one transfer, and any node may be a transfer's source.
    out.push(entry("bulk", None, BULK_PEER_PORT.get(), "tcp"));
    // Broker transport ports already protected on this node. The Hub's role keeps its broker agent and WebSocket ports
    // until the broker cutover (`broker_external`), so a node holding both it and `nats` protects each port once.
    let mut transport = std::collections::BTreeSet::new();
    for role in roles {
        let role = role.as_str();
        let tcp = |name, port| entry(name, Some(role), port, "tcp");
        if matches!(
            role,
            HUB_ROLE
                | LEGACY_HUB_ROLE
                | "ingress"
                | "app-dev"
                | "app-prod"
                | "websocket"
                | "mail-dev"
        ) {
            out.extend([tcp("http", ports.http), tcp("https", ports.https)]);
        }
        match role {
            HUB_ROLE | LEGACY_HUB_ROLE => {
                for (name, port) in [
                    ("nats", Some(hub.nats)),
                    ("hub-api", NonZeroU16::new(hub.api)),
                    (
                        "nats-agent",
                        (!hub.broker_external).then_some(hub.agent_nats),
                    ),
                    ("nats-ws", hub.realtime.filter(|_| !hub.broker_external)),
                    ("bulk-hub", NonZeroU16::new(hub.bulk)),
                ] {
                    if let Some(port) = port.filter(|&p| transport.insert(p)) {
                        out.push(tcp(name, port.get()));
                    }
                }
            }
            // The broker owner: transport only, never `hub-api` or application HTTP/HTTPS.
            "nats" => {
                for (name, port) in [
                    ("nats", Some(hub.nats)),
                    ("nats-agent", Some(hub.agent_nats)),
                    ("nats-ws", hub.realtime),
                ] {
                    if let Some(port) = port.filter(|&p| transport.insert(p)) {
                        out.push(tcp(name, port.get()));
                    }
                }
            }
            BUS_ROLE => out.push(entry("bus", Some(role), BUS_PORT.get(), "udp")),
            "vpn" => out.push(entry(
                "wireguard-hub",
                Some(role),
                hub.wireguard.get(),
                "udp",
            )),
            // `orbit-dns` answers on port 53 over UDP and TCP: on the WireGuard interface, and on the holder's `lan_ip`
            // only from that address's /24 (the agent's `lan_dns` floor). WAN never reaches it, so an operator rule
            // on port 53 collides with the role.
            "dns" => out.push(entry("private-dns", Some(role), 53, "any")),
            "ingress" => {
                for (name, port) in [
                    ("http", DEFAULT_CADDY_HTTP_PORT),
                    ("https", DEFAULT_CADDY_HTTPS_PORT),
                ] {
                    if port != ports.http && port != ports.https {
                        out.push(tcp(name, port));
                    }
                }
            }
            "mail-dev" => out.extend([
                tcp("mailpit-smtp", orbit_proto::MAILPIT_SMTP_PORT),
                tcp("mailpit-ui", orbit_proto::MAILPIT_UI.port()),
            ]),
            "websocket" => {
                let port = crate::operations::attach::REVERB_PORT;
                if port != ports.http && port != ports.https {
                    out.push(tcp("reverb", port));
                }
            }
            "database" => out.extend(
                database_ports
                    .iter()
                    .map(|&port| tcp("database-server", port)),
            ),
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
pub fn ordered<R: admission::Filter>(rules: Vec<R>) -> Vec<R> {
    let mut created = rules;
    created.sort_by_key(admission::Filter::id);
    let mut placed: Vec<R> = Vec::with_capacity(created.len());
    for rule in created {
        let at = placed
            .iter()
            .position(|other| {
                overlap(rule.protocol(), rule.port(), other.protocol(), other.port())
                    && contains(other.source(), rule.source())
            })
            .unwrap_or(placed.len());
        placed.insert(at, rule);
    }
    placed
}

/// The table's name for a rule (the agent's `FirewallRule::comment`).
fn comment(id: i64) -> String {
    format!("orbit:rule-{id}")
}

/// How the table compares with a rule: `in_sync` when its lines are exactly the rule's (one per protocol),
/// `missing_on_node` when it has none, `changed_on_node` when they differ.
pub fn drift(rule: &Rule, listed: &Report) -> &'static str {
    let name = comment(rule.id);
    let mut live: Vec<(&str, &str, &str, &str)> = listed
        .live
        .iter()
        .filter(|line| line.direction == "in")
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

/// The table's input rules no Hub rule explains, each `unmanaged_on_node`.
pub fn unmatched(rules: &[Rule], listed: &Report) -> Vec<Value> {
    listed
        .live
        .iter()
        .filter(|line| line.direction == "in")
        .filter(|l| !rules.iter().any(|r| comment(r.id) == l.comment))
        .map(|l| {
            json!({"comment": l.comment, "action": l.action, "protocol": l.protocol, "port": l.port,
                   "source": l.source, "drift": drift::UNMANAGED_ON_NODE})
        })
        .collect()
}

/// Translates the agent's firewall code to the public rule code.
pub fn rule_failure(error: orbit_proto::ActionError) -> orbit_proto::ActionError {
    let code = error.code();
    if let Some(rest) = code.strip_prefix("firewall.") {
        let public_code = format!(
            "firewall_rule.{}",
            rest.strip_prefix("rule_").unwrap_or(rest)
        );
        let agent_code = code.to_owned();
        return error
            .map_message(|text| text.replacen(&agent_code, &public_code, 1))
            .with_code(public_code);
    }
    if code == orbit_proto::ACTION_FAILED {
        return orbit_proto::ActionError::coded("firewall_rule.agent_failed", error);
    }
    error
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
    use serde::Deserialize;

    use super::*;

    #[test]
    fn hub_drops_the_broker_agent_and_websocket_ports_after_the_cutover() {
        let external = crate::state::EffectiveBroker::from_stored(
            &crate::db::broker::BrokerSettings::new(
                crate::db::broker::BrokerOwner::External,
                "nats://10.6.0.9:4252",
                "nats://10.6.0.9:4253",
            )
            .unwrap(),
        );
        let ports = HubPorts::for_broker(
            "127.0.0.1:8080",
            &external,
            Some("wss://10.6.0.9:4254"),
            51821,
        )
        .unwrap();
        assert!(ports.broker_external() && ports.transport().broker_external);
        let names = |roles: &[&str]| {
            let roles: Vec<String> = roles.iter().map(|&r| r.to_owned()).collect();
            let mut names: Vec<_> = protected(&roles, ports, NodePorts::default(), &[])
                .into_iter()
                .filter(|e| e.role.is_some())
                .map(|e| (e.name, e.port))
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            names(&["hub"]),
            [
                ("bulk-hub", "4461".to_owned()),
                ("http", "80".to_owned()),
                ("https", "443".to_owned()),
                ("hub-api", "8080".to_owned()),
                ("nats", "4252".to_owned())
            ]
        );
        // The standalone broker node keeps every transport port.
        assert_eq!(
            names(&["nats"]),
            [
                ("nats", "4252".to_owned()),
                ("nats-agent", "4253".to_owned()),
                ("nats-ws", "4254".to_owned())
            ]
        );
        // An env-only Hub owns its broker: `hub` keeps the ports.
        let hub = HubPorts::for_broker(
            "127.0.0.1:8080",
            &crate::state::EffectiveBroker::from_env_values(
                Some("nats://127.0.0.1:4252".into()),
                Some("nats://127.0.0.1:4253".into()),
            ),
            None,
            51821,
        )
        .unwrap();
        assert!(!hub.broker_external() && !hub.transport().broker_external);
    }

    #[test]
    fn node_and_hub_orders_carry_the_same_fleet_transport_ports() {
        use orbit_proto::action;

        let hub = HubPorts::from_config(
            "127.0.0.1:8080",
            "nats://127.0.0.1:4252",
            "nats://127.0.0.1:4253",
            Some("wss://127.0.0.1:4254"),
            51821,
        )
        .unwrap();

        for kind in [
            action::NODE_CONVERGE,
            action::ROLE_ADD,
            action::ROLE_REMOVE,
            action::VPN_CONVERGE,
        ] {
            let mut params = json!({"listen_port": 51822});
            hub.configure_order(kind, &mut params, None).unwrap();
            let ports: TransportPorts =
                TransportPorts::deserialize(&params["transport_ports"]).unwrap();
            assert_eq!(ports.nats.get(), 4252);
            assert_eq!(ports.agent_nats.get(), 4253);
            assert_eq!(ports.realtime.unwrap().get(), 4254);
            assert_eq!(ports.wireguard.unwrap().get(), 51821);
            assert_eq!(ports.bulk, Some(BULK_PEER_PORT));
            assert_eq!(ports.bus, Some(BUS_PORT));
        }

        let mut params = json!({"rule": {}});
        hub.configure_order(action::FIREWALL_APPLY, &mut params, None)
            .unwrap();
        assert_eq!(params, json!({"rule": {}}));
    }

    /// The Hub's store port is the Hub's alone; the port of transfers between nodes is every node's. A deny on either would
    /// cut transfers off.
    #[test]
    fn the_bulk_ports_are_protected_where_they_serve() {
        let ports = |roles: &[&str], hub| {
            let roles: Vec<String> = roles.iter().map(|&r| r.to_owned()).collect();
            protected(&roles, hub, NodePorts::default(), &[])
        };
        let hub = HubPorts::default();
        let p = ports(&["hub"], hub);
        let store = p.iter().find(|e| e.name == "bulk-hub").unwrap();
        assert_eq!((store.port.as_str(), store.protocol), ("4461", "tcp"));
        assert_eq!(store.role.as_deref(), Some("hub"));
        assert_eq!(guard(&p, "4461").map(|e| e.name), Some("bulk-hub"));
        for roles in [&[][..], &["app-dev"], &["nats"], &["hub"]] {
            let p = ports(roles, hub);
            let peer = p.iter().find(|e| e.name == "bulk").unwrap();
            assert_eq!((peer.port.as_str(), peer.protocol), ("4460", "tcp"));
            assert_eq!(peer.role, None);
            assert_eq!(guard(&p, "4460").map(|e| e.name), Some("bulk"));
            assert_eq!(
                guard(&p, "4461").is_some(),
                roles.contains(&"hub"),
                "{roles:?}"
            );
        }
        let moved = ports(&["hub"], hub.with_bulk(5461));
        assert_eq!(guard(&moved, "5461").map(|e| e.name), Some("bulk-hub"));
        assert_eq!(guard(&moved, "4461"), None);
        // The NATS ports beside them stay as they are.
        assert_eq!(guard(&moved, "4222").map(|e| e.name), Some("nats"));
        assert_eq!(hub.transport().nats.get(), 4222);
        assert_eq!(hub.transport().agent_nats.get(), 4222);
    }

    #[test]
    fn private_dns_belongs_to_the_dns_role_and_wireguard_to_vpn() {
        let roles = |names: &[&str]| -> Vec<(&'static str, Option<String>, String, &'static str)> {
            let roles: Vec<String> = names.iter().map(|&r| r.to_owned()).collect();
            protected(&roles, HubPorts::default(), NodePorts::default(), &[])
                .into_iter()
                .filter(|e| e.role.is_some())
                .map(|e| (e.name, e.role, e.port, e.protocol))
                .collect()
        };
        let hub = || {
            (
                "wireguard-hub",
                Some("vpn".to_owned()),
                HubPorts::default().wireguard.to_string(),
                "udp",
            )
        };
        let dns = || {
            (
                "private-dns",
                Some("dns".to_owned()),
                "53".to_owned(),
                "any",
            )
        };
        assert_eq!(roles(&["vpn"]), [hub()]);
        assert_eq!(roles(&["dns"]), [dns()]);
        assert_eq!(roles(&["vpn", "dns"]), [hub(), dns()]);
        // A deny on 53 is refused only where `dns` runs.
        for (names, guarded) in [
            (&["vpn"][..], false),
            (&["dns"][..], true),
            (&["vpn", "dns"][..], true),
        ] {
            let roles: Vec<String> = names.iter().map(|&r| r.to_owned()).collect();
            let p = protected(&roles, HubPorts::default(), NodePorts::default(), &[]);
            assert_eq!(
                guard(&p, "53").map(|e| e.name),
                guarded.then_some("private-dns"),
                "{names:?}"
            );
        }
    }

    #[test]
    fn port_53_is_never_a_node_wide_or_other_role_port() {
        let all: Vec<String> = orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect();
        let p = protected(&all, HubPorts::default(), NodePorts::default(), &[15432]);
        let on_53: Vec<_> = p
            .iter()
            .filter(|e| overlaps(&e.port, "53"))
            .map(|e| (e.name, e.role.as_deref()))
            .collect();
        assert_eq!(on_53, [("private-dns", Some("dns"))]);
        let without_dns: Vec<String> = all.into_iter().filter(|r| r != "dns").collect();
        let p = protected(
            &without_dns,
            HubPorts::default(),
            NodePorts::default(),
            &[15432],
        );
        assert_eq!(guard(&p, "53"), None);
    }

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
            &["hub".into(), "app-dev".into(), "database".into()],
            HubPorts::default(),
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
        // NATS is protected only where the Hub or nats role is.
        assert_eq!(
            guard(
                &protected(&[], HubPorts::default(), NodePorts::default(), &[]),
                "4222"
            ),
            None
        );
        // A standalone broker node protects the transport ports, never the API or HTTP/HTTPS.
        let hub = HubPorts::from_config(
            "127.0.0.1:8080",
            "nats://127.0.0.1:4252",
            "nats://127.0.0.1:4253",
            Some("wss://127.0.0.1:4254"),
            51821,
        )
        .unwrap();
        let broker = protected(&["nats".into()], hub, NodePorts::default(), &[]);
        let names = |p: &[Protected]| {
            p.iter()
                .filter(|e| e.role.is_some())
                .map(|e| (e.name, e.port.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&broker),
            [
                ("nats", "4252".to_owned()),
                ("nats-agent", "4253".to_owned()),
                ("nats-ws", "4254".to_owned())
            ]
        );
        for port in ["8080", "80", "443"] {
            assert_eq!(guard(&broker, port), None, "{port}");
        }
        // The node that runs the message bus protects its port, and the broker's ports stay the broker's.
        let bus = protected(&["bus".into()], hub, NodePorts::default(), &[]);
        assert_eq!(names(&bus), [("bus", "4470".to_owned())]);
        let entry = bus.iter().find(|e| e.name == "bus").unwrap();
        assert_eq!(entry.protocol, "udp");
        assert_eq!(guard(&bus, "4460:4480").map(|e| e.name), Some("bulk"));
        assert_eq!(guard(&bus, "4470").map(|e| e.name), Some("bus"));
        for port in ["4252", "4253", "4254", "8080", "80", "443"] {
            assert_eq!(guard(&bus, port), None, "{port}");
        }
        assert_eq!(guard(&broker, "4470"), None);
        // Co-located with the Hub, each transport port stays protected once and `hub` keeps it.
        for roles in [["hub", "nats"], ["nats", "hub"]] {
            let roles: Vec<String> = roles.iter().map(|&r| r.to_owned()).collect();
            let both = protected(&roles, hub, NodePorts::default(), &[]);
            let mut ports: Vec<_> = both
                .iter()
                .filter(|e| e.role.is_some())
                .map(|e| e.port.clone())
                .collect();
            ports.sort();
            assert_eq!(ports, ["4252", "4253", "4254", "443", "4461", "80", "8080"]);
            let hub_only = protected(&["hub".into()], hub, NodePorts::default(), &[]);
            for port in ["80", "443", "4252", "4253", "4254", "8080"] {
                assert!(guard(&both, port).is_some(), "{port}");
                assert!(guard(&hub_only, port).is_some(), "{port}");
            }
            assert_eq!(
                both.iter()
                    .find(|e| e.name == "hub-api")
                    .unwrap()
                    .role
                    .as_deref(),
                Some("hub")
            );
        }
        // The role under its former name protects the same ports.
        let ports_of = |role: &str| {
            protected(&[role.to_owned()], hub, NodePorts::default(), &[])
                .into_iter()
                .map(|entry| (entry.name, entry.port, entry.protocol))
                .collect::<Vec<_>>()
        };
        assert_eq!(ports_of(HUB_ROLE), ports_of(LEGACY_HUB_ROLE));
        // The node's SSH port from node:add and live Caddy ports from nodes.settings.
        let settings = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8443),
            ..Default::default()
        };
        let ports = NodePorts::for_node(
            &json!({"ssh_port": 2222, "http_port": 9080, "https_port": 9443}),
            &settings,
        );
        let p = protected(&["app-dev".into()], HubPorts::default(), ports, &[]);
        assert_eq!(guard(&p, "2222").map(|e| e.name), Some("ssh"));
        assert_eq!(guard(&p, "8443").map(|e| e.name), Some("https"));
        assert_eq!(guard(&p, "8480").map(|e| e.name), Some("http"));
        assert_eq!(guard(&p, "9080"), None);
        assert_eq!(guard(&p, "443"), None);
        // Clearing RoleSettings reverts Caddy ports to 80/443 without falling back to node.add.
        let cleared = NodePorts::for_node(
            &json!({"ssh_port": 2222, "http_port": 8480, "https_port": 8443}),
            &orbit_proto::RoleSettings::default(),
        );
        assert_eq!(
            cleared,
            NodePorts {
                ssh: 2222,
                http: 80,
                https: 443,
                ..NodePorts::default()
            }
        );
        assert_eq!(
            NodePorts::for_node(&json!({}), &orbit_proto::RoleSettings::default()),
            NodePorts::default()
        );
        assert!(overlaps("ssh", "8443"));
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
            waiting: false,
            error_code: None,
            drift: drift::UNVERIFIABLE.into(),
            drift_at: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            held: Some(true),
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
            {"action": "allow", "protocol": "tcp", "port": "9000", "source": "any", "direction": "fwd", "comment": "orbit:rule-9", "destination": "any", "source_port": "any"},
            line(7, "allow", "tcp", "9000", "any"),
        ]});
        let listed = serde_json::from_value(out).unwrap();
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
    fn hub_protects_caddy_ports_and_nodes_protect_local_wireguard_listen_port() {
        let gw = protected(
            &["hub".into()],
            HubPorts::default(),
            NodePorts::default(),
            &[],
        );
        for (port, want) in [
            ("80", "http"),
            ("443", "https"),
            ("70:90", "http"),
            ("400:500", "https"),
            ("1:1000", "ssh"),
        ] {
            assert_eq!(guard(&gw, port).map(|e| e.name), Some(want), "{port}");
        }

        // Custom Caddy ports on `hub` follow RoleSettings.
        let custom = NodePorts::for_node(
            &json!({}),
            &orbit_proto::RoleSettings {
                caddy_http_port: Some(8480),
                caddy_https_port: Some(8443),
                ..Default::default()
            },
        );
        let custom_gw = protected(&["hub".into()], HubPorts::default(), custom, &[]);
        assert_eq!(guard(&custom_gw, "8480").map(|e| e.name), Some("http"));
        assert_eq!(guard(&custom_gw, "8443").map(|e| e.name), Some("https"));
        assert_eq!(guard(&custom_gw, "443"), None);

        // An ordinary node without `hub` or web roles can still deny 80 and 443,
        // while its local WireGuard ListenPort is protected and deduplicated against the fleet port.
        let local_wg = NodePorts {
            wireguard: NonZeroU16::new(34106),
            ..NodePorts::default()
        };
        let plain = protected(&[], HubPorts::default(), local_wg, &[]);
        assert_eq!(guard(&plain, "80"), None);
        assert_eq!(guard(&plain, "443"), None);
        for port in ["34106", "34000:35000", "51820"] {
            assert_eq!(
                guard(&plain, port).map(|e| e.name),
                Some("wireguard"),
                "{port}"
            );
        }
        let wg_ports: Vec<&str> = plain
            .iter()
            .filter(|e| e.name == "wireguard")
            .map(|e| e.port.as_str())
            .collect();
        assert_eq!(wg_ports, ["51820", "34106"]);

        let same_wg = NodePorts {
            wireguard: NonZeroU16::new(DEFAULT_WIREGUARD_PORT),
            ..NodePorts::default()
        };
        let dedup = protected(&[], HubPorts::default(), same_wg, &[]);
        assert_eq!(
            dedup.iter().filter(|e| e.name == "wireguard").count(),
            1,
            "local ListenPort matching the fleet port must not duplicate the entry"
        );
    }

    #[test]
    fn firewall_rule_failures_have_public_codes() {
        let failure = orbit_proto::ActionError::coded("firewall.apply_failed", "EPERM");
        let mapped = rule_failure(failure);
        assert_eq!(mapped.code(), "firewall_rule.apply_failed");
        assert!(mapped.message().contains("EPERM"));
        let offline = orbit_proto::ActionError::coded("node.offline", "node a is offline");
        assert_eq!(rule_failure(offline).code(), "node.offline");
    }
}
