//! The Linux netlink client for the kernel's WireGuard: rtnetlink (`NETLINK_ROUTE`) for the link, its addresses and its
//! routes, and the `wireguard` generic netlink family (`NETLINK_GENERIC`) for the device. No `ip`, `wg` or `wg-quick`
//! runs.
//!
//! The messages follow the kernel UAPI headers `linux/rtnetlink.h`, `linux/if_link.h`, `linux/if_addr.h`,
//! `linux/genetlink.h` and `linux/wireguard.h`. Parsing reuses the netlink reader of `orbit-firewall`; requests are
//! written here into one preallocated, zeroed-on-drop buffer, since a `WG_CMD_SET_DEVICE` request carries the private
//! key. Written for Orbit (MIT); no code from any GPL library is copied.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use orbit_firewall::nl;
use orbit_proto::lan_route::EndpointRoute;
use zeroize::Zeroizing;

use super::kernel::{
    DeviceConfig, DeviceState, IpNet, KernelWg, Key, Link, PeerConfig, PeerState, Route,
};

const NETLINK_ROUTE: i32 = 0;
const NETLINK_GENERIC: i32 = 16;

/// `SOL_NETLINK` (`linux/socket.h`), for `NETLINK_ADD_MEMBERSHIP`.
const SOL_NETLINK: i32 = 270;
/// `NETLINK_ADD_MEMBERSHIP` (`linux/netlink.h`).
const NETLINK_ADD_MEMBERSHIP: i32 = 1;
/// `RTNLGRP_IPV4_IFADDR` (`linux/rtnetlink.h`): IPv4 address add/delete multicast group.
const RTNLGRP_IPV4_IFADDR: u32 = 5;
/// `RTNLGRP_IPV4_ROUTE` (`linux/rtnetlink.h`): IPv4 route add/delete multicast group.
const RTNLGRP_IPV4_ROUTE: u32 = 7;
/// `RT_SCOPE_HOST` (`linux/rtnetlink.h`): loopback / host-local addresses.
const RT_SCOPE_HOST: u8 = 254;

pub(crate) const RTM_NEWLINK: u16 = 16;
pub(crate) const RTM_DELLINK: u16 = 17;
pub(crate) const RTM_GETLINK: u16 = 18;
pub(crate) const RTM_NEWADDR: u16 = 20;
pub(crate) const RTM_DELADDR: u16 = 21;
pub(crate) const RTM_GETADDR: u16 = 22;
pub(crate) const RTM_NEWROUTE: u16 = 24;
pub(crate) const RTM_DELROUTE: u16 = 25;
pub(crate) const RTM_GETROUTE: u16 = 26;

/// `NLM_F_EXCL`: refuse to replace an existing object.
pub(crate) const F_EXCL: u16 = 0x200;

const IFF_UP: u32 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_LINKINFO: u16 = 18;
const IFLA_INFO_KIND: u16 = 1;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_PREFSRC: u16 = 7;
const RTA_TABLE: u16 = 15;

const GENL_ID_CTRL: u16 = 0x10;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;

pub(crate) const WG_CMD_GET_DEVICE: u8 = 0;
pub(crate) const WG_CMD_SET_DEVICE: u8 = 1;
const WG_GENL_VERSION: u8 = 1;
#[cfg(test)]
pub(crate) const WGDEVICE_A_IFINDEX: u16 = 1;
pub(crate) const WGDEVICE_A_IFNAME: u16 = 2;
pub(crate) const WGDEVICE_A_PRIVATE_KEY: u16 = 3;
pub(crate) const WGDEVICE_A_PUBLIC_KEY: u16 = 4;
pub(crate) const WGDEVICE_A_LISTEN_PORT: u16 = 6;
pub(crate) const WGDEVICE_A_FWMARK: u16 = 7;
pub(crate) const WGDEVICE_A_PEERS: u16 = 8;
pub(crate) const WGPEER_A_PUBLIC_KEY: u16 = 1;
pub(crate) const WGPEER_A_PRESHARED_KEY: u16 = 2;
pub(crate) const WGPEER_A_FLAGS: u16 = 3;
pub(crate) const WGPEER_A_ENDPOINT: u16 = 4;
pub(crate) const WGPEER_A_PERSISTENT_KEEPALIVE_INTERVAL: u16 = 5;
pub(crate) const WGPEER_A_LAST_HANDSHAKE_TIME: u16 = 6;
pub(crate) const WGPEER_A_RX_BYTES: u16 = 7;
pub(crate) const WGPEER_A_TX_BYTES: u16 = 8;
pub(crate) const WGPEER_A_ALLOWEDIPS: u16 = 9;
pub(crate) const WGPEER_F_REMOVE_ME: u32 = 1;
pub(crate) const WGPEER_F_REPLACE_ALLOWEDIPS: u32 = 2;
pub(crate) const WGPEER_F_UPDATE_ONLY: u32 = 4;
pub(crate) const WGALLOWEDIP_A_FAMILY: u16 = 1;
pub(crate) const WGALLOWEDIP_A_IPADDR: u16 = 2;
pub(crate) const WGALLOWEDIP_A_CIDR_MASK: u16 = 3;

/// The largest `WG_CMD_SET_DEVICE` message this client writes. The peer list is one nested attribute, whose length is a
/// `u16`, so a large change is split into several messages, as `wg setconf` splits it.
pub(crate) const SET_DEVICE_BUDGET: usize = 16 * 1024;

const HEADER: usize = 16;

/// Writes one netlink request into a buffer that is preallocated, so it never reallocates and leaves a copy of a key
/// behind, and zeroed when it drops.
pub(crate) struct Request {
    buf: Zeroizing<Vec<u8>>,
    nests: Vec<usize>,
}

