use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use laravel::Application;
use orbit_proto::firewall::switch::Progress;
use orbit_proto::firewall::{BootUnit, BootUnitState, FirewallState, Unconfirmed};

use super::super::tests::{
    adds, app, ended, held, lose_answer, numbered, orders, reports, restarted, revision,
};
use super::*;
use crate::db::Status;
use crate::db::websockets::{self, Binding, Side};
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
pub(super) async fn node(state: &AppState, name: &str) {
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

/// Switches `name` as somebody does who asks for it, and waits until that is on record.
async fn start(
    state: &AppState,
    name: &str,
    access: Access,
) -> Result<Option<Operation>, JobError> {
    fake::switch(state, name, access).await
}

/// Reads or changes what `n1` keeps.
pub(super) fn on<T>(state: &AppState, with: impl FnOnce(&mut Node) -> T) -> T {
    state.bus.agent().unwrap().firewall("n1", with)
}

pub(super) fn applied(state: &AppState) -> Option<Applied> {
    on(state, |f| f.applied())
}

async fn access() -> Access {
    numbered("n1").await.access
}

/// The Operation once it is over.
pub(super) async fn over(operation: &Operation) -> Operation {
    for _ in 0..500 {
        let now = db::get_operation(operation.id).await.unwrap().unwrap();
        if !now.status.is_open() {
            return now;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the switch is still open");
}

pub(super) async fn is_running(operation: &Operation) -> bool {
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

/// Everything a backup has on record of the firewall of `n1`: its whole row, and its former numbers.
async fn backs_up() -> String {
    db::sql(
        "SELECT json_object(
             'revision', firewall_revision, 'digest', firewall_digest, 'change', firewall_change, 'stale', firewall_stale,
             'conflict', firewall_conflict, 'peer_addresses', firewall_peer_addresses, 'access', firewall_access,
             'exposures', firewall_exposures, 'recorded', firewall_recorded, 'ahead', firewall_ahead,
             'sources', firewall_sources, 'switch', firewall_switch, 'highest', firewall_highest,
             'former', json((SELECT json_group_array(json_object('revision', revision, 'digest', digest, 'access', access))
                             FROM firewall_revisions WHERE node = nodes.id)))
         FROM nodes WHERE name = 'n1'",
    )
    .unwrap()
    .scalar::<String>()
    .await
    .unwrap()
    .unwrap()
}

/// Puts all of that back, and nothing else: no database is left to copy anything from.
async fn restores(backup: &str) {
    for statement in [
        "UPDATE nodes SET
             firewall_revision = json_extract(?1, '$.revision'), firewall_digest = json_extract(?1, '$.digest'),
             firewall_change = json_extract(?1, '$.change'), firewall_stale = json_extract(?1, '$.stale'),
             firewall_conflict = json_extract(?1, '$.conflict'), firewall_peer_addresses = json_extract(?1, '$.peer_addresses'),
             firewall_access = json_extract(?1, '$.access'), firewall_exposures = json_extract(?1, '$.exposures'),
             firewall_recorded = json_extract(?1, '$.recorded'), firewall_ahead = json_extract(?1, '$.ahead'),
             firewall_sources = json_extract(?1, '$.sources'), firewall_switch = json_extract(?1, '$.switch'),
             firewall_highest = json_extract(?1, '$.highest')
         WHERE name = 'n1'",
        "DELETE FROM firewall_revisions WHERE ?1 IS NOT NULL AND node = (SELECT id FROM nodes WHERE name = 'n1')",
        "INSERT INTO firewall_revisions (node, revision, digest, access)
         SELECT (SELECT id FROM nodes WHERE name = 'n1'), json_extract(value, '$.revision'), json_extract(value, '$.digest'),
                json_extract(value, '$.access') FROM json_each(?1, '$.former')",
    ] {
        let statement = db::sql(statement).unwrap().bind(backup.to_owned());
        statement.statement().await.unwrap();
    }
}

/// The snapshots that `n1` was sent, in orders of their own and in those that configure it.
fn snapshots(state: &AppState) -> Vec<Snapshot> {
    let runs = state.bus.agent().unwrap().runs();
    let sent = runs.iter().filter(|run| run.node == "n1");
    let sent = sent.filter_map(|run| {
        let mut members = ["snapshot", "firewall_snapshot"].into_iter();
        members.find_map(|member| run.params.get(member))
    });
    sent.map(|sent| serde_json::from_value(sent.clone()).unwrap())
        .collect()
}

/// How often `n1` was sent `candidate`, in whatever order.
fn dispatches(state: &AppState, candidate: Applied) -> usize {
    let sent = snapshots(state);
    sent.iter()
        .filter(|sent| sent.applied() == candidate)
        .count()
}

/// An order about something else that configures `n1`, as every job sends it.
async fn configures(state: &AppState) -> JobResult {
    operations::send_action(state, "n1", action::NODE_CONVERGE, json!({"roles": []})).await
}

/// The node's agent is another build: with `tells` one that says which access it confirmed.
fn agent_is(state: &AppState, tells: bool) {
    announce_access(state, "n1");
    if !tells {
        let mut known = state.node_states.known_roles("n1");
        known
            .capabilities
            .retain(|name| name != FIREWALL_ACCESS_CAPABILITY);
        state.node_states.record_known_roles("n1", known);
    }
    on(state, |f| f.tells_access = tells);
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
            json!({"access": wanted, "revision": before + 1, "changed": true})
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
    // Something else changes meanwhile, which only this sender brings.
    db::sql("UPDATE nodes SET lan_ip = '192.168.6.10' WHERE name = 'n1'")
        .unwrap()
        .statement()
        .await
        .unwrap();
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
    let carried = &converge.params["firewall_snapshot"];
    assert_eq!(carried["access"], "legacy");
    assert_eq!(carried["lan_address"], "192.168.6.10");
    // It gets a number of its own, though the node never kept that of the switch.
    assert_eq!(carried["revision"], candidate.revision + 1);
    assert_eq!(over(&operation).await.status, Status::Failed);

    held(state, "n1", "deny", "25").await;
    let next = last_sent(state);
    assert_eq!(next.access, Some(Access::Legacy));
    assert_eq!(next.revision, candidate.revision + 2);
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
    let backup = backs_up().await;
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
    let backup = backs_up().await;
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
    db::sql("UPDATE firewall_rules SET held = 1, status = 'active'")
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
    announce_access(state, "n1");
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
        let refused = fake::begin(state, "n1", access).await.unwrap_err();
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
    assert_eq!(refusal(Access::Strict).await, UFW_ACTIVE);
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

/// The same, but the one who asks wants the node to stay as it is. The node confirms that by a number after the open one, so an
/// order of that one that is still under way comes too late.
#[laravel::test(app = app)]
async fn an_open_switch_can_be_replaced_by_the_access_the_node_has(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    // The node put it back, or kept it, and its agent forgot which order that was.
    for (kept, stays) in [(false, Access::Legacy), (true, Access::Strict)] {
        let former = on(state, |f| f.clone());
        let operation = unanswered(state, Access::Strict).await;
        let candidate = last_sent(state).applied();
        if !kept {
            on(state, |f| *f = former);
        }
        on(state, |f| f.switch = None);
        lose_answer(state);
        while state.locks.try_claim([Queue::key("n1")]).is_err() {
            tokio::task::yield_now().await;
        }
        assert!(state.operation_runs.request(operation.id));
        assert_eq!(over(&operation).await.status, Status::Cancelled);
        let ended = switched_to(state, stays).await;
        assert_eq!(ended.status, Status::Succeeded, "{:?}", ended.error);
        let row = numbered("n1").await;
        assert_eq!((row.access, row.switch), (stays, None));
        assert_eq!(row.wanted.unwrap().revision, candidate.revision + 1);
        assert_eq!(row.wanted, applied(state));
        // What the node kept is a former snapshot like any other. One that it did not keep is nobody's any more.
        assert_eq!(fdb::issued("n1", candidate).await.unwrap(), kept);
    }
}

/// The backup is complete, and the last report the Hub has is from the time of the backup: they agree in everything. The node
/// switched since.
#[laravel::test(app = app)]
async fn a_backup_and_an_old_report_that_agree_never_decide_the_access(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    for (had, has) in [
        (Access::Legacy, Access::Strict),
        (Access::Strict, Access::Legacy),
    ] {
        let backup = backs_up().await;
        switched_to(state, has).await;
        let kept = applied(state);
        for by in ["catch-up", "converge"] {
            restores(&backup).await;
            let row = db::get_node("n1").await.unwrap().unwrap();
            assert_eq!(row.firewall.access, had);
            let cached = state.node_states.latest("n1").unwrap().firewall.unwrap();
            assert_eq!(
                (cached.applied, cached.access),
                (row.firewall.wanted, Some(had))
            );
            assert!(
                current(state, &row).await.unwrap(),
                "the records say the same"
            );

            let hub = restarted(state);
            let before = snapshots(state).len();
            if by == "catch-up" {
                let queue = Queue::enter(&hub, "n1").await.unwrap();
                queue.catch_up().await.unwrap();
            } else {
                configures(&hub).await.unwrap();
            }
            assert_eq!(snapshots(state).len(), before, "{by}: nothing with {had:?}");
            assert_eq!(applied(state), kept, "{by}");
            let row = numbered("n1").await;
            assert_eq!((row.access, row.conflict), (has, true), "{by}");
        }
        overrule(&restarted(state), "n1").await.unwrap();
        assert_eq!(last_sent(state).access, Some(has));
        reports(state, "n1").await;
    }
}

/// The backup knows nothing of a switch that the node put back since, and no database is left that does. The node does.
#[laravel::test(app = app)]
async fn a_restored_hub_gives_out_no_number_that_the_node_says_it_put_back(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let backup = backs_up().await;
    on(state, |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"))
    });
    assert_eq!(
        switched_to(state, Access::Strict).await.status,
        Status::Failed
    );
    on(state, |f| f.reverts = None);
    let retired = on(state, |f| f.switch.clone().unwrap().candidate);
    let put_back = on(state, |f| f.clone());
    for by in ["a rule", "the same switch"] {
        restores(&backup).await;
        on(state, |f| *f = put_back.clone());
        assert!(numbered("n1").await.highest < retired.revision);
        // Whoever asks the node keeps what it says, also when the Hub restarts before it gives out a number.
        deliver(&restarted(state), "n1").await.unwrap();
        assert_eq!(numbered("n1").await.highest, retired.revision, "{by}");
        on(state, |f| f.switch = None);
        let hub = restarted(state);
        if by == "a rule" {
            let rule = held(&hub, "n1", "deny", "25").await;
            assert!(revision("n1").await > retired.revision);
            fdb::delete(rule.rule).await.unwrap();
        } else {
            let ended = switched_to(&hub, Access::Strict).await;
            assert_eq!(ended.result.unwrap()["revision"], retired.revision + 1);
            // It has the content of the first one. Only the number tells them apart.
            assert_eq!(applied(state).unwrap().digest, retired.digest);
        }
        assert!(!fdb::issued("n1", retired).await.unwrap(), "{by}");
    }
}

/// What the node holds is not enough. It has to say of this very order that it kept it, and nothing against that.
#[laravel::test(app = app)]
async fn a_switch_is_confirmed_only_by_what_the_node_says_of_its_order(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let operation = unanswered(state, Access::Strict).await;
    let kept = on(state, |f| f.clone());
    let progress = kept.switch.clone().unwrap();
    let foreign = Progress {
        order: "firewall-switch-other".into(),
        ..progress.clone()
    };
    let contradicts = Progress {
        failure: Some(Failure {
            code: "firewall.unconfirmed".into(),
            reason: "no answer".into(),
        }),
        ..progress.clone()
    };
    let sent = snapshots(state).len();
    on(state, |f| f.switch = None);
    agent_is(state, false);
    lose_answer(state);
    for (why, tells, says) in [
        ("an earlier agent, no order", false, None),
        (
            "an earlier agent, another order",
            false,
            Some(foreign.clone()),
        ),
        ("an earlier agent, the order", false, Some(progress.clone())),
        ("another order", true, Some(foreign)),
        ("kept, and why it was not", true, Some(contradicts)),
    ] {
        on(state, |f| f.switch = says);
        agent_is(state, tells);
        for hub in [state, &restarted(state)] {
            assert_eq!(
                deliver(hub, "n1").await.unwrap_err().code(),
                UNSETTLED,
                "{why}"
            );
            assert_eq!(
                configures(hub).await.unwrap_err().code(),
                UNSETTLED,
                "{why}"
            );
        }
        let row = numbered("n1").await;
        assert!(
            row.switch.is_some() && row.access == Access::Legacy,
            "{why}"
        );
        assert!(
            fdb::switched(operation.id).await.unwrap().is_none(),
            "{why}"
        );
        assert!(is_running(&operation).await, "{why}");
        assert_eq!(snapshots(state).len(), sent, "{why}");
    }
    agent_is(state, true);
    on(state, |f| f.switch = Some(progress));
    reports(state, "n1").await;
    assert_eq!(over(&operation).await.status, Status::Succeeded);
    assert_eq!(access().await, Access::Strict);
}

/// Somebody cancelled the Operation of an open switch and asks for one again. Until that one is recorded, the open one stays.
#[laravel::test(app = app)]
async fn a_switch_that_cannot_begin_leaves_the_open_one_as_it_is(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let former = on(state, |f| f.clone());
    let operation = unanswered(state, Access::Strict).await;
    let kept = on(state, |f| f.clone());
    let candidate = applied(state).unwrap();
    let progress = kept.switch.clone().unwrap();
    on(state, |f| {
        *f = Node {
            busy: true,
            ..kept.clone()
        }
    });
    lose_answer(state);
    while state.locks.try_claim([Queue::key("n1")]).is_err() {
        tokio::task::yield_now().await;
    }
    assert!(state.operation_runs.request(operation.id));
    assert_eq!(over(&operation).await.status, Status::Cancelled);
    let open = numbered("n1").await;
    assert!(open.switch.is_some());
    let sent = snapshots(state).len();
    for (why, says) in [
        (
            "busy",
            Node {
                busy: true,
                ..kept.clone()
            },
        ),
        (
            "pending",
            Node {
                pending: true,
                ..former.clone()
            },
        ),
        (
            "it put the order back, and holds its snapshot",
            Node {
                switch: Some(Progress {
                    phase: Phase::Reverted,
                    ..progress.clone()
                }),
                ..kept.clone()
            },
        ),
        (
            "it kept the order, and holds the former snapshot",
            Node {
                switch: Some(progress.clone()),
                ..former.clone()
            },
        ),
        (
            "it holds nothing",
            Node {
                held: None,
                switch: None,
                ..kept.clone()
            },
        ),
    ] {
        on(state, |f| *f = says);
        for wanted in [Access::Strict, Access::Legacy] {
            start(state, "n1", wanted).await.unwrap_err();
            assert_eq!(numbered("n1").await, open, "{why}");
            assert!(fdb::issued("n1", candidate).await.unwrap(), "{why}");
            assert!(!fdb::change_running("n1").await.unwrap(), "{why}");
        }
        assert_eq!(
            deliver(state, "n1").await.unwrap_err().code(),
            UNSETTLED,
            "{why}"
        );
        assert_eq!(
            configures(state).await.unwrap_err().code(),
            UNSETTLED,
            "{why}"
        );
        assert_eq!(snapshots(state).len(), sent, "{why}");
    }
    // What it says of the first order still settles it.
    on(state, |f| *f = kept);
    reports(state, "n1").await;
    let row = numbered("n1").await;
    assert_eq!(
        (row.access, row.switch, row.wanted),
        (Access::Strict, None, Some(candidate))
    );
    assert_eq!(snapshots(state).len(), sent);
}

/// The answer to the switch is lost, and the next order configures the node: it has the snapshot, and gets no second one.
#[laravel::test(app = app)]
async fn an_order_that_configures_the_node_repeats_no_snapshot_it_just_confirmed(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    for (wanted, absent, restart) in [
        (Access::Strict, false, false),
        (Access::Legacy, true, false),
        (Access::Strict, true, true),
        (Access::Legacy, false, true),
    ] {
        reports(state, "n1").await;
        let operation = unanswered(state, wanted).await;
        let candidate = applied(state).unwrap();
        if absent {
            state.node_states.forget("n1");
            announce_access(state, "n1");
        }
        let hub = if restart {
            restarts(state).await
        } else {
            lose_answer(state);
            state.clone()
        };
        assert_eq!(over(&operation).await.status, Status::Succeeded);
        configures(&hub).await.unwrap();
        overrule(&hub, "n1").await.unwrap();
        configures(&hub).await.unwrap();
        assert_eq!(
            dispatches(state, candidate),
            1,
            "{wanted:?} {absent} {restart}"
        );
        let runs = state.bus.agent().unwrap().runs();
        assert!(runs.last().unwrap().params["transport_ports"].is_object());

        // Changed content still goes with it.
        let last = if absent { 20 } else { 30 } + u8::from(restart);
        let lan = [192, 168, 6, last].into();
        // The change marks nobody here: the order itself has to bring it.
        presence::test_go_offline(state, "n1", Utc::now()).await;
        db::node_settings::set_lan_ip("n1", Some(lan))
            .await
            .unwrap();
        presence::test_come_online(state, "n1", Utc::now())
            .await
            .unwrap();
        let before = snapshots(state).len();
        configures(&hub).await.unwrap();
        let sent = snapshots(state);
        assert_eq!(sent.len(), before + 1);
        let sent = sent.last().unwrap();
        assert_eq!((sent.access, sent.lan_address), (Some(wanted), Some(lan)));
        assert_eq!(applied(state), Some(sent.applied()));
        if restart {
            lose_answer(state);
        }
    }
}

/// Leaves a switch of `n1` to `access` open, whose Operation somebody cancelled and of which the node says nothing. It `kept` the
/// snapshot, or has what it had before.
async fn leaves_open(state: &AppState, access: Access, kept: bool) -> Applied {
    let former = on(state, |f| f.clone());
    let operation = unanswered(state, access).await;
    let candidate = last_sent(state).applied();
    if !kept {
        on(state, |f| *f = former);
    }
    on(state, |f| f.switch = None);
    lose_answer(state);
    while state.locks.try_claim([Queue::key("n1")]).is_err() {
        tokio::task::yield_now().await;
    }
    assert!(state.operation_runs.request(operation.id));
    assert_eq!(over(&operation).await.status, Status::Cancelled);
    assert!(numbered("n1").await.switch.is_some());
    candidate
}

/// A switch that took the place of an open one does not come about either. What the Operation and the records say is what the
/// node has, at once and whichever of the two snapshots it held.
#[laravel::test(app = app)]
async fn a_replacement_that_fails_leaves_the_access_the_node_kept_on_record(app: Application) {
    let state = &*crate::testing::state(&app).await;
    for first in [Access::Strict, Access::Legacy] {
        let other = match first {
            Access::Strict => Access::Legacy,
            Access::Legacy => Access::Strict,
        };
        for kept in [true, false] {
            for how in ["put back", "never began", "cancelled", "restarted"] {
                let why = format!("{first:?} {kept} {how}");
                for statement in [
                    "DELETE FROM firewall_rules",
                    "DELETE FROM nodes WHERE name = 'n1'",
                ] {
                    db::sql(statement).unwrap().statement().await.unwrap();
                }
                node(state, "n1").await;
                if first == Access::Legacy {
                    switched_to(state, Access::Strict).await;
                    reports(state, "n1").await;
                }
                let open = leaves_open(state, first, kept).await;
                let (has, held_before) = (on(state, |f| f.access()), applied(state));
                assert_eq!(has, if kept { first } else { other }, "{why}");
                assert_eq!(held_before == Some(open), kept, "{why}");
                // It asks for the access that the node does not have.
                let wanted = if kept { other } else { first };
                match how {
                    "never began" => on(state, |f| f.never_begins = Some("firewall.busy")),
                    _ => on(state, |f| {
                        f.reverts = Some(("firewall.unconfirmed", "no answer"))
                    }),
                }
                let ended = match how {
                    "cancelled" | "restarted" => {
                        let operation = unanswered(state, wanted).await;
                        let row = numbered("n1").await;
                        assert_eq!((row.access, row.wanted), (has, held_before), "{why}");
                        if how == "restarted" {
                            restarts(state).await;
                            let ended = over(&operation).await;
                            lose_answer(state);
                            ended
                        } else {
                            // The node cannot say how it ended until afterwards.
                            on(state, |f| f.busy = true);
                            lose_answer(state);
                            while state.locks.try_claim([Queue::key("n1")]).is_err() {
                                tokio::task::yield_now().await;
                            }
                            assert!(state.operation_runs.request(operation.id));
                            over(&operation).await
                        }
                    }
                    _ => switched_to(state, wanted).await,
                };
                let (status, code) = match how {
                    "cancelled" => (Status::Cancelled, "operation.cancelled"),
                    "never began" => (Status::Failed, "firewall.busy"),
                    _ => (Status::Failed, "firewall.unconfirmed"),
                };
                assert_eq!(
                    (ended.status, ended.error_code.as_deref()),
                    (status, Some(code)),
                    "{why}"
                );
                if code == "firewall.unconfirmed" {
                    assert!(ended.error.unwrap().contains("no answer"), "{why}");
                }
                assert_eq!(
                    ended.result.unwrap(),
                    json!({"access": has, "requested": wanted}),
                    "{why}"
                );
                let row = numbered("n1").await;
                assert_eq!((row.access, row.wanted), (has, held_before), "{why}");
                assert_eq!(
                    (on(state, |f| f.access()), applied(state)),
                    (has, held_before)
                );
                let replacement = Applied {
                    revision: open.revision + 1,
                    digest: last_sent(state).digest(),
                };
                if how == "cancelled" {
                    on(state, |f| f.busy = false);
                    deliver(state, "n1").await.unwrap();
                }
                let row = numbered("n1").await;
                assert_eq!(
                    (row.access, row.switch, row.conflict),
                    (has, None, false),
                    "{why}"
                );
                assert!(!fdb::issued("n1", replacement).await.unwrap(), "{why}");
                assert_eq!(fdb::issued("n1", open).await.unwrap(), kept, "{why}");

                // The Hub goes on from there by itself: nothing is foreign to it, and what follows carries that access.
                let sent = snapshots(state).len();
                assert_eq!(
                    deliver(state, "n1").await.unwrap()["skipped"],
                    "firewall.unchanged"
                );
                assert_eq!(snapshots(state).len(), sent, "{why}");
                held(state, "n1", "deny", "25").await;
                let next = last_sent(state);
                assert_eq!(next.access, Some(has), "{why}");
                assert!(next.revision > replacement.revision, "{why}");
            }
        }
    }
}

/// What the node kept goes on record with the switch that begins from it, or not at all.
#[laravel::test(app = app)]
async fn a_replacement_that_is_not_recorded_records_nothing_of_the_open_one(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let kept = leaves_open(state, Access::Strict, true).await;
    let before = numbered("n1").await;
    let open = *before.switch.clone().unwrap();
    let next = Switch {
        operation: Uuid::new_v4(),
        former: kept,
        former_access: Access::Strict,
        access: Access::Legacy,
        ..open.clone()
    };
    let another = Switch {
        operation: Uuid::new_v4(),
        ..open.clone()
    };
    // It is not the open one, or what the node is said to have is not what that one gave it.
    let misread = Switch {
        former_access: Access::Legacy,
        ..next.clone()
    };
    for (switch, replaces) in [
        (&next, Some(&another)),
        (&next, None),
        (&misread, Some(&open)),
    ] {
        let refused = fdb::reserve_switch("n1", switch, replaces).await;
        assert!(refused.is_err());
        assert_eq!(numbered("n1").await, before);
    }
    fdb::reserve_switch("n1", &next, Some(&open)).await.unwrap();
    let row = numbered("n1").await;
    assert_eq!((row.access, row.wanted), (Access::Strict, Some(kept)));
    assert_eq!(row.switch.unwrap().operation, next.operation);
}

/// Changes what a node reports.
type Says = Box<dyn Fn(&mut FirewallState)>;

/// `n1` reports what it holds, changed by `with`.
fn says(state: &AppState, with: impl FnOnce(&mut FirewallState)) {
    let mut report = fake::report(state, "n1");
    with(report.firewall.as_mut().unwrap());
    state.node_states.record(report, Utc::now());
}

/// `n1` may have the listener of an Instance on `dev`, and nobody can tell.
async fn in_doubt() -> i64 {
    db::insert_node("dev", "10.0.0.11", &[], Utc::now())
        .await
        .unwrap();
    db::set_role("n1", "websocket", "active", Utc::now())
        .await
        .unwrap();
    crate::testing::instance_on("dev", "shop", "laravel-app", "active").await
}

async fn doubts(instance: i64) {
    websockets::bind(instance, Side::Web, &Binding::Unresolved)
        .await
        .unwrap();
}

async fn operations() -> i64 {
    let count = db::sql("SELECT COUNT(*) FROM operations").unwrap();
    count.scalar().await.unwrap().unwrap()
}

/// Each reason alone refuses strict access before anything is recorded, numbered or sent. None of them keeps a strict node from going back.
#[laravel::test(app = app)]
async fn strict_access_needs_a_settled_node_and_the_way_back_does_not(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let instance = in_doubt().await;
    deliver(state, "n1").await.unwrap();
    let failed = BootUnit {
        state: BootUnitState::Enabled,
        failure: Some("firewall.store_failed: synthetic".into()),
    };
    let said: Vec<(&str, Says)> = vec![
        (UNKNOWN, Box::new(|f| f.access = None)),
        (UFW_ACTIVE, Box::new(|f| f.mode = PolicyMode::Coexist)),
        ("firewall.boot_unit_missing", Box::new(|f| f.boot = None)),
        (
            "firewall.boot_unit_missing",
            Box::new(|f| f.boot = Some(BootUnitState::Missing.into())),
        ),
        (
            "firewall.boot_unit_disabled",
            Box::new(|f| f.boot = Some(BootUnitState::Disabled.into())),
        ),
        (
            "firewall.boot_unit_unknown",
            Box::new(|f| f.boot = Some(BootUnitState::Unknown.into())),
        ),
        (
            "firewall.boot_unit_failed",
            Box::new(move |f| f.boot = Some(failed.clone())),
        ),
        (
            "firewall.table_drifted",
            Box::new(|f| f.in_sync = Some(false)),
        ),
        (TABLE_UNKNOWN, Box::new(|f| f.in_sync = None)),
        (
            "firewall.unconfirmed",
            Box::new(|f| f.unconfirmed = Some(Unconfirmed::Waiting)),
        ),
        ("firewall.revoking", Box::new(|f| f.revoking = true)),
        (REVISION_MISMATCH, Box::new(|f| f.applied = None)),
        (
            REVISION_CONFLICT,
            Box::new(|f| f.applied.as_mut().unwrap().revision += 7),
        ),
    ];
    state.firewall_attempts.take("n1", None);
    let before = (numbered("n1").await, orders(state), operations().await);
    let refusal = async || {
        let refused = fake::begin(state, "n1", Access::Strict).await.unwrap_err();
        let after = (numbered("n1").await, orders(state), operations().await);
        assert_eq!(after, before, "{refused}");
        refused
    };
    for (code, with) in &said {
        says(state, with);
        assert_eq!(refusal().await.code(), *code);
    }
    says(state, |_| ());
    // Each capability alone.
    let all = state.node_states.known_roles("n1");
    for missing in &all.capabilities {
        let mut known = all.clone();
        known.capabilities.retain(|name| name != missing);
        state.node_states.record_known_roles("n1", known);
        assert_eq!(refusal().await.code(), UNSUPPORTED, "{missing}");
    }
    state.node_states.record_known_roles("n1", all.clone());
    doubts(instance).await;
    let refused = refusal().await;
    assert_eq!(refused.code(), LISTENER_UNRESOLVED);
    let named = format!("Instance {instance} (web side on dev)");
    assert!(refused.message().contains(&named), "{refused}");
    let sides = json!([{"instance_id": instance, "side": "web", "node": "dev"}]);
    assert_eq!(refused.details().unwrap()["unresolved_listeners"], sides);
    websockets::bind(instance, Side::Web, &Binding::None)
        .await
        .unwrap();

    // A rule that failed, and one that the node does not hold.
    let kept = held(state, "n1", "deny", "25").await;
    says(state, |_| ());
    let set = async |sets: &'static str| {
        db::sql(sets).unwrap().statement().await.unwrap();
    };
    let before = (numbered("n1").await, orders(state), operations().await);
    for broken in [
        "UPDATE firewall_rules SET status = 'failed'",
        "UPDATE firewall_rules SET held = 0",
        "UPDATE firewall_rules SET held = NULL",
    ] {
        set(broken).await;
        let refused = fake::begin(state, "n1", Access::Strict).await.unwrap_err();
        assert_eq!(refused.code(), RULES_UNFINISHED, "{broken}");
        assert_eq!(
            refused.details().unwrap()["firewall_rules"],
            json!([kept.rule])
        );
        let after = (numbered("n1").await, orders(state), operations().await);
        assert_eq!(after, before);
        set("UPDATE firewall_rules SET status = 'active', held = 1").await;
    }

    // Any of it alone, and a strict node goes back all the same.
    for (code, with) in &said {
        // What it holds is asked of the node itself, which tells the truth here.
        assert_eq!(
            switched_to(state, Access::Strict).await.status,
            Status::Succeeded
        );
        says(state, with);
        let back = fake::begin(state, "n1", Access::Legacy).await.unwrap();
        assert_eq!(
            over(&back.unwrap()).await.status,
            Status::Succeeded,
            "{code}"
        );
    }
    switched_to(state, Access::Strict).await;
    doubts(instance).await;
    let broken = adds("n1", "allow", "9000").await;
    ended(&broken).await;
    fdb::fail(broken.rule, "firewall_rule.apply_failed")
        .await
        .unwrap();
    presence::test_go_offline(state, "n1", Utc::now()).await;
    for access in [Access::Legacy, Access::Strict] {
        let refused = fake::begin(state, "n1", access).await.unwrap_err();
        assert_eq!(refused.code(), "node.offline");
    }
    presence::test_come_online(state, "n1", Utc::now())
        .await
        .unwrap();
    assert_eq!(
        switched_to(state, Access::Legacy).await.status,
        Status::Succeeded
    );
    // The operator's deny was there all the time. The rule that failed never was.
    let rules = last_sent(state).rules;
    assert_eq!(rules.len(), 1, "{rules:?}");
    assert_eq!((rules[0].action, &*rules[0].port), (Verdict::Deny, "25"));
}

/// Everything was fine when somebody asked. What changed while the switch waited for its turn ends it, and the node keeps its access.
#[laravel::test(app = app)]
async fn a_queued_switch_is_judged_again_when_it_has_its_turn(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let instance = in_doubt().await;
    deliver(state, "n1").await.unwrap();
    let row = numbered("n1").await;
    for (code, breaks) in [
        (LISTENER_UNRESOLVED, true),
        ("firewall.boot_unit_disabled", false),
    ] {
        let queued = fake::queue_strict(state, "n1").await;
        assert!(fdb::change_running("n1").await.unwrap());
        let busy = fake::begin(state, "n1", Access::Legacy).await.unwrap_err();
        assert_eq!(busy.code(), "operation.target_busy", "one at a time");
        if breaks {
            doubts(instance).await;
        } else {
            says(state, |f| f.boot = Some(BootUnitState::Disabled.into()));
        }
        assert_eq!(queued.refused().await.code(), code);
        websockets::bind(instance, Side::Web, &Binding::None)
            .await
            .unwrap();
        assert!(!fdb::change_running("n1").await.unwrap());
        assert_eq!((numbered("n1").await, switches(state)), (row.clone(), 0));
    }
}

/// A role order lost its confirmation while the switch waited, and the node put its table back. It is at rest and in sync, and stays that way
/// until somebody converges it. Its last report says so, or only what it answers, when the switch has its turn right after that order.
#[laravel::test(app = app)]
async fn a_change_that_was_put_back_ends_a_queued_switch_to_strict_access(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let row = numbered("n1").await;
    let sent = orders(state);
    let unsettled = [
        Unconfirmed::Reverted,
        Unconfirmed::Untried,
        Unconfirmed::Waiting,
    ];
    for unconfirmed in unsettled {
        for told in ["its report", "its answer"] {
            says(state, |_| ());
            let queued = fake::queue_strict(state, "n1").await;
            if told == "its report" {
                says(state, |f| f.unconfirmed = Some(unconfirmed));
            } else {
                on(state, |f| f.unconfirmed = Some(unconfirmed));
            }
            let refused = queued.refused().await;
            let why = format!("{unconfirmed:?} in {told}: {refused}");
            assert_eq!(refused.code(), "firewall.unconfirmed", "{why}");
            assert_eq!(numbered("n1").await, row, "{why}");
            assert_eq!((orders(state), switches(state)), (sent, 0), "{why}");
            on(state, |f| f.unconfirmed = None);
        }
    }

    // A strict node in that state goes back all the same.
    let strict = switched_to(state, Access::Strict).await;
    assert_eq!(strict.status, Status::Succeeded, "{:?}", strict.error);
    on(state, |f| f.unconfirmed = Some(Unconfirmed::Reverted));
    let back = switched_to(state, Access::Legacy).await;
    assert_eq!(back.status, Status::Succeeded, "{:?}", back.error);
    assert_eq!(access().await, Access::Legacy);
}

/// The listener comes into doubt after the last look at the records, while the node still takes an ordinary snapshot. The write that would
/// number the strict one finds out.
#[laravel::test(app = app)]
async fn no_strict_snapshot_gets_a_number_while_a_listener_is_in_doubt(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let instance = in_doubt().await;
    deliver(state, "n1").await.unwrap();
    let queued = fake::queue_strict(state, "n1").await;
    let lan = "UPDATE nodes SET lan_ip = '192.168.6.10' WHERE name = 'n1'";
    db::sql(lan).unwrap().statement().await.unwrap();
    let agent = state.bus.agent().unwrap();
    agent.hold_kind(action::FIREWALL_APPLY);
    let refused = laravel::task::spawn(queued.refused());
    agent.wait_for_held_receipt().await;
    doubts(instance).await;
    agent.hold(false);
    state.bus.release_held();
    assert_eq!(refused.await.unwrap().code(), LISTENER_UNRESOLVED);
    let row = numbered("n1").await;
    let given = row.wanted.unwrap().revision;
    assert_eq!((row.access, row.switch), (Access::Legacy, None));
    assert_eq!((row.highest, switches(state)), (given, 0));
}

/// A strict node lost the interface of a zone, so it takes no strict snapshot any more. Legacy access is its way out: the switch begins from
/// what the node holds, and when it is put back the Hub still wants the last strict one.
#[laravel::test(app = app)]
async fn a_strict_node_that_takes_no_snapshot_can_still_go_back(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    switched_to(state, Access::Strict).await;
    let holds = applied(state).unwrap();
    on(state, |f| f.fails_strict = Some("firewall.zone_unresolved"));
    let lan = "UPDATE nodes SET lan_ip = '192.168.6.10' WHERE name = 'n1'";
    db::sql(lan).unwrap().statement().await.unwrap();
    let error = deliver(state, "n1").await.unwrap_err();
    assert_eq!(error.code(), "firewall.zone_unresolved");
    let wanted = numbered("n1").await.wanted.unwrap();
    assert!(wanted.revision > holds.revision);

    on(state, |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"));
    });
    let ended = switched_to(state, Access::Legacy).await;
    assert_eq!(ended.error_code.as_deref(), Some("firewall.unconfirmed"));
    let row = numbered("n1").await;
    assert_eq!((row.access, row.switch), (Access::Strict, None));
    assert_eq!((row.wanted, applied(state)), (Some(wanted), Some(holds)));

    on(state, |f| f.reverts = None);
    let ended = switched_to(state, Access::Legacy).await;
    assert_eq!(ended.status, Status::Succeeded, "{:?}", ended.error);
    let row = numbered("n1").await;
    assert_eq!((row.access, row.wanted), (Access::Legacy, applied(state)));
    assert_eq!(last_sent(state).lan_address, Some([192, 168, 6, 10].into()));

    // The other way there is no such exception.
    on(state, |f| f.fails = Some("firewall.apply_failed"));
    let lan = "UPDATE nodes SET lan_ip = '192.168.6.11' WHERE name = 'n1'";
    db::sql(lan).unwrap().statement().await.unwrap();
    let refused = fake::switch(state, "n1", Access::Strict).await.unwrap_err();
    assert_eq!(refused.code(), "firewall.apply_failed");
    assert_eq!(access().await, Access::Legacy);
}

/// A queued switch has done nothing yet: a cancel ends it, and a restart of the Hub only makes it wait again, for the node's first report too.
#[laravel::test(app = app)]
async fn a_queued_switch_can_be_cancelled_and_waits_again_after_a_restart(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1").await;
    let row = numbered("n1").await;
    let turn = Queue::enter(state, "n1").await.unwrap();
    let asks = async || {
        says(state, |_| ());
        let node = db::get_node("n1").await.unwrap().unwrap();
        super::start(state, &node, Access::Strict).await.unwrap()
    };
    let queued = asks().await;
    assert_eq!(queued.status, Status::Queued);
    while state.locks.strict_switches() == 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(state.operation_runs.request(queued.id));
    let ended = over(&queued).await;
    assert_eq!(ended.status, Status::Cancelled, "{ended:?}");
    assert_eq!((numbered("n1").await, switches(state)), (row, 0));

    let queued = asks().await;
    let hub = AppState {
        node_states: crate::converge::NodeStates::with_transport_ports(
            state.firewall_ports.transport(),
        ),
        operation_runs: Arc::default(),
        ..restarted(state)
    };
    // The job of the Hub that stopped never gets its turn.
    std::mem::forget(turn);
    announce_access(&hub, "n1");
    operations::resume(&hub, |state, operation| {
        let job: Job = Box::pin(resume(state.clone(), operation.clone()));
        Some(Resumed::claiming(job))
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let waits = db::get_operation(queued.id).await.unwrap().unwrap();
    assert_eq!(waits.status, Status::Queued, "{waits:?}");
    hub.node_states.record(fake::report(&hub, "n1"), Utc::now());
    let ended = over(&queued).await;
    assert_eq!(ended.status, Status::Succeeded, "{ended:?}");
    assert_eq!((access().await, switches(state)), (Access::Strict, 1));
}
