use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use laravel::Application;

use super::super::super::tests::{
    app, ended, held, numbered, orders, reports, restarted, revision,
};
use super::super::tests::{applied, is_running, node, on, over};
use super::*;
use crate::db::firewall::{NewRule, Rule, status};
use crate::firewall::fake::{self, Node};
use crate::operations::{Job, Resumed};

const CLIENT: &str = "8096/tcp                   ALLOW IN    192.0.2.0/24               # media";
const LOOKALIKE: &str =
    "443/tcp                    ALLOW IN    Anywhere                   # orbit-alt:web";

/// A shared host whose `ufw` can be retired, with these rules in it that are not Orbit's.
async fn shared_node(state: &AppState, rules: &[&str]) {
    node(state, "n1").await;
    on(state, |f| {
        f.ufw_rules = rules.iter().map(|&rule| rule.into()).collect()
    });
    fake::make_retirable(state, "n1").await;
}

/// An allow that waits, as the API records it.
async fn waits(port: &str) -> i64 {
    let new = NewRule {
        node: "n1",
        action: "allow",
        port,
        protocol: "tcp",
        source: "192.0.2.0/24",
        label: None,
    };
    let rule = fdb::insert(&new, Utc::now()).await.unwrap();
    fdb::wait(rule, Utc::now()).await.unwrap();
    rule
}

async fn rule(id: i64) -> Rule {
    fdb::get("n1", id).await.unwrap().unwrap()
}

/// Where a rule is: its status, whether it waits, and whether the node holds it.
async fn place(id: i64) -> (String, bool, Option<bool>) {
    let rule = rule(id).await;
    (rule.status, rule.waiting, rule.held)
}

fn is_waiting() -> (String, bool, Option<bool>) {
    (status::PROVISIONING.into(), true, Some(false))
}

fn is_active() -> (String, bool, Option<bool>) {
    (status::ACTIVE.into(), false, Some(true))
}

fn digest(state: &AppState) -> Digest {
    on(state, |f| Digest::of(f.ufw_rules.join("\n").as_bytes()))
}

/// Asks for the retirement as somebody does who accepts what `ufw` has now.
async fn asks(state: &AppState) -> Result<Operation, NotReady> {
    let record = db::get_node("n1").await.unwrap().unwrap();
    super::start(state, &record, Some(digest(state))).await
}

async fn refusal(state: &AppState, accepted: Option<Digest>) -> Refusal {
    let record = db::get_node("n1").await.unwrap().unwrap();
    match super::start(state, &record, accepted).await {
        Err(NotReady::Refused(refusal)) => refusal,
        other => panic!("not refused: {other:?}"),
    }
}

async fn retired(state: &AppState) -> Operation {
    over(&asks(state).await.unwrap()).await
}

/// The orders that retire `ufw`.
fn sent(state: &AppState) -> Vec<Retire> {
    let runs = state.bus.agent().unwrap().runs();
    let runs = runs
        .iter()
        .filter(|run| run.kind == action::FIREWALL_UFW_RETIRE);
    runs.map(|run| serde_json::from_value(run.params.clone()).unwrap())
        .collect()
}

/// Starts a retirement whose answer the node holds back once it carried the order out.
async fn unanswered(state: &AppState) -> Operation {
    let agent = state.bus.agent().unwrap();
    agent.hold_kind(action::FIREWALL_UFW_RETIRE);
    let operation = asks(state).await.unwrap();
    agent.wait_for_held_receipt().await;
    agent.hold(false);
    operation
}

fn lose_answer(state: &AppState) {
    let order = sent(state).pop().unwrap().order;
    assert!(state.bus.lose_order_reply(&order));
}

/// The Hub starts again, with the same records, and resumes what ran.
async fn restarts(state: &AppState) -> AppState {
    let state = AppState {
        operation_runs: Arc::default(),
        ..restarted(state)
    };
    operations::resume(&state, |state, operation| {
        let job: Job = Box::pin(resume(state.clone(), operation.clone()));
        Some(Resumed::claiming(job))
    })
    .await
    .unwrap();
    state
}

