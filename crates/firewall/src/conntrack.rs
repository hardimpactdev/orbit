//! The connections the kernel tracks, over ctnetlink: reading them, and ending the ones that lost their access.
//!
//! A table only decides about new connections: its first rules let every established one through. So a connection ends when
//! its entry is deleted, as long as the kernel does not take the rest of it for a new one ([`Connections::end`]).
//!
//! It follows the kernel UAPI headers `linux/netfilter/nfnetlink_conntrack.h` (`IPCTNL_MSG_CT_*`, `CTA_*`) and
//! `linux/netfilter/nf_conntrack_common.h` (`IPS_*`). Written for Orbit (MIT); no code from any GPL library is copied.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};

use serde::{Deserialize, Serialize};

use crate::Failure;
use crate::nl::{self, Writer};
use crate::policy::{HostPolicy, Protocol};
use crate::rules::DOCKER_BRIDGES;
use crate::store::Live;
use crate::verdict::{Packet, admits};

const SUBSYS: u16 = 1 << 8;
/// `IPCTNL_MSG_CT_NEW`: what a dump answers with.
const MSG_NEW: u16 = SUBSYS;
/// `IPCTNL_MSG_CT_GET`.
const MSG_GET: u16 = SUBSYS | 1;
/// `IPCTNL_MSG_CT_DELETE`.
const MSG_DELETE: u16 = SUBSYS | 2;

const TUPLE_ORIG: u16 = 1;
const TUPLE_REPLY: u16 = 2;
const STATUS: u16 = 3;
const ID: u16 = 12;
const ZONE: u16 = 18;
const TUPLE_IP: u16 = 1;
const TUPLE_PROTO: u16 = 2;
const PROTO_NUM: u16 = 1;
const PROTO_SRC_PORT: u16 = 2;
const PROTO_DST_PORT: u16 = 3;

/// `IPS_EXPECTED`: another connection announced this one, and `ct state related` let it in.
const EXPECTED: u32 = 1;
/// `IPS_DST_NAT`.
const DST_NAT: u32 = 1 << 5;

/// One TCP or UDP connection the kernel tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flow {
    /// TCP or UDP.
    pub protocol: Protocol,
    /// Who opened it.
    pub source: SocketAddr,
    /// Where they addressed it.
    pub addressed: SocketAddr,
    /// Who answers it: another address than [`Self::addressed`] after DNAT.
    pub answers: SocketAddr,
    /// `ct status`.
    pub status: u32,
    /// The kernel's id of the entry. A deletion names it, so it never hits a later entry of the same tuple.
    id: [u8; 4],
    zone: Option<[u8; 2]>,
}

impl Flow {
    /// A flow `source` -> `addressed`, which `answers` serves.
    #[must_use]
    pub fn new(
        protocol: Protocol,
        source: SocketAddr,
        addressed: SocketAddr,
        answers: SocketAddr,
    ) -> Self {
        Self {
            protocol,
            source,
            addressed,
            answers,
            status: if addressed == answers { 0 } else { DST_NAT },
            id: [0; 4],
            zone: None,
        }
    }
}

/// Where a node's connections come from and go to.
pub trait Paths {
    /// The node's own addresses.
    fn local(&self) -> &BTreeSet<IpAddr>;
    /// The interface that packets from `from` to `to` leave on. None when nothing leads there.
    ///
    /// # Errors
    ///
    /// `network.read_failed`.
    fn towards(&mut self, from: Option<IpAddr>, to: IpAddr) -> Result<Option<String>, Failure>;
}

/// How a change reaches the connections the kernel tracks.
pub trait Connections {
    /// Every TCP and UDP connection.
    ///
    /// # Errors
    ///
    /// `firewall.read_failed`.
    fn flows(&self) -> Result<Vec<Flow>, Failure>;
    /// The node's addresses and routes, as they are now.
    ///
    /// # Errors
    ///
    /// `network.read_failed`.
    fn paths(&self) -> Result<Box<dyn Paths>, Failure>;
    /// Ends `flows`: neither side's packets pass any more until its client connects anew and is let in.
    ///
    /// # Errors
    ///
    /// `firewall.revoke_failed`. Some of them can have ended then.
    fn end(&self, flows: &[Flow]) -> Result<(), Failure>;
}

