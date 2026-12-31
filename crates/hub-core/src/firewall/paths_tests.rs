use std::time::Duration;

use laravel::Application;
use orbit_proto::action;
use orbit_proto::firewall::exposure::{Path, Protocol, Zone};
use serde_json::json;
use tokio::sync::Notify;

use super::super::exposures::Reason;
use super::super::exposures::refresh;
use super::super::exposures::tests::{
    active_route, app, cluster_of, connected, database, lan, node, private_names, process, reports,
    route, routes_through,
};
use super::*;
use crate::db::clusters::State;
use crate::db::{Operation, Status, databases as ddb};
use crate::firewall::fake;
use crate::locks::{Key, ResourceKind};
use crate::operations::{JobResult, Resumed, kind};
use crate::testing::{TestState, instance_on, record_serving};

/// The nodes `strict` and `legacy` with an agent, and `dev` and `other`, which use them.
async fn fleet(app: &Application) -> TestState {
    let state = crate::testing::state(app).await;
    record_serving().await;
    connected(&state, "strict", 10, Access::Strict).await;
    connected(&state, "legacy", 11, Access::Legacy).await;
    for (name, last) in [("dev", 12), ("other", 13)] {
        node(name, last, &[]).await;
    }
    refresh(&state).await;
    state
}

/// The way of `consumer` to a container's `port` of `node`.
fn way(node: &str, consumer: &str, port: u16) -> Opening {
    Opening {
        node: node.into(),
        consumer: Some(consumer.into()),
        service: "process".into(),
        zone: Zone::Wireguard,
        port,
        protocol: Protocol::Tcp,
        path: Path::Docker,
        at: None,
    }
}

/// The way of `consumer` to the database server on `strict`.
fn server(consumer: &str) -> Opening {
    Opening {
        service: "database".into(),
        ..way("strict", consumer, 5432)
    }
}

/// Runs `job` as an Operation of its own.
async fn run<Fut>(state: &AppState, job: impl FnOnce(AppState) -> Fut) -> Operation
where
    Fut: Future<Output = JobResult> + Send + 'static,
{
    let op = operations::record("dev", "proof.path", json!({})).await;
    let ran = operations::run_and_wait(state, op.unwrap(), job).await;
    ran.unwrap()
}

/// The ports that `node` opens to `consumer`, in the snapshot it holds.
fn admitted(state: &AppState, node: &str, consumer: [u8; 4]) -> Vec<u16> {
    let agent = state.bus.agent().unwrap();
    let held = agent.firewall(node, |f| f.held.clone()).unwrap();
    let exposures = held.exposures.iter().filter(|exposure| {
        let orbit_proto::firewall::exposure::Source::Set(set) = &exposure.source else {
            return false;
        };
        held.source_sets[set].contains(&consumer.into())
    });
    exposures.map(|exposure| exposure.port.get()).collect()
}

const NONE: [u16; 0] = [];
const DEV: [u8; 4] = [10, 44, 0, 12];
const OTHER: [u8; 4] = [10, 44, 0, 13];

fn orders(state: &AppState) -> usize {
    let runs = state.bus.agent().unwrap().runs();
    let applied = runs.iter().filter(|r| r.kind == action::FIREWALL_APPLY);
    applied.count()
}

/// Each held path as its consumer and port.
async fn paths() -> Vec<(String, u16)> {
    let held = held_paths::list().await.unwrap().into_iter();
    held.map(|held| (held.opening.consumer.unwrap(), held.opening.port))
        .collect()
}

/// An operator's rule that its node takes with the next snapshot.
async fn rule(node: &str, action: &str, port: &str, source: &str) -> i64 {
    let new = db::firewall::NewRule {
        node,
        action,
        port,
        protocol: "tcp",
        source,
        label: None,
    };
    let id = db::firewall::insert(&new, chrono::Utc::now()).await;
    let id = id.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    id
}

fn failed(op: &Operation, code: &str, why: &str) {
    assert_eq!(op.status, Status::Failed, "{op:?}");
    assert_eq!(op.error_code.as_deref(), Some(code), "{op:?}");
    let error = op.error.as_deref().unwrap();
    assert!(error.contains("strict") && error.contains(why), "{error}");
}

#[laravel::test(app = app)]
async fn a_path_opens_before_use_and_ends_with_its_operation(app: Application) {
    let state = fleet(&app).await;
    for succeeds in [true, false] {
        let op = run(&state, move |state| async move {
            open(&state, vec![way("strict", "dev", 3000)]).await?;
            // The node holds it by now, and the derivation says which Operation uses it.
            assert_eq!(admitted(&state, "strict", DEV), [3000]);
            let records = Records::load(&state, None).await?;
            let derived = records.derive(records.node("strict").unwrap());
            let operation = operations::running_operation().unwrap();
            let reasons = &derived.exposures[0].reasons;
            assert_eq!(*reasons, [Reason::Operation(operation)].into());
            if succeeds {
                Ok(json!({}))
            } else {
                Err("refused by the test".into())
            }
        })
        .await;
        assert_eq!(op.status == Status::Succeeded, succeeds, "{op:?}");
        assert_eq!(paths().await, []);
        refresh(&state).await;
        assert_eq!(admitted(&state, "strict", DEV), NONE);
    }
}

/// A job that sends no orders of its own runs for an Operation as well.
#[laravel::test(app = app)]
async fn a_local_job_holds_its_paths_as_its_operation(app: Application) {
    let state = fleet(&app).await;
    let op = operations::record("dev", "proof.path", json!({})).await;
    let op = op.unwrap();
    let id = op.id;
    let job = {
        let state = AppState::clone(&state);
        async move {
            open(&state, vec![way("strict", "dev", 3000)]).await?;
            assert_eq!(held_paths::list().await.unwrap()[0].operation, id);
            Ok(json!({}))
        }
    };
    let lock = orbit_extension::HostLock::new(());
    operations::run_local(&state, op, job, lock);
    let ended = operations::wait_settled(&state, id, Duration::from_secs(10)).await;
    assert_eq!(ended.unwrap().status, Status::Succeeded);
    assert_eq!(paths().await, []);
}

/// The node is busy with another order, so the Operation waits for it until someone cancels.
#[laravel::test(app = app)]
async fn a_cancelled_wait_stays_a_cancel_and_leaves_no_path(app: Application) {
    let state = fleet(&app).await;
    let key = Key::new(ResourceKind::FirewallSend, "strict");
    let busy = state.locks.try_claim([key]).unwrap();
    let op = operations::record("dev", "proof.path", json!({})).await;
    let op = op.unwrap();
    let id = op.id;
    let sent = orders(&state);
    operations::run_held(&state, op, (), |state| async move {
        open(&state, vec![way("strict", "dev", 3000)]).await?;
        Ok(json!({}))
    });
    while paths().await.is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(state.operation_runs.request(id));
    let ended = operations::wait_settled(&state, id, Duration::from_secs(10)).await;
    let ended = ended.unwrap();
    assert_eq!(ended.status, Status::Cancelled, "{ended:?}");
    assert_eq!(ended.error_code.as_deref(), Some(rpc::CANCELLED));
    assert_eq!(paths().await, []);
    drop(busy);
    refresh(&state).await;
    assert_eq!(orders(&state), sent);
}

#[laravel::test(app = app)]
async fn a_path_that_a_record_gives_by_then_stays_without_a_gap(app: Application) {
    let state = fleet(&app).await;
    let shared = database("strict", 5432, "10.44.0.10", None).await;
    let instance = instance_on("dev", "shop", "laravel-app", "active").await;
    let op = run(&state, move |state| async move {
        let access = json!({"endpoints": [{"address": "10.44.0.10", "port": 5432}]});
        open_access(&state, "dev", &access, &[]).await?;
        assert_eq!(admitted(&state, "strict", DEV), [5432]);
        let attached = ddb::set_target(instance, "DB", shared, chrono::Utc::now()).await;
        attached.map_err(db_err)?;
        Ok(json!({}))
    })
    .await;
    assert_eq!(op.status, Status::Succeeded, "{op:?}");
    assert_eq!(paths().await, []);
    // The exposure is the same one, so the node gets no other revision.
    reports(&state, "strict").await;
    let sent = orders(&state);
    refresh(&state).await;
    assert_eq!(orders(&state), sent);
    assert_eq!(admitted(&state, "strict", DEV), [5432]);
}

#[laravel::test(app = app)]
async fn an_operation_closes_only_its_own_paths(app: Application) {
    let state = fleet(&app).await;
    let running = operations::record("other", "proof.path", json!({})).await;
    let running = running.unwrap();
    let handoff = |consumer: &str| Opening {
        service: "handoff".into(),
        path: Path::Host,
        ..way("strict", consumer, 4000)
    };
    let theirs = [way("strict", "dev", 3000), handoff("dev")];
    held_paths::hold(running.id, &theirs).await.unwrap();
    let ours = vec![way("strict", "dev", 3000), handoff("dev"), handoff("other")];
    let kept = vec![way("strict", "other", 3001)];
    let op = run(&state, move |state| async move {
        keep(&state, kept).await?;
        open(&state, ours).await?;
        assert_eq!(admitted(&state, "strict", OTHER), [4000, 3001]);
        close("handoff").await?;
        refresh(&state).await;
        assert_eq!(admitted(&state, "strict", OTHER), [3001]);
        assert_eq!(admitted(&state, "strict", DEV), [4000, 3000]);
        Ok(json!({}))
    })
    .await;
    assert_eq!(op.status, Status::Succeeded, "{op:?}");
    let left = held_paths::list().await.unwrap();
    assert!(left.iter().all(|held| held.operation == running.id));
    refresh(&state).await;
    assert_eq!(admitted(&state, "strict", DEV), [4000, 3000]);
    assert_eq!(admitted(&state, "strict", OTHER), NONE);
}

#[laravel::test(app = app)]
async fn outside_an_operation_only_a_strict_node_refuses(app: Application) {
    let state = fleet(&app).await;
    let sent = orders(&state);
    let strict = || vec![way("legacy", "dev", 3000), way("strict", "dev", 3000)];
    let access = json!({"endpoints": [{"address": "10.44.0.10", "port": 3000}]});
    for refused in [
        open(&state, strict()).await,
        keep(&state, strict()).await,
        open_access(&state, "dev", &access, &[]).await,
    ] {
        assert_eq!(refused.unwrap_err().code(), NO_OPERATION);
    }
    // Neither does a legacy node, nor a path of the strict one to itself.
    let fine = || vec![way("legacy", "dev", 3000), way("strict", "strict", 3000)];
    open(&state, fine()).await.unwrap();
    keep(&state, fine()).await.unwrap();
    close("process").await.unwrap();
    assert_eq!((paths().await, orders(&state)), (vec![], sent));
}

