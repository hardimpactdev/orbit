//! A node's own tunnel and split DNS against the sandbox of [`super::super::fixture`]: keys made once and kept, no key
//! on a command line, routing domains set by the agent itself, the uplink check, the marker, the restore of a lost
//! config, the move off `wg-quick@`, and the boot unit's `wireguard-up` and `wireguard-down`.

use super::super::fixture::{Fixture, OTHER_PRIVATE, PRIVATE, RESOLVED, other_public, public};
use super::super::kernel::KernelWg;
use super::super::peer_dns::{Check, usable_uplink};
use super::*;
use crate::LAN_PROBE_DEADLINE;

const HUB: &str = "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHA=";

fn input(dns: bool) -> Input {
    serde_json::from_value(json!({
        "address": "10.6.0.5/24",
        "hub": {"public_key": HUB, "endpoint": "vpn.example.net:51820", "allowed_ips": "10.6.0.0/24"},
        "dns": if dns { json!({"server": "10.6.0.1", "domains": ["test", "orbit"]}) } else { json!(null) },
    }))
    .unwrap()
}

fn apply(host: &Host, input: &Input) -> Result<Value, String> {
    let params = serde_json::to_value(input).unwrap();
    let digest = orbit_proto::state::wireguard_peer_input_digest(&params).unwrap();
    converge(host, input, digest)
}

#[test]
fn refuses_an_address_owned_by_another_interface_before_creating_a_key() {
    let f = Fixture::new("orbit-alt");
    f.kernel
        .add_link("orbit", Some("wireguard"), &["10.6.0.4/24", "10.6.0.5/32"]);
    assert_eq!(
        apply(&f.host, &input(true)).unwrap_err(),
        "wireguard.address_in_use: 10.6.0.5 is already assigned to orbit"
    );
    assert!(!f.host.key().exists());
    assert!(!f.host.config().exists());
    assert!(!f.kernel.exists("orbit-alt"));
}

#[test]
fn makes_the_tunnel_on_the_kernel_interface() {
    let f = Fixture::new("orbit");
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["started"], true);
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.5/24"]);
    assert_eq!(
        f.live_peers(),
        vec![(HUB.to_owned(), "10.6.0.0/24".to_owned())]
    );
    assert_eq!(
        f.kernel.endpoint_of("orbit", HUB),
        Some(format!("{RESOLVED}:51820").parse().unwrap())
    );
    assert_eq!(
        f.kernel.listen_port("orbit"),
        Some(0),
        "a peer keeps a random port"
    );
    assert!(f.kernel.is_up("orbit"));
    assert!(f.kernel.routes_of("orbit").is_empty());
    assert!(f.unit_enabled("orbit-vpn@orbit.service"));
}

#[test]
fn reports_the_applied_input_until_the_peer_drifts() {
    let f = Fixture::new("orbit");
    let input = input(true);
    let params = serde_json::to_value(&input).unwrap();
    let digest = orbit_proto::state::wireguard_peer_input_digest(&params).unwrap();
    assert!(observe(&f.host).is_none());
    apply(&f.host, &input).unwrap();
    assert_eq!(
        observe(&f.host),
        Some(WireGuardPeerState {
            input_digest: digest,
            public_key: public(),
        })
    );
    f.write("state/resolver/domain", "~orbit\n");
    assert!(observe(&f.host).is_none());
    apply(&f.host, &input).unwrap();
    assert!(observe(&f.host).is_some());

    // A re-enabled legacy unit is drift too.
    f.unit("wg-quick@orbit.service", true, false);
    assert!(observe(&f.host).is_none());
}

#[test]
fn a_new_node_makes_its_key_once_and_reports_only_the_public_key() {
    let f = Fixture::new("orbit");
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["public_key"], public());
    assert_eq!(out["key_created"], true);
    assert!(
        !out.to_string().contains(PRIVATE),
        "no private key in the output"
    );
    f.clear_log();
    let again = apply(&f.host, &input(true)).unwrap();
    assert_eq!(again["key_created"], false);
    assert_eq!(again["config_changed"], false);
    assert_eq!(again["started"], false);
    assert!(f.kernel.log().is_empty(), "{:?}", f.kernel.log());
    assert!(
        !f.commands().join("\n").contains(PRIVATE),
        "no private key on a command line"
    );
}

#[test]
fn renders_the_tunnel_without_a_key_or_hook() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    assert_eq!(
        f.read("wireguard/orbit.conf"),
        format!(
            "# Managed by Orbit.\n[Interface]\nAddress = 10.6.0.5/24\n\n\
             [Peer]\nPublicKey = {HUB}\nEndpoint = vpn.example.net:51820\nAllowedIPs = 10.6.0.0/24\nPersistentKeepalive = 25\n"
        )
    );
}

#[test]
fn sets_split_dns_on_the_link_and_writes_the_marker() {
    let f = Fixture::new("orbit");
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["dns"]["domains"], json!(["orbit", "test"]));
    assert_eq!(f.read("state/resolver/dns").trim(), "10.6.0.1");
    assert_eq!(f.read("state/resolver/domain").trim(), "~orbit ~test");
    assert_eq!(f.read("state/resolver/default-route").trim(), "no");
    assert_eq!(
        f.read("wireguard/orbit.dns-link"),
        "orbit\n10.6.0.1\norbit\ntest\n"
    );
    let mode = fs::metadata(f.host.dns_link())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn removes_the_legacy_apparmor_rules_and_keeps_local_ones() {
    let f = Fixture::new("orbit");
    f.write(
        "apparmor.d/wg-quick",
        "include if exists <local/wg-quick>\n",
    );
    f.write(
        "apparmor.d/local/wg-quick",
        &Fixture::legacy_apparmor_block(),
    );
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["legacy_apparmor_removed"], true);
    assert!(
        !f.exists("apparmor.d/local/wg-quick"),
        "only Orbit's rules were in it"
    );
    assert!(f.exists("state/apparmor-loaded"));

    let custom = "  # Site policy\n  file r /etc/group,";
    f.write(
        "apparmor.d/local/wg-quick",
        &format!("{custom}\n{}", Fixture::legacy_apparmor_block()),
    );
    f.flag("apparmor-reload-failure");
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(
        out["legacy_apparmor_removed"], true,
        "a failed reload is not fatal"
    );
    assert_eq!(f.read("apparmor.d/local/wg-quick"), format!("{custom}\n"));

    f.clear_log();
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["legacy_apparmor_removed"], false);
    assert!(
        !f.commands()
            .iter()
            .any(|c| c.starts_with("apparmor_parser"))
    );
}

#[test]
fn needs_no_apparmor_profile_or_parser() {
    let f = Fixture::new("orbit");
    fs::remove_file(f.root.join("bin/apparmor_parser")).unwrap();
    f.write(
        "apparmor.d/local/wg-quick",
        &Fixture::legacy_apparmor_block(),
    );
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["legacy_apparmor_removed"], true);
    assert!(!f.exists("apparmor.d/local/wg-quick"));
}

#[test]
fn repairs_live_dns_drift_without_touching_the_tunnel() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    f.write("state/resolver/default-route", "yes\n");
    f.clear_log();
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["dns"]["changed"], true);
    assert!(f.kernel.log().is_empty());
    assert_eq!(f.read("state/resolver/default-route").trim(), "no");
}

#[test]
fn a_node_that_lost_its_config_gets_it_back() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    let conf = f.read("wireguard/orbit.conf");
    fs::remove_file(f.host.config()).unwrap();
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["config_changed"], true);
    assert_eq!(out["key_created"], false);
    assert_eq!(f.read("wireguard/orbit.conf"), conf);
}

#[test]
fn a_node_whose_interface_vanished_gets_it_back() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    crate::boot::down(&f.host).unwrap();
    assert!(!f.kernel.exists("orbit"));
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["started"], true);
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));
}

