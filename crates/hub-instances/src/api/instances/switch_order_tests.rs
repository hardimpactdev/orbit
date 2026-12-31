//! An attachment or a release and the switch of `data` to strict access, whichever is first.

use orbit_hub_core::firewall::fake::{
    Queued, ask_for_strict, make_switchable, queue_strict, until_waiting,
};
use orbit_proto::firewall::exposure::Access;

use super::*;

const OTHER: &str = "5555555555555555555555555555555555555555";
const LAST: &str = "6666666666666666666666666666666666666666";

/// [`fleet`], where the legacy `data` can be switched.
async fn switchable(s: &TestState) {
    fleet(s, false).await;
    make_switchable(s, "data").await;
    refresh(s).await;
}

async fn access() -> Access {
    let node = db::get_node("data").await.unwrap().unwrap();
    node.firewall.access
}

fn reverts(s: &TestState) {
    let agent = s.bus.agent().unwrap();
    agent.firewall("data", |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"));
    });
}

/// A Node Process on `data` that publishes port 8080.
async fn service() -> i64 {
    let spec = json!({"image": format!("service@sha256:{}", "a".repeat(64)), "ports": ["10.44.0.10:8080:80"]});
    let process = db::processes::NewProcess {
        node: "data".into(),
        instance_id: None,
        project_process_id: None,
        name: "service".into(),
        runtime: "docker".into(),
        spec: spec.as_object().unwrap().clone(),
        desired_state: "running".into(),
    };
    let process = db::processes::insert_process(&process, Utc::now()).await;
    let id = process.unwrap().id;
    let active = db::sql("UPDATE processes SET status = 'active' WHERE id = ?1").unwrap();
    active.bind(id).statement().await.unwrap();
    id
}

/// Runs `request` while the switch waits for its turn, checks that it changed nothing yet, and answers the switch and the request.
async fn behind<T: Send + 'static>(
    s: &TestState,
    request: impl Future<Output = T> + Send + 'static,
) -> (Queued, tokio::task::JoinHandle<T>) {
    let switch = queue_strict(s, "data").await;
    let before = to_consumers(s).len();
    let request = laravel::task::spawn(request);
    until_waiting(1).await;
    assert_eq!(to_consumers(s).len(), before, "{:?}", runs(s));
    assert_eq!(held_paths::list().await.unwrap(), []);
    (switch, request)
}

/// Before its first deploy an Instance has no container that an order could change: the record alone opens the way. It waits as well.
#[laravel::test(app = app)]
async fn a_service_attached_before_the_first_deploy_waits_for_the_switch(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let process = service().await;
    let id = production("shop", Some("worker")).await;
    let none = "UPDATE instances SET container = NULL, address = NULL WHERE id = ?1";
    let query = db::sql(none).unwrap().bind(id);
    query.statement().await.unwrap();
    let attach = || {
        let s = s.clone();
        let body = json!({"process_id": process, "host_env_key": "SERVICE_HOST", "port_env_key": "SERVICE_PORT"});
        let path = format!("/api/v1/instances/{id}/node-service-targets");
        async move { call(&s, Method::POST, &path, Some(body)).await }
    };

    // The node keeps legacy access, and its operator denies the worker. Nothing is on record of the attachment.
    let rule = deny(&s, "8080", "10.44.0.12").await;
    reverts(&s);
    let (switch, attached) = behind(&s, attach()).await;
    assert!(nsdb::list(id).await.unwrap().is_empty());
    assert_eq!(switch.ends(&s).await.status, db::Status::Failed);
    let (status, res) = attached.await.unwrap();
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
    let why = res["error"]["message"].as_str().unwrap();
    assert!(why.contains("denies 8080/tcp to 10.44.0.12"), "{res}");
    assert!(nsdb::list(id).await.unwrap().is_empty());

    allow(&s, rule).await;
    s.bus
        .agent()
        .unwrap()
        .firewall("data", |f| f.reverts = None);
    let (switch, attached) = behind(&s, attach()).await;
    assert!(nsdb::list(id).await.unwrap().is_empty());
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let (status, res) = attached.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["changed"], true);
    assert_eq!(access().await, Access::Strict);
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.12"]);
    assert_eq!(
        to_consumers(&s),
        Vec::<usize>::new(),
        "no node had to do it"
    );
}

