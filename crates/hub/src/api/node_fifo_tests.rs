//! Deterministic Hub route proofs for FIFO shared/exclusive node ownership.

use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::action;
use serde_json::{Value, json};

use crate::{
    api::tests::{TestState, call, finished, state},
    db::{self, clusters, instances as idb, projects as pdb, tools as tdb},
};

const COMMIT_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const COMMIT_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHA_NEW: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const BIN_NEW: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn fifo_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new_with_node(|node, kind, params| {
            Ok(match kind {
                action::INSTANCE_DEPLOY => {
                    let commit = params["commit"].as_str().unwrap_or(COMMIT_A);
                    json!({
                        "commit": commit,
                        "seed": format!("seed-{commit}"),
                        "steps": [],
                    })
                }
                action::INSTANCE_CREATE => json!({
                    "container": format!("instance-{}", params["instance_id"]),
                    "address": "10.253.0.40",
                    "branch": params["branch"],
                    "commit": COMMIT_A,
                    "conn": {"environment_id": format!("env-{}", params["instance_id"])},
                    "started": [],
                }),
                action::NODE_CONVERGE => json!({
                    "roles": {
                        "app-dev": {"status": "converged"},
                        "app-prod": {"status": "converged"},
                        "database": {"status": "converged"},
                    }
                }),
                action::TOOL_UPDATE => json!({
                    "status": "installed",
                    "outcome": "unchanged",
                    "installed_version": params["desired_version"],
                    "source_sha256": params["release"]["sha256"],
                    "binary_sha256": BIN_NEW,
                }),
                action::TOOL_CONVERGE => {
                    let tools: Vec<Value> = params["tools"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|t| {
                            json!({
                                "id": t["id"],
                                "status": "installed",
                                "outcome": "unchanged",
                                "installed_version": t["desired_version"],
                                "source_sha256": t["release"]["sha256"],
                                "binary_sha256": BIN_NEW,
                            })
                        })
                        .collect();
                    json!({"repositories": [], "tools": tools})
                }
                action::INSTANCE_REPLICA => match params["action"]["step"].as_str().unwrap_or("") {
                    "probe" => json!(if node == "beast" {
                        "192.168.42.10"
                    } else {
                        "192.168.42.11"
                    }),
                    "inspect" => json!({"container": "c".repeat(64), "inner": null}),
                    "offer" => json!({"sealed": "fixture", "operation": "fixture"}),
                    "verify" => json!({
                        "generation": params["plan"]["generation"],
                        "identity": {"container": "c".repeat(64), "inner": null},
                    }),
                    _ => json!({}),
                },
                action::ROLE_ADD => json!({"role": params["role"]}),
                action::ROLE_REMOVE => json!({"role": params["role"]}),
                _ => json!({}),
            })
        });
        s.bus = Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

async fn setup_node(s: &TestState, name: &str, host: &str, roles: &[&str], lan_ip: Option<&str>) {
    let agent = s.bus.agent().unwrap();
    let role_names: Vec<String> = roles.iter().map(|r| (*r).to_owned()).collect();
    db::insert_node(name, host, &role_names, Utc::now())
        .await
        .unwrap();
    for role in roles {
        db::set_role(name, role, "active", Utc::now())
            .await
            .unwrap();
    }
    if let Some(ip) = lan_ip {
        db::node_settings::set_lan_ip(name, Some(ip.parse().unwrap()))
            .await
            .unwrap();
    }
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    crate::presence::test_heartbeat(name, Utc::now())
        .await
        .unwrap();
}

