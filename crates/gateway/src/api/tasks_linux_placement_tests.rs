//! Dynamic Linux task placement, atomic shared capacity accounting, durable Linux FIFO waiting
//! queue (no head-of-line blocking), concurrent last-slot races, and all post-commit event-driven
//! wakeups (zero timers).

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::{
    ActionError, action,
    instance::{INSTANCE_NO_ELIGIBLE_TASK_NODE, INSTANCE_TASK_CAPACITY_REACHED},
};
use serde_json::{Value, json};

use super::{C1, T, lifecycle_done, ready, reserved, show, todo_task};
use crate::api::tests::{TestState, call, finished};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, clusters, instances as idb};

fn linux_agent(fail_first_create: bool) -> Arc<Agent> {
    let fail_flag = AtomicBool::new(fail_first_create);
    Agent::new(move |kind, params| {
        let identity = json!({"container": "c".repeat(64), "inner": null});
        match kind {
            action::INSTANCE_REPLICA => match params["action"]["step"].as_str().unwrap() {
                "probe" => Ok(json!("192.168.42.11")),
                "inspect" => Ok(identity),
                "offer" => Ok(json!({"sealed": "fixture", "operation": "fixture"})),
                "verify" => {
                    Ok(json!({"generation": params["plan"]["generation"], "identity": identity}))
                }
                "cleanup" => Ok(json!({"generation": params["plan"]["generation"]})),
                _ => Ok(json!({})),
            },
            action::INSTANCE_CREATE => {
                if fail_flag.swap(false, Ordering::SeqCst) {
                    return Err(ActionError::coded(
                        "instance.create_failed",
                        "simulated create failure",
                    ));
                }
                let id = params["instance_id"].as_i64().unwrap();
                Ok(json!({
                    "container": format!("instance-{id}"),
                    "address": "10.253.0.41",
                    "branch": params["branch"],
                    "commit": C1,
                    "conn": {"environment_id": format!("env-{id}")},
                    "started": [],
                    "phases": {},
                }))
            }
            action::INSTANCE_DESTROY | action::INSTANCE_SLEEP => Ok(json!({})),
            action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => Ok(json!({"installed": []})),
            _ => Ok(json!({})),
        }
    })
}

fn linux_app() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        state.bus = Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(linux_agent(false)),
        );
    })
}

fn linux_failing_first_app() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        state.bus = Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(linux_agent(true)),
        );
    })
}

async fn add_linux_node(s: &TestState, name: &str, host: &str, lan_ip: Option<&str>, online: bool) {
    let now = Utc::now();
    db::insert_node(name, host, &["app-dev".into()], now)
        .await
        .unwrap();
    db::set_role(name, "app-dev", "active", now).await.unwrap();
    db::set_nats_key(name, &format!("nats-{name}"))
        .await
        .unwrap();
    db::record_seal_key(name, &s.bus.agent().unwrap().seal_key(name))
        .await
        .unwrap();
    if let Some(ip) = lan_ip {
        db::node_settings::set_lan_ip(name, Some(ip.parse().unwrap()))
            .await
            .unwrap();
    }
    if online {
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
    }
}

