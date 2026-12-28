//! Orbit's operator rules: one allow or deny by port, protocol and source, its checks, its order on the node, and the
//! table rules it renders as.
//!
//! A rule's identity on a node is its port, protocol and source (ADR 0245). The Hub sends sources in canonical form;
//! the agent refuses any other form rather than guess. The order is `FirewallRuleOrder`: by id, each rule placed above
//! the first earlier rule that overlaps it and is broader, so one address sits above a CIDR above anywhere, allow or
//! deny alike.
//!
//! Ported from the PHP Hub's `FirewallPort`, `FirewallSource` and `FirewallRuleOrder`, and the old Rust Hub's
//! `firewall_policy.rs` (`order`, `contains`, `overlap`, `operator_input`, `operator_forward`).

use std::net::IpAddr;

pub use orbit_proto::firewall::{FirewallRule, Identity, Transport, Verdict};

use crate::policy::{self, Action, Original, Protocol, Rule};

/// Docker's bridges. A container's own traffic to a published port (hairpin) is not judged by an operator rule.
pub const DOCKER_BRIDGES: [&str; 2] = ["docker0", "br-*"];

/// The most operator rules one node holds: each renders as up to two rules per hook.
pub const MAX_RULES: usize = policy::MAX_RULES / 2;

fn action(verdict: Verdict) -> Action {
    match verdict {
        Verdict::Allow => Action::Accept,
        Verdict::Deny => Action::Drop,
    }
}

/// The protocols the rule renders as.
pub(crate) fn protocols(transport: Transport) -> &'static [Protocol] {
    match transport {
        Transport::Tcp => &[Protocol::Tcp],
        Transport::Udp => &[Protocol::Udp],
        Transport::Any => &[Protocol::Tcp, Protocol::Udp],
    }
}

/// Checks one rule's fields.
///
/// # Errors
///
/// `firewall.input_invalid` for an id of 0, `firewall.port_invalid`, `firewall.source_invalid`.
pub fn check(rule: &FirewallRule) -> Result<(), &'static str> {
    if rule.id == 0 {
        return Err("firewall.input_invalid");
    }
    if policy::port_range(&rule.port).is_none() {
        return Err("firewall.port_invalid");
    }
    if !canonical_source(&rule.source) {
        return Err("firewall.source_invalid");
    }
    Ok(())
}

/// `any`, or an address or CIDR exactly as `FirewallSource::normalize` writes it: the address in its canonical text,
/// the network address of a CIDR, and no `/32` or `/128` on a host.
#[must_use]
pub fn canonical_source(source: &str) -> bool {
    if source == "any" {
        return true;
    }
    let Some((ip, bits)) = policy::cidr(source) else {
        return false;
    };
    let host = if ip.is_ipv6() { 128 } else { 32 };
    let written = if bits == host {
        ip.to_string()
    } else {
        format!("{ip}/{bits}")
    };
    written == source
}

/// Checks that `rules` can stand together on one node: each one's fields ([`check`]), and one rule per identity and id.
///
/// # Errors
///
/// - `firewall.rule_id_taken`: two rules have one id.
/// - `firewall.rule_conflict`: two rules have one identity.
/// - `firewall.rule_overlap`: a rule for both protocols beside a `tcp` or `udp` rule on the same port and source.
/// - `firewall.rule_limit`: more than [`MAX_RULES`] rules.
pub fn admit(rules: &[FirewallRule]) -> Result<(), &'static str> {
    if rules.len() > MAX_RULES {
        return Err("firewall.rule_limit");
    }
    for (at, rule) in rules.iter().enumerate() {
        check(rule)?;
        for other in &rules[..at] {
            if other.id == rule.id {
                return Err("firewall.rule_id_taken");
            }
            if other.identity() == rule.identity() {
                return Err("firewall.rule_conflict");
            }
            if other.port == rule.port
                && other.source == rule.source
                && (other.protocol == Transport::Any) != (rule.protocol == Transport::Any)
            {
                return Err("firewall.rule_overlap");
            }
        }
    }
    Ok(())
}

fn bounds(port: &str) -> (u32, u32) {
    let mut parts = port.split(':').map(|p| p.parse::<u32>().unwrap_or(0));
    let start = parts.next().unwrap_or(0);
    (start, parts.next().unwrap_or(start))
}

/// Whether two rules can match the same packet by protocol and port.
pub(crate) fn overlap(a: &FirewallRule, b: &FirewallRule) -> bool {
    if a.protocol != Transport::Any && b.protocol != Transport::Any && a.protocol != b.protocol {
        return false;
    }
    let (a0, a1) = bounds(&a.port);
    let (b0, b1) = bounds(&b.port);
    a0 <= b1 && b0 <= a1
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
#[must_use]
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

/// `FirewallRuleOrder::sort`: by id, each placed above the first earlier rule that overlaps it and is broader.
#[must_use]
pub fn order(rules: &[FirewallRule]) -> Vec<FirewallRule> {
    let mut created = rules.to_vec();
    created.sort_by_key(|r| r.id);
    let mut placed: Vec<FirewallRule> = Vec::new();
    for rule in created {
        let at = placed
            .iter()
            .position(|other| overlap(&rule, other) && contains(&other.source, &rule.source))
            .unwrap_or(placed.len());
        placed.insert(at, rule);
    }
    placed
}

fn saddr(rule: &FirewallRule) -> Option<String> {
    (rule.source != "any").then(|| rule.source.clone())
}

/// An operator rule on the input hook: one table rule per protocol.
fn input(rule: &FirewallRule) -> Vec<Rule> {
    protocols(rule.protocol)
        .iter()
        .map(|protocol| Rule {
            saddr: saddr(rule),
            protocol: Some(*protocol),
            dport: Some(rule.port.clone()),
            ..Rule::new(rule.comment(), action(rule.action))
        })
        .collect()
}

/// An operator rule on the forward hook: a container's published port, matched by the connection's pre-DNAT tuple,
/// except connections that come from Docker's own bridges.
fn forward(rule: &FirewallRule) -> Vec<Rule> {
    protocols(rule.protocol)
        .iter()
        .map(|protocol| Rule {
            not_iifname: DOCKER_BRIDGES.map(str::to_owned).to_vec(),
            original: Some(Original {
                protocol: *protocol,
                dport: rule.port.clone(),
                saddr: saddr(rule),
            }),
            ..Rule::new(rule.comment(), action(rule.action))
        })
        .collect()
}

/// The input and forward rules of the node's operator rules, in Orbit's order.
#[must_use]
pub fn table_rules(rules: &[FirewallRule]) -> (Vec<Rule>, Vec<Rule>) {
    let ordered = order(rules);
    (
        ordered.iter().flat_map(input).collect(),
        ordered.iter().flat_map(forward).collect(),
    )
}

#[cfg(test)]
#[path = "rules_tests.rs"]
mod tests;