async fn setup_default_instance(node: &str, project_slug: &str, instance_id_addr: &str) -> i64 {
    let now = Utc::now();
    let project = pdb::insert_project(
        &pdb::ProjectFields {
            name: project_slug.into(),
            slug: project_slug.into(),
            code: project_slug.to_uppercase(),
            kind: "laravel-app".into(),
            repository_url: Some(format!("https://github.com/org/{project_slug}.git")),
            repository_identity: None,
            source_access: "public".into(),
            default_branch: Some("main".into()),
            root: None,
            node: None,
            instructions: None,
            mail: Default::default(),
            php_version: None,
            bun_version: None,
        },
        now,
    )
    .await
    .unwrap();
    let instance = idb::insert(
        &idb::NewInstance {
            project_id: project.id,
            node: node.into(),
            worker_node: None,
            name: idb::DEFAULT.into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_container(
        instance.id,
        &format!("instance-{}", instance.id),
        instance_id_addr,
        "main",
        COMMIT_A,
        now,
    )
    .await
    .unwrap();
    idb::set_status(instance.id, idb::status::ACTIVE, now)
        .await
        .unwrap();
    idb::set_seed(instance.id, &format!("seed-{COMMIT_A}"), COMMIT_A, now)
        .await
        .unwrap();
    instance.id
}

async fn wait_for_order(s: &TestState, node: &str, kind: &str) {
    let agent = s.bus.agent().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if agent
                .runs()
                .iter()
                .any(|r| r.node == node && r.kind == kind)
            {
                return;
            }
            agent.wait_for_held_receipt().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {kind} on {node}"));
}

/// Beast #106 defect proof: while `instance.deploy` is executing on `beast`, neither `node.converge`
/// nor a manual `tool.update` on `beast` may dispatch orders until `instance.deploy` settles.
#[laravel::test(app = fifo_app)]
async fn beast_deploy_blocks_node_converge_and_manual_agent_update_until_deploy_settles(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    let inst_id = setup_default_instance("beast", "shop", "10.253.0.10").await;

    // Hold instance.deploy receipt deterministically (simulating Beast #106 nine-minute deploy).
    agent.hold_kind(action::INSTANCE_DEPLOY);
    let (st, deploy_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst_id}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{deploy_body}");
    let deploy_op_id = deploy_body["data"]["id"].as_str().unwrap().to_owned();
    wait_for_order(&s, "beast", action::INSTANCE_DEPLOY).await;

    // Request node.converge on beast while instance.deploy is still executing.
    let (st, converge_body) = call(&s, Method::POST, "/api/v1/nodes/beast/converge", None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{converge_body}");
    let converge_op_id = converge_body["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        converge_body["data"]["status"], "queued",
        "node.converge must queue behind in-flight instance.deploy: {converge_body}"
    );

    // Yield multiple turns: node.converge MUST NOT dispatch any order to beast while deploy is held.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| r.node == "beast" && r.kind == action::NODE_CONVERGE),
        "DEFECT: node.converge dispatched while instance.deploy was still executing! runs={:?}",
        agent.runs()
    );

    // Release instance.deploy receipt: deploy settles, THEN node.converge runs and settles.
    s.bus.release_held();
    let deploy_done = finished(&s, &deploy_op_id).await;
    assert_eq!(deploy_done["status"], "succeeded", "{deploy_done}");
    let converge_done = finished(&s, &converge_op_id).await;
    assert_eq!(converge_done["status"], "succeeded", "{converge_done}");
    assert!(
        agent
            .runs()
            .iter()
            .any(|r| r.node == "beast" && r.kind == action::NODE_CONVERGE)
    );
}

/// Replica source collision proof: while `instance.replica` streams from `beast` (source) to `shark`
/// (destination), a manual agent `tool.update` on `beast` MUST NOT mutate the Tool pin or dispatch
/// `tool.update` until the replica finishes.
#[laravel::test(app = fifo_app)]
async fn replica_source_blocks_manual_agent_update_and_defers_pin_until_replica_settles(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(
        &s,
        "beast",
        "10.44.0.10",
        &["app-dev"],
        Some("192.168.42.10"),
    )
    .await;
    setup_node(
        &s,
        "shark",
        "10.44.0.11",
        &["app-dev"],
        Some("192.168.42.11"),
    )
    .await;
    let cluster = clusters::insert(
        &clusters::Fields {
            name: "local".into(),
            tld: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    clusters::add_member(cluster, "beast", Utc::now())
        .await
        .unwrap();
    clusters::add_member(cluster, "shark", Utc::now())
        .await
        .unwrap();
    let inst_id = setup_default_instance("beast", "rep", "10.253.0.11").await;
    let agent_tool = tdb::find("beast", tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();

    // Hold instance.replica orders deterministically.
    agent.hold_kind(action::INSTANCE_REPLICA);
    let (st, replica_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst_id}/replicas"),
        Some(json!({"destination": "shark", "enabled": true})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{replica_body}");
    let replica_op_id = replica_body["data"]["id"].as_str().unwrap().to_owned();
    wait_for_order(&s, "shark", action::INSTANCE_REPLICA).await;

    // Request manual agent tool.update on source node `beast` while replica is active.
    let (st, update_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/tools/{}/update", agent_tool.id),
        Some(json!({
            "desired_version": COMMIT_B,
            "release": {
                "url": "https://releases.example.com/orbit-agent.tar.gz",
                "sha256": SHA_NEW,
                "source": "orbit-agent"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{update_body}");
    let update_op_id = update_body["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        update_body["data"]["status"], "queued",
        "tool.update must queue behind active replica on source node: {update_body}"
    );

    // Waiting must precede rollout pins and expiring orders.
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let tool_while_waiting = tdb::get(agent_tool.id).await.unwrap().unwrap();
    assert_eq!(
        tool_while_waiting.desired_version, None,
        "rollout pin must not be written while waiting in FIFO"
    );
    assert_eq!(tool_while_waiting.status, "installed");
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| r.node == "beast" && r.kind == action::TOOL_UPDATE),
        "DEFECT: tool.update dispatched on replica source while replica was active! runs={:?}",
        agent.runs()
    );

    // Release replica orders (probe -> inspect -> offer -> pull -> finish -> verify).
    agent.hold(false);
    s.bus.release_held();
    let replica_done = finished(&s, &replica_op_id).await;
    assert_eq!(replica_done["status"], "succeeded", "{replica_done}");
    let update_done = finished(&s, &update_op_id).await;
    assert_eq!(update_done["status"], "succeeded", "{update_done}");
    assert!(
        agent
            .runs()
            .iter()
            .any(|r| r.node == "beast" && r.kind == action::TOOL_UPDATE)
    );
}

/// Two shared readers execute concurrently; an exclusive writer queues behind both without
/// dispatching; a later shared reader queues behind the writer without overtaking it; the writer
/// runs alone, then the later reader runs.
#[laravel::test(app = fifo_app)]
async fn two_shared_readers_run_concurrently_then_writer_waits_and_blocks_later_reader(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    let inst1 = setup_default_instance("beast", "alpha", "10.253.0.10").await;
    let inst2 = setup_default_instance("beast", "beta", "10.253.0.11").await;
    let inst3 = setup_default_instance("beast", "gamma", "10.253.0.12").await;

    agent.hold_kind(action::INSTANCE_DEPLOY);
    let (st1, r1_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst1}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st1, StatusCode::ACCEPTED, "{r1_body}");
    assert_eq!(r1_body["data"]["status"], "running");
    let r1_id = r1_body["data"]["id"].as_str().unwrap().to_owned();

    let (st2, r2_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst2}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st2, StatusCode::ACCEPTED, "{r2_body}");
    assert_eq!(
        r2_body["data"]["status"], "running",
        "second compatible shared reader must start concurrently: {r2_body}"
    );
    let r2_id = r2_body["data"]["id"].as_str().unwrap().to_owned();

    // Wait until BOTH shared readers have dispatched their orders concurrently.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let deploys = agent
                .runs()
                .iter()
                .filter(|r| r.node == "beast" && r.kind == action::INSTANCE_DEPLOY)
                .count();
            if deploys >= 2 {
                return;
            }
            agent.wait_for_held_receipt().await;
        }
    })
    .await
    .expect("both shared readers should run concurrently");

    // Exclusive writer arrives and queues behind both readers.
    let (stw, w1_body) = call(&s, Method::POST, "/api/v1/nodes/beast/converge", None).await;
    assert_eq!(stw, StatusCode::ACCEPTED, "{w1_body}");
    assert_eq!(w1_body["data"]["status"], "queued", "{w1_body}");
    let w1_id = w1_body["data"]["id"].as_str().unwrap().to_owned();

    // Third shared reader arrives AFTER the waiting writer: must queue behind W1, never overtake.
    let (st3, r3_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst3}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st3, StatusCode::ACCEPTED, "{r3_body}");
    assert_eq!(
        r3_body["data"]["status"], "queued",
        "later reader must not overtake waiting exclusive writer: {r3_body}"
    );
    let r3_id = r3_body["data"]["id"].as_str().unwrap().to_owned();

    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        agent
            .runs()
            .iter()
            .filter(|r| r.node == "beast" && r.kind == action::INSTANCE_DEPLOY)
            .count(),
        2,
        "R3 must not dispatch while W1 is queued ahead of it"
    );
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| r.node == "beast" && r.kind == action::NODE_CONVERGE)
    );

    // Release R1 & R2 and immediately hold NODE_CONVERGE so W1 runs ALONE while R3 stays queued.
    s.bus.release_held();
    agent.hold_kind(action::NODE_CONVERGE);
    assert_eq!(finished(&s, &r1_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &r2_id).await["status"], "succeeded");
    wait_for_order(&s, "beast", action::NODE_CONVERGE).await;

    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        agent
            .runs()
            .iter()
            .filter(|r| r.node == "beast" && r.kind == action::INSTANCE_DEPLOY)
            .count(),
        2,
        "R3 must not dispatch while W1 executes exclusively"
    );

    // Release W1: W1 finishes, THEN R3 dispatches and finishes.
    agent.hold(false);
    s.bus.release_held();
    assert_eq!(finished(&s, &w1_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &r3_id).await["status"], "succeeded");

    let runs = agent.runs();
    let kinds: Vec<&str> = runs
        .iter()
        .filter(|r| r.node == "beast")
        .map(|r| r.kind.as_str())
        .collect();
    let first_converge = kinds
        .iter()
        .position(|k| *k == action::NODE_CONVERGE)
        .expect("converge ran");
    let third_deploy = kinds
        .iter()
        .rposition(|k| *k == action::INSTANCE_DEPLOY)
        .expect("R3 ran");
    assert!(
        first_converge >= 2 && third_deploy > first_converge,
        "expected [R1, R2] -> W1 -> R3, got {kinds:?}"
    );
}

