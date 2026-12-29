//! Read-only kernel network state over netlink: `network.link.read` answers one link's kind, MTU, state, addresses and
//! routes, `wireguard.device.read` answers one `WireGuard` device's public state, and [`zones`] tells which interfaces a
//! strict firewall means by the LAN and the WAN. No command runs.
//!
//! The parsers are pure and take the kernel's message payloads; the Linux functions only send the dump requests.
//! `wireguard.device.read` never copies a private or preshared key: the kernel sends the device's private key in the same
//! answer, so the parser skips that attribute and parses each payload in place; every copy of the dump is zeroed when it
//! drops, on the error paths too.
//!
//! Ported from the old Orbit agent's `crates/firewall/src/netread.rs` (the Rust migration branch), without its
//! `nf_tables` ruleset digest and Docker DNAT read.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::nl;
use crate::policy::exposure::Zones;

#[cfg(any(test, target_os = "linux"))]
fn interface_name(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// One address of a link.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Address {
    /// `inet` or `inet6`.
    pub family: &'static str,
    /// The local address.
    pub address: String,
    /// Its prefix length.
    pub prefix: u8,
}

/// One route whose output interface is the link, from any routing table.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Route {
    /// `inet` or `inet6`.
    pub family: &'static str,
    /// The destination as `address/length`.
    pub destination: String,
    /// The gateway, when the route has one.
    pub gateway: Option<String>,
    /// The preferred source address, when the route has one.
    pub preferred_source: Option<String>,
    /// The routing table.
    pub table: u32,
    /// `rtm_scope`.
    pub scope: u8,
    /// `rtm_protocol`.
    pub protocol: u8,
    /// `rtm_type`.
    pub kind: u8,
    /// The metric (`RTA_PRIORITY`), when the route has one.
    pub metric: Option<u32>,
}

/// What `network.link.read` answers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LinkRead {
    /// No link has the name.
    Absent,
    /// The link.
    Present {
        /// `IFLA_INFO_KIND`, such as `wireguard`; absent for a link without one.
        kind: Option<String>,
        /// The MTU.
        mtu: u32,
        /// Whether the link is administratively up (`IFF_UP`).
        up: bool,
        /// Its addresses, sorted.
        addresses: Vec<Address>,
        /// The routes through it, sorted.
        routes: Vec<Route>,
    },
}

/// One link of an `RTM_GETLINK` dump: its index, name, flags, MTU and kind. `ifinfomsg`: family, pad, type (u16), index
/// (i32), flags (u32), change (u32); then `IFLA_IFNAME` 3, `IFLA_MTU` 4, `IFLA_LINKINFO` 18 holding `IFLA_INFO_KIND` 1.
fn link(payload: &[u8]) -> Result<(u32, String, u32, u32, Option<String>), &'static str> {
    let header = payload.get(..16).ok_or("short ifinfomsg")?;
    let index = u32::from_ne_bytes(header[4..8].try_into().map_err(|_| "short ifinfomsg")?);
    let flags = u32::from_ne_bytes(header[8..12].try_into().map_err(|_| "short ifinfomsg")?);
    let attrs = nl::attrs(&payload[16..])?;
    let name = nl::find(&attrs, 3).and_then(nl::string).unwrap_or_default();
    let mtu = nl::find(&attrs, 4).and_then(ne32).unwrap_or(0);
    let kind = match nl::find(&attrs, 18) {
        Some(info) => nl::find(&nl::attrs(info)?, 1).and_then(nl::string),
        None => None,
    };
    Ok((index, name, flags, mtu, kind))
}

/// (local ifindex, host ifindex, peer namespace id), once Docker has brought the endpoint up.
#[cfg(any(test, target_os = "linux"))]
fn process_endpoint(links: &[impl AsRef<[u8]>]) -> Result<Option<(u32, u32, u32)>, crate::Failure> {
    let invalid = |detail| crate::Failure::new("firewall.process_endpoint_invalid", detail);
    let mut peer = None;
    for payload in links {
        let payload = payload.as_ref();
        let (index, _, flags, _, kind) = link(payload)?;
        if flags & 8 != 0 {
            continue;
        } // IFF_LOOPBACK
        let up = flags & 1 != 0;
        if kind.as_deref() != Some("veth") {
            if !up {
                continue;
            } // Inert kernel devices such as sit0 or gre0 cannot transmit.
            return Err(invalid("unexpected active link in Process namespace"));
        }
        if peer.is_some() {
            return Err(invalid("multiple Docker endpoints"));
        }
        let attrs = nl::attrs(&payload[16..])?;
        peer = Some(if up {
            Some((
                index,
                nl::find(&attrs, 5)
                    .and_then(ne32)
                    .filter(|n| *n != 0)
                    .ok_or_else(|| invalid("missing veth peer"))?,
                nl::find(&attrs, 37)
                    .and_then(ne32)
                    .ok_or_else(|| invalid("missing veth peer namespace"))?,
            ))
        } else {
            None
        });
    }
    Ok(peer.flatten())
}

fn ne32(value: &[u8]) -> Option<u32> {
    value.get(..4)?.try_into().ok().map(u32::from_ne_bytes)
}

fn family_name(family: u8) -> Option<&'static str> {
    match i32::from(family) {
        2 => Some("inet"),
        10 => Some("inet6"),
        _ => None,
    }
}

fn ip(family: u8, bytes: &[u8]) -> Option<String> {
    match i32::from(family) {
        2 => <[u8; 4]>::try_from(bytes)
            .ok()
            .map(|b| Ipv4Addr::from(b).to_string()),
        10 => <[u8; 16]>::try_from(bytes)
            .ok()
            .map(|b| Ipv6Addr::from(b).to_string()),
        _ => None,
    }
}