async fn patch_task_settings(s: &TestState, node: &str, enabled: Value, slots: Value) {
    let (st, body) = call(
        s,
        Method::PATCH,
        &format!("/api/v1/nodes/{node}/settings"),
        Some(json!({"task_instances": enabled, "task_slots": slots})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
}

async fn add_default(project: i64, node: &str) -> i64 {
    let now = Utc::now();
    let i = idb::insert(
        &idb::NewInstance {
            project_id: project,
            node: node.into(),
            worker_node: None,
            name: idb::DEFAULT.into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_seed(i.id, &format!("seed-{C1}"), C1, now)
        .await
        .unwrap();
    idb::set_status(i.id, idb::status::ACTIVE, now)
        .await
        .unwrap();
    i.id
}

async fn add_active_feature(project: i64, default_id: i64, node: &str, name: &str) -> i64 {
    let now = Utc::now();
    let i = idb::insert(
        &idb::NewInstance {
            project_id: project,
            node: node.into(),
            worker_node: None,
            name: name.into(),
            branch: Some(name.into()),
            root: None,
            domain: None,
            source_instance_id: Some(default_id),
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_status(i.id, idb::status::ACTIVE, now)
        .await
        .unwrap();
    i.id
}

async fn enable_replica(s: &TestState, default_id: i64, destination: &str) -> Value {
    let (st, body) = call(
        s,
        Method::POST,
        &format!("/api/v1/instances/{default_id}/replicas"),
        Some(json!({"destination": destination, "enabled": true})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = finished(s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    body["data"].clone()
}

async fn create_project(s: &TestState, slug: &str) -> i64 {
    let (st, body) = call(
        s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({
            "slug": slug,
            "type": "laravel-app",
            "repository_url": format!("https://github.com/acme/{slug}.git"),
            "root": "public",
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_i64().unwrap()
}

async fn begin_start(app: &Application, s: &TestState, task: &Value) -> db::Operation {
    let (st, body) = call(s, Method::POST, &format!("{T}/{task}/start"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(app, &body["data"], "tasks.provision").await;
    db::get_operation(done.id).await.unwrap().unwrap()
}

async fn settle_linux_wakeups() {
    orbit_gateway_core::extensions::copy_admission_signals_settled().await;
    crate::extensions::settle_background().await;
}

async fn queued_at_col(task: &Value) -> Option<String> {
    db::sql("SELECT queued_at FROM task_instances WHERE task_id = ?1")
        .unwrap()
        .bind(task.as_i64().unwrap())
        .scalar::<String>()
        .await
        .unwrap()
}

async fn task_copy(project: i64, task: &Value) -> Option<idb::Instance> {
    let name = reserved(task).await?;
    idb::by_name(project, &name).await.unwrap()
}

async fn wait_create_for(s: &TestState, instance_id: i64) -> Value {
    let op = db::latest_instance_operation(instance_id, crate::operations::instances::CREATE)
        .await
        .unwrap()
        .expect("instance.create recorded");
    finished(s, &op.id.to_string()).await
}

async fn wait_task_copy(project: i64, task: &Value) -> idb::Instance {
    for _ in 0..200 {
        if let Some(copy) = task_copy(project, task).await {
            return copy;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("task {task} did not admit a copy in time");
}

/// Fail-fast `instance.no_eligible_task_node` when no candidate is opted in, then dynamic remote
/// placement onto a ready opted-in same-cluster replica when the default node is full.
#[laravel::test(app = linux_app)]
async fn linux_task_fail_fast_no_eligible_node_and_remote_replica_placement(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    add_linux_node(&s, "shark", "10.44.0.6", None, true).await;
    let cluster = clusters::insert(
        &clusters::Fields {
            name: "lan".into(),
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
    let default_id = add_default(project, "beast").await;
    let rep_op = enable_replica(&s, default_id, "shark").await;

    // Explicit opt-out on beast, shark unconfigured -> zero opted-in candidates -> fail fast!
    patch_task_settings(&s, "beast", json!(false), json!(null)).await;
    let t_fail = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &t_fail).await;
    assert_eq!(op.status, db::Status::Failed, "{op:?}");
    assert_eq!(
        op.error_code.as_deref(),
        Some(INSTANCE_NO_ELIGIBLE_TASK_NODE)
    );
    let shown = show(&s, &t_fail).await;
    assert_eq!(shown["status"], "todo");
    assert_eq!(shown["start_waiting"], Value::Null, "never queued");

    // Opt in beast (slots=1) and shark (slots=1), fill beast with 1 feature copy -> task places onto shark!
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    patch_task_settings(&s, "shark", json!(true), json!(1)).await;
    add_active_feature(project, default_id, "beast", "feat-1").await;

    let t_remote = todo_task(&s, project).await;
    let (st, body) = call(&s, Method::POST, &format!("{T}/{t_remote}/start"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let copy = wait_task_copy(project, &t_remote).await;
    let created = wait_create_for(&s, copy.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");
    let copy = idb::get(copy.id).await.unwrap().unwrap();
    assert_eq!(copy.status, idb::status::ACTIVE);
    assert_eq!(copy.node, "shark");
    assert_eq!(copy.source_instance_id, Some(default_id));
    let create_order = s
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .find(|r| r.kind == action::INSTANCE_CREATE && r.params["instance_id"] == copy.id)
        .expect("instance.create sent to shark");
    assert_eq!(create_order.node, "shark");
    assert_eq!(
        create_order.params["source"]["replica"]["generation"],
        rep_op["id"]
    );
}

/// Cross-project FIFO without head-of-line blocking: Project A waits on full Beast preserving its
/// `queued_at`, while Project B admits immediately onto Shark in the same drain pass; cancelling a
/// waiting task cleans up its waiting state.
#[laravel::test(app = linux_app)]
async fn linux_task_fifo_no_head_of_line_blocking_and_preserved_queued_at(app: Application) {
    let (s, proj_a) = ready(&app).await;
    let proj_b = create_project(&s, "beta").await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    add_linux_node(&s, "shark", "10.44.0.6", None, true).await;
    let cluster = clusters::insert(
        &clusters::Fields {
            name: "lan".into(),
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

    // Project A only has default on beast (no replica); Project B has default on beast + ready replica on shark.
    let def_a = add_default(proj_a, "beast").await;
    let def_b = add_default(proj_b, "beast").await;
    enable_replica(&s, def_b, "shark").await;

    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    patch_task_settings(&s, "shark", json!(true), json!(1)).await;
    let beast_holder = add_active_feature(proj_a, def_a, "beast", "feat-beast").await;
    let shark_holder = add_active_feature(proj_b, def_b, "shark", "feat-shark").await;

    // Queue Task A (Project A), Task B (Project B), and Task C (Project A, to cancel while waiting).
    let task_a = todo_task(&s, proj_a).await;
    let task_b = todo_task(&s, proj_b).await;
    let task_c = todo_task(&s, proj_a).await;

    for (task, pos) in [(&task_a, 1), (&task_b, 2), (&task_c, 3)] {
        let op = begin_start(&app, &s, task).await;
        assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
        assert_eq!(
            op.result.as_ref().unwrap()["waiting"]["code"],
            INSTANCE_TASK_CAPACITY_REACHED
        );
        let shown = show(&s, task).await;
        assert_eq!(
            shown["start_waiting"]["code"],
            INSTANCE_TASK_CAPACITY_REACHED
        );
        assert_eq!(shown["start_waiting"]["position"], pos);
    }
    let qa_before = queued_at_col(&task_a).await.expect("task A queued_at");

    // Cancel Task C while waiting -> waiting state and reservation cleaned up.
    let (st, body) = call(&s, Method::POST, &format!("{T}/{task_c}/cancel"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.cancel").await;
    assert_eq!(done.status, orbit_extension::OperationStatus::Succeeded);
    assert_eq!(reserved(&task_c).await, None);
    assert_eq!(show(&s, &task_c).await["start_waiting"], Value::Null);

    // Free Shark (Project B's replica) while Beast stays full:
    // Drain tries Task A first (still full -> preserves `queued_at`!), then immediately admits Task B on Shark!
    idb::set_power(shark_holder, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    settle_linux_wakeups().await;

    let copy_b = task_copy(proj_b, &task_b)
        .await
        .expect("Project B admitted on Shark without HOL blocking");
    assert_eq!(copy_b.node, "shark");
    assert_eq!(task_copy(proj_a, &task_a).await, None);
    assert_eq!(
        queued_at_col(&task_a).await,
        Some(qa_before.clone()),
        "Task A preserved its original queued_at"
    );
    let shown_a = show(&s, &task_a).await;
    assert_eq!(
        shown_a["start_waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    assert_eq!(shown_a["start_waiting"]["position"], 1);

    // Now free Beast -> Task A wakes and admits on Beast!
    idb::set_power(beast_holder, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    settle_linux_wakeups().await;

    let copy_a = task_copy(proj_a, &task_a)
        .await
        .expect("Task A admitted on Beast once freed");
    assert_eq!(copy_a.node, "beast");
}

/// Concurrent last-slot races: two concurrent `task:start` calls racing for the last slot admit
/// exactly one and queue the other FIFO; a feature `instance:create` racing `task:start` for the
/// last slot never overbooks past `task_slots`.
#[laravel::test(app = linux_app)]
async fn linux_task_concurrent_race_for_last_slot_admits_one_and_queues_second(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;

    // 1. Two concurrent `task:start` calls racing for the single slot on `beast`.
    let t1 = todo_task(&s, project).await;
    let t2 = todo_task(&s, project).await;
    let agent = Arc::clone(s.bus.agent().unwrap());
    agent.hold_kind(action::INSTANCE_CREATE);

    let path1 = format!("{T}/{t1}/start");
    let path2 = format!("{T}/{t2}/start");
    let ((st1, b1), (st2, b2)) = tokio::join!(
        call(&s, Method::POST, &path1, None),
        call(&s, Method::POST, &path2, None),
    );
    assert_eq!(st1, StatusCode::ACCEPTED, "{b1}");
    assert_eq!(st2, StatusCode::ACCEPTED, "{b2}");
    agent.wait_for_held_receipt().await;

    // Release the held create and wait for the single winner's `instance.create` and the loser's waiting provision.
    s.bus.release_held();
    let mut winner_id = None;
    let mut loser = None;
    for _ in 0..200 {
        let c1 = task_copy(project, &t1).await;
        let c2 = task_copy(project, &t2).await;
        let w1 = show(&s, &t1).await["start_waiting"]["code"] == INSTANCE_TASK_CAPACITY_REACHED;
        let w2 = show(&s, &t2).await["start_waiting"]["code"] == INSTANCE_TASK_CAPACITY_REACHED;
        if let (Some(c), true) = (&c1, w2) {
            winner_id = Some(c.id);
            loser = Some((&t2, &b2["data"]));
            break;
        }
        if let (Some(c), true) = (&c2, w1) {
            winner_id = Some(c.id);
            loser = Some((&t1, &b1["data"]));
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let winner_id = winner_id.expect("exactly one task won the last slot");
    let (loser, loser_op) = loser.expect("second task waited FIFO");
    let created = wait_create_for(&s, winner_id).await;
    assert_eq!(created["status"], "succeeded", "{created}");
    let loser_done = lifecycle_done(&app, loser_op, "tasks.provision").await;
    assert_eq!(
        loser_done.status,
        orbit_extension::OperationStatus::Succeeded
    );

    assert_eq!(
        idb::awake_dev_copy_count("beast").await.unwrap(),
        1,
        "never overbooked past 1 slot"
    );
    assert_eq!(
        usize::from(task_copy(project, &t1).await.is_some())
            + usize::from(task_copy(project, &t2).await.is_some()),
        1,
        "zero duplicate instances"
    );
    let shown_loser = show(&s, loser).await;
    assert_eq!(
        shown_loser["start_waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    assert_eq!(shown_loser["start_waiting"]["position"], 1);

    // Clear loser and sleep winner so we can test feature `instance:create` racing a fresh `task:start`.
    let (st, cancel_body) = call(&s, Method::POST, &format!("{T}/{loser}/cancel"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{cancel_body}");
    lifecycle_done(&app, &cancel_body["data"], "tasks.cancel").await;
    idb::set_power(winner_id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    settle_linux_wakeups().await;

    // 2. Feature `instance:create` + `task:start` racing for the single slot on `beast` (`task_slots = 1`).
    // Feature create is never blocked by `task_slots`, while `task:start` never admits if count >= 1.
    let t3 = todo_task(&s, project).await;
    let path3 = format!("{T}/{t3}/start");
    let ((fst, fbody), (tst, tbody)) = tokio::join!(
        call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(json!({"project": "shop", "node": "beast", "name": "feat-race"})),
        ),
        call(&s, Method::POST, &path3, None),
    );
    assert_eq!(fst, StatusCode::ACCEPTED, "{fbody}");
    assert_eq!(tst, StatusCode::ACCEPTED, "{tbody}");
    finished(&s, fbody["data"]["id"].as_str().unwrap()).await;
    let mut copy3 = None;
    for _ in 0..200 {
        if let Some(copy) = task_copy(project, &t3).await {
            copy3 = Some(copy);
            break;
        }
        if show(&s, &t3).await["start_waiting"]["code"] == INSTANCE_TASK_CAPACITY_REACHED {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    if let Some(copy) = copy3 {
        let created = wait_create_for(&s, copy.id).await;
        assert_eq!(created["status"], "succeeded", "{created}");
        assert_eq!(idb::awake_dev_copy_count("beast").await.unwrap(), 2);
        assert_eq!(copy.source_instance_id, Some(default_id));
    } else {
        lifecycle_done(&app, &tbody["data"], "tasks.provision").await;
        assert_eq!(idb::awake_dev_copy_count("beast").await.unwrap(), 1);
        assert_eq!(
            show(&s, &t3).await["start_waiting"]["code"],
            INSTANCE_TASK_CAPACITY_REACHED
        );
    }
}

/// Verifies every event-driven Linux FIFO wakeup (zero timers):
/// 1. Destroy commit (post-`idb::delete`),
/// 2. Sleep commit (`awake -> asleep`),
/// 3. Replica verified publish,
/// 4. Node `task_instances`/`task_slots` enable/raise,
/// 5. Failed create release (`status -> failed`),
/// 6. Node came online (`presence::test_come_online`),
/// 7. Gateway startup recovery (`reconcile_runtime`).
#[laravel::test(app = linux_app)]
async fn linux_task_event_driven_wakeups_on_destroy_sleep_replica_settings_online_and_restart(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    add_linux_node(&s, "shark", "10.44.0.6", None, true).await;
    add_linux_node(&s, "sabre", "10.44.0.7", None, false).await; // starts offline!
    let cluster = clusters::insert(
        &clusters::Fields {
            name: "lan".into(),
            tld: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    for node in ["beast", "shark", "sabre"] {
        clusters::add_member(cluster, node, Utc::now())
            .await
            .unwrap();
    }
    let default_id = add_default(project, "beast").await;

    // Opt in beast with 1 slot and fill it with a feature copy.
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let feat1 = add_active_feature(project, default_id, "beast", "feat-1").await;

    // Wakeup 1: Destroy commit (post-`idb::delete` via `DELETE /instances/{id}`).
    let t_destroy = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &t_destroy).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    let (st, body) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/instances/{feat1}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    settle_linux_wakeups().await;
    let c_destroy = task_copy(project, &t_destroy)
        .await
        .expect("destroy commit woke t_destroy");
    assert_eq!(c_destroy.node, "beast");

    // Wakeup 2: Sleep commit (`awake -> asleep` via agent power notice).
    let t_sleep = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &t_sleep).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    let notice = serde_json::to_vec(&orbit_proto::PowerNotice {
        instance_id: c_destroy.id.unsigned_abs(),
        power: orbit_proto::PowerState::Asleep,
        observed_at: Utc::now() + chrono::Duration::seconds(5),
    })
    .unwrap();
    assert!(
        orbit_gateway_core::power_notices::answer(&s, "beast", &notice)
            .await
            .ok
    );
    settle_linux_wakeups().await;
    let c_sleep = task_copy(project, &t_sleep)
        .await
        .expect("sleep commit woke t_sleep");
    assert_eq!(c_sleep.node, "beast");

    // Wakeup 3: Replica verified publish (opt in shark with 1 slot while replica is not yet enabled;
    // then enable & verify replica on shark -> publish post-commit wakes t_replica onto shark!).
    patch_task_settings(&s, "shark", json!(true), json!(1)).await;
    let t_replica = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &t_replica).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    enable_replica(&s, default_id, "shark").await;
    settle_linux_wakeups().await;
    let c_replica = task_copy(project, &t_replica)
        .await
        .expect("replica verified publish woke t_replica");
    assert_eq!(c_replica.node, "shark");

    // Wakeup 4: Node `task_slots` raise via `PATCH /nodes/shark/settings`.
    let t_settings = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &t_settings).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    patch_task_settings(&s, "shark", json!(true), json!(2)).await;
    settle_linux_wakeups().await;
    let c_settings = task_copy(project, &t_settings)
        .await
        .expect("task_slots raise woke t_settings");
    assert_eq!(c_settings.node, "shark");

    // Wakeup 5: Node came online (`sabre` has a ready replica and `task_instances: true, task_slots: 1`,
    // then goes offline -> `t_online` waits -> `sabre` comes back online via `presence::test_come_online`!).
    crate::presence::test_seen("sabre", "0.1.0", Utc::now())
        .await
        .unwrap();
    enable_replica(&s, default_id, "sabre").await;
    patch_task_settings(&s, "sabre", json!(true), json!(1)).await;
    s.presence.forget("sabre");
    assert!(!s.presence.is_online("sabre"));
    let t_online = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &t_online).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    assert!(
        crate::presence::test_come_online(&s, "sabre", Utc::now())
            .await
            .unwrap()
    );
    settle_linux_wakeups().await;
    let c_online = task_copy(project, &t_online)
        .await
        .expect("node online transition woke t_online");
    assert_eq!(c_online.node, "sabre");

    // Wakeup 6: Gateway restart recovery (`reconcile_runtime`).
    // Insert a persisted Linux FIFO waiting task directly (simulating a wait that survived restart
    // while a slot freed up during downtime) and call `reconcile_runtime("tasks")`.
    let t_restart = todo_task(&s, project).await;
    let restart_id = t_restart.as_i64().unwrap();
    let restart_name = format!("task-{restart_id}-restart1234567890abcdef12345678");
    let now = Utc::now().to_rfc3339();
    db::sql(
        "INSERT INTO task_instances (task_id, name, start_requested_at, waiting_code, waiting_message, waiting_since, queued_at)
         VALUES (?1, ?2, ?3, ?4, 'waiting across restart', ?3, ?3)",
    )
    .unwrap()
    .bind(restart_id)
    .bind(&restart_name)
    .bind(&now)
    .bind(INSTANCE_TASK_CAPACITY_REACHED)
    .statement()
    .await
    .unwrap();
    // Free a slot directly via SQL (without triggering runtime wakeup) to simulate downtime release.
    db::sql("UPDATE instances SET power = 'asleep' WHERE id = ?1")
        .unwrap()
        .bind(c_online.id)
        .statement()
        .await
        .unwrap();
    crate::extensions::reconcile_runtime("tasks").await;
    settle_linux_wakeups().await;
    let c_restart = task_copy(project, &t_restart)
        .await
        .expect("reconcile_runtime woke persisted Linux FIFO waiter");
    assert_eq!(c_restart.node, "sabre");
}

/// Failed create release wakeup: when a creating Linux copy fails (`status: creating -> failed`),
/// its slot is freed post-commit and immediately wakes the waiting Linux task.
#[laravel::test(app = linux_failing_first_app)]
async fn linux_task_failed_create_releases_slot_and_wakes_waiter(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let _default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;

    let t_fail = todo_task(&s, project).await;
    let t_wait = todo_task(&s, project).await;

    // Hold the failing create while it is `status = 'creating'` (occupying 1/1), queue `t_wait`,
    // then release the failing create so it transitions `creating -> failed` and wakes `t_wait`!
    let agent = Arc::clone(s.bus.agent().unwrap());
    agent.hold_kind(action::INSTANCE_CREATE);
    let (st, body) = call(&s, Method::POST, &format!("{T}/{t_fail}/start"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    agent.wait_for_held_receipt().await;

    let wait_op = begin_start(&app, &s, &t_wait).await;
    assert_eq!(
        wait_op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );

    s.bus.release_held();
    let failed_provision = lifecycle_done(&app, &body["data"], "tasks.provision").await;
    assert_eq!(
        failed_provision.status,
        orbit_extension::OperationStatus::Failed
    );
    settle_linux_wakeups().await;

    let failed_copy = task_copy(project, &t_fail).await.unwrap();
    assert_eq!(failed_copy.status, idb::status::FAILED);
    let woken_copy = task_copy(project, &t_wait)
        .await
        .expect("failed create woke t_wait");
    assert_eq!(woken_copy.node, "beast");
    let created = wait_create_for(&s, woken_copy.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");
    assert_eq!(
        idb::get(woken_copy.id).await.unwrap().unwrap().status,
        idb::status::ACTIVE
    );
}