/// Multi-target exclusive converge acquires all-or-none, retains its FIFO place on every target
/// node (blocking later readers on idle targets too), while unrelated nodes proceed immediately.
#[laravel::test(app = fifo_app)]
async fn multi_target_converge_retains_place_on_every_node_while_unrelated_node_proceeds(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "canary", "10.44.0.9", &["app-dev"], None).await;
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    setup_node(&s, "shark", "10.44.0.11", &["app-dev"], None).await;
    let beast_inst = setup_default_instance("beast", "beastapp", "10.253.0.10").await;
    let canary_inst = setup_default_instance("canary", "canaryapp", "10.253.0.11").await;

    // Hold deploy on beast.
    agent.hold_kind(action::INSTANCE_DEPLOY);
    let (st, deploy_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{beast_inst}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{deploy_body}");
    let beast_deploy_id = deploy_body["data"]["id"].as_str().unwrap().to_owned();
    wait_for_order(&s, "beast", action::INSTANCE_DEPLOY).await;

    // Multi-target converge across [canary, beast] must queue all-or-none.
    let (st, batch_body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/converge",
        Some(json!({"nodes": ["canary", "beast"]})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{batch_body}");
    assert_eq!(batch_body["data"]["status"], "queued", "{batch_body}");
    let batch_id = batch_body["data"]["id"].as_str().unwrap().to_owned();

    // Unrelated node `shark` proceeds immediately even while [canary, beast] waits.
    let (st, shark_body) = call(&s, Method::POST, "/api/v1/nodes/shark/converge", None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{shark_body}");
    assert_eq!(shark_body["data"]["status"], "running", "{shark_body}");
    let shark_done = finished(&s, shark_body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(shark_done["status"], "succeeded", "{shark_done}");

    // Later reader on `canary` (which had no active work) MUST queue behind [canary, beast]
    // because the multi-target writer retains its FIFO place on `canary`.
    let (st, canary_deploy) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{canary_inst}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{canary_deploy}");
    assert_eq!(
        canary_deploy["data"]["status"], "queued",
        "later reader on canary must not overtake queued multi-target converge: {canary_deploy}"
    );
    let canary_deploy_id = canary_deploy["data"]["id"].as_str().unwrap().to_owned();

    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| (r.node == "canary" || r.node == "beast") && r.kind == action::NODE_CONVERGE)
    );
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| r.node == "canary" && r.kind == action::INSTANCE_DEPLOY)
    );

    // Release beast's deploy: [canary, beast] runs and finishes, then canary's deploy runs.
    agent.hold(false);
    s.bus.release_held();
    assert_eq!(finished(&s, &beast_deploy_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &batch_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &canary_deploy_id).await["status"], "succeeded");
}

/// Opposite replicas (`beast -> shark` and `shark -> beast`) run concurrently without deadlock
/// and block exclusive operations on both nodes until both settle.
#[laravel::test(app = fifo_app)]
async fn opposite_replicas_run_without_deadlock_and_block_exclusive_on_both_nodes(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(
        &s,
        "beast",
        "10.44.0.10",
        &["app-dev"],
        Some("192.168.42.10"),
    )
    .await;
    setup_node(
        &s,
        "shark",
        "10.44.0.11",
        &["app-dev"],
        Some("192.168.42.11"),
    )
    .await;
    let cluster = clusters::insert(
        &clusters::Fields {
            name: "pair".into(),
            tld: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    clusters::add_member(cluster, "beast", Utc::now())
        .await
        .unwrap();
    clusters::add_member(cluster, "shark", Utc::now())
        .await
        .unwrap();
    let beast_inst = setup_default_instance("beast", "rep-a", "10.253.0.20").await;
    let shark_inst = setup_default_instance("shark", "rep-b", "10.253.0.21").await;

    agent.hold_kind(action::INSTANCE_REPLICA);
    let (st_ab, ab_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{beast_inst}/replicas"),
        Some(json!({"destination": "shark", "enabled": true})),
    )
    .await;
    assert_eq!(st_ab, StatusCode::ACCEPTED, "{ab_body}");
    assert_eq!(ab_body["data"]["status"], "running");
    let ab_id = ab_body["data"]["id"].as_str().unwrap().to_owned();

    let (st_ba, ba_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{shark_inst}/replicas"),
        Some(json!({"destination": "beast", "enabled": true})),
    )
    .await;
    assert_eq!(st_ba, StatusCode::ACCEPTED, "{ba_body}");
    assert_eq!(
        ba_body["data"]["status"], "running",
        "opposite replica must run concurrently as Shared without deadlock: {ba_body}"
    );
    let ba_id = ba_body["data"]["id"].as_str().unwrap().to_owned();

    wait_for_order(&s, "shark", action::INSTANCE_REPLICA).await;
    wait_for_order(&s, "beast", action::INSTANCE_REPLICA).await;

    // Exclusive converges on BOTH beast and shark must queue.
    let (st_b, conv_b) = call(&s, Method::POST, "/api/v1/nodes/beast/converge", None).await;
    assert_eq!(st_b, StatusCode::ACCEPTED, "{conv_b}");
    assert_eq!(conv_b["data"]["status"], "queued", "{conv_b}");
    let conv_b_id = conv_b["data"]["id"].as_str().unwrap().to_owned();

    let (st_s, conv_s) = call(&s, Method::POST, "/api/v1/nodes/shark/converge", None).await;
    assert_eq!(st_s, StatusCode::ACCEPTED, "{conv_s}");
    assert_eq!(conv_s["data"]["status"], "queued", "{conv_s}");
    let conv_s_id = conv_s["data"]["id"].as_str().unwrap().to_owned();

    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!agent.runs().iter().any(|r| r.kind == action::NODE_CONVERGE));

    agent.hold(false);
    s.bus.release_held();
    assert_eq!(finished(&s, &ab_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &ba_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &conv_b_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &conv_s_id).await["status"], "succeeded");
}

/// Split worker deploys hold BOTH `node` and `worker_node` as Shared, blocking exclusive work on
/// the worker host, while nested runtime-only preparation (`converge_runtimes`) executes inside
/// the active deploy without self-deadlock.
#[laravel::test(app = fifo_app)]
async fn split_worker_deploy_holds_both_nodes_and_nested_runtime_converge_never_self_deadlocks(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "web", "10.44.0.20", &["app-dev"], None).await;
    setup_node(&s, "worker", "10.44.0.21", &["app-dev"], None).await;
    let now = Utc::now();

    // Record a stale runtime digest on `web` so `converge_runtimes` actually sends `node.converge`.
    let web_state: orbit_proto::state::NodeState = serde_json::from_value(json!({
        "node": "web",
        "observed_at": now,
        "roles": {},
        "tools": {},
        "settings": "",
        "runtimes": "stale-digest",
    }))
    .unwrap();
    s.node_states.record_receipt(web_state, now);
    let inst_id = setup_default_instance("web", "splitapp", "10.253.0.30").await;

    // Record a running split-worker deploy holding both `web` and `worker` in Hub FIFO.
    let split_deploy = crate::operations::record(
        "web",
        crate::operations::kinds::instances::DEPLOY,
        json!({"instance_id": inst_id, "worker_node": "worker", "commit": COMMIT_B}),
    )
    .await
    .unwrap();
    assert_eq!(split_deploy.status, db::Status::Running);

    // Nested runtime-only preparation on `web` inside the active deploy MUST NOT self-deadlock.
    let runtime_res = crate::operations::converge::converge_runtimes(&s, "web", None)
        .await
        .expect("nested converge_runtimes must not self-deadlock");
    assert_eq!(runtime_res["runtimes"], "converged", "{runtime_res}");

    // Exclusive converge on `worker` MUST queue behind the split deploy.
    let (st, conv_body) = call(&s, Method::POST, "/api/v1/nodes/worker/converge", None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{conv_body}");
    assert_eq!(
        conv_body["data"]["status"], "queued",
        "exclusive converge on split worker host must wait for split deploy: {conv_body}"
    );
    let conv_id = conv_body["data"]["id"].as_str().unwrap().to_owned();

    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| r.node == "worker" && r.kind == action::NODE_CONVERGE)
    );

    // Finish split deploy: worker converge runs and succeeds.
    let mut done = split_deploy;
    done.status = db::Status::Succeeded;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();
    assert_eq!(finished(&s, &conv_id).await["status"], "succeeded");
    assert!(
        agent
            .runs()
            .iter()
            .any(|r| r.node == "worker" && r.kind == action::NODE_CONVERGE)
    );
}

