use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use orbit_firewall::nft::Ruleset;
use orbit_firewall::ufw_shim::{ClusterLanChange, ClusterLanStep, ClusterLanSync};
use orbit_proto::firewall::ClusterLanProtocol;

use super::super::tests::{TestKernel, lan, only, rule, settings, snapshot, test_ports};
use super::super::*;
use super::Hub;
use crate::test_nats::Nats;

fn no_answer(_: Applied) -> Result<(), String> {
    Err("no answer".into())
}

/// A default-drop node that holds revision 1 with one deny, and the `kernel` it runs on.
fn enforced<'a>(
    kernel: &'a TestKernel,
    roles: &'a roles::Settings,
) -> HostFirewall<'a, &'a TestKernel> {
    fs::create_dir_all(roles.role_marks()).unwrap();
    let host = kernel.host(roles);
    host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
    let first = snapshot(1, vec![deny(1, "5432")], Vec::new());
    let (mode, held) = host.configured().unwrap();
    host.hold(&transaction::render(
        held.with(&first).unwrap(),
        host.facts(mode),
        None,
    ))
    .unwrap();
    host
}

fn deny(id: u64, port: &str) -> FirewallRule {
    rule(id, orbit_proto::firewall::Verdict::Deny, port)
}

fn mark(roles: &roles::Settings, role: &str) -> PathBuf {
    let mark = Path::new(&roles.role_marks()).join(role);
    fs::write(&mark, "installed").unwrap();
    mark
}

fn standing(host: &HostFirewall<'_, &TestKernel>) -> Option<Unconfirmed> {
    let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
    state.unconfirmed
}

fn opens(table: &Ruleset, comment: &str) -> bool {
    table.rules.iter().any(|rule| rule.comment == comment)
}

#[test]
fn a_changed_table_is_kept_only_once_the_hub_confirmed_the_loaded_one() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let next = snapshot(2, vec![deny(2, "25")], Vec::new());
    for confirms in [true, false] {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let kernel = TestKernel::confirmed_by(move |applied| {
            seen.lock().unwrap().push(applied);
            if confirms { Ok(()) } else { no_answer(applied) }
        });
        let host = enforced(&kernel, &roles);
        let (before, held) = (kernel.ruleset(), host.held().unwrap());
        let answer = host.apply_snapshot(&only(next.clone()));
        assert_eq!(*asked.lock().unwrap(), [next.applied()]);
        if confirms {
            assert_eq!(answer.unwrap()["revision"], 2);
            assert_ne!(kernel.ruleset(), before);
            assert_eq!(kernel.applied(&roles), Some(next.applied()));
            // The whole policy is saved with the rules, the revision and the digest it was confirmed with.
            let saved: Value =
                serde_json::from_slice(&fs::read(host.stored_path()).unwrap()).unwrap();
            assert_eq!(saved["revision"], 2);
            assert_eq!(saved["rules"][0]["port"], "25");
            assert_eq!(
                saved["rendered"]["digest"],
                next.applied().digest.to_string()
            );
            assert_eq!(saved["rendered"]["policy"]["ssh_ports"], json!([22]));
        } else {
            assert_eq!(answer.unwrap_err().code(), "firewall.unconfirmed");
            assert_eq!((kernel.ruleset(), host.held().unwrap()), (before, held));
        }
        fs::remove_dir_all(dir.path().join("firewall")).unwrap();
        fs::remove_file(dir.path().join("firewall.json")).unwrap();
    }
}

#[test]
fn a_table_equal_to_the_confirmed_one_needs_no_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::confirmed_by(|_| panic!("nothing changed"));
    let host = enforced(&kernel, &roles);
    // A higher number for the same content, as the Hub gives out after a refused change.
    let again = snapshot(5, vec![deny(1, "5432")], Vec::new());
    host.apply_snapshot(&only(again.clone())).unwrap();
    assert_eq!(kernel.applied(&roles), Some(again.applied()));
    host.configure(&Sent::Nothing, Some(PolicyMode::Enforce), Part::All)
        .unwrap();
    // A table that someone else changed or took away is the confirmed one again, with no Hub.
    let before = kernel.ruleset();
    kernel.reboot();
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert_eq!(kernel.ruleset(), before);
}

#[test]
fn failed_role_removal_and_changed_ssh_port_stay_reverted_after_a_reboot() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    fs::create_dir_all(roles.role_marks()).unwrap();
    let role = mark(&roles, "ingress");
    let kernel = TestKernel::confirmed_by(no_answer);
    let host = enforced(&kernel, &roles);
    let before = kernel.ruleset();
    assert!(opens(&before, "floor:role-https"));

    // The role is gone and sshd listens elsewhere before the firewall follows.
    fs::remove_file(role).unwrap();
    fs::create_dir_all(&host.etc_ssh).unwrap();
    fs::write(host.etc_ssh.join("sshd_config"), "Port 2222\n").unwrap();
    let error = host.configure(&Sent::Nothing, None, Part::All).unwrap_err();
    assert!(error.starts_with("firewall.unconfirmed: "), "{error}");
    assert_eq!(kernel.ruleset(), before);

    for _ in 0..2 {
        kernel.reboot();
        host.restore(|| panic!("the mode is known")).unwrap();
        assert_eq!(kernel.ruleset(), before);
        host.repair(|| Some(PolicyMode::Enforce)).unwrap();
        assert_eq!(kernel.ruleset(), before);
        assert_eq!(standing(&host), Some(Unconfirmed::Reverted));
    }
}

#[test]
fn restart_while_pending_loads_the_confirmed_policy() {
    for next_start in ["restart", "reboot", "observer"] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        // The agent dies while it waits: nothing after the question runs.
        let kernel = TestKernel::confirmed_by(|_| panic!("the agent is killed"));
        let host = enforced(&kernel, &roles);
        let before = kernel.ruleset();
        let next = snapshot(2, vec![deny(2, "25")], Vec::new());
        let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            host.apply_snapshot(&only(next.clone()))
        }));
        assert!(killed.is_err());
        assert_ne!(kernel.ruleset(), before, "the candidate is still loaded");
        assert_eq!(standing(&host), Some(Unconfirmed::Waiting));
        match next_start {
            // A change that failed without a restart is put back by the agent's own upkeep.
            "observer" => host.repair(|| Some(PolicyMode::Enforce)).unwrap(),
            start => {
                if start == "reboot" {
                    kernel.reboot();
                }
                host.restore(|| panic!("the mode is known")).unwrap();
            }
        }
        assert_eq!(kernel.ruleset(), before);
        assert_eq!(standing(&host), None);
        assert_eq!(kernel.applied(&roles).unwrap().revision, 1);
    }
}

#[test]
fn a_candidate_is_recorded_before_the_kernel_changes() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::confirmed_by(|_| panic!("it was never loaded"));
    let host = enforced(&kernel, &roles);
    let before = kernel.ruleset();
    // Without the record the kernel stays as it is.
    let candidates = dir.path().join("firewall/candidates.json");
    fs::remove_file(&candidates).unwrap();
    fs::create_dir(&candidates).unwrap();
    let next = only(snapshot(2, vec![deny(2, "25")], Vec::new()));
    let error = host.apply_snapshot(&next).unwrap_err();
    assert_eq!(error.code(), "firewall.store_failed");
    assert_eq!(kernel.ruleset(), before);
}

/// What the node keeps in `ufw`, by the name prefix of the test that asks.
static UFW: Mutex<BTreeMap<String, Vec<ClusterLanAllow>>> = Mutex::new(BTreeMap::new());

/// `ufw` with [`UFW`] as its rules.
fn in_memory(
    prefix: &str,
    allows: &[ClusterLanAllow],
    step: ClusterLanStep,
    _: Option<std::time::Instant>,
    change: &Mutex<ClusterLanChange>,
) -> Result<ClusterLanSync, String> {
    let mut ufw = UFW.lock().unwrap();
    let mut change = change.lock().unwrap();
    let held = ufw.entry(prefix.to_owned()).or_default();
    let before = held.clone();
    let mut sync = ClusterLanSync::default();
    let (asked, other): (Vec<_>, Vec<_>) = before.iter().partition(|rule| allows.contains(rule));
    let new = allows.iter().filter(|rule| !before.contains(rule));
    match step {
        ClusterLanStep::Replace => *held = [asked, new.copied().collect()].concat(),
        ClusterLanStep::Add => {
            sync.stale = other;
            change.added.extend(new);
            held.extend(&change.added);
        }
        ClusterLanStep::Delete => {
            *held = other;
        }
        _ => {
            held.retain(|rule| !change.added.contains(rule));
        }
    }
    sync.changed = *held != before;
    Ok(sync)
}

/// A program in place of `ufw`, which keeps its rules in a file. A file `slow` makes it hang at once, `hang` once after it
/// took a rule, and `refuse` fails the deletion of each rule with that text. `before` and `after` hold the seconds each
/// command takes before it does anything, or once it has, and `cost-<command>` those of one command.
/// `load` is a number of commands, the seconds each of these takes, and those of every later one.
struct Program(tempfile::TempDir);

