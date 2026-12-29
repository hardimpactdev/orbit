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

/// The code with which the web and the worker side refuse `instance.connection_environment`.
type Sides = Mutex<(Option<&'static str>, Option<&'static str>)>;

/// One for each test that makes a side fail.
static SIDES: [Sides; 4] = [const { Mutex::new((None, None)) }; 4];

fn app<const N: usize>() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(|kind, params| {
            let (web, worker) = *SIDES[N].lock().unwrap();
            let refused = match params["role"].as_str() {
                Some("worker") => worker,
                _ => web,
            };
            match refused {
                Some(code) if kind == action::INSTANCE_CONNECTION_ENVIRONMENT => {
                    Err(orbit_proto::ActionError::coded(code, "refused by the test"))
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
    fails(Some("process.target_inactive"), None);
    failed().await;
    assert_eq!((admitted(&s), unfinished(&s).await), (Vec::new(), false));

    // The web side has the environment, and the worker side does not.
    fails(None, Some("container.restart_failed"));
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
    *SIDES[2].lock().unwrap() = (None, Some("container.restart_failed"));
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
        let openings = records.endpoints(consumer, &access);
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
        .flat_map(|consumer| records.endpoints(consumer, &access))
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
