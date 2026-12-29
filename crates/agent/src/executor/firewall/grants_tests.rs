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
    assert!(!host.is_revoking());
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

/// The kernel holds each deadline to the owner that needs it longest, also when they are a second apart.
#[test]
fn a_tuple_ends_with_its_latest_owner_to_the_second() {
    let now = Utc::now();
    let [sooner, later] = [600, 601].map(|s| End::Until(now + chrono::TimeDelta::seconds(s)));
    for (first, second) in [(sooner, later), (later, sooner)] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        let host = enforced(&kernel, &roles);
        let shared = tuple([192, 168, 6, 11], LAN, 4460);
        host.grant("bulk:first", &[shared], first).unwrap();
        host.grant("bulk:second", &[shared], second).unwrap();
        assert_eq!(open(&kernel), [(shared, Some(601))]);
        // Nothing changes while the end does not.
        let changes = kernel.changes.get();
        std::thread::sleep(Duration::from_millis(20));
        host.grant("bulk:second", &[shared], second).unwrap();
        host.reload().unwrap();
        assert_eq!(kernel.changes.get(), changes);
        let latest = if first == later {
            "bulk:first"
        } else {
            "bulk:second"
        };
        host.release_grants(|owner| owner == latest).unwrap();
        assert_eq!(open(&kernel), [(shared, Some(600))]);
        assert_eq!(kernel.changes.get(), changes + 1);
    }
}

/// A new address of the node is no early release. Only new connections to the former one stop.
#[test]
fn a_transfer_goes_on_when_the_nodes_address_changes() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let peer = [192, 168, 6, 11];
    let [former, new] = [LAN, OWN[2].into()].map(|own| tuple(peer, own, 4460));
    let running = to_host("192.168.6.11:50000", "192.168.6.10:4460");
    let offer = |tuple| host.grant("bulk:one", &[tuple], until(600)).unwrap();
    let change = |revision| {
        let next = snapshot(revision, vec![deny(revision, "25")], Vec::new());
        host.apply_snapshot(&only(next)).unwrap();
    };
    for release in [false, true] {
        offer(former);
        kernel.flows.set(vec![running.clone()]);
        offer(new);
        assert_eq!(
            open(&kernel),
            [(new, Some(600))],
            "nobody new at the former address"
        );
        assert!(!host.is_revoking());
        change(if release { 3 } else { 2 });
        host.release_grants(|owner| owner == "bulk:other").unwrap();
        kernel
            .host(&roles)
            .restore(|| panic!("the mode is known"))
            .unwrap();
        assert_eq!(*kernel.flows.borrow(), std::slice::from_ref(&running));
        if release {
            // Its owner is done with all of it, the former address included.
            host.release_grants(|owner| owner == "bulk:one").unwrap();
            assert!(kernel.flows.borrow().is_empty() && open(&kernel).is_empty());
        }
        // Back at the former address it is let in there again.
        offer(former);
        assert_eq!(open(&kernel), [(former, Some(600))]);
    }
}

fn unreadable(_: Ipv4Addr) -> Result<Option<String>, orbit_firewall::Failure> {
    Err(orbit_firewall::Failure::new(
        "network.read_failed",
        "try again",
    ))
}

