//! Round trips of the netlink wire format: each request this client writes is read back with the same reader the
//! answers go through, and the device answers are built the way the kernel writes them.

use super::*;
use crate::kernel::{RT_SCOPE_LINK, RT_TABLE_MAIN, RTN_UNICAST, RTPROT_BOOT};

fn net(text: &str) -> IpNet {
    text.parse().unwrap()
}

fn one(buf: &[u8]) -> (u16, u16, u32, Vec<u8>) {
    let messages = nl::messages(buf).unwrap();
    assert_eq!(messages.len(), 1);
    let m = &messages[0];
    (m.kind, m.flags, m.seq, m.payload.to_vec())
}

#[test]
fn a_new_wireguard_link_names_its_kind_and_mtu() {
    let (kind, flags, seq, payload) = one(&new_wireguard_link(7, "orbit", 1420));
    assert_eq!((kind, seq), (RTM_NEWLINK, 7));
    assert_eq!(
        flags,
        nl::F_REQUEST | nl::F_ACK | nl::F_CREATE | F_EXCL,
        "never replaces an existing link"
    );
    let (name, link) = parse_link(&payload).unwrap();
    assert_eq!(name, "orbit");
    assert_eq!(link.kind.as_deref(), Some("wireguard"));
    assert_eq!((link.mtu, link.up, link.index), (1420, false, 0));
}

#[test]
fn link_up_get_and_delete_address_the_link() {
    let (kind, _, _, payload) = one(&set_link_up(1, 9));
    assert_eq!(kind, RTM_NEWLINK);
    let (_, link) = parse_link(&payload).unwrap();
    assert_eq!((link.index, link.up), (9, true));
    assert_eq!(&payload[12..16], &1u32.to_ne_bytes(), "only IFF_UP changes");

    let (kind, flags, _, payload) = one(&get_link(2, "orbit-alt"));
    assert_eq!((kind, flags), (RTM_GETLINK, nl::F_REQUEST | nl::F_ACK));
    assert_eq!(parse_link(&payload).unwrap().0, "orbit-alt");

    let (kind, _, _, payload) = one(&delete_link(3, 9));
    assert_eq!(kind, RTM_DELLINK);
    assert_eq!(parse_link(&payload).unwrap().1.index, 9);
}

#[test]
fn addresses_round_trip_for_both_families() {
    for (text, kind) in [
        ("10.6.0.5/24", RTM_NEWADDR),
        ("fd00:6::5/64", RTM_NEWADDR),
        ("10.6.0.1/24", RTM_DELADDR),
    ] {
        let (k, flags, _, payload) = one(&address(4, kind, 12, net(text)));
        assert_eq!(k, kind);
        assert_eq!(flags & nl::F_CREATE != 0, kind == RTM_NEWADDR);
        assert_eq!(parse_address(&payload).unwrap(), Some((12, net(text))));
    }
}

#[test]
fn routes_round_trip_with_table_protocol_and_scope() {
    for text in ["10.9.0.0/16", "fd00:9::/48"] {
        let wanted = Route::orbit(net(text));
        let (kind, flags, _, payload) = one(&route(5, RTM_NEWROUTE, 12, &wanted));
        assert_eq!(kind, RTM_NEWROUTE);
        assert_eq!(flags & F_EXCL, F_EXCL, "never clobbers an existing route");
        let (oif, read) = parse_route(&payload).unwrap().unwrap();
        assert_eq!(oif, 12);
        assert_eq!(read, wanted);
        assert_eq!(
            (read.table, read.protocol, read.scope, read.kind),
            (RT_TABLE_MAIN, RTPROT_BOOT, RT_SCOPE_LINK, RTN_UNICAST)
        );
    }
    let (kind, _, _, payload) = one(&route(
        6,
        RTM_DELROUTE,
        3,
        &Route::orbit(net("10.9.1.7/16")),
    ));
    assert_eq!(kind, RTM_DELROUTE);
    assert_eq!(
        parse_route(&payload).unwrap().unwrap().1.destination,
        net("10.9.0.0/16"),
        "routes name their network"
    );
}

