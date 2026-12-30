//! Strict and legacy access on one node: what its facts and a snapshot render as, what is refused, and what is kept.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use orbit_firewall::Failure;
use orbit_firewall::nft::Ruleset;
use orbit_proto::firewall::ClusterLanProtocol;
use orbit_proto::firewall::exposure::{self, Destination, Exposure, Source, Zone};
use orbit_proto::hub_switch::{
    HubEndpoints, HubSwitchPhase, HubSwitchPrepare, HubSwitchState, WireGuardConfig,
    WireGuardHubPeer, WireGuardHubPlan, WireGuardPlan,
};

use super::tests::{TestKernel, lan, only, rule, settings, snapshot};
use super::*;

const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 6, 10);

/// A node with one network card.
pub(super) fn one_card(lan: Option<Ipv4Addr>) -> Result<Zones, Failure> {
    assert_eq!(lan, Some(LAN));
    Ok(Zones {
        cluster_lan: Some("eth0".into()),
        wan_ipv4: ["eth0".to_owned()].into(),
        wan_ipv6: ["eth0".to_owned()].into(),
    })
}

/// The same node after its card got another name.
fn renamed_card(lan: Option<Ipv4Addr>) -> Result<Zones, Failure> {
    let zones = one_card(lan)?;
    let named = |_: String| "ens3".to_owned();
    Ok(Zones {
        cluster_lan: zones.cluster_lan.map(named),
        wan_ipv4: zones.wan_ipv4.into_iter().map(named).collect(),
        wan_ipv6: zones.wan_ipv6.into_iter().map(named).collect(),
    })
}

fn web() -> Exposure {
    Exposure {
        name: "web".into(),
        zone: Zone::Wan,
        source: Source::Any,
        destination: Destination::Any,
        port: NonZeroU16::new(443).unwrap(),
        protocol: exposure::Protocol::Tcp,
        path: exposure::Path::Host,
    }
}

pub(super) fn with_access(revision: u64, access: Access) -> Snapshot {
    let admin: IpAddr = [10, 44, 0, 2].into();
    Snapshot {
        access: Some(access),
        lan_address: Some(LAN),
        source_sets: BTreeMap::from([("admin".into(), [admin].into())]),
        exposures: vec![web()],
        ..snapshot(
            revision,
            Vec::new(),
            vec![lan(20, ClusterLanProtocol::Tcp, 443)],
        )
    }
}

fn enforce() -> io::Result<PolicyMode> {
    Ok(PolicyMode::Enforce)
}

/// A default-drop node with `roles` that has yet to receive a snapshot.
pub(super) fn node<'a>(
    kernel: &'a TestKernel,
    settings: &'a roles::Settings,
    roles: &[&str],
) -> HostFirewall<'a, &'a TestKernel> {
    fs::create_dir_all(settings.role_marks()).unwrap();
    for role in roles {
        fs::write(Path::new(&settings.role_marks()).join(role), "installed").unwrap();
    }
    let mut host = kernel.host(settings);
    host.zones = one_card;
    host.restore(enforce).unwrap();
    host
}

fn holds(table: &Ruleset, comment: &str) -> bool {
    table.rules.iter().any(|rule| rule.comment == comment)
}

fn text(kernel: &TestKernel) -> String {
    orbit_firewall::format::ruleset(&kernel.ruleset())
}