fn undoes(f: &mut Node) {
    f.undoes = Some((
        "firewall.unconfirmed",
        "no answer within 20 seconds: password=synthetic-pass-7f3a",
    ));
}

#[laravel::test(app = app)]
async fn a_retirement_brings_the_waiting_allows_and_nothing_follows(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[CLIENT]).await;
    let denied = held(state, "n1", "deny", "25").await;
    let allows = [waits("8096").await, waits("9000").await];
    reports(state, "n1").await;
    let before = numbered("n1").await;
    let operation = unanswered(state).await;

    // The node kept it, and the Hub has yet to hear of it: nothing on record moved.
    let row = numbered("n1").await;
    let open = row.switch.clone().unwrap();
    assert_eq!((row.wanted, row.access), (before.wanted, Access::Legacy));
    for id in allows {
        assert_eq!(place(id).await, is_waiting());
    }
    assert!(fdb::issued("n1", open.candidate.applied).await.unwrap());
    let order = sent(state).pop().unwrap();
    assert_eq!(order.snapshot.applied(), open.candidate.applied);
    assert_eq!(order.snapshot.access, Some(Access::Legacy));
    assert_eq!(order.allows, allows.map(i64::unsigned_abs).into());
    assert_eq!(order.ufw_rules_sha256, digest(state));
    let ids: BTreeSet<u64> = order.snapshot.rules.iter().map(|rule| rule.id).collect();
    let all = [allows[0], allows[1], denied.rule].map(i64::unsigned_abs);
    assert_eq!(
        ids,
        all.into(),
        "no accepted rule of ufw becomes one of Orbit's"
    );

    lose_answer(state);
    let ended = over(&operation).await;
    assert_eq!(ended.status, Status::Succeeded, "{:?}", ended.error);
    let next = before.wanted.unwrap().revision + 1;
    assert_eq!(
        ended.result.unwrap(),
        json!({"mode": "enforce", "access": "legacy", "revision": next})
    );
    let row = numbered("n1").await;
    assert_eq!(row.wanted, Some(open.candidate.applied));
    assert_eq!((row.access, row.switch), (Access::Legacy, None));
    for id in allows {
        assert_eq!(place(id).await, is_active());
    }
    assert_eq!(fdb::list(Some("n1")).await.unwrap().len(), 3);

    // The Hub wants just what the node has.
    let orders_before = orders(state);
    reports(state, "n1").await;
    deliver(state, "n1").await.unwrap();
    crate::firewall::exposures::refresh(state).await;
    assert_eq!((orders(state), sent(state).len()), (orders_before, 1));
    let record = db::get_node("n1").await.unwrap().unwrap();
    assert!(current(state, &record).await.unwrap());
    // No allow is left waiting, so strict access is a step of its own that can follow.
    let strict = fake::switch(state, "n1", Access::Strict).await.unwrap();
    assert_eq!(over(&strict.unwrap()).await.status, Status::Succeeded);
}

#[laravel::test(app = app)]
async fn an_undone_retirement_changes_no_record_and_its_number_stays_taken(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[]).await;
    let allow = waits("8096").await;
    on(state, undoes);
    let before = numbered("n1").await;
    let ended = retired(state).await;
    assert_eq!(ended.status, Status::Failed);
    assert_eq!(ended.error_code.as_deref(), Some("firewall.unconfirmed"));
    let error = ended.error.unwrap();
    assert!(error.contains("no answer within 20 seconds"), "{error}");
    assert!(!error.contains("synthetic-pass-7f3a"), "{error}");
    assert_eq!(
        ended.result.unwrap(),
        json!({"mode": "coexist", "access": "legacy"})
    );
    let aborted = sent(state).pop().unwrap().snapshot.applied();
    let row = numbered("n1").await;
    assert_eq!(row.highest, aborted.revision);
    assert_eq!(
        row,
        fdb::Numbered {
            highest: aborted.revision,
            ..before
        }
    );
    assert_eq!(place(allow).await, is_waiting());
    assert!(!fdb::issued("n1", aborted).await.unwrap());
    assert!(!fdb::change_running("n1").await.unwrap());

    // The next change has a number above it, and leaves the waiting allow out.
    held(state, "n1", "deny", "25").await;
    assert_eq!(revision("n1").await, aborted.revision + 1);
    assert_eq!(place(allow).await, is_waiting());
    assert_eq!(on(state, |f| f.rules()).len(), 1);
    // Another try takes it along.
    on(state, |f| f.undoes = None);
    reports(state, "n1").await;
    assert_eq!(retired(state).await.status, Status::Succeeded);
    assert_eq!(revision("n1").await, aborted.revision + 2);
    assert_eq!(place(allow).await, is_active());
}