#[test]
fn the_family_request_and_answer() {
    let (kind, _, _, payload) = one(&get_family(1, "wireguard"));
    assert_eq!(kind, 0x10);
    assert_eq!(payload[0], 3, "CTRL_CMD_GETFAMILY");
    let attrs = nl::attrs(&payload[4..]).unwrap();
    assert_eq!(nl::find(&attrs, 2), Some(&b"wireguard\0"[..]));

    let mut answer = Request::new(0x10, 0, 1, &[1, 2, 0, 0], 64);
    answer.u16(1, 0x23);
    answer.string(2, "wireguard");
    let (_, _, _, payload) = one(&answer.finish());
    assert_eq!(parse_family(&payload), Some(0x23));
}

fn k(byte: u8) -> Key {
    [byte; 32]
}

/// Reads `WG_CMD_SET_DEVICE` messages back into the change they carry, merging the continuations of a split peer, as
/// the kernel applies them.
fn decode_set_device(messages: &[Zeroizing<Vec<u8>>]) -> (String, DeviceConfig, usize) {
    let mut name = String::new();
    let mut config = DeviceConfig {
        private_key: Zeroizing::new([0; 32]),
        listen_port: None,
        peers: Vec::new(),
    };
    let mut keys = 0;
    for buf in messages {
        let (_, flags, _, payload) = one(buf);
        assert_eq!(flags, nl::F_REQUEST | nl::F_ACK);
        assert_eq!(payload[0], WG_CMD_SET_DEVICE);
        let attrs = nl::attrs(&payload[4..]).unwrap();
        name = nl::string(nl::find(&attrs, WGDEVICE_A_IFNAME).unwrap()).unwrap();
        if let Some(key) = nl::find(&attrs, WGDEVICE_A_PRIVATE_KEY) {
            config.private_key.copy_from_slice(key);
            keys += 1;
        }
        if let Some(port) = nl::find(&attrs, WGDEVICE_A_LISTEN_PORT) {
            config.listen_port = Some(u16::from_ne_bytes(port.try_into().unwrap()));
        }
        let Some(peers) = nl::find(&attrs, WGDEVICE_A_PEERS) else {
            continue;
        };
        for (_, entry) in nl::attrs(peers).unwrap() {
            let attrs = nl::attrs(entry).unwrap();
            let public_key: Key = nl::find(&attrs, WGPEER_A_PUBLIC_KEY)
                .unwrap()
                .try_into()
                .unwrap();
            let flags = u32::from_ne_bytes(
                nl::find(&attrs, WGPEER_A_FLAGS)
                    .unwrap()
                    .try_into()
                    .unwrap(),
            );
            let ips: Vec<IpNet> = nl::find(&attrs, WGPEER_A_ALLOWEDIPS)
                .map(|list| {
                    nl::attrs(list)
                        .unwrap()
                        .into_iter()
                        .map(|(_, ip)| allowed_ip(ip).unwrap().unwrap())
                        .collect()
                })
                .unwrap_or_default();
            let continuation = flags & WGPEER_F_UPDATE_ONLY != 0
                && flags & WGPEER_F_REPLACE_ALLOWEDIPS == 0
                && config
                    .peers
                    .last()
                    .is_some_and(|p| p.public_key == public_key);
            if continuation {
                config.peers.last_mut().unwrap().allowed_ips.extend(ips);
                continue;
            }
            config.peers.push(PeerConfig {
                public_key,
                remove: flags & WGPEER_F_REMOVE_ME != 0,
                update_only: flags & WGPEER_F_UPDATE_ONLY != 0,
                preshared_key: nl::find(&attrs, WGPEER_A_PRESHARED_KEY).map(|v| {
                    let mut key = Zeroizing::new([0u8; 32]);
                    key.copy_from_slice(v);
                    key
                }),
                endpoint: nl::find(&attrs, WGPEER_A_ENDPOINT).and_then(parse_sockaddr),
                keepalive: nl::find(&attrs, WGPEER_A_PERSISTENT_KEEPALIVE_INTERVAL)
                    .map(|v| u16::from_ne_bytes(v.try_into().unwrap())),
                replace_allowed_ips: flags & WGPEER_F_REPLACE_ALLOWEDIPS != 0,
                allowed_ips: ips,
            });
        }
    }
    (name, config, keys)
}

