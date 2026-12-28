//! The rules of Orbit's table, the table they render as, and the read-back of a live rule.
//!
//! [`crate::rules`] turns the node's operator rules into [`Rule`]s for the input and forward hooks, in their final
//! order. [`render_with_policy`] surrounds them with the node's floor and builds one `inet` table:
//!
//! - `input` at priority `filter` (0) and `forward` at `filter - 1`, ahead of Docker's iptables chains at `filter`.
//! - On pure Orbit nodes ([`PolicyMode::Enforce`]), both base chains use `policy drop`, with a lockout floor
//!   (loopback, established/related, invalid drop, ICMP/ICMPv6, DHCP, SSH, `WireGuard` UDP), operator rules in
//!   `FirewallRuleOrder`, and host/role floor (`WireGuard` interface, Incus bridge host services and Docker/WireGuard
//!   forwarding guarded by Incus NIC ACLs, WireGuard-to-Docker DNAT, public role ports including `ct status dnat`, and
//!   Docker container outbound — keeping WAN locked out of managed database ports).
//!   A node with strict access ([`HostPolicy::strict`]) opens neither SSH, nor the `WireGuard` interface, nor role ports or
//!   managed databases to all of them, but only what is declared ([`exposure`]).
//!   Two of its rules admit SSH and `WireGuard` ahead of everything an operator denies, but only during an emergency
//!   opening ([`emergency`]).
//! - On shared hosts with an external active `ufw` ([`PolicyMode::Coexist`]), both base chains keep `policy accept`
//!   with the minimal loopback and established/related floor so only explicit operator rules drop.
//!
//! The table's comment carries the hash of the policy and rules (`sha256=<hex>`): the read-back compares it, and
//! [`describe`] reads each live operator rule back from its expressions (skipping `floor:*` rules).

pub mod emergency;
pub mod exposure;
pub mod observe;
pub mod process_egress;

use std::collections::BTreeSet;
use std::net::IpAddr;

pub use orbit_proto::firewall::{ClusterLanAllow, ClusterLanProtocol, LiveRule, PolicyMode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::nft::{
    Base, Chain, CmpOp, CtKey, Expr, Hook, MetaKey, REG32, Rule as NftRule, Ruleset, Verdict,
};
use crate::rules::DOCKER_BRIDGES;

/// The most rules one hook may hold.
pub const MAX_RULES: usize = 1024;

/// An IP family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Family {
    /// IPv4.
    Four,
    /// IPv6.
    Six,
}

impl Family {
    const fn of(ip: IpAddr) -> Self {
        if ip.is_ipv6() { Self::Six } else { Self::Four }
    }
}

/// A refusal's stable code.
pub type Refusal = &'static str;
const INVALID: Refusal = "firewall.input_invalid";

/// Accept or drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Action {
    /// Accept the packet in this table.
    Accept,
    /// Drop the packet.
    Drop,
}

/// TCP or UDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Protocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

impl Protocol {
    const fn number(self) -> u8 {
        match self {
            Self::Tcp => 6,
            Self::Udp => 17,
        }
    }
}

/// The original (pre-DNAT) tuple of a forwarded connection: how a rule names a container's published port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Original {
    /// The protocol the client used.
    pub protocol: Protocol,
    /// The published port or range, `n` or `first:last`.
    pub dport: String,
    /// The client's address or CIDR, for a source-scoped rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saddr: Option<String>,
}

/// One rule of the table. Every field it leaves out matches anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// The rule's identity, such as `orbit:rule-12`; `nft list` shows it.
    pub comment: String,
    /// Accept or drop.
    pub action: Action,
    /// Input interfaces the rule does not match, such as Docker's bridges for hairpin traffic.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_iifname: Vec<String>,
    /// The source address or CIDR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saddr: Option<String>,
    /// TCP or UDP; needed for ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Protocol>,
    /// The destination port or range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dport: Option<String>,
    /// The pre-DNAT tuple (forward only): matches only connections that went through DNAT, such as a container's
    /// published port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original: Option<Original>,
}

impl Rule {
    /// A rule that matches anything, with this comment and action.
    #[must_use]
    pub fn new(comment: impl Into<String>, action: Action) -> Self {
        Self {
            comment: comment.into(),
            action,
            not_iifname: Vec::new(),
            saddr: None,
            protocol: None,
            dport: None,
            original: None,
        }
    }

    /// Checks the rule for a hook.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid` for anything outside the shape.
    pub fn check(&self, hook: Hook) -> Result<(), Refusal> {
        let bad = !comment(&self.comment)
            || (hook != Hook::FORWARD && self.original.is_some())
            || self.not_iifname.len() > 8
            || self.not_iifname.iter().any(|name| !interface(name))
            || self
                .dport
                .as_deref()
                .is_some_and(|port| self.protocol.is_none() || port_range(port).is_none());
        if bad {
            return Err(INVALID);
        }
        let family = self
            .saddr
            .as_deref()
            .map(|addr| cidr(addr).map(|(ip, _)| Family::of(ip)).ok_or(INVALID))
            .transpose()?;
        if let Some(original) = &self.original {
            port_range(&original.dport).ok_or(INVALID)?;
            if let Some(saddr) = &original.saddr {
                let (ip, _) = cidr(saddr).ok_or(INVALID)?;
                if family.is_some_and(|f| f != Family::of(ip)) {
                    return Err(INVALID);
                }
            }
        }
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// A table name: a lower-case letter, then lower-case letters, digits and `_`, at most 64 bytes.
#[must_use]
pub fn table_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// A comment: 1 to 96 printable ASCII bytes.
fn comment(text: &str) -> bool {
    (1..=96).contains(&text.len())
        && text
            .bytes()
            .all(|b| (b' '..=b'~').contains(&b) && b != b'"' && b != b'\\')
}

/// One public host or role port allowed by Orbit's floor in [`PolicyMode::Enforce`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ServicePort {
    /// Short ASCII label used in the rule comment (`floor:role-<label>`).
    pub label: String,
    /// TCP or UDP.
    pub protocol: Protocol,
    /// Destination port (`1..=65535`).
    pub port: u16,
}

/// A managed database published on a private IPv4 LAN address.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct LanDatabase {
    /// Original IPv4 destination before Docker DNAT.
    pub address: std::net::Ipv4Addr,
    /// Published TCP port.
    pub port: std::num::NonZeroU16,
}