/// The hub switch that authorizes this node's own listener on 51821, in `phase`.
fn switch(settings: &roles::Settings, phase: HubSwitchPhase) {
    let now = Utc::now();
    let endpoints = || HubEndpoints::nats("nats://10.44.0.1:4223");
    let mut state = HubSwitchState::new(
        HubSwitchPrepare {
            operation_id: uuid::Uuid::from_u128(7),
            step_id: "relocate-vpn".into(),
            destination: endpoints(),
            deadline: now + chrono::TimeDelta::seconds(300),
            wireguard_hub: Some(WireGuardHubPlan {
                address: "10.44.0.5/24".into(),
                listen_port: 51821,
                peers: vec![WireGuardHubPeer {
                    name: "node-b".into(),
                    public_key: "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFA=".into(),
                    address: "10.44.0.6".parse().unwrap(),
                }],
            }),
        },
        endpoints(),
        now,
    );
    state.phase = phase;
    let config = || WireGuardConfig {
        config: Some("[Interface]\n".into()),
        forwarding: false,
    };
    state.wireguard = Some(WireGuardPlan {
        interface: settings.wireguard_interface().to_owned(),
        prior: config(),
        destination: config(),
    });
    state.validate().unwrap();
    let path = Path::new(&settings.state).join(crate::hub_switch::STATE_FILE);
    fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
}

#[test]
fn wireguard_forward_only_on_the_hub_or_an_authorized_switch() {
    let forwards = "floor:wireguard-forward";
    for access in [Access::Legacy, Access::Strict] {
        for (roles, expected) in [
            (&[][..], false),
            (&["hub", "dns", "ingress"], false),
            (&["vpn"], true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(&dir);
            let kernel = TestKernel::default();
            let host = node(&kernel, &settings, roles);
            host.apply_snapshot(&only(with_access(1, access))).unwrap();
            let table = kernel.ruleset();
            assert_eq!(holds(&table, forwards), expected, "{access:?} {roles:?}");
        }

        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let kernel = TestKernel::default();
        let host = node(&kernel, &settings, &[]);
        host.apply_snapshot(&only(with_access(1, access))).unwrap();
        fs::write(&host.wg_config, "[Interface]\nListenPort = 51821\n").unwrap();
        for (phase, expected) in [
            (HubSwitchPhase::Prepared, false),
            (HubSwitchPhase::Switched, true),
        ] {
            switch(&settings, phase);
            host.moving(&Sent::Nothing, |open| open()).unwrap();
            assert_eq!(holds(&kernel.ruleset(), forwards), expected, "{phase:?}");
        }
        // Another listener than the authorized one is no hub.
        fs::write(&host.wg_config, "[Interface]\nListenPort = 51900\n").unwrap();
        host.moving(&Sent::Nothing, |open| open()).unwrap();
        assert!(!holds(&kernel.ruleset(), forwards), "{access:?}");
    }
}

/// What an earlier release saved says nothing about forwarding, and its table forwarded on every node.
#[test]
fn an_updated_member_stops_forwarding_only_once_the_hub_confirmed_it() {
    let forwards = "floor:wireguard-forward";
    for role in [None, Some("vpn")] {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings(&dir);
        let (reachable, asked) = (Arc::new(AtomicBool::new(true)), Arc::default());
        let (hub, count) = (Arc::clone(&reachable), Arc::<AtomicUsize>::clone(&asked));
        let kernel = TestKernel::confirmed_by(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            hub.load(Ordering::SeqCst)
                .then_some(())
                .ok_or_else(|| "no answer".into())
        });
        let host = node(&kernel, &settings, role.as_slice());
        host.apply_snapshot(&only(snapshot(1, Vec::new(), Vec::new())))
            .unwrap();
        // As the release before this one saved it.
        let mut saved: Value = read_json(&host.stored_path()).unwrap().unwrap();
        let rendered = &mut saved["rendered"];
        rendered["policy"]
            .as_object_mut()
            .unwrap()
            .remove("isolates_peers");
        rendered["facts"]["tunnel"]
            .as_object_mut()
            .unwrap()
            .remove("isolated");
        write_json(&host.stored_path(), &saved).unwrap();
        fs::remove_file(dir.path().join("firewall/candidates.json")).unwrap();
        kernel.reboot();
        asked.store(0, Ordering::SeqCst);
        reachable.store(false, Ordering::SeqCst);

        host.restore(|| panic!("the mode is known")).unwrap();
        let before = kernel.ruleset();
        assert!(holds(&before, forwards), "{role:?}");
        let tick = || {
            let state = host.observe(enforce).unwrap().unwrap();
            if state.repairs_itself() {
                let _ = host.repair(|| Some(PolicyMode::Enforce));
            }
            state.unconfirmed
        };
        if role.is_some() {
            assert_eq!((tick(), kernel.ruleset()), (None, before));
            continue;
        }
        assert_eq!(tick(), Some(Unconfirmed::Untried));
        assert_eq!(tick(), Some(Unconfirmed::Reverted));
        assert_eq!(
            (kernel.ruleset(), asked.load(Ordering::SeqCst)),
            (before, 1)
        );
        reachable.store(true, Ordering::SeqCst);
        host.configure(&Sent::Nothing, None, Part::All).unwrap();
        assert!(!holds(&kernel.ruleset(), forwards));
        assert_eq!(tick(), None);
    }
}

