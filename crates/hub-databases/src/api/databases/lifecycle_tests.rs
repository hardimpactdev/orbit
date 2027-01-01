//! Create, retry, repair and destroy of Instance-owned databases against a scripted agent: what the Hub records
//! and which ownership it lets the node assume.

use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use laravel::Application;
use serde_json::{Value, json};

use super::{action, ddb};
use crate::api::tests::{TestState, call, finished, state};
use orbit_hub_test_support::databases::{create, destroy, pg_with_instance};

/// Answers by database name: `taken` is someone else's (`database.name_conflict`), `broken` fails after the name
/// check, `unrepairable` fails every repair, `flaky` fails its first run. Everything else succeeds.
static UNREPAIRABLE_CREATED: AtomicBool = AtomicBool::new(false);
static FLAKY_FAILED: AtomicBool = AtomicBool::new(false);

fn answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    if kind == action::DATABASE_CREATE {
        match params["database"].as_str() {
            Some("taken") => {
                return Err(orbit_proto::ActionError::coded(
                    "database.name_conflict",
                    "the server already holds a login or database named taken",
                ));
            }
            Some("broken") => {
                return Err(orbit_proto::ActionError::coded(
                    "database.query_failed",
                    "the database statement failed",
                ));
            }
            // The first run fails; every later one succeeds.
            Some("flaky") if !FLAKY_FAILED.swap(true, Ordering::SeqCst) => {
                return Err(orbit_proto::ActionError::coded(
                    "database.owner_login_failed",
                    "owner identity query failed",
                ));
            }
            // Its first create makes the owner; a repair adopts it and fails.
            Some("unrepairable") if UNREPAIRABLE_CREATED.swap(true, Ordering::SeqCst) => {
                return Err(orbit_proto::ActionError::coded(
                    "database.query_failed",
                    "failed to create database",
                ));
            }
            _ => {}
        }
    }
    Ok(json!({"restarted": kind == action::DATABASE_SERVER_RESTART}))
}

fn scripted_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(answer);
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

fn last(s: &TestState, kind: &str) -> Value {
    let agent = s.bus.agent().unwrap().clone();
    agent
        .runs()
        .into_iter()
        .rfind(|r| r.kind == kind)
        .unwrap()
        .params
}

/// A foreign name gives the reserved record back, and an Instance-owned record whose create did not adopt its owner
/// never lets destroy take an untagged owner as Orbit's.
#[laravel::test(app = scripted_app)]
async fn failed_create_releases_a_conflicting_database_reservation(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;

    // The server already holds `taken` (or its owner) and Orbit did not make it: the create fails and keeps nothing.
    let done = create(
        &s,
        json!({"slug": "taken", "server": "pg", "instance_id": inst}),
    )
    .await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        ddb::get_database("taken").await.unwrap().is_none(),
        "a refused foreign name leaves no record"
    );

    // A create that fails after the name check keeps its record; destroying it adopts nothing.
    let done = create(
        &s,
        json!({"slug": "broken", "server": "pg", "instance_id": inst}),
    )
    .await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        ddb::get_database("broken").await.unwrap().unwrap().status,
        "failed"
    );
    let done = destroy(&s, "broken").await;
    assert_eq!(done["status"], "succeeded", "{done}");

    // A shared owner stays adopted for the record that adopted it, even after the first record is gone.
    for slug in ["shop-main", "shop-billing"] {
        let done = create(
            &s,
            json!({"slug": slug, "server": "pg", "instance_id": inst}),
        )
        .await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    let done = destroy(&s, "shop-main").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let params = last(&s, action::DATABASE_DESTROY);
    assert_eq!(params["drop_owner"], false);
    let done = destroy(&s, "shop-billing").await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let params = last(&s, action::DATABASE_DESTROY);
    assert_eq!(params["drop_owner"], true);
}