fn sample() -> DeviceConfig {
    DeviceConfig {
        private_key: Zeroizing::new(k(0x11)),
        listen_port: Some(51820),
        peers: vec![
            PeerConfig {
                public_key: k(0x21),
                preshared_key: Some(Zeroizing::new(k(0x31))),
                endpoint: Some("192.0.2.9:51820".parse().unwrap()),
                keepalive: Some(25),
                replace_allowed_ips: true,
                allowed_ips: vec![net("10.6.0.5/32"), net("10.9.0.0/16"), net("fd00:6::5/128")],
                ..PeerConfig::default()
            },
            PeerConfig {
                public_key: k(0x22),
                endpoint: Some("[2001:db8::9]:51821".parse().unwrap()),
                keepalive: Some(0),
                replace_allowed_ips: true,
                allowed_ips: vec![net("10.6.0.6/32")],
                ..PeerConfig::default()
            },
            PeerConfig {
                public_key: k(0x23),
                remove: true,
                ..PeerConfig::default()
            },
        ],
    }
}

#[test]
fn a_set_device_change_round_trips_keys_endpoints_allowed_ips_and_removal() {
    let config = sample();
    let messages = set_device(40, 0x23, "orbit", &config, SET_DEVICE_BUDGET);
    assert_eq!(messages.len(), 1);
    let (kind, _, seq, _) = one(&messages[0]);
    assert_eq!((kind, seq), (0x23, 40));
    let (name, read, keys) = decode_set_device(&messages);
    assert_eq!(name, "orbit");
    assert_eq!(keys, 1);
    assert_eq!(read, config, "{read:?}");
    assert!(read.peers[2].remove && read.peers[2].allowed_ips.is_empty());
}

#[test]
fn a_change_without_peers_still_carries_the_private_key() {
    let config = DeviceConfig {
        private_key: Zeroizing::new(k(0x44)),
        listen_port: None,
        peers: Vec::new(),
    };
    let messages = set_device(1, 0x23, "orbit", &config, SET_DEVICE_BUDGET);
    let (_, read, keys) = decode_set_device(&messages);
    assert_eq!(
        (keys, *read.private_key, read.listen_port),
        (1, k(0x44), None)
    );
}

#[test]
fn a_large_change_is_split_and_the_key_goes_only_in_the_first_message() {
    let mut config = sample();
    for i in 0..300u16 {
        let [hi, lo] = i.to_be_bytes();
        let mut key = k(0x50);
        key[0] = hi;
        key[1] = lo;
        config.peers.push(PeerConfig {
            public_key: key,
            replace_allowed_ips: true,
            allowed_ips: vec![net(&format!("10.7.{hi}.{lo}/32"))],
            ..PeerConfig::default()
        });
    }
    // One peer with more allowed IPs than fit one message.
    config.peers.push(PeerConfig {
        public_key: k(0x60),
        replace_allowed_ips: true,
        allowed_ips: (0..200u16)
            .map(|i| net(&format!("10.8.{}.0/24", i)))
            .collect(),
        ..PeerConfig::default()
    });
    let messages = set_device(100, 0x23, "orbit", &config, 2048);
    assert!(messages.len() > 10, "{} messages", messages.len());
    for (i, buf) in messages.iter().enumerate() {
        assert!(
            buf.len() <= 2048 + 256,
            "message {i} is {} bytes",
            buf.len()
        );
        let (_, _, seq, _) = one(buf);
        assert_eq!(seq, 100 + u32::try_from(i).unwrap());
    }
    let (_, read, keys) = decode_set_device(&messages);
    assert_eq!(keys, 1, "the private key is sent once");
    assert_eq!(read, config);
}

fn device_answer(build: impl FnOnce(&mut Request)) -> Vec<u8> {
    let mut r = Request::new(0x23, 0x2, 1, &[WG_CMD_GET_DEVICE, 1, 0, 0], 4096);
    build(&mut r);
    let (_, _, _, payload) = one(&r.finish());
    payload[4..].to_vec()
}