/// The node `legacy` can be switched, and has said so.
async fn switchable(app: &Application) -> TestState {
    let state = fleet(app).await;
    let agent = state.bus.agent().unwrap();
    agent.firewall("legacy", |f| f.tells_access = true);
    fake::announce_access(&state, "legacy");
    refresh(&state).await;
    snapshot::deliver(&state, "legacy").await.unwrap();
    reports(&state, "legacy").await;
    state
}

async fn asks(state: &AppState, access: Access) -> Operation {
    let asked = snapshot::switch::request(state, "legacy", access).await;
    asked.unwrap().unwrap()
}

/// What an Operation finds of `legacy` once it may use its path: the access and revision on record, and the same of the table that the
/// node holds, with the ports that this opens to `dev`.
#[derive(Debug, PartialEq)]
struct Found {
    record: (Access, u64),
    table: (Option<Access>, u64),
    ports: Vec<u16>,
}

async fn finds(state: &AppState) -> Found {
    let row = db::get_node("legacy").await.unwrap().unwrap().firewall;
    let agent = state.bus.agent().unwrap();
    let held = agent.firewall("legacy", |f| f.held.clone()).unwrap();
    Found {
        record: (row.access, row.wanted.unwrap().revision),
        table: (held.access, held.revision),
        ports: admitted(state, "legacy", DEV),
    }
}

async fn is_open(op: &Operation) -> bool {
    let now = db::get_operation(op.id).await.unwrap().unwrap();
    now.status.is_open()
}

async fn over(state: &AppState, op: &Operation) -> Operation {
    let ended = operations::wait_settled(state, op.id, Duration::from_secs(10)).await;
    let Ok(ended) = ended else {
        panic!("{} is still open", op.kind);
    };
    ended
}

/// Another sender has the node's firewall, so the switch has reserved nothing yet. The path waits all the same, until the switch is
/// over: refused in its turn, put back by the node, or confirmed.
#[laravel::test(app = app)]
async fn a_path_waits_for_a_recorded_switch_and_goes_by_what_became_of_it(app: Application) {
    let state = switchable(&app).await;
    let agent = state.bus.agent().unwrap();
    for outcome in ["refused", "put back", "confirmed"] {
        let key = Key::new(ResourceKind::FirewallSend, "legacy");
        let busy = state.locks.try_claim([key]).unwrap();
        let switch = asks(&state, Access::Strict).await;
        let (found, mut finding) = tokio::sync::oneshot::channel();
        let op = operations::record("dev", "proof.path", json!({})).await;
        let op = op.unwrap();
        operations::run(&state, op.clone(), |state| async move {
            open(&state, vec![way("legacy", "dev", 3000)]).await?;
            found.send(finds(&state).await).unwrap();
            Ok(json!({}))
        });
        // The path is on record before it waits, so the strict snapshot has it.
        while paths().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let row = db::get_node("legacy").await.unwrap().unwrap().firewall;
        assert_eq!((row.access, row.switch), (Access::Legacy, None));
        assert!(is_open(&op).await && is_open(&switch).await, "{outcome}");
        assert!(finding.try_recv().is_err(), "{outcome}");

        if outcome == "refused" {
            let rule = rule("legacy", "allow", "9000", "10.44.0.13").await;
            db::firewall::fail(rule, "firewall_rule.apply_failed")
                .await
                .unwrap();
            drop(busy);
        } else {
            if outcome == "put back" {
                agent.firewall("legacy", |f| {
                    f.reverts = Some(("firewall.unconfirmed", "no answer"));
                });
            }
            agent.hold_kind(action::FIREWALL_APPLY);
            drop(busy);
            // The node carries the switch out, and nobody has heard of it.
            let order = format!("firewall-switch-{}", switch.id);
            loop {
                agent.wait_for_held_receipt().await;
                let held = agent.drain_pending();
                let is_switch = held.iter().any(|(_, receipt)| receipt.order == order);
                if is_switch {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    assert!(finding.try_recv().is_err(), "{outcome}");
                    agent.hold(false);
                }
                for (node, receipt) in held {
                    assert!(state.bus.deliver_receipt(&node, receipt));
                }
                if is_switch {
                    break;
                }
            }
        }
        let switch = over(&state, &switch).await;
        let op = over(&state, &op).await;
        assert_eq!(op.status, Status::Succeeded, "{outcome}: {op:?}");
        let found = finding.try_recv().unwrap();
        if outcome == "confirmed" {
            assert_eq!(switch.status, Status::Succeeded, "{switch:?}");
            // The very snapshot of the switch admits the path. No other one had to follow.
            let revision = switch.result.unwrap()["revision"].as_u64().unwrap();
            let expected = Found {
                record: (Access::Strict, revision),
                table: (Some(Access::Strict), revision),
                ports: vec![3000],
            };
            assert_eq!(found, expected);
        } else {
            let code = match outcome {
                "refused" => snapshot::switch::RULES_UNFINISHED,
                _ => "firewall.unconfirmed",
            };
            assert_eq!(switch.error_code.as_deref(), Some(code), "{switch:?}");
            let table = found.table.1;
            assert_eq!(found.record, (Access::Legacy, table), "{outcome}");
            assert_eq!(found.table.0, Some(Access::Legacy), "{outcome}");
        }
        statement("DELETE FROM firewall_rules").await;
        agent.firewall("legacy", |f| f.reverts = None);
        snapshot::deliver(&state, "legacy").await.unwrap();
        reports(&state, "legacy").await;
        assert_eq!(paths().await, []);
    }
}

/// The switch is put back, and the node keeps a legacy table with an operator's deny for the consumer. Legacy access opens nothing
/// that a rule denies, so whoever waited is refused by that rule. A deny for somebody else, or for another port, is none of its.
#[laravel::test(app = app)]
async fn a_path_that_waited_goes_by_the_rules_of_the_legacy_table_that_stays(app: Application) {
    let state = switchable(&app).await;
    let agent = state.bus.agent().unwrap();
    agent.firewall("legacy", |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"));
    });
    for (port, source, denied) in [
        ("3000", "10.44.0.12", true),
        ("2000:4000", "10.44.0.0/24", true),
        ("3000", "10.44.0.13", false),
        ("3001", "any", false),
    ] {
        let id = rule("legacy", "deny", port, source).await;
        snapshot::deliver(&state, "legacy").await.unwrap();
        reports(&state, "legacy").await;
        let key = Key::new(ResourceKind::FirewallSend, "legacy");
        let busy = state.locks.try_claim([key]).unwrap();
        let switch = asks(&state, Access::Strict).await;
        let op = operations::record("dev", "proof.path", json!({})).await;
        let op = op.unwrap();
        operations::run(&state, op.clone(), |state| async move {
            open(&state, vec![way("legacy", "dev", 3000)]).await?;
            Ok(json!({}))
        });
        while paths().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(busy);
        let switch = over(&state, &switch).await;
        assert_eq!(switch.error_code.as_deref(), Some("firewall.unconfirmed"));
        let op = over(&state, &op).await;
        if denied {
            assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{source}: {op:?}");
            let error = op.error.unwrap();
            assert!(error.contains("denies 3000/tcp to 10.44.0.12"), "{error}");
            assert!(!error.contains("has strict access"), "{error}");
        } else {
            assert_eq!(op.status, Status::Succeeded, "{source}: {op:?}");
        }
        assert_eq!(paths().await, []);
        db::firewall::delete(id).await.unwrap();
    }
}

