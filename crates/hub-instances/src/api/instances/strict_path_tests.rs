//! Attachments to a node with strict access: its firewall opens the path before the environment names it.

use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_hub_core::firewall::exposures::{Reason, Records, refresh};
use orbit_hub_core::firewall::{fake, paths};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::api::instances::tests::instance_on;
use crate::api::tests::{TestState, call, finished, state};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, databases as ddb, held_paths, instances as idb};
use crate::operations;

/// How a side fails `instance.connection_environment`.
#[derive(Clone, Copy)]
enum Fails {
    /// Before it wrote anything, as its receipt says. The code says nothing about that.
    Unwritten,
    /// After it may have written.
    Late,
}
use Fails::{Late, Unwritten};

/// The web and the worker side.
type Sides = Mutex<(Option<Fails>, Option<Fails>)>;

/// One for each test that makes a side fail.
static SIDES: [Sides; 6] = [const { Mutex::new((None, None)) }; 6];

fn app<const N: usize>() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| {
            let (web, worker) = *SIDES[N].lock().unwrap();
            let refused = match params["role"].as_str() {
                Some("worker") => worker,
                _ => web,
            };
            match refused {
                Some(fails) if kind == action::INSTANCE_CONNECTION_ENVIRONMENT => {
                    let error = orbit_proto::ActionError::from("refused by the test".to_owned());
                    let member = orbit_proto::instance::ENVIRONMENT_WRITTEN;
                    Err(match fails {
                        Unwritten => error.with_details(json!({member: false})),
                        Late => error,
                    })
                }
                _ => Ok(json!({"environment": {"status": "changed"}, "access": {"changed": true}})),
            }
        });
        s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

/// The strict node `data` with a database, and an Instance whose web side is on `web` and whose workers are on `worker`.
async fn fleet(s: &TestState) -> i64 {
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (name, last) in [("data", 10), ("web", 11), ("worker", 12), ("other", 13)] {
        let address = format!("10.44.0.{last}");
        let settings = orbit_proto::RoleSettings::default();
        db::insert_node_with_settings(name, &address, &[], &settings, Some(&address), now)
            .await
            .unwrap();
        db::set_nats_key(name, &format!("synthetic-{name}"))
            .await
            .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
    }
    agent.keep_firewall("data", fake::Node::default());
    fake::announce_strict(s, "data").await;
    let server = ddb::upsert_server("pg", "pgsql", "data", "18", 5432, now).await;
    let server = server.unwrap().unwrap();
    ddb::set_server_active(server, "10.44.0.10", None, now)
        .await
        .unwrap();
    let database = ddb::NewDatabase {
        slug: "shop",
        driver: "pgsql",
        server_id: server,
        database: "shop",
        locale: None,
        username: "shop",
        password: "synthetic",
        acl_rules: None,
    };
    let database = ddb::insert_database(&database, now).await.unwrap().unwrap();
    ddb::set_database_status(database, "active", now)
        .await
        .unwrap();
    let id = instance_on("web", "shop", "laravel-app", "active").await;
    idb::set_worker_node(id, Some("worker"), now).await.unwrap();
    refresh(s, None).await;
    assert_eq!(admitted(s), Vec::<String>::new());
    id
}

/// The addresses that `data` admits to its database, in the snapshot it applied last.
fn admitted(s: &TestState) -> Vec<String> {
    let agent = s.bus.agent().unwrap();
    let held = agent.firewall("data", |f| f.held.clone()).unwrap();
    let database = held
        .source_sets
        .iter()
        .find(|(name, _)| name.starts_with("database"));
    let members = database.into_iter().flat_map(|(_, members)| members);
    members.map(ToString::to_string).collect()
}