impl Request {
    pub(crate) fn new(kind: u16, flags: u16, seq: u32, header: &[u8], capacity: usize) -> Self {
        let mut buf = Zeroizing::new(Vec::with_capacity(capacity.max(HEADER + 64)));
        buf.extend_from_slice(&0u32.to_ne_bytes());
        buf.extend_from_slice(&kind.to_ne_bytes());
        buf.extend_from_slice(&flags.to_ne_bytes());
        buf.extend_from_slice(&seq.to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes());
        buf.extend_from_slice(header);
        let mut out = Self {
            buf,
            nests: Vec::new(),
        };
        out.pad();
        out
    }

    fn pad(&mut self) {
        let len = nl::align(self.buf.len());
        self.buf.resize(len, 0);
    }

    pub(crate) fn len(&self) -> usize {
        self.buf.len()
    }

    pub(crate) fn attr(&mut self, kind: u16, value: &[u8]) {
        let len = u16::try_from(4 + value.len()).unwrap_or(u16::MAX);
        self.buf.extend_from_slice(&len.to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(value);
        self.pad();
    }

    pub(crate) fn u16(&mut self, kind: u16, value: u16) {
        self.attr(kind, &value.to_ne_bytes());
    }

    pub(crate) fn u32(&mut self, kind: u16, value: u32) {
        self.attr(kind, &value.to_ne_bytes());
    }

    pub(crate) fn string(&mut self, kind: u16, value: &str) {
        let start = self.buf.len();
        let len = u16::try_from(5 + value.len()).unwrap_or(u16::MAX);
        self.buf.extend_from_slice(&len.to_ne_bytes());
        self.buf.extend_from_slice(&kind.to_ne_bytes());
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
        debug_assert_eq!(self.buf.len() - start, usize::from(len));
        self.pad();
    }

    pub(crate) fn open(&mut self, kind: u16) {
        self.nests.push(self.buf.len());
        self.buf.extend_from_slice(&0u16.to_ne_bytes());
        self.buf
            .extend_from_slice(&(kind | nl::NLA_F_NESTED).to_ne_bytes());
    }

    pub(crate) fn close(&mut self) {
        if let Some(start) = self.nests.pop() {
            let len = u16::try_from(self.buf.len() - start).unwrap_or(u16::MAX);
            self.buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
        }
    }

    pub(crate) fn finish(mut self) -> Zeroizing<Vec<u8>> {
        while !self.nests.is_empty() {
            self.close();
        }
        let len = u32::try_from(self.buf.len()).unwrap_or(u32::MAX);
        self.buf[..4].copy_from_slice(&len.to_ne_bytes());
        self.buf
    }
}

fn ifinfomsg(index: u32, flags: u32, change: u32) -> [u8; 16] {
    let mut header = [0u8; 16];
    header[4..8].copy_from_slice(&index.to_ne_bytes());
    header[8..12].copy_from_slice(&flags.to_ne_bytes());
    header[12..16].copy_from_slice(&change.to_ne_bytes());
    header
}

fn ip_bytes(addr: IpAddr) -> Vec<u8> {
    match addr {
        IpAddr::V4(ip) => ip.octets().to_vec(),
        IpAddr::V6(ip) => ip.octets().to_vec(),
    }
}

fn ip_from(family: u8, bytes: &[u8]) -> Option<IpAddr> {
    match family {
        2 => <[u8; 4]>::try_from(bytes)
            .ok()
            .map(|b| IpAddr::V4(Ipv4Addr::from(b))),
        10 => <[u8; 16]>::try_from(bytes)
            .ok()
            .map(|b| IpAddr::V6(Ipv6Addr::from(b))),
        _ => None,
    }
}

fn ne16(value: &[u8]) -> Option<u16> {
    Some(u16::from_ne_bytes(value.get(..2)?.try_into().ok()?))
}

fn ne32(value: &[u8]) -> Option<u32> {
    Some(u32::from_ne_bytes(value.get(..4)?.try_into().ok()?))
}

fn ne64(value: &[u8]) -> Option<u64> {
    Some(u64::from_ne_bytes(value.get(..8)?.try_into().ok()?))
}

// --------------------------------------------------------------------------------------------------------------------
// rtnetlink requests

/// `RTM_GETLINK` for one link by name.
pub(crate) fn get_link(seq: u32, name: &str) -> Zeroizing<Vec<u8>> {
    let mut r = Request::new(
        RTM_GETLINK,
        nl::F_REQUEST | nl::F_ACK,
        seq,
        &ifinfomsg(0, 0, 0),
        128,
    );
    r.string(IFLA_IFNAME, name);
    r.finish()
}

/// `RTM_NEWLINK` that creates a `wireguard` link (`ip link add <name> type wireguard`).
pub(crate) fn new_wireguard_link(seq: u32, name: &str, mtu: u32) -> Zeroizing<Vec<u8>> {
    let mut r = Request::new(
        RTM_NEWLINK,
        nl::F_REQUEST | nl::F_ACK | nl::F_CREATE | F_EXCL,
        seq,
        &ifinfomsg(0, 0, 0),
        128,
    );
    r.string(IFLA_IFNAME, name);
    r.u32(IFLA_MTU, mtu);
    r.open(IFLA_LINKINFO);
    r.string(IFLA_INFO_KIND, "wireguard");
    r.close();
    r.finish()
}

/// `RTM_NEWLINK` that sets `IFF_UP` (`ip link set <name> up`).
pub(crate) fn set_link_up(seq: u32, index: u32) -> Zeroizing<Vec<u8>> {
    Request::new(
        RTM_NEWLINK,
        nl::F_REQUEST | nl::F_ACK,
        seq,
        &ifinfomsg(index, IFF_UP, IFF_UP),
        64,
    )
    .finish()
}

/// `RTM_DELLINK` (`ip link delete <name>`).
pub(crate) fn delete_link(seq: u32, index: u32) -> Zeroizing<Vec<u8>> {
    Request::new(
        RTM_DELLINK,
        nl::F_REQUEST | nl::F_ACK,
        seq,
        &ifinfomsg(index, 0, 0),
        64,
    )
    .finish()
}

/// A dump request of every object of one kind, with a zeroed protocol header of `header` bytes.
pub(crate) fn dump(seq: u32, kind: u16, header: usize) -> Zeroizing<Vec<u8>> {
    Request::new(
        kind,
        nl::F_REQUEST | nl::F_DUMP,
        seq,
        &vec![0u8; header],
        64,
    )
    .finish()
}

/// `RTM_NEWADDR` or `RTM_DELADDR` for one address of a link (`ip address add|del <net> dev <name>`).
pub(crate) fn address(seq: u32, kind: u16, index: u32, net: IpNet) -> Zeroizing<Vec<u8>> {
    let flags = if kind == RTM_NEWADDR {
        nl::F_REQUEST | nl::F_ACK | nl::F_CREATE | F_EXCL
    } else {
        nl::F_REQUEST | nl::F_ACK
    };
    let mut header = [0u8; 8];
    header[0] = net.family();
    header[1] = net.prefix;
    header[4..8].copy_from_slice(&index.to_ne_bytes());
    let mut r = Request::new(kind, flags, seq, &header, 128);
    let bytes = ip_bytes(net.addr);
    r.attr(IFA_LOCAL, &bytes);
    r.attr(IFA_ADDRESS, &bytes);
    r.finish()
}

/// `RTM_NEWROUTE` or `RTM_DELROUTE` for one route through a link (`ip route add|del <net> dev <name>`).
pub(crate) fn route(seq: u32, kind: u16, index: u32, route: &Route) -> Zeroizing<Vec<u8>> {
    let flags = if kind == RTM_NEWROUTE {
        nl::F_REQUEST | nl::F_ACK | nl::F_CREATE | F_EXCL
    } else {
        nl::F_REQUEST | nl::F_ACK
    };
    let table = u8::try_from(route.table).unwrap_or(252);
    let header = [
        route.destination.family(),
        route.destination.prefix,
        0,
        0,
        table,
        route.protocol,
        route.scope,
        route.kind,
        0,
        0,
        0,
        0,
    ];
    let mut r = Request::new(kind, flags, seq, &header, 128);
    if route.destination.prefix > 0 {
        r.attr(RTA_DST, &ip_bytes(route.destination.addr));
    }
    r.u32(RTA_OIF, index);
    r.u32(RTA_TABLE, route.table);
    r.finish()
}

/// `RTM_GETROUTE` lookup for a single destination address (`ip route get <dst>`).
pub(crate) fn get_route(seq: u32, dst: IpAddr) -> Zeroizing<Vec<u8>> {
    let (family, prefix) = match dst {
        IpAddr::V4(_) => (2u8, 32u8),
        IpAddr::V6(_) => (10u8, 128u8),
    };
    let header = [family, prefix, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut r = Request::new(RTM_GETROUTE, nl::F_REQUEST | nl::F_ACK, seq, &header, 96);
    r.attr(RTA_DST, &ip_bytes(dst));
    r.finish()
}

// --------------------------------------------------------------------------------------------------------------------
// rtnetlink answers

/// One link of an answer: index, name and state. `ifinfomsg`, then `IFLA_IFNAME`, `IFLA_MTU` and `IFLA_LINKINFO`.
pub(crate) fn parse_link(payload: &[u8]) -> Result<(String, Link), &'static str> {
    let header = payload.get(..16).ok_or("short ifinfomsg")?;
    let index = ne32(&header[4..8]).ok_or("short ifinfomsg")?;
    let flags = ne32(&header[8..12]).ok_or("short ifinfomsg")?;
    let attrs = nl::attrs(&payload[16..])?;
    let name = nl::find(&attrs, IFLA_IFNAME)
        .and_then(nl::string)
        .unwrap_or_default();
    let mtu = nl::find(&attrs, IFLA_MTU).and_then(ne32).unwrap_or(0);
    let kind = match nl::find(&attrs, IFLA_LINKINFO) {
        Some(info) => nl::find(&nl::attrs(info)?, IFLA_INFO_KIND).and_then(nl::string),
        None => None,
    };
    Ok((
        name,
        Link {
            index,
            kind,
            up: flags & IFF_UP != 0,
            mtu,
        },
    ))
}

/// One address of an answer with its link index. `ifaddrmsg`, then `IFA_LOCAL` (or `IFA_ADDRESS`).
pub(crate) fn parse_address(payload: &[u8]) -> Result<Option<(u32, IpNet)>, &'static str> {
    let header = payload.get(..8).ok_or("short ifaddrmsg")?;
    let index = ne32(&header[4..8]).ok_or("short ifaddrmsg")?;
    let attrs = nl::attrs(&payload[8..])?;
    let local = nl::find(&attrs, IFA_LOCAL).or_else(|| nl::find(&attrs, IFA_ADDRESS));
    Ok(local
        .and_then(|bytes| ip_from(header[0], bytes))
        .and_then(|addr| IpNet::new(addr, header[1]))
        .map(|net| (index, net)))
}

