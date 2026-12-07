//! The hub against the sandbox of [`super::super::fixture`]. Port of the old `wireguard_tests.rs` cases that still
//! apply (a running hub is changed without a restart, a stopped one starts, a configuration wg-quick refuses changes
//! nothing), plus the per-peer live changes Orbit's Swamp hub converge made.

use super::super::fixture::{Fixture, OTHER_PRIVATE, OTHER_PUBLIC, PUBLIC};
use super::super::host::{parse_address, parse_allowed_ips};
use super::*;

fn key(c: char) -> String {
    format!("{}=", c.to_string().repeat(43))
}

fn peer(name: &str, c: char, ip: &str) -> Peer {
    Peer {
        name: name.into(),
        public_key: key(c),
        address: ip.parse().unwrap(),
    }
}

fn input(peers: Vec<Peer>) -> Input {
    Input {
        address: "10.6.0.1/24".parse().unwrap(),
        listen_port: 51820,
        peers,
    }
}

fn two() -> Vec<Peer> {
    vec![
        peer("beast", 'E', "10.6.0.5"),
        peer("sabre", 'F', "10.6.0.6"),
    ]
}

#[test]
fn a_new_hub_gets_a_key_its_file_and_starts_with_every_peer() {
    let f = Fixture::new("orbit");
    let out = converge(&f.host, &input(two())).unwrap();
    assert_eq!(out["public_key"], PUBLIC);
    assert_eq!(out["key_created"], true);
    assert_eq!(out["started"], true);
    assert_eq!(out["peers"]["added"], json!(["beast", "sabre"]));
    assert_eq!(
        f.live_peers(),
        vec![
            (key('E'), "10.6.0.5/32".into()),
            (key('F'), "10.6.0.6/32".into())
        ]
    );
    let conf = f.read("wireguard/orbit.conf");
    assert!(conf.contains("Address = 10.6.0.1/24\nListenPort = 51820\n"));
    assert!(conf.contains("# beast\nPublicKey = EEEE"), "{conf}");
    assert!(!conf.contains("PrivateKey"), "the file holds no key");
    assert_eq!(
        f.read("sysctl/90-orbit-wireguard-forwarding.conf"),
        "net.ipv4.ip_forward=1\n"
    );
    assert_eq!(f.read("state/forward").trim(), "1");
    let mode = fs::metadata(f.host.key()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn private_keys_never_reach_a_command_line() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    let log = f.commands().join("\n");
    assert!(!log.contains("BBBBBBBB"), "{log}");
}

#[test]
fn adds_changes_and_removes_one_peer_without_touching_the_others_or_restarting() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    f.clear_log();

    // Add one, change one, keep one.
    let mut peers = two();
    peers[1].address = "10.6.0.16".parse().unwrap();
    peers.push(peer("shark", 'G', "10.6.0.7"));
    let out = converge(&f.host, &input(peers)).unwrap();
    assert_eq!(out["started"], false);
    assert_eq!(out["restarted"], false);
    assert_eq!(out["peers"]["added"], json!(["shark"]));
    assert_eq!(out["peers"]["changed"], json!(["sabre"]));
    assert_eq!(out["peers"]["unchanged"], 1);
    let log = f.commands();
    assert!(
        !log.iter()
            .any(|c| c.contains("restart") || c.contains(" stop")),
        "{log:?}"
    );
    assert!(
        !log.iter()
            .any(|c| c.contains(&key('E')) && c.starts_with("wg set")),
        "beast untouched: {log:?}"
    );

    // Remove one.
    f.clear_log();
    let out = converge(&f.host, &input(vec![peer("beast", 'E', "10.6.0.5")])).unwrap();
    assert_eq!(out["peers"]["removed"], json!([key('F'), key('G')]));
    assert_eq!(f.live_peers(), vec![(key('E'), "10.6.0.5/32".into())]);
    assert!(
        !f.read("wireguard/orbit.conf").contains("sabre"),
        "persisted"
    );
    let log = f.commands();
    assert!(
        log.contains(&format!("wg set orbit peer {} remove", key('F'))),
        "{log:?}"
    );
}

#[test]
fn a_repeat_changes_nothing() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    f.clear_log();
    let out = converge(&f.host, &input(two())).unwrap();
    assert_eq!(out["config_changed"], false);
    assert_eq!(out["forwarding_changed"], false);
    assert_eq!(out["peers"]["unchanged"], 2);
    assert!(!f.commands().iter().any(|c| c.starts_with("wg set")));
}

