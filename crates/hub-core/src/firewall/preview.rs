//! What strict access would open and close on a node (`node:firewall-access:show`): the derived exposures, what each
//! operator rule does to them, and the flows the node saw over WireGuard that nothing would admit any more.
//!
//! It judges as the node's own table does ([`super::admission`]): SSH first, for the `admin` set alone; then the ports the
//! node keeps open whatever its access; then the operator rules in their order; then the exposures and the temporary
//! grants. The grants and the node's own ports are the node's word, from the same audit as the flows. A flow that only
//! they could admit is `uncertain` when the node did not say.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use ipnet::IpNet;
use orbit_proto::firewall::audit::{Audit, Flow, FlowPath, Protocol, Status};
use orbit_proto::firewall::exposure::{Destination, Source, Zone};
use serde::Serialize;
use serde_json::{Value, json};

use super::admission::{matches, on_port};
use super::exposures::{Declared, Derived};
use super::ordered;
use crate::db::firewall::{Rule, status};

/// What a preview needs beside the records it is about.
#[derive(Debug, Clone)]
pub struct Context<'a> {
    /// The ports `sshd` listens on, open to the `admin` set over WireGuard alone.
    pub ssh: BTreeSet<u16>,
    /// The WireGuard ports the node may listen on. Only a hub, or a node that switches to be one, admits them.
    pub wireguard_ports: BTreeSet<u16>,
    /// The fleet's WireGuard network, a CIDR. Its addresses come in on WireGuard only.
    pub network: String,
    /// The node at each WireGuard address.
    pub names: BTreeMap<IpAddr, String>,
    /// What the node said of itself, or the code of why it could not be read.
    pub audit: Result<&'a Audit, &'a str>,
}

/// What an operator rule does to an exposure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// It admits others to the port too.
    Widens,
    /// It keeps some or all of its consumers out.
    Blocks,
}

/// The preview of a node without what identifies it. `rules` are all rules on record.
#[must_use]
pub fn of(derived: &Derived, rules: Vec<Rule>, context: &Context<'_>) -> Value {
    // The node orders the rules it holds. One it does not hold must not move them.
    let (held, others): (Vec<Rule>, Vec<Rule>) =
        rules.into_iter().partition(|rule| rule.held == Some(true));
    let (held, others) = (ordered(held), ordered(others));
    let held: Vec<&Rule> = held.iter().collect();
    let exposures: Vec<Value> = derived.exposures.iter().map(exposure).collect();
    let network = &context.network;
    json!({
        "admin": nodes(&derived.admin),
        "exposures": exposures,
        "rules": held
            .iter()
            .map(|rule| operator_rule(rule, &held, derived, network))
            .collect::<Vec<_>>(),
        "unfinished_rules": held
            .iter()
            .copied()
            .filter(|rule| rule.status != status::ACTIVE)
            .chain(&others)
            .map(|rule| json!({
                "id": rule.id, "action": rule.action, "port": rule.port, "protocol": rule.protocol,
                "source": rule.source, "status": rule.status, "error_code": rule.error_code,
                "on_node": rule.held,
            }))
            .collect::<Vec<_>>(),
        "closed_flows": closed(derived, &held, context),
    })
}

fn nodes(consumers: &BTreeMap<String, IpAddr>) -> Vec<Value> {
    consumers
        .iter()
        .map(|(node, address)| json!({"node": node, "address": address}))
        .collect()
}

fn exposure(declared: &Declared) -> Value {
    let e = &declared.exposure;
    let destination = match e.destination {
        Destination::Any => None,
        Destination::Address(address) => Some(address),
    };
    json!({
        "name": e.name,
        "zone": e.zone,
        "port": e.port,
        "protocol": e.protocol,
        "path": e.path,
        "destination": destination,
        // Null is everyone in the zone.
        "consumers": declared.consumers.as_ref().map(nodes),
        "reasons": declared.reasons,
        "unfinished": declared.unfinished(),
    })
}

fn operator_rule(rule: &Rule, held: &[&Rule], derived: &Derived, network: &str) -> Value {
    let effects: Vec<Value> = derived
        .exposures
        .iter()
        .filter_map(|declared| {
            let effect = effect(rule, held, declared, &derived.exposures, network)?;
            Some(json!({"exposure": declared.exposure.name, "effect": effect}))
        })
        .collect();
    json!({
        "id": rule.id, "action": rule.action, "port": rule.port, "protocol": rule.protocol,
        "source": rule.source, "label": rule.label, "effects": effects,
    })
}