/// A peer Orbit node allowed to reach a host TCP port over a private IPv4 LAN (`/32` source).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct LanPeerPort {
    /// Private IPv4 address of the peer node.
    pub source: std::net::Ipv4Addr,
    /// Host TCP destination port.
    pub port: std::num::NonZeroU16,
}

/// Host-level firewall configuration rendered around operator rules in [`PolicyMode::Enforce`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HostPolicy {
    /// Whether the base chains drop by default ([`PolicyMode::Enforce`]) or accept ([`PolicyMode::Coexist`]).
    pub mode: PolicyMode,
    /// The node has installed the Docker Process runtime hook and its ingress-port classifier.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub confined_process_ports: bool,
    /// SSH TCP ports allowed in the lockout floor (always includes 22 on pure Orbit nodes).
    pub ssh_ports: Vec<u16>,
    /// `WireGuard` interface name (such as `orbit`), if configured.
    pub wireguard_interface: Option<String>,
    /// Configured `WireGuard` UDP listen ports allowed in the lockout floor.
    pub wireguard_ports: Vec<u16>,
    /// Additional `WireGuard` ports reserved against denies without opening them to every source.
    /// Admission only, so these do not affect the rendered table or its hash.
    #[serde(skip)]
    pub protected_wireguard_ports: Vec<u16>,
    /// The UDP port of the fleet's message bus on the node that runs it, open on the `WireGuard` interface only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bus_port: Option<u16>,
    /// Instance bridge interface name (such as `orbitinst0`), if the node hosts Incus containers.
    pub incus_bridge: Option<String>,
    /// Host TCP ports reachable from `incus_bridge` (such as `3128` for `orbit-proxy` and Caddy `8443`).
    pub bridge_input_ports: Vec<u16>,
    /// Public role service ports allowed on `input` and via `ct status dnat` on `forward` (never database ports).
    pub role_ports: Vec<ServicePort>,
    /// TCP listeners reachable from the /24 of their LAN address.
    pub lan_databases: Vec<LanDatabase>,
    /// Host TCP ports reachable from specific private IPv4 peer nodes (`/32`).
    #[serde(default)]
    pub lan_peers: Vec<LanPeerPort>,
    /// Private IPv4 LAN addresses the `dns` role's private DNS answers on: UDP and TCP port 53 to that address, only
    /// from the /24 of that address. Port 53 stays closed to every other source, WAN included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan_dns: Vec<std::net::Ipv4Addr>,
    /// Cluster LAN allow rules rendered in every mode ([`PolicyMode::Enforce`] and [`PolicyMode::Coexist`]): inbound
    /// `WireGuard` UDP from other Cluster members' `lan_ip`, and inbound Caddy TCP from the Cluster Router's `lan_ip`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cluster_lan_allows: Vec<ClusterLanAllow>,
    /// The node forwards nothing between `WireGuard` peers: it is not the fleet's hub, nor about to be. A policy saved
    /// before this was told apart has no such member, and forwarded on every node.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub isolates_peers: bool,
    /// Strict access. None is legacy access: `WireGuard` whole, SSH, and the role ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<exposure::Strict>,
}

impl HostPolicy {
    /// Layered coexistence policy (`policy accept`, minimal floor only).
    #[must_use]
    pub fn coexist() -> Self {
        Self::default()
    }

    /// Pure Orbit default-drop policy with SSH in the lockout floor.
    #[must_use]
    pub fn enforce() -> Self {
        Self {
            mode: PolicyMode::Enforce,
            confined_process_ports: false,
            ssh_ports: vec![22],
            wireguard_interface: None,
            wireguard_ports: Vec::new(),
            protected_wireguard_ports: Vec::new(),
            bus_port: None,
            incus_bridge: None,
            bridge_input_ports: Vec::new(),
            role_ports: Vec::new(),
            lan_databases: Vec::new(),
            lan_peers: Vec::new(),
            lan_dns: Vec::new(),
            cluster_lan_allows: Vec::new(),
            isolates_peers: false,
            strict: None,
        }
    }

    /// Whether coexistence mode has Orbit-managed allow rules that require the table to stay loaded.
    #[must_use]
    pub fn has_coexist_rules(&self) -> bool {
        self.cluster_lan_allows
            .iter()
            .any(|rule| rule.source.is_private())
    }

    /// Whether every requested transport is already open to any source on this node.
    pub(crate) fn opens_to_any(&self, port: &str, protocols: &[Protocol]) -> bool {
        let Ok(port) = port.parse::<u16>() else {
            return false;
        };
        let legacy = self.strict.is_none();
        self.mode == PolicyMode::Enforce
            && protocols.iter().all(|protocol| match protocol {
                Protocol::Tcp
                    if legacy && self.incus_bridge.is_none() && self.ssh_ports.contains(&port) =>
                {
                    true
                }
                Protocol::Udp if self.wireguard_ports.contains(&port) => true,
                _ => {
                    legacy
                        && self
                            .role_ports
                            .iter()
                            .any(|service| service.protocol == *protocol && service.port == port)
                }
            })
    }

    /// Whether `port` (a single port or `first:last` range) overlaps any reserved `WireGuard` port.
    pub(crate) fn covers_wireguard_port(&self, port: &str) -> bool {
        let Some((start, end)) = port_range(port) else {
            return false;
        };
        self.wireguard_ports
            .iter()
            .chain(&self.protected_wireguard_ports)
            .any(|&wg| (start..=end).contains(&wg))
    }

