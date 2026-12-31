//! The node of these tests has a `ufw`, a systemd and a kernel that can each fail, and an agent that can be killed after
//! anything it does to one of them or to its files. At each of these moments something protects the node.

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use orbit_firewall::Failure;
use orbit_firewall::ufw_shim::{Program, Ufw, Unowned};
use orbit_proto::firewall::switch::{Phase, Retirement};
use orbit_proto::firewall::ufw::MAX_REPLY_BYTES;
use orbit_proto::firewall::{BootUnitState, Verdict};

use super::super::boot::Systemd;
use super::super::boot::tests::TestSystemd;
use super::super::confirm::tests::deny;
use super::super::strict_tests::with_access;
use super::super::tests::{Shared, TestKernel, only, rule, settings, snapshot};
use super::*;

/// The `ufw` of a test that retires none.
pub(in crate::executor::firewall) struct Untouched;

impl Ufw for Untouched {
    fn unowned(&self, _: &str, _: &str) -> Result<Unowned, Failure> {
        panic!("ufw is not asked")
    }
    fn is_active(&self) -> io::Result<bool> {
        panic!("ufw is not asked")
    }
    fn disable(&self) -> io::Result<()> {
        panic!("ufw is not switched")
    }
    fn restore(&self) -> io::Result<()> {
        panic!("ufw is not switched")
    }
}

thread_local! {
    /// The node whose agent runs on this thread and is watched.
    static WATCHED: Cell<Option<&'static Node>> = const { Cell::new(None) };
    /// What a test on the real `ufw` does at each step of the agent on this thread.
    static AT_EACH_STEP: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
}

/// The agent did something that outlives it, or is about to.
pub(in crate::executor::firewall) fn step() {
    if let Some(node) = WATCHED.get() {
        node.step();
    }
    if let Some(mut look) = AT_EACH_STEP.take() {
        look();
        AT_EACH_STEP.set(Some(look));
    }
}

type Hook = Box<dyn Fn(usize) + Send>;

/// The Hub: the answers it gave since the last [`Node::arm`], those it withholds, and what happens while one waits.
#[derive(Default)]
struct Asked {
    count: AtomicUsize,
    withheld: Mutex<Vec<usize>>,
    meanwhile: Mutex<Option<Hook>>,
}

struct Node {
    _dir: tempfile::TempDir,
    roles: roles::Settings,
    kernel: TestKernel,
    hub: Arc<Asked>,
    systemd: TestSystemd,
    /// Every `systemctl` call, `show` too.
    systemctl: AtomicUsize,
    /// The rules that are not Orbit's.
    rules: Shared<Vec<String>>,
    /// Whether the next boot starts `ufw`.
    enabled: Shared<bool>,
    /// Whether its chains filter now.
    active: Shared<bool>,
    will_not_stop: Shared<bool>,
    will_not_start: Shared<bool>,
    /// Nobody can read it any more. It still does what it is told.
    is_unreadable: Shared<bool>,
    /// What happened to `ufw`, with whether the enforced table was loaded then.
    calls: Shared<Vec<(&'static str, bool)>>,
    /// How many more steps the agent lives.
    left: Shared<Option<usize>>,
}

impl Ufw for Node {
    fn unowned(&self, prefix: &str, bridge: &str) -> Result<Unowned, Failure> {
        assert_eq!((prefix, bridge), ("orbit", "orbitinst0"));
        if self.is_unreadable.get() {
            return Err(Failure::from("firewall.ufw_unreadable"));
        }
        if !self.active.get() {
            return Err(Failure::from("firewall.ufw_inactive"));
        }
        let rules = self.rules.borrow().clone();
        let digest = Digest::of(rules.join("\n").as_bytes());
        Ok(Unowned { rules, digest })
    }
    fn is_active(&self) -> io::Result<bool> {
        self.call("status");
        if self.is_unreadable.get() {
            return Err(io::Error::other("unrecognized ufw status"));
        }
        Ok(self.active.get())
    }
    fn disable(&self) -> io::Result<()> {
        self.call("disable");
        self.assert_stop_is_marked();
        step();
        self.enabled.set(false);
        step();
        if self.will_not_stop.get() {
            return Err(io::Error::other("token=synthetic-secret-1 refused"));
        }
        self.active.set(false);
        step();
        Ok(())
    }
    fn restore(&self) -> io::Result<()> {
        self.call("restore");
        self.assert_stop_is_marked();
        step();
        self.enabled.set(false);
        self.active.set(false);
        step();
        if self.will_not_start.get() {
            return Err(io::Error::other("token=synthetic-secret-2 refused"));
        }
        self.enabled.set(true);
        step();
        self.active.set(true);
        step();
        Ok(())
    }
}

impl Node {
    /// A shared host that holds revision 1 with one deny.
    fn shared() -> &'static Self {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        fs::create_dir_all(roles.role_marks()).unwrap();
        let hub = Arc::new(Asked::default());
        let asked = Arc::clone(&hub);
        let kernel = TestKernel::confirmed_by(move |_| {
            step();
            let count = asked.count.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some(meanwhile) = &*asked.meanwhile.lock().unwrap() {
                meanwhile(count);
            }
            step();
            if asked.withheld.lock().unwrap().contains(&count) {
                return Err("no answer from nats://agent:synthetic-secret-3@192.0.2.1".into());
            }
            Ok(())
        });
        let node: &'static Self = Box::leak(Box::new(Self {
            _dir: dir,
            roles,
            kernel,
            hub,
            systemd: TestSystemd::new(),
            systemctl: AtomicUsize::new(0),
            rules: Shared::default(),
            enabled: Shared::default(),
            active: Shared::default(),
            will_not_stop: Shared::default(),
            will_not_start: Shared::default(),
            is_unreadable: Shared::default(),
            calls: Shared::default(),
            left: Shared::default(),
        }));
        node.rules
            .set(vec!["22/tcp ALLOW IN Anywhere # ops".into()]);
        node.enabled.set(true);
        node.active.set(true);
        let host = node.host();
        host.restore(|| Ok(PolicyMode::Coexist)).unwrap();
        host.apply_snapshot(&only(snapshot(1, vec![deny(1, "5432")], Vec::new())))
            .unwrap();
        node.arm();
        node
    }

    fn arm(&self) {
        self.hub.count.store(0, Ordering::SeqCst);
        self.calls.replace(Vec::new());
        self.systemctl.store(0, Ordering::SeqCst);
        self.systemd.calls();
    }

    fn host(&'static self) -> HostFirewall<'static, &'static TestKernel> {
        HostFirewall {
            ufw: self,
            systemd: Some(Systemd {
                units: self.systemd.units.path().into(),
                systemctl: Box::leak(Box::new(|args: &[&str]| {
                    self.systemctl.fetch_add(1, Ordering::SeqCst);
                    step();
                    let answer = self.systemd.run(args);
                    step();
                    answer
                })),
            }),
            ..self.kernel.host(&self.roles)
        }
    }

    fn call(&self, name: &'static str) {
        let enforces = self.enforces();
        self.calls.borrow_mut().push((name, enforces));
    }

    /// Whatever stops `ufw`, the next start has to know that it can find it half gone.
    fn assert_stop_is_marked(&self) {
        let held: Value = serde_json::from_str(&self.on_disk()).unwrap();
        assert_eq!(held["attempt"]["stops_ufw"], true, "{held}");
    }

    fn called(&self, name: &str) -> usize {
        let calls = self.calls.borrow();
        calls.iter().filter(|(call, _)| *call == name).count()
    }

    /// Whether a table that drops what it does not know is loaded.
    fn enforces(&self) -> bool {
        self.kernel.table.borrow().as_ref().is_some_and(|table| {
            ["input", "forward"].iter().all(|name| {
                let mut chains = table.chains.iter();
                chains.any(|chain| {
                    chain.name == *name && chain.base.is_some_and(|(_, _, drops)| drops)
                })
            })
        })
    }

    fn step(&self) {
        assert!(
            self.active.get() || self.enforces(),
            "nothing protects the node"
        );
        let left = self.left.get();
        self.left.set(left.map(|left| left.saturating_sub(1)));
        if left == Some(0) {
            self.left.set(None);
            WATCHED.set(None);
            std::panic::resume_unwind(Box::new("the agent is killed"));
        }
    }

    /// Runs the agent for `steps`, or to the end. None when it was killed before.
    fn run<T>(&'static self, steps: Option<usize>, agent: impl FnOnce() -> T) -> Option<T> {
        self.left.set(steps);
        WATCHED.set(Some(self));
        let ended = catch_unwind(AssertUnwindSafe(agent));
        WATCHED.set(None);
        let killed = |cause: &Box<dyn std::any::Any + Send>| {
            cause.downcast_ref::<&str>() == Some(&"the agent is killed")
        };
        match ended {
            Ok(ended) => Some(ended),
            Err(cause) if killed(&cause) => None,
            Err(cause) => std::panic::resume_unwind(cause),
        }
    }

    /// The kernel forgets everything. Then `ufw` starts when it is enabled, and the boot unit runs when systemd has it.
    fn reboot(&'static self) {
        self.kernel.reboot();
        self.active.set(self.enabled.get());
        if self.systemd.enabled.get() && self.systemd.on_disk().is_some() {
            let early = HostFirewall {
                ufw: &Untouched,
                systemd: None,
                sync_ufw_cluster_lan: |_, _, _, _| panic!("ufw is not asked"),
                confirm: &|_, _| panic!("there is no Hub"),
                ..self.kernel.host(&self.roles)
            };
            early.restore_saved().unwrap();
        }
        assert!(
            self.active.get() || self.enforces(),
            "nothing protects the node after a reboot"
        );
    }

    fn start(&'static self) -> bool {
        self.host().restore(|| panic!("the mode is known")).unwrap()
    }

    fn digest(&'static self) -> Digest {
        self.host().preflight().unwrap().ufw_rules_sha256
    }

    fn order(&'static self, revision: u64) -> Retire {
        let rules = vec![deny(1, "5432"), rule(2, Verdict::Allow, "8080")];
        Retire {
            order: format!("ufw-retire-{revision}"),
            snapshot: snapshot(revision, rules, Vec::new()),
            allows: BTreeSet::from([2]),
            ufw_rules_sha256: self.digest(),
        }
    }

    /// What a probe of `ufw` finds now.
    fn probe(&self) -> io::Result<PolicyMode> {
        Ok(if self.active.get() {
            PolicyMode::Coexist
        } else {
            PolicyMode::Enforce
        })
    }

    /// What the node answers. Its state report says the same.
    fn listed(&'static self) -> Report {
        let host = self.host();
        let report = host.list().unwrap();
        let state = host.observe(|| self.probe()).unwrap().unwrap();
        assert_eq!(
            (
                Some(state.mode),
                state.applied,
                &state.retirement,
                state.unconfirmed
            ),
            (
                report.mode,
                report.applied,
                &report.retirement,
                report.unconfirmed
            )
        );
        assert_eq!(state.detected_mode, Some(state.mode), "{state:?}");
        report
    }

    /// The node says that the retirement goes on, and is as it was before for everyone who asks.
    fn assert_pending(&'static self) -> Retirement {
        let report = self.listed();
        assert!(!report.is_stable() && report.pending, "{report:?}");
        assert_eq!(report.mode, Some(PolicyMode::Coexist));
        assert_eq!(report.applied.unwrap().revision, 1);
        assert_eq!(report.unconfirmed, Some(Unconfirmed::Waiting));
        let told = report.retirement.unwrap();
        assert_eq!(told.phase, Phase::Pending);
        told
    }

    fn assert_undone(&'static self, code: &str) -> Retirement {
        let report = self.listed();
        assert!(report.is_stable() && report.in_sync, "{report:?}");
        assert_eq!(report.mode, Some(PolicyMode::Coexist));
        assert_eq!(report.applied.unwrap().revision, 1);
        assert!(self.enabled.get() && self.active.get() && !self.enforces());
        assert_eq!(self.systemd.on_disk(), None, "the unit it added is gone");
        assert!(!self.systemd.enabled.get());
        let told = report.retirement.unwrap();
        assert_eq!(told.phase, Phase::Reverted);
        assert_eq!(told.failure.as_ref().unwrap().code, code, "{told:?}");
        told
    }

    fn assert_retired(&'static self, order: &Retire) -> Retirement {
        let report = self.listed();
        assert!(report.is_stable() && report.in_sync, "{report:?}");
        assert_eq!(report.mode, Some(PolicyMode::Enforce));
        assert_eq!(report.applied, Some(order.snapshot.applied()));
        assert!(!self.enabled.get() && !self.active.get() && self.enforces());
        assert_eq!(self.host().boot_unit(), BootUnitState::Enabled.into());
        let told = report.retirement.unwrap();
        let expected = Retirement {
            order: order.order.clone(),
            candidate: order.snapshot.applied(),
            phase: Phase::Confirmed,
            failure: None,
        };
        assert_eq!(told, expected);
        told
    }

    fn on_disk(&self) -> String {
        let folder = Path::new(&self.roles.state).join("firewall");
        fs::read_to_string(folder.join("candidates.json")).unwrap()
    }
}

