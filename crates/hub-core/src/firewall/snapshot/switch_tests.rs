use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use laravel::Application;
use orbit_proto::firewall::switch::Progress;

use super::super::tests::{
    adds, app, ended, held, lose_answer, numbered, orders, reports, restarted, revision,
};
use super::*;
use crate::db::Status;
use crate::firewall::fake::{self, Node, announce_access};
use crate::operations::{Job, Resumed};
use crate::presence;

/// A node whose agent says which access it confirmed.
fn telling() -> Node {
    Node {
        tells_access: true,
        ..Node::default()
    }
}

/// A connected node that can be switched, on the first snapshot of this Hub.
async fn node(state: &AppState, name: &str) {
    db::insert_node(name, "10.0.0.5", &[], Utc::now())
        .await
        .unwrap();
    db::set_nats_key(name, &format!("fixture-{name}"))
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    agent.keep_firewall(name, telling());
    announce_access(state, name);
    presence::test_come_online(state, name, Utc::now())
        .await
        .unwrap();
    deliver(state, name).await.unwrap();
    reports(state, name).await;
}

/// Reads or changes what `n1` keeps.
fn on<T>(state: &AppState, with: impl FnOnce(&mut Node) -> T) -> T {
    state.bus.agent().unwrap().firewall("n1", with)
}

fn applied(state: &AppState) -> Option<Applied> {
    on(state, |f| f.applied())
}

async fn access() -> Access {
    numbered("n1").await.access
}

