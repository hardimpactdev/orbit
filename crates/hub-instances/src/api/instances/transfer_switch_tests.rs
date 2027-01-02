//! A transfer and the switch of a node that it opens paths to, whichever is first.

use orbit_hub_core::firewall::fake::{
    ask_for_strict, make_switchable, queue_strict, until_waiting,
};
use orbit_hub_core::firewall::{exposures::refresh, fake, paths, snapshot};
use orbit_proto::firewall::exposure::Access;

use super::super::strict_path_tests::{admitted, deny_on};
use super::*;

/// Only an enrolled node confirms a snapshot.
async fn enrolled(s: &TestState, node: &str) {
    db::set_nats_key(node, &format!("synthetic-{node}"))
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key(node, &agent.seal_key(node))
        .await
        .unwrap();
}

/// [`with_strict_database`], where `data` has legacy access and can be switched.
async fn with_database(s: &TestState) {
    with_strict_database(s).await;
    enrolled(s, "data").await;
    make_switchable(s, "data").await;
    // It says itself which access it has.
    let back = fake::switch(s, "data", Access::Legacy).await;
    let back = back.unwrap().expect("it was strict").id;
    let done = crate::api::tests::finished(s, &back.to_string()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(s).await;
}

/// Where the last order of `kind` to `node` stands among all that ran.
fn last(agent: &Agent, node: &str, kind: &str) -> usize {
    let runs = agent.runs();
    let found = runs
        .iter()
        .rposition(|run| run.node == node && run.kind == kind);
    found.unwrap_or_else(|| panic!("no {kind} to {node}: {runs:?}"))
}

fn switched(agent: &Agent) -> usize {
    let runs = agent.runs();
    let found = runs
        .iter()
        .rposition(|run| run.params["switch"].is_string());
    found.expect("a switch")
}

fn reverts(agent: &Agent, node: &str) {
    agent.firewall(node, |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"));
    });
}

/// The database's node is about to get strict access. The source goes on serving until that is over. When it comes to nothing and an
/// operator denies the destination, nothing is made there that somebody would have to delete again.
#[laravel::test(app = transfer_agent_app)]
async fn a_transfer_waits_for_the_switch_before_anything_stops(app: Application) {
    let s = state(&app).await;
    with_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let rule = deny_on(&s, "data", "5432", "10.44.0.22").await;
    for refuses in [true, false] {
        if refuses {
            reverts(&agent, "data");
        } else {
            agent.firewall("data", |f| f.reverts = None);
            db::firewall::delete(rule).await.unwrap();
            snapshot::deliver(&s, "data").await.unwrap();
        }
        let to_others = || {
            let runs = agent.runs();
            runs.iter().filter(|run| run.node != "data").count()
        };
        let before = to_others();
        let switch = queue_strict(&s, "data").await;
        let hub = s.clone();
        let name = if refuses { "refused" } else { "moves" };
        let moved = laravel::task::spawn(async move { transferred(&hub, name).await });
        until_waiting(1).await;
        assert_eq!(to_others(), before, "{:?}", agent.runs());
        switch.ends(&s).await;
        let (op, runs) = moved.await.unwrap();
        if refuses {
            assert_eq!(op.error_code.as_deref(), Some(paths::NOT_OPEN), "{op:?}");
            assert!(!runs.iter().any(|run| run.node == "b"), "{runs:?}");
            assert!(
                kinds(&runs)
                    .iter()
                    .all(|(_, kind)| *kind != action::INSTANCE_TRANSFER_EXPORT)
            );
            assert_eq!(idb::get(1).await.unwrap().unwrap().node, "a");
        } else {
            assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
            refresh(&s).await;
            assert_eq!(admitted(&s), ["10.44.0.22"]);
        }
    }
}

