//! A node's own tunnel and split DNS against the sandbox of [`super::super::fixture`]. Port of the old
//! `wireguard_peer_tests.rs` and `peer_dns_tests.rs` cases that apply to a converge (keys made once and kept, no key on
//! a command line, routing domains never expand, the uplink check, the marker), plus the restore of a lost config.

use super::super::fixture::{Fixture, OTHER_PRIVATE, OTHER_PUBLIC, PUBLIC};
use super::super::peer_dns::{Check, usable_uplink};
use super::*;

const HUB: &str = "HHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHHH=";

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
    let f = Fixture::new("orbit-omega");
    f.write(
        "state/other-addresses",
        "3: orbit    inet 10.6.0.4/24 scope global orbit\n3: orbit    inet 10.6.0.5/32 scope global secondary orbit\n",
    );
    assert_eq!(
        apply(&f.host, &input(true)).unwrap_err(),
        "wireguard.address_in_use: 10.6.0.5 is already assigned to orbit"
    );
    assert!(!f.host.key().exists());
    assert!(!f.host.config().exists());
    assert!(!f.exists("state/active"));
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
            public_key: PUBLIC.to_owned(),
        })
    );
    f.write("state/resolver/domain", "~orbit\n");
    assert!(observe(&f.host).is_none());
}

#[test]
fn a_new_node_makes_its_key_once_and_reports_only_the_public_key() {
    let f = Fixture::new("orbit");
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["public_key"], PUBLIC);
    assert_eq!(out["key_created"], true);
    assert!(
        !out.to_string().contains("BBBB"),
        "no private key in the output"
    );
    let again = apply(&f.host, &input(true)).unwrap();
    assert_eq!(again["key_created"], false);
    assert_eq!(again["config_changed"], false);
    assert_eq!(again["restarted"], false);
    assert!(
        !f.commands().join("\n").contains("BBBB"),
        "no private key on a command line"
    );
}

#[test]
fn renders_the_tunnel_and_the_dns_hook() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    let conf = f.read("wireguard/orbit.conf");
    assert_eq!(
        conf,
        format!(
            "# Managed by Orbit.\n[Interface]\nAddress = 10.6.0.5/24\nPostUp = wg set %i private-key {key}\n\
             PostUp = resolvectl dns %i 10.6.0.1; resolvectl domain %i \\~orbit \\~test; case \"$(resolvectl default-route %i 2>/dev/null)\" in *:no|*\" no\") ;; *) resolvectl default-route %i no ;; esac\n\n\
             [Peer]\nPublicKey = {HUB}\nEndpoint = vpn.example.net:51820\nAllowedIPs = 10.6.0.0/24\nPersistentKeepalive = 25\n",
            key = f.host.key().display()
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
}

#[test]
fn loads_the_local_apparmor_policy_before_starting_a_confined_peer() {
    let f = Fixture::new("orbit");
    f.write(
        "apparmor.d/wg-quick",
        "include if exists <local/wg-quick>\n",
    );

    apply(&f.host, &input(true)).unwrap();

    let local = f.read("apparmor.d/local/wg-quick");
    for rule in [
        "path=/org/freedesktop/resolve1\n",
        "interface=org.freedesktop.resolve1.Manager",
        r#"member="{RevertLink,GetLink,SetLinkDefaultRoute}""#,
        "path=/org/freedesktop/resolve1/link/*",
        "interface=org.freedesktop.DBus.Properties",
        r#"member="{Get,GetAll}""#,
        "file r /etc/nsswitch.conf,",
        "file r /etc/passwd,",
    ] {
        assert!(local.contains(rule), "local profile is missing {rule}");
    }
    assert!(f.exists("state/apparmor-loaded"));
    assert!(f.exists("state/active"));
    assert_eq!(f.read("state/resolver/default-route").trim(), "no");
}

#[test]
fn repairs_apparmor_for_a_running_peer_once_and_preserves_local_rules() {
    let f = Fixture::new("orbit");
    let input = input(true);
    apply(&f.host, &input).unwrap();
    f.write(
        "apparmor.d/wg-quick",
        "include if exists <local/wg-quick>\n",
    );
    fs::create_dir(f.root.join("apparmor.d/local")).unwrap();
    let custom = "  # Site policy\n  file r /etc/group,";
    f.write("apparmor.d/local/wg-quick", custom);
    assert!(observe(&f.host).is_none());

    f.clear_log();
    let out = apply(&f.host, &input).unwrap();
    assert_eq!(out["config_changed"], false);
    assert_eq!(out["restarted"], false);
    assert!(
        f.commands()
            .iter()
            .any(|cmd| cmd == "apparmor_parser -r ROOT/apparmor.d/wg-quick")
    );
    assert!(observe(&f.host).is_some());
    let local_path = f.root.join("apparmor.d/local/wg-quick");
    let local = fs::read_to_string(&local_path).unwrap();
    let modified = fs::metadata(&local_path).unwrap().modified().unwrap();
    assert!(local.starts_with(&format!("{custom}\n")));

    f.clear_log();
    apply(&f.host, &input).unwrap();
    assert_eq!(fs::read_to_string(&local_path).unwrap(), local);
    assert_eq!(
        fs::metadata(&local_path).unwrap().modified().unwrap(),
        modified
    );
    assert!(
        !f.commands()
            .iter()
            .any(|cmd| cmd.starts_with("apparmor_parser "))
    );
}

#[test]
fn skips_the_local_override_when_the_package_profile_is_absent() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    assert!(!f.exists("apparmor.d/local"));
    assert!(
        !f.commands()
            .iter()
            .any(|cmd| cmd.starts_with("apparmor_parser "))
    );
}