/// The Operation once it is over.
async fn over(operation: &Operation) -> Operation {
    for _ in 0..500 {
        let now = db::get_operation(operation.id).await.unwrap().unwrap();
        if !now.status.is_open() {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the switch is still open");
}

async fn is_running(operation: &Operation) -> bool {
    let now = db::get_operation(operation.id).await.unwrap().unwrap();
    now.status == Status::Running
}

/// Switches `n1` and waits for the end.
async fn switched_to(state: &AppState, access: Access) -> Operation {
    let started = start(state, "n1", access).await.unwrap();
    over(&started.expect("the node has the other access")).await
}

/// Starts a switch whose answer the node holds back once it carried the order out.
async fn unanswered(state: &AppState, access: Access) -> Operation {
    let agent = state.bus.agent().unwrap();
    agent.hold_kind(action::FIREWALL_APPLY);
    let operation = start(state, "n1", access).await.unwrap().unwrap();
    agent.wait_for_held_receipt().await;
    agent.hold(false);
    operation
}

/// The snapshot of the last order.
fn last_sent(state: &AppState) -> Snapshot {
    let runs = state.bus.agent().unwrap().runs();
    let run = runs
        .iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY)
        .unwrap();
    serde_json::from_value(run.params["snapshot"].clone()).unwrap()
}

/// The orders that switch the access.
fn switches(state: &AppState) -> usize {
    let runs = state.bus.agent().unwrap().runs();
    let switches = |params: &serde_json::Value| params["switch"].is_string();
    let runs = runs.iter().filter(|run| switches(&run.params));
    runs.count()
}

fn resumable(state: &AppState, operation: &Operation) -> Option<Resumed> {
    (operation.kind == kinds::firewall::ACCESS).then(|| {
        let job: Job = Box::pin(resume(state.clone(), operation.clone()));
        job.into()
    })
}

/// The Hub starts again, with the same records, and resumes what ran.
async fn restarts(state: &AppState) -> AppState {
    let state = AppState {
        operation_runs: Arc::default(),
        ..restarted(state)
    };
    operations::resume(&state, resumable).await.unwrap();
    state
}

/// Puts back what a backup had on record of `n1`.
async fn restores(backup: &fdb::Numbered) {
    let access = match backup.access {
        Access::Legacy => "legacy",
        Access::Strict => "strict",
    };
    let wanted = backup.wanted.unwrap();
    let revision = i64::try_from(wanted.revision).unwrap();
    db::sql(
        "UPDATE nodes SET firewall_access = ?1, firewall_revision = ?2, firewall_digest = ?3, firewall_highest = ?2,
             firewall_switch = NULL WHERE name = 'n1'",
    )
    .unwrap()
    .bind(access)
    .bind(revision)
    .bind(wanted.digest.to_string())
    .statement()
    .await
    .unwrap();
    db::sql("DELETE FROM firewall_revisions WHERE revision >= ?1")
        .unwrap()
        .bind(revision)
        .statement()
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn strict_and_back(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    node(state, "n2").await;
    let other = numbered("n2").await;
    for (round, wanted) in [Access::Strict, Access::Legacy].into_iter().enumerate() {
        let before = revision("n1").await;
        let ended = switched_to(state, wanted).await;
        assert_eq!(ended.status, Status::Succeeded, "{:?}", ended.error);
        assert_eq!(
            ended.result.unwrap(),
            json!({"access": wanted, "revision": before + 1})
        );
        let row = numbered("n1").await;
        assert_eq!((row.access, row.switch.clone()), (wanted, None));
        assert_eq!(row.wanted, applied(state), "what it confirmed");
        assert_eq!(on(state, |f| f.access()), wanted);
        // Nothing follows: neither for the node, which has it, nor for one that asks for it again.
        let sent = orders(state);
        deliver(state, "n1").await.unwrap();
        reports(state, "n1").await;
        crate::firewall::exposures::refresh(state).await;
        assert!(start(state, "n1", wanted).await.unwrap().is_none());
        assert_eq!((orders(state), switches(state)), (sent, round + 1));

        // An ordinary snapshot carries the access that is confirmed.
        held(state, "n1", "deny", &format!("{}", 25 + round)).await;
        assert_eq!(last_sent(state).access, Some(wanted));
        assert_eq!(access().await, wanted);
    }
    assert_eq!(numbered("n2").await, other, "no other node got a number");
}

/// What changed while the node was away reaches it with its first report, and it stays strict.
#[laravel::test(app = app)]
async fn a_strict_node_gets_its_current_snapshot_when_it_returns(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    switched_to(state, Access::Strict).await;
    presence::test_go_offline(state, "n1", Utc::now()).await;
    let lan = [192, 168, 6, 10].into();
    db::node_settings::set_lan_ip("n1", Some(lan))
        .await
        .unwrap();
    let hub = restarted(state);
    presence::test_come_online(&hub, "n1", Utc::now())
        .await
        .unwrap();
    reports(&hub, "n1").await;
    let sent = last_sent(state);
    assert_eq!(
        (sent.access, sent.lan_address),
        (Some(Access::Strict), Some(lan))
    );
    assert_eq!(numbered("n1").await.wanted, applied(state));
    assert_eq!((access().await, switches(state)), (Access::Strict, 1));
}

#[laravel::test(app = app)]
async fn an_unconfirmed_switch_keeps_legacy_and_fails_with_the_reason(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let before = (numbered("n1").await.wanted, applied(state));
    // Another build of the agent may leave a secret in it.
    on(state, |f| {
        f.reverts = Some((
            "firewall.unconfirmed",
            "no answer within 20 seconds: password=synthetic-pass-7f3a",
        ));
    });
    let ended = switched_to(state, Access::Strict).await;
    assert_eq!(ended.status, Status::Failed);
    assert_eq!(ended.error_code.as_deref(), Some("firewall.unconfirmed"));
    let error = ended.error.unwrap();
    assert!(error.contains("no answer within 20 seconds"), "{error}");
    assert!(!error.contains("synthetic-pass-7f3a"), "{error}");
    assert_eq!(
        ended.result.unwrap(),
        json!({"access": "legacy", "requested": "strict"})
    );
    let row = numbered("n1").await;
    assert_eq!(
        (row.access, row.switch, row.conflict),
        (Access::Legacy, None, false)
    );
    assert_eq!((row.wanted, applied(state)), before);
}

#[laravel::test(app = app)]
async fn a_recovery_step_holds_no_secret_of_the_node(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    on(state, |f| {
        f.reverts = Some((
            "firewall.unconfirmed",
            "dial nats://agent:synthetic-pass-7f3a@192.0.2.1:4222 failed",
        ));
    });
    let operation = unanswered(state, Access::Strict).await;
    // The step is written before the job reads it.
    let queue = async {
        let open = numbered("n1").await.switch.unwrap();
        let state = restarted(state);
        let queue = Queue::enter(&state, "n1").await.unwrap();
        let report = queue.ask().await.unwrap();
        queue.settle_switch(&open, &report).await.unwrap();
    };
    queue.await;
    let step = db::operation_step(operation.id, "firewall.switched")
        .await
        .unwrap()
        .unwrap();
    let text = step.result.to_string();
    assert!(
        text.contains("firewall.unconfirmed") && text.contains("dial "),
        "{text}"
    );
    assert!(!text.contains("synthetic-pass-7f3a"), "{text}");
    lose_answer(state);
    assert_eq!(over(&operation).await.status, Status::Failed);
}

#[laravel::test(app = app)]
async fn an_ordinary_snapshot_during_or_after_a_failed_switch_carries_legacy(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    on(state, |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"))
    });
    let operation = unanswered(state, Access::Strict).await;
    let candidate = last_sent(state);
    assert_eq!(candidate.access, Some(Access::Strict));
    // The row says what is confirmed, and another sender waits for its turn.
    assert_eq!(access().await, Access::Legacy);
    let hub = state.clone();
    let during = laravel::task::spawn(async move {
        operations::send_action(&hub, "n1", action::NODE_CONVERGE, json!({"roles": []})).await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!during.is_finished());
    lose_answer(state);
    during.await.unwrap().unwrap();
    let runs = state.bus.agent().unwrap().runs();
    let converge = runs
        .iter()
        .rfind(|run| run.kind == action::NODE_CONVERGE)
        .unwrap();
    assert_eq!(converge.params["firewall_snapshot"]["access"], "legacy");
    assert_eq!(over(&operation).await.status, Status::Failed);

    // The next one gets a number of its own, though the node never kept that of the switch.
    held(state, "n1", "deny", "25").await;
    let next = last_sent(state);
    assert_eq!(next.access, Some(Access::Legacy));
    assert_eq!(next.revision, candidate.revision + 1);
}

#[laravel::test(app = app)]
async fn a_failed_return_to_legacy_reports_strict(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    switched_to(state, Access::Strict).await;
    on(state, |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"))
    });
    let ended = switched_to(state, Access::Legacy).await;
    assert_eq!(ended.status, Status::Failed);
    assert_eq!(
        ended.result.unwrap(),
        json!({"access": "strict", "requested": "legacy"})
    );
    assert_eq!(
        (access().await, on(state, |f| f.access())),
        (Access::Strict, Access::Strict)
    );
    held(state, "n1", "deny", "25").await;
    assert_eq!(last_sent(state).access, Some(Access::Strict));
}

#[laravel::test(app = app)]
async fn a_rule_change_and_a_switch_never_overlap_and_no_other_node_gets_a_number(
    app: Application,
) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    node(state, "n2").await;
    let other = numbered("n2").await;
    let added = adds("n1", "deny", "25").await;
    let row = numbered("n1").await;
    let refused = start(state, "n1", Access::Strict).await.unwrap_err();
    assert_eq!(refused.code(), "operation.target_busy");
    assert_eq!(numbered("n1").await, row, "nothing is reserved");
    change(state, "n1", &added).await.unwrap();
    ended(&added).await;

    let operation = unanswered(state, Access::Strict).await;
    assert!(fdb::change_running("n1").await.unwrap());
    assert!(!fdb::change_running("n2").await.unwrap());
    // The other node takes changes meanwhile.
    deliver(state, "n2").await.unwrap();
    assert_eq!(numbered("n2").await, other);
    lose_answer(state);
    assert_eq!(over(&operation).await.status, Status::Succeeded);
    assert!(!fdb::change_running("n1").await.unwrap());
    assert_eq!(numbered("n2").await, other);
}