/// Somebody asks for the switch while the import runs. The environment that has the app on the destination dial the database goes there
/// first, and nothing that the import made is deleted for a firewall.
#[laravel::test(app = transfer_agent_app)]
async fn a_switch_waits_for_the_environment_of_a_transfer_under_way(app: Application) {
    let s = state(&app).await;
    with_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    let hub = s.clone();
    let moved = laravel::task::spawn(async move { transferred(&hub, "under-way").await });
    agent.wait_for_held_receipt().await;
    let switch = ask_for_strict(&s, "data").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!switch.began());
    agent.hold(false);
    s.bus.release_held();
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let (op, runs) = moved.await.unwrap();
    assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
    assert!(last(&agent, "b", action::INSTANCE_CONNECTION_ENVIRONMENT) < switched(&agent));
    let destroyed = runs
        .iter()
        .filter(|run| run.kind == action::INSTANCE_DESTROY);
    assert!(destroyed.into_iter().all(|run| run.node == "a"), "{runs:?}");
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.22"]);
}

/// The destination itself gets strict access while the first public Route moves there. A switch that is there first holds back the whole
/// transfer. One that comes during the import waits until the Route is published, and then opens the web ports for it.
#[laravel::test(app = production_transfer_app)]
async fn a_public_route_moves_to_its_node_before_or_after_the_switch(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    for (node, host) in [("p1", "10.44.0.21"), ("p2", "10.44.0.22")] {
        prod_node(node, host, true, &agent).await;
        db::access::set_address(node, Some(host)).await.unwrap();
        enrolled(&s, node).await;
        agent.keep_firewall(node, fake::Node::default());
        make_switchable(&s, node).await;
    }
    let id = production_on("p1", "shop").await;
    refresh(&s).await;
    let transfer = |to: &'static str| {
        let s = s.clone();
        laravel::task::spawn(async move {
            let uri = format!("/api/v1/instances/{id}/transfer");
            let (status, res) = post(&s, &uri, Some(json!({"node": to}))).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await
        })
    };
    let is_open = |node: &str| {
        let held = agent.firewall(node, |f| f.held.clone()).unwrap();
        held.access == Some(Access::Strict)
            && held.exposures.iter().any(|e| e.name.ends_with("-wan"))
    };

    // First: nothing stops before the switch is over.
    let switch = queue_strict(&s, "p2").await;
    let moved = transfer("p2");
    until_waiting(1).await;
    let runs = agent.runs();
    let about = |run: &&crate::bus::fake::Run| !run.kind.starts_with("firewall.");
    assert_eq!(runs.iter().filter(about).count(), 0, "{runs:?}");
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = moved.await.unwrap();
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(switched(&agent) < last(&agent, "p2", action::ROUTE_CADDY_CONVERGE));
    refresh(&s).await;
    assert!(is_open("p2"));

    // During the import: the switch waits for the Route.
    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    let moved = transfer("p1");
    agent.wait_for_held_receipt().await;
    let switch = ask_for_strict(&s, "p1").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!switch.began());
    agent.hold(false);
    s.bus.release_held();
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = moved.await.unwrap();
    assert_eq!(done["status"], "succeeded", "{done}");
    let ran = agent.runs();
    let at = switched(&agent);
    assert_eq!(ran[at].node, "p1");
    assert!(
        last(&agent, "p1", action::ROUTE_CADDY_CONVERGE) < at,
        "{ran:?}"
    );
    refresh(&s).await;
    assert!(is_open("p1") && !is_open("p2"));
}

/// Every node of `names` can be switched, at `10.44.0.<last>`.
async fn switchable(s: &TestState, names: &[(&str, u8)]) {
    let agent = s.bus.agent().unwrap();
    for (node, last) in names {
        let address = format!("10.44.0.{last}");
        db::access::set_address(node, Some(&address)).await.unwrap();
        enrolled(s, node).await;
        agent.keep_firewall(node, fake::Node::default());
        make_switchable(s, node).await;
    }
    refresh(s).await;
}

