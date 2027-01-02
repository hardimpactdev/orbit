//! Which comes first: a path that an Operation opens to `legacy`, or the switch of that node to strict access.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::task::JoinHandle;

use super::*;
use crate::firewall::fake::{self, ask_for_strict, make_switchable, queue_strict, until_waiting};
use crate::locks::{Key, ResourceKind};
use crate::operations::kinds;

/// [`fleet`], where `legacy` can be switched to strict access.
async fn switchable(app: &Application) -> TestState {
    let state = fleet(app).await;
    make_switchable(&state, "legacy").await;
    reports(&state, "legacy").await;
    state
}

async fn until(mut done: impl AsyncFnMut() -> bool) {
    for _ in 0..1000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("it never came to that");
}

/// An Operation that opens `ways` one after the other, and its progress.
struct Opens {
    op: Operation,
    opened: Arc<AtomicBool>,
    ended: JoinHandle<Operation>,
}

impl Opens {
    fn done(&self) -> bool {
        self.opened.load(Ordering::SeqCst)
    }

    /// Waits until the Operation is on record as one that waits for the switch.
    async fn waits(&self) {
        let id = self.op.id;
        until(async || !fdb::awaited_switches(id).await.unwrap().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!self.done());
        assert_eq!(paths().await, [], "nothing is opened before the wait ends");
    }

    async fn ends(self) -> Operation {
        self.ended.await.unwrap()
    }
}

async fn opens(state: &AppState, ways: Vec<Opening>) -> Opens {
    let op = operations::record("dev", "proof.path", json!({})).await;
    let op = op.unwrap();
    let opened = Arc::new(AtomicBool::new(false));
    let (hub, own, done) = (state.clone(), op.clone(), Arc::clone(&opened));
    let ended = laravel::task::spawn(async move {
        let ran = operations::run_and_wait(&hub, own, move |state| async move {
            for way in ways {
                drop(open(&state, vec![way]).await?);
            }
            done.store(true, Ordering::SeqCst);
            Ok(json!({"admitted": admitted(&state, "legacy", DEV)}))
        });
        ran.await.unwrap()
    });
    Opens { op, opened, ended }
}

fn reverts(state: &AppState) {
    let agent = state.bus.agent().unwrap();
    agent.firewall("legacy", |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"));
    });
}

/// The switch has not even its turn, so nothing of it is on record. The path waits all the same, and then the strict table has it.
#[laravel::test(app = app)]
async fn a_path_waits_for_a_switch_that_waits_for_its_turn(app: Application) {
    let state = switchable(&app).await;
    let switch = queue_strict(&state, "legacy").await;
    let node = db::get_node("legacy").await.unwrap().unwrap();
    assert_eq!(node.firewall.switch, None);
    let first = opens(&state, vec![way("legacy", "dev", 3000)]).await;
    first.waits().await;
    // Another node's path has nothing to wait for.
    succeeded(
        &opens(&state, vec![way("strict", "dev", 3001)])
            .await
            .ends()
            .await,
        "another node",
    );

    assert_eq!(switch.ends(&state).await.status, Status::Succeeded);
    let op = first.ends().await;
    assert_eq!(op.result, Some(json!({"admitted": [3000]})), "{op:?}");
    let node = db::get_node("legacy").await.unwrap().unwrap();
    assert_eq!(node.firewall.access, Access::Strict);
}

/// The switch is on record and the node has yet to answer. A cancel ends the wait, and then nothing was opened.
#[laravel::test(app = app)]
async fn a_path_waits_for_a_running_switch_and_can_be_cancelled(app: Application) {
    let state = switchable(&app).await;
    let agent = state.bus.agent().unwrap();
    agent.hold_kind(action::FIREWALL_APPLY);
    let switch = ask_for_strict(&state, "legacy").await;
    agent.wait_for_held_receipt().await;
    let [stays, goes] = [3000, 3001].map(|port| opens(&state, vec![way("legacy", "dev", port)]));
    let (stays, goes) = (stays.await, goes.await);
    stays.waits().await;
    goes.waits().await;
    assert!(state.operation_runs.request(goes.op.id));
    assert_eq!(goes.ends().await.status, Status::Cancelled);
    agent.hold(false);
    state.bus.release_held();
    assert_eq!(switch.ends(&state).await.status, Status::Succeeded);
    let op = stays.ends().await;
    assert_eq!(op.result, Some(json!({"admitted": [3000]})), "{op:?}");
}