/// Which of `flows` a change of the table takes the access from: those that `before` let in, when it is known, and that
/// `now` would refuse. Only connections somebody else opened to the node itself or to a container's published port count,
/// since those are what exposures, operator rules and grants admit.
///
/// # Errors
///
/// `network.read_failed`.
pub fn refused(
    flows: Vec<Flow>,
    host: &HostPolicy,
    before: Option<&Live>,
    now: &Live,
    paths: &mut dyn Paths,
) -> Result<Vec<Flow>, Failure> {
    let mut out = Vec::new();
    for flow in flows {
        let ours = |ip: IpAddr| ip.is_loopback() || paths.local().contains(&ip);
        if flow.status & EXPECTED != 0 || ours(flow.source.ip()) {
            continue;
        }
        let served_here = ours(flow.answers.ip());
        let leaves = if served_here {
            None
        } else if flow.status & DST_NAT != 0 {
            let bridge = paths
                .towards(None, flow.answers.ip())?
                .filter(|name| is_docker(host, name));
            if bridge.is_none() {
                continue;
            }
            bridge
        } else {
            continue;
        };
        // The way back to the client is the way it came. A client without one is answered by nobody.
        let from = Some(flow.addressed.ip()).filter(|ip| paths.local().contains(ip));
        let Some(enters) = paths.towards(from, flow.source.ip())? else {
            continue;
        };
        let packet = Packet {
            enters: &enters,
            leaves: leaves.as_deref(),
            protocol: flow.protocol,
            source: flow.source,
            destination: flow.answers,
            addressed: flow.addressed,
            status: flow.status,
        };
        if before.is_none_or(|before| admits(before, &packet)) && !admits(now, &packet) {
            out.push(flow);
        }
    }
    Ok(out)
}

/// Whether `name` is a bridge of Docker's. One of the node's own interfaces can have a `br-*` name too.
fn is_docker(host: &HostPolicy, name: &str) -> bool {
    let own = [&host.wireguard_interface, &host.incus_bridge];
    !own.iter().any(|own| own.as_deref() == Some(name))
        && DOCKER_BRIDGES
            .iter()
            .any(|bridge| match bridge.strip_suffix('*') {
                Some(prefix) => name.starts_with(prefix),
                None => *bridge == name,
            })
}

fn nfgen(family: u8) -> [u8; 4] {
    [family, 0, 0, 0]
}

/// A request for every tracked connection of both families.
#[must_use]
pub fn dump_request(seq: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.begin(MSG_GET, nl::F_REQUEST | nl::F_DUMP, seq, &nfgen(0));
    w.end();
    w.finish()
}

/// A request to delete the entry of `flow`.
#[must_use]
pub fn delete_request(flow: &Flow, seq: u32) -> Vec<u8> {
    let family = if flow.source.is_ipv4() { 2 } else { 10 };
    let mut w = Writer::new();
    w.begin(MSG_DELETE, nl::F_REQUEST | nl::F_ACK, seq, &nfgen(family));
    w.open(TUPLE_ORIG);
    w.open(TUPLE_IP);
    for (ends, end) in [(1, flow.source), (2, flow.addressed)] {
        match end.ip() {
            // CTA_IP_V4_SRC 1, V4_DST 2, V6_SRC 3, V6_DST 4.
            IpAddr::V4(ip) => w.bytes(ends, &ip.octets()),
            IpAddr::V6(ip) => w.bytes(ends + 2, &ip.octets()),
        }
    }
    w.close();
    w.open(TUPLE_PROTO);
    let number: u8 = match flow.protocol {
        Protocol::Tcp => 6,
        Protocol::Udp => 17,
    };
    w.bytes(PROTO_NUM, &[number]);
    w.bytes(PROTO_SRC_PORT, &flow.source.port().to_be_bytes());
    w.bytes(PROTO_DST_PORT, &flow.addressed.port().to_be_bytes());
    w.close();
    w.close();
    if let Some(zone) = flow.zone {
        w.bytes(ZONE, &zone);
    }
    w.bytes(ID, &flow.id);
    w.end();
    w.finish()
}