/// A failed lookup is no answer. Live grants stay where the kernel has them, through a change of elements and a new table.
/// Only a grant that would have to be placed is refused, and what is missing afterwards comes with a repair.
#[test]
fn a_failed_interface_lookup_withdraws_no_grant_and_acknowledges_none() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let peer = |last| tuple([192, 168, 6, last], LAN, 4460);
    let blind = || HostFirewall {
        holder: unreadable,
        ..kernel.host(&roles)
    };
    host.grant("bulk:one", &[peer(11)], until(600)).unwrap();
    host.grant("bulk:gone", &[peer(12)], until(600)).unwrap();
    host.grant("split-svc:7:a:ssr", &[peer(13)], End::Settled)
        .unwrap();
    kernel
        .flows
        .set(vec![to_host("192.168.6.12:50000", "192.168.6.10:4460")]);
    let before = (kernel.ruleset(), fs::read(host.grants_path()).unwrap());

    // An element change: a new grant is refused whole, and an owner that leaves takes only its own.
    let error = blind()
        .grant("bulk:two", &[peer(14)], until(600))
        .unwrap_err();
    assert!(error.starts_with("network.read_failed"), "{error}");
    assert_eq!(
        (kernel.ruleset(), fs::read(host.grants_path()).unwrap()),
        before
    );
    blind()
        .release_grants(|owner| owner == "bulk:gone")
        .unwrap();
    let left = [(peer(11), Some(600)), (peer(13), None)];
    assert_eq!(open(&kernel), left);
    assert!(kernel.flows.borrow().is_empty() && !host.is_revoking());
    // One that lives on may still get another end.
    blind().grant("bulk:one", &[peer(11)], until(900)).unwrap();
    let left = [(peer(11), Some(900)), left[1]];
    assert_eq!(open(&kernel), left);

    // A table replacement, and one that is put back.
    let replaces = kernel.replaces.get();
    let next = |revision| only(snapshot(revision, vec![deny(revision, "25")], Vec::new()));
    blind().apply_snapshot(&next(2)).unwrap();
    assert_eq!(
        (open(&kernel), kernel.replaces.get()),
        (left.to_vec(), replaces + 1)
    );
    let lost = |_, _| Err("no answer".into());
    let unconfirmed = HostFirewall {
        confirm: &lost,
        ..blind()
    };
    assert!(unconfirmed.apply_snapshot(&next(3)).is_err());
    assert_eq!(
        (open(&kernel), kernel.replaces.get()),
        (left.to_vec(), replaces + 3)
    );
    let state = blind().look(None).unwrap().unwrap();
    assert_eq!(
        (state.in_sync, state.unconfirmed.is_none()),
        (Some(true), true)
    );
    assert!(!host.lacks_grants().unwrap());

    // After a reboot the kernel holds none, and the node starts all the same.
    kernel.reboot();
    blind().restore(|| panic!("the mode is known")).unwrap();
    assert!(open(&kernel).is_empty() && !blind().lacks_grants().unwrap());
    assert!(host.lacks_grants().unwrap(), "the observer has it repaired");
    let replaces = kernel.replaces.get();
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert_eq!(
        (open(&kernel), kernel.replaces.get()),
        (left.to_vec(), replaces)
    );
    assert!(!host.lacks_grants().unwrap());
    host.grant("bulk:two", &[peer(14)], until(600)).unwrap();
    assert_eq!(open(&kernel).len(), 3);
}

/// A transfer that was left behind at a former address still ends with its owner when no lookup answers by then.
#[test]
fn a_moved_transfer_is_released_without_a_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let [former, new] = [LAN, OWN[2].into()].map(|own| tuple([192, 168, 6, 11], own, 4460));
    host.grant("bulk:one", &[former], until(600)).unwrap();
    kernel
        .flows
        .set(vec![to_host("192.168.6.11:50000", "192.168.6.10:4460")]);
    host.grant("bulk:one", &[new], until(600)).unwrap();
    assert_eq!(kernel.flows.borrow().len(), 1);
    let blind = HostFirewall {
        holder: unreadable,
        ..kernel.host(&roles)
    };
    blind.release_grants(|_| true).unwrap();
    assert!(kernel.flows.borrow().is_empty() && open(&kernel).is_empty());
}