#[test]
fn strict_refuses_an_empty_admin_set_an_unknown_set_and_an_unresolvable_zone() {
    fn nowhere(_: Option<Ipv4Addr>) -> Result<Zones, Failure> {
        Ok(Zones::default())
    }
    fn unreadable(_: Option<Ipv4Addr>) -> Result<Zones, Failure> {
        Err(Failure::new("network.read_failed", "EPERM"))
    }
    type Change = fn(&mut Snapshot);
    let cases: [(&str, ReadZones, Change); 5] = [
        ("firewall.admin_set_empty", one_card, |s| {
            s.source_sets.insert("admin".into(), BTreeSet::new());
        }),
        ("firewall.source_set_unknown", one_card, |s| {
            s.exposures[0].source = Source::Set("nobody".into());
        }),
        ("firewall.zone_unresolved", nowhere, |s| {
            s.cluster_lan.clear();
        }),
        ("firewall.zone_unresolved", nowhere, |s| s.exposures.clear()),
        ("firewall.zone_unresolved", unreadable, |_| {}),
    ];
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::confirmed_by(|applied| {
        assert_eq!(applied.revision, 1, "a refused snapshot asks nobody");
        Ok(())
    });
    let mut host = node(&kernel, &settings, &["ingress"]);
    host.apply_snapshot(&only(snapshot(1, Vec::new(), Vec::new())))
        .unwrap();
    let state = |host: &HostFirewall<'_, &TestKernel>| {
        let candidates = fs::read(dir.path().join("firewall/candidates.json")).unwrap();
        let held = host.held().unwrap();
        (kernel.ruleset(), kernel.replaces.get(), held, candidates)
    };
    let before = state(&host);
    for (code, zones, change) in cases {
        host.zones = zones;
        let mut sent = with_access(2, Access::Strict);
        change(&mut sent);
        let refused = host.apply_snapshot(&only(sent.clone())).unwrap_err();
        assert_eq!(refused.code(), code, "{refused}");
        let sent = Sent::Snapshot(Box::new(sent));
        let refused = host.configure(&sent, None, Part::All).unwrap_err();
        assert!(refused.starts_with(code), "{refused}");
        assert_eq!(state(&host), before, "{code}");
    }
}

#[test]
fn a_legacy_table_ignores_source_sets_and_exposures() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::default();
    let mut host = node(&kernel, &settings, &["ingress"]);
    host.zones = |_| panic!("legacy access has no zones");
    let peers = vec![lan(20, ClusterLanProtocol::Tcp, 443)];
    host.apply_snapshot(&only(snapshot(1, Vec::new(), peers)))
        .unwrap();
    let (before, replaces) = (kernel.ruleset(), kernel.replaces.get());
    let mut sent = with_access(2, Access::Legacy);
    sent.exposures[0].source = Source::Set("nobody".into());
    host.apply_snapshot(&only(sent.clone())).unwrap();
    assert_eq!(
        (kernel.ruleset(), kernel.replaces.get()),
        (before, replaces)
    );
    assert_eq!(kernel.applied(&settings), Some(sent.applied()));
}