fn tuple(value: &[u8]) -> Result<Option<(Protocol, SocketAddr, SocketAddr)>, &'static str> {
    let parts = nl::attrs(value)?;
    let ends = nl::attrs(nl::find(&parts, TUPLE_IP).unwrap_or_default())?;
    let proto = nl::attrs(nl::find(&parts, TUPLE_PROTO).unwrap_or_default())?;
    let protocol = match nl::find(&proto, PROTO_NUM) {
        Some([6]) => Protocol::Tcp,
        Some([17]) => Protocol::Udp,
        _ => return Ok(None),
    };
    let end = |address: u16, port: u16| {
        let ip = match (nl::find(&ends, address), nl::find(&ends, address + 2)) {
            (Some(v4), _) => <[u8; 4]>::try_from(v4).ok()?.into(),
            (None, v6) => <[u8; 16]>::try_from(v6?).ok()?.into(),
        };
        let port = <[u8; 2]>::try_from(nl::find(&proto, port)?).ok()?;
        Some(SocketAddr::new(ip, u16::from_be_bytes(port)))
    };
    let ends = end(1, PROTO_SRC_PORT).zip(end(2, PROTO_DST_PORT));
    let (source, destination) = ends.ok_or("a conntrack tuple without its ends")?;
    Ok(Some((protocol, source, destination)))
}