/// The node keeps legacy access. What waited is judged by that table: an operator's deny counts for every path that the Operation still
/// opens there, also for one that it opens later. An Operation that never waited goes on as on any legacy node.
#[laravel::test(app = app)]
async fn a_failed_switch_leaves_the_operators_denies(app: Application) {
    let state = switchable(&app).await;
    rule("legacy", "deny", "4000", "10.44.0.12").await;
    snapshot::deliver(&state, "legacy").await.unwrap();
    reverts(&state);
    let switch = queue_strict(&state, "legacy").await;
    let denied = opens(&state, vec![way("legacy", "dev", 4000)]).await;
    let later = [3000, 4000].map(|port| way("legacy", "dev", port));
    let later = opens(&state, later.into()).await;
    let other = opens(&state, vec![way("legacy", "other", 4000)]).await;
    for waiting in [&denied, &later, &other] {
        waiting.waits().await;
    }
    assert_eq!(switch.ends(&state).await.status, Status::Failed);
    for op in [denied.ends().await, later.ends().await] {
        failed(&op, NOT_OPEN, "denies 4000/tcp to 10.44.0.12");
    }
    succeeded(&other.ends().await, "nobody denies it to that node");
    let after = opens(&state, vec![way("legacy", "dev", 4000)]).await;
    succeeded(&after.ends().await, "legacy as ever");
}