/// What `error` says of the retirement, for a Hub that got the answer.
fn told(error: &ActionError) -> Retirement {
    serde_json::from_value(error.details().unwrap()["retirement"].clone()).unwrap()
}

#[test]
fn a_retired_ufw_leaves_the_enforced_table_with_the_allows_that_waited() {
    let node = Node::shared();
    let order = node.order(2);
    let answer = node.run(None, || node.host().retire(&order)).unwrap();
    let kept = node.assert_retired(&order);
    assert_eq!(answer.unwrap(), json!(kept));
    assert_eq!(node.hub.count.load(Ordering::SeqCst), 2);
    let table = node.kernel.ruleset();
    for comment in ["orbit:rule-1", "orbit:rule-2", "floor:ssh"] {
        assert!(
            table
                .rules
                .iter()
                .any(|rule| rule.comment.starts_with(comment)),
            "{comment}"
        );
    }
    // Neither upkeep, a reboot nor another start changes that, and nobody asks the Hub or `ufw` for it.
    node.host().repair(|| Some(node.probe().unwrap())).unwrap();
    for reboot in [false, true] {
        if reboot {
            node.reboot();
        }
        node.run(None, || node.start()).unwrap();
        assert_eq!(node.assert_retired(&order), kept);
        assert_eq!(node.kernel.ruleset(), table);
    }
    assert_eq!(node.hub.count.load(Ordering::SeqCst), 2);
    assert_eq!((node.called("disable"), node.called("restore")), (1, 0));
}

/// The agent is killed after each of its steps, and so is each start after that.
#[test]
fn whatever_step_cuts_a_retirement_off_ufw_or_the_enforced_table_is_active() {
    let (mut kept, mut undone) = (0, 0);
    for steps in 0.. {
        let mut is_over = false;
        for reboots in [false, true] {
            let node = Node::shared();
            let before = (
                node.kernel.table.borrow().clone(),
                node.host().held().unwrap(),
            );
            let order = node.order(2);
            is_over = node
                .run(Some(steps), || node.host().retire(&order).unwrap())
                .is_some();
            // Only the last write ends it. Until then the node says that it goes on, if it knows of the order at all.
            let phase = node.listed().retirement.map(|told| told.phase);
            if node.host().protection().unwrap().is_some() {
                node.assert_pending();
            }
            // The starts are cut off as well, each a little later than the one before.
            for lives in (1..).step_by(3) {
                if reboots {
                    node.reboot();
                }
                if node.run(Some(lives), || node.start()).is_some() {
                    break;
                }
            }
            match phase {
                Some(Phase::Confirmed) => {
                    node.assert_retired(&order);
                    kept += 1;
                }
                Some(_) => {
                    node.assert_undone("firewall.ufw_retire_interrupted");
                    let after = (
                        node.kernel.table.borrow().clone(),
                        node.host().held().unwrap(),
                    );
                    assert!(after == before, "cut off after {steps} steps");
                    undone += 1;
                }
                None => assert_eq!(node.listed().retirement, None),
            }
            // The same order again only says what became of it.
            if phase.is_some() {
                let listed = node.listed();
                let switched = (node.called("disable"), node.called("restore"));
                let again = node.host().retire(&order);
                assert_eq!(again.is_ok(), phase == Some(Phase::Confirmed));
                assert_eq!(node.listed(), listed);
                assert_eq!((node.called("disable"), node.called("restore")), switched);
            }
        }
        if is_over {
            break;
        }
    }
    assert!(kept >= 2 && undone > 40, "kept {kept}, undone {undone}");
}

#[test]
fn failure_of_either_confirmation_brings_ufw_back() {
    for withheld in [1, 2] {
        let node = Node::shared();
        node.hub.withheld.lock().unwrap().push(withheld);
        let (table, held) = (
            node.kernel.table.borrow().clone(),
            node.host().held().unwrap(),
        );
        let order = node.order(2);
        let error = node
            .run(None, || node.host().retire(&order))
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code(), "firewall.unconfirmed");
        assert_eq!(told(&error), node.assert_undone("firewall.unconfirmed"));
        assert_eq!(*node.kernel.table.borrow(), table);
        assert_eq!(node.host().held().unwrap(), held);
        assert_eq!(node.hub.count.load(Ordering::SeqCst), withheld);
        // Before the first answer `ufw` was not touched. After it, the table was there whenever `ufw` was not.
        assert_eq!(node.called("disable"), withheld - 1);
        assert_eq!(node.called("restore"), withheld - 1);
        let calls = node.calls.borrow().clone();
        assert!(calls.iter().all(|(_, enforces)| *enforces), "{calls:?}");

        // The reason holds no secret, and stays the same over a reboot and for everyone who asks again.
        let kept = node.listed();
        for text in [error.message(), &json!(kept).to_string(), &node.on_disk()] {
            assert!(!text.contains("synthetic-secret"), "{text}");
        }
        node.reboot();
        node.start();
        assert_eq!(node.listed(), kept);
        assert_eq!(node.host().retire(&order).unwrap_err(), error);

        // Another order with the next number succeeds.
        node.hub.withheld.lock().unwrap().clear();
        let next = node.order(3);
        node.run(None, || node.host().retire(&next))
            .unwrap()
            .unwrap();
        node.assert_retired(&next);
    }
}

