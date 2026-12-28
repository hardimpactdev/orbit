use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use orbit_firewall::conntrack::Flow;
use orbit_firewall::policy::Protocol;
use orbit_proto::production::{ExposedService, ExposedServiceKind};

use super::super::confirm::tests::{deny, enforced};
use super::super::tests::{OWN, TestKernel, only, settings, snapshot};
use super::*;

const WIREGUARD: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 1);
const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 6, 10);

fn tuple(source: [u8; 4], destination: Ipv4Addr, port: u16) -> Tuple {
    Tuple {
        source: source.into(),
        destination,
        port: NonZeroU16::new(port).unwrap(),
    }
}

fn until(seconds: i64) -> End {
    End::Until(Utc::now() + chrono::TimeDelta::seconds(seconds))
}

/// The open tuples with the seconds each has left.
fn open(kernel: &TestKernel) -> Vec<(Tuple, Option<u64>)> {
    let seconds = |left: Duration| left.as_millis().div_ceil(1000).try_into().unwrap();
    let grants = kernel.grants().into_iter();
    grants
        .map(|(tuple, left)| (tuple, left.map(seconds)))
        .collect()
}

fn flow(source: &str, addressed: &str, answers: &str) -> Flow {
    let [source, addressed, answers] = [source, addressed, answers].map(|end| end.parse().unwrap());
    Flow::new(Protocol::Tcp, source, addressed, answers)
}

fn to_host(source: &str, addressed: &str) -> Flow {
    flow(source, addressed, addressed)
}

#[test]
fn two_owners_of_one_tuple_keep_it_until_the_last_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let shared = tuple([192, 168, 6, 11], LAN, 4460);
    let running = to_host("192.168.6.11:50000", "192.168.6.10:4460");
    kernel.flows.set(vec![running.clone()]);

    host.grant("bulk:one", &[shared], until(600)).unwrap();
    host.grant("bulk:two", &[shared], until(60)).unwrap();
    assert_eq!(open(&kernel), [(shared, Some(600))], "until the latest end");
    // The one with the later end leaves early. The other transfer goes on, for as long as it asked.
    host.release_grants(|owner| owner == "bulk:one").unwrap();
    assert_eq!(open(&kernel), [(shared, Some(60))]);
    assert_eq!(*kernel.flows.borrow(), [running]);
    host.release_grants(|owner| owner == "bulk:two").unwrap();
    assert_eq!(open(&kernel), []);
    assert!(kernel.flows.borrow().is_empty(), "nobody needs it any more");
    assert!(!host.candidates().unwrap().revoking);
}

/// Whoever ended by itself released nothing, whatever is said about it later.
#[test]
fn a_grant_that_ended_by_itself_ends_no_connection() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let [one, two] = [11, 12].map(|last| tuple([192, 168, 6, last], LAN, 4460));
    let running = ["192.168.6.11:50000", "192.168.6.12:50000"]
        .map(|source| to_host(source, "192.168.6.10:4460"));
    kernel.flows.set(running.to_vec());
    host.grant("bulk:one", &[one], until(1)).unwrap();
    host.grant("bulk:two", &[two], until(1)).unwrap();
    host.grant("bulk:three", &[two], until(600)).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    // The kernel took this one out at its end.
    let expired = kernel
        .ruleset()
        .elements
        .iter()
        .position(|(_, element)| element.expires_ms.is_some_and(|ms| ms <= 1000));
    kernel
        .table
        .borrow_mut()
        .as_mut()
        .unwrap()
        .elements
        .remove(expired.unwrap());

    host.release_grants(|owner| owner == "bulk:one").unwrap();
    // The connection of the second can be the one that runs, and it never gave its grant back.
    host.release_grants(|owner| owner == "bulk:three").unwrap();
    assert_eq!(open(&kernel), []);
    // Nor does a later change of the table count against them.
    host.apply_snapshot(&only(snapshot(2, vec![deny(9, "25")], Vec::new())))
        .unwrap();
    assert_eq!(*kernel.flows.borrow(), running);
}

