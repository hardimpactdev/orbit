//! A switch of one node's access: what it sends, how it ends, and what no other sender does meanwhile.

use orbit_proto::firewall::exposure::{Path, Protocol};
use orbit_proto::firewall::{BootUnitState, PolicyMode};

use super::*;
use crate::db::firewall::{Switch, Switched};
use crate::db::held_paths;
use crate::db::websockets::{Binding, NodeRecord, Side, bind};
use crate::firewall::exposures::{Opening, refresh};
use crate::firewall::paths;
use crate::firewall::snapshot::switch::{self, Done, LISTENER_UNRESOLVED, switch as switches};
use crate::operations::interrupt;
use crate::operations::kinds::firewall::ACCESS;

const ALL: [&str; 4] = [
    FIREWALL_SNAPSHOT_CAPABILITY,
    FIREWALL_STRICT_CAPABILITY,
    FIREWALL_GRANTS_CAPABILITY,
    FIREWALL_ACCESS_CAPABILITY,
];

/// An enrolled, connected node at `10.44.0.<last>` in sync, whose agent can switch.
async fn ready(state: &AppState, name: &str, last: u8) {
    node(state, name, Node::default()).await;
    db::set_nats_key(name, &format!("synthetic-{name}"))
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    db::vpn::set_wireguard_ip(name, Some([10, 44, 0, last].into()))
        .await
        .unwrap();
    fake::announce_switchable(state, name);
    deliver(state, name).await.unwrap();
    reports(state, name).await;
}

/// The Hub, its own node, and `n1` and `n2` ready for a switch.
async fn fleet(app: &Application) -> crate::testing::TestState {
    let state = crate::testing::state(app).await;
    crate::testing::record_serving().await;
    ready(&state, "n1", 10).await;
    ready(&state, "n2", 11).await;
    // The second one changed the addresses that peers of the first dial.
    deliver(&state, "n1").await.unwrap();
    reports(&state, "n1").await;
    state
}

async fn operation(node: &str, access: Access) -> Uuid {
    let input = json!({"access": access});
    operations::record(node, ACCESS, input).await.unwrap().id
}

async fn finished(operation: Uuid) {
    let mut op = db::get_operation(operation).await.unwrap().unwrap();
    operations::conclude(&mut op, Ok(Value::Null));
    db::finish_operation(&op).await.unwrap();
}

/// Switches `node` as its own Operation, to its end.
async fn switched(state: &AppState, node: &str, access: Access) -> Result<Done, JobError> {
    let operation = operation(node, access).await;
    let done = switches(state, node, operation, access).await;
    finished(operation).await;
    done
}

/// The revision, the access on record, and the access of the table the node holds.
async fn shown(state: &AppState, node: &str) -> (u64, Access, Access) {
    let row = numbered(node).await;
    let table = state.bus.agent().unwrap().firewall(node, |f| f.access());
    (row.wanted.unwrap().revision, row.access, table)
}

/// The snapshots that `node` was sent, by any order: revision and access.
fn sent(state: &AppState, node: &str) -> Vec<(u64, String)> {
    let runs = state.bus.agent().unwrap().runs();
    let to = runs.iter().filter(|run| run.node == node);
    let snapshots = to.filter_map(|run| {
        let of = ["snapshot", orbit_proto::firewall::SNAPSHOT_PARAM].map(|key| &run.params[key]);
        of.into_iter()
            .find(|snapshot| snapshot.is_object())
            .cloned()
    });
    snapshots
        .map(|snapshot| {
            let access = snapshot["access"].as_str().unwrap_or("none").to_owned();
            (snapshot["revision"].as_u64().unwrap(), access)
        })
        .collect()
}

async fn connect(state: &AppState, node: &str, cid: u64) {
    let conn = presence::ConnId::new("test", cid);
    presence::test_connect(state, node, conn, Utc::now()).await;
}

/// Runs a switch until the node holds its answer back.
async fn unanswered_switch(
    state: &AppState,
    node: &str,
    access: Access,
) -> (Uuid, tokio::task::JoinHandle<Result<Done, JobError>>) {
    let agent = state.bus.agent().unwrap();
    agent.hold_kind(action::FIREWALL_APPLY);
    let id = operation(node, access).await;
    let (hub, name) = (state.clone(), node.to_owned());
    let task = laravel::task::spawn(async move { switches(&hub, &name, id, access).await });
    agent.wait_for_held_receipt().await;
    agent.hold(false);
    (id, task)
}

#[laravel::test(app = app)]
async fn a_node_goes_strict_and_back_and_no_other_node_gets_a_revision(app: Application) {
    let state = &*fleet(&app).await;
    let other = (numbered("n2").await, sent(state, "n2"));
    let start = revision("n1").await;
    let mut before = start;
    for access in [Access::Strict, Access::Legacy, Access::Strict] {
        let rule = held(state, "n1", "allow", "8080").await;
        let done = switched(state, "n1", access).await.unwrap();
        assert!(done.changed && done.revision > before, "{done:?}");
        before = done.revision;
        assert_eq!(shown(state, "n1").await, (before, access, access));
        // The operator's rules stay in force.
        let rules = state.bus.agent().unwrap().firewall("n1", |f| f.rules());
        assert_eq!(rules, [rule.rule.unsigned_abs()]);
        let row = numbered("n1").await;
        assert_eq!((row.switch, row.reserved, row.stale), (None, before, false));

        // A repeat finds it there, and sends nothing.
        let orders = sent(state, "n1");
        let again = switched(state, "n1", access).await.unwrap();
        assert_eq!((again.changed, again.revision), (false, before));
        // Every ordinary snapshot has the same access from now on, under the same number while nothing changed.
        reports(state, "n1").await;
        refresh(state).await;
        assert_eq!(sent(state, "n1"), orders);
        operations::send_action(state, "n1", action::NODE_CONVERGE, json!({}))
            .await
            .unwrap();
        let last = sent(state, "n1").pop();
        assert_eq!(last, Some((before, access.as_str().to_owned())));
        removed(state, "n1", &rule).await;
        before = revision("n1").await;
        assert_eq!(shown(state, "n1").await, (before, access, access));
    }
    refresh(state).await;
    assert_eq!((numbered("n2").await, sent(state, "n2")), other);
}

