//! The hub against the sandbox of [`super::super::fixture`]: an in-memory kernel and stub `systemctl`. A running hub
//! changes in place peer by peer, a new one is made, the private key always stays, and a host that older agents set up
//! with `wg-quick@` moves to `orbit-vpn@` without its tunnel going down.

use super::super::fixture::{Fixture, OTHER_PRIVATE, PRIVATE, other_public, public};
use super::*;

fn converge(host: &Host, input: &Input) -> Result<Value, String> {
    super::converge(host, input, || Ok(()))
}

/// A canonical WireGuard key: 42 of `c`, then `A=`.
fn key(c: char) -> String {
    format!("{}A=", c.to_string().repeat(42))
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
        listen_port: NonZeroU16::new(51820).unwrap(),
        peers,
        split_dns: None,
    }
}

fn two() -> Vec<Peer> {
    vec![
        peer("beast", 'E', "10.6.0.5"),
        peer("sabre", 'F', "10.6.0.6"),
    ]
}

#[test]
fn a_new_hub_gets_a_key_its_file_its_interface_and_its_boot_unit() {
    let f = Fixture::new("orbit");
    let out = converge(&f.host, &input(two())).unwrap();
    assert_eq!(out["public_key"], public());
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
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));
    assert_eq!(f.kernel.listen_port("orbit"), Some(51820));
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.1/24"]);
    assert!(f.kernel.is_up("orbit"));
    assert!(
        f.kernel.routes_of("orbit").is_empty(),
        "the subnet covers every peer"
    );

    let conf = f.read("wireguard/orbit.conf");
    assert!(conf.contains("Address = 10.6.0.1/24\nListenPort = 51820\n"));
    assert!(
        conf.contains(&format!("# beast\nPublicKey = {}", key('E'))),
        "{conf}"
    );
    for absent in ["PrivateKey", "PostUp", "PreDown", "wg "] {
        assert!(
            !conf.contains(absent),
            "the file holds no key or hook: {conf}"
        );
    }
    assert_eq!(
        f.read("sysctl/90-orbit-wireguard-forwarding.conf"),
        "net.ipv4.ip_forward=1\n"
    );
    assert_eq!(f.read("state/forward").trim(), "1");
    let mode = fs::metadata(f.host.key()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let mode = fs::metadata(f.host.config()).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let unit = f.read("systemd/orbit-vpn@orbit.service");
    for line in [
        "Type=oneshot\n",
        "RemainAfterExit=yes\n",
        "After=network-online.target",
        "Wants=network-online.target",
        "ExecStart=/opt/orbit-agent/current/bin/orbit-agent wireguard-up --interface orbit\n",
        "ExecStop=/opt/orbit-agent/current/bin/orbit-agent wireguard-down --interface orbit\n",
        "WantedBy=multi-user.target\n",
    ] {
        assert!(unit.contains(line), "{line:?} in {unit}");
    }
    assert!(f.unit_enabled("orbit-vpn@orbit.service"));
    assert_eq!(out["unit"]["enabled"], true);
}

/// The hub's host resolves Orbit names at the private DNS on its own address, now and after a reboot, and sends it no
/// other name.
#[test]
fn the_hubs_own_host_gets_split_dns() {
    let f = Fixture::new("orbit");
    let mut hub = input(two());
    hub.split_dns = Some(peer_dns::Policy {
        server: "10.6.0.1".parse().unwrap(),
        domains: vec!["test".into(), "orbit".into()],
        check: None,
    });
    let out = converge(&f.host, &hub).unwrap();
    assert_eq!(out["split_dns"]["changed"], true);
    assert_eq!(
        peer_dns::query_link(&f.host, "hub.orbit").as_deref(),
        Some("orbit")
    );
    assert_eq!(
        peer_dns::query_link(&f.host, "example.com").as_deref(),
        Some("eth0")
    );
    assert_eq!(f.read("state/resolver/default-route").trim(), "no");
    let marker = "orbit\n10.6.0.1\norbit\ntest\n";
    assert_eq!(f.read("wireguard/orbit.dns-link"), marker);
    assert_eq!(
        converge(&f.host, &hub).unwrap()["split_dns"]["changed"],
        false
    );

    // The boot unit stops and starts: the marker brings the policy back.
    crate::boot::down(&f.host).unwrap();
    assert_eq!(f.kernel.exists("orbit"), false);
    crate::boot::up(&f.host).unwrap();
    assert!(peer_dns::live_matches(
        &f.host,
        hub.split_dns.as_ref().unwrap()
    ));

    // An order without a policy leaves the resolver alone; removing the hub takes the marker with it.
    let out = converge(&f.host, &input(two())).unwrap();
    assert_eq!(out["split_dns"], json!(null));
    assert_eq!(f.read("wireguard/orbit.dns-link"), marker);
    remove(&f.host, false);
    assert!(!f.exists("wireguard/orbit.dns-link"));
}

