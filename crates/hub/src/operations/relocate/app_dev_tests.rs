//! `app-dev` relocation against the fake agent: admission, the ordered per-Instance moves, a partial failure and its
//! continuation, a failed target preparation, and the placement freeze.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use laravel::crypt::{Cipher, Encrypter};
use orbit_hub_core::firewall::{fake, paths};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, instance_on, state};
use crate::bus::fake::Agent;
use crate::db::{self, instances as idb};

/// A fake agent. `FAIL` names the Instance whose first import fails on the target; -1 fails the target's `role.add`.
fn app<const FAIL: i64>() -> Application {
    crate::app::testing_with(|state| {
        let failed = std::sync::Arc::new(AtomicBool::new(false));
        let agent = crate::bus::fake::Agent::new(move |kind, params| {
            let id = params["instance_id"].as_i64().unwrap_or_default();
            Ok(match kind {
                action::ROLE_ADD if FAIL < 0 => return Err("the role did not install".into()),
                action::INSTANCE_TRANSFER_EXPORT => {
                    json!({"sha256": "a".repeat(64), "bytes": 4096})
                }
                action::INSTANCE_TRANSFER_IMPORT
                    if id == FAIL && !failed.swap(true, Ordering::Relaxed) =>
                {
                    return Err("the import failed".into());
                }
                action::INSTANCE_TRANSFER_IMPORT => json!({
                    "container": format!("instance-{id}"), "address": format!("10.253.1.{id}"),
                }),
                action::INSTANCE_CONNECTION_ENVIRONMENT => {
                    json!({"environment": {"status": "changed"}, "access": {"changed": true}})
                }
                _ => json!({}),
            })
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

async fn fleet(s: &TestState, source_roles: &[&str]) {
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (name, host, roles) in [
        ("src", "10.0.0.10", source_roles),
        ("dst", "10.0.0.11", &[][..]),
        ("far", "10.0.0.12", &["app-dev"][..]),
    ] {
        db::insert_node(name, host, &[], now).await.unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_heartbeat(name, now).await.unwrap();
        for role in roles {
            db::set_role(name, role, "active", now).await.unwrap();
        }
    }
}

/// A copy of the default `of` named `name` on `node`.
async fn copy(of: i64, name: &str, node: &str) -> i64 {
    let d = idb::get(of).await.unwrap().unwrap();
    let i = idb::insert(
        &idb::NewInstance {
            project_id: d.project_id,
            node: node.into(),
            worker_node: None,
            name: name.into(),
            branch: Some(name.into()),
            root: None,
            domain: None,
            source_instance_id: Some(of),
            environment: serde_json::Map::from_iter([("APP_KEY".into(), json!("k"))]),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_container(
        i.id,
        &format!("instance-{}", i.id),
        "10.253.0.30",
        name,
        "abc1234",
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_status(i.id, idb::status::ACTIVE, Utc::now())
        .await
        .unwrap();
    i.id
}

async fn relocate(s: &TestState) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        "/api/v1/nodes/dst/roles/app-dev/relocate",
        Some(json!({"force": true, "from": "src"})),
    )
    .await
}

async fn node_of(id: i64) -> String {
    idb::get(id).await.unwrap().unwrap().node
}

async fn role(node: &str) -> Option<String> {
    db::get_role(node, "app-dev")
        .await
        .unwrap()
        .map(|r| r.status)
}

#[laravel::test(app = app::<0>)]
async fn moves_copies_before_defaults_keeps_production_and_retires_the_source(app: Application) {
    let s = state(&app).await;
    fleet(&s, &["app-dev", "app-prod"]).await;
    let shop = instance_on("src", "shop", "laravel-app", idb::status::ACTIVE).await;
    let feature = copy(shop, "feature", "src").await;
    let blog = instance_on("src", "blog", "laravel-app", idb::status::ACTIVE).await;
    idb::set_power(blog, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let live = instance_on("src", "live", "laravel-app", idb::status::ACTIVE).await;
    db::sql("UPDATE instances SET kind = 'production' WHERE id = ?1")
        .unwrap()
        .bind(live)
        .statement()
        .await
        .unwrap();

    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(
        reply["data"]["input"]["instance_ids"],
        json!([feature, shop, blog])
    );
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    for id in [feature, shop, blog] {
        assert_eq!(node_of(id).await, "dst");
    }
    assert_eq!(node_of(live).await, "src");
    assert_eq!(role("dst").await.as_deref(), Some("active"));
    assert_eq!(role("src").await, None);
    // Each Instance's orders carry its own scope; the target took the role before any export.
    let runs = s.bus.agent().unwrap().runs();
    let exports: Vec<&str> = runs
        .iter()
        .filter(|r| r.kind == action::INSTANCE_TRANSFER_EXPORT)
        .map(|r| r.order.rsplit('.').next().unwrap())
        .collect();
    let expected: Vec<String> = [feature, shop, blog]
        .iter()
        .map(|id| format!("i{id}-export"))
        .collect();
    assert_eq!(exports, expected);
    let role_add = runs
        .iter()
        .position(|r| r.kind == action::ROLE_ADD)
        .unwrap();
    let first_export = runs
        .iter()
        .position(|r| r.kind == action::INSTANCE_TRANSFER_EXPORT)
        .unwrap();
    assert!(role_add < first_export);
    let retire = runs
        .iter()
        .rposition(|r| r.kind == action::ROLE_REMOVE && r.node == "src")
        .unwrap();
    assert!(
        runs[..retire]
            .iter()
            .all(|r| r.kind != action::ROLE_REMOVE || r.node == "src")
    );
}

#[laravel::test(app = app::<0>)]
async fn an_empty_source_only_hands_the_role_over(app: Application) {
    let s = state(&app).await;
    fleet(&s, &["app-dev"]).await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["instance_ids"], json!([]));
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(role("dst").await.as_deref(), Some("active"));
    assert_eq!(role("src").await, None);
}

#[laravel::test(app = app::<0>)]
async fn admission_refuses_what_cannot_move_before_anything_changes(app: Application) {
    let s = state(&app).await;
    fleet(&s, &["app-dev"]).await;
    let refused = async |code: &str| {
        let (status, reply) = relocate(&s).await;
        assert_eq!(reply["error"]["code"], code, "{reply}");
        assert_ne!(status, StatusCode::ACCEPTED);
        assert_eq!(role("dst").await, None);
    };

    // A copy on a third node keeps its default.
    let shop = instance_on("src", "shop", "laravel-app", idb::status::ACTIVE).await;
    let far = copy(shop, "far", "far").await;
    refused("instance.default_has_copies").await;
    db::sql("DELETE FROM instances WHERE id = ?1")
        .unwrap()
        .bind(far)
        .statement()
        .await
        .unwrap();

    // An enabled seed replica.
    let cluster = db::clusters::insert(
        &db::clusters::Fields {
            name: "c".into(),
            tld: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let op = crate::operations::record("far", "instance.replica_enable", json!({}))
        .await
        .unwrap();
    db::sql("UPDATE instances SET seed_commit = 'abc1234', seed_revision = 1 WHERE id = ?1")
        .unwrap()
        .bind(shop)
        .statement()
        .await
        .unwrap();
    let seed = idb::get(shop).await.unwrap().unwrap();
    db::replicas::enable(&seed, "far", cluster, op.id)
        .await
        .unwrap();
    refused("instance.transfer_replica_active").await;
    db::sql("DELETE FROM instance_replicas")
        .unwrap()
        .statement()
        .await
        .unwrap();

    // An awake task copy runs a task's work; a sleeping one needs a task slot on the target.
    let task = copy(shop, "task-1", "src").await;
    idb::restrict_guest(task, idb::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    refused("operation.target_busy").await;
    idb::set_power(task, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    refused(orbit_proto::instance::INSTANCE_NO_ELIGIBLE_TASK_NODE).await;

    db::sql("DELETE FROM instances WHERE id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    // A nested-fleet Instance's inner volume does not travel.
    db::nested_fleets::mark(shop, false).await.unwrap();
    refused("instance.nested_fleet_transfer_unsupported").await;
}

/// The target must hold every sleeping task copy at its Project's weight, beside a wake that is pending there.
#[laravel::test(app = app::<0>)]
async fn admission_sums_the_slot_weights_of_the_task_copies(app: Application) {
    let s = state(&app).await;
    fleet(&s, &["app-dev"]).await;
    let shop = instance_on("src", "shop", "laravel-app", idb::status::ACTIVE).await;
    let orbit = instance_on("src", "orbit", "laravel-app", idb::status::ACTIVE).await;
    let fleet =
        serde_json::from_value(json!({"api": "http://10.0.0.1:8080", "nodes": ["n"]})).unwrap();
    let project = idb::get(orbit).await.unwrap().unwrap().project_id;
    db::nested_fleets::set(project, Some(&fleet)).await.unwrap();
    let mut copies = Vec::new();
    for (of, name, node) in [
        (shop, "task-1", "src"),
        (orbit, "task-2", "src"),
        (shop, "task-3", "dst"),
    ] {
        let id = copy(of, name, node).await;
        idb::restrict_guest(id, idb::RestrictedGuestOwner::Task)
            .await
            .unwrap();
        idb::set_power(id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        copies.push(id);
    }
    // The wake pending on the target holds 1 slot, and the source's copies need 1 + 2.
    crate::operations::record(
        "dst",
        crate::operations::kinds::INSTANCE_WAKE,
        json!({"instance_id": copies[2]}),
    )
    .await
    .unwrap();
    let mut settings = db::get_node("dst").await.unwrap().unwrap().settings;
    settings.task_instances = Some(true);
    for (slots, admitted) in [(3, false), (4, true)] {
        settings.task_slots = Some(slots);
        db::node_settings::set_settings("dst", &settings)
            .await
            .unwrap();
        let (status, reply) = relocate(&s).await;
        if admitted {
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        } else {
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{reply}");
            assert_eq!(
                reply["error"]["code"],
                orbit_proto::instance::INSTANCE_TASK_CAPACITY_REACHED
            );
            assert_eq!(role("dst").await, None);
        }
    }
}

/// A restricted copy that a caller created moves awake, as any feature Instance, to a target whose one slot is taken or
/// that takes no tasks.
#[laravel::test(app = app::<0>)]
async fn a_callers_restricted_copy_moves_awake_without_a_task_slot(app: Application) {
    let s = state(&app).await;
    fleet(&s, &["app-dev"]).await;
    let shop = instance_on("src", "shop", "laravel-app", idb::status::ACTIVE).await;
    let probe = copy(shop, "probe", "src").await;
    idb::restrict_guest(probe, idb::RestrictedGuestOwner::Caller)
        .await
        .unwrap();
    let holder = copy(shop, "task-1", "dst").await;
    idb::restrict_guest(holder, idb::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    let mut settings = db::get_node("dst").await.unwrap().unwrap().settings;
    settings.task_instances = Some(true);
    settings.task_slots = Some(1);
    db::node_settings::set_settings("dst", &settings)
        .await
        .unwrap();

    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(node_of(probe).await, "dst");
    assert_eq!(
        idb::taken_linux_task_slots("dst", &[], None).await.unwrap(),
        1
    );
}

#[laravel::test(app = app::<2>)]
async fn a_failed_instance_stops_the_move_and_a_continuation_finishes_it(app: Application) {
    let s = state(&app).await;
    fleet(&s, &["app-dev"]).await;
    let shop = instance_on("src", "shop", "laravel-app", idb::status::ACTIVE).await;
    let blog = instance_on("src", "blog", "laravel-app", idb::status::ACTIVE).await;
    let docs = instance_on("src", "docs", "laravel-app", idb::status::ACTIVE).await;
    assert_eq!(blog, 2, "the fake agent fails Instance 2's first import");

    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "role.relocate_incomplete", "{done}");
    assert_eq!(
        done["result"],
        json!({
            "code": "role.relocate_incomplete",
            "moved_instance_ids": [shop],
            "remaining_instance_ids": [blog, docs],
            "failed_instance_id": blog,
            "failed_error": done["result"]["failed_error"],
        }),
        "{done}"
    );
    // The moved Instance serves on the target; the failed one came back to the source.
    assert_eq!(node_of(shop).await, "dst");
    assert_eq!(node_of(blog).await, "src");
    assert_eq!(role("dst").await.as_deref(), Some("active"));
    assert_eq!(role("src").await.as_deref(), Some("active"));
    let new = s.bus.agent().unwrap().runs().len();

    // While a relocation runs, nothing new lands on the source.
    let running = crate::operations::record(
        "dst",
        crate::operations::relocate::KIND,
        json!({"role": "app-dev", "from": "src"}),
    )
    .await
    .unwrap();
    let (status, reply) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{shop}/transfer"),
        Some(json!({"node": "src"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "operation.target_busy");
    db::sql("DELETE FROM operations WHERE id = ?1")
        .unwrap()
        .bind(running.id.to_string())
        .statement()
        .await
        .unwrap();
    s.locks.release(running.id);

    // A continuation does not retake the role: it moves what is left and retires the source.
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["instance_ids"], json!([blog, docs]));
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["continued"], true, "{done}");
    for id in [shop, blog, docs] {
        assert_eq!(node_of(id).await, "dst");
    }
    assert_eq!(role("src").await, None);
    let runs = s.bus.agent().unwrap().runs();
    assert!(runs[new..].iter().all(|r| r.kind != action::ROLE_ADD));
}

#[laravel::test(app = app::<-1>)]
async fn a_failed_target_preparation_moves_no_instance(app: Application) {
    let s = state(&app).await;
    fleet(&s, &["app-dev"]).await;
    let shop = instance_on("src", "shop", "laravel-app", idb::status::ACTIVE).await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(node_of(shop).await, "src");
    assert_eq!(role("dst").await, None);
    assert_eq!(role("src").await.as_deref(), Some("active"));
    let runs = s.bus.agent().unwrap().runs();
    assert!(
        runs.iter()
            .all(|r| r.kind != action::INSTANCE_TRANSFER_EXPORT)
    );
    // The target answered the install, so what it left there goes.
    assert_eq!(
        role_orders(s.bus.agent().unwrap()),
        [on("dst", action::ROLE_ADD), on("dst", action::ROLE_REMOVE)]
    );
}

fn on(node: &str, kind: &str) -> (String, String) {
    (node.to_owned(), kind.to_owned())
}

/// Every order about a role, with its node.
fn role_orders(agent: &Agent) -> Vec<(String, String)> {
    let runs = agent.runs().into_iter();
    runs.filter(|r| [action::ROLE_ADD, action::ROLE_REMOVE].contains(&r.kind.as_str()))
        .map(|r| (r.node, r.kind))
        .collect()
}

/// `far` runs the fleet's Mailpit with strict access and takes no snapshot.
async fn refusing_mailpit(s: &TestState) {
    for (node, address) in [("dst", "10.44.0.11"), ("far", "10.44.0.12")] {
        db::access::set_address(node, Some(address)).await.unwrap();
    }
    db::set_role("far", "mail-dev", "active", Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    agent.keep_firewall("far", fake::Node::default());
    agent.firewall("far", |f| f.fails = Some("firewall.apply_failed"));
    fake::announce_strict(s, "far").await;
}

/// The strict Mailpit node does not admit the target: nothing was installed there, so nothing is taken off either.
#[laravel::test(app = app::<0>)]
async fn a_refusing_mailpit_node_leaves_the_target_untouched(app: Application) {
    let s = state(&app).await;
    fleet(&s, &["app-dev"]).await;
    refusing_mailpit(&s).await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["instance_ids"], json!([]));
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    let agent = s.bus.agent().unwrap();
    assert_eq!(role_orders(agent), []);
    assert!(agent.runs().iter().all(|r| r.node != "dst"));
    assert_eq!(role("src").await.as_deref(), Some("active"));
    assert_eq!(role("dst").await, None);
    assert_eq!(db::held_paths::list().await.unwrap(), []);

    // Once the node admits it, the same request moves the role.
    agent.firewall("far", |f| f.fails = None);
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        role_orders(agent),
        [on("dst", action::ROLE_ADD), on("src", action::ROLE_REMOVE)]
    );
}

/// The Hub stops while the target installs the role. The next one is refused by the Mailpit node before it can ask for the
/// install again, and still takes off what the first order may have left.
#[test]
fn a_resumed_relocation_takes_off_what_an_earlier_install_left() {
    let dir = std::env::temp_dir().join(format!("orbit-relocate-app-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|_, _| Ok(json!({})));
    let hub = || crate::app::testing_on(&dir.join("hub.db"), &key, Arc::clone(&agent));
    agent.hold_kind(action::ROLE_ADD);
    let app = hub();
    let id = laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        fleet(&s, &["app-dev"]).await;
        refusing_mailpit(&s).await;
        agent.firewall("far", |f| f.fails = None);
        let (status, reply) = relocate(&s).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        agent.wait_for_held_receipt().await;
        reply["data"]["id"].as_str().unwrap().to_owned()
    }));
    assert_eq!(role_orders(&agent), [on("dst", action::ROLE_ADD)]);
    agent.hold(false);
    agent.firewall("far", |f| f.fails = Some("firewall.apply_failed"));
    // Not even the snapshot it took before is there to go by.
    agent.firewall("far", |f| f.held = None);
    let app = hub();
    laravel::testing::__run(app.scope(async || {
        let s = state(&app).await;
        for node in ["src", "dst", "far"] {
            crate::presence::test_seen(node, "0.1.0", Utc::now())
                .await
                .unwrap();
        }
        fake::announce_strict(&s, "far").await;
        crate::operations::resume(&s).await.unwrap();
        let done = finished(&s, &id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
        assert_eq!(
            role_orders(&agent),
            [on("dst", action::ROLE_ADD), on("dst", action::ROLE_REMOVE)]
        );
        assert_eq!(role("src").await.as_deref(), Some("active"));
        assert_eq!(role("dst").await, None);
        assert_eq!(db::held_paths::list().await.unwrap(), []);
    }));
    let _ = std::fs::remove_dir_all(&dir);
}