/// One address of an `RTM_GETADDR` dump with its link index. `ifaddrmsg`: family, prefix length, flags, scope, index
/// (u32); then `IFA_ADDRESS` 1 and `IFA_LOCAL` 2, the local address of a point-to-point link.
fn address(payload: &[u8]) -> Result<Option<(u32, Address)>, &'static str> {
    let header = payload.get(..8).ok_or("short ifaddrmsg")?;
    let index = ne32(&header[4..]).ok_or("short ifaddrmsg")?;
    let Some(family) = family_name(header[0]) else {
        return Ok(None);
    };
    let attrs = nl::attrs(&payload[8..])?;
    let local = nl::find(&attrs, 2)
        .or_else(|| nl::find(&attrs, 1))
        .and_then(|bytes| ip(header[0], bytes));
    Ok(local.map(|address| {
        (
            index,
            Address {
                family,
                address,
                prefix: header[1],
            },
        )
    }))
}

/// One route of an `RTM_GETROUTE` dump. `rtmsg`: family, dst length, src
/// length, tos, table, protocol, scope, type, flags (u32); then `RTA_DST` 1, `RTA_OIF` 4, `RTA_GATEWAY` 5, `RTA_PRIORITY` 6,
/// `RTA_PREFSRC` 7, `RTA_TABLE` 15.
fn route(payload: &[u8]) -> Result<Option<Route>, &'static str> {
    let header = payload.get(..12).ok_or("short rtmsg")?;
    let attrs = nl::attrs(&payload[12..])?;
    let Some(family) = family_name(header[0]) else {
        return Ok(None);
    };
    let unspecified = if family == "inet" {
        IpAddr::from(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::from(Ipv6Addr::UNSPECIFIED)
    };
    let destination = nl::find(&attrs, 1)
        .and_then(|bytes| ip(header[0], bytes))
        .unwrap_or_else(|| unspecified.to_string());
    Ok(Some(Route {
        family,
        destination: format!("{destination}/{}", header[1]),
        gateway: nl::find(&attrs, 5).and_then(|bytes| ip(header[0], bytes)),
        preferred_source: nl::find(&attrs, 7).and_then(|bytes| ip(header[0], bytes)),
        table: nl::find(&attrs, 15)
            .and_then(ne32)
            .unwrap_or_else(|| u32::from(header[4])),
        scope: header[6],
        protocol: header[5],
        kind: header[7],
        metric: nl::find(&attrs, 6).and_then(ne32),
    }))
}

/// The link named `name` from three dumps' payloads (links, addresses, routes).
///
/// # Errors
///
/// A malformed message.
pub fn link_from<P: AsRef<[u8]>>(
    name: &str,
    links: &[P],
    addresses: &[P],
    routes: &[P],
) -> Result<LinkRead, &'static str> {
    let mut found = None;
    for payload in links {
        let (index, link_name, flags, mtu, kind) = link(payload.as_ref())?;
        if link_name == name {
            found = Some((index, flags, mtu, kind));
        }
    }
    let Some((index, flags, mtu, kind)) = found else {
        return Ok(LinkRead::Absent);
    };
    let mut owned = Vec::new();
    for payload in addresses {
        if let Some((owner, address)) = address(payload.as_ref())?
            && owner == index
        {
            owned.push(address);
        }
    }
    let mut through = Vec::new();
    for payload in routes {
        let payload = payload.as_ref();
        if let Some(route) = route(payload)?
            && nl::find(&nl::attrs(&payload[12..])?, 4).and_then(ne32) == Some(index)
        {
            through.push(route);
        }
    }
    if owned.len() > 256 || through.len() > 4096 {
        return Err("link listing too large");
    }
    owned.sort();
    through.sort();
    Ok(LinkRead::Present {
        kind,
        mtu,
        up: flags & 1 == 1,
        addresses: owned,
        routes: through,
    })
}

/// `RTNH_F_DEAD`: the interface is down.
const DEAD: u32 = 1;

/// The output interfaces of a route that can carry traffic: its own, or those of its next hops. `RTA_MULTIPATH` 9 is a list
/// of `rtnexthop`: length (u16), flags (u8), hops (u8), index (i32), then attributes.
fn outputs(payload: &[u8]) -> Result<BTreeSet<u32>, &'static str> {
    let flags = payload.get(8..).and_then(ne32).ok_or("short rtmsg")?;
    let attrs = nl::attrs(&payload[12..])?;
    if let Some(index) = nl::find(&attrs, 4).and_then(ne32) {
        return Ok((flags & DEAD == 0).then_some(index).into_iter().collect());
    }
    let mut out = BTreeSet::new();
    let mut hops = nl::find(&attrs, 9).unwrap_or_default();
    while let [a, b, flags, _, rest @ ..] = hops {
        let len = usize::from(u16::from_ne_bytes([*a, *b]));
        let index = ne32(rest).filter(|_| len >= 8).ok_or("short rtnexthop")?;
        if u32::from(*flags) & DEAD == 0 {
            out.insert(index);
        }
        hops = hops.get(len.next_multiple_of(4)..).unwrap_or_default();
    }
    Ok(out)
}

/// The interfaces of the default route of `family`, the one in the main table that the kernel prefers. More than one when
/// it is spread over several, and none without a default route.
fn default_interfaces<P: AsRef<[u8]>>(
    family: &str,
    routes: &[P],
) -> Result<BTreeSet<u32>, &'static str> {
    /// `RT_TABLE_MAIN`.
    const MAIN: u32 = 254;
    /// `RTN_UNICAST`.
    const UNICAST: u8 = 1;
    let mut found: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for payload in routes {
        let payload = payload.as_ref();
        let Some(route) = route(payload)? else {
            continue;
        };
        if route.family == family
            && route.destination.ends_with("/0")
            && (route.table, route.kind) == (MAIN, UNICAST)
        {
            let interfaces = outputs(payload)?;
            if !interfaces.is_empty() {
                let metric = route.metric.unwrap_or(0);
                found.entry(metric).or_default().extend(interfaces);
            }
        }
    }
    Ok(found.pop_first().map_or_default(|(_, best)| best))
}