#[test]
fn an_existing_key_stays() {
    let f = Fixture::new("orbit");
    f.host.ensure_directory().unwrap();
    fs::write(f.host.key(), format!("{OTHER_PRIVATE}\n")).unwrap();
    let out = converge(&f.host, &input(two())).unwrap();
    assert_eq!(out["public_key"], OTHER_PUBLIC);
    assert_eq!(out["key_created"], false);
    assert_eq!(
        fs::read_to_string(f.host.key()).unwrap(),
        format!("{OTHER_PRIVATE}\n")
    );
}

#[test]
fn a_moved_hub_address_restarts_the_interface() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    let mut moved = input(two());
    moved.address = "10.6.0.2/24".parse().unwrap();
    let out = converge(&f.host, &moved).unwrap();
    assert_eq!(out["restarted"], true);
}

#[test]
fn a_failed_live_change_puts_the_previous_file_back() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    let before = f.read("wireguard/orbit.conf");
    f.flag("set-failure");
    let err = converge(&f.host, &input(vec![peer("beast", 'E', "10.6.0.5")])).unwrap_err();
    assert_eq!(err, "vpn.hub_apply_failed");
    assert_eq!(f.read("wireguard/orbit.conf"), before);
    assert!(!f.exists("wireguard/.orbit.conf.rollback"));
}

#[test]
fn a_failed_start_leaves_no_new_file() {
    let f = Fixture::new("orbit");
    f.flag("start-failure");
    assert_eq!(
        converge(&f.host, &input(two())).unwrap_err(),
        "vpn.hub_start_failed"
    );
    assert!(!f.exists("wireguard/orbit.conf"));
}

#[test]
fn bad_peer_lists_are_refused_before_any_change() {
    let f = Fixture::new("orbit");
    let mut dup_key = two();
    dup_key[1].public_key = key('E');
    let mut dup_ip = two();
    dup_ip[1].address = "10.6.0.5".parse().unwrap();
    let mut outside = two();
    outside[0].address = "10.7.0.5".parse().unwrap();
    let mut hub_ip = two();
    hub_ip[0].address = "10.6.0.1".parse().unwrap();
    let mut bad_name = two();
    bad_name[0].name = "beast\nPostUp = rm -rf /".into();
    let mut own_key = two();
    own_key[0].public_key = PUBLIC.into();
    for peers in [dup_key, dup_ip, outside, hub_ip, bad_name] {
        let err = converge(&f.host, &input(peers)).unwrap_err();
        assert!(err.starts_with("vpn.input_invalid"), "{err}");
    }
    assert!(f.commands().is_empty(), "nothing ran");
    let err = converge(&f.host, &input(own_key)).unwrap_err();
    assert!(err.contains("hub's own key"), "{err}");
    assert!(!f.exists("wireguard/orbit.conf"));
}

#[test]
fn the_interface_follows_the_name_prefix() {
    let f = Fixture::new("orbit-omega");
    converge(&f.host, &input(two())).unwrap();
    assert!(f.exists("wireguard/orbit-omega.conf"));
    assert!(f.exists("wireguard/orbit-omega.key"));
    assert!(!f.exists("wireguard/orbit.conf"));
    assert!(
        f.commands()
            .iter()
            .any(|c| c == "systemctl start wg-quick@orbit-omega.service")
    );
}

#[test]
fn removal_stops_the_hub_and_keeps_the_key_unless_purged() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    assert!(remove(&f.host, false));
    assert!(!f.exists("wireguard/orbit.conf"));
    assert!(f.exists("wireguard/orbit.key"));
    assert!(!f.exists("state/active"));
    remove(&f.host, true);
    assert!(!f.exists("wireguard/orbit.key"));
}

#[test]
fn parses_live_listings() {
    let peers = parse_allowed_ips("K1\t10.6.0.6/32 10.6.0.5/32\nK2\t(none)\n");
    assert_eq!(peers["K1"], "10.6.0.5/32 10.6.0.6/32");
    assert_eq!(peers["K2"], "");
    assert_eq!(
        parse_address("9: orbit    inet 10.6.0.1/24 scope global orbit\n"),
        Some("10.6.0.1/24".parse().unwrap())
    );
}

use std::os::unix::fs::PermissionsExt;

#[test]
fn the_public_key_is_derived_in_process() {
    use super::super::fixture::PRIVATE;
    use super::super::host::public_key;
    assert_eq!(
        public_key(format!("{PRIVATE}\n").as_bytes()).as_deref(),
        Some(PUBLIC)
    );
    assert_eq!(
        public_key(OTHER_PRIVATE.as_bytes()).as_deref(),
        Some(OTHER_PUBLIC)
    );
    // Not a key: too short, not base64, all zero.
    assert_eq!(public_key(b"AAAA"), None);
    assert_eq!(
        public_key(b"not base64 at all, not base64 at all, not!!"),
        None
    );
    assert_eq!(
        public_key(b"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="),
        None
    );
}
