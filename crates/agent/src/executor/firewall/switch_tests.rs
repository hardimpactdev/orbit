//! What a node says of its access and of the last switch of it: while the switch waits, once it ended, and after a crash.

use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use orbit_proto::firewall::switch::{Failure, NOT_STARTED, Phase, Progress};

use super::strict_tests::{node, with_access};
use super::tests::{TestKernel, only, settings};
use super::*;

/// A synthetic address with credentials, as a dial error can name one.
const ADDRESS: &str = "nats://agent:synthetic-pass-7f3a@192.0.2.1:4222";
const SECRETS: [&str; 2] = ["synthetic-pass-7f3a", "synthetic-token-91bc"];

fn order(revision: u64) -> String {
    format!("firewall-switch-{revision}")
}

/// The order that switches the node with the snapshot `revision`.
fn switch(revision: u64, access: Access) -> Apply {
    Apply {
        switch: Some(order(revision)),
        ..only(with_access(revision, access))
    }
}

fn progress(sent: &Apply, phase: Phase, failure: Option<Failure>) -> Progress {
    Progress {
        order: sent.switch.clone().unwrap(),
        candidate: sent.snapshot.applied(),
        access: sent.snapshot.access.unwrap(),
        phase,
        failure,
    }
}

/// What the node answers now. Its state report says the same of the access, the switch and the snapshot.
fn listed(host: &HostFirewall<'_, &TestKernel>) -> Report {
    let report = host.list().unwrap();
    let state = host.observe(|| Ok(PolicyMode::Enforce)).unwrap().unwrap();
    assert_eq!(
        (state.access, &state.switch, state.applied),
        (report.access, &report.switch, report.applied)
    );
    report
}

fn on_disk(host: &HostFirewall<'_, &TestKernel>) -> String {
    let path = Path::new(&host.roles.state).join("firewall/candidates.json");
    fs::read_to_string(path).unwrap()
}

#[test]
fn a_switch_is_reported_as_pending_and_then_confirmed_under_its_order() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let (ask, asked) = mpsc::channel();
    let (answer, answers) = mpsc::channel::<()>();
    let answers = Mutex::new(answers);
    let kernel = TestKernel::confirmed_by(move |applied| {
        if applied.revision > 1 {
            ask.send(()).unwrap();
            answers.lock().unwrap().recv().unwrap();
        }
        Ok(())
    });
    let host = node(&kernel, &settings, &[]);
    let fresh = listed(&host);
    assert_eq!((fresh.access, fresh.applied), (Some(Access::Legacy), None));
    assert!(fresh.is_stable() && fresh.switch.is_none());

    // An ordinary snapshot is no switch.
    let first = with_access(1, Access::Legacy);
    host.apply_snapshot(&only(first.clone())).unwrap();
    assert_eq!(listed(&host).switch, None);

    let mut before = (Access::Legacy, first.applied());
    for sent in [switch(2, Access::Strict), switch(3, Access::Legacy)] {
        std::thread::scope(|scope| {
            let change = scope.spawn(|| {
                let mut host = kernel.host(&settings);
                host.zones = super::strict_tests::one_card;
                host.apply_snapshot(&sent)
            });
            asked.recv().unwrap();
            // The answer comes only afterwards: the report waits for no turn, and says that it may be out of date.
            let pending = listed(&host);
            assert!(pending.busy && pending.pending);
            assert_eq!(
                (pending.access, pending.applied),
                (Some(before.0), Some(before.1)),
                "the confirmed ones"
            );
            assert_eq!(pending.switch, Some(progress(&sent, Phase::Pending, None)));
            answer.send(()).unwrap();
            change.join().unwrap().unwrap();
        });
        let done = listed(&host);
        assert!(done.is_stable());
        before = (sent.snapshot.access.unwrap(), sent.snapshot.applied());
        assert_eq!(
            (done.access, done.applied),
            (Some(before.0), Some(before.1))
        );
        assert_eq!(done.switch, Some(progress(&sent, Phase::Confirmed, None)));
        // A reboot and the next start of the agent need no Hub: it is asked nothing here.
        let table = kernel.ruleset();
        kernel.reboot();
        host.restore(|| panic!("the mode is known")).unwrap();
        assert_eq!((kernel.ruleset(), listed(&host)), (table, done));
        assert!(asked.try_recv().is_err());
    }

    // It stays until the next switch, whatever else changes the firewall and however often the agent starts.
    let kept = listed(&host).switch;
    let next = only(with_access(4, Access::Legacy));
    host.apply_snapshot(&next).unwrap();
    kernel.reboot();
    host.restore(|| panic!("the mode is known")).unwrap();
    let after = listed(&host);
    assert_eq!(after.applied, Some(next.snapshot.applied()));
    assert_eq!(after.switch, kept);
}