fn transfer_to(s: &TestState, id: i64, to: &'static str) -> tokio::task::JoinHandle<Value> {
    let s = s.clone();
    laravel::task::spawn(async move {
        let uri = format!("/api/v1/instances/{id}/transfer");
        let (status, res) = post(&s, &uri, Some(json!({"node": to}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(&s, res["data"]["id"].as_str().unwrap()).await
    })
}

/// The orders of `kind` to `node`.
fn sent(agent: &Agent, node: &str, kind: &str) -> Vec<Value> {
    let runs = agent.runs().into_iter();
    let sent = runs.filter(|run| run.node == node && run.kind == kind);
    sent.map(|run| run.params).collect()
}

async fn route_node(id: i64) -> String {
    let mut routes = db::routes::for_instance(id).await.unwrap();
    routes.remove(0).node
}

/// The destination's first public Route. Somebody asks for the switch while the import runs, and another sender has its turn on the
/// firewall. The operator denies the web ports there, which strict access would honor. The transfer was first: it keeps its admission
/// through the move of the Route and its publication, so it ends as if nobody had asked, and the worker of a split one works again.
async fn publishes_before_a_switch_during_its_import(app: Application, split: bool) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let id = if split {
        split_production(&agent).await.0
    } else {
        for (node, host) in [("p1", "10.44.0.21"), ("p2", "10.44.0.22")] {
            prod_node(node, host, true, &agent).await;
        }
        production_on("p1", "shop").await
    };
    switchable(&s, &[("p1", 21), ("p2", 22)]).await;
    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    let moved = transfer_to(&s, id, "p2");
    agent.wait_for_held_receipt().await;
    deny_on(&s, "p2", "443", "any").await;
    let switch = queue_strict(&s, "p2").await;
    agent.hold(false);
    s.bus.release_held();

    let done = moved.await.unwrap();
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(!switch.began(), "it waits for the publication");
    assert_eq!(route_node(id).await, "p2");
    let published = sent(&agent, "p2", action::ROUTE_CADDY_CONVERGE);
    assert_eq!(published[0]["sites"].as_array().unwrap().len(), 1);
    assert!(sent(&agent, "p2", action::INSTANCE_DESTROY).is_empty());
    let worker = sent(&agent, "w1", action::INSTANCE_SPLIT_WORKER_CUTOVER);
    let restored = worker.iter().filter(|p| p["phase"] == "restore_quiesced");
    assert_eq!(restored.count(), usize::from(split));
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
}

#[laravel::test(app = production_transfer_app)]
async fn a_public_route_is_published_before_a_switch_during_its_import(app: Application) {
    publishes_before_a_switch_during_its_import(app, false).await;
}

#[laravel::test(app = split_transfer_app)]
async fn a_split_transfer_publishes_before_a_switch_during_its_import(app: Application) {
    publishes_before_a_switch_during_its_import(app, true).await;
}

/// The switch was first, and the operator denies the web ports. No Route moves, no worker stops, and a later converge of the
/// destination has no site of the Instance.
#[laravel::test(app = split_transfer_app)]
async fn a_public_route_that_the_switch_refuses_moves_nowhere(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, _) = split_production(&agent).await;
    switchable(&s, &[("p1", 21), ("p2", 22)]).await;
    deny_on(&s, "p2", "443", "any").await;
    let switch = queue_strict(&s, "p2").await;
    let moved = transfer_to(&s, id, "p2");
    until_waiting(1).await;
    assert_eq!(route_node(id).await, "p1");
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = moved.await.unwrap();
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(route_node(id).await, "p1");
    let other = |kind: &str| {
        let nodes = ["p1", "p2", "w1"].into_iter();
        nodes
            .map(|node| sent(&agent, node, kind).len())
            .sum::<usize>()
    };
    for kind in [
        action::INSTANCE_SPLIT_WORKER_CUTOVER,
        action::INSTANCE_TRANSFER_EXPORT,
        action::INSTANCE_TRANSFER_IMPORT,
        action::INSTANCE_DESTROY,
    ] {
        assert_eq!(other(kind), 0, "{kind}");
    }
    let body = json!({"node": "p2"});
    let (_, res) = post(&s, "/api/v1/routes/converge", Some(body)).await;
    finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert!(sites_sent(&agent, "p2").is_empty());
}

/// A development transfer of Instance 1 to `b` that a restarted Hub finds with its import and its environment done.
async fn imported_transfer(name: &str, steps: &[(&str, Value)]) -> db::Operation {
    use crate::operations::transfer::{Plan, TRANSFER};

    let plan = Plan {
        instance_id: 1,
        source: "a".into(),
        destination: "b".into(),
        transfer: name.into(),
        container: "instance-1".into(),
        address: "10.253.0.20".into(),
        conn_from: None,
        conn_to: None,
        production: None,
    };
    let op = operations::record("a", TRANSFER, plan.input())
        .await
        .unwrap();
    let export = json!({"transfer": name, "sha256": "a".repeat(64), "bytes": 1024});
    let import = json!({"container": "instance-1", "address": "10.253.1.20"});
    let done = [
        (
            "forward.paths_open",
            json!({"paths": [], "strict": [], "awaited": []}),
        ),
        ("forward.export", export),
        ("forward.copy", json!({})),
        ("forward.import_started", json!({})),
        ("forward.import", import),
        ("forward.environment", json!({})),
    ];
    for (step, row) in done.iter().chain(steps) {
        db::put_operation_step(op.id, step, row, Utc::now())
            .await
            .unwrap();
    }
    op
}

/// The Hub that starts again: no lock, admission or job of the one before is left.
fn started_again(s: &TestState) -> crate::AppState {
    crate::AppState {
        locks: Default::default(),
        operation_runs: Default::default(),
        ..crate::AppState::clone(s)
    }
}

/// The database's node settled on strict access and denies the destination, after the import and the environment were done there and
/// before the cutover. However that came to be, a transfer that goes on after a restart finishes: it deletes nothing and wakes no source.
#[laravel::test(app = transfer_agent_app)]
async fn a_resumed_transfer_never_falls_to_a_later_table(app: Application) {
    let s = state(&app).await;
    with_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let node = db::get_node("data").await.unwrap().unwrap().id;
    let steps = [
        ("firewall.admitted", json!([node.to_string()])),
        ("firewall.admitted.ended", Value::Null),
    ];
    deny_on(&s, "data", "5432", "10.44.0.22").await;
    let switch = queue_strict(&s, "data").await;
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let op = imported_transfer("later-table", &steps).await;
    let hub = started_again(&s);
    orbit_hub_core::operations::resume(&hub, resumable)
        .await
        .unwrap();
    let wait = std::time::Duration::from_secs(20);
    let done = operations::wait_settled(&hub, op.id, wait).await.unwrap();
    assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
    assert!(sent(&agent, "b", action::INSTANCE_DESTROY).is_empty());
    assert!(sent(&agent, "a", action::INSTANCE_TRANSFER_RESTORE).is_empty());
    assert_eq!(idb::get(1).await.unwrap().unwrap().node, "b");
}

/// Somebody asks for the switch of the database's node while the destination wakes, after a restart. The transfer has its admission
/// back, so the switch waits until the Instance has moved.
#[laravel::test(app = transfer_agent_app)]
async fn a_switch_during_the_wake_waits_for_a_resumed_transfer(app: Application) {
    let s = state(&app).await;
    with_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let node = db::get_node("data").await.unwrap().unwrap().id;
    let steps = [("firewall.admitted", json!([node.to_string()]))];
    let op = imported_transfer("during-wake", &steps).await;
    agent.hold_kind(action::INSTANCE_WAKE);
    let hub = started_again(&s);
    orbit_hub_core::operations::resume(&hub, resumable)
        .await
        .unwrap();
    agent.wait_for_held_receipt().await;
    deny_on(&s, "data", "5432", "10.44.0.22").await;
    let (before, asking) = (hub.locks.strict_switches(), hub.clone());
    let switch =
        laravel::task::spawn(async move { fake::switch(&asking, "data", Access::Strict).await });
    while hub.locks.strict_switches() == before {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!switch.is_finished(), "the transfer comes first");
    agent.hold(false);
    s.bus.release_held();
    let wait = std::time::Duration::from_secs(20);
    let done = operations::wait_settled(&hub, op.id, wait).await.unwrap();
    assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
    let switched_by = switch.await.unwrap().unwrap().unwrap();
    operations::wait_settled(&hub, switched_by.id, wait)
        .await
        .unwrap();
    assert!(sent(&agent, "b", action::INSTANCE_DESTROY).is_empty());
    assert!(last(&agent, "b", action::ROUTE_CADDY_CONVERGE) < switched(&agent));
}

/// A transfer to `b` is admitted to the database's node when somebody asks for the switch of that, and another sender has its turn on the
/// firewall. A Route that has nothing to do with it comes to `b` then, with an upstream on another port of the same node. It holds up
/// neither the transfer nor the switch, and is no part of any order before the switch is over. Then the strict table decides.
async fn an_unrelated_route_comes_after_the_switch(app: Application, allows: bool) {
    const SECOND: &str = "second.orbit";
    let s = state(&app).await;
    with_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let now = Utc::now();
    let own = db::routes::NewRoute {
        domain: "shop.example.test".into(),
        node: "a".into(),
        publication: "public".into(),
        upstream: None,
        instance_id: Some(1),
        web_root: None,
    };
    let own = db::routes::insert(&own, now).await.unwrap().unwrap();
    db::routes::set_status(own, "active", now).await.unwrap();
    if allows {
        let rule = db::firewall::NewRule {
            node: "data",
            action: "allow",
            port: "9000",
            protocol: "tcp",
            source: "10.44.0.22",
            label: None,
        };
        let id = db::firewall::insert(&rule, now).await.unwrap();
        let hold = "UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1";
        let query = db::sql(hold).unwrap().bind(id);
        query.statement().await.unwrap();
        snapshot::deliver(&s, "data").await.unwrap();
    }
    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    let hub = s.clone();
    let moved = laravel::task::spawn(async move { transferred(&hub, "beside-a-route").await });
    agent.wait_for_held_receipt().await;
    let switch = queue_strict(&s, "data").await;
    let hub = s.clone();
    let second = laravel::task::spawn(async move {
        let body = json!({"domain": SECOND, "node": "b", "upstream": "http://10.44.0.10:9000"});
        let (status, res) = post(&hub, "/api/v1/routes", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(&hub, res["data"]["id"].as_str().unwrap()).await
    });
    until_waiting(1).await;
    agent.hold(false);
    s.bus.release_held();

    let (op, _) = moved.await.unwrap();
    assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
    assert!(!switch.began(), "the switch waits for its turn still");
    let sites = sites_sent(&agent, "b");
    assert!(sites.contains(&"shop.example.test".to_owned()), "{sites:?}");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!sites_sent(&agent, "b").contains(&SECOND.to_owned()));
    assert!(!second.is_finished());

    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = second.await.unwrap();
    let is_sent = sites_sent(&agent, "b").contains(&SECOND.to_owned());
    if allows {
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(is_sent);
        assert!(switched(&agent) < last(&agent, "b", action::ROUTE_CADDY_CONVERGE));
    } else {
        assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
        let why = done["error"].as_str().unwrap();
        assert!(why.contains("nothing opens 9000/tcp"), "{why}");
        assert!(!is_sent);
    }
}

#[laravel::test(app = transfer_agent_app)]
async fn an_unrelated_route_is_refused_after_the_switch_that_a_transfer_holds_up(app: Application) {
    an_unrelated_route_comes_after_the_switch(app, false).await;
}

#[laravel::test(app = transfer_agent_app)]
async fn an_unrelated_route_is_published_after_the_switch_that_a_transfer_holds_up(
    app: Application,
) {
    an_unrelated_route_comes_after_the_switch(app, true).await;
}

fn cutovers(agent: &Agent) -> Vec<Value> {
    sent(agent, "w1", action::INSTANCE_SPLIT_WORKER_CUTOVER)
}

/// The order that had the worker go on. Only the end of its former grants, which a node that can be strict keeps, came after it.
fn restored(agent: &Agent) -> Value {
    let mut orders = cutovers(agent);
    assert_eq!(orders.pop().unwrap()["phase"], "settle_grants");
    orders.retain(|order| order["phase"] != "settle_grants");
    let restored = orders.pop().unwrap();
    assert_eq!(restored["phase"], "restore_quiesced");
    restored
}

/// The retained worker of a split Instance is about to get strict access. Its timers and queues go on until that is over. An operator
/// denies the destination its service, so nothing stops at all, and without that the transfer goes through.
#[laravel::test(app = split_transfer_app)]
async fn a_split_transfer_waits_for_the_switch_of_its_worker(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, _) = split_production(&agent).await;
    switchable(&s, &[("p1", 21), ("p2", 22), ("w1", 23)]).await;
    let rule = deny_on(&s, "w1", "20002", &DEST_LAN.to_string()).await;
    let changes = || {
        let runs = agent.runs().into_iter();
        let changes = runs.filter(|run| {
            !run.kind.starts_with("firewall.") && run.kind != action::INSTANCE_RELEASE_READ
        });
        changes.count()
    };
    for (denies, comes_to_nothing) in [(true, true), (true, false), (false, false)] {
        if !denies {
            db::firewall::delete(rule).await.unwrap();
            snapshot::deliver(&s, "w1").await.unwrap();
        }
        agent.firewall("w1", |f| {
            f.reverts = comes_to_nothing.then_some(("firewall.unconfirmed", "no answer"));
        });
        let before = changes();
        let switch = queue_strict(&s, "w1").await;
        let moved = transfer_to(&s, id, "p2");
        until_waiting(1).await;
        assert_eq!(changes(), before, "{:?}", agent.runs());
        switch.ends(&s).await;
        let done = moved.await.unwrap();
        if !denies {
            assert_eq!(done["status"], "succeeded", "{done}");
            assert!(!cutovers(&agent).is_empty());
            continue;
        }
        assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
        assert_eq!(cutovers(&agent), Vec::<Value>::new());
        assert_eq!(route_node(id).await, "p1");
        for (node, kind) in [
            ("p1", action::INSTANCE_TRANSFER_EXPORT),
            ("p2", action::INCUS_PEER_TRUST_ENSURE),
            ("p2", action::INSTANCE_TRANSFER_IMPORT),
        ] {
            assert_eq!(sent(&agent, node, kind), Vec::<Value>::new(), "{kind}");
        }
        if !comes_to_nothing {
            let back = fake::switch(&s, "w1", Access::Legacy).await;
            let back = back.unwrap().expect("it was strict").id;
            finished(&s, &back.to_string()).await;
        }
    }
}