/// Cancelling a queued exclusive `tool.update` releases its FIFO slot without mutating Tool pins
/// and immediately promotes later shared readers; an admission transaction rollback releases any
/// in-memory FIFO registration cleanly.
#[laravel::test(app = fifo_app)]
async fn cancel_queued_exclusive_and_tx_rollback_release_slot_without_mutating_pins(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    setup_node(&s, "shark", "10.44.0.11", &["app-dev"], None).await;
    let inst1 = setup_default_instance("beast", "c1", "10.253.0.40").await;
    let inst2 = setup_default_instance("beast", "c2", "10.253.0.41").await;
    let agent_tool = tdb::find("beast", tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();

    // Start held reader R1 on beast.
    agent.hold_kind(action::INSTANCE_DEPLOY);
    let (st, r1_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst1}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{r1_body}");
    let r1_id = r1_body["data"]["id"].as_str().unwrap().to_owned();
    wait_for_order(&s, "beast", action::INSTANCE_DEPLOY).await;

    // Queue exclusive tool.update W1 on beast.
    let (st, w1_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/tools/{}/update", agent_tool.id),
        Some(json!({
            "desired_version": COMMIT_B,
            "release": {
                "url": "https://releases.example.com/orbit-agent.tar.gz",
                "sha256": SHA_NEW,
                "source": "orbit-agent"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{w1_body}");
    assert_eq!(w1_body["data"]["status"], "queued");
    let w1_id = w1_body["data"]["id"].as_str().unwrap().to_owned();

    // Queue later reader R2 behind W1.
    let (st, r2_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst2}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{r2_body}");
    assert_eq!(r2_body["data"]["status"], "queued");
    let r2_id = r2_body["data"]["id"].as_str().unwrap().to_owned();

    // Cancel queued W1: must settle cancelled, leave Tool pin untouched, and promote R2 immediately!
    let (st, cancel_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/operations/{w1_id}/cancel"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{cancel_body}");
    assert_eq!(finished(&s, &w1_id).await["status"], "cancelled");

    let tool_after_cancel = tdb::get(agent_tool.id).await.unwrap().unwrap();
    assert_eq!(tool_after_cancel.status, "installed");
    assert_eq!(tool_after_cancel.desired_version, None);
    assert!(tool_after_cancel.release.is_none());

    // R2 must now dispatch concurrently alongside R1!
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let deploys = agent
                .runs()
                .iter()
                .filter(|r| r.node == "beast" && r.kind == action::INSTANCE_DEPLOY)
                .count();
            if deploys >= 2 {
                return;
            }
            agent.wait_for_held_receipt().await;
        }
    })
    .await
    .expect("R2 should promote immediately once queued W1 is cancelled");

    agent.hold(false);
    s.bus.release_held();
    assert_eq!(finished(&s, &r1_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &r2_id).await["status"], "succeeded");

    // Admission transaction rollback must drop the in-memory FIFO registration cleanly.
    let rollback_err: laravel::Result<()> = db::transaction(async |_| {
        let _ = crate::operations::record(
            "shark",
            crate::operations::kind::NODE_CONVERGE,
            json!({"full": false}),
        )
        .await
        .unwrap();
        assert!(
            s.locks
                .has_exclusive_node(crate::db::node_ids::require("shark").await.unwrap(), None)
        );
        Err(laravel::Error::msg("simulated admission failure"))
    })
    .await;
    assert!(rollback_err.is_err());
    assert!(
        !s.locks
            .has_exclusive_node(crate::db::node_ids::require("shark").await.unwrap(), None),
        "rolled-back admission must release its FIFO entry"
    );
    let (st, shark_conv) = call(&s, Method::POST, "/api/v1/nodes/shark/converge", None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{shark_conv}");
    assert_eq!(shark_conv["data"]["status"], "running");
    assert_eq!(
        finished(&s, shark_conv["data"]["id"].as_str().unwrap()).await["status"],
        "succeeded"
    );
}

fn cancelled_converge_app() -> Application {
    use orbit_proto::rpc::{self, Call};

    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
            action::NODE_CONVERGE => Err(rpc::cancelled()),
            rpc::CancelOrder::KIND => Ok(json!(rpc::CancelOrderReply::Signaled)),
            _ => Ok(json!({})),
        });
        agent.hold_kind(action::NODE_CONVERGE);
        s.bus = Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = cancelled_converge_app)]
async fn a_cancelled_converge_keeps_its_id_and_its_wait_hint_until_it_ends(app: Application) {
    let s = state(&app).await;
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    let (st, started) = call(&s, Method::POST, "/api/v1/nodes/beast/converge", None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{started}");
    let id = started["data"]["id"].as_str().unwrap();
    let path = format!("/api/v1/operations/{id}");
    let cancel = format!("{path}/cancel");
    wait_for_order(&s, "beast", action::NODE_CONVERGE).await;

    let (st, accepted) = call(&s, Method::POST, &cancel, None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{accepted}");
    let (_, shown) = call(&s, Method::GET, &path, None).await;
    for pending in [&accepted["data"], &shown["data"]] {
        assert_eq!(pending["id"], id);
        assert_eq!(pending["status"], "running", "{pending}");
        let wait = pending["poll_after_seconds"].as_u64().unwrap();
        assert!((2..=15).contains(&wait), "{pending}");
    }

    s.bus.release_held();
    let done = finished(&s, id).await;
    assert_eq!(done["id"], id);
    assert_eq!(done["status"], "cancelled", "{done}");
    assert_eq!(done["poll_after_seconds"], Value::Null);
    let (st, repeated) = call(&s, Method::POST, &cancel, None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{repeated}");
    assert_eq!(repeated["error"]["code"], "operation.already_finished");
    let unknown = "/api/v1/operations/00000000-0000-4000-8000-000000000099/cancel";
    let (st, unknown) = call(&s, Method::POST, unknown, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{unknown}");
    assert_eq!(unknown["error"]["code"], "not_found");
    assert_eq!(crate::api::tests::operation_count().await, 1);
}

/// Restart recovery (`operations::resume`) replays open operations in persisted SQLite `rowid`
/// order, preserving FIFO sequencing and deferred fleet pins across a Hub restart.
#[laravel::test(app = fifo_app)]
async fn restart_recovery_preserves_rowid_fifo_order_and_deferred_fleet_pin(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    setup_node(&s, "shark", "10.44.0.11", &["app-dev"], None).await;
    let agent_tool = tdb::find("beast", tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();

    // Seed three persisted open operations directly in SQLite (simulating a Hub crash before
    // any in-memory Locks exist):
    //   rowid 1: W1 (resumable node.converge on beast with deferred_agent_pin, Running)
    //   rowid 2: W2 (resumable node.converge on [beast, shark], Queued behind W1)
    let now = Utc::now();
    let w1_id = uuid::Uuid::new_v4();
    let w2_id = uuid::Uuid::new_v4();
    let deferred_pin = crate::operations::converge::DeferredAgentPin {
        sha: COMMIT_B.into(),
        release: Some(tdb::Release {
            url: "https://releases.example.com/orbit-agent.tar.gz".into(),
            sha256: SHA_NEW.into(),
            source: "orbit-agent".into(),
            unit: None,
            manifest: None,
        }),
        linux_aarch64: None,
    };
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = 'beast'), 'node.converge', ?2, 'running', ?3)",
    )
    .unwrap()
    .bind(w1_id.to_string())
    .bind(json!({"roles": null, "full": false, "deferred_agent_pin": deferred_pin}).to_string())
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES (?1, '*', 'node.converge', ?2, 'queued', ?3)",
    )
    .unwrap()
    .bind(w2_id.to_string())
    .bind(json!({"nodes": ["beast", "shark"], "full": false}).to_string())
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();

    // Hold NODE_CONVERGE on restart so we can observe W1 running alone while W2 stays queued.
    agent.hold_kind(action::NODE_CONVERGE);
    crate::operations::resume(&s).await.unwrap();
    wait_for_order(&s, "beast", action::NODE_CONVERGE).await;

    // W1 acquired Exclusive and applied its persisted deferred_agent_pin; W2 stays queued and
    // has NOT touched `shark` yet!
    let pinned_tool = tdb::get(agent_tool.id).await.unwrap().unwrap();
    assert_eq!(pinned_tool.desired_version.as_deref(), Some(COMMIT_B));
    assert_eq!(
        db::get_operation(w2_id).await.unwrap().unwrap().status,
        db::Status::Queued
    );
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::NODE_CONVERGE),
        "W2 must not touch shark while queued behind W1 after restart"
    );

    // Release receipts: W1 settles, THEN W2 acquires [beast, shark] and settles.
    agent.hold(false);
    s.bus.release_held();
    assert_eq!(
        finished(&s, &w1_id.to_string()).await["status"],
        "succeeded"
    );
    assert_eq!(
        finished(&s, &w2_id.to_string()).await["status"],
        "succeeded"
    );
    assert!(
        agent
            .runs()
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::NODE_CONVERGE)
    );
}