/// The Hub stops at each moment of a retirement. It learns the end from the node, and never sends the order again.
#[laravel::test(app = app)]
async fn a_restart_at_any_moment_settles_from_the_node_and_sends_nothing_again(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[CLIENT]).await;
    let allow = waits("8096").await;
    let former = on(state, |f| f.clone());
    for (round, (moment, code)) in [
        ("before dispatch", Some(interrupt::CODE)),
        ("never arrived", Some(interrupt::CODE)),
        ("refused without a word", Some("firewall.store_failed")),
        ("after undo", Some("firewall.unconfirmed")),
        ("after commit", None),
    ]
    .into_iter()
    .enumerate()
    {
        reports(state, "n1").await;
        match moment {
            "refused without a word" => {
                on(state, |f| {
                    f.refuses_retirement = Some("firewall.store_failed")
                });
            }
            "after undo" => on(state, undoes),
            _ => {}
        }
        let wanted = numbered("n1").await.wanted;
        let operation = unanswered(state).await;
        let candidate = sent(state).pop().unwrap().snapshot.applied();
        match moment {
            "before dispatch" => {
                on(state, |f| *f = former.clone());
                let open = numbered("n1").await.switch.unwrap();
                let unsent = Switch {
                    sent: false,
                    ..*open
                };
                fdb::take_back_switch("n1", &unsent, never_ran(&unsent))
                    .await
                    .unwrap();
                db::sql("DELETE FROM operation_steps WHERE step = 'firewall.switched'")
                    .unwrap()
                    .statement()
                    .await
                    .unwrap();
                fdb::reserve_switch("n1", &unsent, None).await.unwrap();
            }
            "never arrived" => on(state, |f| {
                *f = former.clone();
                f.cancels = Some(CancelOrderReply::Fenced);
            }),
            "refused without a word" => {
                // The first Hub gets no answer, and cannot ask for the receipt either.
                lose_answer(state);
                drop(Queue::enter(state, "n1").await.unwrap());
                assert!(is_running(&operation).await);
                on(state, |f| f.cancels = Some(CancelOrderReply::Finished));
            }
            _ => {}
        }
        let hub = restarts(state).await;
        let ended = over(&operation).await;
        assert_eq!(
            ended.error_code.as_deref(),
            code,
            "{moment}: {:?}",
            ended.error
        );
        assert_eq!(sent(state).len(), round + 1, "{moment}");
        let row = numbered("n1").await;
        assert_eq!(
            (row.switch, row.highest),
            (None, candidate.revision),
            "{moment}"
        );
        let (place_is, holds) = match code {
            Some(_) => (is_waiting(), wanted),
            None => (is_active(), Some(candidate)),
        };
        assert_eq!(place(allow).await, place_is, "{moment}");
        assert_eq!((row.wanted, applied(state)), (holds, holds), "{moment}");
        // What the node reports next fits the records: only one that enforces has the unit for its next boot.
        let report = fake::report(&hub, "n1").firewall.unwrap();
        let (mode, boots) = match code {
            Some(_) => (PolicyMode::Coexist, false),
            None => (PolicyMode::Enforce, true),
        };
        assert_eq!(
            (report.mode, report.boot.is_some()),
            (mode, boots),
            "{moment}"
        );
        // Nothing else has to follow, for this Hub or the next one.
        let before = orders(state);
        deliver(&hub, "n1").await.unwrap();
        deliver(&restarted(&hub), "n1").await.unwrap();
        assert_eq!(orders(state), before, "{moment}");
        if moment != "refused without a word" {
            lose_answer(state);
        }
        if code.is_some() {
            on(state, |f| *f = former.clone());
        }
    }
}