/// The interfaces of the zones from three dumps' payloads (links, addresses, routes), for a node with this recorded `lan`
/// address. An address that no interface holds, or more than one, names none.
///
/// # Errors
///
/// A malformed message.
pub fn zones_from<P: AsRef<[u8]>>(
    lan: Option<Ipv4Addr>,
    links: &[P],
    addresses: &[P],
    routes: &[P],
) -> Result<Zones, &'static str> {
    let mut by_index = BTreeMap::new();
    for payload in links {
        let (index, name, ..) = link(payload.as_ref())?;
        by_index.insert(index, name);
    }
    let mut holders = BTreeSet::new();
    if let Some(lan) = lan.map(|lan| lan.to_string()) {
        for payload in addresses {
            holders.extend(
                address(payload.as_ref())?
                    .filter(|(_, held)| held.address == lan)
                    .map(|(index, _)| index),
            );
        }
    }
    let holder = holders.pop_first().filter(|_| holders.is_empty());
    let name = |index: u32| by_index.get(&index).cloned();
    let all = |indexes: BTreeSet<u32>| indexes.into_iter().filter_map(name).collect();
    Ok(Zones {
        cluster_lan: holder.and_then(name),
        wan_ipv4: all(default_interfaces("inet", routes)?),
        wan_ipv6: all(default_interfaces("inet6", routes)?),
    })
}

// ------------------------------------------------------------------------------------------------------------------------
// wireguard.device.read

/// One peer's public state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Peer {
    /// Its allowed IPs as `address/length`, sorted.
    pub allowed_ips: Vec<String>,
    /// Its persistent keepalive interval in seconds; 0 is off.
    pub keepalive: u16,
    /// Its endpoint as `address:port` (`[address]:port` for IPv6), when it has one.
    pub endpoint: Option<String>,
}

/// What `wireguard.device.read` answers: never a private or preshared key.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceRead {
    /// No `WireGuard` device has the name.
    Absent,
    /// The device.
    Present {
        /// Its public key, base64; absent when it has no private key.
        public_key: Option<String>,
        /// Its listen port.
        listen_port: u16,
        /// Its firewall mark.
        fwmark: u32,
        /// Its peers by public key.
        peers: BTreeMap<String, Peer>,
    },
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding, for a 32-byte public key.
fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                let index = usize::try_from((n >> (18 - 6 * i)) & 63).unwrap_or(0);
                out.push(char::from(B64[index]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn key(value: &[u8]) -> Option<String> {
    (value.len() == 32 && value.iter().any(|&b| b != 0)).then(|| base64(value))
}

/// A `sockaddr_in` or `sockaddr_in6` endpoint: family (host order), port (network order), then the address.
fn endpoint(value: &[u8]) -> Option<String> {
    let family = u16::from_ne_bytes(value.get(..2)?.try_into().ok()?);
    let port = u16::from_be_bytes(value.get(2..4)?.try_into().ok()?);
    match i32::from(family) {
        2 => Some(format!(
            "{}:{port}",
            Ipv4Addr::from(<[u8; 4]>::try_from(value.get(4..8)?).ok()?)
        )),
        10 => Some(format!(
            "[{}]:{port}",
            Ipv6Addr::from(<[u8; 16]>::try_from(value.get(8..24)?).ok()?)
        )),
        _ => None,
    }
}

/// One allowed IP (`WGALLOWEDIP_A_*`: `FAMILY` 1, `IPADDR` 2, `CIDR_MASK` 3).
fn allowed_ip(value: &[u8]) -> Result<Option<String>, &'static str> {
    let attrs = nl::attrs(value)?;
    let family = nl::find(&attrs, 1)
        .and_then(|v| v.get(..2))
        .and_then(|v| v.try_into().ok())
        .map(u16::from_ne_bytes);
    let mask = nl::find(&attrs, 3).and_then(|v| v.first().copied());
    let address = family
        .and_then(|family| u8::try_from(family).ok())
        .zip(nl::find(&attrs, 2))
        .and_then(|(family, bytes)| ip(family, bytes));
    Ok(address
        .zip(mask)
        .map(|(address, mask)| format!("{address}/{mask}")))
}

/// The device from the payloads of one `WG_CMD_GET_DEVICE` dump, after their `genlmsghdr`. A large device spans several
/// messages: the device attributes repeat and a peer may continue in the next message, so peers merge by public key.
/// `WGDEVICE_A_*`: `IFINDEX` 1, `IFNAME` 2, `PRIVATE_KEY` 3 (never read), `PUBLIC_KEY` 4, `FLAGS` 5, `LISTEN_PORT` 6, `FWMARK` 7,
/// `PEERS` 8. `WGPEER_A_*`: `PUBLIC_KEY` 1, `PRESHARED_KEY` 2 (never read), `FLAGS` 3, `ENDPOINT` 4,
/// `PERSISTENT_KEEPALIVE_INTERVAL` 5, `ALLOWEDIPS` 9.
///
/// # Errors
///
/// A malformed message, a peer without a public key, or more than 4096 peers or allowed IPs.
pub fn device_from<P: AsRef<[u8]>>(payloads: &[P]) -> Result<DeviceRead, &'static str> {
    let mut public_key = None;
    let mut listen_port = 0;
    let mut fwmark = 0;
    let mut peers: BTreeMap<String, Peer> = BTreeMap::new();
    let mut allowed = 0usize;
    for payload in payloads {
        let attrs = nl::attrs(payload.as_ref())?;
        if let Some(value) = nl::find(&attrs, 4) {
            public_key = key(value);
        }
        if let Some(value) = nl::find(&attrs, 6) {
            listen_port = value
                .get(..2)
                .and_then(|v| v.try_into().ok())
                .map_or(0, u16::from_ne_bytes);
        }
        if let Some(value) = nl::find(&attrs, 7) {
            fwmark = ne32(value).unwrap_or(0);
        }
        let Some(list) = nl::find(&attrs, 8) else {
            continue;
        };
        for (_, peer) in nl::attrs(list)? {
            let peer = nl::attrs(peer)?;
            let id = nl::find(&peer, 1)
                .and_then(key)
                .ok_or("WireGuard peer without a public key")?;
            let entry = peers.entry(id).or_default();
            if let Some(value) = nl::find(&peer, 4) {
                entry.endpoint = endpoint(value);
            }
            if let Some(value) = nl::find(&peer, 5) {
                entry.keepalive = value
                    .get(..2)
                    .and_then(|v| v.try_into().ok())
                    .map_or(0, u16::from_ne_bytes);
            }
            if let Some(ips) = nl::find(&peer, 9) {
                for (_, ip) in nl::attrs(ips)? {
                    entry.allowed_ips.extend(allowed_ip(ip)?);
                    allowed += 1;
                }
            }
            if peers.len() > 4096 || allowed > 4096 {
                return Err("WireGuard device too large");
            }
        }
    }
    for peer in peers.values_mut() {
        peer.allowed_ips.sort();
    }
    Ok(DeviceRead::Present {
        public_key,
        listen_port,
        fwmark,
        peers,
    })
}