async fn change(s: &TestState, method: Method, id: i64) -> Value {
    let uri = format!("/api/v1/instances/{id}/database-connections/shop");
    let (status, res) = call(s, method, &uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(s, res["data"]["id"].as_str().unwrap()).await
}

/// Where the orders of `kind` stand among all that ran.
fn positions(s: &TestState, kind: &str) -> Vec<usize> {
    let runs = s.bus.agent().unwrap().runs();
    let found = runs.iter().enumerate().filter(|(_, run)| run.kind == kind);
    found.map(|(at, _)| at).collect()
}

async fn unfinished(s: &TestState) -> bool {
    let records = Records::load(s, None).await.unwrap();
    let derived = records.derive(records.node("data").unwrap());
    let mut reasons = derived.exposures.iter().flat_map(|e| &e.reasons);
    reasons.any(|reason| matches!(reason, Reason::UnfinishedAttachment { .. }))
}

#[laravel::test(app = app::<0>)]
async fn attach_opens_the_path_before_writing_the_environment(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    let opened = positions(&s, action::FIREWALL_APPLY).len();
    let done = change(&s, Method::PUT, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    // Both sides of the Instance, in one snapshot, before either of them gets the environment.
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.12"]);
    let applied = positions(&s, action::FIREWALL_APPLY);
    let written = positions(&s, action::INSTANCE_CONNECTION_ENVIRONMENT);
    assert_eq!((applied.len(), written.len()), (opened + 1, 2));
    assert!(applied.last() < written.first());

    // The attachment itself keeps the path now, until its last user is gone.
    assert_eq!(held_paths::list().await.unwrap(), []);
    refresh(&s, None).await;
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.12"]);
    let done = change(&s, Method::DELETE, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s, None).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
}

#[laravel::test(app = app::<0>)]
async fn attach_fails_with_a_code_when_the_strict_node_does_not_apply(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    let agent = s.bus.agent().unwrap();
    let refused = async || {
        let done = change(&s, Method::PUT, id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
        assert!(positions(&s, action::INSTANCE_CONNECTION_ENVIRONMENT).is_empty());
        assert_eq!(held_paths::list().await.unwrap(), []);
        assert_eq!(held_paths::unfinished(id).await.unwrap(), []);
    };
    agent.firewall("data", |f| f.fails = Some("firewall.apply_failed"));
    refused().await;
    agent.firewall("data", |f| f.fails = None);
    s.presence.forget("data");
    refused().await;

    // Back online, the node gets nothing of either try.
    crate::presence::test_seen("data", "0.1.0", Utc::now())
        .await
        .unwrap();
    refresh(&s, None).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
}

#[laravel::test(app = app::<1>)]
async fn a_failure_after_the_web_environment_was_written_keeps_the_path(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    let both = ["10.44.0.11", "10.44.0.12"];
    let fails = |web, worker| *SIDES[1].lock().unwrap() = (web, worker);
    let failed = async || {
        let done = change(&s, Method::PUT, id).await;
        assert_eq!(done["status"], "failed", "{done}");
        refresh(&s, None).await;
    };
    // The web side refused before it wrote anything.
    fails(Some(Unwritten), None);
    failed().await;
    assert_eq!((admitted(&s), unfinished(&s).await), (Vec::new(), false));
    assert!(held_paths::unfinished(id).await.unwrap().is_empty());
    // The same words without that say nothing, so what it may have written counts.
    fails(Some(Late), None);
    failed().await;
    assert_eq!(
        (admitted(&s), unfinished(&s).await),
        (both.map(str::to_owned).into(), true)
    );

    // The web side has the environment, and the worker side does not.
    fails(None, Some(Late));
    failed().await;
    assert_eq!(admitted(&s), both);
    assert!(unfinished(&s).await);
    assert!(ddb::targets(id).await.unwrap().is_empty());

    // A repeat that succeeds makes it an attachment like any other.
    fails(None, None);
    let done = change(&s, Method::PUT, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s, None).await;
    assert_eq!(admitted(&s), both);
    assert!(!unfinished(&s).await);
    let done = change(&s, Method::DELETE, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s, None).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
}

#[laravel::test(app = app::<2>)]
async fn a_detach_takes_an_unfinished_attachment_out_again(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    *SIDES[2].lock().unwrap() = (None, Some(Late));
    // A key of the Instance's own that the attachment replaces comes back.
    let mut env = idb::get(id).await.unwrap().unwrap().environment;
    env.insert("DB_CONNECTION".into(), json!("pgsql"));
    idb::set_environment(id, &env, Utc::now()).await.unwrap();
    let done = change(&s, Method::PUT, id).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(unfinished(&s).await);

    *SIDES[2].lock().unwrap() = (None, None);
    let done = change(&s, Method::DELETE, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let runs = s.bus.agent().unwrap().runs();
    let last = runs
        .iter()
        .rfind(|run| run.kind == action::INSTANCE_CONNECTION_ENVIRONMENT);
    let change = &last.unwrap().params["environment"];
    assert_eq!(
        change["set"],
        json!([{"key": "DB_CONNECTION", "value": "pgsql"}])
    );
    let removed = change["remove"].as_array().unwrap();
    let password = operations::attach::fingerprint("DB_PASSWORD", "synthetic");
    assert!(removed.contains(&json!({"key": "DB_PASSWORD", "fingerprint": password})));
    assert_eq!(removed.len(), 5);
    refresh(&s, None).await;
    assert_eq!((admitted(&s), unfinished(&s).await), (Vec::new(), false));
    assert_eq!(idb::get(id).await.unwrap().unwrap().environment, env);

    // With nothing left there is nothing to detach.
    let uri = format!("/api/v1/instances/{id}/database-connections/shop");
    let (status, res) = call(&s, Method::DELETE, &uri, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    assert_eq!(res["error"]["code"], "database.attachment_missing");
}

/// The Hub restarts while two attachments run: one opened its path and wrote nothing yet, the other may have written.
#[laravel::test(app = app::<3>)]
async fn a_restart_keeps_only_the_path_of_an_environment_that_may_be_written(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    let records = Records::load(&s, None).await.unwrap();
    let access = json!({"endpoints": [{"address": "10.44.0.10", "port": 5432}]});
    let mut running = Vec::new();
    for consumer in ["other", "web"] {
        let input = json!({"instance_id": id, "slug": "shop", "prefix": "DB"});
        let kind = operations::attach::kind::DATABASE_ADD;
        let op = operations::record("web", kind, input).await.unwrap();
        let openings = records.endpoints(consumer, &access, &[]);
        assert_eq!(openings.len(), 1);
        held_paths::hold(op.id, &openings).await.unwrap();
        running.push(op.id);
    }
    let written = json!({"DB_HOST": "10.44.0.10"})
        .as_object()
        .unwrap()
        .clone();
    held_paths::begin(running[1], id, &written).await.unwrap();
    refresh(&s, None).await;
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.13"]);

    orbit_hub_core::operations::resume(&s, |_, _| None)
        .await
        .unwrap();
    refresh(&s, None).await;
    assert_eq!(admitted(&s), ["10.44.0.11"]);
    assert!(unfinished(&s).await);
}

/// One Operation can change several Instances and try one again. Each keeps only the paths of its own nodes, and a try
/// that wrote nothing takes back nothing an earlier one wrote.
#[laravel::test(app = app::<3>)]
async fn unfinished_environments_of_one_operation_stay_apart(app: Application) {
    let s = state(&app).await;
    let first = fleet(&s).await;
    let second = instance_on("other", "blog", "laravel-app", "active").await;
    let records = Records::load(&s, None).await.unwrap();
    let access = json!({"endpoints": [{"address": "10.44.0.10", "port": 5432}]});
    let op = operations::record("data", "database.server_transfer", json!({})).await;
    let op = op.unwrap().id;
    let openings: Vec<_> = ["web", "other"]
        .iter()
        .flat_map(|consumer| records.endpoints(consumer, &access, &[]))
        .collect();
    held_paths::hold(op, &openings).await.unwrap();
    let written = json!({"DB_HOST": "10.44.0.10"})
        .as_object()
        .unwrap()
        .clone();
    held_paths::begin(op, first, &written).await.unwrap();
    let retried = held_paths::begin(op, first, &written).await.unwrap();
    held_paths::abandon(retried).await.unwrap();
    let kept = async || {
        let held = held_paths::list().await.unwrap().into_iter();
        let kept = held.map(|held| (held.opening.consumer.unwrap(), held.unfinished));
        kept.collect::<Vec<_>>()
    };
    let expected = [("web".to_owned(), Some(first)), ("other".to_owned(), None)];
    assert_eq!(kept().await, expected);
    // The first Instance is done. The path of the second one stays with the Operation.
    held_paths::settle(first, &["DB_HOST"]).await.unwrap();
    assert_eq!(kept().await, expected[1..]);
    assert!(held_paths::unfinished(second).await.unwrap().is_empty());
}

/// The `.env` of each side after every `instance.connection_environment` it carried out, through the agent's own checks
/// and editor. `failed` names the runs of the worker side that stopped before they wrote.
fn files(s: &TestState, before: &str, failed: usize) -> [String; 2] {
    use orbit_host::{DotenvPair, DotenvWritten, dotenv_check, dotenv_edit};

    ["web", "worker"].map(|role| {
        let runs = s.bus.agent().unwrap().runs().into_iter();
        let ours = runs.filter(|run| run.params["role"] == role);
        let skipped = |at: usize| role == "worker" && at == failed;
        let done = ours.enumerate().filter(|(at, _)| !skipped(*at));
        done.fold(before.to_owned(), |file, (_, run)| {
            let edit = run.params["environment"].clone();
            let set: Vec<DotenvPair> = serde_json::from_value(edit["set"].clone()).unwrap();
            let remove: Vec<DotenvWritten> =
                serde_json::from_value(edit["remove"].clone()).unwrap();
            dotenv_check(&set, &remove).unwrap();
            let (edited, _) = dotenv_edit(file.as_bytes(), &set, &remove).unwrap();
            edited.map_or(file, |bytes| String::from_utf8(bytes).unwrap())
        })
    })
}

/// A detach needs no node to open anything: it works while the strict node is away, and that one closes the path later.
#[laravel::test(app = app::<0>)]
async fn a_detach_works_while_the_strict_node_is_away(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    for body in [json!({}), json!({"prefix": "REPORTS"})] {
        let uri = format!("/api/v1/instances/{id}/database-connections/shop");
        let (status, res) = call(&s, Method::PUT, &uri, Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    s.presence.forget("data");
    // Another attachment of the same server stays.
    let done = change(&s, Method::DELETE, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// Database `blog` takes the place of `shop` under the same prefix and reaches the web side only. A detach of `shop`, the
/// one on record, then finds another value on each side.
#[laravel::test(app = app::<4>)]
async fn a_detach_after_a_partial_replacement_clears_both_sides(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    let now = Utc::now();
    let server = ddb::upsert_server("pg-2", "pgsql", "data", "18", 5433, now).await;
    let server = server.unwrap().unwrap();
    ddb::set_server_active(server, "10.44.0.10", None, now)
        .await
        .unwrap();
    let blog = ddb::NewDatabase {
        slug: "blog",
        driver: "pgsql",
        server_id: server,
        database: "blog",
        locale: None,
        username: "blog",
        password: "synthetic-2",
        acl_rules: None,
    };
    let blog = ddb::insert_database(&blog, now).await.unwrap().unwrap();
    ddb::set_database_status(blog, "active", now).await.unwrap();
    let done = change(&s, Method::PUT, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    *SIDES[4].lock().unwrap() = (None, Some(Unwritten));
    let uri = format!("/api/v1/instances/{id}/database-connections/blog");
    let (status, res) = call(&s, Method::PUT, &uri, Some(json!({"replace": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    let before = "APP_NAME=Shop\n";
    let mixed = files(&s, before, 1);
    assert!(mixed[0].contains("DB_DATABASE=blog"), "{mixed:?}");
    assert!(mixed[1].contains("DB_DATABASE=shop"), "{mixed:?}");
    let ports = async || {
        refresh(&s, None).await;
        let held = s.bus.agent().unwrap().firewall("data", |f| f.held.clone());
        let ports = held.unwrap().exposures.into_iter().map(|e| e.port.get());
        ports.collect::<Vec<_>>()
    };
    assert_eq!(ports().await, [5432, 5433]);

    *SIDES[4].lock().unwrap() = (None, None);
    let done = change(&s, Method::DELETE, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(files(&s, before, 1), [before, before]);
    assert_eq!(ports().await, Vec::<u16>::new());
    assert!(held_paths::unfinished(id).await.unwrap().is_empty());
}

/// An Instance's create writes the attachments and runs the setup steps, such as a migration, in one order. The path is
/// open before that order goes out, or it does not go out.
#[laravel::test(app = app::<5>)]
async fn a_create_opens_the_path_to_its_databases_first(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    db::set_role("other", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    crate::api::instances::tests::project(&s, "blog", "laravel-app").await;
    let agent = s.bus.agent().unwrap();
    let create = async |name: &str| {
        let body = json!({"project": "blog", "node": "other", "name": name, "databases": ["shop"]});
        let (status, res) = call(&s, Method::POST, "/api/v1/instances", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(&s, res["data"]["id"].as_str().unwrap()).await
    };
    agent.firewall("data", |f| f.fails = Some("firewall.apply_failed"));
    let done = create("default").await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert!(positions(&s, action::INSTANCE_CREATE).is_empty());
    assert_eq!(held_paths::list().await.unwrap(), []);
    agent.firewall("data", |f| f.fails = None);
    refresh(&s, None).await;
    assert_eq!(admitted(&s), Vec::<String>::new());

    // The order goes out once the node on the other side reported the path.
    let project = db::projects::get_project("blog").await.unwrap().unwrap().id;
    let failed = idb::by_name(project, "default").await.unwrap().unwrap();
    db::sql("DELETE FROM instances WHERE id = ?1")
        .unwrap()
        .bind(failed.id)
        .statement()
        .await
        .unwrap();
    create("default").await;
    let sent = positions(&s, action::INSTANCE_CREATE);
    assert_eq!(sent.len(), 1);
    let runs = agent.runs();
    let opened = runs[..sent[0]]
        .iter()
        .rfind(|run| run.kind == action::FIREWALL_APPLY);
    let snapshot = opened.unwrap().params["snapshot"].to_string();
    assert!(snapshot.contains("10.44.0.13"), "{snapshot}");
    // This test's node answers no container, so the create fails there. Its path goes with it.
    refresh(&s, None).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
}

/// Another Instance of the node uses the database already, so the path is on record. An operator's deny in front of it stops
/// a new Instance all the same. Without one the database's node has nothing to confirm and can be away.
#[laravel::test(app = app::<5>)]
async fn a_create_stops_at_a_deny_in_front_of_a_path_on_record(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    let now = Utc::now();
    db::set_role("web", "app-dev", "active", now).await.unwrap();
    let done = change(&s, Method::PUT, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    refresh(&s, None).await;
    crate::api::instances::tests::project(&s, "blog", "laravel-app").await;
    let create = async || {
        let body =
            json!({"project": "blog", "node": "web", "name": "default", "databases": ["shop"]});
        let (status, res) = call(&s, Method::POST, "/api/v1/instances", Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(&s, res["data"]["id"].as_str().unwrap()).await
    };
    let rule = db::firewall::NewRule {
        node: "data",
        action: "deny",
        port: "5000:6000",
        protocol: "any",
        source: "10.44.0.8/29",
        label: None,
    };
    let deny = db::firewall::insert(&rule, now).await.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(deny)
        .statement()
        .await
        .unwrap();
    // The node takes the rule and stays settled on what the Hub wants.
    orbit_hub_core::firewall::snapshot::deliver(&s, "data")
        .await
        .unwrap();
    let done = create().await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert!(positions(&s, action::INSTANCE_CREATE).is_empty());

    db::firewall::delete(deny).await.unwrap();
    orbit_hub_core::firewall::snapshot::deliver(&s, "data")
        .await
        .unwrap();
    let project = db::projects::get_project("blog").await.unwrap().unwrap().id;
    let failed = idb::by_name(project, "default").await.unwrap().unwrap();
    db::sql("DELETE FROM instances WHERE id = ?1")
        .unwrap()
        .bind(failed.id)
        .statement()
        .await
        .unwrap();
    s.presence.forget("data");
    create().await;
    assert_eq!(positions(&s, action::INSTANCE_CREATE).len(), 1);
}

/// One Instance has the service on record without an order, because nothing of it runs yet. That says nothing of whether the
/// service's node opened the way, so a running Instance on the same node waits for it.
#[laravel::test(app = app::<5>)]
async fn a_service_on_record_for_another_instance_is_still_confirmed(app: Application) {
    let s = state(&app).await;
    let live = fleet(&s).await;
    let now = Utc::now();
    let mut services = Vec::new();
    for port in [8080, 8081, 8082] {
        let ports = format!("10.44.0.10:{port}:80");
        let spec = json!({"image": format!("service@sha256:{}", "a".repeat(64)), "ports": [ports]});
        let process = db::processes::NewProcess {
            node: "data".into(),
            instance_id: None,
            project_process_id: None,
            name: format!("service-{port}"),
            runtime: "docker".into(),
            spec: spec.as_object().unwrap().clone(),
            desired_state: "running".into(),
        };
        let id = db::processes::insert_process(&process, now)
            .await
            .unwrap()
            .id;
        services.push(id);
    }
    let query = db::sql("UPDATE processes SET status = 'active'").unwrap();
    query.statement().await.unwrap();
    let waiting = instance_on("web", "later", "laravel-app", "active").await;
    let query = db::sql("UPDATE instances SET container = NULL, release_live = NULL WHERE id = ?1");
    query.unwrap().bind(waiting).statement().await.unwrap();
    let path = |id: i64| format!("/api/v1/instances/{id}/node-service-targets");
    let attach = async |id: i64, at: usize| {
        let port = 8080 + at;
        let body = json!({
            "process_id": services[at], "port": port,
            "host_env_key": format!("S{port}_HOST"), "port_env_key": format!("S{port}_PORT"),
        });
        call(&s, Method::POST, &path(id), Some(body)).await
    };
    let failure = async || {
        let query = db::sql("SELECT error_code FROM operations ORDER BY rowid DESC LIMIT 1");
        query.unwrap().scalar::<String>().await.unwrap()
    };
    let orders = || positions(&s, action::INSTANCE_CONNECTION_ENVIRONMENT).len();
    for at in [1, 2] {
        let (status, res) = attach(live, at).await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let attached = async || db::node_services::list(live).await.unwrap();
    let kept = attached().await;
    assert_eq!(kept.len(), 2);

    s.presence.forget("data");
    let (status, res) = attach(waiting, 0).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    refresh(&s, None).await;
    let before = orders();
    let (status, res) = attach(live, 0).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
    assert_eq!(failure().await.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!((orders(), attached().await), (before, kept.clone()));

    // A detach leaves the other service as it is and asks nothing of its node.
    let gone = format!("{}/{}", path(live), kept[0].id);
    let (status, res) = call(&s, Method::DELETE, &gone, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    // Back again it takes the revision, but a deny comes first. Without that the attachment goes through.
    crate::presence::test_seen("data", "0.1.0", now)
        .await
        .unwrap();
    refresh(&s, None).await;
    let rule = db::firewall::NewRule {
        node: "data",
        action: "deny",
        port: "8080",
        protocol: "tcp",
        source: "10.44.0.11",
        label: None,
    };
    let deny = db::firewall::insert(&rule, now).await.unwrap();
    let hold = "UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1";
    let query = db::sql(hold).unwrap().bind(deny);
    query.statement().await.unwrap();
    let before = orders();
    let (status, res) = attach(live, 0).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
    assert_eq!(failure().await.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!((orders(), attached().await.len()), (before, 1));
    db::firewall::delete(deny).await.unwrap();
    let (status, res) = attach(live, 0).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(attached().await.len(), 2);
}

/// Another Cluster has a cache at the same LAN address and port, on a node without strict access. The service attached here is
/// the Process in the Instance's own Cluster, whose node denies it.
#[laravel::test(app = app::<5>)]
async fn a_service_on_a_shared_lan_address_is_judged_on_its_own_node(app: Application) {
    let s = state(&app).await;
    let live = fleet(&s).await;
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
            db::node_settings::set_lan_ip(name, Some([192, 168, 6, last].into()))
                .await
                .unwrap();
            db::clusters::add_member(cluster, name, now).await.unwrap();
        }
    }
    idb::set_worker_node(live, None, now).await.unwrap();
    let cache = ddb::upsert_server("cache", "redis", "other", "8", 6379, now).await;
    let cache = cache.unwrap().unwrap();
    ddb::set_server_bindings(cache, "10.44.0.13", None, Some("192.168.6.40"), now)
        .await
        .unwrap();
    let spec = json!({
        "image": format!("service@sha256:{}", "a".repeat(64)), "ports": ["192.168.6.40:6379:80"],
    });
    let process = db::processes::NewProcess {
        node: "data".into(),
        instance_id: None,
        project_process_id: None,
        name: "service".into(),
        runtime: "docker".into(),
        spec: spec.as_object().unwrap().clone(),
        desired_state: "running".into(),
    };
    let process = db::processes::insert_process(&process, now).await.unwrap();
    let query = db::sql("UPDATE processes SET status = 'active'").unwrap();
    query.statement().await.unwrap();
    let waiting = instance_on("web", "later", "laravel-app", "active").await;
    let query = db::sql("UPDATE instances SET container = NULL, release_live = NULL WHERE id = ?1");
    let query = query.unwrap().bind(waiting);
    query.statement().await.unwrap();
    refresh(&s, None).await;
    let rule = db::firewall::NewRule {
        node: "data",
        action: "deny",
        port: "6379",
        protocol: "tcp",
        source: "192.168.6.30",
        label: None,
    };
    let deny = db::firewall::insert(&rule, now).await.unwrap();
    let hold = "UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1";
    let query = db::sql(hold).unwrap().bind(deny);
    query.statement().await.unwrap();

    let path = |id: i64| format!("/api/v1/instances/{id}/node-service-targets");
    let attach = async |id: i64| {
        let body = json!({
            "process_id": process.id, "port": 6379,
            "host_env_key": "CACHE_HOST", "port_env_key": "CACHE_PORT",
        });
        call(&s, Method::POST, &path(id), Some(body)).await
    };
    let orders = || positions(&s, action::INSTANCE_CONNECTION_ENVIRONMENT).len();
    let (status, res) = attach(waiting).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["address"], "192.168.6.40");
    let before = orders();
    let (status, res) = attach(live).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{res}");
    let query = db::sql("SELECT error_code FROM operations ORDER BY rowid DESC LIMIT 1");
    let code = query.unwrap().scalar::<String>().await.unwrap();
    assert_eq!(code.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!(orders(), before);
    assert_eq!(db::node_services::list(live).await.unwrap(), []);

    db::firewall::delete(deny).await.unwrap();
    let (status, res) = attach(live).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    s.presence.forget("data");
    let target = format!("{}/{}", path(live), res["data"]["id"]);
    let (status, res) = call(&s, Method::DELETE, &target, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// A restored database holds what ran when its backup was taken. Those Operations do not run again, so their paths end when
/// the Hub starts. An environment that one of them may have written keeps its own.
#[laravel::test(app = app::<5>)]
async fn a_restored_database_keeps_only_the_paths_of_an_unfinished_environment(app: Application) {
    let s = state(&app).await;
    let id = fleet(&s).await;
    let records = Records::load(&s, None).await.unwrap();
    let access = json!({"endpoints": [{"address": "10.44.0.10", "port": 5432}]});
    let mut running = Vec::new();
    for consumer in ["other", "web"] {
        let input = json!({"instance_id": id, "slug": "shop", "prefix": "DB"});
        let kind = operations::attach::kind::DATABASE_ADD;
        let op = operations::record("web", kind, input).await.unwrap();
        let openings = records.endpoints(consumer, &access, &[]);
        held_paths::hold(op.id, &openings).await.unwrap();
        running.push(op.id);
    }
    let written = json!({"DB_HOST": "10.44.0.10"});
    held_paths::begin(running[1], id, written.as_object().unwrap())
        .await
        .unwrap();
    refresh(&s, None).await;
    assert_eq!(admitted(&s), ["10.44.0.11", "10.44.0.13"]);
    // What the restore writes for the Operations the backup held running.
    let code = operations::interrupt::RESTORE_CODE;
    let restored =
        "UPDATE operations SET status = 'failed', error = ?1, error_code = ?1, finished_at = NULL
                    WHERE status = 'running'";
    let query = db::sql(restored).unwrap().bind(code);
    query.statement().await.unwrap();

    for _start in 0..2 {
        orbit_hub_core::operations::resume(&s, |_, _| None)
            .await
            .unwrap();
        refresh(&s, None).await;
        assert_eq!(admitted(&s), ["10.44.0.11"]);
        assert!(unfinished(&s).await);
        let records = Records::load(&s, None).await.unwrap();
        let derived = records.derive(records.node("data").unwrap());
        let mut reasons = derived.exposures.iter().flat_map(|e| &e.reasons);
        assert!(!reasons.any(|reason| matches!(reason, Reason::Operation { .. })));
    }
    held_paths::settle(id, &["DB_HOST"]).await.unwrap();
    refresh(&s, None).await;
    assert_eq!(admitted(&s), Vec::<String>::new());
}