/// The Hub sends a revision once per connection. The node takes one that only names other addresses, whatever its network
/// answers at that moment, and its grants follow.
#[test]
fn new_peer_addresses_are_kept_when_the_lookup_fails() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let peer = tuple([192, 168, 6, 11], LAN, 4460);
    host.grant("bulk:one", &[peer], until(600)).unwrap();
    let held = host.held().unwrap();
    let mut next = Snapshot::new(
        2,
        held.rules,
        held.transport_ports.unwrap(),
        held.cluster_lan,
    );
    next.peer_addresses = BTreeSet::from([OWN[2].into()]);
    let blind = HostFirewall {
        holder: unreadable,
        ..kernel.host(&roles)
    };
    let replaces = kernel.replaces.get();
    blind.apply_snapshot(&only(next.clone())).unwrap();
    let held = host.held().unwrap();
    assert_eq!(
        (held.revision, &held.peer_addresses),
        (2, &next.peer_addresses)
    );
    assert_eq!(
        host.look(None).unwrap().unwrap().applied,
        Some(next.applied())
    );
    assert_eq!(
        (open(&kernel), kernel.replaces.get()),
        (vec![(peer, Some(600))], replaces)
    );
}

/// The Hub confirmed the table and the kernel took it. A read that fails then takes nothing of that back.
#[test]
fn a_failed_read_after_the_confirmation_keeps_the_removal() {
    for retry in ["repair", "change", "restart"] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let armed = Arc::new(AtomicBool::new(false));
        let failing = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (hub, reads) = (Arc::clone(&armed), Arc::clone(&failing));
        let mut kernel = TestKernel::confirmed_by(move |_| {
            reads.store(usize::from(hub.load(Ordering::SeqCst)), Ordering::SeqCst);
            Ok(())
        });
        kernel.failing_reads = Arc::clone(&failing);
        let host = enforced(&kernel, &roles);
        let allow = |id, port: &str| FirewallRule {
            action: orbit_proto::firewall::Verdict::Allow,
            ..deny(id, port)
        };
        let send = |revision, rules| {
            let next = only(snapshot(revision, rules, Vec::new()));
            host.apply_snapshot(&next).unwrap()
        };
        send(2, vec![allow(1, "8000"), allow(2, "8001")]);
        let visit = |port: u16| to_host("198.51.100.9:50000", &format!("192.0.2.1:{port}"));
        // Nothing admits this one, and it lost nothing by the change either.
        let other = visit(9000);
        kernel
            .flows
            .set(vec![visit(8000), visit(8001), other.clone()]);
        armed.store(true, Ordering::SeqCst);
        let answer = send(3, vec![allow(2, "8001")]);
        armed.store(false, Ordering::SeqCst);
        assert_eq!(failing.load(Ordering::SeqCst), 0, "the read failed");
        assert_eq!(
            (&answer["revision"], &answer["changed"]),
            (&json!(3), &json!(true))
        );
        assert!(
            answer["diagnostics"][0]
                .as_str()
                .unwrap()
                .contains("firewall.read_failed")
        );
        let rules = || {
            let mut rules = kernel.ruleset().rules;
            rules.retain(|rule| rule.comment.starts_with("orbit:rule-") && rule.chain == "input");
            rules
                .into_iter()
                .map(|rule| rule.comment)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            (host.held().unwrap().revision, rules()),
            (3, vec!["orbit:rule-2".to_owned()])
        );
        assert!(host.look(None).unwrap().unwrap().revoking && kernel.flows.borrow().len() == 3);

        match retry {
            "repair" => host.repair(|| Some(PolicyMode::Enforce)).unwrap(),
            "change" => drop(send(4, vec![allow(2, "8001"), allow(5, "8005")])),
            _ => drop(
                kernel
                    .host(&roles)
                    .restore(|| panic!("the mode is known"))
                    .unwrap(),
            ),
        }
        assert_eq!(*kernel.flows.borrow(), [visit(8001), other], "{retry}");
        assert!(!host.is_revoking() && rules().contains(&"orbit:rule-2".to_owned()));
        assert!(!rules().contains(&"orbit:rule-1".to_owned()));
    }
}

