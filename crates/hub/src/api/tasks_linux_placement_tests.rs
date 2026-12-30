//! Dynamic Linux task placement, atomic task-slot accounting (task Instances only), durable Linux FIFO waiting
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
    create_failure::{MEMORY_INSUFFICIENT, SNAPSHOT_MISSING},
    instance::{INSTANCE_NO_ELIGIBLE_TASK_NODE, INSTANCE_TASK_CAPACITY_REACHED},
};
use serde_json::{Value, json};

use super::{C1, T, lifecycle_done, ready, reserved, show, todo_task};
use crate::api::tests::{TestState, admission_signals_settled, call, finished};
use crate::bus::{Bus, fake::Agent};
use crate::db::{self, clusters, instances as idb};

fn linux_agent(fail_first_create: bool, fail_destroy: bool) -> Arc<Agent> {
    let fail_flag = AtomicBool::new(fail_first_create);
    Agent::new(move |kind, params| match kind {
        action::INSTANCE_CREATE if fail_flag.swap(false, Ordering::SeqCst) => Err(
            ActionError::coded("instance.create_failed", "simulated create failure"),
        ),
        action::INSTANCE_DESTROY if fail_destroy => Err(ActionError::coded(
            "instance.destroy_failed",
            "simulated destroy failure",
        )),
        _ => Ok(linux_answer(kind, params)),
    })
}

/// What a healthy Linux node answers.
pub(super) fn linux_answer(kind: &str, params: &Value) -> Value {
    let identity = json!({"container": "c".repeat(64), "inner": null});
    match kind {
        action::INSTANCE_REPLICA => match params["action"]["step"].as_str().unwrap() {
            "probe" => json!("192.168.42.11"),
            "inspect" => identity,
            "offer" => json!({"sealed": "fixture", "operation": "fixture"}),
            "verify" => json!({"generation": params["plan"]["generation"], "identity": identity}),
            "cleanup" => json!({"generation": params["plan"]["generation"]}),
            _ => json!({}),
        },
        action::INSTANCE_CREATE => {
            let id = params["instance_id"].as_i64().unwrap();
            json!({
                "container": format!("instance-{id}"),
                "address": "10.253.0.41",
                "branch": params["branch"],
                "commit": C1,
                "conn": {"environment_id": format!("env-{id}")},
                "started": [],
                "phases": {},
            })
        }
        action::INSTANCE_SLEEP_FROZEN => json!({"sleep": "frozen"}),
        action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => json!({"installed": []}),
        _ => json!({}),
    }
}

pub(super) fn linux_app() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        state.bus = Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix)
                .with_agent(linux_agent(false, false)),
        );
    })
}

fn linux_failing_first_app() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        state.bus = Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix)
                .with_agent(linux_agent(true, false)),
        );
    })
}

fn linux_failing_destroy_app() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        state.bus = Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix)
                .with_agent(linux_agent(false, true)),
        );
    })
}

