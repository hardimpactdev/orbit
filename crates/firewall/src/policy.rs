//! The rules of Orbit's table, the table they render as, and the read-back of a live rule.
//!
//! [`crate::rules`] turns the node's operator rules into [`Rule`]s for the input and forward hooks, in their final
//! order. [`render`] puts a small floor before them and makes one `inet` table:
//!
//! - `input` at priority `filter` (0) and `forward` at `filter - 1`, both with policy accept. Docker's iptables chains
//!   and Incus run at `filter`, so a drop here is final for them and an accept only passes the packet on.
//! - The floor accepts loopback and established or related traffic, so a rule judges only new connections, as ufw's
//!   own chains do.
//!
//! The table's comment carries the hash of the rules (`sha256=<hex>`): the read-back compares it, and [`describe`]
//! reads each live rule back from its expressions.
//!
//! Ported from the old Orbit agent's `crates/firewall/src/policy.rs`. Left out: the whole-node policy (generation,
//! enforce and shadow modes, confirm, the `WireGuard` lockout floor, would-drop records). Orbit's managed rules do not
//! exist here yet, so the chains keep policy accept and only operator rules drop.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::nft::{
    Base, Chain, CmpOp, CtKey, Expr, Hook, MetaKey, REG32, Rule as NftRule, Ruleset, Verdict,
};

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

/// A rule's family on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum IpFamily {
    /// IPv4.
    #[serde(rename = "ip")]
    Ip,
    /// IPv6.
    #[serde(rename = "ip6")]
    Ip6,
}

impl IpFamily {
    const fn family(self) -> Family {
        match self {
            Self::Ip => Family::Four,
            Self::Ip6 => Family::Six,
        }
    }
}

/// Which address of a packet a match reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Source,
    Destination,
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
    /// `ip` or `ip6`: the rule matches only that family. Addresses imply it; this names it for a rule without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<IpFamily>,
    /// The input interface; a trailing `*` matches a prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iifname: Option<String>,
    /// The output interface (forward only); a trailing `*` matches a prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oifname: Option<String>,
    /// Input interfaces the rule does not match, such as Docker's bridges for hairpin traffic.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_iifname: Vec<String>,
    /// Output interfaces the rule does not match.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_oifname: Vec<String>,
    /// The source address or CIDR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saddr: Option<String>,
    /// The destination address or CIDR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daddr: Option<String>,
    /// TCP or UDP; needed for ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Protocol>,
    /// The source port or range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sport: Option<String>,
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
            family: None,
            iifname: None,
            oifname: None,
            not_iifname: Vec::new(),
            not_oifname: Vec::new(),
            saddr: None,
            daddr: None,
            protocol: None,
            sport: None,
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
        let forward = hook == Hook::FORWARD;
        let mut names = self.not_iifname.iter().chain(&self.not_oifname);
        let ports = [&self.sport, &self.dport];
        let bad = !comment(&self.comment)
            || self.iifname.as_deref().is_some_and(|n| !interface(n))
            || self.oifname.as_deref().is_some_and(|n| !interface(n))
            || (!forward
                && (self.oifname.is_some()
                    || !self.not_oifname.is_empty()
                    || self.original.is_some()))
            || self.not_iifname.len() + self.not_oifname.len() > 8
            || names.any(|n| !interface(n))
            || ports
                .iter()
                .any(|p| p.as_deref().is_some_and(|p| port_range(p).is_none()))
            || (self.protocol.is_none() && (self.sport.is_some() || self.dport.is_some()));
        if bad {
            return Err(INVALID);
        }
        let mut family = self.family.map(IpFamily::family);
        for address in [&self.saddr, &self.daddr].into_iter().flatten() {
            let (ip, _) = cidr(address).ok_or(INVALID)?;
            if family.is_some_and(|f| f != Family::of(ip)) {
                return Err(INVALID);
            }
            family = Some(Family::of(ip));
        }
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