#[test]
fn retries_apparmor_after_a_failed_reload() {
    let f = Fixture::new("orbit");
    f.write(
        "apparmor.d/wg-quick",
        "include if exists <local/wg-quick>\n",
    );
    f.flag("apparmor-reload-failure");
    let err = apply(&f.host, &input(true)).unwrap_err();
    assert!(err.starts_with("wireguard.peer_apparmor_failed:"), "{err}");
    assert!(!f.exists("apparmor.d/local/wg-quick"));
    assert!(!f.exists("state/active"));

    f.unflag("apparmor-reload-failure");
    apply(&f.host, &input(true)).unwrap();
    assert!(f.exists("state/apparmor-loaded"));
    assert!(f.exists("state/active"));
}

#[test]
fn routing_domains_that_match_accounts_never_expand_to_home_directories() {
    let mut policy = input(true).dns.unwrap();
    policy.domains = vec!["root".into()];
    assert!(super::super::peer_dns::post_up(&policy).contains("resolvectl domain %i \\~root;"));
}

#[test]
fn repairs_live_dns_drift_without_restarting_the_tunnel() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    f.write("state/resolver/default-route", "yes\n");
    f.clear_log();
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["dns"]["changed"], true);
    assert_eq!(out["restarted"], false);
    assert_eq!(f.read("state/resolver/default-route").trim(), "no");
}

#[test]
fn a_node_that_lost_its_config_gets_it_back() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    let conf = f.read("wireguard/orbit.conf");
    fs::remove_file(f.host.config()).unwrap();
    f.unflag("active");
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["config_changed"], true);
    assert_eq!(out["restarted"], true);
    assert_eq!(out["key_created"], false);
    assert_eq!(f.read("wireguard/orbit.conf"), conf);
    assert!(f.exists("state/active"));
}

#[test]
fn a_node_that_lost_its_key_gets_a_new_pair() {
    let f = Fixture::new("orbit");
    f.host.ensure_directory().unwrap();
    fs::write(f.host.key(), format!("{OTHER_PRIVATE}\n")).unwrap();
    assert_eq!(
        apply(&f.host, &input(true)).unwrap()["public_key"],
        OTHER_PUBLIC
    );
    fs::remove_file(f.host.key()).unwrap();
    let out = apply(&f.host, &input(true)).unwrap();
    assert_eq!(out["key_created"], true);
    assert_eq!(out["public_key"], PUBLIC);
    assert_eq!(
        out["restarted"], false,
        "the file holds no key, so it did not change"
    );
    assert_eq!(
        f.read("state/live-key").trim(),
        super::super::fixture::PRIVATE,
        "the tunnel runs the new key"
    );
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
fn a_node_without_a_policy_drops_the_marker_and_the_link_settings() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    let out = apply(&f.host, &input(false)).unwrap();
    assert_eq!(out["dns"], json!(null));
    assert!(!f.exists("wireguard/orbit.dns-link"));
    assert!(!f.read("wireguard/orbit.conf").contains("resolvectl"));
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
fn a_failed_restart_puts_the_previous_file_back() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    let before = f.read("wireguard/orbit.conf");
    f.flag("start-failure");
    let mut moved = input(true);
    moved.hub.endpoint = "vpn2.example.net:51820".into();
    assert_eq!(
        apply(&f.host, &moved).unwrap_err(),
        "wireguard.peer_start_failed"
    );
    assert_eq!(f.read("wireguard/orbit.conf"), before);
}

#[test]
fn refuses_bad_input_before_any_change() {
    let f = Fixture::new("orbit");
    for (path, value) in [
        ("/hub/public_key", json!("short")),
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
            "Link 9 (orbit-omega): 10.7.0.1\nLink 3 (orbit): 10.6.0.1\n",
            "orbit-omega",
            "10.7.0.1"
        ),
        "the old Orbit's link is an uplink for Omega"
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
fn reloads_an_active_peer_in_place_without_restarting_the_tunnel() {
    let f = Fixture::new("orbit");
    apply(&f.host, &input(true)).unwrap();
    let mut updated = input(true);
    updated.dns.as_mut().unwrap().domains.push("prod".into());
    let out = apply(&f.host, &updated).unwrap();
    assert_eq!(out["config_changed"], true);
    assert_eq!(out["restarted"], false);
    assert!(
        f.commands()
            .iter()
            .any(|cmd| cmd == "systemctl reload wg-quick@orbit.service"),
        "expected in-place reload, got: {:?}",
        f.commands()
    );
    assert_eq!(f.read("state/resolver/domain").trim(), "~orbit ~prod ~test");
}