#[test]
fn a_node_that_lost_its_key_gets_a_new_pair_in_the_running_tunnel() {
    let f = Fixture::new("orbit");
    f.host.ensure_directory().unwrap();
    fs::write(f.host.key(), format!("{OTHER_PRIVATE}\n")).unwrap();
    assert_eq!(
        apply(&f.host, &input(true)).unwrap()["public_key"],
        other_public()
    );
    let index = f.kernel.index("orbit");
    fs::remove_file(f.host.key()).unwrap();
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["key_created"], true);
    assert_eq!(out["key_changed"], true);
    assert_eq!(out["public_key"], public());
    assert_eq!(out["config_changed"], false, "the file holds no key");
    assert_eq!(f.kernel.index("orbit"), index, "the same interface");
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));
}

/// P1 #17: `systemctl reload wg-quick@` once synced a hook-loaded key away. No change now leaves the device without the
/// node's key: not a peer change, not an address change, not a DNS change, not a boot-time reapply.
#[test]
fn the_live_private_key_survives_every_change() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    let mut endpoint = input(true);
    endpoint.hub.endpoint = "198.51.100.9:51821".into();
    apply(&f.host, &endpoint).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    let mut moved: Input = input(true);
    moved.address = "10.6.0.9/24".parse().unwrap();
    apply(&f.host, &moved).unwrap();
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.9/24"]);
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    let mut domains = input(true);
    domains.dns.as_mut().unwrap().domains.push("prod".into());
    apply(&f.host, &domains).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    apply(&f.host, &input(false)).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));

    crate::boot::up(&f.host).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));
    assert!(!f.kernel.log().iter().any(|op| op.starts_with("delete")));
}

#[test]
fn refuses_split_dns_without_an_uplink_server() {
    let f = Fixture::new("orbit");
    f.write("state/uplink", "");
    assert_eq!(
        apply(&f.host, &input(true)).unwrap_err(),
        "wireguard.peer_dns_uplink_missing"
    );
    assert!(!f.exists("wireguard/orbit.conf"));
    // Without a policy the uplink does not matter.
    assert!(apply(&f.host, &input(false)).is_ok());
}

#[test]
fn refuses_an_endpoint_that_does_not_resolve_before_any_change() {
    let f = Fixture::new("orbit");
    let mut bad = input(false);
    bad.hub.endpoint = "unresolvable.example:51820".into();
    let err = apply(&f.host, &bad).unwrap_err();
    assert!(
        err.starts_with("wireguard.peer_endpoint_unresolved"),
        "{err}"
    );
    assert!(!f.exists("wireguard/orbit.conf"));
    assert!(!f.kernel.exists("orbit"));
}

#[test]
fn a_node_without_a_policy_drops_the_marker_and_the_link_settings() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    let out = apply(&f.host, &input(false)).unwrap();
    assert_eq!(out["dns"], json!(null));
    assert!(!f.exists("wireguard/orbit.dns-link"));
    assert!(
        f.commands()
            .contains(&"resolvectl revert orbit".to_string())
    );
}

#[test]
fn checks_that_only_orbit_names_go_through_the_link() {
    let f = Fixture::new("orbit");
    let mut with_check = input(true);
    with_check.dns.as_mut().unwrap().check = Some(Check {
        private: "gateway.orbit".into(),
        public: "example.com".into(),
    });
    assert_eq!(apply(&f.host, &with_check).unwrap()["dns"]["checked"], true);

    with_check.dns.as_mut().unwrap().check = Some(Check {
        private: "gateway.orbit".into(),
        public: "shop.test".into(),
    });
    assert_eq!(
        apply(&f.host, &with_check).unwrap_err(),
        "dns.public_on_link: shop.test"
    );
    with_check.dns.as_mut().unwrap().check = Some(Check {
        private: "gateway.elsewhere".into(),
        public: "example.com".into(),
    });
    assert_eq!(
        apply(&f.host, &with_check).unwrap_err(),
        "dns.private_not_on_link: gateway.elsewhere"
    );
}

#[test]
fn a_failed_live_change_puts_the_previous_file_back() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    let before = f.read("wireguard/orbit.conf");
    f.kernel.fail("configure");
    let mut moved = input(true);
    moved.hub.endpoint = "vpn2.example.net:51821".into();
    let err = apply(&f.host, &moved).unwrap_err();
    assert!(err.starts_with("wireguard.peer_start_failed"), "{err}");
    assert_eq!(f.read("wireguard/orbit.conf"), before);
}

#[test]
fn a_failed_unit_enable_fails_the_converge() {
    let f = Fixture::new("orbit");
    f.flag("enable-failure");
    let err = apply(&f.host, &input(false)).unwrap_err();
    assert!(err.starts_with("wireguard.peer_start_failed"), "{err}");
}

#[test]
fn refuses_bad_input_before_any_change() {
    let f = Fixture::new("orbit");
    for (path, value) in [
        ("/hub/public_key", json!("short")),
        ("/hub/public_key", json!(format!("{}=", "H".repeat(43)))),
        ("/hub/endpoint", json!("vpn.example.net")),
        ("/hub/endpoint", json!("a b:1")),
        ("/address", json!("10.7.0.5/24")),
        ("/dns/domains", json!(["$(reboot)"])),
        ("/dns/domains", json!([])),
    ] {
        let mut raw = serde_json::to_value(json!({
            "address": "10.6.0.5/24",
            "hub": {"public_key": HUB, "endpoint": "vpn.example.net:51820", "allowed_ips": "10.6.0.0/24"},
            "dns": {"server": "10.6.0.1", "domains": ["orbit"]},
        }))
        .unwrap();
        *raw.pointer_mut(path).unwrap() = value;
        let parsed: Result<Input, _> = serde_json::from_value(raw);
        let err = match parsed {
            Ok(input) => apply(&f.host, &input).unwrap_err(),
            Err(e) => e.to_string(),
        };
        assert!(
            err.contains("invalid") || err.contains("IPv4"),
            "{path}: {err}"
        );
    }
    assert!(f.commands().is_empty());
    assert!(f.kernel.log().is_empty());
}

#[test]
fn counts_only_usable_servers_off_the_link_as_an_uplink() {
    // Port of the old `counts_only_usable_servers_off_the_orbit_link_as_an_uplink`.
    assert!(usable_uplink("Global: 1.1.1.1\n", "orbit", "10.6.0.1"));
    assert!(usable_uplink(
        "Link 2 (eth0): 192.0.2.53\n",
        "orbit",
        "10.6.0.1"
    ));
    assert!(usable_uplink(
        "Link 2 (eth0): 2001:db8::53%2#dns.example\n",
        "orbit",
        "10.6.0.1"
    ));
    assert!(!usable_uplink(
        "Link 9 (orbit): 192.0.2.53\n",
        "orbit",
        "10.6.0.1"
    ));
    assert!(!usable_uplink(
        "Global: 10.6.0.1 127.0.0.53 ::1 0.0.0.0\n",
        "orbit",
        "10.6.0.1"
    ));
    assert!(!usable_uplink(
        "Global: 300.1.1.1\nSomething: 1.1.1.1\n",
        "orbit",
        "10.6.0.1"
    ));
    assert!(
        usable_uplink(
            "Link 9 (orbit-alt): 10.7.0.1\nLink 3 (orbit): 10.6.0.1\n",
            "orbit-alt",
            "10.7.0.1"
        ),
        "the other installation's link is an uplink for this one"
    );
}

#[test]
fn reads_the_link_of_a_query() {
    use super::super::peer_dns::parse_query_link;
    assert_eq!(
        parse_query_link("gateway.orbit: 10.6.0.2                      -- link: orbit\n\n-- Information acquired via protocol DNS in 1.2ms.").as_deref(),
        Some("orbit")
    );
    assert_eq!(parse_query_link("example.com: 192.0.2.1"), None);
}

