//! What strict access would open and close on a node (`node:firewall-access:show`): the derived exposures, what each
//! operator rule does to them, and the flows the node saw over WireGuard that nothing would admit any more.
//!
//! It judges as the node's own table does (`orbit_firewall::policy`): SSH first, for the `admin` set alone; then the
//! ports the node keeps open whatever its access; then the operator rules in their order; then the exposures.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use orbit_proto::BUS_ROLE;
use orbit_proto::firewall::audit::{Flow, FlowPath, Flows, Protocol, Status};
use orbit_proto::firewall::exposure::{Destination, Exposure, Source, Zone};
use orbit_proto::firewall::{BULK_PEER_PORT, BUS_PORT};
use serde::Serialize;
use serde_json::{Value, json};

use super::exposures::{Declared, Derived};
use super::{contains, ordered, overlap};
use crate::db::Node;
use crate::db::firewall::{Rule, status};

/// The ports that no exposure and no rule decides about.
#[derive(Debug, Clone, Default)]
pub struct Floor {
    /// SSH, for the `admin` set over WireGuard alone.
    pub ssh: BTreeSet<u16>,
    /// The node's WireGuard listeners.
    pub wireguard: BTreeSet<u16>,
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

/// The preview of `node` without what identifies it. `rules` are all rules on record, and `flows` those the node's audit
/// reported, or the code of why it could not be read.
#[must_use]
pub fn of(
    node: &Node,
    derived: &Derived,
    rules: Vec<Rule>,
    floor: &Floor,
    flows: Result<&Flows, &str>,
    names: &BTreeMap<IpAddr, String>,
) -> Value {
    let rules = ordered(rules);
    let held: Vec<&Rule> = rules
        .iter()
        .filter(|rule| rule.held == Some(true))
        .collect();
    let exposures: Vec<Value> = derived.exposures.iter().map(exposure).collect();
    json!({
        "admin": nodes(&derived.admin),
        "exposures": exposures,
        "rules": held.iter().map(|rule| operator_rule(rule, &held, derived)).collect::<Vec<_>>(),
        "unfinished_rules": rules
            .iter()
            .filter(|rule| rule.status != status::ACTIVE || rule.held != Some(true))
            .map(|rule| json!({
                "id": rule.id, "action": rule.action, "port": rule.port, "protocol": rule.protocol,
                "source": rule.source, "status": rule.status, "error_code": rule.error_code,
                "on_node": rule.held,
            }))
            .collect::<Vec<_>>(),
        "closed_flows": closed(node, derived, &held, floor, flows, names),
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

fn operator_rule(rule: &Rule, held: &[&Rule], derived: &Derived) -> Value {
    let effects: Vec<Value> = derived
        .exposures
        .iter()
        .filter_map(|declared| {
            let effect = effect(rule, held, declared)?;
            Some(json!({"exposure": declared.exposure.name, "effect": effect}))
        })
        .collect();
    json!({
        "id": rule.id, "action": rule.action, "port": rule.port, "protocol": rule.protocol,
        "source": rule.source, "label": rule.label, "effects": effects,
    })
}

fn name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Tcp => "tcp",
        Protocol::Udp => "udp",
    }
}

fn matches_port(rule: &Rule, port: u16, protocol: Protocol) -> bool {
    overlap(
        &rule.protocol,
        &rule.port,
        name(protocol),
        &port.to_string(),
    )
}

/// Whether `rule` matches a packet from `source`.
fn matches(rule: &Rule, port: u16, protocol: Protocol, source: &str) -> bool {
    matches_port(rule, port, protocol) && (rule.source == source || contains(&rule.source, source))
}

/// What `rule`, at its place among the rules the node `held`, does to an exposure; none when it leaves it as it is.
fn effect(rule: &Rule, held: &[&Rule], declared: &Declared) -> Option<Effect> {
    let Exposure { port, protocol, .. } = declared.exposure;
    let port = port.get();
    if !matches_port(rule, port, protocol) {
        return None;
    }
    let before = || held.iter().take_while(|other| other.id != rule.id);
    // Whether an earlier rule already decides for everyone this one would match among `source`.
    let decided = |source: &str| before().any(|earlier| matches(earlier, port, protocol, source));
    let reached = match &declared.consumers {
        Some(consumers) => consumers
            .values()
            .map(IpAddr::to_string)
            .any(|source| matches(rule, port, protocol, &source) && !decided(&source)),
        None => !decided(&rule.source),
    };
    if rule.action == "deny" {
        return reached.then_some(Effect::Blocks);
    }
    // The consumers of a set are single addresses: a rule for one of them alone lets nobody else in.
    let others = match &declared.consumers {
        Some(consumers) => !consumers
            .values()
            .any(|address| address.to_string() == rule.source),
        // Everyone in the zone comes in already. Only a rule for everyone reaches the other zones.
        None => rule.source == "any" && declared.exposure.zone != Zone::Wan,
    };
    (others && !decided(&rule.source)).then_some(Effect::Widens)
}

/// The flows that a strict table would no longer admit. An audit that was not read says why, and has no list.
fn closed(
    node: &Node,
    derived: &Derived,
    held: &[&Rule],
    floor: &Floor,
    flows: Result<&Flows, &str>,
    names: &BTreeMap<IpAddr, String>,
) -> Value {
    let unknown = |code: &str| {
        json!({
            "status": "unknown", "error_code": code, "items": null, "complete": false,
            "observed_since": null,
        })
    };
    let flows = match flows {
        Ok(flows) => flows,
        Err(code) => return unknown(code),
    };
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
        .filter(|flow| closes(node, derived, held, floor, flow))
        .map(|flow| {
            let mut item = json!(flow);
            item["source_node"] = json!(names.get(&IpAddr::V4(flow.source)));
            item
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

/// Whether strict access takes `flow` away. One that an operator's deny already drops is none of its doing.
fn closes(node: &Node, derived: &Derived, held: &[&Rule], floor: &Floor, flow: &Flow) -> bool {
    let source = IpAddr::V4(flow.source);
    let (port, protocol) = (flow.port, flow.protocol);
    if flow.path == FlowPath::Host {
        if protocol == Protocol::Tcp && floor.ssh.contains(&port) {
            return !derived.admin.values().any(|admin| *admin == source);
        }
        let bus = node.roles.iter().any(|held| held.role == BUS_ROLE) && port == BUS_PORT.get();
        // A transfer opens this port to its peer for as long as it runs, whatever the node's access.
        let transfer = protocol == Protocol::Tcp && port == BULK_PEER_PORT.get();
        if transfer || (protocol == Protocol::Udp && (bus || floor.wireguard.contains(&port))) {
            return false;
        }
    }
    let ruled = held
        .iter()
        .any(|rule| matches(rule, port, protocol, &source.to_string()));
    !ruled
        && !derived
            .exposures
            .iter()
            .any(|declared| admits(declared, flow))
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