#[test]
fn a_hub_without_an_uplink_resolver_keeps_its_peers_and_refuses_split_dns() {
    let f = Fixture::new("orbit");
    f.write("state/uplink", "");
    let mut hub = input(two());
    hub.split_dns = Some(peer_dns::Policy {
        server: "10.6.0.1".parse().unwrap(),
        domains: vec!["orbit".into()],
        check: None,
    });
    assert_eq!(
        converge(&f.host, &hub).unwrap_err(),
        "wireguard.peer_dns_uplink_missing"
    );
    assert_eq!(f.live_peers().len(), 2);
    assert!(!f.exists("wireguard/orbit.dns-link"));
}

#[test]
fn no_wireguard_tool_runs() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    let commands = f.commands();
    let tools: Vec<&str> = commands
        .iter()
        .filter_map(|c| c.split_whitespace().next())
        .collect();
    for tool in &tools {
        assert!(
            ["systemctl", "sysctl", "resolvectl", "apparmor_parser"].contains(tool),
            "{tool}: {commands:?}"
        );
    }
    assert!(
        !commands.join("\n").contains(PRIVATE),
        "no key on a command line: {commands:?}"
    );
}

#[test]
fn adds_changes_and_removes_one_peer_without_touching_the_others() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    f.clear_log();

    // Add one, change one, keep one.
    let mut peers = two();
    peers[1].address = "10.6.0.16".parse().unwrap();
    peers.push(peer("shark", 'G', "10.6.0.7"));
    let out = converge(&f.host, &input(peers)).unwrap();
    assert_eq!(out["started"], false);
    assert_eq!(out["peers"]["added"], json!(["shark"]));
    assert_eq!(out["peers"]["changed"], json!(["sabre"]));
    assert_eq!(out["peers"]["unchanged"], 1);
    assert_eq!(
        f.kernel.log(),
        vec!["configure orbit peers=2 key port=51820"],
        "one change with only the two peers that differ"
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
    assert!(!f.kernel.log().iter().any(|op| op.starts_with("delete")));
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
    assert_eq!(out["unit"]["file_changed"], false);
    assert!(f.kernel.log().is_empty(), "{:?}", f.kernel.log());
    assert!(
        !f.commands()
            .iter()
            .any(|c| c.starts_with("systemctl enable"))
    );
}

#[test]
fn an_existing_key_stays() {
    let f = Fixture::new("orbit");
    f.host.ensure_directory().unwrap();
    fs::write(f.host.key(), format!("{OTHER_PRIVATE}\n")).unwrap();
    let out = converge(&f.host, &input(two())).unwrap();
    assert_eq!(out["public_key"], other_public());
    assert_eq!(out["key_created"], false);
    assert_eq!(
        fs::read_to_string(f.host.key()).unwrap(),
        format!("{OTHER_PRIVATE}\n")
    );
    assert_eq!(f.live_private_key().as_deref(), Some(OTHER_PRIVATE));
}

/// P1 #17: a reload once dropped the private key from the running hub. Every change now carries the key, and a change
/// that only touches peers, the port or the address leaves it as it was.
#[test]
fn the_live_private_key_survives_peer_port_and_address_changes() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    let mut peers = two();
    peers.push(peer("shark", 'G', "10.6.0.7"));
    converge(&f.host, &input(peers)).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    converge(&f.host, &input(vec![peer("beast", 'E', "10.6.0.5")])).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    let mut moved = input(two());
    moved.listen_port = NonZeroU16::new(51821).unwrap();
    moved.address = "10.6.0.2/24".parse().unwrap();
    converge(&f.host, &moved).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    converge(&f.host, &input(Vec::new())).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    crate::boot::up(&f.host).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));
    assert!(f.kernel.log().iter().all(|op| !op.contains("delete")));
}

#[test]
fn a_moved_hub_address_changes_in_place() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    let index = f.kernel.index("orbit");
    let mut moved = input(two());
    moved.address = "10.6.0.2/24".parse().unwrap();
    let out = converge(&f.host, &moved).unwrap();
    assert_eq!(out["address_changed"], true);
    assert_eq!(out["started"], false);
    assert_eq!(f.kernel.index("orbit"), index, "the same link");
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.2/24"]);
    assert_eq!(f.live_peers().len(), 2, "the peers stay");
}