#[test]
fn changes_an_active_peer_in_place() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    let index = f.kernel.index("orbit");
    f.clear_log();
    let mut updated = input(true);
    updated.dns.as_mut().unwrap().domains.push("prod".into());
    updated.hub.endpoint = "198.51.100.9:51821".into();
    let out = apply(&f.host, &updated).unwrap();
    assert_eq!(out["config_changed"], true);
    assert_eq!(out["started"], false);
    assert_eq!(out["peer_changed"], true);
    assert_eq!(f.kernel.index("orbit"), index);
    assert_eq!(f.kernel.log(), vec!["configure orbit peers=1 key"]);
    assert_eq!(
        f.kernel.endpoint_of("orbit", HUB),
        Some("198.51.100.9:51821".parse().unwrap())
    );
    assert_eq!(f.read("state/resolver/domain").trim(), "~orbit ~prod ~test");
}

/// An upgraded peer: wg-quick made the tunnel and runs it; its unit is enabled and active. The converge reconfigures
/// nothing that already matches, enables `orbit-vpn@`, and disables `wg-quick@` without stopping it.
#[test]
fn a_wg_quick_peer_moves_to_the_boot_unit_without_dropping_its_tunnel() {
    let f = Fixture::new("orbit");
    f.host.ensure_directory().unwrap();
    fs::write(f.host.key(), format!("{PRIVATE}\n")).unwrap();
    f.kernel.add_wg_quick_interface(
        "orbit",
        "10.6.0.5/24",
        PRIVATE,
        43_210,
        &[(
            HUB,
            Some(&format!("{RESOLVED}:51820")),
            25,
            &["10.6.0.0/24"],
        )],
    );
    f.unit("wg-quick@orbit.service", true, true);
    let index = f.kernel.index("orbit");

    let params = serde_json::to_value(input(true)).unwrap();
    let out = crate::converge_peer(&f.host, &input(true), &params).unwrap();
    assert_eq!(out["started"], false);
    assert_eq!(out["key_changed"], false);
    assert!(f.kernel.log().is_empty(), "{:?}", f.kernel.log());
    assert_eq!(f.kernel.index("orbit"), index);
    assert_eq!(f.kernel.listen_port("orbit"), Some(43_210));
    assert_eq!(out["unit"]["legacy_disabled"], true);
    assert_eq!(out["unit"]["started"], true);
    assert!(!f.unit_enabled("wg-quick@orbit.service"));
    assert!(f.unit_active("wg-quick@orbit.service"), "never stopped");
    assert!(f.unit_enabled("orbit-vpn@orbit.service"));
    assert!(f.unit_active("orbit-vpn@orbit.service"));
    assert!(
        !f.commands()
            .iter()
            .any(|c| c.contains("wg-quick@") && (c.contains(" stop") || c.contains("--now")))
    );
    assert!(observe(&f.host).is_some());
}

#[test]
fn wireguard_up_restores_the_tunnel_and_dns_at_boot_and_down_removes_them() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    // A reboot: no interface, no link DNS.
    crate::boot::down(&f.host).unwrap();
    assert!(!f.kernel.exists("orbit"));
    assert_eq!(f.read("state/resolver/dns"), "");

    let out = crate::wireguard_up(&f.host).unwrap();
    assert_eq!(out["created"], true);
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.5/24"]);
    assert_eq!(
        f.live_peers(),
        vec![(HUB.to_owned(), "10.6.0.0/24".to_owned())]
    );
    assert_eq!(
        f.kernel.endpoint_of("orbit", HUB),
        Some(format!("{RESOLVED}:51820").parse().unwrap())
    );
    assert!(f.kernel.is_up("orbit"));
    assert_eq!(f.read("state/resolver/dns").trim(), "10.6.0.1");
    assert_eq!(f.read("state/resolver/domain").trim(), "~orbit ~test");
    assert_eq!(f.read("state/resolver/default-route").trim(), "no");
    assert!(observe(&f.host).is_some());

    // Again, on a running tunnel: nothing changes.
    f.clear_log();
    let out = crate::wireguard_up(&f.host).unwrap();
    assert_eq!(out["created"], false);
    assert!(f.kernel.log().is_empty(), "{:?}", f.kernel.log());

    let out = crate::wireguard_down(&f.host).unwrap();
    assert_eq!(out["deleted"], true);
    assert_eq!(out["dns_reverted"], true);
    assert!(!f.kernel.exists("orbit"));
}

#[test]
fn wireguard_up_reads_a_legacy_file_with_hooks() {
    let f = Fixture::new("orbit");
    f.host.ensure_directory().unwrap();
    fs::write(f.host.key(), format!("{PRIVATE}\n")).unwrap();
    fs::write(
        f.host.config(),
        format!(
            "# Managed by Orbit.\n[Interface]\nAddress = 10.6.0.5/24\nPostUp = wg set %i private-key {}\n\
             PostUp = resolvectl dns %i 10.6.0.1\n\n[Peer]\nPublicKey = {HUB}\nEndpoint = vpn.example.net:51820\n\
             AllowedIPs = 10.6.0.0/24, 10.9.0.0/16\nPersistentKeepalive = 25\n",
            f.host.key().display()
        ),
    )
    .unwrap();
    crate::wireguard_up(&f.host).unwrap();
    assert_eq!(f.live_private_key().as_deref(), Some(PRIVATE));
    assert_eq!(
        f.kernel.routes_of("orbit"),
        vec!["10.9.0.0/16 proto 3"],
        "an allowed network outside the subnet gets a route"
    );
    assert!(
        f.commands()
            .iter()
            .all(|c| !c.starts_with("resolvectl dns orbit")),
        "no marker, no DNS"
    );
}

#[test]
fn routes_follow_allowed_ips_and_never_clobber_host_routes() {
    let f = Fixture::new("orbit");
    f.host.ensure_directory().unwrap();
    fs::write(f.host.key(), format!("{PRIVATE}\n")).unwrap();
    f.kernel.add_link("eth1", None, &["192.168.50.2/24"]);
    f.kernel.add_host_route("eth1", "10.10.0.0/16", 4);
    let write = |ips: &str| {
        fs::write(
            f.host.config(),
            format!(
                "[Interface]\nAddress = 10.6.0.5/24\n\n[Peer]\nPublicKey = {HUB}\nEndpoint = 192.0.2.7:51820\nAllowedIPs = {ips}\n"
            ),
        )
        .unwrap();
    };
    write("10.6.0.0/24, 10.9.0.0/16, 10.10.0.0/16, 0.0.0.0/0");
    crate::wireguard_up(&f.host).unwrap();
    assert_eq!(f.kernel.routes_of("orbit"), vec!["10.9.0.0/16 proto 3"]);
    assert_eq!(f.kernel.routes_of("eth1"), vec!["10.10.0.0/16 proto 4"]);

    write("10.6.0.0/24, 10.11.0.0/16");
    crate::wireguard_up(&f.host).unwrap();
    assert_eq!(f.kernel.routes_of("orbit"), vec!["10.11.0.0/16 proto 3"]);
    assert_eq!(f.kernel.routes_of("eth1"), vec!["10.10.0.0/16 proto 4"]);
}

#[test]
fn wireguard_up_without_a_file_fails_and_changes_nothing() {
    let f = Fixture::new("orbit");
    let err = crate::wireguard_up(&f.host).unwrap_err();
    assert!(err.starts_with("wireguard.config_missing"), "{err}");
    assert!(!f.kernel.exists("orbit"));
}

