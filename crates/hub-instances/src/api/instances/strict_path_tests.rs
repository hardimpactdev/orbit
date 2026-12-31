//! Services on a node with strict access: its firewall opens the path before a create, a deploy, a release or an attachment sends its
//! order.

use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_hub_core::firewall::exposures::{Reason, Records, refresh};
use orbit_hub_core::firewall::{fake, paths, snapshot};
use orbit_proto::action;
use orbit_proto::firewall::Snapshot;
use orbit_proto::firewall::exposure::{Access, Source};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::api::instances::tests::instance_on;
use crate::api::tests::{TestState, call, finished, state};
use crate::bus::{Bus, fake::Agent, fake::Run};
use crate::db::{self, databases as ddb, held_paths, instances as idb, node_services as nsdb};
use crate::locks::{Key, ResourceKind};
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
pub(super) async fn database(
    slug: &str,
    node: &str,
    port: i64,
    address: &str,
    lan: Option<&str>,
) -> i64 {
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

pub(super) async fn deny_on(s: &TestState, node: &str, port: &str, source: &str) -> i64 {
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
pub(super) fn admitted(s: &TestState) -> Vec<String> {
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

/// What becomes of `data` while a job of another node takes its time after the job was let through on legacy access.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Meanwhile {
    /// A strict switch is confirmed.
    Strict,
    /// A strict switch is put back.
    PutBack,
    /// A strict switch waits behind another sender when the job goes on, and is confirmed then.
    Queued,
}
use Meanwhile::{PutBack, Queued, Strict};

/// Runs `job`, holds its first receipt of `slow`, has `data` switched `meanwhile`, and lets the job go on. It must send nothing of
/// `writes` before the switch is over. Answers the job's Operation.
async fn overtaken(
    s: &TestState,
    (slow, writes): (&str, &str),
    meanwhile: Meanwhile,
    job: impl Future<Output = Value>,
) -> Value {
    let agent = s.bus.agent().unwrap().clone();
    settled(s).await;
    agent.firewall("data", |f| {
        f.reverts = (meanwhile == PutBack).then_some(("firewall.unconfirmed", "no answer"));
    });
    let sent = || positions(s, writes).len();
    let before = sent();
    agent.hold_kind(slow);
    let watches = async {
        agent.wait_for_held_receipt().await;
        assert!(!db::firewall::becomes_strict("data").await.unwrap());
        assert_eq!(sent(), before, "{slow} comes first");
        if meanwhile == Queued {
            let (busy, switch) = queued(s).await;
            agent.hold(false);
            release_but(s, "none");
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert_eq!(
                sent(),
                before,
                "{writes} went out while the switch was queued"
            );
            drop(busy);
            let limit = Duration::from_secs(10);
            let ended = operations::wait_settled(s, switch.id, limit).await;
            assert!(ended.is_ok_and(|ended| ended.status == db::Status::Succeeded));
        } else {
            let ended = switch_ends(s, Access::Strict).await;
            let confirmed = ended.status == db::Status::Succeeded;
            assert_eq!(confirmed, meanwhile == Strict, "{ended:?}");
            assert_eq!(sent(), before);
            agent.hold(false);
            release_but(s, "none");
        }
    };
    tokio::join!(job, watches).0
}

/// Somebody asks for strict access to `data` while another sender has its turn: the switch waits until that one is gone.
async fn queued(s: &TestState) -> (impl Sized, db::Operation) {
    let turn = Key::new(ResourceKind::FirewallSend, "data");
    let busy = s.locks.claim([turn], None).await.unwrap();
    let switch = snapshot::switch::request(s, "data", Access::Strict).await;
    (busy, switch.unwrap().unwrap())
}

/// Runs `job`, holds its first receipt of `slow`, and queues a strict switch of `data` that nothing ends before the job does. Answers
/// the job's Operation.
async fn outwaited(s: &TestState, slow: &str, job: impl Future<Output = Value>) -> Value {
    let agent = s.bus.agent().unwrap().clone();
    settled(s).await;
    agent.hold_kind(slow);
    let queues = async {
        agent.wait_for_held_receipt().await;
        let (busy, switch) = queued(s).await;
        agent.hold(false);
        release_but(s, "none");
        (busy, switch)
    };
    let job = async { tokio::time::timeout(Duration::from_secs(20), job).await };
    let (done, (busy, switch)) = tokio::join!(job, queues);
    let done = done.expect("the job ends before the switch");
    assert!(db::firewall::becomes_strict("data").await.unwrap());
    drop(busy);
    let ended = operations::wait_settled(s, switch.id, Duration::from_secs(10)).await;
    assert!(ended.is_ok_and(|ended| ended.status == db::Status::Succeeded));
    done
}

/// The phases of the worker's cutover orders after the first `before` orders.
fn phases(s: &TestState, before: usize) -> Vec<String> {
    let runs = runs(s).split_off(before).into_iter();
    let cutovers = runs.filter(|run| run.kind == action::INSTANCE_SPLIT_WORKER_CUTOVER);
    let phases = cutovers.map(|run| run.params["phase"].as_str().unwrap().to_owned());
    phases.collect()
}

/// Runs the durable `kind` with `input` on `web` until its Hub `stops`, which drops the job where it is.
async fn until(s: &TestState, stops: &Arc<Notify>, kind: &str, input: Value) -> db::Operation {
    let op = operations::record("web", kind, input).await.unwrap();
    let job = operations::resumable(s, &op).unwrap();
    let stops = Arc::clone(stops);
    operations::run(s, op.clone(), |_| async move {
        tokio::select! {
            done = job => done,
            () = stops.notified() => std::future::pending().await,
        }
    });
    op
}

/// The Hub `stops`, and starts again.
async fn restarted(s: &TestState, stops: &Notify) -> crate::AppState {
    stops.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let hub = crate::AppState {
        locks: crate::locks::Locks::default(),
        operation_runs: Default::default(),
        ..crate::AppState::clone(s)
    };
    let resumed = operations::resume(&hub, |s, op| {
        if op.kind == "firewall.access" {
            let job: operations::Job = Box::pin(snapshot::switch::resume(s.clone(), op.clone()));
            return Some(job.into());
        }
        operations::resumable(s, op).map(Into::into)
    });
    resumed.await.unwrap();
    hub
}

/// `data` is legacy again, without the rule.
async fn back_to_legacy(s: &TestState, rule: Option<i64>) {
    if let Some(rule) = rule {
        allow(s, rule).await;
    }
    settled(s).await;
    let back = switch_ends(s, Access::Legacy).await;
    assert_eq!(back.status, db::Status::Succeeded, "{back:?}");
    settled(s).await;
}

/// The capacity of the release's node is read after its paths were open. A release that has yet to go out waits for a switch that is
/// recorded by then, and goes by the table that one which ended left.
#[laravel::test(app = app)]
async fn a_first_production_deploy_goes_by_a_switch_during_its_capacity_read(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let id = production("shop", None).await;
    attach_service(id, "10.44.0.10", 8080).await;
    let writes = (action::INSTANCE_CAPACITY_READ, action::INSTANCE_DEPLOY);
    for meanwhile in [Strict, PutBack, Queued] {
        let rule = deny(&s, "8080", "10.44.0.11").await;
        let done = overtaken(&s, writes, meanwhile, deploy(&s, id, COMMIT)).await;
        assert_eq!(done["error_code"], paths::NOT_OPEN, "{meanwhile:?}: {done}");
        assert_eq!(
            positions(&s, action::INSTANCE_DEPLOY).len(),
            0,
            "{meanwhile:?}"
        );
        assert_eq!(held_paths::list().await.unwrap(), []);
        back_to_legacy(&s, Some(rule)).await;
    }
    for (commit, meanwhile) in [(COMMIT, Strict), (NEXT, Queued)] {
        let done = overtaken(&s, writes, meanwhile, deploy(&s, id, commit)).await;
        assert_eq!(done["status"], "succeeded", "{meanwhile:?}: {done}");
        assert_eq!(admitted(&s), ["10.44.0.11"]);
        back_to_legacy(&s, None).await;
    }
    assert_eq!(positions(&s, action::INSTANCE_DEPLOY).len(), 2);
}

/// The worker builds the release for minutes before the web node gets it. Neither side gets the release by a table that is gone.
#[laravel::test(app = app)]
async fn a_split_release_goes_by_a_switch_before_each_of_its_sides(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let id = production("shop", Some("worker")).await;
    attach_service(id, "10.44.0.10", 8080).await;
    let (prepare, web) = (
        action::INSTANCE_SPLIT_WORKER_PREPARE,
        action::INSTANCE_SPLIT_WEB_DEPLOY,
    );
    let rule = deny(&s, "8080", "10.44.0.12").await;
    let read = (action::INSTANCE_CAPACITY_READ, prepare);
    let done = overtaken(&s, read, Strict, deploy(&s, id, COMMIT)).await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(
        (positions(&s, prepare), positions(&s, web)),
        (vec![], vec![])
    );
    back_to_legacy(&s, Some(rule)).await;

    let rule = deny(&s, "8080", "10.44.0.11").await;
    let done = overtaken(&s, (prepare, web), Strict, deploy(&s, id, COMMIT)).await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(
        (positions(&s, prepare).len(), positions(&s, web)),
        (1, vec![])
    );
    // The worker gives its candidate up.
    let aborts = runs(&s)
        .into_iter()
        .filter(|run| run.node == "worker" && run.params["phase"] == json!("abort_candidate"));
    assert_eq!(aborts.count(), 1);
    back_to_legacy(&s, Some(rule)).await;

    let done = overtaken(&s, (prepare, web), Queued, deploy(&s, id, COMMIT)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(admitted(&s), BOTH);
}

/// The live worker works on until its successor may go on: it stops for a release that nothing is in the way of any more.
#[laravel::test(app = app)]
async fn a_split_release_leaves_the_live_worker_at_work_until_the_switch_is_over(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let id = production("shop", Some("worker")).await;
    attach_service(id, "10.44.0.10", 8080).await;
    let done = deploy(&s, id, COMMIT).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let prepare = action::INSTANCE_SPLIT_WORKER_PREPARE;
    let writes = (prepare, action::INSTANCE_SPLIT_WORKER_CUTOVER);
    for meanwhile in [Strict, PutBack, Queued] {
        let rule = deny(&s, "8080", "10.44.0.11").await;
        let before = runs(&s).len();
        let done = overtaken(&s, writes, meanwhile, deploy(&s, id, NEXT)).await;
        assert_eq!(done["error_code"], paths::NOT_OPEN, "{meanwhile:?}: {done}");
        // The candidate goes. Nobody stopped the live worker.
        assert_eq!(phases(&s, before), ["abort_candidate"], "{meanwhile:?}");
        assert_eq!(positions(&s, action::INSTANCE_SPLIT_WEB_DEPLOY).len(), 1);
        back_to_legacy(&s, Some(rule)).await;
    }
    let before = runs(&s).len();
    let done = overtaken(&s, writes, Queued, deploy(&s, id, NEXT)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let cutover = ["quiesce_previous", "activate_candidate"];
    assert_eq!(phases(&s, before), cutover);
}

/// Somebody asks for strict access once the live worker has stopped. The web side still goes by that switch, for a release and for a
/// rollback, and a switch that does not end brings the live worker back to its work.
#[laravel::test(app = app)]
async fn a_stopped_worker_does_not_wait_for_a_switch_forever(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let id = production("shop", Some("worker")).await;
    attach_service(id, "10.44.0.10", 8080).await;
    for commit in [COMMIT, NEXT] {
        let done = deploy(&s, id, commit).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    let (cutover, web) = (
        action::INSTANCE_SPLIT_WORKER_CUTOVER,
        action::INSTANCE_SPLIT_WEB_DEPLOY,
    );
    let sent = positions(&s, web).len();
    let path = format!("/api/v1/instances/{id}/rollback");
    for (rolls_back, stopped) in [(false, "quiesce_previous"), (true, "rollback_prepare")] {
        let job = async || {
            if rolls_back {
                operate(&s, &path, json!({})).await
            } else {
                deploy(&s, id, &"5".repeat(40)).await
            }
        };
        let rule = deny(&s, "8080", "10.44.0.11").await;
        for meanwhile in [Strict, PutBack, Queued] {
            let before = runs(&s).len();
            let done = overtaken(&s, (cutover, web), meanwhile, job()).await;
            assert_eq!(done["error_code"], paths::NOT_OPEN, "{meanwhile:?}: {done}");
            assert_eq!(phases(&s, before), [stopped, "abort_candidate"]);
            back_to_legacy(&s, None).await;
        }
        allow(&s, rule).await;
        let before = runs(&s).len();
        let done = outwaited(&s, cutover, job()).await;
        assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
        assert_eq!(phases(&s, before), [stopped, "abort_candidate"]);
        assert_eq!(positions(&s, web).len(), sent);
        back_to_legacy(&s, None).await;
    }
    let done = overtaken(&s, (cutover, web), Queued, deploy(&s, id, &"5".repeat(40))).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// The Hub restarts while a release waits between its two sides, for a strict switch that came during the worker's order `slow` and is
/// still queued or `is_out`. The first is over then and leaves the former table, and the other one is confirmed. What the worker did
/// stays done, and the web side goes by the table that came of it.
async fn a_split_release_restarts(app: Application, slow: &str, is_out: bool, denied: bool) {
    let s = state(&app).await;
    switchable(&s).await;
    let id = production("shop", Some("worker")).await;
    attach_service(id, "10.44.0.10", 8080).await;
    let agent = s.bus.agent().unwrap().clone();
    let (prepare, web) = (
        action::INSTANCE_SPLIT_WORKER_PREPARE,
        action::INSTANCE_SPLIT_WEB_DEPLOY,
    );
    let live = deploy(&s, id, COMMIT).await;
    assert_eq!(live["status"], "succeeded", "{live}");
    if denied {
        deny(&s, "8080", "10.44.0.11").await;
    }
    settled(&s).await;
    let before = runs(&s).len();
    let count = |kind: &str| {
        let runs = runs(&s).split_off(before);
        runs.iter().filter(|run| run.kind == kind).count()
    };
    agent.hold_kind(slow);
    let stops = Arc::new(Notify::new());
    let input = json!({"instance_id": id, "commit": NEXT, "origin": "manual"});
    let op = until(&s, &stops, operations::kinds::instances::DEPLOY, input).await;
    agent.wait_for_held_receipt().await;
    let _turn = if is_out {
        agent.hold_kind(action::FIREWALL_APPLY);
        let switch = snapshot::switch::request(&s, "data", Access::Strict).await;
        switch.unwrap().unwrap();
        agent.wait_for_held_receipt().await;
        let order = runs(&s).into_iter().rfind(|run| run.kind == slow);
        assert!(s.bus.release_order(&order.unwrap().order));
        None
    } else {
        let (turn, _) = queued(&s).await;
        agent.hold(false);
        release_but(&s, "none");
        Some(turn)
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!((count(prepare), count(web)), (1, 0));
    let mut worker = Vec::new();
    if slow != prepare {
        worker.push("quiesce_previous");
    }
    assert_eq!(phases(&s, before), worker);

    agent.hold(false);
    agent.drain_pending();
    let hub = restarted(&s, &stops).await;
    settled_report(&hub).await;
    let Ok(done) = operations::wait_settled(&hub, op.id, Duration::from_secs(15)).await else {
        panic!("the release is still open");
    };
    let access = db::get_node("data").await.unwrap().unwrap();
    assert_eq!(access.firewall.access == Access::Strict, is_out);
    assert_eq!(count(prepare), 1);
    if denied {
        let refused = Some(paths::NOT_OPEN);
        assert_eq!(done.error_code.as_deref(), refused, "{done:?}");
        assert_eq!(count(web), 0);
        worker.push("abort_candidate");
        assert_eq!(phases(&s, before), worker);
    } else {
        assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
        assert_eq!(count(web), 1);
    }
}

#[laravel::test(app = app)]
async fn a_restarted_split_release_goes_by_the_deny_of_the_table_that_stayed(app: Application) {
    a_split_release_restarts(app, action::INSTANCE_SPLIT_WORKER_PREPARE, false, true).await;
}

#[laravel::test(app = app)]
async fn a_restart_with_a_stopped_worker_goes_by_that_deny_too(app: Application) {
    a_split_release_restarts(app, action::INSTANCE_SPLIT_WORKER_CUTOVER, false, true).await;
}

#[laravel::test(app = app)]
async fn a_restarted_split_release_goes_by_the_deny_of_the_strict_table(app: Application) {
    a_split_release_restarts(app, action::INSTANCE_SPLIT_WORKER_PREPARE, true, true).await;
}

#[laravel::test(app = app)]
async fn a_restarted_split_release_goes_on_by_the_table_that_stayed(app: Application) {
    a_split_release_restarts(app, action::INSTANCE_SPLIT_WORKER_PREPARE, false, false).await;
}

#[laravel::test(app = app)]
async fn a_restarted_split_release_goes_on_by_the_strict_table(app: Application) {
    a_split_release_restarts(app, action::INSTANCE_SPLIT_WORKER_PREPARE, true, false).await;
}

fn moving_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(super::lifecycle_tests::production_transfer_answer);
        s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

fn split_moving_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(super::lifecycle_tests::split_transfer_answer);
        s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// An Instance on `web` that attaches a service on `data` and can move to `other`.
async fn movable(s: &TestState, role: &str) -> i64 {
    switchable(s).await;
    for node in ["web", "worker", "other"] {
        let active = db::set_role(node, role, "active", Utc::now());
        active.await.unwrap();
    }
    let id = if role == "app-prod" {
        super::lifecycle_tests::production_on("web", "shop").await
    } else {
        instance_on("web", "shop", "laravel-app", "active").await
    };
    attach_service(id, "10.44.0.10", 8080).await;
    id
}

async fn transfer(s: &TestState, id: i64, to: &str) -> Value {
    let path = format!("/api/v1/instances/{id}/transfer");
    operate(s, &path, json!({"node": to})).await
}

/// Where `id` is, and the orders about it that each of the nodes got after the first `before` ones, without questions to them.
async fn moves(s: &TestState, id: i64, before: usize) -> (String, Vec<(String, String)>) {
    let moves = [
        action::INSTANCE_TRANSFER_EXPORT,
        action::INSTANCE_TRANSFER_IMPORT,
        action::INSTANCE_TRANSFER_RESTORE,
        action::INSTANCE_CONNECTION_ENVIRONMENT,
        action::INSTANCE_WAKE,
        action::INSTANCE_DESTROY,
    ];
    let runs = runs(s).split_off(before).into_iter();
    let runs = runs.filter(|run| moves.contains(&run.kind.as_str()));
    let node = idb::get(id).await.unwrap().unwrap().node;
    (node, runs.map(|run| (run.node, run.kind)).collect())
}

/// The source came back as it was, and the destination got nothing at all.
async fn put_back(s: &TestState, id: i64, before: usize, done: &Value) {
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    let (node, mut moves) = moves(s, id, before).await;
    // A development Instance is restored asleep.
    moves.retain(|(node, kind)| (node.as_str(), kind.as_str()) != ("web", action::INSTANCE_WAKE));
    let source = |kind: &str| ("web".to_owned(), kind.to_owned());
    let expected = [
        source(action::INSTANCE_TRANSFER_EXPORT),
        source(action::INSTANCE_TRANSFER_RESTORE),
    ];
    assert_eq!((node.as_str(), &*moves), ("web", &expected[..]));
    assert_eq!(held_paths::list().await.unwrap(), []);
}

/// The import starts what the Instance runs, with its attachments. So it is the last order that a switch can still hold up or stop:
/// one of the source's exports comes back, and what the destination wrote since is never thrown away for a rule.
async fn moves_by_a_switch(s: &TestState, id: i64) {
    let (export, import) = (
        action::INSTANCE_TRANSFER_EXPORT,
        action::INSTANCE_TRANSFER_IMPORT,
    );
    for meanwhile in [Strict, PutBack, Queued] {
        let rule = deny(s, "8080", "10.44.0.13").await;
        let before = runs(s).len();
        let done = overtaken(s, (export, import), meanwhile, transfer(s, id, "other")).await;
        put_back(s, id, before, &done).await;
        back_to_legacy(s, Some(rule)).await;
    }
    // The source is down, so it does not wait for a switch that does not end.
    let before = runs(s).len();
    let done = outwaited(s, export, transfer(s, id, "other")).await;
    put_back(s, id, before, &done).await;
    back_to_legacy(s, None).await;

    let done = overtaken(s, (export, import), Queued, transfer(s, id, "other")).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(moves(s, id, 0).await.0, "other");
    back_to_legacy(s, None).await;

    // Back again. The destination may have written by now.
    let restore = action::INSTANCE_TRANSFER_RESTORE;
    for (meanwhile, to, address) in [
        (Strict, "web", "10.44.0.11"),
        (PutBack, "other", "10.44.0.13"),
        (Queued, "web", "10.44.0.11"),
    ] {
        let rule = deny(s, "8080", address).await;
        let before = runs(s).len();
        let done = overtaken(s, (import, restore), meanwhile, transfer(s, id, to)).await;
        assert_eq!(done["status"], "succeeded", "{meanwhile:?}: {done}");
        let (node, moves) = moves(s, id, before).await;
        assert_eq!(node, to);
        let destroyed = moves.iter().filter(|(_, k)| k == action::INSTANCE_DESTROY);
        assert!(destroyed.clone().all(|(node, _)| node != to), "{moves:?}");
        back_to_legacy(s, Some(rule)).await;
    }
}

#[laravel::test(app = moving_app)]
async fn a_production_transfer_goes_by_a_switch_before_its_import(app: Application) {
    let s = state(&app).await;
    let id = movable(&s, "app-prod").await;
    moves_by_a_switch(&s, id).await;
}

#[laravel::test(app = moving_app)]
async fn a_development_transfer_goes_by_a_switch_before_its_import(app: Application) {
    let s = state(&app).await;
    let id = movable(&s, "app-dev").await;
    moves_by_a_switch(&s, id).await;
}

/// The retained worker keeps its services at the source until the destination may import, and works again when it may not.
#[laravel::test(app = split_moving_app)]
async fn a_split_transfer_goes_by_a_switch_before_the_worker_turns_to_the_destination(
    app: Application,
) {
    let s = state(&app).await;
    let id = movable(&s, "app-prod").await;
    idb::set_worker_node(id, Some("worker"), Utc::now())
        .await
        .unwrap();
    let writes = (
        action::INSTANCE_TRANSFER_EXPORT,
        action::INSTANCE_TRANSFER_IMPORT,
    );
    for meanwhile in [Strict, PutBack, Queued] {
        let rule = deny(&s, "8080", "10.44.0.13").await;
        let before = runs(&s).len();
        let done = overtaken(&s, writes, meanwhile, transfer(&s, id, "other")).await;
        put_back(&s, id, before, &done).await;
        assert_eq!(
            phases(&s, before),
            ["quiesce_previous", "restore_quiesced"],
            "{meanwhile:?}"
        );
        back_to_legacy(&s, Some(rule)).await;
    }
    // The worker has stopped before the source does.
    let before = runs(&s).len();
    let cutover = action::INSTANCE_SPLIT_WORKER_CUTOVER;
    let done = outwaited(&s, cutover, transfer(&s, id, "other")).await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(phases(&s, before), ["quiesce_previous", "restore_quiesced"]);
    assert_eq!(
        positions(&s, action::INSTANCE_TRANSFER_EXPORT).len(),
        3,
        "nothing is exported"
    );
    back_to_legacy(&s, None).await;
    let done = overtaken(&s, writes, Queued, transfer(&s, id, "other")).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// The Hub restarts while a transfer waits before its import.
async fn a_transfer_restarts(app: Application, denied: bool) {
    let s = state(&app).await;
    let id = movable(&s, "app-prod").await;
    let agent = s.bus.agent().unwrap().clone();
    if denied {
        deny(&s, "8080", "10.44.0.13").await;
    }
    settled(&s).await;
    let before = runs(&s).len();
    agent.hold_kind(action::INSTANCE_TRANSFER_EXPORT);
    let stops = Arc::new(Notify::new());
    let instance = idb::get(id).await.unwrap().unwrap();
    let plan = super::transfer::production_plan(&s, &instance, "other", None).await;
    let plan = plan.unwrap();
    let op = until(
        &s,
        &stops,
        operations::kinds::INSTANCE_TRANSFER,
        plan.input(),
    )
    .await;
    agent.wait_for_held_receipt().await;
    let (_turn, _) = queued(&s).await;
    agent.hold(false);
    release_but(&s, "none");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let hub = restarted(&s, &stops).await;
    let Ok(op) = operations::wait_settled(&hub, op.id, Duration::from_secs(15)).await else {
        panic!("the transfer is still open");
    };
    if denied {
        put_back(&s, id, before, &json!({"error_code": op.error_code})).await;
    } else {
        assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
        assert_eq!(moves(&s, id, before).await.0, "other");
    }
}

#[laravel::test(app = moving_app)]
async fn a_restarted_transfer_goes_by_the_deny_of_the_table_that_stayed(app: Application) {
    a_transfer_restarts(app, true).await;
}

#[laravel::test(app = moving_app)]
async fn a_restarted_transfer_goes_on_by_the_table_that_stayed(app: Application) {
    a_transfer_restarts(app, false).await;
}

/// A default that sleeps wakes first, which takes its time as well.
#[laravel::test(app = app)]
async fn a_development_deploy_goes_by_a_switch_while_it_wakes(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    attach_service(id, "10.44.0.10", 8080).await;
    let asleep = async || {
        idb::set_power(id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
    };
    let writes = (action::INSTANCE_WAKE, action::INSTANCE_DEPLOY);
    let rule = deny(&s, "8080", "10.44.0.11").await;
    asleep().await;
    let done = overtaken(&s, writes, Strict, deploy(&s, id, COMMIT)).await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(positions(&s, action::INSTANCE_DEPLOY).len(), 0);
    // The release that serves is as it was, so nobody wonders which listener it has.
    let doubts = db::websockets::unresolved_listeners().await.unwrap();
    assert_eq!(doubts, []);
    back_to_legacy(&s, Some(rule)).await;
    asleep().await;
    let done = overtaken(&s, writes, Queued, deploy(&s, id, COMMIT)).await;
    assert_eq!(done["status"], "succeeded", "{done}");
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

/// How a side fails `instance.connection_environment`.
#[derive(Clone, Copy, PartialEq)]
enum Fails {
    /// Before it wrote anything, as its receipt says. The code says nothing about that.
    Unwritten,
    /// After it may have written.
    Late,
    /// As the release before this one: it takes no key twice, says nothing about the write, and wrote nothing then.
    Earlier,
}
use Fails::{Earlier, Late, Unwritten};

/// What the agent before this release refused, before it looked at a container.
fn names_a_key_twice(params: &Value) -> bool {
    let edit = &params["environment"];
    let lines = [&edit["set"], &edit["remove"]];
    let lines = lines.iter().flat_map(|list| list.as_array().unwrap());
    let mut seen = std::collections::BTreeSet::new();
    lines
        .map(|line| line["key"].to_string())
        .any(|key| !seen.insert(key))
}

/// What the web and the worker side of the test `N` do.
static SIDES: [std::sync::Mutex<[Option<Fails>; 2]>; 12] =
    [const { std::sync::Mutex::new([None, None]) }; 12];

fn fails<const N: usize>(web: Option<Fails>, worker: Option<Fails>) {
    *SIDES[N].lock().unwrap() = [web, worker];
}

/// Every node carries out an attachment change, but for the sides that [`fails`] names.
fn attaching_app<const N: usize>() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| {
            let side = usize::from(params["role"] == "worker");
            let fails = SIDES[N].lock().unwrap()[side];
            let fails = fails.filter(|_| kind == action::INSTANCE_CONNECTION_ENVIRONMENT);
            match fails.filter(|fails| *fails != Earlier || names_a_key_twice(params)) {
                Some(fails) => {
                    let error = orbit_proto::ActionError::from("refused by the test".to_owned());
                    let member = orbit_proto::instance::ENVIRONMENT_WRITTEN;
                    Err(match fails {
                        Unwritten => error.with_details(json!({member: false})),
                        Late | Earlier => error,
                    })
                }
                None => {
                    Ok(json!({"environment": {"status": "changed"}, "access": {"changed": true}}))
                }
            }
        });
        s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// The database `shop` on the strict node `data`, and an Instance with its web side on `web` and its workers on `worker`.
async fn split_fleet(s: &TestState) -> i64 {
    fleet(s, true).await;
    database("shop", "data", 5432, "10.44.0.10", None).await;
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    idb::set_worker_node(id, Some("worker"), Utc::now())
        .await
        .unwrap();
    id
}

const BOTH: [&str; 2] = ["10.44.0.11", "10.44.0.12"];

/// Attaches or detaches `what`, such as `database-connections/shop`.
async fn change(s: &TestState, method: Method, id: i64, what: &str, body: Value) -> Value {
    let uri = format!("/api/v1/instances/{id}/{what}");
    let body = (!body.is_null()).then_some(body);
    let (status, res) = call(s, method, &uri, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(s, res["data"]["id"].as_str().unwrap()).await
}

const SHOP: &str = "database-connections/shop";

async fn attach(s: &TestState, id: i64) -> Value {
    change(s, Method::PUT, id, SHOP, Value::Null).await
}

async fn detach(s: &TestState, id: i64) -> Value {
    change(s, Method::DELETE, id, SHOP, Value::Null).await
}

/// Whether a snapshot of `data` opens a path for an attachment that failed on its way.
async fn unfinished(s: &TestState) -> bool {
    let records = Records::load(s, None).await.unwrap();
    let derived = records.derive(records.node("data").unwrap());
    let mut reasons = derived.exposures.iter().flat_map(|e| &e.reasons);
    reasons.any(|reason| matches!(reason, Reason::Unfinished(_)))
}

/// Where the orders that change an environment stand.
fn written(s: &TestState) -> Vec<usize> {
    positions(s, action::INSTANCE_CONNECTION_ENVIRONMENT)
}

/// The operator rules, which no attachment changes.
async fn rules() -> usize {
    db::firewall::list(None).await.unwrap().len()
}

#[laravel::test(app = attaching_app::<0>)]
async fn attach_opens_the_path_before_writing_the_environment(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    let opened = positions(&s, action::FIREWALL_APPLY).len();
    let done = attach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    // Both sides of the Instance, before either of them gets any order. The node that has nothing to do with it stays out.
    let applied = positions(&s, action::FIREWALL_APPLY);
    assert!(applied.len() > opened && written(&s).len() == 2);
    assert!(applied.last() < to_consumers(&s).first(), "{:?}", runs(&s));
    let last = &runs(&s)[*applied.last().unwrap()].params["snapshot"];
    let last: Snapshot = serde_json::from_value(last.clone()).unwrap();
    let ports: Vec<_> = last.exposures.iter().map(|e| e.port.get()).collect();
    assert_eq!(
        (admitted(&s), ports),
        (BOTH.map(str::to_owned).into(), vec![5432])
    );

    // The attachment itself keeps the path now, until its last user is gone.
    assert_eq!(held_paths::list().await.unwrap(), []);
    let other = instance_on("web", "blog", "laravel-app", "active").await;
    let done = attach(&s, other).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!(admitted(&s), BOTH);
    let done = detach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!(admitted(&s), BOTH[..1]);
    let done = detach(&s, other).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!((admitted(&s), rules().await), (Vec::new(), 0));
    assert!(held(&s).unwrap().exposures.is_empty());
}

#[laravel::test(app = attaching_app::<0>)]
async fn attach_fails_with_a_code_when_the_strict_node_does_not_apply(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    let agent = s.bus.agent().unwrap();
    let refuse = async || {
        let done = attach(&s, id).await;
        refused(&s, &done, 0).await;
        assert!(held_paths::unfinished(id).await.unwrap().is_empty());
        assert_eq!(ddb::targets(id).await.unwrap(), []);
    };
    agent.firewall("data", |f| f.fails = Some("firewall.apply_failed"));
    refuse().await;
    agent.firewall("data", |f| f.fails = None);
    s.presence.forget("data");
    refuse().await;

    // Back online, the node gets nothing of either try. An operator's deny for one side stops both.
    back("data").await;
    refresh(&s).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
    let rule = deny(&s, "5432", "10.44.0.12").await;
    refuse().await;
    allow(&s, rule).await;
    let done = attach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!(admitted(&s), BOTH);
}

/// The database is on the Instance's own node, which reaches it over the Instance bridge. Only the worker comes over the network.
#[laravel::test(app = attaching_app::<0>)]
async fn a_local_database_opens_nothing_and_its_worker_needs_a_path(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    let agent = s.bus.agent().unwrap();
    agent.keep_firewall("web", fake::Node::default());
    fake::announce_strict(&s, "web").await;
    refresh(&s).await;
    database("shop", "web", 5432, "10.44.0.11", None).await;
    let server = ddb::get_server("shop").await.unwrap().unwrap().id;
    let bridge = Some("10.253.0.1");
    ddb::set_server_active(server, "10.44.0.11", bridge, Utc::now())
        .await
        .unwrap();
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    let web = || agent.firewall("web", |f| f.held.clone()).unwrap();
    let before = web();
    let done = attach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!(web(), before);
    let done = detach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    idb::set_worker_node(id, Some("worker"), Utc::now())
        .await
        .unwrap();
    let rule = deny_on(&s, "web", "5432", "10.44.0.12").await;
    let before = written(&s).len();
    let done = attach(&s, id).await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(written(&s).len(), before);
    db::firewall::delete(rule).await.unwrap();
    let done = attach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let sets = web().source_sets;
    let users: Vec<_> = sets.iter().filter(|(name, _)| *name != "admin").collect();
    assert_eq!(users.len(), 1);
    assert_eq!(json!(users[0].1), json!(["10.44.0.12"]));
}

/// The environment of the worker names the private address of a server that the web side reaches over the bridge. After a failure the
/// detach finds the lines of each side, also once the server's node has another address.
#[laravel::test(app = attaching_app::<1>)]
async fn a_detach_finds_what_each_side_may_have_got(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    database("shop", "web", 5432, "10.44.0.11", None).await;
    let server = ddb::get_server("shop").await.unwrap().unwrap().id;
    let bridge = Some("10.253.0.1");
    ddb::set_server_active(server, "10.44.0.11", bridge, Utc::now())
        .await
        .unwrap();
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    idb::set_worker_node(id, Some("worker"), Utc::now())
        .await
        .unwrap();
    let mut files = Files::new("APP_NAME=Shop\n");
    fails::<1>(None, Some(Late));
    let done = attach(&s, id).await;
    assert_eq!(done["status"], "failed", "{done}");
    files.follow(&s, &[]);
    assert!(files.web.contains("DB_HOST=10.253.0.1\n"), "{files:?}");
    assert!(files.worker.contains("DB_HOST=10.44.0.11\n"), "{files:?}");
    ddb::set_server_active(server, "10.44.0.21", bridge, Utc::now())
        .await
        .unwrap();
    fails::<1>(None, None);
    let done = detach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    files.follow(&s, &[]);
    assert_eq!([&files.web, &files.worker], ["APP_NAME=Shop\n"; 2]);
}

/// Another Instance of the node has the service on record without an order, because nothing of it runs yet. That says nothing of
/// whether the service's node opened the way, so a running Instance waits for it.
#[laravel::test(app = attaching_app::<0>)]
async fn a_service_on_record_for_another_instance_is_still_confirmed(app: Application) {
    let s = state(&app).await;
    let live = split_fleet(&s).await;
    let mut services = Vec::new();
    for port in [8080, 8081, 8082] {
        services.push(service(&format!("10.44.0.10:{port}:80")).await);
    }
    let waiting = waiting_instance().await;
    let attach = async |id: i64, at: usize| node_service(&s, id, services[at], 8080 + at).await;
    for at in [1, 2] {
        let (status, res) = attach(live, at).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let attached = async || nsdb::list(live).await.unwrap();
    let kept = attached().await;
    assert_eq!(kept.len(), 2);

    s.presence.forget("data");
    let (status, res) = attach(waiting, 0).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    refresh(&s).await;
    let before = written(&s);
    let (status, res) = attach(live, 0).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
    assert_eq!(last_failure().await.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!((written(&s), attached().await), (before, kept.clone()));

    // A detach leaves the other service as it is and asks nothing of its node.
    let gone = format!("node-service-targets/{}", kept[0].id);
    let done = change(&s, Method::DELETE, live, &gone, Value::Null).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    // Back again it takes the revision, but a deny comes first. Without that the attachment goes through.
    back("data").await;
    refresh(&s).await;
    let rule = deny(&s, "8080", "10.44.0.11").await;
    let before = written(&s);
    let (status, res) = attach(live, 0).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
    assert_eq!(last_failure().await.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!((written(&s), attached().await.len()), (before, 1));
    assert_eq!(held_paths::list().await.unwrap(), []);
    allow(&s, rule).await;
    let (status, res) = attach(live, 0).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(attached().await.len(), 2);
}

/// The access on record of `data` with its last revision, and the same of the table that it holds.
async fn on_data(s: &TestState) -> [(Access, u64); 2] {
    let row = db::get_node("data").await.unwrap().unwrap().firewall;
    let table = held(s).unwrap();
    [
        (row.access, row.wanted.unwrap().revision),
        (table.access.unwrap_or_default(), table.revision),
    ]
}

/// Lets the held receipts go, except that of `order`. Answers whether that one is held.
fn release_but(s: &TestState, order: &str) -> bool {
    let agent = s.bus.agent().unwrap();
    let (mine, others): (Vec<_>, Vec<_>) = agent
        .drain_pending()
        .into_iter()
        .partition(|(_, receipt)| receipt.order == order);
    for (node, receipt) in others {
        assert!(s.bus.deliver_receipt(&node, receipt));
    }
    let is_held = !mine.is_empty();
    for (node, receipt) in mine {
        // It counts as delivered from here on, and the caller has looked before.
        assert!(s.bus.deliver_receipt(&node, receipt));
    }
    is_held
}

/// Lets the node's firewall orders end one by one, up to that of the switch `order`, and has `look` at the records while each of them is
/// out. Answers the legacy revision that the switch began from, by its own record.
async fn settles(s: &TestState, order: &str, look: impl AsyncFn()) -> u64 {
    let agent = s.bus.agent().unwrap();
    loop {
        agent.wait_for_held_receipt().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        look().await;
        let row = db::get_node("data").await.unwrap().unwrap().firewall;
        if release_but(s, order) {
            let switch = row.switch.unwrap();
            assert_eq!(
                (switch.order.as_str(), switch.former_access),
                (order, Access::Legacy)
            );
            // The node's own word as well, when it put the switch back: it never let go of that snapshot.
            let table = held(s).unwrap();
            if table.access != Some(Access::Strict) {
                assert_eq!(table.revision, switch.former.revision);
            }
            return switch.former.revision;
        }
    }
}

/// The node `data` is legacy, can be switched, and has said so.
async fn switchable(s: &TestState) {
    fleet(s, false).await;
    let agent = s.bus.agent().unwrap();
    agent.firewall("data", |f| f.tells_access = true);
    fake::announce_access(s, "data");
    settled(s).await;
}

/// `data` has what the Hub wants, and reports it.
async fn settled(s: &TestState) {
    snapshot::deliver(s, "data").await.unwrap();
    settled_report(s).await;
}

async fn settled_report(s: &crate::AppState) {
    let report = fake::report(s, "data");
    let reported = crate::presence::test_report(s, report, Utc::now()).await;
    reported.unwrap();
}

async fn switch_ends(s: &TestState, access: Access) -> db::Operation {
    let switch = snapshot::switch::request(s, "data", access).await;
    let limit = Duration::from_secs(10);
    let ended = operations::wait_settled(s, switch.unwrap().unwrap().id, limit).await;
    let Ok(ended) = ended else {
        panic!("the switch is still open");
    };
    ended
}

/// The switch comes to nothing, and the legacy table that the node keeps still has the operator's deny, which comes before all that
/// legacy access opens. The attachment waited for the switch, so it goes by that table and writes nothing.
#[laravel::test(app = attaching_app::<0>)]
async fn an_attachment_goes_by_the_denies_of_the_table_that_a_failed_switch_leaves(
    app: Application,
) {
    let s = state(&app).await;
    switchable(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    idb::set_worker_node(id, Some("worker"), Utc::now())
        .await
        .unwrap();
    let process = service("10.44.0.10:8080:80").await;
    // Of the two sides only the worker's is denied.
    let rule = deny(&s, "8080", "10.44.0.12").await;
    settled(&s).await;
    agent.firewall("data", |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"));
    });
    let environment = async || idb::get(id).await.unwrap().unwrap().environment;
    let (orders, stored) = (written(&s).len(), environment().await);
    let turn = Key::new(ResourceKind::FirewallSend, "data");
    let busy = s.locks.claim([turn], None).await.unwrap();
    let switch = snapshot::switch::request(&s, "data", Access::Strict).await;
    let switch = switch.unwrap().unwrap();
    let opens = async {
        while held_paths::list().await.unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(busy);
    };
    let ((status, res), ()) = tokio::join!(node_service(&s, id, process, 8080), opens);
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
    assert_eq!(last_failure().await.as_deref(), Some(paths::NOT_OPEN));
    let error = res["error"]["message"].as_str().unwrap();
    assert!(error.contains("denies 8080/tcp to 10.44.0.12"), "{error}");
    let ended = db::get_operation(switch.id).await.unwrap().unwrap();
    assert_eq!(ended.error_code.as_deref(), Some("firewall.unconfirmed"));
    assert_eq!((written(&s).len(), environment().await), (orders, stored));
    assert_eq!(nsdb::list(id).await.unwrap(), []);
    assert_eq!(held_paths::list().await.unwrap(), []);

    allow(&s, rule).await;
    let (status, res) = node_service(&s, id, process, 8080).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(written(&s).len(), orders + 2);
}

/// The service answers on the LAN alone. No legacy table opens a container's port there by itself, so after a failed switch only an
/// operator's allow lets the attachment write, whether anything of the Instance runs or not.
#[laravel::test(app = attaching_app::<0>)]
async fn a_failed_switch_leaves_a_service_on_the_lan_closed(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    agent.firewall("data", |f| {
        f.reverts = Some(("firewall.unconfirmed", "no answer"));
    });
    let running = instance_on("web", "shop", "laravel-app", "active").await;
    let waiting = waiting_instance().await;
    let process = service("192.168.6.10:8080:80").await;
    let attach = async |id: i64| {
        settled(&s).await;
        let turn = Key::new(ResourceKind::FirewallSend, "data");
        let busy = s.locks.claim([turn], None).await.unwrap();
        let switch = snapshot::switch::request(&s, "data", Access::Strict).await;
        let switch = switch.unwrap().unwrap();
        let opens = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(nsdb::list(id).await.unwrap(), []);
            drop(busy);
        };
        let (answer, ()) = tokio::join!(node_service(&s, id, process, 8080), opens);
        let ended = db::get_operation(switch.id).await.unwrap().unwrap();
        assert_eq!(ended.error_code.as_deref(), Some("firewall.unconfirmed"));
        answer
    };
    for id in [running, waiting] {
        let (status, res) = attach(id).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{id}: {res}");
        assert_eq!(last_failure().await.as_deref(), Some(paths::NOT_OPEN));
        assert_eq!(
            (written(&s), nsdb::list(id).await.unwrap()),
            (vec![], vec![])
        );
        assert_eq!(held_paths::list().await.unwrap(), []);
    }
    let allow = db::firewall::NewRule {
        node: "data",
        action: "allow",
        port: "8080",
        protocol: "tcp",
        source: "192.168.6.11",
        label: None,
    };
    db::firewall::insert(&allow, Utc::now()).await.unwrap();
    let hold = db::sql("UPDATE firewall_rules SET status = 'active', held = 1").unwrap();
    hold.statement().await.unwrap();
    for id in [running, waiting] {
        let (status, res) = attach(id).await;
        assert_eq!(status, StatusCode::OK, "{id}: {res}");
        assert_eq!(nsdb::list(id).await.unwrap().len(), 1);
    }
    assert_eq!(written(&s).len(), 1, "the running one alone");
}

/// The attachment was let through, and reads what the live worker exposes before it writes. Somebody asks for strict access in between.
#[laravel::test(app = attaching_app::<0>)]
async fn a_switch_recorded_after_the_admission_still_comes_before_the_first_write(
    app: Application,
) {
    let s = state(&app).await;
    switchable(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    idb::set_worker_node(id, Some("worker"), Utc::now())
        .await
        .unwrap();
    let release = idb::Release {
        container: Some("instance-1-222222222222"),
        address: Some("10.253.0.30"),
        live: Some(COMMIT),
        old: None,
        artifact: None,
    };
    idb::set_release(id, &release, Utc::now()).await.unwrap();
    let process = service("10.44.0.10:8080:80").await;
    agent.hold_kind(action::INSTANCE_RELEASE_READ);
    let watches = async {
        agent.wait_for_held_receipt().await;
        let row = db::get_node("data").await.unwrap().unwrap().firewall;
        assert_eq!((row.access, row.switch), (Access::Legacy, None));
        let turn = Key::new(ResourceKind::FirewallSend, "data");
        let busy = s.locks.claim([turn], None).await.unwrap();
        settled_report(&s).await;
        let switch = snapshot::switch::request(&s, "data", Access::Strict).await;
        let switch = switch.unwrap().unwrap();
        let order = format!("firewall-switch-{}", switch.id);
        agent.hold_kind(action::FIREWALL_APPLY);
        release_but(&s, "none");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(written(&s).len(), 0, "it wrote while the switch was queued");
        drop(busy);
        settles(&s, &order, async || {
            assert_eq!(written(&s).len(), 0, "it wrote during the switch");
        })
        .await;
        agent.hold(false);
        order
    };
    let ((status, res), order) = tokio::join!(node_service(&s, id, process, 8080), watches);
    assert_eq!(status, StatusCode::OK, "{res}");
    let switched = runs(&s).iter().position(|run| run.order == order).unwrap();
    assert!(written(&s).iter().all(|write| *write > switched));
    assert_eq!(written(&s).len(), 2);
    assert_eq!(
        on_data(&s).await.map(|(access, _)| access),
        [Access::Strict; 2]
    );
    assert_eq!(admitted(&s), BOTH);
}

/// A busy worker answers only after the service's node has ended a whole switch. No switch is on its way any more by then, and the
/// attachment was let through before it, so it goes by the table that is there now: strict or kept, with a deny for the worker or not.
#[laravel::test(app = attaching_app::<0>)]
async fn a_switch_that_ends_before_the_worker_answers_is_judged_before_the_first_write(
    app: Application,
) {
    let s = state(&app).await;
    switchable(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    idb::set_worker_node(id, Some("worker"), Utc::now())
        .await
        .unwrap();
    let release = idb::Release {
        container: Some("instance-1-222222222222"),
        address: Some("10.253.0.30"),
        live: Some(COMMIT),
        old: None,
        artifact: None,
    };
    idb::set_release(id, &release, Utc::now()).await.unwrap();
    for (round, (confirms, denied)) in [(true, true), (false, true), (false, false), (true, false)]
        .into_iter()
        .enumerate()
    {
        let why = format!("confirms: {confirms}, denied: {denied}");
        let port = 8080 + round;
        let process = service(&format!("10.44.0.10:{port}:80")).await;
        let rule = if denied {
            Some(deny(&s, &port.to_string(), "10.44.0.12").await)
        } else {
            None
        };
        settled(&s).await;
        agent.firewall("data", |f| {
            f.reverts = (!confirms).then_some(("firewall.unconfirmed", "no answer"));
        });
        let environment = async || idb::get(id).await.unwrap().unwrap().environment;
        let (writes, stored) = (written(&s).len(), environment().await);
        let targets = nsdb::list(id).await.unwrap();
        agent.hold_kind(action::INSTANCE_RELEASE_READ);
        let watches = async {
            agent.wait_for_held_receipt().await;
            assert!(!db::firewall::becomes_strict("data").await.unwrap());
            let switch = switch_ends(&s, Access::Strict).await;
            assert_eq!(
                switch.status == db::Status::Succeeded,
                confirms,
                "{switch:?}"
            );
            assert!(!db::firewall::becomes_strict("data").await.unwrap());
            assert_eq!(written(&s).len(), writes, "{why}");
            agent.hold(false);
            release_but(&s, "none");
        };
        let ((status, res), ()) = tokio::join!(node_service(&s, id, process, port), watches);
        if denied {
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{why}: {res}");
            assert_eq!(
                last_attachment().await.as_deref(),
                Some(paths::NOT_OPEN),
                "{why}"
            );
            assert_eq!((written(&s).len(), environment().await), (writes, stored));
            assert_eq!(nsdb::list(id).await.unwrap(), targets, "{why}");
        } else {
            assert_eq!(status, StatusCode::OK, "{why}: {res}");
            assert_eq!(written(&s).len(), writes + 2, "{why}");
            assert_eq!(nsdb::list(id).await.unwrap().len(), targets.len() + 1);
        }
        assert_eq!(held_paths::list().await.unwrap(), [], "{why}");
        let access = if confirms {
            Access::Strict
        } else {
            Access::Legacy
        };
        assert_eq!(on_data(&s).await.map(|(now, _)| now), [access; 2], "{why}");
        if let Some(rule) = rule {
            allow(&s, rule).await;
        }
        if confirms {
            settled(&s).await;
            let back = switch_ends(&s, Access::Legacy).await;
            assert_eq!(back.status, db::Status::Succeeded, "{back:?}");
        }
    }
}

/// How the last attachment of a service failed.
async fn last_attachment() -> Option<String> {
    let query = "SELECT error_code FROM operations WHERE kind = 'instance.node_service_attach' ORDER BY rowid DESC LIMIT 1";
    db::sql(query).unwrap().scalar().await.unwrap()
}

/// Another worker node before the first release makes a new consumer of every service that the Instance attaches already, and the
/// record alone declares its paths. No Operation can wait here, so the change is refused until the switch is over.
#[laravel::test(app = attaching_app::<0>)]
async fn a_worker_node_is_no_new_consumer_while_a_switch_is_on_its_way(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    for node in ["web", "worker"] {
        db::set_role(node, "app-prod", "active", Utc::now())
            .await
            .unwrap();
    }
    let attached = production("shop", None).await;
    attach_service(attached, "10.44.0.10", 8080).await;
    let bare = production("blog", None).await;
    settled(&s).await;
    let change = async |id: i64, worker: Value| {
        let path = format!("/api/v1/instances/{id}");
        let body = Some(json!({"worker_node": worker}));
        call(&s, Method::PATCH, &path, body).await
    };
    let turn = Key::new(ResourceKind::FirewallSend, "data");
    let busy = s.locks.claim([turn], None).await.unwrap();
    let switch = snapshot::switch::request(&s, "data", Access::Strict).await;
    let switch = switch.unwrap().unwrap();
    let (status, res) = change(attached, json!("worker")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "operation.target_busy");
    let worker = async |id: i64| idb::get(id).await.unwrap().unwrap().worker_node;
    assert_eq!(worker(attached).await, None);
    // It attaches nothing there, or takes a consumer away.
    let (status, res) = change(bare, json!("worker")).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (status, res) = change(attached, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    drop(busy);
    let limit = Duration::from_secs(10);
    let ended = operations::wait_settled(&s, switch.id, limit).await;
    assert!(ended.is_ok_and(|ended| ended.status == db::Status::Succeeded));
    let (status, res) = change(attached, json!("worker")).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(worker(attached).await.as_deref(), Some("worker"));
}

/// Nothing of the Instance runs, so attaching is one write of the Hub's records, which declares the path to its first release. While a
/// switch to strict access is on its way, that write waits and is judged as any other: by the table that came of the switch.
#[laravel::test(app = attaching_app::<0>)]
async fn an_attachment_before_the_first_release_waits_for_a_queued_strict_switch(app: Application) {
    let s = state(&app).await;
    switchable(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let id = waiting_instance().await;
    idb::set_worker_node(id, Some("worker"), Utc::now())
        .await
        .unwrap();
    // The database says itself what the node was when the target came.
    for statement in [
        "CREATE TABLE proof_writes (access TEXT, revision INTEGER, switching INTEGER)",
        "CREATE TRIGGER proof_write AFTER INSERT ON instance_node_service_targets BEGIN
             INSERT INTO proof_writes SELECT firewall_access, firewall_revision, EXISTS (
                 SELECT 1 FROM operations WHERE kind = 'firewall.access' AND status = 'running'
             ) FROM nodes WHERE name = 'data';
         END",
    ] {
        db::sql(statement).unwrap().statement().await.unwrap();
    }
    let writes = async || {
        let rows = db::sql("SELECT access, revision, switching FROM proof_writes ORDER BY rowid");
        let rows = rows.unwrap().select().await.unwrap();
        let row = |row: &laravel::db::Row| {
            let access: String = row.try_get(0).unwrap();
            let (revision, switching): (i64, i64) =
                (row.try_get(1).unwrap(), row.try_get(2).unwrap());
            (access, revision.unsigned_abs(), switching != 0)
        };
        rows.iter().map(row).collect::<Vec<_>>()
    };
    for (round, (confirms, denied)) in [(false, true), (false, false), (true, true), (true, false)]
        .into_iter()
        .enumerate()
    {
        let why = format!("confirms: {confirms}, denied: {denied}");
        let port = 8080 + round;
        let process = service(&format!("10.44.0.10:{port}:80")).await;
        let rule = if denied {
            Some(deny(&s, &port.to_string(), "10.44.0.12").await)
        } else {
            None
        };
        settled(&s).await;
        agent.firewall("data", |f| {
            f.reverts = (!confirms).then_some(("firewall.unconfirmed", "no answer"));
        });
        let (targets, sent) = (nsdb::list(id).await.unwrap(), to_consumers(&s).len());
        let wrote = writes().await;
        let turn = Key::new(ResourceKind::FirewallSend, "data");
        let busy = s.locks.claim([turn], None).await.unwrap();
        let switch = snapshot::switch::request(&s, "data", Access::Strict).await;
        let switch = switch.unwrap().unwrap();
        let order = format!("firewall-switch-{}", switch.id);
        let absent = async || {
            assert_eq!(nsdb::list(id).await.unwrap(), targets, "{why}");
        };
        let watches = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            absent().await;
            agent.hold_kind(action::FIREWALL_APPLY);
            drop(busy);
            let former = settles(&s, &order, absent).await;
            agent.hold(false);
            former
        };
        let attaches = node_service(&s, id, process, port);
        let ((status, res), former) = tokio::join!(attaches, watches);
        let ended = db::get_operation(switch.id).await.unwrap().unwrap();
        assert_eq!(ended.status == db::Status::Succeeded, confirms, "{ended:?}");
        // Nothing runs, so no node gets an order for it.
        assert_eq!(to_consumers(&s).len(), sent, "{why}");
        if denied {
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{why}: {res}");
            assert_eq!(last_failure().await.as_deref(), Some(paths::NOT_OPEN));
            absent().await;
            assert_eq!(writes().await, wrote, "{why}");
        } else {
            assert_eq!(status, StatusCode::OK, "{why}: {res}");
            assert_eq!(res["data"]["changed"], true);
            let (access, revision) = if confirms {
                let revision = ended.result.unwrap()["revision"].as_u64().unwrap();
                assert_eq!(admitted(&s), BOTH, "the table has the path");
                ("strict", revision)
            } else {
                ("legacy", former)
            };
            let written = writes().await;
            assert_eq!(written.len(), wrote.len() + 1, "{why}");
            assert_eq!(
                *written.last().unwrap(),
                (access.to_owned(), revision, false)
            );
        }
        assert_eq!(held_paths::list().await.unwrap(), [], "{why}");
        if let Some(rule) = rule {
            allow(&s, rule).await;
        }
        if confirms {
            settled(&s).await;
            let back = switch_ends(&s, Access::Legacy).await;
            assert_eq!(back.status, db::Status::Succeeded, "{back:?}");
        }
    }

    // Without a switch on its way it stays one write at once, also for a node that is away, and records no Operation.
    let process = service("10.44.0.10:8090:80").await;
    s.presence.forget("data");
    let operations = db::sql("SELECT COUNT(*) FROM operations").unwrap();
    let before: Option<i64> = operations.scalar().await.unwrap();
    let (status, res) = node_service(&s, id, process, 8090).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let operations = db::sql("SELECT COUNT(*) FROM operations").unwrap();
    assert_eq!(operations.scalar::<i64>().await.unwrap(), before);
}

/// Somebody asked for strict access while another sender had the node's firewall, so the switch has no number yet. A service of the
/// node is attached to a running Instance meanwhile. Its environment stays as it is until the switch is over, and is then written by
/// the table that came of it: the strict one, which admits both sides of the Instance, or the legacy one from before.
#[laravel::test(app = attaching_app::<0>)]
async fn a_service_attachment_waits_for_a_queued_strict_switch(app: Application) {
    let s = state(&app).await;
    fleet(&s, false).await;
    let agent = s.bus.agent().unwrap().clone();
    agent.firewall("data", |f| f.tells_access = true);
    fake::announce_access(&s, "data");
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    idb::set_worker_node(id, Some("worker"), Utc::now())
        .await
        .unwrap();
    for (round, confirms) in [false, true].into_iter().enumerate() {
        snapshot::deliver(&s, "data").await.unwrap();
        let report = fake::report(&s, "data");
        crate::presence::test_report(&s, report, Utc::now())
            .await
            .unwrap();
        let port = 8080 + round;
        let process = service(&format!("10.44.0.10:{port}:80")).await;
        agent.firewall("data", |f| {
            f.reverts = (!confirms).then_some(("firewall.unconfirmed", "no answer"));
        });
        let turn = Key::new(ResourceKind::FirewallSend, "data");
        let busy = s.locks.claim([turn], None).await.unwrap();
        let before = written(&s).len();
        let switch = snapshot::switch::request(&s, "data", Access::Strict).await;
        let switch = switch.unwrap().unwrap();
        let order = format!("firewall-switch-{}", switch.id);

        let attaches = node_service(&s, id, process, port);
        let watches = async {
            while held_paths::list().await.unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            let row = db::get_node("data").await.unwrap().unwrap().firewall;
            assert_eq!((row.access, row.switch), (Access::Legacy, None));
            assert_eq!(
                written(&s).len(),
                before,
                "it wrote before the switch began"
            );

            // The queue opens. The node carries the switch out, and nobody has heard of it yet.
            agent.hold_kind(action::FIREWALL_APPLY);
            agent.hold_kind(action::INSTANCE_CONNECTION_ENVIRONMENT);
            drop(busy);
            let former = settles(&s, &order, async || {
                assert_eq!(written(&s).len(), before, "it wrote during the switch");
            })
            .await;
            // The first order that writes has run, and its receipt is held.
            while written(&s).len() == before {
                agent.wait_for_held_receipt().await;
                release_but(&s, "firewall alone");
            }
            let at_the_write = on_data(&s).await;
            let ended = db::get_operation(switch.id).await.unwrap().unwrap();
            assert!(!ended.status.is_open(), "it wrote before the switch ended");
            let admits = admitted(&s);
            agent.hold(false);
            release_but(&s, "none");
            (former, at_the_write, admits, ended)
        };
        let ((status, res), watched) = tokio::join!(attaches, watches);
        let (former, at_the_write, admits, ended) = watched;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(written(&s).len(), before + 2);
        if confirms {
            assert_eq!(ended.status, db::Status::Succeeded, "{ended:?}");
            let revision = ended.result.unwrap()["revision"].as_u64().unwrap();
            assert_eq!(at_the_write, [(Access::Strict, revision); 2]);
            assert_eq!(admits, BOTH);
        } else {
            let code = ended.error_code.as_deref();
            assert_eq!(code, Some("firewall.unconfirmed"), "{ended:?}");
            // What the switch began from, as its own record said while the order was out.
            assert_eq!(at_the_write, [(Access::Legacy, former); 2]);
            let row = db::get_node("data").await.unwrap().unwrap().firewall;
            assert!(row.highest > former, "the number of the switch is spent");
        }
    }
    assert_eq!(nsdb::list(id).await.unwrap().len(), 2);
}

/// A Docker Process that runs on `data` and publishes `ports`.
async fn service(ports: &str) -> i64 {
    let spec = json!({"image": format!("service@sha256:{}", "a".repeat(64)), "ports": [ports]});
    let process = db::processes::NewProcess {
        node: "data".into(),
        instance_id: None,
        project_process_id: None,
        name: format!("service-{}", ports.replace([':', '.'], "-")),
        runtime: "docker".into(),
        spec: spec.as_object().unwrap().clone(),
        desired_state: "running".into(),
    };
    let process = db::processes::insert_process(&process, Utc::now())
        .await
        .unwrap();
    let query = db::sql("UPDATE processes SET status = 'active'").unwrap();
    query.statement().await.unwrap();
    process.id
}

/// An Instance on `web` of which nothing runs yet.
async fn waiting_instance() -> i64 {
    let id = instance_on("web", "later", "laravel-app", "active").await;
    let query = db::sql("UPDATE instances SET container = NULL, release_live = NULL WHERE id = ?1");
    query.unwrap().bind(id).statement().await.unwrap();
    id
}

async fn node_service(s: &TestState, id: i64, process: i64, port: usize) -> (StatusCode, Value) {
    let body = json!({
        "process_id": process, "port": port,
        "host_env_key": format!("S{port}_HOST"), "port_env_key": format!("S{port}_PORT"),
    });
    let path = format!("/api/v1/instances/{id}/node-service-targets");
    call(s, Method::POST, &path, Some(body)).await
}

/// How the last Operation failed.
async fn last_failure() -> Option<String> {
    let query = db::sql("SELECT error_code FROM operations ORDER BY rowid DESC LIMIT 1");
    query.unwrap().scalar().await.unwrap()
}

/// Another Cluster has a cache at the same LAN address and port, on a node without strict access. The service attached here is the
/// Process in the Instance's own Cluster, whose node denies it.
#[laravel::test(app = attaching_app::<0>)]
async fn a_service_on_a_shared_lan_address_is_judged_on_its_own_node(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    same_lan_twice().await;
    let there = Some("192.168.6.40");
    database("cache", "other", 6379, "10.44.0.13", there).await;
    let live = instance_on("web", "shop", "laravel-app", "active").await;
    let process = service("192.168.6.40:6379:80").await;
    let waiting = waiting_instance().await;
    refresh(&s).await;
    let rule = deny(&s, "6379", "192.168.6.30").await;
    let (status, res) = node_service(&s, waiting, process, 6379).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["address"], "192.168.6.40");
    let (status, res) = node_service(&s, live, process, 6379).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
    assert_eq!(last_failure().await.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!(written(&s), Vec::<usize>::new());
    assert_eq!(nsdb::list(live).await.unwrap(), []);

    allow(&s, rule).await;
    let (status, res) = node_service(&s, live, process, 6379).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    s.presence.forget("data");
    let gone = format!("node-service-targets/{}", res["data"]["id"]);
    let done = change(&s, Method::DELETE, live, &gone, Value::Null).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// `node` serves Reverb at `address`, and the app `chat` is there to attach.
pub(super) async fn listener(node: &str, address: &str) {
    let now = Utc::now();
    db::set_role(node, "websocket", "active", now)
        .await
        .unwrap();
    let listener = db::websockets::NodeRecord {
        node: node.into(),
        epoch: "e".into(),
        revision: 1,
        address: address.into(),
        bridge_address: None,
        applied_at: now,
    };
    db::websockets::record_node(&listener).await.unwrap();
    if db::websockets::get("chat").await.unwrap().is_none() {
        let chat = db::websockets::create("chat", "chat", "key", "synthetic", now);
        chat.await.unwrap().unwrap();
    }
}

const CHAT: &str = "websocket-apps/chat";

/// As with a database: the way to the listener opens first or nothing changes, a half-written attachment keeps it, and a detach
/// closes it. Which listener a side has stays in doubt when its receipt says only that no environment was written.
#[laravel::test(app = attaching_app::<2>)]
async fn a_websocket_app_opens_keeps_and_closes_its_path(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    listener("data", "10.44.0.10").await;
    refresh(&s).await;
    let put = async || change(&s, Method::PUT, id, CHAT, Value::Null).await;
    let rule = deny(&s, "8443", "10.44.0.12").await;
    refused(&s, &put().await, 0).await;
    assert!(held_paths::unfinished(id).await.unwrap().is_empty());
    allow(&s, rule).await;

    fails::<2>(Some(Unwritten), None);
    assert_eq!(put().await["status"], "failed");
    assert_eq!(held_paths::list().await.unwrap(), []);
    assert!(held_paths::unfinished(id).await.unwrap().is_empty());
    let doubts = db::websockets::unresolved_listeners().await.unwrap();
    assert_eq!((doubts.len(), doubts[0].side.as_str()), (1, "web"));

    fails::<2>(None, Some(Late));
    assert_eq!(put().await["status"], "failed");
    refresh(&s).await;
    assert_eq!(
        (admitted(&s), unfinished(&s).await),
        (BOTH.map(str::to_owned).into(), true)
    );
    let applied = positions(&s, action::FIREWALL_APPLY);
    assert!(applied.iter().any(|at| Some(at) < written(&s).first()));

    fails::<2>(None, None);
    let done = change(&s, Method::DELETE, id, CHAT, Value::Null).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!((admitted(&s), unfinished(&s).await), (Vec::new(), false));

    let done = put().await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!(
        (admitted(&s), unfinished(&s).await),
        (BOTH.map(str::to_owned).into(), false)
    );
    s.presence.forget("data");
    let done = change(&s, Method::DELETE, id, CHAT, Value::Null).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    back("data").await;
    refresh(&s).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
}

/// Another listener comes first now, on a node that nobody asked, and later none is active. A change of a database is no reason to
/// move the Instance there, or to fail.
#[laravel::test(app = attaching_app::<0>)]
async fn a_database_change_leaves_the_websocket_listener_alone(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    listener("other", "10.44.0.13").await;
    let done = change(&s, Method::PUT, id, CHAT, Value::Null).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    listener("data", "10.44.0.10").await;
    refresh(&s).await;
    let rule = deny(&s, "8443", "any").await;
    let at = || {
        let runs = runs(&s).into_iter().rev();
        let sent = runs.filter(|run| run.kind == action::INSTANCE_CONNECTION_ENVIRONMENT);
        let hosts = sent
            .take(2)
            .map(|run| run.params["access"]["hosts"][0]["address"].clone());
        hosts.collect::<Vec<_>>()
    };
    let done = attach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(at(), ["10.44.0.13", "10.44.0.13"]);
    allow(&s, rule).await;
    for node in ["other", "data"] {
        db::set_role(node, "websocket", "failed", Utc::now())
            .await
            .unwrap();
    }
    let done = detach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(at(), ["10.44.0.13", "10.44.0.13"]);
}

#[laravel::test(app = attaching_app::<3>)]
async fn a_failure_after_the_web_environment_was_written_keeps_the_path(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    let failed = async || {
        let done = attach(&s, id).await;
        assert_eq!(done["status"], "failed", "{done}");
        refresh(&s).await;
    };
    // The web side refused before it wrote anything.
    fails::<3>(Some(Unwritten), None);
    failed().await;
    assert_eq!((admitted(&s), unfinished(&s).await), (Vec::new(), false));
    assert!(held_paths::unfinished(id).await.unwrap().is_empty());
    // The same words without that say nothing, so what it may have written counts.
    fails::<3>(Some(Late), None);
    failed().await;
    assert_eq!(
        (admitted(&s), unfinished(&s).await),
        (BOTH.map(str::to_owned).into(), true)
    );
    // A repeat that wrote nothing takes back nothing of that.
    fails::<3>(Some(Unwritten), None);
    failed().await;
    assert_eq!(held_paths::unfinished(id).await.unwrap().len(), 1);
    assert_eq!(admitted(&s), BOTH);

    // The web side has the environment, and the worker side says that it does not. All that is left are unfinished paths.
    fails::<3>(None, Some(Unwritten));
    failed().await;
    assert_eq!(admitted(&s), BOTH);
    let left = held_paths::list().await.unwrap();
    assert!(left.len() == 4 && left.iter().all(|held| held.unfinished == Some(id)));
    assert!(ddb::targets(id).await.unwrap().is_empty());

    // A repeat that succeeds makes it an attachment like any other.
    fails::<3>(None, None);
    let done = attach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!(
        (admitted(&s), unfinished(&s).await),
        (BOTH.map(str::to_owned).into(), false)
    );
    assert_eq!(held_paths::list().await.unwrap(), []);
    let done = detach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
}

/// The `.env` of each side after the orders it carried out, through the agent's own checks and editor.
#[derive(Debug)]
struct Files {
    web: String,
    worker: String,
    seen: usize,
}

impl Files {
    fn new(before: &str) -> Self {
        Self {
            web: before.into(),
            worker: before.into(),
            seen: 0,
        }
    }

    /// Carries out the orders since the last time, but those of the roles in `stopped`, which wrote nothing.
    fn follow(&mut self, s: &TestState, stopped: &[&str]) {
        use orbit_host::{DotenvPair, DotenvWritten, dotenv_check, dotenv_edit};

        let runs = runs(s);
        for run in &runs[self.seen..] {
            let role = run.params["role"].as_str().unwrap_or("web");
            if run.kind != action::INSTANCE_CONNECTION_ENVIRONMENT || stopped.contains(&role) {
                continue;
            }
            let file = match role {
                "worker" => &mut self.worker,
                _ => &mut self.web,
            };
            let edit = |list: &str| run.params["environment"][list].clone();
            let set: Vec<DotenvPair> = serde_json::from_value(edit("set")).unwrap();
            let remove: Vec<DotenvWritten> = serde_json::from_value(edit("remove")).unwrap();
            dotenv_check(&set, &remove).unwrap();
            let (edited, _) = dotenv_edit(file.as_bytes(), &set, &remove).unwrap();
            if let Some(edited) = edited {
                *file = String::from_utf8(edited).unwrap();
            }
        }
        self.seen = runs.len();
    }
}

/// Two keys of the Instance's own that the attachment replaces come back, but not over what somebody wrote since. The rest goes,
/// and a line that somebody changed stays.
#[laravel::test(app = attaching_app::<4>)]
async fn a_detach_takes_an_unfinished_attachment_out_again(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    fails::<4>(None, Some(Unwritten));
    let mut env = idb::get(id).await.unwrap().unwrap().environment;
    env.insert("DB_CONNECTION".into(), json!("sqlite"));
    env.insert("DB_DATABASE".into(), json!("local"));
    idb::set_environment(id, &env, Utc::now()).await.unwrap();
    let before = "APP_NAME=Shop\nDB_CONNECTION=sqlite\nDB_DATABASE=local\n";
    let mut files = Files::new(before);
    let replace = json!({"replace": true});
    let done = change(&s, Method::PUT, id, SHOP, replace).await;
    assert_eq!(done["status"], "failed", "{done}");
    files.follow(&s, &["worker"]);
    assert!(files.web.contains("DB_PASSWORD=synthetic"));
    assert!(files.web.contains("DB_CONNECTION=pgsql"));
    assert!(unfinished(&s).await);
    files.web = files
        .web
        .replace("DB_DATABASE=shop", "DB_DATABASE=mine")
        .replace("DB_USERNAME=shop", "DB_USERNAME=me");
    files.worker = files
        .worker
        .replace("DB_CONNECTION=sqlite", "DB_CONNECTION=mysql");

    // It needs no strict node either.
    fails::<4>(None, None);
    s.presence.forget("data");
    let done = detach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    files.follow(&s, &[]);
    let (web, worker) = (files.web.as_str(), files.worker.as_str());
    let kept = "APP_NAME=Shop\nDB_CONNECTION=sqlite\nDB_DATABASE=mine\nDB_USERNAME=me\n";
    assert_eq!(web, kept);
    assert_eq!(worker, before.replace("sqlite", "mysql"));
    back("data").await;
    refresh(&s).await;
    assert_eq!((admitted(&s), unfinished(&s).await), (Vec::new(), false));
    assert_eq!(idb::get(id).await.unwrap().unwrap().environment, env);

    // With nothing left there is nothing to detach.
    let uri = format!("/api/v1/instances/{id}/{SHOP}");
    let (status, res) = call(&s, Method::DELETE, &uri, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    assert_eq!(res["error"]["code"], "database.attachment_missing");
}

/// Database `blog` takes the place of `shop` under the same prefix and reaches the web side only. A detach of `blog` brings `shop`
/// back, and one of `shop`, which is on record, clears both sides.
#[laravel::test(app = attaching_app::<5>)]
async fn a_detach_after_a_partial_replacement_clears_both_sides(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    database("blog", "data", 5433, "10.44.0.10", None).await;
    let before = "APP_NAME=Shop\n";
    let mut files = Files::new(before);
    let ports = async || {
        refresh(&s).await;
        let mut ports: Vec<_> = held(&s)
            .unwrap()
            .exposures
            .iter()
            .map(|e| e.port.get())
            .collect();
        ports.sort_unstable();
        ports
    };
    let blog = "database-connections/blog";
    for by in [blog, SHOP] {
        fails::<5>(None, None);
        let uri = format!("/api/v1/instances/{id}/{SHOP}");
        call(&s, Method::PUT, &uri, None).await;
        operations_end().await;
        files.follow(&s, &[]);
        let whole = [files.web.clone(), files.worker.clone()];
        assert!(whole.iter().all(|file| file.contains("DB_DATABASE=shop")));

        fails::<5>(None, Some(Unwritten));
        let done = change(&s, Method::PUT, id, blog, json!({"replace": true})).await;
        assert_eq!(done["status"], "failed", "{done}");
        files.follow(&s, &["worker"]);
        assert!(files.web.contains("DB_DATABASE=blog"), "{files:?}");
        assert!(files.worker.contains("DB_DATABASE=shop"), "{files:?}");
        assert_eq!(ports().await, [5432, 5433]);

        fails::<5>(None, None);
        let done = change(&s, Method::DELETE, id, by, Value::Null).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        files.follow(&s, &[]);
        let left = [files.web.clone(), files.worker.clone()];
        if by == blog {
            assert_eq!(left, whole);
            assert_eq!(ports().await, [5432]);
            assert_eq!(ddb::targets(id).await.unwrap().len(), 1);
        } else {
            assert_eq!(left, [before, before]);
            assert_eq!(ports().await, Vec::<u16>::new());
        }
        assert!(held_paths::unfinished(id).await.unwrap().is_empty());
    }
}

/// Until no Operation runs any more.
async fn operations_end() {
    while !db::running_operations().await.unwrap().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// A detach needs no node to open anything: it works while the strict node is away, and that one closes the path later.
#[laravel::test(app = attaching_app::<0>)]
async fn a_detach_works_while_the_strict_node_is_away(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    for body in [json!({}), json!({"prefix": "REPORTS"})] {
        let done = change(&s, Method::PUT, id, SHOP, body).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    s.presence.forget("data");
    // Another attachment of the same server stays.
    let done = detach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    back("data").await;
    refresh(&s).await;
    assert_eq!(admitted(&s), BOTH);
    s.presence.forget("data");
    let last = json!({"prefix": "REPORTS"});
    let done = change(&s, Method::DELETE, id, SHOP, last).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(admitted(&s), BOTH);
    back("data").await;
    refresh(&s).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
}

/// The way of `consumer` to the database on `data`.
pub(super) async fn way(
    s: &TestState,
    consumer: &str,
) -> Vec<orbit_hub_core::firewall::exposures::Opening> {
    let records = Records::load(s, None).await.unwrap();
    let access = json!({"endpoints": [{"address": "10.44.0.10", "port": 5432}]});
    let openings = records.endpoints(consumer, &access, &[]);
    assert_eq!(openings.len(), 1);
    openings
}

pub(super) fn host() -> [held_paths::Written; 1] {
    let values = json!({"DB_HOST": "10.44.0.10"});
    [held_paths::Written {
        side: db::websockets::Side::Web,
        values: values.as_object().unwrap().clone(),
        listener: None,
    }]
}

/// Two attachments run: that of `other` opened its path and wrote nothing yet, that of `web` may have written.
async fn two_running(s: &TestState, id: i64) {
    for consumer in ["other", "web"] {
        let input = json!({"instance_id": id, "slug": "shop", "prefix": "DB"});
        let kind = operations::attach::kind::DATABASE_ADD;
        let op = operations::record("web", kind, input).await.unwrap();
        let openings = way(s, consumer).await;
        held_paths::hold(op.id, &openings).await.unwrap();
        if consumer == "web" {
            let begun = held_paths::begin(op.id, id, None, &host(), &openings).await;
            begun.unwrap();
        }
    }
    refresh(s).await;
    assert_eq!(admitted(s), ["10.44.0.11", "10.44.0.13"]);
}

/// The Hub starts again, more than once. Only the unfinished path is left, on record and in the snapshot, until it is settled.
async fn restarts(s: &TestState, id: i64) {
    for _start in 0..2 {
        operations::resume(s, |_, _| None).await.unwrap();
        refresh(s).await;
        assert_eq!(admitted(s), ["10.44.0.11"]);
        let left = held_paths::list().await.unwrap();
        assert_eq!((left.len(), left[0].unfinished), (1, Some(id)));
        let records = Records::load(s, None).await.unwrap();
        let derived = records.derive(records.node("data").unwrap());
        let reasons: Vec<_> = derived.exposures.iter().flat_map(|e| &e.reasons).collect();
        assert_eq!(reasons, [&Reason::Unfinished(id)]);
    }
    held_paths::settle(id, &["DB_HOST"]).await.unwrap();
    refresh(s).await;
    assert_eq!(admitted(s), Vec::<String>::new());
}

#[laravel::test(app = attaching_app::<0>)]
async fn a_restart_keeps_only_the_path_of_an_environment_that_may_be_written(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    two_running(&s, id).await;
    restarts(&s, id).await;
}

/// A restored database holds what ran when its backup was taken. Those Operations do not run again.
#[laravel::test(app = attaching_app::<0>)]
async fn a_restored_database_keeps_only_the_paths_of_an_unfinished_environment(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    two_running(&s, id).await;
    // What the restore writes for the Operations the backup held running.
    let code = operations::interrupt::RESTORE_CODE;
    let restored =
        "UPDATE operations SET status = 'failed', error = ?1, error_code = ?1, finished_at = NULL
                    WHERE status = 'running'";
    let query = db::sql(restored).unwrap().bind(code);
    query.statement().await.unwrap();
    restarts(&s, id).await;
}

/// One Operation can change several Instances and try one again. Each keeps only its own paths, also two on one node with the same
/// port, and a try that wrote nothing takes back nothing an earlier one wrote.
#[laravel::test(app = attaching_app::<0>)]
async fn unfinished_environments_of_one_operation_stay_apart(app: Application) {
    let s = state(&app).await;
    fleet(&s, true).await;
    database("shop", "data", 5432, "10.44.0.10", None).await;
    for (first_settles, [one, two, three]) in [
        (true, ["ada", "bea", "cleo"]),
        (false, ["dora", "eve", "faye"]),
    ] {
        let first = instance_on("web", one, "laravel-app", "active").await;
        let second = instance_on("web", two, "laravel-app", "active").await;
        let third = instance_on("other", three, "laravel-app", "active").await;
        let op = operations::record("data", "proof.moves", json!({})).await;
        let op = op.unwrap().id;
        let begin = async |instance: i64, consumer: &str| {
            let openings = way(&s, consumer).await;
            held_paths::hold(op, &openings).await.unwrap();
            let begun = held_paths::begin(op, instance, None, &host(), &openings).await;
            begun.unwrap()
        };
        begin(first, "web").await;
        let retried = begin(first, "web").await;
        held_paths::abandon(retried).await.unwrap();
        begin(second, "web").await;
        // The third one opened its path and wrote nothing.
        held_paths::hold(op, &way(&s, "other").await).await.unwrap();
        let kept = async || {
            let held = held_paths::list().await.unwrap().into_iter();
            let kept = held.map(|held| (held.unfinished, held.opening.consumer.unwrap()));
            let mut kept: Vec<_> = kept.collect();
            kept.sort();
            kept
        };
        let web = |owner| (owner, "web".to_owned());
        let expected = [
            (None, "other".to_owned()),
            web(None),
            web(Some(first)),
            web(Some(second)),
        ];
        assert_eq!(kept().await, expected);
        assert!(held_paths::unfinished(third).await.unwrap().is_empty());

        // One is done, while the Operation runs. What the other needs is still open after a restart.
        let (done, left) = match first_settles {
            true => (first, second),
            false => (second, first),
        };
        held_paths::settle(done, &["DB_HOST"]).await.unwrap();
        operations::resume(&s, |_, _| None).await.unwrap();
        assert_eq!(kept().await, [web(Some(left))]);
        refresh(&s).await;
        assert_eq!(admitted(&s), ["10.44.0.11"]);
        held_paths::settle(left, &["DB_HOST"]).await.unwrap();
        refresh(&s).await;
        assert_eq!(admitted(&s), Vec::<String>::new());
    }
}

/// The access that the last orders gave the web and the worker side: each address with its port, and where Reverb's name leads.
fn accesses(s: &TestState) -> [(Vec<String>, Option<String>); 2] {
    let runs = runs(s);
    ["web", "worker"].map(|role| {
        let run = runs.iter().rfind(|run| {
            run.kind == action::INSTANCE_CONNECTION_ENVIRONMENT && run.params["role"] == role
        });
        let access = &run.unwrap().params["access"];
        let endpoints = access["endpoints"].as_array().unwrap().iter();
        let endpoints =
            endpoints.map(|e| format!("{}:{}", e["address"].as_str().unwrap(), e["port"]));
        let hosts = access["hosts"].as_array().unwrap();
        assert!(
            hosts.len() < 2
                && hosts
                    .iter()
                    .all(|h| h["name"].as_str().unwrap().starts_with("reverb."))
        );
        let host = hosts
            .first()
            .map(|h| h["address"].as_str().unwrap().to_owned());
        (endpoints.collect(), host)
    })
}

/// What `data` opens, in the snapshot it applied last. Each port to both sides of the Instance.
async fn open_to_both(s: &TestState) -> Vec<u16> {
    refresh(s).await;
    let snapshot = held(s).unwrap();
    let mut ports = Vec::new();
    for exposure in &snapshot.exposures {
        // The web ports of a websocket node are for everyone.
        let Source::Set(set) = &exposure.source else {
            assert!(exposure.name.starts_with("web-"), "{exposure:?}");
            continue;
        };
        let members: Vec<_> = snapshot.source_sets[set]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(members, BOTH, "{exposure:?}");
        ports.push(exposure.port.get());
    }
    ports.sort_unstable();
    ports
}

/// The node replaces the container's whole access with every order. Another database, a Node service and their detaches leave a
/// half-written attachment on both sides what its app may use. Its own detach takes that, and nothing else.
#[laravel::test(app = attaching_app::<6>)]
async fn an_unrelated_change_leaves_a_half_written_database_its_access(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    database("reports", "data", 5433, "10.44.0.10", None).await;
    let process = service("10.44.0.10:8080:80").await;
    fails::<6>(None, Some(Late));
    assert_eq!(attach(&s, id).await["status"], "failed");
    fails::<6>(None, None);
    let reports = "database-connections/reports";
    let prefix = json!({"prefix": "REPORTS"});
    let expect = async |ports: &[u16]| {
        let endpoints: Vec<_> = ports
            .iter()
            .map(|port| format!("10.44.0.10:{port}"))
            .collect();
        assert_eq!(accesses(&s), [(endpoints.clone(), None), (endpoints, None)]);
        assert_eq!(open_to_both(&s).await, ports);
    };

    let done = change(&s, Method::PUT, id, reports, prefix.clone()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    expect(&[5432, 5433]).await;
    let (status, res) = node_service(&s, id, process, 8080).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    expect(&[5432, 5433, 8080]).await;
    // Neither detach needs the strict node.
    s.presence.forget("data");
    let gone = format!("node-service-targets/{}", res["data"]["id"]);
    let done = change(&s, Method::DELETE, id, &gone, Value::Null).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    back("data").await;
    expect(&[5432, 5433]).await;
    assert_eq!(held_paths::unfinished(id).await.unwrap().len(), 1);
    let done = detach(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    expect(&[5433]).await;
    let done = change(&s, Method::DELETE, id, reports, prefix).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    expect(&[]).await;
}

/// The same for a first websocket app, whose name has to lead to the listener as well. And a server on the web node, which each side
/// reaches at another address, stays reachable for both while the app is taken out.
#[laravel::test(app = attaching_app::<7>)]
async fn an_unrelated_change_leaves_a_half_written_websocket_app_its_listener(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    listener("data", "10.44.0.10").await;
    let put = async |what: &str, body: Value| change(&s, Method::PUT, id, what, body).await;
    fails::<7>(None, Some(Late));
    assert_eq!(put(CHAT, Value::Null).await["status"], "failed");
    fails::<7>(None, None);
    // Another one comes first now. The app keeps the one whose path is open.
    db::insert_node("alpha", "10.44.0.14", &[], Utc::now())
        .await
        .unwrap();
    listener("alpha", "10.44.0.14").await;
    assert_eq!(attach(&s, id).await["status"], "succeeded");
    let both = vec!["10.44.0.10:5432".to_owned(), "10.44.0.10:8443".to_owned()];
    let at = Some("10.44.0.10".to_owned());
    assert_eq!(accesses(&s), [(both.clone(), at.clone()), (both, at)]);
    assert_eq!(open_to_both(&s).await, [5432, 8443]);
    assert!(unfinished(&s).await);

    let web = database("local", "web", 5434, "10.44.0.11", None).await;
    let server = ddb::get_server("local").await.unwrap().unwrap().id;
    let bridge = Some("10.253.0.1");
    ddb::set_server_active(server, "10.44.0.11", bridge, Utc::now())
        .await
        .unwrap();
    fails::<7>(None, Some(Late));
    let done = put("database-connections/local", json!({"prefix": "LOCAL"})).await;
    assert_eq!(done["status"], "failed", "{done}");
    fails::<7>(None, None);
    let done = change(&s, Method::DELETE, id, CHAT, Value::Null).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let side = |local: &str| (vec!["10.44.0.10:5432".to_owned(), local.to_owned()], None);
    let [on_web, on_worker] = accesses(&s);
    assert_eq!(on_web.0.len(), 2, "{on_web:?}");
    assert!(on_web.0.contains(&"10.253.0.1:5434".to_owned()) && on_web.1.is_none());
    assert_eq!(on_worker, side("10.44.0.11:5434"));
    assert_eq!(open_to_both(&s).await, [5432]);
    let left = held_paths::left_in(held_paths::Attached::Database(web)).await;
    assert_eq!(left.unwrap(), [id]);
}

/// Two servers have a database and a login of the same names. Only the one that was attached can be taken out, whatever address its
/// server has by then.
#[laravel::test(app = attaching_app::<8>)]
async fn a_detach_of_a_namesake_leaves_the_half_written_database_alone(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    database("twin", "data", 5433, "10.44.0.10", None).await;
    let same =
        "UPDATE database_connections SET database = 'shop', username = 'shop' WHERE slug = 'twin'";
    db::sql(same).unwrap().statement().await.unwrap();
    let mut files = Files::new("APP_NAME=Shop\n");
    fails::<8>(None, Some(Late));
    assert_eq!(attach(&s, id).await["status"], "failed");
    fails::<8>(None, None);
    files.follow(&s, &[]);
    let (before, paths) = (written(&s), held_paths::list().await.unwrap());
    let uri = format!("/api/v1/instances/{id}/database-connections/twin");
    let (status, res) = call(&s, Method::DELETE, &uri, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    assert_eq!(res["error"]["code"], "database.attachment_missing");
    assert_eq!(
        (written(&s), held_paths::list().await.unwrap()),
        (before, paths)
    );
    assert_eq!(open_to_both(&s).await, [5432]);

    let server = ddb::get_server("shop").await.unwrap().unwrap().id;
    ddb::set_server_active(server, "10.44.0.20", None, Utc::now())
        .await
        .unwrap();
    assert_eq!(detach(&s, id).await["status"], "succeeded");
    files.follow(&s, &[]);
    assert_eq!([&files.web, &files.worker], ["APP_NAME=Shop\n"; 2]);
    assert_eq!(open_to_both(&s).await, Vec::<u16>::new());
}

/// The Hub is updated before the agents. One from before refuses to give a former value back, so it writes over nobody's edit, and the
/// Hub keeps what it needs for another try. A detach that only takes lines out works with it.
#[laravel::test(app = attaching_app::<9>)]
async fn an_earlier_agent_refuses_to_bring_a_former_value_back(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    let mut env = idb::get(id).await.unwrap().unwrap().environment;
    env.insert("DB_CONNECTION".into(), json!("sqlite"));
    idb::set_environment(id, &env, Utc::now()).await.unwrap();
    let before = "APP_NAME=Shop\nDB_CONNECTION=sqlite\n";
    let mut files = Files::new(before);
    fails::<9>(None, Some(Unwritten));
    let done = change(&s, Method::PUT, id, SHOP, json!({"replace": true})).await;
    assert_eq!(done["status"], "failed", "{done}");
    files.follow(&s, &["worker"]);
    files.web = files
        .web
        .replace("DB_CONNECTION=pgsql", "DB_CONNECTION=mine");
    let edited = files.web.clone();

    fails::<9>(Some(Earlier), Some(Earlier));
    let done = detach(&s, id).await;
    assert_eq!(done["status"], "failed", "{done}");
    files.follow(&s, &["web", "worker"]);
    assert_eq!(files.web, edited);
    assert_eq!(held_paths::unfinished(id).await.unwrap().len(), 1);
    assert_eq!(open_to_both(&s).await, [5432]);

    fails::<9>(None, None);
    assert_eq!(detach(&s, id).await["status"], "succeeded");
    files.follow(&s, &[]);
    assert_eq!(files.web, "APP_NAME=Shop\nDB_CONNECTION=mine\n");
    assert_eq!(files.worker, before);

    let plain = instance_on("web", "blog", "laravel-app", "active").await;
    fails::<9>(Some(Late), None);
    assert_eq!(attach(&s, plain).await["status"], "failed");
    fails::<9>(Some(Earlier), None);
    assert_eq!(detach(&s, plain).await["status"], "succeeded");
}

/// A failed first attach is on no record, but its app may use the database or the websocket app. Neither can go before the detach that
/// needs it, and both can after it, with every line and path gone.
#[laravel::test(app = attaching_app::<10>)]
async fn nothing_half_attached_can_be_destroyed_before_its_detach(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    db::set_role("data", "database", "active", Utc::now())
        .await
        .unwrap();
    listener("data", "10.44.0.10").await;
    let server = ddb::get_server("shop").await.unwrap().unwrap().id;
    ddb::root_password(server, "synthetic").await.unwrap();
    let mut files = Files::new("APP_NAME=Shop\n");
    for (what, code) in [
        (SHOP, "database.connection_attached"),
        (CHAT, "websocket.app_in_use"),
    ] {
        fails::<10>(None, Some(Late));
        let done = change(&s, Method::PUT, id, what, Value::Null).await;
        assert_eq!(done["status"], "failed", "{done}");
        fails::<10>(None, None);
        let destroy = async || call(&s, Method::DELETE, &format!("/api/v1/{what}"), None).await;
        let (status, res) = destroy().await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], code);
        assert!(
            res["error"]["message"]
                .as_str()
                .unwrap()
                .contains(&format!("Instance {id}"))
        );
        // It is still there for a retry of the attach, too.
        assert!(!open_to_both(&s).await.is_empty());

        let done = change(&s, Method::DELETE, id, what, Value::Null).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        files.follow(&s, &[]);
        assert_eq!([&files.web, &files.worker], ["APP_NAME=Shop\n"; 2]);
        assert_eq!(held_paths::list().await.unwrap(), []);
        assert_eq!(open_to_both(&s).await, Vec::<u16>::new());
        let (status, res) = destroy().await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(&s, res["data"]["id"].as_str().unwrap()).await;
    }
    assert!(ddb::get_database("shop").await.unwrap().is_none());
}

/// A second websocket app replaced the first one on the web side only. Then the listener moves, and the Instance is given the new
/// one. A database change leaves it there, and does not bring back the one that the failed attach had.
#[laravel::test(app = attaching_app::<11>)]
async fn a_half_written_app_follows_a_listener_that_moved(app: Application) {
    let s = state(&app).await;
    let id = split_fleet(&s).await;
    listener("data", "10.44.0.10").await;
    let put = async |what: &str| change(&s, Method::PUT, id, what, Value::Null).await;
    assert_eq!(put(CHAT).await["status"], "succeeded");
    // The path is on record now. The node says what it holds, and which ports are SSH's.
    refresh(&s).await;
    let report = fake::report(&s, "data");
    crate::presence::test_report(&s, report, Utc::now())
        .await
        .unwrap();
    let news = db::websockets::create("news", "news", "key-2", "synthetic-2", Utc::now());
    news.await.unwrap().unwrap();
    fails::<11>(None, Some(Late));
    let done = put("websocket-apps/news").await;
    assert_eq!(done["error"], "refused by the test", "{done}");
    assert_eq!(held_paths::unfinished(id).await.unwrap().len(), 1);
    fails::<11>(None, None);

    listener("other", "10.44.0.13").await;
    db::set_role("data", "websocket", "failed", Utc::now())
        .await
        .unwrap();
    let next = db::websockets::node_record("other").await.unwrap().unwrap();
    let instance = idb::get(id).await.unwrap().unwrap();
    operations::attach::rebind_websocket(&s, &instance, &[next], "move")
        .await
        .unwrap();
    assert_eq!(attach(&s, id).await["status"], "succeeded");
    for (endpoints, at) in accesses(&s) {
        assert_eq!(endpoints, ["10.44.0.10:5432", "10.44.0.13:8443"]);
        assert_eq!(at.as_deref(), Some("10.44.0.13"));
    }
    // A detach of the app that failed gives the first one's keys back and leaves that listener too.
    let news = "websocket-apps/news";
    let done = change(&s, Method::DELETE, id, news, Value::Null).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(
        accesses(&s)
            .iter()
            .all(|(_, at)| at.as_deref() == Some("10.44.0.13"))
    );
    assert!(held_paths::unfinished(id).await.unwrap().is_empty());
}