#[test]
fn an_instance_reaches_its_own_nodes_caddy_over_the_bridge_in_both_accesses() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::default();
    let host = node(&kernel, &settings, &["app-dev"]);
    host.apply_snapshot(&only(with_access(1, Access::Legacy)))
        .unwrap();
    let ports = [settings.http_port, settings.https_port];
    let anywhere = |port, label| {
        format!(
            r#"iifname != "docker0" iifname != "br-*" tcp dport {port} counter accept comment "floor:role-{label}""#
        )
    };
    for (port, label) in ports.into_iter().zip(["http", "https"]) {
        assert!(text(&kernel).contains(&anywhere(port, label)));
    }
    host.apply_snapshot(&only(with_access(2, Access::Strict)))
        .unwrap();
    assert!(!text(&kernel).contains("floor:role-"));
    for port in ports.into_iter().chain([8443, 3128]) {
        let over_the_bridge = format!(
            r#"iifname "orbitinst0" tcp dport {port} counter accept comment "floor:bridge-service""#
        );
        assert!(text(&kernel).contains(&over_the_bridge), "{port}");
    }
}

/// The zones are part of the confirmed policy: a reboot and an order about something else keep them, and only a new
/// snapshot or an operator's converge looks again.
#[test]
fn zones_are_resolved_with_the_snapshot_and_saved_with_the_confirmed_policy() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::default();
    let mut host = node(&kernel, &settings, &[]);
    let sent = with_access(1, Access::Strict);
    host.apply_snapshot(&only(sent.clone())).unwrap();
    let on = |interface: &str| {
        let rule = format!(r#"iifname "{interface}" meta nfproto ipv6 tcp dport 443 "#);
        text(&kernel).contains(&rule)
    };
    assert!(on("eth0"));
    assert_eq!(kernel.applied(&settings), Some(sent.applied()));
    let saved: Value = read_json(&host.stored_path()).unwrap().unwrap();
    let zones = &saved["rendered"]["policy"]["strict"]["zones"];
    assert_eq!(zones["cluster_lan"], "eth0");

    host.zones = renamed_card;
    let confirmed = kernel.ruleset();
    kernel.reboot();
    host.restore(|| panic!("the mode is known")).unwrap();
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    host.apply_snapshot(&only(sent)).unwrap();
    assert_eq!(kernel.ruleset(), confirmed);
    let role = Path::new(&settings.role_marks()).join("dns");
    fs::write(role, "installed").unwrap();
    host.configure(&Sent::Nothing, None, Part::Role("dns"))
        .unwrap();
    assert!(on("eth0") && !on("ens3"));
    let state = host.observe(enforce).unwrap().unwrap();
    assert_eq!((state.in_sync, state.unconfirmed), (Some(true), None));

    host.configure(&Sent::Nothing, None, Part::All).unwrap();
    assert!(on("ens3") && !on("eth0"));
    // Back on legacy access nothing of it is left.
    host.apply_snapshot(&only(with_access(2, Access::Legacy)))
        .unwrap();
    let table = kernel.ruleset();
    assert!(table.elements.is_empty() && holds(&table, "floor:wireguard-if"));
    assert_eq!(host.held().unwrap().strict, None);
}

#[test]
fn a_strict_table_the_hub_does_not_confirm_leaves_the_legacy_one() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::confirmed_by(|applied| {
        (applied.revision == 1)
            .then_some(())
            .ok_or_else(|| "no answer".into())
    });
    let host = node(&kernel, &settings, &["ingress"]);
    host.apply_snapshot(&only(with_access(1, Access::Legacy)))
        .unwrap();
    let before = (kernel.ruleset(), host.held().unwrap());
    let sent = only(with_access(2, Access::Strict));
    let refused = host.apply_snapshot(&sent).unwrap_err();
    assert_eq!(refused.code(), "firewall.unconfirmed");
    assert_eq!((kernel.ruleset(), host.held().unwrap()), before);
}