/// Somebody asks for strict access to the retained worker while that is quiesced. The switch comes after the order that has its work go on.
#[laravel::test(app = split_transfer_app)]
async fn the_switch_of_a_worker_waits_for_the_transfer_that_quiesced_it(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, _) = split_production(&agent).await;
    switchable(&s, &[("p1", 21), ("p2", 22), ("w1", 23)]).await;
    agent.hold_kind(action::INSTANCE_SPLIT_WORKER_CUTOVER);
    let moved = transfer_to(&s, id, "p2");
    agent.wait_for_held_receipt().await;
    let switch = ask_for_strict(&s, "w1").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!switch.began());
    agent.hold(false);
    s.bus.release_held();
    let done = moved.await.unwrap();
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    restored(&agent);
    assert!(last(&agent, "w1", action::INSTANCE_SPLIT_WORKER_CUTOVER) < switched(&agent));
}

/// The same for a transfer that fails: the worker has its work back, for the source, before the switch.
#[laravel::test(app = split_transfer_app)]
async fn the_switch_of_a_worker_waits_for_the_rollback_that_restores_it(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, _) = split_production(&agent).await;
    switchable(&s, &[("p1", 21), ("p2", 22), ("w1", 23)]).await;
    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    let op = split_transfer(&s, id, "fail-import-behind-a-switch").await;
    agent.wait_for_held_receipt().await;
    let switch = ask_for_strict(&s, "w1").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!switch.began());
    agent.hold(false);
    s.bus.release_held();
    let done = ended(&s, &op).await;
    assert_eq!(done.error_code.as_deref(), Some("deployment.not_ready"));
    assert_eq!(
        restored(&agent)["exposed_services"],
        json!([worker_ssr(SRC_LAN)])
    );
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    assert!(last(&agent, "w1", action::INSTANCE_SPLIT_WORKER_CUTOVER) < switched(&agent));
}