/// One route of an answer with its output interface. `rtmsg`, then `RTA_DST`, `RTA_OIF` and `RTA_TABLE`.
pub(crate) fn parse_route(payload: &[u8]) -> Result<Option<(u32, Route)>, &'static str> {
    let header = payload.get(..12).ok_or("short rtmsg")?;
    let attrs = nl::attrs(&payload[12..])?;
    let Some(oif) = nl::find(&attrs, RTA_OIF).and_then(ne32) else {
        return Ok(None);
    };
    let family = header[0];
    let unspecified = match family {
        2 => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        10 => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        _ => return Ok(None),
    };
    let addr = nl::find(&attrs, RTA_DST)
        .and_then(|bytes| ip_from(family, bytes))
        .unwrap_or(unspecified);
    let Some(destination) = IpNet::new(addr, header[1]) else {
        return Ok(None);
    };
    Ok(Some((
        oif,
        Route {
            destination,
            table: nl::find(&attrs, RTA_TABLE)
                .and_then(ne32)
                .unwrap_or_else(|| u32::from(header[4])),
            protocol: header[5],
            scope: header[6],
            kind: header[7],
        },
    )))
}

/// Parses one `RTM_NEWROUTE` reply to a single-destination `RTM_GETROUTE` lookup (`ip route get`),
/// returning its output interface (`RTA_OIF`) and preferred source (`RTA_PREFSRC`) for usable
/// unicast routes (`RTN_UNICAST`).
pub(crate) fn parse_endpoint_route(payload: &[u8]) -> Result<Option<EndpointRoute>, &'static str> {
    let header = payload.get(..12).ok_or("short rtmsg")?;
    let family = header[0];
    let kind = header[7];
    if kind != super::kernel::RTN_UNICAST {
        return Ok(None);
    }
    let attrs = nl::attrs(&payload[12..])?;
    let Some(out_interface) = nl::find(&attrs, RTA_OIF).and_then(ne32) else {
        return Ok(None);
    };
    let source_ip = nl::find(&attrs, RTA_PREFSRC).and_then(|bytes| ip_from(family, bytes));
    Ok(Some(EndpointRoute {
        out_interface,
        source_ip,
    }))
}