#[test]
fn a_device_answer_parses_peers_counters_and_never_copies_secret_keys() {
    let private = k(0x77);
    let public = crate::keys::public(&private);
    let mut handshake = 1_765_400_000i64.to_ne_bytes().to_vec();
    handshake.extend_from_slice(&5i64.to_ne_bytes());
    let first = device_answer(|r| {
        r.u32(WGDEVICE_A_IFINDEX, 9);
        r.string(WGDEVICE_A_IFNAME, "orbit");
        r.attr(WGDEVICE_A_PRIVATE_KEY, &private);
        r.attr(WGDEVICE_A_PUBLIC_KEY, &public);
        r.u16(WGDEVICE_A_LISTEN_PORT, 51820);
        r.u32(WGDEVICE_A_FWMARK, 0);
        r.open(WGDEVICE_A_PEERS);
        r.open(0);
        r.attr(WGPEER_A_PUBLIC_KEY, &k(0x21));
        r.attr(WGPEER_A_PRESHARED_KEY, &k(0x31));
        r.attr(
            WGPEER_A_ENDPOINT,
            &sockaddr("[2001:db8::9]:51821".parse().unwrap()),
        );
        r.u16(WGPEER_A_PERSISTENT_KEEPALIVE_INTERVAL, 25);
        r.attr(WGPEER_A_LAST_HANDSHAKE_TIME, &handshake);
        r.attr(WGPEER_A_RX_BYTES, &1234u64.to_ne_bytes());
        r.attr(WGPEER_A_TX_BYTES, &5678u64.to_ne_bytes());
        r.open(WGPEER_A_ALLOWEDIPS);
        r.attr(nl::NLA_F_NESTED, &allowed_ip_body(&net("10.6.0.5/32")));
        r.close();
        r.close();
        r.open(0);
        r.attr(WGPEER_A_PUBLIC_KEY, &k(0x22));
        r.attr(WGPEER_A_PRESHARED_KEY, &[0u8; 32]);
        r.attr(
            WGPEER_A_ENDPOINT,
            &sockaddr("192.0.2.9:51820".parse().unwrap()),
        );
        r.attr(WGPEER_A_LAST_HANDSHAKE_TIME, &[0u8; 16]);
        r.close();
        r.close();
    });
    // The kernel continues a large peer in the next message.
    let second = device_answer(|r| {
        r.u32(WGDEVICE_A_IFINDEX, 9);
        r.open(WGDEVICE_A_PEERS);
        r.open(0);
        r.attr(WGPEER_A_PUBLIC_KEY, &k(0x21));
        r.open(WGPEER_A_ALLOWEDIPS);
        r.attr(nl::NLA_F_NESTED, &allowed_ip_body(&net("fd00:6::/64")));
        r.attr(nl::NLA_F_NESTED, &allowed_ip_body(&net("10.9.0.0/16")));
        r.close();
        r.close();
        r.close();
    });
    let device = parse_device(&[first, second]).unwrap();
    let text = format!("{device:?}");
    assert!(
        !text.contains("119, 119, 119"),
        "no private key copy: {text}"
    );
    assert!(
        !text.contains("49, 49, 49"),
        "no preshared key copy: {text}"
    );
    assert!(device.has_private_key);
    assert_eq!(device.public_key, Some(public));
    assert_eq!(device.listen_port, 51820);
    assert_eq!(device.peers.len(), 2);
    let a = device.peer(&k(0x21)).unwrap();
    assert!(a.has_preshared_key);
    assert_eq!(a.endpoint, Some("[2001:db8::9]:51821".parse().unwrap()));
    assert_eq!(a.keepalive, 25);
    assert_eq!(a.last_handshake, Some(Duration::new(1_765_400_000, 5)));
    assert_eq!((a.rx_bytes, a.tx_bytes), (1234, 5678));
    assert_eq!(
        a.allowed_ips,
        vec![net("10.6.0.5/32"), net("10.9.0.0/16"), net("fd00:6::/64")]
    );
    let b = device.peer(&k(0x22)).unwrap();
    assert!(!b.has_preshared_key);
    assert_eq!(b.endpoint, Some("192.0.2.9:51820".parse().unwrap()));
    assert_eq!(b.last_handshake, None);
}

