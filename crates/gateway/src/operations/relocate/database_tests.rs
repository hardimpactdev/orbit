//! `database` relocation against the fake agent: admission, the ordered per-server moves of mixed engines, a failure
//! before and after a server's switch and its continuation, a failed target preparation, a Gateway restart between two
//! servers, and the placement freeze.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use laravel::crypt::{Cipher, Encrypter};
use orbit_proto::{ActionError, action};
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, instance_on, state};
use crate::bus::fake::Agent;
use crate::db::{self, databases as ddb, instances as idb};

const SHA256: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

/// Healthy answers.
const OK: u8 = 0;
/// Server `my`'s first import fails: its transfer rolls back before the switch.
const IMPORT_FAILS: u8 = 1;
/// The first five Instance rebinds fail: server `my`'s transfer exhausts its attempts after the switch.
const REBIND_FAILS: u8 = 2;
/// The source's first retire of server `my` fails after the switch.
const RETIRE_FAILS: u8 = 3;
/// The target's `role.add` fails.
const ROLE_ADD_FAILS: u8 = 4;

fn agent(mode: u8) -> Arc<Agent> {
    let failed = AtomicBool::new(false);
    let rebinds = AtomicUsize::new(0);
    Agent::new(move |kind, params| {
        let slug = params["slug"].as_str().unwrap_or_default();
        Ok(match kind {
            action::ROLE_ADD if mode == ROLE_ADD_FAILS => {
                return Err("the role did not install".into());
            }
            action::DATABASE_SERVER_TRANSFER_EXPORT => {
                json!({"transfer": params["transfer"], "sha256": SHA256, "bytes": 4096})
            }
            action::DATABASE_SERVER_TRANSFER_IMPORT
                if mode == IMPORT_FAILS
                    && slug == "my"
                    && !failed.swap(true, Ordering::Relaxed) =>
            {
                return Err(ActionError::coded(
                    "database.server_transfer_archive_mismatch",
                    "the received archive is not the one that was sent",
                ));
            }
            action::DATABASE_SERVER_TRANSFER_IMPORT | action::DATABASE_SERVER_TRANSFER_RESTORE => {
                json!({"addresses": [params["address"]], "bridge_address": null, "lan_address": null,
                    "version": "1"})
            }
            action::INSTANCE_CONNECTION_ENVIRONMENT
                if mode == REBIND_FAILS && rebinds.fetch_add(1, Ordering::Relaxed) < 5 =>
            {
                return Err(ActionError::coded(
                    "instance.environment_failed",
                    "units failed",
                ));
            }
            action::INSTANCE_CONNECTION_ENVIRONMENT => {
                json!({"environment": {"status": "changed"}, "access": {"changed": true}})
            }
            action::DATABASE_SERVER_TRANSFER_RETIRE
                if mode == RETIRE_FAILS
                    && slug == "my"
                    && params["transfer"].is_null()
                    && !failed.swap(true, Ordering::Relaxed) =>
            {
                return Err(ActionError::coded("docker.failed", "volume in use"));
            }
            _ => json!({}),
        })
    })
}

fn app<const MODE: u8>() -> Application {
    crate::app::testing_with(|state| {
        state.bus = Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent(MODE)),
        );
    })
}

/// The servers the fleet runs on `src`, by slug, and the Instance attached to two of them.
struct Fleet {
    kv: i64,
    my: i64,
    pg: i64,
    shop: i64,
}

async fn online(agent: &Agent, name: &str, host: &str, roles: &[&str]) {
    let now = Utc::now();
    db::insert_node(name, host, &[], now).await.unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    crate::presence::test_seen(name, "0.1.0", now)
        .await
        .unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
}

async fn server(slug: &str, driver: &str, tag: &str, port: i64, node: &str) -> i64 {
    let now = Utc::now();
    let id = ddb::upsert_server(slug, driver, node, tag, port, now)
        .await
        .unwrap()
        .unwrap();
    ddb::root_password(id, &format!("{slug}-admin-secret"))
        .await
        .unwrap();
    ddb::set_server_active(id, "10.0.0.10", None, now)
        .await
        .unwrap();
    id
}