#[test]
fn failed_ufw_enable_keeps_the_enforce_table_and_reports_it() {
    let node = Node::shared();
    node.hub.withheld.lock().unwrap().push(2);
    node.will_not_start.set(true);
    let order = node.order(2);
    let error = node
        .run(None, || node.host().retire(&order))
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code(), "firewall.ufw_restore_failed");
    let assert_blocked = || {
        let open = node.assert_pending();
        let failure = open.failure.clone().unwrap();
        assert_eq!(failure.code, "firewall.ufw_restore_failed");
        assert!(
            failure.reason.contains("firewall.unconfirmed"),
            "{failure:?}"
        );
        assert!(!node.on_disk().contains("synthetic-secret"));
        assert!(node.enforces() && !node.active.get());
        let table = node.kernel.ruleset();
        assert!(
            table
                .rules
                .iter()
                .any(|rule| rule.comment.starts_with("floor:ssh"))
        );
        assert_eq!(node.host().boot_unit(), BootUnitState::Enabled.into());
        open
    };
    let open = assert_blocked();
    assert_eq!(told(&error), open);
    assert!(!error.message().contains("synthetic-secret"));

    // The agent starts all the same, and tries it again each time. Nothing else about the firewall is settled meanwhile.
    for reboot in [false, true] {
        if reboot {
            node.reboot();
        }
        node.run(None, || node.start()).unwrap();
        assert_eq!(assert_blocked(), open);
    }
    let host = node.host();
    let next = only(snapshot(3, Vec::new(), Vec::new()));
    let refused = [
        node.run(None, || host.apply_snapshot(&next))
            .unwrap()
            .unwrap_err(),
        node.run(None, || {
            host.retire(&Retire {
                order: "other".into(),
                snapshot: snapshot(4, Vec::new(), Vec::new()),
                allows: BTreeSet::new(),
                ..order.clone()
            })
        })
        .unwrap()
        .unwrap_err(),
        node.run(None, || host.retire(&order)).unwrap().unwrap_err(),
        store_failure(
            node.run(None, || host.repair(|| node.probe().ok()))
                .unwrap()
                .unwrap_err(),
        ),
        store_failure(
            node.run(None, || host.configure(&Sent::Nothing, None, Part::All))
                .unwrap()
                .unwrap_err(),
        ),
    ];
    for error in refused {
        assert_eq!(error.code(), "firewall.ufw_restore_failed", "{error}");
    }
    assert_eq!(assert_blocked(), open);
    assert_eq!(node.called("disable"), 1);
    // A container that needs the loaded table still gets it.
    node.run(None, || host.reload()).unwrap().unwrap();
    // The observer has something to do, and the first try that works ends it with the reason it began with.
    assert!(
        host.observe(|| node.probe())
            .unwrap()
            .unwrap()
            .repairs_itself()
    );
    node.will_not_start.set(false);
    node.run(None, || host.repair(|| node.probe().ok()))
        .unwrap()
        .unwrap();
    node.assert_undone("firewall.unconfirmed");
    assert_eq!(
        host.retire(&order).unwrap_err().code(),
        "firewall.unconfirmed"
    );
}

/// `ufw` stops answering while the Hub confirms, before anybody told it to stop. That is no word that it is off.
#[test]
fn a_ufw_that_cannot_be_read_is_never_switched_off() {
    for reboots in [false, true] {
        let node = Node::shared();
        *node.hub.meanwhile.lock().unwrap() = Some(Box::new(|_| node.is_unreadable.set(true)));
        let order = node.order(2);
        let error = node
            .run(None, || node.host().retire(&order))
            .unwrap()
            .unwrap_err();
        assert_eq!(error.code(), "firewall.ufw_restore_failed");
        let assert_blocked = || {
            assert_eq!((node.called("disable"), node.called("restore")), (0, 0));
            assert!(node.enabled.get() && node.active.get() && node.enforces());
            let table = node.kernel.ruleset();
            let mut rules = table.rules.iter();
            assert!(rules.any(|rule| rule.comment.starts_with("floor:ssh")));
            assert_eq!(node.host().boot_unit(), BootUnitState::Enabled.into());
            let open = node.assert_pending().failure.unwrap();
            assert_eq!(open.code, "firewall.ufw_restore_failed");
            assert!(open.reason.contains("firewall.ufw_unreadable"), "{open:?}");
        };
        assert_blocked();
        if reboots {
            node.reboot();
        }
        node.run(None, || node.start()).unwrap();
        assert_blocked();
        for _ in 0..2 {
            let next = only(snapshot(3, Vec::new(), Vec::new()));
            let refused = node.run(None, || node.host().apply_snapshot(&next));
            let refused = refused.unwrap().unwrap_err();
            assert_eq!(refused.code(), "firewall.ufw_restore_failed");
            assert_blocked();
        }
        // Once it answers again, it is found active, and nothing has to start it.
        node.is_unreadable.set(false);
        node.run(None, || node.host().repair(|| node.probe().ok()))
            .unwrap()
            .unwrap();
        node.assert_undone("firewall.ufw_unreadable");
        assert_eq!((node.called("disable"), node.called("restore")), (0, 0));
    }
}

/// Somebody switched `ufw` off before the agent did, and every start of the agent is cut off while it brings it back.
#[test]
fn a_ufw_that_somebody_switched_off_comes_back_over_every_cut() {
    let node = Node::shared();
    let order = node.order(2);
    *node.hub.meanwhile.lock().unwrap() = Some(Box::new(|_| {
        node.active.set(false);
        std::panic::resume_unwind(Box::new("the agent is killed"));
    }));
    assert_eq!(node.run(None, || node.host().retire(&order).is_ok()), None);
    // A try that fails leaves on record that `ufw` can be half started by now.
    node.will_not_start.set(true);
    node.run(None, || node.start()).unwrap();
    node.assert_stop_is_marked();
    node.will_not_start.set(false);
    for lives in 1.. {
        if node.run(Some(lives), || node.start()).is_some() {
            break;
        }
    }
    assert!(node.called("restore") > 1);
    node.assert_undone("firewall.ufw_retire_interrupted");
}

/// A role whose installation failed left its mark behind. Its ports are nobody's to open but the role's own order's or an
/// operator's converge.
#[test]
fn a_retirement_opens_no_port_of_a_role_whose_installation_failed() {
    let opened = |node: &Node| {
        let table = node.kernel.table.borrow();
        let rules = table.iter().flat_map(|table| &table.rules);
        rules
            .filter(|rule| rule.comment.starts_with("floor:role-http"))
            .count()
    };
    for (is_cut_off, by_role) in [(false, true), (false, false), (true, true), (true, false)] {
        let node = Node::shared();
        let host = node.host();
        host.begin_order().unwrap();
        fs::write(Path::new(&node.roles.role_marks()).join("ingress"), "").unwrap();
        if !is_cut_off {
            host.end_order(true).unwrap();
        }
        let refused = |revision, code: &str| {
            let order = node.order(revision);
            let error = node.run(None, || node.host().retire(&order)).unwrap();
            assert_eq!(error.unwrap_err().code(), code);
            assert_eq!((opened(node), node.called("disable")), (0, 0));
            assert!(node.active.get() && !node.enforces());
        };
        if is_cut_off {
            refused(2, "firewall.busy");
        }
        for revision in [3, 4] {
            host.repair(|| node.probe().ok()).unwrap();
            refused(revision, "firewall.unconfirmed");
            node.reboot();
            node.start();
        }
        // The role's own order or an operator's converge settles it, and only then its ports open.
        if by_role {
            host.begin_order().unwrap();
            host.configure(&Sent::Nothing, None, Part::Role("ingress"))
                .unwrap();
            host.end_order(false).unwrap();
        } else {
            host.configure(&Sent::Nothing, None, Part::All).unwrap();
        }
        let order = node.order(5);
        node.run(None, || node.host().retire(&order))
            .unwrap()
            .unwrap();
        node.assert_retired(&order);
        assert!(opened(node) >= 2);
    }
}