/// A Hub that wants the node to stay as it is, after a switch that nobody could settle, orders that by a number of its own.
#[test]
fn a_switch_to_the_access_the_node_has_is_confirmed_under_its_order() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::confirmed_by(|applied| {
        assert_eq!(applied.revision, 1, "an equal table needs no Hub");
        Ok(())
    });
    let host = node(&kernel, &settings, &[]);
    host.apply_snapshot(&only(with_access(1, Access::Legacy)))
        .unwrap();
    let table = kernel.ruleset();
    let sent = switch(3, Access::Legacy);
    host.apply_snapshot(&sent).unwrap();
    let report = listed(&host);
    assert_eq!(report.applied, Some(sent.snapshot.applied()));
    assert_eq!(report.switch, Some(progress(&sent, Phase::Confirmed, None)));
    assert_eq!(kernel.ruleset(), table);
    // The one before it comes too late.
    let late = host.apply_snapshot(&only(with_access(2, Access::Strict)));
    assert_eq!(late.unwrap_err().code(), "firewall.revision_stale");
}

#[test]
fn a_list_reads_in_one_turn_and_says_so_when_another_change_has_it() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::default();
    let host = node(&kernel, &settings, &[]);
    host.apply_snapshot(&only(with_access(1, Access::Legacy)))
        .unwrap();
    assert!(host.list().unwrap().is_stable());
    let turn = host.turn(Duration::ZERO).unwrap();
    let busy = host.list().unwrap();
    assert!(busy.busy && !busy.pending && !busy.is_stable());
    assert_eq!(busy.applied.unwrap().revision, 1);
    drop(turn);
    // It gives the turn back.
    assert!(host.list().unwrap().is_stable());
    drop(host.turn(Duration::ZERO).unwrap());
}

#[test]
fn a_switch_that_is_not_confirmed_keeps_its_reason_without_the_secrets_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::confirmed_by(|applied| {
        if applied.revision == 1 {
            return Ok(());
        }
        Err(format!(
            "no answer within 20 seconds: connect to {ADDRESS}: token=synthetic-token-91bc refused"
        ))
    });
    let host = node(&kernel, &settings, &[]);
    let first = with_access(1, Access::Legacy);
    host.apply_snapshot(&only(first.clone())).unwrap();
    let table = kernel.ruleset();

    let sent = switch(2, Access::Strict);
    let error = host.apply_snapshot(&sent).unwrap_err();
    assert_eq!(error.code(), "firewall.unconfirmed");
    assert_eq!(kernel.ruleset(), table);
    let report = listed(&host);
    assert!(report.is_stable());
    assert_eq!(
        (report.access, report.applied),
        (Some(Access::Legacy), Some(first.applied()))
    );
    let failure = Failure {
        code: "firewall.unconfirmed".into(),
        reason: error.message().to_owned(),
    };
    assert_eq!(
        report.switch,
        Some(progress(&sent, Phase::Reverted, Some(failure)))
    );
    let (answered, stored) = (serde_json::to_string(&report).unwrap(), on_disk(&host));
    for text in [error.message(), &answered, &stored] {
        assert!(text.contains("no answer within 20 seconds"), "{text}");
        assert!(text.contains("the last confirmed firewall stays"), "{text}");
        for secret in SECRETS {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }

    // An order that is no switch answers without them too, and leaves the record of the last switch.
    let error = host
        .apply_snapshot(&only(with_access(3, Access::Strict)))
        .unwrap_err();
    assert!(SECRETS.iter().all(|s| !error.message().contains(s)));
    assert_eq!(listed(&host).switch, report.switch);
}

#[test]
fn a_switch_refused_before_its_table_loads_is_reverted_with_that_reason() {
    fn nowhere(_: Option<Ipv4Addr>) -> Result<Zones, orbit_firewall::Failure> {
        Err(orbit_firewall::Failure::new(
            "network.read_failed",
            "password=synthetic-pass-7f3a",
        ))
    }
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::default();
    let mut host = node(&kernel, &settings, &[]);
    host.apply_snapshot(&only(with_access(1, Access::Legacy)))
        .unwrap();
    host.zones = nowhere;
    let sent = switch(2, Access::Strict);
    let error = host.apply_snapshot(&sent).unwrap_err();
    assert_eq!(error.code(), "firewall.zone_unresolved");
    assert_eq!(error.details(), None, "it began");
    let told = listed(&host).switch.unwrap();
    assert_eq!((told.phase, told.order), (Phase::Reverted, order(2)));
    let failure = told.failure.unwrap();
    assert_eq!(failure.code, "firewall.zone_unresolved");
    assert!(!failure.reason.contains(SECRETS[0]), "{}", failure.reason);
}

