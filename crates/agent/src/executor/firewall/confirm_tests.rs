use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use orbit_firewall::nft::Ruleset;
use orbit_firewall::ufw_shim::{ClusterLanStep, ClusterLanSync};
use orbit_proto::firewall::ClusterLanProtocol;

use super::super::grants::{End, Tuple};
use super::super::tests::{TestKernel, lan, only, rule, settings, snapshot, test_ports};
use super::super::*;
use super::{Broker, Hub};
use crate::test_nats::Nats;

fn no_answer(_: Applied) -> Result<(), String> {
    Err("no answer".into())
}

/// A default-drop node that holds revision 1 with one deny, and the `kernel` it runs on.
pub(in super::super) fn enforced<'a>(
    kernel: &'a TestKernel,
    roles: &'a roles::Settings,
) -> HostFirewall<'a, &'a TestKernel> {
    fs::create_dir_all(roles.role_marks()).unwrap();
    let host = kernel.host(roles);
    host.restore(|| Ok(PolicyMode::Enforce)).unwrap();
    let first = snapshot(1, vec![deny(1, "5432")], Vec::new());
    let (mode, held) = host.configured().unwrap();
    host.hold(&transaction::render(
        held.with(&first, host.zones).unwrap(),
        host.facts(mode),
        None,
    ))
    .unwrap();
    host
}

pub(in super::super) fn deny(id: u64, port: &str) -> FirewallRule {
    rule(id, orbit_proto::firewall::Verdict::Deny, port)
}

fn mark(roles: &roles::Settings, role: &str) -> PathBuf {
    let mark = Path::new(&roles.role_marks()).join(role);
    fs::write(&mark, "installed").unwrap();
    mark
}

/// The SSH ports that the node tells the Hub, in its state report and in its answer alike.
fn ssh_ports(host: &HostFirewall<'_, &TestKernel>) -> Vec<u16> {
    let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
    assert_eq!(host.list().unwrap().ssh_ports, state.ssh_ports);
    state.ssh_ports.unwrap().into_iter().collect()
}

/// Where the node says it stands, in its state report and in its answer alike.
fn standing(host: &HostFirewall<'_, &TestKernel>) -> Option<Unconfirmed> {
    let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
    assert_eq!(host.list().unwrap().unconfirmed, state.unconfirmed);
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
        assert_eq!(ssh_ports(&host), [22], "the table's, not what `sshd` says");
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
) -> Result<ClusterLanSync, String> {
    let mut ufw = UFW.lock().unwrap();
    let held = ufw.entry(prefix.to_owned()).or_default();
    let before = held.clone();
    let mut sync = ClusterLanSync::default();
    if step == ClusterLanStep::Delete {
        held.retain(|rule| !allows.contains(rule));
    } else {
        let is_asked = |rule: &&ClusterLanAllow| !allows.contains(rule);
        sync.stale = before.iter().filter(is_asked).copied().collect();
        held.extend(allows.iter().filter(|rule| !before.contains(rule)));
    }
    sync.changed = *held != before;
    Ok(sync)
}

/// A program in place of `ufw`, which keeps its rules in a file and writes down every call in `calls`. A file `slow` makes
/// it hang at once, `hang` once after it took a rule, and `refuse` and `refuse-allow` fail the deletion and the adding of
/// each rule with that text. `cost-<command>` holds the seconds that command takes.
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
echo "$*" >> calls
[ ! -e slow ] || exec sleep 60
[ ! -e "cost-$1" ] || sleep "$(cat "cost-$1")"
case "$1" in
status) echo "Status: active" ;;
show) cat rules ;;
allow) rule=$(echo "ufw $*" | sed "s/comment \(.*\)/comment '\1'/")
    [ ! -e refuse-allow ] || ! echo "$rule" | grep -q -e "$(cat refuse-allow)" || exit 1
    grep -qxF -e "$rule" rules || echo "$rule" >> rules
    [ ! -e hang ] || { rm hang; exec sleep 60; } ;;
--force) comment=$(echo "$*" | sed 's/.*comment //')
    [ ! -e refuse ] || ! echo "$comment" | grep -q -e "$(cat refuse)" || exit 1
    grep -v "$comment" rules > next; mv next rules ;;
