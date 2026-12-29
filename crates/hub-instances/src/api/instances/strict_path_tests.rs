//! Services on a node with strict access: its firewall opens the path before a create, a deploy or a release sends its order.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_hub_core::firewall::exposures::refresh;
use orbit_hub_core::firewall::{fake, paths, snapshot};
use orbit_proto::action;
use orbit_proto::firewall::Snapshot;
use serde_json::{Value, json};

use crate::api::instances::tests::instance_on;
use crate::api::tests::{TestState, call, finished, state};
use crate::bus::{Bus, fake::Agent, fake::Run};
use crate::db::{self, databases as ddb, held_paths, instances as idb, node_services as nsdb};
use crate::operations;

const COMMIT: &str = "2222222222222222222222222222222222222222";
const NEXT: &str = "3333333333333333333333333333333333333333";
const GIB: u64 = 1 << 30;

/// Every node answers as far as the Hub reads it. A create gets no container, so it fails after its order.
fn app() -> Application {
    crate::app::testing_with(|s| {
        let live = std::sync::Mutex::new((Value::Null, Value::Null));
        let agent = Agent::new(move |kind, params| {
            Ok(match kind {
                action::INSTANCE_CAPACITY_READ => json!({
                    "mem_available": 16 * GIB,
                    "pool": {"total": 100 * GIB, "used": 20 * GIB},
                    "preparation": null, "live": null, "live_build_bytes": null,
                }),
                action::INCUS_PEER_CLIENT_IDENTITY => json!({
                    "certificate_pem": "-----BEGIN CERTIFICATE-----\nWORKER\n-----END CERTIFICATE-----\n",
                    "fingerprint": "a".repeat(64),
                }),
                action::INCUS_PEER_TRUST_ENSURE => json!({
                    "https_address": params["bind_address"],
                    "server_cert_pem": "-----BEGIN CERTIFICATE-----\nWEB\n-----END CERTIFICATE-----\n",
                    "server_cert_fingerprint": "b".repeat(64),
                }),
                action::INSTANCE_DEPLOY | action::INSTANCE_SPLIT_WEB_DEPLOY => {
                    let mut live = live.lock().unwrap();
                    if live.0 != params["commit"] {
                        *live = (params["commit"].clone(), live.0.take());
                    }
                    json!({
                        "deployed": true, "commit": params["commit"], "seed": {"snapshot": "seed-1"},
                        "started": [], "steps": [], "phases": {},
                    })
                }
                action::INSTANCE_RELEASE_READ => {
                    let (live, old) = live.lock().unwrap().clone();
                    json!({"live": live, "old": old, "address": "10.253.0.9", "artifact": "sha256:0"})
                }
                _ => json!({}),
            })
        });
        s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// The node `data`, strict or legacy, whose firewall the test keeps, and three more, all online.
async fn fleet(s: &TestState, strict: bool) {
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (name, last) in [("data", 10), ("web", 11), ("worker", 12), ("other", 13)] {
        let address = format!("10.44.0.{last}");
        let settings = orbit_proto::RoleSettings::default();
        db::insert_node_with_settings(name, &address, &[], &settings, Some(&address), now)
            .await
            .unwrap();
        let lan = [192, 168, 6, last].into();
        db::node_settings::set_lan_ip(name, Some(lan))
            .await
            .unwrap();
        db::set_nats_key(name, &format!("synthetic-{name}"))
            .await
            .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        back(name).await;
    }
    agent.keep_firewall("data", fake::Node::default());
    if strict {
        fake::announce_strict(s, "data").await;
    } else {
        fake::announce(s, "data");
    }
    refresh(s).await;
    assert_eq!(admitted(s), Vec::<String>::new());
}

/// The node reports again.
async fn back(node: &str) {
    crate::presence::test_seen(node, "0.1.0", Utc::now())
        .await
        .unwrap();
}

/// The database `slug` on a server of its own on `node`.
async fn database(slug: &str, node: &str, port: i64, address: &str, lan: Option<&str>) -> i64 {
    let now = Utc::now();
    let server = ddb::upsert_server(slug, "pgsql", node, "18", port, now).await;
    let server = server.unwrap().unwrap();
    ddb::set_server_bindings(server, address, None, lan, now)
        .await
        .unwrap();
    let database = ddb::NewDatabase {
        slug,
        driver: "pgsql",
        server_id: server,
        database: slug,
        locale: None,
        username: slug,
        password: "synthetic",
        acl_rules: None,
    };
    let database = ddb::insert_database(&database, now).await.unwrap().unwrap();
    ddb::set_database_status(database, "active", now)
        .await
        .unwrap();
    database
}

/// Puts a Node Process on `data` that publishes `port` at `address` on record as a service of the Instance.
async fn attach_service(instance_id: i64, address: &str, port: u16) {
    let ports = format!("{address}:{port}:80");
    let spec = json!({"image": format!("service@sha256:{}", "a".repeat(64)), "ports": [ports]});
    let process = db::processes::NewProcess {
        node: "data".into(),
        instance_id: None,
        project_process_id: None,
        name: format!("service-{instance_id}"),
        runtime: "docker".into(),
        spec: spec.as_object().unwrap().clone(),
        desired_state: "running".into(),
    };
    let process = db::processes::insert_process(&process, Utc::now())
        .await
        .unwrap();
    let target = nsdb::Target {
        id: 0,
        instance_id,
        process_id: process.id,
        node: "data".into(),
        address: address.parse().unwrap(),
        port,
        host_env_key: "SERVICE_HOST".into(),
        port_env_key: "SERVICE_PORT".into(),
    };
    nsdb::insert(&target).await.unwrap();
}

/// The Instance's first production release is to come. Its worker is on `worker`, if any.
async fn production(slug: &str, worker: Option<&str>) -> i64 {
    let now = Utc::now();
    let id = instance_on("web", slug, "laravel-app", "active").await;
    idb::set_production(id, id, "main", &"1".repeat(40), now)
        .await
        .unwrap();
    idb::set_worker_node(id, worker, now).await.unwrap();
    let route = db::routes::NewRoute {
        domain: format!("{slug}.example.test"),
        publication: "private".into(),
        node: "web".into(),
        instance_id: Some(id),
        web_root: None,
        upstream: None,
    };
    let route = db::routes::insert(&route, now).await.unwrap().unwrap();
    db::routes::set_status(route, "active", now).await.unwrap();
    id
}

/// An operator's deny on `data`, which takes it and stays settled on what the Hub wants.
async fn deny(s: &TestState, port: &str, source: &str) -> i64 {
    let rule = db::firewall::NewRule {
        node: "data",
        action: "deny",
        port,
        protocol: "tcp",
        source,
        label: None,
    };
    let deny = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    let hold = "UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1";
    let query = db::sql(hold).unwrap().bind(deny);
    query.statement().await.unwrap();
    snapshot::deliver(s, "data").await.unwrap();
    deny
}

async fn allow(s: &TestState, deny: i64) {
    db::firewall::delete(deny).await.unwrap();
    snapshot::deliver(s, "data").await.unwrap();
}

/// The snapshot that `data` applied last, with its revision.
fn held(s: &TestState) -> Option<Snapshot> {
    let agent = s.bus.agent().unwrap();
    agent.firewall("data", |f| f.held.clone())
}

/// The addresses that `data` admits to its services, in the snapshot it applied last.
fn admitted(s: &TestState) -> Vec<String> {
    let sets = held(s).into_iter().flat_map(|held| held.source_sets);
    let used = sets.filter(|(name, _)| name != "admin");
    let members = used.flat_map(|(_, members)| members);
    members.map(|address| address.to_string()).collect()
}

fn runs(s: &TestState) -> Vec<Run> {
    s.bus.agent().unwrap().runs()
}

/// Where the orders of `kind` stand among all that ran.
fn positions(s: &TestState, kind: &str) -> Vec<usize> {
    let runs = runs(s).into_iter().enumerate();
    let found = runs.filter(|(_, run)| run.kind == kind);
    found.map(|(at, _)| at).collect()
}

/// Where the orders to any node but `data` stand.
fn to_consumers(s: &TestState) -> Vec<usize> {
    let runs = runs(s).into_iter().enumerate();
    let found = runs.filter(|(_, run)| run.node != "data");
    found.map(|(at, _)| at).collect()
}

async fn operate(s: &TestState, path: &str, body: Value) -> Value {
    let (status, res) = call(s, Method::POST, path, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(s, res["data"]["id"].as_str().unwrap()).await
}

async fn deploy(s: &TestState, id: i64, commit: &str) -> Value {
    let path = format!("/api/v1/instances/{id}/deploy");
    operate(s, &path, json!({"commit": commit})).await
}

/// `done` stopped at a path: nobody but `data` got an order since `before` of them ran, and no path is left.
async fn refused(s: &TestState, done: &Value, before: usize) {
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(to_consumers(s).len(), before, "{:?}", runs(s));
    assert_eq!(held_paths::list().await.unwrap(), []);
}

/// Creates the `default` of Project `blog` on `node` with the database `shop`.
async fn create(s: &TestState, node: &str) -> Value {
    let project = db::projects::get_project("blog").await.unwrap().unwrap().id;
    // One that failed before makes room.
    if let Some(failed) = idb::by_name(project, "default").await.unwrap() {
        let query = db::sql("DELETE FROM instances WHERE id = ?1").unwrap();
        query.bind(failed.id).statement().await.unwrap();
    }
    let body = json!({"project": "blog", "node": node, "name": "default", "databases": ["shop"]});
    operate(s, "/api/v1/instances", body).await
}

/// `node` takes development Instances, and a Project has none yet.
async fn takes_instances(s: &TestState, node: &str) {
    db::set_role(node, "app-dev", "active", Utc::now())
        .await
        .unwrap();
    crate::api::instances::tests::project(s, "blog", "laravel-app").await;
}

/// An Instance's create writes the attachments and runs the setup steps, such as a migration, in one order. The path is
/// open before that order goes out, or it does not go out.
#[laravel::test(app = app)]
async fn a_create_opens_the_path_to_its_databases_first(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    database("shop", "data", 5432, "10.44.0.10", None).await;
    takes_instances(&s, "other").await;
    let agent = s.bus.agent().unwrap();
    agent.firewall("data", |f| f.fails = Some("firewall.apply_failed"));
    let done = create(&s, "other").await;
    refused(&s, &done, 0).await;
    agent.firewall("data", |f| f.fails = None);
    refresh(&s).await;
    assert_eq!(admitted(&s), Vec::<String>::new());

    // The order goes out once the node on the other side reported the path.
    create(&s, "other").await;
    let sent = positions(&s, action::INSTANCE_CREATE);
    assert_eq!(sent.len(), 1);
    let runs = runs(&s);
    let opened = runs[..sent[0]]
        .iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY);
    let snapshot = opened.unwrap().params["snapshot"].to_string();
    assert!(snapshot.contains("10.44.0.13"), "{snapshot}");
    // This test's node answers no container, so the create fails there. Its path goes with it.
    assert_eq!(held_paths::list().await.unwrap(), []);
    refresh(&s).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
}

/// Another Instance of the node uses the database already, so the path is on record. An operator's deny in front of it stops
/// a new Instance all the same. Without one the database's node has nothing to confirm and can be away.
#[laravel::test(app = app)]
async fn a_create_stops_at_a_deny_in_front_of_a_path_on_record(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let shop = database("shop", "data", 5432, "10.44.0.10", None).await;
    let user = instance_on("web", "shop", "laravel-app", "active").await;
    ddb::set_target(user, "DB", shop, Utc::now()).await.unwrap();
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.11"]);
    takes_instances(&s, "web").await;

    let rule = deny(&s, "5000:6000", "10.44.0.8/29").await;
    let done = create(&s, "web").await;
    refused(&s, &done, 0).await;

    allow(&s, rule).await;
    s.presence.forget("data");
    create(&s, "web").await;
    assert_eq!(positions(&s, action::INSTANCE_CREATE).len(), 1);
    // The path of the other Instance stays.
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.11"]);
}

/// The Node Process is on record from before the deploy, which proves nothing. A sleeping default is not even woken.
#[laravel::test(app = app)]
async fn a_development_deploy_stops_at_a_denied_service_on_record(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    attach_service(id, "10.44.0.10", 8080).await;
    refresh(&s).await;
    let rule = deny(&s, "8080", "10.44.0.11").await;
    let done = deploy(&s, id, COMMIT).await;
    refused(&s, &done, 0).await;
    let slept = idb::get(id).await.unwrap().unwrap();
    assert_eq!(slept.power, idb::power::ASLEEP);

    // Settled without the deny, the node may be away.
    allow(&s, rule).await;
    s.presence.forget("data");
    let done = deploy(&s, id, COMMIT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(positions(&s, action::INSTANCE_DEPLOY).len(), 1);
}

/// `data` has yet to hear of the service. It opens the path before the default is woken, and the record keeps it open.
#[laravel::test(app = app)]
async fn a_development_deploy_opens_its_paths_first(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    attach_service(id, "10.44.0.10", 8080).await;
    let done = deploy(&s, id, COMMIT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let opened = positions(&s, action::FIREWALL_APPLY);
    assert!(opened.last() < to_consumers(&s).first(), "{:?}", runs(&s));
    assert_eq!(admitted(&s), ["10.44.0.11"]);
    let during = held(&s);
    refresh(&s).await;
    assert_eq!(held(&s), during);
}

/// The service was attached before anything of the Instance ran, so no order carried it yet.
#[laravel::test(app = app)]
async fn a_first_production_deploy_stops_at_a_denied_service_on_record(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let id = production("shop", None).await;
    attach_service(id, "10.44.0.10", 8080).await;
    refresh(&s).await;
    let rule = deny(&s, "8080", "10.44.0.11").await;
    let done = deploy(&s, id, COMMIT).await;
    refused(&s, &done, 0).await;

    allow(&s, rule).await;
    let done = deploy(&s, id, COMMIT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    // A rollback gives its container the same access.
    let done = deploy(&s, id, NEXT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    deny(&s, "8080", "10.44.0.11").await;
    let before = to_consumers(&s).len();
    let path = format!("/api/v1/instances/{id}/rollback");
    let done = operate(&s, &path, json!({})).await;
    refused(&s, &done, before).await;
}

#[laravel::test(app = app)]
async fn a_split_release_opens_the_paths_of_both_nodes_before_either_gets_an_order(
    app: Application,
) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let id = production("shop", Some("worker")).await;
    attach_service(id, "10.44.0.10", 8080).await;
    // The web node alone may pass, which is not enough for either.
    let rule = deny(&s, "8080", "10.44.0.12").await;
    let done = deploy(&s, id, COMMIT).await;
    refused(&s, &done, 0).await;

    db::firewall::delete(rule).await.unwrap();
    let done = deploy(&s, id, COMMIT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let opened = positions(&s, action::FIREWALL_APPLY);
    assert!(opened.last() < to_consumers(&s).first(), "{:?}", runs(&s));
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.12"]);
    for (node, kind) in [
        ("worker", action::INSTANCE_SPLIT_WORKER_PREPARE),
        ("web", action::INSTANCE_SPLIT_WEB_DEPLOY),
    ] {
        let sent = runs(&s).into_iter().find(|run| run.kind == kind).unwrap();
        assert_eq!(sent.node, node);
        let endpoints = &sent.params["access"]["endpoints"];
        assert_eq!(*endpoints, json!([{"address": "10.44.0.10", "port": 8080}]));
    }
}

/// Which listener an Instance has is on record only once a release gave it one. The release opens the way itself, and the
/// record takes over at its end without another revision.
#[laravel::test(app = app)]
async fn a_release_opens_the_way_to_a_websocket_listener_that_its_record_then_keeps(
    app: Application,
) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let now = Utc::now();
    let id = production("shop", Some("worker")).await;
    db::set_role("data", "websocket", "active", now)
        .await
        .unwrap();
    let listener = db::websockets::NodeRecord {
        node: "data".into(),
        epoch: "e".into(),
        revision: 1,
        address: "10.44.0.10".into(),
        bridge_address: None,
        applied_at: now,
    };
    db::websockets::record_node(&listener).await.unwrap();
    let chat = db::websockets::create("chat", "chat", "key", "synthetic", now);
    chat.await.unwrap().unwrap();
    let chat = db::websockets::get("chat").await.unwrap().unwrap();
    db::websockets::set_target(id, chat.id, now).await.unwrap();
    refresh(&s).await;
    assert_eq!(admitted(&s), Vec::<String>::new());

    let done = deploy(&s, id, COMMIT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let opened = positions(&s, action::FIREWALL_APPLY);
    assert!(opened.last() < to_consumers(&s).first(), "{:?}", runs(&s));
    assert_eq!(held_paths::list().await.unwrap(), []);
    let during = held(&s);
    refresh(&s).await;
    assert_eq!(held(&s), during);
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.12"]);
}

/// Another Cluster has a server at the same LAN address and port, on a node without strict access, and the Instance even
/// attaches that server, over WireGuard. The service is the Process in the Instance's own Cluster, whose node denies it.
#[laravel::test(app = app)]
async fn a_deploy_judges_a_service_at_a_shared_lan_address_on_its_own_node(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let now = Utc::now();
    for (cluster, members) in [
        ("home", [("web", 30), ("data", 40)]),
        ("away", [("worker", 30), ("other", 40)]),
    ] {
        let fields = db::clusters::Fields {
            name: cluster.into(),
            tld: Some(cluster.into()),
        };
        let cluster = db::clusters::insert(&fields, now).await.unwrap();
        for (name, last) in members {
            let lan = [192, 168, 6, last].into();
            db::node_settings::set_lan_ip(name, Some(lan))
                .await
                .unwrap();
            db::clusters::add_member(cluster, name, now).await.unwrap();
        }
    }
    let there = Some("192.168.6.40");
    let away = database("away", "other", 6379, "10.44.0.13", there).await;
    for slug in ["shop", "live"] {
        let id = match slug {
            "shop" => instance_on("web", slug, "laravel-app", "active").await,
            _ => production(slug, None).await,
        };
        ddb::set_target(id, "DB", away, now).await.unwrap();
        attach_service(id, "192.168.6.40", 6379).await;
        refresh(&s).await;
        let before = to_consumers(&s).len();
        let rule = deny(&s, "6379", "192.168.6.30").await;
        let done = deploy(&s, id, COMMIT).await;
        refused(&s, &done, before).await;
        allow(&s, rule).await;
        let done = deploy(&s, id, COMMIT).await;
        assert_eq!(done["status"], "succeeded", "{slug}: {done}");
    }
}

/// A legacy node admits everything that its operator does not deny, and says nothing about it: nobody asks it, also while it is
/// away and denies a port.
#[laravel::test(app = app)]
async fn a_legacy_fleet_creates_and_deploys_as_before(app: Application) {
    let s = state(&app).await;
    fleet(&s, false).await;
    database("shop", "data", 5432, "10.44.0.10", None).await;
    takes_instances(&s, "other").await;
    let development = instance_on("web", "shop", "laravel-app", "active").await;
    let single = production("single", None).await;
    let split = production("split", Some("worker")).await;
    for id in [development, single, split] {
        attach_service(id, "10.44.0.10", 8080).await;
    }
    deny(&s, "1:65535", "10.44.0.0/24").await;
    let applied = positions(&s, action::FIREWALL_APPLY);
    s.presence.forget("data");
    for id in [development, single, split] {
        let done = deploy(&s, id, COMMIT).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    create(&s, "other").await;
    assert_eq!(positions(&s, action::INSTANCE_CREATE).len(), 1);
    assert_eq!(positions(&s, action::FIREWALL_APPLY), applied);
    assert_eq!(held_paths::list().await.unwrap(), []);
}

/// The Hub can restart while the order runs. The Operation goes on to it, whatever became of the other node meanwhile, but not
/// with a path it never opened.
#[laravel::test(app = app)]
async fn an_operation_that_goes_on_does_not_ask_for_its_open_paths_again(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    let op = operations::record("web", "proof.path", json!({})).await;
    let ran = operations::run_and_wait(&s, op.unwrap(), move |state| async move {
        let open = async |port: u16| {
            let access = json!({"endpoints": [{"address": "10.44.0.10", "port": port}]});
            operations::instances::open_paths(&state, id, &[("web", &access)], &[]).await
        };
        open(8080).await?;
        state.presence.forget("data");
        open(8080).await?;
        assert_eq!(open(8081).await.unwrap_err().code(), paths::NOT_OPEN);
        Ok(json!({}))
    })
    .await
    .unwrap();
    assert_eq!(ran.status, db::Status::Succeeded, "{ran:?}");
}