#[test]
fn a_switch_that_never_began_says_so_and_leaves_no_record() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::confirmed_by(|_| panic!("it was never loaded"));
    let host = node(&kernel, &settings, &[]);
    let before = kernel.ruleset();
    // Nothing can be recorded, so nothing may change.
    let candidates = dir.path().join("firewall/candidates.json");
    let _ = fs::remove_file(&candidates);
    fs::create_dir(&candidates).unwrap();
    let error = host.apply_snapshot(&switch(1, Access::Strict)).unwrap_err();
    assert_eq!(error.code(), "firewall.store_failed");
    assert_eq!(error.details(), Some(&json!({ NOT_STARTED: true })));
    assert_eq!(kernel.ruleset(), before);
    fs::remove_dir(&candidates).unwrap();
    assert_eq!(listed(&host).switch, None);
}

#[test]
fn a_switch_that_a_crash_cut_off_is_settled_by_what_the_node_saved() {
    for saved in [false, true] {
        for start in ["restart", "observer"] {
            let dir = tempfile::tempdir().unwrap();
            let settings = settings(&dir);
            let asked = Arc::new(Mutex::new(0));
            let count = Arc::clone(&asked);
            let kernel = TestKernel::confirmed_by(move |_| {
                *count.lock().unwrap() += 1;
                assert!(*count.lock().unwrap() < 2, "the agent is killed");
                Ok(())
            });
            let host = node(&kernel, &settings, &[]);
            let first = with_access(1, Access::Legacy);
            host.apply_snapshot(&only(first.clone())).unwrap();
            let before = kernel.ruleset();
            let sent = switch(2, Access::Strict);
            let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                host.apply_snapshot(&sent)
            }));
            assert!(killed.is_err());
            let left = listed(&host);
            assert!(left.pending && !left.busy, "nobody has the turn any more");
            assert_eq!(left.switch, Some(progress(&sent, Phase::Pending, None)));
            if saved {
                // It got as far as saving the policy that the Hub confirmed.
                let (mode, held) = (PolicyMode::Enforce, host.held().unwrap());
                let next = held.with(&sent.snapshot, host.zones).unwrap();
                host.keep(&transaction::render(next, host.facts(mode), None))
                    .unwrap();
            }
            match start {
                "restart" => {
                    kernel.reboot();
                    host.restore(|| panic!("the mode is known")).unwrap();
                }
                _ => host.repair(|| Some(PolicyMode::Enforce)).unwrap(),
            }
            let settled = listed(&host);
            assert!(settled.is_stable(), "{start} {saved}");
            let told = settled.switch.unwrap();
            if saved {
                assert_eq!(settled.access, Some(Access::Strict));
                assert_eq!(settled.applied, Some(sent.snapshot.applied()));
                assert_eq!(told, progress(&sent, Phase::Confirmed, None));
            } else {
                assert_eq!(kernel.ruleset(), before);
                assert_eq!(settled.access, Some(Access::Legacy));
                assert_eq!(settled.applied, Some(first.applied()));
                assert_eq!(told.phase, Phase::Reverted);
                assert_eq!(told.failure.unwrap().code, "firewall.unconfirmed");
            }
        }
    }
}

/// The table cannot be put back at once. The switch stays open meanwhile, and keeps why it failed first.
#[test]
fn a_switch_stays_pending_until_the_confirmed_table_is_back() {
    let dir = tempfile::tempdir().unwrap();
    let settings = settings(&dir);
    let kernel = TestKernel::confirmed_by(|applied| {
        (applied.revision == 1)
            .then_some(())
            .ok_or_else(|| "no answer".into())
    });
    let host = node(&kernel, &settings, &[]);
    host.apply_snapshot(&only(with_access(1, Access::Legacy)))
        .unwrap();
    let before = kernel.ruleset();
    // The reads that follow the load of the candidate fail: the way back does not get through.
    let sent = switch(2, Access::Strict);
    let failing = Arc::clone(&kernel.failing_reads);
    let confirm = move |_: Applied, _: Instant| {
        failing.store(1, std::sync::atomic::Ordering::SeqCst);
        Err("no answer".to_owned())
    };
    let mut blocked = kernel.host(&settings);
    blocked.zones = super::strict_tests::one_card;
    blocked.confirm = &confirm;
    let error = blocked.apply_snapshot(&sent).unwrap_err();
    assert!(error.message().contains("; restore: "), "{error}");
    let open = listed(&host);
    assert!(open.pending);
    let told = open.switch.unwrap();
    assert_eq!(told.phase, Phase::Pending);
    let why = told.failure.unwrap();
    assert_eq!(why.code, "firewall.unconfirmed");

    host.repair(|| Some(PolicyMode::Enforce)).unwrap();
    assert_eq!(kernel.ruleset(), before);
    let settled = listed(&host);
    assert!(settled.is_stable());
    assert_eq!(
        settled.switch,
        Some(progress(&sent, Phase::Reverted, Some(why)))
    );
}
