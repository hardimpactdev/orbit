//! `database:server:transfer` against a scripted agent: admission, the ordered cold move, the ownership switch and the
//! rebind of attached Instances, the rollback before the switch, and the failures after it.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::ActionError;
use serde_json::{Value, json};

use super::{action, ddb};
use crate::api::tests::{TestState, assert_operations_hold_none_of, call, finished, state};
use crate::db::{self, instances as idb};
use crate::operations;
use orbit_hub_core::testing::wire;
use orbit_hub_test_support::databases::active_agent_pg_server;

const SHA256: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

/// The agent's answer on `node`: the import binds node `db2`'s private address.
fn moved(_node: &str, kind: &str, params: &Value) -> Result<Value, ActionError> {
    Ok(match kind {
        action::DATABASE_SERVER_TRANSFER_EXPORT => {
            let mut receipt =
                json!({"transfer": params["transfer"], "sha256": SHA256, "bytes": 4096});
            if params["carrier"] == "bulk" {
                receipt["carrier"] = json!("bulk");
            }
            receipt
        }
        action::DATABASE_SERVER_TRANSFER_IMPORT | action::DATABASE_SERVER_TRANSFER_RESTORE => {
            json!({"addresses": [params["address"]], "bridge_address": null, "lan_address": null,
                "version": "18.1"})
        }
        action::INSTANCE_CONNECTION_ENVIRONMENT => {
            json!({"environment": {"status": "changed"}, "access": {"changed": true}})
        }
        _ => json!({}),
    })
}

fn import_fails(node: &str, kind: &str, params: &Value) -> Result<Value, ActionError> {
    if kind == action::DATABASE_SERVER_TRANSFER_IMPORT {
        return Err(ActionError::coded(
            "database.server_transfer_archive_mismatch",
            "the received archive is not the one that was sent",
        ));
    }
    moved(node, kind, params)
}

fn destination_refuses(node: &str, kind: &str, params: &Value) -> Result<Value, ActionError> {
    if kind == action::DATABASE_SERVER_TRANSFER_IMPORT {
        return Err(ActionError::coded(
            "database.server_transfer_destination_exists",
            "the node already holds orbit-db-pg or orbit-pg-data",
        ));
    }
    moved(node, kind, params)
}

fn rebind_fails(node: &str, kind: &str, params: &Value) -> Result<Value, ActionError> {
    if kind == action::INSTANCE_CONNECTION_ENVIRONMENT {
        return Err(ActionError::coded(
            "instance.environment_failed",
            "units failed",
        ));
    }
    moved(node, kind, params)
}

fn retire_fails(node: &str, kind: &str, params: &Value) -> Result<Value, ActionError> {
    if kind == action::DATABASE_SERVER_TRANSFER_RETIRE {
        return Err(ActionError::coded("docker.failed", "volume in use"));
    }
    moved(node, kind, params)
}

fn with(answer: fn(&str, &str, &Value) -> Result<Value, ActionError>, s: &mut crate::AppState) {
    let agent = crate::bus::fake::Agent::new_with_node(answer);
    s.bus = std::sync::Arc::new(
        crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
    );
}

fn moving_app() -> Application {
    crate::app::testing_with(|s| with(moved, s))
}

fn import_failing_app() -> Application {
    crate::app::testing_with(|s| with(import_fails, s))
}

fn destination_refusing_app() -> Application {
    crate::app::testing_with(|s| with(destination_refuses, s))
}

fn rebind_failing_app() -> Application {
    crate::app::testing_with(|s| with(rebind_fails, s))
}

fn retire_failing_app() -> Application {
    crate::app::testing_with(|s| with(retire_fails, s))
}

