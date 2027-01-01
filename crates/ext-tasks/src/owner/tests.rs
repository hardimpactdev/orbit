//! One slot per owning thread, the start of an owner's next task after a merge, the `owner` field, the Project's
//! `task_mode`, and the migration of the earlier modes.

use std::sync::Arc;

use laravel::Application;
use serde_json::{Value, json};

use super::*;
use crate::{
    maintenance::settings,
    model::{AttentionReason, HoldReason},
    problem,
    workflow::wake_tests::{BASE, Fake, HEAD, app, fake},
};
use uuid::Uuid;

const READY: &str = "**Problem:**\n- It is broken.\n\n**Expected outcome:**\n- It works.\n\n**Guardrails:**\n- Must hold: nothing else changes.";

async fn run(statement: &'static str, id: i64) {
    sql(statement).unwrap().bind(id).statement().await.unwrap();
}

async fn project() {
    run("INSERT OR IGNORE INTO projects (id, name, slug, code, source_access) VALUES (?1, 'p', 'p', 'PPP', 'github_app')", 1).await;
}

fn body(extra: &Value) -> Value {
    let mut body = json!({"project_id": 1, "title": "Work", "brief": READY,
        "objectives": [{"id": "tests", "position": 1, "title": "Tests pass.", "verify_command": "cargo test"}]});
    body.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    body
}

async fn create(extra: Value) -> i64 {
    project().await;
    tasks::create(None, &body(&extra)).await.unwrap()["id"]
        .as_i64()
        .unwrap()
}

fn thread(id: &str) -> Value {
    json!({"environment_id": "env", "thread_id": id})
}

/// `id` runs on Instance `instance` of its own, which is awake.
async fn running(id: i64, instance: i64) {
    sql("INSERT INTO instances (id, project_id, name) VALUES (?1, 1, 'copy')")
        .unwrap()
        .bind(instance)
        .statement()
        .await
        .unwrap();
    store::end_request(id).await.unwrap();
    store::reserve_instance(id, &format!("copy-{id}"))
        .await
        .unwrap();
    store::provisioned(id, instance, Utc::now()).await.unwrap();
}

async fn settled(fake: &Arc<Fake>) {
    for _ in 0..3 {
        lifecycle::starts_settled().await;
        for (id, _, _) in fake.operation_inputs() {
            fake.settle(id).await;
        }
    }
    lifecycle::starts_settled().await;
}

async fn waits(id: i64) -> Value {
    tasks::show(id).await.unwrap()["start_waiting"]["code"].clone()
}