/// Runs an Operation that opens `steps` one after the other while a switch of `legacy` waits behind another sender. The node puts the
/// switch back then.
async fn rolls_back_under(state: &AppState, steps: Vec<Vec<Opening>>) -> Operation {
    let agent = state.bus.agent().unwrap();
    agent.firewall("legacy", |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"));
    });
    snapshot::deliver(state, "legacy").await.unwrap();
    let report = fake::report(state, "legacy");
    let reported = crate::presence::test_report(state, report, chrono::Utc::now()).await;
    reported.unwrap();
    let key = Key::new(ResourceKind::FirewallSend, "legacy");
    let busy = state.locks.claim([key], None).await.unwrap();
    let switch = asks(state, Access::Strict).await;
    let op = operations::record("dev", "proof.path", json!({})).await;
    let op = op.unwrap();
    operations::run(state, op.clone(), |state| async move {
        for step in steps {
            open(&state, step).await?;
        }
        Ok(json!({}))
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(is_open(&op).await, "it waits for the switch");
    drop(busy);
    let switch = over(state, &switch).await;
    assert_eq!(switch.error_code.as_deref(), Some("firewall.unconfirmed"));
    over(state, &op).await
}

/// A legacy table opens WireGuard whole, the node's own web ports, and a managed database to its LAN. A container's port on the LAN
/// is closed there without an operator's allow, so whoever waited for the switch may not count on it.
#[laravel::test(app = app)]
async fn a_path_that_waited_needs_the_legacy_table_to_open_it(app: Application) {
    let state = switchable(&app).await;
    for (name, last) in [("legacy", 11), ("dev", 12)] {
        lan(name, last).await;
    }
    cluster_of("office", &["legacy", "dev"]).await;
    db::set_role("legacy", "app-prod", "active", chrono::Utc::now())
        .await
        .unwrap();
    refresh(&state).await;
    let on_lan = |port, path| Opening {
        zone: Zone::ClusterLan,
        path,
        ..way("legacy", "dev", port)
    };
    let database = Opening {
        service: "database".into(),
        ..on_lan(5432, Path::Docker)
    };
    let public = Opening {
        consumer: None,
        service: "web".into(),
        zone: Zone::Wan,
        path: Path::Host,
        ..way("legacy", "dev", 443)
    };
    let host = Opening {
        path: Path::Host,
        ..way("legacy", "dev", 9000)
    };
    let open = [
        ("a container over WireGuard", way("legacy", "dev", 3000)),
        ("the node itself over WireGuard", host),
        ("the node's web port on the LAN", on_lan(443, Path::Host)),
        ("a managed database on the LAN", database.clone()),
        ("a public site", public),
    ];
    for (what, opening) in open {
        let op = rolls_back_under(&state, vec![vec![opening]]).await;
        assert_eq!(op.status, Status::Succeeded, "{what}: {op:?}");
    }
    let closed = [
        ("a container on the LAN", on_lan(3000, Path::Docker)),
        (
            "another port of the node on the LAN",
            on_lan(9000, Path::Host),
        ),
    ];
    for (what, opening) in &closed {
        let op = rolls_back_under(&state, vec![vec![opening.clone()]]).await;
        assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{what}: {op:?}");
        let error = op.error.unwrap();
        assert!(error.contains("nothing opens"), "{error}");
        assert_eq!(paths().await, []);
    }
    // An operator's allow opens the one, and a deny closes the database.
    rule("legacy", "allow", "3000", "192.168.6.12").await;
    let op = rolls_back_under(&state, vec![vec![closed[0].1.clone()]]).await;
    assert_eq!(op.status, Status::Succeeded, "{op:?}");
    rule("legacy", "deny", "5432", "192.168.6.0/24").await;
    let op = rolls_back_under(&state, vec![vec![database]]).await;
    assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{op:?}");
}

/// The agent gives `mail-dev` no web ports of its own: its inbox is reached over WireGuard. On the LAN only the Router of the node's Cluster
/// gets to that Caddy, by its address, and nobody from the internet.
#[laravel::test(app = app)]
async fn a_legacy_mail_node_has_no_web_ports_on_its_lan(app: Application) {
    let state = switchable(&app).await;
    for (name, last) in [("legacy", 11), ("dev", 12), ("other", 13)] {
        lan(name, last).await;
    }
    let cluster = cluster_of("office", &["legacy", "dev", "other"]).await;
    db::set_role("legacy", "mail-dev", "active", chrono::Utc::now())
        .await
        .unwrap();
    refresh(&state).await;
    let web = |consumer: Option<&str>, zone, port| Opening {
        consumer: consumer.map(str::to_owned),
        zone,
        path: Path::Host,
        ..way("legacy", "dev", port)
    };
    let closed = async |what: &str, opening: Opening| {
        let op = rolls_back_under(&state, vec![vec![opening]]).await;
        assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{what}: {op:?}");
        assert!(op.error.unwrap().contains("nothing opens"), "{what}");
    };
    let opens = async |what: &str, opening: Opening| {
        let op = rolls_back_under(&state, vec![vec![opening]]).await;
        assert_eq!(op.status, Status::Succeeded, "{what}: {op:?}");
    };
    for port in [80, 443] {
        closed("a neighbour", web(Some("dev"), Zone::ClusterLan, port)).await;
        opens("over WireGuard", web(Some("dev"), Zone::Wireguard, port)).await;
    }
    let site = Opening {
        service: "web".into(),
        ..web(None, Zone::Wan, 443)
    };
    closed("a public site", site).await;

    let now = chrono::Utc::now();
    let active = (Some("dev"), Some("active"), State::Active);
    db::clusters::set_router(cluster, active.0, active.1, None, active.2, now)
        .await
        .unwrap();
    refresh(&state).await;
    opens("the Router", web(Some("dev"), Zone::ClusterLan, 443)).await;
    closed("another member", web(Some("other"), Zone::ClusterLan, 443)).await;
    closed("another port", web(Some("dev"), Zone::ClusterLan, 8080)).await;

    // With a role whose sites the agent serves, everyone gets to the same ports.
    db::set_role("legacy", "app-dev", "active", now)
        .await
        .unwrap();
    refresh(&state).await;
    opens("another member", web(Some("other"), Zone::ClusterLan, 443)).await;
}

/// An Operation can open its paths one by one. The switch that held up the first is over by the second.
#[laravel::test(app = app)]
async fn every_later_path_of_an_operation_that_waited_goes_by_that_table_too(app: Application) {
    let state = switchable(&app).await;
    rule("legacy", "deny", "3001", "10.44.0.12").await;
    let steps = [3000, 3001].map(|port| vec![way("legacy", "dev", port)]);
    let op = rolls_back_under(&state, steps.into()).await;
    assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{op:?}");
    assert!(op.error.unwrap().contains("denies 3001/tcp"));
    assert_eq!(paths().await, []);
}

/// The Operation was let through on a legacy node, and a whole switch ended before it writes. No switch is on its way any more, but what
/// let it through is no longer what it was. An attachment before the first release looks in the very transaction that records it.
#[laravel::test(app = app)]
async fn an_admission_is_judged_again_after_a_switch_that_ended_since(app: Application) {
    let state = switchable(&app).await;
    for (confirms, denied) in [(false, false), (false, true), (true, false), (true, true)] {
        let why = format!("confirms: {confirms}, denied: {denied}");
        let agent = state.bus.agent().unwrap();
        agent.firewall("legacy", |f| {
            f.reverts = (!confirms).then_some(("firewall.unconfirmed", "no answer"));
        });
        let op = run(&state, move |state| async move {
            let openings = [way("legacy", "dev", 3000), way("strict", "dev", 3000)];
            for opening in openings {
                open(&state, vec![opening]).await?;
            }
            if denied {
                rule("legacy", "deny", "3000", "10.44.0.12").await;
            }
            // Neither a rule nor another revision is a switch.
            snapshot::deliver(&state, "legacy").await?;
            let report = fake::report(&state, "legacy");
            let reported = crate::presence::test_report(&state, report, chrono::Utc::now());
            reported.await.unwrap();
            assert!(!is_overtaken().await.unwrap());

            let switch = over(&state, &asks(&state, Access::Strict).await).await;
            assert_eq!(switch.status == Status::Succeeded, confirms, "{switch:?}");
            assert!(!db::firewall::becomes_strict("legacy").await.unwrap());
            let overtaken = db::transaction(async |_| is_overtaken().await);
            assert!(overtaken.await.unwrap());
            assert!(!has_begun("first").await?);
            let first = Write {
                last: false,
                ..Write::only("first")
            };
            begin(&state, first).await?;
            assert!(has_begun("first").await?);
            assert!(!is_overtaken().await.unwrap());
            // From its last write on, nobody asks the job about them again.
            begin(&state, Write::only("second")).await?;
            assert!(admissions().await.unwrap().is_empty());
            Ok(json!({}))
        })
        .await;
        if denied {
            assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{why}: {op:?}");
            assert!(op.error.unwrap().contains("denies 3000/tcp"), "{why}");
        } else {
            assert_eq!(op.status, Status::Succeeded, "{why}: {op:?}");
        }
        assert_eq!(paths().await, [], "{why}");
        statement("DELETE FROM firewall_rules").await;
        if confirms {
            let back = over(&state, &asks(&state, Access::Legacy).await).await;
            assert_eq!(back.status, Status::Succeeded, "{back:?}");
        }
        snapshot::deliver(&state, "legacy").await.unwrap();
        reports(&state, "legacy").await;
    }
}

/// Lets the resumed Operation of the test below look for its path.
static SWITCH_IS_OVER: Notify = Notify::const_new();
/// Has the job of the stopped Hub never go on.
static HUB_STOPS: Notify = Notify::const_new();

const FIRST: Write<'static> = Write {
    name: "first",
    stopped: false,
    last: false,
};

fn resumes_a_path(state: &AppState, op: &Operation) -> Option<Resumed> {
    let (state, op) = (state.clone(), op.clone());
    let job: operations::Job = match op.kind.as_str() {
        kind::NODE_CONVERGE if op.input["began"] == true => Box::pin(async move {
            begin(&state, FIRST).await?;
            let second = begin_with(&state, Write::only("second"), || {
                Box::pin(async {
                    let written = operations::record_step("written", &json!({})).await;
                    written.map_err(laravel::Error::msg)
                })
            });
            let refused = second.await.unwrap_err();
            assert!(operations::load_step("written").await?.is_none());
            // The first write can have been sent, so it never asks again.
            begin(&state, FIRST).await?;
            Err(refused)
        }),
        kind::NODE_CONVERGE => Box::pin(async move {
            SWITCH_IS_OVER.notified().await;
            open(&state, vec![way("legacy", "dev", 3000)]).await?;
            Ok(json!({}))
        }),
        "firewall.access" => Box::pin(snapshot::switch::resume(state, op)),
        _ => return None,
    };
    Some(job.into())
}

/// The Hub stops while a durable Operation waits. That ends the switch, which has no number yet, and the Operation goes on after it.
#[laravel::test(app = app)]
async fn an_operation_that_waited_goes_by_that_table_after_a_restart_too(app: Application) {
    let state = switchable(&app).await;
    rule("legacy", "deny", "3000", "10.44.0.12").await;
    snapshot::deliver(&state, "legacy").await.unwrap();
    reports(&state, "legacy").await;
    let key = Key::new(ResourceKind::FirewallSend, "legacy");
    // Nobody of the stopped Hub goes on.
    let _stopped = state.locks.try_claim([key]).unwrap();
    let switch = asks(&state, Access::Strict).await;
    let op = operations::record("dev", kind::NODE_CONVERGE, json!({})).await;
    let op = op.unwrap();
    operations::run(&state, op.clone(), |state| async move {
        tokio::select! {
            opened = open(&state, vec![way("legacy", "dev", 3000)]) => opened?,
            () = HUB_STOPS.notified() => std::future::pending().await,
        }
        Ok(json!({}))
    });
    while paths().await.is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    HUB_STOPS.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let hub = AppState {
        locks: crate::locks::Locks::default(),
        operation_runs: Default::default(),
        ..AppState::clone(&state)
    };
    operations::resume(&hub, resumes_a_path).await.unwrap();
    let switch = over(&hub, &switch).await;
    assert_eq!(
        switch.error_code.as_deref(),
        Some(operations::interrupt::CODE)
    );
    SWITCH_IS_OVER.notify_one();
    let op = over(&hub, &op).await;
    assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{op:?}");
}