// ------------------------------------------------------------------------------------------------------------------------
// The kernel side.

#[cfg(target_os = "linux")]
mod kernel {
    use std::collections::{BTreeMap, BTreeSet};
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use zeroize::Zeroizing;

    use super::{
        DeviceRead, LinkRead, Zones, address, device_from, interface_name, link, link_from,
        zones_from,
    };
    use crate::Failure;
    use crate::nft::DUMP_ATTEMPTS;
    use crate::nl::{self, Socket, Writer};

    const NETLINK_ROUTE: i32 = 0;
    const NETLINK_GENERIC: i32 = 16;
    const RTM_GETLINK: u16 = 18;
    const RTM_GETADDR: u16 = 22;
    /// `AF_INET` as an address dump's one-byte family.
    const AF_INET: u8 = 2;
    const RTM_GETROUTE: u16 = 26;

    static SEQ: AtomicU32 = AtomicU32::new(0x4e52_0000);

    fn seq() -> u32 {
        SEQ.fetch_add(1, Ordering::Relaxed)
    }

    /// One answer's payload, zeroed when it is dropped: a `WireGuard` dump carries the device's private key and each peer's
    /// preshared key.
    type Payload = Zeroizing<Vec<u8>>;

    /// Each answer's message kind and payload; None for a missing object.
    type Answers = Option<Vec<(u16, Payload)>>;