async fn attach(instance: i64, server: i64, slug: &str, driver: &str, prefix: &str) {
    let now = Utc::now();
    let database = ddb::insert_database(
        &ddb::NewDatabase {
            slug,
            driver,
            server_id: server,
            database: slug,
            locale: None,
            username: slug,
            password: "shop-secret",
            acl_rules: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    ddb::set_database_status(database, "active", now)
        .await
        .unwrap();
    ddb::set_target(instance, prefix, database, now)
        .await
        .unwrap();
}

/// Node `src` (10.0.0.10) runs PostgreSQL `pg`, MySQL `my` and Valkey `kv`; node `dst` (10.0.0.11) holds no role; node
/// `apps` (10.0.0.12) runs Instance `shop`, which attaches a database on `pg` and one on `my`.
async fn fleet(agent: &Agent) -> Fleet {
    online(agent, "src", "10.0.0.10", &["database"]).await;
    online(agent, "dst", "10.0.0.11", &[]).await;
    online(agent, "apps", "10.0.0.12", &["app-dev"]).await;
    let pg = server("pg", "pgsql", "18", 5432, "src").await;
    let my = server("my", "mysql", "8.4", 3306, "src").await;
    let kv = server("kv", "redis", "8.1", 6379, "src").await;
    let shop = instance_on("apps", "shop", "laravel-app", idb::status::ACTIVE).await;
    attach(shop, pg, "shop", "pgsql", "DB").await;
    attach(shop, my, "legacy", "mysql", "LEGACY_DB").await;
    Fleet { kv, my, pg, shop }
}

async fn relocate(s: &TestState) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        "/api/v1/nodes/dst/roles/database/relocate",
        Some(json!({"force": true, "from": "src"})),
    )
    .await
}

async fn node_of(id: i64) -> String {
    ddb::get_server_by_id(id).await.unwrap().unwrap().node
}

async fn role(node: &str) -> Option<String> {
    db::get_role(node, "database")
        .await
        .unwrap()
        .map(|r| r.status)
}