    /// Validates the host policy's interface names, ports, and labels.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid` for an invalid interface name, zero port, missing SSH port in enforce mode, or invalid
    /// service label, and as [`Self::check_strict`].
    pub fn check(&self) -> Result<(), Refusal> {
        if self.mode == PolicyMode::Coexist {
            return Ok(());
        }
        if self.ssh_ports.is_empty()
            || self.ssh_ports.contains(&0)
            || self.wireguard_ports.contains(&0)
            || self.bus_port == Some(0)
            || self.bridge_input_ports.contains(&0)
            || self
                .wireguard_interface
                .as_deref()
                .is_some_and(|n| !valid_interface(n))
            || self
                .incus_bridge
                .as_deref()
                .is_some_and(|n| !valid_interface(n))
        {
            return Err(INVALID);
        }
        for svc in &self.role_ports {
            if svc.port == 0
                || svc.label.is_empty()
                || !comment(&format!("floor:role-dnat-{}", svc.label))
            {
                return Err(INVALID);
            }
        }
        self.check_strict().map_err(|failure| failure.code)
    }

    /// Checks strict access against the interfaces this policy names, and says what is wrong with it.
    ///
    /// # Errors
    ///
    /// As [`exposure::Strict::check`], and `firewall.zone_unresolved` when the policy names no such interface.
    pub fn check_strict(&self) -> Result<(), crate::Failure> {
        match &self.strict {
            Some(strict) if self.mode == PolicyMode::Enforce => exposure::check(self, strict),
            _ => Ok(()),
        }
    }
}

/// An exact Linux interface name (no trailing `*`): 1 to 15 bytes of `[A-Za-z0-9_.-]`.
#[must_use]
pub fn valid_interface(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// An interface name, 1 to 15 bytes of `[A-Za-z0-9_.-]`, with an optional trailing `*` that matches a prefix.
fn interface(name: &str) -> bool {
    let stem = name.strip_suffix('*').unwrap_or(name);
    valid_interface(stem)
}

/// `n` or `first:last` within 1..=65535, first < last, without leading zeros.
#[must_use]
pub fn port_range(text: &str) -> Option<(u16, u16)> {
    let number = |s: &str| {
        (!s.is_empty()
            && s.len() <= 5
            && s.bytes().all(|b| b.is_ascii_digit())
            && !s.starts_with('0'))
        .then(|| s.parse::<u16>().ok())
        .flatten()
        .filter(|n| *n > 0)
    };
    match text.split_once(':') {
        None => number(text).map(|n| (n, n)),
        Some((a, b)) => {
            let (a, b) = (number(a)?, number(b)?);
            (a < b).then_some((a, b))
        }
    }
}

/// An address or a canonical CIDR (no host bits set), as the network and prefix length. `0.0.0.0/0` and `::/0` are one
/// whole family.
#[must_use]
pub fn cidr(text: &str) -> Option<(IpAddr, u8)> {
    let (address, prefix) = match text.split_once('/') {
        None => (text, None),
        Some((a, p)) => (a, Some(p)),
    };
    let ip: IpAddr = address.parse().ok()?;
    let max = if ip.is_ipv6() { 128 } else { 32 };
    let bits = match prefix {
        None => max,
        Some(p) if !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()) => {
            p.parse::<u8>().ok()?
        }
        Some(_) => return None,
    };
    if bits > max {
        return None;
    }
    let canonical = match ip {
        IpAddr::V4(v4) => u32::from(v4) & !mask32(bits) == 0 || bits == 32,
        IpAddr::V6(v6) => u128::from(v6) & !mask128(bits) == 0 || bits == 128,
    };
    canonical.then_some((ip, bits))
}

fn mask32(bits: u8) -> u32 {
    u32::MAX.checked_shl(32 - u32::from(bits)).unwrap_or(0)
}

fn mask128(bits: u8) -> u128 {
    u128::MAX.checked_shl(128 - u32::from(bits)).unwrap_or(0)
}

// ---------------------------------------------------------------------------------------------------------------------
// Rendering

const R: u32 = REG32;

fn meta(key: MetaKey) -> Expr {
    Expr::Meta { key, dreg: R }
}

fn cmp(op: CmpOp, data: impl Into<Vec<u8>>) -> Expr {
    Expr::Cmp {
        sreg: R,
        op,
        data: data.into(),
    }
}

fn nfproto(family: Family) -> [Expr; 2] {
    let proto = match family {
        Family::Four => crate::nft::NFPROTO_IPV4,
        Family::Six => crate::nft::NFPROTO_IPV6,
    };
    [meta(MetaKey::NFPROTO), cmp(CmpOp::EQ, [proto])]
}

fn l4(protocol: u8) -> [Expr; 2] {
    [meta(MetaKey::L4PROTO), cmp(CmpOp::EQ, [protocol])]
}

/// `iifname`/`oifname` equal to or different from a name; a trailing `*` compares only the prefix, as `nft` does.
fn ifname(key: MetaKey, name: &str, op: CmpOp) -> [Expr; 2] {
    let bytes = if let Some(prefix) = name.strip_suffix('*') {
        prefix.as_bytes().to_vec()
    } else {
        let mut v = vec![0u8; 16];
        v[..name.len()].copy_from_slice(name.as_bytes());
        v
    };
    [meta(key), cmp(op, bytes)]
}

/// A value in `[first, last]` already loaded in the register.
fn range(first: &[u8], last: &[u8]) -> Vec<Expr> {
    if first == last {
        vec![cmp(CmpOp::EQ, first)]
    } else {
        vec![cmp(CmpOp::GTE, first), cmp(CmpOp::LTE, last)]
    }
}

/// `ip saddr`/`ip6 saddr` within a CIDR.
fn address(text: &str) -> Vec<Expr> {
    ip_address(text, Side::Source)
}

/// Which address of a packet a match reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Source,
    Destination,
}