#[test]
fn a_failed_live_change_puts_the_previous_file_back() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    let before = f.read("wireguard/orbit.conf");
    f.kernel.fail("configure");
    let err = converge(&f.host, &input(vec![peer("beast", 'E', "10.6.0.5")])).unwrap_err();
    assert!(
        err.starts_with("vpn.hub_apply_failed: configure_device"),
        "{err}"
    );
    assert_eq!(f.read("wireguard/orbit.conf"), before);
    assert!(!f.exists("wireguard/.orbit.conf.rollback"));
    assert_eq!(f.live_peers().len(), 2);
}

#[test]
fn a_failed_new_interface_leaves_no_new_file() {
    let f = Fixture::new("orbit");
    f.kernel.fail("create_wireguard");
    let err = converge(&f.host, &input(two())).unwrap_err();
    assert!(
        err.starts_with("vpn.hub_apply_failed: create_link"),
        "{err}"
    );
    assert!(!f.exists("wireguard/orbit.conf"));
    assert!(!f.exists("systemd/orbit-vpn@orbit.service"));
}

#[test]
fn a_failed_initial_hub_setup_deletes_the_newly_created_link() {
    let f = Fixture::new("orbit");
    f.kernel.fail("configure");
    let err = converge(&f.host, &input(two())).unwrap_err();
    assert!(
        err.starts_with("vpn.hub_apply_failed: configure_device"),
        "{err}"
    );
    assert!(!f.kernel.exists("orbit"));
    assert!(!f.exists("wireguard/orbit.conf"));
}

#[test]
fn a_foreign_link_with_the_name_is_never_replaced() {
    let f = Fixture::new("orbit");
    f.kernel
        .add_link("orbit", Some("bridge"), &["192.168.9.1/24"]);
    let err = converge(&f.host, &input(two())).unwrap_err();
    assert!(err.contains("interface_conflict"), "{err}");
    assert!(f.kernel.exists("orbit"));
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["192.168.9.1/24"]);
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
    let mut noncanonical = two();
    noncanonical[0].public_key = format!("{}=", "F".repeat(43));
    let mut own_key = two();
    own_key[0].public_key = public();
    for peers in [dup_key, dup_ip, outside, hub_ip, bad_name, noncanonical] {
        let err = converge(&f.host, &input(peers)).unwrap_err();
        assert!(err.starts_with("vpn.input_invalid"), "{err}");
    }
    assert!(f.commands().is_empty(), "nothing ran");
    assert!(f.kernel.log().is_empty(), "nothing changed");
    let err = converge(&f.host, &input(own_key)).unwrap_err();
    assert!(err.contains("hub's own key"), "{err}");
    assert!(!f.exists("wireguard/orbit.conf"));
}

#[test]
fn the_interface_and_unit_follow_the_name_prefix() {
    let f = Fixture::new("orbit-alt");
    converge(&f.host, &input(two())).unwrap();
    assert!(f.exists("wireguard/orbit-alt.conf"));
    assert!(f.exists("wireguard/orbit-alt.key"));
    assert!(!f.exists("wireguard/orbit.conf"));
    assert!(f.kernel.exists("orbit-alt"));
    assert!(f.unit_enabled("orbit-vpn@orbit-alt.service"));
    assert!(
        f.read("systemd/orbit-vpn@orbit-alt.service")
            .contains("--interface orbit-alt")
    );
}

