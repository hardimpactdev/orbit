//! What a strict node opens beside its operator rules: SSH over `WireGuard` for the `admin` set, and exact exposures.
//!
//! An exposure names a zone, a source, a destination, a port, a protocol and a path, and only traffic that matches all of
//! them passes. Zones are interfaces. `WireGuard` and the Instance bridge are the ones of the [`HostPolicy`]; the LAN and
//! the WAN are looked up on the node when a snapshot is applied ([`crate::netread::zones`]) and kept with it, so a table
//! never changes because a route did. An interface in no zone opens nothing.
//!
//! A source set is two `nftables` sets, one per IP family. Each rule here is for one family too, since the WAN can be
//! another interface for each.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};

use orbit_proto::firewall::ClusterLanAllow;
use orbit_proto::firewall::exposure::{ADMIN_SET, Destination, Exposure, Path, Source, Zone};
use serde::{Deserialize, Serialize};

use super::{
    Action, Family, HostPolicy, INVALID, Original, Protocol, R, Side, cmp, ifname, ip_address, l4,
    nfproto, original, port,
};
use crate::Failure;
use crate::nft::{Base, CmpOp, CtKey, Element, Expr, MetaKey, Set, SetKind, TYPE_IPV4, TYPE_IPV6};
use crate::rules::DOCKER_BRIDGES;

/// The most exposures a node opens. A table with all of them and every operator rule still fits in one batch.
pub const MAX_EXPOSURES: usize = 256;
/// The most source sets.
pub const MAX_SETS: usize = 32;
/// The most members of one source set, which one message holds.
pub const MAX_MEMBERS: usize = 1024;

const FAMILIES: [Family; 2] = [Family::Four, Family::Six];

/// The interfaces of the zones that only the node knows.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Zones {
    /// The one that holds the node's recorded LAN address.
    pub cluster_lan: Option<String>,
    /// The ones of the IPv4 default route: more than one only when it is spread over several.
    pub wan_ipv4: BTreeSet<String>,
    /// The same for IPv6.
    pub wan_ipv6: BTreeSet<String>,
}

/// The strict half of a snapshot, with the zones it resolved to on this node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Strict {
    /// The node's recorded LAN address.
    pub lan_address: Option<Ipv4Addr>,
    /// The members of each source set.
    pub source_sets: BTreeMap<String, BTreeSet<IpAddr>>,
    /// What the node opens, by name.
    pub exposures: Vec<Exposure>,
    /// Where the zones are on this node.
    pub zones: Zones,
}

impl Strict {
    /// Checks what the snapshot says and what it resolved to, for a node that admits the Cluster peers `cluster_lan`:
    /// strict binds them to the LAN.
    ///
    /// # Errors
    ///
    /// `firewall.input_invalid` for a bad or repeated name and for more than the limits, `firewall.admin_set_empty`,
    /// `firewall.source_set_unknown` and `firewall.zone_unresolved`.
    pub fn check(&self, cluster_lan: &[ClusterLanAllow]) -> Result<(), Failure> {
        let invalid = |detail: &str| Err(Failure::new(INVALID, detail));
        if self.exposures.len() > MAX_EXPOSURES || self.source_sets.len() > MAX_SETS {
            return invalid("too many exposures or source sets");
        }
        for (name, members) in &self.source_sets {
            if !named(name) || members.len() > MAX_MEMBERS {
                return invalid("a source set has a bad name or too many members");
            }
        }
        if self
            .source_sets
            .get(ADMIN_SET)
            .is_none_or(BTreeSet::is_empty)
        {
            return Err(Failure::new(
                "firewall.admin_set_empty",
                "nobody could reach SSH",
            ));
        }
        let mut names = BTreeSet::new();
        for exposure in &self.exposures {
            let name = &exposure.name;
            if !named(name) || !names.insert(name) {
                return invalid("an exposure has a bad or repeated name");
            }
            if let Source::Set(set) = &exposure.source
                && !self.source_sets.contains_key(set)
            {
                return Err(Failure::new(
                    "firewall.source_set_unknown",
                    format!("exposure {name} names a source set that is not there"),
                ));
            }
            let resolved = match exposure.zone {
                Zone::ClusterLan => self.lan().is_some(),
                Zone::Wan => {
                    let ipv4 = !self.zones.wan_ipv4.is_empty();
                    ipv4 || (exposure.destination == Destination::Any
                        && !self.zones.wan_ipv6.is_empty())
                }
                // The host policy names them.
                Zone::Wireguard | Zone::Incus => true,
            };
            if !resolved {
                return Err(unresolved(exposure));
            }
        }
        if !cluster_lan.is_empty() && self.lan().is_none() {
            return Err(Failure::new(
                "firewall.zone_unresolved",
                "no single interface holds the node's recorded LAN address, and Cluster peers are admitted there",
            ));
        }
        Ok(())
    }