#[test]
fn address_updates_add_before_deleting_and_recover_from_secondary_cascade() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(false)).unwrap();

    // A failed add must never leave the interface without its existing WireGuard IP.
    f.kernel.fail("add_address");
    let mut moved = input(false);
    moved.address = "10.6.0.9/24".parse().unwrap();
    let err = apply(&f.host, &moved).unwrap_err();
    assert!(
        err.starts_with("wireguard.peer_start_failed: add_address"),
        "{err}"
    );
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.5/24"]);

    // On success, the new address is added before the stale one is removed.
    f.kernel.unfail("add_address");
    f.clear_log();
    apply(&f.host, &moved).unwrap();
    let log = f.kernel.log();
    let add_at = log
        .iter()
        .position(|op| op.starts_with("address add 10.6.0.9/24"))
        .expect("new address added");
    let del_at = log
        .iter()
        .position(|op| op.starts_with("address del 10.6.0.5/24"))
        .expect("stale address removed");
    assert!(add_at < del_at, "add must precede delete: {log:?}");
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.9/24"]);

    // With promote_secondaries=0, deleting the stale primary cascade-deletes the new secondary;
    // live::apply re-adds it so the desired address still ends up configured.
    f.kernel.cascade_delete_secondaries(true);
    apply(&f.host, &input(false)).unwrap();
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.5/24"]);
}

#[test]
fn failed_initial_setup_cleans_up_newly_created_link_but_keeps_existing_link() {
    let f = Fixture::new("orbit");
    f.kernel.fail("add_address");
    let err = apply(&f.host, &input(false)).unwrap_err();
    assert!(
        err.starts_with("wireguard.peer_start_failed: add_address"),
        "{err}"
    );
    assert!(
        !f.kernel.exists("orbit"),
        "a newly created link must be deleted when initial setup fails"
    );

    // An already-running interface stays intact when a later update fails.
    f.kernel.unfail("add_address");
    apply(&f.host, &input(false)).unwrap();
    f.kernel.fail("add_address");
    let mut moved = input(false);
    moved.address = "10.6.0.9/24".parse().unwrap();
    assert!(apply(&f.host, &moved).is_err());
    assert!(f.kernel.exists("orbit"));
    assert_eq!(f.kernel.addresses_of("orbit"), vec!["10.6.0.5/24"]);
}

#[test]
fn observe_returns_none_when_the_link_is_administratively_down() {
    let f = Fixture::new("orbit");
    let input = input(true);
    apply(&f.host, &input).unwrap();
    assert!(observe(&f.host).is_some());

    f.kernel.set_down("orbit");
    assert!(
        observe(&f.host).is_none(),
        "an interface without IFF_UP must not report as converged"
    );

    apply(&f.host, &input).unwrap();
    assert!(f.kernel.is_up("orbit"));
    assert!(observe(&f.host).is_some());
}

#[test]
fn failed_dns_revert_returns_error_and_preserves_marker_for_retry() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    assert!(f.exists("wireguard/orbit.dns-link"));

    f.flag("revert-failure");
    assert_eq!(
        apply(&f.host, &input(false)).unwrap_err(),
        "wireguard.peer_dns_apply_failed"
    );
    assert!(
        f.exists("wireguard/orbit.dns-link"),
        "marker must remain on disk so the next converge retries resolvectl revert"
    );

    f.unflag("revert-failure");
    apply(&f.host, &input(false)).unwrap();
    assert!(!f.exists("wireguard/orbit.dns-link"));
}

#[test]
fn host_commands_enforce_timeout_and_use_clean_environment() {
    let f = Fixture::new("orbit");
    f.add_stub(
        "probe-tool",
        "#!/bin/bash\nif [ \"$1\" = sleep ]; then sleep 5; else printf '%s|%s\\n' \"${HOME:-unset}\" \"$PATH\"; fi\n",
    );

    let out = f.host.read("probe-tool", &["env"]).unwrap();
    assert_eq!(out, "unset|/usr/sbin:/usr/bin:/sbin:/bin");

    let start = std::time::Instant::now();
    assert_eq!(
        f.host.read_bounded(
            std::time::Duration::from_millis(150),
            "probe-tool",
            &["sleep"]
        ),
        None
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(2),
        "timed-out tool must be killed promptly"
    );
}

#[test]
fn lan_peers_and_listen_port_validate_and_compute_probe_then_settle_desired() {
    let f = Fixture::new("orbit");
    let peer_key = other_public();
    let now = std::time::Duration::from_secs(1_800_000_000);
    let raw = json!({
        "address": "10.6.0.5/24",
        "listen_port": 51820,
        "hub": {"public_key": HUB, "endpoint": "vpn.example.net:51820", "allowed_ips": "10.6.0.0/24"},
        "lan_peers": [{
            "name": "mini",
            "public_key": peer_key,
            "endpoint": "192.168.6.30:51820",
            "allowed_ips": "10.6.0.6/32"
        }],
        "dns": {"server": "10.6.0.1", "domains": ["orbit"]}
    });
    let parsed: Input = serde_json::from_value(raw).unwrap();
    assert_eq!(parsed.listen_port, Some(51820));
    assert_eq!(parsed.lan_peers.len(), 1);
    parsed.validate().unwrap();
    assert!(render(&parsed).contains("ListenPort = 51820\n"));

    // Probe phase: hub peer unchanged, listen_port set, LAN peer added without AllowedIPs and keepalive 25.
    let probe = desired_for_phase(&f.host, &parsed, None, now, LanPhase::Probe).unwrap();
    assert_eq!(probe.listen_port, Some(51820));
    assert_eq!(probe.peers.len(), 2);
    assert_eq!(keys::encode(&probe.peers[0].public_key), HUB);
    assert_eq!(
        probe.peers[0].allowed_ips,
        vec!["10.6.0.0/24".parse().unwrap()]
    );
    assert_eq!(probe.peers[0].keepalive, 25);
    assert_eq!(keys::encode(&probe.peers[1].public_key), peer_key);
    assert!(probe.peers[1].allowed_ips.is_empty());
    assert_eq!(probe.peers[1].keepalive, 25);
    assert_eq!(
        probe.peers[1].endpoint,
        vec!["192.168.6.30:51820".parse().unwrap()]
    );

    // Settle phase with a fresh handshake promotes the LAN peer to its /32 AllowedIPs.
    converge_at(&f.host, &parsed, "probe".into(), now - LAN_PROBE_DEADLINE).unwrap();
    let live_with_handshake = DeviceState {
        peers: vec![crate::kernel::PeerState {
            public_key: keys::decode_public(&peer_key).unwrap(),
            endpoint: Some("192.168.6.30:51820".parse().unwrap()),
            keepalive: 25,
            last_handshake: Some(now - std::time::Duration::from_secs(3)),
            ..Default::default()
        }],
        ..Default::default()
    };
    let settled = desired_for_phase(
        &f.host,
        &parsed,
        Some(&live_with_handshake),
        now,
        LanPhase::Settle,
    )
    .unwrap();
    assert_eq!(settled.peers.len(), 2);
    assert_eq!(
        settled.peers[1].allowed_ips,
        vec!["10.6.0.6/32".parse().unwrap()]
    );

    // Invalid listen_port or lan_peers are rejected.
    let mut bad_port = parsed.clone();
    bad_port.listen_port = Some(0);
    assert!(bad_port.validate().unwrap_err().contains("listen_port"));

    let mut bad_cidr = parsed.clone();
    bad_cidr.lan_peers[0].allowed_ips = "10.6.0.0/24".parse().unwrap();
    assert!(
        bad_cidr
            .validate()
            .unwrap_err()
            .contains("lan_peers.allowed_ips")
    );

    let mut hub_key = parsed.clone();
    hub_key.lan_peers[0].public_key = HUB.into();
    assert!(
        hub_key
            .validate()
            .unwrap_err()
            .contains("lan_peers.public_key")
    );

    // Non-member (empty lan_peers, no listen_port) stays identical to legacy behavior.
    let legacy = input(true);
    let encoded = serde_json::to_value(&legacy).unwrap();
    assert!(encoded.get("listen_port").is_none());
    assert!(encoded.get("lan_peers").is_none());
    assert!(!render(&legacy).contains("ListenPort"));
    let legacy_desired = desired_for_phase(&f.host, &legacy, None, now, LanPhase::Probe).unwrap();
    assert_eq!(legacy_desired.listen_port, None);
    assert_eq!(legacy_desired.peers.len(), 1);
    assert_eq!(keys::encode(&legacy_desired.peers[0].public_key), HUB);
}

