//! What a strict table does with one connection, judged from the Hub's side as the node judges it
//! (`orbit_firewall::policy`): SSH first, for the `admin` set alone; then the operator rules in their order; then the
//! exposures. The rules know no zone, the exposures do.
//!
//! What a legacy table opens by itself comes after the operator rules too ([`legacy_admits`]).

use std::collections::BTreeSet;
use std::net::IpAddr;

use orbit_proto::firewall::exposure::{ADMIN_SET, Destination, Path, Protocol, Source, Zone};
use orbit_proto::firewall::{FirewallRule, Snapshot, Transport, Verdict};

use super::exposures::Opening;
use super::{contains, ordered, overlap};
use crate::db::firewall::Rule;

/// An operator rule, as the Hub records it or as a snapshot carries it.
pub trait Filter {
    fn id(&self) -> i64;
    fn allows(&self) -> bool;
    /// One port or a range `first:last`.
    fn port(&self) -> &str;
    /// `tcp`, `udp` or `any`.
    fn protocol(&self) -> &str;
    /// `any`, an address or a CIDR.
    fn source(&self) -> &str;
}

impl Filter for Rule {
    fn id(&self) -> i64 {
        self.id
    }
    fn allows(&self) -> bool {
        self.action == "allow"
    }
    fn port(&self) -> &str {
        &self.port
    }
    fn protocol(&self) -> &str {
        &self.protocol
    }
    fn source(&self) -> &str {
        &self.source
    }
}

impl Filter for FirewallRule {
    fn id(&self) -> i64 {
        i64::try_from(self.id).unwrap_or(i64::MAX)
    }
    fn allows(&self) -> bool {
        self.action == Verdict::Allow
    }
    fn port(&self) -> &str {
        &self.port
    }
    fn protocol(&self) -> &str {
        match self.protocol {
            Transport::Tcp => "tcp",
            Transport::Udp => "udp",
            Transport::Any => "any",
        }
    }
    fn source(&self) -> &str {
        &self.source
    }
}

/// The table a strict node holds.
#[derive(Debug, Clone)]
pub(super) struct Table {
    pub snapshot: Snapshot,
    /// The ports the node keeps for SSH, as it says itself: they are no part of the snapshot. None when its agent does not say.
    pub ssh_ports: Option<BTreeSet<u16>>,
}

/// The internet and the Instance bridge speak IPv4 at least, so a rule for all of it is one for everyone.
const EVERYONE: &str = "0.0.0.0/0";
const EVERYONE_IPV6: &str = "::/0";

/// The name of `protocol` in a rule.
pub(super) const fn named(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Tcp => "tcp",
        Protocol::Udp => "udp",
    }
}

/// Whether `rule` matches everything that comes from `source` to `port`.
pub(super) fn matches(rule: &impl Filter, port: &str, protocol: &str, source: &str) -> bool {
    let covers = rule.source() == source || contains(rule.source(), source);
    covers && overlap(rule.protocol(), rule.port(), protocol, port)
}

/// What the first of the `ordered` rules that matches everything from `source` says about it; none when no rule does.
fn ruled(rules: &[FirewallRule], port: &str, protocol: &str, source: &str) -> Option<bool> {
    let mut matching = rules
        .iter()
        .filter(|rule| matches(*rule, port, protocol, source));
    matching.next().map(Filter::allows)
}

/// Whether the `ordered` rules let a connection to the port of `opening` in from `source`, or from everyone, rather than say nothing
/// about it. A deny for some of everyone is the operator's choice; only one for all of them closes the port.
///
/// # Errors
///
/// The deny, for the caller's error text.
fn let_in(
    rules: &[FirewallRule],
    opening: &Opening,
    source: Option<IpAddr>,
) -> Result<bool, String> {
    let (number, protocol) = (opening.port.to_string(), named(opening.protocol));
    let from = source.map_or(EVERYONE.to_owned(), |ip| ip.to_string());
    match ruled(rules, &number, protocol, &from) {
        Some(false) => {
            let who = source.map_or("everyone", |_| &from);
            Err(format!(
                "an operator rule denies {number}/{protocol} to {who}"
            ))
        }
        said => Ok(said.is_some()),
    }
}

/// Whether the `ordered` rules let everyone of `family` in to the port of `opening`, rather than some or nobody by name.
///
/// # Errors
///
/// The first deny for some or all of them, for the caller's error text.
fn let_all_in(rules: &[FirewallRule], opening: &Opening, family: &str) -> Result<bool, String> {
    let (number, protocol) = (opening.port.to_string(), named(opening.protocol));
    let covers = |rule: &FirewallRule| rule.source == family || contains(&rule.source, family);
    // The first rule that denies it to some, or admits all. An allow for some leaves the others to the next one.
    let mut matching = rules.iter().filter(|rule| {
        let concerns = covers(rule) || contains(family, &rule.source);
        concerns
            && overlap(rule.protocol(), rule.port(), protocol, &number)
            && (!rule.allows() || covers(rule))
    });
    match matching.next() {
        Some(rule) if !rule.allows() => {
            let source = &rule.source;
            Err(format!(
                "an operator rule denies {number}/{protocol} to {source}, which the proxy can come from"
            ))
        }
        rule => Ok(rule.is_some()),
    }
}

/// The families that a connection through `opening` can be of.
fn families(opening: &Opening) -> &'static [&'static str] {
    match opening.at {
        Some(IpAddr::V4(_)) => &[EVERYONE],
        Some(IpAddr::V6(_)) => &[EVERYONE_IPV6],
        None => &[EVERYONE, EVERYONE_IPV6],
    }
}