// --------------------------------------------------------------------------------------------------------------------
// generic netlink: the `wireguard` family

/// `CTRL_CMD_GETFAMILY` by name.
pub(crate) fn get_family(seq: u32, name: &str) -> Zeroizing<Vec<u8>> {
    let mut r = Request::new(
        GENL_ID_CTRL,
        nl::F_REQUEST | nl::F_ACK,
        seq,
        &[CTRL_CMD_GETFAMILY, 1, 0, 0],
        64,
    );
    r.string(CTRL_ATTR_FAMILY_NAME, name);
    r.finish()
}

/// The family id of a `CTRL_CMD_GETFAMILY` answer, after its `genlmsghdr`.
pub(crate) fn parse_family(payload: &[u8]) -> Option<u16> {
    let attrs = nl::attrs(payload.get(4..)?).ok()?;
    nl::find(&attrs, CTRL_ATTR_FAMILY_ID).and_then(ne16)
}

/// `WG_CMD_GET_DEVICE`, a dump by name.
pub(crate) fn get_device(seq: u32, family: u16, name: &str) -> Zeroizing<Vec<u8>> {
    let mut r = Request::new(
        family,
        nl::F_REQUEST | nl::F_DUMP,
        seq,
        &[WG_CMD_GET_DEVICE, WG_GENL_VERSION, 0, 0],
        64,
    );
    r.string(WGDEVICE_A_IFNAME, name);
    r.finish()
}

/// A `sockaddr_in` or `sockaddr_in6`: family (host order), port (network order), then the address.
pub(crate) fn sockaddr(endpoint: SocketAddr) -> Vec<u8> {
    match endpoint {
        SocketAddr::V4(v4) => {
            let mut out = vec![0u8; 16];
            out[..2].copy_from_slice(&2u16.to_ne_bytes());
            out[2..4].copy_from_slice(&v4.port().to_be_bytes());
            out[4..8].copy_from_slice(&v4.ip().octets());
            out
        }
        SocketAddr::V6(v6) => {
            let mut out = vec![0u8; 28];
            out[..2].copy_from_slice(&10u16.to_ne_bytes());
            out[2..4].copy_from_slice(&v6.port().to_be_bytes());
            out[4..8].copy_from_slice(&v6.flowinfo().to_be_bytes());
            out[8..24].copy_from_slice(&v6.ip().octets());
            out[24..28].copy_from_slice(&v6.scope_id().to_ne_bytes());
            out
        }
    }
}

pub(crate) fn parse_sockaddr(value: &[u8]) -> Option<SocketAddr> {
    let family = ne16(value)?;
    let port = u16::from_be_bytes(value.get(2..4)?.try_into().ok()?);
    match family {
        2 => {
            let ip = Ipv4Addr::from(<[u8; 4]>::try_from(value.get(4..8)?).ok()?);
            Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
        }
        10 => {
            let flowinfo = u32::from_be_bytes(value.get(4..8)?.try_into().ok()?);
            let ip = Ipv6Addr::from(<[u8; 16]>::try_from(value.get(8..24)?).ok()?);
            let scope = ne32(value.get(24..28)?)?;
            Some(SocketAddr::V6(SocketAddrV6::new(ip, port, flowinfo, scope)))
        }
        _ => None,
    }
}

/// The nested attributes of one allowed IP, without the nest header.
fn allowed_ip_body(net: &IpNet) -> Vec<u8> {
    let mut r = Request::new(0, 0, 0, &[], 64);
    r.u16(WGALLOWEDIP_A_FAMILY, u16::from(net.family()));
    r.attr(WGALLOWEDIP_A_IPADDR, &ip_bytes(net.addr));
    r.attr(WGALLOWEDIP_A_CIDR_MASK, &[net.prefix]);
    r.finish()[HEADER..].to_vec()
}