#[test]
fn an_emergency_opening_keeps_the_members_of_a_strict_table() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::default();
    let host = node(&kernel, &settings, &[]);
    host.apply_snapshot(&only(with_access(1, Access::Strict)))
        .unwrap();
    let state = || host.observe(enforce).unwrap().unwrap();
    assert_eq!(state().emergency_open, None);
    let members = kernel.ruleset().elements;
    assert_eq!(members.len(), 1);
    host.emergency_open(30, enforce).unwrap();
    assert!(kernel.ruleset().elements.starts_with(&members));
    assert!(state().emergency_open.is_some() && state().in_sync == Some(true));
    host.emergency_close().unwrap();
    assert_eq!(kernel.ruleset().elements, members);
}

#[test]
fn a_preview_shows_strict_access_with_its_zones_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::default();
    let host = node(&kernel, &settings, &[]);
    let preview = || host.render(None, enforce).unwrap();
    let (report, _) = preview();
    let text = report.format_text();
    assert!(
        text.contains("# wireguard_forward: no\n# access: legacy\n"),
        "{text}"
    );

    host.apply_snapshot(&only(with_access(1, Access::Strict)))
        .unwrap();
    let (report, table) = preview();
    assert_eq!(table.unwrap(), kernel.ruleset());
    let text = report.format_text();
    for line in [
        "# access: strict\n",
        "# zones: cluster_lan=eth0, wan_ipv4=eth0, wan_ipv6=eth0\n",
        "# source_set admin: 10.44.0.2\n",
        "# exposures: web\n",
        "elements = { 10.44.0.2 }",
    ] {
        assert!(text.contains(line), "missing {line} in {text}");
    }
}

/// An operator adds what the legacy floor opens, in the same order that takes that floor away.
#[test]
fn an_added_allow_is_judged_by_the_access_its_own_snapshot_brings() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let kernel = TestKernel::confirmed_by(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let host = node(&kernel, &settings, &["ingress"]);
    host.apply_snapshot(&only(snapshot(1, Vec::new(), Vec::new())))
        .unwrap();
    let https = settings.https_port.to_string();
    let adds = |mut snapshot: Snapshot| {
        let allow = orbit_proto::firewall::Verdict::Allow;
        snapshot.rules.push(rule(9, allow, &https));
        Apply {
            snapshot,
            adds: Some(9),
        }
    };
    let held = || {
        (
            kernel.ruleset(),
            host.held().unwrap(),
            asked.load(Ordering::SeqCst),
        )
    };
    let before = held();

    // On legacy access it is still unnecessary.
    let answer = host
        .apply_snapshot(&adds(with_access(2, Access::Legacy)))
        .unwrap();
    assert_eq!(
        (&answer["protected"], &answer["revision"]),
        (&json!(true), &json!(1))
    );
    assert_eq!(held(), before);

    // Being unnecessary hides nothing that is wrong with the snapshot.
    type Change = fn(&mut Snapshot);
    let cases: [(&str, Change); 3] = [
        ("firewall.admin_set_empty", |s| s.source_sets.clear()),
        ("firewall.source_set_unknown", |s| {
            s.exposures[0].source = Source::Set("nobody".into());
        }),
        ("firewall.zone_unresolved", |_| {}),
    ];
    for (code, change) in cases {
        let mut host = kernel.host(&settings);
        host.zones = if code == "firewall.zone_unresolved" {
            |_| Ok(Zones::default())
        } else {
            one_card
        };
        let mut sent = adds(with_access(2, Access::Strict));
        change(&mut sent.snapshot);
        let refused = host.apply_snapshot(&sent).unwrap_err();
        assert_eq!(refused.code(), code, "{refused}");
        assert_eq!(held(), before, "{code}");
    }

    let sent = adds(with_access(2, Access::Strict));
    let answer = host.apply_snapshot(&sent).unwrap();
    assert_eq!(answer.get("protected"), None);
    assert_eq!(
        (&answer["changed"], &answer["rules"]),
        (&json!(true), &json!(1))
    );
    assert_eq!(
        asked.load(Ordering::SeqCst),
        before.2 + 1,
        "the Hub confirmed it"
    );
    assert_eq!(kernel.applied(&settings), Some(sent.snapshot.applied()));
    let table = kernel.ruleset();
    assert!(holds(&table, "orbit:rule-9") && !holds(&table, "floor:role-https"));
}