/// An upgraded hub: wg-quick made the interface and its unit is enabled and active. The agent takes it over in place,
/// enables `orbit-vpn@`, disables `wg-quick@` without stopping it, and drops the old AppArmor rules.
#[test]
fn a_wg_quick_hub_moves_to_the_boot_unit_without_dropping_its_tunnel() {
    let f = Fixture::new("orbit");
    f.host.ensure_directory().unwrap();
    fs::write(f.host.key(), format!("{PRIVATE}\n")).unwrap();
    fs::write(
        f.host.config(),
        format!(
            "# Managed by Orbit.\n[Interface]\nAddress = 10.6.0.1/24\nListenPort = 51820\nPostUp = wg set %i private-key {}\n",
            f.host.key().display()
        ),
    )
    .unwrap();
    f.kernel.add_wg_quick_interface(
        "orbit",
        "10.6.0.1/24",
        PRIVATE,
        51820,
        &[(&key('E'), Some("198.51.100.5:40000"), 0, &["10.6.0.5/32"])],
    );
    f.unit("wg-quick@orbit.service", true, true);
    f.write(
        "apparmor.d/wg-quick",
        "include if exists <local/wg-quick>\n",
    );
    f.write(
        "apparmor.d/local/wg-quick",
        &format!(
            "  # Site rule\n  file r /etc/group,\n{}",
            Fixture::legacy_apparmor_block()
        ),
    );
    let index = f.kernel.index("orbit");

    let out = super::super::converge_hub(
        &f.host,
        &crate::HubInput::parse(&json!({
            "address": "10.6.0.1/24", "listen_port": 51820,
            "peers": [{"name": "beast", "public_key": key('E'), "address": "10.6.0.5"}],
            "dns": {}, "transport_ports": {"nats": 4222, "agent_nats": 4223, "wireguard": 51820},
        }))
        .unwrap(),
        |_| Ok(()),
    )
    .unwrap();

    assert_eq!(out["started"], false);
    assert_eq!(out["peers"]["unchanged"], 1);
    assert!(
        f.kernel.log().is_empty(),
        "the live tunnel was already right: {:?}",
        f.kernel.log()
    );
    assert_eq!(f.kernel.index("orbit"), index);
    assert_eq!(
        f.kernel.endpoint_of("orbit", &key('E')),
        Some("198.51.100.5:40000".parse().unwrap()),
        "the roaming peer keeps its session"
    );
    assert!(!f.read("wireguard/orbit.conf").contains("PostUp"));

    assert_eq!(out["unit"]["legacy_disabled"], true);
    assert!(!f.unit_enabled("wg-quick@orbit.service"));
    assert!(
        f.unit_active("wg-quick@orbit.service"),
        "wg-quick@ was never stopped"
    );
    let log = f.commands();
    assert!(
        !log.iter()
            .any(|c| c.contains("wg-quick@") && (c.contains("stop") || c.contains("--now"))),
        "{log:?}"
    );
    assert!(f.unit_enabled("orbit-vpn@orbit.service"));
    assert!(f.unit_active("orbit-vpn@orbit.service"));
    assert_eq!(out["unit"]["started"], true);

    assert_eq!(out["legacy_apparmor_removed"], true);
    assert_eq!(
        f.read("apparmor.d/local/wg-quick"),
        "  # Site rule\n  file r /etc/group,\n"
    );
    assert!(
        log.iter()
            .any(|c| c == "apparmor_parser -r ROOT/apparmor.d/wg-quick")
    );

    // Nothing more to do on the next converge.
    f.clear_log();
    super::converge(
        &f.host,
        &input(vec![peer("beast", 'E', "10.6.0.5")]),
        || Ok(()),
    )
    .unwrap();
    assert!(f.kernel.log().is_empty());
    assert!(
        !f.commands()
            .iter()
            .any(|c| c.starts_with("systemctl disable"))
    );
}

#[test]
fn removal_deletes_the_interface_and_unit_and_keeps_the_key_unless_purged() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    f.unit("orbit-vpn@orbit.service", true, true);
    f.unit("wg-quick@orbit.service", true, false);
    assert!(remove(&f.host, false));
    assert!(!f.exists("wireguard/orbit.conf"));
    assert!(f.exists("wireguard/orbit.key"));
    assert!(!f.kernel.exists("orbit"));
    assert!(!f.unit_enabled("orbit-vpn@orbit.service"));
    assert!(!f.unit_active("orbit-vpn@orbit.service"));
    assert!(!f.unit_enabled("wg-quick@orbit.service"));
    assert!(!f.exists("systemd/orbit-vpn@orbit.service"));
    remove(&f.host, true);
    assert!(!f.exists("wireguard/orbit.key"));
}

use std::os::unix::fs::PermissionsExt;

#[test]
fn a_unit_another_installation_on_the_same_interface_wrote_stays() {
    let f = Fixture::new("orbit");
    // The other installation's agent binary exists.
    let other = f.root.join("opt/orbit-alt-agent/current/bin/orbit-agent");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, "").unwrap();
    let mut theirs = Host::system("orbit", "orbit-alt");
    theirs.agent = other;
    theirs.systemd = f.host.systemd.clone();
    let text = crate::unit::render(&theirs);
    f.write("systemd/orbit-vpn@orbit.service", &text);

    let out = converge(&f.host, &input(two())).unwrap();
    assert_eq!(out["unit"]["file_changed"], false);
    assert_eq!(f.read("systemd/orbit-vpn@orbit.service"), text);
    assert!(crate::unit::matches(&f.host));

    // Once that agent is gone, this installation takes the unit over.
    fs::remove_file(&theirs.agent).unwrap();
    let out = converge(&f.host, &input(two())).unwrap();
    assert_eq!(out["unit"]["file_changed"], true);
    assert_eq!(
        f.read("systemd/orbit-vpn@orbit.service"),
        crate::unit::render(&f.host)
    );
}

#[test]
fn removal_does_not_wait_on_its_own_lock() {
    let f = Fixture::new("orbit");
    converge(&f.host, &input(two())).unwrap();
    let _held = crate::host::hold(&f.host).unwrap().unwrap();
    let start = std::time::Instant::now();
    crate::wireguard_down(&f.host).unwrap();
    assert!(start.elapsed() < f.host.lock_wait);
    assert!(!f.kernel.exists("orbit"));
}
