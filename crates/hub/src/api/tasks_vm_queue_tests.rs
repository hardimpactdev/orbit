//! The shared VM queue of macOS task starts: `max_concurrent_vms` slots per node, a FIFO queue when none is free, and the
//! event-driven wakes (a cancel, a failed clone, a raised cap, a Hub start) that start the oldest queued start. No
//! timer retries a start, so each test sends the event and waits for the queue to settle.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use axum::http::{Method, StatusCode};
use laravel::Application;
use orbit_proto::{
    ActionError, action,
    instance::{INSTANCE_ROLLBACK_DESTROY_FAILED, INSTANCE_VM_LIMIT_REACHED},
};
use serde_json::{Value, json};

use super::runner::{
    MAC, branch_from_main, count, created, creates, node, runner, set_project_runner, start, todo,
    vm_made,
};
use super::{T, lifecycle_done, ready, reserved, show};
use crate::api::tests::{TestState, call};
use crate::bus::{Bus, fake::Agent};
use crate::db;

/// The macOS node answers each template as its name says: `mac-base` clones, `mac-fail` fails the clone and
/// `mac-limit` answers the host's own VM limit.
fn answering(state: &mut crate::AppState) {
    let agent = Agent::new_with_node(|node, kind, params| match kind {
        action::INSTANCE_CREATE => match params["vm_template"]["name"].as_str() {
            Some("retry") if node == "studio" => {
                Err(ActionError::coded("instance.clone_failed", "clone failed"))
            }
            Some("ports") if node == MAC => {
                Err(ActionError::coded(INSTANCE_VM_LIMIT_REACHED, "full"))
            }
            Some("mac-fail") => Err(ActionError::coded("instance.clone_failed", "clone failed")),
            Some("spill") if node == "studio" => {
                Err(ActionError::coded(INSTANCE_VM_LIMIT_REACHED, "full"))
            }
            Some("mac-limit") => Err(ActionError::coded(
                INSTANCE_VM_LIMIT_REACHED,
                "the host is at its virtual machine limit",
            )),
            _ => Ok(vm_made(params)),
        },
        _ => Ok(json!({})),
    });
    state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
}

fn mac_app() -> Application {
    crate::app::testing_with(answering)
}