esac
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
    ) -> Result<ClusterLanSync, String> {
        let ufw = PROGRAMS.lock().unwrap()[prefix].clone();
        orbit_firewall::ufw_shim::sync_cluster_lan_with(&ufw, prefix, allows, step, until)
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
        // Until the Hub answers, nothing changes there.
        let held = former.clone();
        let answers = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&answers);
        let prefix = roles.prefix.clone();
        let kernel = TestKernel::confirmed_by(move |applied| {
            if count.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(());
            }
            assert_eq!(UFW.lock().unwrap()[&prefix], held);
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
        assert_eq!(ssh_ports(&host), [22, 2222]);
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

/// The answer needs nothing of `ufw`, so the Hub gets the whole time and no `ufw` can hold up the way back.
#[test]
fn ufw_is_not_touched_before_the_hub_answered() {
    for (answers, late) in [(true, false), (true, true), (false, false)] {
        let dir = tempfile::tempdir().unwrap();
        let mut roles = settings(&dir);
        roles.prefix = "untouched".into();
        let ufw = Program::new(&roles.prefix);
        let calls = ufw.path("calls");
        let read = move || fs::read_to_string(&calls).unwrap();
        let seen = Arc::new(Mutex::new(String::new()));
        let (before, during) = (Arc::clone(&seen), read.clone());
        let kernel = TestKernel::confirmed_until(move |applied, until| {
            if applied.revision == 1 {
                return Ok(());
            }
            assert_eq!(during(), *before.lock().unwrap());
            let left = until.duration_since(std::time::Instant::now());
            if late {
                std::thread::sleep(left);
            } else {
                assert!(left > super::LIMIT - Duration::from_secs(5), "{left:?}");
            }
            if answers { Ok(()) } else { no_answer(applied) }
        });
        let mut host = kernel.host(&roles);
        host.sync_ufw_cluster_lan = Program::sync;
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        host.apply_snapshot(&only(snapshot(1, Vec::new(), vec![router(20, 443)])))
            .unwrap();
        let held = (kernel.ruleset(), ufw.rules(), host.held().unwrap());
        *seen.lock().unwrap() = read();
        if late {
            host.limit = Duration::from_millis(50);
        }
        let next = only(snapshot(2, Vec::new(), vec![router(21, 443)]));
        let answer = host.apply_snapshot(&next);
        if answers && !late {
            answer.unwrap();
            assert_eq!(kernel.applied(&roles).unwrap().revision, 2);
            assert_ne!(ufw.rules(), held.1);
            continue;
        }
        assert_eq!(answer.unwrap_err().code(), "firewall.unconfirmed");
        assert_eq!(read(), *seen.lock().unwrap(), "going back takes no `ufw`");
        assert_eq!((kernel.ruleset(), ufw.rules(), host.held().unwrap()), held);
        let state = host.observe(|| Ok(PolicyMode::Coexist)).unwrap().unwrap();
        assert!(!state.repairs_itself(), "{state:?}");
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
        let peer = Tuple {
            source: [192, 168, 6, 11].into(),
            destination: [192, 168, 6, 10].into(),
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
                    kernel.grant(roles, "bulk:1", &[peer], End::Unsettled)
                }
            });
            started.recv().unwrap();
            assert!(kernel.grants().is_empty());
            assert!(!host.grants_path().exists());
            answer.send(()).unwrap();
            assert_eq!(change.join().unwrap().is_ok(), confirms);
            grant.join().unwrap().unwrap();
        });
        let table = kernel.ruleset();
        assert_eq!(kernel.grants(), [(peer, None)]);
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