/// Starts the transfer `name` of split Instance `id` from `p1` to `p2`.
async fn split_transfer(s: &TestState, id: i64, name: &str) -> db::Operation {
    use crate::operations::transfer::{Plan, Production, TRANSFER, transfer};

    let plan = Plan {
        instance_id: id,
        source: "p1".into(),
        destination: "p2".into(),
        transfer: name.into(),
        container: "instance-1-111111111111".into(),
        address: "10.253.0.9".into(),
        conn_from: None,
        conn_to: None,
        production: Some(Production {
            commit: LIVE.into(),
            artifact: artifact(),
            worker_node: Some("w1".into()),
        }),
    };
    let op = operations::record("p1", TRANSFER, plan.input());
    let op = op.await.unwrap();
    operations::run(s, op.clone(), move |st| transfer(st, plan));
    op
}

async fn ended(s: &TestState, op: &db::Operation) -> db::Operation {
    let wait = std::time::Duration::from_secs(10);
    let done = operations::wait_settled(s, op.id, wait).await;
    done.expect("it waits for no switch")
}

/// The retained worker refuses the first order that has its work go on, and somebody asked for strict access to the destination during the
/// import. The transfer tries again at once: its worker does not stay stopped for a switch.
#[laravel::test(app = split_transfer_app)]
async fn a_refused_restore_of_the_worker_is_tried_again_before_the_switch(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let (id, _) = split_production(&agent).await;
    switchable(&s, &[("p1", 21), ("p2", 22)]).await;
    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    let op = split_transfer(&s, id, "fail-restore-behind-a-switch").await;
    agent.wait_for_held_receipt().await;
    let switch = queue_strict(&s, "p2").await;
    agent.hold(false);
    s.bus.release_held();
    let done = ended(&s, &op).await;
    assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
    let restores = cutovers(&agent).into_iter();
    let restores = restores.filter(|p| p["phase"] == "restore_quiesced");
    assert_eq!(restores.count(), 2);
    let published = sent(&agent, "p2", action::ROUTE_CADDY_CONVERGE);
    assert_eq!(published.len(), 1, "that is done already");
    assert!(!switch.began());
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
}