/// `ufw` prints less than it holds, or a row that is none, once somebody accepted its rules or before.
#[test]
fn a_fake_ufw_that_prints_a_part_of_its_rules_is_never_retired() {
    let dir = tempfile::tempdir().unwrap();
    let ufw = listing(&dir, &["synthetic-word-7"]);
    let numbered = dir.path().join("numbered");
    let whole = fs::read_to_string(&numbered).unwrap();
    let row = whole.lines().find(|line| line.starts_with('[')).unwrap();
    let more = format!("{row}\n{}\n", row.replace("[ 1]", "[ 2]"));
    let longer = whole.replace(&format!("{row}\n"), &more);
    // The first row alone, without what comes after it.
    let cut = longer.split("[ 2]").next().unwrap().to_owned();
    assert!(whole.starts_with(&cut));
    let without = |what: &str| whole.replace(what, &" ".repeat(what.len()));
    for wrong in [
        cut,
        without("443/tcp"),
        without("Anywhere  "),
        without("ALLOW IN"),
    ] {
        let node = Node::shared();
        let host = HostFirewall {
            ufw: &ufw,
            ..node.host()
        };
        fs::write(&numbered, &whole).unwrap();
        let accepted = host.preflight().unwrap();
        assert_eq!(accepted.rules.len(), 1);
        fs::write(&numbered, &wrong).unwrap();
        let error = host.preflight().unwrap_err();
        assert!(error.starts_with("firewall.ufw_unreadable: "), "{error}");
        let order = Retire {
            ufw_rules_sha256: accepted.ufw_rules_sha256,
            ..node.order(2)
        };
        let refused = host.retire(&order).unwrap_err();
        assert_eq!(refused.code(), "firewall.ufw_unreadable");
        for text in [&error, refused.message(), &node.on_disk()] {
            assert!(!text.contains("synthetic-word-7"), "{text}");
        }
        assert_eq!(node.hub.count.load(Ordering::SeqCst), 0);
        assert!(!node.enforces() && node.systemd.on_disk().is_none());
    }
}

/// Each of these fails after the attempt is marked.
#[test]
fn any_other_failure_brings_ufw_back_too() {
    type Break = fn(&Node);
    let cases: [(&str, Break, &str); 5] = [
        (
            "the kernel refuses the table",
            |node| node.kernel.fail_replace.set(true),
            "firewall.apply_failed",
        ),
        (
            "systemd does not enable the unit",
            |node| node.systemd.refuses.set(Some("enable")),
            "firewall.boot_unit_failed",
        ),
        (
            "systemd does not answer",
            |node| node.systemd.refuses.set(Some("show")),
            "firewall.boot_unit_failed",
        ),
        (
            "ufw does not stop",
            |node| node.will_not_stop.set(true),
            "firewall.ufw_disable_failed",
        ),
        (
            "the policy cannot be saved",
            |node| {
                let rules = Path::new(&node.roles.state).join("firewall.json");
                *node.hub.meanwhile.lock().unwrap() = Some(Box::new(move |count| {
                    if count == 2 {
                        fs::remove_file(&rules).unwrap();
                        fs::create_dir(&rules).unwrap();
                    }
                }));
            },
            "firewall.store_failed",
        ),
    ];
    for (name, breaks, code) in cases {
        let node = Node::shared();
        let order = node.order(2);
        breaks(node);
        let error = node
            .run(None, || node.host().retire(&order))
            .unwrap()
            .unwrap_err();
        if code == "firewall.store_failed" {
            // Not even the former policy can be written now. The attempt stays open until it can.
            assert_eq!(node.assert_pending().failure.unwrap().code, code);
            assert!(node.active.get(), "ufw is back all the same");
            fs::remove_dir(Path::new(&node.roles.state).join("firewall.json")).unwrap();
            node.run(None, || node.host().repair(|| node.probe().ok()))
                .unwrap()
                .unwrap();
        }
        assert_eq!(error.code(), code, "{name}: {error}");
        node.assert_undone(code);
        assert!(!node.on_disk().contains("synthetic-secret"), "{name}");
    }
}

#[test]
fn an_order_is_refused_before_anything_changes() {
    type Change = fn(&Node, &mut Retire);
    let cases: [(&str, Change, &str); 14] = [
        (
            "another rule since",
            |node, _| {
                node.rules
                    .borrow_mut()
                    .push("9/tcp ALLOW IN Anywhere".into())
            },
            "firewall.ufw_rules_changed",
        ),
        (
            "the last rule is gone",
            |node, _| node.rules.borrow_mut().clear(),
            "firewall.ufw_rules_changed",
        ),
        (
            "none was accepted",
            |_, order| order.ufw_rules_sha256 = Digest::of(b""),
            "firewall.ufw_rules_changed",
        ),
        (
            "ufw is off",
            |node, _| node.active.set(false),
            "firewall.ufw_inactive",
        ),
        (
            "the revision of now",
            |_, order| order.snapshot.revision = 1,
            "firewall.revision_conflict",
        ),
        (
            "the snapshot of now",
            |_, order| {
                order.snapshot = snapshot(1, vec![deny(1, "5432")], Vec::new());
                order.allows.clear();
            },
            "firewall.revision_stale",
        ),
        (
            "an allow that nobody named",
            |_, order| order.allows.clear(),
            "firewall.input_invalid",
        ),
        (
            "a deny that waited",
            |_, order| order.allows.extend([1]),
            "firewall.input_invalid",
        ),
        (
            "an allow that is not there",
            |_, order| order.allows.extend([7]),
            "firewall.input_invalid",
        ),
        (
            "another access",
            |_, order| {
                order.snapshot = with_access(2, Access::Strict);
                order.allows.clear();
            },
            "firewall.input_invalid",
        ),
        (
            "a rule no table can hold",
            |_, order| order.snapshot.rules[1].port = "0".into(),
            "firewall.port_invalid",
        ),
        (
            "a deny that shuts WireGuard out",
            |_, order| {
                order.snapshot.rules[0].port = "51821".into();
                order.snapshot.rules[0].protocol = orbit_proto::firewall::Transport::Udp;
            },
            "firewall.protected_port",
        ),
        (
            "a role order runs",
            |node, _| {
                let order = node.kernel.host(&node.roles).begin_order();
                order.unwrap();
            },
            "firewall.busy",
        ),
        (
            "ufw still deletes",
            |node, _| {
                let path = Path::new(&node.roles.state).join("firewall/candidates.json");
                let mut held: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                held["cleaning"] = json!({"former": null});
                fs::write(path, held.to_string()).unwrap();
            },
            "firewall.unconfirmed",
        ),
    ];
    for (name, change, code) in cases {
        let node = Node::shared();
        let mut order = node.order(2);
        change(node, &mut order);
        let table = node.kernel.table.borrow().clone();
        let (is_active, replaces) = (node.active.get(), node.kernel.replaces.get());
        let error = node.host().retire(&order).unwrap_err();
        assert_eq!(error.code(), code, "{name}: {error}");
        assert_eq!(*node.kernel.table.borrow(), table, "{name}");
        assert_eq!(node.kernel.replaces.get(), replaces, "{name}");
        assert_eq!(
            (node.active.get(), node.called("disable")),
            (is_active, 0),
            "{name}"
        );
        assert_eq!(node.hub.count.load(Ordering::SeqCst), 0, "{name}");
        assert_eq!(node.systemd.on_disk(), None, "{name}");
        // The refusal is what became of the order, however often it comes.
        let kept = node.host().list().unwrap().retirement.unwrap();
        assert_eq!(
            (kept.phase, &kept.order),
            (Phase::Reverted, &order.order),
            "{name}"
        );
        assert_eq!(told(&error), kept, "{name}");
        assert_eq!(node.host().retire(&order).unwrap_err(), error, "{name}");
    }

    // Without a systemd nothing would load the table at the next boot, and without a name nobody could ask for the order.
    let node = Node::shared();
    let host = HostFirewall {
        systemd: None,
        ..node.host()
    };
    let refused = host.retire(&node.order(2)).unwrap_err();
    assert_eq!(refused.code(), "firewall.boot_unit_failed");
    let unnamed = Retire {
        order: String::new(),
        ..node.order(3)
    };
    assert_eq!(
        host.retire(&unnamed).unwrap_err().code(),
        "firewall.input_invalid"
    );
}

/// Somebody edits `ufw` or takes the table away while the Hub answers.
#[test]
fn what_changes_while_the_hub_answers_is_seen_before_ufw_goes() {
    let node = Node::shared();
    let order = node.order(2);
    *node.hub.meanwhile.lock().unwrap() = Some(Box::new(move |_| {
        node.rules.borrow_mut().reverse();
        node.rules
            .borrow_mut()
            .push("9/tcp ALLOW IN Anywhere".into());
    }));
    let error = node.host().retire(&order).unwrap_err();
    assert_eq!(error.code(), "firewall.ufw_rules_changed");
    assert_eq!((node.called("disable"), node.called("restore")), (0, 0));
    node.assert_undone("firewall.ufw_rules_changed");

    let node = Node::shared();
    let order = node.order(2);
    *node.hub.meanwhile.lock().unwrap() = Some(Box::new(move |count| {
        if count == 1 {
            node.kernel.table.replace(None);
        }
    }));
    node.run(None, || node.host().retire(&order))
        .unwrap()
        .unwrap();
    assert!(node.calls.borrow().iter().all(|(_, enforces)| *enforces));
    node.assert_retired(&order);
}