/// Only an active database of the Instance lends its owner: a failed one may hold a login Orbit did not make, so a
/// second create never adopts it or overwrites its password.
#[laravel::test(app = scripted_app)]
async fn a_failed_instance_database_never_lends_its_owner(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;
    let done = create(
        &s,
        json!({"slug": "broken", "server": "pg", "instance_id": inst}),
    )
    .await;
    assert_eq!(done["status"], "failed", "{done}");
    let failed = ddb::get_database("broken").await.unwrap().unwrap();
    let creates = |s: &TestState| {
        let agent = s.bus.agent().unwrap().clone();
        agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::DATABASE_CREATE)
            .count()
    };
    let before = creates(&s);

    // The failed record still holds the owner name, so the next create refuses instead of taking the login over.
    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections",
        Some(json!({"slug": "shop-next", "server": "pg", "instance_id": inst})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "database.name_conflict");
    assert_eq!(creates(&s), before, "no create reaches the node");
    assert!(ddb::get_database("shop-next").await.unwrap().is_none());
    assert_eq!(
        ddb::get_database("broken")
            .await
            .unwrap()
            .unwrap()
            .password
            .as_str(),
        failed.password.as_str()
    );

    // Once the failed record is gone, the Instance gets a fresh owner of its own.
    assert_eq!(destroy(&s, "broken").await["status"], "succeeded");
    let done = create(
        &s,
        json!({"slug": "shop-next", "server": "pg", "instance_id": inst}),
    )
    .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let fresh = ddb::get_database("shop-next").await.unwrap().unwrap();
    assert_ne!(fresh.password.as_str(), failed.password.as_str());
}