/// The slugs of the servers each order of `kind` in `runs` names, in order.
fn slugs(runs: &[crate::bus::fake::Run], kind: &str) -> Vec<String> {
    runs.iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.params["slug"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[laravel::test(app = app::<OK>)]
async fn moves_every_engine_in_slug_order_and_retires_the_source(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let f = fleet(&agent).await;

    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let input = &reply["data"]["input"];
    assert_eq!(input["server_ids"], json!([f.kv, f.my, f.pg]));
    // The Instance attached to two servers is held once.
    assert_eq!(input["instance_ids"], json!([f.shop]));
    let id = reply["data"]["id"].as_str().unwrap().to_owned();
    let done = finished(&s, &id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    for server in [f.kv, f.my, f.pg] {
        assert_eq!(node_of(server).await, "dst");
        let moved = ddb::get_server_by_id(server).await.unwrap().unwrap();
        assert_eq!(moved.status, "active");
        assert_eq!(moved.address.as_deref(), Some("10.0.0.11"));
    }
    assert_eq!(role("dst").await.as_deref(), Some("active"));
    assert_eq!(role("src").await, None);
    let env = idb::get(f.shop).await.unwrap().unwrap().environment;
    assert_eq!(env["DB_HOST"], "10.0.0.11");
    assert_eq!(env["LEGACY_DB_HOST"], "10.0.0.11");

    let runs = agent.runs();
    assert_eq!(
        slugs(&runs, action::DATABASE_SERVER_TRANSFER_EXPORT),
        ["kv", "my", "pg"]
    );
    // Each server's orders carry its own scope.
    let exports: Vec<&str> = runs
        .iter()
        .filter(|r| r.kind == action::DATABASE_SERVER_TRANSFER_EXPORT)
        .map(|r| r.order.rsplit('.').next().unwrap())
        .collect();
    let scopes: Vec<String> = [f.kv, f.my, f.pg]
        .iter()
        .map(|id| format!("s{id}-0"))
        .collect();
    assert_eq!(exports, scopes);
    // The target took the role before any export; the source lost it after the last retire.
    let position = |kind: &str| runs.iter().position(|r| r.kind == kind).unwrap();
    assert!(position(action::ROLE_ADD) < position(action::DATABASE_SERVER_TRANSFER_EXPORT));
    let role_remove = runs
        .iter()
        .rposition(|r| r.kind == action::ROLE_REMOVE && r.node == "src")
        .unwrap();
    let last_retire = runs
        .iter()
        .rposition(|r| r.kind == action::DATABASE_SERVER_TRANSFER_RETIRE)
        .unwrap();
    assert!(last_retire < role_remove);
    crate::api::tests::assert_operations_hold_none_of(&[
        "pg-admin-secret",
        "my-admin-secret",
        "kv-admin-secret",
        "shop-secret",
    ])
    .await;
}

#[laravel::test(app = app::<OK>)]
async fn an_empty_source_only_hands_the_role_over(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    online(&agent, "src", "10.0.0.10", &["database"]).await;
    // A public target is fine when nothing publishes on it.
    online(&agent, "dst", "203.0.113.11", &[]).await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["server_ids"], json!([]));
    assert_eq!(reply["data"]["input"]["instance_ids"], json!([]));
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(role("dst").await.as_deref(), Some("active"));
    assert_eq!(role("src").await, None);
    assert!(
        agent
            .runs()
            .iter()
            .all(|r| r.kind != action::DATABASE_SERVER_TRANSFER_EXPORT)
    );
}

#[laravel::test(app = app::<OK>)]
async fn admission_refuses_what_cannot_move_before_anything_changes(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let f = fleet(&agent).await;
    let refused = async |target: &str, code: &str| {
        let (status, reply) = call(
            &s,
            Method::POST,
            &format!("/api/v1/nodes/{target}/roles/database/relocate"),
            Some(json!({"force": true, "from": "src"})),
        )
        .await;
        assert_eq!(reply["error"]["code"], code, "{reply}");
        assert_ne!(status, StatusCode::ACCEPTED);
        assert_eq!(role(target).await, None);
        for server in [f.kv, f.my, f.pg] {
            let s = ddb::get_server_by_id(server).await.unwrap().unwrap();
            assert_eq!(s.node, "src");
            assert_ne!(s.status, "transferring");
        }
        let relocations: i64 =
            db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'node.role_relocate'")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
        assert_eq!(relocations, 0);
    };
    let now = Utc::now();

    // A server that does not run, or one on its way out, does not move.
    for status in ["failed", "removing"] {
        ddb::set_server_status(f.kv, status, None, now)
            .await
            .unwrap();
        refused("dst", "database.server_inactive").await;
    }
    ddb::set_server_status(f.kv, "active", None, now)
        .await
        .unwrap();

    // Another Operation holds a server.
    let running = uuid::Uuid::new_v4();
    s.locks.hold(
        running,
        "database_server.create",
        &[crate::locks::Key::new(
            crate::locks::ResourceKind::DatabaseServer,
            f.pg.to_string(),
        )],
    );
    refused("dst", "operation.target_busy").await;
    s.locks.release(running);

    // An attached Instance runs an Operation.
    s.locks.hold(
        running,
        "instance.deploy",
        &[crate::operations::instances::instance_key(f.shop)],
    );
    refused("dst", "instance.lifecycle_busy").await;
    s.locks.release(running);

    // The target already publishes a server's port.
    let other = ddb::upsert_server("other", "pgsql", "dst", "18", 5432, now)
        .await
        .unwrap()
        .unwrap();
    refused("dst", "database.server_port_in_use").await;
    ddb::delete_server(other).await.unwrap();

    // A target without a private address, and one that is offline.
    online(&agent, "public", "203.0.113.20", &[]).await;
    refused("public", "validation.failed").await;
    db::insert_node("cold", "10.0.0.21", &[], now)
        .await
        .unwrap();
    db::record_seal_key("cold", &agent.seal_key("cold"))
        .await
        .unwrap();
    refused("cold", "database.node_offline").await;

    assert!(agent.runs().is_empty());
}

#[laravel::test(app = app::<OK>)]
async fn a_running_relocation_freezes_server_placement_on_both_nodes(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    fleet(&agent).await;
    online(&agent, "far", "10.0.0.13", &["database"]).await;
    server("far", "pgsql", "18", 5433, "far").await;
    let running = crate::operations::record(
        "dst",
        crate::operations::relocate::KIND,
        json!({"role": "database", "from": "src"}),
    )
    .await
    .unwrap();

    // No new server lands on the source or the target.
    for node in ["src", "dst"] {
        let (status, reply) = call(
            &s,
            Method::POST,
            "/api/v1/database-servers",
            Some(json!({"slug": format!("new-{node}"), "node": node, "driver": "pgsql"})),
        )
        .await;
        let refused = (status, reply["error"]["code"].clone());
        if node == "src" {
            assert_eq!(
                refused,
                (StatusCode::CONFLICT, json!("operation.target_busy")),
                "{reply}"
            );
        } else {
            // The target holds no database role yet.
            assert_eq!(refused.0, StatusCode::CONFLICT, "{reply}");
        }
    }
    assert!(ddb::get_server("new-src").await.unwrap().is_none());
    // No independent transfer moves a server into the source.
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/database-servers/far/transfer",
        Some(json!({"node": "src"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "operation.target_busy");
    // Nor out of it.
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/database-servers/pg/transfer",
        Some(json!({"node": "far"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "operation.target_busy");
    assert!(agent.runs().is_empty());

    // Once it ends, placement opens again.
    db::sql("DELETE FROM operations WHERE id = ?1")
        .unwrap()
        .bind(running.id.to_string())
        .statement()
        .await
        .unwrap();
    let (status, reply) = call(
        &s,
        Method::POST,
        "/api/v1/database-servers",
        Some(json!({"slug": "new-src", "node": "src", "driver": "pgsql", "port": 5434})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
}

#[laravel::test(app = app::<IMPORT_FAILS>)]
async fn a_failure_before_a_switch_stops_the_move_and_a_continuation_finishes_it(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let f = fleet(&agent).await;

    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "role.relocate_incomplete", "{done}");
    let result = &done["result"];
    assert_eq!(result["moved_server_ids"], json!([f.kv]), "{done}");
    assert_eq!(result["remaining_server_ids"], json!([f.my, f.pg]));
    assert_eq!(result["failed_server_id"], f.my);
    assert_eq!(result["failed_server"], "my");
    assert_eq!(
        result["failed_code"],
        "database.server_transfer_archive_mismatch"
    );
    assert_eq!(result["switched"], Value::Null);
    // The moved server serves on the target; the failed one came back to the source and runs there.
    assert_eq!(node_of(f.kv).await, "dst");
    let back = ddb::get_server_by_id(f.my).await.unwrap().unwrap();
    assert_eq!(
        (back.node.as_str(), back.status.as_str()),
        ("src", "active")
    );
    assert_eq!(node_of(f.pg).await, "src");
    assert_eq!(role("dst").await.as_deref(), Some("active"));
    assert_eq!(role("src").await.as_deref(), Some("active"));
    let new = agent.runs().len();

    // A continuation does not retake the role: it moves what is left and retires the source.
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["server_ids"], json!([f.my, f.pg]));
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["continued"], true, "{done}");
    for server in [f.kv, f.my, f.pg] {
        assert_eq!(node_of(server).await, "dst");
    }
    assert_eq!(role("src").await, None);
    let runs = agent.runs();
    assert!(runs[new..].iter().all(|r| r.kind != action::ROLE_ADD));
    assert_eq!(
        slugs(&runs[new..], action::DATABASE_SERVER_TRANSFER_EXPORT),
        ["my", "pg"]
    );
}

/// A server that switched goes forward only: the continuation finishes its rebinds and its source cleanup without
/// exporting it again or starting it on the source.
async fn continues_after_the_switch(s: &TestState, f: &Fleet, code: &str) {
    let agent = s.bus.agent().unwrap().clone();
    let (status, reply) = relocate(s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "role.relocate_incomplete", "{done}");
    let result = &done["result"];
    assert_eq!(result["moved_server_ids"], json!([f.kv]), "{done}");
    assert_eq!(result["remaining_server_ids"], json!([f.pg]));
    assert_eq!(result["failed_server_id"], f.my);
    assert_eq!(result["failed_code"], code);
    assert_eq!(result["switched"]["plan"]["server_id"], f.my);
    assert_eq!(result["switched"]["address"], "10.0.0.11");
    // The switched server stays on the target; nothing restores it on the source.
    assert_eq!(node_of(f.my).await, "dst");
    assert_eq!(node_of(f.pg).await, "src");
    let runs = agent.runs();
    assert!(
        runs.iter()
            .all(|r| r.kind != action::DATABASE_SERVER_TRANSFER_RESTORE)
    );
    let new = runs.len();

    let (status, reply) = relocate(s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let input = &reply["data"]["input"];
    assert_eq!(input["server_ids"], json!([f.my, f.pg]));
    assert_eq!(input["switched"]["plan"]["server_id"], f.my);
    let done = finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    for server in [f.kv, f.my, f.pg] {
        assert_eq!(node_of(server).await, "dst");
    }
    assert_eq!(role("src").await, None);
    let runs = agent.runs();
    let later = &runs[new..];
    assert!(later.iter().all(|r| r.kind != action::ROLE_ADD));
    assert!(
        later
            .iter()
            .all(|r| r.kind != action::DATABASE_SERVER_TRANSFER_RESTORE)
    );
    assert_eq!(
        slugs(later, action::DATABASE_SERVER_TRANSFER_EXPORT),
        ["pg"]
    );
    assert_eq!(
        slugs(later, action::DATABASE_SERVER_TRANSFER_RETIRE),
        ["my", "pg"]
    );
    let env = idb::get(f.shop).await.unwrap().unwrap().environment;
    assert_eq!(env["LEGACY_DB_HOST"], "10.0.0.11");
}

#[laravel::test(app = app::<REBIND_FAILS>)]
async fn a_failure_after_a_switch_continues_forward_through_the_rebinds(app: Application) {
    let s = state(&app).await;
    let f = fleet(s.bus.agent().unwrap()).await;
    continues_after_the_switch(&s, &f, "database.server_transfer_incomplete").await;
}

#[laravel::test(app = app::<RETIRE_FAILS>)]
async fn a_failed_source_cleanup_continues_forward_through_the_retire(app: Application) {
    let s = state(&app).await;
    let f = fleet(s.bus.agent().unwrap()).await;
    continues_after_the_switch(&s, &f, "database.server_transfer_cleanup_failed").await;
}

#[laravel::test(app = app::<ROLE_ADD_FAILS>)]
async fn a_failed_target_preparation_moves_no_server(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let f = fleet(&agent).await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    for server in [f.kv, f.my, f.pg] {
        assert_eq!(node_of(server).await, "src");
    }
    assert_eq!(role("dst").await, None);
    assert_eq!(role("src").await.as_deref(), Some("active"));
    assert!(
        agent
            .runs()
            .iter()
            .all(|r| r.kind != action::DATABASE_SERVER_TRANSFER_EXPORT)
    );
}

/// The first Gateway stops while the agent holds the receipt of the second server's export; the second Gateway resumes
/// the relocation on the same database file. The first server's transfer is not run again, the second's export is
/// answered from the agent's journal, and every server ends on the target.
#[test]
fn a_restart_between_two_server_transfers_resumes_with_the_next_server() {
    let dir =
        std::env::temp_dir().join(format!("orbit-relocate-database-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = agent(OK);

    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (id, f) = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&first).await;
        let f = fleet(&agent).await;
        agent.hold_nth_kind(action::DATABASE_SERVER_TRANSFER_EXPORT, 2);
        let (status, reply) = relocate(&s).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let id = reply["data"]["id"].as_str().unwrap().to_owned();
        let reached = || {
            agent
                .runs()
                .iter()
                .filter(|r| r.kind == action::DATABASE_SERVER_TRANSFER_EXPORT)
                .count()
                >= 2
        };
        for _ in 0..300 {
            if reached() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(reached(), "the second export never ran");
        (id, f)
    }));
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let s = state(&second).await;
        for node in ["src", "dst", "apps"] {
            crate::presence::test_seen(node, "0.1.0", Utc::now())
                .await
                .unwrap();
        }
        crate::operations::resume(&s).await.unwrap();
        let done = finished(&s, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        let mut orders: Vec<_> = runs.iter().map(|r| r.order.clone()).collect();
        orders.sort();
        orders.dedup();
        assert_eq!(orders.len(), runs.len(), "an order ran twice: {runs:?}");
        assert!(
            !agent.resent().is_empty(),
            "the resumed job sent nothing again"
        );
        assert_eq!(
            slugs(&runs, action::DATABASE_SERVER_TRANSFER_EXPORT),
            ["kv", "my", "pg"]
        );
        assert_eq!(
            runs.iter().filter(|r| r.kind == action::ROLE_ADD).count(),
            1
        );
        for server in [f.kv, f.my, f.pg] {
            assert_eq!(node_of(server).await, "dst");
        }
        assert_eq!(role("src").await, None);
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}