#[test]
fn an_order_never_switches_ufw_off_twice() {
    let node = Node::shared();
    let (first, second) = (node.order(2), node.order(5));
    node.hub.withheld.lock().unwrap().push(2);
    let reverted = node.host().retire(&first).unwrap_err();
    assert_eq!(node.called("disable"), 1);
    assert_eq!(node.host().retire(&first).unwrap_err(), reverted);
    // The same id with another snapshot is no repeat, and a number that is not above every one before is no new order.
    for (sent, code) in [
        (
            Retire {
                order: first.order.clone(),
                ..second.clone()
            },
            "firewall.revision_conflict",
        ),
        (
            Retire {
                order: "late".into(),
                ..first.clone()
            },
            "firewall.revision_stale",
        ),
    ] {
        let listed = node.listed();
        assert_eq!(node.host().retire(&sent).unwrap_err().code(), code);
        assert_eq!(node.listed(), listed, "the last receipt stays");
    }
    assert_eq!(node.called("disable"), 1);

    let done = node.host().retire(&second).unwrap();
    node.assert_retired(&second);
    assert_eq!(node.called("disable"), 2);
    for _ in 0..2 {
        assert_eq!(node.host().retire(&second).unwrap(), done);
        // The former one comes late, and the answer about the last one stays.
        let late = node.host().retire(&first).unwrap_err();
        assert_eq!(late.code(), "firewall.revision_stale");
        assert_eq!(late.details(), None);
        node.assert_retired(&second);
        node.reboot();
        node.start();
    }
    let again = node.host().retire(&Retire {
        ufw_rules_sha256: Digest::of(b""),
        order: "ufw-retire-6".into(),
        snapshot: snapshot(6, Vec::new(), Vec::new()),
        allows: BTreeSet::new(),
    });
    assert_eq!(again.unwrap_err().code(), "firewall.coexist_required");
    assert_eq!(node.called("disable"), 2);
}

/// `firewall.list` and the observer answer while the Hub does, and wait for nothing.
#[test]
fn a_list_and_the_observer_say_pending_during_both_confirmations() {
    let node = Node::shared();
    let order = node.order(2);
    let (ask, asked) = mpsc::channel();
    let (answer, answers) = mpsc::channel::<()>();
    *node.hub.meanwhile.lock().unwrap() = Some(Box::new(move |count| {
        ask.send(count).unwrap();
        answers.recv().unwrap();
    }));
    std::thread::scope(|scope| {
        let change = scope.spawn(|| node.host().retire(&order));
        for expected in [1, 2] {
            assert_eq!(asked.recv().unwrap(), expected);
            assert_eq!(node.active.get(), expected == 1);
            let report = node.host().list().unwrap();
            assert!(report.busy && report.pending);
            let told = node.assert_pending();
            assert_eq!((told.order, told.failure), (order.order.clone(), None));
            assert_eq!(told.candidate, order.snapshot.applied());
            let table = node.kernel.ruleset();
            let state = node.host().observe(|| node.probe()).unwrap().unwrap();
            assert_eq!(
                state.detected_mode,
                Some(PolicyMode::Coexist),
                "ufw is off on purpose"
            );
            node.host().repair(|| node.probe().ok()).unwrap();
            assert_eq!(node.kernel.ruleset(), table);
            assert_eq!(node.called("restore"), 0);
            assert!(node.systemd.on_disk().is_some(), "the unit stays");
            answer.send(()).unwrap();
        }
        change.join().unwrap().unwrap();
    });
    node.assert_retired(&order);
}

/// A converge that waits for its turn found `ufw` on before the retirement, or off within it.
#[test]
fn a_probe_from_before_the_turn_does_not_decide_the_mode_after_a_retirement() {
    for is_kept in [true, false] {
        let node = Node::shared();
        let order = node.order(2);
        if !is_kept {
            node.hub.withheld.lock().unwrap().push(2);
        }
        assert_eq!(node.host().retire(&order).is_ok(), is_kept);
        let stale = if is_kept {
            PolicyMode::Coexist
        } else {
            PolicyMode::Enforce
        };
        for upkeep in [true, false] {
            let probes = Cell::new(0);
            let probe = || {
                probes.set(probes.get() + 1);
                if probes.get() == 1 {
                    Some(stale)
                } else {
                    node.probe().ok()
                }
            };
            if upkeep {
                node.host().repair(probe).unwrap();
            } else {
                node.host()
                    .configure_probed(&Sent::Nothing, probe, Part::All)
                    .unwrap();
            }
            assert_eq!(probes.get(), 2);
            if is_kept {
                node.assert_retired(&order);
            } else {
                node.assert_undone("firewall.unconfirmed");
            }
        }
    }
}

/// The node loses power with `ufw` off.
#[test]
fn a_reboot_while_marked_loads_the_enforced_table_before_anyone_asks_ufw() {
    for unit_fails in [false, true] {
        let node = Node::shared();
        *node.hub.meanwhile.lock().unwrap() = Some(Box::new(|count| {
            if count == 2 {
                std::panic::resume_unwind(Box::new("the agent is killed"));
            }
        }));
        let order = node.order(2);
        assert_eq!(node.run(None, || node.host().retire(&order).is_ok()), None);
        assert!(!node.enabled.get() && node.systemd.enabled.get());
        node.assert_pending();
        node.arm();
        if unit_fails {
            // The boot goes on without it.
            node.kernel.reboot();
        } else {
            node.reboot();
            assert!(node.enforces());
            node.assert_pending();
            assert_eq!(node.calls.borrow().len(), 0, "ufw was not asked");
        }
        node.host().restore(|| panic!("the mode is known")).unwrap();
        let calls = node.calls.borrow().clone();
        assert_eq!(calls, [("restore", true)]);
        node.assert_undone("firewall.ufw_retire_interrupted");
    }
}

#[test]
fn the_calls_of_the_slowest_way_fit_in_their_limits() {
    let node = Node::shared();
    node.hub.withheld.lock().unwrap().push(2);
    let order = node.order(2);
    node.host().retire(&order).unwrap_err();
    let commands = usize::try_from(boot::COMMANDS).unwrap();
    assert!(node.systemctl.load(Ordering::SeqCst) <= commands * 2);
    let asked = node.called("status");
    assert!(asked <= 2, "{asked}");
    // The way back alone, of an attempt that was cut off before `ufw` stopped and whose `ufw` somebody switched off.
    let node = Node::shared();
    *node.hub.meanwhile.lock().unwrap() = Some(Box::new(|_| {
        std::panic::resume_unwind(Box::new("the agent is killed"));
    }));
    node.run(None, || node.host().retire(&node.order(2)).is_ok());
    node.active.set(false);
    node.arm();
    node.run(None, || node.start()).unwrap();
    assert_eq!((node.called("status"), node.called("restore")), (1, 1));
    assert!(node.systemctl.load(Ordering::SeqCst) <= commands);
    node.assert_undone("firewall.ufw_retire_interrupted");
}

/// A program in place of `ufw` that lists `numbered`, for a node with this name prefix.
fn listing(dir: &tempfile::TempDir, comments: &[&str]) -> Program {
    let path = |name: &str| dir.path().join(name);
    let mut text = String::from(
        "Status: active\n\n     To                         Action      From\n     --                         ------      ----\n",
    );
    for (at, comment) in comments.iter().enumerate() {
        let _ = writeln!(
            text,
            "[{:2}] {:<26} {:<12}{:<26} # {comment}",
            at + 1,
            "443/tcp",
            "ALLOW IN",
            "Anywhere"
        );
    }
    text = if comments.is_empty() {
        "Status: active\n".into()
    } else {
        text + "\n"
    };
    fs::write(path("numbered"), text).unwrap();
    for name in ["conf", "default"] {
        fs::write(path(name), "").unwrap();
    }
    if !path("ufw").exists() {
        fs::write(
            path("script"),
            "#!/bin/sh\n[ \"$LC_ALL $*\" = \"C status numbered\" ] || exit 2\ncat \"$(dirname \"$0\")/numbered\"\n",
        )
        .unwrap();
        let install = std::process::Command::new("install")
            .args(["-m", "755"])
            .args([path("script"), path("ufw")])
            .status();
        assert!(install.unwrap().success());
    }
    Program {
        ufw: path("ufw").display().to_string(),
        settings: ["conf", "default"].map(path),
    }
}