/// The node kept the switch, and the Hub restarts before it hears of it. Its cached report is from before, or there is none.
#[laravel::test(app = app)]
async fn a_restart_settles_a_kept_switch_from_a_fresh_list_and_never_sends_it_again(
    app: Application,
) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    for (round, (wanted, absent)) in [
        (Access::Strict, false),
        (Access::Legacy, false),
        (Access::Strict, true),
        (Access::Legacy, true),
    ]
    .into_iter()
    .enumerate()
    {
        reports(state, "n1").await;
        let operation = unanswered(state, wanted).await;
        let candidate = applied(state).unwrap();
        let sent = orders(state);
        if absent {
            state.node_states.forget("n1");
            announce_access(state, "n1");
        }
        let cached = state.node_states.latest("n1");
        assert_eq!(cached.is_none(), absent);
        let cached = cached.and_then(|report| report.firewall?.applied);
        assert_ne!(cached, Some(candidate), "it is from before");

        let hub = restarts(state).await;
        let ended = over(&operation).await;
        assert_eq!(ended.status, Status::Succeeded, "{:?}", ended.error);
        let row = numbered("n1").await;
        assert_eq!((row.access, row.wanted), (wanted, Some(candidate)));
        // Every sender goes by what the node just answered, not by the cached report.
        deliver(&hub, "n1").await.unwrap();
        overrule(&hub, "n1").await.unwrap();
        crate::firewall::exposures::refresh(&hub).await;
        let queue = Queue::enter(&hub, "n1").await.unwrap();
        queue.catch_up().await.unwrap();
        drop(queue);
        assert_eq!((orders(state), switches(state)), (sent, round + 1));
        assert_eq!(applied(state), Some(candidate));
        lose_answer(state);
    }
}

