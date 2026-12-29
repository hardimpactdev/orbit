//! Services on a node with strict access: its firewall opens the path before a create, a deploy or a release sends its order.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_hub_core::firewall::exposures::refresh;
use orbit_hub_core::firewall::{fake, paths, snapshot};
use orbit_proto::action;
use orbit_proto::firewall::Snapshot;
use orbit_proto::firewall::exposure::Source;
use serde_json::{Value, json};

use crate::api::instances::tests::instance_on;
use crate::api::tests::{TestState, call, finished, state};
use crate::bus::{Bus, fake::Agent, fake::Run};
use crate::db::{self, databases as ddb, held_paths, instances as idb, node_services as nsdb};
use crate::operations;

const COMMIT: &str = "2222222222222222222222222222222222222222";
const NEXT: &str = "3333333333333333333333333333333333333333";
/// Its build fails on the worker, after the preparation container got its access.
const BROKEN: &str = "4444444444444444444444444444444444444444";
const GIB: u64 = 1 << 30;

/// Every node answers as far as the Hub reads it. A create gets no container, so it fails after its order.
fn app() -> Application {
    crate::app::testing_with(|s| answer(s, |_| json!({})))
}

/// Here a create gets its container.
fn creating_app() -> Application {
    crate::app::testing_with(|s| {
        answer(s, |params| {
            json!({
                "container": format!("instance-{}", params["instance_id"]), "address": "10.253.0.30",
                "branch": "main", "commit": COMMIT, "container_from": "image",
                "seed": {"snapshot": format!("seed-{COMMIT}")}, "steps": [], "units": [], "started": [],
                "conn": {"environment_id": format!("env-{}", params["instance_id"])}, "mail": {}, "phases": {},
            })
        })
    })
}

fn answer(s: &mut crate::AppState, create: fn(&Value) -> Value) {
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
            action::INSTANCE_CREATE => create(params),
            action::DATABASE_SERVER_CREATE => json!({
                "addresses": [params["address"]], "lan_address": params["lan_address"],
                "bridge_address": "10.253.0.1",
            }),
            action::INSTANCE_DESTROY => {
                return Err(orbit_proto::ActionError::from(
                    "a teardown step failed".to_owned(),
                ));
            }
            action::INSTANCE_SPLIT_WORKER_PREPARE if params["commit"] == BROKEN => {
                return Err(orbit_proto::ActionError::coded(
                    "deployment.step_failed",
                    "refused by the test",
                ));
            }
            action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS
                if params["schedules"].to_string().contains("not-a-calendar") =>
            {
                return Err(orbit_proto::ActionError::coded(
                    "schedule.calendar_invalid",
                    "refused by the test",
                ));
            }
            _ => json!({}),
        })
    });
    s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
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
    attach_service_on("data", instance_id, address, port).await;
}