/// A development Instance moves with its Conn Server, whose ports the destination publishes last. The switch of the destination that
/// somebody asked for during the import comes after that.
#[laravel::test(app = transfer_agent_app)]
async fn a_switch_waits_until_the_conn_server_is_published(app: Application) {
    use crate::operations::transfer::{Plan, TRANSFER, transfer};

    let s = state(&app).await;
    with_database(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    enrolled(&s, "b").await;
    agent.keep_firewall("b", fake::Node::default());
    make_switchable(&s, "b").await;
    let (now, ports) = (Utc::now(), (3800, 3999));
    let held = db::conn::reserve(1, "a", "10.44.0.21", ports, now).await;
    held.unwrap().unwrap();
    assert!(db::conn::hold_port(1, "b", 3802, now).await.unwrap());
    let plan = Plan {
        instance_id: 1,
        source: "a".into(),
        destination: "b".into(),
        transfer: "with-conn".into(),
        container: "instance-1".into(),
        address: "10.253.0.20".into(),
        conn_from: Some(3800),
        conn_to: Some(3802),
        production: None,
    };
    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    agent.hold_kind(action::INSTANCE_TRANSFER_PUBLISH_CONN);
    let op = operations::record("a", TRANSFER, plan.input());
    let op = op.await.unwrap();
    operations::run(&s, op.clone(), move |st| transfer(st, plan));
    agent.wait_for_held_receipt().await;
    let switch = ask_for_strict(&s, "b").await;
    for (node, receipt) in agent.drain_pending() {
        assert!(s.bus.deliver_receipt(&node, receipt));
    }
    agent.wait_for_held_receipt().await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!switch.began(), "the proxy is not written yet");
    agent.hold(false);
    s.bus.release_held();
    let done = ended(&s, &op).await;
    assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    assert!(last(&agent, "b", action::INSTANCE_TRANSFER_PUBLISH_CONN) < switched(&agent));
}