/// Each report below leaves something out or contradicts itself. None settles the switch, and nothing else goes to the node.
#[laravel::test(app = app)]
async fn a_report_without_whole_evidence_keeps_the_switch_open_and_blocks_delivery(
    app: Application,
) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let former = on(state, |f| f.held.clone()).unwrap();
    let operation = unanswered(state, Access::Strict).await;
    let kept = on(state, |f| f.clone());
    let progress = kept.switch.clone().unwrap();
    let candidate = kept.held.clone().unwrap();
    let told = |change: &dyn Fn(&mut Progress)| {
        let mut told = progress.clone();
        change(&mut told);
        Some(told)
    };
    let reverted = |told: &mut Progress| {
        told.phase = Phase::Reverted;
        told.failure = Some(Failure {
            code: "firewall.unconfirmed".into(),
            reason: "no answer".into(),
        });
    };
    let mut foreign = candidate.clone();
    foreign.exposures.clear();
    foreign.lan_address = Some([192, 0, 2, 9].into());
    let with = |held: Option<&Snapshot>, switch: Option<Progress>| Node {
        held: held.cloned(),
        switch,
        ..kept.clone()
    };
    let unclear = [
        ("no progress", with(Some(&candidate), None)),
        ("no progress, and the former one", with(Some(&former), None)),
        ("no snapshot", with(None, Some(progress.clone()))),
        (
            "another digest",
            with(Some(&foreign), Some(progress.clone())),
        ),
        (
            "kept, and holds the former one",
            with(Some(&former), Some(progress.clone())),
        ),
        (
            "put back, and holds the new one",
            with(Some(&candidate), told(&reverted)),
        ),
        (
            "put back for no reason",
            with(Some(&former), told(&|told| told.phase = Phase::Reverted)),
        ),
        (
            "waits",
            with(Some(&former), told(&|told| told.phase = Phase::Pending)),
        ),
        (
            "another order kept it",
            with(
                Some(&candidate),
                told(&|told| told.order = "firewall-switch-other".into()),
            ),
        ),
        (
            "another order was put back",
            with(
                Some(&former),
                told(&|told| {
                    reverted(told);
                    told.order = "firewall-switch-other".into();
                }),
            ),
        ),
        (
            "another number of the order",
            with(Some(&candidate), told(&|told| told.candidate.revision += 1)),
        ),
        (
            "another change has its turn",
            Node {
                busy: true,
                ..kept.clone()
            },
        ),
        (
            "a table waits",
            Node {
                pending: true,
                ..kept.clone()
            },
        ),
    ];
    on(state, |f| *f = unclear[0].1.clone());
    lose_answer(state);
    let sent = orders(state);
    let row = async || numbered("n1").await;
    for (why, says) in unclear {
        on(state, |f| *f = says.clone());
        // Its queue is free, so each of these is a try.
        reports(state, "n1").await;
        assert_eq!(
            deliver(state, "n1").await.unwrap_err().code(),
            UNSETTLED,
            "{why}"
        );
        let carried = beside(state, "n1", action::NODE_CONVERGE).await;
        assert_eq!(carried.err().unwrap().code(), UNSETTLED, "{why}");
        assert_eq!(
            overrule(state, "n1").await.unwrap_err().code(),
            UNSETTLED,
            "{why}"
        );
        let busy = start(state, "n1", Access::Strict).await.unwrap_err();
        assert_eq!(busy.code(), "operation.target_busy", "{why}");
        let row = row().await;
        assert!(
            row.switch.is_some() && row.access == Access::Legacy,
            "{why}"
        );
        let record = db::get_node("n1").await.unwrap().unwrap();
        assert!(!current(state, &record).await.unwrap(), "{why}");
        assert!(is_running(&operation).await, "{why}");
        assert_eq!(orders(state), sent, "{why}");
    }
    // The whole of it settles the switch.
    on(state, |f| *f = kept.clone());
    reports(state, "n1").await;
    assert_eq!(over(&operation).await.status, Status::Succeeded);
    assert_eq!((access().await, orders(state)), (Access::Strict, sent));
}