/// The address of the upstream is the node's host on record, beside its WireGuard address, and in no zone that a record names.
#[laravel::test(app = app)]
async fn an_operators_deny_counts_for_a_backend_known_by_its_host_alone(app: Application) {
    let state = switchable(&app).await;
    db::sql("UPDATE nodes SET host = '10.0.0.5', lan_ip = NULL WHERE name = 'legacy'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let upstream = "http://10.0.0.5:9000";
    // Publishes the Route while the switch waits for its turn, and answers how both ended.
    let publish = async || {
        let switch = queue_strict(&state, "legacy").await;
        let hub = AppState::clone(&state);
        let published = laravel::task::spawn(async move { publishes(&hub, "dev", upstream).await });
        until_waiting(1).await;
        let switched = switch.ends(&state).await.status;
        (switched, published.await.unwrap())
    };
    reverts(&state);
    for denies in [false, true] {
        if denies {
            rule("legacy", "deny", "9000", "10.44.0.12").await;
            snapshot::deliver(&state, "legacy").await.unwrap();
        }
        let (switched, published) = publish().await;
        assert_eq!(switched, Status::Failed);
        if denies {
            failed(&published, NOT_OPEN, "denies 9000/tcp");
        } else {
            succeeded(&published, "legacy lets it through");
        }
    }
    // Strict access says nothing about an address in no zone.
    let agent = state.bus.agent().unwrap();
    agent.firewall("legacy", |f| f.reverts = None);
    let (switched, published) = publish().await;
    assert_eq!(switched, Status::Succeeded);
    failed(&published, NOT_OPEN, "in which zone");
}

/// Nobody knows from which address a proxy comes to a public one. After a failed switch a deny for some of the upstream's address family can
/// be one for it. One for the other family is none, and the web ports of a public listener stay the operator's choice.
#[laravel::test(app = app)]
async fn an_operators_deny_for_some_counts_for_a_proxy_to_a_public_address(app: Application) {
    let state = switchable(&app).await;
    reverts(&state);
    let publish = async |host: &'static str, upstream: &'static str| {
        db::sql("UPDATE nodes SET host = ?1 WHERE name = 'legacy'")
            .unwrap()
            .bind(host)
            .statement()
            .await
            .unwrap();
        let switch = queue_strict(&state, "legacy").await;
        let hub = AppState::clone(&state);
        let published = laravel::task::spawn(async move { publishes(&hub, "dev", upstream).await });
        until_waiting(1).await;
        assert_eq!(switch.ends(&state).await.status, Status::Failed);
        published.await.unwrap()
    };
    let v4 = ("203.0.113.9", "http://203.0.113.9:9000");
    let v6 = ("2001:db8::9", "http://[2001:db8::9]:9000");
    for (host, upstream) in [v4, v6] {
        succeeded(&publish(host, upstream).await, "nobody denies it");
    }
    let deny = rule("legacy", "deny", "9000", "198.51.100.7").await;
    snapshot::deliver(&state, "legacy").await.unwrap();
    failed(&publish(v4.0, v4.1).await, NOT_OPEN, "denies 9000/tcp");
    succeeded(&publish(v6.0, v6.1).await, "a deny for IPv4 alone");
    db::firewall::delete(deny).await.unwrap();
    rule("legacy", "deny", "9000", "::/0").await;
    snapshot::deliver(&state, "legacy").await.unwrap();
    failed(&publish(v6.0, v6.1).await, NOT_OPEN, "denies 9000/tcp");
    succeeded(&publish(v4.0, v4.1).await, "a deny for IPv6 alone");

    // A listener for everyone.
    rule("legacy", "deny", "443", "198.51.100.7").await;
    snapshot::deliver(&state, "legacy").await.unwrap();
    let switch = queue_strict(&state, "legacy").await;
    let hub = AppState::clone(&state);
    let served = laravel::task::spawn(async move {
        run(&hub, |state| async move {
            let route = draft("legacy", "public", "http://127.0.0.1:9000").await;
            drop(open_route(&state, &route).await?);
            Ok(json!({}))
        })
        .await
    });
    until_waiting(1).await;
    switch.ends(&state).await;
    succeeded(&served.await.unwrap(), "its own public Route");
}

/// An Operation was first and has yet to use its path. The switch comes after it, and its table has the path.
#[laravel::test(app = app)]
async fn a_switch_waits_for_the_order_that_uses_a_path(app: Application) {
    static USED: Notify = Notify::const_new();
    let state = switchable(&app).await;
    let hub = AppState::clone(&state);
    let (sender, using) = tokio::sync::oneshot::channel();
    let first = laravel::task::spawn(async move {
        run(&hub, move |state| async move {
            let admission = open(&state, vec![way("legacy", "dev", 3000)]).await?;
            let used = async {
                sender.send(()).unwrap();
                USED.notified().await;
                // It opens another one there without waiting for the switch, which waits for it.
                drop(open(&state, vec![way("legacy", "dev", 3001)]).await?);
                Ok(())
            };
            during(&state, Some(admission), used).await?;
            // Its turn is over, and the switch comes first now.
            drop(admit_again(&state, &["legacy"]).await?);
            Ok(json!({"admitted": admitted(&state, "legacy", DEV)}))
        })
        .await
    });
    using.await.unwrap();
    let switch = ask_for_strict(&state, "legacy").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let node = db::get_node("legacy").await.unwrap().unwrap();
    assert_eq!(node.firewall.switch, None, "the switch has yet to begin");
    let second = opens(&state, vec![way("legacy", "other", 3002)]).await;
    until(async || {
        let waits = fdb::awaited_switches(second.op.id).await;
        !waits.unwrap().is_empty()
    })
    .await;
    USED.notify_one();
    assert_eq!(switch.ends(&state).await.status, Status::Succeeded);
    let first = first.await.unwrap();
    let both = json!({"admitted": [3000, 3001]});
    assert_eq!(first.result, Some(both), "{first:?}");
    succeeded(&second.ends().await, "after the switch");
}

/// One Operation has its turn before the switch and needs the Route sends of a node. Another one takes those for a path to another port and
/// comes after the switch. It has them no more while it waits: the first one ends, then the switch, and only then the second one opens
/// anything.
#[laravel::test(app = app)]
async fn whoever_waits_for_a_switch_holds_nothing_that_an_admitted_operation_needs(
    app: Application,
) {
    static NEEDS: Notify = Notify::const_new();
    let state = switchable(&app).await;
    let sends = || [Key::new(ResourceKind::RouteSend, "dev")];
    let hub = AppState::clone(&state);
    let (admitted_first, first_is) = tokio::sync::oneshot::channel();
    let first = laravel::task::spawn(async move {
        run(&hub, move |state| async move {
            let admission = open(&state, vec![way("legacy", "dev", 3000)]).await?;
            admitted_first.send(()).unwrap();
            NEEDS.notified().await;
            let _sends = state.locks.claim(sends(), None).await.unwrap();
            assert_eq!(paths().await, [("dev".to_owned(), 3000)]);
            let node = db::get_node("legacy").await.unwrap().unwrap();
            assert_eq!(node.firewall.access, Access::Legacy);
            drop(admission);
            Ok(json!({}))
        })
        .await
    });
    first_is.await.unwrap();
    let switch = ask_for_strict(&state, "legacy").await;
    let hub = AppState::clone(&state);
    let second = laravel::task::spawn(async move {
        run(&hub, move |state| async move {
            let hub = &state;
            let held = unlocked(hub, move || async move {
                let sends = hub.locks.claim(sends(), None).await.unwrap();
                Ok((sends, open(hub, vec![way("legacy", "other", 3001)]).await?))
            });
            let (_sends, _admission) = held.await?;
            Ok(json!({"admitted": admitted(&state, "legacy", OTHER)}))
        })
        .await
    });
    until_waiting(1).await;
    assert!(!state.locks.held(&sends()[0]), "it let go of them");
    NEEDS.notify_one();
    succeeded(&first.await.unwrap(), "the first one");
    assert_eq!(switch.ends(&state).await.status, Status::Succeeded);
    let second = second.await.unwrap();
    assert_eq!(
        second.result,
        Some(json!({"admitted": [3001]})),
        "{second:?}"
    );
}

/// An extension opened its port and orders its exporter later. A switch that came and went in between, for which nobody waited, decides.
#[laravel::test(app = app)]
async fn an_extension_order_is_judged_by_a_switch_since_its_port_was_opened(app: Application) {
    let state = switchable(&app).await;
    for denies in [false, true] {
        let hub = AppState::clone(&state);
        let op = run(&state, move |state| async move {
            drop(open(&state, vec![way("legacy", "dev", 3000)]).await?);
            if denies {
                rule("legacy", "deny", "3000", "10.44.0.12").await;
            }
            let access = if denies {
                Access::Legacy
            } else {
                Access::Strict
            };
            for access in [access, Access::Strict] {
                if let Some(op) = fake::switch(&hub, "legacy", access).await? {
                    let wait = Duration::from_secs(10);
                    let ended = operations::wait_settled(&hub, op.id, wait).await;
                    assert_eq!(ended.unwrap().status, Status::Succeeded);
                }
            }
            drop(before_extension_order(&state, "legacy").await?);
            Ok(json!({}))
        })
        .await;
        if denies {
            failed(&op, NOT_OPEN, "denies 3000/tcp");
        } else {
            succeeded(&op, "its table has the port");
        }
    }
}

/// The two jobs of the tests below, which a restart cuts off.
fn goes_on(state: &AppState, op: &Operation) -> Option<Resumed> {
    if op.kind == kinds::firewall::ACCESS {
        let job: operations::Job = Box::pin(switch::resume(state.clone(), op.clone()));
        return Some(job.into());
    }
    let state = state.clone();
    let job: operations::Job = Box::pin(async move {
        let admission = open(&state, vec![way("legacy", "dev", 4000)]).await?;
        during(&state, Some(admission), async { Ok(json!({})) }).await
    });
    (op.kind == kind::NODE_CONVERGE).then(|| job.into())
}

fn again(state: &AppState) -> AppState {
    AppState {
        locks: crate::locks::Locks::default(),
        operation_runs: Arc::default(),
        firewall_attempts: snapshot::Attempts::default(),
        ..state.clone()
    }
}

/// The Hub starts again while a path waits for a switch that the node has yet to settle. It waits on, and the table that comes out of it
/// still decides: that it waited is on record.
async fn waits_over_a_restart(app: Application, reverted: bool) {
    let state = switchable(&app).await;
    rule("legacy", "deny", "4000", "10.44.0.12").await;
    snapshot::deliver(&state, "legacy").await.unwrap();
    let agent = state.bus.agent().unwrap();
    if reverted {
        reverts(&state);
    }
    agent.hold_kind(action::FIREWALL_APPLY);
    let _switch = ask_for_strict(&state, "legacy").await;
    agent.wait_for_held_receipt().await;
    let node = db::get_node("legacy").await.unwrap().unwrap();
    let switched = node.firewall.switch.unwrap().operation;
    // What the Hub before the restart had on record of the one that waits.
    let op = operations::record("dev", kind::NODE_CONVERGE, json!({})).await;
    let op = op.unwrap();
    let node = db::get_node("legacy").await.unwrap().unwrap();
    fdb::await_switch(op.id, node.id).await.unwrap();
    agent.firewall("legacy", |f| f.busy = true);

    let hub = again(&state);
    operations::resume(&hub, goes_on).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let open = db::get_operation(op.id).await.unwrap().unwrap();
    assert_eq!(open.status, Status::Running, "{open:?}");
    assert_eq!(paths().await, []);

    agent.firewall("legacy", |f| f.busy = false);
    agent.hold(false);
    let report = crate::firewall::fake::report(&hub, "legacy");
    crate::presence::test_report(&hub, report, chrono::Utc::now())
        .await
        .unwrap();
    for id in [switched, op.id] {
        let ended = operations::wait_settled(&hub, id, Duration::from_secs(10)).await;
        ended.unwrap();
    }
    let op = db::get_operation(op.id).await.unwrap().unwrap();
    failed(&op, NOT_OPEN, "denies 4000/tcp to 10.44.0.12");
    let node = db::get_node("legacy").await.unwrap().unwrap();
    assert_eq!(node.firewall.access == Access::Strict, !reverted);
}

#[laravel::test(app = app)]
async fn a_restart_does_not_end_the_wait_for_a_switch(app: Application) {
    waits_over_a_restart(app, false).await;
}

#[laravel::test(app = app)]
async fn a_restart_does_not_end_the_wait_for_a_switch_that_fails(app: Application) {
    waits_over_a_restart(app, true).await;
}

/// The Hub starts again while a job is between two orders that use its paths. It has them before anybody can ask for a switch.
#[laravel::test(app = app)]
async fn a_restart_gives_a_job_its_admission_back(app: Application) {
    let state = switchable(&app).await;
    let op = operations::record("dev", kind::NODE_CONVERGE, json!({})).await;
    let op = op.unwrap();
    let node = db::get_node("legacy").await.unwrap().unwrap();
    let nodes = json!([node.id.to_string()]);
    let now = chrono::Utc::now();
    // Of a part of the job, as a relocation has several. Another one ended.
    for (step, value) in [
        ("instance-1.firewall.admitted", &nodes),
        ("instance-1.firewall.admitted.ended", &json!(null)),
        ("firewall.admitted", &nodes),
    ] {
        db::put_operation_step(op.id, step, value, now)
            .await
            .unwrap();
    }
    static ON: Notify = Notify::const_new();
    let resumable = |state: &AppState, op: &Operation| {
        let state = state.clone();
        let job: operations::Job = Box::pin(async move {
            ON.notified().await;
            let admission = open(&state, vec![way("legacy", "dev", 3000)]).await?;
            during(&state, Some(admission), async { Ok(json!({})) }).await?;
            drop(admit_again(&state, &["legacy"]).await?);
            Ok(json!({"admitted": admitted(&state, "legacy", DEV)}))
        });
        (op.kind == kind::NODE_CONVERGE).then(|| job.into())
    };
    let hub = again(&state);
    operations::resume(&hub, resumable).await.unwrap();
    let switch = ask_for_strict(&hub, "legacy").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let node = db::get_node("legacy").await.unwrap().unwrap();
    assert_eq!(node.firewall.switch, None, "the job comes first");
    ON.notify_one();
    assert_eq!(switch.ends(&hub).await.status, Status::Succeeded);
    let ended = operations::wait_settled(&hub, op.id, Duration::from_secs(10)).await;
    let ended = ended.unwrap();
    assert_eq!(ended.result, Some(json!({"admitted": [3000]})), "{ended:?}");
}
