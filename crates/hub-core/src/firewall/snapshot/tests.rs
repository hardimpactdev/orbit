use std::time::Duration;

use chrono::Utc;
use laravel::Application;

use serde_json::Value;

use super::*;
use crate::bus::{Bus, fake::Agent};
use crate::db::firewall::{NewRule, Rule, status};
use crate::firewall::fake::{self, Node, announce};
use crate::operations::kinds::firewall::{ALLOW, REMOVE};
use crate::presence;

mod switching;

fn app() -> Application {
    crate::testing::testing_with(|state| {
        let agent = Agent::new(|_, _| Ok(json!({})));
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// A connected node whose agent takes snapshots and holds `firewall`.
async fn node(state: &AppState, name: &str, firewall: Node) {
    db::insert_node(name, "10.0.0.5", &[], Utc::now())
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    agent.keep_firewall(name, firewall);
    announce(state, name);
    presence::test_come_online(state, name, Utc::now())
        .await
        .unwrap();
}

/// A rule as the API records it, with the Operation that adds it.
async fn adds(node: &str, action: &str, port: &str) -> Change {
    let rule = fdb::insert(
        &NewRule {
            node,
            action,
            port,
            protocol: "tcp",
            source: "any",
            label: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let operation = operations::record(node, ALLOW, json!({"rule_id": rule}))
        .await
        .unwrap();
    Change {
        operation: operation.id,
        rule,
        removes: false,
        held: false,
    }
}

/// The Operation that removes the rule of `change`, as the API records it.
async fn removes(node: &str, change: &Change) -> Change {
    let operation = operations::record(node, REMOVE, json!({"rule_id": change.rule}))
        .await
        .unwrap();
    Change {
        operation: operation.id,
        removes: true,
        ..change.clone()
    }
}

/// Removes the rule of `added` from a node that takes the change.
async fn removed(state: &AppState, node: &str, added: &Change) {
    let gone = removes(node, added).await;
    change(state, node, &gone).await.unwrap();
    ended(&gone).await;
}

async fn ended(change: &Change) {
    let mut op = db::get_operation(change.operation).await.unwrap().unwrap();
    operations::conclude(&mut op, Ok(Value::Null));
    db::finish_operation(&op).await.unwrap();
}

/// Adds a rule the node takes.
async fn held(state: &AppState, node: &str, action: &str, port: &str) -> Change {
    let added = adds(node, action, port).await;
    change(state, node, &added).await.unwrap();
    ended(&added).await;
    added
}

async fn rule(node: &str, change: &Change) -> Option<Rule> {
    fdb::get(node, change.rule).await.unwrap()
}

async fn numbered(node: &str) -> fdb::Numbered {
    db::get_node(node).await.unwrap().unwrap().firewall
}

async fn revision(node: &str) -> u64 {
    numbered(node).await.wanted.unwrap().revision
}

fn orders(state: &AppState) -> usize {
    let runs = state.bus.agent().unwrap().runs();
    runs.iter()
        .filter(|run| run.kind == action::FIREWALL_APPLY)
        .count()
}

/// Reports what the node holds, and waits for the work that starts.
async fn reports(state: &AppState, node: &str) {
    let report = fake::report(state, node);
    presence::test_report(state, report, Utc::now())
        .await
        .unwrap();
    drop(Queue::enter(state, node).await.unwrap());
}

/// The Hub after a restart: the same records, nothing in memory.
fn restarted(state: &AppState) -> AppState {
    AppState {
        firewall_attempts: Attempts::default(),
        locks: Default::default(),
        ..state.clone()
    }
}

#[laravel::test(app = app)]
async fn revision_rises_only_when_content_changes(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1", Node::default()).await;
    deliver(state, "n1").await.unwrap();
    assert_eq!(revision("n1").await, 1);
    deliver(state, "n1").await.unwrap();
    assert_eq!(revision("n1").await, 1);

    let added = held(state, "n1", "deny", "25").await;
    assert_eq!(revision("n1").await, 2);
    // A repeat of the rule, and every other sender, keeps the number.
    let repeat = change(state, "n1", &added).await.unwrap();
    assert!(matches!(repeat, Ended::Applied(outcome) if outcome.held && outcome.revision == 2));
    deliver(state, "n1").await.unwrap();
    let mut params = json!({"roles": []});
    let (queue, snapshot) = beside(state, "n1", action::NODE_CONVERGE)
        .await
        .unwrap()
        .unwrap();
    state
        .firewall_ports
        .configure_order(action::NODE_CONVERGE, &mut params, Some(&snapshot))
        .unwrap();
    drop(queue);
    assert_eq!(params["firewall_snapshot"]["revision"], 2);
    assert!(params["transport_ports"].is_object(), "both members travel");

    // Other transport ports are other content.
    let mut moved = state.clone();
    moved.firewall_ports = crate::firewall::HubPorts::from_config(
        "127.0.0.1:8080",
        "nats://127.0.0.1:4333",
        "nats://127.0.0.1:4333",
        None,
        51820,
    )
    .unwrap();
    deliver(&moved, "n1").await.unwrap();
    assert_eq!(revision("n1").await, 3);
    removed(&moved, "n1", &added).await;
    assert_eq!(revision("n1").await, 4);
    assert!(rule("n1", &added).await.is_none());
    let firewall = state.bus.agent().unwrap().firewall("n1", |f| f.clone());
    assert_eq!(firewall.applied(), numbered("n1").await.wanted);
}

/// A new order goes over the connection that reaches the node: the one to the bus while there is one, whatever NATS does. So
/// each new one of those is another try, and no other.
#[laravel::test(app = app)]
async fn a_node_gets_another_try_with_each_connection_that_reaches_it(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1", Node::default()).await;
    db::set_nats_key("n1", "key").await.unwrap();
    let connects = async |cid| {
        let conn = presence::ConnId::new("test", cid);
        presence::test_connect(state, "n1", conn, Utc::now()).await;
    };
    let attempts = &state.firewall_attempts;
    let tried = || {
        let made = attempts.made(state, "n1", 7);
        attempts.mark(state, "n1", 7);
        assert!(attempts.made(state, "n1", 7) && !attempts.made(state, "n1", 8));
        made
    };
    assert!(!tried());
    connects(2).await;
    assert!(!tried(), "another connection over NATS");
    presence::test_bus(state, "n1", Some(1)).await;
    assert!(!tried(), "it moved to the bus");
    connects(3).await;
    assert!(tried(), "nothing goes over NATS now");
    presence::test_bus(state, "n1", Some(2)).await;
    assert!(!tried(), "another connection to the bus");
    presence::test_bus(state, "n1", None).await;
    assert!(!tried(), "NATS has it again");
}

#[laravel::test(app = app)]
async fn a_stale_report_triggers_one_send(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    deliver(state, "n1").await.unwrap();
    held(state, "n1", "deny", "25").await;
    let current = agent.firewall("n1", |f| f.held.clone());
    let sent = orders(state);
    reports(state, "n1").await;
    assert_eq!(
        orders(state),
        sent,
        "a node on the wanted revision gets nothing"
    );

    // The node missed it: it reports an older one, and refuses what it is sent.
    let fall_behind = |fails| {
        agent.firewall("n1", |f| {
            f.fails = fails;
            f.held.as_mut().unwrap().revision = 1;
            f.held.as_mut().unwrap().rules.clear();
        });
    };
    let connect = async |cid| {
        let conn = presence::ConnId::new("test", cid);
        presence::test_connect(state, "n1", conn, Utc::now()).await;
    };
    fall_behind(Some("firewall.apply_failed"));
    // Another connection within the presence grace: the node never went offline.
    connect(2).await;
    assert!(state.presence.is_online("n1"));
    reports(state, "n1").await;
    assert_eq!(orders(state), sent + 1);
    for _ in 0..3 {
        reports(state, "n1").await;
    }
    assert_eq!(orders(state), sent + 1, "once per connection and revision");

    connect(3).await;
    agent.firewall("n1", |f| f.fails = None);
    reports(state, "n1").await;
    assert_eq!(orders(state), sent + 2);
    assert_eq!(agent.firewall("n1", |f| f.held.clone()), current);

    // A Hub that restarted remembers no attempt.
    fall_behind(None);
    let state = &restarted(state);
    reports(state, "n1").await;
    assert_eq!(orders(state), sent + 3);

    // An agent from before snapshots is sent none; its update is a new connection of an agent that holds none.
    state
        .node_states
        .record_known_roles("n1", Default::default());
    agent.firewall("n1", |f| {
        f.before = f.held.take().unwrap().rules;
    });
    reports(state, "n1").await;
    assert_eq!(orders(state), sent + 3);
    announce(state, "n1");
    connect(4).await;
    reports(state, "n1").await;
    assert_eq!(orders(state), sent + 4);
    assert_eq!(agent.firewall("n1", |f| f.held.clone()), current);
}

#[laravel::test(app = app)]
async fn revision_conflict_sends_nothing_until_an_operator_converges(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    let revoked = held(state, "n1", "allow", "8080").await;
    // The backup is taken here: it still holds the allow. Then an operator revokes it.
    let backup = numbered("n1").await.wanted.unwrap();
    removed(state, "n1", &revoked).await;
    let ahead = agent.firewall("n1", |f| f.applied()).unwrap();
    assert!(ahead.revision > backup.revision);
    db::sql(
        "INSERT INTO firewall_rules (id, node, action, port, protocol, source, status, drift, created_at, updated_at, held)
         VALUES (?1, (SELECT id FROM nodes WHERE name = 'n1'), 'allow', '8080', 'tcp', 'any', 'active', 'in_sync', ?2, ?2, 1)",
    )
    .unwrap()
    .bind(revoked.rule)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    fdb::number("n1", backup, Default::default(), None)
        .await
        .unwrap();

    let state = &restarted(state);
    let sent = orders(state);
    reports(state, "n1").await;
    reports(state, "n1").await;
    let skipped = deliver(state, "n1").await.unwrap();
    assert_eq!(skipped["skipped"], REVISION_CONFLICT);
    assert!(
        beside(state, "n1", action::NODE_CONVERGE)
            .await
            .unwrap()
            .is_none(),
        "a converge no operator started carries no snapshot"
    );
    let added = adds("n1", "deny", "25").await;
    let error = change(state, "n1", &added).await.unwrap_err();
    assert_eq!(error.code(), "firewall_rule.revision_conflict");
    assert_eq!(orders(state), sent);
    assert_eq!(agent.firewall("n1", |f| f.applied()), Some(ahead));
    assert_eq!(agent.firewall("n1", |f| f.rules()), Vec::<u64>::new());

    overrule(state, "n1").await.unwrap();
    assert!(revision("n1").await > ahead.revision);
    deliver(state, "n1").await.unwrap();
    assert_eq!(
        agent.firewall("n1", |f| f.applied()),
        numbered("n1").await.wanted
    );
    // What the operator asked for is the Hub's own record, as it is.
    assert_eq!(
        agent.firewall("n1", |f| f.rules()),
        [revoked.rule.unsigned_abs()]
    );
}

/// A Hub restored from a backup, with the report the node sent before an allow was revoked still in its bucket. The node
/// itself is ahead: it holds the revocation, under the number this Hub gives out next or a higher one.
#[laravel::test(app = app)]
async fn an_old_report_never_lets_a_restored_hub_reopen_a_revoked_allow(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    for (at, ahead_by) in [1, 3].into_iter().enumerate() {
        // The node is ahead from the start, or only turns out to be when the change arrives.
        for late in [false, true] {
            let name = format!("n{at}-{late}");
            let name = name.as_str();
            node(state, name, Node::default()).await;
            let revoked = held(state, name, "allow", "8080").await;
            reports(state, name).await;
            let backup = numbered(name).await.wanted.unwrap();
            let ports = state.firewall_ports.transport();
            let ahead = Snapshot::new(backup.revision + ahead_by, Vec::new(), ports, Vec::new());
            agent.firewall(name, |f| {
                if late {
                    f.overtaken_by = Some(ahead.clone());
                } else {
                    f.held = Some(ahead.clone());
                }
            });
            let shown = async || {
                let record = db::get_node(name).await.unwrap().unwrap();
                let (report, _) = state.node_states.newest(name).unwrap();
                assert_eq!(report.firewall.as_ref().unwrap().applied, Some(backup));
                let desired = crate::converge::desired(&record, &[], None, None);
                let items = crate::converge::items(&desired, Some(&report), None);
                let item = items.into_iter().find(|item| item.family == "firewall");
                item.unwrap().drift
            };

            let added = adds(name, "deny", "25").await;
            let error = change(state, name, &added).await.unwrap_err();
            ended(&added).await;
            assert_eq!(error.code(), "firewall_rule.revision_conflict", "{name}");
            assert_eq!(rule(name, &added).await.unwrap().status, status::FAILED);
            assert_eq!(shown().await, [REVISION_CONFLICT], "{name}");

            // No other sender goes past it, on this Hub or after a restart with the same old report.
            for hub in [state, &restarted(state)] {
                let skipped = deliver(hub, name).await.unwrap();
                assert_eq!(skipped["skipped"], REVISION_CONFLICT);
                assert!(
                    beside(hub, name, action::NODE_CONVERGE)
                        .await
                        .unwrap()
                        .is_none()
                );
                fdb::lan_changed(fdb::Lan::Node(name)).await.unwrap();
                let again = adds(name, "deny", "26").await;
                change(hub, name, &again).await.unwrap_err();
                ended(&again).await;
                fdb::delete(again.rule).await.unwrap();
            }
            assert_eq!(
                agent.firewall(name, |f| f.held.clone()),
                Some(ahead.clone())
            );
            assert_eq!(shown().await, [REVISION_CONFLICT], "{name}");

            overrule(state, name).await.unwrap();
            let next = numbered(name).await;
            assert!(!next.conflict && next.wanted.unwrap().revision > ahead.revision);
            deliver(state, name).await.unwrap();
            assert_eq!(agent.firewall(name, |f| f.applied()), next.wanted);
            let rules = agent.firewall(name, |f| f.rules());
            assert_eq!(rules, [revoked.rule.unsigned_abs()]);
        }
    }
}

/// The answer and the readback are lost, and the node's next word is a conflict: the waiting change ends with it.
#[laravel::test(app = app)]
async fn a_waiting_change_ends_when_the_node_reports_a_conflict(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    deliver(state, "n1").await.unwrap();
    let added = adds("n1", "deny", "25").await;
    let task = unanswered(state, "n1", &added).await;
    agent.firewall("n1", |f| {
        f.unreadable = true;
        f.held.as_mut().unwrap().revision = 9;
        f.held.as_mut().unwrap().rules.clear();
    });
    lose_answer(state);
    drop(Queue::enter(state, "n1").await.unwrap());
    agent.firewall("n1", |f| f.unreadable = false);
    reports(state, "n1").await;
    let error = task.await.unwrap().unwrap_err();
    assert_eq!(error.code(), "firewall_rule.revision_conflict");
    let record = rule("n1", &added).await.unwrap();
    assert_eq!(
        (record.status.as_str(), record.held),
        (status::FAILED, Some(false))
    );
    assert_eq!(agent.firewall("n1", |f| f.applied()).unwrap().revision, 9);

    // Whatever the node says later, only an operator ends it.
    let ports = state.firewall_ports.transport();
    let older = Snapshot::new(1, Vec::new(), ports, Vec::new());
    for says in [Some(older), None] {
        agent.firewall("n1", |f| f.held.clone_from(&says));
        let conn = presence::ConnId::new("test", 2 + u64::from(says.is_none()));
        presence::test_connect(state, "n1", conn, Utc::now()).await;
        reports(state, "n1").await;
        let skipped = deliver(state, "n1").await.unwrap();
        assert_eq!(skipped["skipped"], REVISION_CONFLICT);
        assert!(numbered("n1").await.conflict);
        assert_eq!(agent.firewall("n1", |f| f.held.clone()), says);
    }
    overrule(state, "n1").await.unwrap();
    deliver(state, "n1").await.unwrap();
    let numbered = numbered("n1").await;
    assert!(!numbered.conflict);
    assert_eq!(agent.firewall("n1", |f| f.applied()), numbered.wanted);
}

/// A restored Hub, and a node that names no revision because an earlier agent changed its rules: they contradict the
/// Hub's records, so an allow revoked meanwhile stays closed.
#[laravel::test(app = app)]
async fn rules_without_a_revision_that_contradict_the_records_are_a_conflict(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    let allow = held(state, "n1", "allow", "8080").await;
    let sent = orders(state);
    agent.firewall("n1", |f| f.held = None);
    let state = &restarted(state);
    reports(state, "n1").await;
    assert_eq!(orders(state), sent);
    assert!(numbered("n1").await.conflict);

    // An operator's converge puts the records in place, though the node still contradicts them when it starts.
    overrule(state, "n1").await.unwrap();
    assert_eq!(
        agent.firewall("n1", |f| f.rules()),
        [allow.rule.unsigned_abs()]
    );
    assert!(!numbered("n1").await.conflict);

    // The same rules without a revision are no conflict: the node only gets its number again.
    let wired = wire(&rule("n1", &allow).await.unwrap()).unwrap();
    agent.firewall("n1", |f| {
        f.held = None;
        f.before = vec![wired];
    });
    deliver(state, "n1").await.unwrap();
    assert!(!numbered("n1").await.conflict);
    assert_eq!(
        agent.firewall("n1", |f| f.applied()),
        numbered("n1").await.wanted
    );
}

#[laravel::test(app = app)]
async fn a_node_with_rules_the_hub_does_not_know_keeps_them(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let unknown = FirewallRule {
        id: 40,
        action: Verdict::Deny,
        port: "25".into(),
        protocol: Transport::Tcp,
        source: "any".into(),
    };
    let before = vec![unknown];
    node(
        state,
        "n1",
        Node {
            before,
            ..Node::default()
        },
    )
    .await;
    reports(state, "n1").await;
    let skipped = deliver(state, "n1").await.unwrap();
    assert_eq!(skipped["skipped"], REVISION_CONFLICT);
    assert_eq!(orders(state), 0);
    overrule(state, "n1").await.unwrap();
    deliver(state, "n1").await.unwrap();
    let rules = state.bus.agent().unwrap().firewall("n1", |f| f.rules());
    assert!(rules.is_empty());
}

#[laravel::test(app = app)]
async fn refused_addition_stays_out(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    let first = held(state, "n1", "deny", "25").await;
    agent.firewall("n1", |f| f.refuses = Some("firewall.allow_unavailable"));
    let refused = adds("n1", "allow", "8080").await;
    let error = change(state, "n1", &refused).await.unwrap_err();
    assert_eq!(error.code(), "firewall_rule.allow_unavailable");
    ended(&refused).await;
    let record = rule("n1", &refused).await.unwrap();
    assert_eq!(record.status, status::FAILED);
    assert_eq!(
        record.error_code.as_deref(),
        Some("firewall_rule.allow_unavailable")
    );
    let only_first = [first.rule.unsigned_abs()];
    assert_eq!(agent.firewall("n1", |f| f.rules()), only_first);
    assert_eq!(
        agent.firewall("n1", |f| f.applied()),
        numbered("n1").await.wanted,
        "the node is on the revision without the refused rule"
    );

    // It blocks no other rule, and no other sender carries it.
    agent.firewall("n1", |f| f.refuses = None);
    let second = held(state, "n1", "deny", "26").await;
    deliver(state, "n1").await.unwrap();
    assert_eq!(
        agent.firewall("n1", |f| f.rules()),
        [first.rule.unsigned_abs(), second.rule.unsigned_abs()]
    );

    // A rule the node's own policy already covers leaves no record.
    agent.firewall("n1", |f| f.protects = true);
    let covered = adds("n1", "allow", "443").await;
    let changed = change(state, "n1", &covered).await.unwrap();
    assert_eq!(changed, Ended::Protected);
    assert!(rule("n1", &covered).await.is_none());
    assert_eq!(agent.firewall("n1", |f| f.rules()).len(), 2);
    assert_eq!(numbered("n1").await.change, None);
}

#[laravel::test(app = app)]
async fn failed_removal_keeps_the_rule(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    let deny = held(state, "n1", "deny", "25").await;
    let kept = [deny.rule.unsigned_abs()];
    agent.firewall("n1", |f| f.fails = Some("firewall.apply_failed"));
    let gone = removes("n1", &deny).await;
    let error = change(state, "n1", &gone).await.unwrap_err();
    ended(&gone).await;
    assert_eq!(error.code(), "firewall_rule.apply_failed");
    let record = rule("n1", &deny).await.unwrap();
    assert_eq!(
        (record.status.as_str(), record.held),
        (status::FAILED, Some(true))
    );

    // What the Hub sends next still denies.
    agent.firewall("n1", |f| f.fails = None);
    deliver(state, "n1").await.unwrap();
    assert_eq!(agent.firewall("n1", |f| f.rules()), kept);
    assert_eq!(
        agent.firewall("n1", |f| f.applied()),
        numbered("n1").await.wanted
    );
    removed(state, "n1", &deny).await;
    assert!(agent.firewall("n1", |f| f.rules()).is_empty());
}

/// Runs `change` until the node holds its answer back.
async fn unanswered(
    state: &AppState,
    node: &str,
    sent: &Change,
) -> tokio::task::JoinHandle<Result<Ended, JobError>> {
    let agent = state.bus.agent().unwrap();
    agent.hold_kind(action::FIREWALL_APPLY);
    let (hub, node, sent) = (state.clone(), node.to_owned(), sent.clone());
    let task = laravel::task::spawn(async move { change(&hub, &node, &sent).await });
    agent.wait_for_held_receipt().await;
    agent.hold(false);
    task
}

fn lose_answer(state: &AppState) {
    let runs = state.bus.agent().unwrap().runs();
    let order = runs
        .iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY)
        .unwrap();
    assert!(state.bus.lose_order_reply(&order.order));
}

#[laravel::test(app = app)]
async fn lost_answer_is_settled_from_the_report(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    deliver(state, "n1").await.unwrap();
    let applied = |held, rules, revision| {
        Ended::Applied(Outcome {
            held,
            table: "orbit_firewall".into(),
            rules,
            revision,
        })
    };

    // The node applied it, and says so at once.
    let first = adds("n1", "deny", "25").await;
    let task = unanswered(state, "n1", &first).await;
    lose_answer(state);
    assert_eq!(task.await.unwrap().unwrap(), applied(false, 1, 2));
    assert_eq!(rule("n1", &first).await.unwrap().status, status::ACTIVE);
    ended(&first).await;

    // The node cannot say what it holds: the change and its job stay open, and no other sender goes past it.
    let second = adds("n1", "deny", "26").await;
    let task = unanswered(state, "n1", &second).await;
    agent.firewall("n1", |f| f.unreadable = true);
    lose_answer(state);
    let sent = orders(state);
    deliver(state, "n1").await.unwrap_err();
    reports(state, "n1").await;
    assert_eq!(orders(state), sent);
    assert!(!task.is_finished());
    let record = rule("n1", &second).await.unwrap();
    assert_eq!(
        (record.status.as_str(), record.held),
        (status::PROVISIONING, Some(false))
    );
    assert_eq!(numbered("n1").await.change, Some(second.clone()));
    // Its next report settles it.
    agent.firewall("n1", |f| f.unreadable = false);
    reports(state, "n1").await;
    assert_eq!(task.await.unwrap().unwrap(), applied(false, 2, 3));
    ended(&second).await;
    let record = rule("n1", &second).await.unwrap();
    assert_eq!(
        (record.status.as_str(), record.error_code, record.held),
        (status::ACTIVE, None, Some(true))
    );
    assert_eq!(numbered("n1").await.change, None);

    // A removal whose Operation ended before the node could say so, by a cancel: the rule is added again under its
    // former record before the node reports.
    let gone = Change {
        held: true,
        ..removes("n1", &second).await
    };
    let task = unanswered(state, "n1", &gone).await;
    agent.firewall("n1", |f| f.unreadable = true);
    lose_answer(state);
    while numbered("n1").await.change.is_none() {
        tokio::task::yield_now().await;
    }
    task.abort();
    ended(&gone).await;
    agent.firewall("n1", |f| f.unreadable = false);
    fdb::reprovision(second.rule, None, Utc::now())
        .await
        .unwrap();
    let again = operations::record("n1", ALLOW, json!({"rule_id": second.rule}))
        .await
        .unwrap();
    let again = Change {
        operation: again.id,
        ..second.clone()
    };
    reports(state, "n1").await;
    change(state, "n1", &again).await.unwrap();
    ended(&again).await;
    let record = rule("n1", &second).await.unwrap();
    assert_eq!(
        (record.status.as_str(), record.held),
        (status::ACTIVE, Some(true))
    );

    // The order never reached the table.
    let third = adds("n1", "allow", "8080").await;
    let before = agent.firewall("n1", |f| f.clone());
    let task = unanswered(state, "n1", &third).await;
    agent.keep_firewall("n1", before);
    lose_answer(state);
    task.await.unwrap().unwrap_err();
    let record = rule("n1", &third).await.unwrap();
    assert_eq!(
        (record.status.as_str(), record.held),
        (status::FAILED, Some(false))
    );
    assert_eq!(
        agent.firewall("n1", |f| f.rules()),
        [first.rule.unsigned_abs(), second.rule.unsigned_abs()]
    );
    // Its order arrives after all: the node is on a later revision by now.
    let late = agent
        .runs()
        .into_iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY && run.params["adds"] == json!(third.rule));
    let late: Apply = serde_json::from_value(late.unwrap().params).unwrap();
    let held = agent.firewall("n1", |f| f.applied()).unwrap();
    assert!(held.revision > late.snapshot.revision);
}

/// The agent is switched to one from before snapshots while a change waits for its answer. That agent loads the rules the
/// node kept, so they decide, and the next update goes on with them.
#[laravel::test(app = app)]
async fn an_agent_switched_back_during_a_change_settles_it_by_the_rules_it_loaded(
    app: Application,
) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    for removes_rule in [false, true] {
        for applied in [true, false] {
            let name = format!("n-{removes_rule}-{applied}");
            let name = &*name.leak();
            node(state, name, Node::default()).await;
            let kept = held(state, name, "deny", "25").await;
            let sent = if removes_rule {
                Change {
                    held: true,
                    ..removes(name, &kept).await
                }
            } else {
                adds(name, "allow", "8080").await
            };
            let before = agent.firewall(name, |f| f.clone());
            let task = unanswered(state, name, &sent).await;
            if !applied {
                agent.keep_firewall(name, before);
            }
            agent.firewall(name, |f| f.unreadable = true);
            lose_answer(state);
            drop(Queue::enter(state, name).await.unwrap());

            agent.firewall(name, |f| f.earlier = true);
            state
                .node_states
                .record_known_roles(name, Default::default());
            // An agent without the capability that cannot say what it holds settles nothing.
            reports(state, name).await;
            assert!(!task.is_finished(), "{name}");
            assert_eq!(numbered(name).await.change.as_ref(), Some(&sent));
            agent.firewall(name, |f| f.unreadable = false);
            reports(state, name).await;
            let ended_as = task.await.unwrap();
            ended(&sent).await;
            assert_eq!(ended_as.is_ok(), applied, "{name}: {ended_as:?}");
            assert_eq!(numbered(name).await.change, None);

            // The records say what that agent enforces, and stay so when it is updated.
            let recorded = async || {
                let rules = fdb::list(Some(name)).await.unwrap();
                let held = rules.iter().filter(|rule| rule.held == Some(true));
                held.map(|rule| rule.id.unsigned_abs()).collect::<Vec<_>>()
            };
            let enforced = agent.firewall(name, |f| f.rules());
            assert_eq!(recorded().await, enforced, "{name}");
            let open = rule(name, &sent).await;
            let status = open.map(|rule| rule.status);
            let expected = match (removes_rule, applied) {
                (true, true) => None,
                (false, true) => Some(status::ACTIVE),
                (_, false) => Some(status::FAILED),
            };
            assert_eq!(status.as_deref(), expected, "{name}");

            agent.firewall(name, |f| f.earlier = false);
            announce(state, name);
            let conn = presence::ConnId::new("test", 2);
            presence::test_connect(state, name, conn, Utc::now()).await;
            reports(state, name).await;
            assert_eq!(agent.firewall(name, |f| f.rules()), enforced, "{name}");
            assert_eq!(recorded().await, enforced, "{name}");
            let numbered = numbered(name).await;
            assert_eq!(agent.firewall(name, |f| f.applied()), numbered.wanted);
            assert!(!numbered.conflict);
        }
    }
}

/// The new agent applied the change and was switched back before it answered: the earlier one gets the order again and
/// does not know it.
#[laravel::test(app = app)]
async fn an_order_an_earlier_agent_does_not_know_is_settled_by_its_rules(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    let first = held(state, "n1", "deny", "25").await;
    let taken = adds("n1", "allow", "8080").await;
    let not_taken = adds("n1", "allow", "8081").await;
    let loaded = {
        let rules = [&first, &taken].map(async |change| {
            let rule = rule("n1", change).await.unwrap();
            wire(&rule).unwrap()
        });
        futures::future::join_all(rules).await
    };
    for (sent, applied) in [(&not_taken, false), (&taken, true)] {
        // The switch falls between the Hub's question and its order.
        reports(state, "n1").await;
        let before = agent.firewall("n1", |f| f.held.clone().unwrap());
        let task = {
            agent.hold_kind(action::FIREWALL_APPLY);
            let (hub, sent) = (state.clone(), sent.clone());
            let task = laravel::task::spawn(async move { change(&hub, "n1", &sent).await });
            agent.wait_for_held_receipt().await;
            agent.hold(false);
            task
        };
        let mut left = before;
        if applied {
            left.rules.clone_from(&loaded);
        }
        agent.firewall("n1", |f| {
            f.held = Some(left);
            f.earlier = true;
        });
        lose_answer(state);
        assert_eq!(task.await.unwrap().is_ok(), applied);
        ended(sent).await;
        let record = rule("n1", sent).await.unwrap();
        assert_eq!(record.held, Some(applied));
        agent.firewall("n1", |f| f.earlier = false);
    }
}

#[laravel::test(app = app)]
async fn changed_lan_records_mark_the_snapshots_built_from_them(app: Application) {
    use crate::db::{clusters, node_settings, vpn};
    let state = &*crate::testing::state(&app).await;
    let now = Utc::now();
    for (name, lan) in [("a", 10), ("b", 11), ("c", 12)] {
        node(state, name, Node::default()).await;
        // Nothing renumbers them by itself here: every mark stays to be seen.
        presence::test_go_offline(state, name, now).await;
        node_settings::set_lan_ip(name, Some([192, 168, 6, lan].into()))
            .await
            .unwrap();
        let ports = state.firewall_ports.transport();
        let first = Snapshot::new(1, Vec::new(), ports, Vec::new());
        fdb::number(name, first.applied(), Default::default(), None)
            .await
            .unwrap();
    }
    let fields = clusters::Fields {
        name: "Pair".into(),
        tld: None,
    };
    let id = clusters::insert(&fields, now).await.unwrap();
    // The marked nodes, each numbered again for the next step.
    let marked = async || {
        let mut marked = String::new();
        for name in ["a", "b", "c"] {
            let numbered = numbered(name).await;
            if numbered.stale {
                marked.push_str(name);
                fdb::number(name, numbered.wanted.unwrap(), Default::default(), None)
                    .await
                    .unwrap();
            }
        }
        marked
    };
    clusters::add_member(id, "a", now).await.unwrap();
    assert_eq!(marked().await, "a");
    clusters::add_member(id, "b", now).await.unwrap();
    assert_eq!(marked().await, "ab");
    node_settings::set_lan_ip("b", None).await.unwrap();
    assert_eq!(marked().await, "ab");
    let caddy = |port| orbit_proto::RoleSettings {
        caddy_https_port: Some(port),
        ..Default::default()
    };
    node_settings::set_settings("b", &caddy(8443))
        .await
        .unwrap();
    assert_eq!(marked().await, "b");
    let same_ports = orbit_proto::RoleSettings {
        remote_control: Some(true),
        ..caddy(8443)
    };
    node_settings::set_settings("b", &same_ports).await.unwrap();
    assert_eq!(marked().await, "");
    clusters::set_router(
        id,
        Some("a"),
        Some("active"),
        None,
        clusters::State::Active,
        now,
    )
    .await
    .unwrap();
    assert_eq!(marked().await, "ab");
    let settings = vpn::Settings {
        address: "10.44.0.1/24".into(),
        listen_port: 51821,
        endpoint: None,
        domain: "orbit".into(),
        hub_node: None,
        imported_domains: Vec::new(),
        zone_digest: None,
        applied_input: None,
        peer_policy: None,
        converged_at: None,
    };
    vpn::set_settings(&settings, now).await.unwrap();
    assert_eq!(marked().await, "ab");
    vpn::set_settings(&settings, now).await.unwrap();
    assert_eq!(marked().await, "");
    clusters::remove_member(id, "b", now).await.unwrap();
    assert_eq!(marked().await, "ab");
    clusters::record_departure(id, "b", now).await.unwrap();
    assert_eq!(marked().await, "b");
    clusters::finish_departure(id, "b").await.unwrap();
    assert_eq!(marked().await, "b");
    // A node can still be leaving a Cluster that is gone.
    clusters::remove_member(id, "a", now).await.unwrap();
    clusters::record_departure(id, "b", now).await.unwrap();
    assert_eq!(marked().await, "ab");
    clusters::delete(id).await.unwrap();
    assert_eq!(marked().await, "b");
}

#[laravel::test(app = app)]
async fn existing_rows_are_settled_from_the_nodes_own_list(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "n1", Node::default()).await;
    let mut rows = Vec::new();
    for (port, status, on_node) in [
        ("1001", status::ACTIVE, true),
        ("1002", status::ACTIVE, false),
        ("1003", status::FAILED, true),
        ("1004", status::FAILED, false),
        ("1005", status::PROVISIONING, true),
        ("1006", status::PROVISIONING, false),
        ("1007", status::REMOVING, true),
        ("1008", status::REMOVING, false),
    ] {
        let row = adds("n1", "deny", port).await;
        ended(&row).await;
        let code = (status == status::FAILED).then_some("firewall_rule.agent_failed");
        fdb::set_status(row.rule, status, code, Utc::now())
            .await
            .unwrap();
        rows.push((row, on_node));
    }
    db::sql("UPDATE firewall_rules SET held = NULL")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let mut before = Vec::new();
    for (row, on_node) in &rows {
        if *on_node {
            before.push(wire(&rule("n1", row).await.unwrap()).unwrap());
        }
    }
    let holds: Vec<u64> = before.iter().map(|rule| rule.id).collect();
    let agent = state.bus.agent().unwrap();
    agent.firewall("n1", |f| f.before = before);

    reports(state, "n1").await;
    assert_eq!(
        agent.firewall("n1", |f| f.rules()),
        holds,
        "the node keeps exactly the rules it had"
    );
    assert!(agent.firewall("n1", |f| f.applied()).is_some());
    let mut after = Vec::new();
    for (row, _) in &rows {
        after.push(rule("n1", row).await.map(|rule| (rule.status, rule.held)));
    }
    let ends = |status: &str, held| Some((status.to_owned(), Some(held)));
    assert_eq!(
        after,
        [
            ends(status::ACTIVE, true),
            ends(status::FAILED, false),
            ends(status::ACTIVE, true),
            ends(status::FAILED, false),
            ends(status::ACTIVE, true),
            ends(status::FAILED, false),
            ends(status::FAILED, true),
            None,
        ]
    );
}

#[laravel::test(app = app)]
async fn a_converge_during_a_rule_change_waits_and_never_carries_the_unsettled_rule(
    app: Application,
) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    let first = held(state, "n1", "deny", "25").await;
    let unsettled = adds("n1", "allow", "8080").await;
    let before = agent.firewall("n1", |f| f.clone());
    let task = unanswered(state, "n1", &unsettled).await;

    let hub = state.clone();
    let converge = laravel::task::spawn(async move {
        operations::send_action(&hub, "n1", action::NODE_CONVERGE, json!({"roles": []})).await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let converges = || {
        let mut runs = agent.runs();
        runs.retain(|run| run.kind == action::NODE_CONVERGE);
        runs
    };
    assert!(converges().is_empty(), "the converge waits for the change");

    // The node did not take the change after all.
    agent.keep_firewall("n1", before);
    lose_answer(state);
    task.await.unwrap().unwrap_err();
    converge.await.unwrap().unwrap();
    let [sent] = converges().try_into().unwrap();
    let ids: Vec<_> = sent.params["firewall_snapshot"]["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| rule["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [first.rule]);
}

#[laravel::test(app = app)]
async fn an_agent_without_snapshots_converges_and_keeps_its_table(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let agent = state.bus.agent().unwrap();
    node(state, "n1", Node::default()).await;
    state
        .node_states
        .record_known_roles("n1", Default::default());
    for kind in [
        action::NODE_CONVERGE,
        action::ROLE_ADD,
        action::ROLE_REMOVE,
        action::VPN_CONVERGE,
    ] {
        operations::send_action(state, "n1", kind, json!({}))
            .await
            .unwrap();
        let run = agent.runs().pop().unwrap();
        assert_eq!(run.kind, kind);
        assert!(run.params["transport_ports"].is_object(), "{kind}");
        assert!(run.params.get("firewall_snapshot").is_none(), "{kind}");
    }
    let skipped = deliver(state, "n1").await.unwrap();
    assert_eq!(skipped["skipped"], UNSUPPORTED);
    reports(state, "n1").await;
    assert_eq!(orders(state), 0);
    assert_eq!(numbered("n1").await.wanted, None);
    let added = adds("n1", "deny", "25").await;
    let error = change(state, "n1", &added).await.unwrap_err();
    assert_eq!(error.code(), "firewall_rule.snapshot_unsupported");
    assert_eq!(orders(state), 0);
}

/// An agent that takes snapshots but is from before the message bus refuses a member it does not know. One switched back to
/// would forget the member and report another digest for the revision, which stands as a conflict.
#[laravel::test(app = app)]
async fn a_snapshot_leaves_out_the_bus_port(app: Application) {
    let state = crate::testing::state(&app).await;
    node(&state, "a", Node::default()).await;
    held(&state, "a", "allow", "8080").await;
    assert_eq!(
        state.firewall_ports.transport().bus,
        Some(orbit_proto::firewall::BUS_PORT),
        "other orders name it"
    );
    let runs = state.bus.agent().unwrap().runs();
    let sent = runs
        .iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY)
        .unwrap();
    let ports = sent.params["snapshot"]["transport_ports"]
        .as_object()
        .unwrap();
    let mut members: Vec<&str> = ports.keys().map(String::as_str).collect();
    members.sort_unstable();
    assert_eq!(
        members,
        ["agent_nats", "bulk", "nats", "realtime", "wireguard"]
    );
}

/// An agent refuses a member it does not know, and one that an update brought back finds the snapshot of its successor.
#[laravel::test(app = app)]
async fn only_an_agent_that_renders_strict_access_gets_its_members(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "a", Node::default()).await;
    crate::db::node_settings::set_lan_ip("a", Some([192, 168, 6, 10].into()))
        .await
        .unwrap();
    let sent = |kind: &str, member: &str| {
        let runs = state.bus.agent().unwrap().runs();
        let run = runs.iter().rfind(|run| run.kind == kind).unwrap();
        run.params[member].clone()
    };
    let members = |snapshot: &Value| -> Vec<String> {
        let mut members: Vec<_> = snapshot.as_object().unwrap().keys().cloned().collect();
        members.sort_unstable();
        members
    };
    let common = ["cluster_lan", "revision", "rules", "transport_ports"];
    let announces = |strict: bool| {
        let mut capabilities = vec![
            FIREWALL_SNAPSHOT_CAPABILITY.to_owned(),
            FIREWALL_ACCESS_CAPABILITY.to_owned(),
        ];
        capabilities.extend(strict.then(|| FIREWALL_STRICT_CAPABILITY.to_owned()));
        let known = orbit_proto::state::KnownRoles {
            capabilities,
            ..Default::default()
        };
        state.node_states.record_known_roles("a", known);
    };
    let converge = async || {
        operations::send_action(state, "a", action::NODE_CONVERGE, json!({}))
            .await
            .unwrap();
        sent(action::NODE_CONVERGE, "firewall_snapshot")
    };
    held(state, "a", "allow", "8080").await;
    assert_eq!(members(&sent(action::FIREWALL_APPLY, "snapshot")), common);
    assert_eq!(members(&converge().await), common);

    announces(true);
    let updated = converge().await;
    assert_eq!(updated["access"], "legacy");
    assert_eq!(updated["lan_address"], "192.168.6.10");
    // What the Hub's records give it, which a legacy node ignores.
    let hub = json!({"admin": [crate::testing::SERVING_IP]});
    assert_eq!(updated["source_sets"], hub);
    assert!(updated.get("exposures").is_none());
    held(state, "a", "allow", "8081").await;
    let changed = sent(action::FIREWALL_APPLY, "snapshot");
    assert_eq!(changed["access"], "legacy");

    // The update rolls back. The earlier agent names the digest it knows, and that is no conflict.
    let numbered_before = numbered("a").await;
    announces(false);
    assert_eq!(members(&converge().await), common);
    let forgot: Snapshot = serde_json::from_value(changed).unwrap();
    let forgot = Snapshot::new(
        forgot.revision,
        forgot.rules,
        forgot.transport_ports,
        forgot.cluster_lan,
    );
    assert_eq!(numbered_before.wanted, Some(forgot.applied()));
    state
        .bus
        .agent()
        .unwrap()
        .firewall("a", |firewall| firewall.held = Some(forgot));
    reports(state, "a").await;
    let after = numbered("a").await;
    assert_eq!(
        (after.wanted, after.conflict),
        (numbered_before.wanted, false)
    );
    held(state, "a", "allow", "8082").await;
}