/// The order never ran: the Hub stopped before it, the node's journal fenced it, or the node had no turn for it.
#[laravel::test(app = app)]
async fn a_switch_whose_order_never_ran_is_taken_back(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let former = on(state, |f| f.clone());
    for (why, code) in [
        ("unsent", interrupt::CODE),
        ("fenced", interrupt::CODE),
        ("no turn", "firewall.busy"),
    ] {
        let sent = switches(state);
        if why == "no turn" {
            on(state, |f| {
                f.never_begins = Some("firewall.busy");
                f.busy = true;
            });
            let operation = start(state, "n1", Access::Strict).await;
            // It is busy already, so nothing is even reserved.
            assert_eq!(operation.unwrap_err().code(), "firewall.busy");
            on(state, |f| f.busy = false);
            let ended = switched_to(state, Access::Strict).await;
            assert_eq!(ended.error_code.as_deref(), Some(code), "{why}");
        } else {
            let operation = unanswered(state, Access::Strict).await;
            on(state, |f| *f = former.clone());
            let open = numbered("n1").await.switch.unwrap();
            if why == "unsent" {
                let unsent = Switch {
                    sent: false,
                    ..*open
                };
                db::sql("UPDATE nodes SET firewall_switch = ?1 WHERE name = 'n1'")
                    .unwrap()
                    .bind(serde_json::to_string(&unsent).unwrap())
                    .statement()
                    .await
                    .unwrap();
            } else {
                // An order that ended is none that never ran.
                on(state, |f| f.cancels = Some(CancelOrderReply::Finished));
                let hub = restarted(state);
                assert_eq!(deliver(&hub, "n1").await.unwrap_err().code(), UNSETTLED);
                on(state, |f| f.cancels = Some(CancelOrderReply::Fenced));
            }
            restarts(state).await;
            let ended = over(&operation).await;
            assert_eq!(ended.error_code.as_deref(), Some(code), "{why}");
            assert_eq!(switches(state), sent + 1, "{why}");
            lose_answer(state);
        }
        let row = numbered("n1").await;
        assert_eq!((row.access, row.switch), (Access::Legacy, None), "{why}");
        assert_eq!(applied(state), row.wanted, "{why}");
        on(state, |f| *f = former.clone());
    }
}

#[laravel::test(app = app)]
async fn a_restart_before_the_node_confirmed_retires_the_number_for_good(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let former = on(state, |f| f.clone());
    let operation = unanswered(state, Access::Strict).await;
    let candidate = last_sent(state).applied();
    let progress = on(state, |f| f.switch.clone().unwrap());
    // The node still waits for the Hub.
    on(state, |f| {
        *f = Node {
            switch: Some(Progress {
                phase: Phase::Pending,
                ..progress.clone()
            }),
            pending: true,
            ..former.clone()
        }
    });
    let hub = restarts(state).await;
    assert!(
        fdb::issued("n1", candidate).await.unwrap(),
        "after the restart too"
    );
    let mut other = candidate;
    other.revision += 1;
    assert!(!fdb::issued("n1", other).await.unwrap());
    assert!(is_running(&operation).await);

    // It goes back before the Hub's answer arrives.
    on(state, |f| {
        f.pending = false;
        f.switch = Some(Progress {
            phase: Phase::Reverted,
            failure: Some(Failure {
                code: "firewall.unconfirmed".into(),
                reason: "no answer".into(),
            }),
            ..progress
        });
    });
    reports(&hub, "n1").await;
    let ended = over(&operation).await;
    assert_eq!(ended.error_code.as_deref(), Some("firewall.unconfirmed"));
    assert!(
        !fdb::issued("n1", candidate).await.unwrap(),
        "nobody confirms it now"
    );
    let hub = restarted(&hub);
    held(&hub, "n1", "deny", "25").await;
    assert_eq!(revision("n1").await, candidate.revision + 1);
    // The next switch counts on from there as well.
    let ended = switched_to(&hub, Access::Strict).await;
    assert_eq!(ended.result.unwrap()["revision"], candidate.revision + 2);
    assert!(!fdb::issued("n1", candidate).await.unwrap());
}