/// An address that no interface holds yet gets its grant once one does, and holds up no other meanwhile.
#[test]
fn an_absent_address_gets_its_grant_when_it_comes_up() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let peer = [192, 168, 6, 11];
    let [here, absent] = [LAN, Ipv4Addr::new(203, 0, 113, 1)].map(|own| tuple(peer, own, 4460));
    host.grant("bulk:one", &[here, absent], until(600)).unwrap();
    assert_eq!(open(&kernel), [(here, Some(600))]);
    kernel.reboot();
    kernel
        .host(&roles)
        .restore(|| panic!("the mode is known"))
        .unwrap();
    assert_eq!(open(&kernel), [(here, Some(600))]);
    let up = HostFirewall {
        holder: |_| Ok(Some("eth0".into())),
        ..kernel.host(&roles)
    };
    let replaces = kernel.replaces.get();
    up.reload().unwrap();
    assert_eq!(open(&kernel), [(here, Some(600)), (absent, Some(600))]);
    assert_eq!(kernel.replaces.get(), replaces);
}

/// Once a changed table is loaded, it can be put back whatever the node's network answers by then.
#[test]
fn a_table_is_put_back_with_its_grants_when_the_lookup_fails_meanwhile() {
    static LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    fn once(_: Ipv4Addr) -> Result<Option<String>, orbit_firewall::Failure> {
        match LOOKUPS.fetch_add(1, Ordering::SeqCst) {
            0 => Ok(Some("eth0".into())),
            _ => unreadable(LAN),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::confirmed_by(|_| Err("no answer".into()));
    let host = enforced(&kernel, &roles);
    let peer = tuple([192, 168, 6, 11], LAN, 4460);
    host.grant("bulk:one", &[peer], until(600)).unwrap();
    let table = |kernel: &TestKernel| kernel.ruleset().rules;
    let before = table(&kernel);
    let once = HostFirewall {
        holder: once,
        ..kernel.host(&roles)
    };
    let next = only(snapshot(2, vec![deny(9, "25")], Vec::new()));
    let error = once.apply_snapshot(&next).unwrap_err().to_string();
    assert!(
        error.contains("firewall.unconfirmed") && !error.contains("restore"),
        "{error}"
    );
    assert_eq!(
        (table(&kernel), open(&kernel)),
        (before, vec![(peer, Some(600))])
    );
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
    let end = until(600);
    let grant = |owner: &'static str, tuples: Vec<Tuple>| {
        let host = kernel.host(&roles);
        move || host.grant(owner, &tuples, end).unwrap()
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

/// What the worker does with the firewall when it prepares release `sha`.
fn prepare(host: &HostFirewall<'_, &TestKernel>, sha: &str, services: &[ExposedService]) {
    host.unsettle_grants(&split::grant_prefix(7)).unwrap();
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
    // A late repeat of the prepare order opens nothing new. It only has the Hub settle once more.
    prepare(&host, NEXT, &next);
    assert_eq!(unsettled(&host), [7, 70]);
    assert_eq!(served(&kernel, WEB), [20_085, 20_091, 24_085]);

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

/// A release without any service has no grant that could wait for the Hub. The former one's do.
#[test]
fn the_last_service_that_goes_is_settled_after_a_lost_order_and_a_restart() {
    for switched in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        let host = enforced(&kernel, &roles);
        let former = services(20_084, WEB);
        prepare(&host, FORMER, &former);
        settle(&host, Some((FORMER, Some(&former))));
        assert!(unsettled(&host).is_empty());
        let changes = kernel.changes.get();
        prepare(&host, NEXT, &[]);
        assert_eq!(kernel.changes.get(), changes, "they stay as they are");
        // The Hub's order is lost, and the worker restarts.
        kernel.reboot();
        kernel
            .host(&roles)
            .restore(|| panic!("the mode is known"))
            .unwrap();
        assert_eq!(
            (served(&kernel, WEB), unsettled(&host)),
            (vec![20_084, 24_084], vec![7])
        );
        if switched {
            settle(&host, Some((NEXT, Some(&[]))));
            assert!(served(&kernel, WEB).is_empty());
        } else {
            settle(&host, Some((FORMER, Some(&former))));
            assert_eq!(served(&kernel, WEB), [20_084, 24_084]);
        }
        assert!(unsettled(&host).is_empty());
    }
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

/// What failed is tried again for exactly the connections that lost their access. One whose grant ended by itself before,
/// or meanwhile, goes on, and so does one that is let in again.
#[test]
fn a_retry_ends_only_what_the_failed_change_revoked() {
    let allow = |id, port: &str| FirewallRule {
        action: orbit_proto::firewall::Verdict::Allow,
        ..deny(id, port)
    };
    for (unread, by_change) in [(false, false), (false, true), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        let host = enforced(&kernel, &roles);
        let send = |revision, rules| {
            let next = only(snapshot(revision, rules, Vec::new()));
            host.apply_snapshot(&next).unwrap()
        };
        let peer = |last| tuple([192, 168, 6, last], LAN, 4460);
        let from = |last: u8| to_host(&format!("192.168.6.{last}:50000"), "192.168.6.10:4460");
        let visit = |port: u16| to_host("198.51.100.9:50000", &format!("192.0.2.1:{port}"));
        send(2, vec![allow(1, "8000"), allow(2, "8001")]);
        // The first ends before the change, and the second between the failure and the retry.
        host.grant("bulk:before", &[peer(21)], until(1)).unwrap();
        host.grant("bulk:meanwhile", &[peer(22)], until(2)).unwrap();
        host.grant("bulk:released", &[peer(23)], until(600))
            .unwrap();
        kernel
            .flows
            .set(vec![from(21), from(22), from(23), visit(8000), visit(8001)]);
        std::thread::sleep(Duration::from_millis(1100));
        let failing = if unread {
            &kernel.fail_flows
        } else {
            &kernel.fail_end
        };
        failing.set(true);
        send(3, Vec::new());
        host.release_grants(|owner| owner == "bulk:released")
            .unwrap();
        // Let in after the failure, and ended by itself before the retry.
        host.grant("bulk:since", &[peer(24)], until(1)).unwrap();
        kernel.flows.borrow_mut().push(from(24));
        assert!(host.is_revoking() && kernel.flows.borrow().len() == 6);
        std::thread::sleep(Duration::from_millis(1100));
        // The kernel took the ended ones out.
        let mut table = kernel.ruleset();
        table.elements.clear();
        kernel.table.replace(Some(table));

        failing.set(false);
        if by_change {
            send(4, vec![allow(2, "8001")]);
            assert_eq!(
                *kernel.flows.borrow(),
                [from(21), from(22), visit(8001), from(24)],
                "unread: {unread}"
            );
        } else {
            kernel
                .host(&roles)
                .restore(|| panic!("the mode is known"))
                .unwrap();
            assert_eq!(
                *kernel.flows.borrow(),
                [from(21), from(22), from(24)],
                "unread: {unread}"
            );
        }
        assert!(!host.is_revoking());
        assert_eq!(host.held().unwrap().revision, if by_change { 4 } else { 3 });
    }
}

/// Any change goes on with what an earlier one left, also one that only opens something. So does the agent's upkeep.
#[test]
fn a_new_grant_or_a_repair_finishes_an_earlier_deletion() {
    for by_grant in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::default();
        let host = enforced(&kernel, &roles);
        let [gone, new] = [11, 12].map(|last| tuple([192, 168, 6, last], LAN, 4460));
        host.grant("bulk:one", &[gone], until(600)).unwrap();
        kernel
            .flows
            .set(vec![to_host("192.168.6.11:50000", "192.168.6.10:4460")]);
        kernel.fail_end.set(true);
        host.release_grants(|_| true).unwrap();
        let state = || host.look(None).unwrap().unwrap();
        assert!(state().revoking && state().repairs_itself());
        kernel.fail_end.set(false);
        let replaces = kernel.replaces.get();
        if by_grant {
            host.grant("bulk:two", &[new], until(600)).unwrap();
            assert_eq!(open(&kernel), [(new, Some(600))]);
        } else {
            host.repair(|| Some(PolicyMode::Enforce)).unwrap();
        }
        assert!(kernel.flows.borrow().is_empty() && !state().revoking);
        assert_eq!(kernel.replaces.get(), replaces);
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