/// The command itself: after the first confirmation it answers no status, or prints a part of its rules, and does all else.
#[test]
fn a_fake_ufw_that_stops_answering_after_the_first_confirmation_gets_no_disable() {
    for is_cut in [false, true] {
        let node = Node::shared();
        let dir = tempfile::tempdir().unwrap();
        let ufw = listing(&dir, &["ops", "synthetic-word-8"]);
        let folder = dir.path().to_owned();
        let script = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 1
echo "$*" >> calls
case "$*" in
"status numbered") [ ! -e silent ] || exit 1; cat numbered ;;
status) [ ! -e silent ] || exit 1; echo "Status: $(cat is)" ;;
disable) echo inactive > is ;;
"--force enable") echo active > is ;;
*) exit 2 ;;
esac
"#;
        fs::write(folder.join("script"), script).unwrap();
        let install = std::process::Command::new("install")
            .args(["-m", "755"])
            .args([folder.join("script"), folder.join("ufw")])
            .status();
        assert!(install.unwrap().success());
        fs::write(folder.join("is"), "active\n").unwrap();
        let whole = fs::read_to_string(folder.join("numbered")).unwrap();
        let host = HostFirewall {
            ufw: &ufw,
            ..node.host()
        };
        let order = Retire {
            ufw_rules_sha256: host.preflight().unwrap().ufw_rules_sha256,
            ..node.order(2)
        };
        let (cut, at) = (
            whole.split("[ 2]").next().unwrap().to_owned(),
            folder.clone(),
        );
        *node.hub.meanwhile.lock().unwrap() = Some(Box::new(move |_| {
            if is_cut {
                fs::write(at.join("numbered"), &cut).unwrap();
            } else {
                fs::write(at.join("silent"), "").unwrap();
            }
        }));
        let error = host.retire(&order).unwrap_err();
        let assert_untouched = || {
            let calls = fs::read_to_string(folder.join("calls")).unwrap();
            assert!(
                calls.lines().all(|call| call.starts_with("status")),
                "{calls}"
            );
            assert_eq!(fs::read_to_string(folder.join("is")).unwrap(), "active\n");
            assert!(!node.on_disk().contains("synthetic-word-8"));
        };
        assert_untouched();
        if is_cut {
            // Its status still says that it is active, so the attempt is over.
            assert_eq!(error.code(), "firewall.ufw_unreadable");
        } else {
            assert_eq!(error.code(), "firewall.ufw_restore_failed");
            host.restore(|| panic!("the mode is known")).unwrap();
            assert!(node.enforces() && host.list().unwrap().pending);
            assert_eq!(host.boot_unit(), BootUnitState::Enabled.into());
            assert_untouched();
            fs::remove_file(folder.join("silent")).unwrap();
            host.repair(|| Some(PolicyMode::Coexist)).unwrap();
        }
        let told = host.list().unwrap().retirement.unwrap();
        assert_eq!(told.phase, Phase::Reverted);
        assert_eq!(told.failure.unwrap().code, "firewall.ufw_unreadable");
        assert!(!node.enforces() && node.systemd.on_disk().is_none());
        assert_untouched();
    }
}

/// The list that somebody accepts and the check of the order read the same rules, for every name prefix.
#[test]
fn preflight_and_execution_agree_on_the_rules_of_others() {
    for (prefix, bridge) in [
        ("orbit", "orbitinst0"),
        ("orbit-alt", "orbitaltinst0"),
        ("a-much-longer-name-prefix", "amuchlongeinst0"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut roles = settings(&dir);
        roles.prefix = prefix.into();
        assert_eq!(roles::instances::bridge(&roles), bridge);
        let kernel = TestKernel::default();
        let own = [
            format!("{prefix}:rule-1"),
            format!("{prefix}-cluster-lan:192.168.6.40:udp:51820"),
            format!("{bridge}-in"),
            format!("{bridge}-docker"),
            format!("{bridge}-wireguard"),
        ];
        let other = if prefix == "orbit" {
            "orbit-alt"
        } else {
            "orbit"
        };
        let foreign = [
            "orbit-proxy".to_owned(),
            "orbital-media".into(),
            format!("{other}:rule-1"),
            format!("{other}-cluster-lan:192.168.6.40:udp:51820"),
            format!("{bridge}-in2"),
            "ops".into(),
            "ops".into(),
            format!("{prefix}-cluster-lan:here"),
            "deploy password=synthetic-secret-4".into(),
            "é".repeat(600),
        ];
        let read = |comments: &[&str]| {
            let ufw = listing(&dir, comments);
            let host = HostFirewall {
                ufw: &ufw,
                ..kernel.host(&roles)
            };
            let preflight = host.preflight().unwrap();
            host.accepts(preflight.ufw_rules_sha256).unwrap();
            let raw = host.unowned().unwrap();
            assert_eq!(raw.digest, preflight.ufw_rules_sha256);
            assert_eq!(raw.rules.len(), preflight.rules.len());
            preflight
        };
        let foreign: Vec<_> = foreign.iter().map(String::as_str).collect();
        let own: Vec<_> = own.iter().map(String::as_str).collect();
        let alone = read(&foreign);
        assert_eq!(alone.rules.len(), foreign.len());
        for (rule, comment) in alone.rules.iter().zip(&foreign) {
            if comment.contains("synthetic-secret") {
                assert!(rule.contains("ALLOW IN") && rule.contains("# deploy password="));
                assert!(!rule.contains("synthetic-secret"), "{rule}");
            } else {
                assert!(rule.ends_with(&format!(" # {comment}")), "{rule}");
            }
        }
        // Orbit's own rules between them change every number, and neither the list nor the digest.
        let mixed: Vec<_> = foreign
            .iter()
            .zip(own.iter().cycle())
            .flat_map(|(foreign, own)| [*own, *foreign])
            .collect();
        assert_eq!(read(&mixed), alone);
        let none = read(&own);
        assert_eq!(
            (none.rules.len(), none.ufw_rules_sha256),
            (0, Digest::of(b""))
        );
        assert_eq!(read(&[]), none);

        // An edit between the two is refused: another order, one less of two alike, or another secret that nobody was shown.
        let (mut reordered, mut fewer, mut other) =
            (foreign.clone(), foreign.clone(), foreign.clone());
        reordered.swap(0, 1);
        fewer.remove(5);
        other[8] = "deploy password=synthetic-secret-5";
        assert_eq!(read(&other).rules, alone.rules);
        for edited in [reordered, fewer, other] {
            let ufw = listing(&dir, &edited);
            let host = HostFirewall {
                ufw: &ufw,
                ..kernel.host(&roles)
            };
            let error = host.accepts(alone.ufw_rules_sha256).unwrap_err();
            assert_eq!(error.code(), "firewall.ufw_rules_changed");
            assert!(!error.message().contains("synthetic-secret"));
        }
    }
}

#[test]
fn a_preflight_that_does_not_fit_is_an_error_and_no_part_of_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let kernel = TestKernel::default();
    let long = "x".repeat(1024);
    let read = |count: usize| {
        let ufw = listing(&dir, &vec![long.as_str(); count]);
        HostFirewall {
            ufw: &ufw,
            ..kernel.host(&roles)
        }
        .preflight()
    };
    let fits = MAX_REPLY_BYTES / 1200;
    assert_eq!(read(fits).unwrap().rules.len(), fits);
    let error = read(MAX_REPLY_BYTES / 1024 + 1).unwrap_err();
    assert!(
        error.starts_with("firewall.ufw_rules_too_large: "),
        "{error}"
    );
    assert!(!error.contains("xxx"));
}

/// Connections to the node and to a container go on through an attempt that is undone. One that is kept ends those that the
/// enforced table does not let in, as any change of the table does.
#[test]
fn only_a_kept_retirement_ends_connections_and_only_those_that_lost_their_access() {
    use orbit_firewall::conntrack::Flow;
    use orbit_firewall::policy::Protocol;
    let flow = |port: u16, answers: &str| {
        let [source, addressed] = ["198.51.100.7:40001".into(), format!("192.0.2.1:{port}")]
            .map(|end: String| end.parse().unwrap());
        Flow::new(Protocol::Tcp, source, addressed, answers.parse().unwrap())
    };
    let flows = vec![
        flow(22, "192.0.2.1:22"),
        flow(8080, "172.17.0.2:80"),
        flow(9999, "192.0.2.1:9999"),
    ];
    for is_kept in [false, true] {
        let node = Node::shared();
        node.kernel.flows.set(flows.clone());
        if !is_kept {
            node.hub.withheld.lock().unwrap().push(2);
        }
        let order = node.order(2);
        assert_eq!(node.host().retire(&order).is_ok(), is_kept);
        let left = if is_kept { &flows[..2] } else { &flows[..] };
        assert_eq!(*node.kernel.flows.borrow(), left);
        assert!(!node.host().is_revoking());
    }
}

/// The real `ufw`, checked around each call.
struct Watched<'a>(Program, &'a (dyn Fn(&str) + Sync));

impl Ufw for Watched<'_> {
    fn unowned(&self, prefix: &str, bridge: &str) -> Result<Unowned, Failure> {
        self.0.unowned(prefix, bridge)
    }
    fn is_active(&self) -> io::Result<bool> {
        self.0.is_active()
    }
    fn disable(&self) -> io::Result<()> {
        let done = self.0.disable();
        self.1("ufw was switched off");
        done
    }
    fn restore(&self) -> io::Result<()> {
        self.1("before ufw comes back");
        let done = self.0.restore();
        self.1("ufw is back");
        done
    }
}

fn sh(script: &str) -> String {
    let mut shell = std::process::Command::new("bash");
    let ended = shell
        .args(["-euo", "pipefail", "-c", script])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&ended.stderr);
    assert!(ended.status.success(), "{script}: {error}");
    String::from_utf8(ended.stdout).unwrap()
}

/// A node with the real `ufw`, `iptables` and kernel, with chains as Docker makes them, and a machine outside that tries SSH
/// and a port nobody opened.
struct Outside {
    _listeners: [std::net::TcpListener; 2],
    /// All that `ufw` and Docker had in the beginning.
    before: String,
    docker: String,
}