/// What `firewall.list` says of the snapshot and the access, how far the change is, and which snapshot was put back.
fn told(
    host: &HostFirewall<'_, &TestKernel>,
) -> (Option<u64>, Option<Access>, Option<Progress>, Option<u64>) {
    let report = host.list().unwrap();
    let state = host.observe(enforce).unwrap().unwrap();
    assert_eq!(
        (report.applied, report.access),
        (state.applied, state.access)
    );
    if let Some(reverted) = &report.reverted {
        assert!(reverted.error.starts_with("firewall.unconfirmed"));
    }
    (
        report.applied.map(|applied| applied.revision),
        report.access,
        report.progress,
        report.reverted.map(|reverted| reverted.applied.revision),
    )
}

/// The Hub settles a switch from this answer alone, so it never names a table that waits, and says when it could still change.
#[test]
fn a_list_names_the_confirmed_access_while_a_switch_waits_and_what_was_put_back_after_it() {
    use Access::{Legacy, Strict};
    use Progress::{Busy, Settled, Waiting};
    for (from, to) in [(Legacy, Strict), (Strict, Legacy)] {
        for ends in ["confirmed", "reverted", "killed"] {
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(&dir);
            let (ask, asked) = std::sync::mpsc::channel();
            let (answer, answers) = std::sync::mpsc::channel::<()>();
            let answers = std::sync::Mutex::new(answers);
            let kernel = TestKernel::confirmed_by(move |applied| {
                if applied.revision != 2 {
                    return Ok(());
                }
                ask.send(()).unwrap();
                answers.lock().unwrap().recv().unwrap();
                assert_ne!(ends, "killed", "the agent is killed");
                (ends == "confirmed")
                    .then_some(())
                    .ok_or_else(|| "no answer".into())
            });
            let host = node(&kernel, &settings, &["ingress"]);
            assert_eq!(told(&host), (None, Some(Legacy), Some(Settled), None));
            host.apply_snapshot(&only(with_access(1, from))).unwrap();
            let before = (Some(1), Some(from));
            assert_eq!(told(&host), (before.0, before.1, Some(Settled), None));

            let sent = only(with_access(2, to));
            let ended = std::thread::scope(|scope| {
                let change = scope.spawn(|| {
                    let mut host = kernel.host(&settings);
                    host.zones = one_card;
                    host.apply_snapshot(&sent)
                });
                asked.recv().unwrap();
                // Each read ends by itself, and none of them holds up the answer.
                for _ in 0..2 {
                    assert_eq!(told(&host), (before.0, before.1, Some(Busy), None));
                }
                answer.send(()).unwrap();
                change.join()
            });
            if ends == "killed" {
                assert!(ended.is_err());
                assert_eq!(told(&host), (before.0, before.1, Some(Waiting), None));
                host.restore(|| panic!("the mode is known")).unwrap();
            } else {
                assert_eq!(ended.unwrap().is_ok(), ends == "confirmed");
            }
            let after = if ends == "confirmed" {
                (Some(2), Some(to), Some(Settled), None)
            } else {
                (before.0, before.1, Some(Settled), Some(2))
            };
            assert_eq!(told(&host), after, "{from:?} {ends}");
            // It outlives a reboot, and the next snapshot that is loaded ends it.
            kernel.reboot();
            host.restore(|| panic!("the mode is known")).unwrap();
            assert_eq!(told(&host), after, "{from:?} {ends}");
            assert_eq!(
                holds(&kernel.ruleset(), "floor:wireguard-if"),
                after.1 == Some(Legacy)
            );
            let mut next = with_access(3, after.1.unwrap());
            next.cluster_lan.clear();
            host.apply_snapshot(&only(next)).unwrap();
            assert_eq!(told(&host), (Some(3), after.1, Some(Settled), None));
        }
    }
}