/// The Hub stops between two writes of an Operation, with a switch on its way that it never waited for. The write that began goes on,
/// and the other one is judged by the table that the node kept, by what the Operation has on record.
#[laravel::test(app = app)]
async fn a_restart_between_two_writes_judges_the_one_that_did_not_begin(app: Application) {
    let state = switchable(&app).await;
    let op = operations::record("dev", kind::NODE_CONVERGE, json!({"began": true}));
    let op = op.await.unwrap();
    operations::run(&state, op.clone(), |state| async move {
        open(&state, vec![way("legacy", "dev", 3000)]).await?;
        begin(&state, FIRST).await?;
        rule("legacy", "deny", "3000", "10.44.0.12").await;
        operations::record_step("ready", &json!({})).await?;
        std::future::pending().await
    });
    while db::operation_step(op.id, "ready").await.unwrap().is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    snapshot::deliver(&state, "legacy").await.unwrap();
    reports(&state, "legacy").await;
    let turn = Key::new(ResourceKind::FirewallSend, "legacy");
    let _busy = state.locks.claim([turn], None).await.unwrap();
    let switch = asks(&state, Access::Strict).await;
    let hub = AppState {
        locks: crate::locks::Locks::default(),
        operation_runs: Default::default(),
        ..AppState::clone(&state)
    };
    operations::resume(&hub, resumes_a_path).await.unwrap();
    let switch = over(&hub, &switch).await;
    assert_eq!(switch.status, Status::Failed, "{switch:?}");
    let op = over(&hub, &op).await;
    assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{op:?}");
    assert!(op.error.unwrap().contains("denies 3000/tcp"));
}

/// Something is stopped for the write, so it does not wait for a switch however long that takes.
#[laravel::test(app = app)]
async fn a_write_that_something_is_stopped_for_gives_up_on_a_switch(app: Application) {
    let state = switchable(&app).await;
    let op = run(&state, |state| async move {
        open(&state, vec![way("legacy", "dev", 3000)]).await?;
        let turn = Key::new(ResourceKind::FirewallSend, "legacy");
        let _busy = state.locks.claim([turn], None).await.unwrap();
        asks(&state, Access::Strict).await;
        let write = Write {
            stopped: true,
            ..Write::only("second")
        };
        let refused = begin(&state, write).await.unwrap_err();
        assert!(!has_begun("second").await?);
        Err(refused)
    })
    .await;
    assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{op:?}");
    assert!(op.error.unwrap().contains("still on its way on legacy"));
}

/// The Operation was let through by the legacy table, and still uses the path when somebody asks for strict access.
#[laravel::test(app = app)]
async fn a_switch_takes_along_the_path_of_an_operation_that_was_first(app: Application) {
    let state = switchable(&app).await;
    let op = run(&state, |state| async move {
        open(&state, vec![way("legacy", "dev", 3000)]).await?;
        assert_eq!(finds(&state).await.record.0, Access::Legacy);
        let switch = asks(&state, Access::Strict).await;
        let switch = over(&state, &switch).await;
        assert_eq!(switch.status, Status::Succeeded, "{switch:?}");
        let found = finds(&state).await;
        let revision = switch.result.unwrap()["revision"].as_u64().unwrap();
        assert_eq!(found.table, (Some(Access::Strict), revision));
        assert_eq!(found.ports, [3000]);
        Ok(json!({}))
    })
    .await;
    assert_eq!(op.status, Status::Succeeded, "{op:?}");
}

/// Only a switch to strict access of the very node holds a path up, and only an Operation can wait for one.
#[laravel::test(app = app)]
async fn a_queued_switch_holds_up_no_other_path_and_a_wait_can_be_cancelled(app: Application) {
    let state = switchable(&app).await;
    let key = Key::new(ResourceKind::FirewallSend, "legacy");
    let _busy = state.locks.try_claim([key]).unwrap();
    let back = asks(&state, Access::Legacy).await;
    let passes = async |node: &'static str| {
        let op = run(&state, move |state| async move {
            open(&state, vec![way(node, "dev", 3000)]).await?;
            Ok(json!({}))
        });
        assert_eq!(op.await.status, Status::Succeeded, "{node}");
    };
    passes("legacy").await;
    assert!(state.operation_runs.request(back.id));
    over(&state, &back).await;

    let switch = asks(&state, Access::Strict).await;
    passes("strict").await;
    let alone = open(&state, vec![way("legacy", "dev", 3000)]).await;
    assert_eq!(alone.unwrap_err().code(), NO_OPERATION);
    let op = operations::record("dev", "proof.path", json!({})).await;
    let op = op.unwrap();
    operations::run(&state, op.clone(), |state| async move {
        open(&state, vec![way("legacy", "dev", 3000)]).await?;
        Ok(json!({}))
    });
    while paths().await.is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(state.operation_runs.request(op.id));
    assert_eq!(over(&state, &op).await.status, Status::Cancelled);
    assert_eq!(paths().await, []);
    // The cancel of a switch in the queue frees whoever waits for it.
    let waits = run(&state, |state| async move {
        assert!(state.operation_runs.request(switch.id));
        open(&state, vec![way("legacy", "dev", 3000)]).await?;
        Ok(json!({}))
    });
    assert_eq!(waits.await.status, Status::Succeeded);
}

/// Nor may it use a path that a record gives already: whether the node holds it is asked for an Operation alone.
#[laravel::test(app = app)]
async fn outside_an_operation_a_recorded_path_is_refused_too(app: Application) {
    let state = fleet(&app).await;
    let access = json!({"endpoints": [{"address": "10.44.0.10", "port": 5432}]});
    let shared = database("strict", 5432, "10.44.0.10", None).await;
    let instance = instance_on("dev", "shop", "laravel-app", "active").await;
    let attached = ddb::set_target(instance, "DB", shared, chrono::Utc::now()).await;
    attached.unwrap();
    // First the node has yet to hear of the path, then it holds it.
    for settled in [false, true] {
        if settled {
            refresh(&state).await;
            reports(&state, "strict").await;
            assert_eq!(admitted(&state, "strict", DEV), [5432]);
        }
        let ran = state.bus.agent().unwrap().runs().len();
        for refused in [
            open_access(&state, "dev", &access, &[]).await,
            open(&state, vec![server("dev")]).await,
        ] {
            assert_eq!(refused.unwrap_err().code(), NO_OPERATION, "{settled}");
        }
        assert_eq!(paths().await, []);
        assert_eq!(state.bus.agent().unwrap().runs().len(), ran);
    }
    // The strict node's own containers go nowhere, and the legacy node asks for nothing.
    open_access(&state, "strict", &access, &[]).await.unwrap();
    database("legacy", 5432, "10.44.0.11", None).await;
    let access = json!({"endpoints": [{"address": "10.44.0.11", "port": 5432}]});
    open_access(&state, "dev", &access, &[]).await.unwrap();
    assert_eq!(paths().await, []);
}

/// What a node has of itself it reaches without its firewall, and nobody waits for a node that admits everything anyway.
#[laravel::test(app = app)]
async fn a_node_to_itself_and_a_legacy_node_hold_nothing_up(app: Application) {
    let state = fleet(&app).await;
    for name in ["strict", "legacy"] {
        state.presence.forget(name);
    }
    let sent = orders(&state);
    let op = run(&state, |state| async move {
        let access = json!({"endpoints": [
            {"address": "10.44.0.10", "port": 3000}, {"address": "10.44.0.11", "port": 3000},
        ]});
        open_access(&state, "strict", &access, &[]).await?;
        open(&state, vec![way("strict", "strict", 3001)]).await?;
        assert_eq!(paths().await, [("strict".to_owned(), 3000)]);
        Ok(json!({}))
    })
    .await;
    assert_eq!(op.status, Status::Succeeded, "{op:?}");
    assert_eq!((paths().await, orders(&state)), (vec![], sent));
}

#[laravel::test(app = app)]
async fn a_refusing_or_offline_strict_node_opens_no_path(app: Application) {
    let state = fleet(&app).await;
    let agent = state.bus.agent().unwrap();
    let opens = async || {
        run(&state, |state| async move {
            open(&state, vec![way("strict", "dev", 3000)]).await?;
            Ok(json!({}))
        })
        .await
    };
    agent.firewall("strict", |f| f.fails = Some("firewall.apply_failed"));
    failed(&opens().await, NOT_OPEN, "firewall.apply_failed");
    agent.firewall("strict", |f| f.fails = None);
    state.presence.forget("strict");
    failed(&opens().await, NOT_OPEN, "node.offline");
    assert_eq!(paths().await, []);

    // Back again, it gets nothing of either try.
    let now = chrono::Utc::now();
    let back = crate::presence::test_come_online(&state, "strict", now).await;
    back.unwrap();
    refresh(&state).await;
    assert_eq!(admitted(&state, "strict", DEV), NONE);
    assert_eq!(opens().await.status, Status::Succeeded);
}

/// A node that applied the newest revision still drops what an operator denies, or what nobody can be named for.
#[laravel::test(app = app)]
async fn a_path_counts_only_when_the_node_admits_it(app: Application) {
    let state = fleet(&app).await;
    let opens = async |consumer: &'static str| {
        run(&state, move |state| async move {
            open(&state, vec![way("strict", consumer, 3000)]).await?;
            Ok(json!({}))
        })
        .await
    };
    rule("strict", "deny", "2000:4000", "10.44.0.0/24").await;
    failed(&opens("dev").await, NOT_OPEN, "denies 3000/tcp");
    // An operator's allow for this one address comes first.
    rule("strict", "allow", "3000", "10.44.0.12").await;
    assert_eq!(opens("dev").await.status, Status::Succeeded);
    failed(&opens("other").await, NOT_OPEN, "denies 3000/tcp");

    let bare = db::insert_node("bare", "h", &[], chrono::Utc::now()).await;
    bare.unwrap();
    let sent = orders(&state);
    failed(&opens("bare").await, NOT_OPEN, "node bare has no address");
    assert_eq!((paths().await, orders(&state)), (vec![], sent));
}