/// One peer fragment: the nested attributes of a peer entry, without the nest header. Zeroed on drop, since the first
/// fragment of a peer may hold its preshared key.
fn peer_fragment(peer: &PeerConfig, first: bool, ips: &[Vec<u8>]) -> Zeroizing<Vec<u8>> {
    let capacity = 256 + ips.iter().map(|ip| ip.len() + 4).sum::<usize>();
    let mut r = Request::new(0, 0, 0, &[], capacity);
    r.attr(WGPEER_A_PUBLIC_KEY, &peer.public_key);
    let mut flags = 0;
    if peer.remove {
        flags |= WGPEER_F_REMOVE_ME;
    }
    if !first || peer.update_only {
        // A continuation only adds allowed IPs to the peer its first fragment made.
        flags |= WGPEER_F_UPDATE_ONLY;
    }
    if first && peer.replace_allowed_ips && !peer.remove {
        flags |= WGPEER_F_REPLACE_ALLOWEDIPS;
    }
    r.u32(WGPEER_A_FLAGS, flags);
    if first && !peer.remove {
        if let Some(psk) = &peer.preshared_key {
            r.attr(WGPEER_A_PRESHARED_KEY, &psk[..]);
        }
        if let Some(endpoint) = peer.endpoint {
            r.attr(WGPEER_A_ENDPOINT, &sockaddr(endpoint));
        }
        if let Some(keepalive) = peer.keepalive {
            r.u16(WGPEER_A_PERSISTENT_KEEPALIVE_INTERVAL, keepalive);
        }
    }
    if !ips.is_empty() {
        r.open(WGPEER_A_ALLOWEDIPS);
        for ip in ips {
            r.attr(nl::NLA_F_NESTED, ip);
        }
        r.close();
    }
    let all = r.finish();
    Zeroizing::new(all[HEADER..].to_vec())
}

/// The peer fragments of a change: each peer as one entry, or several when its allowed IPs do not fit `budget`; the
/// continuations carry only the key and more allowed IPs, after the first fragment replaced the list.
fn fragments(config: &DeviceConfig, budget: usize) -> Vec<Zeroizing<Vec<u8>>> {
    let mut out = Vec::new();
    for peer in &config.peers {
        let ips: Vec<Vec<u8>> = if peer.remove {
            Vec::new()
        } else {
            peer.allowed_ips.iter().map(allowed_ip_body).collect()
        };
        let mut first = true;
        let mut start = 0;
        loop {
            // Room for the key, flags, preshared key, endpoint, keepalive and the nest headers.
            let mut size = 160;
            let mut end = start;
            while end < ips.len() && size + ips[end].len() + 4 <= budget {
                size += ips[end].len() + 4;
                end += 1;
            }
            if end == start && start < ips.len() {
                end += 1;
            }
            out.push(peer_fragment(peer, first, &ips[start..end]));
            first = false;
            start = end;
            if start >= ips.len() {
                break;
            }
        }
    }
    out
}

/// The `WG_CMD_SET_DEVICE` messages of one change, numbered from `seq`. The first carries the private key and the
/// listen port; each carries as many peer fragments as fit `budget`.
pub(crate) fn set_device(
    seq: u32,
    family: u16,
    name: &str,
    config: &DeviceConfig,
    budget: usize,
) -> Vec<Zeroizing<Vec<u8>>> {
    let fragments = fragments(config, budget.saturating_sub(64));
    let mut out = Vec::new();
    let mut next = fragments.iter().peekable();
    let mut seq = seq;
    loop {
        let first = out.is_empty();
        let mut r = Request::new(
            family,
            nl::F_REQUEST | nl::F_ACK,
            seq,
            &[WG_CMD_SET_DEVICE, WG_GENL_VERSION, 0, 0],
            budget * 2 + 256,
        );
        r.string(WGDEVICE_A_IFNAME, name);
        if first {
            r.attr(WGDEVICE_A_PRIVATE_KEY, &config.private_key[..]);
            if let Some(port) = config.listen_port {
                r.u16(WGDEVICE_A_LISTEN_PORT, port);
            }
        }
        if next.peek().is_some() {
            r.open(WGDEVICE_A_PEERS);
            let mut any = false;
            while let Some(fragment) = next.peek() {
                if any && r.len() + fragment.len() + 4 > budget {
                    break;
                }
                r.attr(nl::NLA_F_NESTED, fragment);
                any = true;
                next.next();
            }
            r.close();
        }
        out.push(r.finish());
        seq = seq.wrapping_add(1);
        if next.peek().is_none() {
            break;
        }
    }
    out
}

fn key(value: &[u8]) -> Option<Key> {
    let key: Key = value.try_into().ok()?;
    key.iter().any(|&b| b != 0).then_some(key)
}

fn allowed_ip(value: &[u8]) -> Result<Option<IpNet>, &'static str> {
    let attrs = nl::attrs(value)?;
    let family = nl::find(&attrs, WGALLOWEDIP_A_FAMILY)
        .and_then(ne16)
        .and_then(|f| u8::try_from(f).ok());
    let mask = nl::find(&attrs, WGALLOWEDIP_A_CIDR_MASK).and_then(|v| v.first().copied());
    Ok(family
        .zip(nl::find(&attrs, WGALLOWEDIP_A_IPADDR))
        .and_then(|(family, bytes)| ip_from(family, bytes))
        .zip(mask)
        .and_then(|(addr, mask)| IpNet::new(addr, mask)))
}