    /// The LAN interface with the address it holds.
    pub(super) fn lan(&self) -> Option<(&str, Ipv4Addr)> {
        self.zones.cluster_lan.as_deref().zip(self.lan_address)
    }
}

fn unresolved(exposure: &Exposure) -> Failure {
    Failure::new(
        "firewall.zone_unresolved",
        format!(
            "this node has no interface for zone {} of exposure {}",
            exposure.zone.as_str(),
            exposure.name
        ),
    )
}

/// 1 to 63 lowercase letters, digits or inner hyphens. Without an underscore no name meets one of the table's own sets.
fn named(name: &str) -> bool {
    orbit_proto::is_process_name(name)
}

/// Checks the strict half of `host` together with the interfaces the policy names.
pub(super) fn check(host: &HostPolicy, strict: &Strict) -> Result<(), Failure> {
    strict.check(&host.cluster_lan_allows)?;
    if host.wireguard_interface.is_none() {
        return Err(Failure::new(
            "firewall.zone_unresolved",
            "this node has no WireGuard interface to reach SSH on",
        ));
    }
    let on_bridge = |exposure: &&Exposure| exposure.zone == Zone::Incus;
    match strict.exposures.iter().find(on_bridge) {
        Some(exposure) if host.incus_bridge.is_none() => Err(unresolved(exposure)),
        _ => Ok(()),
    }
}

/// The `nftables` set with the members of a source set that are of `family`.
fn set(name: &str, family: Family) -> String {
    let suffix = match family {
        Family::Four => "ipv4",
        Family::Six => "ipv6",
    };
    format!("source_{name}_{suffix}")
}

/// The sets of a strict table.
pub(super) fn sets(strict: &Strict) -> Vec<Set> {
    let kinds = FAMILIES.map(|family| match family {
        Family::Four => (family, TYPE_IPV4, 4),
        Family::Six => (family, TYPE_IPV6, 16),
    });
    strict
        .source_sets
        .keys()
        .flat_map(|name| {
            kinds.map(|(family, key_type, key_len)| Set {
                name: set(name, family),
                key_type,
                key_len,
                size: 0,
                timeout_ms: 0,
                kind: SetKind::Fixed,
            })
        })
        .collect()
}

/// The members of its sets.
pub(super) fn elements(strict: &Strict) -> Vec<(String, Element)> {
    let mut out = Vec::new();
    for (name, members) in &strict.source_sets {
        // IPv4 addresses sort before IPv6 ones, so the members of each set stay together.
        for member in members {
            let key = match member {
                IpAddr::V4(ip) => ip.octets().to_vec(),
                IpAddr::V6(ip) => ip.octets().to_vec(),
            };
            let element = Element {
                key,
                packets: None,
                expires_ms: None,
                comment: None,
            };
            out.push((set(name, Family::of(*member)), element));
        }
    }
    out
}

/// `ip saddr @set` or `ip6 saddr @set`.
fn from_set(name: &str, family: Family) -> Vec<Expr> {
    let (offset, len) = match family {
        Family::Four => (12, 4),
        Family::Six => (8, 16),
    };
    let load = Expr::Payload {
        dreg: R,
        base: Base::NETWORK,
        offset,
        len,
    };
    looked_up(name, family, load)
}

/// `ct original ip saddr @set` or `ct original ip6 saddr @set`.
fn originally_from_set(name: &str, family: Family) -> Vec<Expr> {
    let load = Expr::Ct {
        dreg: R,
        key: match family {
            Family::Four => CtKey::SRC_IP,
            Family::Six => CtKey::SRC_IP6,
        },
        direction: Some(0),
    };
    looked_up(name, family, load)
}

fn looked_up(name: &str, family: Family, load: Expr) -> Vec<Expr> {
    let mut out = Vec::from(nfproto(family));
    out.extend([
        load,
        Expr::Lookup {
            set: set(name, family),
            key: R,
        },
    ]);
    out
}

/// SSH on `ports`, over `WireGuard` and from the `admin` set only. It ends here for everyone else: no operator rule and no
/// exposure behind it can open one of these ports.
pub(super) fn ssh(host: &HostPolicy, ports: &BTreeSet<u16>) -> Vec<(String, Vec<Expr>, Action)> {
    let mut out = Vec::new();
    if let Some(interface) = &host.wireguard_interface {
        for number in ports {
            for family in FAMILIES {
                let mut e = Vec::from(ifname(MetaKey::IIFNAME, interface, CmpOp::EQ));
                e.extend(from_set(ADMIN_SET, family));
                e.extend(l4(Protocol::Tcp.number()));
                e.extend(port(&number.to_string(), 2));
                out.push(("floor:ssh".to_owned(), e, Action::Accept));
            }
        }
    }
    for number in ports {
        let mut e = Vec::from(l4(Protocol::Tcp.number()));
        e.extend(port(&number.to_string(), 2));
        out.push(("floor:ssh-closed".to_owned(), e, Action::Drop));
    }
    out
}