pub(in crate::executor) fn credentials(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("nats.nkey");
    let seed = nkeys::KeyPair::new_user().seed().unwrap();
    fs::write(&path, format!("{seed}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    path
}

fn hub(dir: &tempfile::TempDir, url: String) -> Hub {
    Hub::over(Broker {
        active: crate::executor::hub_switch::Broker::new(&url),
        credentials: credentials(dir),
        node: "n1".into(),
        prefix: "orbit".into(),
    })
}

/// Over the message bus: each question goes over a connection that was not there before, and the agent's own one proves nothing.
/// The answer counts only for this very question.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_firewall_is_confirmed_over_a_new_bus_connection_alone() {
    use crate::test_bus::{Line, NODE};
    use orbit_proto::ask::FIREWALL_CONFIRM;
    use orbit_proto::firewall::confirm::Request;

    let mut line = Line::start().await;
    // What the Hub does with a question: the snapshot it gave out, and whether it answers for another node.
    let applied = snapshot(1, Vec::new(), Vec::new()).applied();
    let other = snapshot(2, vec![deny(2, "25")], Vec::new()).applied();
    let forges = Arc::new(AtomicBool::new(false));
    let forged = Arc::clone(&forges);
    let answer = move |request: &[u8]| {
        let request: Request = serde_json::from_slice(request).unwrap();
        if request.applied != applied {
            return Err(orbit_bus_proto::Refusal::new(
                "hub.request_denied",
                "never given out",
            ));
        }
        let node = if forged.load(Ordering::SeqCst) {
            "n2"
        } else {
            NODE
        };
        Ok(serde_json::to_vec(&request.confirm(node)).unwrap())
    };
    line.answer(FIREWALL_CONFIRM, answer).await;

    let (opens, reached) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(true)),
    );
    let (dial, opened, open) = (line.dial(), Arc::clone(&opens), Arc::clone(&reached));
    let hub = Hub {
        node: NODE.into(),
        dial: Arc::new(move || {
            opened.fetch_add(1, Ordering::SeqCst);
            // A table that lets no new connection through. What is open stays open.
            if !open.load(Ordering::SeqCst) {
                return Box::pin(std::future::ready(Err("no way through".into())));
            }
            dial()
        }),
        broker: None,
    };
    let ask = |applied, limit| tokio::task::block_in_place(|| hub.ask(applied, limit));
    let (long, short) = (Duration::from_secs(10), Duration::from_secs(1));
    ask(applied, long).unwrap();
    ask(applied, long).unwrap();
    assert_eq!(opens.load(Ordering::SeqCst), 2, "one for each question");

    let refused = ask(other, short).unwrap_err();
    assert!(refused.contains("hub.request_denied"), "{refused}");
    forges.store(true, Ordering::SeqCst);
    let refused = ask(applied, short).unwrap_err();
    assert!(refused.contains("confirms another firewall"), "{refused}");
    forges.store(false, Ordering::SeqCst);

    reached.store(false, Ordering::SeqCst);
    let refused = ask(applied, short).unwrap_err();
    assert!(refused.contains("no way through"), "{refused}");
    // The agent's own connection is answered all the while.
    let request = Request::fresh(applied);
    let payload = serde_json::to_vec(&request).unwrap();
    let answer = line.uplink().ask(FIREWALL_CONFIRM, payload, long).await;
    assert!(request.confirmed_by(NODE, &answer.unwrap()));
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
pub(in crate::executor) async fn answers(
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
    let open = crate::nats_options(
        &hub.broker.as_ref().unwrap().credentials,
        "n1",
        "orbit-agent n1",
    )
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
    let kernel = TestKernel::confirmed_by(|_| Ok(()));
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = |_, allows, step, _| {
        let mut held = HELD.lock().unwrap();
        if step == ClusterLanStep::Delete {
            held.clear();
        } else if !allows.is_empty() {
            *held = allows.to_vec();
            return Err("ufw refused".into());
        } else if !held.is_empty() && STUCK.load(Ordering::SeqCst) {
            return Err("ufw is stuck".into());
        }
        Ok(ClusterLanSync {
            stale: held.clone(),
            ..Default::default()
        })
    };
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    let peers = vec![lan(40, ClusterLanProtocol::Udp, 51820)];
    let error = host
        .apply_snapshot(&only(snapshot(1, Vec::new(), peers)))
        .unwrap_err();
    assert_eq!(error.code(), "firewall.apply_failed");
    assert!(error.to_string().contains("restore: ufw is stuck"));
    assert!(
        kernel.table.borrow().is_none(),
        "the kernel's table is back"
    );
    let look = || host.observe(|| Ok(PolicyMode::Coexist)).unwrap().unwrap();
    assert!(look().repairs_itself());
    host.repair(|| Some(PolicyMode::Coexist)).unwrap_err();
    // Not a rule that is to be deleted: nothing says what `ufw` holds, so the agent does not start either.
    host.restore(|| panic!("the mode is known")).unwrap_err();
    STUCK.store(false, Ordering::SeqCst);
    host.repair(|| Some(PolicyMode::Coexist)).unwrap();
    assert!(HELD.lock().unwrap().is_empty());
    assert!(!look().repairs_itself());
}

