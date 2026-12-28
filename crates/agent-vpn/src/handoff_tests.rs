//! The WireGuard switch, fence and retirement against the sandbox of [`super::super::fixture`]. Fencing and retiring a
//! hub never touch the private DNS: `vpn/dns.json` stays byte for byte as `vpn.converge` wrote it.

use std::net::Ipv4Addr;

use orbit_proto::hub_switch::WireGuardHubPeer;
use serde_json::json;

use super::super::dns::ZoneFile;
use super::super::fixture::{Fixture, RESOLVED, other_public, public};
use super::super::{fence_hub, remove_hub, retire_hub, wireguard_up};
use super::*;

const OLD_HUB: &str = "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHA=";

fn key(c: char) -> String {
    format!("{}A=", c.to_string().repeat(42))
}

fn hub_input() -> hub::Input {
    hub::Input {
        address: "10.6.0.1/24".parse().unwrap(),
        listen_port: NonZeroU16::new(51820).unwrap(),
        peers: vec![
            hub::Peer {
                name: "beast".into(),
                public_key: key('E'),
                address: "10.6.0.5".parse().unwrap(),
            },
            hub::Peer {
                name: "sabre".into(),
                public_key: key('F'),
                address: "10.6.0.6".parse().unwrap(),
            },
        ],
        split_dns: None,
    }
}

fn make_hub(f: &Fixture) {
    hub::converge(&f.host, &hub_input(), || Ok(())).unwrap();
}

fn make_peer(f: &Fixture) {
    let input: peer::Input = serde_json::from_value(json!({
        "address": "10.6.0.5/24",
        "hub": {"public_key": OLD_HUB, "endpoint": "vpn.example.net:51820", "allowed_ips": "10.6.0.0/24"},
        "dns": {"server": "10.6.0.1", "domains": ["orbit"]},
    }))
    .unwrap();
    peer::converge(&f.host, &input, "digest".into()).unwrap();
}

/// The private DNS zone file, saved as `vpn.converge` saves it. Answers the zone file and its path.
fn private_dns(f: &Fixture) -> (ZoneFile, std::path::PathBuf) {
    let state = f.root.join("agent-state");
    let dns = ZoneFile::new(state.to_str().unwrap());
    dns.apply(
        serde_json::from_value(json!({
            "listen": "10.6.0.1",
            "zone": {"records": {"hub.orbit": "10.6.0.2"}, "suffixes": {}, "requesters": {}, "overrides": {}},
        }))
        .unwrap(),
    )
    .unwrap();
    let file = state.join("vpn").join("dns.json");
    assert!(file.is_file() && file == dns.path());
    (dns, file)
}

#[test]
fn fence_stops_the_listener_and_keeps_dns_json_byte_identical() {
    let f = Fixture::new("orbit");
    make_hub(&f);
    let (_dns, file) = private_dns(&f);
    let before = fs::read(&file).unwrap();
    let hub_file = snapshot(&f.host).unwrap();

    let out = fence_hub(&f.host).unwrap();
    assert_eq!(out["fenced"], true);
    assert_eq!(out["interface_deleted"], true);
    assert!(!f.kernel.exists("orbit"), "no peer reaches the listener");
    assert!(!f.unit_enabled("orbit-vpn@orbit.service"));
    assert!(!f.unit_active("orbit-vpn@orbit.service"));
    assert!(f.host.fence().exists());
    assert!(f.host.config().exists(), "the hub file stays until retired");
    assert_eq!(fs::read(&file).unwrap(), before, "vpn/dns.json untouched");

    // A replay changes nothing.
    assert_eq!(fence_hub(&f.host).unwrap()["replay"], true);
    // Nothing brings the fenced hub back: not a rollback to its file, not boot, not vpn.converge.
    assert_eq!(apply_switch(&f.host, &hub_file).unwrap_err(), FENCED);
    assert_eq!(wireguard_up(&f.host).unwrap_err(), FENCED);
    assert_eq!(
        hub::converge(&f.host, &hub_input(), || Ok(())).unwrap_err(),
        FENCED
    );
    assert!(!f.kernel.exists("orbit"));
    assert_eq!(fs::read(&file).unwrap(), before);
}