#[laravel::test(app = app)]
async fn an_unconfirmed_switch_keeps_legacy_and_fails_with_the_reason(app: Application) {
    let state = &*fleet(&app).await;
    let agent = state.bus.agent().unwrap();
    let before = shown(state, "n1").await;
    agent.firewall("n1", |f| f.reverts = true);
    let id = operation("n1", Access::Strict).await;
    let error = switches(state, "n1", id, Access::Strict).await.unwrap_err();
    assert_eq!(error.code(), "firewall.unconfirmed");
    let text = error.message();
    assert!(
        text.contains("keeps legacy access") && text.contains("reached no Hub"),
        "{text}"
    );
    let kept = fdb::switched(id).await.unwrap().unwrap();
    assert!(matches!(
        kept,
        Switched::Kept {
            access: Access::Legacy,
            ..
        }
    ));
    finished(id).await;
    let row = numbered("n1").await;
    assert_eq!((row.access, row.switch), (Access::Legacy, None));
    assert_eq!(agent.firewall("n1", |f| f.access()), Access::Legacy);
    assert_eq!(row.reserved, before.0 + 1);

    // An order the node refuses before it loads anything ends the same way, with that reason.
    agent.firewall("n1", |f| {
        f.reverts = false;
        f.fails = Some("firewall.zone_unresolved");
    });
    let error = switched(state, "n1", Access::Strict).await.unwrap_err();
    assert_eq!(error.code(), "firewall.zone_unresolved");
    agent.firewall("n1", |f| f.fails = None);
    // It takes the ordinary number that follows once it can.
    refresh(state).await;
    reports(state, "n1").await;
    assert_eq!(shown(state, "n1").await.2, Access::Legacy);
    // And the next one works, above both.
    let done = switched(state, "n1", Access::Strict).await.unwrap();
    assert!(done.revision > before.0 + 2);
}

#[laravel::test(app = app)]
async fn an_ordinary_snapshot_during_or_after_a_failed_switch_carries_legacy(app: Application) {
    let state = &*fleet(&app).await;
    let agent = state.bus.agent().unwrap();
    agent.firewall("n1", |f| f.reverts = true);
    let (id, task) = unanswered_switch(state, "n1", Access::Strict).await;
    let candidate = numbered("n1").await.switch.unwrap().candidate.applied;
    // A converge and the derivation of a changed record come in while the order is under way.
    let hub = state.clone();
    let converge = laravel::task::spawn(async move {
        operations::send_action(&hub, "n1", action::NODE_CONVERGE, json!({})).await
    });
    refresh(state).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sent(state, "n1").pop().unwrap().0, candidate.revision);
    agent.firewall("n1", |f| f.reverts = false);
    state.bus.release_held();
    task.await.unwrap().unwrap_err();
    finished(id).await;
    converge.await.unwrap().unwrap();
    let added = held(state, "n1", "deny", "25").await;
    refresh(state).await;
    let after = sent(state, "n1");
    let after: Vec<_> = after
        .iter()
        .skip_while(|(revision, _)| *revision != candidate.revision)
        .skip(1)
        .collect();
    assert!(after.len() >= 3, "{after:?}");
    for (revision, access) in after {
        assert!(*revision > candidate.revision, "a late order is stale");
        assert_eq!(access, "legacy");
    }
    assert_eq!(shown(state, "n1").await.1, Access::Legacy);
    assert_eq!(
        agent.firewall("n1", |f| f.rules()),
        [added.rule.unsigned_abs()]
    );
}

/// The answer is lost, and the Hub restarts too. While the node has the change under way it settles nothing, and nobody sends anything.
#[laravel::test(app = app)]
async fn lost_answer_and_hub_restart_are_settled_from_the_report(app: Application) {
    let first = fleet(&app).await;
    let mut from = Access::Legacy;
    for (access, commits, restart) in [
        (Access::Strict, false, true),
        (Access::Strict, false, false),
        (Access::Strict, true, true),
        (Access::Legacy, false, true),
        (Access::Legacy, true, false),
    ] {
        let case = format!("{access:?} {commits} {restart}");
        let state = &*first;
        let agent = state.bus.agent().unwrap();
        let before = agent.firewall("n1", |f| f.clone());
        let (id, task) = unanswered_switch(state, "n1", access).await;
        let candidate = numbered("n1").await.switch.unwrap().candidate.applied;
        let after = agent.firewall("n1", |f| f.clone());
        // The node still waits for the Hub: it names the confirmed snapshot, and that a change is under way.
        agent.keep_firewall(
            "n1",
            Node {
                under_way: Some(Progress::Busy),
                ..before.clone()
            },
        );
        let orders = sent(state, "n1").len();
        let hub = if restart {
            task.abort();
            restarted(state)
        } else {
            state.clone()
        };
        lose_answer(state);
        let task = if restart {
            assert!(task.await.unwrap_err().is_cancelled(), "{case}");
            let hub = hub.clone();
            laravel::task::spawn(async move { switch::recover(&hub, "n1", id).await })
        } else {
            task
        };
        for under_way in [Progress::Busy, Progress::Waiting, Progress::Unknown] {
            agent.firewall("n1", |f| f.under_way = Some(under_way));
            // Every other sender comes by: a report, a converge, one of an operator, and a rule.
            let error = deliver(&hub, "n1").await.unwrap_err();
            assert_eq!(error.code(), CHANGE_UNFINISHED, "{case}");
            overrule(&hub, "n1").await.unwrap_err();
            beside(&hub, "n1", action::NODE_CONVERGE)
                .await
                .err()
                .unwrap();
        }
        reports(&hub, "n1").await;
        let row = numbered("n1").await;
        assert_eq!(row.access, from, "{case}");
        assert_eq!(row.switching(), Some(candidate), "{case}");
        assert!(!row.switch.unwrap().retired, "{case}: it can still confirm");
        assert!(fdb::issued("n1", candidate).await.unwrap(), "{case}");
        assert!(!task.is_finished(), "{case}");
        assert_eq!(sent(state, "n1").len(), orders, "{case}");

        // It ends, and the node says how.
        if commits {
            agent.keep_firewall("n1", after);
        } else {
            let error = "firewall.unconfirmed: synthetic".to_owned();
            let reverted = orbit_proto::firewall::Reverted {
                applied: candidate,
                error,
            };
            agent.keep_firewall(
                "n1",
                Node {
                    reverted: Some(reverted),
                    ..before
                },
            );
        }
        connect(&hub, "n1", 50 + candidate.revision).await;
        reports(&hub, "n1").await;
        let ended = task.await.unwrap();
        // The outcome reads the same when the Hub restarts once more before the Operation ended.
        let again = switch::recover(&restarted(state), "n1", id).await;
        let code =
            |ended: &Result<Done, JobError>| ended.as_ref().err().map(|e| e.code().to_owned());
        assert_eq!(code(&again), code(&ended), "{case}");
        finished(id).await;
        let row = numbered("n1").await;
        assert_eq!(row.switch, None, "{case}");
        // Nothing carried the other access a second time.
        let again = sent(state, "n1");
        let candidates = again.iter().filter(|(r, _)| *r == candidate.revision);
        assert_eq!(candidates.count(), 1, "{case}");
        if commits {
            assert_eq!(ended.unwrap().revision, candidate.revision, "{case}");
            assert_eq!(row.access, access, "{case}");
            from = access;
        } else {
            assert_eq!(ended.unwrap_err().code(), "firewall.unconfirmed", "{case}");
            assert_eq!(row.access, from, "{case}");
            assert!(!fdb::issued("n1", candidate).await.unwrap(), "{case}");
            deliver(&hub, "n1").await.unwrap();
            assert!(revision("n1").await > candidate.revision, "{case}");
        }
        assert_eq!(agent.firewall("n1", |f| f.access()), from, "{case}");
        reports(state, "n1").await;
    }
}