/// Whether the table of a legacy node with these operator `rules` lets a connection through `opening`: from each of `sources`, or with
/// none from everyone in its zone. What the rules say nothing about, `opens` answers: whether the table opens it to that source, or to
/// everyone, by itself. `any_source` is for one caller whose address nobody knows, as in [`admits_any_source`]. No rule covers a port
/// that such a node opens before its rules, as that of SSH.
///
/// # Errors
///
/// What stops it, for the caller's error text.
pub(super) fn legacy_admits(
    rules: &[FirewallRule],
    opening: &Opening,
    sources: &[IpAddr],
    any_source: bool,
    opens: impl Fn(Option<IpAddr>) -> bool,
) -> Result<(), String> {
    let rules = ordered(rules.to_vec());
    let closed = |who: &str| {
        let (protocol, zone) = (named(opening.protocol), opening.zone.as_str());
        let port = opening.port;
        Err(format!(
            "nothing opens {port}/{protocol} on {zone} to {who}; an operator's allow can"
        ))
    };
    if any_source {
        for family in families(opening) {
            if !let_all_in(&rules, opening, family)? && !opens(None) {
                return closed(&format!("all of {family}"));
            }
        }
        return Ok(());
    }
    let everyone = sources.is_empty().then_some(None);
    for source in sources.iter().copied().map(Some).chain(everyone) {
        if !let_in(&rules, opening, source)? && !opens(source) {
            return closed(&source.map_or("everyone".to_owned(), |ip| ip.to_string()));
        }
    }
    Ok(())
}

/// Whether an exposure of `snapshot` lets a connection from `source`, or from everyone, through `opening` at the address `at`.
fn exposed(
    snapshot: &Snapshot,
    opening: &Opening,
    source: Option<IpAddr>,
    at: Option<IpAddr>,
) -> bool {
    snapshot.exposures.iter().any(|exposure| {
        let to = match exposure.destination {
            Destination::Any => true,
            Destination::Address(own) => at == Some(IpAddr::V4(own)),
        };
        let from = match &exposure.source {
            Source::Any => true,
            Source::Set(set) => source.is_some_and(|ip| {
                let members = snapshot.source_sets.get(set);
                members.is_some_and(|members| members.contains(&ip))
            }),
        };
        exposure.zone == opening.zone
            && exposure.port.get() == opening.port
            && exposure.protocol == opening.protocol
            && exposure.path == opening.path
            && to
            && from
    })
}

/// Whether the node keeps the port of `opening` for SSH.
fn is_ssh(table: &Table, opening: &Opening) -> Result<bool, String> {
    if opening.path != Path::Host || opening.protocol != Protocol::Tcp {
        return Ok(false);
    }
    let ports = table.ssh_ports.as_ref();
    let ports = ports.ok_or("its agent does not say which ports are SSH's; update it first")?;
    Ok(ports.contains(&opening.port))
}

/// Whether the strict `table` lets a connection through `opening` whatever address it comes from: nothing may deny it to anyone
/// before something admits everyone. For a port that is open to the public, [`admits`] leaves a narrower deny to the operator. Here one
/// caller has to get in, and nobody knows its address. Without `at` that can be one of IPv4 or of IPv6.
///
/// # Errors
///
/// What can stop it, for the caller's error text.
pub(super) fn admits_any_source(table: &Table, opening: &Opening) -> Result<(), String> {
    let port = format!("{}/{}", opening.port, named(opening.protocol));
    if is_ssh(table, opening)? {
        return Err(format!("only the admin set reaches SSH on {port}"));
    }
    let rules = ordered(table.snapshot.rules.clone());
    for family in families(opening) {
        if !let_all_in(&rules, opening, family)? && !exposed(&table.snapshot, opening, None, None) {
            let zone = opening.zone.as_str();
            return Err(format!("nothing opens {port} on {zone} to all of {family}"));
        }
    }
    Ok(())
}

/// Whether the strict `table` lets a connection through `opening`, from each of `sources` or, with
/// none, from everyone in its zone. `own` is the node's address there.
///
/// # Errors
///
/// What stops it, for the caller's error text.
pub(super) fn admits(
    table: &Table,
    opening: &Opening,
    sources: &[IpAddr],
    own: Option<IpAddr>,
) -> Result<(), String> {
    let port = format!("{}/{}", opening.port, named(opening.protocol));
    let snapshot = &table.snapshot;
    if is_ssh(table, opening)? {
        let admin = snapshot.source_sets.get(ADMIN_SET);
        let every = |ip: &IpAddr| admin.is_some_and(|admin| admin.contains(ip));
        let named = opening.zone == Zone::Wireguard && !sources.is_empty();
        return if named && sources.iter().all(every) {
            Ok(())
        } else {
            Err(format!("only the admin set reaches SSH on {port}"))
        };
    }
    let rules = ordered(snapshot.rules.clone());
    let from: Vec<Option<IpAddr>> = if sources.is_empty() {
        vec![None]
    } else {
        sources.iter().copied().map(Some).collect()
    };
    for ip in from {
        if !let_in(&rules, opening, ip)? && !exposed(snapshot, opening, ip, opening.at.or(own)) {
            let zone = opening.zone.as_str();
            let who = ip.map_or("everyone".to_owned(), |ip| ip.to_string());
            return Err(format!("nothing opens {port} on {zone} to {who}"));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