#[test]
fn grant_change_does_not_replace_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let replaces = kernel.replaces.get();
    let changed = |change: &dyn Fn()| {
        let before = kernel.changes.get();
        change();
        assert_eq!(kernel.replaces.get(), replaces);
        kernel.changes.get() - before
    };
    let lan = tuple([192, 168, 6, 11], LAN, 4460);
    let wireguard = tuple([10, 44, 0, 2], WIREGUARD, 4460);
    let missing = tuple([10, 44, 0, 2], Ipv4Addr::new(203, 0, 113, 1), 4460);
    let grant = |owner: &'static str, tuples: Vec<Tuple>| {
        let host = kernel.host(&roles);
        move || host.grant(owner, &tuples, until(600)).unwrap()
    };
    assert_eq!(changed(&grant("bulk:one", vec![lan])), 1);
    assert_eq!(changed(&grant("bulk:one", vec![lan])), 0, "a repeat");
    // An address the node does not hold yet keeps none of the others waiting.
    assert_eq!(
        changed(&grant("bulk:two", vec![wireguard, missing, lan])),
        1
    );
    assert_eq!(open(&kernel), [(wireguard, Some(600)), (lan, Some(600))]);
    // An owner holds exactly what it asked for last.
    assert_eq!(changed(&grant("bulk:two", vec![lan])), 1);
    let release = |owner: &'static str| {
        let host = kernel.host(&roles);
        move || host.release_grants(|name| name == owner).unwrap()
    };
    assert_eq!(changed(&release("bulk:one")), 0);
    assert_eq!(changed(&release("bulk:two")), 1);
    assert_eq!(open(&kernel), []);

    // What the kernel refuses leaves everything as it was.
    grant("bulk:one", vec![lan])();
    let before = fs::read(host.grants_path()).unwrap();
    kernel.fail_replace.set(true);
    assert!(host.release_grants(|_| true).is_err());
    assert!(host.grant("bulk:two", &[wireguard], until(5)).is_err());
    kernel.fail_replace.set(false);
    assert_eq!(fs::read(host.grants_path()).unwrap(), before);
    assert_eq!(open(&kernel), [(lan, Some(600))]);
}

#[test]
fn table_replacement_and_revert_keep_remaining_time() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let confirms = Arc::new(AtomicBool::new(true));
    let hub = Arc::clone(&confirms);
    let kernel = TestKernel::confirmed_by(move |_| {
        std::thread::sleep(Duration::from_millis(1100));
        if hub.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err("no answer".into())
        }
    });
    let host = enforced(&kernel, &roles);
    let transfer = tuple([192, 168, 6, 11], LAN, 4460);
    let service = tuple([10, 44, 0, 2], WIREGUARD, 20_084);
    host.grant("bulk:one", &[transfer], until(600)).unwrap();
    host.grant("split-svc:7:a:ssr", &[service], End::Unsettled)
        .unwrap();
    let left = || {
        let grants = kernel.grants();
        assert_eq!((grants[0].0, grants[0].1), (service, None));
        assert_eq!((grants.len(), grants[1].0), (2, transfer));
        grants[1].1.unwrap()
    };
    let start = left();
    let change = |revision| {
        let replaces = kernel.replaces.get();
        let next = snapshot(revision, vec![deny(revision, "25")], Vec::new());
        let changed = host.apply_snapshot(&only(next)).is_ok();
        (changed, kernel.replaces.get() - replaces)
    };
    assert_eq!(change(2), (true, 1));
    // Loaded with the time left at that moment, not with the whole of it again.
    let replaced = left();
    assert!(replaced <= start, "{replaced:?} {start:?}");
    confirms.store(false, Ordering::SeqCst);
    assert_eq!(change(3), (false, 2), "loaded and put back");
    let reverted = left();
    let second = Duration::from_secs(1);
    assert!(reverted + second <= replaced && reverted + 20 * second > start);
}

