//! What a strict table does with one connection, judged from the Hub's side as the node judges it
//! (`orbit_firewall::policy`): SSH first, for the `admin` set alone; then the operator rules in their order; then the
//! exposures. The rules know no zone, the exposures do.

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
fn ruled(rules: &[impl Filter], port: &str, protocol: &str, source: &str) -> Option<bool> {
    let mut matching = rules
        .iter()
        .filter(|rule| matches(*rule, port, protocol, source));
    matching.next().map(Filter::allows)
}

/// Where the connections through a path come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Origin {
    /// Each of these addresses has to get in.
    Known(Vec<IpAddr>),
    /// Everyone may come, as to a public listener. A deny for some of them is the operator's choice.
    Everyone,
    /// One caller has to get in and nobody knows its address, only the one that it dials, if that.
    Unknown(Option<IpAddr>),
}

/// Whether an operator's `rules` leave TCP or UDP `port` of a node with legacy access open to `origin`. Such a node lets everything
/// through that no rule denies. The rules know no zone, so it does not matter which one that is.
///
/// # Errors
///
/// Which rule stops it, for the caller's error text.
pub(super) fn denies_none(
    rules: Vec<Rule>,
    (port, protocol): (u16, Protocol),
    origin: &Origin,
) -> Result<(), String> {
    let protocol = named(protocol);
    let number = port.to_string();
    let held = rules.into_iter().filter(|rule| rule.held == Some(true));
    let rules = ordered(held.collect());
    let denied = |source: &str| ruled(&rules, &number, protocol, source) == Some(false);
    let who = match origin {
        Origin::Everyone => denied(EVERYONE).then(|| "everyone".to_owned()),
        Origin::Known(some) => some.iter().map(ToString::to_string).find(|ip| denied(ip)),
        Origin::Unknown(at) => {
            for family in families(*at) {
                if let Some(rule) = first_for_some(&rules, &number, protocol, family)
                    && !rule.allows()
                {
                    return Err(denied_to_some(&number, protocol, rule.source()));
                }
            }
            None
        }
    };
    who.map_or(Ok(()), |who| {
        Err(format!(
            "an operator rule denies {number}/{protocol} to {who}"
        ))
    })
}

/// Everyone of each address family that a caller who dials `at` can be of.
fn families(at: Option<IpAddr>) -> &'static [&'static str] {
    match at {
        Some(IpAddr::V4(_)) => &[EVERYONE],
        Some(IpAddr::V6(_)) => &[EVERYONE_IPV6],
        None => &[EVERYONE, EVERYONE_IPV6],
    }
}

/// The first of the `ordered` rules that denies `port` to some of `family`, or admits all of it. An allow for some leaves the others to
/// the next one.
fn first_for_some<'a, R: Filter>(
    rules: &'a [R],
    port: &str,
    protocol: &str,
    family: &str,
) -> Option<&'a R> {
    rules.iter().find(|rule| {
        let covers = rule.source() == family || contains(rule.source(), family);
        (covers || contains(family, rule.source()))
            && overlap(rule.protocol(), rule.port(), protocol, port)
            && (!rule.allows() || covers)
    })
}

fn denied_to_some(port: &str, protocol: &str, source: &str) -> String {
    format!("an operator rule denies {port}/{protocol} to {source}, which the proxy can come from")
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
    let protocol = named(opening.protocol);
    let number = opening.port.to_string();
    let port = format!("{number}/{protocol}");
    if is_ssh(table, opening)? {
        return Err(format!("only the admin set reaches SSH on {port}"));
    }
    let rules = ordered(table.snapshot.rules.clone());
    for family in families(opening.at) {
        match first_for_some(&rules, &number, protocol, family) {
            Some(rule) if rule.allows() => {}
            Some(rule) => return Err(denied_to_some(&number, protocol, &rule.source)),
            None if exposed(&table.snapshot, opening, None, None) => {}
            None => {
                let zone = opening.zone.as_str();
                return Err(format!("nothing opens {port} on {zone} to all of {family}"));
            }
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
    let protocol = named(opening.protocol);
    let number = opening.port.to_string();
    let port = format!("{number}/{protocol}");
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
        let source = ip.map_or(EVERYONE.to_owned(), |ip| ip.to_string());
        let who = if ip.is_some() { &source } else { "everyone" };
        // A deny for some of everyone is the operator's choice; only one for all of them closes the port.
        match ruled(&rules, &number, protocol, &source) {
            Some(true) => {}
            Some(false) => return Err(format!("an operator rule denies {port} to {who}")),
            None if exposed(snapshot, opening, ip, opening.at.or(own)) => {}
            None => {
                let zone = opening.zone.as_str();
                return Err(format!("nothing opens {port} on {zone} to {who}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
