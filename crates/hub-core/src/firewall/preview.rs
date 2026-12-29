//! What strict access would open and close on a node (`node:firewall-access:show`): the derived exposures, what each
//! operator rule does to them, and the flows the node saw over WireGuard that nothing would admit any more.
//!
//! It judges as the node's own table does ([`super::admission`]): SSH first, for the `admin` set alone; then the ports the
//! node keeps open whatever its access; then the operator rules in their order; then the exposures and the temporary
//! grants. The grants and the node's own ports are the node's word, from the same audit as the flows. A flow that only
//! they could admit is `uncertain` when the node did not say.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use orbit_proto::BUS_ROLE;
use orbit_proto::firewall::BUS_PORT;
use orbit_proto::firewall::audit::{Audit, Flow, FlowPath, Protocol, Status};
use orbit_proto::firewall::exposure::{Destination, Exposure, Source, Zone};
use serde::Serialize;
use serde_json::{Value, json};

use super::admission::{matches, on_port, within};
use super::exposures::{Declared, Derived};
use super::ordered;
use crate::db::Node;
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

/// The preview of `node` without what identifies it. `rules` are all rules on record.
#[must_use]
pub fn of(node: &Node, derived: &Derived, rules: Vec<Rule>, context: &Context<'_>) -> Value {
    let rules = ordered(rules);
    let held: Vec<&Rule> = rules
        .iter()
        .filter(|rule| rule.held == Some(true))
        .collect();
    let exposures: Vec<Value> = derived.exposures.iter().map(exposure).collect();
    let network = &context.network;
    json!({
        "admin": nodes(&derived.admin),
        "exposures": exposures,
        "rules": held
            .iter()
            .map(|rule| operator_rule(rule, &held, derived, network))
            .collect::<Vec<_>>(),
        "unfinished_rules": rules
            .iter()
            .filter(|rule| rule.status != status::ACTIVE || rule.held != Some(true))
            .map(|rule| json!({
                "id": rule.id, "action": rule.action, "port": rule.port, "protocol": rule.protocol,
                "source": rule.source, "status": rule.status, "error_code": rule.error_code,
                "on_node": rule.held,
            }))
            .collect::<Vec<_>>(),
        "closed_flows": closed(node, derived, &held, context),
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
/// `every` has all exposures of the node: a rule adds nothing to what another one of them admits already.
fn effect(
    rule: &Rule,
    held: &[&Rule],
    declared: &Declared,
    every: &[Declared],
    network: &str,
) -> Option<Effect> {
    let Exposure { port, protocol, .. } = declared.exposure;
    let port = port.get();
    if !on_port(rule, port, protocol) {
        return None;
    }
    let source = rule.source.as_str();
    let before = || held.iter().take_while(|other| other.id != rule.id);
    // Whether an earlier rule already decides for everyone from `source`.
    let decided = |source: &str| before().any(|earlier| matches(*earlier, port, protocol, source));
    if rule.action == "deny" {
        let reached = match &declared.consumers {
            Some(consumers) => consumers
                .values()
                .map(IpAddr::to_string)
                .any(|consumer| within(&consumer, source) && !decided(&consumer)),
            None => {
                // Only the fleet's own addresses come in on WireGuard.
                let elsewhere = declared.exposure.zone == Zone::Wireguard
                    && !within(source, network)
                    && !within(network, source);
                !elsewhere && !decided(source)
            }
        };
        return reached.then_some(Effect::Blocks);
    }
    let everywhere = declared.consumers.is_none() && declared.exposure.zone == Zone::Wan;
    let widens = !everywhere && !decided(source) && !covered(source, declared, every, network);
    widens.then_some(Effect::Widens)
}

/// Whether the exposures of the port of `declared` let in everyone from `source` already, on whichever interface that
/// comes in. A rule for it then opens nothing new.
fn covered(source: &str, declared: &Declared, every: &[Declared], network: &str) -> bool {
    let of = &declared.exposure;
    let mut same = every.iter().filter(|other| {
        let e = &other.exposure;
        (e.port, e.protocol, e.path) == (of.port, of.protocol, of.path)
    });
    // An address tells the interface only when it is of the fleet's network or a public one. A private one can be on the
    // LAN or on any other network of the node.
    same.any(|other| match (&other.consumers, other.exposure.zone) {
        (Some(consumers), _) => consumers.values().any(|ip| ip.to_string() == source),
        (None, Zone::Wireguard) => within(source, network),
        (None, Zone::Wan) => is_public(source),
        (None, Zone::Incus | Zone::ClusterLan) => false,
    })
}

/// Whether `source` is an address or a CIDR of the public internet.
fn is_public(source: &str) -> bool {
    const ELSEWHERE: [&str; 10] = [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "100.64.0.0/10",
        "169.254.0.0/16",
        "127.0.0.0/8",
        "fc00::/7",
        "fe80::/10",
        "::1",
        "224.0.0.0/3",
    ];
    source != "any"
        && !ELSEWHERE
            .iter()
            .any(|network| within(source, network) || within(network, source))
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
fn closed(node: &Node, derived: &Derived, held: &[&Rule], context: &Context<'_>) -> Value {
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
            let fate = fate(node, derived, held, context, audit, flow);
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
    node: &Node,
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
    let bus = node.roles.iter().any(|held| held.role == BUS_ROLE) && port == BUS_PORT.get();
    let admitted = audit.wireguard_ports.as_deref();
    let udp = host && protocol == Protocol::Udp;
    if udp && (bus || admitted.is_some_and(|ports| ports.contains(&port))) {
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