#[test]
fn restart_restores_only_unexpired_grants() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let [short, long, stays, replica] =
        [1, 2, 3, 4].map(|last| tuple([192, 168, 6, 100 + last], LAN, 4460));
    host.grant("bulk:short", &[short], until(1)).unwrap();
    host.grant("bulk:long", &[long], until(600)).unwrap();
    host.grant("split-svc:7:a:ssr", &[stays], End::Settled)
        .unwrap();
    host.grant("replica:x", &[replica], until(600)).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let opened = || {
        let grants = kernel.grants();
        assert!(
            grants
                .iter()
                .all(|(_, left)| left.is_none_or(|left| left.as_secs() > 590))
        );
        grants
            .into_iter()
            .map(|(tuple, left)| (tuple, left.is_some()))
            .collect::<Vec<_>>()
    };
    let expected = [(long, true), (stays, false)];
    // The agent restarts beside its table, whose own elements are still there, and after a reboot without one.
    for reboot in [false, true] {
        if reboot {
            kernel.reboot();
        }
        let replaces = kernel.replaces.get();
        kernel
            .host(&roles)
            .restore(|| panic!("the mode is known"))
            .unwrap();
        assert_eq!(kernel.replaces.get() - replaces, usize::from(reboot));
        assert_eq!(opened(), expected, "reboot: {reboot}");
    }
    let owners: Vec<_> = kernel.owners(&roles).into_keys().collect();
    assert_eq!(owners, ["bulk:long", "split-svc:7:a:ssr"]);

    // Only a grant that stays belongs to the table the node checks.
    let look = || host.look(None).unwrap().unwrap().in_sync;
    assert_eq!(look(), Some(true));
    let mut table = kernel.ruleset();
    table
        .elements
        .retain(|(_, element)| element.expires_ms.is_none());
    kernel.table.replace(Some(table.clone()));
    assert_eq!(look(), Some(true));
    table.elements.clear();
    kernel.table.replace(Some(table));
    assert_eq!(look(), Some(false));
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert_eq!(opened(), expected);
}

#[test]
fn a_shared_host_takes_no_grant() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = kernel.host(&roles);
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    let peer = tuple([192, 168, 6, 11], LAN, 4460);
    host.grant("bulk:one", &[peer], until(600)).unwrap();
    host.settle_grants("split-svc:7:", None, None, None)
        .unwrap();
    assert!(!host.grants_path().exists() && kernel.changes.get() == 0);
}

// ---- Split worker services ----

const FORMER: &str = "1111111111111111111111111111111111111111";
const NEXT: &str = "2222222222222222222222222222222222222222";
const WEB: [u8; 4] = [10, 44, 0, 2];

fn services(port: u16, web: [u8; 4]) -> Vec<ExposedService> {
    let service = |kind, port| ExposedService {
        kind,
        unit_name: "app.service".into(),
        listen_ip: WIREGUARD,
        host_port: port,
        container_port: 13714,
        web_peer_ip: Some(web.into()),
    };
    vec![
        service(ExposedServiceKind::Ssr, port),
        service(ExposedServiceKind::Nightwatch, port + 4000),
    ]
}

fn prepare(host: &HostFirewall<'_, &TestKernel>, sha: &str, services: &[ExposedService]) {
    for (owner, tuple) in split::service_grants(7, sha, services).unwrap() {
        host.grant(&owner, &[tuple], End::Unsettled).unwrap();
    }
}

fn settle(host: &HostFirewall<'_, &TestKernel>, live: Option<(&str, Option<&[ExposedService]>)>) {
    settle_for(host, WEB, live);
}

/// What the worker does when the Hub says that the web node at `web` serves `live`, whose record has these services.
fn settle_for(
    host: &HostFirewall<'_, &TestKernel>,
    web: [u8; 4],
    live: Option<(&str, Option<&[ExposedService]>)>,
) {
    let release = live.map(|(sha, _)| split::release_grants(7, sha));
    let services = live.and_then(|(sha, services)| {
        services.map(|services| split::service_grants(7, sha, services).unwrap())
    });
    host.settle_grants(
        &split::grant_prefix(7),
        release.as_deref(),
        Some(web.into()),
        services.as_deref(),
    )
    .unwrap();
}

/// The ports that `web` reaches, each for as long as it takes.
fn served(kernel: &TestKernel, web: [u8; 4]) -> Vec<u16> {
    let of_web = |(tuple, left): (Tuple, Option<Duration>)| {
        assert_eq!((left, tuple.destination), (None, WIREGUARD));
        (tuple.source == Ipv4Addr::from(web)).then_some(tuple.port.get())
    };
    kernel.grants().into_iter().filter_map(of_web).collect()
}

fn unsettled(host: &HostFirewall<'_, &TestKernel>) -> Vec<u64> {
    let state = host.look(None).unwrap().unwrap();
    state.unsettled.into_iter().collect()
}