/// What the forward chain drops of the interfaces the node names as its own, after everything declared for them. One of
/// them can have a `br-*` name, and the rules for Docker's bridges that follow would take it for one. The Instance bridge
/// is left out: its own rules admit what its containers may reach.
pub(super) fn undeclared(host: &HostPolicy, strict: &Strict) -> Vec<(String, Vec<Expr>, Action)> {
    let zones = &strict.zones;
    let own: BTreeSet<&String> = host
        .wireguard_interface
        .iter()
        .chain(&zones.cluster_lan)
        .chain(&zones.wan_ipv4)
        .chain(&zones.wan_ipv6)
        .filter(|name| host.incus_bridge.as_ref() != Some(*name))
        .collect();
    own.into_iter()
        .map(|name| {
            let enters = ifname(MetaKey::IIFNAME, name, CmpOp::EQ);
            let comment = "floor:undeclared".to_owned();
            (comment, Vec::from(enters), Action::Drop)
        })
        .collect()
}

/// The interfaces of `zone` that traffic of `family` comes in on.
fn interfaces<'a>(
    host: &'a HostPolicy,
    strict: &'a Strict,
    zone: Zone,
    family: Family,
) -> Vec<&'a str> {
    let wan = match family {
        Family::Four => &strict.zones.wan_ipv4,
        Family::Six => &strict.zones.wan_ipv6,
    };
    match zone {
        Zone::Wireguard => host.wireguard_interface.as_deref().into_iter().collect(),
        Zone::Incus => host.incus_bridge.as_deref().into_iter().collect(),
        Zone::ClusterLan => strict.zones.cluster_lan.as_deref().into_iter().collect(),
        Zone::Wan => wan.iter().map(String::as_str).collect(),
    }
}

/// The exposures of one chain: `input` has those of the node itself, `forward` those of its containers.
pub(super) fn rules(
    chain: &str,
    host: &HostPolicy,
    strict: &Strict,
) -> Vec<(String, Vec<Expr>, Action)> {
    let mut out = Vec::new();
    for exposure in &strict.exposures {
        for family in FAMILIES {
            if family == Family::Six && exposure.destination != Destination::Any {
                continue;
            }
            for interface in interfaces(host, strict, exposure.zone, family) {
                let enters = ifname(MetaKey::IIFNAME, interface, CmpOp::EQ);
                let rules = match (exposure.path, chain) {
                    (Path::Host, "input") => vec![host_matches(exposure, family)],
                    (Path::Docker, "forward") => DOCKER_BRIDGES
                        .map(|bridge| {
                            let mut e = Vec::from(ifname(MetaKey::OIFNAME, bridge, CmpOp::EQ));
                            e.extend(docker_matches(exposure, family));
                            e
                        })
                        .into(),
                    _ => Vec::new(),
                };
                out.extend(rules.into_iter().map(|matches| {
                    let mut e = Vec::from(enters.clone());
                    e.extend(matches);
                    let comment = format!("floor:expose-{}", exposure.name);
                    (comment, e, Action::Accept)
                }));
            }
        }
    }
    out
}

/// The packet itself.
fn host_matches(exposure: &Exposure, family: Family) -> Vec<Expr> {
    let mut e = match &exposure.source {
        Source::Any => Vec::from(nfproto(family)),
        Source::Set(name) => from_set(name, family),
    };
    if let Destination::Address(address) = exposure.destination {
        e.extend(ip_address(&address.to_string(), Side::Destination));
    }
    e.extend(l4(protocol(exposure).number()));
    e.extend(port(&exposure.port.to_string(), 2));
    e
}

/// The connection as the client opened it, before Docker's DNAT.
fn docker_matches(exposure: &Exposure, family: Family) -> Vec<Expr> {
    let mut e = original(&Original {
        protocol: protocol(exposure),
        dport: exposure.port.to_string(),
        saddr: None,
    });
    e.extend(match &exposure.source {
        Source::Any => Vec::from(nfproto(family)),
        Source::Set(name) => originally_from_set(name, family),
    });
    if let Destination::Address(address) = exposure.destination {
        e.extend(nfproto(Family::Four));
        e.extend(original_destination(address));
    }
    e
}

/// `ct original ip daddr A`.
pub(super) fn original_destination(address: Ipv4Addr) -> [Expr; 2] {
    [
        Expr::Ct {
            dreg: R,
            key: CtKey::DST_IP,
            direction: Some(0),
        },
        cmp(CmpOp::EQ, address.octets()),
    ]
}

fn protocol(exposure: &Exposure) -> Protocol {
    match exposure.protocol {
        orbit_proto::firewall::exposure::Protocol::Tcp => Protocol::Tcp,
        orbit_proto::firewall::exposure::Protocol::Udp => Protocol::Udp,
    }
}

#[cfg(test)]
#[path = "exposure_tests.rs"]
mod tests;