#[test]
fn lan_peers_promote_on_handshake_remove_on_silence_and_report_paths() {
    use crate::health::{Tunnel, tunnel};
    use orbit_proto::state::WireGuardPeerPath;

    let f = Fixture::new("orbit");
    let now = std::time::Duration::from_secs(1_800_000_000);
    let reachable_key = other_public();
    let silent_key = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCA=".to_owned();

    let mut cfg = input(false);
    cfg.listen_port = Some(51820);
    cfg.lan_peers = vec![
        LanPeer {
            name: "sabre".into(),
            public_key: reachable_key.clone(),
            endpoint: "192.168.6.20:51820".into(),
            allowed_ips: "10.6.0.6/32".parse().unwrap(),
        },
        LanPeer {
            name: "mini".into(),
            public_key: silent_key.clone(),
            endpoint: "192.168.6.30:51820".into(),
            allowed_ips: "10.6.0.7/32".parse().unwrap(),
        },
    ];

    converge_at(&f.host, &cfg, "digest-lan".into(), now).unwrap();
    assert_eq!(f.kernel.listen_port("orbit"), Some(51820));
    assert!(
        observe(&f.host).is_some(),
        "probing LAN peers with empty AllowedIPs must still observe as converged"
    );

    // Immediately after converge: hub has /24; both LAN peers are present with empty AllowedIPs.
    let live = f.kernel.device("orbit").unwrap().unwrap();
    assert_eq!(live.peers.len(), 3);
    assert_eq!(
        live.peer(&keys::decode_public(&reachable_key).unwrap())
            .unwrap()
            .allowed_ips,
        Vec::<IpNet>::new()
    );
    assert_eq!(
        live.peer(&keys::decode_public(&silent_key).unwrap())
            .unwrap()
            .allowed_ips,
        Vec::<IpNet>::new()
    );
    assert_eq!(
        probe_lan_peers_at(&f.host, now).unwrap(),
        ProbeOutcome::NeedsSettle
    );

    // While probing, both LAN peers report path = "hub" (no /32 installed yet).
    let Tunnel::Up { peers, .. } = tunnel(&f.host).unwrap() else {
        panic!("tunnel up");
    };
    assert_eq!(
        peers
            .iter()
            .find(|p| p.public_key == HUB)
            .and_then(|p| p.path),
        None
    );
    assert_eq!(
        peers
            .iter()
            .find(|p| p.public_key == reachable_key)
            .and_then(|p| p.path),
        Some(WireGuardPeerPath::Hub)
    );

    // Hub and reachable LAN peer complete a handshake; silent peer never answers.
    let settle_now = now + LAN_PROBE_DEADLINE;
    f.kernel.set_traffic(
        "orbit",
        HUB,
        Some(settle_now - std::time::Duration::from_secs(2)),
        100,
        200,
    );
    f.kernel.set_traffic(
        "orbit",
        &reachable_key,
        Some(settle_now - std::time::Duration::from_secs(1)),
        40,
        50,
    );

    assert_eq!(
        settle_lan_peers_at(&f.host, settle_now).unwrap(),
        SettleOutcome::Changed
    );
    assert!(
        observe(&f.host).is_some(),
        "promoted + removed LAN peer state must observe as converged"
    );

    // Reachable peer is promoted to /32; silent peer is completely removed from the kernel device;
    // hub peer is untouched.
    let live = f.kernel.device("orbit").unwrap().unwrap();
    assert_eq!(live.peers.len(), 2);
    assert_eq!(
        live.peer(&keys::decode_public(HUB).unwrap())
            .unwrap()
            .allowed_ips,
        vec!["10.6.0.0/24".parse().unwrap()]
    );
    assert_eq!(
        live.peer(&keys::decode_public(&reachable_key).unwrap())
            .unwrap()
            .allowed_ips,
        vec!["10.6.0.6/32".parse().unwrap()]
    );
    assert!(
        live.peer(&keys::decode_public(&silent_key).unwrap())
            .is_none(),
        "silent LAN peer must be removed so traffic keeps using the hub"
    );

    // Observation reports path = "lan" for promoted peer, path = "hub" (with handshake None) for
    // the removed peer, and path = None for the hub peer.
    let Tunnel::Up { peers, .. } = tunnel(&f.host).unwrap() else {
        panic!("tunnel up");
    };
    let hub_obs = peers.iter().find(|p| p.public_key == HUB).unwrap();
    let lan_obs = peers
        .iter()
        .find(|p| p.public_key == reachable_key)
        .unwrap();
    let fallback_obs = peers.iter().find(|p| p.public_key == silent_key).unwrap();
    assert_eq!(hub_obs.path, None);
    assert_eq!(lan_obs.path, Some(WireGuardPeerPath::Lan));
    assert_eq!(
        lan_obs.last_handshake,
        Some(settle_now - std::time::Duration::from_secs(1))
    );
    assert_eq!(fallback_obs.path, Some(WireGuardPeerPath::Hub));
    assert_eq!(fallback_obs.last_handshake, None);
    assert_eq!((fallback_obs.rx_bytes, fallback_obs.tx_bytes), (None, None));
}

#[test]
fn listen_port_change_keeps_hub_peer_and_session_intact() {
    let f = Fixture::new("orbit");
    let now = std::time::Duration::from_secs(1_800_000_000);
    let mut cfg = input(false);
    converge_at(&f.host, &cfg, "d1".into(), now).unwrap();
    let link_index = f.kernel.index("orbit").unwrap();
    f.kernel.set_traffic(
        "orbit",
        HUB,
        Some(now - std::time::Duration::from_secs(5)),
        12,
        34,
    );
    assert_eq!(f.kernel.listen_port("orbit"), Some(0));

    // Bind listen_port = 51820 on the running interface without adding any LAN peers.
    cfg.listen_port = Some(51820);
    f.kernel.clear_log();
    converge_at(&f.host, &cfg, "d2".into(), now).unwrap();

    assert_eq!(
        f.kernel.index("orbit"),
        Some(link_index),
        "link must not be recreated"
    );
    assert_eq!(f.kernel.listen_port("orbit"), Some(51820));
    // Only the listen port was pushed; the hub peer was not even re-sent or touched.
    assert_eq!(
        f.kernel.log(),
        vec!["configure orbit peers=0 key port=51820"]
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    let hub = device.peer(&keys::decode_public(HUB).unwrap()).unwrap();
    assert_eq!(hub.allowed_ips, vec!["10.6.0.0/24".parse().unwrap()]);
    assert_eq!(hub.keepalive, 25);
    assert_eq!(
        hub.last_handshake,
        Some(now - std::time::Duration::from_secs(5))
    );
    assert!(observe(&f.host).is_some());

    // Changing the kernel's listen port behind our back makes observe report drift.
    let priv_key = host::private_key(&f.host).unwrap();
    f.kernel
        .configure(
            "orbit",
            &crate::kernel::DeviceConfig {
                private_key: priv_key,
                listen_port: Some(41111),
                peers: Vec::new(),
            },
        )
        .unwrap();
    assert!(observe(&f.host).is_none());
}

#[test]
fn non_member_is_unchanged_and_probe_is_idle() {
    use crate::health::{Tunnel, tunnel};

    let f = Fixture::new("orbit");
    let now = std::time::Duration::from_secs(1_800_000_000);
    let cfg = input(false);
    converge_at(&f.host, &cfg, "d-non-member".into(), now).unwrap();

    assert_eq!(
        probe_lan_peers_at(&f.host, now).unwrap(),
        ProbeOutcome::Idle
    );
    assert_eq!(
        settle_lan_peers_at(&f.host, now).unwrap(),
        SettleOutcome::Unchanged
    );
    assert_eq!(f.live_peers(), vec![(HUB.to_owned(), "10.6.0.0/24".into())]);
    let Tunnel::Up { peers, .. } = tunnel(&f.host).unwrap() else {
        panic!("tunnel up");
    };
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].public_key, HUB);
    assert_eq!(peers[0].path, None);
}