#[test]
fn fence_and_retire_keep_the_tunnel_of_a_former_hub_that_became_a_peer() {
    let f = Fixture::new("orbit");
    make_hub(&f);
    let hub_file = snapshot(&f.host).unwrap();
    let peer_file =
        render_peer_switch(&f.host, &hub_file, "203.0.113.9:51820", &other_public()).unwrap();
    let text = peer_file.config.as_deref().unwrap();
    assert!(text.contains("Address = 10.6.0.1/24\n"), "{text}");
    assert!(text.contains("AllowedIPs = 10.6.0.0/24\n"), "{text}");
    apply_switch(&f.host, &peer_file).unwrap();
    let (_dns, file) = private_dns(&f);
    let before = fs::read(&file).unwrap();

    let out = fence_hub(&f.host).unwrap();
    assert_eq!(out["hub_stopped"], false);
    assert!(f.kernel.is_up("orbit"), "the peer tunnel stays");
    assert_eq!(
        f.live_peers(),
        vec![(other_public(), "10.6.0.0/24".to_owned())]
    );
    assert_eq!(apply_switch(&f.host, &hub_file).unwrap_err(), FENCED);

    assert_eq!(retire_hub(&f.host).unwrap()["had_hub"], false);
    assert!(f.kernel.is_up("orbit"));
    assert!(f.host.config().exists());
    assert!(!f.exists("sysctl/90-orbit-wireguard-forwarding.conf"));
    assert_eq!(fs::read(&file).unwrap(), before, "vpn/dns.json untouched");
}

#[test]
fn retire_removes_the_hub_verified_and_keeps_dns_json_byte_identical() {
    let f = Fixture::new("orbit");
    make_hub(&f);
    let (_dns, file) = private_dns(&f);
    let before = fs::read(&file).unwrap();
    fence_hub(&f.host).unwrap();

    let out = retire_hub(&f.host).unwrap();
    assert_eq!(out["retired"], true);
    assert_eq!(out["had_hub"], true);
    assert!(!f.kernel.exists("orbit"));
    assert!(!f.host.config().exists());
    assert!(!f.exists("sysctl/90-orbit-wireguard-forwarding.conf"));
    assert!(!f.exists("systemd/orbit-vpn@orbit.service"));
    assert!(f.host.key().exists(), "the node keeps its key");
    assert!(f.host.fence().exists(), "a retired hub stays fenced");
    assert_eq!(fs::read(&file).unwrap(), before, "vpn/dns.json untouched");
    // Retiring again is a replay.
    assert_eq!(retire_hub(&f.host).unwrap()["had_hub"], false);
    assert_eq!(fs::read(&file).unwrap(), before);
}

#[test]
fn retire_fails_while_the_interface_is_still_there() {
    let f = Fixture::new("orbit");
    make_hub(&f);
    f.kernel.fail("delete_link");
    let err = retire_hub(&f.host).unwrap_err();
    assert_eq!(err, "vpn.hub_retire_incomplete: still present: interface");
    assert!(
        f.host.fence().exists(),
        "fenced before anything was removed"
    );
}

#[test]
fn retire_then_role_removal_clears_the_fence_and_preserves_dns() {
    let f = Fixture::new("orbit");
    make_hub(&f);
    let (dns, file) = private_dns(&f);
    retire_hub(&f.host).unwrap();
    assert!(file.exists());
    // The vpn role leaving the node lifts the fence; the private DNS is the dns role's and stays as it was.
    let out = remove_hub(&f.host, false).unwrap();
    assert!(out.get("dns_withdrawn").is_none(), "{out}");
    assert!(!f.host.fence().exists());
    assert!(file.exists(), "VPN removal preserves the saved zone");
    assert!(dns.saved().unwrap().is_some());
    make_hub(&f);
    assert!(f.kernel.exists("orbit"));
}