impl Outside {
    fn new() -> Self {
        sh("ip netns add outside
            ip link add eth9 type veth peer name eth0 netns outside
            ip addr add 192.0.2.1/24 dev eth9; ip link set eth9 up
            ip -n outside addr add 192.0.2.7/24 dev eth0; ip -n outside link set eth0 up
            iptables -N DOCKER; iptables -N DOCKER-USER; iptables -A DOCKER -d 172.17.0.2/32 -p tcp --dport 80 -j ACCEPT
            iptables -A FORWARD -j DOCKER-USER; iptables -A FORWARD -j DOCKER
            iptables -t nat -N DOCKER; iptables -t nat -A PREROUTING -m addrtype --dst-type LOCAL -j DOCKER
            iptables -t nat -A DOCKER -p tcp --dport 15432 -j DNAT --to-destination 172.17.0.2:80
            ufw allow 22/tcp comment 'ops password=synthetic-secret-6'
            ufw allow 8443/tcp comment 'orbit-proxy'; ufw allow 9443/tcp comment 'orbit:rule-9'");
        ufw_shim::ensure_bridge("orbitinst0", "orbit").unwrap();
        let bind = |port| std::net::TcpListener::bind(("0.0.0.0", port)).unwrap();
        let outside = Self {
            _listeners: [22, 9999].map(bind),
            before: Self::everything(),
            docker: Self::docker(),
        };
        outside.protects("ufw alone");
        outside
    }

    /// Without counters, which move.
    fn everything() -> String {
        sh(
            "iptables-save | sed 's/ *\\[[0-9:]*\\]//; /^#/d'; ufw show added; grep ^ENABLED= /etc/ufw/ufw.conf",
        )
    }

    fn docker() -> String {
        sh("iptables-save | grep DOCKER | sed 's/ *\\[[0-9:]*\\]//'")
    }

    fn reaches(port: u16) -> bool {
        std::thread::spawn(move || {
            let outside = fs::File::open("/run/netns/outside").unwrap();
            let handle = std::os::fd::AsRawFd::as_raw_fd(&outside);
            // SAFETY: the descriptor is open, and only this thread, which ends here, changes its namespace.
            assert_eq!(unsafe { libc::setns(handle, libc::CLONE_NEWNET) }, 0);
            let to = ([192, 0, 2, 1], port).into();
            let limit = std::time::Duration::from_millis(250);
            std::net::TcpStream::connect_timeout(&to, limit).is_ok()
        })
        .join()
        .unwrap()
    }

    fn protects(&self, when: &str) {
        assert!(Self::reaches(22), "{when}: SSH is shut");
        assert!(
            !Self::reaches(9999),
            "{when}: a port that nobody opened is open"
        );
        assert_eq!(Self::docker(), self.docker, "{when}");
    }

    /// The kernel forgets Orbit's table and `ufw`'s rules, `ufw` starts if it is enabled, and then the boot unit runs if
    /// systemd has it.
    fn reboot(&self, host: &HostFirewall<'_, NodeNetfilter>) {
        sh(
            "nft delete table inet orbit_firewall 2>/dev/null || true; ip link set eth9 down
            /usr/lib/ufw/ufw-init force-stop; /usr/lib/ufw/ufw-init start; ip link set eth9 up",
        );
        if host.boot_unit().state == BootUnitState::Enabled {
            host.restore_saved().unwrap();
        }
        self.protects("after a reboot");
    }
}

/// The real `ufw`, with a step of the agent around each command. A way back is cut off between its two commands too.
struct Stepped(Program);

impl Ufw for Stepped {
    fn unowned(&self, prefix: &str, bridge: &str) -> Result<Unowned, Failure> {
        self.0.unowned(prefix, bridge)
    }
    fn is_active(&self) -> io::Result<bool> {
        self.0.is_active()
    }
    fn disable(&self) -> io::Result<()> {
        let done = self.0.disable();
        step();
        done
    }
    fn restore(&self) -> io::Result<()> {
        self.0.disable()?;
        step();
        let done = self.0.restore();
        step();
        done
    }
}

/// Where the agent was cut off, by what the disk, the kernel and `ufw` say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Moment {
    is_marked: bool,
    /// The enforced policy is in the node's files.
    is_saved: bool,
    is_undone: bool,
    has_table: bool,
    has_ufw: bool,
}

impl Moment {
    fn now(roles: &roles::Settings) -> Self {
        let read = |name: &str| -> Value {
            let path = Path::new(&roles.state).join("firewall").join(name);
            serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
        };
        let candidates = read("candidates.json");
        let live = orbit_firewall::store::Netfilter::read(&NodeNetfilter, "orbit_firewall");
        Self {
            is_marked: candidates["attempt"].is_object(),
            is_saved: read("rules.json")["mode"] == "enforce",
            is_undone: candidates["attempt"]["failure"].is_object(),
            has_table: live.unwrap().present,
            has_ufw: ufw_shim::is_active().unwrap(),
        }
    }
}

/// What the agent does when it is cut off.
#[derive(Clone, Copy, PartialEq, Eq)]
enum During {
    /// An order that the Hub confirms.
    Retirement,
    /// The way back of one that the Hub does not confirm with `ufw` off.
    Undo,
    /// The start after the policy was saved and before the mark was gone.
    Recovery,
}

/// Has the agent cut off after each of its steps in turn. The machine outside looks at the node then, after the restart or
/// the reboot, and in the end. Answers every moment it was cut off at.
fn cut_off_at_each_step(during: During, reboots: bool) -> BTreeSet<Moment> {
    const KILLED: &str = "the agent is killed";
    let outside = Outside::new();
    let mut moments = BTreeSet::new();
    for steps in 0.. {
        let dir = tempfile::tempdir().unwrap();
        let roles = settings(&dir);
        let systemd = TestSystemd::new();
        let systemctl = |args: &[&str]| {
            let answer = systemd.run(args);
            step();
            answer
        };
        let ufw = Stepped(Program::host());
        // Before that the steps are another round's.
        let counts = Arc::new(AtomicUsize::new(usize::from(during == During::Retirement)));
        let (asked, begins) = (AtomicUsize::new(0), Arc::clone(&counts));
        let confirm = move |_: Applied, _: Instant| {
            let is_second = asked.fetch_add(1, Ordering::SeqCst) == 1;
            if is_second && during == During::Undo {
                begins.store(1, Ordering::SeqCst);
                return Err("no answer".into());
            }
            Ok(())
        };
        let host = HostFirewall {
            ufw: &ufw,
            confirm: &confirm,
            to_hub: &|| Ok(BTreeSet::new()),
            systemd: Some(Systemd {
                units: systemd.units.path().into(),
                systemctl: &systemctl,
            }),
            ..HostFirewall::system_with(&roles, NodeNetfilter, None)
        };
        host.restore(probe_mode).unwrap();
        // A node whose first snapshot changes no table asks nobody to confirm it.
        host.apply_snapshot(&only(snapshot(1, Vec::new(), Vec::new())))
            .unwrap();
        let order = Retire {
            order: "ufw-retire-2".into(),
            snapshot: snapshot(2, vec![rule(2, Verdict::Allow, "8443")], Vec::new()),
            allows: BTreeSet::from([2]),
            ufw_rules_sha256: host.preflight().unwrap().ufw_rules_sha256,
        };
        let killed = |agent: &dyn Fn()| match catch_unwind(AssertUnwindSafe(agent)) {
            Ok(()) => false,
            Err(cause) if cause.downcast_ref::<&str>() == Some(&KILLED) => true,
            Err(cause) => std::panic::resume_unwind(cause),
        };
        let cut_after = |steps: usize| {
            let (mut left, counts) = (steps, Arc::clone(&counts));
            AT_EACH_STEP.set(Some(Box::new(move || {
                if counts.load(Ordering::SeqCst) == 0 {
                    return;
                }
                if left == 0 {
                    std::panic::resume_unwind(Box::new(KILLED));
                }
                left -= 1;
            })));
        };
        let start = || {
            host.restore(|| panic!("the mode is known")).unwrap();
        };
        let was_killed = if during == During::Recovery {
            let state = roles.clone();
            AT_EACH_STEP.set(Some(Box::new(move || {
                let now = Moment::now(&state);
                if now.is_marked && now.is_saved {
                    std::panic::resume_unwind(Box::new(KILLED));
                }
            })));
            assert!(killed(&|| drop(host.retire(&order))));
            moments.insert(Moment::now(&roles));
            outside.protects("the policy is saved and still marked");
            if reboots {
                outside.reboot(&host);
            }
            counts.store(1, Ordering::SeqCst);
            cut_after(steps);
            killed(&start)
        } else {
            cut_after(steps);
            killed(&|| drop(host.retire(&order)))
        };
        AT_EACH_STEP.set(None);

        let name = format!("cut off after {steps} steps, reboot: {reboots}");
        outside.protects(&name);
        if was_killed {
            let moment = Moment::now(&roles);
            moments.insert(moment);
            assert_eq!(host.list().unwrap().pending, moment.is_marked, "{name}");
            if reboots {
                outside.reboot(&host);
            }
            start();
            outside.protects("the agent started");
        }
        let report = host.list().unwrap();
        assert!(report.is_stable() && report.in_sync, "{name}: {report:?}");
        let phase = report.retirement.unwrap().phase;
        if phase == Phase::Confirmed {
            assert!(during == During::Retirement, "{name}");
            assert_eq!(report.mode, Some(PolicyMode::Enforce));
            assert!(report.present && !ufw_shim::is_active().unwrap());
            assert_eq!(host.boot_unit().state, BootUnitState::Enabled);
            sh("ufw --force enable; nft delete table inet orbit_firewall");
        } else {
            assert_eq!(phase, Phase::Reverted, "{name}");
            assert_eq!(report.mode, Some(PolicyMode::Coexist));
            assert_eq!(report.applied.unwrap().revision, 1);
            assert!(!report.present, "{name}");
            assert_eq!(systemd.on_disk(), None, "{name}");
        }
        assert_eq!(Outside::everything(), outside.before, "{name}");
        if !was_killed {
            break;
        }
    }
    moments
}