#[test]
fn a_device_without_a_private_key_says_so() {
    let answer = device_answer(|r| {
        r.attr(WGDEVICE_A_PRIVATE_KEY, &[0u8; 32]);
        r.u16(WGDEVICE_A_LISTEN_PORT, 0);
    });
    let device = parse_device(&[answer]).unwrap();
    assert!(!device.has_private_key);
    assert_eq!(device.public_key, None);
}

#[test]
fn malformed_answers_are_refused() {
    assert!(parse_link(&[0u8; 8]).is_err());
    assert!(parse_address(&[0u8; 4]).is_err());
    assert!(parse_route(&[0u8; 4]).is_err());
    let peerless = device_answer(|r| {
        r.open(WGDEVICE_A_PEERS);
        r.open(0);
        r.u32(WGPEER_A_FLAGS, 0);
        r.close();
        r.close();
    });
    assert!(parse_device(&[peerless]).is_err());
}

#[test]
fn sockaddrs_round_trip() {
    for text in ["192.0.2.1:1", "[2001:db8::1]:65535", "[fe80::1%3]:51820"] {
        let addr: SocketAddr = text.parse().unwrap();
        assert_eq!(parse_sockaddr(&sockaddr(addr)), Some(addr), "{text}");
    }
}

/// The real kernel, in a network namespace of its own: run it as root with
/// `unshare --net -- <test binary> --ignored --exact netlink::tests::the_real_kernel_applies_changes_in_place`.
/// It refuses to run outside a namespace that holds only `lo`.
#[test]
#[ignore = "needs root in an empty network namespace"]
fn the_real_kernel_applies_changes_in_place() {
    use crate::live::{self, Desired, Peer};

    let kernel = Netlink;
    let links = request(NETLINK_ROUTE, &dump(seq(), RTM_GETLINK, 16)).unwrap();
    let names: Vec<String> = links
        .iter()
        .filter(|(kind, _)| *kind == RTM_NEWLINK)
        .map(|(_, payload)| parse_link(payload).unwrap().0)
        .collect();
    assert_eq!(names, vec!["lo"], "run only in an empty network namespace");

    let name = "orbwgt0";
    let private = crate::keys::generate().unwrap();
    let public = crate::keys::public(&private);
    let peer = |byte: u8, ips: &[&str], endpoint: Option<&str>| Peer {
        public_key: crate::keys::public(&[byte; 32]),
        endpoint: endpoint.map(|e| e.parse().unwrap()).into_iter().collect(),
        keepalive: 25,
        allowed_ips: ips.iter().map(|ip| net(ip)).collect(),
    };
    let mut desired = Desired {
        addresses: vec![net("10.99.0.1/24"), net("fd00:99::1/64")],
        listen_port: Some(51999),
        peers: vec![
            peer(
                1,
                &["10.99.0.5/32", "10.98.0.0/16"],
                Some("192.0.2.9:51820"),
            ),
            peer(
                2,
                &["10.99.0.6/32", "fd00:99::6/128"],
                Some("[2001:db8::9]:51821"),
            ),
        ],
    };
    let applied = live::apply(&kernel, name, &private, &desired).unwrap();
    assert!(applied.created && applied.brought_up);
    let link = kernel.link(name).unwrap().unwrap();
    assert_eq!(link.kind.as_deref(), Some("wireguard"));
    assert!(link.up);
    let device = kernel.device(name).unwrap().unwrap();
    assert_eq!(device.public_key, Some(public));
    assert!(device.has_private_key);
    assert_eq!(device.listen_port, 51999);
    assert_eq!(device.peers.len(), 2);
    let first = device.peer(&desired.peers[0].public_key).unwrap();
    assert_eq!(first.endpoint, Some("192.0.2.9:51820".parse().unwrap()));
    assert_eq!(first.keepalive, 25);
    assert_eq!(
        first.allowed_ips,
        vec![net("10.98.0.0/16"), net("10.99.0.5/32")]
    );
    let second = device.peer(&desired.peers[1].public_key).unwrap();
    assert_eq!(
        second.endpoint,
        Some("[2001:db8::9]:51821".parse().unwrap())
    );
    let mut addresses = kernel.addresses(link.index).unwrap();
    addresses.retain(|a| !a.is_link_local());
    assert_eq!(addresses, vec![net("10.99.0.1/24"), net("fd00:99::1/64")]);
    let routes: Vec<IpNet> = kernel
        .routes(link.index)
        .unwrap()
        .into_iter()
        .filter(|r| r.protocol == crate::kernel::RTPROT_BOOT)
        .map(|r| r.destination)
        .collect();
    assert_eq!(routes, vec![net("10.98.0.0/16")]);

    // The same state again changes nothing.
    let again = live::apply(&kernel, name, &private, &desired).unwrap();
    assert_eq!((again.unchanged, again.created), (2, false));
    assert!(!again.addresses_changed() && again.routes_added.is_empty());

    // Drop a peer, move the address, change the other peer: the link and key stay.
    desired.peers.remove(1);
    desired.peers[0].allowed_ips = vec![net("10.99.0.5/32")];
    desired.addresses = vec![net("10.99.0.2/24")];
    let changed = live::apply(&kernel, name, &private, &desired).unwrap();
    assert_eq!(changed.removed.len(), 1);
    assert_eq!(changed.changed.len(), 1);
    // Removing the last IPv4 address flushed the link's routes already; none comes back.
    assert!(
        kernel
            .routes(link.index)
            .unwrap()
            .iter()
            .all(|r| r.protocol != crate::kernel::RTPROT_BOOT)
    );
    assert_eq!(kernel.link(name).unwrap().unwrap().index, link.index);
    let device = kernel.device(name).unwrap().unwrap();
    assert_eq!(device.public_key, Some(public), "the private key stays");
    assert_eq!(device.peers.len(), 1);
    let mut addresses = kernel.addresses(link.index).unwrap();
    addresses.retain(|a| !a.is_link_local());
    assert_eq!(addresses, vec![net("10.99.0.2/24")]);

    // A large change goes in several messages.
    desired.peers = (0..600u16)
        .map(|i| {
            let [hi, lo] = i.to_be_bytes();
            // Byte 0 loses its low bits to clamping, so the index goes in bytes 1 and 2.
            let mut key = [7u8; 32];
            key[1] = hi;
            key[2] = lo;
            Peer {
                public_key: crate::keys::public(&key),
                endpoint: Vec::new(),
                keepalive: 0,
                allowed_ips: vec![net(&format!("10.99.{}.{}/32", hi, lo.max(1)))],
            }
        })
        .collect();
    desired.peers.dedup_by_key(|p| p.allowed_ips.clone());
    desired.addresses = vec![net("10.99.0.2/16")];
    let big = live::apply(&kernel, name, &private, &desired).unwrap();
    assert_eq!(big.added.len(), desired.peers.len());
    assert_eq!(
        kernel.device(name).unwrap().unwrap().peers.len(),
        desired.peers.len()
    );
    assert_eq!(
        kernel.device(name).unwrap().unwrap().public_key,
        Some(public)
    );

    assert!(live::delete(&kernel, name).unwrap());
    assert!(kernel.link(name).unwrap().is_none());
    assert!(kernel.device(name).unwrap().is_none());
}