/// An attachment of an Instance that runs sends its order once the switch is over.
#[laravel::test(app = app)]
async fn an_attachment_waits_for_the_switch(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    database("shop", "data", 5432, "10.44.0.10", None).await;
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    let hub = s.clone();
    let attached = async move {
        let path = format!("/api/v1/instances/{id}/database-connections/shop");
        let (status, res) = call(&hub, Method::PUT, &path, Some(json!({"prefix": "DB"}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(&hub, res["data"]["id"].as_str().unwrap()).await
    };
    let (switch, attached) = behind(&s, attached).await;
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = attached.await.unwrap();
    assert_eq!(done["status"], "succeeded", "{done}");
    let switched = positions(&s, action::FIREWALL_APPLY);
    let sent = positions(&s, action::INSTANCE_CONNECTION_ENVIRONMENT);
    assert!(switched.last() < sent.first(), "{:?}", runs(&s));
}

/// The development default, a first and a next production release on one node and on two: none sends an order before the switch is over. So
/// the worker that serves keeps its timers and queues.
#[laravel::test(app = app)]
async fn a_deploy_waits_for_the_switch_before_its_first_order(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let default = instance_on("web", "shop", "laravel-app", "active").await;
    let single = production("single", None).await;
    let split = production("split", Some("worker")).await;
    for id in [default, single, split] {
        attach_service(id, "10.44.0.10", 8080).await;
    }
    for (id, commit) in [
        (default, COMMIT),
        (single, COMMIT),
        (single, NEXT),
        // The test's nodes keep one release history for everybody.
        (split, OTHER),
        (split, LAST),
    ] {
        let hub = s.clone();
        let (switch, deployed) = behind(&s, async move { deploy(&hub, id, commit).await }).await;
        let switched = switch.ends(&s).await;
        assert_eq!(switched.status, db::Status::Succeeded, "{switched:?}");
        let done = deployed.await.unwrap();
        assert_eq!(done["status"], "succeeded", "{done}");
        let back = snapshot::switch::start(&s, "data", Access::Legacy).await;
        let back = back.unwrap().unwrap().id;
        finished(&s, &back.to_string()).await;
    }
    let quiesced = runs(&s).into_iter().filter(|run| {
        run.kind == action::INSTANCE_SPLIT_WORKER_CUTOVER
            && run.params["phase"] == "quiesce_previous"
    });
    assert_eq!(quiesced.count(), 2);

    // It fails, and an operator denies the worker of the split one: that is refused before anything stops.
    deny(&s, "8080", "10.44.0.12").await;
    reverts(&s);
    let before = to_consumers(&s).len();
    let hub = s.clone();
    let (switch, deployed) = behind(&s, async move { deploy(&hub, split, BROKEN).await }).await;
    assert_eq!(switch.ends(&s).await.status, db::Status::Failed);
    refused(&s, &deployed.await.unwrap(), before).await;
}

/// A split release is under way, and its worker is quiesced, when somebody asks for the switch. The release comes first: nothing waits
/// between the order that stops the worker and the one that starts it again.
#[laravel::test(app = app)]
async fn a_switch_waits_for_a_split_release_under_way(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let id = production("split", Some("worker")).await;
    attach_service(id, "10.44.0.10", 8080).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_SPLIT_WORKER_CUTOVER);
    let hub = s.clone();
    let deployed = laravel::task::spawn(async move { deploy(&hub, id, COMMIT).await });
    agent.wait_for_held_receipt().await;
    let switch = ask_for_strict(&s, "data").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!switch.began());
    agent.hold(false);
    s.bus.release_held();
    let done = deployed.await.unwrap();
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let switched = runs(&s)
        .iter()
        .rposition(|run| run.params["switch"].is_string());
    let released = positions(&s, action::INSTANCE_SPLIT_WEB_DEPLOY);
    assert!(released.last().copied() < switched, "{:?}", runs(&s));
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.12"]);
}

/// The Hub restarts while a split release waits for a switch that its node has yet to settle. The release goes on waiting, with the worker
/// at work, and then runs once.
#[laravel::test(app = app)]
async fn a_release_waits_on_after_a_hub_restart(app: Application) {
    fn resumable(state: &crate::AppState, op: &db::Operation) -> Option<operations::Resumed> {
        let (state, op) = (state.clone(), op.clone());
        let job: operations::Job = match op.kind.as_str() {
            operations::kinds::firewall::ACCESS => Box::pin(snapshot::switch::resume(state, op)),
            operations::kinds::instances::DEPLOY => {
                let id = op.input["instance_id"].as_i64().unwrap();
                let commit = op.input["commit"].as_str().map(str::to_owned);
                let job = operations::instances::deploy(state, id, commit, "manual".into());
                Box::pin(job)
            }
            _ => return None,
        };
        Some(job.into())
    }
    let s = state(&app).await;
    switchable(&s).await;
    let id = production("split", Some("worker")).await;
    attach_service(id, "10.44.0.10", 8080).await;
    // The switch is the next order that the node gets.
    refresh(&s).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::FIREWALL_APPLY);
    let _switch = ask_for_strict(&s, "data").await;
    agent.wait_for_held_receipt().await;
    // What the Hub that stops had on record of a release that waits.
    let input =
        json!({"instance_id": id, "commit": COMMIT, "origin": "manual", "worker_node": "worker"});
    let op = operations::record("web", operations::kinds::instances::DEPLOY, input).await;
    let op = op.unwrap();
    let node = db::get_node("data").await.unwrap().unwrap();
    db::firewall::await_switch(op.id, node.id).await.unwrap();
    agent.firewall("data", |f| f.busy = true);

    let hub = crate::AppState {
        locks: Default::default(),
        operation_runs: Default::default(),
        firewall_attempts: Default::default(),
        ..crate::AppState::clone(&s)
    };
    operations::resume(&hub, resumable).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(to_consumers(&s), Vec::<usize>::new(), "{:?}", runs(&s));
    let waits = db::get_operation(op.id).await.unwrap().unwrap();
    assert_eq!(waits.status, db::Status::Running, "{waits:?}");

    agent.firewall("data", |f| f.busy = false);
    agent.hold(false);
    let report = fake::report(&hub, "data");
    crate::presence::test_report(&hub, report, Utc::now())
        .await
        .unwrap();
    let wait = std::time::Duration::from_secs(20);
    let done = operations::wait_settled(&hub, op.id, wait).await.unwrap();
    assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
    assert_eq!(access().await, Access::Strict);
    assert_eq!(positions(&s, action::INSTANCE_SPLIT_WEB_DEPLOY).len(), 1);
}

/// A development Instance attaches nothing. Its create publishes the ports of its Conn Server on the node, so it waits for the switch of
/// that node all the same.
#[laravel::test(app = app)]
async fn a_create_waits_for_the_switch_of_its_own_node(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    takes_instances(&s, "data").await;
    let created = || positions(&s, action::INSTANCE_CREATE).len();
    let hub = s.clone();
    let switch = queue_strict(&s, "data").await;
    let create = laravel::task::spawn(async move {
        let body = json!({"project": "blog", "node": "data", "name": "default"});
        operate(&hub, "/api/v1/instances", body).await
    });
    until_waiting(1).await;
    assert_eq!(created(), 0, "{:?}", runs(&s));
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    // This test's node answers no container, so the create fails there.
    create.await.unwrap();
    assert_eq!(created(), 1);
    let switched = runs(&s)
        .iter()
        .rposition(|run| run.params["switch"].is_string());
    assert!(switched < positions(&s, action::INSTANCE_CREATE).first().copied());
}