#[test]
fn grant_stays_open_between_web_cutover_and_worker_activation() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let (former, next) = (services(20_084, WEB), services(20_085, WEB));
    prepare(&host, FORMER, &former);
    settle(&host, Some((FORMER, Some(&former))));
    assert!(unsettled(&host).is_empty());

    // The web node serves the next release from here on. The worker's activation is lost, or fails, and it restarts.
    prepare(&host, NEXT, &next);
    let both = [20_084, 20_085, 24_084, 24_085];
    for reboot in [false, true] {
        assert_eq!(served(&kernel, WEB), both);
        assert_eq!(unsettled(&host), [7]);
        if reboot {
            kernel.reboot();
        }
        kernel
            .host(&roles)
            .restore(|| panic!("the mode is known"))
            .unwrap();
    }
    assert_eq!(served(&kernel, WEB), both);
}

#[test]
fn settled_live_release_grant_is_permanent() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let (former, next) = (services(20_084, WEB), services(20_085, WEB));
    let (to_former, to_next) = (
        to_host("10.44.0.2:50000", "10.44.0.1:20084"),
        to_host("10.44.0.2:50001", "10.44.0.1:20085"),
    );
    let other = tuple(WEB, WIREGUARD, 20_091);
    host.grant("split-svc:70:a:ssr", &[other], End::Unsettled)
        .unwrap();
    prepare(&host, FORMER, &former);
    settle(&host, Some((FORMER, Some(&former))));
    prepare(&host, NEXT, &next);
    kernel.flows.set(vec![to_former.clone(), to_next.clone()]);
    for _ in 0..2 {
        settle(&host, Some((NEXT, Some(&next))));
        assert_eq!(served(&kernel, WEB), [20_085, 20_091, 24_085]);
        assert_eq!(unsettled(&host), [70], "another Instance's is not touched");
        assert_eq!(*kernel.flows.borrow(), std::slice::from_ref(&to_next));
    }
    // A late repeat of the prepare order does not make it unsettled again.
    prepare(&host, NEXT, &next);
    assert_eq!(unsettled(&host), [70]);

    // A rollback opens the retained release beside the live one, and the settlement turns them round.
    prepare(&host, FORMER, &former);
    settle(&host, Some((FORMER, Some(&former))));
    assert_eq!(served(&kernel, WEB), [20_084, 20_091, 24_084]);
    // The record of the release that serves brings back grants that were lost.
    host.release_grants(|_| true).unwrap();
    settle(&host, Some((FORMER, Some(&former))));
    assert_eq!(served(&kernel, WEB), [20_084, 24_084]);
}

#[test]
fn an_abandoned_candidate_loses_its_grant_once_the_hub_settles_it() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let (former, next) = (services(20_084, WEB), services(20_085, WEB));
    prepare(&host, FORMER, &former);
    prepare(&host, NEXT, &next);
    // Without a record of the release that serves, its own grants say what it needs.
    settle(&host, Some((FORMER, None)));
    assert_eq!(served(&kernel, WEB), [20_084, 24_084]);
    // The first deploy of all failed: no release serves.
    settle(&host, None);
    assert!(served(&kernel, WEB).is_empty());
    assert!(unsettled(&host).is_empty() && kernel.owners(&roles).is_empty());
}

#[test]
fn a_rebind_keeps_both_web_nodes_until_it_is_settled() {
    const MOVED: [u8; 4] = [10, 44, 0, 3];
    // Moved, put back, and stopped in between: then the record names the node it was to move to.
    for (moved, recorded) in [(true, true), (false, false), (false, true)] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        let host = enforced(&kernel, &roles);
        let (here, there) = (services(20_084, WEB), services(20_084, MOVED));
        prepare(&host, FORMER, &here);
        settle(&host, Some((FORMER, Some(&here))));
        prepare(&host, FORMER, &there);
        let ports = [20_084, 24_084];
        assert_eq!(
            (served(&kernel, WEB), served(&kernel, MOVED)),
            (ports.into(), ports.into())
        );
        assert_eq!(unsettled(&host), [7]);
        // The release's record names the web node it was bound to last.
        let (web, former) = if moved { (MOVED, WEB) } else { (WEB, MOVED) };
        let record = if recorded { there } else { here };
        settle_for(&host, web, Some((FORMER, Some(&record))));
        assert_eq!(served(&kernel, web), ports);
        assert!(served(&kernel, former).is_empty());
        // An address that no grant names says nothing against the ones that are open.
        settle_for(&host, [10, 44, 0, 9], Some((FORMER, None)));
        assert_eq!(served(&kernel, web), ports);
        // The Instance is removed.
        let own = split::grant_prefix(7);
        host.release_grants(|owner| owner.starts_with(&own))
            .unwrap();
        assert_eq!(kernel.grants(), []);
    }
}