fn ip_address(text: &str, side: Side) -> Vec<Expr> {
    let destination = side == Side::Destination;
    let (ip, bits) = cidr(text).expect("checked");
    let (offset, len, net, mask): (u32, u32, Vec<u8>, Vec<u8>) = match ip {
        IpAddr::V4(v4) => (
            12,
            4,
            v4.octets().to_vec(),
            mask32(bits).to_be_bytes().to_vec(),
        ),
        IpAddr::V6(v6) => (
            8,
            16,
            v6.octets().to_vec(),
            mask128(bits).to_be_bytes().to_vec(),
        ),
    };
    let mut out = Vec::from(nfproto(Family::of(ip)));
    out.push(Expr::Payload {
        dreg: R,
        base: Base::NETWORK,
        offset: if destination { offset + len } else { offset },
        len,
    });
    if mask.iter().any(|b| *b != 0xff) {
        out.push(Expr::Bitwise {
            reg: R,
            xor: vec![0; mask.len()],
            mask,
        });
    }
    out.push(cmp(CmpOp::EQ, net));
    out
}

/// A transport port (offset 0 source, 2 destination) within a range.
fn port(range_text: &str, offset: u32) -> Vec<Expr> {
    let (a, b) = port_range(range_text).expect("checked");
    let mut out = vec![Expr::Payload {
        dreg: R,
        base: Base::TRANSPORT,
        offset,
        len: 2,
    }];
    out.extend(range(&a.to_be_bytes(), &b.to_be_bytes()));
    out
}

/// `ct state` has one of these bits.
fn ct_state(bits: u32) -> Vec<Expr> {
    vec![
        Expr::Ct {
            dreg: R,
            key: CtKey::STATE,
            direction: None,
        },
        Expr::Bitwise {
            reg: R,
            mask: bits.to_ne_bytes().to_vec(),
            xor: vec![0; 4],
        },
        cmp(CmpOp::NEQ, 0u32.to_ne_bytes()),
    ]
}

/// `ct status dnat`: matches connections that went through `PREROUTING` DNAT (such as Docker published ports).
fn ct_status_dnat() -> Vec<Expr> {
    const IPS_DST_NAT: u32 = 1 << 5;
    vec![
        Expr::Ct {
            dreg: R,
            key: CtKey::STATUS,
            direction: None,
        },
        Expr::Bitwise {
            reg: R,
            mask: IPS_DST_NAT.to_ne_bytes().to_vec(),
            xor: vec![0; 4],
        },
        cmp(CmpOp::NEQ, 0u32.to_ne_bytes()),
    ]
}

/// `ct status dnat ct original protocol P ct original proto-dst D [ct original saddr S]`.
fn original(o: &Original) -> Vec<Expr> {
    let mut out = ct_status_dnat();
    out.extend([
        Expr::Ct {
            dreg: R,
            key: CtKey::PROTOCOL,
            direction: None,
        },
        cmp(CmpOp::EQ, [o.protocol.number()]),
        Expr::Ct {
            dreg: R,
            key: CtKey::PROTO_DST,
            direction: Some(0),
        },
    ]);
    let (a, b) = port_range(&o.dport).expect("checked");
    out.extend(range(&a.to_be_bytes(), &b.to_be_bytes()));
    if let Some(saddr) = &o.saddr {
        let (ip, bits) = cidr(saddr).expect("checked");
        let (key, net, mask): (CtKey, Vec<u8>, Vec<u8>) = match ip {
            IpAddr::V4(v4) => (
                CtKey::SRC_IP,
                v4.octets().to_vec(),
                mask32(bits).to_be_bytes().to_vec(),
            ),
            IpAddr::V6(v6) => (
                CtKey::SRC_IP6,
                v6.octets().to_vec(),
                mask128(bits).to_be_bytes().to_vec(),
            ),
        };
        out.extend(nfproto(Family::of(ip)));
        out.push(Expr::Ct {
            dreg: R,
            key,
            direction: Some(0),
        });
        if mask.iter().any(|b| *b != 0xff) {
            out.push(Expr::Bitwise {
                reg: R,
                xor: vec![0; mask.len()],
                mask,
            });
        }
        out.push(cmp(CmpOp::EQ, net));
    }
    out
}

/// The matches of one rule, without its counter and verdict.
fn matches(rule: &Rule) -> Vec<Expr> {
    let mut out = Vec::new();
    for name in &rule.not_iifname {
        out.extend(ifname(MetaKey::IIFNAME, name, CmpOp::NEQ));
    }
    if let Some(original) = &rule.original {
        out.extend(self::original(original));
    }
    if let Some(saddr) = &rule.saddr {
        out.extend(address(saddr));
    }
    if let Some(protocol) = rule.protocol {
        out.extend(l4(protocol.number()));
        if let Some(dport) = &rule.dport {
            out.extend(port(dport, 2));
        }
    }
    out
}

/// The hooks of the table, with their base chain names and priorities: input at `filter`, forward at `filter - 1`,
/// ahead of Docker's chains.
const CHAINS: [(&str, Hook, i32); 2] = [("input", Hook::INPUT, 0), ("forward", Hook::FORWARD, -1)];

/// IPv4 ICMP types allowed in enforce mode: destination unreachable (3, PMTUD), echo request (8), time exceeded /
/// parameter problem (11-12).
const ICMP: [(u8, u8); 3] = [(3, 3), (8, 8), (11, 12)];

/// IPv6 `ICMPv6` types allowed in enforce mode: errors 1-4 (PMTUD needs 2), echo request (128), MLD / neighbor discovery
/// / redirect (130-137), `MLDv2` reports (143).
const ICMPV6: [(u8, u8); 4] = [(1, 4), (128, 128), (130, 137), (143, 143)];

const RFC1918: [&str; 3] = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"];

/// Non-public destinations blocked for Docker container egress (in addition to link-local):
/// RFC 1918, CGNAT/Tailscale (`100.64.0.0/10`), loopback (`127.0.0.0/8`, `::1/128`),
/// unspecified (`0.0.0.0/8`), benchmark (`198.18.0.0/15`), and IPv6 ULA (`fc00::/7`).
const DOCKER_PRIVATE_DROPS: [&str; 9] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "0.0.0.0/8",
    "198.18.0.0/15",
    "fc00::/7",
    "::1/128",
];