/// A path on record opens nothing new. Its node can be away when it holds the revision that gives it, and only then.
#[laravel::test(app = app)]
async fn a_recorded_path_on_a_settled_node_is_judged_while_it_is_away(app: Application) {
    let state = fleet(&app).await;
    let shared = database("strict", 5432, "10.44.0.10", None).await;
    let instance = instance_on("dev", "shop", "laravel-app", "active").await;
    let now = chrono::Utc::now();
    ddb::set_target(instance, "DB", shared, now).await.unwrap();
    // Through both entries, which agree.
    let uses = async |consumer: &'static str| {
        let accessed = run(&state, move |state| async move {
            let access = json!({"endpoints": [{"address": "10.44.0.10", "port": 5432}]});
            let used = open_access(&state, consumer, &access, &[]).await;
            assert_eq!(paths().await, []);
            used.map(|()| json!({}))
        })
        .await;
        let opened = run(&state, move |state| async move {
            let used = open(&state, vec![server(consumer)]).await;
            assert_eq!(paths().await, []);
            used.map(|()| json!({}))
        })
        .await;
        assert_eq!(
            (opened.status, &opened.error),
            (accessed.status, &accessed.error)
        );
        opened
    };
    // It has yet to hear of the path, so the Operation brings it the revision.
    assert_eq!(uses("dev").await.status, Status::Succeeded);
    assert_eq!(admitted(&state, "strict", DEV), [5432]);
    reports(&state, "strict").await;
    state.presence.forget("strict");
    let sent = orders(&state);
    assert_eq!(uses("dev").await.status, Status::Succeeded);

    // Another consumer is on record since, and the node does not know.
    let later = instance_on("other", "later", "laravel-app", "active").await;
    ddb::set_target(later, "DB", shared, now).await.unwrap();
    failed(&uses("other").await, NOT_OPEN, "node.offline");
    assert_eq!(orders(&state), sent);

    // It settles on a revision that has a deny in front, and leaves again.
    let back = crate::presence::test_come_online(&state, "strict", now).await;
    back.unwrap();
    rule("strict", "deny", "5432", "10.44.0.12").await;
    snapshot::deliver(&state, "strict").await.unwrap();
    reports(&state, "strict").await;
    state.presence.forget("strict");
    let sent = orders(&state);
    failed(&uses("dev").await, NOT_OPEN, "denies 5432/tcp");
    assert_eq!(uses("other").await.status, Status::Succeeded);
    assert_eq!(orders(&state), sent);
}

/// The node keeps each port that `sshd` has for its `admin` set, also one that an exposure and an operator open.
#[laravel::test(app = app)]
async fn an_ssh_port_of_the_node_is_no_open_path(app: Application) {
    let state = fleet(&app).await;
    let agent = state.bus.agent().unwrap();
    agent.firewall("strict", |f| f.ssh_ports = vec![2222]);
    rule("strict", "allow", "2222", "any").await;
    let opens = async |consumer: &'static str, port| {
        run(&state, move |state| async move {
            let opening = Opening {
                path: Path::Host,
                ..way("strict", consumer, port)
            };
            open(&state, vec![opening]).await?;
            Ok(json!({}))
        })
        .await
    };
    failed(&opens("dev", 2222).await, NOT_OPEN, "SSH on 2222/tcp");
    assert_eq!(paths().await, []);
    assert_eq!(opens("dev", 2223).await.status, Status::Succeeded);
    // A grant to the Hub makes it an administrator.
    let now = chrono::Utc::now();
    let granted = db::access::add_grant("dev", crate::testing::SERVING_NODE, now).await;
    granted.unwrap();
    assert_eq!(opens("dev", 2222).await.status, Status::Succeeded);
}

/// Lets the resumed Operation of the test below end.
static GO: Notify = Notify::const_new();

fn resumable(_: &AppState, op: &Operation) -> Option<Resumed> {
    let job: operations::Job = Box::pin(async {
        GO.notified().await;
        Ok(json!({}))
    });
    (op.kind == kind::NODE_CONVERGE).then(|| job.into())
}

/// The Hub starts again while three Operations are on record: one that ends there, one that goes on, and one that an
/// earlier release, which knows no paths, ended in between.
#[laravel::test(app = app)]
async fn a_restart_ends_the_paths_of_the_operations_that_do_not_go_on(app: Application) {
    let state = fleet(&app).await;
    let mut ops = Vec::new();
    for (kind, port) in [
        ("proof.path", 3000),
        (kind::NODE_CONVERGE, 3001),
        ("proof.path", 3002),
    ] {
        let op = operations::record("dev", kind, json!({})).await.unwrap();
        let opening = way("strict", "dev", port);
        held_paths::hold(op.id, &[opening]).await.unwrap();
        ops.push(op.id);
    }
    db::sql("UPDATE operations SET status = 'failed', finished_at = created_at WHERE id = ?1")
        .unwrap()
        .bind(ops[2].to_string())
        .statement()
        .await
        .unwrap();
    refresh(&state).await;
    assert_eq!(admitted(&state, "strict", DEV), [3000, 3001, 3002]);

    let hub = AppState {
        locks: crate::locks::Locks::default(),
        operation_runs: Default::default(),
        ..AppState::clone(&state)
    };
    operations::resume(&hub, resumable).await.unwrap();
    assert_eq!(paths().await, [("dev".to_owned(), 3001)]);
    refresh(&hub).await;
    assert_eq!(admitted(&hub, "strict", DEV), [3001]);

    GO.notify_one();
    let ended = operations::wait_settled(&hub, ops[1], Duration::from_secs(10)).await;
    assert_eq!(ended.unwrap().status, Status::Succeeded);
    assert_eq!(paths().await, []);
}

/// A Route of `node` to `upstream` that is no record yet.
async fn draft(node: &str, publication: &str, upstream: &str) -> Route {
    let id = route("draft.example.test", node, publication, Some(upstream)).await;
    let route = db::routes::get(id).await.unwrap().unwrap();
    db::routes::delete(id).await.unwrap();
    route
}

/// Opens a private Route of `node` to `upstream` as an Operation.
async fn publishes(state: &AppState, node: &'static str, upstream: &'static str) -> Operation {
    run(state, move |state| async move {
        open_route(&state, &draft(node, "private", upstream).await).await?;
        Ok(json!({}))
    })
    .await
}

fn succeeded(op: &Operation, what: &str) {
    assert_eq!(op.status, Status::Succeeded, "{what}: {op:?}");
}

/// The ports that `node` opens to the internet, in the snapshot it holds.
fn public(state: &AppState, node: &str) -> Vec<(u16, Protocol)> {
    let agent = state.bus.agent().unwrap();
    let held = agent.firewall(node, |f| f.held.clone()).unwrap();
    let wan = held.exposures.iter().filter(|e| e.zone == Zone::Wan);
    let mut wan: Vec<_> = wan.map(|e| (e.port.get(), e.protocol)).collect();
    wan.sort_unstable();
    wan
}

async fn end(op: Operation) {
    db::sql("UPDATE operations SET status = 'failed', finished_at = created_at WHERE id = ?1")
        .unwrap()
        .bind(op.id.to_string())
        .statement()
        .await
        .unwrap();
}

/// The port of a Process opens for the Route. Any other port of a strict node has to be open already, and stays as it was.
#[laravel::test(app = app)]
async fn a_route_opens_only_the_port_of_a_process(app: Application) {
    let state = fleet(&app).await;
    private_names().await;
    process("strict", "panel", &["10.44.0.10:3000:80"]).await;
    for upstream in ["http://10.44.0.10:3000", "http://strict.fleet.test:3000"] {
        let op = run(&state, move |state| async move {
            open_route(&state, &draft("dev", "private", upstream).await).await?;
            assert_eq!(admitted(&state, "strict", DEV), [3000]);
            assert_eq!(public(&state, "strict"), []);
            Ok(json!({}))
        })
        .await;
        succeeded(&op, upstream);
        assert_eq!(paths().await, []);
        refresh(&state).await;
        assert_eq!(admitted(&state, "strict", DEV), NONE);
    }
    reports(&state, "strict").await;
    let unpublished = "http://strict.fleet.test:9000";
    let sent = orders(&state);
    let op = publishes(&state, "dev", unpublished).await;
    failed(&op, NOT_OPEN, "nothing opens 9000/tcp");
    assert_eq!((paths().await, orders(&state)), (vec![], sent));
    // What another Operation holds open ends with that one, so it is no admission of this one.
    let other = operations::record("other", "proof.path", json!({})).await;
    let other = other.unwrap();
    let theirs = Opening {
        path: Path::Host,
        ..way("strict", "dev", 9000)
    };
    held_paths::hold(other.id, &[theirs]).await.unwrap();
    refresh(&state).await;
    assert_eq!(admitted(&state, "strict", DEV), [9000]);
    let op = publishes(&state, "dev", unpublished).await;
    failed(&op, NOT_OPEN, "nothing opens 9000/tcp");
    end(other).await;
    held_paths::end_left().await.unwrap();

    rule("strict", "allow", "9000", "10.44.0.12").await;
    succeeded(&publishes(&state, "dev", unpublished).await, "allowed");
    assert_eq!(admitted(&state, "strict", DEV), NONE);
    let op = publishes(&state, "other", unpublished).await;
    failed(&op, NOT_OPEN, "nothing opens 9000/tcp");
}

/// It has no address that the strict node could admit, whether the port is published or not.
#[laravel::test(app = app)]
async fn a_proxy_without_an_address_there_is_refused_before_anything_opens(app: Application) {
    let state = fleet(&app).await;
    private_names().await;
    process("strict", "panel", &["10.44.0.10:3000:80"]).await;
    let bare = db::insert_node("bare", "h", &[], chrono::Utc::now()).await;
    bare.unwrap();
    rule("strict", "allow", "9000", "any").await;
    refresh(&state).await;
    let sent = orders(&state);
    for upstream in [
        "http://10.44.0.10:3000",
        "http://strict.fleet.test:3000",
        "http://strict.fleet.test:9000",
    ] {
        let op = publishes(&state, "bare", upstream).await;
        failed(&op, NOT_OPEN, "node bare has no address");
    }
    assert_eq!((paths().await, orders(&state)), (vec![], sent));
}

