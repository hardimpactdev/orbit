//! The observation table: which peer reached which address and port over `WireGuard`, before that access is tightened.
//!
//! `<prefix>_firewall_observe` stands beside the policy table and never decides about a packet. Its base chains accept
//! by default and hold no verdict and no log. They run after every filter chain, so a packet that Orbit's table, `ufw`
//! or Docker drops is never recorded.
//!
//! Each chain has one dynamic set, keyed on the connection's original tuple, so a container's published port shows as
//! the port the peer used. The counter of an element counts packets in conntrack state `new`: retransmitted SYNs and
//! unanswered datagrams too, so it is no number of connections. An element expires 30 days after its last such packet.
//! A full set takes no new flow until one expires.
//!
//! The policy table is replaced often, this one only when its layout or the interface differs ([`ensure`]): the flows
//! outlive agent restarts and every firewall change, and a reboot clears them.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use super::{Family, Protocol, ct_state, ct_status_dnat, ifname, l4, nfproto, valid_interface};
use orbit_proto::firewall::audit::{self, FlowPath};

use crate::Failure;
use crate::nft::{Chain, CmpOp, CtKey, Element, Expr, Hook, MetaKey, REG32, Rule, Ruleset, Set};
use crate::rules::DOCKER_BRIDGES;
use crate::store::{self, Live, Netfilter};

/// The version of the table's layout, in its comment. Raise it with any change to [`ruleset`].
const LAYOUT: u32 = 1;
/// The most flows one set holds.
pub const CAPACITY: u16 = 1024;
/// How long a flow is kept after its last packet in state `new`: 30 days, in milliseconds.
const TIMEOUT_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// After every chain at `filter` (0), so only what those let through is recorded.
const PRIORITY: i32 = 10;
/// `nft`'s number for `ipv4_addr . ipv4_addr . inet_proto . inet_service`: 7, 7, 12 and 13, six bits each.
const KEY_TYPE: u32 = (((((7 << 6) + 7) << 6) + 12) << 6) + 13;
/// Four registers: source, destination, protocol and destination port.
const KEY_LEN: u32 = 16;
/// The `new` bit of `ct state`.
const STATE_NEW: u32 = 8;

const PATHS: [FlowPath; 2] = [FlowPath::Host, FlowPath::Docker];

/// The set of a path: `input` fills the first, `forward` (after Docker's DNAT) the second.
const fn set(path: FlowPath) -> &'static str {
    match path {
        FlowPath::Host => "host_flows",
        FlowPath::Docker => "docker_flows",
    }
}

/// One caller and what it reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    /// The peer's address.
    pub source: Ipv4Addr,
    /// The address the peer used.
    pub destination: Ipv4Addr,
    /// TCP or UDP.
    pub protocol: audit::Protocol,
    /// The port the peer used, which for a container is its published port.
    pub port: u16,
    /// Where it ended.
    pub path: FlowPath,
    /// Packets in conntrack state `new`.
    pub new_state_packets: u64,
    /// How long ago the last of them came, in milliseconds.
    pub idle_ms: u64,
}

/// What the table holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    /// When the table was installed, in seconds since the Unix epoch.
    pub since: u64,
    /// The flows, in no order.
    pub flows: Vec<Flow>,
    /// Whether a set is full, so that new flows go unrecorded.
    pub full: bool,
}

/// Reads the sets that rules fill, which the policy table has none of.
pub trait Observer: Netfilter {
    /// The dynamic sets of one table.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed`.
    fn sets(&self, table: &str) -> Result<Vec<Set>, Failure>;
    /// The live elements of one set.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed`.
    fn elements(&self, table: &str, set: &str) -> Result<Vec<Element>, Failure>;
}

/// The observation table's name beside the policy table `table`.
#[must_use]
pub fn table(table: &str) -> String {
    format!("{table}_observe")
}

fn comment(since: u64) -> String {
    format!("layout={LAYOUT} installed={since}")
}

/// When the table was installed, from a comment of this layout.
fn installed(comment: &str) -> Option<u64> {
    let since = comment
        .strip_prefix(&format!("layout={LAYOUT} installed="))?
        .parse()
        .ok()?;
    (self::comment(since) == comment).then_some(since)
}

/// `<matches> ct state new`, then the original tuple in four registers, recorded in the path's set.
fn record(path: FlowPath, protocol: Protocol, interface: &str, matches: Vec<Expr>) -> Vec<Expr> {
    let mut out = Vec::from(ifname(MetaKey::IIFNAME, interface, CmpOp::EQ));
    out.extend(matches);
    out.extend(nfproto(Family::Four));
    out.extend(l4(protocol.number()));
    out.extend(ct_state(STATE_NEW));
    let original = |key, direction, register| Expr::Ct {
        dreg: REG32 + register,
        key,
        direction,
    };
    out.extend([
        original(CtKey::SRC_IP, Some(0), 0),
        original(CtKey::DST_IP, Some(0), 1),
        original(CtKey::PROTOCOL, None, 2),
        original(CtKey::PROTO_DST, Some(0), 3),
        Expr::Record {
            set: set(path).to_owned(),
            key: REG32,
        },
    ]);
    out
}