/// Source in `subnet`, destination `address`.
fn address_rule(subnet: &str, address: std::net::Ipv4Addr) -> Vec<Expr> {
    let mut e = ip_address(subnet, Side::Source);
    e.extend(ip_address(&address.to_string(), Side::Destination));
    e
}

fn not_from_docker() -> Vec<Expr> {
    DOCKER_BRIDGES
        .into_iter()
        .flat_map(|name| ifname(MetaKey::IIFNAME, name, CmpOp::NEQ))
        .collect()
}

/// The minimal coexistence floor of one chain, before operator rules: loopback (input only), then established and
/// related.
#[must_use]
pub fn floor(chain: &str) -> Vec<(String, Vec<Expr>, Action)> {
    floor_before(chain, &HostPolicy::coexist())
}

/// Floor rules placed BEFORE operator rules: loopback, established/related, and (in [`PolicyMode::Enforce`]) invalid
/// drop, the emergency opening, ICMP/ICMPv6, DHCP, SSH, and `WireGuard` UDP lockout protection.
#[must_use]
pub fn floor_before(chain: &str, host: &HostPolicy) -> Vec<(String, Vec<Expr>, Action)> {
    let mut out: Vec<(String, Vec<Expr>, Action)> = Vec::new();
    let accept =
        |comment: &str, exprs: Vec<Expr>| (format!("floor:{comment}"), exprs, Action::Accept);
    if chain == "input" {
        out.push(accept(
            "loopback",
            Vec::from(ifname(MetaKey::IIFNAME, "lo", CmpOp::EQ)),
        ));
    }
    out.push(accept("established", ct_state(2 | 4)));
    if host.mode == PolicyMode::Coexist {
        return out;
    }
    out.push(("floor:invalid".to_owned(), ct_state(1), Action::Drop));
    out.extend(emergency::rules(chain));
    if chain != "input" {
        return out;
    }
    for (first, last) in ICMP {
        let mut e = Vec::from(nfproto(Family::Four));
        e.extend(l4(1));
        e.push(Expr::Payload {
            dreg: R,
            base: Base::TRANSPORT,
            offset: 0,
            len: 1,
        });
        e.extend(range(&[first], &[last]));
        out.push(accept("icmp", e));
    }
    for (first, last) in ICMPV6 {
        let mut e = Vec::from(nfproto(Family::Six));
        e.extend(l4(58));
        e.push(Expr::Payload {
            dreg: R,
            base: Base::TRANSPORT,
            offset: 0,
            len: 1,
        });
        e.extend(range(&[first], &[last]));
        out.push(accept("icmpv6", e));
    }
    // DHCPv4 client replies (67 -> 68) and DHCPv6 client replies from link-local (547 -> 546).
    let mut dhcp = Vec::from(nfproto(Family::Four));
    dhcp.extend(l4(17));
    dhcp.extend(port("67", 0));
    dhcp.extend(port("68", 2));
    out.push(accept("dhcp", dhcp));
    let mut dhcp6 = address("fe80::/10");
    dhcp6.extend(l4(17));
    dhcp6.extend(port("547", 0));
    dhcp6.extend(port("546", 2));
    out.push(accept("dhcpv6", dhcp6));
    let ssh_ports: BTreeSet<u16> = host.ssh_ports.iter().copied().collect();
    if host.strict.is_some() {
        out.extend(exposure::ssh(host, &ssh_ports));
    }
    for p in ssh_ports.into_iter().filter(|_| host.strict.is_none()) {
        let mut ssh = not_from_docker();
        if let Some(bridge) = &host.incus_bridge {
            ssh.extend(ifname(MetaKey::IIFNAME, bridge, CmpOp::NEQ));
        }
        ssh.extend(l4(Protocol::Tcp.number()));
        ssh.extend(port(&p.to_string(), 2));
        out.push(accept("ssh", ssh));
    }
    let wg_ports: BTreeSet<u16> = host.wireguard_ports.iter().copied().collect();
    for p in wg_ports {
        let mut wg = Vec::from(l4(Protocol::Udp.number()));
        wg.extend(port(&p.to_string(), 2));
        out.push(accept("wireguard", wg));
    }
    // Before the operator rules: they never cut the fleet off from its message bus.
    if let (Some(bus), Some(wg)) = (host.bus_port, &host.wireguard_interface) {
        let mut e = Vec::from(ifname(MetaKey::IIFNAME, wg, CmpOp::EQ));
        e.extend(l4(Protocol::Udp.number()));
        e.extend(port(&bus.to_string(), 2));
        out.push(accept("bus", e));
    }
    out
}