impl Program {
    /// A rule that is not Orbit's.
    const FOREIGN: &str = "ufw allow from 192.0.2.7 to any port 9000";

    fn new(prefix: &str) -> Self {
        let program = Self(tempfile::tempdir().unwrap());
        fs::write(program.path("rules"), format!("{}\n", Self::FOREIGN)).unwrap();
        fs::write(
            program.path("script"),
            r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
[ ! -e slow ] || exec sleep 60
[ ! -e before ] || sleep "$(cat before)"
[ ! -e "cost-$1" ] || sleep "$(cat "cost-$1")"
if [ -e load ]; then
    read -r left first later < load
    [ "$left" -gt 0 ] || first=$later
    echo "$((left - 1)) $first $later" > load
    sleep "$first"
fi
case "$1" in
status) echo "Status: active" ;;
show) cat rules ;;
allow) rule=$(echo "ufw $*" | sed "s/comment \(.*\)/comment '\1'/")
    grep -qxF -e "$rule" rules || echo "$rule" >> rules
    [ ! -e hang ] || { rm hang; exec sleep 60; } ;;
--force) comment=$(echo "$*" | sed 's/.*comment //')
    [ ! -e refuse ] || ! echo "$comment" | grep -q -e "$(cat refuse)" || exit 1
    grep -v "$comment" rules > next; mv next rules ;;
esac
[ ! -e after ] || exec sleep "$(cat after)"
"#,
        )
        .unwrap();
        // Another process writes the program: a fork of another test cannot hold it open and keep it from running.
        let install = std::process::Command::new("install")
            .args(["-m", "755"])
            .args([program.path("script"), program.path("ufw")])
            .status();
        assert!(install.unwrap().success());
        let ufw = program.path("ufw").display().to_string();
        PROGRAMS.lock().unwrap().insert(prefix.to_owned(), ufw);
        program
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn rules(&self) -> BTreeSet<String> {
        let text = fs::read_to_string(self.path("rules")).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    fn sync(
        prefix: &str,
        allows: &[ClusterLanAllow],
        step: ClusterLanStep,
        until: Option<std::time::Instant>,
        change: &Mutex<ClusterLanChange>,
    ) -> Result<ClusterLanSync, String> {
        let ufw = PROGRAMS.lock().unwrap()[prefix].clone();
        orbit_firewall::ufw_shim::sync_cluster_lan_with(&ufw, prefix, allows, step, until, change)
            .map_err(|error| error.to_string())
    }
}

/// The [`Program`] of each test, by its name prefix.
static PROGRAMS: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

fn router(last: u8, port: u16) -> ClusterLanAllow {
    lan(last, ClusterLanProtocol::Tcp, port)
}

#[test]
fn a_revert_and_a_restart_on_a_shared_host_restore_the_cluster_lan_rules_in_ufw() {
    for killed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut roles = settings(&dir);
        roles.prefix = format!("lan-{killed}");
        let in_ufw = || UFW.lock().unwrap()[&roles.prefix].clone();
        let (former, newer) = (
            vec![lan(40, ClusterLanProtocol::Udp, 51820)],
            vec![lan(41, ClusterLanProtocol::Udp, 51820)],
        );
        // Until the Hub answers, both are there.
        let both = [former.clone(), newer.clone()].concat();
        let answers = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&answers);
        let prefix = roles.prefix.clone();
        let kernel = TestKernel::confirmed_by(move |applied| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(());
            }
            assert_eq!(UFW.lock().unwrap()[&prefix], both);
            assert!(!killed, "the agent is killed");
            no_answer(applied)
        });
        let mut host = kernel.host(&roles);
        host.sync_ufw_cluster_lan = in_memory;
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        host.apply_snapshot(&only(snapshot(1, Vec::new(), former.clone())))
            .unwrap();
        let before = kernel.ruleset();
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            host.apply_snapshot(&only(snapshot(2, Vec::new(), newer)))
        }));
        if killed {
            assert!(ended.is_err());
            host.restore(|| panic!("the mode is known")).unwrap();
        } else {
            assert_eq!(ended.unwrap().unwrap_err().code(), "firewall.unconfirmed");
        }
        assert_eq!(answers.load(Ordering::SeqCst), 2);
        assert_eq!((kernel.ruleset(), in_ufw()), (before, former));
    }
}

/// A new `WireGuard` listener inside `vpn.converge`, whose order also carries another rule.
#[test]
fn an_unrelated_change_in_the_same_snapshot_still_needs_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    TestKernel::install_vpn(&roles);
    let reachable = Arc::new(AtomicBool::new(false));
    let hub = Arc::clone(&reachable);
    let kernel = TestKernel::confirmed_by(move |applied| {
        if hub.load(Ordering::SeqCst) {
            Ok(())
        } else {
            no_answer(applied)
        }
    });
    let host = enforced(&kernel, &roles);
    let listens = |port: u16| {
        let text = orbit_firewall::format::ruleset(&kernel.ruleset());
        text.contains(&format!("udp dport {port} counter accept"))
    };
    let held = kernel.applied(&roles);
    assert!(listens(51821));
    let ports = TransportPorts {
        nats: NonZeroU16::new(4299).unwrap(),
        wireguard: NonZeroU16::new(51900),
        ..test_ports()
    };
    let next = Snapshot::new(2, vec![deny(1, "5432"), deny(2, "25")], ports, Vec::new());
    let sent = Sent::Snapshot(Box::new(next.clone()));
    host.moving(&sent, |open| {
        fs::write(&host.wg_config, "[Interface]\nListenPort = 51900\n").unwrap();
        open()?;
        assert!(listens(51900), "the step has its listener at once");
        Ok(())
    })
    .unwrap();
    let after = kernel.ruleset();
    assert!(!listens(51821) && !opens(&after, "orbit:rule-2"));
    let refused = host.configure(&sent, None, Part::Nothing).unwrap_err();
    assert!(refused.starts_with("firewall.unconfirmed"), "{refused}");

    // The listener is confirmed, and the rest stays the last complete snapshot, whoever answers from here on.
    reachable.store(true, Ordering::SeqCst);
    for reboot in [false, true] {
        if reboot {
            kernel.reboot();
            host.restore(|| panic!("the mode is known")).unwrap();
        }
        assert_eq!(standing(&host), None);
        host.repair(|| Some(PolicyMode::Enforce)).unwrap();
        host.configure(&Sent::Nothing, None, Part::All).unwrap();
        assert_eq!(kernel.ruleset(), after, "after a reboot: {reboot}");
        assert_eq!(kernel.applied(&roles), held);
    }
    host.apply_snapshot(&only(next.clone())).unwrap();
    assert_eq!(kernel.applied(&roles), Some(next.applied()));
    assert!(opens(&kernel.ruleset(), "orbit:rule-2") && listens(51900) && !listens(51821));
    // From now on the snapshot's own port counts again.
    let later = TransportPorts {
        wireguard: NonZeroU16::new(51901),
        ..ports
    };
    host.apply_snapshot(&only(Snapshot::new(3, Vec::new(), later, Vec::new())))
        .unwrap();
    assert!(listens(51901));
}

/// An order about the node's roles, as [`RoleOrder`] frames it.
fn ordering<T>(
    host: &HostFirewall<'_, &TestKernel>,
    order: impl FnOnce() -> Result<T, ActionError>,
) -> Result<T, ActionError> {
    host.begin_order().map_err(store_failure)?;
    let done = order();
    host.end_order(done.is_err()).map_err(store_failure)?;
    done
}