/// The Hub as it starts: with the records alone, and an answer for the nodes that ask it to confirm their firewall.
fn starts(state: &AppState) -> AppState {
    let hub = AppState {
        asks: Default::default(),
        operation_runs: Arc::default(),
        ..restarted(state)
    };
    crate::node_requests::answer_firewall_confirmation(&hub);
    hub
}

/// `n1` asks `hub` to confirm the snapshot that its retirement waits with, and goes on only with an answer to that very question.
async fn asks_to_confirm(hub: &AppState, candidate: Applied, answers: u8) {
    use crate::node_requests::test_confirmation;
    use orbit_proto::firewall::confirm::Request;

    assert_eq!(on(hub, |f| f.asks_for()), Some((candidate, answers)));
    let asked = Request::fresh(candidate);
    let id = async |node: &str| db::node_ids::require(node).await.unwrap().to_string();
    let (own, other) = (id("n1").await, id("n2").await);
    for reply in test_confirmation(hub, "n1", asked).await {
        let reply = reply.expect("the Hub answers the node");
        assert!(asked.confirmed_by(&own, &reply), "to it and its question");
        assert!(!asked.confirmed_by(&other, &reply), "to no other node");
        let earlier = Request::fresh(candidate);
        assert!(!earlier.confirmed_by(&own, &reply), "to no other question");
    }
    // The reservation is for this node and this snapshot alone.
    assert_eq!(test_confirmation(hub, "n2", asked).await, [None, None]);
    let another = Applied {
        revision: candidate.revision + 1,
        ..candidate
    };
    let another = Request::fresh(another);
    assert_eq!(test_confirmation(hub, "n1", another).await, [None, None]);
    on(hub, Node::hears_the_hub);
}

/// The Hub stops while the node waits for its first answer, and the next one while it waits for the second. Each time the Hub that starts
/// then answers, and the node keeps the retirement only with both.
#[laravel::test(app = app)]
async fn both_confirmations_are_answered_across_a_restart(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[]).await;
    node(state, "n2").await;
    let allow = waits("8096").await;
    on(state, |f| f.asks_the_hub = true);
    let before = numbered("n1").await;
    let agent = state.bus.agent().unwrap();
    let input = json!({"ufw_rules_sha256": digest(state)});
    let queued = operations::record_waiting("n1", kinds::firewall::UFW_RETIRE, input);
    let operation = queued.await.unwrap();

    // The first Hub sends the order and stops: its job is dropped where it waits for the answer to it.
    agent.hold_kind(action::FIREWALL_UFW_RETIRE);
    tokio::select! {
        ended = Box::pin(resume(starts(state), operation.clone())) => panic!("it has no answer: {ended:?}"),
        () = agent.wait_for_held_receipt() => {}
    }
    agent.hold(false);
    agent.drain_pending();
    let open = numbered("n1").await.switch.unwrap();
    let candidate = open.candidate.applied;
    let still_open = async |moment: &str| {
        let row = numbered("n1").await;
        assert_eq!(row.switch.as_deref(), Some(&*open), "{moment}");
        assert_eq!((row.wanted, row.access), (before.wanted, before.access));
        assert!(is_running(&operation).await, "{moment}");
        assert_eq!(place(allow).await, is_waiting(), "{moment}");
        assert_eq!(applied(state), before.wanted, "{moment}");
        assert_eq!(sent(state).len(), 1, "{moment}");
    };
    still_open("before the first answer").await;

    // The second Hub takes the Operation up, gives the first answer, and stops too.
    let hub = starts(state);
    let running = db::get_operation(operation.id).await.unwrap().unwrap();
    let confirms = async {
        reports(&hub, "n1").await;
        asks_to_confirm(&hub, candidate, 0).await;
        reports(&hub, "n1").await;
        still_open("before the second answer").await;
    };
    tokio::select! {
        ended = Box::pin(resume(hub.clone(), running)) => panic!("one answer ends nothing: {ended:?}"),
        () = confirms => {}
    }

    // The third one gives the second answer. The node keeps the retirement then, and only its word of that ends the Operation.
    let hub = starts(state);
    operations::resume(&hub, |state, operation| {
        let job: Job = Box::pin(resume(state.clone(), operation.clone()));
        Some(Resumed::claiming(job))
    })
    .await
    .unwrap();
    reports(&hub, "n1").await;
    still_open("after another restart").await;
    asks_to_confirm(&hub, candidate, 1).await;
    assert!(is_running(&operation).await);
    assert_eq!(place(allow).await, is_waiting());
    assert_eq!(numbered("n1").await.wanted, before.wanted);
    reports(&hub, "n1").await;
    let ended = over(&operation).await;
    assert_eq!(ended.status, Status::Succeeded, "{:?}", ended.error);
    assert_eq!(place(allow).await, is_active());
    let row = numbered("n1").await;
    assert_eq!((row.wanted, row.switch), (Some(candidate), None));
    assert_eq!((applied(state), sent(state).len()), (Some(candidate), 1));
}