/// A fleet repin that waits behind shared work keeps the identities of its nodes when its pin joins its input, so the
/// busy checks see each of them and a restart holds each of them again. Answers name them.
#[laravel::test(app = fifo_app)]
async fn a_deferred_fleet_pin_keeps_the_identities_of_its_nodes(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    setup_node(&s, "shark", "10.44.0.11", &["app-dev"], None).await;
    let names = ["beast".to_owned(), "shark".to_owned()];
    let ids = db::node_ids::require_all(&names).await.unwrap();
    let tools = [
        tdb::find("beast", tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap(),
        tdb::find("shark", tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap(),
    ];
    let earlier = crate::operations::record(
        "shark",
        crate::operations::kinds::instances::DEPLOY,
        json!({"instance_id": 106, "commit": COMMIT_B}),
    )
    .await
    .unwrap();
    assert_eq!(earlier.status, db::Status::Running);
    let pin = crate::operations::converge::DeferredAgentPin {
        sha: COMMIT_B.into(),
        release: Some(tdb::Release {
            url: "https://releases.example.com/orbit-agent.tar.gz".into(),
            sha256: SHA_NEW.into(),
            source: "orbit-agent".into(),
            unit: None,
            manifest: None,
        }),
        linux_aarch64: None,
    };
    let admitted = db::transaction(async |_| {
        Ok(crate::api::converge::admit_fleet(&s, &names, &tools, Some(pin.clone())).await)
    })
    .await
    .unwrap()
    .unwrap();
    let fleet = admitted.operation.clone();
    assert_eq!(fleet.status, db::Status::Queued);
    assert_eq!(fleet.input["nodes"], json!(names));
    assert_eq!(fleet.input["deferred_agent_pin"], json!(pin));

    let stored = db::sql("SELECT params FROM operations WHERE id = ?1")
        .unwrap()
        .bind(fleet.id.to_string())
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    let stored: Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        stored,
        json!({"nodes": ids.iter().map(ToString::to_string).collect::<Vec<_>>(), "full": false,
            "agent_fleet": true, "deferred_agent_pin": pin})
    );
    for name in &names {
        assert!(
            db::has_running_node_operation(name).await.unwrap(),
            "{name}"
        );
    }
    let shown = |id: uuid::Uuid| format!("/api/v1/operations/{id}");
    let (_, body) = call(&s, Method::GET, &shown(fleet.id), None).await;
    let read = db::get_operation(fleet.id).await.unwrap().unwrap();
    assert_eq!(
        orbit_hub_core::api::operations::public_input(&read)["nodes"],
        json!(names)
    );
    for id in &ids {
        assert!(!body.to_string().contains(&id.to_string()), "{body}");
    }

    // The Hub stops with both open, and starts again without any lock.
    drop(admitted);
    s.locks.release(fleet.id);
    s.locks.release(earlier.id);
    agent.hold_kind(action::NODE_CONVERGE);
    crate::operations::resume(&s).await.unwrap();
    wait_for_order(&s, "beast", action::NODE_CONVERGE).await;
    for (name, id) in names.iter().zip(&ids) {
        assert!(s.locks.has_exclusive_node(*id, None), "{name}");
    }
    for tool in &tools {
        let pinned = tdb::get(tool.id).await.unwrap().unwrap();
        assert_eq!(pinned.desired_version.as_deref(), Some(COMMIT_B));
    }
    agent.hold(false);
    s.bus.release_held();
    assert_eq!(
        finished(&s, &fleet.id.to_string()).await["status"],
        "succeeded"
    );
}

/// Database imports and `database_server.transfer` hold Shared node ownership so exclusive
/// `node.converge` waits behind them, while opposite database server transfers never deadlock.
#[laravel::test(app = fifo_app)]
async fn database_import_and_opposite_server_transfers_follow_shared_exclusive_fifo(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "db1", "10.44.0.30", &["database"], None).await;
    setup_node(&s, "db2", "10.44.0.31", &["database"], None).await;

    // Open Shared database.import on db1 + opposite Shared database_server.transfer (db1 <-> db2).
    let imp = crate::operations::record(
        "db1",
        crate::operations::kinds::databases::IMPORT,
        json!({"server_id": 1, "slug": "shop"}),
    )
    .await
    .unwrap();
    let tx_12 = crate::operations::record(
        "db1",
        crate::operations::kinds::databases::SERVER_TRANSFER,
        json!({"server_id": 2, "source": "db1", "destination": "db2"}),
    )
    .await
    .unwrap();
    let tx_21 = crate::operations::record(
        "db2",
        crate::operations::kinds::databases::SERVER_TRANSFER,
        json!({"server_id": 3, "source": "db2", "destination": "db1"}),
    )
    .await
    .unwrap();
    assert_eq!(imp.status, db::Status::Running);
    assert_eq!(tx_12.status, db::Status::Running);
    assert_eq!(
        tx_21.status,
        db::Status::Running,
        "opposite database_server.transfer must run concurrently without deadlock"
    );

    // Exclusive converge on db1 and db2 must queue behind them.
    let (st1, c1) = call(&s, Method::POST, "/api/v1/nodes/db1/converge", None).await;
    assert_eq!(st1, StatusCode::ACCEPTED, "{c1}");
    assert_eq!(c1["data"]["status"], "queued", "{c1}");
    let c1_id = c1["data"]["id"].as_str().unwrap().to_owned();

    let (st2, c2) = call(&s, Method::POST, "/api/v1/nodes/db2/converge", None).await;
    assert_eq!(st2, StatusCode::ACCEPTED, "{c2}");
    assert_eq!(c2["data"]["status"], "queued", "{c2}");
    let c2_id = c2["data"]["id"].as_str().unwrap().to_owned();

    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(!agent.runs().iter().any(|r| r.kind == action::NODE_CONVERGE));

    // Finish only tx_12 and tx_21: db2 is now free so c2 runs, while db1 still waits for imp!
    for mut op in [tx_12, tx_21] {
        op.status = db::Status::Succeeded;
        op.finished_at = Some(Utc::now());
        db::finish_operation(&op).await.unwrap();
    }
    assert_eq!(finished(&s, &c2_id).await["status"], "succeeded");
    assert_eq!(
        db::get_operation(c1_id.parse().unwrap())
            .await
            .unwrap()
            .unwrap()
            .status,
        db::Status::Queued,
        "db1 converge must still wait while database.import holds db1"
    );

    // Finish imp: db1 converge runs and succeeds.
    let mut imp_done = imp;
    imp_done.status = db::Status::Succeeded;
    imp_done.finished_at = Some(Utc::now());
    db::finish_operation(&imp_done).await.unwrap();
    assert_eq!(finished(&s, &c1_id).await["status"], "succeeded");
}

