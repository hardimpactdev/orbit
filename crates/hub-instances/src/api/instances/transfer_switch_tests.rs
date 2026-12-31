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
    let back = snapshot::switch::start(s, "data", Access::Legacy).await;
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
/// transfer. One that comes during the import begins once that is answered, and the Route is published after it, with the web ports open.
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

    // During the import: the Route waits for the switch, after the cutover.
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
    assert!(last(&agent, "p1", action::INSTANCE_TRANSFER_IMPORT) < at);
    assert!(
        at < last(&agent, "p1", action::ROUTE_CADDY_CONVERGE),
        "{ran:?}"
    );
    refresh(&s).await;
    assert!(is_open("p1") && !is_open("p2"));
}

/// The Route's node is refused by an operator's deny after the cutover: the Instance stays where it is, and nothing is deleted there.
#[laravel::test(app = production_transfer_app)]
async fn a_refusal_after_the_cutover_deletes_nothing(app: Application) {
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
    agent.hold_kind(action::INSTANCE_TRANSFER_IMPORT);
    let hub = s.clone();
    let moved = laravel::task::spawn(async move {
        let uri = format!("/api/v1/instances/{id}/transfer");
        let (_, res) = post(&hub, &uri, Some(json!({"node": "p2"}))).await;
        crate::api::tests::finished(&hub, res["data"]["id"].as_str().unwrap()).await
    });
    agent.wait_for_held_receipt().await;
    deny_on(&s, "p2", "443", "any").await;
    let switch = ask_for_strict(&s, "p2").await;
    agent.hold(false);
    s.bus.release_held();
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = moved.await.unwrap();
    assert_eq!(done["error_code"], "instance.transfer_incomplete", "{done}");
    assert_eq!(idb::get(id).await.unwrap().unwrap().node, "p2");
    let runs = agent.runs();
    let gone = [action::INSTANCE_DESTROY, action::INSTANCE_TRANSFER_RESTORE];
    assert!(
        !runs.iter().any(|run| gone.contains(&run.kind.as_str())),
        "{runs:?}"
    );
    let served = |run: &crate::bus::fake::Run| run.kind == action::ROUTE_CADDY_CONVERGE;
    assert!(
        !runs.iter().any(served),
        "the Route is on no other Caddy yet"
    );
}