/// Server `pg` on node `db` (10.0.0.5, bridge 10.253.0.1), node `db2` (10.0.0.6) with an active database role, both
/// online with the agent's seal keys, and an Instance on `db` attaching database `shop` on `pg` under `DB`, its `.env`
/// pointing at the bridge. Answers the Instance's id.
async fn fleet(s: &TestState) -> i64 {
    let agent = s.bus.agent().unwrap().clone();
    let server = active_agent_pg_server(&agent).await;
    let now = Utc::now();
    db::insert_node("db2", "10.0.0.6", &["database".into()], now)
        .await
        .unwrap();
    db::set_role("db2", "database", "active", now)
        .await
        .unwrap();
    db::record_seal_key("db2", &agent.seal_key("db2"))
        .await
        .unwrap();
    crate::presence::test_seen("db2", "0.1.0", now)
        .await
        .unwrap();
    let instance = crate::api::tests::instance_on("db", "shop", "laravel-app", "active").await;
    let database = ddb::insert_database(
        &ddb::NewDatabase {
            slug: "shop",
            driver: "pgsql",
            server_id: server,
            database: "shop",
            locale: None,
            username: "shop",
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
    ddb::set_target(instance, "DB", database, now)
        .await
        .unwrap();
    let mut env = idb::get(instance).await.unwrap().unwrap().environment;
    for (key, value) in [
        ("DB_CONNECTION", "pgsql"),
        ("DB_HOST", "10.253.0.1"),
        ("DB_PORT", "5432"),
        ("DB_DATABASE", "shop"),
        ("DB_USERNAME", "shop"),
        ("DB_PASSWORD", "shop-secret"),
    ] {
        env.insert(key.into(), json!(value));
    }
    idb::set_environment(instance, &env, now).await.unwrap();
    instance
}

async fn start(s: &TestState, node: &str) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        "/api/v1/database-servers/pg/transfer",
        Some(json!({"node": node})),
    )
    .await
}

async fn transfer(s: &TestState) -> Value {
    let (status, res) = start(s, "db2").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "database_server.transfer");
    finished(s, res["data"]["id"].as_str().unwrap()).await
}

/// The transfer's orders as `(node, kind)`, in the order the agent ran them.
fn moves(s: &TestState) -> Vec<(String, String)> {
    s.bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .map(|r| (r.node, r.kind))
        .collect()
}

fn pair(node: &str, kind: &str) -> (String, String) {
    (node.to_owned(), kind.to_owned())
}

async fn server() -> ddb::Server {
    ddb::get_server("pg").await.unwrap().unwrap()
}

fn code(res: &Value) -> &str {
    res["error"]["code"].as_str().unwrap_or_default()
}

/// The source stops and exports, the destination imports the verified archive, the server switches to the destination,
/// the attached Instance's `.env` and access point at the new address, and only then the source retires the server.
#[laravel::test(app = moving_app)]
async fn a_transfer_moves_the_server_and_rebinds_its_instances(app: Application) {
    let s = state(&app).await;
    let instance = fleet(&s).await;
    let done = transfer(&s).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        moves(&s),
        vec![
            pair("db", action::DATABASE_SERVER_TRANSFER_EXPORT),
            pair("db2", action::DATABASE_SERVER_TRANSFER_IMPORT),
            pair("db", action::INSTANCE_CONNECTION_ENVIRONMENT),
            pair("db", action::DATABASE_SERVER_TRANSFER_RETIRE),
        ]
    );
    let runs = s.bus.agent().unwrap().runs();
    let op = done["id"].as_str().unwrap();
    assert_eq!(
        runs[0].order,
        format!("{op}.database-server.transfer-export.0")
    );
    let transfer = done["input"]["transfer"].as_str().unwrap();
    assert_eq!(runs[0].params["transfer"], transfer);
    assert_eq!(
        runs[0].params["bucket"],
        orbit_proto::object::out_bucket(&s.subject_prefix, &wire("db").await)
    );
    let import = &runs[1].params;
    assert_eq!(import["slug"], "pg");
    assert_eq!(import["address"], "10.0.0.6");
    assert_eq!(import["password"], "pg-admin-secret");
    assert_eq!(import["sha256"], SHA256);
    assert_eq!(import["bytes"], 4096);
    assert_eq!(import["transfer"], transfer);
    assert_eq!(
        runs[2].order,
        format!("{op}.instance.connection-environment.instance-{instance}")
    );
    let set = runs[2].params["environment"]["set"].as_array().unwrap();
    assert_eq!(set, &vec![json!({"key": "DB_HOST", "value": "10.0.0.6"})]);
    let endpoints = &runs[2].params["access"]["endpoints"];
    assert_eq!(endpoints, &json!([{"address": "10.0.0.6", "port": 5432}]));
    // The archive was checked and copied into the destination's in-bucket, then left both buckets.
    let objects = s.bus.agent().unwrap().object_moves().join("\n");
    assert!(
        objects.contains(&format!("(kept): {transfer}")),
        "{objects}"
    );

    let moved = server().await;
    assert_eq!(moved.node, "db2");
    assert_eq!(moved.address.as_deref(), Some("10.0.0.6"));
    assert_eq!(moved.bridge_address, None);
    assert_eq!(moved.status, "active");
    let env = idb::get(instance).await.unwrap().unwrap().environment;
    assert_eq!(env["DB_HOST"], "10.0.0.6");
    assert_eq!(done["result"]["destination"], "db2");
    assert_eq!(done["result"]["instances"], 1);
    assert_operations_hold_none_of(&["pg-admin-secret", "shop-secret"]).await;
}