/// A role order is refused, cut off while it waits, cut off before it reached the firewall, or fails before that.
#[test]
fn a_failed_role_order_with_another_snapshot_waits_for_a_converge() {
    for how in ["refused", "killed", "killed early", "failed early"] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        fs::create_dir_all(roles.role_marks()).unwrap();
        let role = mark(&roles, "ingress");
        let reachable = Arc::new(AtomicBool::new(false));
        let hub = Arc::clone(&reachable);
        let kernel = TestKernel::confirmed_by(move |applied| {
            if hub.load(Ordering::SeqCst) {
                return Ok(());
            }
            assert_ne!(how, "killed", "the agent is killed");
            no_answer(applied)
        });
        let host = enforced(&kernel, &roles);
        let before = kernel.ruleset();
        let peers = vec![lan(40, ClusterLanProtocol::Udp, 51820)];
        let next = snapshot(2, vec![deny(1, "5432")], peers);
        let sent = Sent::Snapshot(Box::new(next.clone()));
        let order = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _lock = role::lock(&roles).unwrap();
            ordering(&host, || {
                fs::remove_file(&role).unwrap();
                // The observer looks while the order is half way. The facts are not settled yet.
                reachable.store(true, Ordering::SeqCst);
                host.repair(|| Some(PolicyMode::Enforce)).unwrap();
                assert_eq!(kernel.ruleset(), before, "{how}");
                reachable.store(false, Ordering::SeqCst);
                match how {
                    "killed early" => panic!("the agent is killed"),
                    "failed early" => Err("a step failed".into()),
                    _ => host
                        .configure(&sent, None, Part::All)
                        .map_err(store_failure),
                }
            })
        }));
        assert_eq!(order.is_err(), how.starts_with("killed"), "{how}");
        assert!(order.is_err() || order.unwrap().is_err());

        // The Hub answers again, and nobody converges the node.
        reachable.store(true, Ordering::SeqCst);
        if how.starts_with("killed") {
            host.restore(|| panic!("the mode is known")).unwrap();
        }
        for reboot in [false, true] {
            if reboot {
                kernel.reboot();
                host.restore(|| panic!("the mode is known")).unwrap();
            }
            for _ in 0..3 {
                host.repair(|| Some(PolicyMode::Enforce)).unwrap();
                assert_eq!(kernel.ruleset(), before, "{how}");
                assert_eq!(standing(&host), Some(Unconfirmed::Reverted), "{how}");
            }
        }
        // The Hub catches the node up with the snapshot, and a new Instance has it converge the node for a runtime.
        // Neither is an order about its roles.
        host.apply_snapshot(&only(next.clone())).unwrap();
        host.configure(&sent, Some(PolicyMode::Enforce), Part::New)
            .unwrap();
        host.repair(|| Some(PolicyMode::Enforce)).unwrap();
        let table = kernel.ruleset();
        assert!(opens(&table, "floor:cluster-lan") && opens(&table, "floor:role-https"));
        assert_eq!(standing(&host), Some(Unconfirmed::Reverted), "{how}");
        // Nor does another fact of the node, which gets its own try, or an order about another role.
        fs::create_dir_all(&host.etc_ssh).unwrap();
        fs::write(host.etc_ssh.join("sshd_config"), "Port 2222\n").unwrap();
        assert_eq!(standing(&host), Some(Unconfirmed::Untried), "{how}");
        host.repair(|| Some(PolicyMode::Enforce)).unwrap();
        mark(&roles, "bus");
        host.configure(&Sent::Nothing, None, Part::Role("bus"))
            .unwrap();
        let text = orbit_firewall::format::ruleset(&kernel.ruleset());
        assert!(text.contains("tcp dport 2222 counter accept"), "{text}");
        let table = kernel.ruleset();
        assert!(opens(&table, "floor:bus") && opens(&table, "floor:role-https"));
        assert_eq!(standing(&host), Some(Unconfirmed::Reverted), "{how}");

        host.configure(&Sent::Nothing, Some(PolicyMode::Enforce), Part::All)
            .unwrap();
        assert!(!opens(&kernel.ruleset(), "floor:role-https"));
        assert_eq!(standing(&host), None);
    }
}

/// The same order sent again tries its own role. A fact that went back and changed anew is new.
#[test]
fn a_put_back_fact_is_tried_again_by_its_own_order_or_once_it_changed() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let reachable = Arc::new(AtomicBool::new(false));
    let hub = Arc::clone(&reachable);
    let kernel = TestKernel::confirmed_by(move |applied| {
        if hub.load(Ordering::SeqCst) {
            Ok(())
        } else {
            no_answer(applied)
        }
    });
    let host = enforced(&kernel, &roles);
    let (one, other) = (mark(&roles, "ingress"), mark(&roles, "nats"));
    host.configure(&Sent::Nothing, None, Part::Role("nats"))
        .unwrap_err();
    reachable.store(true, Ordering::SeqCst);
    host.configure(&Sent::Nothing, None, Part::Role("nats"))
        .unwrap();
    let opened = |comment| opens(&kernel.ruleset(), comment);
    assert!(opened("floor:role-nats") && !opened("floor:role-https"));

    // The role goes and comes again. The observer sees it go, although nothing is to repair then.
    assert!(!host.outdated(None).unwrap());
    fs::remove_file(&one).unwrap();
    assert_eq!(standing(&host), None);
    assert!(host.outdated(None).unwrap());
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert!(!host.outdated(None).unwrap());
    mark(&roles, "ingress");
    assert_eq!(standing(&host), Some(Unconfirmed::Untried));
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert!(opened("floor:role-https"));
    assert!(other.exists());
}

/// The Hub sends an order again that a crash cut off. It starts where the first one stopped, and fails too.
#[test]
fn a_role_order_that_was_cut_off_and_sent_again_is_judged_from_its_first_start() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    fs::create_dir_all(roles.role_marks()).unwrap();
    let role = mark(&roles, "ingress");
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let before = kernel.ruleset();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        ordering(&host, || -> Result<(), ActionError> {
            fs::remove_file(&role).unwrap();
            panic!("the agent is killed")
        })
    }));
    host.restore(|| panic!("the mode is known")).unwrap();
    ordering(&host, || Err::<(), _>("a later step failed".into())).unwrap_err();
    for _ in 0..3 {
        host.repair(|| Some(PolicyMode::Enforce)).unwrap();
        assert_eq!(kernel.ruleset(), before);
        assert_eq!(standing(&host), Some(Unconfirmed::Reverted));
    }
}

/// After the broker moved, `nats` opens ports that the Hub's own role beside it no longer does.
#[test]
fn a_failed_removal_of_the_broker_beside_the_hub_counts_as_a_change() {
    for external in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        fs::create_dir_all(roles.role_marks()).unwrap();
        mark(&roles, "hub");
        let role = mark(&roles, "nats");
        let kernel = TestKernel::default();
        let host = enforced(&kernel, &roles);
        let ports = TransportPorts {
            broker_external: external,
            ..test_ports()
        };
        host.apply_snapshot(&only(Snapshot::new(2, Vec::new(), ports, Vec::new())))
            .unwrap();
        let before = kernel.ruleset();
        ordering(&host, || -> Result<(), ActionError> {
            fs::remove_file(&role).unwrap();
            Err("a step failed".into())
        })
        .unwrap_err();
        host.repair(|| Some(PolicyMode::Enforce)).unwrap();
        assert_eq!(kernel.ruleset(), before, "broker_external: {external}");
        // While both roles open the same ports, removing one changes nothing.
        let left = external.then_some(Unconfirmed::Reverted);
        assert_eq!(standing(&host), left);
    }
}

/// The Hub's role gets its other name with a snapshot that is refused once, comes with it again, and is then removed.
#[test]
fn a_renamed_hub_role_is_one_fact_and_leaves_with_its_removal() {
    let names = [orbit_proto::HUB_ROLE, orbit_proto::LEGACY_HUB_ROLE];
    for (from, to, removed) in [
        (names[1], names[0], names[0]),
        (names[0], names[1], names[1]),
        // An order can name the role as the node no longer does.
        (names[1], names[0], names[1]),
        (names[0], names[1], names[0]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        fs::create_dir_all(roles.role_marks()).unwrap();
        let mut held = mark(&roles, from);
        let reachable = Arc::new(AtomicBool::new(false));
        let hub = Arc::clone(&reachable);
        let kernel = TestKernel::confirmed_by(move |applied| {
            if hub.load(Ordering::SeqCst) {
                Ok(())
            } else {
                no_answer(applied)
            }
        });
        let host = enforced(&kernel, &roles);
        let broker = || {
            let table = kernel.ruleset();
            let floor =
                |rule: &&orbit_firewall::nft::Rule| rule.comment.starts_with("floor:role-nats");
            table.rules.iter().filter(floor).count()
        };
        let confirmed = || host.held().unwrap().rendered.unwrap().facts;
        let (before, facts, opened) = (kernel.ruleset(), confirmed(), broker());
        assert!(opened > 0);

        let peers = vec![lan(40, ClusterLanProtocol::Udp, 51820)];
        let next = snapshot(2, vec![deny(1, "5432")], peers);
        let sent = Sent::Snapshot(Box::new(next.clone()));
        let rename = |held: &mut PathBuf| {
            ordering(&host, || {
                let renamed = held.with_file_name(to);
                if held.exists() {
                    fs::rename(&*held, &renamed).unwrap();
                }
                *held = renamed;
                host.configure(&sent, None, Part::Role(to))
                    .map_err(store_failure)
            })
        };
        let refused = rename(&mut held).unwrap_err();
        assert_eq!(refused.code(), "firewall.unconfirmed", "{refused}");
        assert_eq!((kernel.ruleset(), confirmed()), (before, facts.clone()));

        reachable.store(true, Ordering::SeqCst);
        rename(&mut held).unwrap();
        assert_eq!(kernel.applied(&roles), Some(next.applied()));
        assert_eq!((broker(), confirmed()), (opened, facts));
        assert_eq!(standing(&host), None);

        ordering(&host, || {
            fs::remove_file(&held).unwrap();
            host.configure(&Sent::Nothing, None, Part::Role(removed))
                .map_err(store_failure)
        })
        .unwrap();
        reachable.store(false, Ordering::SeqCst);
        for reboot in [false, true] {
            if reboot {
                kernel.reboot();
                host.restore(|| panic!("the mode is known")).unwrap();
            }
            host.repair(|| Some(PolicyMode::Enforce)).unwrap();
            assert_eq!(broker(), 0, "{from} to {to}, reboot: {reboot}");
            let facts = json!(confirmed());
            assert_eq!(facts["roles"], json!([]), "{from} to {to}");
            assert_eq!(standing(&host), None);
        }
    }
}

/// A step or order that changes its own part of the facts leaves a failed role order as it was.
#[test]
fn a_new_listener_does_not_bring_in_the_roles_of_a_failed_order() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    TestKernel::install_vpn(&roles);
    let role = mark(&roles, "ingress");
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    ordering(&host, || -> Result<(), ActionError> {
        fs::remove_file(&role).unwrap();
        Err("a step failed".into())
    })
    .unwrap_err();
    host.moving(&Sent::Nothing, |open| {
        fs::write(&host.wg_config, "[Interface]\nListenPort = 51900\n").unwrap();
        open()
    })
    .unwrap();
    host.configure(&Sent::Nothing, None, Part::Dns).unwrap();
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    let text = orbit_firewall::format::ruleset(&kernel.ruleset());
    assert!(text.contains("udp dport 51900 counter accept"), "{text}");
    assert!(opens(&kernel.ruleset(), "floor:role-https"));
    assert_eq!(standing(&host), Some(Unconfirmed::Reverted));
}