/// An interface name, 1 to 15 bytes of `[A-Za-z0-9_.-]`, with an optional trailing `*` that matches a prefix.
fn interface(name: &str) -> bool {
    let stem = name.strip_suffix('*').unwrap_or(name);
    (1..=15).contains(&stem.len())
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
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

/// `ip saddr`/`ip6 saddr` (or daddr) within a CIDR.
fn address(text: &str, side: Side) -> Vec<Expr> {
    let source = side == Side::Source;
    let (ip, bits) = cidr(text).expect("checked");
    let (offset, len, net, mask): (u32, u32, Vec<u8>, Vec<u8>) = match ip {
        IpAddr::V4(v4) => (
            if source { 12 } else { 16 },
            4,
            v4.octets().to_vec(),
            mask32(bits).to_be_bytes().to_vec(),
        ),
        IpAddr::V6(v6) => (
            if source { 8 } else { 24 },
            16,
            v6.octets().to_vec(),
            mask128(bits).to_be_bytes().to_vec(),
        ),
    };
    let mut out = Vec::from(nfproto(Family::of(ip)));
    out.push(Expr::Payload {
        dreg: R,
        base: Base::NETWORK,
        offset,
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

/// `ct status dnat ct original protocol P ct original proto-dst D [ct original saddr S]`.
fn original(o: &Original) -> Vec<Expr> {
    const IPS_DST_NAT: u32 = 1 << 5;
    let mut out = vec![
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
        Expr::Ct {
            dreg: R,
            key: CtKey::PROTOCOL,
            direction: Some(0),
        },
        cmp(CmpOp::EQ, [o.protocol.number()]),
        Expr::Ct {
            dreg: R,
            key: CtKey::PROTO_DST,
            direction: Some(0),
        },
    ];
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
    if let Some(name) = &rule.iifname {
        out.extend(ifname(MetaKey::IIFNAME, name, CmpOp::EQ));
    }
    for name in &rule.not_iifname {
        out.extend(ifname(MetaKey::IIFNAME, name, CmpOp::NEQ));
    }
    if let Some(name) = &rule.oifname {
        out.extend(ifname(MetaKey::OIFNAME, name, CmpOp::EQ));
    }
    for name in &rule.not_oifname {
        out.extend(ifname(MetaKey::OIFNAME, name, CmpOp::NEQ));
    }
    if let Some(original) = &rule.original {
        out.extend(self::original(original));
    }
    if let Some(family) = rule
        .family
        .filter(|_| rule.saddr.is_none() && rule.daddr.is_none())
    {
        out.extend(nfproto(family.family()));
    }
    if let Some(saddr) = &rule.saddr {
        out.extend(address(saddr, Side::Source));
    }
    if let Some(daddr) = &rule.daddr {
        out.extend(address(daddr, Side::Destination));
    }
    if let Some(protocol) = rule.protocol {
        out.extend(l4(protocol.number()));
        if let Some(sport) = &rule.sport {
            out.extend(port(sport, 0));
        }
        if let Some(dport) = &rule.dport {
            out.extend(port(dport, 2));
        }
    }
    out
}

/// The hooks of the table, with their base chain names and priorities: input at `filter`, forward at `filter - 1`,
/// ahead of Docker's chains.
const CHAINS: [(&str, Hook, i32); 2] = [("input", Hook::INPUT, 0), ("forward", Hook::FORWARD, -1)];

/// The floor of one chain, before the rules: loopback (input only), then established and related.
#[must_use]
pub fn floor(chain: &str) -> Vec<(String, Vec<Expr>, Action)> {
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
    out
}

/// The hash of the rules both hooks hold, as hex: the table's identity.
///
/// # Panics
///
/// Never: rules are plain data and always serialise.
#[must_use]
pub fn hash(input: &[Rule], forward: &[Rule]) -> String {
    let bytes = serde_json::to_vec(&(input, forward)).expect("rules serialise");
    hex(&Sha256::digest(bytes))
}

/// The table's comment: the hash of its rules, which the read-back compares instead of decoding expressions.
#[must_use]
pub fn table_comment(hash: &str) -> String {
    format!("sha256={hash}")
}

/// Renders the rules of both hooks as one table, after checking each rule.
///
/// # Errors
///
/// `firewall.input_invalid` for a bad table name, too many rules, or a rule outside its hook's shape.
pub fn render(table: &str, input: &[Rule], forward: &[Rule]) -> Result<Ruleset, Refusal> {
    if !table_name(table) || input.len() > MAX_RULES || forward.len() > MAX_RULES {
        return Err(INVALID);
    }
    for rule in input {
        rule.check(Hook::INPUT)?;
    }
    for rule in forward {
        rule.check(Hook::FORWARD)?;
    }
    let mut out = Ruleset {
        table: table.to_owned(),
        comment: table_comment(&hash(input, forward)),
        ..Ruleset::default()
    };
    for ((chain, hook, priority), rules) in CHAINS.into_iter().zip([input, forward]) {
        out.chains.push(Chain {
            name: chain.to_owned(),
            base: Some((hook, priority, false)),
        });
        let verdict = |action| match action {
            Action::Accept => Verdict::Accept,
            Action::Drop => Verdict::Drop,
        };
        let floor = floor(chain).into_iter();
        let rules = rules
            .iter()
            .map(|r| (r.comment.clone(), matches(r), r.action));
        for (comment, mut exprs, action) in floor.chain(rules) {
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

/// One live rule, read back from its expressions: the shape the Gateway's live view compares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiveRule {
    /// `allow` or `deny`.
    pub action: String,
    /// `tcp`, `udp` or `any`.
    pub protocol: String,
    /// The destination port, `first:last`, or `any`.
    pub port: String,
    /// The destination address or CIDR, or `any`.
    pub destination: String,
    /// The source port, or `any`.
    pub source_port: String,
    /// The source address or CIDR, or `any`.
    pub source: String,
    /// `in` or `fwd`.
    pub direction: String,
    /// The input interface.
    pub in_interface: Option<String>,
    /// The output interface.
    pub out_interface: Option<String>,
    /// `v4`, `v6`, or none for both.
    pub family: Option<String>,
    /// The rule's comment.
    pub comment: String,
}

/// Comments of the rules the agent adds itself, which the live view leaves out.
fn internal(comment: &str) -> bool {
    comment.starts_with("floor:")
}

fn interface_text(data: &[u8]) -> String {
    let end = data.iter().position(|b| *b == 0);
    let name = String::from_utf8_lossy(&data[..end.unwrap_or(data.len())]).into_owned();
    if end.is_none() && data.len() < 16 {
        format!("{name}*")
    } else {
        name
    }
}

fn address_text(network: &[u8], mask: Option<&[u8]>) -> Option<String> {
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
            Expr::Verdict(Verdict::Drop | Verdict::Goto(_)) => rule.action = "deny".into(),
            _ => {}
        }
    }
    (!rule.action.is_empty()).then_some(rule)
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