/// Floor rules placed AFTER operator rules and BEFORE default `policy drop` in [`PolicyMode::Enforce`]: trusted
/// `WireGuard` interface, Incus bridge host services and Docker/WireGuard forwarding, WireGuard-to-Docker DNAT, public
/// role ports (including pre-DNAT `ct status dnat`), and Docker container outbound. Strict access has its exposures in place
/// of the whole `WireGuard` interface, its DNAT, the role ports and the managed databases. In [`PolicyMode::Coexist`],
/// renders only Orbit's Cluster LAN allow rules (`floor:cluster-lan`) on `input`.
#[must_use]
pub fn floor_after(chain: &str, host: &HostPolicy) -> Vec<(String, Vec<Expr>, Action)> {
    if host.mode == PolicyMode::Coexist {
        return if chain == "input" {
            cluster_lan_rules(host)
        } else {
            Vec::new()
        };
    }
    let mut out = if host.confined_process_ports {
        process_egress::host_grants()
    } else {
        Vec::new()
    };
    let accept =
        |comment: String, exprs: Vec<Expr>| (format!("floor:{comment}"), exprs, Action::Accept);
    let legacy = host.strict.is_none();
    if let Some(strict) = &host.strict {
        out.extend(exposure::rules(chain, host, strict));
    }
    let mut seen_roles: BTreeSet<(Protocol, u16)> = BTreeSet::new();
    let unique_roles: Vec<&ServicePort> = host
        .role_ports
        .iter()
        .filter(|_| legacy)
        .filter(|svc| seen_roles.insert((svc.protocol, svc.port)))
        .collect();
    match chain {
        "input" => {
            if let Some(wg) = host.wireguard_interface.as_ref().filter(|_| legacy) {
                out.push(accept(
                    "wireguard-if".into(),
                    Vec::from(ifname(MetaKey::IIFNAME, wg, CmpOp::EQ)),
                ));
            }
            if let Some(bridge) = &host.incus_bridge {
                let mut bridge_dhcp = Vec::from(ifname(MetaKey::IIFNAME, bridge, CmpOp::EQ));
                bridge_dhcp.extend(nfproto(Family::Four));
                bridge_dhcp.extend(l4(Protocol::Udp.number()));
                bridge_dhcp.extend(port("68", 0));
                bridge_dhcp.extend(port("67", 2));
                out.push(accept("bridge-dhcp".into(), bridge_dhcp));
                let bridge_ports: BTreeSet<u16> = host.bridge_input_ports.iter().copied().collect();
                for p in bridge_ports {
                    let mut svc = Vec::from(ifname(MetaKey::IIFNAME, bridge, CmpOp::EQ));
                    svc.extend(l4(Protocol::Tcp.number()));
                    svc.extend(port(&p.to_string(), 2));
                    out.push(accept("bridge-service".into(), svc));
                }
            }
            for svc in unique_roles {
                let mut e = not_from_docker();
                e.extend(l4(svc.protocol.number()));
                e.extend(port(&svc.port.to_string(), 2));
                out.push(accept(format!("role-{}", svc.label), e));
            }
            for peer in host
                .lan_peers
                .iter()
                .filter(|peer| peer.source.is_private())
            {
                let mut e = address(&peer.source.to_string());
                e.extend(l4(Protocol::Tcp.number()));
                e.extend(port(&peer.port.to_string(), 2));
                out.push(accept("lan-peer".into(), e));
            }
            let lan_dns: BTreeSet<_> = host
                .lan_dns
                .iter()
                .filter(|address| address.is_private())
                .collect();
            for address in lan_dns {
                let [a, b, c, _] = address.octets();
                for protocol in [Protocol::Udp, Protocol::Tcp] {
                    let mut e = address_rule(&format!("{a}.{b}.{c}.0/24"), *address);
                    e.extend(l4(protocol.number()));
                    e.extend(port("53", 2));
                    out.push(accept("lan-dns".into(), e));
                }
            }
            out.extend(cluster_lan_rules(host));
        }
        "forward" => {
            // Incus containers -> Docker bridges (managed DBs, Reverb, Docker processes), guarded by Incus NIC ACLs.
            if let Some(bridge) = &host.incus_bridge {
                for docker_if in DOCKER_BRIDGES {
                    let mut e = Vec::from(ifname(MetaKey::IIFNAME, bridge, CmpOp::EQ));
                    e.extend(ifname(MetaKey::OIFNAME, docker_if, CmpOp::EQ));
                    out.push(accept("bridge-docker".into(), e));
                }
                // The Incus NIC ACL grants each attached destination and TCP port.
                for net in RFC1918 {
                    let mut e = Vec::from(ifname(MetaKey::IIFNAME, bridge, CmpOp::EQ));
                    e.extend(l4(Protocol::Tcp.number()));
                    e.extend(ip_address(net, Side::Destination));
                    out.push(accept("bridge-private-tcp".into(), e));
                }
                // Cross-node attached DB/Reverb over WireGuard, guarded by per-Instance Incus NIC ACLs.
                if let Some(wg) = &host.wireguard_interface {
                    let mut e = Vec::from(ifname(MetaKey::IIFNAME, bridge, CmpOp::EQ));
                    e.extend(ifname(MetaKey::OIFNAME, wg, CmpOp::EQ));
                    out.push(accept("bridge-wireguard".into(), e));
                }
            }
            // WireGuard peers -> Docker published ports (DNAT) and WireGuard hub peer-to-peer forwarding.
            if let Some(wg) = &host.wireguard_interface {
                for docker_if in DOCKER_BRIDGES.into_iter().filter(|_| legacy) {
                    let mut e = Vec::from(ifname(MetaKey::IIFNAME, wg, CmpOp::EQ));
                    e.extend(ifname(MetaKey::OIFNAME, docker_if, CmpOp::EQ));
                    e.extend(ct_status_dnat());
                    out.push(accept("wireguard-docker-dnat".into(), e));
                }
                if !host.isolates_peers {
                    let mut hub = Vec::from(ifname(MetaKey::IIFNAME, wg, CmpOp::EQ));
                    hub.extend(ifname(MetaKey::OIFNAME, wg, CmpOp::EQ));
                    out.push(accept("wireguard-forward".into(), hub));
                }
            }
            if let Some(strict) = &host.strict {
                out.extend(exposure::undeclared(host, strict));
            }
            for ingress in DOCKER_BRIDGES {
                let mut docker_rule = |name: &str, matches: Vec<Expr>, action| {
                    let mut e = Vec::from(ifname(MetaKey::IIFNAME, ingress, CmpOp::EQ));
                    e.extend(matches);
                    out.push((format!("floor:docker-{name}"), e, action));
                };
                // An explicitly configured trusted interface can itself have a br-* name.
                for egress in host.wireguard_interface.iter().chain(&host.incus_bridge) {
                    docker_rule(
                        "deny-trusted",
                        Vec::from(ifname(MetaKey::OIFNAME, egress, CmpOp::EQ)),
                        Action::Drop,
                    );
                }
                for egress in DOCKER_BRIDGES {
                    docker_rule(
                        "hairpin",
                        Vec::from(ifname(MetaKey::OIFNAME, egress, CmpOp::EQ)),
                        Action::Accept,
                    );
                }
                // Link-local is blocked even for DNS. LAN resolvers need both UDP and TCP.
                for net in ["169.254.0.0/16", "fe80::/10"] {
                    docker_rule(
                        "link-local",
                        ip_address(net, Side::Destination),
                        Action::Drop,
                    );
                }
                for protocol in [Protocol::Udp, Protocol::Tcp] {
                    let mut dns = Vec::from(l4(protocol.number()));
                    dns.extend(port("53", 2));
                    docker_rule("dns", dns, Action::Accept);
                }
                for net in DOCKER_PRIVATE_DROPS {
                    docker_rule("private", ip_address(net, Side::Destination), Action::Drop);
                }
                docker_rule("out", Vec::new(), Action::Accept);
            }
            for database in host
                .lan_databases
                .iter()
                .filter(|database| legacy && database.address.is_private())
            {
                let [a, b, c, _] = database.address.octets();
                for docker_if in DOCKER_BRIDGES {
                    let mut e = Vec::from(ifname(MetaKey::OIFNAME, docker_if, CmpOp::EQ));
                    e.extend(original(&Original {
                        protocol: Protocol::Tcp,
                        dport: database.port.to_string(),
                        saddr: Some(format!("{a}.{b}.{c}.0/24")),
                    }));
                    e.extend(exposure::original_destination(database.address));
                    out.push(accept("lan-database".into(), e));
                }
            }
            // Public role ports published via Docker DNAT (never database ports: WAN stays locked out of DBs).
            for svc in unique_roles {
                let mut e = not_from_docker();
                e.extend(original(&Original {
                    protocol: svc.protocol,
                    dport: svc.port.to_string(),
                    saddr: None,
                }));
                out.push(accept(format!("role-dnat-{}", svc.label), e));
            }
        }
        _ => {}
    }
    out
}