    /// The answers of one dump request: each message's kind and payload. A missing object (`ENOENT`, `ENODEV`) is an empty
    /// answer. The receive buffer and every payload copy are zeroed when they drop, on the error paths too.
    fn dump(protocol: i32, request: &[u8]) -> std::io::Result<Answers> {
        let socket = Socket::open(protocol)?;
        socket.send(request)?;
        let mut out: Vec<(u16, Payload)> = Vec::new();
        let mut recv: Payload = Zeroizing::new(vec![0u8; 1 << 17]);
        let result = 'dump: loop {
            let n = match socket.recv(&mut recv) {
                Ok(n) => n,
                Err(error) => break Err(error),
            };
            if n == recv.len() {
                break Err(std::io::Error::other(
                    "netlink datagram filled the receive buffer",
                ));
            }
            let messages = match nl::messages(&recv[..n]) {
                Ok(messages) => messages,
                Err(error) => break Err(std::io::Error::other(error)),
            };
            let mut done = None;
            for message in messages {
                // Linux marks a dump interrupted when its records changed during iteration.
                const DUMP_INTR: u16 = 0x10;
                if message.flags & DUMP_INTR != 0 {
                    break 'dump Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "interrupted netlink dump",
                    ));
                }
                match message.kind {
                    nl::NLMSG_DONE => {
                        let errno = message
                            .payload
                            .get(..4)
                            .and_then(|bytes| bytes.try_into().ok())
                            .map_or_default(i32::from_ne_bytes);
                        done = Some(if errno == 0 {
                            Ok(Some(()))
                        } else {
                            Err(std::io::Error::from_raw_os_error(-errno))
                        });
                    }
                    nl::NLMSG_ERROR => {
                        let (code, _) = nl::error(message.payload).unwrap_or((-libc::EIO, 0));
                        done = Some(match -code {
                            0 => Ok(Some(())),
                            libc::ENOENT | libc::ENODEV => Ok(None),
                            errno => Err(std::io::Error::from_raw_os_error(errno)),
                        });
                    }
                    kind => out.push((kind, Zeroizing::new(message.payload.to_vec()))),
                }
                if done.is_some() {
                    break;
                }
            }
            if let Some(done) = done {
                break done;
            }
        };
        result.map(|found| found.map(|()| out))
    }

    fn failed(code: &'static str, detail: impl std::fmt::Display) -> Failure {
        Failure {
            code,
            detail: detail.to_string(),
        }
    }

    fn route_dump(kind: u16, header: &[u8]) -> Result<Vec<Payload>, Failure> {
        let mut attempt = 1;
        let read = loop {
            let mut w = Writer::new();
            w.begin(kind, nl::F_REQUEST | nl::F_DUMP, seq(), header);
            w.end();
            match dump(NETLINK_ROUTE, &w.finish()) {
                // A link or route that comes or goes meanwhile interrupts a dump, and only another one is whole.
                Err(error)
                    if error.kind() == std::io::ErrorKind::Interrupted
                        && attempt < DUMP_ATTEMPTS =>
                {
                    attempt += 1;
                }
                read => break read,
            }
        };
        Ok(read
            .map_err(|e| failed("network.read_failed", e))?
            .unwrap_or_default()
            .into_iter()
            .map(|(_, payload)| payload)
            .collect())
    }

    fn namespace_id(namespace: &std::fs::File) -> Result<u32, Failure> {
        use std::os::fd::AsRawFd as _;
        // RTM_GETNSID relates the pinned host namespace fd to IFLA_LINK_NETNSID in this namespace.
        let mut request = Writer::new();
        request.begin(90, nl::F_REQUEST | nl::F_ACK, seq(), &[0; 4]);
        request.bytes(3, &namespace.as_raw_fd().to_ne_bytes()); // NETNSA_FD
        request.end();
        let reply = dump(NETLINK_ROUTE, &request.finish())
            .map_err(|e| failed("network.read_failed", e))?
            .ok_or("firewall.process_endpoint_invalid")?;
        reply
            .iter()
            .find_map(|(kind, data)| {
                if *kind != 88 {
                    return None;
                } // RTM_NEWNSID
                let attrs = nl::attrs(data.get(4..)?).ok()?;
                nl::find(&attrs, 1)
                    .and_then(super::ne32)
                    .filter(|id| *id != u32::MAX)
            })
            .ok_or_else(|| {
                Failure::new(
                    "firewall.process_endpoint_invalid",
                    "peer namespace has no kernel id",
                )
            })
    }

    /// Wait for Docker to attach its endpoint to this namespace. Subscribe before dumping so
    /// an attachment between the dump and the wait cannot be missed.
    ///
    /// # Errors
    /// An ambiguous endpoint, a different peer namespace, or a missed attachment deadline.
    pub fn process_peer(host: &std::fs::File, timeout: Duration) -> Result<(u32, u32), Failure> {
        let events = Socket::open(NETLINK_ROUTE).map_err(|e| failed("network.read_failed", e))?;
        events
            .subscribe_links()
            .map_err(|e| failed("network.read_failed", e))?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some((local, peer, nsid)) =
                process_endpoint(&route_dump(RTM_GETLINK, &[0; 16])?)?
            {
                if namespace_id(host)? != nsid {
                    return Err(Failure::new(
                        "firewall.process_endpoint_invalid",
                        "veth peer is outside the host namespace",
                    ));
                }
                return Ok((local, peer));
            }
            if Instant::now() >= deadline {
                return Err(Failure::new(
                    "firewall.process_endpoint_invalid",
                    "Docker veth was not attached",
                ));
            }
            match events.recv(&mut [0; 8192]) {
                Ok(_) => (),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(failed("network.read_failed", e)),
            }
        }
    }

    use super::process_endpoint;

    /// Set a host link's group by kernel index while its peer namespace is pinned.
    ///
    /// # Errors
    /// The endpoint disappeared or the kernel refused its group.
    pub fn classify_peer(
        (local, index): (u32, u32),
        target: &std::fs::File,
    ) -> Result<(), Failure> {
        // A Process must have the ordinary Docker bridge as its host-side master.
        // SAFETY: the C string is NUL terminated and lives through the call.
        let bridge = unsafe { libc::if_nametoindex(c"docker0".as_ptr()) };
        let target_id = namespace_id(target)?;
        let mut verified = false;
        for payload in route_dump(RTM_GETLINK, &[0; 16])? {
            let (id, _, _, _, kind) = link(&payload).map_err(Failure::from)?;
            if id == index && kind.as_deref() == Some("veth") {
                let attrs = nl::attrs(&payload[16..]).map_err(Failure::from)?;
                verified = bridge != 0
                    && nl::find(&attrs, 10).and_then(super::ne32) == Some(bridge)
                    && nl::find(&attrs, 5).and_then(super::ne32) == Some(local)
                    && nl::find(&attrs, 37).and_then(super::ne32) == Some(target_id);
                break;
            }
        }
        if !verified {
            return Err("firewall.process_endpoint_invalid".into());
        }
        let mut header = [0; 16];
        header[4..8].copy_from_slice(&index.to_ne_bytes());
        let mut w = Writer::new();
        w.begin(16, nl::F_REQUEST | nl::F_ACK, seq(), &header);
        w.bytes(
            27,
            &crate::policy::process_egress::PROCESS_GROUP.to_ne_bytes(),
        );
        w.end();
        dump(NETLINK_ROUTE, &w.finish())
            .map_err(|e| failed("firewall.process_endpoint_invalid", e))?
            .ok_or("firewall.process_endpoint_invalid")?;
        Ok(())
    }

    /// `network.link.read`: one link's kind, MTU, state, addresses and routes.
    ///
    /// # Errors
    ///
    /// `network.input_invalid` for a bad interface name, `network.read_failed` for a failed or malformed dump.
    pub fn link_read(name: &str) -> Result<LinkRead, Failure> {
        if !interface_name(name) {
            return Err(failed(
                "network.input_invalid",
                "interface: 1 to 15 of [A-Za-z0-9_.-]",
            ));
        }
        let links = route_dump(RTM_GETLINK, &[0u8; 16])?;
        let addresses = route_dump(RTM_GETADDR, &[0u8; 8])?;
        let routes = route_dump(RTM_GETROUTE, &[0u8; 12])?;
        link_from(name, &links, &addresses, &routes).map_err(|e| failed("network.read_failed", e))
    }

    /// The interfaces of the zones on this node, whose recorded LAN address is `lan`.
    ///
    /// # Errors
    ///
    /// `network.read_failed` for a failed or malformed dump.
    pub fn zones(lan: Option<Ipv4Addr>) -> Result<Zones, Failure> {
        let links = route_dump(RTM_GETLINK, &[0u8; 16])?;
        let addresses = route_dump(RTM_GETADDR, &[0u8; 8])?;
        let routes = route_dump(RTM_GETROUTE, &[0u8; 12])?;
        zones_from(lan, &links, &addresses, &routes).map_err(|e| failed("network.read_failed", e))
    }

    /// Finds a link other than `except` that owns this IPv4 address, regardless of prefix.
    ///
    /// # Errors
    ///
    /// `network.read_failed` for a failed or malformed dump.
    pub fn ipv4_address_owner(ip: Ipv4Addr, except: &str) -> Result<Option<String>, Failure> {
        let ip = ip.to_string();
        let mut owners = Vec::new();
        for payload in route_dump(RTM_GETADDR, &[AF_INET, 0, 0, 0, 0, 0, 0, 0])? {
            if let Some((index, address)) =
                address(&payload).map_err(|e| failed("network.read_failed", e))?
                && address.family == "inet"
                && address.address == ip
            {
                owners.push(index);
            }
        }
        if owners.is_empty() {
            return Ok(None);
        }
        for payload in route_dump(RTM_GETLINK, &[0u8; 16])? {
            let (index, name, ..) = link(&payload).map_err(|e| failed("network.read_failed", e))?;
            if name != except && owners.contains(&index) {
                return Ok(Some(name));
            }
        }
        Ok(None)
    }

    /// The node's addresses, and the kernel's answers about where it sends a packet. Each question is asked once.
    #[derive(Debug)]
    pub struct Routes {
        local: BTreeSet<IpAddr>,
        links: BTreeMap<u32, String>,
        asked: BTreeMap<(Option<IpAddr>, IpAddr), Option<String>>,
    }

    impl Routes {
        /// # Errors
        ///
        /// `network.read_failed` for a failed or malformed dump.
        pub fn read() -> Result<Self, Failure> {
            let failed = |e| failed("network.read_failed", e);
            let mut local = BTreeSet::new();
            for payload in route_dump(RTM_GETADDR, &[0u8; 8])? {
                if let Some((_, address)) = address(&payload).map_err(failed)? {
                    local.extend(address.address.parse::<IpAddr>());
                }
            }
            let mut links = BTreeMap::new();
            for payload in route_dump(RTM_GETLINK, &[0u8; 16])? {
                let (index, name, ..) = link(&payload).map_err(failed)?;
                links.insert(index, name);
            }
            Ok(Self {
                local,
                links,
                asked: BTreeMap::new(),
            })
        }

        fn ask(&self, from: Option<IpAddr>, to: IpAddr) -> Result<Option<String>, Failure> {
            let bytes = |ip: IpAddr| match ip {
                IpAddr::V4(ip) => ip.octets().to_vec(),
                IpAddr::V6(ip) => ip.octets().to_vec(),
            };
            let to = bytes(to);
            let from = from.map(bytes).filter(|from| from.len() == to.len());
            let bits = |ip: &[u8]| u8::try_from(ip.len() * 8).expect("small");
            // struct rtmsg: family (AF_INET 2, AF_INET6 10), dst_len, src_len, and zeros.
            let mut header = [0u8; 12];
            header[0] = if to.len() == 4 { AF_INET } else { 10 };
            header[1] = bits(&to);
            header[2] = from.as_deref().map_or(0, bits);
            let mut w = Writer::new();
            w.begin(RTM_GETROUTE, nl::F_REQUEST | nl::F_ACK, seq(), &header);
            w.bytes(1, &to); // RTA_DST
            if let Some(from) = &from {
                w.bytes(2, from); // RTA_SRC
            }
            w.end();
            let answers = match dump(NETLINK_ROUTE, &w.finish()) {
                Ok(answers) => answers.unwrap_or_default(),
                // Nothing leads there.
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::ENETUNREACH | libc::EHOSTUNREACH | libc::EACCES)
                    ) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(failed("network.read_failed", error)),
            };
            for (_, payload) in answers {
                let attrs = nl::attrs(payload.get(12..).unwrap_or_default())
                    .map_err(|e| failed("network.read_failed", e))?;
                // RTA_OIF
                if let Some(index) = nl::find(&attrs, 4).and_then(super::ne32) {
                    return Ok(self.links.get(&index).cloned());
                }
            }
            Ok(None)
        }
    }

    impl crate::conntrack::Paths for Routes {
        fn local(&self) -> &BTreeSet<IpAddr> {
            &self.local
        }

        fn towards(&mut self, from: Option<IpAddr>, to: IpAddr) -> Result<Option<String>, Failure> {
            if let Some(known) = self.asked.get(&(from, to)) {
                return Ok(known.clone());
            }
            let answer = self.ask(from, to)?;
            self.asked.insert((from, to), answer.clone());
            Ok(answer)
        }
    }

    /// The generic netlink family id of `name`, or None when the kernel has no such family.
    fn family(name: &str) -> Result<Option<u16>, Failure> {
        const GENL_ID_CTRL: u16 = 0x10;
        let mut w = Writer::new();
        // CTRL_CMD_GETFAMILY (3), version 1, by CTRL_ATTR_FAMILY_NAME (2); the answer's CTRL_ATTR_FAMILY_ID (1) is a host-order u16.
        w.begin(
            GENL_ID_CTRL,
            nl::F_REQUEST | nl::F_ACK,
            seq(),
            &[3, 1, 0, 0],
        );
        w.string(2, name);
        w.end();
        let answers =
            dump(NETLINK_GENERIC, &w.finish()).map_err(|e| failed("wireguard.read_failed", e))?;
        Ok(answers.unwrap_or_default().iter().find_map(|(_, payload)| {
            let attrs = nl::attrs(payload.get(4..)?).ok()?;
            Some(u16::from_ne_bytes(
                nl::find(&attrs, 1)?.get(..2)?.try_into().ok()?,
            ))
        }))
    }

    /// `wireguard.device.read`: one device's public key, listen port, firewall mark and peers. No private or preshared key
    /// leaves the parser.
    ///
    /// # Errors
    ///
    /// `network.input_invalid` for a bad interface name, `wireguard.read_failed` for a failed or malformed dump.
    pub fn device_read(name: &str) -> Result<DeviceRead, Failure> {
        if !interface_name(name) {
            return Err(failed(
                "network.input_invalid",
                "interface: 1 to 15 of [A-Za-z0-9_.-]",
            ));
        }
        let Some(id) = family("wireguard")? else {
            return Ok(DeviceRead::Absent);
        };
        let mut w = Writer::new();
        // WG_CMD_GET_DEVICE (0), version 1, a dump by WGDEVICE_A_IFNAME (2).
        w.begin(id, nl::F_REQUEST | nl::F_DUMP, seq(), &[0, 1, 0, 0]);
        w.string(2, name);
        w.end();
        let Some(answers) =
            dump(NETLINK_GENERIC, &w.finish()).map_err(|e| failed("wireguard.read_failed", e))?
        else {
            return Ok(DeviceRead::Absent);
        };
        // Parsed in place after each `genlmsghdr`: no further copy of a key exists, and `answers` zeroes its payloads on drop.
        let payloads: Vec<&[u8]> = answers
            .iter()
            .filter_map(|(_, payload)| payload.get(4..))
            .collect();
        device_from(&payloads).map_err(|e| failed("wireguard.read_failed", e))
    }
}