/// The device from the payloads of one `WG_CMD_GET_DEVICE` dump, after their `genlmsghdr`. A large device spans
/// several messages and a peer may continue in the next one, so peers merge by public key. The private and preshared
/// keys are only checked for presence, never copied.
pub(crate) fn parse_device<P: AsRef<[u8]>>(payloads: &[P]) -> Result<DeviceState, &'static str> {
    let mut device = DeviceState::default();
    let mut allowed = 0usize;
    for payload in payloads {
        let attrs = nl::attrs(payload.as_ref())?;
        if let Some(value) = nl::find(&attrs, WGDEVICE_A_PRIVATE_KEY) {
            device.has_private_key = value.len() == 32 && value.iter().any(|&b| b != 0);
        }
        if let Some(value) = nl::find(&attrs, WGDEVICE_A_PUBLIC_KEY) {
            device.public_key = key(value);
        }
        if let Some(value) = nl::find(&attrs, WGDEVICE_A_LISTEN_PORT) {
            device.listen_port = ne16(value).unwrap_or(0);
        }
        if let Some(value) = nl::find(&attrs, WGDEVICE_A_FWMARK) {
            device.fwmark = ne32(value).unwrap_or(0);
        }
        let Some(list) = nl::find(&attrs, WGDEVICE_A_PEERS) else {
            continue;
        };
        for (_, entry) in nl::attrs(list)? {
            let attrs = nl::attrs(entry)?;
            let public_key = nl::find(&attrs, WGPEER_A_PUBLIC_KEY)
                .and_then(key)
                .ok_or("WireGuard peer without a public key")?;
            let index = match device.peers.iter().position(|p| p.public_key == public_key) {
                Some(index) => index,
                None => {
                    device.peers.push(PeerState {
                        public_key,
                        ..PeerState::default()
                    });
                    device.peers.len() - 1
                }
            };
            let peer = &mut device.peers[index];
            if let Some(value) = nl::find(&attrs, WGPEER_A_PRESHARED_KEY) {
                peer.has_preshared_key = value.iter().any(|&b| b != 0);
            }
            if let Some(value) = nl::find(&attrs, WGPEER_A_ENDPOINT) {
                peer.endpoint = parse_sockaddr(value);
            }
            if let Some(value) = nl::find(&attrs, WGPEER_A_PERSISTENT_KEEPALIVE_INTERVAL) {
                peer.keepalive = ne16(value).unwrap_or(0);
            }
            if let Some(value) = nl::find(&attrs, WGPEER_A_LAST_HANDSHAKE_TIME) {
                // `struct __kernel_timespec`: two i64.
                let seconds = value
                    .get(..8)
                    .and_then(|v| v.try_into().ok())
                    .map(i64::from_ne_bytes)
                    .unwrap_or(0);
                let nanos = value
                    .get(8..16)
                    .and_then(|v| v.try_into().ok())
                    .map(i64::from_ne_bytes)
                    .unwrap_or(0);
                peer.last_handshake = (seconds > 0 || nanos > 0).then(|| {
                    Duration::new(
                        u64::try_from(seconds).unwrap_or(0),
                        u32::try_from(nanos).unwrap_or(0).min(999_999_999),
                    )
                });
            }
            if let Some(value) = nl::find(&attrs, WGPEER_A_RX_BYTES) {
                peer.rx_bytes = ne64(value).unwrap_or(0);
            }
            if let Some(value) = nl::find(&attrs, WGPEER_A_TX_BYTES) {
                peer.tx_bytes = ne64(value).unwrap_or(0);
            }
            if let Some(ips) = nl::find(&attrs, WGPEER_A_ALLOWEDIPS) {
                for (_, ip) in nl::attrs(ips)? {
                    peer.allowed_ips.extend(allowed_ip(ip)?);
                    allowed += 1;
                }
            }
            if device.peers.len() > 65_536 || allowed > 1 << 20 {
                return Err("WireGuard device too large");
            }
        }
    }
    for peer in &mut device.peers {
        peer.allowed_ips.sort();
    }
    device.peers.sort_by_key(|peer| peer.public_key);
    Ok(device)
}

// --------------------------------------------------------------------------------------------------------------------
// The kernel side.

static SEQ: AtomicU32 = AtomicU32::new(0x5747_0000);

fn seq() -> u32 {
    SEQ.fetch_add(16, Ordering::Relaxed)
}

/// One message of an answer: its type and payload, zeroed on drop (a device answer holds the private key).
type Answer = (u16, Zeroizing<Vec<u8>>);

const DUMP_INTR: u16 = 0x10;

/// Sends one request and reads its answers until the acknowledgement or the end of the dump. An error answer becomes
/// its errno; an interrupted dump becomes `ErrorKind::Interrupted`.
fn exchange(socket: &nl::Socket, request: &[u8]) -> io::Result<Vec<Answer>> {
    let seq = request
        .get(8..12)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u32::from_ne_bytes);
    socket.send(request)?;
    let mut out = Vec::new();
    let mut recv = Zeroizing::new(vec![0u8; 1 << 18]);
    loop {
        let n = socket.recv(&mut recv)?;
        if n == recv.len() {
            return Err(io::Error::other(
                "netlink datagram filled the receive buffer",
            ));
        }
        let messages = nl::messages(&recv[..n]).map_err(io::Error::other)?;
        for message in messages {
            if message.seq != seq {
                continue;
            }
            if message.flags & DUMP_INTR != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "interrupted netlink dump",
                ));
            }
            match message.kind {
                nl::NLMSG_DONE => {
                    let errno = message
                        .payload
                        .get(..4)
                        .and_then(|b| b.try_into().ok())
                        .map_or(0, i32::from_ne_bytes);
                    return if errno == 0 {
                        Ok(out)
                    } else {
                        Err(io::Error::from_raw_os_error(-errno))
                    };
                }
                nl::NLMSG_ERROR => {
                    let (code, _) = nl::error(message.payload).unwrap_or((-libc::EIO, 0));
                    return if code == 0 {
                        Ok(out)
                    } else {
                        Err(io::Error::from_raw_os_error(-code))
                    };
                }
                kind => out.push((kind, Zeroizing::new(message.payload.to_vec()))),
            }
        }
    }
}