/// The connection of one dumped message. None for another protocol than TCP and UDP.
///
/// # Errors
///
/// Malformed attributes.
pub fn parse(kind: u16, payload: &[u8]) -> Result<Option<Flow>, &'static str> {
    if kind != MSG_NEW {
        return Ok(None);
    }
    let attrs = nl::attrs(payload.get(4..).ok_or("short conntrack message")?)?;
    let side = |side| tuple(nl::find(&attrs, side).unwrap_or_default());
    let (Some((protocol, source, addressed)), Some((_, answers, _))) =
        (side(TUPLE_ORIG)?, side(TUPLE_REPLY)?)
    else {
        return Ok(None);
    };
    Ok(Some(Flow {
        protocol,
        source,
        addressed,
        answers,
        status: nl::find(&attrs, STATUS).and_then(nl::be32).unwrap_or(0),
        id: nl::find(&attrs, ID)
            .and_then(|id| id.try_into().ok())
            .ok_or("a conntrack entry without its id")?,
        zone: nl::find(&attrs, ZONE).and_then(|zone| zone.try_into().ok()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dumped_entry_reads_back_and_its_deletion_names_exactly_it() {
        for (source, addressed, answers) in [
            ("203.0.113.9:50000", "192.0.2.1:15432", "172.17.0.2:5432"),
            (
                "[2001:db8::9]:50000",
                "[2001:db8::1]:443",
                "[2001:db8::1]:443",
            ),
        ] {
            let [source, addressed, answers] =
                [source, addressed, answers].map(|end| end.parse().unwrap());
            let mut flow = Flow::new(Protocol::Tcp, source, addressed, answers);
            flow.id = [1, 2, 3, 4];
            flow.zone = Some([0, 7]);
            let sent = delete_request(&flow, 9);
            let message = &nl::messages(&sent).unwrap()[0];
            assert_eq!((message.kind, message.seq), (MSG_DELETE, 9));
            let attrs = nl::attrs(&message.payload[4..]).unwrap();
            let original = tuple(nl::find(&attrs, TUPLE_ORIG).unwrap()).unwrap();
            assert_eq!(original, Some((Protocol::Tcp, source, addressed)));
            assert_eq!(nl::find(&attrs, ID), Some(&[1, 2, 3, 4][..]));
            assert_eq!(nl::find(&attrs, ZONE), Some(&[0, 7][..]));

            // The same entry as a dump tells it: both tuples and the status.
            let mut answered = Flow::new(Protocol::Tcp, answers, source, source);
            answered.id = flow.id;
            let reply = delete_request(&answered, 9);
            let reply = nl::messages(&reply).unwrap()[0].payload[4..].to_vec();
            let reply = nl::attrs(&reply).unwrap();
            let mut dumped = message.payload.to_vec();
            let mut rest = Writer::new();
            rest.bytes(
                TUPLE_REPLY | nl::NLA_F_NESTED,
                nl::find(&reply, TUPLE_ORIG).unwrap(),
            );
            rest.be32(STATUS, flow.status);
            dumped.extend(rest.finish());
            assert_eq!(parse(MSG_NEW, &dumped).unwrap(), Some(flow));
        }
    }

    struct Node(BTreeSet<IpAddr>);

    impl Paths for Node {
        fn local(&self) -> &BTreeSet<IpAddr> {
            &self.0
        }

        fn towards(&mut self, _: Option<IpAddr>, to: IpAddr) -> Result<Option<String>, Failure> {
            let text = to.to_string();
            let name = [
                ("10.44.0.", "br-vpn"),
                ("172.17.", "docker0"),
                ("10.253.", "incus0"),
            ]
            .into_iter()
            .find(|(net, _)| text.starts_with(net))
            .map_or("eth0", |(_, name)| name);
            Ok(Some(name.to_owned()))
        }
    }

    /// The node's own connections, those it only forwards, and those another one announced are none of the policy's.
    #[test]
    fn only_connections_opened_to_the_node_or_a_published_port_count() {
        let mut node = Node(BTreeSet::from(["192.0.2.1".parse().unwrap()]));
        let mut host = HostPolicy::enforce();
        host.wireguard_interface = Some("br-vpn".into());
        host.incus_bridge = Some("incus0".into());
        let closed = {
            let table = crate::policy::render_with_policy("t", &[], &[], &host).unwrap();
            Live {
                present: true,
                sets: table.sets,
                chains: table.chains,
                rules: table.rules,
                ..Live::default()
            }
        };
        let flow = |source: &str, addressed: &str, answers: &str| {
            let [source, addressed, answers] =
                [source, addressed, answers].map(|end| end.parse().unwrap());
            Flow::new(Protocol::Tcp, source, addressed, answers)
        };
        let host_flow = flow("203.0.113.9:5000", "192.0.2.1:8000", "192.0.2.1:8000");
        let docker_flow = flow("203.0.113.9:5001", "192.0.2.1:15432", "172.17.0.2:5432");
        let mut announced = host_flow.clone();
        announced.status = EXPECTED;
        let flows = vec![
            host_flow.clone(),
            docker_flow.clone(),
            announced,
            flow("192.0.2.1:5000", "203.0.113.9:4222", "203.0.113.9:4222"),
            flow("127.0.0.1:5000", "192.0.2.1:8000", "192.0.2.1:8000"),
            flow("10.253.0.2:5000", "203.0.113.9:443", "203.0.113.9:443"),
            // Published by Incus, or on a tunnel that is only named like a bridge of Docker's.
            flow("203.0.113.9:5000", "192.0.2.1:2222", "10.253.0.2:22"),
            flow("203.0.113.9:5000", "192.0.2.1:2223", "10.44.0.2:22"),
        ];
        let open = Live::default();
        let ended = |before: Option<&Live>, now: &Live, node: &mut Node| {
            refused(flows.clone(), &host, before, now, node).unwrap()
        };
        let both = vec![host_flow, docker_flow];
        assert_eq!(ended(None, &closed, &mut node), both);
        assert_eq!(ended(Some(&open), &closed, &mut node), both);
        // What was refused before did not lose anything by this change, and an open table refuses nobody.
        assert_eq!(ended(Some(&closed), &closed, &mut node), []);
        assert_eq!(ended(None, &open, &mut node), []);
    }
}