/// A strict node that cannot be asked admits nothing the Hub has not seen it hold. A refused change leaves the site it had.
#[laravel::test(app = app)]
async fn an_unconfirmed_path_refuses_and_keeps_the_served_site(app: Application) {
    let state = fleet(&app).await;
    process(
        "strict",
        "panel",
        &["10.44.0.10:3000:80", "10.44.0.10:3001:81"],
    )
    .await;
    let upstream = Some("http://10.44.0.10:3000");
    let id = route("panel.example.test", "dev", "private", upstream).await;
    db::routes::set_status(id, "active", chrono::Utc::now())
        .await
        .unwrap();
    refresh(&state).await;
    reports(&state, "strict").await;
    let moves = async |port: u16| {
        run(&state, move |state| async move {
            let mut next = db::routes::get(id).await.map_err(db_err)?.unwrap();
            next.upstream = Some(format!("http://10.44.0.10:{port}"));
            open_route(&state, &next).await?;
            Ok(json!({}))
        })
        .await
    };
    state.presence.forget("strict");
    for port in [3001, 9000] {
        // The first is new to the node. No record gives the second, and the node holds no more than the Hub knows.
        let why = if port == 3001 {
            "node.offline"
        } else {
            "9000/tcp"
        };
        failed(&moves(port).await, NOT_OPEN, why);
        assert_eq!(admitted(&state, "strict", DEV), [3000]);
    }
    // What it holds by its own word is judged while it is away.
    succeeded(&moves(3000).await, "the site it has");
    rule("strict", "allow", "9000", "10.44.0.12").await;
    failed(&moves(9000).await, NOT_OPEN, "node.offline");

    // It is back, and busy, until someone cancels.
    let now = chrono::Utc::now();
    let back = crate::presence::test_come_online(&state, "strict", now).await;
    back.unwrap();
    let key = Key::new(ResourceKind::FirewallSend, "strict");
    let busy = state.locks.claim([key], None).await.unwrap();
    let op = operations::record("dev", "proof.path", json!({})).await;
    let op = op.unwrap();
    let running = op.id;
    operations::run_held(&state, op, (), move |state| async move {
        let mut next = db::routes::get(id).await.map_err(db_err)?.unwrap();
        next.upstream = Some("http://10.44.0.10:3001".into());
        open_route(&state, &next).await?;
        Ok(json!({}))
    });
    while paths().await.is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(state.operation_runs.request(running));
    let ended = operations::wait_settled(&state, running, Duration::from_secs(10)).await;
    assert_eq!(ended.unwrap().status, Status::Cancelled);
    drop(busy);
    refresh(&state).await;
    assert_eq!(paths().await, []);
    assert_eq!(admitted(&state, "strict", DEV), [3000]);
}

/// Two nodes have the LAN address. The one in the proxy's own Cluster decides, and outside a Cluster both do.
#[laravel::test(app = app)]
async fn another_cluster_does_not_stand_in_for_a_denied_member(app: Application) {
    let state = fleet(&app).await;
    connected(&state, "twin", 14, Access::Strict).await;
    for (name, last) in [("strict", 40), ("twin", 40), ("dev", 30), ("other", 31)] {
        lan(name, last).await;
    }
    refresh(&state).await;
    let upstream = "http://192.168.6.40:3000";
    rule("twin", "allow", "3000", "192.168.6.0/24").await;
    let op = publishes(&state, "dev", upstream).await;
    failed(&op, NOT_OPEN, "nothing opens 3000/tcp");
    cluster_of("one", &["dev", "strict"]).await;
    cluster_of("two", &["other", "twin"]).await;
    let op = publishes(&state, "dev", upstream).await;
    failed(&op, NOT_OPEN, "nothing opens 3000/tcp");
    succeeded(&publishes(&state, "other", upstream).await, "its own twin");
    rule("strict", "allow", "3000", "192.168.6.30").await;
    succeeded(&publishes(&state, "dev", upstream).await, "allowed");
    assert_eq!(paths().await, []);
}