/// The Hub confirmed a change, and `ufw` refuses one of its rules after it took another.
#[test]
fn a_ufw_that_takes_not_all_new_rules_brings_the_confirmed_policy_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut roles = settings(&dir);
    roles.prefix = "refuses".into();
    let ufw = Program::new(&roles.prefix);
    let kernel = TestKernel::confirmed_by(|_| Ok(()));
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = Program::sync;
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    let at = |last| vec![router(last, 80), router(last, 443)];
    host.apply_snapshot(&only(snapshot(1, Vec::new(), at(20))))
        .unwrap();
    let state = || (kernel.ruleset(), ufw.rules(), host.held().unwrap());
    let before = state();
    fs::write(ufw.path("refuse-allow"), "192.168.6.21:tcp:443").unwrap();
    let next = only(snapshot(2, Vec::new(), at(21)));
    let error = host.apply_snapshot(&next).unwrap_err();
    assert_eq!(error.code(), "firewall.apply_failed", "{error}");
    let calls = fs::read_to_string(ufw.path("calls")).unwrap();
    assert!(
        calls.contains("from 192.168.6.21 to any port 80"),
        "{calls}"
    );
    assert_eq!(state(), before);
    let look = || host.observe(|| Ok(PolicyMode::Coexist)).unwrap().unwrap();
    assert!(!look().repairs_itself());

    // The rule it did take is not deleted either: nothing else waits for that, and the node says so.
    fs::write(ufw.path("refuse"), "192.168.6.21:tcp:80").unwrap();
    host.apply_snapshot(&next).unwrap_err();
    assert_eq!(
        (kernel.ruleset(), host.held().unwrap()),
        (before.0.clone(), before.2.clone())
    );
    assert!(ufw.rules().is_superset(&before.1) && look().repairs_itself());
    kernel.reboot();
    host.restore(|| panic!("the mode is known")).unwrap();
    fs::remove_file(ufw.path("refuse")).unwrap();
    host.repair(|| Some(PolicyMode::Coexist)).unwrap();
    assert_eq!(state(), before);
    assert!(!look().repairs_itself());
}