/// Admission refuses what a move cannot do safely, before anything changes.
#[laravel::test(app = moving_app)]
async fn admission_refuses_an_unsafe_transfer(app: Application) {
    let s = state(&app).await;
    let instance = fleet(&s).await;
    let now = Utc::now();

    let (status, res) = call(
        &s,
        Method::POST,
        "/api/v1/database-servers/nope/transfer",
        Some(json!({"node": "db2"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
    let (status, res) = start(&s, "db").await;
    assert_eq!(
        (status, code(&res)),
        (StatusCode::CONFLICT, "database.same_node")
    );
    let (status, res) = start(&s, "ghost").await;
    assert_eq!(
        (status, code(&res)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed")
    );

    db::insert_node("web", "10.0.0.9", &[], now).await.unwrap();
    crate::presence::test_seen("web", "0.1.0", now)
        .await
        .unwrap();
    let (status, res) = start(&s, "web").await;
    assert_eq!(
        (status, code(&res)),
        (StatusCode::CONFLICT, "database.node_role_missing")
    );

    let other = ddb::upsert_server("pg2", "pgsql", "db2", "18", 5432, now)
        .await
        .unwrap()
        .unwrap();
    let (status, res) = start(&s, "db2").await;
    assert_eq!(
        (status, code(&res)),
        (StatusCode::CONFLICT, "database.server_port_in_use")
    );
    ddb::delete_server(other).await.unwrap();

    // An Operation on an attached Instance holds the server where it is.
    let running = uuid::Uuid::new_v4();
    s.locks.hold(
        running,
        "instance.deploy",
        &[operations::instances::instance_key(instance)],
    );
    let (status, res) = start(&s, "db2").await;
    assert_eq!(
        (status, code(&res)),
        (StatusCode::CONFLICT, "instance.lifecycle_busy")
    );
    s.locks.release(running);

    let pg = server().await;
    ddb::set_server_status(pg.id, "failed", None, now)
        .await
        .unwrap();
    let (status, res) = start(&s, "db2").await;
    assert_eq!(
        (status, code(&res)),
        (StatusCode::CONFLICT, "database.server_inactive")
    );
    assert!(moves(&s).is_empty());
    assert_eq!(server().await.node, "db");
}

/// While the server moves it is `transferring` and the Operation holds the server and its attached Instances: no other
/// Operation on either starts.
#[laravel::test(app = moving_app)]
async fn a_running_transfer_holds_the_server_and_its_instances(app: Application) {
    let s = state(&app).await;
    let instance = fleet(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    agent.hold_kind(action::DATABASE_SERVER_TRANSFER_IMPORT);
    let (status, res) = start(&s, "db2").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    agent.wait_for_held_receipt().await;

    assert_eq!(server().await.status, "transferring");
    assert!(
        operations::instances::busy(instance, &operations::instances::busy_kinds()).await,
        "the transfer holds the attached Instance"
    );
    let (status, again) = start(&s, "db2").await;
    assert_eq!(
        (status, code(&again)),
        (StatusCode::CONFLICT, "database.server_inactive")
    );
    let (status, destroy) = call(&s, Method::DELETE, "/api/v1/database-servers/pg", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{destroy}");

    s.bus.release_held();
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(!operations::instances::busy(instance, &operations::instances::busy_kinds()).await);
}

/// A failure before the switch leaves the server on the source: the destination retires what its import made and the
/// source starts the server again on its untouched volume, with its previous status. No Instance is touched.
#[laravel::test(app = import_failing_app)]
async fn a_failed_import_restores_the_source(app: Application) {
    let s = state(&app).await;
    let instance = fleet(&s).await;
    let done = transfer(&s).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        done["error_code"],
        "database.server_transfer_archive_mismatch"
    );
    assert_eq!(
        moves(&s),
        vec![
            pair("db", action::DATABASE_SERVER_TRANSFER_EXPORT),
            pair("db2", action::DATABASE_SERVER_TRANSFER_IMPORT),
            pair("db2", action::DATABASE_SERVER_TRANSFER_RETIRE),
            pair("db", action::DATABASE_SERVER_TRANSFER_RESTORE),
        ]
    );
    let runs = s.bus.agent().unwrap().runs();
    let op = done["id"].as_str().unwrap();
    assert_eq!(
        runs[2].order,
        format!("{op}.database-server.transfer-retire.rollback")
    );
    assert_eq!(runs[2].params["transfer"], done["input"]["transfer"]);
    assert_eq!(runs[3].params["address"], "10.0.0.5");
    assert_eq!(runs[3].params["transfer"], done["input"]["transfer"]);
    let back = server().await;
    assert_eq!(back.node, "db");
    assert_eq!(back.status, "active");
    assert_eq!(back.address.as_deref(), Some("10.0.0.5"));
    let env = idb::get(instance).await.unwrap().unwrap().environment;
    assert_eq!(env["DB_HOST"], "10.253.0.1");
}

/// A destination that already holds a container or volume for the slug (such as the volume `database:server:destroy`
/// keeps) refuses the import: the import made nothing there, so the rollback sends the destination no retire and only
/// restores the source.
#[laravel::test(app = destination_refusing_app)]
async fn a_refused_destination_is_never_retired(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let done = transfer(&s).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        done["error_code"],
        "database.server_transfer_destination_exists"
    );
    assert_eq!(
        moves(&s),
        vec![
            pair("db", action::DATABASE_SERVER_TRANSFER_EXPORT),
            pair("db2", action::DATABASE_SERVER_TRANSFER_IMPORT),
            pair("db", action::DATABASE_SERVER_TRANSFER_RESTORE),
        ]
    );
    let back = server().await;
    assert_eq!((back.node.as_str(), back.status.as_str()), ("db", "active"));
}

/// After the switch the server stays on the destination: a rebind that keeps failing is tried again with fresh order
/// ids, and the transfer fails as `database.server_transfer_incomplete` with the source never retired.
#[laravel::test(app = rebind_failing_app)]
async fn a_rebind_that_keeps_failing_leaves_the_server_on_the_destination(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let done = transfer(&s).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "database.server_transfer_incomplete");
    let runs = s.bus.agent().unwrap().runs();
    let rebinds: Vec<&str> = runs
        .iter()
        .filter(|r| r.kind == action::INSTANCE_CONNECTION_ENVIRONMENT)
        .map(|r| r.order.as_str())
        .collect();
    assert_eq!(rebinds.len(), 5);
    let mut distinct = rebinds.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), 5, "each attempt sends a fresh order id");
    assert!(
        !runs
            .iter()
            .any(|r| r.kind == action::DATABASE_SERVER_TRANSFER_RETIRE
                || r.kind == action::DATABASE_SERVER_TRANSFER_RESTORE)
    );
    let moved = server().await;
    assert_eq!(
        (moved.node.as_str(), moved.status.as_str()),
        ("db2", "active")
    );
}

/// A source that cannot retire the server leaves it running on the destination: `database.server_transfer_cleanup_failed`.
#[laravel::test(app = retire_failing_app)]
async fn a_failed_retire_keeps_the_moved_server(app: Application) {
    let s = state(&app).await;
    let instance = fleet(&s).await;
    let done = transfer(&s).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        done["error_code"],
        "database.server_transfer_cleanup_failed"
    );
    let moved = server().await;
    assert_eq!(
        (moved.node.as_str(), moved.status.as_str()),
        ("db2", "active")
    );
    let env = idb::get(instance).await.unwrap().unwrap().environment;
    assert_eq!(env["DB_HOST"], "10.0.0.6");
}

/// Between two ready nodes the archive moves over the bulk lane: offered, fetched and released before the import, with
/// nothing in an object bucket and no ticket in the Hub's records.
#[laravel::test(app = moving_app)]
async fn a_transfer_between_ready_nodes_uses_the_bulk_lane(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    crate::bulk::test_ready(&s, &["db", "db2"]).await;
    let agent = s.bus.agent().unwrap().clone();
    agent.hold_kind(action::DATABASE_SERVER_TRANSFER_IMPORT);
    let (status, res) = start(&s, "db2").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    agent.wait_for_held_receipt().await;
    // The steps go once the Operation settles: read them while the import runs.
    let steps: Option<String> = db::sql("SELECT group_concat(step || result) FROM operation_steps")
        .unwrap()
        .scalar()
        .await
        .unwrap();
    s.bus.release_held();
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        moves(&s)[..5],
        [
            pair("db", action::DATABASE_SERVER_TRANSFER_EXPORT),
            pair("db", action::BULK_OFFER),
            pair("db2", action::BULK_FETCH),
            pair("db", action::BULK_RELEASE),
            pair("db2", action::DATABASE_SERVER_TRANSFER_IMPORT),
        ]
    );
    let runs = s.bus.agent().unwrap().runs();
    assert_eq!(runs[0].params["carrier"], "bulk");
    assert!(runs[0].params.get("bucket").is_none());
    let ticket = runs[1].params["ticket"].as_str().unwrap();
    for used in [&runs[2], &runs[4]] {
        assert_eq!(used.params["ticket"], ticket);
        assert_eq!(used.params["sha256"], SHA256);
        assert_eq!(used.params["bytes"], 4096);
    }
    assert_eq!(runs[4].params["carrier"], "bulk");
    assert!(s.bus.agent().unwrap().object_moves().is_empty());
    let steps = steps.unwrap();
    assert!(steps.contains("forward.bulk_export") && steps.contains("forward.fetched"));
    assert!(!steps.contains(ticket) && !done.to_string().contains(ticket));
}