/// The backup is from before the node became strict.
#[laravel::test(app = app)]
async fn a_restored_legacy_backup_takes_over_the_strict_access_the_node_confirmed(
    app: Application,
) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let backup = numbered("n1").await;
    switched_to(state, Access::Strict).await;
    let strict = on(state, |f| f.clone());
    for by in ["catch-up", "converge", "operator", "rule"] {
        on(state, |f| *f = strict.clone());
        restores(&backup).await;
        // The cached report is from before the switch as well.
        let hub = restarted(state);
        let sent = orders(state);
        match by {
            "catch-up" => {
                let queue = Queue::enter(&hub, "n1").await.unwrap();
                queue.catch_up().await.unwrap();
            }
            "converge" => {
                let carried = beside(&hub, "n1", action::NODE_CONVERGE).await.unwrap();
                assert!(carried.is_none());
            }
            "rule" => {
                let added = adds("n1", "deny", "25").await;
                change(&hub, "n1", &added).await.unwrap_err();
                ended(&added).await;
                fdb::delete(added.rule).await.unwrap();
            }
            _ => {}
        }
        if by != "operator" {
            let row = numbered("n1").await;
            assert_eq!((row.access, row.conflict), (Access::Strict, true), "{by}");
            assert_eq!(orders(state), sent, "{by}");
        }
        // The operator's converge puts the Hub's records in place, with the access of the node.
        overrule(&hub, "n1").await.unwrap();
        assert_eq!(last_sent(state).access, Some(Access::Strict), "{by}");
        assert!(last_sent(state).revision > strict.applied().unwrap().revision);
        let row = numbered("n1").await;
        assert_eq!((row.access, row.conflict), (Access::Strict, false), "{by}");
        assert_eq!(row.wanted, applied(state), "{by}");
    }
}

/// While somebody takes strict access away on purpose, the strict access that the node still has is no news.
#[laravel::test(app = app)]
async fn a_running_return_to_legacy_is_not_undone_by_what_the_node_had(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    switched_to(state, Access::Strict).await;
    let strict = on(state, |f| f.clone());
    let operation = unanswered(state, Access::Legacy).await;
    let after = on(state, |f| f.clone());
    on(state, |f| {
        *f = Node {
            busy: true,
            ..strict.clone()
        }
    });
    let hub = restarts(state).await;
    let open = numbered("n1").await;
    assert_eq!(open.switch.unwrap().access, Access::Legacy);
    assert_eq!(deliver(&hub, "n1").await.unwrap_err().code(), UNSETTLED);
    on(state, |f| *f = after);
    reports(&hub, "n1").await;
    assert_eq!(over(&operation).await.status, Status::Succeeded);
    assert_eq!(access().await, Access::Legacy);
    lose_answer(state);
}

/// The backup is from the time when the node was strict.
#[laravel::test(app = app)]
async fn a_restored_strict_backup_never_makes_a_newer_legacy_node_strict(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    switched_to(state, Access::Strict).await;
    let backup = numbered("n1").await;
    let was_strict = on(state, |f| f.clone());
    switched_to(state, Access::Legacy).await;
    let legacy = applied(state).unwrap();
    restores(&backup).await;
    let hub = restarted(state);
    let sent = orders(state);
    reports(&hub, "n1").await;
    let skipped = deliver(&hub, "n1").await.unwrap();
    assert_eq!(skipped["skipped"], REVISION_CONFLICT);
    let row = numbered("n1").await;
    assert_eq!((row.access, row.conflict), (Access::Legacy, true));
    assert_eq!((orders(state), applied(state)), (sent, Some(legacy)));
    // An operator's converge does not either. Only a switch does.
    overrule(&hub, "n1").await.unwrap();
    assert_eq!(last_sent(state).access, Some(Access::Legacy));
    assert!(last_sent(state).revision > legacy.revision);
    switched_to(&hub, Access::Strict).await;
    assert_eq!(on(state, |f| f.access()), Access::Strict);

    // A node that lost what it was sent, and holds an older legacy snapshot, is still to be strict.
    let older = Snapshot {
        access: Some(Access::Legacy),
        revision: 1,
        ..was_strict.held.unwrap()
    };
    on(state, |f| f.held = Some(older));
    deliver(&hub, "n1").await.unwrap();
    assert_eq!(on(state, |f| f.access()), Access::Strict);
    assert_eq!(access().await, Access::Strict);
}