/// The snapshot names exactly what tickets name, for each kind of node, and follows it. The digest leaves the addresses
/// out, so an agent that an update rolled back is in no conflict.
#[laravel::test(app = app)]
async fn peer_addresses_follow_the_tickets_and_get_a_number_of_their_own(app: Application) {
    let state = &*crate::testing::state(&app).await;
    let announces = |name: &str, grants: bool| {
        let mut capabilities = vec![
            FIREWALL_SNAPSHOT_CAPABILITY.to_owned(),
            FIREWALL_ACCESS_CAPABILITY.to_owned(),
        ];
        capabilities.extend(grants.then(|| FIREWALL_GRANTS_CAPABILITY.to_owned()));
        let known = orbit_proto::state::KnownRoles {
            capabilities,
            ..Default::default()
        };
        state.node_states.record_known_roles(name, known);
    };
    let wireguard = async |name: &str, last: u8| {
        db::vpn::set_wireguard_ip(name, Some([10, 44, 0, last].into()))
            .await
            .unwrap();
    };
    let lan = async |name: &str, last: u8| {
        let ip = Some([192, 168, 6, last].into());
        db::node_settings::set_lan_ip(name, ip).await.unwrap();
    };
    node(state, "a", Node::default()).await;
    announces("a", true);
    let named = async || {
        deliver(state, "a").await.unwrap();
        let addresses = numbered("a").await.peer_addresses.unwrap();
        (
            addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            revision("a").await,
        )
    };
    // A node without a tunnel is reached at its private host address.
    assert_eq!(named().await, (vec!["10.0.0.5".into()], 1));
    db::insert_node("b", "10.0.0.6", &[], Utc::now())
        .await
        .unwrap();
    assert_eq!(named().await, (vec!["10.0.0.5".into()], 1));
    wireguard("a", 1).await;
    assert_eq!(named().await, (vec!["10.44.0.1".into()], 2));
    lan("a", 10).await;
    assert_eq!(
        named().await,
        (vec!["10.44.0.1".into()], 2),
        "nobody is on its LAN"
    );
    // It is the other node's address that changes, in no Cluster of `a`. The new number for `a` waits for its queue.
    let queue = Queue::enter(state, "a").await.unwrap();
    lan("b", 11).await;
    assert!(numbered("a").await.stale, "no node is in sync meanwhile");
    drop(queue);
    let both = vec!["10.44.0.1".to_owned(), "192.168.6.10".into()];
    assert_eq!(named().await, (both.clone(), 3));
    assert_eq!(named().await, (both, 3), "a repeat");
    let sent = state.bus.agent().unwrap().runs();
    let sent = sent
        .iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY)
        .unwrap();
    assert_eq!(
        sent.params["snapshot"]["peer_addresses"],
        json!(["10.44.0.1", "192.168.6.10"])
    );

    // The update rolls back: the earlier agent forgets the addresses of the snapshot it finds.
    let before = numbered("a").await;
    let state = &restarted(state);
    announce(state, "a");
    let kept: Snapshot = serde_json::from_value(sent.params["snapshot"].clone()).unwrap();
    let forgot = Snapshot::new(
        kept.revision,
        kept.rules,
        kept.transport_ports,
        kept.cluster_lan,
    );
    assert_eq!(before.wanted, Some(forgot.applied()));
    state
        .bus
        .agent()
        .unwrap()
        .firewall("a", |firewall| firewall.held = Some(forgot));
    reports(state, "a").await;
    let after = numbered("a").await;
    assert!(!after.conflict && after.peer_addresses.is_none());
    // It got a number without them. So an update that comes later is told them again.
    assert_eq!(revision("a").await, 4);
}