/// The 20 seconds start before the kernel changes, and `ufw` works within them.
#[test]
fn slow_ufw_work_leaves_less_time_for_the_hub_and_never_more_for_the_candidate() {
    static UNTIL: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let in_time: SyncUfw = |_, _, step, until, _| {
        if step == ClusterLanStep::Add {
            *UNTIL.lock().unwrap() = Some(until.expect("a candidate has a deadline"));
        }
        Ok(ClusterLanSync::default())
    };
    let too_slow: SyncUfw = |_, _, step, _, _| {
        if step == ClusterLanStep::Add {
            return Err("ufw did not finish in time".into());
        }
        Ok(ClusterLanSync::default())
    };
    for (sync, confirms) in [(in_time, true), (too_slow, false)] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let kernel = TestKernel::confirmed_until(move |_, until| {
            assert!(confirms, "there is no time left to ask");
            assert_eq!(*UNTIL.lock().unwrap(), Some(until), "one deadline for both");
            assert!(until <= std::time::Instant::now() + super::LIMIT);
            Ok(())
        });
        let mut host = kernel.host(&roles);
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        host.sync_ufw_cluster_lan = sync;
        let peers = vec![lan(40, ClusterLanProtocol::Udp, 51820)];
        let answer = host.apply_snapshot(&only(snapshot(1, Vec::new(), peers)));
        assert_eq!(answer.is_ok(), confirms, "{answer:?}");
        assert_eq!(kernel.table.borrow().is_some(), confirms);
    }
}

#[test]
fn a_transport_step_that_fails_brings_the_confirmed_listener_back() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    TestKernel::install_vpn(&roles);
    let kernel = TestKernel::confirmed_by(|_| panic!("a step asks nobody"));
    let host = enforced(&kernel, &roles);
    let before = (kernel.ruleset(), host.held().unwrap());
    let failed = host.moving(&Sent::Nothing, |open| -> Result<(), String> {
        fs::write(&host.wg_config, "[Interface]\nListenPort = 51900\n").unwrap();
        open()?;
        assert_ne!(kernel.ruleset(), before.0);
        Err("vpn.hub_peer_missing".into())
    });
    assert_eq!(failed.unwrap_err(), "vpn.hub_peer_missing");
    assert_eq!((kernel.ruleset(), host.held().unwrap()), before);
}

#[test]
fn an_observer_tick_while_pending_reports_state_and_does_not_replace_the_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let (ask, asked) = mpsc::channel();
    let (answer, answers) = mpsc::channel();
    let answers = Mutex::new(answers);
    let kernel = TestKernel::confirmed_by(move |_| {
        ask.send(()).unwrap();
        answers.lock().unwrap().recv().unwrap()
    });
    let host = enforced(&kernel, &roles);
    let next = snapshot(2, vec![deny(2, "25")], Vec::new());
    std::thread::scope(|scope| {
        let change = scope.spawn(|| kernel.host(&roles).apply_snapshot(&only(next.clone())));
        asked.recv().unwrap();
        let candidate = kernel.ruleset();
        assert!(opens(&candidate, "orbit:rule-2"));

        // The answer comes only afterwards, so neither of these waits for it.
        let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
        assert_eq!(state.unconfirmed, Some(Unconfirmed::Waiting));
        assert_eq!(state.applied.unwrap().revision, 1, "the confirmed one");
        assert_eq!(host.list().unwrap().rules[0].id, 1);
        assert!(state.repairs_itself());
        host.repair(|| Some(PolicyMode::Enforce)).unwrap();
        assert_eq!(kernel.ruleset(), candidate);

        answer.send(Ok(())).unwrap();
        change.join().unwrap().unwrap();
    });
    assert_eq!(standing(&host), None);
    assert_eq!(kernel.applied(&roles), Some(next.applied()));
}

#[test]
fn a_grant_requested_while_pending_is_applied_after_it() {
    for confirms in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let (ask, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        let answers = Mutex::new(answers);
        let kernel = TestKernel::confirmed_by(move |applied| {
            ask.send(()).unwrap();
            answers.lock().unwrap().recv().unwrap();
            if confirms { Ok(()) } else { no_answer(applied) }
        });
        let host = enforced(&kernel, &roles);
        let next = only(snapshot(2, vec![deny(2, "25")], Vec::new()));
        let peer = LanPeerPort {
            source: "192.168.6.11".parse().unwrap(),
            port: NonZeroU16::new(8444).unwrap(),
        };
        std::thread::scope(|scope| {
            let change = scope.spawn(|| kernel.host(&roles).apply_snapshot(&next));
            asked.recv().unwrap();
            let busy = host.turn(Duration::ZERO).unwrap_err();
            assert!(busy.starts_with("firewall.busy"), "{busy}");
            let (start, started) = mpsc::channel();
            let grant = scope.spawn({
                let (kernel, roles) = (&kernel, &roles);
                move || {
                    start.send(()).unwrap();
                    kernel.set_lan_peer(roles, "bulk:1:a", Some(peer))
                }
            });
            started.recv().unwrap();
            assert!(!opens(&kernel.ruleset(), "floor:lan-peer"));
            assert!(!host.lan_peers_path().exists());
            answer.send(()).unwrap();
            assert_eq!(change.join().unwrap().is_ok(), confirms);
            assert_eq!(grant.join().unwrap().unwrap(), Some(peer));
        });
        let table = kernel.ruleset();
        assert!(opens(&table, "floor:lan-peer"));
        assert_eq!(opens(&table, "orbit:rule-2"), confirms);
        assert_eq!(opens(&table, "orbit:rule-1"), !confirms);
    }
}

#[test]
fn a_rejected_local_candidate_is_not_retried_in_a_loop() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let reachable = Arc::new(AtomicBool::new(false));
    let asked = Arc::new(AtomicUsize::new(0));
    let (hub, count) = (Arc::clone(&reachable), Arc::clone(&asked));
    let kernel = TestKernel::confirmed_by(move |applied| {
        count.fetch_add(1, Ordering::SeqCst);
        if hub.load(Ordering::SeqCst) {
            Ok(())
        } else {
            no_answer(applied)
        }
    });
    let host = enforced(&kernel, &roles);
    let before = kernel.ruleset();
    let tries = || asked.load(Ordering::SeqCst);
    let tick = || {
        let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
        if state.repairs_itself() {
            let _ = host.repair(|| Some(PolicyMode::Enforce));
        }
    };
    tick();
    assert_eq!(tries(), 0);

    mark(&roles, "ingress");
    assert_eq!(standing(&host), Some(Unconfirmed::Untried));
    (0..5).for_each(|_| tick());
    assert_eq!(tries(), 1, "once");
    assert_eq!(kernel.ruleset(), before);
    assert_eq!(standing(&host), Some(Unconfirmed::Reverted));
    // It stays on record that the node wants something else, and a lost table is still repaired.
    let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
    assert!(state.needs_reconcile() && !state.repairs_itself());
    kernel.reboot();
    tick();
    assert_eq!((kernel.ruleset(), tries()), (before.clone(), 1));
    // Work that only needs the confirmed table goes on with it.
    host.reload().unwrap();
    assert_eq!((kernel.ruleset(), tries()), (before, 1));

    // Another fact is another candidate.
    mark(&roles, "nats");
    (0..5).for_each(|_| tick());
    assert_eq!(tries(), 2);
    // A converge tries the rejected one again.
    reachable.store(true, Ordering::SeqCst);
    host.configure(&Sent::Nothing, Some(PolicyMode::Enforce), Part::All)
        .unwrap();
    assert_eq!(tries(), 3);
    assert_eq!(standing(&host), None);
    assert!(opens(&kernel.ruleset(), "floor:role-https"));
}