/// An agent from before this one renders strict access and says nothing about it.
#[laravel::test(app = app)]
async fn an_earlier_agent_gets_a_legacy_snapshot_only_on_evidence_that_it_is_legacy(
    app: Application,
) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let known = |tells: bool| {
        let mut capabilities = vec![
            FIREWALL_SNAPSHOT_CAPABILITY.to_owned(),
            FIREWALL_STRICT_CAPABILITY.to_owned(),
        ];
        capabilities.extend(tells.then(|| FIREWALL_ACCESS_CAPABILITY.to_owned()));
        state.node_states.record_known_roles(
            "n1",
            orbit_proto::state::KnownRoles {
                capabilities,
                ..Default::default()
            },
        );
    };
    known(false);
    on(state, |f| f.tells_access = false);
    // What it holds is what this Hub gave out as legacy, now and before.
    let before = on(state, |f| f.clone());
    held(state, "n1", "deny", "25").await;
    on(state, |f| *f = before);
    deliver(state, "n1").await.unwrap();
    assert_eq!(applied(state), numbered("n1").await.wanted);
    let good = on(state, |f| f.clone());
    let row = numbered("n1").await;
    let sent = orders(state);

    // It wants a number that the node lacks, so each of these would send one.
    fdb::lan_changed(fdb::Lan::Node("n1")).await.unwrap();
    let rule = adds("n1", "deny", "26").await;
    ended(&rule).await;
    db::sql("UPDATE firewall_rules SET held = 1")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let mut foreign = good.held.clone().unwrap();
    foreign.revision -= 1;
    foreign.rules.clear();
    foreign.cluster_lan.clear();
    foreign.transport_ports.wireguard = std::num::NonZeroU16::new(41_000);
    let refused = [
        (
            "missing",
            Node {
                held: None,
                before: good.held.clone().unwrap().rules,
                ..good.clone()
            },
        ),
        (
            "foreign",
            Node {
                held: Some(foreign),
                ..good.clone()
            },
        ),
        (
            "busy",
            Node {
                busy: true,
                ..good.clone()
            },
        ),
        (
            "pending",
            Node {
                pending: true,
                ..good.clone()
            },
        ),
        ("upgraded", good.clone()),
    ];
    for (why, says) in refused {
        known(why == "upgraded");
        on(state, |f| *f = says);
        db::sql("UPDATE nodes SET firewall_conflict = 0")
            .unwrap()
            .statement()
            .await
            .unwrap();
        match deliver(state, "n1").await {
            Err(error) => assert_eq!(error.code(), UNKNOWN, "{why}"),
            // Its rules contradict the records, so an operator decides.
            Ok(skipped) => assert_eq!(
                (why, &skipped["skipped"]),
                ("missing", &json!(REVISION_CONFLICT))
            ),
        }
        let carried = beside(state, "n1", action::NODE_CONVERGE).await;
        assert!(
            carried.unwrap().is_none(),
            "{why}: an order about something else goes on"
        );
        assert_eq!(
            (orders(state), numbered("n1").await.wanted),
            (sent, row.wanted),
            "{why}"
        );
    }

    // A conflict stands, and what matches takes nothing of it away, not for an operator either.
    known(false);
    on(state, |f| *f = good.clone());
    fdb::set_conflict("n1").await.unwrap();
    let skipped = deliver(state, "n1").await.unwrap();
    assert_eq!(skipped["skipped"], REVISION_CONFLICT);
    assert_eq!(overrule(state, "n1").await.unwrap_err().code(), UNKNOWN);
    assert!(numbered("n1").await.conflict);
    assert_eq!(orders(state), sent);
    // The updated agent says what it is, and an operator goes on from there.
    known(true);
    on(state, |f| f.tells_access = true);
    overrule(state, "n1").await.unwrap();
    assert!(!numbered("n1").await.conflict);
    assert_eq!(orders(state), sent + 1);

    // One that lost its record of being strict is never sent a legacy table by an agent that renders no other.
    switched_to(state, Access::Strict).await;
    let (sent, strict) = (orders(state), applied(state));
    fake::announce(state, "n1");
    assert_eq!(deliver(state, "n1").await.unwrap_err().code(), UNKNOWN);
    assert_eq!((orders(state), applied(state)), (sent, strict));
}