/// Finding 2 regression: split `instance.database_add` records `worker_node` in its Operation
/// input and holds Shared FIFO ownership on BOTH web and worker nodes, blocking exclusive
/// `node.converge` on the worker host until the attachment finishes.
#[laravel::test(app = fifo_app)]
async fn split_database_add_holds_worker_node_and_blocks_worker_converge(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "web", "10.44.0.40", &["app-prod"], None).await;
    setup_node(&s, "worker", "10.44.0.41", &["app-prod"], None).await;
    let _db_id = orbit_hub_test_support::databases::active_database().await;
    db::record_seal_key("db", &agent.seal_key("db"))
        .await
        .unwrap();

    let now = Utc::now();
    let project = pdb::insert_project(
        &pdb::ProjectFields {
            name: "splitdb".into(),
            slug: "splitdb".into(),
            code: "SPLITDB".into(),
            kind: "laravel-app".into(),
            repository_url: Some("https://github.com/org/splitdb.git".into()),
            repository_identity: None,
            source_access: "public".into(),
            default_branch: Some("main".into()),
            root: None,
            node: None,
            instructions: None,
            mail: Default::default(),
            php_version: None,
            bun_version: None,
        },
        now,
    )
    .await
    .unwrap();
    let inst = idb::insert(
        &idb::NewInstance {
            project_id: project.id,
            node: "web".into(),
            worker_node: Some("worker".into()),
            name: "production".into(),
            branch: Some("main".into()),
            root: None,
            domain: Some("splitdb.example.com".into()),
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_status(inst.id, idb::status::ACTIVE, now)
        .await
        .unwrap();

    agent.hold_kind(action::INSTANCE_CONNECTION_ENVIRONMENT);
    let (st, attach_body) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/instances/{}/database-connections/shop", inst.id),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{attach_body}");
    assert_eq!(attach_body["data"]["status"], "running", "{attach_body}");
    assert_eq!(attach_body["data"]["input"]["worker_node"], "worker");
    let attach_op_id = attach_body["data"]["id"].as_str().unwrap().to_owned();
    wait_for_order(&s, "web", action::INSTANCE_CONNECTION_ENVIRONMENT).await;

    // Exclusive converge on `worker` MUST queue behind the split `instance.database_add`.
    let (st, conv_body) = call(&s, Method::POST, "/api/v1/nodes/worker/converge", None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{conv_body}");
    assert_eq!(
        conv_body["data"]["status"], "queued",
        "worker converge must queue behind split database_add: {conv_body}"
    );
    let conv_id = conv_body["data"]["id"].as_str().unwrap().to_owned();

    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| r.node == "worker" && r.kind == action::NODE_CONVERGE)
    );

    s.bus.release_held();
    assert_eq!(finished(&s, &attach_op_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &conv_id).await["status"], "succeeded");
    assert!(
        agent
            .runs()
            .iter()
            .any(|r| r.node == "worker" && r.kind == action::NODE_CONVERGE)
    );
}

/// Finding 3 regression: `node.remove` admits first with zero `drop(claim)` handoff gap. A
/// concurrent Claim (PKI/maintenance) leaves zero partial state (grants and removal claim
/// untouched), and once admitted `node.remove` blocks any concurrent Claim while waiting/running.
#[laravel::test(app = fifo_app)]
async fn node_remove_under_concurrent_claim_leaves_no_partial_state(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    setup_node(&s, "shark", "10.44.0.11", &["app-dev"], None).await;
    let now = Utc::now();
    db::access::add_grant("beast", "shark", now).await.unwrap();

    // 1. Concurrent Claim (PKI/maintenance) holds `beast`: DELETE refuses cleanly with ZERO partial state.
    let pki_claim = s
        .locks
        .try_claim([orbit_hub_core::testing::node_lock("beast").await])
        .unwrap();
    let (st, refused) = call(
        &s,
        Method::DELETE,
        "/api/v1/nodes/beast",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"]["code"], "operation.target_busy");
    assert!(
        db::access::has_grant("beast", "shark").await.unwrap(),
        "grant must remain intact when node.remove is refused"
    );
    assert!(!db::node_removal::claimed("beast").await.unwrap());
    assert!(db::get_node("beast").await.unwrap().is_some());
    drop(pki_claim);

    // 2. While a Shared deploy holds `beast`, DELETE admits queued without revoking grants yet,
    //    AND blocks any concurrent PKI/maintenance Claim from sneaking in!
    let inst = setup_default_instance("beast", "rmapp", "10.253.0.70").await;
    agent.hold_kind(action::INSTANCE_DEPLOY);
    let (st, deploy_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{deploy_body}");
    let deploy_id = deploy_body["data"]["id"].as_str().unwrap().to_owned();
    wait_for_order(&s, "beast", action::INSTANCE_DEPLOY).await;

    // Delete instance first so refusal_for passes? Use `offline: true, force: true` on a clean node
    // or verify `node_remove` queues when no instances remain — remove `inst` row after deploy is held?
    // Even cleaner: finish deploy later after creating a fresh removable node `temp` with a Shared op!
    setup_node(&s, "temp", "10.44.0.12", &[], None).await;
    db::access::add_grant("temp", "shark", now).await.unwrap();
    let shared_op = crate::operations::record(
        "temp",
        crate::operations::kinds::instances::DEPLOY,
        json!({"instance_id": 999, "commit": COMMIT_B}),
    )
    .await
    .unwrap();
    assert_eq!(shared_op.status, db::Status::Running);

    let (st, rm_body) = call(
        &s,
        Method::DELETE,
        "/api/v1/nodes/temp",
        Some(json!({"offline": true, "force": true})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{rm_body}");
    assert_eq!(rm_body["data"]["status"], "queued", "{rm_body}");
    let rm_id = rm_body["data"]["id"].as_str().unwrap().to_owned();

    // Grants & removal claim stay intact while queued, AND concurrent PKI Claim cannot sneak in!
    assert!(db::access::has_grant("temp", "shark").await.unwrap());
    assert!(!db::node_removal::claimed("temp").await.unwrap());
    assert!(
        s.locks
            .try_claim([orbit_hub_core::testing::node_lock("temp").await])
            .is_err(),
        "concurrent PKI/maintenance Claim must be refused while node.remove is queued"
    );

    // Finish Shared op on `temp`: `node.remove` acquires Exclusive, revokes grants, and removes `temp`.
    let mut done_shared = shared_op;
    done_shared.status = db::Status::Succeeded;
    done_shared.finished_at = Some(Utc::now());
    db::finish_operation(&done_shared).await.unwrap();
    assert_eq!(finished(&s, &rm_id).await["status"], "succeeded");
    assert!(db::get_node("temp").await.unwrap().is_none());

    s.bus.release_held();
    assert_eq!(finished(&s, &deploy_id).await["status"], "succeeded");
}

/// Finding 4 regression: a persisted queued `node.role_relocate` continuation (`continued: true`)
/// resumed after a Hub restart ONLY retires the source and never repeats `prepare`/`cutover`.
#[laravel::test(app = fifo_app)]
async fn queued_relocate_continuation_survives_restart_and_only_retires(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "src", "10.44.0.50", &["app-dev"], None).await;
    setup_node(&s, "dst", "10.44.0.51", &["app-dev"], None).await;
    let now = Utc::now();

    // Seed an earlier failed relocation + a persisted queued continuation (no `cutover` step yet!).
    let cont_id = uuid::Uuid::new_v4();
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = 'dst'), 'node.role_relocate', ?2, 'queued', ?3)",
    )
    .unwrap()
    .bind(cont_id.to_string())
    .bind(
        json!({
            "role": "app-dev",
            "from": "src",
            "instance_ids": [],
            "continued": true,
        })
        .to_string(),
    )
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();

    crate::operations::resume(&s).await.unwrap();
    let done = finished(&s, &cont_id.to_string()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["continued"], true, "{done}");
    assert_eq!(db::get_role("src", "app-dev").await.unwrap(), None);
    assert_eq!(
        db::get_role("dst", "app-dev")
            .await
            .unwrap()
            .unwrap()
            .status,
        "active"
    );
    let runs = agent.runs();
    assert!(
        runs.iter()
            .any(|r| r.node == "src" && r.kind == action::ROLE_REMOVE),
        "continuation must retire source: {runs:?}"
    );
    assert!(
        !runs.iter().any(|r| r.kind == action::ROLE_ADD),
        "restarted queued continuation must never repeat prepare/cutover ROLE_ADD: {runs:?}"
    );
}