async fn attach_service_on(node: &str, instance_id: i64, address: &str, port: u16) {
    let ports = format!("{address}:{port}:80");
    let spec = json!({"image": format!("service@sha256:{}", "a".repeat(64)), "ports": [ports]});
    let process = db::processes::NewProcess {
        node: node.into(),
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
        node: node.into(),
        address: address.parse().unwrap(),
        port,
        host_env_key: format!("{}_HOST", node.to_uppercase()),
        port_env_key: format!("{}_PORT", node.to_uppercase()),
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
    deny_on(s, "data", port, source).await
}

async fn deny_on(s: &TestState, node: &str, port: &str, source: &str) -> i64 {
    let rule = db::firewall::NewRule {
        node,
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
    snapshot::deliver(s, node).await.unwrap();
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

/// Where the orders to any node but `data` stand, without those about its firewall.
fn to_consumers(s: &TestState) -> Vec<usize> {
    let runs = runs(s).into_iter().enumerate();
    let found = runs.filter(|(_, run)| run.node != "data" && !run.kind.starts_with("firewall."));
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

fn broken_schedule(enabled: bool) -> Value {
    json!({
        "name": "broken", "environments": ["development"], "enabled": enabled,
        "spec": {"command": "true", "calendar": "not-a-calendar", "timeout_seconds": 60},
    })
}

/// Project `blog` gets a Schedule that no Instance can install, so a create fails after its container is made.
async fn schedule_that_fails(s: &TestState) {
    let path = "/api/v1/projects/blog/schedules";
    let (status, res) = call(s, Method::POST, path, Some(broken_schedule(true))).await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
}

async fn retire_schedule(s: &TestState) {
    let path = "/api/v1/projects/blog/schedules/broken";
    let (status, res) = call(s, Method::PUT, path, Some(broken_schedule(false))).await;
    assert_eq!(status, StatusCode::OK, "{res}");
}

/// The setup steps ran and the Instance's Schedules do not install. The attachment stays on record for a retry and opens nothing.
/// A retry that succeeds hands the path over to it without another revision.
#[laravel::test(app = creating_app)]
async fn a_create_that_fails_late_leaves_no_way_to_its_databases(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let shop = database("shop", "data", 5432, "10.44.0.10", None).await;
    let user = instance_on("web", "shop", "laravel-app", "active").await;
    ddb::set_target(user, "DB", shop, Utc::now()).await.unwrap();
    takes_instances(&s, "other").await;
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.11"]);
    schedule_that_fails(&s).await;

    let body =
        json!({"project": "blog", "node": "other", "name": "default", "databases": ["shop"]});
    let done = operate(&s, "/api/v1/instances", body.clone()).await;
    assert_eq!(done["error_code"], "schedule.calendar_invalid", "{done}");
    assert_eq!(positions(&s, action::INSTANCE_CREATE).len(), 1);
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.13"]);
    let id = done["input"]["instance_id"].as_i64().unwrap();
    let failed = idb::get(id).await.unwrap().unwrap();
    assert_eq!(failed.status, "failed");
    assert_eq!(ddb::targets(id).await.unwrap().len(), 1);
    assert_eq!(held_paths::list().await.unwrap(), []);
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.11"]);

    retire_schedule(&s).await;
    let done = operate(&s, "/api/v1/instances", body).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["input"]["instance_id"], id);
    let during = held(&s);
    assert_eq!(held_paths::list().await.unwrap(), []);
    assert_eq!(ddb::targets(id).await.unwrap().len(), 1);
    let stored = idb::get(id).await.unwrap().unwrap().environment;
    assert_eq!(stored["DB_HOST"], "10.44.0.10");
    refresh(&s).await;
    assert_eq!(held(&s), during);
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.13"]);
}

/// The failed create left the database's lines in the container. A retry that does not name the database, a deploy and a copy still
/// know of them: the node takes them out for each seed, and the copy drops them.
#[laravel::test(app = creating_app)]
async fn a_retry_without_the_database_keeps_its_credentials_out_of_the_seed_and_the_copies(
    app: Application,
) {
    let s = state(&app).await;
    fleet(&s, true).await;
    database("shop", "data", 5432, "10.44.0.10", None).await;
    takes_instances(&s, "other").await;
    schedule_that_fails(&s).await;
    let mut body = json!({"project": "blog", "node": "other", "name": "default"});
    body["databases"] = json!(["shop"]);
    let done = operate(&s, "/api/v1/instances", body.clone()).await;
    assert_eq!(done["error_code"], "schedule.calendar_invalid", "{done}");
    let id = done["input"]["instance_id"].as_i64().unwrap();
    let last = |kind: &str| {
        let run = runs(&s).into_iter().rfind(|run| run.kind == kind);
        run.unwrap().params
    };
    let written = last(action::INSTANCE_CREATE)["attachments"].take();
    let lines = written["environment"].as_array().unwrap().clone();
    let password = json!({"key": "DB_PASSWORD", "value": "synthetic"});
    assert!(lines.contains(&password) && lines.len() == 6);
    refresh(&s).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
    assert_eq!(held_paths::list().await.unwrap(), []);

    // What the node writes with the attachments is what it takes out around the seed, for the retry and for the next commit.
    retire_schedule(&s).await;
    body.as_object_mut().unwrap().remove("databases");
    let done = operate(&s, "/api/v1/instances", body.clone()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["input"]["instance_id"], id);
    assert_eq!(last(action::INSTANCE_CREATE)["attachments"], written);
    let done = deploy(&s, id, NEXT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let deployed = last(action::INSTANCE_DEPLOY)["attachments"].take();
    let taken_out = deployed["environment"].as_array().unwrap();
    assert!(lines.iter().all(|line| taken_out.contains(line)));
    assert_eq!(deployed["access"], written["access"]);
    assert_eq!(admitted(&s), ["10.44.0.13"]);

    body["name"] = json!("feature");
    let done = operate(&s, "/api/v1/instances", body).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let copy = done["input"]["instance_id"].as_i64().unwrap();
    assert_ne!(copy, id);
    let order = last(action::INSTANCE_CREATE);
    assert_eq!(
        (&order["instance_id"], &order["attachments"]),
        (&json!(copy), &Value::Null)
    );
    let environment = &order["environment"];
    assert!(
        !environment["content"]
            .as_str()
            .unwrap()
            .contains("synthetic")
    );
    let names = |list: &str| environment["merge"][list].as_array().unwrap().clone();
    assert!(
        lines
            .iter()
            .all(|line| names("drop").contains(&line["key"]))
    );
    for credential in ["DB_USERNAME", "DB_PASSWORD"] {
        assert!(names("guard").contains(&json!(credential)));
    }
    assert_eq!(ddb::targets(copy).await.unwrap(), []);
}

/// The ports that the snapshot of `run` opens to the node `other`, on WireGuard and on the LAN.
fn ports(run: &Run) -> Vec<u16> {
    let applied: Snapshot = serde_json::from_value(run.params["snapshot"].clone()).unwrap();
    let consumer = ["10.44.0.13", "192.168.6.13"].map(|address| address.parse().unwrap());
    let open = applied.exposures.iter().filter(|exposure| {
        matches!(&exposure.source, Source::Set(set)
            if consumer.iter().any(|address| applied.source_sets[set].contains(address)))
    });
    let mut ports: Vec<_> = open.map(|exposure| exposure.port.get()).collect();
    ports.sort_unstable();
    ports
}

/// [`ports`] of every snapshot among `runs`.
fn applied(runs: &[Run]) -> Vec<Vec<u16>> {
    let applied = runs.iter().filter(|run| run.kind == action::FIREWALL_APPLY);
    applied.map(ports).collect()
}

/// A development default works with a database on WireGuard, one on the LAN and a Node Process, all on one strict node. Its removal
/// fails, so its container is still there, and a create of the same place takes it over. No snapshot closes what stays attached,
/// and the create's order gives the container the same set. A database under a prefix that the create gives to another one leaves
/// once the container has that.
#[laravel::test(app = creating_app)]
async fn a_create_after_a_failed_removal_keeps_every_path_that_stays(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    database("shop", "data", 5432, "10.44.0.10", None).await;
    database("next", "data", 5433, "10.44.0.10", None).await;
    let lan = database("reports", "data", 5434, "10.44.0.10", Some("192.168.6.10")).await;
    takes_instances(&s, "other").await;
    let body = |databases: &[&str]| json!({"project": "blog", "node": "other", "name": "default", "databases": databases});
    let create = async |databases: &[&str]| operate(&s, "/api/v1/instances", body(databases)).await;
    let fail_removal = async |id: i64| {
        let path = format!("/api/v1/instances/{id}");
        let (status, res) = call(&s, Method::DELETE, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(idb::get(id).await.unwrap().unwrap().status, "failed");
    };
    let done = create(&["shop"]).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let id = done["input"]["instance_id"].as_i64().unwrap();
    let over_lan = ddb::Network::Lan;
    ddb::set_target_network(id, "REPORTS", lan, over_lan, Utc::now())
        .await
        .unwrap();
    attach_service(id, "10.44.0.10", 8080).await;
    refresh(&s).await;
    assert_eq!(applied(&runs(&s)).last().unwrap(), &[5432, 5434, 8080]);

    let endpoint = |address: &str, port: u16| json!({"address": address, "port": port});
    for (databases, first) in [(&["shop"][..], 5432), (&[], 5432), (&["next"], 5433)] {
        let before = runs(&s).len();
        fail_removal(id).await;
        refresh(&s).await;
        // The Hub derives the nodes at any time, also before the create gets to its paths.
        idb::set_status(id, "creating", Utc::now()).await.unwrap();
        refresh(&s).await;
        idb::set_status(id, "failed", Utc::now()).await.unwrap();
        assert_eq!(applied(&runs(&s)).last().unwrap(), &[5432, 5434, 8080]);

        let done = create(databases).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["input"]["instance_id"], id);
        let ordered = positions(&s, action::INSTANCE_CREATE).pop().unwrap();
        refresh(&s).await;
        let ran = runs(&s);
        for open in applied(&ran[before..]) {
            assert!(open.contains(&5434) && open.contains(&8080), "{open:?}");
        }
        for open in applied(&ran[before..ordered]) {
            assert!(open.contains(&5432), "{open:?}");
        }
        assert!(applied(&ran[..ordered]).last().unwrap().contains(&first));
        assert_eq!(applied(&ran).last().unwrap(), &[first, 5434, 8080]);
        assert_eq!(held_paths::list().await.unwrap(), []);
        let access = &ran[ordered].params["attachments"]["access"]["endpoints"];
        let expected = [
            endpoint("10.44.0.10", first),
            endpoint("10.44.0.10", 8080),
            endpoint("192.168.6.10", 5434),
        ];
        assert_eq!(*access, json!(expected));
        let targets = ddb::targets(id).await.unwrap();
        let networks: Vec<_> = targets.iter().map(|t| (&*t.prefix, t.network)).collect();
        assert_eq!(
            networks,
            [("DB", ddb::Network::Wireguard), ("REPORTS", over_lan)]
        );
    }

    // The service is judged as well. A refused create changed nothing in the container, so all of it stays open.
    fail_removal(id).await;
    let rule = deny(&s, "8080", "10.44.0.13").await;
    let before = positions(&s, action::INSTANCE_CREATE).len();
    let done = create(&["next"]).await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(positions(&s, action::INSTANCE_CREATE).len(), before);
    assert_eq!(held_paths::list().await.unwrap(), []);
    allow(&s, rule).await;
    refresh(&s).await;
    assert_eq!(applied(&runs(&s)).last().unwrap(), &[5433, 5434, 8080]);

    // One that fails late takes back what it attached itself, and what that replaced does not come back either.
    schedule_that_fails(&s).await;
    let before = runs(&s).len();
    let done = create(&["shop"]).await;
    assert_eq!(done["error_code"], "schedule.calendar_invalid", "{done}");
    refresh(&s).await;
    let opened = applied(&runs(&s)[before..]);
    assert!(
        opened
            .iter()
            .all(|open| open.contains(&5434) && open.contains(&8080))
    );
    assert_eq!(opened.last().unwrap(), &[5434, 8080]);
    assert_eq!(held_paths::list().await.unwrap(), []);
    retire_schedule(&s).await;
    let before = runs(&s).len();
    let done = create(&["next"]).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    let opened = applied(&runs(&s)[before..]);
    assert!(
        opened.iter().all(|open| !open.contains(&5432)),
        "{opened:?}"
    );
    assert_eq!(opened.last().unwrap(), &[5433, 5434, 8080]);
}

/// The retry names another database under the prefix of the one that the failed create left on record. No snapshot of it lets the
/// Instance's node back in to the old server, whose credentials and access the container has until the retry's order.
#[laravel::test(app = creating_app)]
async fn a_retry_with_another_database_never_reopens_the_way_to_the_first(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let old = database("shop", "data", 5432, "10.44.0.10", None).await;
    let new = database("next", "data", 5433, "10.44.0.10", None).await;
    takes_instances(&s, "other").await;
    schedule_that_fails(&s).await;
    let body = |slug: &str| json!({"project": "blog", "node": "other", "name": "default", "databases": [slug]});
    let done = operate(&s, "/api/v1/instances", body("shop")).await;
    assert_eq!(done["error_code"], "schedule.calendar_invalid", "{done}");
    let id = done["input"]["instance_id"].as_i64().unwrap();
    let on_record = async || {
        let targets = ddb::targets(id).await.unwrap().into_iter();
        targets.map(|target| target.database.id).collect::<Vec<_>>()
    };
    assert_eq!(on_record().await, [old]);
    let last = |s: &TestState| {
        let run = runs(s)
            .into_iter()
            .rfind(|run| run.kind == action::FIREWALL_APPLY);
        ports(&run.unwrap())
    };
    assert_eq!(last(&s), [5432]);
    refresh(&s).await;
    assert_eq!(last(&s), Vec::<u16>::new());

    // A retry that is refused, one that fails late as the first did, and one that succeeds.
    let agent = s.bus.agent().unwrap();
    for (refuses, fails) in [(true, true), (false, true), (false, false)] {
        if !fails {
            retire_schedule(&s).await;
        }
        let before = runs(&s).len();
        agent.firewall("data", |f| {
            f.fails = refuses.then_some("firewall.apply_failed")
        });
        let done = operate(&s, "/api/v1/instances", body("next")).await;
        agent.firewall("data", |f| f.fails = None);
        assert_eq!(done["status"] == "succeeded", !fails, "{done}");
        assert_eq!(done["input"]["instance_id"], id);
        refresh(&s).await;
        let ran = runs(&s).split_off(before);
        let applied = applied(&ran);
        assert!(
            applied.iter().all(|open| !open.contains(&5432)),
            "{applied:?}"
        );
        let ordered = ran
            .iter()
            .position(|run| run.kind == action::INSTANCE_CREATE);
        assert_eq!(ordered.is_none(), refuses);
        if let Some(ordered) = ordered {
            let opened = ran[..ordered]
                .iter()
                .rfind(|run| run.kind == action::FIREWALL_APPLY);
            assert_eq!(ports(opened.unwrap()), [5433]);
            assert_eq!(on_record().await, [new]);
        }
        let open: &[u16] = if fails { &[] } else { &[5433] };
        assert_eq!(last(&s), open);
        assert_eq!(held_paths::list().await.unwrap(), []);
    }
}

/// An Instance that was active and failed in its removal still has its container, so it keeps its paths until it is gone.
#[laravel::test(app = creating_app)]
async fn an_instance_that_failed_in_its_removal_keeps_its_paths(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    database("shop", "data", 5432, "10.44.0.10", None).await;
    takes_instances(&s, "other").await;
    let done = create(&s, "other").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let id = done["input"]["instance_id"].as_i64().unwrap();
    idb::set_status(id, "failed", Utc::now()).await.unwrap();
    refresh(&s).await;
    assert_eq!(admitted(&s), ["10.44.0.13"]);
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

/// Attaches database `slug` over the LAN, in place of what the prefix `DB` names.
async fn attach_over_lan(s: &TestState, id: i64, slug: &str) {
    let path = format!("/api/v1/instances/{id}/database-connections/{slug}");
    let body = json!({"network": "lan", "replace": true});
    let (status, res) = call(s, Method::PUT, &path, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// The node of database server `slug` gets `.41` on its LAN in place of `last`, and the server is bound again as `node:converge`
/// does it. The strict node `other`, with a server of its own on the same port, gets the old address when it is `reused`.
async fn renumber(s: &TestState, slug: &str, last: u8, reused: bool) {
    let lan = |last: u8| Some([192, 168, 6, last].into());
    let server = ddb::get_server(slug).await.unwrap().unwrap();
    db::node_settings::set_lan_ip(&server.node, lan(41))
        .await
        .unwrap();
    ddb::root_password(server.id, "synthetic").await.unwrap();
    let op = operations::record(&server.node, "node.converge", json!({})).await;
    let bound = server.clone();
    let ran = operations::run_and_wait(s, op.unwrap(), move |state| async move {
        orbit_hub_databases::api::databases::rebind_server(&state, &bound).await
    });
    assert_eq!(ran.await.unwrap().status, db::Status::Succeeded);
    let now = ddb::get_server(slug).await.unwrap().unwrap().lan_address;
    assert_eq!(now.as_deref(), Some("192.168.6.41"));
    if reused {
        db::node_settings::set_lan_ip("other", lan(last))
            .await
            .unwrap();
        let theirs = format!("192.168.6.{last}");
        database("theirs", "other", 5432, "10.44.0.13", Some(&theirs)).await;
        let agent = s.bus.agent().unwrap();
        agent.keep_firewall("other", fake::Node::default());
        fake::announce_strict(s, "other").await;
    }
    refresh(s).await;
}

/// `other` let neither side of an Instance in, in any snapshot.
fn never_admitted_by_other(s: &TestState) {
    let runs = runs(s);
    let theirs = runs
        .iter()
        .filter(|run| run.node == "other" && run.kind == action::FIREWALL_APPLY);
    for run in theirs {
        let sets = run.params["snapshot"]["source_sets"].to_string();
        for consumer in [
            "192.168.6.11\"",
            "192.168.6.12\"",
            "192.168.6.41\"",
            "10.44.0.11\"",
            "10.44.0.12\"",
        ] {
            assert!(!sets.contains(consumer), "{sets}");
        }
    }
}

/// A development default, a production Instance and a split one, each with a database that it attached over the LAN. The server's
/// node got another LAN address since, and the Instances still dial the old one, which nobody or a stranger has now. It means their
/// own server, which nobody reaches there: no order goes out, and the stranger opens nothing.
#[laravel::test(app = app)]
async fn a_deploy_never_takes_the_new_owner_of_an_address_for_its_database(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    database("shop", "data", 5432, "10.44.0.10", Some("192.168.6.10")).await;
    let ids = [
        instance_on("web", "shop", "laravel-app", "active").await,
        production("single", None).await,
        production("split", Some("worker")).await,
    ];
    for id in ids {
        attach_over_lan(&s, id, "shop").await;
    }
    refresh(&s).await;
    for reused in [false, true] {
        renumber(&s, "shop", 10, reused).await;
        for id in ids {
            let before = to_consumers(&s).len();
            let done = deploy(&s, id, COMMIT).await;
            refused(&s, &done, before).await;
            assert!(
                done["error"].as_str().unwrap().contains("node data"),
                "{done}"
            );
        }
        refresh(&s).await;
        never_admitted_by_other(&s);
    }
    // Attached again, each dials the address that the server has.
    for id in ids {
        attach_over_lan(&s, id, "shop").await;
        let done = deploy(&s, id, COMMIT).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    refresh(&s).await;
    never_admitted_by_other(&s);
}

/// The server is on the Instance's own node, which needs no path to itself at an address that it has. At the one it had before, the
/// connection leaves it for whoever has that now. The Instance next to it that uses the bridge goes on.
#[laravel::test(app = app)]
async fn a_deploy_does_not_leave_its_own_node_for_a_former_address(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    s.bus
        .agent()
        .unwrap()
        .keep_firewall("web", fake::Node::default());
    fake::announce_strict(&s, "web").await;
    database("shop", "web", 5432, "10.44.0.11", Some("192.168.6.11")).await;
    let server = ddb::get_server("shop").await.unwrap().unwrap().id;
    let bridge = Some("10.253.0.1");
    ddb::set_server_bindings(
        server,
        "10.44.0.11",
        bridge,
        Some("192.168.6.11"),
        Utc::now(),
    )
    .await
    .unwrap();
    let over_lan = [
        instance_on("web", "shop", "laravel-app", "active").await,
        production("single", None).await,
    ];
    let over_bridge = instance_on("web", "blog", "laravel-app", "active").await;
    for id in over_lan {
        attach_over_lan(&s, id, "shop").await;
    }
    let path = format!("/api/v1/instances/{over_bridge}/database-connections/shop");
    let (status, res) = call(&s, Method::PUT, &path, Some(json!({}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(&s, res["data"]["id"].as_str().unwrap()).await;
    let access = |kind: &str| {
        let run = runs(&s).into_iter().rfind(|run| run.kind == kind).unwrap();
        run.params["attachments"]["access"]["endpoints"][0]["address"].clone()
    };
    for (id, host) in [(over_lan[0], "192.168.6.11"), (over_bridge, "10.253.0.1")] {
        let done = deploy(&s, id, COMMIT).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(access(action::INSTANCE_DEPLOY), host);
    }
    for reused in [false, true] {
        renumber(&s, "shop", 11, reused).await;
        for id in over_lan {
            let before = to_consumers(&s).len();
            let done = deploy(&s, id, NEXT).await;
            refused(&s, &done, before).await;
        }
        let done = deploy(&s, over_bridge, NEXT).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        refresh(&s).await;
        never_admitted_by_other(&s);
    }
    for id in over_lan {
        attach_over_lan(&s, id, "shop").await;
        let done = deploy(&s, id, NEXT).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    never_admitted_by_other(&s);
}

/// With the server on a legacy node such a deploy goes on as before, and does not open the strict stranger either.
#[laravel::test(app = app)]
async fn a_stale_address_of_a_legacy_server_opens_no_stranger(app: Application) {
    let s = state(&app).await;
    fleet(&s, false).await;
    database("shop", "data", 5432, "10.44.0.10", Some("192.168.6.10")).await;
    let development = instance_on("web", "shop", "laravel-app", "active").await;
    let split = production("split", Some("worker")).await;
    for id in [development, split] {
        attach_over_lan(&s, id, "shop").await;
    }
    renumber(&s, "shop", 10, true).await;
    for id in [development, split] {
        let done = deploy(&s, id, COMMIT).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    let sent = runs(&s)
        .into_iter()
        .find(|run| run.kind == action::INSTANCE_DEPLOY);
    let access = &sent.unwrap().params["attachments"]["access"]["endpoints"];
    assert_eq!(*access, json!([{"address": "192.168.6.10", "port": 5432}]));
    assert_eq!(held_paths::list().await.unwrap(), []);
    refresh(&s).await;
    never_admitted_by_other(&s);
}

/// Two Clusters with the same LAN: `web` and `data` in one, `worker` and `other` in the other. `data` and `other` have the same
/// address.
async fn same_lan_twice() {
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
}

/// The Instance has two services on record at one LAN address and port, on nodes of different Clusters. They are one endpoint of
/// its access, and each of their nodes has to let it through, whichever was attached first.
#[laravel::test(app = app)]
async fn a_deploy_judges_every_service_on_record_at_one_address(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    same_lan_twice().await;
    for (slug, nodes) in [("shop", ["other", "data"]), ("blog", ["data", "other"])] {
        let id = instance_on("web", slug, "laravel-app", "active").await;
        for node in nodes {
            attach_service_on(node, id, "192.168.6.40", 6379).await;
        }
        let on_record = nsdb::list(id).await.unwrap().into_iter().map(|t| t.node);
        assert_eq!(on_record.collect::<Vec<_>>(), nodes);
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

/// A split Instance with the database `shop` on its web node and `reports` on its worker node, each published on the bridge and on
/// the private address of its node.
async fn split_with_databases(s: &TestState) -> i64 {
    let id = production("shop", Some("worker")).await;
    let bridge = Some("10.253.0.1");
    for (slug, node, port, address, prefix) in [
        ("shop", "web", 5432, "10.44.0.11", "DB"),
        ("reports", "worker", 5433, "10.44.0.12", "REPORTS"),
    ] {
        database(slug, node, port, address, None).await;
        let server = ddb::get_server(slug).await.unwrap().unwrap().id;
        ddb::set_server_active(server, address, bridge, Utc::now())
            .await
            .unwrap();
        let path = format!("/api/v1/instances/{id}/database-connections/{slug}");
        let (status, res) = call(s, Method::PUT, &path, Some(json!({"prefix": prefix}))).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    id
}

/// What the containers on the worker node have, from the orders they got: the hosts and ports in the `.env` of the live and of the
/// retained release, and the one ACL that they and the preparation share.
#[derive(Default)]
struct Worker {
    acl: Vec<(String, u64)>,
    candidate: Vec<(String, u64)>,
    live: Vec<(String, u64)>,
    retained: Vec<(String, u64)>,
}

impl Worker {
    /// Carries out `run`, as the node does. Neither release may lose a server by it.
    fn take(&mut self, run: &Run) {
        let access = || {
            let endpoints = run.params["access"]["endpoints"].as_array().unwrap();
            let pair = |e: &Value| {
                (
                    e["address"].as_str().unwrap().into(),
                    e["port"].as_u64().unwrap(),
                )
            };
            endpoints.iter().map(pair).collect()
        };
        let dialed = || {
            let env = run.params["environment"].as_str().unwrap();
            let value = |key: &str| {
                env.lines()
                    .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            };
            let server = |prefix: &str| {
                let port = value(&format!("{prefix}_PORT")).unwrap().trim_matches('"');
                let host = value(&format!("{prefix}_HOST")).unwrap();
                (host.to_owned(), port.parse().unwrap())
            };
            ["DB", "REPORTS"].map(server).to_vec()
        };
        match (run.kind.as_str(), run.params["phase"].as_str()) {
            (action::INSTANCE_SPLIT_WORKER_PREPARE, _) => {
                self.acl = access();
                self.candidate = dialed();
            }
            (action::INSTANCE_SPLIT_WORKER_CUTOVER, Some("rollback_prepare")) => {
                self.candidate = self.retained.clone();
            }
            (action::INSTANCE_SPLIT_WORKER_CUTOVER, Some("activate_candidate")) => {
                self.retained = std::mem::replace(&mut self.live, self.candidate.clone());
            }
            (action::INSTANCE_RELEASE_ENVIRONMENT, _) => self.live = dialed(),
            (action::INSTANCE_CONNECTION_ENVIRONMENT, _) => self.acl = access(),
            _ => {}
        }
        for server in self.live.iter().chain(&self.retained) {
            assert!(self.acl.contains(server), "{server:?} after {run:?}");
        }
    }
}

/// The running releases of a worker share one ACL with the next one, and keep the `.env` of their own time. No order may take a
/// server from them: not a sync, not a preparation, also one that fails, and not a rollback. The first release is as an earlier Hub
/// made it, with every server that is not on the web node at its private address.
#[laravel::test(app = app)]
async fn the_live_and_the_retained_worker_keep_reaching_their_databases(app: Application) {
    let s = state(&app).await;
    fleet(&s, false).await;
    let id = split_with_databases(&s).await;
    let mut worker = Worker::default();
    let mut seen = 0;
    let mut follow = || {
        let runs = runs(&s);
        for run in runs[seen..].iter().filter(|run| run.node == "worker") {
            worker.take(run);
        }
        seen = runs.len();
        (worker.live.clone(), worker.retained.clone())
    };
    let sync = async || {
        let op = operations::record("web", "proof.sync", json!({})).await;
        let ran = operations::run_and_wait(&s, op.unwrap(), move |state| {
            operations::production::sync_environment(state, id)
        });
        assert_eq!(ran.await.unwrap().status, db::Status::Succeeded);
    };
    let done = deploy(&s, id, COMMIT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let private = vec![
        ("10.44.0.11".to_owned(), 5432),
        ("10.44.0.12".to_owned(), 5433),
    ];
    assert_eq!(follow(), (private.clone(), vec![]));
    sync().await;
    follow();
    let done = deploy(&s, id, BROKEN).await;
    assert_eq!(done["error_code"], "deployment.step_failed", "{done}");
    assert_eq!(follow(), (private.clone(), vec![]));
    let done = deploy(&s, id, NEXT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    sync().await;
    assert_eq!(follow(), (private.clone(), private.clone()));
    let path = format!("/api/v1/instances/{id}/rollback");
    let done = operate(&s, &path, json!({})).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(follow(), (private.clone(), private));
}

/// The web node runs a database server itself, and so does the worker node. The web side reaches its own over the Instance bridge.
/// The worker reaches both at their private addresses, in its `.env` and its access alike, whichever order carries them.
#[laravel::test(app = app)]
async fn each_side_of_a_split_release_gets_the_database_host_that_it_reaches(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let agent = s.bus.agent().unwrap();
    agent.keep_firewall("web", fake::Node::default());
    fake::announce_strict(&s, "web").await;
    let id = split_with_databases(&s).await;
    let sent = |kind: &str, node: &str| {
        let mut runs = runs(&s).into_iter();
        let run = runs.rfind(|run| run.kind == kind && run.node == node);
        run.unwrap().params
    };
    let web_access = json!([
        {"address": "10.253.0.1", "port": 5432}, {"address": "10.44.0.12", "port": 5433},
    ]);
    let worker_access = json!([
        {"address": "10.44.0.11", "port": 5432}, {"address": "10.44.0.12", "port": 5433},
    ]);
    let attached = action::INSTANCE_CONNECTION_ENVIRONMENT;
    for (node, access, host) in [
        ("web", &web_access, "10.44.0.12"),
        ("worker", &worker_access, "10.44.0.12"),
    ] {
        let params = sent(attached, node);
        assert_eq!(params["access"]["endpoints"], *access, "{node}");
        let set = params["environment"]["set"].as_array().unwrap();
        assert!(set.contains(&json!({"key": "REPORTS_HOST", "value": host})));
    }

    refresh(&s).await;
    let before = to_consumers(&s).len();
    let rule = deny_on(&s, "web", "5432", "10.44.0.12").await;
    let done = deploy(&s, id, COMMIT).await;
    refused(&s, &done, before).await;
    db::firewall::delete(rule).await.unwrap();
    let done = deploy(&s, id, COMMIT).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    let hosts = |params: &Value| {
        let env = params["environment"].as_str().unwrap().lines();
        let hosts = env.filter(|line| line.starts_with("DB_HOST") || line.starts_with("REPORTS_H"));
        hosts.map(str::to_owned).collect::<Vec<_>>()
    };
    let on_web = ["DB_HOST=10.253.0.1", "REPORTS_HOST=10.44.0.12"];
    let on_worker = ["DB_HOST=10.44.0.11", "REPORTS_HOST=10.44.0.12"];
    let web = sent(action::INSTANCE_SPLIT_WEB_DEPLOY, "web");
    let worker = sent(action::INSTANCE_SPLIT_WORKER_PREPARE, "worker");
    assert_eq!(web["access"]["endpoints"], web_access);
    assert_eq!(worker["access"]["endpoints"], worker_access);
    assert_eq!(
        (hosts(&web), hosts(&worker)),
        (
            on_web.map(str::to_owned).into(),
            on_worker.map(str::to_owned).into()
        )
    );

    // A later sync and a detach find each side with what it has.
    let op = operations::record("web", "proof.sync", json!({})).await;
    let ran = operations::run_and_wait(&s, op.unwrap(), move |state| {
        operations::production::sync_environment(state, id)
    });
    assert_eq!(ran.await.unwrap().status, db::Status::Succeeded);
    let synced = action::INSTANCE_RELEASE_ENVIRONMENT;
    assert_eq!(hosts(&sent(synced, "web")), on_web);
    assert_eq!(hosts(&sent(synced, "worker")), on_worker);
    let path = format!("/api/v1/instances/{id}/database-connections/shop");
    let (status, res) = call(&s, Method::DELETE, &path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    for (node, host) in [("web", "10.253.0.1"), ("worker", "10.44.0.11")] {
        let removed = sent(attached, node)["environment"]["remove"].take();
        let line = operations::attach::fingerprint("DB_HOST", host);
        let gone = json!({"key": "DB_HOST", "fingerprint": line});
        assert!(removed.as_array().unwrap().contains(&gone), "{node}");
    }
}

/// Another Cluster has a server at the same LAN address and port, on a node without strict access, and the Instance even
/// attaches that server, over WireGuard. The service is the Process in the Instance's own Cluster, whose node denies it.
#[laravel::test(app = app)]
async fn a_deploy_judges_a_service_at_a_shared_lan_address_on_its_own_node(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let now = Utc::now();
    same_lan_twice().await;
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
    instance_on("web", "shop", "laravel-app", "active").await;
    let op = operations::record("web", "proof.path", json!({})).await;
    let ran = operations::run_and_wait(&s, op.unwrap(), move |state| async move {
        let open = async |port: u16| {
            let access = json!({"endpoints": [{"address": "10.44.0.10", "port": port}]});
            let side = operations::instances::Side {
                node: "web",
                access: &access,
                owners: Vec::new(),
            };
            operations::instances::open_paths(&state, &[side]).await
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