#[test]
fn old_lan_peers_convert_once_from_the_release_records() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let folder = dir.path().join("7");
    fs::create_dir_all(&folder).unwrap();
    let record = |sha: &str, services: &[ExposedService]| {
        let body = json!({
            "artifact": "sha256:0", "units": [], "build_bytes": 1, "exposed_services": services,
        });
        let path = folder.join(format!("instance-7-{}.json", &sha[..12]));
        fs::write(path, body.to_string()).unwrap();
    };
    record(FORMER, &services(20_084, WEB));
    record(NEXT, &services(20_085, WEB));
    let earlier = dir.path().join("lan_peers.json");
    let write = |ports: &[u16]| {
        let mut peers = json!({
            "bulk:gone:10.44.0.2": {"source": "10.44.0.2", "port": 4460},
            "incus-peer:w": {"source": "192.168.6.11", "port": 8444},
            "split-svc:8:ssr:20099": {"source": "10.44.0.2", "port": 20099},
        });
        for port in ports {
            let kind = if *port < 24_000 { "ssr" } else { "nightwatch" };
            peers[format!("split-svc:7:{kind}:{port}")] =
                json!({"source": "10.44.0.2", "port": port});
        }
        fs::write(&earlier, peers.to_string()).unwrap();
    };
    let start = || {
        let host = kernel.host(&roles);
        host.take_over_from(&|id| dir.path().join(id.to_string()))
            .unwrap();
        host.restore(|| panic!("the mode is known")).unwrap();
    };
    // The former release is retired: only its record is still there.
    write(&[20_085, 24_085]);
    start();
    assert_eq!(served(&kernel, WEB), [20_085, 24_085]);
    assert_eq!(unsettled(&host), [7]);
    settle(&host, Some((NEXT, Some(&services(20_085, WEB)))));
    // Once: the file stays for an agent that comes back, and says nothing new.
    start();
    assert_eq!(
        (served(&kernel, WEB), unsettled(&host)),
        (vec![20_085, 24_085], vec![])
    );
    assert!(earlier.exists());
    // An earlier agent ran since and rolled the release back.
    write(&[20_084, 24_084]);
    start();
    assert_eq!(
        (served(&kernel, WEB), unsettled(&host)),
        (vec![20_084, 24_084], vec![7])
    );
}

// ---- Connections that lost their access ----

#[test]
fn a_flow_another_rule_still_admits_stays() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let allow = |id, port: &str| FirewallRule {
        action: orbit_proto::firewall::Verdict::Allow,
        ..deny(id, port)
    };
    let send = |revision, rules| {
        host.apply_snapshot(&only(snapshot(revision, rules, Vec::new())))
            .unwrap()
    };
    send(
        2,
        vec![
            allow(1, "8000"),
            allow(2, "8001"),
            allow(3, "8000:8010"),
            allow(4, "15432"),
        ],
    );
    let transfer = tuple([198, 51, 100, 9], OWN[2].into(), 8002);
    host.grant("bulk:one", &[transfer], until(600)).unwrap();
    let docker = |port: u16| {
        flow(
            "198.51.100.9:50000",
            &format!("192.0.2.1:{port}"),
            "172.17.0.2:5432",
        )
    };
    let host_flow = |port: u16| to_host("198.51.100.9:50000", &format!("192.0.2.1:{port}"));
    let flows = vec![
        host_flow(8000),
        host_flow(8001),
        host_flow(8002),
        docker(15432),
        docker(8001),
    ];
    kernel.flows.set(flows.clone());
    // The range still admits both of these, and a grant's connection the range had let in too.
    send(3, vec![allow(3, "8000:8010"), allow(4, "15432")]);
    assert_eq!(*kernel.flows.borrow(), flows);
    host.release_grants(|_| true).unwrap();
    assert_eq!(*kernel.flows.borrow(), flows, "the range admits it");
    host.grant("bulk:one", &[transfer], until(600)).unwrap();
    // The granted one stays. A container's connection is judged by the port its client named, not by 5432.
    send(4, vec![allow(4, "15432")]);
    assert_eq!(*kernel.flows.borrow(), [host_flow(8002), docker(15432)]);
    send(5, vec![allow(4, "5432")]);
    assert_eq!(*kernel.flows.borrow(), [host_flow(8002)]);
}