/// Standalone nodes with a public host reach each other only once both are on one LAN. The record of the second one gives
/// the first its first address, over the connection it has and without a converge.
#[laravel::test(app = app)]
async fn a_node_nobody_could_reach_is_told_its_first_address(app: Application) {
    let state = &*crate::testing::state(&app).await;
    node(state, "a", Node::default()).await;
    let public = |name| {
        db::sql("UPDATE nodes SET host = '203.0.113.7' WHERE name = ?1")
            .unwrap()
            .bind(name)
    };
    public("a").update().await.unwrap();
    let ip = |last| Some([192, 168, 6, last].into());
    db::node_settings::set_lan_ip("a", ip(10)).await.unwrap();
    let known = orbit_proto::state::KnownRoles {
        capabilities: vec![
            FIREWALL_SNAPSHOT_CAPABILITY.into(),
            FIREWALL_GRANTS_CAPABILITY.into(),
            FIREWALL_ACCESS_CAPABILITY.into(),
        ],
        ..Default::default()
    };
    state.node_states.record_known_roles("a", known);
    reports(state, "a").await;
    let before = numbered("a").await;
    assert_eq!(before.peer_addresses, Some(BTreeSet::new()));
    let sent = orders(state);
    reports(state, "a").await;
    assert_eq!(orders(state), sent, "it has the current one");

    db::insert_node("b", "203.0.113.8", &[], Utc::now())
        .await
        .unwrap();
    // The new number for `a` waits for its queue.
    let queue = Queue::enter(state, "a").await.unwrap();
    db::node_settings::set_lan_ip("b", ip(11)).await.unwrap();
    assert!(numbered("a").await.stale);
    drop(queue);
    reports(state, "a").await;
    let after = numbered("a").await;
    assert_eq!(
        after.peer_addresses,
        Some(BTreeSet::from([[192, 168, 6, 10].into()]))
    );
    assert_eq!(
        after.wanted.unwrap().revision,
        before.wanted.unwrap().revision + 1
    );
    let runs = state.bus.agent().unwrap().runs();
    let applied = runs
        .iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY)
        .unwrap();
    assert_eq!(
        applied.params["snapshot"]["peer_addresses"],
        json!(["192.168.6.10"])
    );
    assert_eq!(
        applied.params["snapshot"]["revision"],
        json!(after.wanted.unwrap().revision)
    );
}