/// Each report below leaves something out or contradicts itself. None ends the retirement, and nothing else goes to the node.
#[laravel::test(app = app)]
async fn a_report_without_whole_evidence_never_ends_a_retirement(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[]).await;
    let allow = waits("8096").await;
    let former = on(state, |f| f.clone());
    let operation = unanswered(state).await;
    let kept = on(state, |f| f.clone());
    let told = kept.retirement.clone().unwrap();
    let failure = Some(Failure {
        code: "firewall.unconfirmed".into(),
        reason: "no answer".into(),
    });
    let undone = Retirement {
        phase: Phase::Reverted,
        failure: failure.clone(),
        ..told.clone()
    };
    let other = |told: &Retirement| Retirement {
        order: "ufw-retire-other".into(),
        ..told.clone()
    };
    let with = |node: &Node, retirement: Option<Retirement>| Node {
        retirement,
        ..node.clone()
    };
    let is_shared = |node: Node, coexists| Node { coexists, ..node };
    let unclear = [
        ("the state from before", with(&former, None)),
        ("the new state alone", with(&kept, None)),
        ("another order kept it", with(&kept, Some(other(&told)))),
        (
            "another order was undone",
            with(&former, Some(other(&undone))),
        ),
        ("kept, and as before", with(&former, Some(told.clone()))),
        ("undone, and as new", with(&kept, Some(undone.clone()))),
        ("kept, and ufw decides", is_shared(kept.clone(), true)),
        (
            "undone, and ufw is off",
            is_shared(with(&former, Some(undone.clone())), false),
        ),
        (
            "undone for no reason",
            with(
                &former,
                Some(Retirement {
                    failure: None,
                    ..undone.clone()
                }),
            ),
        ),
        (
            "kept for a reason",
            with(
                &kept,
                Some(Retirement {
                    failure,
                    ..told.clone()
                }),
            ),
        ),
        (
            "pending at rest",
            with(
                &former,
                Some(Retirement {
                    phase: Phase::Pending,
                    ..told.clone()
                }),
            ),
        ),
        (
            "a later phase",
            with(
                &kept,
                Some(Retirement {
                    phase: Phase::Unknown,
                    ..told.clone()
                }),
            ),
        ),
        (
            "another candidate",
            with(
                &kept,
                Some(Retirement {
                    candidate: Applied {
                        revision: told.candidate.revision + 1,
                        ..told.candidate
                    },
                    ..told.clone()
                }),
            ),
        ),
        (
            "no mode",
            Node {
                retires: false,
                ..kept.clone()
            },
        ),
        (
            "no access",
            Node {
                tells_access: false,
                ..kept.clone()
            },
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
    let before = (orders(state), numbered("n1").await);
    for (why, says) in unclear {
        on(state, |f| *f = says);
        reports(state, "n1").await;
        let error = deliver(state, "n1").await.unwrap_err();
        assert_eq!(error.code(), UNSETTLED, "{why}");
        let carried = beside(state, "n1", action::NODE_CONVERGE).await;
        assert_eq!(carried.err().unwrap().code(), UNSETTLED, "{why}");
        let forced = overrule(state, "n1").await.unwrap_err();
        assert_eq!(forced.code(), UNSETTLED, "{why}");
        assert!(is_running(&operation).await, "{why}");
        let now = numbered("n1").await;
        assert_eq!(
            (now.switch, now.wanted, orders(state), sent(state).len()),
            (before.1.switch.clone(), before.1.wanted, before.0, 1),
            "{why}"
        );
        assert_eq!(place(allow).await, is_waiting(), "{why}");
    }
    on(state, |f| *f = kept);
    reports(state, "n1").await;
    assert_eq!(over(&operation).await.status, Status::Succeeded);
}

/// `ufw` does not come back: the node says why, and everything waits for it, whatever becomes of the Operation.
#[laravel::test(app = app)]
async fn a_failed_restore_keeps_the_candidate_and_blocks_with_its_reason(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[]).await;
    let allow = waits("8096").await;
    let before = numbered("n1").await;
    on(state, |f| f.cannot_restore = true);
    let operation = asks(state).await.unwrap();
    while sent(state).is_empty() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    reports(state, "n1").await;
    let error = deliver(state, "n1").await.unwrap_err();
    assert_eq!(error.code(), UNSETTLED);
    assert!(
        error.message().contains("firewall.ufw_restore_failed"),
        "{error}"
    );
    // Only the node can end it.
    assert!(state.operation_runs.request(operation.id));
    reports(state, "n1").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(is_running(&operation).await);
    assert!(fdb::retiring("n1").await.unwrap());
    // An Operation that is over all the same frees nothing.
    let finish = "UPDATE operations SET status = ?2 WHERE id = ?1";
    let set = async |status: &str| {
        let query = db::sql(finish).unwrap().bind(operation.id.to_string());
        query.bind(status).statement().await.unwrap();
    };
    set("failed").await;
    assert!(fdb::change_running("n1").await.unwrap());
    assert!(fdb::retiring("n1").await.unwrap());
    assert_eq!(asks(state).await.map(drop).unwrap_err_code(), TARGET_BUSY);
    set("running").await;
    assert_eq!(numbered("n1").await.wanted, before.wanted);

    on(state, Node::restore_ufw);
    reports(state, "n1").await;
    let ended = over(&operation).await;
    assert_eq!(ended.error_code.as_deref(), Some("firewall.unconfirmed"));
    assert_eq!(place(allow).await, is_waiting());
    assert!(!fdb::change_running("n1").await.unwrap());
    assert_eq!(sent(state).len(), 1);
}