#[test]
fn switch_moves_a_peer_to_another_hub_and_back_without_the_network() {
    let f = Fixture::new("orbit");
    make_peer(&f);
    let prior = snapshot(&f.host).unwrap();
    assert!(!is_hub(&prior));
    let dns_marker = f.read("wireguard/orbit.dns-link");
    let destination = render_peer_switch(
        &f.host,
        &prior,
        "new-hub.example.net:51821",
        &other_public(),
    )
    .unwrap();
    let text = destination.config.as_deref().unwrap();
    assert!(
        text.contains(&format!("Endpoint = {RESOLVED}:51821\n")),
        "{text}"
    );
    assert!(text.contains("Address = 10.6.0.5/24\n"), "{text}");

    // Name resolution is gone from here on (only address literals parse): the plan was rendered while it worked.
    let host = Host {
        resolver: std::sync::Arc::new(|endpoint: &str| {
            endpoint
                .parse::<std::net::SocketAddr>()
                .map(|addr| vec![addr])
                .map_err(|_| io::Error::other("no DNS"))
        }),
        ..f.host.clone()
    };
    apply_switch(&host, &destination).unwrap();
    assert_eq!(
        f.live_peers(),
        vec![(other_public(), "10.6.0.0/24".to_owned())]
    );
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.5/24"]);
    assert_eq!(
        f.read("wireguard/orbit.dns-link"),
        dns_marker,
        "split DNS untouched"
    );

    // The rollback to the prior file: its hub endpoint is a name, resolved by the sandbox.
    apply_switch(&f.host, &prior).unwrap();
    assert_eq!(
        f.live_peers(),
        vec![(OLD_HUB.to_owned(), "10.6.0.0/24".to_owned())]
    );
    assert_eq!(snapshot(&f.host).unwrap(), prior);
}

#[test]
fn switch_stages_and_makes_a_destination_hub() {
    let f = Fixture::new("orbit");
    make_peer(&f);
    let plan = WireGuardHubPlan {
        address: "10.6.0.5/24".into(),
        listen_port: 51821,
        peers: vec![WireGuardHubPeer {
            name: "sabre".into(),
            public_key: key('F'),
            address: Ipv4Addr::new(10, 6, 0, 6),
        }],
    };
    let (destination, hub_key) = render_hub(&f.host, &plan).unwrap();
    assert_eq!(hub_key, public(), "the node's own key becomes the hub's");
    assert!(destination.forwarding);
    // Staging is passive: the tunnel to the old hub still runs.
    assert_eq!(
        f.live_peers(),
        vec![(OLD_HUB.to_owned(), "10.6.0.0/24".to_owned())]
    );

    apply_switch(&f.host, &destination).unwrap();
    assert_eq!(f.kernel.listen_port("orbit"), Some(51821));
    assert_eq!(f.live_peers(), vec![(key('F'), "10.6.0.6/32".to_owned())]);
    assert!(f.exists("sysctl/90-orbit-wireguard-forwarding.conf"));

    let own = WireGuardHubPlan {
        peers: vec![WireGuardHubPeer {
            public_key: public(),
            ..plan.peers[0].clone()
        }],
        ..plan
    };
    assert!(render_hub(&f.host, &own).is_err());
}

#[test]
fn handshakes_report_every_hub_peer_and_change_nothing() {
    let f = Fixture::new("orbit");
    make_hub(&f);
    let before = f.live_peers();
    let out = handshakes(&f.host).unwrap();
    assert_eq!(out["listen_port"], 51820);
    let mut keys: Vec<&str> = out["peers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["public_key"].as_str().unwrap())
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, [key('E'), key('F')]);
    // No handshake yet: the fixture kernel reports none.
    assert!(out["peers"][0]["last_handshake"].is_null());
    assert_eq!(f.live_peers(), before);

    // A node without the interface has no hub to read.
    let empty = Fixture::new("orbit");
    assert!(
        handshakes(&empty.host)
            .unwrap_err()
            .starts_with("vpn.hub_missing")
    );
}