#[laravel::test(app = app)]
async fn an_owners_second_task_waits_until_the_first_parks(_app: Application) {
    let fake = fake("awake").await;
    let first = create(json!({"owner": thread("a")})).await;
    running(first, 91).await;
    let second = create(json!({"owner": thread("a"), "status": "todo"})).await;
    let other = create(json!({"owner": thread("b"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(waits(second).await, BUSY);
    assert_eq!(
        fake.clone_calls(),
        1,
        "only the other owner's task asks for a copy"
    );
    assert_ne!(waits(other).await, BUSY);

    // Nothing changed: the signal of a freed slot elsewhere leaves it waiting.
    resume_free(&fake.host()).await.unwrap();
    settled(&fake).await;
    assert_eq!((waits(second).await, fake.clone_calls()), (json!(BUSY), 1));
    // A parked task holds no slot, but one that waits to wake goes first.
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    run("UPDATE task_instances SET wake_requested_at = '2026-01-01 00:00:00+00:00' WHERE task_id = ?1", first).await;
    assert_eq!(
        holder(&tasks::find(second).await.unwrap(), Asks::Start)
            .await
            .unwrap(),
        Some(first)
    );
    run(
        "UPDATE task_instances SET wake_requested_at = NULL WHERE task_id = ?1",
        first,
    )
    .await;
    resume_free(&fake.host()).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 2);
    assert_ne!(waits(second).await, BUSY);
}

#[laravel::test(app = app)]
async fn an_owners_wake_waits_for_the_slot_its_other_task_holds(_app: Application) {
    let _fake = fake("awake").await;
    let first = create(json!({"owner": thread("a")})).await;
    let second = create(json!({"owner": thread("a")})).await;
    running(first, 91).await;
    running(second, 92).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 92).await;
    let parked = tasks::find(second).await.unwrap();
    assert_eq!(holder(&parked, Asks::Wake).await.unwrap(), Some(first));
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    assert_eq!(holder(&parked, Asks::Wake).await.unwrap(), None);
}

#[laravel::test(app = app)]
async fn a_merge_starts_the_owners_next_unblocked_task(_app: Application) {
    let fake = fake("awake").await;
    let first = create(json!({"owner": thread("a")})).await;
    let blocker = create(json!({})).await;
    let next = create(json!({"owner": thread("a"), "blocked_by": [first], "status": "todo"})).await;
    let later =
        create(json!({"owner": thread("a"), "blocked_by": [first, blocker], "status": "todo"}))
            .await;
    settled(&fake).await;
    assert_eq!(
        (waits(next).await, fake.clone_calls()),
        (json!("tasks.blocked"), 0)
    );

    sql("UPDATE tasks SET merge_commit_sha = ?2, merged_at = created_at, status = 'completed', ended_at = created_at WHERE id = ?1")
        .unwrap()
        .bind(first)
        .bind(HEAD)
        .statement()
        .await
        .unwrap();
    let owner = tasks::find(first).await.unwrap().owner.unwrap();
    merged(&fake.host(), &owner).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    assert_ne!(waits(next).await, "tasks.blocked");
    assert_eq!(waits(later).await, "tasks.blocked");
}

#[laravel::test(app = app)]
async fn the_owner_is_a_whole_pair_and_can_be_bound_later(_app: Application) {
    project().await;
    for owner in [
        json!({"environment_id": "env"}),
        json!({"environment_id": "env", "thread_id": "  "}),
        json!({"environment_id": "env", "thread_id": "t", "host": "x"}),
        json!("env/t"),
    ] {
        let refusal = tasks::create(None, &body(&json!({"owner": owner})))
            .await
            .unwrap_err();
        assert_eq!((refusal.status, refusal.code), (422, "validation_failed"));
    }
    let id = create(json!({})).await;
    assert_eq!(tasks::show(id).await.unwrap()["owner"], Value::Null);
    let shown = tasks::update(id, &json!({"owner": thread("b"), "blocked_by": []}))
        .await
        .unwrap();
    assert_eq!(shown["owner"], thread("b"));
    running(id, 91).await;
    // An owner can be bound at any step before the task ends.
    let shown = tasks::update(id, &json!({"owner": thread("a")}))
        .await
        .unwrap();
    assert_eq!(shown["owner"], thread("a"));
    let shown = tasks::update(id, &json!({"owner": null})).await.unwrap();
    assert_eq!(shown["owner"], Value::Null);
}

#[laravel::test(app = app)]
async fn a_new_task_takes_its_projects_mode_and_manual_is_the_default(_app: Application) {
    let manual = create(json!({})).await;
    assert_eq!(tasks::show(manual).await.unwrap()["mode"], "manual");
    assert_eq!(settings::show(1).await.unwrap()["task_mode"], "manual");
    let change = |mode: &str| json!({"task_mode": mode}).as_object().unwrap().clone();
    settings::update(1, &change("autopilot")).await.unwrap();
    let shown = settings::show(1).await.unwrap();
    assert_eq!(
        (&shown["task_mode"], &shown["auto_merge"]),
        (&json!("autopilot"), &json!("off"))
    );
    let autopilot = create(json!({})).await;
    assert_eq!(tasks::show(autopilot).await.unwrap()["mode"], "autopilot");
    // The caller's own mode wins, and a change of another setting keeps this one.
    let named = create(json!({"mode": "manual"})).await;
    assert_eq!(tasks::show(named).await.unwrap()["mode"], "manual");
    settings::update(1, json!({"auto_merge": "on"}).as_object().unwrap())
        .await
        .unwrap();
    assert_eq!(settings::show(1).await.unwrap()["task_mode"], "autopilot");
    let refusal = settings::update(1, &change("interactive"))
        .await
        .unwrap_err();
    assert_eq!((refusal.status, refusal.code), (422, "validation.failed"));
}

async fn mode(task: i64) -> &'static str {
    tasks::find(task).await.unwrap().mode.as_str()
}

#[laravel::test(app = app)]
async fn the_migration_keeps_the_mode_each_task_ran_in_and_a_rollback_keeps_new_ones(
    _app: Application,
) {
    project().await;
    let database = laravel::db::default_connection().unwrap();
    // The columns as the release before had them.
    for statement in [
        "DROP TABLE task_interventions",
        "DROP INDEX tasks_owner",
        "ALTER TABLE tasks DROP COLUMN owner_thread_id",
        "ALTER TABLE tasks DROP COLUMN owner_environment_id",
        "ALTER TABLE tasks DROP COLUMN task_mode",
        "ALTER TABLE task_project_settings DROP COLUMN task_mode",
    ] {
        database.query(statement).statement().await.unwrap();
    }
    // As the previous Hub inserts a task.
    let insert = async |id: i64, mode: Option<&str>| {
        sql("INSERT INTO tasks (id, project_id, title, brief, status, mode, created_at, updated_at)
             VALUES (?1, 1, 't', 'b', 'completed', ?2, '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00')")
            .unwrap()
            .bind(id)
            .bind(mode)
            .statement()
            .await
            .unwrap();
    };
    insert(901, None).await;
    insert(902, Some("automated")).await;
    insert(903, Some("interactive")).await;
    for statement in crate::manual_mode_migration::STATEMENTS {
        database.query(statement).statement().await.unwrap();
    }
    // The release switched back: the previous Hub creates tasks in the upgraded database.
    insert(904, None).await;
    insert(905, Some("interactive")).await;
    let modes = [
        mode(901).await,
        mode(902).await,
        mode(903).await,
        mode(904).await,
        mode(905).await,
    ];
    assert_eq!(
        modes,
        ["autopilot", "autopilot", "manual", "autopilot", "manual"]
    );
    // It reads the modes this Hub writes.
    let manual = create(json!({"mode": "manual"})).await;
    let autopilot = create(json!({"mode": "autopilot"})).await;
    let mut stored = Vec::new();
    for task in [manual, autopilot] {
        stored.push(
            sql("SELECT mode FROM tasks WHERE id = ?1")
                .unwrap()
                .bind(task)
                .scalar::<Option<String>>()
                .await
                .unwrap()
                .flatten(),
        );
    }
    assert_eq!(stored, [Some("interactive".to_owned()), None]);
}

#[laravel::test(app = app)]
async fn an_awake_task_moves_only_to_an_owner_without_a_slot(_app: Application) {
    let _fake = fake("awake").await;
    let first = create(json!({"owner": thread("a")})).await;
    let second = create(json!({"owner": thread("b")})).await;
    running(first, 91).await;
    running(second, 92).await;
    let bind = |owner: Value| async move { tasks::update(second, &json!({"owner": owner})).await };
    let refusal = bind(thread("a")).await.unwrap_err();
    assert_eq!((refusal.status, refusal.code), (409, BUSY));
    assert_eq!(tasks::show(second).await.unwrap()["owner"], thread("b"));
    // An unbound task cannot come in by the back door either.
    bind(Value::Null).await.unwrap();
    assert_eq!(bind(thread("a")).await.unwrap_err().code, BUSY);
    // A parked task moves at any time; its wake is what asks for the slot.
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 92).await;
    bind(thread("a")).await.unwrap();
    assert_eq!(
        holder(&tasks::find(second).await.unwrap(), Asks::Wake)
            .await
            .unwrap(),
        Some(first)
    );
}

/// Lets the Operation a queued start just began run, while the start waits for core's decision.
fn drive(fake: &Arc<Fake>) -> tokio::task::JoinHandle<()> {
    let fake = Arc::clone(fake);
    laravel::task::spawn(async move {
        loop {
            for (id, _, _) in fake.operation_inputs() {
                fake.settle(id).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
}

/// Whether a wake was admitted. The fake keeps a refused one as failed with its code.
async fn wakes(fake: &Fake) -> bool {
    for (id, kind, _) in fake.operation_inputs() {
        if kind == crate::wake::KIND
            && fake.settle(id).await.unwrap().error_code.as_deref() != Some(BUSY)
        {
            return true;
        }
    }
    false
}

#[laravel::test(app = app)]
async fn a_queued_linux_start_holds_its_owners_slot_while_core_decides(_app: Application) {
    let fake = fake("awake").await;
    let parked = create(json!({"owner": thread("a")})).await;
    running(parked, 91).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    *fake.clone_refusal.lock().unwrap() = Some(Refusal::conflict(
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
        "The fleet is full.",
    ));
    let queued = create(json!({"owner": thread("a"), "status": "todo"})).await;
    settled(&fake).await;
    let full = json!(orbit_extension::INSTANCE_TASK_CAPACITY_REACHED);
    assert_eq!(waits(queued).await, full);
    let sleeper = tasks::find(parked).await.unwrap();
    assert_eq!(
        holder(&sleeper, Asks::Wake).await.unwrap(),
        None,
        "a start that only waits holds nothing"
    );

    // A slot got free: core is asked for the copy and has not answered yet.
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.clone_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let entered = Arc::clone(&fake.clone_entered);
    let driver = drive(&fake);
    let host = fake.host();
    let start =
        laravel::task::spawn(async move { lifecycle::start_linux_queued(&host, queued).await });
    entered.notified().await;
    assert_eq!(waits(queued).await, full, "its place in the queue stays");
    assert_eq!(holder(&sleeper, Asks::Wake).await.unwrap(), Some(queued));
    // Nor can a task that runs elsewhere take the owner now.
    let other = create(json!({})).await;
    running(other, 92).await;
    let refusal = tasks::update(other, &json!({"owner": thread("a")}))
        .await
        .unwrap_err();
    assert_eq!(refusal.code, BUSY);
    store::request_wake(parked, Utc::now()).await.unwrap();
    crate::wake::start(parked).await;
    crate::wake::settled_claims().await;
    assert!(
        !wakes(&fake).await,
        "the parked task does not wake beside it"
    );

    // Core refuses after all: the slot is the parked task's, without another signal.
    gate.notify_one();
    start.await.unwrap().unwrap();
    for _ in 0..400 {
        if wakes(&fake).await {
            driver.abort();
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("the parked task never woke");
}

#[laravel::test(app = app)]
async fn a_start_that_fails_leaves_the_owners_slot_to_the_next_waiter(_app: Application) {
    let fake = fake("awake").await;
    let first = create(json!({"owner": thread("a")})).await;
    running(first, 91).await;
    let next = create(json!({"owner": thread("a"), "status": "todo"})).await;
    let last = create(json!({"owner": thread("a"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(
        (waits(next).await, waits(last).await),
        (json!(BUSY), json!(BUSY))
    );
    // The next one cannot even ask core for its copy.
    run("UPDATE tasks SET brief = 'not a brief' WHERE id = ?1", next).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    resume_free(&fake.host()).await.unwrap();
    let driver = drive(&fake);
    for _ in 0..400 {
        if fake.clone_calls() == 1 {
            driver.abort();
            assert_ne!(waits(last).await, BUSY);
            assert_eq!(
                tasks::show(next).await.unwrap()["attention"]["reason"],
                "start_failed"
            );
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("the last waiter never started");
}

/// Two parked tasks of one owner that both asked for their wake, on Instances 91 (`mini`) and 92 (`mini`, or the Linux node
/// `dev`).
async fn two_sleepers(fake: &Fake, second_on: Platform) -> (i64, i64) {
    let first = create(json!({"owner": thread("a")})).await;
    let second = create(json!({"owner": thread("a")})).await;
    running(first, 91).await;
    running(second, 92).await;
    let mac = move |id: i64| id == 91 || (second_on == Platform::Mac && id == 92);
    *fake.instance_override.lock().unwrap() = Some(Box::new(move |facts| {
        if mac(facts.id) {
            facts.node = "mini".into();
            facts.vm_template = Some("mini-vm".into());
        }
    }));
    for (task, instance) in [(first, 91), (second, 92)] {
        run(
            "UPDATE instances SET power = 'asleep' WHERE id = ?1",
            instance,
        )
        .await;
        if mac(instance) {
            run(
                "UPDATE task_instances SET slot_taken_at = NULL,
                    host = (SELECT id FROM nodes WHERE name = 'mini') WHERE task_id = ?1",
                task,
            )
            .await;
        }
        store::request_wake(task, Utc::now()).await.unwrap();
    }
    (first, second)
}

/// Runs every Operation until nothing starts another one. Wakes that start each other without end fail it.
async fn quiet(fake: &Arc<Fake>) {
    let mut seen = usize::MAX;
    for _ in 0..100 {
        crate::wake::settled_claims().await;
        crate::queue::settled().await;
        let operations = fake.operation_inputs();
        for (id, _, _) in &operations {
            fake.settle(*id).await;
        }
        if operations.len() == seen {
            return;
        }
        seen = operations.len();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the wakes never settled: {:?}", fake.wake_instances);
}

fn woken(fake: &Fake) -> Vec<i64> {
    fake.wake_instances.lock().unwrap().clone()
}

#[laravel::test(app = app)]
async fn a_wake_the_mac_refuses_leaves_the_owners_slot_to_its_other_wake(_app: Application) {
    let fake = fake("asleep").await;
    let (first, second) = two_sleepers(&fake, Platform::Mac).await;
    *fake.vm_full.lock().unwrap() = vec![91];
    crate::wake::start(first).await;
    quiet(&fake).await;
    assert_eq!(
        woken(&fake),
        [91, 92],
        "the refused wake is not tried again"
    );
    assert!(store::wake_requested(first).await.unwrap());
    assert!(!store::wake_requested(second).await.unwrap());
}

#[laravel::test(app = app)]
async fn two_refused_wakes_of_an_owner_wait_for_new_mac_capacity(_app: Application) {
    let fake = fake("asleep").await;
    let (first, second) = two_sleepers(&fake, Platform::Mac).await;
    *fake.vm_full.lock().unwrap() = vec![91, 92];
    crate::wake::start(first).await;
    quiet(&fake).await;
    assert_eq!(woken(&fake), [91, 92], "they do not start each other");
    // Another owner event brings no VM capacity either.
    resume_free(&fake.host()).await.unwrap();
    quiet(&fake).await;
    assert_eq!(woken(&fake), [91, 92]);
    assert!(store::wake_requested(first).await.unwrap());
    assert!(store::wake_requested(second).await.unwrap());

    fake.vm_full.lock().unwrap().clear();
    crate::queue::wake(&fake.host()).await;
    quiet(&fake).await;
    assert_eq!(woken(&fake)[2], 91, "the Mac queue tries the oldest first");
    assert!(!store::wake_requested(first).await.unwrap());
}

#[laravel::test(app = app)]
async fn a_refused_mac_wake_leaves_the_owners_slot_to_a_linux_wake_once_its_node_has_room(
    _app: Application,
) {
    let fake = fake("asleep").await;
    let (first, second) = two_sleepers(&fake, Platform::Linux).await;
    *fake.vm_full.lock().unwrap() = vec![91];
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 1;
    crate::wake::start(first).await;
    // The Linux wake waits for its full node, and the queue does not signal itself for it.
    quiet(&fake).await;
    assert_eq!(woken(&fake), [91]);
    *fake.used_task_slots.lock().unwrap() = 0;
    crate::queue::wake_linux(&fake.host()).await;
    quiet(&fake).await;
    assert_eq!(woken(&fake), [91, 92]);
    assert!(!store::wake_requested(second).await.unwrap());
}

#[laravel::test(app = app)]
async fn a_wake_its_owner_holds_back_reserves_no_node(_app: Application) {
    let fake = fake("asleep").await;
    let (first, second) = two_sleepers(&fake, Platform::Linux).await;
    store::clear_wake(first).await.unwrap();
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 1;
    crate::queue::wake_linux(&fake.host()).await;
    quiet(&fake).await;
    assert_eq!(crate::wake::reserved_nodes().await.unwrap(), ["dev"]);
    let capacity = tasks::show(second).await.unwrap()["wake_waiting"].clone();
    assert_eq!(
        capacity["code"],
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED
    );
    // The owner's other task takes its slot meanwhile.
    run("UPDATE instances SET power = 'awake' WHERE id = ?1", 91).await;
    *fake.used_task_slots.lock().unwrap() = 0;
    let before = crate::queue::linux_epoch().await;
    crate::wake::drain_linux(&fake.host()).await.unwrap();
    quiet(&fake).await;
    assert!(crate::queue::linux_epoch().await > before);
    assert!(store::wake_requested(second).await.unwrap());
    assert!(!woken(&fake).contains(&92));
    assert_eq!(
        crate::wake::reserved_nodes().await.unwrap(),
        Vec::<String>::new()
    );
    let wait = tasks::show(second).await.unwrap()["wake_waiting"].clone();
    assert_eq!(wait["code"], BUSY);
    assert_eq!(wait["message"], busy(first).message);
    assert_eq!(wait["since"], capacity["since"]);

    let other = create(json!({})).await;
    running(other, 93).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 93).await;
    store::request_wake(other, Utc::now()).await.unwrap();
    crate::queue::wake_linux(&fake.host()).await;
    quiet(&fake).await;
    assert_eq!(woken(&fake), [93]);
    assert_eq!(tasks::show(second).await.unwrap()["wake_waiting"], wait);

    *fake.power.lock().unwrap() = "asleep";
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    resume_free(&fake.host()).await.unwrap();
    quiet(&fake).await;
    assert_eq!(woken(&fake), [93, 92]);
    assert_eq!(
        tasks::show(second).await.unwrap()["wake_waiting"],
        Value::Null
    );
}

#[laravel::test(app = app)]
async fn a_mac_wake_reports_its_busy_owner_until_admission(_app: Application) {
    let fake = fake("asleep").await;
    let (first, second) = two_sleepers(&fake, Platform::Mac).await;
    store::clear_wake(first).await.unwrap();
    run("UPDATE instances SET power = 'awake' WHERE id = ?1", 91).await;
    crate::wake::drain_mac(&fake.host()).await.unwrap();
    let wait = tasks::show(second).await.unwrap()["wake_waiting"].clone();
    assert_eq!(wait["code"], BUSY);
    assert_eq!(wait["message"], busy(first).message);
    assert_eq!(crate::wake::reserved_nodes().await.unwrap(), [""; 0]);
    assert_eq!(woken(&fake), Vec::<i64>::new());
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    resume_free(&fake.host()).await.unwrap();
    quiet(&fake).await;
    assert_eq!(woken(&fake), [92]);
    assert_eq!(
        tasks::show(second).await.unwrap()["wake_waiting"],
        Value::Null
    );
}

#[laravel::test(app = app)]
async fn removing_an_owner_resumes_a_mac_wake_waiting_on_owner_busy(_app: Application) {
    let fake = fake("asleep").await;
    let (first, second) = two_sleepers(&fake, Platform::Mac).await;
    store::clear_wake(first).await.unwrap();
    run("UPDATE instances SET power = 'awake' WHERE id = ?1", 91).await;
    crate::wake::drain_mac(&fake.host()).await.unwrap();
    quiet(&fake).await;
    assert_eq!(
        tasks::show(second).await.unwrap()["wake_waiting"]["code"],
        BUSY
    );
    assert_eq!(woken(&fake), Vec::<i64>::new());

    tasks::update(second, &json!({"owner": null}))
        .await
        .unwrap();
    quiet(&fake).await;
    assert_eq!(woken(&fake), [92]);
    assert_eq!(
        tasks::show(second).await.unwrap()["wake_waiting"],
        Value::Null
    );
    assert!(!store::wake_requested(second).await.unwrap());
}

#[laravel::test(app = app)]
async fn removing_an_owner_resumes_a_linux_wake_waiting_on_owner_busy(_app: Application) {
    let fake = fake("asleep").await;
    let (first, second) = two_sleepers(&fake, Platform::Linux).await;
    store::clear_wake(first).await.unwrap();
    run("UPDATE instances SET power = 'awake' WHERE id = ?1", 91).await;
    crate::wake::drain_linux(&fake.host()).await.unwrap();
    quiet(&fake).await;
    assert_eq!(
        tasks::show(second).await.unwrap()["wake_waiting"]["code"],
        BUSY
    );
    assert_eq!(woken(&fake), Vec::<i64>::new());

    tasks::update(second, &json!({"owner": null}))
        .await
        .unwrap();
    quiet(&fake).await;
    assert_eq!(woken(&fake), [92]);
    assert_eq!(
        tasks::show(second).await.unwrap()["wake_waiting"],
        Value::Null
    );
    assert!(!store::wake_requested(second).await.unwrap());
}

#[laravel::test(app = app)]
async fn reassigning_a_linux_capacity_waiter_to_a_busy_owner_releases_its_node_reservation(
    _app: Application,
) {
    let fake = fake("asleep").await;
    let (first, second) = two_sleepers(&fake, Platform::Linux).await;
    store::clear_wake(first).await.unwrap();
    tasks::update(second, &json!({"owner": null}))
        .await
        .unwrap();
    *fake.node_task_slots.lock().unwrap() = Some(1);
    *fake.used_task_slots.lock().unwrap() = 1;
    crate::queue::wake_linux(&fake.host()).await;
    quiet(&fake).await;
    assert_eq!(crate::wake::reserved_nodes().await.unwrap(), ["dev"]);
    let capacity = tasks::show(second).await.unwrap()["wake_waiting"].clone();
    assert_eq!(
        capacity["code"],
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED
    );

    // Owner `a` holds a slot on `first`, and `dev` now has a free slot.
    run("UPDATE instances SET power = 'awake' WHERE id = ?1", 91).await;
    *fake.used_task_slots.lock().unwrap() = 0;
    let other = create(json!({})).await;
    running(other, 93).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 93).await;
    store::request_wake(other, Utc::now()).await.unwrap();

    let before = crate::queue::linux_epoch().await;
    tasks::update(second, &json!({"owner": thread("a")}))
        .await
        .unwrap();
    assert_eq!(
        crate::wake::reserved_nodes().await.unwrap(),
        Vec::<String>::new(),
        "reassignment to a busy owner releases the Linux node reservation immediately"
    );
    let wait = tasks::show(second).await.unwrap()["wake_waiting"].clone();
    assert_eq!(wait["code"], BUSY);
    assert_eq!(wait["message"], busy(first).message);
    assert_eq!(wait["since"], capacity["since"]);
    quiet(&fake).await;
    assert!(crate::queue::linux_epoch().await > before);
    assert_eq!(woken(&fake), [93]);
    assert!(store::wake_requested(second).await.unwrap());
}

async fn publish_pr(task: i64, number: u64) {
    sql("INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task)
        .bind(
            json!({
                "number": number,
                "url": format!("https://github.com/acme/shop/pull/{number}"),
                "commit": HEAD
            })
            .to_string(),
        )
        .bind(store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn an_unmerged_published_pr_on_auto_merge_on_blocks_new_todo_start_but_allows_wakes(
    _app: Application,
) {
    let fake = fake("awake").await;
    project().await;
    settings::update(1, json!({"auto_merge": "on"}).as_object().unwrap())
        .await
        .unwrap();
    let first = create(json!({"owner": thread("a")})).await;
    let sibling = create(json!({"owner": thread("a")})).await;
    running(first, 91).await;
    running(sibling, 92).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 92).await;
    run(
        "UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1",
        first,
    )
    .await;
    publish_pr(first, 7).await;

    let second = create(json!({"owner": thread("a"), "status": "todo"})).await;
    let other = create(json!({"owner": thread("b"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(waits(second).await, BUSY);
    assert_eq!(
        holder(&tasks::find(second).await.unwrap(), Asks::Start)
            .await
            .unwrap(),
        Some(first)
    );
    assert_eq!(
        holder(&tasks::find(sibling).await.unwrap(), Asks::Wake)
            .await
            .unwrap(),
        None,
        "an open published PR never blocks another parked task from waking"
    );
    assert_eq!(
        fake.clone_calls(),
        1,
        "only the other owner's task claims a slot"
    );
    assert_ne!(waits(other).await, BUSY);

    // Completing the merged PR frees the owner's slot and starts the waiting `todo` task.
    sql("UPDATE tasks SET merge_commit_sha = ?2, merged_at = created_at, status = 'completed', ended_at = created_at WHERE id = ?1")
        .unwrap()
        .bind(first)
        .bind(HEAD)
        .statement()
        .await
        .unwrap();
    let owner = tasks::find(first).await.unwrap().owner.unwrap();
    merged(&fake.host(), &owner).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 2);
    assert_ne!(waits(second).await, BUSY);
}

#[laravel::test(app = app)]
async fn disabling_auto_merge_releases_waiting_for_review_pr_from_holding_owners_slot(
    _app: Application,
) {
    let fake = fake("awake").await;
    project().await;
    settings::update(1, json!({"auto_merge": "on"}).as_object().unwrap())
        .await
        .unwrap();
    let first = create(json!({"owner": thread("a")})).await;
    running(first, 91).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    run(
        "UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1",
        first,
    )
    .await;
    publish_pr(first, 8).await;

    let second = create(json!({"owner": thread("a"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(waits(second).await, BUSY);
    assert_eq!(fake.clone_calls(), 0);

    settings::update(1, json!({"auto_merge": "off"}).as_object().unwrap())
        .await
        .unwrap();
    assert_eq!(
        holder(&tasks::find(second).await.unwrap(), Asks::Start)
            .await
            .unwrap(),
        None
    );
    resume_free(&fake.host()).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    assert_ne!(waits(second).await, BUSY);
}

#[laravel::test(app = app)]
async fn a_completed_auto_merge_off_task_with_published_pr_never_holds_owners_slot(
    _app: Application,
) {
    let fake = fake("awake").await;
    let first = create(json!({"owner": thread("a")})).await;
    publish_pr(first, 9).await;
    run(
        "UPDATE tasks SET status = 'completed', ended_at = created_at, merged_at = NULL WHERE id = ?1",
        first,
    )
    .await;

    let second = create(json!({"owner": thread("a"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(
        holder(&tasks::find(second).await.unwrap(), Asks::Start)
            .await
            .unwrap(),
        None
    );
    assert_eq!(fake.clone_calls(), 1);
    assert_ne!(waits(second).await, BUSY);
}

#[laravel::test(app = app)]
async fn a_parked_published_pr_with_attention_conflict_or_unparked_gate_blocks_new_todo_start(
    _app: Application,
) {
    let fake = fake("awake").await;
    let first = create(json!({"owner": thread("a")})).await;
    let sibling = create(json!({"owner": thread("a")})).await;
    running(first, 91).await;
    running(sibling, 92).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 92).await;
    run(
        "UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1",
        first,
    )
    .await;
    publish_pr(first, 10).await;

    // 1. Non-owner `needs_attention` on a published PR holds the slot against new `todo` starts.
    crate::flag_attention(first, AttentionReason::CheckFailed, Some("CI failed"))
        .await
        .unwrap();
    let second = create(json!({"owner": thread("a"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(waits(second).await, BUSY);
    assert_eq!(fake.clone_calls(), 0);
    assert_eq!(
        holder(&tasks::find(sibling).await.unwrap(), Asks::Wake)
            .await
            .unwrap(),
        None
    );

    // Owner-unreachable attention alone does not hold the slot.
    run(
        "UPDATE tasks SET attention_reason = 'owner_thread_missing' WHERE id = ?1",
        first,
    )
    .await;
    assert_eq!(
        holder(&tasks::find(second).await.unwrap(), Asks::Start)
            .await
            .unwrap(),
        None
    );

    // Restoring `check_failed` and clearing attention via `clear_attention` resumes the waiting `todo` task.
    crate::flag_attention(first, AttentionReason::CheckFailed, Some("CI failed"))
        .await
        .unwrap();
    assert_eq!(
        holder(&tasks::find(second).await.unwrap(), Asks::Start)
            .await
            .unwrap(),
        Some(first)
    );
    crate::clear_attention(first).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    assert_ne!(waits(second).await, BUSY);

    // Park `second` out of the way by completing it so we can test conflicts and gates cleanly.
    run(
        "UPDATE tasks SET status = 'completed', ended_at = created_at WHERE id = ?1",
        second,
    )
    .await;

    // 2. Active conflict round holds the slot until completed.
    sql("INSERT INTO task_conflict_rounds (task_id, pull_request, head, base, base_branch, operation_id, source, request_id, created_at)
         VALUES (?1, 10, ?2, ?3, 'main', ?4, 'event', ?4, ?5)")
        .unwrap()
        .bind(first)
        .bind(HEAD)
        .bind(BASE)
        .bind(Uuid::new_v4().to_string())
        .bind(store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    let third = create(json!({"owner": thread("a"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(waits(third).await, BUSY);
    assert_eq!(fake.clone_calls(), 1);
    run(
        "UPDATE task_conflict_rounds SET completed_at = created_at WHERE task_id = ?1",
        first,
    )
    .await;
    assert_eq!(
        holder(&tasks::find(third).await.unwrap(), Asks::Start)
            .await
            .unwrap(),
        None
    );

    // 3. Conflict `merge_hold` holds the slot even without a `task_instances` row; settling to `None` resumes `todo`.
    problem::settle(
        first,
        problem::Decision::Conflict,
        Some(HoldReason::ConflictInstance),
    )
    .await
    .unwrap();
    run("DELETE FROM task_instances WHERE task_id = ?1", first).await;
    assert_eq!(
        holder(&tasks::find(third).await.unwrap(), Asks::Start)
            .await
            .unwrap(),
        Some(first)
    );
    problem::settle(first, problem::Decision::Conflict, None)
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 2);
    assert_ne!(waits(third).await, BUSY);

    run(
        "UPDATE tasks SET status = 'completed', ended_at = created_at WHERE id = ?1",
        third,
    )
    .await;

    // 4. An unparked `post_publish_attention` gate (e.g. idle auto-park) holds the slot, while explicit `task:park`
    // (`parked_by_user: true`) releases it.
    let unparked_gate = json!({
        "gate": {
            "kind": "post_publish_attention",
            "since": "2026-01-01T00:00:00Z",
            "idle_since": "2026-01-01T00:00:00Z"
        }
    })
    .to_string();
    sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(first)
        .bind(unparked_gate)
        .statement()
        .await
        .unwrap();
    let fourth = create(json!({"owner": thread("a"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(waits(fourth).await, BUSY);
    assert_eq!(fake.clone_calls(), 2);

    let parked_gate = json!({
        "gate": {
            "kind": "post_publish_attention",
            "since": "2026-01-01T00:00:00Z",
            "idle_since": "2026-01-01T00:00:00Z",
            "parked_by_user": true
        }
    })
    .to_string();
    sql("UPDATE task_workflows SET state = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(first)
        .bind(parked_gate)
        .statement()
        .await
        .unwrap();
    assert_eq!(
        holder(&tasks::find(fourth).await.unwrap(), Asks::Start)
            .await
            .unwrap(),
        None
    );
    resume_free(&fake.host()).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 3);
    assert_ne!(waits(fourth).await, BUSY);
}

#[laravel::test(app = app)]
async fn published_pr_wake_takes_priority_over_older_unpublished_wake_and_todo_on_linux(
    _app: Application,
) {
    let fake = fake("asleep").await;
    let active = create(json!({"owner": thread("a")})).await;
    let unpublished = create(json!({"owner": thread("a")})).await;
    let published = create(json!({"owner": thread("a")})).await;
    running(active, 90).await;
    running(unpublished, 91).await;
    running(published, 92).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 91).await;
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 92).await;
    publish_pr(published, 11).await;
    crate::flag_attention(published, AttentionReason::CheckFailed, Some("CI failed"))
        .await
        .unwrap();

    let queued_todo = create(json!({"owner": thread("a"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(waits(queued_todo).await, BUSY);
    assert_eq!(fake.clone_calls(), 0);

    // Unpublished task requested its wake earlier than the published PR.
    run(
        "UPDATE task_instances SET wake_requested_at = '2026-01-01 00:00:01+00:00' WHERE task_id = ?1",
        unpublished,
    )
    .await;
    run(
        "UPDATE task_instances SET wake_requested_at = '2026-01-01 00:00:02+00:00' WHERE task_id = ?1",
        published,
    )
    .await;
    crate::wake::drain_linux(&fake.host()).await.unwrap();
    quiet(&fake).await;
    assert_eq!(woken(&fake), Vec::<i64>::new());
    assert_eq!(
        tasks::show(unpublished).await.unwrap()["wake_waiting"]["code"],
        BUSY
    );
    assert_eq!(
        tasks::show(published).await.unwrap()["wake_waiting"]["code"],
        BUSY
    );

    // Once `active` parks, the published PR wakes ahead of both the older unpublished wake and `queued_todo`.
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 90).await;
    resume_free(&fake.host()).await.unwrap();
    crate::wake::settled_claims().await;
    crate::queue::settled().await;
    lifecycle::starts_settled().await;
    for (id, _, _) in fake.operation_inputs() {
        fake.settle(id).await;
    }
    assert_eq!(woken(&fake), [92]);
    assert!(!store::wake_requested(published).await.unwrap());
    assert!(store::wake_requested(unpublished).await.unwrap());
    assert_eq!(
        tasks::show(unpublished).await.unwrap()["wake_waiting"]["code"],
        BUSY
    );
    assert_eq!(waits(queued_todo).await, BUSY);
    assert_eq!(fake.clone_calls(), 0);
}

#[laravel::test(app = app)]
async fn published_pr_wake_takes_priority_over_older_unpublished_wake_on_mac(_app: Application) {
    let fake = fake("asleep").await;
    let active = create(json!({"owner": thread("a")})).await;
    running(active, 90).await;
    let (unpublished, published) = two_sleepers(&fake, Platform::Mac).await;
    publish_pr(published, 12).await;
    crate::flag_attention(published, AttentionReason::CheckFailed, Some("CI failed"))
        .await
        .unwrap();

    let queued_todo = create(json!({"owner": thread("a"), "status": "todo"})).await;
    settled(&fake).await;
    assert_eq!(waits(queued_todo).await, BUSY);
    assert_eq!(fake.clone_calls(), 0);

    run(
        "UPDATE task_instances SET wake_requested_at = '2026-01-01 00:00:01+00:00' WHERE task_id = ?1",
        unpublished,
    )
    .await;
    run(
        "UPDATE task_instances SET wake_requested_at = '2026-01-01 00:00:02+00:00' WHERE task_id = ?1",
        published,
    )
    .await;
    crate::wake::drain_mac(&fake.host()).await.unwrap();
    quiet(&fake).await;
    assert_eq!(woken(&fake), Vec::<i64>::new());

    // Once `active` parks, the published PR wins the Mac wake deterministically over the older unpublished wake.
    run("UPDATE instances SET power = 'asleep' WHERE id = ?1", 90).await;
    resume_free(&fake.host()).await.unwrap();
    crate::wake::settled_claims().await;
    crate::queue::settled().await;
    lifecycle::starts_settled().await;
    for (id, _, _) in fake.operation_inputs() {
        fake.settle(id).await;
    }
    assert_eq!(woken(&fake), [92]);
    assert!(!store::wake_requested(published).await.unwrap());
    assert!(store::wake_requested(unpublished).await.unwrap());
    assert_eq!(
        tasks::show(unpublished).await.unwrap()["wake_waiting"]["code"],
        BUSY
    );
    assert_eq!(waits(queued_todo).await, BUSY);
    assert_eq!(fake.clone_calls(), 0);
}

#[path = "orchestrator_tests.rs"]
mod orchestrator;