#[test]
fn the_agents_own_hub_connection_is_never_ended() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let mut kernel = TestKernel::default();
    let ends = (
        "192.0.2.1:40000".parse().unwrap(),
        "198.51.100.5:4222".parse().unwrap(),
    );
    kernel.to_hub = Box::new(move || Ok(BTreeSet::from([ends])));
    let host = enforced(&kernel, &roles);
    let allow = FirewallRule {
        action: orbit_proto::firewall::Verdict::Allow,
        ..deny(1, "30000:50000")
    };
    host.apply_snapshot(&only(snapshot(2, vec![allow], Vec::new())))
        .unwrap();
    // The kernel took both up at a packet of the other end.
    let hub = to_host("198.51.100.5:4222", "192.0.2.1:40000");
    kernel.flows.set(vec![
        hub.clone(),
        to_host("198.51.100.5:4222", "192.0.2.1:40001"),
    ]);
    host.apply_snapshot(&only(snapshot(3, Vec::new(), Vec::new())))
        .unwrap();
    assert_eq!(*kernel.flows.borrow(), [hub]);
}

/// The new table stays when the kernel fails at the connections. The node says so, and goes on with them.
#[test]
fn an_interrupted_deletion_finishes_after_a_restart() {
    for by_change in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        let host = enforced(&kernel, &roles);
        let peer = tuple([192, 168, 6, 11], LAN, 4460);
        host.grant("bulk:one", &[peer], until(600)).unwrap();
        let allow = FirewallRule {
            action: orbit_proto::firewall::Verdict::Allow,
            ..deny(1, "8000")
        };
        host.apply_snapshot(&only(snapshot(2, vec![allow], Vec::new())))
            .unwrap();
        kernel.flows.set(vec![
            to_host("192.168.6.11:50000", "192.168.6.10:4460"),
            to_host("198.51.100.9:50000", "192.0.2.1:8000"),
        ]);
        kernel.fail_end.set(true);
        host.release_grants(|_| true).unwrap();
        let answer = host
            .apply_snapshot(&only(snapshot(3, Vec::new(), Vec::new())))
            .unwrap();
        assert_eq!(
            (&answer["changed"], &answer["revision"]),
            (&json!(true), &json!(3))
        );
        assert!(
            answer["diagnostics"][0]
                .as_str()
                .unwrap()
                .contains("firewall.revoke_failed")
        );
        assert_eq!((open(&kernel), kernel.flows.borrow().len()), (vec![], 2));
        let revoking = || host.look(None).unwrap().unwrap().revoking;
        assert!(revoking());

        kernel.fail_end.set(false);
        if by_change {
            host.apply_snapshot(&only(snapshot(4, vec![deny(5, "25")], Vec::new())))
                .unwrap();
        } else {
            kernel
                .host(&roles)
                .restore(|| panic!("the mode is known"))
                .unwrap();
        }
        assert!(kernel.flows.borrow().is_empty() && !revoking());
    }
}

/// The agent finds its Hub connection among its own sockets, whichever end opened it.
#[test]
fn the_agents_connections_are_read_from_its_own_sockets() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let hub = listener.local_addr().unwrap();
    let agent = std::net::TcpStream::connect(hub).unwrap();
    let own = agent.local_addr().unwrap();
    let read = || {
        let until = Instant::now() + Duration::from_secs(5);
        super::super::listeners::connected(Path::new("/proc/self"), until).unwrap()
    };
    assert!(read().contains(&(own, hub)));
    drop(agent);
    assert!(!read().contains(&(own, hub)));
}