trait Code {
    fn unwrap_err_code(self) -> &'static str;
}

impl Code for Result<(), NotReady> {
    fn unwrap_err_code(self) -> &'static str {
        match self {
            Err(NotReady::Refused(refusal)) => refusal.code,
            other => panic!("not refused: {other:?}"),
        }
    }
}

#[laravel::test(app = app)]
async fn rules_that_are_not_orbits_have_to_be_accepted_as_they_are_now(app: Application) {
    let state = &*crate::testing::state(&app).await;
    // More of them than an audit lists.
    let many: Vec<String> = (0..2000)
        .map(|n| format!("{}/tcp ALLOW IN 192.0.2.0/24 # client {n}", 1024 + n))
        .collect();
    shared_node(state, &[]).await;
    on(state, |f| f.ufw_rules.clone_from(&many));
    let listed = refusal(state, None).await;
    assert_eq!(listed.code, RULES_UNOWNED);
    let shown = listed.details.unwrap();
    assert_eq!(
        shown,
        json!({"rules": many, "ufw_rules_sha256": digest(state)})
    );

    let first = digest(state);
    on(state, |f| f.ufw_rules = vec![LOOKALIKE.into()]);
    let other = refusal(state, Some(first)).await;
    assert_eq!(other.code, RULES_UNOWNED);
    let shown = other.details.unwrap();
    assert_eq!(
        shown,
        json!({"rules": [LOOKALIKE], "ufw_rules_sha256": digest(state)})
    );
    // Whoever accepted a list that is gone hears of that too.
    on(state, |f| f.ufw_rules.clear());
    assert_eq!(refusal(state, Some(first)).await.code, RULES_CHANGED);
    // A secret in a comment is not repeated.
    on(state, |f| {
        f.ufw_rules = vec!["22/tcp ALLOW IN Anywhere # password=synthetic-pass-7f3a".into()]
    });
    let secret = refusal(state, None).await.details.unwrap().to_string();
    assert!(!secret.contains("synthetic-pass-7f3a"), "{secret}");
    assert!(sent(state).is_empty());
    assert!(!fdb::change_running("n1").await.unwrap());
}