/// The Hub stops between saving the candidate and sending it, and the node knows nothing of it.
#[laravel::test(app = app)]
async fn a_candidate_that_was_never_sent_is_given_up_and_its_revision_never_used_again(
    app: Application,
) {
    let state = &*fleet(&app).await;
    let before = numbered("n1").await;
    let id = operation("n1", Access::Strict).await;
    let interrupted = switch::recover(state, "n1", id).await.unwrap_err();
    assert_eq!(interrupted.code(), interrupt::CODE, "nothing was saved");

    let mut candidate = Snapshot::new(9, Vec::new(), state.firewall_ports.transport(), Vec::new());
    candidate.access = Some(Access::Strict);
    let saved = Switch {
        operation: id,
        access: Access::Strict,
        candidate: fdb::Ahead {
            applied: candidate.applied(),
            exposures: candidate.strict_digest(),
            peer_addresses: None,
            sources: None,
            recorded: before.recorded.unwrap(),
        },
        retired: false,
    };
    assert!(!fdb::issued("n1", candidate.applied()).await.unwrap());
    assert!(
        !fdb::reserve("n1", &Default::default(), &saved)
            .await
            .unwrap()
    );
    assert!(fdb::reserve("n1", &before, &saved).await.unwrap());
    // Before and after a restart the Hub confirms exactly this one to exactly this node.
    let row = numbered("n1").await;
    assert_eq!((row.wanted, row.reserved), (before.wanted, 9));
    assert!(fdb::issued("n1", candidate.applied()).await.unwrap());
    assert!(!fdb::issued("n2", candidate.applied()).await.unwrap());
    let other = Applied {
        revision: 10,
        ..candidate.applied()
    };
    assert!(!fdb::issued("n1", other).await.unwrap());

    let state = &restarted(state);
    let error = switch::recover(state, "n1", id).await.unwrap_err();
    assert_eq!(error.code(), interrupt::CODE);
    finished(id).await;
    let row = numbered("n1").await;
    assert_eq!((row.access, &row.switch), (Access::Legacy, &None));
    assert_eq!(row.wanted.unwrap().revision, 10, "above the one given up");
    assert!(!fdb::issued("n1", candidate.applied()).await.unwrap());
    // An Operation that ended reserves nothing.
    assert!(!fdb::reserve("n1", &row, &saved).await.unwrap());
}

