//! `app-prod` relocation against the fake agent: the four placements a source holds, their up-front refusals, the
//! ordered per-Instance moves with a split Instance's worker kept, a partial failure and its continuation, and the
//! placement freeze.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::action;
use serde_json::{Value, json};

use super::{Placement, classify};
use crate::api::tests::{TestState, call, finished, instance_on, state};
use crate::db::{self, instances as idb, routes as rdb};

const LIVE: &str = "1111111111111111111111111111111111111111";
const OLD: &str = "0000000000000000000000000000000000000000";
const SRC: Ipv4Addr = Ipv4Addr::new(192, 168, 7, 10);
const DST: Ipv4Addr = Ipv4Addr::new(192, 168, 7, 11);
const WORKER: Ipv4Addr = Ipv4Addr::new(192, 168, 7, 12);

fn artifact() -> String {
    format!("sha256:{}", "c".repeat(64))
}

/// A fake agent for production transfers, with a retained worker that serves `LIVE`. `FAIL` names the Instance whose
/// first import fails on the target; -1 fails the target's `role.add`.
fn app<const FAIL: i64>() -> Application {
    crate::app::testing_with(|state| {
        let failed = std::sync::Arc::new(AtomicBool::new(false));
        let agent = crate::bus::fake::Agent::new(move |kind, params| {
            let id = params["instance_id"].as_i64().unwrap_or_default();
            let transfer = params["transfer"].as_str().unwrap_or_default();
            Ok(match kind {
                action::ROLE_ADD if FAIL < 0 => return Err("the role did not install".into()),
                action::INSTANCE_TRANSFER_EXPORT => {
                    json!({"transfer": transfer, "sha256": "a".repeat(64), "bytes": 4096})
                }
                action::INSTANCE_TRANSFER_IMPORT
                    if id == FAIL && !failed.swap(true, Ordering::Relaxed) =>
                {
                    return Err(orbit_proto::ActionError::coded(
                        "deployment.not_ready",
                        "/up answered 500",
                    ));
                }
                action::INSTANCE_TRANSFER_IMPORT => json!({
                    "container": format!("instance-{id}-111111111111"),
                    "address": format!("10.253.1.{id}"),
                    "artifact": params["artifact"],
                }),
                action::INSTANCE_TRANSFER_RESTORE => json!({
                    "container": format!("instance-{id}-111111111111"), "address": params["address"],
                }),
                action::INSTANCE_RELEASE_READ => {
                    json!({"live": LIVE, "old": OLD, "artifact": artifact(), "exposed_services": []})
                }
                action::INCUS_PEER_CLIENT_IDENTITY => json!({
                    "certificate_pem": "-----BEGIN CERTIFICATE-----\nWORKER\n-----END CERTIFICATE-----\n",
                }),
                action::INCUS_PEER_TRUST_ENSURE => json!({
                    "server_cert_pem": "-----BEGIN CERTIFICATE-----\nWEB\n-----END CERTIFICATE-----\n",
                    "server_cert_fingerprint": "b".repeat(64),
                }),
                _ => json!({}),
            })
        });
        state.bus = std::sync::Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
        );
    })
}

/// Source `src` with `app-prod`, an empty target `dst` and a third app-prod node `w1`, all online on one LAN.
async fn fleet(s: &TestState) {
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (name, lan, roles) in [
        ("src", SRC, &["app-prod"][..]),
        ("dst", DST, &[][..]),
        ("w1", WORKER, &["app-prod"][..]),
    ] {
        db::insert_node(name, &lan.to_string(), &[], now)
            .await
            .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        db::node_settings::set_lan_ip(name, Some(lan))
            .await
            .unwrap();
        crate::presence::test_heartbeat(name, now).await.unwrap();
        for role in roles {
            db::set_role(name, role, "active", now).await.unwrap();
        }
    }
}

/// A production Instance of Project `slug` with its web on `node` and its worker on `worker`, a live release and an
/// active public Route.
async fn production(node: &str, worker: Option<&str>, slug: &str) -> i64 {
    let now = Utc::now();
    let id = instance_on(node, slug, "laravel-app", idb::status::ACTIVE).await;
    idb::set_production(id, id, "main", LIVE, now)
        .await
        .unwrap();
    let artifact = artifact();
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-1-111111111111"),
            address: Some("10.253.0.9"),
            live: Some(LIVE),
            old: Some(OLD),
            artifact: Some(&artifact),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_worker_node(id, worker, now).await.unwrap();
    let route = rdb::insert(
        &rdb::NewRoute {
            domain: format!("{slug}.example.com"),
            publication: "public".into(),
            node: node.into(),
            instance_id: Some(id),
            web_root: None,
            upstream: None,
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    rdb::set_status(route, "active", now).await.unwrap();
    id
}

async fn relocate(s: &TestState) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        "/api/v1/nodes/dst/roles/app-prod/relocate",
        Some(json!({"force": true, "from": "src"})),
    )
    .await
}