/// A macOS node whose guest checkout fails after the VM started, and whose rollback destroy fails too: the VM may
/// still run.
fn stuck_app() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, _| match kind {
            action::INSTANCE_CREATE => Err(ActionError::from_parts(
                "checkout failed".into(),
                None,
                Some("checkout".into()),
            )),
            action::INSTANCE_DESTROY => {
                Err(ActionError::from_parts("VM still there".into(), None, None))
            }
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// A macOS node whose first clone and first rollback destroy fail, as in [`stuck_app`]; once an operator recovers, later
/// destroys and clones succeed.
fn recovering_app() -> Application {
    crate::app::testing_with(|state| {
        let created = Arc::new(AtomicBool::new(false));
        let destroyed = Arc::new(AtomicBool::new(false));
        let agent = Agent::new(move |kind, params| match kind {
            action::INSTANCE_CREATE if !created.swap(true, Ordering::SeqCst) => Err(
                ActionError::from_parts("checkout failed".into(), None, Some("checkout".into())),
            ),
            action::INSTANCE_CREATE => Ok(vm_made(params)),
            action::INSTANCE_DESTROY if !destroyed.swap(true, Ordering::SeqCst) => {
                Err(ActionError::from_parts("VM still there".into(), None, None))
            }
            action::INSTANCE_DESTROY => Ok(json!({"removed": true, "phases": {
                "tasks": {"state": "done", "seconds": 0.0, "ms": 3},
            }})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// A Hub with the macOS node `nick` and a Project whose runner is `mac-base` on it.
async fn fixture(app: &Application) -> (TestState, i64) {
    let (s, project) = ready(app).await;
    branch_from_main().await;
    node(&s, MAC, "macos", true).await;
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (s, project)
}

async fn set_cap(s: &TestState, cap: Value) -> (StatusCode, Value) {
    call(
        s,
        Method::PATCH,
        &format!("/api/v1/nodes/{MAC}/settings"),
        Some(json!({"max_concurrent_vms": cap})),
    )
    .await
}

/// Starts the task and waits for its `tasks.provision` Operation to end.
async fn begin(app: &Application, s: &TestState, task: &Value) -> db::Operation {
    let (status, body) = start(s, task).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(app, &body["data"], "tasks.provision").await;
    db::get_operation(done.id).await.unwrap().unwrap()
}

/// A task whose clone is already running on the host and holds one of its slots. The test Hub has no NATS server,
/// so a clone it admits never finishes provisioning (the AI Router guard write waits); this is the state a finished
/// start leaves.
async fn running(s: &TestState, task: &Value, instance: i64) {
    let id = task["id"].as_i64().unwrap();
    db::sql(
        "INSERT INTO task_instances (task_id, name, instance_id, host, queued_at, slot_taken_at)
         VALUES (?1, 'task-seeded-' || ?1, ?2, (SELECT id FROM nodes WHERE name = 'nick'), '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .unwrap()
    .bind(id)
    .bind(instance)
    .statement()
    .await
    .unwrap();
    db::sql(
        "UPDATE tasks SET status = 'running', started_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
    )
    .unwrap()
    .bind(id)
    .statement()
    .await
    .unwrap();
    assert_eq!(show(s, &task["id"]).await["status"], "running");
}

/// Cancels the task and waits for its Operation; the release it commits wakes the host's queue.
async fn cancel(app: &Application, s: &TestState, task: &Value) {
    let (status, body) = call(s, Method::POST, &format!("{T}/{}/cancel", task["id"]), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(app, &body["data"], "tasks.cancel").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    crate::extensions::settle_background().await;
}

/// The queue is waiting: the task is `todo`, shows the VM-limit wait at `position` and holds no VM.
async fn queued_at(s: &TestState, task: &Value, position: i64) {
    let shown = show(s, &task["id"]).await;
    assert_eq!(shown["status"], "todo", "{shown}");
    assert_eq!(
        shown["hub"]["available_actions"],
        json!(["start", "cancel"])
    );
    assert_eq!(shown["needs_attention"], false, "{shown}");
    assert_eq!(shown["instance_id"], Value::Null, "{shown}");
    assert_eq!(
        shown["start_waiting"]["code"], INSTANCE_VM_LIMIT_REACHED,
        "{shown}"
    );
    assert_eq!(shown["start_waiting"]["position"], position, "{shown}");
}

/// Waits for the `n`th (0-based) `tasks.provision` Operation to end. A drain starts its Operations oldest start first, so
/// the order names them.
async fn provision_ended(app: &Application, n: i64) {
    let id = db::sql(
        "SELECT id FROM operations WHERE kind = 'tasks.provision' ORDER BY rowid LIMIT 1 OFFSET ?1",
    )
    .unwrap()
    .bind(n)
    .scalar::<String>()
    .await
    .unwrap()
    .unwrap();
    app.resolve::<dyn orbit_extension::Host>()
        .await
        .wait_operation(id.parse().unwrap(), std::time::Duration::from_secs(10))
        .await
        .unwrap();
}

async fn slots() -> i64 {
    count("SELECT COUNT(*) FROM task_instances WHERE slot_taken_at IS NOT NULL").await
}

/// The reserved name the `n`th `instance.create` order (0-based) asked for.
fn ordered(s: &TestState, n: usize) -> String {
    creates(s)[n].params["instance_name"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[laravel::test(app = mac_app)]
async fn tasks_queue_fifo_and_each_release_wakes_the_oldest(app: Application) {
    let (s, project) = fixture(&app).await;
    let [t1, t2, third, t4, t5] = [
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
    ];

    // The default cap is two: two running clones hold the host's two slots.
    running(&s, &t1, 9001).await;
    running(&s, &t2, 9002).await;
    assert_eq!(slots().await, 2);

    // The next starts wait, each Operation succeeding with the wait, and queue in the order they asked.
    for (task, position) in [(&third, 1), (&t4, 2), (&t5, 3)] {
        let record = begin(&app, &s, task).await;
        assert_eq!(record.status, db::Status::Succeeded, "{record:?}");
        assert_eq!(
            record.result.as_ref().unwrap()["waiting"]["code"],
            INSTANCE_VM_LIMIT_REACHED
        );
        queued_at(&s, task, position).await;
        assert_eq!(reserved(&task["id"]).await, None);
    }
    assert!(creates(&s).is_empty());
    assert_eq!(slots().await, 2);

    // A cancel frees a slot once the VM is gone, and wakes the host's queue: the oldest queued start asks for its copy.
    cancel(&app, &s, &t1).await;
    created(&s, 1).await;
    assert_eq!(Some(ordered(&s, 0)), reserved(&third["id"]).await);
    queued_at(&s, &t4, 1).await;
    queued_at(&s, &t5, 2).await;
    assert_eq!(slots().await, 2);

    // The next release starts the next in line; a queued start cancelled meanwhile holds no slot and wakes no one.
    cancel(&app, &s, &t2).await;
    created(&s, 2).await;
    assert_eq!(Some(ordered(&s, 1)), reserved(&t4["id"]).await);
    cancel(&app, &s, &t5).await;
    crate::extensions::settle_background().await;
    assert_eq!(creates(&s).len(), 2);
    assert_eq!(reserved(&t5["id"]).await, None);
    assert_eq!(show(&s, &t5["id"]).await["status"], "cancelled");
    // Two clones hold the two slots, and the three ended tasks left nothing behind.
    assert_eq!(slots().await, 2);
    assert_eq!(count("SELECT COUNT(*) FROM task_instances").await, 2);
}

#[laravel::test(app = mac_app)]
async fn tasks_a_failed_clone_frees_its_slot_and_wakes_the_oldest_waiter(app: Application) {
    let (s, project) = fixture(&app).await;
    let (status, body) = set_cap(&s, json!(1)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["settings"]["max_concurrent_vms"], 1);
    let failing = todo(&s, project, json!({"runner": runner(MAC, "mac-fail")})).await;
    let waiting = todo(&s, project, json!({})).await;

    // The failing clone holds the only slot while its order is out; the next start queues behind it.
    let agent = Arc::clone(s.bus.agent().unwrap());
    agent.hold_kind(action::INSTANCE_CREATE);
    let (status, body) = start(&s, &failing).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    agent.wait_for_held_receipt().await;
    let record = begin(&app, &s, &waiting).await;
    assert_eq!(record.status, db::Status::Succeeded, "{record:?}");
    queued_at(&s, &waiting, 1).await;

    // The clone fails: the slot comes back, the start is not retried, and the oldest waiter runs.
    s.bus.release_held();
    let done = lifecycle_done(&app, &body["data"], "tasks.provision").await;
    assert_eq!(done.status, orbit_extension::OperationStatus::Failed);
    crate::extensions::settle_background().await;
    created(&s, 2).await;
    assert_eq!(Some(ordered(&s, 1)), reserved(&waiting["id"]).await);
    let failed = show(&s, &failing["id"]).await;
    assert_eq!(failed["status"], "todo");
    assert_eq!(failed["start_waiting"], Value::Null);
    assert_eq!(slots().await, 1);
    assert_eq!(creates(&s).len(), 2);
}

#[laravel::test(app = mac_app)]
async fn tasks_a_host_at_its_own_vm_limit_requeues_at_the_original_place(app: Application) {
    let (s, project) = fixture(&app).await;
    let limited = todo(&s, project, json!({"runner": runner(MAC, "mac-limit")})).await;
    let later = todo(&s, project, json!({})).await;

    // A VM Orbit does not track filled the host: the clone is refused, the slot returns and the start waits, with no
    // retry timer and no attention flag.
    let record = begin(&app, &s, &limited).await;
    assert_eq!(record.status, db::Status::Succeeded, "{record:?}");
    assert_eq!(
        record.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_VM_LIMIT_REACHED
    );
    queued_at(&s, &limited, 1).await;
    assert_eq!(slots().await, 0);
    let place = |task: Value| async move {
        db::sql("SELECT queued_at FROM task_starts WHERE task_id = ?1")
            .unwrap()
            .bind(task["id"].as_i64().unwrap())
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap()
    };
    let original = place(limited.clone()).await;

    // A later start queues behind the older one and schedules a drain of the free slots.
    let record = begin(&app, &s, &later).await;
    assert_eq!(record.status, db::Status::Succeeded, "{record:?}");
    assert_eq!(
        record.result.unwrap()["waiting"]["code"],
        INSTANCE_VM_LIMIT_REACHED
    );
    created(&s, 3).await;
    // Operations 2 and 3 are the FIFO drain: the limited start (ended, requeued) and the later one. The drain gives
    // out slots oldest first, and both starts then run at once, so their create orders may go out in either order.
    provision_ended(&app, 2).await;
    let drained: Vec<_> = creates(&s)[1..]
        .iter()
        .map(|create| {
            (
                create.params["instance_name"].as_str().unwrap().to_owned(),
                create.params["vm_template"]["name"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        })
        .collect();
    for (task, expected) in [(&limited, "mac-limit"), (&later, "mac-base")] {
        let name = reserved(&task["id"]).await.unwrap();
        let sent: Vec<_> = drained
            .iter()
            .filter(|(sent, _)| *sent == name)
            .map(|(_, template)| template.as_str())
            .collect();
        assert_eq!(sent, [expected], "{name}");
    }
    assert_eq!(place(limited.clone()).await, original);
    queued_at(&s, &limited, 1).await;
    assert_eq!(slots().await, 1);

    // The Hub starting drains every host's queue once, so a wake a restart lost still runs.
    orbit_hub_core::extensions::reconcile_enabled_runtimes().await;
    created(&s, 4).await;
    provision_ended(&app, 4).await;
    queued_at(&s, &limited, 1).await;
}

#[laravel::test(app = mac_app)]
async fn tasks_a_changed_cap_keeps_running_clones_and_a_raise_wakes_the_queue(app: Application) {
    let (s, project) = fixture(&app).await;
    assert_eq!(set_cap(&s, json!(1)).await.0, StatusCode::OK);
    let [t1, t2, third] = [
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
        todo(&s, project, json!({})).await,
    ];
    running(&s, &t1, 9001).await;
    begin(&app, &s, &t2).await;
    queued_at(&s, &t2, 1).await;
    assert!(creates(&s).is_empty());

    // A raise starts the queued start at once, with no release.
    assert_eq!(set_cap(&s, json!(2)).await.0, StatusCode::OK);
    created(&s, 1).await;
    assert_eq!(Some(ordered(&s, 0)), reserved(&t2["id"]).await);
    assert_eq!(slots().await, 2);

    // A lower cap stops no VM and an unchanged one sends nothing; new starts see the lower cap.
    assert_eq!(set_cap(&s, json!(1)).await.0, StatusCode::OK);
    let (status, body) = set_cap(&s, json!(1)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["meta"]["skipped"], "node.unchanged");
    assert_eq!(show(&s, &t1["id"]).await["status"], "running");
    assert_eq!(slots().await, 2);
    begin(&app, &s, &third).await;
    queued_at(&s, &third, 1).await;

    // The release leaves the host at its cap of one, held by the second clone: the queue holds.
    cancel(&app, &s, &t1).await;
    assert_eq!(creates(&s).len(), 1);
    queued_at(&s, &third, 1).await;
    assert_eq!(slots().await, 1);
}

/// A clone whose rollback could not destroy its VM keeps the slot held and wakes no one: the VM may still run, so the
/// queued start waits for a destroy that succeeds.
#[laravel::test(app = stuck_app)]
async fn tasks_a_failed_rollback_destroy_keeps_the_slot_held(app: Application) {
    let (s, project) = fixture(&app).await;
    let (status, body) = set_cap(&s, json!(1)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stuck = todo(&s, project, json!({})).await;
    let waiting = todo(&s, project, json!({})).await;

    let (status, body) = start(&s, &stuck).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.provision").await;
    assert_eq!(done.status, orbit_extension::OperationStatus::Failed);
    let record = db::get_operation(done.id).await.unwrap().unwrap();
    assert_eq!(
        record.error_code.as_deref(),
        Some(INSTANCE_ROLLBACK_DESTROY_FAILED),
        "{record:?}"
    );
    let runs = s.bus.agent().unwrap().runs();
    assert!(
        runs.iter().any(|run| run.kind == action::INSTANCE_DESTROY),
        "the rollback tried to destroy the VM: {runs:?}"
    );

    // The slot stays held, so the next start queues instead of cloning beside a VM that may still run.
    assert_eq!(slots().await, 1);
    let record = begin(&app, &s, &waiting).await;
    assert_eq!(record.status, db::Status::Succeeded, "{record:?}");
    assert_eq!(
        record.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_VM_LIMIT_REACHED
    );
    crate::extensions::settle_background().await;
    assert_eq!(slots().await, 1);
    assert_eq!(creates(&s).len(), 1);
    let failed = show(&s, &stuck["id"]).await;
    assert_eq!(failed["status"], "todo");
    assert_eq!(failed["start_waiting"], Value::Null);
}

/// A standalone `instance:destroy` that removes the leaked VM of a failed rollback releases the slot it held and wakes
/// the host's queue, so the queued start takes the slot and clones.
#[laravel::test(app = recovering_app)]
async fn tasks_a_standalone_destroy_of_a_leaked_vm_releases_its_slot_and_wakes_the_queue(
    app: Application,
) {
    let (s, project) = fixture(&app).await;
    let (status, body) = set_cap(&s, json!(1)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stuck = todo(&s, project, json!({})).await;
    let waiting = todo(&s, project, json!({})).await;

    let (status, body) = start(&s, &stuck).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "tasks.provision").await;
    let record = db::get_operation(done.id).await.unwrap().unwrap();
    assert_eq!(
        record.error_code.as_deref(),
        Some(INSTANCE_ROLLBACK_DESTROY_FAILED),
        "{record:?}"
    );
    let record = begin(&app, &s, &waiting).await;
    assert_eq!(
        record.result.as_ref().unwrap()["waiting"]["code"],
        INSTANCE_VM_LIMIT_REACHED
    );
    crate::extensions::settle_background().await;
    assert_eq!(slots().await, 1);
    assert_eq!(creates(&s).len(), 1);

    // The operator destroys the failed Instance the rollback left behind.
    let leaked = db::sql("SELECT id FROM instances WHERE name = ?1")
        .unwrap()
        .bind(ordered(&s, 0))
        .scalar::<i64>()
        .await
        .unwrap()
        .expect("the failed Instance stays for recovery");
    let (status, body) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/instances/{leaked}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "instance.destroy").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    // An extension's teardown never takes the name of an agent's phase.
    let result = db::get_operation(done.id)
        .await
        .unwrap()
        .unwrap()
        .result
        .unwrap();
    assert_eq!(result["removed"], true);
    assert_eq!(result["phases"]["tasks"]["ms"], 3, "{result}");
    assert_eq!(
        result["phases"]["extension:tasks"]["state"], "done",
        "{result}"
    );
    assert!(
        result["phases"]["extension:tasks"]["ms"].is_u64(),
        "{result}"
    );

    // The leaked slot went with the VM; the queued start took the free slot and asked for its clone.
    created(&s, 2).await;
    assert_eq!(Some(ordered(&s, 1)), reserved(&waiting["id"]).await);
    assert_eq!(slots().await, 1);
    let held: i64 = db::sql(
        "SELECT COUNT(*) FROM task_instances WHERE task_id = ?1 AND slot_taken_at IS NOT NULL",
    )
    .unwrap()
    .bind(waiting["id"].as_i64().unwrap())
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    assert_eq!(held, 1);
}

async fn report(s: &TestState, node: &str, templates: &[&str]) {
    let now = chrono::Utc::now();
    let state = serde_json::from_value(json!({
        "node": node, "observed_at": now, "roles": {}, "tools": {}, "settings": "s",
        "vm_templates": templates
    }))
    .unwrap();
    crate::presence::test_report(s, state, now).await.unwrap();
    crate::extensions::settle_background().await;
}

async fn pool(app: &Application) -> (TestState, i64) {
    let (s, project) = fixture(app).await;
    node(&s, "studio", "macos", true).await;
    for (name, priority) in [(MAC, 0), ("studio", 10)] {
        let (status, body) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/nodes/{name}/settings"),
            Some(json!({"task_instances":true, "task_priority":priority})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        report(&s, name, &["base", "spill", "mac-limit", "retry", "ports"]).await;
    }
    let (status, body) = set_project_runner(&s, json!({"vm_template":"base"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (s, project)
}

/// The first wake takes studio's last slot. The next wake is pinned there
/// too, so the oldest queued start must be sent to nick.
#[laravel::test(app = mac_app)]
async fn mac_wakes_precede_starts_without_blocking_a_free_mac(app: Application) {
    let (s, project) = pool(&app).await;
    for name in [MAC, "studio"] {
        let (status, body) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/nodes/{name}/settings"),
            Some(json!({"max_concurrent_vms":1})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (first, _) = super::mac_binding(&s, project, "studio", "asleep").await;
    let (second, _) = super::mac_binding(&s, project, "studio", "asleep").await;
    let queued = todo(&s, project, json!({})).await;
    crate::extensions::settle_background().await;
    db::sql("UPDATE task_instances SET wake_requested_at = '2026-01-01T00:00:00Z' WHERE host = (SELECT id FROM nodes WHERE name = 'studio')")
        .unwrap().statement().await.unwrap();
    db::sql(
        "INSERT INTO task_instances (task_id,name,queued_at,start_requested_at,waiting_code)
        VALUES (?1,'task-queued',?2,?2,?3)",
    )
    .unwrap()
    .bind(queued["id"].as_i64().unwrap())
    .bind("2026-01-01T00:00:00Z")
    .bind(INSTANCE_VM_LIMIT_REACHED)
    .statement()
    .await
    .unwrap();
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::INSTANCE_WAKE_TASK);
    orbit_hub_core::extensions::vm_capacity_raised("studio")
        .await
        .unwrap();
    crate::api::tests::admission_signals_settled(&app).await;
    crate::extensions::settle_background().await;
    created(&s, 1).await;
    assert_eq!(creates(&s)[0].node, MAC);
    assert!(super::mac_slot(&first).await);
    assert!(!super::mac_slot(&second).await);
    assert_eq!(slots().await, 2);
    s.bus.release_held();
}

#[laravel::test(app = mac_app)]
async fn pooled_starts_fill_the_higher_priority_mac_before_spilling(app: Application) {
    let (s, project) = pool(&app).await;
    for (index, expected) in ["studio", "studio", MAC].into_iter().enumerate() {
        let task = todo(&s, project, json!({})).await;
        assert_eq!(start(&s, &task).await.0, StatusCode::ACCEPTED);
        created(&s, index + 1).await;
        assert_eq!(creates(&s)[index].node, expected);
    }
}

#[laravel::test(app = mac_app)]
async fn a_local_limit_retries_on_the_other_mac_and_stops_after_both_refuse(app: Application) {
    let (s, project) = pool(&app).await;
    let limited = todo(
        &s,
        project,
        json!({"runner":{"node":null,"vm_template":"mac-limit"}}),
    )
    .await;
    let done = begin(&app, &s, &limited).await;
    assert_eq!(done.status, db::Status::Succeeded, "{done:?}");
    queued_at(&s, &limited, 1).await;
    assert_eq!(slots().await, 0);
    assert_eq!(
        creates(&s)
            .iter()
            .map(|run| run.node.as_str())
            .collect::<Vec<_>>(),
        ["studio", MAC]
    );
}

#[laravel::test(app = mac_app)]
async fn spillover_binds_the_accepting_mac_even_with_a_legacy_hint(app: Application) {
    let (s, project) = pool(&app).await;
    let task = todo(&s, project, json!({"runner":runner("studio","spill")})).await;
    assert_eq!(start(&s, &task).await.0, StatusCode::ACCEPTED);
    created(&s, 2).await;
    assert_eq!(
        creates(&s)
            .iter()
            .map(|run| run.node.as_str())
            .collect::<Vec<_>>(),
        ["studio", MAC]
    );
    assert_eq!(
        count(
            "SELECT COUNT(*) FROM task_instances WHERE host = (SELECT id FROM nodes WHERE name = 'nick') AND slot_taken_at IS NOT NULL"
        )
        .await,
        1
    );
    assert_eq!(slots().await, 1);
}

#[laravel::test(app = mac_app)]
async fn only_an_exact_report_or_reconnect_wakes_a_compatible_waiter(app: Application) {
    let (s, project) = pool(&app).await;
    let first = todo(&s, project, json!({"runner":runner("studio","missing")})).await;
    begin(&app, &s, &first).await;
    queued_at(&s, &first, 1).await;
    report(&s, "studio", &["missing-v2"]).await;
    assert!(creates(&s).is_empty());
    s.presence.forget(MAC);
    let second = todo(&s, project, json!({})).await;
    begin(&app, &s, &second).await;
    queued_at(&s, &second, 2).await;
    assert!(
        crate::presence::test_come_online(&s, MAC, chrono::Utc::now())
            .await
            .unwrap()
    );
    crate::extensions::settle_background().await;
    created(&s, 1).await;
    assert_eq!(creates(&s)[0].node, MAC);
    queued_at(&s, &first, 1).await;
    report(&s, "studio", &["missing"]).await;
    created(&s, 2).await;
    assert_eq!(creates(&s)[1].node, "studio");
}

#[laravel::test(app = mac_app)]
async fn retry_of_a_failed_clone_releases_the_unused_slot_on_another_mac(app: Application) {
    let (s, project) = pool(&app).await;
    let retry = todo(&s, project, json!({"runner":{"vm_template":"retry"}})).await;
    assert_eq!(begin(&app, &s, &retry).await.status, db::Status::Failed);
    assert_eq!(slots().await, 0);
    for n in 2..=3 {
        let task = todo(&s, project, json!({})).await;
        assert_eq!(start(&s, &task).await.0, StatusCode::ACCEPTED);
        created(&s, n).await;
        assert_eq!(creates(&s)[n - 1].node, "studio");
    }
    let failed = begin(&app, &s, &retry).await;
    assert_eq!(failed.status, db::Status::Failed);
    assert_eq!(
        failed.error_code.as_deref(),
        Some("instance.placement_conflict")
    );
    assert_eq!(slots().await, 2);
    assert_eq!(reserved(&retry["id"]).await.unwrap(), ordered(&s, 0));
    assert_eq!(set_cap(&s, json!(1)).await.0, StatusCode::OK);
    let next = todo(&s, project, json!({})).await;
    assert_eq!(start(&s, &next).await.0, StatusCode::ACCEPTED);
    created(&s, 4).await;
    assert_eq!(creates(&s)[3].node, MAC);
    assert_eq!(slots().await, 3);
}

#[laravel::test(app = mac_app)]
async fn correcting_inherited_template_drains_without_another_start(app: Application) {
    let (s, project) = pool(&app).await;
    assert_eq!(
        set_project_runner(&s, json!({"vm_template":"missing"}))
            .await
            .0,
        StatusCode::OK
    );
    crate::extensions::settle_background().await;
    let task = todo(&s, project, json!({})).await;
    begin(&app, &s, &task).await;
    queued_at(&s, &task, 1).await;
    assert_eq!(
        set_project_runner(&s, json!({"vm_template":"base"}))
            .await
            .0,
        StatusCode::OK
    );
    created(&s, 1).await;
    assert_eq!(creates(&s)[0].params["vm_template"]["name"], "base");
}

async fn correct_refused_template(app: &Application, expected: &str) {
    let (s, project) = pool(app).await;
    if expected == MAC {
        // Both Macs refuse the first template, but only nick can run the correction.
        report(&s, "studio", &["mac-limit"]).await;
    }
    assert_eq!(
        set_project_runner(&s, json!({"vm_template":"mac-limit"}))
            .await
            .0,
        StatusCode::OK
    );
    crate::extensions::settle_background().await;
    let task = todo(&s, project, json!({})).await;
    begin(app, &s, &task).await;
    queued_at(&s, &task, 1).await;
    assert_eq!(slots().await, 0);
    assert_eq!(creates(&s).len(), 2);
    assert_eq!(creates(&s)[1].node, MAC);

    // The failed restricted record on nick still owns the reserved name.
    assert_eq!(
        set_project_runner(&s, json!({"vm_template":"base"}))
            .await
            .0,
        StatusCode::OK
    );
    created(&s, 3).await;
    assert_eq!(creates(&s)[2].node, expected);
    assert_eq!(creates(&s)[2].params["vm_template"]["name"], "base");
    assert_eq!(ordered(&s, 2), ordered(&s, 1));
    assert_eq!(slots().await, 1);
}

#[laravel::test(app = mac_app)]
async fn corrected_template_replaces_a_refused_copy_on_the_same_mac(app: Application) {
    correct_refused_template(&app, MAC).await;
}

#[laravel::test(app = mac_app)]
async fn corrected_template_replaces_a_refused_copy_on_another_mac(app: Application) {
    correct_refused_template(&app, "studio").await;
}

#[laravel::test(app = mac_app)]
async fn restart_revalidates_spillover_while_the_refused_copy_still_exists(app: Application) {
    let (s, project) = pool(&app).await;
    report(&s, MAC, &["base"]).await;
    let task = todo(&s, project, json!({"runner":{"vm_template":"spill"}})).await;
    begin(&app, &s, &task).await;
    queued_at(&s, &task, 1).await;
    assert_eq!(creates(&s)[0].node, "studio");
    report(&s, "studio", &["base"]).await;

    // Restore the exact point after spillover claimed nick but before its create.
    // Neither Mac advertises the template at restart. Studio retains the failed copy.
    db::sql(
        "UPDATE task_instances SET host = (SELECT id FROM nodes WHERE name = 'nick'), slot_taken_at = queued_at,
             waiting_code = NULL, waiting_message = NULL, waiting_since = NULL WHERE task_id = ?1",
    )
    .unwrap()
    .bind(task["id"].as_i64().unwrap())
    .statement()
    .await
    .unwrap();
    crate::extensions::reconcile_runtime("tasks").await;
    queued_at(&s, &task, 1).await;
    assert_eq!(slots().await, 0);
    assert_eq!(creates(&s).len(), 1);
    report(&s, MAC, &["spill"]).await;
    created(&s, 2).await;
    assert_eq!(creates(&s)[1].node, MAC);
    assert_eq!(slots().await, 1);
}

#[laravel::test(app = mac_app)]
async fn restart_moves_an_unmaterialized_claim_to_a_matching_mac(app: Application) {
    let (s, project) = pool(&app).await;
    report(&s, "studio", &["other"]).await;
    let task = todo(&s, project, json!({})).await;
    db::sql("INSERT INTO task_instances (task_id,name,host,queued_at,start_requested_at,slot_taken_at,waiting_code)
        VALUES (?1,'task-preclaimed',(SELECT id FROM nodes WHERE name = 'studio'),?2,?2,?2,?3)").unwrap()
        .bind(task["id"].as_i64().unwrap()).bind("2026-01-01T00:00:00Z").bind(INSTANCE_VM_LIMIT_REACHED)
        .statement().await.unwrap();
    crate::extensions::reconcile_runtime("tasks").await;
    created(&s, 1).await;
    assert_eq!(creates(&s)[0].node, MAC);
    assert_eq!(slots().await, 1);
}

fn limited_ports_app() -> Application {
    crate::app::testing_with(|state| {
        answering(state);
        state.conn_ports = (3800, 3801);
    })
}

#[laravel::test(app = limited_ports_app)]
async fn release_during_spillover_redrains_after_the_second_mac_refuses(app: Application) {
    let (s, project) = pool(&app).await;
    let other =
        orbit_hub_test_support::instance_on("studio", "blog", "laravel-app", "active").await;
    db::conn::reserve(
        other,
        "studio",
        "10.44.0.20",
        s.conn_ports,
        chrono::Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    let task = todo(&s, project, json!({"runner":{"vm_template":"ports"}})).await;
    let agent = Arc::clone(s.bus.agent().unwrap());
    agent.hold_kind(action::INSTANCE_CREATE);
    assert_eq!(start(&s, &task).await.0, StatusCode::ACCEPTED);
    agent.wait_for_held_receipt().await;
    assert_eq!(creates(&s)[0].node, MAC);
    let (status, body) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/instances/{other}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = lifecycle_done(&app, &body["data"], "instance.destroy").await;
    assert_eq!(
        done.status,
        orbit_extension::OperationStatus::Succeeded,
        "{done:?}"
    );
    crate::extensions::settle_background().await;
    s.bus.release_held();
    created(&s, 2).await;
    assert_eq!(creates(&s)[1].node, "studio");
    assert_eq!(slots().await, 1);
}

#[path = "tasks_provider_template_tests.rs"]
mod provider_template;

/// A runner's hint names the Mac it was set to. While that Mac is renamed the hint stays, and a Mac that takes its name
/// is no choice until someone sets the runner again.
#[laravel::test(app = mac_app)]
async fn a_runner_hint_follows_its_mac_and_not_its_name(app: Application) {
    let (s, project) = fixture(&app).await;
    let hinted = async || -> Vec<Option<String>> {
        db::sql(
            "SELECT node FROM task_project_runners
             UNION ALL SELECT runner_node FROM tasks WHERE runner_template IS NOT NULL",
        )
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get(0).unwrap())
        .collect()
    };
    let inherited = todo(&s, project, json!({})).await;
    let own = todo(&s, project, json!({"runner": runner(MAC, "mac-other")})).await;
    let mac = db::node_ids::require(MAC).await.unwrap().to_string();
    assert_eq!(hinted().await, vec![Some(mac.clone()); 2]);

    let rename = async |from: &str, to: &str| {
        db::sql("UPDATE nodes SET name = ?2 WHERE name = ?1")
            .unwrap()
            .bind(from)
            .bind(to)
            .update()
            .await
            .unwrap();
    };
    rename(MAC, "nick-renamed").await;
    let (_, shown) = call(&s, Method::GET, "/api/v1/projects/shop", None).await;
    assert_eq!(shown["data"]["task_runner"]["node"], "nick-renamed");
    for (task, title) in [(&inherited, "One"), (&own, "Two")] {
        let (status, body) = call(
            &s,
            Method::PATCH,
            &format!("{T}/{}", task["id"]),
            Some(json!({"title": title, "status": "backlog"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert_eq!(hinted().await, vec![Some(mac.clone()); 2]);
    rename("nick-renamed", MAC).await;

    // The Mac is gone and another one has its name. It takes no pooled work and lists no template, so only a hint could
    // choose it.
    db::sql("DELETE FROM nodes WHERE name = ?1")
        .unwrap()
        .bind(MAC)
        .delete()
        .await
        .unwrap();
    node(&s, MAC, "macos", true).await;
    let other = db::node_ids::require(MAC).await.unwrap().to_string();
    assert_ne!(other, mac);
    for task in [&inherited, &own] {
        let (status, body) = call(
            &s,
            Method::PATCH,
            &format!("{T}/{}", task["id"]),
            Some(json!({"title": "Three"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = task["id"].as_i64().unwrap();
        db::sql("UPDATE tasks SET status = 'todo' WHERE id = ?1")
            .unwrap()
            .bind(id)
            .update()
            .await
            .unwrap();
        let (status, body) = start(&s, task).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["details"]["node"], MAC, "{body}");
        // The same start in the queue: a Mac that comes online drains it.
        db::sql(
            "INSERT INTO task_instances (task_id, name, queued_at, start_requested_at, waiting_code)
             VALUES (?1, 'task-hint-' || ?1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', ?2)",
        )
        .unwrap()
        .bind(id)
        .bind(INSTANCE_VM_LIMIT_REACHED)
        .statement()
        .await
        .unwrap();
    }
    assert_eq!(hinted().await, vec![Some(mac.clone()); 2]);
    orbit_hub_core::extensions::vm_capacity_raised(MAC)
        .await
        .unwrap();
    crate::api::tests::admission_signals_settled(&app).await;
    crate::extensions::settle_background().await;
    assert_eq!(slots().await, 0);
    assert!(creates(&s).is_empty());

    // Someone chooses the new Mac.
    let (status, body) = set_project_runner(&s, runner(MAC, "mac-base")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    crate::extensions::settle_background().await;
    created(&s, 1).await;
    assert_eq!(slots().await, 1);
    assert_eq!(hinted().await, [Some(other), Some(mac)]);
}