#[cfg(target_os = "linux")]
pub use kernel::{
    Routes, classify_peer, device_read, ipv4_address_owner, link_read, process_peer, zones,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nl::Writer;

    fn attrs(build: impl FnOnce(&mut Writer)) -> Vec<u8> {
        // A message whose payload is the attributes alone: begin with no extra header, then strip the 16-byte header.
        let mut w = Writer::new();
        w.begin(0, 0, 0, &[]);
        build(&mut w);
        w.end();
        w.finish()[16..].to_vec()
    }

    fn ifinfo(index: u32, flags: u32, name: &str, mtu: u32, kind: &str) -> Vec<u8> {
        let mut header = vec![0u8; 16];
        header[4..8].copy_from_slice(&index.to_ne_bytes());
        header[8..12].copy_from_slice(&flags.to_ne_bytes());
        let mut out = header;
        out.extend(attrs(|w| {
            w.string(3, name);
            w.bytes(4, &mtu.to_ne_bytes());
            w.open(18);
            w.string(1, kind);
            w.close();
        }));
        out
    }

    #[test]
    fn docker_attachment_requires_one_host_peer_and_ignores_inert_links() {
        let mut links = vec![
            ifinfo(1, 9, "lo", 65536, ""),
            ifinfo(2, 0, "sit0", 1480, "sit"),
            ifinfo(3, 0, "gre0", 1476, "gre"),
        ];
        assert_eq!(process_endpoint(&links).unwrap(), None);
        let mut veth = ifinfo(4, 1, "eth0", 1500, "veth");
        veth.extend(attrs(|w| {
            w.bytes(5, &15u32.to_ne_bytes());
            w.bytes(37, &0u32.to_ne_bytes());
        }));
        links.push(veth.clone());
        assert_eq!(process_endpoint(&links).unwrap(), Some((4, 15, 0)));
        links.push(ifinfo(5, 1, "gre1", 1476, "gre"));
        assert!(process_endpoint(&links).is_err());
        links.pop();
        links.push(veth);
        assert!(process_endpoint(&links).is_err());
    }

    #[test]
    fn a_link_answers_its_own_addresses_and_routes_only() {
        let links = vec![
            ifinfo(1, 0x1, "lo", 65_536, "loopback"),
            ifinfo(5, 0x1 | 0x40, "orbit", 1420, "wireguard"),
        ];
        let mut address = vec![2u8, 24, 0, 0];
        address.extend_from_slice(&5u32.to_ne_bytes());
        address.extend(attrs(|w| w.bytes(2, &[10, 44, 0, 4])));
        let mut other = vec![2u8, 8, 0, 0];
        other.extend_from_slice(&1u32.to_ne_bytes());
        other.extend(attrs(|w| w.bytes(2, &[127, 0, 0, 1])));
        let mut via = vec![2u8, 16, 0, 0, 254, 3, 0, 1, 0, 0, 0, 0];
        via.extend(attrs(|w| {
            w.bytes(1, &[10, 44, 0, 0]);
            w.bytes(4, &5u32.to_ne_bytes());
            w.bytes(15, &254u32.to_ne_bytes());
        }));
        let read = link_from("orbit", &links, &[address, other], &[via]).unwrap();
        let LinkRead::Present {
            kind,
            mtu,
            up,
            addresses,
            routes,
        } = read
        else {
            panic!("orbit is present")
        };
        assert_eq!((kind.as_deref(), mtu, up), (Some("wireguard"), 1420, true));
        assert_eq!(
            addresses,
            vec![Address {
                family: "inet",
                address: "10.44.0.4".to_owned(),
                prefix: 24
            }]
        );
        assert_eq!(routes.len(), 1);
        assert_eq!(
            (routes[0].destination.as_str(), routes[0].table),
            ("10.44.0.0/16", 254)
        );
        assert_eq!(
            link_from("wg9", &links, &[], &[]).unwrap(),
            LinkRead::Absent
        );
    }

    /// One address of an `RTM_GETADDR` dump.
    fn held(index: u32, ip: [u8; 4]) -> Vec<u8> {
        let mut out = vec![2u8, 24, 0, 0];
        out.extend_from_slice(&index.to_ne_bytes());
        out.extend(attrs(|w| w.bytes(2, &ip)));
        out
    }

    /// A default route of `family` in `table`, with `flags`, `metric` and what names its interfaces.
    fn default_route(
        (family, table, flags, metric): (u8, u8, u8, u32),
        via: impl FnOnce(&mut Writer),
    ) -> Vec<u8> {
        let mut out = vec![family, 0, 0, 0, table, 3, 0, 1, flags, 0, 0, 0];
        out.extend(attrs(|w| {
            w.bytes(6, &metric.to_ne_bytes());
            via(w);
        }));
        out
    }

    fn through(index: u32) -> impl FnOnce(&mut Writer) {
        move |w| w.bytes(4, &index.to_ne_bytes())
    }

    fn zones_of(lan: [u8; 4], addresses: &[Vec<u8>], routes: &[Vec<u8>]) -> Zones {
        let links: Vec<_> = (2..=4)
            .map(|index| ifinfo(index, 1, &format!("eth{}", index - 2), 1500, ""))
            .collect();
        zones_from(Some(lan.into()), &links, addresses, routes).unwrap()
    }

    fn zones_named(cluster_lan: Option<&str>, wan_ipv4: &[&str], wan_ipv6: &[&str]) -> Zones {
        let names = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
        Zones {
            cluster_lan: cluster_lan.map(str::to_owned),
            wan_ipv4: names(wan_ipv4),
            wan_ipv6: names(wan_ipv6),
        }
    }

    #[test]
    fn zones_follow_the_recorded_address_and_the_default_route_of_each_family() {
        const LAN: [u8; 4] = [192, 168, 6, 10];
        let main = |family, metric| (family, 254, 0, metric);
        // One network card is both.
        let single = [
            default_route(main(2, 100), through(2)),
            default_route(main(10, 1024), through(2)),
        ];
        assert_eq!(
            zones_of(LAN, &[held(2, LAN)], &single),
            zones_named(Some("eth0"), &["eth0"], &["eth0"])
        );
        // A public and a private one.
        let addresses = [held(2, [192, 0, 2, 10]), held(3, LAN)];
        assert_eq!(
            zones_of(LAN, &addresses, &single),
            zones_named(Some("eth1"), &["eth0"], &["eth0"])
        );
        // IPv6 leaves by another one, or not at all.
        let apart = [
            default_route(main(2, 100), through(2)),
            default_route(main(10, 1024), through(4)),
        ];
        assert_eq!(
            zones_of(LAN, &addresses, &apart),
            zones_named(Some("eth1"), &["eth0"], &["eth2"])
        );
        assert_eq!(
            zones_of(LAN, &addresses, &apart[..1]),
            zones_named(Some("eth1"), &["eth0"], &[])
        );
        // Nothing holds the recorded address, or two do.
        for addresses in [&addresses[..1], &[held(2, LAN), held(3, LAN)]] {
            assert_eq!(zones_of(LAN, addresses, &single).cluster_lan, None);
        }
    }

    #[test]
    fn an_unrecorded_private_interface_is_never_wan() {
        let addresses = [
            held(2, [192, 0, 2, 10]),
            held(3, [192, 168, 6, 10]),
            held(4, [10, 20, 0, 10]),
        ];
        // Its own network is reached through it, and so is a default route that is no part of the main table, down, no
        // unicast one, or not the preferred one.
        let mut network = default_route((2, 254, 0, 0), through(4));
        network[1] = 24;
        let mut unreachable = default_route((2, 254, 0, 0), through(4));
        unreachable[7] = 7;
        let routes = [
            network,
            unreachable,
            default_route((2, 100, 0, 0), through(4)),
            default_route((2, 254, 1, 0), through(4)),
            default_route((2, 254, 0, 600), through(4)),
            default_route((2, 254, 0, 100), through(2)),
        ];
        assert_eq!(
            zones_of([192, 168, 6, 10], &addresses, &routes),
            zones_named(Some("eth1"), &["eth0"], &[])
        );
    }

    #[test]
    fn a_default_route_over_several_next_hops_names_each_live_interface_once() {
        let hops = |hops: &[(u8, u32)]| {
            let list: Vec<u8> = hops
                .iter()
                .flat_map(|(flags, index)| {
                    let mut hop = vec![16, 0, *flags, 0];
                    hop.extend(index.to_ne_bytes());
                    hop.extend([8, 0, 5, 0, 192, 0, 2, 1]); // the next hop's address
                    hop
                })
                .collect();
            let route = default_route((2, 254, 0, 100), |w| w.bytes(9, &list));
            zones_of([192, 168, 6, 10], &[], &[route]).wan_ipv4
        };
        let names = |zones: &[&str]| zones_named(None, zones, &[]).wan_ipv4;
        assert_eq!(hops(&[(0, 2), (0, 2)]), names(&["eth0"]));
        assert_eq!(hops(&[(0, 2), (1, 3), (0, 4)]), names(&["eth0", "eth2"]));
    }

    #[test]
    fn a_device_never_answers_a_private_or_preshared_key_and_merges_split_peers() {
        let public = [7u8; 32];
        let peer = [9u8; 32];
        let mut sockaddr = vec![0u8; 16];
        sockaddr[..2].copy_from_slice(&2u16.to_ne_bytes());
        sockaddr[2..4].copy_from_slice(&51_820u16.to_be_bytes());
        sockaddr[4..8].copy_from_slice(&[192, 0, 2, 9]);
        let first = attrs(|w| {
            w.bytes(3, &[1u8; 32]);
            w.bytes(4, &public);
            w.bytes(6, &51_820u16.to_ne_bytes());
            w.open(8);
            w.open(0);
            w.bytes(1, &peer);
            w.bytes(2, &[2u8; 32]);
            w.bytes(4, &sockaddr);
            w.bytes(5, &25u16.to_ne_bytes());
            w.open(9);
            w.open(0);
            w.bytes(1, &2u16.to_ne_bytes());
            w.bytes(2, &[10, 44, 0, 9]);
            w.bytes(3, &[32]);
            w.close();
            w.close();
            w.close();
            w.close();
        });
        let second = attrs(|w| {
            w.open(8);
            w.open(0);
            w.bytes(1, &peer);
            w.open(9);
            w.open(0);
            w.bytes(1, &2u16.to_ne_bytes());
            w.bytes(2, &[10, 45, 0, 0]);
            w.bytes(3, &[16]);
            w.close();
            w.close();
            w.close();
            w.close();
        });
        let read = device_from(&[first, second]).unwrap();
        let text = format!("{read:?}");
        assert!(
            !text.contains(&base64(&[1u8; 32])) && !text.contains(&base64(&[2u8; 32])),
            "no private or preshared key: {text}"
        );
        let DeviceRead::Present {
            public_key,
            listen_port,
            peers,
            ..
        } = read
        else {
            panic!("present")
        };
        assert_eq!((public_key, listen_port), (Some(base64(&public)), 51_820));
        let entry = &peers[&base64(&peer)];
        assert_eq!(
            entry.allowed_ips,
            vec!["10.44.0.9/32".to_owned(), "10.45.0.0/16".to_owned()]
        );
        assert_eq!(
            (entry.keepalive, entry.endpoint.as_deref()),
            (25, Some("192.0.2.9:51820"))
        );
    }

    #[test]
    fn base64_matches_wireguard_keys() {
        assert_eq!(
            base64(&[0u8; 32]),
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
        );
        assert_eq!(base64(b"any carnal pleas"), "YW55IGNhcm5hbCBwbGVhcw==");
    }

    #[test]
    fn interface_names_are_kernel_names() {
        assert!(interface_name("orbit") && interface_name("wg-quick.0"));
        assert!(
            !interface_name("") && !interface_name("sixteen-bytes-xx") && !interface_name("a b")
        );
    }
}