#[test]
fn a_node_that_takes_nothing_is_tried_after_ten_seconds_and_at_most_five_minutes_apart() {
    let seconds = |tries| wait(Duration::from_secs(10), tries).as_secs();
    assert_eq!(
        [1, 2, 3, 4, 5, 6, 7, 100].map(seconds),
        [10, 20, 40, 80, 160, 300, 300, 300]
    );
}

/// A number from records that were read before a LAN change would hide its mark, and with it the change.
#[laravel::test(app = app)]
async fn a_number_from_older_records_never_takes_a_mark_away(app: Application) {
    let state = crate::testing::state(&app).await;
    let now = chrono::Utc::now();
    db::insert_node("n1", "10.0.0.5", &[], now).await.unwrap();
    let ports = state.firewall_ports.transport();
    let revision = |revision| Snapshot::new(revision, Vec::new(), ports, Vec::new()).applied();
    fdb::number("n1", revision(1), Default::default(), None)
        .await
        .unwrap();
    let read = numbered("n1").await;
    let mark = "UPDATE nodes SET firewall_stale = 1 WHERE name = 'n1'";
    db::sql(mark).unwrap().statement().await.unwrap();
    let marked = numbered("n1").await;
    let late = fdb::number_unless_changed("n1", &read, revision(2), Default::default(), None);
    assert!(!late.await.unwrap());
    assert_eq!(numbered("n1").await, marked);
    let current = fdb::number_unless_changed("n1", &marked, revision(2), Default::default(), None);
    assert!(current.await.unwrap());
    let after = numbered("n1").await;
    assert_eq!((after.wanted, after.stale), (Some(revision(2)), false));
}