/// The moments of an attempt: marked, with the policy saved, being undone, the table and `ufw` there.
fn moment([is_marked, is_saved, is_undone, has_table, has_ufw]: [bool; 5]) -> Moment {
    Moment {
        is_marked,
        is_saved,
        is_undone,
        has_table,
        has_ufw,
    }
}

const T: bool = true;
const F: bool = false;

#[test]
#[ignore = "requires root and an active ufw in disposable mount and network namespaces"]
fn the_real_ufw_or_the_table_protects_a_retirement_cut_off_at_each_step_and_restarted() {
    retirement_is_protected(false);
}

#[test]
#[ignore = "requires root and an active ufw in disposable mount and network namespaces"]
fn the_real_ufw_or_the_table_protects_a_retirement_cut_off_at_each_step_and_rebooted() {
    retirement_is_protected(true);
}

fn retirement_is_protected(reboots: bool) {
    let seen = cut_off_at_each_step(During::Retirement, reboots);
    for (name, expected) in [
        ("marked, before the table is loaded", [T, F, F, F, T]),
        ("the table beside ufw", [T, F, F, T, T]),
        ("ufw is off", [T, F, F, T, F]),
        ("the policy is saved and still marked", [T, T, F, T, F]),
        ("the mark is gone", [F, T, F, T, F]),
    ] {
        assert!(seen.contains(&moment(expected)), "{name}: {seen:?}");
    }
}

#[test]
#[ignore = "requires root and an active ufw in disposable mount and network namespaces"]
fn the_real_ufw_or_the_table_protects_an_undo_cut_off_at_each_step_and_restarted() {
    undo_is_protected(false);
}

#[test]
#[ignore = "requires root and an active ufw in disposable mount and network namespaces"]
fn the_real_ufw_or_the_table_protects_an_undo_cut_off_at_each_step_and_rebooted() {
    undo_is_protected(true);
}

fn undo_is_protected(reboots: bool) {
    let seen = cut_off_at_each_step(During::Undo, reboots);
    for (name, expected) in [
        ("ufw is still off", [T, F, T, T, F]),
        ("ufw is back beside the table", [T, F, T, T, T]),
        ("the table is gone and still marked", [T, F, T, F, T]),
        ("the mark is gone", [F, F, F, F, T]),
    ] {
        assert!(seen.contains(&moment(expected)), "{name}: {seen:?}");
    }
}

#[test]
#[ignore = "requires root and an active ufw in disposable mount and network namespaces"]
fn the_real_ufw_or_the_table_protects_a_recovery_cut_off_at_each_step_and_restarted() {
    recovery_is_protected(false);
}

#[test]
#[ignore = "requires root and an active ufw in disposable mount and network namespaces"]
fn the_real_ufw_or_the_table_protects_a_recovery_cut_off_at_each_step_and_rebooted() {
    recovery_is_protected(true);
}

fn recovery_is_protected(reboots: bool) {
    let seen = cut_off_at_each_step(During::Recovery, reboots);
    for (name, expected) in [
        ("the policy is saved and still marked", [T, T, F, T, F]),
        ("its way back began", [T, T, T, T, F]),
        ("ufw is back beside the table", [T, T, T, T, T]),
        (
            "the former policy is saved and still marked",
            [T, F, T, F, T],
        ),
        ("the mark is gone", [F, F, F, F, T]),
    ] {
        assert!(seen.contains(&moment(expected)), "{name}: {seen:?}");
    }
}

/// An attempt fails at each answer of the Hub, is cut off with `ufw` off, and with `ufw`'s chains half gone.
#[test]
#[ignore = "requires root and an active ufw in disposable mount and network namespaces"]
fn the_real_ufw_is_retired_and_comes_back_with_everything_it_had() {
    let outside = Outside::new();
    let checks = AtomicUsize::new(0);
    let protects = |when: &str| {
        outside.protects(when);
        checks.fetch_add(1, Ordering::SeqCst);
    };

    let dir = tempfile::tempdir().unwrap();
    let roles = settings(&dir);
    let systemd = TestSystemd::new();
    let systemctl = |args: &[&str]| systemd.run(args);
    let ufw = Watched(Program::host(), &protects);
    let (asked, fails) = (AtomicUsize::new(0), Mutex::new(None));
    let confirm = |_: Applied, _: Instant| {
        let count = asked.fetch_add(1, Ordering::SeqCst) + 1;
        protects("the Hub answers");
        let fails: Option<(usize, bool)> = *fails.lock().unwrap();
        match fails {
            Some((at, killed)) if at == count => {
                if killed {
                    std::panic::resume_unwind(Box::new("the agent is killed"));
                }
                Err("no answer".into())
            }
            _ => Ok(()),
        }
    };
    let host = HostFirewall {
        ufw: &ufw,
        confirm: &confirm,
        to_hub: &|| Ok(BTreeSet::new()),
        systemd: Some(Systemd {
            units: systemd.units.path().into(),
            systemctl: &systemctl,
        }),
        ..HostFirewall::system_with(&roles, NodeNetfilter, None)
    };
    host.restore(probe_mode).unwrap();
    host.apply_snapshot(&only(snapshot(1, Vec::new(), Vec::new())))
        .unwrap();
    assert_eq!(host.list().unwrap().mode, Some(PolicyMode::Coexist));

    let accepted = host.preflight().unwrap();
    assert_eq!(accepted.rules.len(), 4, "{accepted:?}");
    assert!(
        accepted
            .rules
            .iter()
            .all(|rule| !rule.contains("synthetic"))
    );
    let order = |revision| Retire {
        order: format!("ufw-retire-{revision}"),
        snapshot: snapshot(revision, vec![rule(2, Verdict::Allow, "8443")], Vec::new()),
        allows: BTreeSet::from([2]),
        ufw_rules_sha256: accepted.ufw_rules_sha256,
    };
    for (revision, at, killed, then) in [
        (2, 1, false, ""),
        (3, 2, false, ""),
        (4, 1, true, "restart"),
        (5, 2, true, "restart"),
        (6, 1, true, "half of ufw"),
        (7, 1, true, "reboot"),
        (8, 2, true, "reboot"),
    ] {
        asked.store(0, Ordering::SeqCst);
        *fails.lock().unwrap() = Some((at, killed));
        let ended = catch_unwind(AssertUnwindSafe(|| host.retire(&order(revision))));
        assert_eq!(ended.is_err(), killed);
        if killed {
            assert!(host.list().unwrap().pending);
            if then == "reboot" {
                outside.reboot(&host);
                assert_eq!(ufw_shim::is_active().unwrap(), at == 1);
                assert!(host.list().unwrap().pending);
            }
            if then == "half of ufw" {
                // As a `disable` leaves it that was killed between its two passes.
                let path = dir.path().join("firewall/candidates.json");
                let mut held: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                held["attempt"]["stops_ufw"] = true.into();
                fs::write(&path, held.to_string()).unwrap();
                sh("sed -i s/ENABLED=yes/ENABLED=no/ /etc/ufw/ufw.conf
                    for c in ufw-before-input ufw-user-input ufw-after-input; do iptables -F $c; done
                    iptables -P INPUT ACCEPT");
                protects("half of ufw");
            }
            host.restore(|| panic!("the mode is known")).unwrap();
        }
        let report = host.list().unwrap();
        assert!(!report.present && report.is_stable(), "{report:?}");
        assert_eq!(report.retirement.unwrap().phase, Phase::Reverted);
        assert_eq!(Outside::everything(), outside.before, "attempt {revision}");
        assert_eq!(systemd.on_disk(), None);
        protects("ufw alone again");
    }

    *fails.lock().unwrap() = None;
    host.retire(&order(9)).unwrap();
    assert!(!ufw_shim::is_active().unwrap());
    let report = host.list().unwrap();
    assert!(report.in_sync && report.is_stable());
    assert_eq!(report.mode, Some(PolicyMode::Enforce));
    protects("Orbit's table alone");
    assert!(checks.load(Ordering::SeqCst) >= 20);
}