/// What `rule`, at its place among the rules the node `held`, does to an exposure; none when it leaves it as it is.
/// `every` has all exposures of the node: a rule adds nothing to what they admit already.
fn effect(
    rule: &Rule,
    held: &[&Rule],
    declared: &Declared,
    every: &[Declared],
    network: &str,
) -> Option<Effect> {
    let of = &declared.exposure;
    let port = of.port.get();
    if !on_port(rule, port, of.protocol) {
        return None;
    }
    let source = networks(&rule.source);
    let network = networks(network);
    // Whom the earlier rules decide for already, each for a part of it or for more.
    let mut decided: Vec<IpNet> = held
        .iter()
        .take_while(|other| other.id != rule.id)
        .filter(|other| on_port(**other, port, of.protocol))
        .flat_map(|other| networks(&other.source))
        .collect();
    if rule.action == "deny" {
        let reached = match &declared.consumers {
            Some(consumers) => meet(&source, &addresses(consumers)),
            // Only the fleet's own addresses come in on WireGuard.
            None if of.zone == Zone::Wireguard => meet(&source, &network),
            None => source,
        };
        return anyone_left(&reached, &decided).then_some(Effect::Blocks);
    }
    if declared.consumers.is_none() && of.zone == Zone::Wan {
        return None;
    }
    let mut reached = source;
    let same = every.iter().filter(|other| {
        let e = &other.exposure;
        (e.port, e.protocol, e.path) == (of.port, of.protocol, of.path)
    });
    for other in same {
        match (&other.consumers, other.exposure.zone) {
            (Some(consumers), _) => decided.extend(addresses(consumers)),
            (None, Zone::Wireguard) => decided.extend(&network),
            // Public addresses come in from the WAN alone. A private one can be on the LAN or on any other network.
            (None, Zone::Wan) => reached = meet(&reached, &private()),
            (None, Zone::Incus | Zone::ClusterLan) => {}
        }
    }
    anyone_left(&reached, &decided).then_some(Effect::Widens)
}

/// The networks of a rule's source: `any` is everyone of both families.
fn networks(source: &str) -> Vec<IpNet> {
    let everyone = ["0.0.0.0/0", "::/0"];
    let texts = if source == "any" {
        &everyone[..]
    } else {
        &[source][..]
    };
    let read = |text: &&str| {
        let net = text.parse::<IpNet>().ok();
        net.or_else(|| Some(text.parse::<IpAddr>().ok()?.into()))
    };
    texts.iter().filter_map(read).map(|n| n.trunc()).collect()
}

fn addresses(consumers: &BTreeMap<String, IpAddr>) -> Vec<IpNet> {
    consumers.values().copied().map(IpNet::from).collect()
}

/// The networks that are not on the public internet.
fn private() -> Vec<IpNet> {
    [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "100.64.0.0/10",
        "169.254.0.0/16",
        "fc00::/7",
        "fe80::/10",
    ]
    .into_iter()
    .flat_map(networks)
    .collect()
}

/// What is in both. Of two networks that share an address, one holds the other.
fn meet(a: &[IpNet], b: &[IpNet]) -> Vec<IpNet> {
    let inner = |a: &IpNet, b: &IpNet| {
        if a.contains(b) {
            Some(*b)
        } else {
            b.contains(a).then_some(*a)
        }
    };
    a.iter()
        .flat_map(|a| b.iter().filter_map(|b| inner(a, b)))
        .collect()
}

/// Whether `source` has an address that is in none of `taken`, also when only several of them together hold all of it.
fn anyone_left(source: &[IpNet], taken: &[IpNet]) -> bool {
    source.iter().any(|net| {
        if taken.iter().any(|other| other.contains(net)) {
            return false;
        }
        let inside: Vec<IpNet> = taken.iter().copied().filter(|t| net.contains(t)).collect();
        // One of them is longer than `net`, so it has halves.
        let halves = || net.subnets(net.prefix_len() + 1).into_iter().flatten();
        inside.is_empty() || halves().any(|half| anyone_left(&[half], &inside))
    })
}