/// A production name on the Router leads to the member on its own port, which the records of the Cluster open and an operator
/// can deny. While they cannot say how, a strict member refuses and a legacy fleet goes on.
#[laravel::test(app = app)]
async fn a_routed_proxy_asks_the_member_it_dials(app: Application) {
    let state = fleet(&app).await;
    let now = chrono::Utc::now();
    let cluster = cluster_of("production", &["dev", "strict"]).await;
    let stable = async || routes_through(cluster, "dev", "active", None, State::Active).await;
    stable().await;
    active_route("shop.prod", "strict", "private").await;
    let settings = orbit_proto::RoleSettings {
        caddy_https_port: Some(8443),
        ..Default::default()
    };
    db::node_settings::set_settings("strict", &settings)
        .await
        .unwrap();
    for (name, last) in [("strict", 40), ("dev", 30)] {
        lan(name, last).await;
    }
    let shop = "https://shop.prod";
    // Nothing serves web pages there.
    let op = publishes(&state, "dev", shop).await;
    failed(&op, NOT_OPEN, "nothing opens 8443/tcp on cluster_lan");
    db::set_role("strict", "app-prod", "active", now)
        .await
        .unwrap();
    succeeded(&publishes(&state, "dev", shop).await, "a web node");
    assert_eq!(paths().await, []);

    // Its own TLS name keeps a restricted proxy off that way: without a private DNS its name leads nowhere.
    let restricted = run(&state, |state| async move {
        let mut route = draft("dev", "public", "https://shop.prod").await;
        route.restricted_proxy = Some(orbit_proto::ingress::RestrictedProxy::new(
            vec!["/js/*".into()],
            "shop.internal.test".into(),
        ));
        open_route(&state, &route).await?;
        Ok(json!({}))
    })
    .await;
    failed(&restricted, NOT_OPEN, "the private DNS leads shop.prod");

    let denied = rule("strict", "deny", "8443", "192.168.6.30").await;
    let op = publishes(&state, "dev", shop).await;
    failed(&op, NOT_OPEN, "denies 8443/tcp");
    db::sql("DELETE FROM firewall_rules WHERE id = ?1")
        .unwrap()
        .bind(denied)
        .statement()
        .await
        .unwrap();
    routes_through(cluster, "dev", "activating", None, State::Active).await;
    let op = publishes(&state, "dev", shop).await;
    failed(&op, NOT_OPEN, "changing its Router");
    stable().await;

    // A configuration that it may have kept counts for a new site. The sites it serves are asked for the one it is about to get.
    db::clusters::record_departure(cluster, "dev", now)
        .await
        .unwrap();
    route("front.example.test", "dev", "private", Some(shop)).await;
    let op = publishes(&state, "dev", "https://gone.prod").await;
    failed(&op, NOT_OPEN, "may hold an earlier Cluster configuration");
    let served = async || {
        run(&state, |state| async move {
            open_served_routes(&state, "dev").await?;
            Ok(json!({}))
        })
        .await
    };
    db::sql("UPDATE routes SET status = 'active'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    succeeded(&served().await, "the served site");
    rule("strict", "deny", "8443", "192.168.6.30").await;
    failed(&served().await, NOT_OPEN, "denies 8443/tcp");
    // Access is all that differs: nobody asks a legacy member.
    db::firewall::set_access("strict", Access::Legacy)
        .await
        .unwrap();
    succeeded(&served().await, "a legacy member");
    succeeded(&publishes(&state, "dev", "https://gone.prod").await, "too");
}

/// Only a node that serves a public Route, or is about to, opens its web ports to everyone, HTTP/3 included.
#[laravel::test(app = app)]
async fn public_web_ports_open_on_the_public_serving_node_alone(app: Application) {
    let state = fleet(&app).await;
    connected(&state, "source", 14, Access::Strict).await;
    let settings = orbit_proto::RoleSettings {
        caddy_http_port: Some(8480),
        caddy_https_port: Some(8444),
        ..Default::default()
    };
    db::node_settings::set_settings("strict", &settings)
        .await
        .unwrap();
    process("source", "panel", &["10.44.0.14:3000:80"]).await;
    refresh(&state).await;
    let own = [
        (8444, Protocol::Tcp),
        (8444, Protocol::Udp),
        (8480, Protocol::Tcp),
    ];
    for (publication, expected) in [("public", own.to_vec()), ("private", vec![])] {
        let op = run(&state, move |state| async move {
            let route = draft("strict", publication, "http://127.0.0.1:9000").await;
            open_route(&state, &route).await?;
            assert_eq!(public(&state, "strict"), expected);
            assert_eq!(public(&state, "source"), []);
            Ok(json!({}))
        })
        .await;
        succeeded(&op, publication);
        refresh(&state).await;
        assert_eq!(public(&state, "strict"), []);
    }

    // The role brings the public ports along, also when no Route moves with it.
    let mut every = own.to_vec();
    every.extend([
        (80, Protocol::Tcp),
        (443, Protocol::Tcp),
        (443, Protocol::Udp),
    ]);
    every.sort_unstable();
    for moving in [false, true] {
        let every = every.clone();
        let op = run(&state, move |state| async move {
            let mut routes = Vec::new();
            if moving {
                routes.push(draft("dev", "public", "http://10.44.0.14:3000").await);
            }
            open_moving_routes(&state, "dev", "strict", &routes).await?;
            assert_eq!(public(&state, "strict"), every);
            // Both proxies reach the upstream until the relocation ended.
            refresh(&state).await;
            let both = if moving { vec![3000] } else { vec![] };
            for proxy in [DEV, [10, 44, 0, 10]] {
                assert_eq!(admitted(&state, "source", proxy), both);
            }
            Ok(json!({}))
        })
        .await;
        succeeded(&op, "moves");
        assert_eq!(held_paths::list().await.unwrap(), []);
        refresh(&state).await;
        assert_eq!(public(&state, "strict"), []);
        assert_eq!(admitted(&state, "source", DEV), NONE);
    }

    // An operator's deny for everyone closes HTTP/3 alone.
    let deny = db::firewall::NewRule {
        node: "strict",
        action: "deny",
        port: "8444",
        protocol: "udp",
        source: "any",
        label: None,
    };
    db::firewall::insert(&deny, chrono::Utc::now())
        .await
        .unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let op = run(&state, |state| async move {
        open_moving_routes(&state, "dev", "strict", &[]).await?;
        Ok(json!({}))
    })
    .await;
    failed(&op, NOT_OPEN, "denies 8444/udp");
    assert_eq!(held_paths::list().await.unwrap(), []);
}

/// The former proxy keeps a way that another record gave it, also when that record goes meanwhile. The new one opens no such way. While
/// nobody knows how the new one dials, it gets no site.
#[laravel::test(app = app)]
async fn a_former_proxy_keeps_every_recorded_way_and_a_stale_router_takes_over_none(
    app: Application,
) {
    let state = fleet(&app).await;
    let now = chrono::Utc::now();
    db::set_role("strict", "app-prod", "active", now)
        .await
        .unwrap();
    refresh(&state).await;
    let op = run(&state, |state| async move {
        let route = draft("dev", "public", "https://10.44.0.10").await;
        open_moving_routes(&state, "dev", "other", &[route]).await?;
        db::delete_role("strict", "app-prod")
            .await
            .map_err(db_err)?;
        refresh(&state).await;
        assert_eq!(admitted(&state, "strict", DEV), [443]);
        assert_eq!(admitted(&state, "strict", OTHER), NONE);
        Ok(json!({}))
    })
    .await;
    succeeded(&op, "the record goes meanwhile");
    assert_eq!(held_paths::list().await.unwrap(), []);
    refresh(&state).await;
    assert_eq!(admitted(&state, "strict", DEV), NONE);

    private_names().await;
    let cluster = cluster_of("production", &["other", "strict"]).await;
    active_route("shop.prod", "strict", "private").await;
    db::clusters::record_departure(cluster, "other", now)
        .await
        .unwrap();
    let op = run(&state, |state| async move {
        let route = draft("dev", "public", "https://shop.prod").await;
        open_moving_routes(&state, "dev", "other", &[route]).await?;
        Ok(json!({}))
    })
    .await;
    failed(&op, NOT_OPEN, "may hold an earlier Cluster configuration");
    assert_eq!(held_paths::list().await.unwrap(), []);
}

/// What stays on its node, leaves the fleet, or ends on a legacy node asks for nothing, within an Operation or without.
#[laravel::test(app = app)]
async fn a_private_local_or_legacy_proxy_asks_for_nothing(app: Application) {
    let state = fleet(&app).await;
    private_names().await;
    process("legacy", "panel", &["10.44.0.11:3000:80"]).await;
    refresh(&state).await;
    let sent = orders(&state);
    for (node, upstream) in [
        ("strict", "http://127.0.0.1:3000"),
        ("strict", "http://[::1]:3000"),
        ("strict", "http://10.44.0.10:3000"),
        ("strict", "http://strict.fleet.test:3000"),
        ("dev", "http://198.51.100.7:3000"),
        ("dev", "http://unknown.fleet.test:3000"),
        ("dev", "https://unknown.prod"),
        ("dev", "http://legacy.fleet.test:3000"),
        ("dev", "http://10.44.0.11:9000"),
    ] {
        let route = draft(node, "private", upstream).await;
        open_route(&state, &route).await.expect(upstream);
        succeeded(&publishes(&state, node, upstream).await, upstream);
    }
    open_moving_routes(&state, "dev", "legacy", &[])
        .await
        .unwrap();
    open_served_routes(&state, "strict").await.unwrap();
    assert_eq!((paths().await, orders(&state)), (vec![], sent));
}

async fn statement(statement: &'static str) {
    db::sql(statement).unwrap().statement().await.unwrap();
}

/// The private DNS answers `name` with the address, everyone or only the node `requester`.
async fn imported(name: &str, address: &str, requester: &str) {
    db::sql("INSERT INTO private_dns_records (kind, name, address, requester) VALUES ('record', ?1, ?2, ?3)")
        .unwrap()
        .bind(name)
        .bind(address)
        .bind(requester)
        .statement()
        .await
        .unwrap();
}

async fn answers(cluster: i64, name: &str, router: [u8; 4]) {
    let answer = crate::vpn_zone::ClusterAnswer {
        cluster_id: cluster,
        tld: None,
        names: vec![name.into()],
        router_address: router.into(),
    };
    db::vpn::set_cluster_answer(&answer, chrono::Utc::now())
        .await
        .unwrap();
}

/// While its Cluster changes a Router may have no proxy for a name. Then it dials what the private DNS says, wherever that is.
#[laravel::test(app = app)]
async fn a_changing_router_is_asked_for_the_private_dns_way_too(app: Application) {
    let state = fleet(&app).await;
    private_names().await;
    let now = chrono::Utc::now();
    db::set_role("strict", "app-prod", "active", now)
        .await
        .unwrap();
    let near = cluster_of("near", &["dev", "legacy"]).await;
    let far = cluster_of("far", &["strict"]).await;
    routes_through(near, "dev", "activating", None, State::Active).await;
    routes_through(far, "strict", "active", None, State::Active).await;
    active_route("near.prod", "legacy", "private").await;
    active_route("far.prod", "strict", "private").await;
    answers(near, "near.prod", DEV).await;
    answers(far, "far.prod", [10, 44, 0, 10]).await;
    rule("strict", "deny", "443", "10.44.0.12").await;
    let op = publishes(&state, "dev", "https://far.prod").await;
    failed(&op, NOT_OPEN, "denies 443/tcp");
    succeeded(
        &publishes(&state, "dev", "https://near.prod").await,
        "legacy",
    );
    // The name of a legacy member that is still answered with a strict node leads there without the member's proxy.
    answers(near, "near.prod", [10, 44, 0, 10]).await;
    let op = publishes(&state, "dev", "https://near.prod").await;
    failed(&op, NOT_OPEN, "denies 443/tcp");
    statement("DELETE FROM firewall_rules").await;
    for admitted in ["https://far.prod", "https://near.prod"] {
        succeeded(&publishes(&state, "dev", admitted).await, admitted);
    }
    assert_eq!(paths().await, []);
}

/// A node can be on record with a private address as its host and none on the LAN. No record says in which zone it has that.
#[laravel::test(app = app)]
async fn a_private_host_address_is_the_node_that_has_it(app: Application) {
    let state = fleet(&app).await;
    statement("UPDATE nodes SET host = '192.168.6.40' WHERE name = 'strict'").await;
    process("strict", "panel", &["192.168.6.40:3000:80"]).await;
    lan("dev", 30).await;
    lan("other", 31).await;
    refresh(&state).await;
    let sent = orders(&state);
    let refused = async || {
        for upstream in ["http://192.168.6.40:9000", "http://192.168.6.40:3000"] {
            let op = publishes(&state, "dev", upstream).await;
            failed(&op, NOT_OPEN, "192.168.6.40");
        }
        assert_eq!(paths().await, []);
        assert_eq!(admitted(&state, "strict", DEV), NONE);
    };
    refused().await;
    // Later the Hub also tells the nodes of their new LAN.
    assert_eq!(orders(&state), sent);
    cluster_of("one", &["dev", "strict"]).await;
    refused().await;
    // The same address in another Cluster is another node's: it neither stands in for this one nor is refused for it.
    lan("legacy", 40).await;
    cluster_of("two", &["other", "legacy"]).await;
    refused().await;
    let elsewhere = publishes(&state, "other", "http://192.168.6.40:9000").await;
    succeeded(&elsewhere, "the other Cluster");
    succeeded(
        &publishes(&state, "strict", "http://192.168.6.40:9000").await,
        "itself",
    );
}

/// Nobody knows from which address a proxy comes to a public one, so no deny may be in front of what admits it.
#[laravel::test(app = app)]
async fn a_public_address_has_to_admit_every_possible_source(app: Application) {
    let state = fleet(&app).await;
    let at = async |host: &str| {
        db::sql("UPDATE nodes SET host = ?1 WHERE name = 'strict'")
            .unwrap()
            .bind(host)
            .statement()
            .await
            .unwrap();
    };
    at("203.0.113.9").await;
    let v4 = "http://203.0.113.9:9000";
    let op = publishes(&state, "dev", v4).await;
    failed(&op, NOT_OPEN, "9000/tcp");
    rule("strict", "allow", "9000", "any").await;
    succeeded(&publishes(&state, "dev", v4).await, "open to all");
    rule("strict", "deny", "9000", "198.51.100.7").await;
    let op = publishes(&state, "dev", v4).await;
    failed(&op, NOT_OPEN, "denies 9000/tcp");

    // An allow for all of IPv4 says nothing about IPv6, nor about a name that can have an address of either.
    statement("DELETE FROM firewall_rules").await;
    rule("strict", "allow", "9000", "0.0.0.0/0").await;
    succeeded(&publishes(&state, "dev", v4).await, "all of IPv4");
    at("2001:db8::9").await;
    let v6 = "http://[2001:db8::9]:9000";
    failed(&publishes(&state, "dev", v6).await, NOT_OPEN, "9000/tcp");
    at("strict.example.test").await;
    let name = "http://strict.example.test:9000";
    failed(&publishes(&state, "dev", name).await, NOT_OPEN, "9000/tcp");
    rule("strict", "allow", "9000", "::/0").await;
    succeeded(&publishes(&state, "dev", name).await, "both families");
    // A deny for IPv6 is none for IPv4.
    rule("strict", "deny", "9000", "2001:db8:1::/48").await;
    failed(&publishes(&state, "dev", name).await, NOT_OPEN, "denies");
    at("203.0.113.9").await;
    succeeded(&publishes(&state, "dev", v4).await, "IPv4 alone");

    // The ports of a public listener count as they are. A deny for some stays the operator's choice where it is opened.
    let now = chrono::Utc::now();
    db::set_role("strict", "ingress", "active", now)
        .await
        .unwrap();
    let web = "https://203.0.113.9";
    succeeded(&publishes(&state, "dev", web).await, "a public listener");
    rule("strict", "deny", "443", "198.51.100.7").await;
    failed(&publishes(&state, "dev", web).await, NOT_OPEN, "denies");
    let served = run(&state, |state| async move {
        let route = draft("strict", "public", "http://127.0.0.1:9000").await;
        open_route(&state, &route).await?;
        Ok(json!({}))
    })
    .await;
    succeeded(&served, "its own public Route");
}

/// A resolver on the LAN sees the proxy's LAN address, for which the private DNS has no answer of its own. Whichever answer it
/// gives has to be admitted, and neither is opened.
#[laravel::test(app = app)]
async fn a_lan_resolver_can_give_another_answer(app: Application) {
    let state = fleet(&app).await;
    private_names().await;
    node("names", 14, &["dns"]).await;
    lan("names", 53).await;
    lan("dev", 30).await;
    imported("default.internal.test", "10.44.0.10", "").await;
    imported("default.internal.test", "10.44.0.11", "dev").await;
    imported("own.internal.test", "10.44.0.11", "").await;
    imported("own.internal.test", "10.44.0.10", "dev").await;
    imported("same.internal.test", "10.44.0.10", "").await;
    for (node, publishes) in [
        ("strict", "10.44.0.10:3000:80"),
        ("legacy", "10.44.0.11:3000:80"),
    ] {
        process(node, "panel", &[publishes]).await;
    }
    let default = "http://default.internal.test:3000";
    let own = "http://own.internal.test:3000";
    let same = "http://same.internal.test:3000";
    let opens = async |upstream: &'static str| {
        let op = run(&state, move |state| async move {
            open_route(&state, &draft("dev", "private", upstream).await).await?;
            let held = paths().await.len();
            Ok(json!({"held": held, "strict": admitted(&state, "strict", DEV)}))
        })
        .await;
        refresh(&state).await;
        op
    };
    let resolver = async |server: Option<[u8; 4]>| {
        db::node_settings::set_dns_server_override("dev", server.map(Into::into))
            .await
            .unwrap();
    };
    // Over WireGuard the answer for this node counts, by default and when its resolver is named.
    for server in [None, Some([10, 44, 0, 14])] {
        resolver(server).await;
        let op = opens(default).await;
        assert_eq!(op.result, Some(json!({"held": 1, "strict": []})), "{op:?}");
        for upstream in [own, same] {
            let op = opens(upstream).await;
            assert_eq!(op.result, Some(json!({"held": 1, "strict": [3000]})));
        }
    }
    resolver(Some([192, 168, 6, 53])).await;
    let sent = orders(&state);
    for upstream in [default, own] {
        let op = opens(upstream).await;
        failed(&op, NOT_OPEN, "nothing opens 3000/tcp");
    }
    assert_eq!((paths().await, orders(&state)), (vec![], sent));
    let op = opens(same).await;
    assert_eq!(op.result, Some(json!({"held": 1, "strict": [3000]})));
    // Nor does the record of such a Route open the port to it.
    route("split.example.test", "dev", "private", Some(own)).await;
    refresh(&state).await;
    assert_eq!(admitted(&state, "strict", DEV), NONE);
    rule("strict", "allow", "3000", "10.44.0.12").await;
    for upstream in [default, own] {
        succeeded(&opens(upstream).await, upstream);
    }
}