/// The backup is from before the switch, so its records say legacy, and so does the last report that this Hub can find.
#[laravel::test(app = app)]
async fn a_restored_backup_from_before_the_switch_leaves_the_node_strict(app: Application) {
    let state = fleet(&app).await;
    let agent = state.bus.agent().unwrap();
    let backup = numbered("n1").await;
    let stale = fake::report(&state, "n1");
    switched(&state, "n1", Access::Strict).await.unwrap();
    let strict = agent.firewall("n1", |f| f.held.clone()).unwrap();
    for (at, first) in ["report", "converge", "operator", "rule", "look"]
        .into_iter()
        .enumerate()
    {
        for cached in [true, false] {
            let case = format!("{first}, with a cached report: {cached}");
            fdb::set_access("n1", Access::Legacy).await.unwrap();
            let beside = fdb::Beside {
                peer_addresses: backup.peer_addresses.as_ref(),
                exposures: backup.exposures,
                recorded: backup.recorded,
                sources: backup.sources.clone(),
                access: Some(Access::Legacy),
            };
            fdb::number("n1", backup.wanted.unwrap(), beside, None)
                .await
                .unwrap();
            db::sql("UPDATE nodes SET firewall_reserved = 0")
                .unwrap()
                .statement()
                .await
                .unwrap();
            agent.keep_firewall(
                "n1",
                Node {
                    held: Some(strict.clone()),
                    ..Node::default()
                },
            );
            let hub = &restarted(&state);
            state.node_states.forget("n1");
            fake::announce_switchable(hub, "n1");
            if cached {
                let mut old = stale.clone();
                old.observed_at = Utc::now();
                assert!(hub.node_states.record(old, Utc::now()));
            }
            let orders = sent(hub, "n1").len();
            match first {
                "report" => {
                    connect(hub, "n1", 100 + at as u64 * 2 + u64::from(cached)).await;
                    reports(hub, "n1").await;
                }
                "converge" => {
                    operations::send_action(hub, "n1", action::NODE_CONVERGE, json!({}))
                        .await
                        .unwrap();
                }
                "rule" => {
                    let added = adds("n1", "deny", "26").await;
                    change(hub, "n1", &added).await.unwrap_err();
                    ended(&added).await;
                    fdb::delete(added.rule).await.unwrap();
                }
                "look" => look(hub, "n1").await.unwrap(),
                _ => {}
            }
            assert_eq!(sent(hub, "n1").len(), orders, "{case}");
            if first != "operator" {
                let row = numbered("n1").await;
                assert_eq!((row.access, row.conflict), (Access::Strict, true), "{case}");
                assert_eq!(
                    agent.firewall("n1", |f| f.applied()),
                    Some(strict.applied()),
                    "{case}"
                );
            }
            // An operator's converge replaces the records' older policy, never the access.
            overrule(hub, "n1").await.unwrap();
            let (revision, row, table) = shown(hub, "n1").await;
            assert_eq!((row, table), (Access::Strict, Access::Strict), "{case}");
            assert!(revision > strict.revision, "{case}");
            assert_eq!(sent(hub, "n1").pop().unwrap().1, "strict", "{case}");
        }
    }
    // Only a deliberate switch goes back, also from a firewall that this Hub never sent.
    let mut foreign = strict;
    foreign.revision = 900;
    agent.firewall("n1", |f| f.held = Some(foreign));
    fdb::set_access("n1", Access::Legacy).await.unwrap();
    let done = switched(&state, "n1", Access::Legacy).await.unwrap();
    assert!(done.changed && done.revision > 900);
    assert_eq!(shown(&state, "n1").await.2, Access::Legacy);
}