/// How strict access treats a flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Stays,
    Closes,
    /// Only something the node did not tell could admit it.
    Uncertain,
}

/// The flows that a strict table would no longer admit. An audit that was not read says why, and has no list.
fn closed(derived: &Derived, held: &[&Rule], context: &Context<'_>) -> Value {
    let unknown = |code: &str| {
        json!({
            "status": "unknown", "error_code": code, "items": null, "complete": false,
            "observed_since": null,
        })
    };
    let audit = match context.audit {
        Ok(audit) => audit,
        Err(code) => return unknown(code),
    };
    let flows = &audit.flows;
    let section = &flows.section;
    let (Status::Ok, Some(items)) = (section.status, &section.items) else {
        return unknown(
            section
                .error_code
                .as_deref()
                .unwrap_or("firewall_audit.read_failed"),
        );
    };
    let items: Vec<Value> = items
        .iter()
        .filter_map(|flow| {
            let fate = fate(derived, held, context, audit, flow);
            if fate == Fate::Stays {
                return None;
            }
            let mut item = json!(flow);
            item["source_node"] = json!(context.names.get(&IpAddr::V4(flow.source)));
            item["uncertain"] = json!(fate == Fate::Uncertain);
            Some(item)
        })
        .collect();
    json!({
        "status": "ok",
        "error_code": null,
        "items": items,
        // Callers can be missing when the reply was cut or the node had no room for another one.
        "complete": !section.truncated && !flows.full,
        "observed_since": flows.observed_since,
    })
}

/// What strict access does to `flow`. One that an operator's deny already drops is none of its doing.
fn fate(
    derived: &Derived,
    held: &[&Rule],
    context: &Context<'_>,
    audit: &Audit,
    flow: &Flow,
) -> Fate {
    let source = IpAddr::V4(flow.source);
    let (port, protocol) = (flow.port, flow.protocol);
    let host = flow.path == FlowPath::Host;
    if host && protocol == Protocol::Tcp && context.ssh.contains(&port) {
        let admin = derived.admin.values().any(|admin| *admin == source);
        return if admin { Fate::Stays } else { Fate::Closes };
    }
    let admitted = audit.wireguard_ports.as_deref();
    let udp = host && protocol == Protocol::Udp;
    if udp && admitted.is_some_and(|ports| ports.contains(&port)) {
        return Fate::Stays;
    }
    let ruled = held
        .iter()
        .any(|rule| matches(*rule, port, protocol, &source.to_string()));
    if ruled || derived.exposures.iter().any(|e| admits(e, flow)) {
        return Fate::Stays;
    }
    let untold = if udp {
        admitted.is_none() && context.wireguard_ports.contains(&port)
    } else {
        // A grant opens TCP on the node itself. A container's port has none.
        host && match granted(audit, flow) {
            Some(true) => return Fate::Stays,
            told => told.is_none(),
        }
    };
    if untold {
        Fate::Uncertain
    } else {
        Fate::Closes
    }
}

/// Whether a temporary grant that the kernel holds open now is for `flow`. None when the node did not say, or not all.
fn granted(audit: &Audit, flow: &Flow) -> Option<bool> {
    let section = audit.grants.as_ref()?;
    if section.status == Status::Absent {
        return Some(false);
    }
    let found = section.items.as_ref()?.iter().any(|grant| {
        grant.interface == flow.interface
            && (grant.source, grant.destination) == (flow.source, flow.destination)
            && grant.port == flow.port
    });
    (found || !section.truncated).then_some(found)
}

fn admits(declared: &Declared, flow: &Flow) -> bool {
    let e = &declared.exposure;
    let source = IpAddr::V4(flow.source);
    e.zone == Zone::Wireguard
        && e.port.get() == flow.port
        && e.protocol == flow.protocol
        && e.path == flow.path
        && match e.destination {
            Destination::Any => true,
            Destination::Address(address) => address == flow.destination,
        }
        && match (&e.source, &declared.consumers) {
            (Source::Any, _) => true,
            (Source::Set(_), consumers) => consumers
                .iter()
                .flat_map(BTreeMap::values)
                .any(|consumer| *consumer == source),
        }
}

#[cfg(test)]
#[path = "preview_tests.rs"]
mod tests;