#[test]
fn expired_promoted_lan_peer_demotes_on_trigger_and_removes_on_settle() {
    let f = Fixture::new("orbit");
    let t0 = std::time::Duration::from_secs(1_800_000_000);
    let peer_key = other_public();
    let mut cfg = input(false);
    cfg.listen_port = Some(51820);
    cfg.lan_peers = vec![LanPeer {
        name: "sabre".into(),
        public_key: peer_key.clone(),
        endpoint: "192.168.6.20:51820".into(),
        allowed_ips: "10.6.0.6/32".parse().unwrap(),
    }];

    // Converge -> handshake -> settle promotes sabre to /32.
    converge_at(&f.host, &cfg, "d1".into(), t0).unwrap();
    f.kernel.set_traffic(
        "orbit",
        &peer_key,
        Some(t0 + std::time::Duration::from_secs(2)),
        10,
        20,
    );
    assert_eq!(
        settle_lan_peers_at(&f.host, t0 + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );

    // While handshake is fresh, a network trigger keeps sabre promoted without touching it.
    f.kernel.clear_log();
    assert_eq!(
        probe_lan_peers_at(&f.host, t0 + std::time::Duration::from_secs(60)).unwrap(),
        ProbeOutcome::Settled
    );
    assert!(f.kernel.log().is_empty());

    // Once the handshake expires (> 180s), a trigger demotes sabre to empty AllowedIPs immediately
    // so traffic returns to the hub during the probe window.
    let expired_at = t0 + std::time::Duration::from_secs(300);
    assert_eq!(
        probe_lan_peers_at(&f.host, expired_at).unwrap(),
        ProbeOutcome::NeedsSettle
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert!(
        device
            .peer(&keys::decode_public(&peer_key).unwrap())
            .unwrap()
            .allowed_ips
            .is_empty()
    );

    // Still no new handshake at settle -> sabre is removed completely.
    assert_eq!(
        settle_lan_peers_at(&f.host, expired_at + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert!(
        device
            .peer(&keys::decode_public(&peer_key).unwrap())
            .is_none()
    );

    // If sabre's endpoint later changes and handshakes, it promotes again cleanly.
    cfg.lan_peers[0].endpoint = "192.168.6.99:51820".into();
    let later = expired_at + std::time::Duration::from_secs(30);
    converge_at(&f.host, &cfg, "d2".into(), later).unwrap();
    f.kernel.set_traffic(
        "orbit",
        &peer_key,
        Some(later + std::time::Duration::from_secs(1)),
        5,
        5,
    );
    assert_eq!(
        settle_lan_peers_at(&f.host, later + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );
    assert_eq!(
        f.kernel.endpoint_of("orbit", &peer_key),
        Some("192.168.6.99:51820".parse().unwrap())
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert_eq!(
        device
            .peer(&keys::decode_public(&peer_key).unwrap())
            .unwrap()
            .allowed_ips,
        vec!["10.6.0.6/32".parse().unwrap()]
    );
}

#[test]
fn fenced_former_hub_with_cluster_listen_port_still_boots_as_peer() {
    let f = Fixture::new("orbit");
    let now = std::time::Duration::from_secs(1_800_000_000);
    let mut cfg = input(false);
    cfg.listen_port = Some(51820);
    converge_at(&f.host, &cfg, "d-fenced".into(), now).unwrap();
    f.host
        .publish_private(&f.host.fence(), b"fenced by a hub relocation\n")
        .unwrap();

    // `wireguard_up` must NOT refuse a peer file just because it carries ListenPort = 51820.
    crate::boot::up(&f.host).unwrap();
    assert_eq!(f.kernel.listen_port("orbit"), Some(51820));
}

#[test]
fn hub_switch_leaves_new_hub_intact_across_probe_settle_and_observation() {
    use crate::handoff;
    use crate::health::{Tunnel, tunnel};

    let f = Fixture::new("orbit");
    let now = std::time::Duration::from_secs(1_800_000_000);
    let lan_a = other_public();
    let lan_b = "CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCA=".to_owned();
    let hub_2 = "DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDA=".to_owned();

    // Converge with H1 + two LAN peers and promote lan_a.
    let mut cfg = input(false);
    cfg.listen_port = Some(51820);
    cfg.lan_peers = vec![
        LanPeer {
            name: "sabre".into(),
            public_key: lan_a.clone(),
            endpoint: "192.168.6.20:51820".into(),
            allowed_ips: "10.6.0.6/32".parse().unwrap(),
        },
        LanPeer {
            name: "shark".into(),
            public_key: lan_b.clone(),
            endpoint: "192.168.6.21:51820".into(),
            allowed_ips: "10.6.0.7/32".parse().unwrap(),
        },
    ];
    converge_at(&f.host, &cfg, "d-h1".into(), now).unwrap();
    f.kernel.set_traffic(
        "orbit",
        &lan_a,
        Some(now + std::time::Duration::from_secs(2)),
        10,
        20,
    );
    assert_eq!(
        settle_lan_peers_at(&f.host, now + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );

    // Execute staged hub switch from H1 to H2 (leaves peer_input pointing at H1).
    let prior = handoff::snapshot(&f.host).unwrap();
    let switched =
        handoff::render_peer_switch(&f.host, &prior, "203.0.113.9:51820", &hub_2).unwrap();
    handoff::apply_switch(&f.host, &switched).unwrap();

    // Probe and settle must be complete no-ops and leave H2 untouched.
    f.kernel.clear_log();
    let after_switch = now + std::time::Duration::from_secs(20);
    assert_eq!(
        probe_lan_peers_at(&f.host, after_switch).unwrap(),
        ProbeOutcome::Idle
    );
    assert_eq!(
        settle_lan_peers_at(&f.host, after_switch + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Unchanged
    );
    assert!(
        f.kernel.log().is_empty(),
        "probe/settle must not write to the kernel after a hub switch: {:?}",
        f.kernel.log()
    );

    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert_eq!(device.peers.len(), 1);
    let h2 = device
        .peer(&keys::decode_public(&hub_2).unwrap())
        .expect("H2 must remain live");
    assert_eq!(h2.endpoint, Some("203.0.113.9:51820".parse().unwrap()));
    assert_eq!(h2.allowed_ips, vec!["10.6.0.0/24".parse().unwrap()]);
    assert!(device.peer(&keys::decode_public(HUB).unwrap()).is_none());

    // Observation must also ignore stale H1 peer_input and report only H2.
    let Tunnel::Up { peers, .. } = tunnel(&f.host).unwrap() else {
        panic!("tunnel up");
    };
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].public_key, hub_2);
    assert_eq!(peers[0].path, None);
}

#[test]
fn withdrawing_lan_route_demotes_promoted_peer_immediately_while_unrelated_route_keeps_it() {
    use crate::health::{Tunnel, tunnel};
    use orbit_proto::lan_route::EndpointRoute;
    use orbit_proto::state::WireGuardPeerPath;

    let f = Fixture::new("orbit");
    let t0 = std::time::Duration::from_secs(1_800_000_000);
    let peer_key = other_public();
    let peer_ip: std::net::IpAddr = "192.168.6.20".parse().unwrap();
    let lan_route = EndpointRoute {
        out_interface: 2,
        source_ip: Some("192.168.6.10".parse().unwrap()),
    };
    f.kernel
        .set_endpoint_route(peer_ip, Some(lan_route.clone()));

    let mut cfg = input(false);
    cfg.listen_port = Some(51820);
    cfg.lan_peers = vec![LanPeer {
        name: "sabre".into(),
        public_key: peer_key.clone(),
        endpoint: "192.168.6.20:51820".into(),
        allowed_ips: "10.6.0.6/32".parse().unwrap(),
    }];

    // Converge -> handshake -> settle promotes sabre and records (oif=2, src=192.168.6.10).
    converge_at(&f.host, &cfg, "d-route".into(), t0).unwrap();
    f.kernel.set_traffic(
        "orbit",
        &peer_key,
        Some(t0 + std::time::Duration::from_secs(2)),
        10,
        20,
    );
    assert_eq!(
        settle_lan_peers_at(&f.host, t0 + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );

    // Unrelated route change (e.g. Incus/Docker bridge added): LAN endpoint route is unchanged,
    // so promoted peers stay completely untouched with zero kernel writes.
    f.kernel
        .add_link("incusbr0", Some("bridge"), &["10.99.0.1/24"]);
    f.kernel.clear_log();
    let t1 = t0 + std::time::Duration::from_secs(15);
    assert_eq!(
        probe_lan_peers_at(&f.host, t1).unwrap(),
        ProbeOutcome::Settled
    );
    assert!(f.kernel.log().is_empty());
    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert_eq!(
        device
            .peer(&keys::decode_public(&peer_key).unwrap())
            .unwrap()
            .allowed_ips,
        vec!["10.6.0.6/32".parse().unwrap()]
    );

    // Withdraw the LAN route right after a fresh handshake (only 13 s old, well under 180 s!):
    // peer must be demoted immediately to empty AllowedIPs so traffic goes back to the hub.
    f.kernel.withdraw_endpoint_route(peer_ip);
    let t2 = t0 + std::time::Duration::from_secs(16);
    assert_eq!(
        probe_lan_peers_at(&f.host, t2).unwrap(),
        ProbeOutcome::NeedsSettle
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    let demoted = device
        .peer(&keys::decode_public(&peer_key).unwrap())
        .unwrap();
    assert!(
        demoted.allowed_ips.is_empty(),
        "withdrawn LAN route must immediately clear /32 so traffic falls back to hub"
    );
    assert_eq!(
        demoted.last_handshake, None,
        "stale handshake must be cleared so settle requires a fresh handshake"
    );
    // Hub peer remains untouched and observation immediately reports path = "hub".
    assert_eq!(
        device
            .peer(&keys::decode_public(HUB).unwrap())
            .unwrap()
            .allowed_ips,
        vec!["10.6.0.0/24".parse().unwrap()]
    );
    let Tunnel::Up { peers, .. } = tunnel(&f.host).unwrap() else {
        panic!("tunnel up");
    };
    assert_eq!(
        peers
            .iter()
            .find(|p| p.public_key == peer_key)
            .and_then(|p| p.path),
        Some(WireGuardPeerPath::Hub)
    );

    // After the 10 s settle with no route / no handshake, the peer is removed completely.
    assert_eq!(
        settle_lan_peers_at(&f.host, t2 + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert!(
        device
            .peer(&keys::decode_public(&peer_key).unwrap())
            .is_none()
    );

    // Route returns on a different interface/source, peer re-promotes, then source IP changes:
    // source-IP change also demotes immediately and re-probes.
    let route_a = EndpointRoute {
        out_interface: 3,
        source_ip: Some("192.168.7.10".parse().unwrap()),
    };
    f.kernel.set_endpoint_route(peer_ip, Some(route_a));
    let third = t2 + std::time::Duration::from_secs(20);
    assert_eq!(
        probe_lan_peers_at(&f.host, third).unwrap(),
        ProbeOutcome::NeedsSettle
    );
    f.kernel.set_traffic(
        "orbit",
        &peer_key,
        Some(third + std::time::Duration::from_secs(1)),
        5,
        5,
    );
    assert_eq!(
        settle_lan_peers_at(&f.host, third + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );
    assert_eq!(
        f.kernel
            .device("orbit")
            .unwrap()
            .unwrap()
            .peer(&keys::decode_public(&peer_key).unwrap())
            .unwrap()
            .allowed_ips,
        vec!["10.6.0.6/32".parse().unwrap()]
    );

    // Preferred source IP changes on the same interface -> immediate demote.
    let route_b = EndpointRoute {
        out_interface: 3,
        source_ip: Some("192.168.7.99".parse().unwrap()),
    };
    f.kernel.set_endpoint_route(peer_ip, Some(route_b));
    let t4 = third + std::time::Duration::from_secs(15);
    assert_eq!(
        probe_lan_peers_at(&f.host, t4).unwrap(),
        ProbeOutcome::NeedsSettle
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert!(
        device
            .peer(&keys::decode_public(&peer_key).unwrap())
            .unwrap()
            .allowed_ips
            .is_empty()
    );
}

#[test]
fn remote_initiated_handshake_before_probe_promotes_both_sides_and_keeps_hub_unchanged() {
    let node_a = Fixture::new("orbit");
    let node_b = Fixture::new("orbit");
    let t0 = std::time::Duration::from_secs(1_800_000_000);
    let key_a = public();
    let key_b = other_public();

    node_b.host.ensure_directory().unwrap();
    fs::write(node_b.host.key(), format!("{OTHER_PRIVATE}\n")).unwrap();

    let mut cfg_a = input(false);
    cfg_a.address = "10.6.0.5/24".parse().unwrap();
    cfg_a.listen_port = Some(51820);
    cfg_a.lan_peers = vec![LanPeer {
        name: "node-b".into(),
        public_key: key_b.clone(),
        endpoint: "192.168.6.20:51820".into(),
        allowed_ips: "10.6.0.6/32".parse().unwrap(),
    }];

    let mut cfg_b = input(false);
    cfg_b.address = "10.6.0.6/24".parse().unwrap();
    cfg_b.listen_port = Some(51820);
    cfg_b.lan_peers = vec![LanPeer {
        name: "node-a".into(),
        public_key: key_a.clone(),
        endpoint: "192.168.6.10:51820".into(),
        allowed_ips: "10.6.0.5/32".parse().unwrap(),
    }];

    converge_at(&node_a.host, &cfg_a, "da".into(), t0).unwrap();
    converge_at(&node_b.host, &cfg_b, "db".into(), t0).unwrap();
    node_a.kernel.set_traffic("orbit", HUB, Some(t0), 111, 222);
    node_b.kernel.set_traffic("orbit", HUB, Some(t0), 333, 444);

    // Remote side (`node_a`) initiates handshake before `node_b`'s probe runs.
    let hs_at = t0 + std::time::Duration::from_secs(1);
    node_a
        .kernel
        .set_traffic("orbit", &key_b, Some(hs_at), 0, 0);
    node_b
        .kernel
        .set_traffic("orbit", &key_a, Some(hs_at), 0, 0);

    assert_eq!(
        probe_lan_peers_at(&node_b.host, t0 + std::time::Duration::from_secs(2)).unwrap(),
        ProbeOutcome::NeedsSettle
    );

    let settle_at = t0 + LAN_PROBE_DEADLINE;
    assert_eq!(
        settle_lan_peers_at(&node_a.host, settle_at).unwrap(),
        SettleOutcome::Changed
    );
    assert_eq!(
        settle_lan_peers_at(&node_b.host, settle_at).unwrap(),
        SettleOutcome::Changed
    );

    let dev_a = node_a.kernel.device("orbit").unwrap().unwrap();
    let dev_b = node_b.kernel.device("orbit").unwrap().unwrap();
    assert_eq!(
        dev_a
            .peer(&keys::decode_public(&key_b).unwrap())
            .unwrap()
            .allowed_ips,
        vec!["10.6.0.6/32".parse().unwrap()]
    );
    assert_eq!(
        dev_b
            .peer(&keys::decode_public(&key_a).unwrap())
            .unwrap()
            .allowed_ips,
        vec!["10.6.0.5/32".parse().unwrap()]
    );

    // Hub peer stats and allowed_ips remain completely untouched on both sides.
    let hub_a = dev_a.peer(&keys::decode_public(HUB).unwrap()).unwrap();
    let hub_b = dev_b.peer(&keys::decode_public(HUB).unwrap()).unwrap();
    assert_eq!((hub_a.rx_bytes, hub_a.tx_bytes), (111, 222));
    assert_eq!((hub_b.rx_bytes, hub_b.tx_bytes), (333, 444));
    assert_eq!(hub_a.allowed_ips, vec!["10.6.0.0/24".parse().unwrap()]);
    assert_eq!(hub_b.allowed_ips, vec!["10.6.0.0/24".parse().unwrap()]);
}

use std::os::unix::fs::PermissionsExt;
fn linux_lan_probe() -> (Fixture, Duration, String) {
    let f = Fixture::new("orbit");
    let start = Duration::from_secs(1_800_000_000);
    let key = other_public();
    let mut cfg = input(false);
    cfg.listen_port = Some(51820);
    cfg.lan_peers.push(LanPeer {
        name: "sabre".into(),
        public_key: key.clone(),
        endpoint: "192.168.6.20:51820".into(),
        allowed_ips: "10.6.0.6/32".parse().unwrap(),
    });
    converge_at(&f.host, &cfg, "probe".into(), start).unwrap();
    f.kernel.set_traffic("orbit", &key, Some(start), 10, 20);
    (f, start, key)
}

#[test]
fn linux_lan_route_change_demotes() {
    let (f, start, key) = linux_lan_probe();
    let raw = keys::decode_public(&key).unwrap();
    let settle = start + LAN_PROBE_DEADLINE;
    roam_lan_peer(&f);
    assert_eq!(
        settle_lan_peers_at(&f.host, settle).unwrap(),
        SettleOutcome::Reprobing
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    let peer = device.peer(&raw).unwrap();
    assert!(peer.allowed_ips.is_empty());
    assert_eq!(peer.last_handshake, None);
    f.kernel.set_traffic("orbit", &key, Some(settle), 1, 2);
    assert_eq!(
        settle_lan_peers_at(&f.host, settle + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert_eq!(
        device.peer(&raw).unwrap().allowed_ips,
        vec!["10.6.0.6/32".parse().unwrap()]
    );
}

#[test]
fn linux_lan_stale_handshake_demotes_on_trigger() {
    let (f, start, key) = linux_lan_probe();
    assert_eq!(
        settle_lan_peers_at(&f.host, start + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );
    let expiry = start + orbit_proto::lan_route::HANDSHAKE_LIFETIME;
    assert_eq!(
        probe_lan_peers_at(&f.host, expiry).unwrap(),
        ProbeOutcome::Settled
    );
    assert_eq!(
        probe_lan_peers_at(&f.host, expiry + Duration::from_nanos(1)).unwrap(),
        ProbeOutcome::NeedsSettle
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    let peer = device.peer(&keys::decode_public(&key).unwrap()).unwrap();
    assert!(peer.allowed_ips.is_empty());
    assert_eq!(peer.last_handshake, None);
}

fn roam_lan_peer(f: &Fixture) {
    f.kernel.set_endpoint_route(
        "192.168.6.20".parse().unwrap(),
        Some(orbit_proto::lan_route::EndpointRoute {
            out_interface: 3,
            source_ip: Some("192.168.7.10".parse().unwrap()),
        }),
    );
}

fn assert_route_save_fails<T: std::fmt::Debug>(
    f: &Fixture,
    apply: impl FnOnce() -> Result<T, String>,
) {
    let path = f.host.lan_routes();
    let before = fs::read(&path).unwrap();
    let dir = path.parent().unwrap();
    let original = fs::metadata(dir).unwrap().permissions();
    // Atomic replacement requires directory write access. Keep the old pin readable.
    fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
    let outcome = apply();
    fs::set_permissions(dir, original).unwrap();
    assert!(fs::read(path).unwrap() == before, "previous pin changed");
    assert!(
        outcome
            .unwrap_err()
            .starts_with("wireguard.lan_routes_save_failed:")
    );
}

#[test]
fn linux_lan_failed_reprobe_pin_does_not_rearm_settle() {
    let (f, start, key) = linux_lan_probe();
    let raw = keys::decode_public(&key).unwrap();
    let ip = "192.168.6.20".parse().unwrap();
    let route_a = f.kernel.endpoint_route(ip).unwrap();
    roam_lan_peer(&f);
    let at = start + LAN_PROBE_DEADLINE;
    assert_route_save_fails(&f, || settle_lan_peers_at(&f.host, at));
    // No replacement may handshake on B while the file still identifies A.
    assert!(
        f.kernel
            .device("orbit")
            .unwrap()
            .unwrap()
            .peer(&raw)
            .is_none()
    );

    f.kernel.set_endpoint_route(ip, route_a);
    let returned = at + LAN_PROBE_DEADLINE;
    assert_eq!(
        probe_lan_peers_at(&f.host, returned).unwrap(),
        ProbeOutcome::NeedsSettle
    );
    // Even a reported handshake from the time on B cannot qualify on A.
    f.kernel
        .set_traffic("orbit", &key, Some(at + Duration::from_secs(1)), 1, 2);
    let settle = returned + LAN_PROBE_DEADLINE;
    assert_eq!(
        settle_lan_peers_at(&f.host, settle).unwrap(),
        SettleOutcome::Changed
    );
    assert_eq!(f.live_peers(), vec![(HUB.into(), "10.6.0.0/24".into())]);

    assert_eq!(
        probe_lan_peers_at(&f.host, settle).unwrap(),
        ProbeOutcome::NeedsSettle
    );
    f.kernel.set_traffic("orbit", &key, Some(settle), 3, 4);
    assert_eq!(
        settle_lan_peers_at(&f.host, settle + LAN_PROBE_DEADLINE).unwrap(),
        SettleOutcome::Changed
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert_eq!(
        device.peer(&raw).unwrap().allowed_ips,
        vec!["10.6.0.6/32".parse().unwrap()]
    );
}

#[test]
fn linux_lan_failed_converge_pin_leaves_replacement_absent() {
    let (f, start, _) = linux_lan_probe();
    let device = f.kernel.device("orbit").unwrap().unwrap();
    let (_, cfg) = read_saved(&f.host, &device).unwrap();
    roam_lan_peer(&f);
    // Converge restores directory permissions during key setup. Deny writes
    // again when it resolves the LAN endpoint, before it applies the plan.
    let mut host = f.host.clone();
    let dir = host.wireguard.clone();
    let resolve = host.resolver.clone();
    host.resolver = std::sync::Arc::new(move |endpoint| {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500))?;
        resolve(endpoint)
    });
    assert_route_save_fails(&f, || {
        converge_at(&host, &cfg, "roam".into(), start + LAN_PROBE_DEADLINE)
    });
    assert_eq!(f.live_peers(), vec![(HUB.into(), "10.6.0.0/24".into())]);
}

#[test]
fn linux_lan_failed_promotion_save_preserves_route_baseline() {
    let (f, start, key) = linux_lan_probe();
    let at = start + LAN_PROBE_DEADLINE;
    assert_route_save_fails(&f, || settle_lan_peers_at(&f.host, at));
    let raw = keys::decode_public(&key).unwrap();
    let device = f.kernel.device("orbit").unwrap().unwrap();
    assert_eq!(
        device.peer(&raw).unwrap().allowed_ips,
        vec!["10.6.0.6/32".parse().unwrap()]
    );
    roam_lan_peer(&f);
    assert_eq!(
        probe_lan_peers_at(&f.host, at).unwrap(),
        ProbeOutcome::NeedsSettle
    );
    let device = f.kernel.device("orbit").unwrap().unwrap();
    let peer = device.peer(&raw).unwrap();
    assert!(peer.allowed_ips.is_empty());
    assert_eq!(peer.last_handshake, None);
}
