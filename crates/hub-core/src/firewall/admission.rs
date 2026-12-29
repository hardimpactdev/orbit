//! What a strict table does with one connection, judged from the Hub's side as the node judges it
//! (`orbit_firewall::policy`): SSH first, for the `admin` set alone; then the operator rules in their order; then the
//! exposures. The rules know no zone, the exposures do.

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

pub(super) fn name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Tcp => "tcp",
        Protocol::Udp => "udp",
    }
}

pub(super) fn on_port(rule: &impl Filter, port: u16, protocol: Protocol) -> bool {
    overlap(
        rule.protocol(),
        rule.port(),
        name(protocol),
        &port.to_string(),
    )
}

/// Whether `rule` matches everything that comes from `source`: `any`, an address or a CIDR.
pub(super) fn matches(rule: &impl Filter, port: u16, protocol: Protocol, source: &str) -> bool {
    on_port(rule, port, protocol) && within(source, rule.source())
}

/// Whether everything from `source` is in `network`.
pub(super) fn within(source: &str, network: &str) -> bool {
    source == network || contains(network, source)
}

/// What the first of the `ordered` rules that matches all of `source` says about it; none when no rule does.
fn ruled(rules: &[FirewallRule], opening: &Opening, source: &str) -> Option<bool> {
    let mut matching = rules
        .iter()
        .filter(|rule| matches(*rule, opening.port, opening.protocol, source));
    matching.next().map(Filter::allows)
}

/// Whether the strict table that `snapshot` gives lets a connection through `opening`, from each of `sources` or, with
/// none, from everyone in its zone. `own` is the node's address there.
///
/// # Errors
///
/// What stops it, for the caller's error text.
pub(super) fn admits(
    snapshot: &Snapshot,
    opening: &Opening,
    sources: &[IpAddr],
    own: Option<IpAddr>,
) -> Result<(), String> {
    let port = format!("{}/{}", opening.port, name(opening.protocol));
    let ssh = opening.path == Path::Host && opening.protocol == Protocol::Tcp && opening.port == 22;
    if ssh {
        let admin = snapshot.source_sets.get(ADMIN_SET);
        let every = |source: &IpAddr| admin.is_some_and(|admin| admin.contains(source));
        return if !sources.is_empty() && sources.iter().all(every) {
            Ok(())
        } else {
            Err(format!("only the admin set reaches SSH on {port}"))
        };
    }
    let rules = ordered(snapshot.rules.clone());
    // Everyone is in when an exposure says so. A deny for some of them is the operator's choice, one for all is none.
    let from: Vec<(String, Option<IpAddr>)> = if sources.is_empty() {
        vec![("any".into(), None)]
    } else {
        sources
            .iter()
            .map(|ip| (ip.to_string(), Some(*ip)))
            .collect()
    };
    let dialed = opening.at.or(own);
    for (source, address) in from {
        // The internet and the bridge speak IPv4 here at least: a rule for all of that is one for everyone.
        let everyone = address
            .is_none()
            .then(|| ruled(&rules, opening, "0.0.0.0/0"));
        match ruled(&rules, opening, &source).or(everyone.flatten()) {
            Some(true) => continue,
            Some(false) => return Err(format!("an operator rule denies {port} to {source}")),
            None => {}
        }
        let exposed = snapshot.exposures.iter().any(|e| {
            let members = |set: &String| snapshot.source_sets.get(set);
            e.zone == opening.zone
                && e.port.get() == opening.port
                && e.protocol == opening.protocol
                && e.path == opening.path
                && match e.destination {
                    Destination::Any => true,
                    Destination::Address(at) => dialed == Some(IpAddr::V4(at)),
                }
                && match (&e.source, address) {
                    (Source::Any, _) => true,
                    (Source::Set(set), Some(ip)) => {
                        members(set).is_some_and(|members| members.contains(&ip))
                    }
                    (Source::Set(_), None) => false,
                }
        });
        if !exposed {
            let zone = opening.zone.as_str();
            return Err(format!("nothing opens {port} on {zone} to {source}"));
        }
    }
    Ok(())
}

/// Whether a connection in `zone` says who it comes from: the addresses of the fleet do on WireGuard and on the LAN.
pub(super) fn named(zone: Zone) -> bool {
    matches!(zone, Zone::Wireguard | Zone::ClusterLan)
}

#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