/// A list is read once more when the retirement has its turn, an empty one too.
#[laravel::test(app = app)]
async fn a_list_that_changes_before_the_turn_ends_the_retirement(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[]).await;
    for accepted in [&[][..], &[CLIENT.to_owned()][..]] {
        on(state, |f| f.ufw_rules = accepted.to_vec());
        let turn = Queue::enter(state, "n1").await.unwrap();
        let operation = asks(state).await.unwrap();
        assert_eq!(operation.status, Status::Queued);
        on(state, |f| f.ufw_rules.push(LOOKALIKE.into()));
        drop(turn);
        let ended = over(&operation).await;
        assert_eq!(ended.error_code.as_deref(), Some(RULES_CHANGED));
        let listed = ended.result.unwrap();
        assert_eq!(listed["ufw_rules_sha256"], json!(digest(state)));
        assert_eq!(
            listed["rules"].as_array().unwrap().last().unwrap(),
            LOOKALIKE
        );
        assert_eq!(numbered("n1").await.switch, None);
    }
    assert!(sent(state).is_empty());
}

#[laravel::test(app = app)]
async fn a_list_that_nobody_can_read_whole_refuses(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[CLIENT]).await;
    let accepted = digest(state);
    let record = numbered("n1").await;
    for (error, code) in [
        ("firewall.ufw_unreadable: ufw's output is cut", UNREADABLE),
        (
            "firewall.ufw_rules_too_large: 9000 rules",
            "firewall.ufw_rules_too_large",
        ),
        (
            "firewall.ufw_manages_builtins: synthetic",
            "firewall.ufw_manages_builtins",
        ),
        ("firewall.ufw_inactive: ufw is off", "firewall.ufw_inactive"),
        ("no answer: password=synthetic-pass-7f3a", UNREADABLE),
    ] {
        on(state, |f| f.ufw_unreadable = Some(error));
        let refused = refusal(state, Some(accepted)).await;
        assert_eq!(refused.code, code, "{error}");
        assert!(
            !refused.why.contains("synthetic-pass-7f3a"),
            "{}",
            refused.why
        );
    }
    on(state, |f| {
        f.ufw_unreadable = None;
        // The list is empty, and its digest is of one that is not.
        f.ufw_answer = Some(Preflight {
            rules: Vec::new(),
            ufw_rules_sha256: accepted,
        });
    });
    for accepted in [None, Some(accepted)] {
        assert_eq!(refusal(state, accepted).await.code, UNREADABLE);
    }
    assert_eq!(numbered("n1").await, record);
    assert!(sent(state).is_empty());
}