/// The hash of the rules both hooks hold, as hex: the coexistence table's identity.
///
/// # Panics
///
/// Never: rules are plain data and always serialise.
#[must_use]
pub fn hash(input: &[Rule], forward: &[Rule]) -> String {
    let bytes = serde_json::to_vec(&(input, forward)).expect("rules serialise");
    hex(&Sha256::digest(bytes))
}

/// The hash of the host policy and operator rules, as hex: the table's identity.
///
/// # Panics
///
/// Never: policy and rules are plain data and always serialise.
#[must_use]
pub fn hash_with_policy(input: &[Rule], forward: &[Rule], host: &HostPolicy) -> String {
    if host.mode == PolicyMode::Coexist && !host.has_coexist_rules() {
        return hash(input, forward);
    }
    let bytes = serde_json::to_vec(&(host, input, forward)).expect("policy and rules serialise");
    hex(&Sha256::digest(bytes))
}

/// The Cluster peers a node admits: from any interface, or, with strict access, only to the LAN address on the interface
/// that holds it.
fn cluster_lan_rules(host: &HostPolicy) -> Vec<(String, Vec<Expr>, Action)> {
    let lan = host.strict.as_ref().and_then(exposure::Strict::lan);
    let rules: BTreeSet<ClusterLanAllow> = host
        .cluster_lan_allows
        .iter()
        .copied()
        .filter(|rule| rule.source.is_private())
        .collect();
    rules
        .into_iter()
        .map(|rule| {
            let proto = match rule.protocol {
                ClusterLanProtocol::Tcp => Protocol::Tcp,
                ClusterLanProtocol::Udp => Protocol::Udp,
            };
            let source = rule.source.to_string();
            let mut e = match lan {
                Some((interface, own)) => {
                    let mut e = Vec::from(ifname(MetaKey::IIFNAME, interface, CmpOp::EQ));
                    e.extend(address_rule(&source, own));
                    e
                }
                None => address(&source),
            };
            e.extend(l4(proto.number()));
            e.extend(port(&rule.port.get().to_string(), 2));
            ("floor:cluster-lan".to_owned(), e, Action::Accept)
        })
        .collect()
}

/// The table's comment: the hash of its policy and operator rules.
#[must_use]
pub fn table_comment(hash: &str) -> String {
    format!("sha256={hash}")
}

/// Renders the rules of both hooks as one coexistence table (`policy accept`), after checking each rule.
///
/// # Errors
///
/// `firewall.input_invalid` for a bad table name, too many rules, or a rule outside its hook's shape.
pub fn render(table: &str, input: &[Rule], forward: &[Rule]) -> Result<Ruleset, Refusal> {
    render_with_policy(table, input, forward, &HostPolicy::coexist())
}

/// Renders the host policy and operator rules of both hooks as one `inet` table, after checking each rule and the host
/// policy.
///
/// # Errors
///
/// `firewall.input_invalid` for a bad table name, invalid host policy, too many rules, or a rule outside its hook's
/// shape, and as [`HostPolicy::check_strict`].
pub fn render_with_policy(
    table: &str,
    input: &[Rule],
    forward: &[Rule],
    host: &HostPolicy,
) -> Result<Ruleset, Refusal> {
    if !table_name(table) || input.len() > MAX_RULES || forward.len() > MAX_RULES {
        return Err(INVALID);
    }
    host.check()?;
    for rule in input {
        rule.check(Hook::INPUT)?;
    }
    for rule in forward {
        rule.check(Hook::FORWARD)?;
    }
    let default_drop = host.mode == PolicyMode::Enforce;
    let mut out = Ruleset {
        table: table.to_owned(),
        comment: table_comment(&hash_with_policy(input, forward, host)),
        ..Ruleset::default()
    };
    if default_drop {
        out.sets = emergency::sets();
        if let Some(strict) = &host.strict {
            out.sets.extend(exposure::sets(strict));
            out.elements = exposure::elements(strict);
        }
    }
    for ((chain, hook, priority), rules) in CHAINS.into_iter().zip([input, forward]) {
        out.chains.push(Chain {
            name: chain.to_owned(),
            base: Some((hook, priority, default_drop)),
        });
        let verdict = |action| match action {
            Action::Accept => Verdict::Accept,
            Action::Drop => Verdict::Drop,
        };
        let before = floor_before(chain, host).into_iter();
        let rules = rules
            .iter()
            .map(|r| (r.comment.clone(), matches(r), r.action));
        let after = floor_after(chain, host).into_iter();
        for (comment, mut exprs, action) in before.chain(rules).chain(after) {
            exprs.push(Expr::Counter);
            exprs.push(Expr::Verdict(verdict(action)));
            out.rules.push(NftRule {
                chain: chain.to_owned(),
                comment,
                exprs,
            });
        }
    }
    Ok(out)
}