#[test]
fn network_event_filter_accepts_ipv4_addr_and_route_and_ignores_wireguard_and_host_scope() {
    let addr_msg = |kind: u16, family: u8, scope: u8, ifindex: u32| {
        let mut header = [0u8; 8];
        header[0] = family;
        header[1] = 24;
        header[3] = scope;
        header[4..8].copy_from_slice(&ifindex.to_ne_bytes());
        Request::new(kind, 0, 0, &header, 64).finish()
    };
    let route_msg = |kind: u16, family: u8, table: u8, rt_type: u8, oif: u32| {
        let header = [family, 24, 0, 0, table, 3, 253, rt_type, 0, 0, 0, 0];
        let mut req = Request::new(kind, 0, 0, &header, 64);
        req.u32(RTA_OIF, oif);
        req.finish()
    };

    // IPv4 address change on host NIC (index 2) is relevant; WireGuard (index 5) and loopback scope are ignored.
    assert!(is_relevant_network_event(
        &addr_msg(RTM_NEWADDR, 2, 0, 2),
        Some(5)
    ));
    assert!(is_relevant_network_event(
        &addr_msg(RTM_DELADDR, 2, 0, 2),
        Some(5)
    ));
    assert!(!is_relevant_network_event(
        &addr_msg(RTM_NEWADDR, 2, 0, 5),
        Some(5)
    ));
    assert!(!is_relevant_network_event(
        &addr_msg(RTM_NEWADDR, 2, RT_SCOPE_HOST, 1),
        Some(5)
    ));
    assert!(!is_relevant_network_event(
        &addr_msg(RTM_NEWADDR, 10, 0, 2),
        Some(5)
    ));

    // IPv4 main-table unicast route change on host NIC is relevant; WireGuard oif and local table are ignored.
    assert!(is_relevant_network_event(
        &route_msg(RTM_NEWROUTE, 2, 254, crate::kernel::RTN_UNICAST, 2),
        Some(5)
    ));
    assert!(is_relevant_network_event(
        &route_msg(RTM_DELROUTE, 2, 254, crate::kernel::RTN_UNICAST, 2),
        Some(5)
    ));
    assert!(!is_relevant_network_event(
        &route_msg(RTM_NEWROUTE, 2, 254, crate::kernel::RTN_UNICAST, 5),
        Some(5)
    ));
    assert!(!is_relevant_network_event(
        &route_msg(RTM_NEWROUTE, 2, 255, crate::kernel::RTN_UNICAST, 2),
        Some(5)
    ));
    assert!(!is_relevant_network_event(
        &route_msg(RTM_NEWROUTE, 2, 254, 2, 2),
        Some(5)
    ));
}