/// A failed import over the lane has both nodes drop the archive before the source starts again.
#[laravel::test(app = import_failing_app)]
async fn a_failed_bulk_import_releases_both_nodes(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    crate::bulk::test_ready(&s, &["db", "db2"]).await;
    let done = transfer(&s).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        moves(&s)[5..],
        [
            pair("db2", action::BULK_RELEASE),
            pair("db", action::BULK_RELEASE),
            pair("db2", action::DATABASE_SERVER_TRANSFER_RETIRE),
            pair("db", action::DATABASE_SERVER_TRANSFER_RESTORE),
        ]
    );
    assert!(s.bus.agent().unwrap().object_moves().is_empty());
    assert_eq!(server().await.node, "db");
}

/// An unpinned end takes the transfer over NATS; an end with another Hub's key ends it before the server stops.
#[laravel::test(app = moving_app)]
async fn a_conflicting_pin_stops_nothing_and_an_absent_one_falls_back(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    for (conflicting, fine) in [("db", "db2"), ("db2", "db")] {
        crate::bulk::test_ready(&s, &[fine]).await;
        crate::bulk::test_report(&s, conflicting, true, Some(&"A".repeat(43)));
        let done = transfer(&s).await;
        assert_eq!(done["error_code"], crate::bulk::PIN_MISMATCH, "{done}");
        assert!(moves(&s).is_empty(), "{:?}", moves(&s));
        assert!(agent.object_moves().is_empty());
        let kept = server().await;
        assert_eq!((kept.node.as_str(), kept.status.as_str()), ("db", "active"));
    }
    crate::bulk::test_ready(&s, &["db"]).await;
    crate::bulk::test_report(&s, "db2", true, None);
    let done = transfer(&s).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(!moves(&s).iter().any(|(_, kind)| kind.starts_with("bulk.")));
    let objects = agent.object_moves().join("\n");
    assert!(objects.contains("(kept): "), "{objects}");
}