/// Finding 5 regression: two competing non-rename `PATCH /nodes/{node}/settings` requests while a
/// Shared `instance.create` is in flight serialize cleanly and BOTH mutations persist with no lost
/// update.
#[laravel::test(app = fifo_app)]
async fn competing_non_rename_settings_patches_serialize_and_both_persist_during_shared_create(
    app: Application,
) {
    let s = state(&app).await;
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;

    // Hold a Shared `instance.create` on `beast`.
    let shared_create = crate::operations::record(
        "beast",
        crate::operations::kinds::instances::CREATE,
        json!({"instance_id": 501}),
    )
    .await
    .unwrap();
    assert_eq!(shared_create.status, db::Status::Running);

    let ((st1, b1), (st2, b2)) = tokio::join!(
        call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/beast/settings",
            Some(json!({"task_instances": true, "task_slots": 4})),
        ),
        call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/beast/settings",
            Some(json!({"caddy_http_port": 8080})),
        ),
    );
    assert_eq!(st1, StatusCode::OK, "{b1}");
    assert_eq!(st2, StatusCode::OK, "{b2}");

    let node = db::get_node("beast").await.unwrap().unwrap();
    assert_eq!(node.settings.task_instances, Some(true));
    assert_eq!(node.settings.task_slots, Some(4));
    assert_eq!(node.settings.caddy_http_port, Some(8080));

    let mut done = shared_create;
    done.status = db::Status::Succeeded;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();
}

/// Multi-writer FIFO + idempotency regression: two distinct valid exclusive writers
/// (`node.converge` then manual agent `tool.update` with `Idempotency-Key`) both queue in strict
/// FIFO behind an active reader `R1` and ahead of a later reader `R2`, preserving idempotency and
/// pin deferral until each writer runs alone in turn: `R1 -> W1 -> W2 -> R2`.
#[laravel::test(app = fifo_app)]
async fn two_distinct_valid_writers_queue_fifo_behind_reader_and_block_later_reader(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    let inst1 = setup_default_instance("beast", "mw1", "10.253.0.80").await;
    let inst2 = setup_default_instance("beast", "mw2", "10.253.0.81").await;
    let agent_tool = tdb::find("beast", tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();

    // 1. Reader R1 runs and holds its receipt.
    agent.hold_kind(action::INSTANCE_DEPLOY);
    let (st, r1_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst1}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{r1_body}");
    let r1_id = r1_body["data"]["id"].as_str().unwrap().to_owned();
    wait_for_order(&s, "beast", action::INSTANCE_DEPLOY).await;

    // 2. Writer W1 (`node.converge`) queues behind R1.
    let (st, w1_body) = call(&s, Method::POST, "/api/v1/nodes/beast/converge", None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{w1_body}");
    assert_eq!(w1_body["data"]["status"], "queued", "{w1_body}");
    let w1_id = w1_body["data"]["id"].as_str().unwrap().to_owned();

    // 3. Writer W2 (manual agent `tool.update` with Idempotency-Key) ALSO queues behind W1!
    let update_payload = json!({
        "desired_version": COMMIT_B,
        "release": {
            "url": "https://releases.example.com/orbit-agent.tar.gz",
            "sha256": SHA_NEW,
            "source": "orbit-agent"
        }
    });
    let update_uri = format!("/api/v1/tools/{}/update", agent_tool.id);
    let w2_req = || {
        use orbit_hub_core::testing::HubRequests as _;
        app.post(&update_uri)
            .header("Idempotency-Key", "fifo-writer-2-key")
            .json(&update_payload)
    };
    let w2_res = w2_req().await;
    assert_eq!(w2_res.status(), StatusCode::ACCEPTED, "{}", w2_res.text());
    let w2_body: Value = w2_res.json();
    assert_eq!(
        w2_body["data"]["status"], "queued",
        "second valid independent writer must queue in FIFO behind first writer: {w2_body}"
    );
    let w2_id = w2_body["data"]["id"].as_str().unwrap().to_owned();

    // Idempotency replay returns the exact same queued Operation ID!
    let replay_res = w2_req().await;
    assert_eq!(replay_res.status(), StatusCode::ACCEPTED);
    let replay_body: Value = replay_res.json();
    assert_eq!(replay_body["data"]["id"], w2_id);

    // Tool pin stays untouched while W2 waits behind W1.
    let tool_waiting = tdb::get(agent_tool.id).await.unwrap().unwrap();
    assert_eq!(tool_waiting.status, "installed");
    assert_eq!(tool_waiting.desired_version, None);

    // 4. Later reader R2 queues behind W2 and cannot overtake either writer.
    let (st, r2_body) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst2}/deploy"),
        Some(json!({"commit": COMMIT_B})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{r2_body}");
    assert_eq!(r2_body["data"]["status"], "queued", "{r2_body}");
    let r2_id = r2_body["data"]["id"].as_str().unwrap().to_owned();

    // Release R1, holding NODE_CONVERGE: W1 runs ALONE while W2 (pin untouched) and R2 wait.
    s.bus.release_held();
    agent.hold_kind(action::NODE_CONVERGE);
    assert_eq!(finished(&s, &r1_id).await["status"], "succeeded");
    wait_for_order(&s, "beast", action::NODE_CONVERGE).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        tdb::get(agent_tool.id)
            .await
            .unwrap()
            .unwrap()
            .desired_version,
        None,
        "W2 pin must still be untouched while W1 executes"
    );
    assert!(!agent.runs().iter().any(|r| r.kind == action::TOOL_UPDATE));

    // Release W1, holding TOOL_UPDATE: W2 acquires Exclusive, applies pin, runs ALONE while R2 waits.
    s.bus.release_held();
    agent.hold_kind(action::TOOL_UPDATE);
    assert_eq!(finished(&s, &w1_id).await["status"], "succeeded");
    wait_for_order(&s, "beast", action::TOOL_UPDATE).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        agent
            .runs()
            .iter()
            .filter(|r| r.node == "beast" && r.kind == action::INSTANCE_DEPLOY)
            .count(),
        1,
        "R2 must still wait while W2 executes exclusively"
    );

    // Release W2: W2 settles, then R2 runs and settles.
    s.bus.release_held();
    assert_eq!(finished(&s, &w2_id).await["status"], "succeeded");
    assert_eq!(finished(&s, &r2_id).await["status"], "succeeded");

    // Verify exact order on beast: R1 -> W1 -> W2 -> R2.
    let runs = agent.runs();
    let beast_kinds: Vec<&str> = runs
        .iter()
        .filter(|r| r.node == "beast")
        .map(|r| r.kind.as_str())
        .collect();
    let pos_r1 = beast_kinds
        .iter()
        .position(|k| *k == action::INSTANCE_DEPLOY)
        .unwrap();
    let pos_w1 = beast_kinds
        .iter()
        .position(|k| *k == action::NODE_CONVERGE)
        .unwrap();
    let pos_w2 = beast_kinds
        .iter()
        .position(|k| *k == action::TOOL_UPDATE)
        .unwrap();
    let pos_r2 = beast_kinds
        .iter()
        .rposition(|k| *k == action::INSTANCE_DEPLOY)
        .unwrap();
    assert!(
        pos_r1 < pos_w1 && pos_w1 < pos_w2 && pos_w2 < pos_r2,
        "expected R1 < W1 < W2 < R2, got {beast_kinds:?}"
    );
}