/// Comments of the rules the agent adds itself, which the live view leaves out.
fn internal(comment: &str) -> bool {
    comment.starts_with("floor:")
}

pub(crate) fn interface_text(data: &[u8]) -> String {
    let end = data.iter().position(|b| *b == 0);
    let name = String::from_utf8_lossy(&data[..end.unwrap_or(data.len())]).into_owned();
    if end.is_none() && data.len() < 16 {
        format!("{name}*")
    } else {
        name
    }
}

pub(crate) fn address_text(network: &[u8], mask: Option<&[u8]>) -> Option<String> {
    let ip = match network.len() {
        4 => IpAddr::from(<[u8; 4]>::try_from(network).ok()?),
        16 => IpAddr::from(<[u8; 16]>::try_from(network).ok()?),
        _ => return None,
    };
    let bits: u32 = mask.map_or(u32::try_from(network.len() * 8).ok()?, |m| {
        m.iter().map(|b| b.count_ones()).sum()
    });
    Some(if usize::try_from(bits).ok()? == network.len() * 8 {
        ip.to_string()
    } else {
        format!("{ip}/{bits}")
    })
}

fn port_text(value: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(value.try_into().ok()?))
}

/// What [`describe`] last loaded into the register: a meta key, an address or a port (`true` for the source), or a
/// conntrack key.
enum Loaded {
    None,
    Meta(MetaKey),
    Address(bool),
    Port(bool),
    Ct,
}

/// Reads one rule back from its expressions as [`LiveRule`]: the inverse of the matches this crate writes. None for the
/// agent's own floor, a rule on another hook, the forward twin of an operator rule (its pre-DNAT tuple), and a rule
/// without an accept or drop verdict.
#[must_use]
pub fn describe(chain: &str, comment: &str, exprs: &[Expr]) -> Option<LiveRule> {
    if internal(comment) || !matches!(chain, "input" | "forward") {
        return None;
    }
    let mut rule = LiveRule {
        action: String::new(),
        protocol: "any".into(),
        port: "any".into(),
        destination: "any".into(),
        source_port: "any".into(),
        source: "any".into(),
        direction: if chain == "input" {
            "in".into()
        } else {
            "fwd".into()
        },
        in_interface: None,
        out_interface: None,
        family: None,
        comment: comment.to_owned(),
    };
    let mut loaded = Loaded::None;
    let mut mask: Option<Vec<u8>> = None;
    let mut low: Option<u16> = None;
    for expr in exprs {
        match expr {
            Expr::Meta { key, .. } => {
                loaded = Loaded::Meta(*key);
                mask = None;
            }
            Expr::Payload { base, offset, .. } if *base == Base::NETWORK => {
                loaded = Loaded::Address(matches!(offset, 12 | 8));
                mask = None;
            }
            Expr::Payload { base, offset, .. } if *base == Base::TRANSPORT => {
                loaded = Loaded::Port(*offset == 0);
                low = None;
            }
            Expr::Ct { key, direction, .. } => {
                if *key == CtKey::PROTO_DST && *direction == Some(0) {
                    // A container's published port: the forward twin of an operator rule.
                    return None;
                }
                loaded = Loaded::Ct;
            }
            Expr::Bitwise { mask: m, .. } => mask = Some(m.clone()),
            Expr::Cmp { op, data, .. } => match &loaded {
                Loaded::Meta(key) if *key == MetaKey::IIFNAME && *op == CmpOp::EQ => {
                    rule.in_interface = Some(interface_text(data));
                }
                Loaded::Meta(key) if *key == MetaKey::OIFNAME && *op == CmpOp::EQ => {
                    rule.out_interface = Some(interface_text(data));
                }
                Loaded::Meta(key) if *key == MetaKey::NFPROTO => {
                    rule.family = match data.first() {
                        Some(2) => Some("v4".into()),
                        Some(10) => Some("v6".into()),
                        _ => rule.family.take(),
                    };
                }
                Loaded::Meta(key) if *key == MetaKey::L4PROTO && *op == CmpOp::EQ => {
                    rule.protocol = match data.first() {
                        Some(6) => "tcp".into(),
                        Some(17) => "udp".into(),
                        Some(other) => other.to_string(),
                        None => "any".into(),
                    };
                }
                Loaded::Address(source) => {
                    let text = address_text(data, mask.as_deref())?;
                    rule.family = Some(if data.len() == 16 {
                        "v6".into()
                    } else {
                        "v4".into()
                    });
                    if *source {
                        rule.source = text;
                    } else {
                        rule.destination = text;
                    }
                }
                Loaded::Port(source) => {
                    let value = port_text(data)?;
                    let text = match op {
                        o if *o == CmpOp::GTE => {
                            low = Some(value);
                            continue;
                        }
                        o if *o == CmpOp::LTE => format!("{}:{value}", low?),
                        _ => value.to_string(),
                    };
                    if *source {
                        rule.source_port = text;
                    } else {
                        rule.port = text;
                    }
                }
                _ => {}
            },
            Expr::Verdict(Verdict::Accept) => rule.action = "allow".into(),
            Expr::Verdict(Verdict::Drop) => rule.action = "deny".into(),
            _ => {}
        }
    }
    (!rule.action.is_empty()).then_some(rule)
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
