use std::time::Duration;

use laravel::Application;
use orbit_proto::action;
use orbit_proto::firewall::exposure::{Path, Protocol, Zone};
use serde_json::json;
use tokio::sync::Notify;

use super::super::exposures::Reason;
use super::super::exposures::refresh;
use super::super::exposures::tests::{
    app, connected, database, lan, node, private_names, process, reports,
};
use super::*;
use crate::db::{self, Operation, Status, databases as ddb};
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
    let key = crate::locks::Key::new(crate::locks::ResourceKind::FirewallSend, "strict");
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

/// A private Route of `node` to `upstream` that is no record yet.
async fn proxying(node: &str, upstream: &str) -> Route {
    let new = db::routes::NewRoute {
        domain: "draft.example.test".into(),
        node: node.into(),
        publication: "private".into(),
        upstream: Some(upstream.into()),
        instance_id: None,
        web_root: None,
    };
    let id = db::routes::insert(&new, chrono::Utc::now()).await;
    let id = id.unwrap().unwrap();
    let route = db::routes::get(id).await.unwrap().unwrap();
    db::routes::delete(id).await.unwrap();
    route
}

/// However an upstream names a strict node, its Route never goes on without a word from it.
#[laravel::test(app = app)]
async fn a_route_asks_the_strict_node_whatever_its_upstream_looks_like(app: Application) {
    let state = fleet(&app).await;
    private_names().await;
    process("strict", "panel", &["10.44.0.10:3000:80"]).await;
    let bare = db::insert_node("bare", "h", &[], chrono::Utc::now()).await;
    bare.unwrap();
    let publishes = async |node: &'static str, upstream: &'static str| {
        run(&state, move |state| async move {
            open_route(&state, &proxying(node, upstream).await).await?;
            Ok(json!({}))
        })
        .await
    };
    for upstream in [
        "http://10.44.0.10:3000",
        "http://[::ffff:10.44.0.10]:3000",
        "http://Strict.fleet.test:3000",
    ] {
        let op = publishes("dev", upstream).await;
        assert_eq!(op.status, Status::Succeeded, "{upstream}: {op:?}");
        assert_eq!(admitted(&state, "strict", DEV), [3000]);
        // It has no address that the node could admit, also where only the private DNS leads there.
        let op = publishes("bare", upstream).await;
        failed(&op, NOT_OPEN, "node bare has no address");
    }
    let unpublished = publishes("dev", "http://strict.fleet.test:9000").await;
    failed(&unpublished, NOT_OPEN, "nothing opens 9000/tcp");
    // Nothing there is a strict node's.
    for upstream in [
        "http://[::1]:3000",
        "http://[2001:db8::7]:3000",
        "http://legacy.fleet.test:9000",
        "http://unknown.fleet.test:9000",
        "http://198.51.100.7:9000",
    ] {
        let op = publishes("dev", upstream).await;
        assert_eq!(op.status, Status::Succeeded, "{upstream}: {op:?}");
    }
    assert_eq!(paths().await, []);
}

/// No record tells two nodes at one LAN address apart, so the Route that leads there opens neither and needs both.
#[laravel::test(app = app)]
async fn a_route_to_an_address_of_two_nodes_needs_a_rule_on_both(app: Application) {
    let state = fleet(&app).await;
    connected(&state, "twin", 14, Access::Strict).await;
    for (name, last) in [("strict", 40), ("twin", 40), ("dev", 30)] {
        lan(name, last).await;
    }
    let publishes = async || {
        run(&state, |state| async move {
            let upstream = "http://192.168.6.40:3000";
            open_route(&state, &proxying("dev", upstream).await).await?;
            Ok(json!({}))
        })
        .await
    };
    rule("strict", "allow", "3000", "192.168.6.30").await;
    let op = publishes().await;
    assert_eq!(op.error_code.as_deref(), Some(NOT_OPEN), "{op:?}");
    rule("twin", "allow", "3000", "192.168.6.30").await;
    let op = publishes().await;
    assert_eq!(op.status, Status::Succeeded, "{op:?}");
}