async fn get(id: i64) -> idb::Instance {
    idb::get(id).await.unwrap().unwrap()
}

async fn role(node: &str) -> Option<String> {
    db::get_role(node, "app-prod")
        .await
        .unwrap()
        .map(|r| r.status)
}

async fn delete(id: i64) {
    db::sql("DELETE FROM routes WHERE instance_id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    db::sql("DELETE FROM instances WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
}

#[test]
fn placement_classifies_the_four_topologies() {
    let at = |web, worker| classify(web, worker, "src", "dst");
    assert_eq!(at("src", None), Placement::Single);
    assert_eq!(at("src", Some("w1")), Placement::SplitWeb);
    assert_eq!(at("src", Some("dst")), Placement::Consolidation);
    assert_eq!(at("dst", Some("src")), Placement::Consolidation);
    assert_eq!(at("w1", Some("src")), Placement::WorkerHost);
}

#[laravel::test(app = app::<0>)]
async fn moves_single_and_split_web_instances_keeps_workers_and_retires_the_source(
    app: Application,
) {
    let s = state(&app).await;
    fleet(&s).await;
    let single = production("src", None, "shop").await;
    let split = production("src", Some("w1"), "blog").await;
    let elsewhere = production("w1", None, "docs").await;
    let dev = instance_on("src", "dev", "laravel-app", idb::status::ACTIVE).await;

    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(
        reply["data"]["input"]["instance_ids"],
        json!([single, split])
    );
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(get(single).await.node, "dst");
    let moved = get(split).await;
    assert_eq!(moved.node, "dst");
    assert_eq!(moved.worker_node.as_deref(), Some("w1"), "the worker stays");
    assert_eq!(get(elsewhere).await.node, "w1");
    assert_eq!(get(dev).await.node, "src", "development Instances stay");
    assert_eq!(role("dst").await.as_deref(), Some("active"));
    assert_eq!(role("src").await, None);

    // Each Instance's orders carry its own scope; the target took the role before any export.
    let runs = s.bus.agent().unwrap().runs();
    let exports: Vec<&str> = runs
        .iter()
        .filter(|r| r.kind == action::INSTANCE_TRANSFER_EXPORT)
        .map(|r| r.order.rsplit('.').next().unwrap())
        .collect();
    let expected: Vec<String> = [single, split]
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
}

#[laravel::test(app = app::<0>)]
async fn an_empty_source_only_hands_the_role_over(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["instance_ids"], json!([]));
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(role("dst").await.as_deref(), Some("active"));
    assert_eq!(role("src").await, None);
}