#[test]
fn endpoint_route_request_and_reply_round_trip() {
    use orbit_proto::lan_route::EndpointRoute;
    use std::net::Ipv4Addr;

    let dst = IpAddr::V4(Ipv4Addr::new(192, 168, 6, 20));
    let req = get_route(42, dst);
    let messages = nl::messages(&req).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].kind, RTM_GETROUTE);
    assert_eq!(messages[0].flags, nl::F_REQUEST | nl::F_ACK);
    assert_eq!(messages[0].payload[0], 2); // AF_INET
    assert_eq!(messages[0].payload[1], 32); // /32 destination lookup
    let req_attrs = nl::attrs(&messages[0].payload[12..]).unwrap();
    assert_eq!(nl::find(&req_attrs, RTA_DST), Some(&[192, 168, 6, 20][..]));

    // Unicast RTM_NEWROUTE answer with RTA_OIF and RTA_PREFSRC decodes cleanly.
    let header = [
        2u8,
        32,
        0,
        0,
        254,
        2,
        253,
        crate::kernel::RTN_UNICAST,
        0,
        0,
        0,
        0,
    ];
    let mut reply = Request::new(RTM_NEWROUTE, 0, 42, &header, 96);
    reply.u32(RTA_OIF, 7);
    reply.attr(RTA_PREFSRC, &[192, 168, 6, 10]);
    let raw = reply.finish();
    let msg = &nl::messages(&raw).unwrap()[0];
    assert_eq!(
        parse_endpoint_route(msg.payload).unwrap(),
        Some(EndpointRoute {
            out_interface: 7,
            source_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 6, 10))),
        })
    );

    // Unreachable / blackhole route type (e.g. RTN_UNREACHABLE = 7) returns None.
    let bad_header = [2u8, 32, 0, 0, 254, 2, 0, 7, 0, 0, 0, 0];
    let mut bad = Request::new(RTM_NEWROUTE, 0, 42, &bad_header, 64);
    bad.u32(RTA_OIF, 7);
    let raw_bad = bad.finish();
    assert_eq!(
        parse_endpoint_route(nl::messages(&raw_bad).unwrap()[0].payload).unwrap(),
        None
    );
}