/// A repair that fails reports the failure on its Operation and leaves the database active and leasable.
#[laravel::test(app = scripted_app)]
async fn a_failed_pool_repair_keeps_the_database_active(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;
    let body =
        json!({"slug": "unrepairable", "server": "pg", "instance_id": inst, "test_processes": 1});
    let done = create(&s, body.clone()).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    // The identical request repairs the pool; the node refuses it.
    let done = create(&s, body).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["input"]["repair"], true, "{done}");
    assert_eq!(
        ddb::get_database("unrepairable")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    let (status, lease) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections/unrepairable/test-pool/lease",
        Some(json!({"holder": "pest-worker-1"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{lease}");
}

/// The identical request after a failed create retries it on the same record with its names, password and create
/// attempt; a different request, or one after the retry window, still meets the slug.
#[laravel::test(app = scripted_app)]
async fn the_identical_request_retries_a_failed_create(app: Application) {
    let s = state(&app).await;
    let inst = pg_with_instance(&s).await;
    let body = json!({"slug": "flaky", "server": "pg", "instance_id": inst, "test_processes": 2});
    let done = create(&s, body.clone()).await;
    assert_eq!(done["status"], "failed", "{done}");
    let failed = ddb::get_database("flaky").await.unwrap().unwrap();
    assert_eq!(failed.status, "failed");
    let first = last(&s, action::DATABASE_CREATE);

    // A different request meets the slug.
    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/database-connections",
        Some(json!({"slug": "flaky", "server": "pg", "instance_id": inst, "test_processes": 3})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "database.slug_conflict");

    let done = create(&s, body.clone()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["input"]["retry"], true, "{done}");
    let retried = last(&s, action::DATABASE_CREATE);
    for key in ["password", "username", "databases"] {
        assert_eq!(retried[key], first[key], "{key}");
    }
    let active = ddb::get_database("flaky").await.unwrap().unwrap();
    assert_eq!((active.id, active.status.as_str()), (failed.id, "active"));

    // Past the retry window a failed record stays until it is destroyed.
    ddb::set_database_status(
        active.id,
        "failed",
        chrono::Utc::now() - chrono::TimeDelta::hours(25),
    )
    .await
    .unwrap();
    let (status, res) = call(&s, Method::POST, "/api/v1/database-connections", Some(body)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "database.slug_conflict");
}

#[laravel::test(app = scripted_app)]
async fn charter_destroy_can_retry_after_the_hub_delete_fails(app: Application) {
    let s = state(&app).await;
    pg_with_instance(&s).await;
    let done = create(&s, json!({"slug": "retry-drop", "server": "pg"})).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    // Simulate a Hub write failure after the node successfully dropped the database.
    let exec = |sql| async move {
        crate::db::sql(sql).unwrap().statement().await.unwrap();
    };
    exec(
        "CREATE TRIGGER refuse_delete BEFORE DELETE ON database_connections
          BEGIN SELECT RAISE(ABORT, 'delete failed'); END",
    )
    .await;
    assert_eq!(destroy(&s, "retry-drop").await["status"], "failed");
    assert_eq!(last(&s, action::DATABASE_DESTROY)["database"], "retry_drop");
    assert_eq!(
        ddb::get_database("retry-drop")
            .await
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );

    exec("DROP TRIGGER refuse_delete").await;
    assert_eq!(destroy(&s, "retry-drop").await["status"], "succeeded");
    assert!(ddb::get_database("retry-drop").await.unwrap().is_none());
}

#[laravel::test(app = scripted_app)]
async fn server_destroy_can_retry_after_the_hub_delete_fails(app: Application) {
    let s = state(&app).await;
    super::tests::active_agent_pg_server(s.bus.agent().unwrap()).await;
    let destroy_server = || async {
        let (status, res) = call(&s, Method::DELETE, "/api/v1/database-servers/pg", None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(&s, res["data"]["id"].as_str().unwrap()).await
    };
    let exec = |sql| async move {
        crate::db::sql(sql).unwrap().statement().await.unwrap();
    };
    exec(
        "CREATE TRIGGER refuse_delete BEFORE DELETE ON database_servers
          BEGIN SELECT RAISE(ABORT, 'delete failed'); END",
    )
    .await;
    assert_eq!(destroy_server().await["status"], "failed");
    assert_eq!(
        ddb::get_server("pg").await.unwrap().unwrap().status,
        "failed"
    );

    exec("DROP TRIGGER refuse_delete").await;
    assert_eq!(destroy_server().await["status"], "succeeded");
    assert!(ddb::get_server("pg").await.unwrap().is_none());
}

#[laravel::test(app = scripted_app)]
async fn charter_interrupted_destroy_leaves_the_database_retryable(app: Application) {
    let s = state(&app).await;
    pg_with_instance(&s).await;
    let done = create(&s, json!({"slug": "retry-drop", "server": "pg"})).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let d = ddb::get_database("retry-drop").await.unwrap().unwrap();
    ddb::set_database_status(d.id, "removing", chrono::Utc::now())
        .await
        .unwrap();
    let op = crate::operations::record(
        "db",
        super::kind::DESTROY,
        json!({"slug": d.slug, "previous": "active"}),
    )
    .await
    .unwrap();

    crate::operations::resume(&s, |_, op| panic!("unexpected durable job {}", op.kind))
        .await
        .unwrap();
    let done = finished(&s, &op.id.to_string()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        done["error"]
            .as_str()
            .unwrap()
            .starts_with("operation.interrupted:")
    );
    assert_eq!(
        ddb::get_database("retry-drop")
            .await
            .unwrap()
            .unwrap()
            .status,
        "failed"
    );
    assert_eq!(destroy(&s, "retry-drop").await["status"], "succeeded");
}

/// A person restarts a server, whose container is then made anew. Nothing else of the Hub asks for that, and a failure leaves the server
/// active, as the node has the container from before run again.
#[laravel::test(app = scripted_app)]
async fn only_a_person_restarts_a_server(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let server = orbit_hub_test_support::databases::active_agent_pg_server(&agent).await;
    let path = "/api/v1/database-servers/pg/restart";
    let (status, res) = call(&s, Method::POST, path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "database_server.restart");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(!done.to_string().contains("pg-admin-secret"));
    // It is an order of its own. An agent that does not know it could take an option of the create for none.
    let params = last(&s, action::DATABASE_SERVER_RESTART);
    assert_eq!(params["slug"], "pg");
    assert_eq!(
        (&params["address"], &params["tag"]),
        (&json!("10.0.0.5"), &json!("18"))
    );
    let now = async || ddb::get_server("pg").await.unwrap().unwrap();
    assert_eq!(now().await.status, "active");

    // What Orbit does by itself when the bridge of the node changes is no restart.
    let before = agent.runs().len();
    super::rebind_server(&s, &now().await).await.unwrap();
    let asked: Vec<_> = agent.runs().drain(before..).map(|run| run.kind).collect();
    assert_eq!(asked, [action::DATABASE_SERVER_CREATE]);

    let orders = agent.runs().len();
    for (status, code) in [
        ("failed", "database.server_inactive"),
        ("transferring", "database.server_inactive"),
    ] {
        ddb::set_server_status(server, status, None, chrono::Utc::now())
            .await
            .unwrap();
        let (refused, res) = call(&s, Method::POST, path, None).await;
        assert_eq!(
            (refused, &res["error"]["code"]),
            (StatusCode::CONFLICT, &json!(code))
        );
    }
    ddb::set_server_status(server, "active", None, chrono::Utc::now())
        .await
        .unwrap();
    let held = s.locks.try_claim([crate::locks::Key::new(
        crate::locks::ResourceKind::DatabaseServer,
        server.to_string(),
    )]);
    let (refused, res) = call(&s, Method::POST, path, None).await;
    assert_eq!(
        (refused, &res["error"]["code"]),
        (StatusCode::CONFLICT, &json!("operation.target_busy"))
    );
    drop(held);
    let (missing, _) = call(
        &s,
        Method::POST,
        "/api/v1/database-servers/none/restart",
        None,
    )
    .await;
    assert_eq!(missing, StatusCode::NOT_FOUND);
    assert_eq!(agent.runs().len(), orders);
}

fn without_a_container() -> Application {
    crate::app::testing_with(|s| {
        let missing = |_: &str, _: &Value| {
            let why = "there is no container to restart";
            let code = "database.server_container_missing";
            Err(orbit_proto::ActionError::coded(code, why))
        };
        let agent = crate::bus::fake::Agent::new(missing);
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// The node has no container of Orbit to restart, or could not get a new one to answer.
#[laravel::test(app = without_a_container)]
async fn a_restart_that_fails_leaves_the_server_active(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    orbit_hub_test_support::databases::active_agent_pg_server(&agent).await;
    let (_, res) = call(
        &s,
        Method::POST,
        "/api/v1/database-servers/pg/restart",
        None,
    )
    .await;
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        done["error_code"], "database.server_container_missing",
        "{done}"
    );
    let server = ddb::get_server("pg").await.unwrap().unwrap();
    assert_eq!(
        (&*server.status, server.address.as_deref()),
        ("active", Some("10.0.0.5"))
    );
}

/// What an agent answers that ran the server as it is, which is a success for a create.
fn nothing_changed() -> Value {
    json!({
        "container": "orbit-pg", "port": 5432, "version": "18.1", "changed": false,
        "addresses": ["10.0.0.5"], "bridge_address": null, "lan_address": null,
    })
}

/// An agent of an earlier release. It takes every create, also one of a server that runs, and leaves that as it is.
fn an_older_agent() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
            "database_server.restart" => Err(orbit_proto::ActionError::coded(
                "action.unknown",
                format!("unknown action kind: {kind}"),
            )),
            _ => Ok(nothing_changed()),
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// One that answers a restart as it does a create.
fn an_agent_that_does_not_say_so() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(nothing_changed()));
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

async fn a_restart_needs_a_newer_agent(app: &Application) {
    let s = state(app).await;
    let agent = s.bus.agent().unwrap().clone();
    orbit_hub_test_support::databases::active_agent_pg_server(&agent).await;
    let orders = agent.runs().len();
    let path = "/api/v1/database-servers/pg/restart";
    let (status, res) = call(&s, Method::POST, path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(
        (&done["status"], &done["error_code"]),
        (&json!("failed"), &json!("database.agent_upgrade_required")),
        "{done}"
    );
    assert!(!done.to_string().contains("pg-admin-secret"));
    // It is asked for nothing but the restart, and the server goes on as it was.
    let asked: Vec<_> = agent.runs().drain(orders..).map(|run| run.kind).collect();
    assert_eq!(asked, ["database_server.restart"]);
    let server = ddb::get_server("pg").await.unwrap().unwrap();
    assert_eq!(
        (&*server.status, server.address.as_deref()),
        ("active", Some("10.0.0.5"))
    );
}

/// The Hub can be newer than the agent of a node. That one cannot restart a server, and its answer is no success.
#[laravel::test(app = an_older_agent)]
async fn an_older_agent_completes_no_restart(app: Application) {
    a_restart_needs_a_newer_agent(&app).await;
}

#[laravel::test(app = an_agent_that_does_not_say_so)]
async fn a_restart_without_an_acknowledgement_is_no_success(app: Application) {
    a_restart_needs_a_newer_agent(&app).await;
}