#[laravel::test(app = app)]
async fn only_a_settled_shared_host_whose_agent_can_is_retired(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[]).await;
    let code = async || refusal(state, None).await.code;
    let row = numbered("n1").await;

    let known = state.node_states.known_roles("n1");
    let mut earlier = known.clone();
    earlier
        .capabilities
        .retain(|name| name != FIREWALL_UFW_RETIRE_CAPABILITY);
    state.node_states.record_known_roles("n1", earlier);
    assert_eq!(code().await, UNSUPPORTED);
    state.node_states.record_known_roles("n1", known);

    on(state, |f| f.coexists = false);
    reports(state, "n1").await;
    assert_eq!(code().await, COEXIST_REQUIRED);
    on(state, |f| f.coexists = true);
    reports(state, "n1").await;

    // A rule that failed would be missing in the table that decides then. One that waits comes along.
    waits("8096").await;
    let new = NewRule {
        node: "n1",
        action: "allow",
        port: "9000",
        protocol: "tcp",
        source: "any",
        label: None,
    };
    let failed = fdb::insert(&new, Utc::now()).await.unwrap();
    fdb::fail(failed, "firewall_rule.apply_failed")
        .await
        .unwrap();
    let refused = refusal(state, None).await;
    assert_eq!(refused.code, RULES_UNFINISHED);
    assert_eq!(
        refused.details.unwrap(),
        json!({"firewall_rules": [failed]})
    );
    fdb::delete(failed).await.unwrap();

    let running = super::super::super::tests::adds("n1", "deny", "25").await;
    assert_eq!(code().await, TARGET_BUSY);
    ended(&running).await;
    fdb::delete(running.rule).await.unwrap();

    crate::presence::test_go_offline(state, "n1", Utc::now()).await;
    assert_eq!(code().await, OFFLINE);
    assert_eq!(numbered("n1").await, row);
    assert!(sent(state).is_empty());
}

/// A queued retirement has done nothing yet: a cancel ends it, and a restart only has it wait for its turn again.
#[laravel::test(app = app)]
async fn a_queued_retirement_can_be_cancelled_and_waits_again_after_a_restart(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[]).await;
    let allow = waits("8096").await;
    let row = numbered("n1").await;
    let turn = Queue::enter(state, "n1").await.unwrap();
    let queued = asks(state).await.unwrap();
    assert!(fdb::change_running("n1").await.unwrap());
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(state.operation_runs.request(queued.id));
    assert_eq!(over(&queued).await.status, Status::Cancelled);
    assert_eq!(
        (numbered("n1").await, place(allow).await),
        (row, is_waiting())
    );

    let queued = asks(state).await.unwrap();
    // The job of the Hub that stopped never gets its turn.
    std::mem::forget(turn);
    restarts(state).await;
    let ended = over(&queued).await;
    assert_eq!(ended.status, Status::Succeeded, "{ended:?}");
    assert_eq!((sent(state).len(), place(allow).await), (1, is_active()));
}

/// The backup is from while the retirement ran. The Hub that a restore stopped heard the end and went on.
#[laravel::test(app = app)]
async fn a_restored_hub_learns_the_end_from_a_node_that_went_on(app: Application) {
    let state = &*crate::testing::state(&app).await;
    shared_node(state, &[]).await;
    let allow = waits("8096").await;
    let operation = unanswered(state).await;
    let candidate = applied(state).unwrap();
    on(state, |f| f.held.as_mut().unwrap().revision += 3);
    lose_answer(state);
    assert_eq!(over(&operation).await.status, Status::Succeeded);
    assert_eq!(place(allow).await, is_active());
    // Its records are older than what the node holds, so an operator decides.
    let hub = restarted(state);
    reports(&hub, "n1").await;
    let row = numbered("n1").await;
    assert_eq!((row.wanted, row.conflict), (Some(candidate), true));
    overrule(&hub, "n1").await.unwrap();
    assert_eq!(revision("n1").await, candidate.revision + 4);
    assert_eq!(on(state, |f| f.rules()), [allow.unsigned_abs()]);
}