/// A worker on the source, a forward or reverse consolidation, or a Project already on the target refuses the whole
/// relocation before anything changes: the target gets no role, no order runs, and no `worker_node` is cleared.
#[laravel::test(app = app::<0>)]
async fn admission_refuses_worker_hosts_and_consolidations_before_anything_changes(
    app: Application,
) {
    let s = state(&app).await;
    fleet(&s).await;
    // A movable Instance beside each refused one: it must not move either.
    let movable = production("src", None, "shop").await;
    let refused = async |code: &str| {
        let (status, reply) = relocate(&s).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reply}");
        assert_eq!(reply["error"]["code"], code, "{reply}");
        assert_eq!(role("dst").await, None);
        assert_eq!(role("src").await.as_deref(), Some("active"));
        assert_eq!(get(movable).await.node, "src");
        assert!(s.bus.agent().unwrap().runs().is_empty());
    };

    // Worker-owned: the source runs the worker of an Instance whose web runs on w1.
    let worker_owned = production("w1", Some("src"), "blog").await;
    refused("role.relocate_worker_host").await;
    assert_eq!(get(worker_owned).await.worker_node.as_deref(), Some("src"));
    delete(worker_owned).await;

    // Forward consolidation: web on the source, worker on the target.
    db::set_role("dst", "app-prod", "active", Utc::now())
        .await
        .unwrap();
    let forward = production("src", Some("dst"), "docs").await;
    db::delete_role("dst", "app-prod").await.unwrap();
    refused("role.relocate_consolidation").await;
    assert_eq!(get(forward).await.worker_node.as_deref(), Some("dst"));
    delete(forward).await;

    // Reverse consolidation: web on the target, worker on the source.
    let reverse = production("dst", Some("src"), "wiki").await;
    refused("role.relocate_consolidation").await;
    assert_eq!(get(reverse).await.worker_node.as_deref(), Some("src"));
    delete(reverse).await;

    // The target already hosts a production Instance of the moving Instance's Project.
    let project = get(movable).await.project_id;
    let sibling = idb::insert(
        &idb::NewInstance {
            project_id: project,
            node: "dst".into(),
            worker_node: None,
            name: "production-2".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::from_iter([("APP_KEY".into(), json!("k"))]),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_production(sibling.id, sibling.id, "main", LIVE, Utc::now())
        .await
        .unwrap();
    refused("instance.production_exists").await;
    delete(sibling.id).await;

    // A production Instance without a live release has nothing to move.
    let bare = production("src", None, "mail").await;
    let none = idb::Release {
        container: None,
        address: None,
        live: None,
        old: None,
        artifact: None,
    };
    idb::set_release(bare, &none, Utc::now()).await.unwrap();
    refused("instance.lifecycle_conflict").await;
}

#[laravel::test(app = app::<2>)]
async fn a_failed_instance_stops_the_move_and_a_continuation_finishes_it(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let shop = production("src", None, "shop").await;
    let blog = production("src", Some("w1"), "blog").await;
    let docs = production("src", None, "docs").await;
    assert_eq!(blog, 2, "the fake agent fails Instance 2's first import");

    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "role.relocate_incomplete", "{done}");
    assert_eq!(
        done["result"]["moved_instance_ids"],
        json!([shop]),
        "{done}"
    );
    assert_eq!(
        done["result"]["remaining_instance_ids"],
        json!([blog, docs]),
        "{done}"
    );
    assert_eq!(done["result"]["failed_instance_id"], blog, "{done}");
    assert_eq!(get(shop).await.node, "dst");
    let back = get(blog).await;
    assert_eq!(back.node, "src");
    assert_eq!(back.worker_node.as_deref(), Some("w1"));
    assert_eq!(role("dst").await.as_deref(), Some("active"));
    assert_eq!(role("src").await.as_deref(), Some("active"));
    let new = s.bus.agent().unwrap().runs().len();

    // A continuation does not retake the role: it moves what is left and retires the source.
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["input"]["instance_ids"], json!([blog, docs]));
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["continued"], true, "{done}");
    for id in [shop, blog, docs] {
        assert_eq!(get(id).await.node, "dst");
    }
    assert_eq!(get(blog).await.worker_node.as_deref(), Some("w1"));
    assert_eq!(role("src").await, None);
    let runs = s.bus.agent().unwrap().runs();
    assert!(runs[new..].iter().all(|r| r.kind != action::ROLE_ADD));
    // Each Instance moved exactly once.
    let imports = runs
        .iter()
        .filter(|r| r.kind == action::INSTANCE_TRANSFER_IMPORT)
        .count();
    assert_eq!(imports, 4, "shop, blog twice (one failed), docs");
}

#[laravel::test(app = app::<-1>)]
async fn a_failed_target_preparation_moves_no_instance(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let shop = production("src", None, "shop").await;
    let (status, reply) = relocate(&s).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(get(shop).await.node, "src");
    assert_eq!(role("dst").await, None);
    assert_eq!(role("src").await.as_deref(), Some("active"));
    let runs = s.bus.agent().unwrap().runs();
    assert!(
        runs.iter()
            .all(|r| r.kind != action::INSTANCE_TRANSFER_EXPORT)
    );
}

/// While an `app-prod` relocation runs, no production Instance lands on its source: no clone, no `worker_node` change
/// and no incoming transfer.
#[laravel::test(app = app::<0>)]
async fn a_running_relocation_freezes_production_placement_on_the_source(app: Application) {
    let s = state(&app).await;
    fleet(&s).await;
    let elsewhere = production("w1", None, "shop").await;
    let candidate = instance_on("w1", "blog", "laravel-app", idb::status::ACTIVE).await;
    let unreleased = production("w1", None, "docs").await;
    let none = idb::Release {
        container: None,
        address: None,
        live: None,
        old: None,
        artifact: None,
    };
    idb::set_release(unreleased, &none, Utc::now())
        .await
        .unwrap();
    crate::operations::record(
        "dst",
        crate::operations::relocate::KIND,
        json!({"role": "app-prod", "from": "src"}),
    )
    .await
    .unwrap();
    let busy = async |method: Method, uri: String, body: Value| {
        let (status, reply) = call(&s, method, &uri, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {reply}");
        assert_eq!(reply["error"]["code"], "operation.target_busy", "{reply}");
    };
    busy(
        Method::POST,
        format!("/api/v1/instances/{elsewhere}/transfer"),
        json!({"node": "src"}),
    )
    .await;
    busy(
        Method::PATCH,
        format!("/api/v1/instances/{unreleased}"),
        json!({"worker_node": "src"}),
    )
    .await;
    busy(
        Method::POST,
        format!("/api/v1/instances/{candidate}/clone"),
        json!({"node": "src", "name": "production", "domain": "blog.example.com"}),
    )
    .await;
    assert_eq!(get(elsewhere).await.node, "w1");
    assert_eq!(get(unreleased).await.worker_node, None);
}