/// The whole table for one `WireGuard` interface, installed at `since` (Unix seconds).
///
/// # Errors
///
/// `firewall.input_invalid` for a bad table or interface name.
pub fn ruleset(table: &str, interface: &str, since: u64) -> Result<Ruleset, Failure> {
    if !super::table_name(table) || !valid_interface(interface) {
        return Err("firewall.input_invalid".into());
    }
    let chain = |name: &str, hook| Chain {
        name: name.to_owned(),
        base: Some((hook, PRIORITY, false)),
    };
    let mut rules = Vec::new();
    for protocol in [Protocol::Tcp, Protocol::Udp] {
        rules.push(Rule {
            chain: "input".into(),
            comment: "observe:host".into(),
            exprs: record(FlowPath::Host, protocol, interface, Vec::new()),
        });
        for bridge in DOCKER_BRIDGES {
            let mut published = Vec::from(ifname(MetaKey::OIFNAME, bridge, CmpOp::EQ));
            published.extend(ct_status_dnat());
            rules.push(Rule {
                chain: "forward".into(),
                comment: "observe:docker".into(),
                exprs: record(FlowPath::Docker, protocol, interface, published),
            });
        }
    }
    Ok(Ruleset {
        table: table.to_owned(),
        comment: comment(since),
        sets: PATHS
            .into_iter()
            .map(|path| Set {
                name: set(path).to_owned(),
                key_type: KEY_TYPE,
                key_len: KEY_LEN,
                size: CAPACITY.into(),
                timeout_ms: TIMEOUT_MS,
            })
            .collect(),
        chains: vec![chain("input", Hook::INPUT), chain("forward", Hook::FORWARD)],
        rules,
    })
}

/// The install time of a live table that is this layout for this interface.
fn current<N: Observer>(
    netfilter: &N,
    live: &Live,
    table: &str,
    interface: &str,
) -> Result<Option<u64>, Failure> {
    let Some(since) = live.comment.as_deref().and_then(installed) else {
        return Ok(None);
    };
    let wanted = ruleset(table, interface, since)?;
    if !store::matches(live, &wanted) {
        return Ok(None);
    }
    let sets = netfilter.sets(table)?;
    let same = sets.len() == wanted.sets.len() && wanted.sets.iter().all(|set| sets.contains(set));
    Ok(same.then_some(since))
}

/// Installs the table unless this layout already stands for `interface`, and answers whether it did. An installed
/// table keeps its flows and its install time.
///
/// # Errors
///
/// `firewall.input_invalid`, `firewall.read_failed`, `firewall.apply_failed`, and `firewall.verify_failed` when the
/// table read back is not the one loaded.
pub fn ensure<N: Observer>(
    netfilter: &N,
    table: &str,
    interface: &str,
    now: u64,
) -> Result<bool, Failure> {
    let wanted = ruleset(table, interface, now)?;
    if current(netfilter, &netfilter.read(table)?, table, interface)?.is_some() {
        return Ok(false);
    }
    netfilter.replace(&wanted)?;
    if current(netfilter, &netfilter.read(table)?, table, interface)? != Some(now) {
        return Err(Failure::new(
            "firewall.verify_failed",
            "the observation table read back differs",
        ));
    }
    Ok(true)
}

/// Reads the flows recorded for `interface`, changing nothing.
///
/// # Errors
///
/// `firewall.observation_missing` without a table, `firewall.observation_outdated` when it is another layout or
/// interface, and `firewall.read_failed`.
pub fn read<N: Observer>(
    netfilter: &N,
    table: &str,
    interface: &str,
) -> Result<Observation, Failure> {
    let before = netfilter.read(table)?;
    if !before.present {
        return Err("firewall.observation_missing".into());
    }
    let since = current(netfilter, &before, table, interface)?
        .ok_or_else(|| Failure::from("firewall.observation_outdated"))?;
    let mut observation = Observation {
        since,
        flows: Vec::new(),
        full: false,
    };
    for path in PATHS {
        let mut seen = BTreeSet::new();
        for element in netfilter.elements(table, set(path))? {
            // The kernel may dump an element twice while the set changes.
            if seen.insert(element.key.clone()) {
                observation.flows.push(flow(path, &element)?);
            }
        }
        observation.full |= seen.len() >= usize::from(CAPACITY);
    }
    // The dump of a table that went away meanwhile is empty, and no answer.
    if netfilter.read(table)?.comment != before.comment {
        return Err(Failure::new(
            "firewall.read_failed",
            "the observation table changed during the read",
        ));
    }
    Ok(observation)
}

fn flow(path: FlowPath, element: &Element) -> Result<Flow, Failure> {
    let bad = || Failure::new("firewall.read_failed", "unreadable flow key");
    let key: [u8; 16] = element.key.as_slice().try_into().map_err(|_| bad())?;
    let address = |at: usize| Ipv4Addr::new(key[at], key[at + 1], key[at + 2], key[at + 3]);
    Ok(Flow {
        source: address(0),
        destination: address(4),
        protocol: match key[8] {
            6 => audit::Protocol::Tcp,
            17 => audit::Protocol::Udp,
            _ => return Err(bad()),
        },
        port: u16::from_be_bytes([key[12], key[13]]),
        path,
        new_state_packets: element.packets,
        idle_ms: TIMEOUT_MS.saturating_sub(element.expires_ms),
    })
}

#[cfg(test)]
#[path = "observe_tests.rs"]
mod tests;