fn request(protocol: i32, request: &[u8]) -> io::Result<Vec<Answer>> {
    let socket = nl::Socket::open(protocol)?;
    exchange(&socket, request)
}

/// A dump, retried when the kernel's records changed during it.
fn dump_all(protocol: i32, build: impl Fn(u32) -> Zeroizing<Vec<u8>>) -> io::Result<Vec<Answer>> {
    let mut tries = 0;
    loop {
        match request(protocol, &build(seq())) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted && tries < 5 => tries += 1,
            other => return other,
        }
    }
}

fn missing(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENODEV | libc::ENOENT))
}

fn malformed(error: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// The Linux kernel over netlink.
#[derive(Debug, Default, Clone, Copy)]
pub struct Netlink;

impl Netlink {
    fn family(self) -> io::Result<Option<u16>> {
        match request(NETLINK_GENERIC, &get_family(seq(), "wireguard")) {
            Ok(answers) => Ok(answers.iter().find_map(|(_, p)| parse_family(p))),
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// One rtnetlink change; the error keeps its errno.
    fn route_change(message: &[u8]) -> io::Result<()> {
        request(NETLINK_ROUTE, message).map(|_| ())
    }
}

impl KernelWg for Netlink {
    fn link(&self, name: &str) -> io::Result<Option<Link>> {
        match request(NETLINK_ROUTE, &get_link(seq(), name)) {
            Ok(answers) => {
                for (kind, payload) in &answers {
                    if *kind == RTM_NEWLINK {
                        let (found, link) = parse_link(payload).map_err(malformed)?;
                        if found == name {
                            return Ok(Some(link));
                        }
                    }
                }
                Ok(None)
            }
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn create_wireguard(&self, name: &str, mtu: u32) -> io::Result<()> {
        Self::route_change(&new_wireguard_link(seq(), name, mtu))
    }

    fn set_up(&self, index: u32) -> io::Result<()> {
        Self::route_change(&set_link_up(seq(), index))
    }

    fn delete_link(&self, index: u32) -> io::Result<()> {
        match Self::route_change(&delete_link(seq(), index)) {
            Err(error) if missing(&error) => Ok(()),
            other => other,
        }
    }

    fn addresses(&self, index: u32) -> io::Result<Vec<IpNet>> {
        let answers = dump_all(NETLINK_ROUTE, |seq| dump(seq, RTM_GETADDR, 8))?;
        let mut out = Vec::new();
        for (kind, payload) in &answers {
            if *kind == RTM_NEWADDR
                && let Some((owner, net)) = parse_address(payload).map_err(malformed)?
                && owner == index
            {
                out.push(net);
            }
        }
        out.sort();
        Ok(out)
    }

    fn add_address(&self, index: u32, net: IpNet) -> io::Result<()> {
        match Self::route_change(&address(seq(), RTM_NEWADDR, index, net)) {
            Err(error) if error.raw_os_error() == Some(libc::EEXIST) => Ok(()),
            other => other,
        }
    }

    fn delete_address(&self, index: u32, net: IpNet) -> io::Result<()> {
        match Self::route_change(&address(seq(), RTM_DELADDR, index, net)) {
            Err(error) if matches!(error.raw_os_error(), Some(libc::EADDRNOTAVAIL)) => Ok(()),
            other => other,
        }
    }

    fn address_owner(&self, ip: IpAddr, except: &str) -> io::Result<Option<String>> {
        let answers = dump_all(NETLINK_ROUTE, |seq| dump(seq, RTM_GETADDR, 8))?;
        let mut owners = Vec::new();
        for (kind, payload) in &answers {
            if *kind == RTM_NEWADDR
                && let Some((index, net)) = parse_address(payload).map_err(malformed)?
                && net.addr == ip
            {
                owners.push(index);
            }
        }
        if owners.is_empty() {
            return Ok(None);
        }
        let links = dump_all(NETLINK_ROUTE, |seq| dump(seq, RTM_GETLINK, 16))?;
        for (kind, payload) in &links {
            if *kind == RTM_NEWLINK {
                let (name, link) = parse_link(payload).map_err(malformed)?;
                if name != except && owners.contains(&link.index) {
                    return Ok(Some(name));
                }
            }
        }
        Ok(None)
    }

    fn routes(&self, index: u32) -> io::Result<Vec<Route>> {
        let answers = dump_all(NETLINK_ROUTE, |seq| dump(seq, RTM_GETROUTE, 12))?;
        let mut out = Vec::new();
        for (kind, payload) in &answers {
            if *kind == RTM_NEWROUTE
                && let Some((oif, route)) = parse_route(payload).map_err(malformed)?
                && oif == index
                && route.table == super::kernel::RT_TABLE_MAIN
            {
                out.push(route);
            }
        }
        out.sort();
        Ok(out)
    }

    fn add_route(&self, index: u32, r: &Route) -> io::Result<()> {
        Self::route_change(&route(seq(), RTM_NEWROUTE, index, r))
    }

    fn delete_route(&self, index: u32, r: &Route) -> io::Result<()> {
        match Self::route_change(&route(seq(), RTM_DELROUTE, index, r)) {
            Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
            other => other,
        }
    }

    fn endpoint_route(&self, dst: IpAddr) -> io::Result<Option<EndpointRoute>> {
        match request(NETLINK_ROUTE, &get_route(seq(), dst)) {
            Ok(answers) => {
                for (kind, payload) in &answers {
                    if *kind == RTM_NEWROUTE {
                        return parse_endpoint_route(payload).map_err(malformed);
                    }
                }
                Ok(None)
            }
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENETUNREACH | libc::EHOSTUNREACH | libc::ENETDOWN | libc::ESRCH)
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn device(&self, name: &str) -> io::Result<Option<DeviceState>> {
        let Some(family) = self.family()? else {
            return Ok(None);
        };
        let answers = match dump_all(NETLINK_GENERIC, |seq| get_device(seq, family, name)) {
            Ok(answers) => answers,
            Err(error) if missing(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        // Parsed in place after each `genlmsghdr`; `answers` zeroes every payload when it drops.
        let payloads: Vec<&[u8]> = answers.iter().filter_map(|(_, p)| p.get(4..)).collect();
        parse_device(&payloads).map(Some).map_err(malformed)
    }

    fn configure(&self, name: &str, config: &DeviceConfig) -> io::Result<()> {
        let family = self.family()?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "the kernel has no wireguard netlink family",
            )
        })?;
        let socket = nl::Socket::open(NETLINK_GENERIC)?;
        for message in set_device(seq(), family, name, config, SET_DEVICE_BUDGET) {
            exchange(&socket, &message)?;
        }
        Ok(())
    }
}

/// Whether a raw `NETLINK_ROUTE` multicast datagram carries an IPv4 address or unicast main-table
/// route change on an interface other than `ignore_ifindex` (such as the WireGuard interface itself).
pub(crate) fn is_relevant_network_event(buf: &[u8], ignore_ifindex: Option<u32>) -> bool {
    let Ok(messages) = nl::messages(buf) else {
        return false;
    };
    messages.into_iter().any(|msg| match msg.kind {
        RTM_NEWADDR | RTM_DELADDR => {
            let Some(header) = msg.payload.get(..8) else {
                return false;
            };
            let family = header[0];
            let scope = header[3];
            let Some(ifindex) = ne32(&header[4..8]) else {
                return false;
            };
            family == 2 && scope != RT_SCOPE_HOST && ignore_ifindex != Some(ifindex)
        }
        RTM_NEWROUTE | RTM_DELROUTE => {
            let Some(header) = msg.payload.get(..12) else {
                return false;
            };
            let family = header[0];
            let kind = header[7];
            if family != 2 || kind != super::kernel::RTN_UNICAST {
                return false;
            }
            let Ok(attrs) = nl::attrs(&msg.payload[12..]) else {
                return false;
            };
            let table = nl::find(&attrs, RTA_TABLE)
                .and_then(ne32)
                .unwrap_or_else(|| u32::from(header[4]));
            if table != super::kernel::RT_TABLE_MAIN {
                return false;
            }
            let oif = nl::find(&attrs, RTA_OIF).and_then(ne32);
            oif.is_none() || oif != ignore_ifindex
        }
        _ => false,
    })
}

/// Non-blocking `NETLINK_ROUTE` multicast subscriber for `RTNLGRP_IPV4_IFADDR` and `RTNLGRP_IPV4_ROUTE`.
///
/// Wraps an [`OwnedFd`] implementing [`AsRawFd`] so an async runtime can wait on it without polling.
#[derive(Debug)]
pub struct RouteMonitor(OwnedFd);

impl RouteMonitor {
    /// Opens a non-blocking `NETLINK_ROUTE` socket subscribed to `RTNLGRP_IPV4_IFADDR` and
    /// `RTNLGRP_IPV4_ROUTE`.
    pub fn open() -> io::Result<Self> {
        // SAFETY: plain socket(2) call; the returned descriptor is checked before use.
        let fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
                NETLINK_ROUTE,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is a fresh descriptor owned exclusively by this value.
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };

        // SAFETY: `sockaddr_nl` is plain data; zeroed padding and `nl_pid = 0` let the kernel pick a port id.
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = u16::try_from(libc::AF_NETLINK).expect("AF_NETLINK fits u16");
        // SAFETY: `addr` is initialized and lives across `bind(2)`.
        let rc = unsafe {
            libc::bind(
                owned.as_raw_fd(),
                std::ptr::from_ref(&addr).cast(),
                libc::socklen_t::try_from(size_of::<libc::sockaddr_nl>()).expect("small"),
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }

        for group in [RTNLGRP_IPV4_IFADDR, RTNLGRP_IPV4_ROUTE] {
            // SAFETY: `group` is a live `u32` of `size_of::<u32>()` bytes.
            let rc = unsafe {
                libc::setsockopt(
                    owned.as_raw_fd(),
                    SOL_NETLINK,
                    NETLINK_ADD_MEMBERSHIP,
                    std::ptr::from_ref(&group).cast(),
                    libc::socklen_t::try_from(size_of::<u32>()).expect("small"),
                )
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self(owned))
    }

    /// Reads one pending netlink datagram without blocking and reports whether it carried a relevant
    /// IPv4 address or route event.
    ///
    /// Returns `Err(ErrorKind::WouldBlock)` when no datagram is queued. An `ENOBUFS` kernel queue
    /// overflow is reported as `Ok(true)` so callers re-check LAN reachability.
    pub fn recv_relevant(&self, ignore_ifindex: Option<u32>) -> io::Result<bool> {
        let mut buf = [0u8; 16 * 1024];
        // SAFETY: `buf` is live and writable for its full length.
        let n = unsafe {
            libc::recv(
                self.0.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOBUFS) {
                return Ok(true);
            }
            return Err(err);
        }
        let n = usize::try_from(n).unwrap_or(0);
        Ok(is_relevant_network_event(&buf[..n], ignore_ifindex))
    }
}

impl AsFd for RouteMonitor {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl AsRawFd for RouteMonitor {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

#[cfg(test)]
#[path = "netlink_tests.rs"]
mod tests;