#[laravel::test(app = app)]
async fn only_a_node_that_can_be_switched_is(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let refusal = async |access| {
        let refused = start(state, "n1", access).await.unwrap_err();
        assert!(numbered("n1").await.switch.is_none());
        assert!(!fdb::change_running("n1").await.unwrap());
        refused.code().to_owned()
    };
    fake::announce(state, "n1");
    assert_eq!(refusal(Access::Strict).await, UNSUPPORTED);
    announce_access(state, "n1");
    // `ufw` decides there.
    let mut report = fake::report(state, "n1");
    report.firewall.as_mut().unwrap().mode = PolicyMode::Coexist;
    presence::test_report(state, report, Utc::now())
        .await
        .unwrap();
    assert_eq!(refusal(Access::Strict).await, UNAVAILABLE);
    reports(state, "n1").await;
    presence::test_go_offline(state, "n1", Utc::now()).await;
    assert_eq!(refusal(Access::Strict).await, "node.offline");
    presence::test_come_online(state, "n1", Utc::now())
        .await
        .unwrap();
    // It holds something this Hub never sent it.
    let held = on(state, |f| f.held.clone());
    on(state, |f| f.held.as_mut().unwrap().revision = 40);
    assert_eq!(refusal(Access::Strict).await, REVISION_CONFLICT);
    on(state, |f| f.held = held);
    overrule(state, "n1").await.unwrap();
    assert_eq!(
        switched_to(state, Access::Strict).await.status,
        Status::Succeeded
    );
}

/// The records of the LAN change, and an address is freed, while the node confirms a switch built from the former ones.
#[laravel::test(app = app)]
async fn a_switch_takes_no_mark_away_and_its_addresses_stay_taken(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let operation = unanswered(state, Access::Strict).await;
    let admin = std::net::IpAddr::V4(crate::testing::SERVING_IP);
    let open = numbered("n1").await.switch.unwrap();
    assert!(open.candidate.sources.unwrap().contains(&admin));
    // As soon as it is strict it lets that address in as the node that has it now.
    let waiting = async || {
        db::address_waits::waiting(&admin.to_string(), "another")
            .await
            .unwrap()
    };
    assert_eq!(waiting().await, ["n1"]);
    fdb::lan_changed(fdb::Lan::Node("n1")).await.unwrap();
    db::sql("UPDATE nodes SET firewall_stale = 1 WHERE name = 'n1'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let hub = restarted(state);
    let queue = Queue::enter(&hub, "n1").await.unwrap();
    let report = queue.ask().await.unwrap();
    let open = numbered("n1").await.switch.unwrap();
    queue.settle_switch(&open, &report).await.unwrap();
    drop(queue);
    let row = numbered("n1").await;
    assert!(row.stale && row.access == Access::Strict);
    assert_eq!(waiting().await, ["n1"]);
    lose_answer(state);
    assert_eq!(over(&operation).await.status, Status::Succeeded);
}

/// Nobody could settle the switch, and somebody cancelled its Operation. A new one takes its place.
#[laravel::test(app = app)]
async fn a_new_switch_takes_the_place_of_an_open_one_whose_operation_is_over(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let former = on(state, |f| f.clone());
    let operation = unanswered(state, Access::Strict).await;
    let candidate = last_sent(state).applied();
    on(state, |f| *f = former);
    lose_answer(state);
    while state.locks.try_claim([Queue::key("n1")]).is_err() {
        tokio::task::yield_now().await;
    }
    assert!(state.operation_runs.request(operation.id));
    assert_eq!(over(&operation).await.status, Status::Cancelled);
    assert!(numbered("n1").await.switch.is_some_and(|open| open.sent));
    assert_eq!(deliver(state, "n1").await.unwrap_err().code(), UNSETTLED);
    assert!(fdb::issued("n1", candidate).await.unwrap());

    let ended = switched_to(state, Access::Strict).await;
    assert_eq!(ended.status, Status::Succeeded);
    assert_eq!(ended.result.unwrap()["revision"], candidate.revision + 1);
    assert!(!fdb::issued("n1", candidate).await.unwrap());
}