/// Each node answers for its own ports alone, also when the serving node and the backend both have yet to confirm theirs.
#[laravel::test(app = app)]
async fn a_public_backend_is_asked_for_its_own_port_alone(app: Application) {
    let state = fleet(&app).await;
    connected(&state, "edge", 14, Access::Strict).await;
    db::sql("UPDATE nodes SET host = '203.0.113.9' WHERE name = 'strict'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    refresh(&state).await;
    let web = [
        (80, Protocol::Tcp),
        (443, Protocol::Tcp),
        (443, Protocol::Udp),
    ];
    // Neither node reported since this Hub started, so both are asked. The role opens the same ports on the way in.
    let serves = async |moves: bool| {
        let op = run(&state, move |state| async move {
            let route = draft("edge", "public", "http://203.0.113.9:9000").await;
            if moves {
                open_moving_routes(&state, "dev", "edge", &[route]).await?;
            } else {
                open_route(&state, &route).await?;
            }
            assert_eq!(public(&state, "edge"), web);
            assert_eq!(public(&state, "strict"), []);
            let held = held_paths::list().await.unwrap();
            assert!(held.iter().all(|held| held.opening.node == "edge"));
            Ok(json!({}))
        })
        .await;
        assert_eq!(held_paths::list().await.unwrap(), []);
        refresh(&state).await;
        assert_eq!(public(&state, "edge"), []);
        op
    };
    rule("strict", "allow", "9000", "any").await;
    for moves in [false, true] {
        succeeded(&serves(moves).await, "the backend admits everyone");
    }
    rule("strict", "deny", "9000", "198.51.100.7").await;
    for moves in [false, true] {
        failed(&serves(moves).await, NOT_OPEN, "denies 9000/tcp");
    }
    // What the serving node allows on that port is no word of the backend.
    statement("DELETE FROM firewall_rules").await;
    rule("edge", "allow", "9000", "any").await;
    for moves in [false, true] {
        failed(&serves(moves).await, NOT_OPEN, "node strict has strict");
    }
}

/// A site is checked as a change would leave its dial, and nothing of the change stays. One that the private DNS would not
/// answer keeps its proxy, whatever the access of the member.
#[laravel::test(app = app)]
async fn a_planned_change_is_checked_and_never_kept(app: Application) {
    let state = fleet(&app).await;
    private_names().await;
    let now = chrono::Utc::now();
    let cluster = cluster_of("production", &["dev", "strict"]).await;
    routes_through(cluster, "dev", "active", None, State::Active).await;
    active_route("shop.prod", "strict", "private").await;
    db::set_role("strict", "app-prod", "active", now)
        .await
        .unwrap();
    for (name, last) in [("strict", 40), ("dev", 30)] {
        lan(name, last).await;
    }
    answers(cluster, "shop.prod", DEV).await;
    route(
        "front.example.test",
        "dev",
        "public",
        Some("https://shop.prod"),
    )
    .await;
    db::sql("UPDATE routes SET status = 'active'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    refresh(&state).await;
    let detach = async || {
        run(&state, move |state| async move {
            open_planned_routes(&state, "dev", None, async || {
                db::clusters::remove_member(cluster, "strict", chrono::Utc::now()).await?;
                db::vpn::delete_cluster_answer(cluster).await?;
                Ok(())
            })
            .await?;
            Ok(json!({}))
        })
        .await
    };
    succeeded(&detach().await, "its own address is open");
    let members = async || db::clusters::get(cluster).await.unwrap().unwrap().nodes;
    assert_eq!(members().await, ["dev", "strict"]);
    assert_eq!(db::vpn::cluster_answers().await.unwrap().len(), 1);
    // The way that the site uses now is unaffected.
    rule("strict", "deny", "443", "192.168.6.30").await;
    succeeded(&detach().await, "the LAN is not used afterwards");
    let denied = rule("strict", "deny", "443", "10.44.0.12").await;
    failed(&detach().await, NOT_OPEN, "denies 443/tcp to 10.44.0.12");
    db::firewall::delete(denied).await.unwrap();
    refresh(&state).await;

    statement("UPDATE nodes SET wireguard_ip = NULL WHERE name = 'strict'").await;
    db::firewall::set_access("strict", Access::Legacy)
        .await
        .unwrap();
    let op = detach().await;
    assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{op:?}");
    let error = op.error.unwrap();
    assert!(error.contains("the private DNS does not lead"), "{error}");
    assert_eq!(members().await, ["dev", "strict"]);

    // The Cluster's suffix answers the name of a member without an address with the Router itself. That is no way to the member,
    // for the Router's site or for anyone else.
    let suffix = crate::vpn_zone::ClusterAnswer {
        cluster_id: cluster,
        tld: Some("prod".into()),
        names: Vec::new(),
        router_address: DEV.into(),
    };
    let leaves = async || {
        let change = async || {
            db::clusters::remove_member(cluster, "strict", now).await?;
            db::vpn::set_cluster_answer(&suffix, now).await
        };
        open_planned_routes(&state, "dev", Some("strict"), change).await
    };
    for site in ["active", "failed"] {
        db::sql("UPDATE routes SET status = ?1 WHERE domain = 'front.example.test'")
            .unwrap()
            .bind(site)
            .statement()
            .await
            .unwrap();
        let refused = leaves().await.unwrap_err();
        assert_eq!(refused.code(), NOT_OPEN, "{refused}");
    }
    db::clusters::remove_member(cluster, "strict", now)
        .await
        .unwrap();
    db::vpn::set_cluster_answer(&suffix, now).await.unwrap();
    let kept = open_kept_routes(&state, "dev").await.unwrap_err();
    assert_eq!(kept.code(), NOT_OPEN, "{kept}");
    statement("UPDATE nodes SET wireguard_ip = '10.44.0.10' WHERE name = 'strict'").await;
    open_kept_routes(&state, "dev").await.unwrap();
}

/// Each consumer of a server that moves gets in on the network of its attachment, and only there. One that no record could let in at
/// the destination stops the move to a strict node. A legacy node admits it as it always did, and nothing waits for it.
#[laravel::test(app = app)]
async fn a_moved_server_admits_each_consumer_on_its_own_network(app: Application) {
    let state = fleet(&app).await;
    for (name, last) in [("strict", 10), ("legacy", 11), ("dev", 12)] {
        lan(name, last).await;
    }
    let shop = database("legacy", 5432, "10.44.0.11", Some("192.168.6.11")).await;
    let server = ddb::get_server("pg-legacy-5432").await.unwrap().unwrap().id;
    let now = chrono::Utc::now();
    let on_dev = instance_on("dev", "shop", "laravel-app", "active").await;
    let on_other = instance_on("other", "blog", "laravel-app", "active").await;
    ddb::set_target_network(on_dev, "DB", shop, ddb::Network::Lan, now)
        .await
        .unwrap();
    ddb::set_target(on_other, "DB", shop, now).await.unwrap();
    refresh(&state).await;
    let moves = async |to: &'static str, address: &'static str| {
        run(&state, move |state| async move {
            open_moving_server(&state, server, to, address).await?;
            let lan = admitted(&state, "strict", [192, 168, 6, 12]);
            let wireguard = [DEV, OTHER].map(|ip| admitted(&state, "strict", ip));
            Ok(json!([lan, wireguard]))
        })
        .await
    };
    let op = moves("strict", "10.44.0.10").await;
    succeeded(&op, "both get in");
    assert_eq!(op.result, Some(json!([[5432], [[], [5432]]])));
    assert_eq!(paths().await, []);
    refresh(&state).await;

    // At an address the destination does not have, and over a LAN that the consumer is not on.
    failed(&moves("strict", "10.44.0.99").await, NOT_OPEN, "10.44.0.99");
    ddb::set_target_network(on_other, "DB", shop, ddb::Network::Lan, now)
        .await
        .unwrap();
    failed(&moves("strict", "10.44.0.10").await, NOT_OPEN, "node other");
    assert_eq!(paths().await, []);

    db::firewall::set_access("strict", Access::Legacy)
        .await
        .unwrap();
    let sent = orders(&state);
    succeeded(&moves("strict", "10.44.0.10").await, "legacy");
    assert_eq!(orders(&state), sent);
}