/// A killed `ufw` can be stuck in the kernel. The confirmed table comes back without it.
#[test]
fn a_ufw_that_does_not_end_never_holds_the_candidate() {
    /// Whether adding the new rule is stuck, and those that wait in it.
    static STUCK: Mutex<bool> = Mutex::new(false);
    static FREED: std::sync::Condvar = std::sync::Condvar::new();
    let dir = tempfile::tempdir().unwrap();
    let mut roles = settings(&dir);
    roles.prefix = "stuck".into();
    let kernel = TestKernel::confirmed_by(|_| Ok(()));
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = |prefix, allows, step, until| {
        let is_new = step == ClusterLanStep::Add && allows == [router(21, 443)];
        let done = in_memory(prefix, allows, step, until);
        let held = STUCK.lock().unwrap();
        drop(FREED.wait_while(held, |stuck| *stuck && is_new).unwrap());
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
    (slow.limit, slow.settle) = (Duration::from_secs(1), Duration::from_secs(1));
    let next = only(snapshot(2, Vec::new(), vec![router(21, 443)]));
    let error = slow.apply_snapshot(&next).unwrap_err();
    assert_eq!(error.code(), "firewall.apply_failed", "{error}");
    assert_eq!(state(), before, "it is still stuck");
    *STUCK.lock().unwrap() = false;
    FREED.notify_all();
}

/// A change of Cluster LAN peers with a slow `ufw`.
struct Case {
    name: &'static str,
    /// The peers before and after.
    peers: (u8, u8),
    /// The seconds of `status` and `show`, of an `allow` and of a deletion.
    costs: [&'static str; 3],
    answers: bool,
    ends: Ends,
}

/// How a change ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ends {
    /// It is applied.
    Applied,
    /// It is confirmed and saved. `ufw` has yet to delete what it takes away, and the node does not call it applied.
    Cleaning,
    /// All is as before.
    Reverted,
}

impl Case {
    fn run(self) {
        let Self { name, answers, .. } = self;
        let dir = tempfile::tempdir().unwrap();
        let mut roles = settings(&dir);
        roles.prefix = format!("many-{name}");
        let ufw = Program::new(&roles.prefix);
        let kernel = TestKernel::confirmed_until(move |applied, until| {
            if answers || applied.revision == 1 {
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
        let first = snapshot(1, Vec::new(), peers(101, self.peers.0));
        host.apply_snapshot(&only(first)).unwrap();
        let (table, rules) = (kernel.table.borrow().clone(), ufw.rules());
        for (command, cost) in [
            ("status", self.costs[0]),
            ("show", self.costs[0]),
            ("allow", self.costs[1]),
            ("--force", self.costs[2]),
        ] {
            fs::write(ufw.path(&format!("cost-{command}")), cost).unwrap();
        }

        let started = std::time::Instant::now();
        let next = only(snapshot(2, Vec::new(), peers(201, self.peers.1)));
        let ended = AtomicBool::new(false);
        // How long another table than the confirmed one was loaded, and whether a confirmed rule was missing before that
        // was over.
        let (answer, loaded, missing) = std::thread::scope(|scope| {
            let watch = scope.spawn(|| {
                let (mut loaded, mut missing) = (Duration::ZERO, false);
                while !ended.load(Ordering::SeqCst) {
                    if *kernel.table.borrow() != table {
                        loaded = started.elapsed();
                        missing |= !ufw.rules().is_superset(&rules);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                (loaded, missing)
            });
            let answer = host.apply_snapshot(&next);
            ended.store(true, Ordering::SeqCst);
            let (loaded, missing) = watch.join().unwrap();
            (answer, loaded, missing)
        });
        let took = started.elapsed();
        println!("{name}: {took:?}, table {loaded:?}: {answer:?}");
        assert_eq!(
            answer.is_ok(),
            self.ends == Ends::Applied,
            "{name}: {answer:?}"
        );
        let look = || host.observe(|| Ok(PolicyMode::Coexist)).unwrap().unwrap();
        let (now, state) = (ufw.rules(), look());
        assert!(now.contains(Program::FOREIGN), "{name}");
        let is_kept = self.ends != Ends::Reverted;
        let saved = if is_kept { 2 } else { 1 };
        assert_eq!(host.held().unwrap().revision, saved, "{name}");
        assert_eq!(*kernel.table.borrow() == table, !is_kept, "{name}");
        let applied = if self.ends == Ends::Applied { 2 } else { 1 };
        assert_eq!(state.applied.unwrap().revision, applied, "{name}");
        let (former, new) = (usize::from(self.peers.0), usize::from(self.peers.1));
        match self.ends {
            Ends::Applied => {
                assert!(took < super::LIMIT, "{name}: {took:?}");
                assert_eq!(now.len(), 1 + new, "{name}");
                assert!(rules.intersection(&now).eq([Program::FOREIGN]), "{name}");
            }
            Ends::Cleaning => {
                assert_eq!(now.difference(&rules).count(), new, "{name}");
                assert!(now.len() < 1 + former + new, "{name}: some are gone");
            }
            Ends::Reverted => {
                assert!(loaded < Duration::from_secs(30), "{name}: {loaded:?}");
                assert!(!missing, "{name}: a confirmed rule was gone");
                assert_eq!(now, rules, "{name}");
            }
        }
        let is_done = self.ends != Ends::Cleaning;
        assert_eq!(state.repairs_itself(), !is_done, "{name}: {state:?}");
        // The next repair finishes what is left, here once `ufw` is fast again.
        for cost in ["cost-status", "cost-show", "cost-allow", "cost---force"] {
            fs::remove_file(ufw.path(cost)).unwrap();
        }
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

/// A change has to end in time, and a repair or a start has not: there each deletion gets all that `ufw` may take for one.
#[test]
fn only_a_change_limits_how_long_ufw_deletes() {
    static LIMITED: Mutex<Vec<bool>> = Mutex::new(Vec::new());
    let dir = tempfile::tempdir().unwrap();
    let mut roles = settings(&dir);
    roles.prefix = "limited".into();
    let kernel = TestKernel::confirmed_by(|_| Ok(()));
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = |prefix, allows, step, until| {
        if step == ClusterLanStep::Delete {
            LIMITED.lock().unwrap().push(until.is_some());
            return Err("ufw is slow".into());
        }
        in_memory(prefix, allows, step, until)
    };
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    host.apply_snapshot(&only(snapshot(1, Vec::new(), vec![router(20, 443)])))
        .unwrap();
    host.apply_snapshot(&only(snapshot(2, Vec::new(), Vec::new())))
        .unwrap_err();
    host.repair(|| Some(PolicyMode::Coexist)).unwrap();
    assert_eq!(start(&host, &roles), "the connection");
    assert_eq!(*LIMITED.lock().unwrap(), [true, false, false]);
}

/// `ufw` needs nine seconds for each deletion, before it does anything, and never gets faster. The order cannot wait for
/// all of them, and neither can the way back when `ufw` does not take the new rules. The repair can.
#[test]
#[ignore = "waits in real time for a slow program"]
fn a_repair_deletes_all_that_is_left_however_slow_ufw_is() {
    let peers = |first: u8, count: u8| {
        let peer = |last| lan(last, ClusterLanProtocol::Udp, 51820);
        (first..first + count).map(peer).collect::<Vec<_>>()
    };
    let run = |taken: bool| {
        let dir = tempfile::tempdir().unwrap();
        let mut roles = settings(&dir);
        roles.prefix = format!("nine-seconds-{taken}");
        let ufw = Program::new(&roles.prefix);
        let kernel = TestKernel::confirmed_by(|_| Ok(()));
        let mut host = kernel.host(&roles);
        host.sync_ufw_cluster_lan = Program::sync;
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        // Four peers leave, or two come of which `ufw` refuses the second.
        let (before, after) = if taken { (4, 0) } else { (1, 2) };
        let first = snapshot(1, Vec::new(), peers(101, before));
        host.apply_snapshot(&only(first.clone())).unwrap();
        let rules = ufw.rules();
        fs::write(ufw.path("cost---force"), "9").unwrap();
        if !taken {
            fs::write(ufw.path("refuse-allow"), "192.168.6.202").unwrap();
        }
        let next = snapshot(2, Vec::new(), peers(201, after));
        let started = std::time::Instant::now();
        let error = host.apply_snapshot(&only(next.clone())).unwrap_err();
        assert_eq!(error.code(), "firewall.apply_failed", "{error}");
        assert!(started.elapsed() < Duration::from_secs(30));
        let look = || host.observe(|| Ok(PolicyMode::Coexist)).unwrap().unwrap();
        let state = look();
        assert_eq!(state.applied, Some(first.applied()));
        assert!(state.repairs_itself() && state.needs_reconcile());
        assert!(ufw.rules().len() > if taken { 1 } else { rules.len() });

        std::thread::scope(|scope| {
            let repair =
                scope.spawn(|| host_of(&kernel, &roles).repair(|| Some(PolicyMode::Coexist)));
            // It is applied only once the last of them is gone.
            while !repair.is_finished() {
                let applied = look().applied;
                if taken && applied == Some(next.applied()) {
                    assert_eq!(ufw.rules().len(), 1);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            repair.join().unwrap().unwrap();
        });
        let state = look();
        assert!(
            !state.repairs_itself() && !state.needs_reconcile(),
            "{state:?}"
        );
        if taken {
            assert_eq!(state.applied, Some(next.applied()));
            assert!(ufw.rules().iter().eq([Program::FOREIGN]));
        } else {
            assert_eq!(state.applied, Some(first.applied()));
            assert_eq!(ufw.rules(), rules);
        }
    };
    std::thread::scope(|scope| {
        for taken in [true, false] {
            scope.spawn(move || run(taken));
        }
    });
}

fn host_of<'a>(
    kernel: &'a TestKernel,
    roles: &'a roles::Settings,
) -> HostFirewall<'a, &'a TestKernel> {
    let mut host = kernel.host(roles);
    host.sync_ufw_cluster_lan = Program::sync;
    host
}

/// Many Cluster LAN peers change on a busy host, with the real limits. No `ufw` keeps a table that is not taken on for 30
/// seconds, or costs it a confirmed rule.
#[test]
#[ignore = "waits in real time for a slow program"]
fn many_peers_on_a_slow_ufw_are_all_replaced_or_none_is() {
    let case = |name, peers, costs, answers, ends| Case {
        name,
        peers,
        costs,
        answers,
        ends,
    };
    let half = ["0.5"; 3];
    let cases = [
        case("ten-leave", (10, 0), half, true, Ends::Applied),
        case("ten-replaced", (10, 10), half, true, Ends::Applied),
        case(
            "sixteen-replaced",
            (16, 16),
            ["0.8", "0.8", "0.2"],
            true,
            Ends::Applied,
        ),
        // Deleting takes longer than the order has.
        case(
            "slow-cleaning",
            (16, 2),
            ["0.5", "0.5", "2.5"],
            true,
            Ends::Cleaning,
        ),
        // Adding does, after the Hub confirmed it.
        case(
            "slow-adding",
            (4, 16),
            ["0.5", "2.5", "0.2"],
            true,
            Ends::Reverted,
        ),
        // The Hub never answers. `ufw` would take longer than everything for one command.
        case("no-answer", (4, 4), ["40"; 3], false, Ends::Reverted),
    ];
    std::thread::scope(|scope| {
        for case in cases {
            scope.spawn(move || case.run());
        }
    });
}

/// Starts the agent as its service does, and answers how far it came: to the broker, which is none here, or not.
fn start(host: &HostFirewall<'_, &TestKernel>, roles: &roles::Settings) -> String {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let restore = |_: &roles::Settings| host.restore(|| panic!("the mode is known")).map(drop);
    let connect = || async { Err(anyhow::anyhow!("the connection")) };
    let started = runtime.block_on(crate::boot_connect(roles, restore, connect));
    started.unwrap_err().to_string()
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
    // A start of the agent goes on to its connection. There it reports the rule, and each repair tries again.
    let table = kernel.ruleset();
    for _ in 0..2 {
        kernel.reboot();
        assert_eq!(start(&host, &roles), "the connection");
        assert_eq!(kernel.ruleset(), table);
        not_applied();
        host.repair(|| Some(PolicyMode::Coexist)).unwrap();
        not_applied();
    }
    // It does not without its table, or when a rule of the confirmed policy is missing in `ufw`.
    kernel.reboot();
    kernel.fail_replace.set(true);
    assert_eq!(start(&host, &roles), "restore host firewall");
    kernel.fail_replace.set(false);
    let rules = fs::read_to_string(ufw.path("rules")).unwrap();
    let without = |rule: &&str| !rule.contains("192.168.6.21:tcp:443");
    let lost: Vec<_> = rules.lines().filter(without).collect();
    fs::write(ufw.path("rules"), lost.join("\n") + "\n").unwrap();
    fs::write(ufw.path("refuse-allow"), "192.168.6.21").unwrap();
    assert_eq!(start(&host, &roles), "restore host firewall");
    fs::remove_file(ufw.path("refuse-allow")).unwrap();
    assert_eq!(start(&host, &roles), "the connection");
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

/// Someone switches `ufw` off, so the host is Orbit's alone. Its rules leave `ufw` then too, and would not come into force
/// again with it.
#[test]
fn a_host_that_is_shared_no_more_leaves_none_of_its_rules_in_ufw() {
    let dir = tempfile::tempdir().unwrap();
    let mut roles = settings(&dir);
    roles.prefix = "alone".into();
    let ufw = Program::new(&roles.prefix);
    let kernel = TestKernel::confirmed_by(|_| Ok(()));
    let mut host = kernel.host(&roles);
    host.sync_ufw_cluster_lan = Program::sync;
    host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
    let first = snapshot(1, Vec::new(), vec![router(20, 443)]);
    host.apply_snapshot(&only(first.clone())).unwrap();
    fs::write(ufw.path("refuse"), "-cluster-lan:").unwrap();
    host.configure(&Sent::Nothing, Some(PolicyMode::Enforce), Part::All)
        .unwrap();
    let look = || host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
    assert_eq!(look().mode, PolicyMode::Enforce);
    assert!(look().repairs_itself());
    // Before the network starts the table comes back alone: `ufw` can take its time, and the network would wait for it.
    let confirmed = kernel.ruleset();
    kernel.reboot();
    let early = HostFirewall {
        sync_ufw_cluster_lan: |_, _, _, _| panic!("ufw is not asked"),
        ..kernel.host(&roles)
    };
    assert_eq!(early.restore_saved(), Ok(true));
    assert_eq!(kernel.ruleset(), confirmed);
    kernel.reboot();
    assert_eq!(start(&host, &roles), "the connection");
    assert!(look().repairs_itself());
    // Another table for the host alone, which the Hub confirms, neither forgets the rule nor hides it.
    let not_applied = || {
        let state = look();
        assert_eq!(state.applied, Some(first.applied()));
        assert_eq!(host.list().unwrap().applied, Some(first.applied()));
        assert!(state.repairs_itself() && state.needs_reconcile());
        assert_eq!(ufw.rules().len(), 2);
    };
    not_applied();
    let before = kernel.ruleset();
    let next = snapshot(2, vec![deny(1, "5432")], vec![router(20, 443)]);
    let error = host.apply_snapshot(&only(next.clone())).unwrap_err();
    assert_eq!(error.code(), "firewall.apply_failed", "{error}");
    assert_ne!(kernel.ruleset(), before);
    assert_eq!(host.held().unwrap().revision, 2);
    not_applied();
    kernel.reboot();
    assert_eq!(start(&host, &roles), "the connection");
    not_applied();
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    not_applied();
    fs::remove_file(ufw.path("refuse")).unwrap();
    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert!(!look().repairs_itself() && !look().needs_reconcile());
    assert_eq!(look().applied, Some(next.applied()));
    assert!(ufw.rules().iter().eq([Program::FOREIGN]));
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

/// The Hub confirmed a change, and a real `ufw` program hangs: once after it took the new rule, and then with every call.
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
    (host.limit, host.settle) = (Duration::from_secs(1), Duration::from_secs(2));
    let next = only(snapshot(2, Vec::new(), peers(41)));
    let started = std::time::Instant::now();
    let error = host.apply_snapshot(&next).unwrap_err();
    let took = started.elapsed();
    assert_eq!(error.code(), "firewall.apply_failed", "{error}");
    assert!(!path("hang").exists(), "it did hang");
    assert!(took >= host.limit + host.settle, "{took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
    let state = || {
        (
            kernel.ruleset(),
            rules(),
            kernel.applied(&roles).unwrap().revision,
        )
    };
    let confirmed = (table, before, 1);
    assert_eq!(state(), confirmed);

    // The confirmed rule was never gone, so nothing is missing while `ufw` does not even answer.
    fs::write(path("slow"), "").unwrap();
    let started = std::time::Instant::now();
    let error = host.apply_snapshot(&next).unwrap_err();
    assert!(error.to_string().contains("restore: "), "{error}");
    assert!(started.elapsed() < Duration::from_secs(7));
    assert_eq!(state(), confirmed);
    fs::remove_file(path("slow")).unwrap();
    host.repair(|| Some(PolicyMode::Coexist)).unwrap();

    // The same change goes through once nothing hangs, and leaves the rule that is not Orbit's.
    host.apply_snapshot(&only(snapshot(2, Vec::new(), peers(41))))
        .unwrap();
    assert!(rules().contains(Program::FOREIGN) && holds("192.168.6.41"));
    assert!(!holds("192.168.6.40"));
}