fn credentials(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("nats.nkey");
    let seed = nkeys::KeyPair::new_user().seed().unwrap();
    fs::write(&path, format!("{seed}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn hub(dir: &tempfile::TempDir, url: String) -> Hub {
    Hub {
        bootstrap: url,
        switch: crate::hub_switch::Store::in_state_dir(dir.path()),
        credentials: credentials(dir),
        node: "n1".into(),
        prefix: "orbit".into(),
    }
}

#[tokio::test(start_paused = true)]
async fn no_answer_restores_the_confirmed_policy() {
    // A broker that takes the connection and never speaks.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let hub = hub(&dir, format!("nats://{}", silent.local_addr().unwrap()));
    let next = snapshot(2, vec![deny(2, "25")], Vec::new());
    let started = tokio::time::Instant::now();
    let error = hub
        .confirmed(next.applied(), super::LIMIT)
        .await
        .unwrap_err();
    assert_eq!(started.elapsed(), Duration::from_secs(20));

    let kernel = TestKernel::confirmed_by(move |_| Err(format!("{error:#}")));
    let host = enforced(&kernel, &roles);
    let before = kernel.ruleset();
    let error = host.apply_snapshot(&only(next)).unwrap_err();
    assert_eq!(error.code(), "firewall.unconfirmed");
    assert!(
        error.to_string().contains("within 20 seconds"),
        "it says how long it waited: {error}"
    );
    assert_eq!(kernel.ruleset(), before);
}

/// Forwards connections to a broker until it is told to take no new one. The open ones stay.
struct Way {
    url: String,
    takes: Arc<AtomicBool>,
}

fn path_to(broker: &str) -> Way {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("nats://{}", listener.local_addr().unwrap());
    let takes = Arc::new(AtomicBool::new(true));
    let (open, to) = (
        Arc::clone(&takes),
        broker.trim_start_matches("nats://").to_owned(),
    );
    std::thread::spawn(move || {
        for from in listener.incoming().flatten() {
            if !open.load(Ordering::SeqCst) {
                continue;
            }
            let to = TcpStream::connect(&to).unwrap();
            for (mut a, mut b) in [
                (from.try_clone().unwrap(), to.try_clone().unwrap()),
                (to, from),
            ] {
                std::thread::spawn(move || std::io::copy(&mut a, &mut b));
            }
        }
    });
    Way { url, takes }
}

/// Answers the confirmation requests of `node` with what `change` makes of the right answer.
async fn answers(
    client: &async_nats::Client,
    node: &str,
    change: impl Fn(Value) -> Value + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    use futures::StreamExt as _;
    let mut requests = client
        .subscribe(orbit_proto::firewall::confirm::subject("orbit", node))
        .await
        .unwrap();
    client.flush().await.unwrap();
    let (client, node) = (client.clone(), node.to_owned());
    tokio::spawn(async move {
        while let Some(message) = requests.next().await {
            let asked: super::Request = serde_json::from_slice(&message.payload).unwrap();
            let reply = change(serde_json::to_value(asked.confirm(&node)).unwrap());
            client
                .publish(message.reply.unwrap(), reply.to_string().into())
                .await
                .unwrap();
        }
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_already_open_connection_does_not_confirm() {
    let broker = Nats::start().await;
    let path = path_to(&broker.url);
    let hub_side = async_nats::connect(&broker.url).await.unwrap();
    let _answers = answers(&hub_side, "n1", |reply| reply).await;

    let dir = tempfile::tempdir().unwrap();
    let hub = hub(&dir, path.url.clone());
    let open = crate::nats_options(&hub.credentials, "n1", "orbit-agent n1")
        .unwrap()
        .connect(&path.url)
        .await
        .unwrap();
    let applied = snapshot(1, Vec::new(), Vec::new()).applied();
    let limit = Duration::from_secs(2);
    // A new connection reaches the Hub, and is not named like the agent's own.
    tokio::task::block_in_place(|| hub.ask(applied, Duration::from_secs(10))).unwrap();

    path.takes.store(false, Ordering::SeqCst);
    let refused = tokio::task::block_in_place(|| hub.ask(applied, limit));
    assert!(refused.unwrap_err().contains("the Hub did not confirm it"));
    // The agent's own connection asks the same question and is answered all the while.
    let request = super::Request::fresh(applied);
    let answer = open
        .request(
            orbit_proto::firewall::confirm::subject("orbit", "n1"),
            serde_json::to_vec(&request).unwrap().into(),
        )
        .await
        .unwrap();
    assert!(request.confirmed_by("n1", &answer.payload));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_answer_about_another_nonce_node_revision_or_digest_does_not_confirm() {
    let broker = Nats::start().await;
    let hub_side = async_nats::connect(&broker.url).await.unwrap();
    let applied = snapshot(1, Vec::new(), Vec::new()).applied();
    let wrong: [fn(Value) -> Value; 4] = [
        |mut reply| {
            reply["nonce"] = json!(uuid::Uuid::new_v4());
            reply
        },
        |mut reply| {
            reply["node"] = json!("n2");
            reply
        },
        |mut reply| {
            reply["applied"]["revision"] = json!(2);
            reply
        },
        |mut reply| {
            reply["applied"]["digest"] = json!("0".repeat(64));
            reply
        },
    ];
    let dir = tempfile::tempdir().unwrap();
    let hub = hub(&dir, broker.url.clone());
    for change in wrong {
        let answering = answers(&hub_side, "n1", change).await;
        let refused = tokio::task::block_in_place(|| hub.ask(applied, Duration::from_secs(1)));
        assert!(
            refused.unwrap_err().contains("confirms another firewall"),
            "the last answer is the reason"
        );
        answering.abort();
        let _ = answering.await;
    }
}

/// Through the real dispatch and receipt, on a node that has nothing the Hub could confirm.
#[test]
#[ignore = "requires root in a disposable network namespace"]
fn role_orders_answer_with_the_firewalls_own_code() {
    use orbit_proto::{ActionRequest, action};
    let ctx = crate::executor::tests::ctx();
    let run = |kind: &str, params: Value| {
        let request = ActionRequest {
            id: uuid::Uuid::new_v4(),
            kind: kind.into(),
            params,
        };
        crate::executor::dispatch(&ctx, &request)
    };
    let hub = json!({"role": "hub"});
    restore(&ctx.roles).unwrap();
    let added = run(action::ROLE_ADD, hub.clone());
    assert_eq!(added.error_code.as_deref(), Some("firewall.unconfirmed"));
    // The table a node starts with is the confirmed one. Here it has the role, which then goes.
    fs::remove_dir_all(Path::new(&ctx.roles.state).join("firewall")).unwrap();
    fs::remove_file(Path::new(&ctx.roles.state).join("firewall.json")).unwrap();
    restore(&ctx.roles).unwrap();
    let removed = run(action::ROLE_REMOVE, hub);
    assert_eq!(removed.error_code.as_deref(), Some("firewall.unconfirmed"));
    fs::remove_dir_all(&ctx.roles.state).unwrap();
}

#[test]
fn a_step_keeps_the_firewalls_code_and_no_other() {
    let busy = "firewall.busy: another firewall change is still running";
    assert_eq!(step_failure(busy.into()).code(), "firewall.busy");
    let other = step_failure("vpn.hub_start_failed: synthetic".into());
    assert_eq!(other.code(), orbit_proto::ACTION_FAILED);
}

/// The agent dies after it saved the confirmed policy and before it said so.
#[test]
fn a_crash_after_the_save_leaves_the_confirmed_change_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let candidates = dir.path().join("firewall/candidates.json");
    let waiting = Arc::new(Mutex::new(Vec::new()));
    let (seen, path) = (Arc::clone(&waiting), candidates.clone());
    let recorded = move |_: Applied, _: std::time::Instant| {
        *seen.lock().unwrap() = fs::read(&path).unwrap();
        Ok(())
    };
    let host = HostFirewall {
        confirm: &recorded,
        ..host
    };
    mark(&roles, "ingress");
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    let table = kernel.ruleset();
    assert!(opens(&table, "floor:role-https"));
    fs::write(&candidates, &*waiting.lock().unwrap()).unwrap();
    assert_eq!(standing(&host), Some(Unconfirmed::Waiting));
    host.restore(|| panic!("the mode is known")).unwrap();
    assert_eq!(kernel.ruleset(), table);
    assert_eq!(standing(&host), None);
}

/// `ufw` takes the candidate's rule and does not give it back at once.
#[test]
fn a_restore_that_fails_is_tried_again_until_it_works() {
    static STUCK: AtomicBool = AtomicBool::new(true);
    static HELD: Mutex<Vec<ClusterLanAllow>> = Mutex::new(Vec::new());
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::confirmed_by(no_answer);
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = |_, allows, _, _, _| {
        if allows.is_empty() && !HELD.lock().unwrap().is_empty() && STUCK.load(Ordering::SeqCst) {
            return Err("ufw is stuck".into());
        }
        *HELD.lock().unwrap() = allows.to_vec();
        Ok(ClusterLanSync::default())
    };
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    let peers = vec![lan(40, ClusterLanProtocol::Udp, 51820)];
    let error = host
        .apply_snapshot(&only(snapshot(1, Vec::new(), peers)))
        .unwrap_err();
    assert_eq!(error.code(), "firewall.unconfirmed");
    assert!(error.to_string().contains("restore: ufw is stuck"));
    assert!(
        kernel.table.borrow().is_none(),
        "the kernel's table is back"
    );
    let look = || host.observe(|| Ok(PolicyMode::Coexist)).unwrap().unwrap();
    assert!(look().repairs_itself());
    host.repair(|| Some(PolicyMode::Coexist)).unwrap_err();
    STUCK.store(false, Ordering::SeqCst);
    host.repair(|| Some(PolicyMode::Coexist)).unwrap();
    assert!(HELD.lock().unwrap().is_empty());
    assert!(!look().repairs_itself());
}

/// Adding to `ufw` can outlast the window, with an answer that comes late or with none.
#[test]
fn a_ufw_step_that_outlasts_the_window_never_keeps_the_candidate() {
    static SLOW: Mutex<Option<bool>> = Mutex::new(None);
    let slow: SyncUfw = |prefix, allows, step, until, change| {
        let done = in_memory(prefix, allows, step, until, change);
        let slow = *SLOW.lock().unwrap();
        match slow.filter(|_| step == ClusterLanStep::Add) {
            None => done,
            Some(answers) => {
                let until = until.expect("a candidate has a deadline");
                std::thread::sleep(until.saturating_duration_since(std::time::Instant::now()));
                if answers {
                    done
                } else {
                    Err("ufw did not finish in time".into())
                }
            }
        }
    };
    for answers in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let mut roles = settings(&dir);
        roles.prefix = "outlast".into();
        let in_ufw = || UFW.lock().unwrap()[&roles.prefix].clone();
        let asked = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&asked);
        let kernel = TestKernel::confirmed_by(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let mut host = kernel.host(&roles);
        host.sync_ufw_cluster_lan = slow;
        *SLOW.lock().unwrap() = None;
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        host.apply_snapshot(&only(snapshot(1, Vec::new(), vec![router(20, 443)])))
            .unwrap();
        let before = (kernel.ruleset(), in_ufw(), host.held().unwrap());

        *SLOW.lock().unwrap() = Some(answers);
        host.limit = Duration::from_secs(1);
        let next = only(snapshot(2, Vec::new(), vec![router(21, 443)]));
        let error = host.apply_snapshot(&next).unwrap_err();
        assert_eq!(error.code(), "firewall.unconfirmed", "{error}");
        assert_eq!(asked.load(Ordering::SeqCst), 1, "no time is left to ask");
        let after = || (kernel.ruleset(), in_ufw(), host.held().unwrap());
        assert_eq!(after(), before, "answers: {answers}");
        host.restore(|| panic!("the mode is known")).unwrap();
        assert_eq!(after(), before, "answers: {answers}, restarted");
    }
}

/// A killed `ufw` can be stuck in the kernel. The confirmed table comes back without it.
#[test]
fn a_ufw_that_does_not_end_never_holds_the_candidate() {
    /// Whether adding is stuck, and those that wait in it.
    static STUCK: Mutex<bool> = Mutex::new(false);
    static FREED: std::sync::Condvar = std::sync::Condvar::new();
    let dir = tempfile::tempdir().unwrap();
    let mut roles = settings(&dir);
    roles.prefix = "stuck".into();
    let kernel = TestKernel::confirmed_by(|_| Ok(()));
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = |prefix, allows, step, until, change| {
        let done = in_memory(prefix, allows, step, until, change);
        let held = STUCK.lock().unwrap();
        drop(
            FREED
                .wait_while(held, |stuck| *stuck && step == ClusterLanStep::Add)
                .unwrap(),
        );
        done
    };
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    host.apply_snapshot(&only(snapshot(1, Vec::new(), vec![router(20, 443)])))
        .unwrap();
    let state = || {
        let ufw = UFW.lock().unwrap()[&roles.prefix].clone();
        (kernel.ruleset(), ufw, host.held().unwrap())
    };
    let before = state();
    *STUCK.lock().unwrap() = true;
    let mut slow = kernel.host(&roles);
    slow.sync_ufw_cluster_lan = host.sync_ufw_cluster_lan;
    slow.limit = Duration::from_secs(1);
    let next = only(snapshot(2, Vec::new(), vec![router(21, 443)]));
    let error = slow.apply_snapshot(&next).unwrap_err();
    assert_eq!(error.code(), "firewall.unconfirmed", "{error}");
    assert_eq!(state(), before, "it is still stuck");
    *STUCK.lock().unwrap() = false;
    FREED.notify_all();
}

/// The whole time as it is on a node, with a `ufw` that is slow at every single command: whenever the change fails, `ufw`
/// has exactly the confirmed rules when it ends, and it ends in time.
#[test]
#[ignore = "waits in real time for a slow program"]
fn a_ufw_at_any_pace_has_the_confirmed_rules_back_in_time() {
    let paces = ["0.3", "1.5", "2", "2.5", "3", "3.3", "3.7", "4.5", "9"];
    let (ended, ends) = mpsc::channel();
    std::thread::scope(|scope| {
        for (when, pace) in ["before", "after"]
            .into_iter()
            .flat_map(|when| paces.map(|pace| (when, pace)))
        {
            let ended = ended.clone();
            scope.spawn(move || {
                let dir = tempfile::tempdir().unwrap();
                let mut roles = settings(&dir);
                roles.prefix = format!("pace-{when}-{}", pace.replace('.', "-"));
                let ufw = Program::new(&roles.prefix);
                let kernel = TestKernel::confirmed_by(|_| Ok(()));
                let mut host = kernel.host(&roles);
                host.sync_ufw_cluster_lan = Program::sync;
                host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
                let at = |last| vec![router(last, 80), router(last, 443)];
                host.apply_snapshot(&only(snapshot(1, Vec::new(), at(20))))
                    .unwrap();
                let (table, rules) = (kernel.ruleset(), ufw.rules());
                fs::write(ufw.path(when), pace).unwrap();
                let started = std::time::Instant::now();
                let next = only(snapshot(2, Vec::new(), at(21)));
                let applied = host.apply_snapshot(&next).is_ok();
                let took = started.elapsed();
                assert!(took < Duration::from_secs(29), "{when} {pace}: {took:?}");
                let now = ufw.rules();
                if applied {
                    assert!(took < super::LIMIT, "{when} {pace}: {took:?}");
                    assert!(!now.iter().any(|rule| rule.contains("192.168.6.20")));
                } else {
                    assert_eq!(kernel.ruleset(), table, "{when} {pace}");
                    assert_eq!(now, rules, "{when} {pace}");
                }
                ended.send((when, pace, applied, took)).unwrap();
            });
        }
    });
    drop(ended);
    let ends: Vec<_> = ends.iter().collect();
    println!("{ends:?}");
    for (when, pace, applied, _) in ends {
        let fits = pace.parse::<f64>().unwrap() <= 3.0;
        assert_eq!(applied, fits, "{when} {pace}");
    }
}

/// A change of Cluster LAN peers with a slow `ufw`.
struct Case {
    name: &'static str,
    /// The peers before and after.
    peers: (u8, u8),
    /// The seconds of `status` and `show`, of an `allow` and of a deletion.
    costs: [&'static str; 3],
    /// What `load` of the [`Program`] holds.
    load: Option<&'static str>,
    answers: bool,
    ends: Ends,
}

/// How a change ended when the order did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ends {
    /// It is applied.
    Applied,
    /// It is confirmed and saved. `ufw` has yet to delete what it takes away, and the node does not call it applied.
    Cleaning,
    /// All is as before.
    Reverted,
    /// The same, but `ufw` has yet to delete what the change added.
    RevertedLate,
}

impl Case {
    fn run(self) {
        let case = self;
        let (name, answers) = (case.name, case.answers);
        let dir = tempfile::tempdir().unwrap();
        let mut roles = settings(&dir);
        roles.prefix = format!("many-{name}");
        let ufw = Program::new(&roles.prefix);
        let answered = Arc::new(Mutex::new(None));
        let at = Arc::clone(&answered);
        let kernel = TestKernel::confirmed_until(move |applied, until| {
            if answers || applied.revision == 1 {
                *at.lock().unwrap() = Some(std::time::Instant::now());
                return Ok(());
            }
            std::thread::sleep(until.saturating_duration_since(std::time::Instant::now()));
            no_answer(applied)
        });
        let mut host = kernel.host(&roles);
        host.sync_ufw_cluster_lan = Program::sync;
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        let peers = |first: u8, count: u8| {
            let peer = |last| lan(last, ClusterLanProtocol::Udp, 51820);
            (first..first + count).map(peer).collect::<Vec<_>>()
        };
        let first = snapshot(1, Vec::new(), peers(101, case.peers.0));
        host.apply_snapshot(&only(first)).unwrap();
        let (table, rules) = (kernel.table.borrow().clone(), ufw.rules());
        assert_eq!(rules.len(), 1 + usize::from(case.peers.0));
        for (command, cost) in [
            ("status", case.costs[0]),
            ("show", case.costs[0]),
            ("allow", case.costs[1]),
            ("--force", case.costs[2]),
        ] {
            fs::write(ufw.path(&format!("cost-{command}")), cost).unwrap();
        }
        if let Some(load) = case.load {
            fs::write(ufw.path("load"), load).unwrap();
        }

        let started = std::time::Instant::now();
        let next = snapshot(2, Vec::new(), peers(201, case.peers.1));
        let answer = host.apply_snapshot(&only(next.clone()));
        let took = started.elapsed();
        println!("{name}: {took:?} {answer:?}");
        assert_eq!(
            answer.is_ok(),
            case.ends == Ends::Applied,
            "{name}: {answer:?}"
        );
        assert!(took < Duration::from_secs(30), "{name}: {took:?}");
        let look = || host.observe(|| Ok(PolicyMode::Coexist)).unwrap().unwrap();
        let (now, state) = (ufw.rules(), look());
        assert!(now.contains(Program::FOREIGN), "{name}");
        let is_kept = matches!(case.ends, Ends::Applied | Ends::Cleaning);
        let saved = if is_kept { 2 } else { 1 };
        assert_eq!(host.held().unwrap().revision, saved, "{name}");
        assert_eq!(*kernel.table.borrow() == table, !is_kept, "{name}");
        if is_kept {
            let window = answered.lock().unwrap().unwrap().duration_since(started);
            assert!(window < super::LIMIT, "{name}: {window:?}");
        }
        let applied = if case.ends == Ends::Applied { 2 } else { 1 };
        assert_eq!(state.applied.unwrap().revision, applied, "{name}");
        let (former, new) = (usize::from(case.peers.0), usize::from(case.peers.1));
        match case.ends {
            Ends::Applied => {
                assert!(took < super::LIMIT, "{name}: {took:?}");
                assert_eq!(now.len(), 1 + new, "{name}");
                assert!(rules.intersection(&now).eq([Program::FOREIGN]), "{name}");
            }
            Ends::Cleaning => {
                assert_eq!(now.difference(&rules).count(), new, "{name}");
                assert!(now.len() < 1 + former + new, "{name}: some are gone");
            }
            Ends::Reverted => assert_eq!(now, rules, "{name}"),
            Ends::RevertedLate => assert!(now.is_superset(&rules), "{name}: {now:?}"),
        }
        let is_done = matches!(case.ends, Ends::Applied | Ends::Reverted);
        assert_eq!(state.repairs_itself(), !is_done, "{name}: {state:?}");
        // The next repair finishes what is left, here once `ufw` is fast again.
        for cost in ["cost-status", "cost-show", "cost-allow", "cost---force"] {
            fs::remove_file(ufw.path(cost)).unwrap();
        }
        let _ = fs::remove_file(ufw.path("load"));
        host.repair(|| Some(PolicyMode::Coexist)).unwrap();
        assert_eq!(look().applied.unwrap().revision, saved, "{name}");
        assert_eq!(
            ufw.rules().len(),
            1 + if is_kept { new } else { former },
            "{name}"
        );
        assert!(!look().repairs_itself(), "{name}");
    }
}

/// Many Cluster LAN peers change on a busy host, with the real limits. Once the Hub answered, all
/// of it is kept. Without that, the confirmed table and every confirmed rule are there within 30 seconds.
#[test]
#[ignore = "waits in real time for a slow program"]
fn many_peers_on_a_slow_ufw_are_all_replaced_or_none_is() {
    let cases = [
        Case {
            name: "ten-leave",
            peers: (10, 0),
            costs: ["0.5", "0.5", "0.5"],
            load: None,
            answers: true,
            ends: Ends::Applied,
        },
        Case {
            name: "ten-replaced",
            peers: (10, 10),
            costs: ["0.5", "0.5", "0.5"],
            load: None,
            answers: true,
            ends: Ends::Applied,
        },
        Case {
            name: "sixteen-leave",
            peers: (16, 0),
            costs: ["0.9", "0.9", "0.26"],
            load: None,
            answers: true,
            ends: Ends::Applied,
        },
        // It has to stop while it adds.
        Case {
            name: "sixteen-replaced",
            peers: (16, 16),
            costs: ["0.9", "0.9", "0.26"],
            load: None,
            answers: true,
            ends: Ends::Reverted,
        },
        Case {
            name: "sixteen-become-eight",
            peers: (16, 8),
            costs: ["0.9", "0.9", "0.26"],
            load: None,
            answers: true,
            ends: Ends::Applied,
        },
        // The Hub never answers, and what was added takes longer to delete than its last 8 seconds.
        Case {
            name: "no-answer",
            peers: (10, 10),
            costs: ["0.5", "0.5", "0.9"],
            load: None,
            answers: false,
            ends: Ends::Reverted,
        },
        // Nothing before the first deletion tells how slow the way back is.
        Case {
            name: "slow-deletions",
            peers: (16, 16),
            costs: ["0.1", "0.26", "0.9"],
            load: None,
            answers: false,
            ends: Ends::Reverted,
        },
        Case {
            name: "slow-allows",
            peers: (16, 0),
            costs: ["0.1", "2", "0.1"],
            load: None,
            answers: true,
            ends: Ends::Applied,
        },
        // The Hub confirmed it, and deleting takes longer than the order has.
        Case {
            name: "slow-cleaning",
            peers: (16, 2),
            costs: ["0.5", "0.5", "2.5"],
            load: None,
            answers: true,
            ends: Ends::Cleaning,
        },
    ];
    std::thread::scope(|scope| {
        for case in cases {
            scope.spawn(move || case.run());
        }
    });
}

/// The host gets busier in the middle of a change, or only when it is taken back.
#[test]
#[ignore = "waits in real time for a slow program"]
fn a_ufw_that_slows_down_halfway_has_the_confirmed_rules_back_in_time() {
    let none = ["0", "0", "0"];
    let cases = [
        Case {
            name: "busier-while-deleting",
            peers: (16, 0),
            costs: none,
            load: Some("5 0.5 1.2"),
            answers: true,
            ends: Ends::Applied,
        },
        Case {
            name: "busier-while-adding",
            peers: (16, 16),
            costs: none,
            load: Some("7 0.3 0.9"),
            answers: false,
            ends: Ends::Reverted,
        },
        // Nothing foretells this one. The confirmed rules were never gone, and the table does not wait.
        Case {
            name: "busier-going-back",
            peers: (16, 16),
            costs: none,
            load: Some("20 0.3 1.2"),
            answers: false,
            ends: Ends::RevertedLate,
        },
    ];
    std::thread::scope(|scope| {
        for case in cases {
            scope.spawn(move || case.run());
        }
    });
}

/// A Cluster Router gets another LAN address, the Hub confirms it, and `ufw` does not delete an allow of the former one.
#[test]
fn a_router_whose_former_address_stays_in_ufw_is_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let mut roles = settings(&dir);
    roles.prefix = "router".into();
    let ufw = Program::new(&roles.prefix);
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    let kernel = TestKernel::confirmed_by(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = Program::sync;
    fs::create_dir_all(roles.role_marks()).unwrap();
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    let at = |last| vec![router(last, 80), router(last, 443)];
    let first = snapshot(1, Vec::new(), at(20));
    host.apply_snapshot(&only(first.clone())).unwrap();
    let admits = |last: u8| {
        let from = format!("from 192.168.6.{last} ");
        ufw.rules()
            .iter()
            .filter(|rule| rule.contains(&from))
            .count()
    };
    let look = || host.observe(|| Ok(PolicyMode::Coexist)).unwrap().unwrap();
    assert_eq!((admits(20), admits(21)), (2, 0));

    fs::write(ufw.path("refuse"), "192.168.6.20:tcp:443").unwrap();
    let next = snapshot(2, Vec::new(), at(21));
    // The Hub sends it again, and the agent restarts. As long as the former address is admitted it is not applied.
    let not_applied = || {
        let state = look();
        assert_eq!(state.applied, Some(first.applied()));
        assert_eq!(host.list().unwrap().applied, Some(first.applied()));
        assert!(state.needs_reconcile() && state.repairs_itself());
        assert_eq!((admits(20), admits(21)), (1, 2));
        assert!(ufw.rules().contains(Program::FOREIGN));
    };
    for _ in 0..2 {
        let error = host.apply_snapshot(&only(next.clone())).unwrap_err();
        assert_eq!(error.code(), "firewall.apply_failed", "{error}");
        assert_eq!(asked.load(Ordering::SeqCst), 2, "the Hub confirmed it once");
        not_applied();
    }
    let table = kernel.ruleset();
    kernel.reboot();
    host.restore(|| panic!("the mode is known")).unwrap_err();
    assert_eq!(kernel.ruleset(), table, "the table does not wait for `ufw`");
    not_applied();
    // An order about a role is not held up, and does not hide it.
    ordering(&host, || {
        mark(&roles, "ingress");
        Ok(())
    })
    .unwrap();
    not_applied();
    // Another change that the Hub does not confirm leaves it as it is, and one that it does takes it along.
    let refused = HostFirewall {
        confirm: &|applied, _| no_answer(applied),
        ..kernel.host(&roles)
    };
    let refused = HostFirewall {
        sync_ufw_cluster_lan: Program::sync,
        ..refused
    };
    let third = snapshot(3, Vec::new(), at(22));
    let error = refused.apply_snapshot(&only(third)).unwrap_err();
    assert_eq!(error.code(), "firewall.unconfirmed", "{error}");
    not_applied();

    fs::remove_file(ufw.path("refuse")).unwrap();
    host.repair(|| Some(PolicyMode::Coexist)).unwrap();
    for restarted in [false, true] {
        if restarted {
            kernel.reboot();
            host.restore(|| panic!("the mode is known")).unwrap();
        }
        let state = look();
        assert_eq!(state.applied, Some(next.applied()));
        assert!(!state.needs_reconcile() && !state.repairs_itself());
        assert_eq!((admits(20), admits(21)), (0, 2));
        assert!(ufw.rules().contains(Program::FOREIGN));
        let again = host.apply_snapshot(&only(next.clone())).unwrap();
        assert_eq!(again["revision"], 2);
    }
    let back = snapshot(4, Vec::new(), at(20));
    host.apply_snapshot(&only(back.clone())).unwrap();
    assert_eq!(look().applied, Some(back.applied()));
    assert_eq!((admits(20), admits(21)), (2, 0));
}

/// A role order brings a snapshot along. What `ufw` still has to delete neither fails it nor hides behind it.
#[test]
fn a_role_order_succeeds_while_ufw_still_deletes_and_the_snapshot_is_not_applied() {
    let dir = tempfile::tempdir().unwrap();
    let mut roles = settings(&dir);
    roles.prefix = "role-cleaning".into();
    let ufw = Program::new(&roles.prefix);
    let kernel = TestKernel::confirmed_by(|_| Ok(()));
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = Program::sync;
    fs::create_dir_all(roles.role_marks()).unwrap();
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    let first = snapshot(1, Vec::new(), vec![router(20, 443)]);
    host.apply_snapshot(&only(first.clone())).unwrap();
    fs::write(ufw.path("refuse"), "-cluster-lan:").unwrap();
    let next = snapshot(2, Vec::new(), vec![router(21, 443)]);
    let sent = Sent::Snapshot(Box::new(next.clone()));
    ordering(&host, || {
        mark(&roles, "ingress");
        host.configure(&sent, None, Part::Role("ingress"))
            .map_err(store_failure)
    })
    .unwrap();
    let look = || host.observe(|| Ok(PolicyMode::Coexist)).unwrap().unwrap();
    assert_eq!(look().applied, Some(first.applied()));
    assert_eq!(look().unconfirmed, Some(Unconfirmed::Waiting));
    fs::remove_file(ufw.path("refuse")).unwrap();
    host.repair(|| Some(PolicyMode::Coexist)).unwrap();
    assert_eq!(look().applied, Some(next.applied()));
    assert_eq!(look().unconfirmed, None);
    assert_eq!(ufw.rules().len(), 2);
}

/// Only what an order changed counts as tried with it.
#[test]
fn an_unrelated_failed_order_leaves_a_changed_ssh_port_its_own_try() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    fs::create_dir_all(&host.etc_ssh).unwrap();
    fs::write(host.etc_ssh.join("sshd_config"), "Port 2222\n").unwrap();
    ordering(&host, || Err::<(), _>("a step failed".into())).unwrap_err();
    assert_eq!(standing(&host), Some(Unconfirmed::Untried));
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert_eq!(standing(&host), None);
    let text = orbit_firewall::format::ruleset(&kernel.ruleset());
    assert!(text.contains("tcp dport 2222 counter accept"), "{text}");
}

/// The files for an earlier agent are written before the policy. A crash between them is no such agent's edit.
#[test]
fn a_save_that_was_cut_off_keeps_the_confirmed_policy() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let host = enforced(&kernel, &roles);
    let (before, held) = (kernel.ruleset(), host.held().unwrap());
    // A role that no Hub confirmed, and a disk that fails before the last file.
    mark(&roles, "ingress");
    let peers = vec![lan(40, ClusterLanProtocol::Udp, 51820)];
    let next = Stored {
        cluster_lan: peers,
        ..held.clone()
    };
    let rules = host.stored_path();
    let saved = fs::read(&rules).unwrap();
    fs::remove_file(&rules).unwrap();
    fs::create_dir(&rules).unwrap();
    host.keep(&next).unwrap_err();
    fs::remove_dir(&rules).unwrap();
    fs::write(&rules, saved).unwrap();

    kernel.reboot();
    host.restore(|| panic!("the mode is known")).unwrap();
    assert_eq!(
        (kernel.ruleset(), host.held().unwrap()),
        (before, held.clone())
    );
    // The other files follow it again, and an earlier agent's edit counts as before.
    assert_eq!(host.load().unwrap(), held);
    fs::write(
        dir.path().join("cluster-lan-allows.json"),
        json!(next.cluster_lan).to_string(),
    )
    .unwrap();
    assert_eq!(host.load().unwrap().revision, 0);
}

/// The whole window with a real `ufw` program: it hangs once after it took the new rule, and then it is so slow that it
/// finishes nothing, neither in the window nor afterwards.
#[test]
#[ignore = "waits in real time for a program that hangs"]
fn a_hanging_ufw_keeps_no_candidate_past_its_time_and_gives_its_rules_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut roles = settings(&dir);
    roles.prefix = "hanging".into();
    let ufw = Program::new(&roles.prefix);
    let (path, rules) = (|name: &str| ufw.path(name), || ufw.rules());

    let kernel = TestKernel::confirmed_by(|_| Ok(()));
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = Program::sync;
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    let peers = |last| vec![lan(last, ClusterLanProtocol::Udp, 51820)];
    host.apply_snapshot(&only(snapshot(1, Vec::new(), peers(40))))
        .unwrap();
    let (table, before) = (kernel.ruleset(), rules());
    let holds = |address: &str| rules().iter().any(|rule| rule.contains(address));
    assert!(before.contains(Program::FOREIGN) && holds("192.168.6.40"));

    fs::write(path("hang"), "").unwrap();
    host.limit = Duration::from_secs(2);
    let started = std::time::Instant::now();
    let error = host
        .apply_snapshot(&only(snapshot(2, Vec::new(), peers(41))))
        .unwrap_err();
    let took = started.elapsed();
    assert_eq!(error.code(), "firewall.unconfirmed", "{error}");
    assert!(!path("hang").exists(), "it did hang");
    assert!(took >= host.limit, "{took:?}");
    assert!(took < host.limit + Duration::from_secs(2), "{took:?}");
    assert_eq!(kernel.ruleset(), table);
    assert_eq!(rules(), before);
    assert_eq!(kernel.applied(&roles).unwrap().revision, 1);

    // The confirmed rule was never gone, so going back needs nothing of `ufw`.
    fs::write(path("slow"), "").unwrap();
    let started = std::time::Instant::now();
    let error = host
        .apply_snapshot(&only(snapshot(2, Vec::new(), peers(41))))
        .unwrap_err();
    assert_eq!(error.code(), "firewall.unconfirmed", "{error}");
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(kernel.ruleset(), table);
    assert_eq!(rules(), before);
    assert_eq!(kernel.applied(&roles).unwrap().revision, 1);
    fs::remove_file(path("slow")).unwrap();
    host.repair(|| Some(PolicyMode::Coexist)).unwrap();

    // The same change goes through once nothing hangs, and leaves the rule that is not Orbit's.
    host.limit = super::LIMIT;
    host.apply_snapshot(&only(snapshot(2, Vec::new(), peers(41))))
        .unwrap();
    assert!(rules().contains(Program::FOREIGN) && holds("192.168.6.41"));
    assert!(!holds("192.168.6.40"));
}