/// The new Hub starts while an export that an earlier release asked for over NATS is still under way, is answered in the
/// node's journal, or is recorded, though both nodes are ready for the lane by now. No record of that release tells the
/// first two from a transfer that never began. The one export ends over NATS, and the archive leaves both buckets.
#[laravel::test(app = moving_app)]
async fn a_transfer_begun_over_nats_ends_over_nats(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    crate::bulk::test_ready(&s, &["db", "db2"]).await;
    let agent = s.bus.agent().unwrap().clone();
    let server = server().await;
    let kind = super::kind::SERVER_TRANSFER;
    let export = action::DATABASE_SERVER_TRANSFER_EXPORT;
    for (n, begun) in ["outstanding", "journaled", "recorded"]
        .into_iter()
        .enumerate()
    {
        let ends = [["db", "db2"], ["db2", "db"]][n % 2];
        let plan = super::transfer::Plan {
            server_id: server.id,
            slug: "pg".into(),
            driver: "pgsql".into(),
            source: ends[0].into(),
            destination: ends[1].into(),
            address: ["10.0.0.6", "10.0.0.5"][n % 2].into(),
            transfer: format!("former-transfer-{n}"),
            previous: "active".into(),
            instance_ids: Vec::new(),
        };
        let op = operations::record(&plan.source, kind, plan.input())
            .await
            .unwrap();
        let order = format!("{}.database-server.transfer-export.0", op.id);
        let answer = json!({"transfer": plan.transfer, "sha256": SHA256, "bytes": 4096});
        let step = async |step: &str, result: &Value| {
            db::put_operation_step(op.id, step, result, Utc::now())
                .await
                .unwrap();
        };
        step("forward.export_started", &json!({})).await;
        let (runs, moves) = (agent.runs().len(), agent.object_moves().len());
        match begun {
            "outstanding" => {
                agent.hold_kind(export);
                let bucket =
                    orbit_proto::object::out_bucket(&s.subject_prefix, &wire(ends[0]).await);
                let params = json!({"driver": "pgsql", "slug": "pg", "transfer": plan.transfer,
                    "bucket": bucket});
                let (state, node) = ((*s).clone(), plan.source.clone());
                let former = laravel::task::spawn(async move {
                    operations::send_order(&state, &node, export, params, order).await
                });
                agent.wait_for_held_receipt().await;
                former.abort();
            }
            "journaled" => agent.restore_receipt(
                orbit_proto::Receipt {
                    order,
                    result: orbit_proto::ActionResult::success(op.id, answer.clone()),
                },
                export,
            ),
            _ => step("forward.export", &answer).await,
        }
        operations::resume(&s, |s, op| super::transfer::resume(s, op).map(Into::into))
            .await
            .unwrap();
        if begun == "outstanding" {
            agent.wait_for_held_receipt().await;
            s.bus.release_held();
        }
        let done = finished(&s, &op.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{begun}: {done}");

        let sent: Vec<_> = agent.runs().split_off(runs);
        let kinds: Vec<_> = sent.iter().map(|r| r.kind.as_str()).collect();
        let mut expected = vec![
            action::DATABASE_SERVER_TRANSFER_IMPORT,
            action::DATABASE_SERVER_TRANSFER_RETIRE,
        ];
        if begun == "outstanding" {
            // The former Hub's order, the only one.
            expected.insert(0, export);
            assert!(sent[0].params["bucket"].is_string());
        }
        assert_eq!(kinds, expected, "{begun}");
        let import = &sent[sent.len() - 2].params;
        assert!(import.get("ticket").is_none() && import.get("carrier").is_none());
        let p = &s.subject_prefix;
        let (source, dest) = (
            format!("{p}-out-{}", wire(ends[0]).await),
            format!("{p}-in-{}", wire(ends[1]).await),
        );
        let name = &plan.transfer;
        assert_eq!(
            agent.object_moves()[moves..],
            [
                format!("{source} -> {dest} (kept): {name}"),
                format!("{source} -> deleted: {name}"),
                format!("{dest} -> deleted: {name}"),
            ],
            "{begun}"
        );
    }
}

/// A restarted Hub refuses a transfer whose destination could not read from the source before the server stops: no export
/// step is recorded, so no release sent one.
#[laravel::test(app = moving_app)]
async fn a_resumed_transfer_without_a_path_stops_no_server(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    crate::bulk::test_ready(&s, &["db", "db2"]).await;
    db::sql("UPDATE nodes SET host = '203.0.113.7', wireguard_ip = NULL, lan_ip = NULL WHERE name = 'db'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let plan = super::transfer::Plan {
        server_id: server().await.id,
        slug: "pg".into(),
        driver: "pgsql".into(),
        source: "db".into(),
        destination: "db2".into(),
        address: "10.0.0.6".into(),
        transfer: "pathless-0".into(),
        previous: "active".into(),
        instance_ids: Vec::new(),
    };
    let op = operations::record("db", super::kind::SERVER_TRANSFER, plan.input())
        .await
        .unwrap();
    operations::resume(&s, |s, op| super::transfer::resume(s, op).map(Into::into))
        .await
        .unwrap();
    let done = finished(&s, &op.id.to_string()).await;
    assert_eq!(done["error_code"], crate::bulk::NO_PATH, "{done}");
    assert!(moves(&s).is_empty(), "{:?}", moves(&s));
    assert_eq!(server().await.status, "active");
}

/// The Hub before the identities had copied the archive for the destination, recorded that and not yet sent the import when this Hub
/// took over. The archive is under the name that the destination still has. It is neither exported nor copied again, and leaves with
/// the import's receipt.
#[laravel::test(app = moving_app)]
async fn a_copy_that_an_earlier_hub_recorded_is_the_one_that_is_imported(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    let server = server().await;
    let plan = super::transfer::Plan {
        server_id: server.id,
        slug: "pg".into(),
        driver: "pgsql".into(),
        source: "db".into(),
        destination: "db2".into(),
        address: "10.0.0.6".into(),
        transfer: "former-transfer-9".into(),
        previous: "active".into(),
        instance_ids: Vec::new(),
    };
    for node in ["db", "db2"] {
        db::node_wire::test_legacy(node, None).await;
    }
    let bucket = orbit_proto::object::in_bucket(&s.subject_prefix, "db2");
    agent.put_object(&bucket, &plan.transfer, b"archive".to_vec());
    let op = operations::record(&plan.source, super::kind::SERVER_TRANSFER, plan.input())
        .await
        .unwrap();
    let answer = json!({"transfer": plan.transfer, "sha256": SHA256, "bytes": 4096});
    for (step, result) in [
        ("forward.export_started", json!({})),
        ("forward.export", answer),
        ("forward.copy", json!({})),
    ] {
        db::put_operation_step(op.id, step, &result, Utc::now())
            .await
            .unwrap();
    }
    agent.hold_kind(action::DATABASE_SERVER_TRANSFER_IMPORT);
    operations::resume(&s, |s, op| super::transfer::resume(s, op).map(Into::into))
        .await
        .unwrap();
    agent.wait_for_held_receipt().await;
    let sent = agent.get_object(&bucket, &plan.transfer);
    assert_eq!(
        sent.as_deref(),
        Some(&b"archive"[..]),
        "it waits for the import"
    );
    s.bus.release_held();
    let done = finished(&s, &op.id.to_string()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let kinds: Vec<_> = agent.runs().into_iter().map(|run| run.kind).collect();
    assert_eq!(
        kinds,
        [
            action::DATABASE_SERVER_TRANSFER_IMPORT,
            action::DATABASE_SERVER_TRANSFER_RETIRE
        ]
    );
    assert_eq!(agent.stored_object_count(), 0);
    let moves = agent.object_moves();
    assert!(
        moves.iter().all(|moved| moved.contains("deleted")),
        "{moves:?}"
    );
}