/// Restart persistence regression for queued manual agent `tool.update`:
/// - A queued, never-dispatched manual agent `tool.update` persists non-secret `deferred_update`
///   and resumes in its original `rowid` FIFO place between W1 and W3.
/// - A `running` (already-dispatched) `tool.update` NEVER blindly replays on restart; it settles
///   `failed` (`operation.interrupted`) without dispatching a second order.
#[laravel::test(app = fifo_app)]
async fn queued_manual_agent_update_resumes_in_original_fifo_place_while_running_does_not_replay(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    setup_node(&s, "beast", "10.44.0.10", &["app-dev"], None).await;
    setup_node(&s, "shark", "10.44.0.11", &["app-dev"], None).await;
    let beast_tool = tdb::find("beast", tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();
    let shark_tool = tdb::find("shark", tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE)
        .await
        .unwrap()
        .unwrap();
    let now = Utc::now();

    let w1_id = uuid::Uuid::new_v4();
    let w2_id = uuid::Uuid::new_v4();
    let w3_id = uuid::Uuid::new_v4();
    let running_update_id = uuid::Uuid::new_v4();

    // rowid 1: W1 (`node.converge` on beast, Running)
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = 'beast'), 'node.converge', ?2, 'running', ?3)",
    )
    .unwrap()
    .bind(w1_id.to_string())
    .bind(json!({"roles": null, "full": false}).to_string())
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();

    // rowid 2: W2 (manual agent `tool.update` on beast, Queued, with persisted deferred_update)
    let deferred = crate::operations::tools::DeferredUpdate {
        tool_id: beast_tool.id,
        desired: Some(COMMIT_B.into()),
        repository_id: None,
        release: Some(tdb::Release {
            url: "https://releases.example.com/orbit-agent.tar.gz".into(),
            sha256: SHA_NEW.into(),
            source: "orbit-agent".into(),
            unit: None,
            manifest: None,
        }),
        pinned: None,
    };
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = 'beast'), 'tool.update', ?2, 'queued', ?3)",
    )
    .unwrap()
    .bind(w2_id.to_string())
    .bind(
        json!({
            "tool_id": beast_tool.id,
            "manager": tdb::AGENT_MANAGER,
            "package": tdb::AGENT_PACKAGE,
            "desired_version": COMMIT_B,
            "repository": null,
            "previous": null,
            "deferred_update": deferred,
        })
        .to_string(),
    )
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();

    // rowid 3: W3 (`node.converge` on [beast, shark], Queued behind W2)
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES (?1, '*', 'node.converge', ?2, 'queued', ?3)",
    )
    .unwrap()
    .bind(w3_id.to_string())
    .bind(json!({"nodes": ["beast", "shark"], "full": false}).to_string())
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();

    // Negative control: an already-Running `tool.update` on `shark` MUST NOT replay!
    db::sql(
        "INSERT INTO operations (id, node, kind, params, status, created_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = 'shark'), 'tool.update', ?2, 'running', ?3)",
    )
    .unwrap()
    .bind(running_update_id.to_string())
    .bind(
        json!({
            "tool_id": shark_tool.id,
            "manager": tdb::AGENT_MANAGER,
            "package": tdb::AGENT_PACKAGE,
            "desired_version": COMMIT_B,
            "repository": null,
            "previous": null,
        })
        .to_string(),
    )
    .bind(db::ts(now))
    .statement()
    .await
    .unwrap();

    agent.hold_kind(action::NODE_CONVERGE);
    crate::operations::resume(&s).await.unwrap();
    wait_for_order(&s, "beast", action::NODE_CONVERGE).await;

    // Negative control: running `tool.update` on `shark` was interrupted, NEVER replayed!
    let interrupted = db::get_operation(running_update_id).await.unwrap().unwrap();
    assert_eq!(interrupted.status, db::Status::Failed);
    assert_eq!(
        interrupted.error_code.as_deref(),
        Some("operation.interrupted")
    );
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::TOOL_UPDATE)
    );

    // While W1 executes, W2 stays queued with pin untouched, and W3 stays queued!
    assert_eq!(
        db::get_operation(w2_id).await.unwrap().unwrap().status,
        db::Status::Queued
    );
    assert_eq!(
        tdb::get(beast_tool.id)
            .await
            .unwrap()
            .unwrap()
            .desired_version,
        None
    );
    assert_eq!(
        db::get_operation(w3_id).await.unwrap().unwrap().status,
        db::Status::Queued
    );

    // Release W1, holding TOOL_UPDATE: W2 resumes in its original rowid 2 place BEFORE W3!
    s.bus.release_held();
    agent.hold_kind(action::TOOL_UPDATE);
    assert_eq!(
        finished(&s, &w1_id.to_string()).await["status"],
        "succeeded"
    );
    wait_for_order(&s, "beast", action::TOOL_UPDATE).await;
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        db::get_operation(w3_id).await.unwrap().unwrap().status,
        db::Status::Queued,
        "W3 must wait until resumed W2 completes"
    );
    assert!(
        !agent
            .runs()
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::NODE_CONVERGE)
    );

    // Release W2: W2 settles, THEN W3 acquires [beast, shark] and settles.
    s.bus.release_held();
    assert_eq!(
        finished(&s, &w2_id.to_string()).await["status"],
        "succeeded"
    );
    assert_eq!(
        finished(&s, &w3_id.to_string()).await["status"],
        "succeeded"
    );
    assert!(
        agent
            .runs()
            .iter()
            .any(|r| r.node == "shark" && r.kind == action::NODE_CONVERGE)
    );
}