pub(super) async fn add_linux_node(
    s: &TestState,
    name: &str,
    host: &str,
    lan_ip: Option<&str>,
    online: bool,
) {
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

pub(super) async fn add_default(project: i64, node: &str) -> i64 {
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

/// An awake, active feature Instance of the default on `node`: never counted against `task_slots`.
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

/// An awake, active task Instance of the default on `node`: a restricted copy, which holds one of its `task_slots`.
pub(super) async fn add_active_task_copy(
    project: i64,
    default_id: i64,
    node: &str,
    name: &str,
) -> i64 {
    let id = add_active_feature(project, default_id, node, name).await;
    idb::restrict_guest(id, idb::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    id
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

pub(super) async fn create_project(s: &TestState, slug: &str) -> i64 {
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
    let project = body["data"]["id"].as_i64().unwrap();
    super::on_autopilot(project).await;
    project
}

async fn begin_start(app: &Application, s: &TestState, task: &Value) -> db::Operation {
    let (st, body) = call(s, Method::POST, &format!("{T}/{task}/start"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(app, &body["data"], "tasks.provision").await;
    db::get_operation(done.id).await.unwrap().unwrap()
}

async fn settle_linux_wakeups(app: &Application) {
    admission_signals_settled(app).await;
    crate::extensions::settle_background().await;
}

async fn queued_at_col(task: &Value) -> Option<String> {
    db::sql("SELECT queued_at FROM task_starts WHERE task_id = ?1")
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

    // Opt in beast (slots=1) and shark (slots=1), fill beast with 1 task copy -> task places onto shark!
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    patch_task_settings(&s, "shark", json!(true), json!(1)).await;
    add_active_task_copy(project, default_id, "beast", "held-1").await;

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
    let beast_holder = add_active_task_copy(proj_a, def_a, "beast", "held-beast").await;
    let shark_holder = add_active_task_copy(proj_b, def_b, "shark", "held-shark").await;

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
    settle_linux_wakeups(&app).await;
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
    settle_linux_wakeups(&app).await;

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
    settle_linux_wakeups(&app).await;

    let copy_a = task_copy(proj_a, &task_a)
        .await
        .expect("Task A admitted on Beast once freed");
    assert_eq!(copy_a.node, "beast");
}

/// Concurrent last-slot races: two concurrent `task:start` calls racing for the last slot admit
/// exactly one and queue the other FIFO; a feature `instance:create` racing `task:start` for the
/// last slot never takes it, because a feature Instance never counts against `task_slots`.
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
        idb::awake_linux_task_slots("beast").await.unwrap(),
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
    settle_linux_wakeups(&app).await;

    // 2. Feature `instance:create` + `task:start` racing for the single slot on `beast` (`task_slots = 1`).
    // A feature create is never blocked by `task_slots` and never takes the slot, so the task always admits.
    let third = todo_task(&s, project).await;
    let path3 = format!("{T}/{third}/start");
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
    let copy = wait_task_copy(project, &third).await;
    let created = wait_create_for(&s, copy.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");
    assert_eq!(copy.source_instance_id, Some(default_id));
    assert_eq!(copy.node, "beast");
    assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);
    assert_eq!(show(&s, &third).await["start_waiting"], Value::Null);
}

/// `task_slots` counts awake task Instances only: a node at its limit of task Instances queues the next start with no
/// feature Instance on it; creating, waking or sleeping feature Instances never unblocks the waiter; sleeping the task
/// Instance frees its slot and admits the waiter onto the node though feature Instances there outnumber its slots.
#[laravel::test(app = linux_app)]
async fn linux_task_slots_count_task_instances_never_feature_instances(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;

    // 1. One task Instance and no feature Instance fill `beast` (1/1): the next start queues.
    let held = add_active_task_copy(project, default_id, "beast", "held-only-task").await;
    let waiter = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &waiter).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);

    // 2. Feature Instances created, put to sleep and woken never unblock the waiter or change the count.
    let mut features = Vec::new();
    for name in ["feat-a", "feat-b"] {
        features.push(add_active_feature(project, default_id, "beast", name).await);
    }
    let (st, body) = call(
        &s,
        Method::POST,
        "/api/v1/instances",
        Some(json!({"project": "shop", "node": "beast", "name": "feat-c"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    idb::set_power(features[0], idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    idb::set_power(features[0], idb::power::AWAKE, Utc::now())
        .await
        .unwrap();
    settle_linux_wakeups(&app).await;
    assert!(task_copy(project, &waiter).await.is_none());
    assert_eq!(
        show(&s, &waiter).await["start_waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);

    // 3. Sleeping the task Instance frees its slot: the waiter admits onto `beast`, where three awake feature
    // Instances outnumber its one slot.
    idb::set_power(held, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    settle_linux_wakeups(&app).await;
    let copy = wait_task_copy(project, &waiter).await;
    assert_eq!(copy.node, "beast");
    let created = wait_create_for(&s, copy.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");
    assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);
}

/// Parking a waiting task (`task/park-and-wake`) puts its task instance to sleep through the Host's freeze-only sleep:
/// the sleep frees its slot, and a start queued for that slot is admitted at once.
#[laravel::test(app = linux_app)]
async fn linux_task_parked_task_instance_frees_its_slot_for_a_queued_start(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let parked = add_active_task_copy(project, default_id, "beast", "parked-task").await;
    let waiter = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &waiter).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );

    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let sleep = host.instance_sleep_frozen(parked).await.unwrap().unwrap();
    let ended = host
        .wait_operation(sleep.id, std::time::Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(ended.status, orbit_extension::OperationStatus::Succeeded);
    assert_eq!(idb::get(parked).await.unwrap().unwrap().power, "asleep");
    settle_linux_wakeups(&app).await;
    let copy = wait_task_copy(project, &waiter).await;
    assert_eq!(copy.node, "beast");
    let created = wait_create_for(&s, copy.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");
    assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);
}

/// Whether the node agent of [`linux_updating_agent_app`] already runs the release with the freeze-only sleep.
static AGENT_UPDATED: AtomicBool = AtomicBool::new(false);

/// A Linux node whose agent refuses `instance.sleep_frozen` as an unknown action until [`AGENT_UPDATED`], as an agent
/// still on the release before it does.
fn linux_updating_agent_app() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        let agent = Agent::new(|kind, params| match kind {
            action::INSTANCE_SLEEP_FROZEN if !AGENT_UPDATED.load(Ordering::SeqCst) => {
                Err(ActionError::from(format!("unknown action kind: {kind}"))
                    .with_code("action.unknown"))
            }
            action::INSTANCE_SLEEP_FROZEN => Ok(json!({"sleep": "frozen", "plan": "ready"})),
            action::INSTANCE_CREATE => {
                let id = params["instance_id"].as_i64().unwrap();
                Ok(json!({
                    "container": format!("instance-{id}"), "address": "10.253.0.41", "branch": params["branch"],
                    "commit": C1, "conn": {"environment_id": format!("env-{id}")}, "started": [], "phases": {},
                }))
            }
            action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => Ok(json!({"installed": []})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// Binds a published task that only waits on its pull request to task instance `instance`.
pub(super) async fn waiting_task(project: i64, instance: i64) -> i64 {
    let head = "0123456789abcdef0123456789abcdef01234567";
    let now = db::ts(Utc::now());
    let mut objectives = super::command();
    objectives[0]["checked"] = json!(true);
    let task: i64 = db::sql(
        "INSERT INTO tasks (project_id, number, title, brief, status, created_at, updated_at, objectives)
         VALUES (?1, ?4, 'waiting', 'waiting', 'waiting_for_review', ?2, ?2, ?3) RETURNING id",
    )
    .unwrap()
    .bind(project)
    .bind(&now)
    .bind(objectives.to_string())
    .bind(crate::api::tests::next_task_number(project).await)
    .scalar()
    .await
    .unwrap()
    .unwrap();
    let name = idb::get(instance).await.unwrap().unwrap().name;
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task)
        .bind(name)
        .bind(instance)
        .statement()
        .await
        .unwrap();
    let state = json!({"step": {"Approved": head}});
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(task)
        .bind(state.to_string())
        .statement()
        .await
        .unwrap();
    let pull = json!({"number": 7, "url": "https://github.com/acme/shop/pull/7", "commit": head});
    db::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)",
    )
    .unwrap()
    .bind(task)
    .bind(pull.to_string())
    .bind(&now)
    .statement()
    .await
    .unwrap();
    task
}

/// The deploy order of a release: the Hub restarts first and its startup pass meets the node's old agent, which
/// refuses the freeze-only sleep; the waiting task stays awake on its slot. When the node's agent comes back on the new
/// release, the waiting task parks, and the start queued for its slot is admitted.
#[laravel::test(app = linux_updating_agent_app)]
async fn linux_task_waiting_task_parks_when_its_nodes_agent_comes_back_and_a_queued_start_is_admitted(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let copy = add_active_task_copy(project, default_id, "beast", "waiting-task").await;
    waiting_task(project, copy).await;
    let waiter = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &waiter).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    let agent = s.bus.agent().unwrap();
    let sleeps = || {
        agent
            .runs()
            .iter()
            .filter(|run| run.kind == action::INSTANCE_SLEEP_FROZEN)
            .count()
    };
    let settle_sleeps = async |count: usize| {
        for _ in 0..400 {
            if sleeps() == count
                && db::latest_instance_operation(copy, crate::operations::power::SLEEP)
                    .await
                    .unwrap()
                    .is_some_and(|op| op.status != db::Status::Running)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("expected {count} freeze-only sleeps, saw {}", sleeps());
    };

    // The Hub's startup pass: the old agent refuses, and the task stays awake on its slot.
    crate::extensions::reconcile_runtime("tasks").await;
    settle_sleeps(1).await;
    assert_eq!(idb::get(copy).await.unwrap().unwrap().power, "awake");
    settle_linux_wakeups(&app).await;
    assert!(task_copy(project, &waiter).await.is_none());

    let put = async |agent: &orbit_proto::state::AgentState| {
        let now = Utc::now();
        let observed: orbit_proto::state::NodeState = serde_json::from_value(json!({
            "node": "beast",
            "observed_at": now,
            "roles": {},
            "tools": {},
            "settings": "s",
            "agent": agent,
        }))
        .unwrap();
        assert!(
            orbit_hub_core::presence::test_node_state_put(&s, observed, now, false).await,
            "the node state is taken"
        );
    };
    // The old agent process keeps reporting: no event, nothing is tried again.
    let old = s.presence.online_agent("beast").unwrap();
    put(&old).await;
    settle_linux_wakeups(&app).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(sleeps(), 1);

    // The rollout reaches the node: a new agent process takes over within the grace window, so the node never goes
    // offline, and it reports the same `version` as every agent does. Its own start time is new.
    AGENT_UPDATED.store(true, Ordering::SeqCst);
    let mut updated = old.clone();
    updated.started_at = old.started_at + chrono::Duration::seconds(5);
    assert_eq!(updated.version, old.version);
    put(&updated).await;
    settle_linux_wakeups(&app).await;
    settle_sleeps(2).await;
    assert_eq!(idb::get(copy).await.unwrap().unwrap().power, "asleep");
    settle_linux_wakeups(&app).await;
    let admitted = wait_task_copy(project, &waiter).await;
    assert_eq!(admitted.node, "beast");
    let created = wait_create_for(&s, admitted.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");

    // The new process's next reports are no event either.
    put(&updated).await;
    settle_linux_wakeups(&app).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(sleeps(), 2);
}

/// A node whose agent is offline at the Hub's start: the startup pass's sleep fails on the offline node, and the
/// waiting task parks once the node comes online.
#[laravel::test(app = linux_app)]
async fn linux_task_waiting_task_parks_when_its_offline_node_comes_online(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), false).await;
    let default_id = add_default(project, "beast").await;
    let copy = add_active_task_copy(project, default_id, "beast", "waiting-task").await;
    waiting_task(project, copy).await;

    crate::extensions::reconcile_runtime("tasks").await;
    let failed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let Some(op) = db::latest_instance_operation(copy, crate::operations::power::SLEEP)
                .await
                .unwrap()
                && op.status != db::Status::Running
            {
                break op;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("startup should attempt to park the published task on the offline node");
    assert_eq!(failed.status, db::Status::Failed);
    assert_eq!(idb::get(copy).await.unwrap().unwrap().power, "awake");

    assert!(
        crate::presence::test_come_online(&s, "beast", Utc::now())
            .await
            .unwrap()
    );
    settle_linux_wakeups(&app).await;
    for _ in 0..400 {
        if idb::get(copy).await.unwrap().unwrap().power == "asleep" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(idb::get(copy).await.unwrap().unwrap().power, "asleep");
}

/// Verifies every event-driven Linux FIFO wakeup (zero timers):
/// 1. Destroy commit (post-`idb::delete`),
/// 2. Sleep commit (`awake -> asleep`),
/// 3. Replica verified publish,
/// 4. Node `task_instances`/`task_slots` enable/raise,
/// 5. Failed create release (`status -> failed`),
/// 6. Node came online (`presence::test_come_online`),
/// 7. Hub startup recovery (`reconcile_runtime`).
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

    // Opt in beast with 1 slot and fill it with a task copy.
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let held1 = add_active_task_copy(project, default_id, "beast", "held-1").await;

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
        &format!("/api/v1/instances/{held1}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    settle_linux_wakeups(&app).await;
    let c_destroy = task_copy(project, &t_destroy)
        .await
        .expect("destroy commit woke t_destroy");
    assert_eq!(c_destroy.node, "beast");
    let created = wait_create_for(&s, c_destroy.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");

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
    // The create's record says `succeeded` before its end releases the copy's lock (after commit), and a power
    // notice for a held copy answers `ok: false` for the node to send it again.
    assert!(
        crate::operations::instances::wait_until_free(
            &s,
            c_destroy.id,
            &crate::operations::instances::busy_kinds(),
            std::time::Duration::from_secs(10),
        )
        .await,
        "an Operation still holds the copy"
    );
    let resp = orbit_hub_core::power_notices::answer(&s, "beast", &notice).await;
    assert!(resp.ok, "{resp:?}");
    settle_linux_wakeups(&app).await;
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
    settle_linux_wakeups(&app).await;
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
    settle_linux_wakeups(&app).await;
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
    settle_linux_wakeups(&app).await;
    let c_online = task_copy(project, &t_online)
        .await
        .expect("node online transition woke t_online");
    assert_eq!(c_online.node, "sabre");
    // A create still running would mark the copy awake again after the SQL below.
    let created = wait_create_for(&s, c_online.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");

    // Wakeup 6: Hub restart recovery (`reconcile_runtime`).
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
    settle_linux_wakeups(&app).await;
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
    settle_linux_wakeups(&app).await;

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

/// Failed destroy release wakeup: `active -> destroying` keeps occupying the slot until deletion
/// commits or destroy fails; `destroying -> failed` releases the slot post-commit and wakes the
/// queued Linux task.
#[laravel::test(app = linux_failing_destroy_app)]
async fn linux_task_failed_destroy_keeps_slot_while_destroying_and_wakes_on_failure(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let held = add_active_task_copy(project, default_id, "beast", "held-destroy-fail").await;

    let t_wait = todo_task(&s, project).await;
    let wait_op = begin_start(&app, &s, &t_wait).await;
    assert_eq!(
        wait_op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );

    // Hold destroy while the copy is `destroying`: the slot MUST remain counted and `t_wait` MUST stay queued.
    let agent = Arc::clone(s.bus.agent().unwrap());
    agent.hold_kind(action::INSTANCE_DESTROY);
    let (st, body) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/instances/{held}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    agent.wait_for_held_receipt().await;

    assert_eq!(
        idb::get(held).await.unwrap().unwrap().status,
        idb::status::DESTROYING
    );
    assert_eq!(
        idb::awake_linux_task_slots("beast").await.unwrap(),
        1,
        "destroying copy stays counted until deletion commits or fails"
    );
    settle_linux_wakeups(&app).await;
    assert_eq!(
        task_copy(project, &t_wait).await,
        None,
        "no premature admission while destroy is in flight"
    );

    // Release the failing destroy -> `destroying -> failed` frees the slot and wakes `t_wait`!
    s.bus.release_held();
    let destroy_done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(destroy_done["status"], "failed", "{destroy_done}");
    assert_eq!(
        idb::get(held).await.unwrap().unwrap().status,
        idb::status::FAILED
    );

    settle_linux_wakeups(&app).await;
    let woken = task_copy(project, &t_wait)
        .await
        .expect("failed destroy woke t_wait");
    assert_eq!(woken.node, "beast");
    let created = wait_create_for(&s, woken.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");
    assert_eq!(
        idb::get(woken.id).await.unwrap().unwrap().status,
        idb::status::ACTIVE
    );
}

/// Retrying a `failed` pinned restricted Linux copy enforces `task_slots` on its pinned node
/// without migrating it elsewhere, queues `instance.task_capacity_reached` while full, and retries
/// the same pinned Instance once capacity frees.
#[laravel::test(app = linux_failing_first_app)]
async fn linux_task_retrying_failed_pinned_copy_enforces_task_slots_and_keeps_pin(
    app: Application,
) {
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
    enable_replica(&s, default_id, "shark").await;

    // Place `t_pinned` onto `beast` (shark not opted in yet); first `instance.create` fails.
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let t_pinned = todo_task(&s, project).await;
    let first_op = begin_start(&app, &s, &t_pinned).await;
    assert_eq!(first_op.status, db::Status::Failed, "{first_op:?}");
    let pinned_copy = task_copy(project, &t_pinned)
        .await
        .expect("failed pinned copy recorded on beast");
    assert_eq!(pinned_copy.node, "beast");
    assert_eq!(pinned_copy.status, idb::status::FAILED);

    // Opt in `shark` with free capacity AND fill `beast`'s 1/1 slot with another copy.
    patch_task_settings(&s, "shark", json!(true), json!(2)).await;
    let holder = add_active_task_copy(project, default_id, "beast", "held-occupy-beast").await;
    assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);

    // Retrying `t_pinned` MUST respect `beast`'s 1/1 ceiling (`429 instance.task_capacity_reached`),
    // stay pinned to `beast`, and NOT migrate onto `shark` or transition `pinned_copy` to `creating`.
    let retry_wait = begin_start(&app, &s, &t_pinned).await;
    assert_eq!(retry_wait.status, db::Status::Succeeded, "{retry_wait:?}");
    assert_eq!(
        retry_wait.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    let still_pinned = idb::get(pinned_copy.id).await.unwrap().unwrap();
    assert_eq!(still_pinned.node, "beast");
    assert_eq!(still_pinned.status, idb::status::FAILED);
    assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);
    assert_eq!(idb::awake_linux_task_slots("shark").await.unwrap(), 0);

    // Free `beast`'s slot -> `t_pinned` wakes, retries the exact pinned Instance on `beast`, and succeeds.
    idb::set_power(holder, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    settle_linux_wakeups(&app).await;

    let created = wait_create_for(&s, pinned_copy.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");
    let active = idb::get(pinned_copy.id).await.unwrap().unwrap();
    assert_eq!(active.node, "beast");
    assert_eq!(active.status, idb::status::ACTIVE);
    assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);
    assert_eq!(idb::awake_linux_task_slots("shark").await.unwrap(), 0);
}

/// A retry of a failed pinned copy waits for its node's approved provider CLIs, not only for a slot: a create there
/// would fail for good. Once the node reports them active, the same copy is created again, once.
#[laravel::test(app = linux_failing_first_app)]
async fn linux_task_pinned_retry_waits_until_its_nodes_provider_clis_recover(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let task = todo_task(&s, project).await;
    begin_start(&app, &s, &task).await;
    let failed = task_copy(project, &task).await.unwrap();
    assert_eq!(failed.status, idb::status::FAILED);

    let holder = add_active_task_copy(project, default_id, "beast", "held-beast").await;
    begin_start(&app, &s, &task).await;
    let approved = db::provider_approval::of("beast").await.unwrap().unwrap();
    let report = async |failed: Option<&str>| {
        let now = Utc::now();
        // The node was asked to activate the approved set; without a failure it runs it.
        let active = failed.is_none().then(|| approved.versions());
        let clis = json!({
            "approved": approved.digest(), "failed": failed, "active": active.unwrap_or_default(),
        });
        let observed: orbit_proto::state::NodeState = serde_json::from_value(json!({
            "node": "beast", "observed_at": now, "roles": {}, "tools": {}, "settings": "s",
            "provider_clis": clis,
        }))
        .unwrap();
        assert!(orbit_hub_core::presence::test_node_state_put(&s, observed, now, false).await);
        settle_linux_wakeups(&app).await;
    };
    let counts = async || {
        let runs = s.bus.agent().unwrap().runs();
        let creates = runs
            .iter()
            .filter(|run| run.kind == action::INSTANCE_CREATE);
        let provisions = db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.provision'")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap();
        (creates.count(), provisions)
    };
    report(Some("provider_cli.install_failed")).await;
    let before = counts().await;

    // The slot gets free under the failed report, and another signal comes.
    idb::set_power(holder, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    settle_linux_wakeups(&app).await;
    orbit_hub_core::extensions::linux_task_capacity_changed()
        .await
        .unwrap();
    settle_linux_wakeups(&app).await;
    assert_eq!(
        counts().await,
        before,
        "no attempt while the CLIs are missing"
    );
    let shown = show(&s, &task).await;
    assert_eq!(shown["start_waiting"]["position"], 1, "{shown}");
    assert_eq!(shown["needs_attention"], false, "{shown}");

    report(None).await;
    let mut copy = task_copy(project, &task).await.unwrap();
    for _ in 0..500 {
        if copy.status == idb::status::ACTIVE {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        copy = task_copy(project, &task).await.unwrap();
    }
    assert_eq!(copy.status, idb::status::ACTIVE);
    assert_eq!((copy.id, copy.node.as_str()), (failed.id, "beast"));
    settle_linux_wakeups(&app).await;
    assert_eq!(counts().await.0, before.0 + 1, "created again once");
}

/// Strict FIFO without queue jumping or cross-project HOL blocking: while an older Project A task
/// waits in the Linux FIFO queue, a fresh Project B start still admits onto an idle eligible node
/// in the same drain pass, whereas a fresh Project A start cannot jump ahead of the older Project A
/// waiter when a slot frees.
#[laravel::test(app = linux_app)]
async fn linux_task_strict_fifo_prevents_queue_jumping_without_hol_blocking(app: Application) {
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

    let def_a = add_default(proj_a, "beast").await;
    let def_b = add_default(proj_b, "beast").await;
    enable_replica(&s, def_b, "shark").await;

    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    patch_task_settings(&s, "shark", json!(true), json!(1)).await;
    let beast_holder = add_active_task_copy(proj_a, def_a, "beast", "held-beast").await;

    // 1. Queue older waiter `t_a1` for Project A on full Beast.
    let t_a1 = todo_task(&s, proj_a).await;
    let op_a1 = begin_start(&app, &s, &t_a1).await;
    assert_eq!(
        op_a1.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );

    // 2. Fresh start `t_b1` for Project B arrives while `t_a1` is queued:
    //    it enqueues behind `t_a1`, wakes the drain worker, and admits onto idle Shark with zero HOL blocking!
    let t_b1 = todo_task(&s, proj_b).await;
    let _ = begin_start(&app, &s, &t_b1).await;
    settle_linux_wakeups(&app).await;
    let copy_b1 = task_copy(proj_b, &t_b1)
        .await
        .expect("fresh Project B task admitted on idle Shark without HOL blocking");
    assert_eq!(copy_b1.node, "shark");
    assert_eq!(task_copy(proj_a, &t_a1).await, None);
    assert_eq!(show(&s, &t_a1).await["start_waiting"]["position"], 1);

    // 3. Free Beast directly via SQL (simulating a slot freeing just before a fresh `task:start`
    //    for Project A arrives, before the drain worker runs).
    db::sql("UPDATE instances SET power = 'asleep' WHERE id = ?1")
        .unwrap()
        .bind(beast_holder)
        .statement()
        .await
        .unwrap();

    // Fresh `t_a2` for Project A MUST NOT jump ahead of `t_a1`: it enqueues behind `t_a1` and wakes
    // the drain worker, which admits `t_a1` first and keeps `t_a2` queued at position 1!
    let t_a2 = todo_task(&s, proj_a).await;
    let op_a2 = begin_start(&app, &s, &t_a2).await;
    assert_eq!(
        op_a2.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    settle_linux_wakeups(&app).await;

    let copy_a1 = task_copy(proj_a, &t_a1)
        .await
        .expect("older waiter t_a1 won the freed Beast slot in strict FIFO order");
    assert_eq!(copy_a1.node, "beast");
    let created_a1 = wait_create_for(&s, copy_a1.id).await;
    assert_eq!(created_a1["status"], "succeeded", "{created_a1}");

    assert_eq!(
        task_copy(proj_a, &t_a2).await,
        None,
        "fresh t_a2 did not jump ahead of older waiter t_a1"
    );
    let shown_a2 = show(&s, &t_a2).await;
    assert_eq!(
        shown_a2["start_waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    assert_eq!(shown_a2["start_waiting"]["position"], 1);
}

/// A task resumed from `instance.default_seed_in_flight` (`Trigger::Resumed`) that hits
/// `instance.task_capacity_reached` settles cleanly with zero spin while full, and wakes cleanly
/// without losing wakeups when a slot frees concurrently with the resume.
#[laravel::test(app = linux_app)]
async fn linux_task_resumed_from_seed_wait_into_capacity_wait_wakes_cleanly(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let holder = add_active_task_copy(project, default_id, "beast", "held-seed-hold").await;

    // 1. Default is deploying while Beast is full -> `t_seed` parks on `default_seed_in_flight`.
    let mut deploy1 = crate::operations::record(
        "beast",
        crate::operations::instances::DEPLOY,
        json!({"instance_id": default_id}),
    )
    .await
    .unwrap();
    let t_seed = todo_task(&s, project).await;
    let op1 = begin_start(&app, &s, &t_seed).await;
    assert_eq!(
        op1.result.as_ref().unwrap()["waiting"]["code"],
        "instance.default_seed_in_flight"
    );

    // Finish default deploy and reopen copy admission while Beast is still 1/1 full:
    // `t_seed` resumes (`Trigger::Resumed`), hits `429 instance.task_capacity_reached`, queues FIFO,
    // and settles with zero spin.
    deploy1.status = db::Status::Succeeded;
    deploy1.finished_at = Some(Utc::now());
    db::finish_operation(&deploy1).await.unwrap();
    orbit_hub_core::extensions::copy_admission_may_reopen(default_id)
        .await
        .unwrap();
    settle_linux_wakeups(&app).await;

    let shown = show(&s, &t_seed).await;
    assert_eq!(
        shown["start_waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    assert_eq!(shown["start_waiting"]["position"], 1);
    assert_eq!(task_copy(project, &t_seed).await, None);

    // Free Beast -> `t_seed` wakes and admits onto Beast.
    idb::set_power(holder, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    settle_linux_wakeups(&app).await;
    let copy_seed = task_copy(project, &t_seed)
        .await
        .expect("resumed task woke once capacity freed");
    assert_eq!(copy_seed.node, "beast");
    let created_seed = wait_create_for(&s, copy_seed.id).await;
    assert_eq!(created_seed["status"], "succeeded", "{created_seed}");

    // 2. Concurrent race: `t_race` waits on `default_seed_in_flight` while `copy_seed` holds Beast 1/1;
    //    default deploy finishes and `copy_admission_may_reopen` races concurrently with `copy_seed`
    //    sleeping (releasing the slot) -> `t_race` MUST NOT lose the wakeup.
    let mut deploy2 = crate::operations::record(
        "beast",
        crate::operations::instances::DEPLOY,
        json!({"instance_id": default_id}),
    )
    .await
    .unwrap();
    let t_race = todo_task(&s, project).await;
    let op2 = begin_start(&app, &s, &t_race).await;
    assert_eq!(
        op2.result.as_ref().unwrap()["waiting"]["code"],
        "instance.default_seed_in_flight"
    );
    deploy2.status = db::Status::Succeeded;
    deploy2.finished_at = Some(Utc::now());
    db::finish_operation(&deploy2).await.unwrap();

    let (reopen_res, sleep_res) = tokio::join!(
        orbit_hub_core::extensions::copy_admission_may_reopen(default_id),
        idb::set_power(copy_seed.id, idb::power::ASLEEP, Utc::now()),
    );
    reopen_res.unwrap();
    sleep_res.unwrap();
    settle_linux_wakeups(&app).await;

    let copy_race = wait_task_copy(project, &t_race).await;
    assert_eq!(copy_race.node, "beast");
    let created_race = wait_create_for(&s, copy_race.id).await;
    assert_eq!(created_race["status"], "succeeded", "{created_race}");
}

/// Opting out a full replica (returning an unconfigured default node to fallback mode) and moving
/// a copy off a full node via `idb::move_to` both wake waiting Linux tasks post-commit.
#[laravel::test(app = linux_app)]
async fn linux_task_wakes_on_replica_opt_out_fallback_and_instance_transfer(app: Application) {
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
    enable_replica(&s, default_id, "shark").await;

    // 1. `beast` is unconfigured (`task_instances = None`), `shark` is opted in with 1/1 full:
    //    explicit opt-in mode applies because `shark` is opted in, so `t_fallback` waits.
    patch_task_settings(&s, "shark", json!(true), json!(1)).await;
    let shark_holder = add_active_task_copy(project, default_id, "shark", "held-shark-full").await;
    let t_fallback = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &t_fallback).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );

    // Disabling `task_instances` on `shark` returns the Project to unconfigured fallback on `beast`
    // and wakes `t_fallback` post-commit!
    patch_task_settings(&s, "shark", json!(false), json!(null)).await;
    settle_linux_wakeups(&app).await;
    let copy_fallback = task_copy(project, &t_fallback)
        .await
        .expect("disabling replica woke t_fallback onto unconfigured default beast");
    assert_eq!(copy_fallback.node, "beast");
    let created_fb = wait_create_for(&s, copy_fallback.id).await;
    assert_eq!(created_fb["status"], "succeeded", "{created_fb}");

    // 2. Transferring a copy off a full node (`idb::move_to`) frees its slot and wakes a waiter!
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let t_transfer = todo_task(&s, project).await;
    let op_t = begin_start(&app, &s, &t_transfer).await;
    assert_eq!(
        op_t.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );
    idb::move_to(
        copy_fallback.id,
        "shark",
        &format!("instance-{}", copy_fallback.id),
        "10.253.0.99",
        Utc::now(),
    )
    .await
    .unwrap();
    settle_linux_wakeups(&app).await;
    let copy_transfer = task_copy(project, &t_transfer)
        .await
        .expect("instance transfer off beast woke t_transfer");
    assert_eq!(copy_transfer.node, "beast");
    assert_eq!(idb::get(shark_holder).await.unwrap().unwrap().node, "shark");
}

/// The Operation of the next refresh of `default_id`'s replica on `node` after Operation `before`, once it finished.
async fn refreshed_replica(s: &TestState, default_id: i64, node: &str, before: &Value) -> Value {
    for _ in 0..500 {
        let (st, body) = call(
            s,
            Method::GET,
            &format!("/api/v1/instances/{default_id}/replicas"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let row = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["destination"] == node)
            .cloned()
            .unwrap();
        if row["operation_id"] != *before {
            let op = finished(s, row["operation_id"].as_str().unwrap()).await;
            return op;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("no new refresh of the replica on {node}");
}

/// A start that waits because the only free node's replica missed a deployment is admitted once the refresh that
/// runs again when that node comes back verifies the replica.
#[laravel::test(app = linux_app)]
async fn linux_task_admitted_after_a_stale_replica_refreshes_by_itself(app: Application) {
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
    for node in ["beast", "shark"] {
        clusters::add_member(cluster, node, Utc::now())
            .await
            .unwrap();
    }
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    add_active_task_copy(project, default_id, "beast", "held-1").await;
    patch_task_settings(&s, "shark", json!(true), json!(1)).await;
    let first = enable_replica(&s, default_id, "shark").await;

    // The default deploys while shark is away: its refresh fails and the replica is stale.
    s.presence.forget("shark");
    let next = "2".repeat(40);
    idb::set_seed(default_id, &format!("seed-{next}"), &next, Utc::now())
        .await
        .unwrap();
    crate::api::instances::replicas::refresh((*s).clone(), default_id);
    let failed = refreshed_replica(&s, default_id, "shark", &first["id"]).await;
    assert_eq!(failed["error_code"], "node.offline", "{failed}");
    let task = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &task).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );

    assert!(
        crate::presence::test_come_online(&s, "shark", Utc::now())
            .await
            .unwrap()
    );
    let verified = refreshed_replica(&s, default_id, "shark", &failed["id"]).await;
    assert_eq!(verified["status"], "succeeded", "{verified}");
    settle_linux_wakeups(&app).await;
    assert_eq!(wait_task_copy(project, &task).await.node, "shark");
}

/// Non-task node convergence (`ingress`, `app-prod`, `macos`, or non-opted-in `app-dev`) and
/// capacity wakeups while every eligible Linux task node is full must create 0 spurious
/// `tasks.provision` Operations.
#[laravel::test(app = linux_app)]
async fn linux_queue_ignores_non_task_node_convergence_and_full_capacity_wakes(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let now = Utc::now();
    // Non-task nodes: ingress, app-prod, macos runner, and a non-opted-in app-dev node.
    for (name, ip, role, platform) in [
        ("ingress", "10.44.0.10", "ingress", "linux"),
        ("app-prod", "10.44.0.11", "app-prod", "linux"),
        ("nick", "10.44.0.12", "app-dev", "macos"),
        ("unopted", "10.44.0.13", "app-dev", "linux"),
    ] {
        db::insert_node(name, ip, &[role.into()], now)
            .await
            .unwrap();
        db::set_role(name, role, "active", now).await.unwrap();
        if platform != "linux" {
            db::node_settings::set_platform(name, platform)
                .await
                .unwrap();
        }
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
    }

    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let held = add_active_task_copy(project, default_id, "beast", "held-1").await;

    // Queue a Linux start while beast is 1/1 full.
    let queued_task = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &queued_task).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );

    let count_provisions = || async {
        laravel::db::default_connection()
            .unwrap()
            .query("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.provision'")
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap_or(0)
    };
    let before = count_provisions().await;

    // Converging non-task nodes and firing capacity wakeups while full must create 0 new ops.
    for node in ["ingress", "app-prod", "nick", "unopted"] {
        orbit_hub_core::extensions::node_converged(node).await;
    }
    orbit_hub_core::extensions::linux_task_capacity_changed()
        .await
        .unwrap();
    orbit_hub_core::extensions::node_converged("beast").await;
    settle_linux_wakeups(&app).await;

    assert_eq!(
        count_provisions().await,
        before,
        "spurious tasks.provision ops were created while full or on non-task node convergence"
    );

    // A free slot outside this Project cannot serve its queue entry.
    let queued_at = queued_at_col(&queued_task).await.unwrap();
    patch_task_settings(&s, "unopted", json!(true), json!(1)).await;
    settle_linux_wakeups(&app).await;
    assert_eq!(count_provisions().await, before, "unrelated free slot");
    assert_eq!(queued_at_col(&queued_task).await, Some(queued_at));

    // Free beast's single slot -> queued_task now provisions cleanly onto beast.
    let (st, body) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/instances/{held}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    settle_linux_wakeups(&app).await;
    assert_eq!(wait_task_copy(project, &queued_task).await.node, "beast");
}

fn linux_failing_transfer_app() -> Application {
    crate::app::testing_with(|state| {
        state.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
        let fail_first_create = AtomicBool::new(true);
        let agent = Agent::new(move |kind, params| {
            let identity = json!({"container": "c".repeat(64), "inner": null});
            match kind {
                action::INSTANCE_REPLICA => match params["action"]["step"].as_str().unwrap() {
                    "probe" => Ok(json!("192.168.42.11")),
                    "inspect" => Ok(identity),
                    "offer" => Ok(json!({"sealed": "fixture", "operation": "fixture"})),
                    "verify" => Ok(json!({
                        "generation": params["plan"]["generation"],
                        "identity": identity,
                    })),
                    "cleanup" => Ok(json!({"generation": params["plan"]["generation"]})),
                    _ => Ok(json!({})),
                },
                action::INSTANCE_CREATE => {
                    if fail_first_create.swap(false, Ordering::SeqCst) {
                        return Err(ActionError::coded(
                            "instance.create_failed",
                            "simulated create failure to pin copy on shark",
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
                action::INSTANCE_TRANSFER_EXPORT => Err(ActionError::coded(
                    "instance.transfer_send_failed",
                    "simulated transfer export failure",
                )),
                action::INSTANCE_TRANSFER_RESTORE
                | action::INSTANCE_WAKE
                | action::INSTANCE_SLEEP
                | action::INSTANCE_SLEEP_FROZEN => Ok(json!({})),
                action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS => Ok(json!({"installed": []})),
                _ => Ok(json!({})),
            }
        });
        agent.hold_kind(action::INSTANCE_TRANSFER_EXPORT);
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// An in-flight incoming task transfer reserves a slot on its destination node symmetrically for
/// both fresh `select_linux_task_placement` and pinned `enforce_pinned_linux_task_capacity`; when
/// that transfer fails and rolls back before cutover, `finish_operation_in_tx` emits a post-commit
/// capacity wakeup that admits the queued waiter onto the destination node.
#[laravel::test(app = linux_failing_transfer_app)]
async fn incoming_task_transfer_blocks_placement_and_pinned_retry_until_failure_wakes_waiters(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    let agent = s.bus.agent().unwrap().clone();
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
    for node in ["beast", "shark"] {
        clusters::add_member(cluster, node, Utc::now())
            .await
            .unwrap();
    }
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    patch_task_settings(&s, "shark", json!(true), json!(1)).await;
    enable_replica(&s, default_id, "shark").await;

    // 1. Place one active task copy on `beast` (`beast` is now 1/1 full, `shark` is 0/1) with
    //    stored `.env` so `instance:transfer` admits it onto `shark`.
    let moving_id = add_active_task_copy(project, default_id, "beast", "held-moving").await;
    idb::set_environment(
        moving_id,
        &serde_json::Map::from_iter([("APP_KEY".into(), json!("k"))]),
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_container(
        moving_id,
        &format!("instance-{moving_id}"),
        "10.253.0.15",
        "held-moving",
        C1,
        Utc::now(),
    )
    .await
    .unwrap();

    // First create fails once to leave a real failed pinned copy for `t_pinned` on `shark`,
    // releasing `shark`'s slot back to 0/1.
    let t_pinned = todo_task(&s, project).await;
    let failed_first = begin_start(&app, &s, &t_pinned).await;
    assert_eq!(failed_first.status, db::Status::Failed, "{failed_first:?}");
    let pinned_copy = task_copy(project, &t_pinned)
        .await
        .expect("failed pinned copy recorded on shark");
    assert_eq!(pinned_copy.node, "shark");
    assert_eq!(pinned_copy.status, idb::status::FAILED);
    assert_eq!(idb::reserved_linux_task_slots("shark").await.unwrap(), 0);

    // 2. Start `instance:transfer` moving `moving_id` from `beast` to `shark`. The export order is
    //    held so the transfer stays running before cutover (`shark` reserved = 0 awake + 1 incoming).
    let (st, transfer_res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{moving_id}/transfer"),
        Some(json!({"node": "shark"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{transfer_res}");
    agent.wait_for_held_receipt().await;
    assert_eq!(idb::awake_linux_task_slots("shark").await.unwrap(), 0);
    assert_eq!(idb::incoming_linux_task_slots("shark").await.unwrap(), 1);
    assert_eq!(idb::reserved_linux_task_slots("shark").await.unwrap(), 1);

    // 3. While the transfer is in flight, BOTH a fresh task start (`select_linux_task_placement`)
    //    AND retrying the failed pinned copy on `shark` (`enforce_pinned_linux_task_capacity`)
    //    must see `shark` at 1/1 and wait with `instance.task_capacity_reached` (zero oversubscription).
    let t_fresh = todo_task(&s, project).await;
    let op_fresh = begin_start(&app, &s, &t_fresh).await;
    assert_eq!(
        op_fresh.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED,
        "fresh placement must count incoming task transfers on shark"
    );
    assert!(task_copy(project, &t_fresh).await.is_none());

    let op_pinned = begin_start(&app, &s, &t_pinned).await;
    assert_eq!(
        op_pinned.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED,
        "pinned retry must count incoming task transfers on shark"
    );
    assert_eq!(
        idb::get(pinned_copy.id).await.unwrap().unwrap().status,
        idb::status::FAILED
    );

    // 4. Release the held export so the transfer fails and rolls back before cutover. Finishing
    //    the failed transfer must release `shark`'s reserved slot and wake the oldest queued task
    //    (`t_fresh`, FIFO) onto `shark` automatically!
    s.bus.release_held();
    let failed_transfer = finished(&s, transfer_res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(failed_transfer["status"], "failed", "{failed_transfer}");
    assert_eq!(idb::incoming_linux_task_slots("shark").await.unwrap(), 0);

    settle_linux_wakeups(&app).await;
    let woke = wait_task_copy(project, &t_fresh).await;
    assert_eq!(
        woke.node, "shark",
        "failing incoming transfer must wake queued task onto shark"
    );
    let created = wait_create_for(&s, woke.id).await;
    assert_eq!(created["status"], "succeeded", "{created}");
    // `shark` is now 1/1 full again with `t_fresh`; `t_pinned` stays queued rather than oversubscribing.
    assert_eq!(idb::reserved_linux_task_slots("shark").await.unwrap(), 1);
    assert_eq!(
        idb::get(pinned_copy.id).await.unwrap().unwrap().status,
        idb::status::FAILED
    );
}

/// Every way into `todo` starts the task without `task:start` (`task:create`, `task:update` from `backlog`, and a
/// Tasks maintenance round's `create_ready`): on a full fleet each waits in the Linux FIFO queue in the order it
/// entered. `task:start` on a waiting task keeps its place and its one reservation. Cancelling the task whose copy
/// holds the slot frees it, and the oldest waiter is admitted at once.
#[laravel::test(app = linux_app)]
async fn entering_todo_queues_each_start_in_fifo_order_and_a_cancel_wakes_the_linux_queue(
    app: Application,
) {
    use orbit_extension::task_groups::{ReadyTaskGroup, TaskGroups};

    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    let held = add_active_task_copy(project, default_id, "beast", "held-1").await;
    let todo = json!({"project_id": project, "title": "Fix", "status": "todo", "brief": super::READY, "objectives":super::command()});

    // task:create in todo.
    let (st, body) = super::create(&s, todo.clone()).await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let created = body["data"]["id"].clone();
    let op = super::auto_start(&app).await;
    assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
    let result = op.result.unwrap();
    assert_eq!(result["task_id"], created, "{result}");
    assert_eq!(result["waiting"]["code"], INSTANCE_TASK_CAPACITY_REACHED);

    // task:update from backlog to todo.
    let mut backlog = todo.clone();
    backlog["status"] = json!("backlog");
    let (st, body) = super::create(&s, backlog).await;
    assert_eq!(st, StatusCode::CREATED, "{body}");
    let moved = body["data"]["id"].clone();
    assert_eq!(reserved(&moved).await, None, "a backlog task never starts");
    let (st, body) = super::update(&s, &moved, json!({"status": "todo"})).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let op = super::auto_start(&app).await;
    assert_eq!(op.result.unwrap()["task_id"], moved);

    // A Tasks maintenance round's ready task, inside the caller's transaction.
    let groups = app.resolve::<dyn TaskGroups>().await;
    let factory = orbit_extension::transaction(
        |_| orbit_extension::Refusal::new(500, "internal", "no transaction"),
        groups.create_ready(
            project,
            ReadyTaskGroup {
                title: "Weekly maintenance".into(),
                brief: format!("{}\n\n**Proof:**\n- The lockfile updates.", super::READY),
                review: "The updates are verified.",
                items: Vec::new(),
            },
        ),
    )
    .await
    .unwrap();
    let op = super::auto_start(&app).await;
    assert_eq!(op.result.unwrap()["task_id"], factory);

    let tasks = [created.clone(), moved.clone(), json!(factory)];
    for (place, task) in (1..).zip(&tasks) {
        let shown = show(&s, task).await;
        assert_eq!(shown["status"], "todo");
        assert_eq!(
            shown["start_waiting"]["code"],
            INSTANCE_TASK_CAPACITY_REACHED
        );
        assert_eq!(shown["start_waiting"]["position"], place, "{task}");
    }

    // task:start on a waiting task: admitted again, same place, no reservation or copy.
    let name = super::queued_name(&moved).await;
    let queued_at = queued_at_col(&moved).await;
    let (st, body) = call(&s, Method::POST, &format!("{T}/{moved}/start"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.provision").await;
    assert_eq!(done.status, orbit_extension::OperationStatus::Succeeded);
    settle_linux_wakeups(&app).await;
    assert_eq!(super::queued_name(&moved).await, name);
    assert_eq!(queued_at_col(&moved).await, queued_at);
    assert_eq!(show(&s, &moved).await["start_waiting"]["position"], 2);
    assert!(task_copy(project, &moved).await.is_none());

    // Cancelling the task that holds the slot destroys its copy: the Linux queue wakes, and the oldest waiter takes the
    // slot while the others keep their places.
    let holder = waiting_task(project, held).await;
    // This fixture has no GitHub: a published pull request would hold the cancel (`tasks_merge::cancel` covers it).
    db::sql("DELETE FROM task_publications WHERE task_id = ?1")
        .unwrap()
        .bind(holder)
        .statement()
        .await
        .unwrap();
    let (st, body) = call(&s, Method::POST, &format!("{T}/{holder}/cancel"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.cancel").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    settle_linux_wakeups(&app).await;
    let next = wait_task_copy(project, &created).await;
    assert_eq!(next.node, "beast");
    for (place, task) in (1..).zip([&moved, &json!(factory)]) {
        assert!(task_copy(project, task).await.is_none(), "{task}");
        assert_eq!(show(&s, task).await["start_waiting"]["position"], place);
    }
}

/// The Hub's start queues every `todo` task whose start is not queued yet (one that entered `todo` just before a
/// restart) and starts it, oldest ready first, and skips a flagged one: on a full fleet both wait in the Linux queue in
/// that order. A second start queues nothing twice.
#[laravel::test(app = linux_app)]
async fn the_hub_start_queues_unqueued_todo_tasks_once(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default_id = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    add_active_task_copy(project, default_id, "beast", "held-1").await;
    let (first, second, flagged) = (
        todo_task(&s, project).await,
        todo_task(&s, project).await,
        todo_task(&s, project).await,
    );
    db::sql(
        "UPDATE tasks SET attention_reason = 'start_failed', attention_since = ?2 WHERE id = ?1",
    )
    .unwrap()
    .bind(flagged.as_i64().unwrap())
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();

    crate::extensions::reconcile_runtime("tasks").await;
    settle_linux_wakeups(&app).await;
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let ops: Vec<String> = db::sql("SELECT id FROM operations WHERE kind = 'tasks.provision'")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|r| r.try_get(0).unwrap())
        .collect();
    assert_eq!(ops.len(), 2, "one start for each unflagged task");
    for id in ops {
        host.wait_operation(id.parse().unwrap(), std::time::Duration::from_secs(10))
            .await
            .unwrap();
    }
    settle_linux_wakeups(&app).await;
    // Oldest ready first: the first task to enter todo holds the first place.
    for (place, task) in (1..).zip([&first, &second]) {
        let shown = show(&s, task).await;
        assert_eq!(
            shown["start_waiting"]["code"], INSTANCE_TASK_CAPACITY_REACHED,
            "{shown}"
        );
        assert_eq!(shown["start_waiting"]["position"], place, "{task}");
    }
    assert_eq!(
        reserved(&flagged).await,
        None,
        "a flagged task waits for task:start"
    );
    let names = (reserved(&first).await, reserved(&second).await);
    let starts = db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.provision'")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap();

    crate::extensions::reconcile_runtime("tasks").await;
    settle_linux_wakeups(&app).await;
    assert_eq!((reserved(&first).await, reserved(&second).await), names);
    assert_eq!(reserved(&flagged).await, None);
    assert_eq!(
        db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.provision'")
            .unwrap()
            .scalar::<i64>()
            .await
            .unwrap(),
        starts,
        "a waiting start is never queued twice"
    );
}

/// A restart cut off a start after core made its copy under the reserved name, which holds the last slot, and before the
/// task recorded it, while another start waits. The resumed start replays its own copy instead of queueing behind the
/// waiter, which that copy's slot would block for good.
#[laravel::test(app = linux_app)]
async fn a_resumed_start_whose_copy_holds_the_last_slot_replays_it_before_the_queue(
    app: Application,
) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;

    // The copy is made and takes the slot. The restart came before the task recorded it, so it finds the request still
    // open and nothing bound.
    let host = app.resolve::<dyn orbit_extension::Host>().await;
    let cut = todo_task(&s, project).await;
    let (st, body) = call(&s, Method::POST, &format!("{T}/{cut}/start"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let first = host
        .wait_operation(
            body["data"]["id"].as_str().unwrap().parse().unwrap(),
            std::time::Duration::from_secs(30),
        )
        .await
        .unwrap();
    assert_eq!(
        first.status,
        orbit_extension::OperationStatus::Succeeded,
        "{first:?}"
    );
    let copy = task_copy(project, &cut).await.expect("core made the copy");
    assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);
    for statement in [
        "DELETE FROM task_workflows WHERE task_id = ?1",
        "UPDATE tasks SET status = 'todo', started_at = NULL WHERE id = ?1",
        "UPDATE task_instances SET instance_id = NULL, start_requested_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE task_id = ?1",
    ] {
        db::sql(statement)
            .unwrap()
            .bind(cut.as_i64().unwrap())
            .statement()
            .await
            .unwrap();
    }
    let waiter = todo_task(&s, project).await;
    let op = begin_start(&app, &s, &waiter).await;
    assert_eq!(
        op.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_TASK_CAPACITY_REACHED
    );

    crate::extensions::reconcile_runtime("tasks").await;
    let resumed = super::last_provision().await;
    assert_ne!(resumed.id, op.id, "the restart resumed the cut-off start");
    let resumed = host
        .wait_operation(resumed.id, std::time::Duration::from_secs(30))
        .await
        .unwrap();
    // It reached its copy again, never the queue.
    assert_eq!(
        resumed.status,
        orbit_extension::OperationStatus::Succeeded,
        "{resumed:?}"
    );
    assert_eq!(show(&s, &cut).await["instance_id"], copy.id);
    settle_linux_wakeups(&app).await;
    let queued = db::sql("SELECT queued_at IS NOT NULL FROM task_instances WHERE task_id = ?1")
        .unwrap()
        .bind(cut.as_i64().unwrap())
        .scalar::<bool>()
        .await
        .unwrap();
    assert_eq!(queued, Some(false), "never queued behind the waiter");
    assert_eq!(task_copy(project, &cut).await.map(|c| c.id), Some(copy.id));
    let creates = s
        .bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .filter(|r| r.kind == action::INSTANCE_CREATE && r.params["instance_id"] == copy.id)
        .count();
    assert_eq!(creates, 1, "the replay sent no second create order");
    assert_eq!(show(&s, &waiter).await["start_waiting"]["position"], 1);
}

#[laravel::test(app = linux_app)]
async fn queued_task_edit_capacity_wait_keeps_position_until_release(app: Application) {
    let (s, project) = ready(&app).await;
    add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
    let default = add_default(project, "beast").await;
    patch_task_settings(&s, "beast", json!(true), json!(1)).await;
    add_active_task_copy(project, default, "beast", "holder").await;
    let mut ids = Vec::new();
    for position in 1..=2 {
        let (status, created) = call(
            &s,
            Method::POST,
            T,
            Some(json!({
                "project_id": project, "title": "Routine", "brief": super::READY,
                "objectives":super::command(), "status": "todo"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = &created["data"]["id"];
        super::auto_start(&app).await;
        let before = show(&s, id).await;
        assert_eq!(before["start_waiting"]["position"], position, "{before}");
        assert_eq!(reserved(id).await, None);
        let at = queued_at_col(id).await;
        assert!(at.is_some());
        let (status, edited) = call(
            &s,
            Method::PATCH,
            &format!("{T}/{id}"),
            Some(json!({"title":"Updated"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{edited}");
        for key in [
            "id",
            "start_requested_at",
            "ready_at",
            "start_waiting",
            "brief",
            "deliverables",
        ] {
            assert_eq!(edited["data"][key], before[key], "{key}");
        }
        assert_eq!(queued_at_col(id).await, at);
        ids.push(id.clone());
    }
    let (status, deleted) = call(&s, Method::DELETE, &format!("{T}/{}", ids[0]), None).await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["data"]["title"], "Updated");
    assert_eq!(show(&s, &ids[1]).await["start_waiting"]["position"], 1);
    patch_task_settings(&s, "beast", json!(true), json!(2)).await;
    settle_linux_wakeups(&app).await;
    crate::api::tests::task_settled(&app, &ids[1]).await;
    assert!(task_copy(project, &ids[1]).await.is_some());
    assert_eq!(show(&s, &ids[1]).await["title"], "Updated");
    assert_eq!(reserved(&ids[0]).await, None);
}

/// A step of parked task `task` asks for its wake.
async fn ask_wake(app: &Application, task: i64) {
    db::sql("UPDATE task_instances SET wake_requested_at = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    changed(app).await;
}

/// Signals that Linux task capacity changed and waits for what it admits.
async fn changed(app: &Application) {
    orbit_hub_core::extensions::linux_task_capacity_changed()
        .await
        .unwrap();
    settle_linux_wakeups(app).await;
}

async fn wake_waiting(s: &TestState, task: i64) -> Value {
    show(s, &json!(task)).await["wake_waiting"].clone()
}

/// The Linux nodes that take no new copy for a deferred wake.
async fn reserved_nodes() -> Vec<String> {
    let nodes = orbit_hub_core::extensions::linux_nodes_reserved_for_wakes();
    nodes.await.unwrap().into_iter().collect()
}

/// Cancels `task` without reading its work.
async fn force_cancel(app: &Application, s: &TestState, task: i64) {
    let force = Some(json!({"force": true}));
    let (st, body) = call(s, Method::POST, &format!("{T}/{task}/cancel"), force).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    lifecycle_done(app, &body["data"], "tasks.cancel").await;
    settle_linux_wakeups(app).await;
}

/// A nested-fleet Project's task Instance takes two `task_slots`, any other one: in placement, the queue, retries, wakes
/// and transfers.
mod nested_fleet_weight {
    use super::*;

    /// Gives `project` a nested fleet. Its default stays plain, so its copies need no nested node.
    pub(super) async fn nest(project: i64) {
        let fleet = json!({"api": "http://10.0.0.1:8080", "nodes": ["n"]});
        let fleet = serde_json::from_value(fleet).unwrap();
        db::nested_fleets::set(project, Some(&fleet)).await.unwrap();
    }

    struct Fleet {
        s: TestState,
        /// The Project without a nested fleet, and its default.
        plain: (i64, i64),
        /// The Project with one, and its default.
        nested: (i64, i64),
    }

    /// `beast` with `slots` task slots and the defaults of both Projects.
    async fn beast(app: &Application, slots: u16) -> Fleet {
        let (s, plain) = ready(app).await;
        let nested = create_project(&s, "orbit").await;
        nest(nested).await;
        add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
        patch_task_settings(&s, "beast", json!(true), json!(slots)).await;
        Fleet {
            plain: (plain, add_default(plain, "beast").await),
            nested: (nested, add_default(nested, "beast").await),
            s,
        }
    }

    async fn taken() -> usize {
        orbit_hub_core::extensions::taken_linux_task_slots("beast", None)
            .await
            .unwrap()
    }

    /// Requests the start of a new task and answers it with whether its start waits for capacity.
    async fn start(app: &Application, s: &TestState, project: i64) -> (Value, bool) {
        let task = todo_task(s, project).await;
        let op = begin_start(app, s, &task).await;
        assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
        let waits = &op.result.as_ref().unwrap()["waiting"]["code"];
        assert!(
            waits.is_null() || waits == INSTANCE_TASK_CAPACITY_REACHED,
            "{op:?}"
        );
        (task, !waits.is_null())
    }

    #[laravel::test(app = linux_app)]
    async fn a_node_admits_each_mix_up_to_its_slots(app: Application) {
        let Fleet {
            s, plain, nested, ..
        } = beast(&app, 4).await;
        let (plain, nested) = (plain.0, nested.0);
        for (slots, admitted) in [
            (4, vec![nested, nested]),
            (4, vec![plain, plain, plain, plain]),
            (4, vec![nested, plain, plain]),
            (2, vec![nested]),
            (2, vec![plain, plain]),
        ] {
            patch_task_settings(&s, "beast", json!(true), json!(slots)).await;
            settle_linux_wakeups(&app).await;
            for &project in &admitted {
                assert!(!start(&app, &s, project).await.1, "{slots}: {admitted:?}");
            }
            assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), slots);
            let mut waiting = Vec::new();
            for project in [nested, plain] {
                let (task, waits) = start(&app, &s, project).await;
                assert!(waits, "{slots}: {admitted:?} leave no slot");
                waiting.push(task);
            }
            assert_eq!(taken().await, slots);
            for task in &waiting {
                let path = format!("{T}/{task}/cancel");
                let (st, body) = call(&s, Method::POST, &path, None).await;
                assert_eq!(st, StatusCode::ACCEPTED, "{body}");
                lifecycle_done(&app, &body["data"], "tasks.cancel").await;
            }
            db::sql("UPDATE instances SET power = 'asleep' WHERE name != 'default'")
                .unwrap()
                .update()
                .await
                .unwrap();
            assert_eq!(taken().await, 0, "sleeping task Instances take no slot");
        }
    }

    /// On a one-slot node the older nested start waits without blocking a plain one, keeps its place, and starts once the
    /// node has two free slots: after a raise, and after a plain copy freed its slot.
    #[laravel::test(app = linux_app)]
    async fn an_older_two_slot_waiter_keeps_its_place_until_two_slots_are_free(app: Application) {
        let Fleet { s, plain, nested } = beast(&app, 1).await;
        let (older, waits) = start(&app, &s, nested.0).await;
        assert!(waits, "one slot never holds a nested copy");
        let queued = queued_at_col(&older).await;
        assert!(queued.is_some());

        // The younger plain start queues behind it and takes the one slot in the same pass.
        let (younger, _) = start(&app, &s, plain.0).await;
        settle_linux_wakeups(&app).await;
        let first = wait_task_copy(plain.0, &younger).await;
        assert_eq!(wait_create_for(&s, first.id).await["status"], "succeeded");
        let waiting = async |slots: u16| {
            patch_task_settings(&s, "beast", json!(true), json!(slots)).await;
            settle_linux_wakeups(&app).await;
            assert!(task_copy(nested.0, &older).await.is_none(), "{slots}");
            assert_eq!(show(&s, &older).await["start_waiting"]["position"], 1);
            assert_eq!(queued_at_col(&older).await, queued);
        };
        waiting(2).await;
        // Of three slots, one is taken: the raise admits it.
        patch_task_settings(&s, "beast", json!(true), json!(3)).await;
        settle_linux_wakeups(&app).await;
        let copy = wait_task_copy(nested.0, &older).await;
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        assert_eq!(taken().await, 3);

        // From 3 to 4 there is one free slot, which a nested start cannot take. Lowering the ceiling stops nothing.
        let (second, waits) = start(&app, &s, nested.0).await;
        assert!(waits);
        patch_task_settings(&s, "beast", json!(true), json!(4)).await;
        settle_linux_wakeups(&app).await;
        assert!(task_copy(nested.0, &second).await.is_none());
        idb::set_power(first.id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(&app).await;
        let copy = wait_task_copy(nested.0, &second).await;
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        assert_eq!(taken().await, 4);
        patch_task_settings(&s, "beast", json!(true), json!(1)).await;
        assert_eq!(taken().await, 4);
    }

    /// Clearing a Project's `nested_fleet` halves what its waiting start needs, so that start is asked again.
    #[laravel::test(app = linux_app)]
    async fn clearing_the_nested_fleet_admits_a_waiting_start(app: Application) {
        let Fleet { s, nested, .. } = beast(&app, 1).await;
        let (task, waits) = start(&app, &s, nested.0).await;
        assert!(waits);
        let path = "/api/v1/projects/orbit";
        let (st, body) = call(&s, Method::PATCH, path, Some(json!({"nested_fleet": null}))).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        settle_linux_wakeups(&app).await;
        wait_task_copy(nested.0, &task).await;
        assert_eq!(taken().await, 1);
    }

    /// Two nested starts that race for three slots: one wins two of them, the other waits.
    #[laravel::test(app = linux_app)]
    async fn concurrent_nested_starts_never_overbook(app: Application) {
        let Fleet { s, nested, .. } = beast(&app, 3).await;
        let tasks = [todo_task(&s, nested.0).await, todo_task(&s, nested.0).await];
        let paths = tasks.each_ref().map(|task| format!("{T}/{task}/start"));
        let ((st1, b1), (st2, b2)) = tokio::join!(
            call(&s, Method::POST, &paths[0], None),
            call(&s, Method::POST, &paths[1], None),
        );
        assert_eq!((st1, st2), (StatusCode::ACCEPTED, StatusCode::ACCEPTED));
        for body in [b1, b2] {
            lifecycle_done(&app, &body["data"], "tasks.provision").await;
        }
        settle_linux_wakeups(&app).await;
        let mut copies = 0;
        for task in &tasks {
            copies += usize::from(task_copy(nested.0, task).await.is_some());
        }
        assert_eq!((copies, taken().await), (1, 2));
    }

    /// A failed create gives both slots back, and its pinned retry needs both again.
    #[laravel::test(app = linux_failing_first_app)]
    async fn a_failed_create_returns_two_slots_and_its_retry_needs_two(app: Application) {
        let Fleet { s, plain, nested } = beast(&app, 2).await;
        let task = todo_task(&s, nested.0).await;
        let failed = begin_start(&app, &s, &task).await;
        assert_eq!(failed.status, db::Status::Failed, "{failed:?}");
        let copy = task_copy(nested.0, &task).await.unwrap();
        assert_eq!(copy.status, idb::status::FAILED);
        assert_eq!(taken().await, 0);

        let holder = add_active_task_copy(plain.0, plain.1, "beast", "holder").await;
        let retried = begin_start(&app, &s, &task).await;
        assert_eq!(
            retried.result.as_ref().unwrap()["waiting"]["code"],
            INSTANCE_TASK_CAPACITY_REACHED,
            "one free slot is too few"
        );
        idb::set_power(holder, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(&app).await;
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        assert_eq!(taken().await, 2);
    }

    /// The wake of a nested copy holds two slots from its claim to its end, counted once at every step: while it waits
    /// for its node, no start takes them, and once it is awake it is usage instead.
    #[laravel::test(app = linux_app)]
    async fn a_nested_wake_holds_two_slots_once(app: Application) {
        let Fleet { s, plain, nested } = beast(&app, 3).await;
        let copy = add_active_task_copy(nested.0, nested.1, "beast", "parked").await;
        idb::set_power(copy, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let holders = [
            add_active_task_copy(plain.0, plain.1, "beast", "holder-1").await,
            add_active_task_copy(plain.0, plain.1, "beast", "holder-2").await,
        ];
        settle_linux_wakeups(&app).await;
        let task = waiting_task(nested.0, copy).await;
        let path = format!("{T}/{task}/wake");
        let wake = async || {
            let request = json!({"request_id": uuid::Uuid::new_v4(), "instance_id": copy});
            call(&s, Method::POST, &path, Some(request)).await
        };
        let (st, body) = wake().await;
        assert_eq!(st, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], INSTANCE_TASK_CAPACITY_REACHED);
        assert_eq!(taken().await, 2, "a refused wake holds nothing");

        idb::set_power(holders[0], idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(&app).await;
        let agent = Arc::clone(s.bus.agent().unwrap());
        agent.hold_kind(action::INSTANCE_WAKE);
        let (st, body) = wake().await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        agent.wait_for_held_receipt().await;
        // Claimed by the tasks extension and recorded by core as `instance.wake`.
        assert_eq!(taken().await, 3);
        assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 1);
        let (waiter, waits) = start(&app, &s, plain.0).await;
        assert!(waits, "the wake holds the free slots");

        s.bus.release_held();
        let host = app.resolve::<dyn orbit_extension::Host>().await;
        let ended = host
            .wait_operation(
                body["data"]["id"].as_str().unwrap().parse().unwrap(),
                std::time::Duration::from_secs(30),
            )
            .await
            .unwrap();
        assert_eq!(ended.status, orbit_extension::OperationStatus::Succeeded);
        assert_eq!(idb::get(copy).await.unwrap().unwrap().power, "awake");
        assert_eq!(taken().await, 3);
        assert_eq!(idb::awake_linux_task_slots("beast").await.unwrap(), 3);
        assert!(task_copy(plain.0, &waiter).await.is_none());
    }

    /// Wakes and starts that race for the same slots never overbook the node: each claims in a transaction of its own.
    #[laravel::test(app = linux_app)]
    async fn a_wake_and_a_start_racing_for_the_same_slots_admit_one(app: Application) {
        let Fleet { s, nested, .. } = beast(&app, 2).await;
        let copy = add_active_task_copy(nested.0, nested.1, "beast", "parked").await;
        idb::set_power(copy, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(&app).await;
        let parked = waiting_task(nested.0, copy).await;
        let agent = Arc::clone(s.bus.agent().unwrap());
        agent.hold_kind(action::INSTANCE_WAKE);
        let task = todo_task(&s, nested.0).await;
        let (wake, start) = (format!("{T}/{parked}/wake"), format!("{T}/{task}/start"));
        let request = json!({"request_id": uuid::Uuid::new_v4(), "instance_id": copy});
        let ((wst, wbody), (sst, sbody)) = tokio::join!(
            call(&s, Method::POST, &wake, Some(request)),
            call(&s, Method::POST, &start, None),
        );
        assert_eq!(sst, StatusCode::ACCEPTED, "{sbody}");
        lifecycle_done(&app, &sbody["data"], "tasks.provision").await;
        let started = task_copy(nested.0, &task).await.is_some();
        assert_eq!(taken().await, 2);
        assert_ne!(wst == StatusCode::ACCEPTED, started, "{wbody}");
        s.bus.release_held();
        settle_linux_wakeups(&app).await;
        assert_eq!(taken().await, 2);
    }

    /// A sleeping task Instance of Project `(id, default)` on `beast`, and the task it is parked for.
    async fn parked(app: &Application, project: (i64, i64), name: &str) -> (i64, i64) {
        let copy = add_active_task_copy(project.0, project.1, "beast", name).await;
        idb::set_power(copy, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(app).await;
        (waiting_task(project.0, copy).await, copy)
    }

    async fn sleep(app: &Application, copy: i64) {
        idb::set_power(copy, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(app).await;
    }

    /// Waits until the node woke `copy`. Its task has nothing to do and may have parked again since.
    async fn woke(copy: i64) {
        for _ in 0..500 {
            let done = db::sql(
                "SELECT COUNT(*) FROM operations WHERE kind = 'instance.wake' AND status = 'succeeded'
                     AND json_extract(params, '$.instance_id') = ?1",
            )
            .unwrap()
            .bind(copy)
            .scalar::<i64>()
            .await
            .unwrap();
            if done == Some(1) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the task Instance did not wake");
    }

    /// The place of the first `kind` order for Instance `copy` among all orders, and its ID, once the node has it.
    async fn ordered(s: &TestState, kind: &str, copy: i64) -> (usize, String) {
        for _ in 0..500 {
            let runs = s.bus.agent().unwrap().runs();
            let mut runs = runs.iter().enumerate();
            if let Some((place, run)) =
                runs.find(|(_, run)| run.kind == kind && run.params["instance_id"] == copy)
            {
                return (place, run.order.clone());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("no {kind} order for {copy}");
    }

    #[laravel::test(app = linux_app)]
    async fn a_deferred_wake_goes_before_younger_starts_and_wakes(app: Application) {
        deferred_wake_goes_first(&app, json!(true)).await;
    }

    /// The same on the default's node of a fleet whose settings opt no node in.
    #[laravel::test(app = linux_app)]
    async fn a_deferred_wake_goes_first_on_a_node_no_setting_opts_in(app: Application) {
        deferred_wake_goes_first(&app, json!(null)).await;
    }

    /// A deferred two-slot wake keeps the one free slot of `beast`, whose `task_instances` is `enabled`, from younger
    /// starts and wakes until it has both. It takes no slot itself meanwhile.
    async fn deferred_wake_goes_first(app: &Application, enabled: Value) {
        let Fleet { s, plain, nested } = beast(app, 2).await;
        patch_task_settings(&s, "beast", enabled, json!(2)).await;
        s.bus.agent().unwrap().hold_kind(action::INSTANCE_WAKE);
        let holder = add_active_task_copy(plain.0, plain.1, "beast", "holder").await;
        let (older, heavy) = parked(app, nested, "heavy").await;
        let (younger, light) = parked(app, plain, "light").await;
        ask_wake(app, older).await;
        ask_wake(app, younger).await;
        assert_eq!(reserved_nodes().await, ["beast"]);
        assert_eq!(taken().await, 1, "a wake that waits is no usage");
        let shown = show(&s, &json!(older)).await;
        assert_eq!(
            shown["wake_waiting"]["code"],
            INSTANCE_TASK_CAPACITY_REACHED
        );
        assert_eq!(shown["hub"]["instance_state"], "waking", "{shown}");

        // A requested start and the queue leave the free slot alone, again and again.
        let (task, waits) = start(app, &s, plain.0).await;
        assert!(waits);
        changed(app).await;
        assert!(task_copy(plain.0, &task).await.is_none());
        assert!(!wake_waiting(&s, younger).await.is_null());
        assert_eq!(taken().await, 1);

        // The slot it lacked gets free: it claims both, and the others wait on.
        sleep(app, holder).await;
        let (_, wake) = ordered(&s, action::INSTANCE_WAKE, heavy).await;
        settle_linux_wakeups(app).await;
        assert_eq!(wake_waiting(&s, older).await, Value::Null);
        assert_eq!(taken().await, 2);
        assert!(!wake_waiting(&s, younger).await.is_null());
        assert!(task_copy(plain.0, &task).await.is_none());

        // It is awake, has nothing to do and parks again: the younger wake goes, then the start beside it.
        assert!(s.bus.release_order(&wake));
        let (wake_place, _) = ordered(&s, action::INSTANCE_WAKE, light).await;
        let copy = wait_task_copy(plain.0, &task).await;
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        let (create_place, _) = ordered(&s, action::INSTANCE_CREATE, copy.id).await;
        assert!(wake_place < create_place);
        assert_eq!(reserved_nodes().await, [""; 0]);
        assert_eq!(taken().await, 2);
        s.bus.release_held();
    }

    /// A wake that needs more than its node's whole `task_slots`, or whose node is offline, says so and holds nothing
    /// back. Raised slots and the node's return admit it.
    #[laravel::test(app = linux_app)]
    async fn a_wake_its_node_cannot_take_reserves_nothing(app: Application) {
        let Fleet { s, plain, nested } = beast(&app, 1).await;
        let (task, heavy) = parked(&app, nested, "heavy").await;
        ask_wake(&app, task).await;
        let small = wake_waiting(&s, task).await;
        assert!(
            small["message"].as_str().unwrap().contains("needs 2"),
            "{small}"
        );
        assert_eq!(reserved_nodes().await, [""; 0]);
        let (light, waits) = start(&app, &s, plain.0).await;
        assert!(!waits, "a one-slot start fits");
        let light = wait_task_copy(plain.0, &light).await;
        assert_eq!(wait_create_for(&s, light.id).await["status"], "succeeded");

        patch_task_settings(&s, "beast", json!(true), json!(2)).await;
        settle_linux_wakeups(&app).await;
        assert_eq!(reserved_nodes().await, ["beast"]);
        crate::presence::test_go_offline(&s, "beast", Utc::now()).await;
        settle_linux_wakeups(&app).await;
        assert_eq!(reserved_nodes().await, [""; 0]);
        sleep(&app, light.id).await;
        let offline = wake_waiting(&s, task).await;
        assert!(
            offline["message"].as_str().unwrap().contains("offline"),
            "{offline}"
        );
        assert_eq!(offline["since"], small["since"]);
        assert_eq!(show(&s, &json!(task)).await["needs_attention"], false);

        crate::presence::test_come_online(&s, "beast", Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(&app).await;
        woke(heavy).await;
        assert_eq!(wake_waiting(&s, task).await, Value::Null);
    }

    /// Parks `task`, whose Instance is awake, while the node holds the receipt of its sleep. Answers the sleep's order.
    async fn held_sleep(s: &TestState, copy: i64) -> String {
        let agent = s.bus.agent().unwrap();
        agent.hold_kind(action::INSTANCE_SLEEP_FROZEN);
        // The Hub's start parks every task that only waits.
        crate::extensions::reconcile_runtime("tasks").await;
        ordered(s, action::INSTANCE_SLEEP_FROZEN, copy).await.1
    }

    /// The copies the node was asked to wake, in order.
    fn wakes(s: &TestState) -> Vec<i64> {
        let runs = s.bus.agent().unwrap().runs();
        let wakes = runs.iter().filter(|run| run.kind == action::INSTANCE_WAKE);
        wakes
            .map(|run| run.params["instance_id"].as_i64().unwrap())
            .collect()
    }

    async fn wake_waits_for(s: &TestState, task: i64, part: &str) -> Value {
        let mut waiting = Value::Null;
        for _ in 0..500 {
            waiting = wake_waiting(s, task).await;
            if waiting["message"]
                .as_str()
                .is_some_and(|message| message.contains(part))
            {
                return waiting;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the wake of task {task} does not wait for {part:?}: {waiting}");
    }

    /// A step asks for a wake while the node still puts its task Instance to sleep. The slot that sleep frees is not its
    /// own any more: an older wake that waits for two slots goes first.
    #[laravel::test(app = linux_app)]
    async fn a_wake_asked_for_during_a_held_sleep_takes_its_turn_after_it(app: Application) {
        let Fleet { s, plain, nested } = beast(&app, 2).await;
        s.bus.agent().unwrap().hold_kind(action::INSTANCE_WAKE);
        let holder = add_active_task_copy(plain.0, plain.1, "beast", "holder").await;
        let light = add_active_task_copy(plain.0, plain.1, "beast", "light").await;
        let (older, heavy) = parked(&app, nested, "heavy").await;
        ask_wake(&app, older).await;
        let younger = waiting_task(plain.0, light).await;
        let sleeping = held_sleep(&s, light).await;
        ask_wake(&app, younger).await;
        assert_eq!(wakes(&s), [0; 0]);
        assert_eq!(taken().await, 2);

        assert!(s.bus.release_order(&sleeping));
        let waiting = wake_waits_for(&s, younger, "an older wake waits").await;
        assert_eq!(waiting["code"], INSTANCE_TASK_CAPACITY_REACHED);
        changed(&app).await;
        assert_eq!(idb::get(light).await.unwrap().unwrap().power, "asleep");
        assert_eq!(wakes(&s), [0; 0], "the older wake still lacks a slot");
        assert_eq!(taken().await, 1);
        let shown = show(&s, &json!(younger)).await;
        assert_eq!(shown["needs_attention"], false, "{shown}");
        assert_eq!(shown["wake_waiting"]["since"], waiting["since"]);

        // The other slot gets free: the older wake, and the younger one after it.
        sleep(&app, holder).await;
        let (_, wake) = ordered(&s, action::INSTANCE_WAKE, heavy).await;
        assert_eq!(wakes(&s), [heavy]);
        assert!(!wake_waiting(&s, younger).await.is_null());
        // Its task parks again, and nothing holds that sleep's receipt back any longer than this.
        s.bus.release_order(&wake);
        let (_, parks) = ordered(&s, action::INSTANCE_SLEEP_FROZEN, heavy).await;
        for _ in 0..500 {
            if s.bus.release_order(&parks) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        ordered(&s, action::INSTANCE_WAKE, light).await;
        assert_eq!(wakes(&s), [heavy, light], "each once");
        assert_eq!(wake_waiting(&s, younger).await, Value::Null);
        s.bus.release_held();
    }

    /// The other way round: the wake asked for during the sleep is the older one, so neither a younger wake nor a start
    /// takes the slot that sleep frees.
    #[laravel::test(app = linux_app)]
    async fn a_wake_asked_for_during_a_held_sleep_keeps_its_place(app: Application) {
        let Fleet { s, plain, .. } = beast(&app, 1).await;
        s.bus.agent().unwrap().hold_kind(action::INSTANCE_WAKE);
        let first = add_active_task_copy(plain.0, plain.1, "beast", "first").await;
        let (younger, second) = parked(&app, plain, "second").await;
        let older = waiting_task(plain.0, first).await;
        let sleeping = held_sleep(&s, first).await;
        ask_wake(&app, older).await;
        ask_wake(&app, younger).await;
        assert!(!wake_waiting(&s, younger).await.is_null());
        let (task, waits) = start(&app, &s, plain.0).await;
        assert!(waits);

        assert!(s.bus.release_order(&sleeping));
        for _ in 0..500 {
            if !wakes(&s).is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        changed(&app).await;
        assert_eq!(wakes(&s), [first], "not {second}");
        assert!(!wake_waiting(&s, younger).await.is_null());
        assert!(task_copy(plain.0, &task).await.is_none());
        s.bus.release_held();
    }

    /// A deferred safety wake of a cancel outlives its node's maintenance, also when the node loses its slot limit
    /// meanwhile: nothing is sent and nothing is held for unsaved work. The node's return wakes the Instance once.
    async fn unlimited_while_offline(app: &Application, enabled: Value) {
        let Fleet { s, plain, .. } = beast(app, 1).await;
        patch_task_settings(&s, "beast", enabled.clone(), json!(1)).await;
        s.bus.agent().unwrap().hold_kind(action::INSTANCE_WAKE);
        add_active_task_copy(plain.0, plain.1, "beast", "holder").await;
        let (task, copy) = parked(app, plain, "parked").await;
        db::sql("DELETE FROM task_publications WHERE task_id = ?1")
            .unwrap()
            .bind(task)
            .statement()
            .await
            .unwrap();
        let path = format!("{T}/{task}/cancel");
        let (st, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        lifecycle_done(app, &body["data"], "tasks.cancel").await;
        settle_linux_wakeups(app).await;
        let before = wake_waiting(&s, task).await;
        assert_eq!(before["code"], INSTANCE_TASK_CAPACITY_REACHED);
        let pending = async || {
            db::sql(
                "SELECT teardown_end || ' ' || wake_requested_at FROM task_instances WHERE task_id = ?1",
            )
            .unwrap()
            .bind(task)
            .scalar::<String>()
            .await
            .unwrap()
        };
        let request = pending().await.unwrap();
        assert!(request.starts_with("cancel "), "{request}");

        crate::presence::test_go_offline(&s, "beast", Utc::now()).await;
        settle_linux_wakeups(app).await;
        patch_task_settings(&s, "beast", enabled, json!(null)).await;
        settle_linux_wakeups(app).await;
        changed(app).await;
        assert_eq!(pending().await.as_ref(), Some(&request));
        let shown = show(&s, &json!(task)).await;
        assert_eq!(shown["wake_waiting"]["since"], before["since"], "{shown}");
        let message = shown["wake_waiting"]["message"].as_str().unwrap();
        assert!(message.contains("offline"), "{message}");
        assert_eq!(shown["needs_attention"], false, "{shown}");
        assert_eq!(reserved_nodes().await, [""; 0]);
        let started =
            "SELECT COUNT(*) FROM operations WHERE kind IN ('tasks.wake', 'instance.wake')";
        assert_eq!(super::super::runner::count(started).await, 0);

        crate::presence::test_come_online(&s, "beast", Utc::now())
            .await
            .unwrap();
        ordered(&s, action::INSTANCE_WAKE, copy).await;
        assert_eq!(wake_waiting(&s, task).await, Value::Null);
        changed(app).await;
        assert_eq!(wakes(&s), [copy]);
        assert_eq!(super::super::runner::count(started).await, 2, "one of each");
        s.bus.release_held();
    }

    #[laravel::test(app = linux_app)]
    async fn a_deferred_safety_wake_outlives_a_slot_limit_removed_offline(app: Application) {
        unlimited_while_offline(&app, json!(true)).await;
    }

    #[laravel::test(app = linux_app)]
    async fn a_deferred_safety_wake_outlives_it_on_a_node_no_setting_opts_in(app: Application) {
        unlimited_while_offline(&app, json!(null)).await;
    }

    /// The retry of a failed copy on its own node waits behind a deferred wake too, though a slot is free. The end of the
    /// task that waits frees no slot, and still lets the retry go.
    #[laravel::test(app = linux_failing_first_app)]
    async fn a_deferred_wake_goes_before_a_pinned_retry_until_its_task_ends(app: Application) {
        let Fleet { s, plain, nested } = beast(&app, 2).await;
        let task = todo_task(&s, plain.0).await;
        assert_eq!(
            begin_start(&app, &s, &task).await.status,
            db::Status::Failed
        );
        let copy = task_copy(plain.0, &task).await.unwrap();
        add_active_task_copy(plain.0, plain.1, "beast", "holder").await;
        let (sleeper, _) = parked(&app, nested, "heavy").await;
        ask_wake(&app, sleeper).await;

        let retried = begin_start(&app, &s, &task).await;
        let waiting = &retried.result.as_ref().unwrap()["waiting"];
        assert_eq!(
            waiting["code"], INSTANCE_TASK_CAPACITY_REACHED,
            "{retried:?}"
        );
        assert!(waiting["message"].as_str().unwrap().contains("task wake"));
        changed(&app).await;
        assert_eq!(idb::get(copy.id).await.unwrap().unwrap().status, "failed");

        db::sql("DELETE FROM task_publications WHERE task_id = ?1")
            .unwrap()
            .bind(sleeper)
            .statement()
            .await
            .unwrap();
        force_cancel(&app, &s, sleeper).await;
        assert_eq!(reserved_nodes().await, [""; 0]);
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        assert_eq!(taken().await, 2);
    }

    /// A nested start leaves a failed node only for one whose `task_slots` can hold it at all.
    #[laravel::test(app = linux_app)]
    async fn a_node_smaller_than_the_copy_is_no_failover_target(app: Application) {
        let Fleet { s, plain, nested } = beast(&app, 2).await;
        add_linux_node(&s, "shark", "10.44.0.6", None, true).await;
        let fields = clusters::Fields {
            name: "lan".into(),
            tld: None,
        };
        let cluster = clusters::insert(&fields, Utc::now()).await.unwrap();
        for node in ["beast", "shark"] {
            clusters::add_member(cluster, node, Utc::now())
                .await
                .unwrap();
        }
        for (_, default) in [plain, nested] {
            enable_replica(&s, default, "shark").await;
        }
        for (slots, plain_moves, nested_moves) in [(1, true, false), (2, true, true)] {
            patch_task_settings(&s, "shark", json!(true), json!(slots)).await;
            for (project, moves) in [(plain.0, plain_moves), (nested.0, nested_moves)] {
                assert_eq!(
                    crate::api::instances::other_linux_task_node(&s, project, "beast")
                        .await
                        .unwrap(),
                    moves,
                    "{slots}"
                );
            }
        }
    }
}

/// A Linux start leaves the node its copy failed on once, only for a confirmed node or provisioning failure, and takes
/// its other copy through the same queue, slots and eligibility as any start.
mod start_failover_respects_placement {
    use super::{super::runner as mac, *};
    use crate::bus::fake::Run;

    /// How the create of a copy of Project `slug` fails on `node`, if it does.
    fn broken(node: &str, slug: &str, vm: bool) -> Option<ActionError> {
        let phase = |phase: &str, text: &str| ActionError::from(text).in_phase(phase);
        Some(match slug {
            "pool-gone" if node == "beast" => ActionError::coded("incus.pool_missing", "no pool"),
            "copy-failed" if node == "beast" => {
                phase("container", "incus.operation_failed: no space left")
            }
            "shark-gone" if node == "shark" => ActionError::coded("incus.pool_missing", "no pool"),
            "seed-gone" if node == "shark" => {
                ActionError::coded("instance.default_seed_unpaired", "no snapshot")
                    .with_step(SNAPSHOT_MISSING)
            }
            "small-node" if node == "shark" => {
                ActionError::coded("instance.replica_capacity", "too little memory")
                    .with_step(MEMORY_INSUFFICIENT)
                    .in_phase("container")
            }
            "unread-seed" => ActionError::coded(
                "instance.default_seed_unpaired",
                "inner-1: incus.api_failed: Error(500)",
            ),
            "unknown-memory" => {
                ActionError::coded("instance.replica_capacity", "no capacity").in_phase("container")
            }
            "everywhere" => phase("container", "incus.operation_failed: no space left"),
            "generic" => "the node said no".into(),
            "refused" => phase("container", "incus.api_failed: /1.0/instances: Error(500)"),
            "slow-boot" => phase(
                "container",
                "systemd in c did not come up within 90s: systemctl did not finish within 90s",
            ),
            "timeout" => ActionError::coded("operation.timed_out", "the node did not answer"),
            "config" => ActionError::coded("params.steps", "a step is not valid"),
            "setup" => ActionError::coded("instance.setup_step_failed", "exit 1").in_phase("steps"),
            _ if vm => ActionError::coded("instance.host_unavailable", "no VM host"),
            _ => return None,
        })
    }

    fn failing_app() -> Application {
        crate::app::testing_with(|state| {
            state.hooks.refresh_replicas = Some(crate::api::instances::replicas::refresh);
            let agent = Agent::new_with_node(|node, kind, params| {
                if kind == action::INSTANCE_CREATE {
                    let url = params["repository_url"].as_str().unwrap_or_default();
                    let slug = url.rsplit('/').next().unwrap().trim_end_matches(".git");
                    if let Some(error) = broken(node, slug, !params["vm_template"].is_null()) {
                        return Err(error);
                    }
                }
                if kind == action::INSTANCE_WAKE {
                    return Err(ActionError::coded("instance.wake_failed", "no wake"));
                }
                Ok(linux_answer(kind, params))
            });
            state.bus =
                Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
        })
    }

    /// Nodes `beast` and `shark` in one Cluster, each with `slots` task slots.
    async fn pool(app: &Application, slots: u16) -> TestState {
        let (s, _) = ready(app).await;
        add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
        add_linux_node(&s, "shark", "10.44.0.6", None, true).await;
        let fields = clusters::Fields {
            name: "lan".into(),
            tld: None,
        };
        let cluster = clusters::insert(&fields, Utc::now()).await.unwrap();
        for node in ["beast", "shark"] {
            clusters::add_member(cluster, node, Utc::now())
                .await
                .unwrap();
            patch_task_settings(&s, node, json!(true), json!(slots)).await;
        }
        s
    }

    /// Project `slug` with its default on `beast` and a ready replica on `shark`.
    async fn project(s: &TestState, slug: &str) -> (i64, i64) {
        let project = create_project(s, slug).await;
        let default = add_default(project, "beast").await;
        enable_replica(s, default, "shark").await;
        (project, default)
    }

    /// The nodes that got orders of `kind`, in order, after the first `skip`.
    fn orders(s: &TestState, kind: &str, skip: usize) -> Vec<String> {
        let runs: Vec<Run> = s.bus.agent().unwrap().runs();
        let runs = runs.into_iter().filter(|run| run.kind == kind);
        runs.skip(skip).map(|run| run.node).collect()
    }

    async fn awake() -> (usize, usize) {
        (
            idb::awake_linux_task_slots("beast").await.unwrap(),
            idb::awake_linux_task_slots("shark").await.unwrap(),
        )
    }

    async fn needs_attention(s: &TestState, task: &Value, evidence: &[&str]) {
        let shown = show(s, task).await;
        assert_eq!(shown["status"], "todo", "{shown}");
        assert_eq!(shown["attention"]["reason"], "start_failed", "{shown}");
        assert_eq!(shown["start_waiting"], Value::Null, "{shown}");
        let message = shown["attention"]["message"].as_str().unwrap();
        for part in evidence {
            assert!(message.contains(part), "{part}: {message}");
        }
    }

    #[laravel::test(app = failing_app)]
    async fn a_confirmed_failure_takes_the_other_healthy_node(app: Application) {
        let s = pool(&app, 2).await;
        for (round, slug) in ["pool-gone", "copy-failed"].into_iter().enumerate() {
            let (project, _) = project(&s, slug).await;
            let task = todo_task(&s, project).await;
            let first = begin_start(&app, &s, &task).await;
            assert_eq!(first.status, db::Status::Succeeded, "{first:?}");
            let waiting = &first.result.as_ref().unwrap()["waiting"];
            assert_eq!(waiting["code"], INSTANCE_TASK_CAPACITY_REACHED);
            assert!(waiting["message"].as_str().unwrap().contains("node beast"));

            settle_linux_wakeups(&app).await;
            let copy = wait_task_copy(project, &task).await;
            assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
            assert_eq!(copy.node, "shark");
            assert_eq!(
                orders(&s, action::INSTANCE_CREATE, round * 2),
                ["beast", "shark"]
            );
            assert_eq!(orders(&s, action::INSTANCE_DESTROY, round), ["beast"]);
            // The failed copy left neither a record nor a slot behind.
            assert_eq!(awake().await, (0, round + 1));
            let copies = db::sql(
                "SELECT COUNT(*) FROM instances WHERE project_id = ?1 AND name != 'default'",
            )
            .unwrap()
            .bind(project)
            .scalar::<i64>()
            .await
            .unwrap();
            assert_eq!(copies, Some(1));
        }
    }

    /// A replica node that lacks the seed's snapshot, or has less memory than the copy's limit, cannot make the copy.
    #[laravel::test(app = failing_app)]
    async fn a_node_that_cannot_hold_the_replica_copy_is_left(app: Application) {
        let s = pool(&app, 4).await;
        // One copy on the default's node makes shark the less used one.
        let healthy = create_project(&s, "healthy").await;
        let default = add_default(healthy, "beast").await;
        for (round, slug) in ["seed-gone", "small-node"].into_iter().enumerate() {
            add_active_task_copy(healthy, default, "beast", &format!("busy-{round}")).await;
            let (project, _) = project(&s, slug).await;
            let task = todo_task(&s, project).await;
            let first = begin_start(&app, &s, &task).await;
            assert_eq!(first.status, db::Status::Succeeded, "{slug}: {first:?}");
            let waiting = &first.result.as_ref().unwrap()["waiting"];
            assert!(waiting["message"].as_str().unwrap().contains("node shark"));

            settle_linux_wakeups(&app).await;
            let copy = wait_task_copy(project, &task).await;
            assert_eq!(copy.node, "beast", "{slug}");
            assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
            assert_eq!(
                orders(&s, action::INSTANCE_CREATE, round * 2),
                ["shark", "beast"]
            );
            assert_eq!(orders(&s, action::INSTANCE_DESTROY, round), ["shark"]);
        }
    }

    /// Every slot taken: `task` left `beast`, whose only slot an older start of `healthy` took as `older`, and waits for
    /// `shark`, whose only slot `held` has.
    struct Full {
        s: TestState,
        failing: i64,
        default: i64,
        task: Value,
        older: i64,
        held: i64,
    }

    async fn full_fleet(app: &Application) -> Full {
        let s = pool(app, 1).await;
        let (failing, default) = project(&s, "pool-gone").await;
        let (healthy, other) = project(&s, "healthy").await;
        let held = add_active_task_copy(healthy, other, "shark", "held-shark").await;

        // The older waiter queues while the failing copy still holds beast's only slot.
        let agent = Arc::clone(s.bus.agent().unwrap());
        agent.hold_kind(action::INSTANCE_CREATE);
        let task = todo_task(&s, failing).await;
        let (st, body) = call(&s, Method::POST, &format!("{T}/{task}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        agent.wait_for_held_receipt().await;
        let older = todo_task(&s, healthy).await;
        begin_start(app, &s, &older).await;
        s.bus.release_held();
        lifecycle_done(app, &body["data"], "tasks.provision").await;
        settle_linux_wakeups(app).await;
        let first = wait_task_copy(healthy, &older).await;
        assert_eq!(first.node, "beast", "the older start took the freed slot");
        wait_create_for(&s, first.id).await;
        settle_linux_wakeups(app).await;
        assert_eq!(awake().await, (1, 1));
        assert_eq!(show(&s, &task).await["start_waiting"]["position"], 1);
        Full {
            s,
            failing,
            default,
            task,
            older: first.id,
            held,
        }
    }

    #[laravel::test(app = failing_app)]
    async fn a_full_other_node_is_waited_for_in_fifo_order(app: Application) {
        let Full {
            s,
            failing,
            task,
            older,
            held,
            ..
        } = full_fleet(&app).await;

        // A free slot on the node it left is none for it, and starts no Operation.
        let provisions = || async {
            db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'tasks.provision'")
                .unwrap()
                .scalar::<i64>()
                .await
                .unwrap()
        };
        let before = provisions().await;
        idb::set_power(older, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(&app).await;
        assert_eq!(awake().await, (0, 1));
        assert!(task_copy(failing, &task).await.is_none());
        let shown = show(&s, &task).await;
        assert_eq!(
            shown["start_waiting"]["code"],
            INSTANCE_TASK_CAPACITY_REACHED
        );
        assert_eq!(provisions().await, before);

        idb::set_power(held, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(&app).await;
        let copy = wait_task_copy(failing, &task).await;
        assert_eq!(copy.node, "shark");
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        assert_eq!(awake().await, (0, 1));
    }

    #[laravel::test(app = failing_app)]
    async fn no_healthy_other_node_needs_attention_and_keeps_the_copy(app: Application) {
        let s = pool(&app, 1).await;
        let (project, default) = project(&s, "pool-gone").await;
        let stops = async |task: &Value| {
            let op = begin_start(&app, &s, task).await;
            assert_eq!(op.status, db::Status::Failed, "{op:?}");
            assert_eq!(
                op.error_code.as_deref(),
                Some("tasks.instance_operation_failed")
            );
            settle_linux_wakeups(&app).await;
            let evidence = [
                "node beast (incus.pool_missing",
                "No other healthy Linux task node",
            ];
            needs_attention(&s, task, &evidence).await;
            let copy = task_copy(project, task).await.unwrap();
            assert_eq!(
                (copy.node.as_str(), copy.status.as_str()),
                ("beast", "failed")
            );
        };
        patch_task_settings(&s, "shark", json!(false), json!(null)).await;
        stops(&todo_task(&s, project).await).await;
        patch_task_settings(&s, "shark", json!(true), json!(1)).await;
        s.presence.forget("shark");
        stops(&todo_task(&s, project).await).await;
        crate::presence::test_seen("shark", "0.1.0", Utc::now())
            .await
            .unwrap();
        let held = add_active_task_copy(project, default, "shark", "held-shark").await;

        // A full node is healthy. It stops being one while the start waits: eligibility counts again at dispatch.
        let task = todo_task(&s, project).await;
        assert_eq!(
            begin_start(&app, &s, &task).await.status,
            db::Status::Succeeded
        );
        settle_linux_wakeups(&app).await;
        assert_eq!(show(&s, &task).await["start_waiting"]["position"], 1);
        patch_task_settings(&s, "shark", json!(false), json!(null)).await;
        settle_linux_wakeups(&app).await;
        needs_attention(&s, &task, &["node beast", "No other Linux task node took"]).await;
        assert!(task_copy(project, &task).await.is_none());
        assert_eq!(reserved(&task).await, None);

        // A replica that missed a deployment is not ready.
        patch_task_settings(&s, "shark", json!(true), json!(1)).await;
        idb::set_power(held, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let next = "2".repeat(40);
        idb::set_seed(default, &format!("seed-{next}"), &next, Utc::now())
            .await
            .unwrap();
        stops(&todo_task(&s, project).await).await;
        assert_eq!(orders(&s, action::INSTANCE_CREATE, 0), ["beast"; 4]);
        assert_eq!(orders(&s, action::INSTANCE_DESTROY, 0), ["beast"]);
    }

    #[laravel::test(app = failing_app)]
    async fn any_other_failure_keeps_the_copy_on_its_node(app: Application) {
        let s = pool(&app, 1).await;
        for slug in [
            "generic",
            "refused",
            "slow-boot",
            "timeout",
            "config",
            "setup",
            "unread-seed",
            "unknown-memory",
        ] {
            let (project, _) = project(&s, slug).await;
            let task = todo_task(&s, project).await;
            let op = begin_start(&app, &s, &task).await;
            assert_eq!(op.status, db::Status::Failed, "{slug}: {op:?}");
            assert_eq!(
                op.error_code.as_deref(),
                Some("tasks.instance_operation_failed")
            );
            settle_linux_wakeups(&app).await;
            let shown = show(&s, &task).await;
            assert_eq!(shown["needs_attention"], false, "{slug}: {shown}");
            let copy = task_copy(project, &task).await.unwrap();
            assert_eq!(
                (copy.node.as_str(), copy.status.as_str()),
                ("beast", "failed"),
                "{slug}"
            );
        }
        assert_eq!(orders(&s, action::INSTANCE_CREATE, 0), ["beast"; 8]);
        assert_eq!(orders(&s, action::INSTANCE_DESTROY, 0), [""; 0]);
    }

    #[laravel::test(app = failing_app)]
    async fn a_second_failure_ends_the_start(app: Application) {
        let s = pool(&app, 1).await;
        let (project, _) = project(&s, "everywhere").await;
        let task = todo_task(&s, project).await;
        begin_start(&app, &s, &task).await;
        settle_linux_wakeups(&app).await;
        let copy = wait_task_copy(project, &task).await;
        wait_create_for(&s, copy.id).await;
        settle_linux_wakeups(&app).await;
        let evidence = [
            "node beast (incus.operation_failed",
            "on node shark, failed too",
        ];
        for _ in 0..200 {
            if show(&s, &task).await["needs_attention"] == true {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        needs_attention(&s, &task, &evidence).await;
        crate::extensions::reconcile_runtime("tasks").await;
        settle_linux_wakeups(&app).await;
        assert_eq!(orders(&s, action::INSTANCE_CREATE, 0), ["beast", "shark"]);
        assert_eq!(orders(&s, action::INSTANCE_DESTROY, 0), ["beast"]);
        assert_eq!(awake().await, (0, 0));
    }

    #[laravel::test(app = failing_app)]
    async fn a_pinned_mac_runner_never_moves(app: Application) {
        let s = pool(&app, 1).await;
        mac::branch_from_main().await;
        mac::node(&s, mac::MAC, "macos", true).await;
        let (st, body) = mac::set_project_runner(&s, mac::runner(mac::MAC, "mac-base")).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        let shop = body["data"]["id"].as_i64().unwrap();
        let task = todo_task(&s, shop).await;
        let op = begin_start(&app, &s, &task).await;
        assert_eq!(op.status, db::Status::Failed, "{op:?}");
        settle_linux_wakeups(&app).await;
        assert_eq!(orders(&s, action::INSTANCE_CREATE, 0), [mac::MAC]);
        assert_eq!(task_copy(shop, &task).await.unwrap().node, mac::MAC);
        assert_eq!(
            mac::count("SELECT COUNT(*) FROM task_start_failovers").await,
            0
        );
    }

    /// The start has no node left to wait for, although no slot of the fleet is free.
    async fn ends_without_a_free_slot(app: &Application, full: &Full) {
        settle_linux_wakeups(app).await;
        assert_eq!(awake().await, (1, 1), "no slot was freed");
        let evidence = ["node beast", "No other Linux task node took"];
        needs_attention(&full.s, &full.task, &evidence).await;
        assert!(task_copy(full.failing, &full.task).await.is_none());
        assert_eq!(orders(&full.s, action::INSTANCE_CREATE, 0), ["beast"; 2]);
        // No copy, no reservation: the task can be edited, and the evidence stays.
        let starts = db::sql("SELECT COUNT(*) FROM task_starts WHERE task_id = ?1")
            .unwrap()
            .bind(full.task.as_i64().unwrap())
            .scalar::<i64>()
            .await
            .unwrap();
        assert_eq!(starts, Some(0));
        let kept = "SELECT COUNT(*) FROM task_start_failovers WHERE node = (SELECT id FROM nodes WHERE name = 'beast')";
        assert_eq!(mac::count(kept).await, 1);
        let path = format!("{T}/{}", full.task);
        let edit = Some(json!({"title": "Edited"}));
        let (st, body) = call(&full.s, Method::PATCH, &path, edit).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        needs_attention(&full.s, &full.task, &evidence).await;
    }

    /// A restart cut off the start after core admitted its one other copy, whose create still waits for its node behind
    /// an exclusive converge. The resumed start waits for that create and never records another.
    #[laravel::test(app = failing_app)]
    async fn a_restart_joins_the_other_copys_queued_create(app: Application) {
        let full = full_fleet(&app).await;
        let s = &full.s;
        let id = full.task.as_i64().unwrap();
        let name = db::sql("SELECT name FROM task_start_queue WHERE task_id = ?1")
            .unwrap()
            .bind(id)
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap();
        // What the attempt committed before the restart: its reservation, and with the admission the spent attempt.
        for sql in [
            "INSERT INTO task_instances (task_id, name, start_requested_at)
             SELECT task_id, name, start_requested_at FROM task_start_queue WHERE task_id = ?1",
            "DELETE FROM task_start_queue WHERE task_id = ?1",
            "UPDATE task_start_failovers SET claimed_at = 'now' WHERE task_id = ?1",
        ] {
            db::sql(sql).unwrap().bind(id).statement().await.unwrap();
        }
        sleep(&app, full.held).await;
        let kind = crate::operations::kind::NODE_CONVERGE;
        let mut converge =
            crate::operations::record("shark", kind, json!({"roles": null, "full": false}))
                .await
                .unwrap();
        assert_eq!(converge.status, db::Status::Running);
        let host = app.resolve::<dyn orbit_extension::Host>().await;
        let (copy, create) = host
            .instance_clone(orbit_extension::RestrictedClone {
                project: full.failing,
                name: name.clone(),
                files: Vec::new(),
                runner: None,
                preview: false,
                elsewhere: Some(orbit_extension::Elsewhere {
                    node: "beast".into(),
                    admitted: Arc::new(|| Box::pin(async { Ok(()) })),
                }),
            })
            .await
            .unwrap();
        let create = create.id;
        let queued = db::get_operation(create).await.unwrap().unwrap();
        assert_eq!(queued.status, db::Status::Queued);

        let creates = async || {
            db::sql(
                "SELECT COUNT(*) FROM operations WHERE kind = 'instance.create'
                 AND json_extract(params, '$.instance_id') = ?1",
            )
            .unwrap()
            .bind(copy)
            .scalar::<i64>()
            .await
            .unwrap()
        };
        let clones = || crate::extension_host::clone_calls::of(&name);
        let (before, asked) = (super::super::last_provision().await.id, clones());
        crate::extensions::reconcile_runtime("tasks").await;
        let resumed = super::super::last_provision().await;
        assert_ne!(resumed.id, before, "the restart resumed the start");
        for _ in 0..500 {
            if clones() > asked {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(clones(), asked + 1, "the start asked core again");
        assert_eq!(orders(s, action::INSTANCE_CREATE, 0), ["beast"; 2]);

        converge.status = db::Status::Succeeded;
        converge.finished_at = Some(Utc::now());
        db::finish_operation(&converge).await.unwrap();
        let resumed = host
            .wait_operation(resumed.id, std::time::Duration::from_secs(30))
            .await
            .unwrap();
        // It got its copy, and the task runs on it.
        assert_eq!(
            resumed.status,
            orbit_extension::OperationStatus::Succeeded,
            "{resumed:?}"
        );
        let made = task_copy(full.failing, &full.task).await.unwrap();
        assert_eq!((made.id, made.node.as_str()), (copy, "shark"));
        assert_eq!(made.status, idb::status::ACTIVE);
        assert_eq!(creates().await, Some(1));
        let done = db::get_operation(create).await.unwrap().unwrap();
        assert_eq!(done.status, db::Status::Succeeded);
        assert_eq!(
            orders(s, action::INSTANCE_CREATE, 0),
            ["beast", "beast", "shark"]
        );
    }

    #[laravel::test(app = failing_app)]
    async fn opting_out_the_only_other_node_ends_the_wait_on_a_full_fleet(app: Application) {
        let full = full_fleet(&app).await;
        // A replica of the default's next seed on its way is no loss: every deployment of the default passes through it.
        let next = "2".repeat(40);
        idb::set_seed(full.default, &format!("seed-{next}"), &next, Utc::now())
            .await
            .unwrap();
        orbit_hub_core::extensions::linux_task_capacity_changed()
            .await
            .unwrap();
        settle_linux_wakeups(&app).await;
        let shown = show(&full.s, &full.task).await;
        assert_eq!(shown["start_waiting"]["position"], 1, "{shown}");
        assert_eq!(shown["needs_attention"], false, "{shown}");

        patch_task_settings(&full.s, "shark", json!(false), json!(null)).await;
        ends_without_a_free_slot(&app, &full).await;
    }

    /// A deferred wake goes before queued starts and may take the last slot of the only other node. The start must see
    /// that slot as taken from the claim on, while the copy still reads asleep.
    #[laravel::test(app = failing_app)]
    async fn a_wake_that_holds_the_other_nodes_slot_keeps_the_start_queued(app: Application) {
        let full = full_fleet(&app).await;
        let s = &full.s;
        let agent = Arc::clone(s.bus.agent().unwrap());
        let sleeper = add_active_task_copy(full.failing, full.default, "shark", "sleeper").await;
        idb::set_power(sleeper, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let sleeping = waiting_task(full.failing, sleeper).await;
        settle_linux_wakeups(&app).await;
        db::sql("UPDATE task_instances SET wake_requested_at = 'now' WHERE task_id = ?1")
            .unwrap()
            .bind(sleeping)
            .statement()
            .await
            .unwrap();
        // The copy's sleep Operation still holds it, so its wake claims the slot long before core records it.
        let hold = json!({"instance_id": sleeper});
        let mut hold = crate::operations::record("shark", crate::operations::power::SLEEP, hold)
            .await
            .unwrap();
        agent.hold_kind(action::INSTANCE_WAKE);
        let stays_queued = async || {
            settle_linux_wakeups(&app).await;
            assert_eq!(awake().await, (1, 0), "the copy still reads asleep");
            let shown = show(s, &full.task).await;
            assert_eq!(shown["start_waiting"]["position"], 1, "{shown}");
            assert_eq!(shown["needs_attention"], false, "{shown}");
            assert!(task_copy(full.failing, &full.task).await.is_none());
            assert_eq!(orders(s, action::INSTANCE_CREATE, 0), ["beast"; 2]);
            let claimed = "SELECT COUNT(*) FROM task_start_failovers WHERE claimed_at IS NOT NULL";
            assert_eq!(mac::count(claimed).await, 0, "waiting spends no attempt");
        };
        idb::set_power(full.held, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        stays_queued().await;
        let wakes = "SELECT COUNT(*) FROM operations WHERE kind = 'instance.wake'";
        assert_eq!(mac::count(wakes).await, 0, "claimed, not recorded");

        // Core records the wake and the node carries it out. Free slots on the failed node change nothing either.
        hold.status = db::Status::Succeeded;
        hold.finished_at = Some(Utc::now());
        db::finish_operation(&hold).await.unwrap();
        agent.wait_for_held_receipt().await;
        orbit_hub_core::extensions::linux_task_capacity_changed()
            .await
            .unwrap();
        stays_queued().await;
        assert_eq!(mac::count(wakes).await, 1);

        // The wake fails and gives the slot back: the start hears of it and takes its one other copy there.
        s.bus.release_held();
        let copy = wait_task_copy(full.failing, &full.task).await;
        assert_eq!(copy.node, "shark");
        assert_eq!(wait_create_for(s, copy.id).await["status"], "succeeded");
        assert_eq!(awake().await, (1, 1));
    }

    /// A deferred wake on one node holds back that node only. A start that can use another goes there at once, one that
    /// left its failed node for the reserved one waits for it and stays queued, and a wake the node never answers holds
    /// up no wake or start elsewhere.
    #[laravel::test(app = failing_app)]
    async fn a_deferred_wake_holds_back_its_own_node_only(app: Application) {
        let s = pool(&app, 2).await;
        patch_task_settings(&s, "beast", json!(true), json!(3)).await;
        let (healthy, default) = project(&s, "healthy").await;
        let (failing, _) = project(&s, "pool-gone").await;
        let (fleet, nested) = project(&s, "fleet").await;
        super::nested_fleet_weight::nest(fleet).await;
        let held = add_active_task_copy(healthy, default, "shark", "held-shark").await;
        let sleeper = add_active_task_copy(fleet, nested, "shark", "sleeper-shark").await;
        sleep(&app, sleeper).await;
        let sleeping = waiting_task(fleet, sleeper).await;
        ask_wake(&app, sleeping).await;
        assert_eq!(reserved_nodes().await, ["shark"]);

        // It fails on beast. Shark is healthy, so the failed copy goes, and shark's free slot is not for it.
        let moved = todo_task(&s, failing).await;
        begin_start(&app, &s, &moved).await;
        settle_linux_wakeups(&app).await;
        queued_at(&s, failing, &moved, 1).await;
        assert_eq!(show(&s, &moved).await["needs_attention"], false);
        assert_eq!(orders(&s, action::INSTANCE_CREATE, 0), ["beast"]);
        assert!(task_copy(failing, &moved).await.is_none());

        // Beast takes the younger start.
        let other = todo_task(&s, healthy).await;
        begin_start(&app, &s, &other).await;
        settle_linux_wakeups(&app).await;
        let copy = wait_task_copy(healthy, &other).await;
        assert_eq!(copy.node, "beast");
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");

        // Shark's wake gets its slots, and shark never answers. Beast's own wake still goes out.
        let agent = Arc::clone(s.bus.agent().unwrap());
        agent.hold_kind(action::INSTANCE_WAKE);
        sleep(&app, held).await;
        agent.wait_for_held_receipt().await;
        assert_eq!(wake_waiting(&s, sleeping).await, Value::Null);
        assert_eq!(reserved_nodes().await, [""; 0]);
        let parked = add_active_task_copy(healthy, default, "beast", "sleeper-beast").await;
        sleep(&app, parked).await;
        let parked = waiting_task(healthy, parked).await;
        ask_wake(&app, parked).await;
        for _ in 0..500 {
            if agent.pending_count() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(orders(&s, action::INSTANCE_WAKE, 0), ["shark", "beast"]);
        // So does a start there, into the last slot.
        let last = todo_task(&s, healthy).await;
        begin_start(&app, &s, &last).await;
        settle_linux_wakeups(&app).await;
        let copy = wait_task_copy(healthy, &last).await;
        assert_eq!(copy.node, "beast");
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        queued_at(&s, failing, &moved, 1).await;

        // The wake fails once and gives both slots back: the start that left beast takes one of them.
        s.bus.release_held();
        let copy = wait_task_copy(failing, &moved).await;
        assert_eq!(copy.node, "shark");
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        assert_eq!(orders(&s, action::INSTANCE_WAKE, 0), ["shark", "beast"]);
    }

    /// The cancel of a queued retry waits for its node to remove the failed copy, and holds the task meanwhile. A start
    /// for another node goes on, and the copy that goes away is never created again.
    #[laravel::test(app = failing_app)]
    async fn a_cancel_that_waits_for_its_node_holds_up_no_start_elsewhere(app: Application) {
        let s = pool(&app, 2).await;
        let (healthy, default) = project(&s, "healthy").await;
        let generic = create_project(&s, "generic").await;
        add_default(generic, "beast").await;
        let elsewhere = create_project(&s, "elsewhere").await;
        add_default(elsewhere, "shark").await;
        let (fleet, nested) = project(&s, "fleet").await;
        super::nested_fleet_weight::nest(fleet).await;

        let retry = todo_task(&s, generic).await;
        begin_start(&app, &s, &retry).await;
        let copy = task_copy(generic, &retry).await.unwrap();
        assert_eq!(
            (copy.node.as_str(), copy.status.as_str()),
            ("beast", "failed")
        );
        add_active_task_copy(healthy, default, "beast", "holder").await;
        let sleeper = add_active_task_copy(fleet, nested, "beast", "sleeper").await;
        sleep(&app, sleeper).await;
        ask_wake(&app, waiting_task(fleet, sleeper).await).await;
        begin_start(&app, &s, &retry).await;
        settle_linux_wakeups(&app).await;
        queued_at(&s, generic, &retry, 1).await;
        assert_eq!(orders(&s, action::INSTANCE_CREATE, 0), ["beast"]);

        let agent = Arc::clone(s.bus.agent().unwrap());
        agent.hold_kind(action::INSTANCE_DESTROY);
        let path = format!("{T}/{retry}/cancel");
        let (st, body) = call(&s, Method::POST, &path, None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        agent.wait_for_held_receipt().await;
        let other = todo_task(&s, elsewhere).await;
        begin_start(&app, &s, &other).await;
        let admitted = wait_task_copy(elsewhere, &other).await;
        assert_eq!(admitted.node, "shark");
        assert_eq!(
            wait_create_for(&s, admitted.id).await["status"],
            "succeeded"
        );
        assert_eq!(agent.pending_count(), 1, "the destroy still waits");
        assert_eq!(show(&s, &retry).await["status"], "todo");

        s.bus.release_held();
        lifecycle_done(&app, &body["data"], "tasks.cancel").await;
        settle_linux_wakeups(&app).await;
        assert_eq!(show(&s, &retry).await["status"], "cancelled");
        assert!(task_copy(generic, &retry).await.is_none());
        assert_eq!(orders(&s, action::INSTANCE_CREATE, 0), ["beast", "shark"]);
    }

    /// Taking a broken replica node out of task placement leaves the default's node as the only one that takes copies.
    /// A copy still pinned to the replica node has it as its other node, while it is healthy.
    #[laravel::test(app = failing_app)]
    async fn a_copy_pinned_to_an_opted_out_replica_moves_to_the_defaults_node(app: Application) {
        let s = pool(&app, 1).await;
        patch_task_settings(&s, "beast", json!(null), json!(null)).await;
        let (project, _) = project(&s, "shark-gone").await;
        let task = todo_task(&s, project).await;
        let evidence = ["node shark", "No other healthy Linux task node"];
        let stops = async || {
            let op = begin_start(&app, &s, &task).await;
            assert_eq!(op.status, db::Status::Failed, "{op:?}");
            settle_linux_wakeups(&app).await;
            needs_attention(&s, &task, &evidence).await;
            let copy = task_copy(project, &task).await.unwrap();
            assert_eq!(
                (copy.node.as_str(), copy.status.as_str()),
                ("shark", "failed")
            );
        };
        // Only shark opted in.
        stops().await;
        // Now nobody did, but the default's node is away.
        patch_task_settings(&s, "shark", json!(false), json!(null)).await;
        s.presence.forget("beast");
        stops().await;

        crate::presence::test_seen("beast", "0.1.0", Utc::now())
            .await
            .unwrap();
        let op = begin_start(&app, &s, &task).await;
        assert_eq!(op.status, db::Status::Succeeded, "{op:?}");
        settle_linux_wakeups(&app).await;
        let copy = wait_task_copy(project, &task).await;
        assert_eq!(copy.node, "beast");
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        assert_eq!(
            orders(&s, action::INSTANCE_CREATE, 0),
            ["shark", "shark", "shark", "beast"]
        );
        assert_eq!(orders(&s, action::INSTANCE_DESTROY, 0), ["shark"]);
        assert_eq!(awake().await, (1, 0));
    }

    #[laravel::test(app = failing_app)]
    async fn a_disconnect_of_the_only_other_node_ends_the_wait_on_a_full_fleet(app: Application) {
        let full = full_fleet(&app).await;
        crate::presence::test_go_offline(&full.s, "shark", Utc::now()).await;
        ends_without_a_free_slot(&app, &full).await;
    }

    #[laravel::test(app = failing_app)]
    async fn disabling_the_only_other_replica_ends_the_wait_on_a_full_fleet(app: Application) {
        let full = full_fleet(&app).await;
        let (st, body) = call(
            &full.s,
            Method::POST,
            &format!("/api/v1/instances/{}/replicas", full.default),
            Some(json!({"destination": "shark", "enabled": false})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        ends_without_a_free_slot(&app, &full).await;
    }

    /// A deployment of the default queues behind the copy that fails. It says nothing about other nodes: with none, the
    /// failed copy stays and the task needs attention at once.
    #[laravel::test(app = failing_app)]
    async fn a_queued_seed_refresh_on_one_node_keeps_the_failed_copy(app: Application) {
        let (s, _) = ready(&app).await;
        add_linux_node(&s, "beast", "10.44.0.5", Some("192.168.42.10"), true).await;
        patch_task_settings(&s, "beast", json!(true), json!(1)).await;
        let project = create_project(&s, "pool-gone").await;
        let default = add_default(project, "beast").await;
        let agent = Arc::clone(s.bus.agent().unwrap());
        agent.hold_kind(action::INSTANCE_CREATE);
        let task = todo_task(&s, project).await;
        let (st, body) = call(&s, Method::POST, &format!("{T}/{task}/start"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        agent.wait_for_held_receipt().await;
        let deploy = format!("/api/v1/instances/{default}/deploy");
        let (st, deploy) = call(&s, Method::POST, &deploy, None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{deploy}");
        assert_eq!(deploy["data"]["status"], "queued", "{deploy}");

        s.bus.release_held();
        let done = lifecycle_done(&app, &body["data"], "tasks.provision").await;
        assert_eq!(done.status, orbit_extension::OperationStatus::Failed);
        needs_attention(&s, &task, &["No other healthy Linux task node"]).await;
        let copy = task_copy(project, &task).await.unwrap();
        assert_eq!(copy.status, idb::status::FAILED);
        assert_eq!(orders(&s, action::INSTANCE_DESTROY, 0), [""; 0]);
    }

    /// `task` waits in the queue at `position` with no running copy and no spent attempt.
    async fn queued_at(s: &TestState, project: i64, task: &Value, position: i64) {
        let mut shown = show(s, task).await;
        for _ in 0..200 {
            if shown["start_waiting"]["position"] == position {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            shown = show(s, task).await;
        }
        assert_eq!(shown["start_waiting"]["position"], position, "{shown}");
        let copy = task_copy(project, task).await;
        assert!(copy.is_none_or(|copy| copy.status == idb::status::FAILED));
        let claimed = "SELECT COUNT(*) FROM task_start_failovers WHERE claimed_at IS NOT NULL";
        assert_eq!(mac::count(claimed).await, 0, "waiting spends no attempt");
    }

    async fn sleep(app: &Application, copy: i64) {
        idb::set_power(copy, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        settle_linux_wakeups(app).await;
    }

    /// A default's node that no setting opts in serves its own Projects also while another node of the fleet opted in.
    /// An ordinary start that waits for it goes before a younger start that left a failed node.
    #[laravel::test(app = failing_app)]
    async fn an_older_start_takes_the_defaults_node_before_a_younger_failover(app: Application) {
        let s = pool(&app, 1).await;
        patch_task_settings(&s, "beast", json!(null), json!(1)).await;
        add_linux_node(&s, "dune", "10.44.0.7", None, true).await;
        patch_task_settings(&s, "dune", json!(true), json!(1)).await;
        let unrelated = create_project(&s, "unrelated").await;
        let unrelated_default = add_default(unrelated, "dune").await;
        let (ordinary, ordinary_default) = {
            let project = create_project(&s, "ordinary").await;
            (project, add_default(project, "beast").await)
        };
        let (failing, _) = project(&s, "shark-gone").await;

        // The failed copy is pinned to shark, which then opts out.
        let younger = todo_task(&s, failing).await;
        begin_start(&app, &s, &younger).await;
        settle_linux_wakeups(&app).await;
        assert_eq!(task_copy(failing, &younger).await.unwrap().node, "shark");
        patch_task_settings(&s, "shark", json!(false), json!(null)).await;

        let held = add_active_task_copy(ordinary, ordinary_default, "beast", "held-beast").await;
        let older = todo_task(&s, ordinary).await;
        begin_start(&app, &s, &older).await;
        begin_start(&app, &s, &younger).await;
        settle_linux_wakeups(&app).await;
        queued_at(&s, ordinary, &older, 1).await;
        queued_at(&s, failing, &younger, 2).await;
        assert!(
            task_copy(failing, &younger).await.is_none(),
            "it left shark"
        );

        // No opted-in node has a free slot when beast gets one.
        add_active_task_copy(unrelated, unrelated_default, "dune", "held-dune").await;
        sleep(&app, held).await;
        let copy = wait_task_copy(ordinary, &older).await;
        assert_eq!(copy.node, "beast");
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        settle_linux_wakeups(&app).await;
        queued_at(&s, failing, &younger, 1).await;

        sleep(&app, copy.id).await;
        assert_eq!(wait_task_copy(failing, &younger).await.node, "beast");
    }

    /// Two deferred wakes take the only slot of each node. When beast's wake fails, its slot is no reason to admit a
    /// start that can use shark only, whose slot the other wake still holds.
    #[laravel::test(app = failing_app)]
    async fn a_failed_wake_admits_no_start_onto_a_node_another_wake_holds(app: Application) {
        let s = pool(&app, 1).await;
        let healthy = create_project(&s, "healthy").await;
        let default = add_default(healthy, "shark").await;
        let generic = create_project(&s, "generic").await;
        add_default(generic, "shark").await;
        // A start whose failed copy stays pinned to shark.
        let pinned = todo_task(&s, generic).await;
        begin_start(&app, &s, &pinned).await;
        settle_linux_wakeups(&app).await;
        assert_eq!(task_copy(generic, &pinned).await.unwrap().node, "shark");

        let mut held = Vec::new();
        for node in ["beast", "shark"] {
            let sleeper = format!("sleeper-{node}");
            let sleeper = add_active_task_copy(healthy, default, node, &sleeper).await;
            idb::set_power(sleeper, idb::power::ASLEEP, Utc::now())
                .await
                .unwrap();
            let sleeping = waiting_task(healthy, sleeper).await;
            held.push(add_active_task_copy(healthy, default, node, &format!("held-{node}")).await);
            settle_linux_wakeups(&app).await;
            db::sql("UPDATE task_instances SET wake_requested_at = 'now' WHERE task_id = ?1")
                .unwrap()
                .bind(sleeping)
                .statement()
                .await
                .unwrap();
        }
        let ordinary = todo_task(&s, healthy).await;
        begin_start(&app, &s, &ordinary).await;
        begin_start(&app, &s, &pinned).await;
        settle_linux_wakeups(&app).await;
        let creates = orders(&s, action::INSTANCE_CREATE, 0);

        // Both wakes claim the slots that get free. Shark's receipt stays out; beast's comes and fails its wake.
        let agent = Arc::clone(s.bus.agent().unwrap());
        agent.hold_kind(action::INSTANCE_WAKE);
        for (n, held) in held.into_iter().rev().enumerate() {
            sleep(&app, held).await;
            for _ in 0..500 {
                if agent.pending_count() > n {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(agent.pending_count(), n + 1);
        }
        assert_eq!(
            orders(&s, action::INSTANCE_CREATE, 0),
            creates,
            "both slots are taken"
        );
        let runs = agent.runs();
        let beast = |run: &&Run| run.kind == action::INSTANCE_WAKE && run.node == "beast";
        assert!(s.bus.release_order(&runs.iter().find(beast).unwrap().order));
        let failed =
            "SELECT COUNT(*) FROM operations WHERE kind = 'tasks.wake' AND status = 'failed'";
        for _ in 0..500 {
            if mac::count(failed).await == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(mac::count(failed).await, 1, "beast's wake failed");
        assert_eq!(orders(&s, action::INSTANCE_WAKE, 0), ["shark", "beast"]);
        settle_linux_wakeups(&app).await;
        orbit_hub_core::extensions::linux_task_capacity_changed()
            .await
            .unwrap();
        settle_linux_wakeups(&app).await;
        assert_eq!(awake().await, (0, 0), "shark's copy still reads asleep");
        queued_at(&s, healthy, &ordinary, 1).await;
        queued_at(&s, generic, &pinned, 2).await;
        assert_eq!(show(&s, &ordinary).await["needs_attention"], false);
        assert_eq!(orders(&s, action::INSTANCE_CREATE, 0), creates);

        // Shark's wake fails too, so the older of the two starts takes its slot.
        s.bus.release_held();
        let copy = wait_task_copy(healthy, &ordinary).await;
        assert_eq!(copy.node, "shark");
        assert_eq!(wait_create_for(&s, copy.id).await["status"], "succeeded");
        settle_linux_wakeups(&app).await;
        assert_eq!(awake().await, (0, 1));
        queued_at(&s, generic, &pinned, 1).await;
    }
}