#[laravel::test(app = app)]
async fn a_rule_change_and_a_switch_never_overlap(app: Application) {
    let state = &*fleet(&app).await;
    let agent = state.bus.agent().unwrap();
    assert!(!fdb::change_running("n1").await.unwrap());
    let (id, task) = unanswered_switch(state, "n1", Access::Strict).await;
    assert!(fdb::change_running("n1").await.unwrap());
    assert!(!fdb::change_running("n2").await.unwrap());
    let added = adds("n1", "deny", "25").await;
    let (hub, rule) = (state.clone(), added.clone());
    let changing = laravel::task::spawn(async move { change(&hub, "n1", &rule).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let candidate = sent(state, "n1").pop().unwrap();
    assert_eq!(candidate.1, "strict");
    assert_eq!(agent.firewall("n1", |f| f.rules()), [0u64; 0]);
    state.bus.release_held();
    task.await.unwrap().unwrap();
    finished(id).await;
    changing.await.unwrap().unwrap();
    ended(&added).await;
    let last = sent(state, "n1").pop().unwrap();
    assert_eq!(last, (candidate.0 + 1, "strict".into()));

    // And the other way round: the switch waits for the rule, and carries it.
    let second = adds("n1", "deny", "26").await;
    let changing = unanswered(state, "n1", &second).await;
    let id = operation("n1", Access::Legacy).await;
    let hub = state.clone();
    let task = laravel::task::spawn(async move { switches(&hub, "n1", id, Access::Legacy).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(numbered("n1").await.switch, None);
    state.bus.release_held();
    changing.await.unwrap().unwrap();
    ended(&second).await;
    task.await.unwrap().unwrap();
    finished(id).await;
    assert_eq!(agent.firewall("n1", |f| f.rules()).len(), 2);
    assert_eq!(shown(state, "n1").await.2, Access::Legacy);
}

#[laravel::test(app = app)]
async fn a_failed_return_to_legacy_reports_strict(app: Application) {
    let state = &*fleet(&app).await;
    let agent = state.bus.agent().unwrap();
    switched(state, "n1", Access::Strict).await.unwrap();
    agent.firewall("n1", |f| f.reverts = true);
    let id = operation("n1", Access::Legacy).await;
    let error = switches(state, "n1", id, Access::Legacy).await.unwrap_err();
    finished(id).await;
    assert_eq!(error.code(), "firewall.unconfirmed");
    assert!(error.message().contains("keeps strict access"), "{error}");
    let report = fake::report(state, "n1").firewall.unwrap();
    assert_eq!(report.access, Some(Access::Strict));
    let row = numbered("n1").await;
    assert_eq!((row.access, row.switch), (Access::Strict, None));
    agent.firewall("n1", |f| f.reverts = false);
    connect(state, "n1", 60).await;
    reports(state, "n1").await;
    let (revision, access, table) = shown(state, "n1").await;
    assert!(revision > row.reserved);
    assert_eq!((access, table), (Access::Strict, Access::Strict));
}

/// What a node says that does not fit together settles nothing.
#[laravel::test(app = app)]
async fn contradictory_evidence_keeps_a_switch_unsettled(app: Application) {
    let state = &*fleet(&app).await;
    let agent = state.bus.agent().unwrap();
    let before = agent.firewall("n1", |f| f.clone());
    let (id, task) = unanswered_switch(state, "n1", Access::Strict).await;
    task.abort();
    lose_answer(state);
    let _ = task.await;
    let hub = &restarted(state);
    let after = agent.firewall("n1", |f| f.clone());
    let mut older = after.clone();
    older.held.as_mut().unwrap().revision = 1;
    let silent = Node {
        silent: true,
        ..after.clone()
    };
    // Strict with an older number, and an agent that was switched back and does not say its access.
    for (says, node) in [("older", older), ("silent", silent)] {
        agent.keep_firewall("n1", node);
        let error = deliver(hub, "n1").await.unwrap_err();
        assert_eq!(error.code(), CHANGE_UNFINISHED, "{says}");
        let row = numbered("n1").await;
        assert_eq!(row.access, Access::Legacy, "{says}");
        assert!(row.switch.is_some(), "{says}");
    }
    // One that never got the order, and says so, ends it. The Hub gave it up before it asked for the last time.
    agent.keep_firewall("n1", before);
    let error = switch::recover(hub, "n1", id).await.unwrap_err();
    finished(id).await;
    assert_eq!(error.code(), interrupt::CODE);
    assert_eq!(numbered("n1").await.switch, None);
}

/// The one agent in the fleet that keeps numbered snapshots and does not say its access is the one from before this. It has only ever
/// been sent legacy access.
#[laravel::test(app = app)]
async fn an_agent_from_before_the_access_report_gets_a_snapshot_only_with_legacy_proof(
    app: Application,
) {
    let state = &*fleet(&app).await;
    let agent = state.bus.agent().unwrap();
    let earlier = [
        FIREWALL_SNAPSHOT_CAPABILITY,
        FIREWALL_STRICT_CAPABILITY,
        FIREWALL_GRANTS_CAPABILITY,
    ];
    fake::announce_only(state, "n1", &earlier);
    agent.firewall("n1", |f| f.silent = true);
    reports(state, "n1").await;
    // It holds what this Hub gave it, so the ordinary refresh goes on.
    let first = held(state, "n1", "deny", "25").await;
    let second = held(state, "n1", "deny", "26").await;
    overrule(state, "n1").await.unwrap();
    let current = agent.firewall("n1", |f| f.held.clone()).unwrap();
    // A former number of this Hub is proof as well.
    agent.firewall("n1", |f| {
        let held = f.held.as_mut().unwrap();
        held.revision -= 1;
        held.rules.pop();
    });
    deliver(state, "n1").await.unwrap();
    assert_eq!(
        agent.firewall("n1", |f| f.held.clone()),
        Some(current.clone())
    );

    let orders = sent(state, "n1").len();
    let strict = Snapshot {
        access: Some(Access::Strict),
        ..current.clone()
    };
    let older = Snapshot {
        revision: 1,
        rules: Vec::new(),
        ..strict.clone()
    };
    for (case, held) in [("missing", None), ("foreign", Some(older))] {
        agent.firewall("n1", |f| {
            f.before.clone_from(&current.rules);
            f.held = held;
        });
        let error = deliver(state, "n1").await.unwrap_err();
        assert_eq!(error.code(), ACCESS_UNKNOWN, "{case}");
        let error = overrule(state, "n1").await.unwrap_err();
        assert_eq!(error.code(), ACCESS_UNKNOWN, "{case}");
        // An order about something else goes without it, since it can bring the newer agent.
        let without = beside(state, "n1", action::NODE_CONVERGE).await.unwrap();
        assert!(without.is_none(), "{case}");
    }
    // Strict under the current number is another content: a conflict that stands, and no operator goes past it either.
    agent.firewall("n1", |f| f.held = Some(strict.clone()));
    assert_eq!(
        deliver(state, "n1").await.unwrap()["skipped"],
        REVISION_CONFLICT
    );
    let error = overrule(state, "n1").await.unwrap_err();
    assert_eq!(error.code(), ACCESS_UNKNOWN);
    assert_eq!(sent(state, "n1").len(), orders);

    // Back on what it was given, its report still says that something is under way, or that it was strict once.
    agent.firewall("n1", |f| f.held = Some(current.clone()));
    db::sql("UPDATE nodes SET firewall_conflict = 0")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let says = |waits: bool, access| {
        let mut report = fake::report(state, "n1");
        let firewall = report.firewall.as_mut().unwrap();
        firewall.unconfirmed = waits.then_some(Unconfirmed::Waiting);
        firewall.access = access;
        assert!(state.node_states.record(report, Utc::now()));
    };
    for (waits, access, code) in [
        (true, None, CHANGE_UNFINISHED),
        (false, Some(Access::Strict), ACCESS_UNKNOWN),
    ] {
        says(waits, access);
        let error = deliver(state, "n1").await.unwrap_err();
        assert_eq!(error.code(), code);
    }
    says(false, None);
    deliver(state, "n1").await.unwrap();

    // None of it is proof for a switch, whichever way.
    for access in [Access::Strict, Access::Legacy] {
        let error = switched(state, "n1", access).await.unwrap_err();
        assert_eq!(error.code(), switch::AGENT_OUTDATED);
    }
    // Nor for an agent that says it can report and does not.
    fake::announce_switchable(state, "n1");
    assert_eq!(
        deliver(state, "n1").await.unwrap_err().code(),
        ACCESS_UNKNOWN
    );
    assert_eq!(sent(state, "n1").len(), orders);
    agent.firewall("n1", |f| f.silent = false);
    for rule in [&first, &second] {
        removed(state, "n1", rule).await;
    }
    reports(state, "n1").await;
    switched(state, "n1", Access::Strict).await.unwrap();

    // A strict node whose agent takes no strict access any more: a snapshot without the member would open it.
    fake::announce_only(
        state,
        "n1",
        &[FIREWALL_SNAPSHOT_CAPABILITY, FIREWALL_ACCESS_CAPABILITY],
    );
    let orders = sent(state, "n1").len();
    let error = overrule(state, "n1").await.unwrap_err();
    assert_eq!(error.code(), ACCESS_UNKNOWN);
    assert_eq!(sent(state, "n1").len(), orders);
}

/// `n1` runs the listener that the web side of an Instance on `dev` uses. The answer changes what is known of it.
async fn listener(state: &AppState) -> i64 {
    let now = Utc::now();
    ready(state, "dev", 12).await;
    db::set_role("n1", "websocket", "active", now)
        .await
        .unwrap();
    db::sql("UPDATE nodes SET host = wireguard_ip WHERE wireguard_ip IS NOT NULL")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let record = NodeRecord {
        node: "n1".into(),
        epoch: "e".into(),
        revision: 1,
        address: "10.44.0.10".into(),
        bridge_address: None,
        applied_at: now,
    };
    db::websockets::record_node(&record).await.unwrap();
    let secret = db::encrypt("synthetic".to_owned()).await.unwrap();
    db::sql(
        "INSERT INTO websocket_apps (id, name, app_id, key, secret, credential_generation, created_at, revision)
         VALUES (1, 'chat', '1', 'k', ?1, 1, ?2, 1)",
    )
    .unwrap()
    .bind(&secret)
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();
    let instance = crate::testing::instance_on("dev", "shop", "laravel-app", "active").await;
    db::websockets::set_target(instance, 1, now).await.unwrap();
    for name in ["n1", "n2", "dev"] {
        deliver(state, name).await.unwrap();
        reports(state, name).await;
    }
    instance
}

/// The ports that the table of `node` opens to the address of `dev`.
fn admits(state: &AppState, node: &str) -> Vec<u16> {
    let held = state
        .bus
        .agent()
        .unwrap()
        .firewall(node, |f| f.held.clone());
    let held = held.unwrap();
    let to_dev = |source: &Source| match source {
        Source::Set(set) => held.source_sets[set].contains(&[10, 44, 0, 12].into()),
        Source::Any => false,
    };
    let exposures = held.exposures.iter().filter(|e| to_dev(&e.source));
    exposures.map(|exposure| exposure.port.get()).collect()
}

#[laravel::test(app = app)]
async fn an_unresolved_side_refuses_the_switch_until_it_is_settled(app: Application) {
    let state = &*fleet(&app).await;
    let instance = listener(state).await;
    let record = async || db::get_node("n1").await.unwrap().unwrap();
    db::sql("UPDATE instances SET worker_node = node")
        .unwrap()
        .statement()
        .await
        .unwrap();
    for side in [Side::Web, Side::Worker] {
        bind(instance, side, &Binding::Unresolved).await.unwrap();
        let (before, orders) = (numbered("n1").await, sent(state, "n1"));
        let name = match side {
            Side::Web => "web",
            Side::Worker => "worker",
        };
        let asked = switch::refuse(state, &record().await, Access::Strict).await;
        let ran = switched(state, "n1", Access::Strict).await;
        for refused in [asked.unwrap_err(), ran.unwrap_err()] {
            assert_eq!(refused.code(), LISTENER_UNRESOLVED);
            let named = format!("Instance {instance} ({name})");
            assert!(refused.message().contains(&named), "{refused}");
        }
        assert_eq!((numbered("n1").await, sent(state, "n1")), (before, orders));
        // A node that cannot have that listener is not held up, and neither is the way back.
        let other = db::get_node("n2").await.unwrap().unwrap();
        switch::refuse(state, &other, Access::Strict).await.unwrap();
        switch::refuse(state, &record().await, Access::Legacy)
            .await
            .unwrap();
        bind(instance, side, &Binding::None).await.unwrap();
    }
    switched(state, "n2", Access::Strict).await.unwrap();

    // It is certain at the request. By the time that the candidate would be numbered it is not.
    bind(instance, Side::Web, &Binding::To("n1".into()))
        .await
        .unwrap();
    deliver(state, "n1").await.unwrap();
    reports(state, "n1").await;
    let queue = Queue::enter(state, "n1").await.unwrap();
    switch::refuse(state, &record().await, Access::Strict)
        .await
        .unwrap();
    let (before, orders) = (numbered("n1").await, sent(state, "n1"));
    let id = operation("n1", Access::Strict).await;
    let hub = state.clone();
    let task = laravel::task::spawn(async move { switches(&hub, "n1", id, Access::Strict).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    bind(instance, Side::Web, &Binding::Unresolved)
        .await
        .unwrap();
    drop(queue);
    let refused = task.await.unwrap().unwrap_err();
    finished(id).await;
    assert_eq!(refused.code(), LISTENER_UNRESOLVED);
    assert_eq!((numbered("n1").await, sent(state, "n1")), (before, orders));

    // A deploy settles it. The strict table admits the side, and goes on to when it comes in doubt while the switch runs.
    bind(instance, Side::Web, &Binding::To("n1".into()))
        .await
        .unwrap();
    let (id, task) = unanswered_switch(state, "n1", Access::Strict).await;
    bind(instance, Side::Web, &Binding::Unresolved)
        .await
        .unwrap();
    let mut sequence = sent(state, "n1");
    state.bus.release_held();
    let done = task.await.unwrap().unwrap();
    finished(id).await;
    refresh(state).await;
    assert_eq!(shown(state, "n1").await.2, Access::Strict);
    assert_eq!(admits(state, "n1"), [8443]);
    assert_eq!(sequence.pop(), Some((done.revision, "strict".into())));
}

/// Runs `open` for a new path from `dev` to `port` of `n1` as an Operation of its own, which is held up until it is open.
fn attaches(
    state: &AppState,
    port: u16,
) -> (
    Arc<std::sync::atomic::AtomicBool>,
    tokio::task::JoinHandle<db::Operation>,
) {
    let wrote = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (hub, writes) = (state.clone(), Arc::clone(&wrote));
    let way = Opening {
        node: "n1".into(),
        consumer: Some("dev".into()),
        service: "database".into(),
        zone: Zone::Wireguard,
        port,
        protocol: Protocol::Tcp,
        path: Path::Docker,
        at: None,
    };
    let task = laravel::task::spawn(async move {
        let op = operations::record("dev", "proof.attach", json!({})).await;
        let ran = operations::run_and_wait(&hub, op.unwrap(), move |state| async move {
            paths::open(&state, vec![way]).await?;
            writes.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(
                json!({"admits": admits(&state, "n1"), "access": state.bus.agent().unwrap().firewall("n1", |f| f.access())}),
            )
        });
        ran.await.unwrap()
    });
    (wrote, task)
}

#[laravel::test(app = app)]
async fn an_attach_during_the_switch_writes_nothing_until_the_strict_table_admits_it(
    app: Application,
) {
    let state = &*fleet(&app).await;
    ready(state, "dev", 12).await;
    deliver(state, "n1").await.unwrap();
    reports(state, "n1").await;
    let written =
        |wrote: &std::sync::atomic::AtomicBool| wrote.load(std::sync::atomic::Ordering::SeqCst);
    // It starts while the candidate is on its way.
    let (id, task) = unanswered_switch(state, "n1", Access::Strict).await;
    let candidate = revision("n1").await + 1;
    let (wrote, attach) = attaches(state, 5432);
    while held_paths::list().await.unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!written(&wrote) && !attach.is_finished());
    assert_eq!(sent(state, "n1").pop(), Some((candidate, "strict".into())));
    state.bus.release_held();
    task.await.unwrap().unwrap();
    let op = attach.await.unwrap();
    finished(id).await;
    assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
    assert_eq!(
        op.result.unwrap(),
        json!({"admits": [5432], "access": "strict"})
    );
    let mut orders = sent(state, "n1");
    orders.retain(|(revision, _)| *revision >= candidate);
    assert_eq!(
        orders,
        [
            (candidate, "strict".to_owned()),
            (candidate + 1, "strict".to_owned())
        ]
    );
    refresh(state).await;
    switched(state, "n1", Access::Legacy).await.unwrap();

    // It starts once the switch is recorded and has yet to get its turn. The candidate has the path then.
    let queue = Queue::enter(state, "n1").await.unwrap();
    let id = operation("n1", Access::Strict).await;
    let (wrote, attach) = attaches(state, 5433);
    while held_paths::list().await.unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!written(&wrote), "a node about to be strict is waited for");
    let hub = state.clone();
    let task = laravel::task::spawn(async move { switches(&hub, "n1", id, Access::Strict).await });
    drop(queue);
    let op = attach.await.unwrap();
    task.await.unwrap().unwrap();
    finished(id).await;
    assert_eq!(op.result.unwrap()["admits"], json!([5433]));

    // A switch that fails holds nobody up: the node admits the path as before.
    switched(state, "n1", Access::Legacy).await.unwrap();
    let agent = state.bus.agent().unwrap();
    agent.firewall("n1", |f| f.reverts = true);
    let (id, task) = unanswered_switch(state, "n1", Access::Strict).await;
    agent.firewall("n1", |f| f.reverts = false);
    let (_, attach) = attaches(state, 5434);
    tokio::time::sleep(Duration::from_millis(20)).await;
    state.bus.release_held();
    task.await.unwrap().unwrap_err();
    finished(id).await;
    let op = attach.await.unwrap();
    assert_eq!(
        op.result.unwrap(),
        json!({"admits": [5434], "access": "legacy"})
    );
}

/// The candidate names the address of a node that leaves while the switch runs. Nobody gets that address until the strict node let it go.
#[laravel::test(app = app)]
async fn an_address_that_the_candidate_admits_stays_reserved(app: Application) {
    let state = &*fleet(&app).await;
    db::insert_node("admin", "10.44.0.30", &[], Utc::now())
        .await
        .unwrap();
    db::vpn::set_wireguard_ip("admin", Some([10, 44, 0, 30].into()))
        .await
        .unwrap();
    let hub = crate::testing::SERVING_NODE;
    db::access::add_grant("admin", hub, Utc::now())
        .await
        .unwrap();
    let waiting = async || {
        db::address_waits::waiting("10.44.0.30", "next")
            .await
            .unwrap()
    };
    for (confirms, expected) in [(false, vec![]), (true, vec!["n1".to_owned()])] {
        deliver(state, "n1").await.unwrap();
        reports(state, "n1").await;
        let agent = state.bus.agent().unwrap();
        agent.firewall("n1", |f| f.reverts = !confirms);
        let (id, task) = unanswered_switch(state, "n1", Access::Strict).await;
        agent.firewall("n1", |f| f.reverts = false);
        db::vpn::set_wireguard_ip("admin", None).await.unwrap();
        assert_eq!(waiting().await, ["n1"], "while nobody knows how it ends");
        state.bus.release_held();
        assert_eq!(task.await.unwrap().is_ok(), confirms);
        finished(id).await;
        assert_eq!(waiting().await, expected);
        if !confirms {
            let again = Some([10, 44, 0, 30].into());
            db::vpn::set_wireguard_ip("admin", again).await.unwrap();
        }
    }
    // The next revision leaves it out, and the node confirms that.
    reports(state, "n1").await;
    refresh(state).await;
    reports(state, "n1").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(waiting().await, [""; 0]);
}

/// Each refusal of a switch to strict names its own reason, changes nothing, and never holds up the way back unless the node is away or
/// its agent cannot carry it out.
#[laravel::test(app = app)]
async fn a_switch_to_strict_is_refused_for_what_is_still_to_resolve(app: Application) {
    let state = &*fleet(&app).await;
    let clean = fake::report(state, "n1");
    type Change = fn(&mut orbit_proto::firewall::FirewallState);
    let reported: [(&str, Change); 11] = [
        ("firewall.boot_unit_missing", |f| f.boot = None),
        ("firewall.boot_unit_disabled", |f| {
            f.boot = Some(BootUnitState::Disabled.into());
        }),
        ("firewall.boot_unit_unknown", |f| {
            f.boot = Some(BootUnitState::Unknown.into());
        }),
        ("firewall.boot_unit_failed", |f| {
            f.boot.as_mut().unwrap().failure = Some("firewall.store_failed: synthetic".into());
        }),
        ("firewall.ufw_active", |f| f.mode = PolicyMode::Coexist),
        ("firewall.ufw_active", |f| {
            f.detected_mode = Some(PolicyMode::Coexist);
        }),
        ("firewall.not_in_sync", |f| f.detected_mode = None),
        ("firewall.not_in_sync", |f| f.revoking = true),
        ("firewall.not_in_sync", |f| {
            f.unconfirmed = Some(Unconfirmed::Reverted);
        }),
        ("firewall.not_in_sync", |f| {
            f.emergency_open = Some(orbit_proto::firewall::EmergencyOpen { until: None });
        }),
        ("firewall.agent_outdated", |f| f.access = None),
    ];
    let record = async || db::get_node("n1").await.unwrap().unwrap();
    let before = (numbered("n1").await, sent(state, "n1"));
    let refuses = async |code: &str, back: Option<&str>| {
        let row = record().await;
        let asked = switch::refuse(state, &row, Access::Strict).await;
        assert_eq!(asked.unwrap_err().code(), code);
        let ran = switched(state, "n1", Access::Strict).await;
        assert_eq!(ran.unwrap_err().code(), code);
        let legacy = switch::refuse(state, &row, Access::Legacy).await;
        assert_eq!(legacy.err().as_ref().map(JobError::code), back, "{code}");
    };
    let says = |change: Change| {
        let mut report = clean.clone();
        report.observed_at = Utc::now();
        change(report.firewall.as_mut().unwrap());
        assert!(state.node_states.record(report, Utc::now()));
    };
    for (code, change) in reported {
        says(change);
        refuses(code, None).await;
    }
    says(|_| {});
    for missing in ALL {
        let others: Vec<&str> = ALL.into_iter().filter(|one| *one != missing).collect();
        fake::announce_only(state, "n1", &others);
        let row = record().await;
        let asked = switch::refuse(state, &row, Access::Strict)
            .await
            .unwrap_err();
        assert_eq!(asked.code(), switch::AGENT_OUTDATED);
        assert!(asked.message().contains(missing), "{asked}");
        let back = switch::refuse(state, &row, Access::Legacy).await;
        let needed = [FIREWALL_SNAPSHOT_CAPABILITY, FIREWALL_ACCESS_CAPABILITY];
        assert_eq!(back.is_err(), needed.contains(&missing), "{missing}");
    }
    fake::announce_switchable(state, "n1");
    let failed = adds("n1", "deny", "25").await;
    fdb::fail(failed.rule, "firewall_rule.agent_failed")
        .await
        .unwrap();
    ended(&failed).await;
    refuses("firewall.rules_unfinished", None).await;
    fdb::delete(failed.rule).await.unwrap();
    for (mark, code) in [
        ("firewall_stale", "firewall.not_in_sync"),
        ("firewall_conflict", REVISION_CONFLICT),
    ] {
        for set in [true, false] {
            let update = match mark {
                "firewall_stale" => "UPDATE nodes SET firewall_stale = ?1 WHERE name = 'n1'",
                _ => "UPDATE nodes SET firewall_conflict = ?1 WHERE name = 'n1'",
            };
            let update = db::sql(update).unwrap().bind(i64::from(set));
            update.statement().await.unwrap();
            let asked = switch::refuse(state, &record().await, Access::Strict).await;
            let refused = asked.err().map(|error| error.code().to_owned());
            assert_eq!(refused.as_deref(), set.then_some(code));
        }
    }
    assert_eq!((numbered("n1").await, sent(state, "n1")), before);
    // With nothing left of all this, it goes through. Then the way back works with a failed rule too.
    switched(state, "n1", Access::Strict).await.unwrap();
    let failed = adds("n1", "deny", "25").await;
    fdb::fail(failed.rule, "firewall_rule.agent_failed")
        .await
        .unwrap();
    ended(&failed).await;
    says(|f| f.boot = None);
    switched(state, "n1", Access::Legacy).await.unwrap();

    presence::test_go_offline(state, "n1", Utc::now()).await;
    for access in [Access::Strict, Access::Legacy] {
        let asked = switch::refuse(state, &record().await, access).await;
        assert_eq!(asked.unwrap_err().code(), "node.offline");
        let ran = switched(state, "n1", access).await;
        assert_eq!(ran.unwrap_err().code(), "node.offline");
    }
}

/// A strict node that was away gets what the records give it by then, with the access it confirmed.
#[laravel::test(app = app)]
async fn a_strict_node_that_was_away_gets_the_current_exposures_when_it_connects(app: Application) {
    let state = &*fleet(&app).await;
    let instance = listener(state).await;
    bind(instance, Side::Web, &Binding::To("n1".into()))
        .await
        .unwrap();
    switched(state, "n1", Access::Strict).await.unwrap();
    assert_eq!(admits(state, "n1"), [8443]);
    let before = revision("n1").await;
    presence::test_go_offline(state, "n1", Utc::now()).await;
    bind(instance, Side::Web, &Binding::None).await.unwrap();
    refresh(state).await;
    assert_eq!(revision("n1").await, before, "nobody can ask it");
    // The Hub restarts meanwhile, and so does the node: it comes back with the table it had.
    let state = &restarted(state);
    presence::test_come_online(state, "n1", Utc::now())
        .await
        .unwrap();
    connect(state, "n1", 70).await;
    reports(state, "n1").await;
    let (revision, access, table) = shown(state, "n1").await;
    assert_eq!((access, table), (Access::Strict, Access::Strict));
    assert!(revision > before);
    assert_eq!(admits(state, "n1"), [0u16; 0]);
}

/// Somebody cancels while the order waits on the node, and the node says that it never starts.
#[laravel::test(app = app)]
async fn a_cancelled_switch_ends_once_the_node_said_what_it_holds(app: Application) {
    let state = &*fleet(&app).await;
    let queue = Queue::enter(state, "n1").await.unwrap();
    let op = operations::record("n1", ACCESS, json!({"access": "strict"}))
        .await
        .unwrap();
    let id = op.id;
    operations::run_held(state, op, (), move |state| async move {
        let done = switches(&state, "n1", id, Access::Strict).await?;
        Ok(json!({"revision": done.revision}))
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(state.operation_runs.request(id));
    let ended = operations::wait_settled(state, id, Duration::from_secs(10)).await;
    assert_eq!(ended.unwrap().status, db::Status::Cancelled);
    drop(queue);
    let row = numbered("n1").await;
    assert_eq!((row.switch, row.reserved), (None, 0), "nothing was saved");
}
