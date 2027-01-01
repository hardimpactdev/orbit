use std::sync::atomic::Ordering;

use orbit_proto::{
    conn::TaskEventKind,
    rpc::{self, TaskOwnerThreadReply},
};
use serde_json::json;

use super::*;
use crate::{
    orchestrator::{self, UNAVAILABLE, UNCONFIGURED},
    workflow::wake_tests::{INSTANCE, NAME},
};

fn selection(env: &str) -> Value {
    json!({"environment_id":env,"provider_instance_id":"codex","model":"gpt-6.3-astra","effort":"high"})
}

async fn configure(fake: &Fake, value: Value) -> HostResult<Value> {
    tasks::transaction(orchestrator::update(fake, &value)).await
}

async fn pending(id: i64) -> Option<String> {
    sql("SELECT request_id FROM task_owner_spawns WHERE task_id = ?1")
        .unwrap()
        .bind(id)
        .scalar()
        .await
        .unwrap()
}

fn retry(fake: &Fake) {
    fake.owner_replies
        .lock()
        .unwrap()
        .push_back(TaskOwnerThreadReply::Retryable {
            code: "conn.unavailable".into(),
            message: String::new(),
        });
}

async fn mac(fake: &Fake, slots: u8) -> i64 {
    *fake.mac_capacity.lock().unwrap() = Some(slots);
    create(json!({"status":"todo","runner":{"vm_template":"mini-vm"}})).await
}

async fn assert_parked(id: i64, code: &str) {
    assert_eq!(waits(id).await, code);
    let task = tasks::find(id).await.unwrap();
    assert_eq!(task.status, "todo");
    assert!(task.owner.is_none() && task.attention.is_none());
    let record = store::start_record(id).await.unwrap().unwrap();
    assert!(record.requested && !record.slot_held && record.host.is_none());
    assert!(!store::requested_starts(None).await.unwrap().contains(&id));
}

#[laravel::test(app = app)]
async fn selection_is_atomic_and_requires_a_registered_host(_app: Application) {
    let fake = fake("awake").await;
    assert!(orchestrator::show().await.unwrap().is_null());
    let saved = configure(&fake, selection(" host-a ")).await.unwrap();
    assert_eq!(saved["environment_id"], "host-a");
    for invalid in [
        Value::Null,
        json!({}),
        json!({"environment_id":null,"model":"m"}),
        json!({"environment_id":null,"other":null}),
        selection("guest"),
        selection("host-a\n"),
        selection(&"x".repeat(201)),
        json!({"environment_id":"host-a","provider_instance_id":"codex","model":"opus"}),
    ] {
        assert_eq!(
            configure(&fake, invalid).await.unwrap_err().code,
            "validation_failed"
        );
        assert_eq!(orchestrator::show().await.unwrap(), saved);
    }
    assert!(
        configure(&fake, json!({"environment_id":null,"effort":null}))
            .await
            .unwrap()
            .is_null()
    );
}

#[laravel::test(app = app)]
async fn no_thread_while_blocked_or_waiting_for_placement_or_on_autopilot(_app: Application) {
    let fake = fake("awake").await;
    configure(&fake, selection("host-a")).await.unwrap();
    let blocker = create(json!({})).await;
    let dependent = create(json!({"blocked_by":[blocker],"status":"todo"})).await;
    let queued = mac(&fake, 0).await;
    settled(&fake).await;
    assert_parked(dependent, "tasks.blocked").await;
    assert_parked(queued, "instance.vm_limit_reached").await;
    let auto = create(json!({"status":"todo","mode":"autopilot"})).await;
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    assert!(tasks::find(auto).await.unwrap().owner.is_none());
    for code in [
        "instance.default_seed_in_flight",
        orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
    ] {
        *fake.placement_error.lock().unwrap() = Some(Refusal::conflict(code, "Wait"));
        let id = create(json!({"status":"todo"})).await;
        settled(&fake).await;
        assert_eq!(waits(id).await, code);
        assert!(tasks::find(id).await.unwrap().owner.is_none());
        assert_eq!(pending(id).await, None);
    }
    assert!(fake.owner_calls.lock().unwrap().is_empty());
    assert_eq!(fake.clone_calls(), 1);
}

#[laravel::test(app = app)]
async fn configuration_releases_unconfigured_mac_without_polling(_app: Application) {
    let fake = fake("awake").await;
    let id = mac(&fake, 1).await;
    settled(&fake).await;
    assert_parked(id, UNCONFIGURED).await;
    crate::minute_tick().await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.operation_inputs().len(), 1);
    configure(&fake, selection("host-a")).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.clone_calls(), 1);
    assert_eq!(fake.owner_calls.lock().unwrap().len(), 1);
    assert!(tasks::find(id).await.unwrap().owner.is_some());
}

#[laravel::test(app = app)]
async fn explicit_claim_resumes_both_waits_and_respects_the_busy_owner(_app: Application) {
    let fake = fake("awake").await;
    let first = create(json!({"owner":thread("busy")})).await;
    running(first, 91).await;
    let id = create(json!({"status":"todo"})).await;
    settled(&fake).await;
    assert_parked(id, UNCONFIGURED).await;
    tasks::update(id, &json!({"owner":thread("busy")}))
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(waits(id).await, BUSY);
    configure(&fake, selection("host-a")).await.unwrap();
    retry(&fake);
    let second = mac(&fake, 1).await;
    settled(&fake).await;
    assert_parked(second, UNAVAILABLE).await;
    tasks::update(second, &json!({"owner":thread("free")}))
        .await
        .unwrap();
    settled(&fake).await;
    assert_eq!(pending(second).await, None);
    assert_eq!(fake.owner_calls.lock().unwrap().len(), 1);
    assert_eq!(fake.clone_calls(), 1);
}

#[laravel::test(app = app)]
async fn reconnect_and_minute_tick_replay_the_same_request_until_the_host_changes(
    _app: Application,
) {
    let fake = fake("awake").await;
    configure(&fake, selection("host-a")).await.unwrap();
    for _ in 0..3 {
        retry(&fake);
    }
    let id = mac(&fake, 1).await;
    settled(&fake).await;
    assert_parked(id, UNAVAILABLE).await;
    let request = pending(id).await.unwrap();
    orchestrator::returned(&["host-b".into()]).await.unwrap();
    settled(&fake).await;
    assert_eq!(fake.owner_calls.lock().unwrap().len(), 1);
    orchestrator::returned(&["host-a".into()]).await.unwrap();
    settled(&fake).await;
    crate::minute_tick().await.unwrap();
    settled(&fake).await;
    assert_parked(id, UNAVAILABLE).await;
    configure(&fake, selection("host-b")).await.unwrap();
    settled(&fake).await;
    assert_eq!(pending(id).await, None);
    let calls = fake.owner_calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert!(
        calls[..3]
            .iter()
            .all(|c| c.request_id.to_string() == request)
    );
    assert_ne!(calls[3].request_id.to_string(), request);
    assert_eq!(calls[3].environment_id, "host-b");
}

#[laravel::test(app = app)]
async fn explicit_busy_owner_wins_during_the_rpc_and_returns_the_mac_slot(_app: Application) {
    let fake = fake("awake").await;
    configure(&fake, selection("host-a")).await.unwrap();
    let other = create(json!({"owner":thread("busy")})).await;
    running(other, 91).await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.owner_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let id = mac(&fake, 1).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fake.owner_entered.notified(),
    )
    .await
    .unwrap();
    assert!(store::start_record(id).await.unwrap().unwrap().slot_held);
    tasks::update(id, &json!({"owner":thread("busy")}))
        .await
        .unwrap();
    gate.notify_one();
    settled(&fake).await;
    assert_eq!(tasks::show(id).await.unwrap()["owner"], thread("busy"));
    assert_eq!(waits(id).await, BUSY);
    assert!(!store::start_record(id).await.unwrap().unwrap().slot_held);
    assert_eq!(pending(id).await, None);
    assert!(fake.filings.lock().unwrap().is_empty());
    assert_eq!(fake.clone_calls(), 0);
}

#[laravel::test(app = app)]
async fn permanent_refusals_end_the_request_and_only_archival_forgets_the_uuid(_app: Application) {
    let fake = fake("awake").await;
    configure(&fake, selection("host-a")).await.unwrap();
    for code in [
        rpc::TASK_MODEL_REFUSED,
        rpc::TASK_EFFORT_REFUSED,
        rpc::ENVIRONMENT_MISSING,
        rpc::THREAD_ARCHIVED,
    ] {
        fake.owner_replies
            .lock()
            .unwrap()
            .push_back(TaskOwnerThreadReply::Permanent {
                code: code.into(),
                message: String::new(),
            });
        let id = mac(&fake, 1).await;
        settled(&fake).await;
        assert!(store::start_record(id).await.unwrap().is_none());
        let shown = tasks::show(id).await.unwrap();
        assert_eq!(shown["attention"]["reason"], "start_failed");
        assert!(!store::unqueued_todo().await.unwrap().contains(&id));
        assert_eq!(pending(id).await.is_none(), code == rpc::THREAD_ARCHIVED);
        assert_eq!(fake.clone_calls(), 0);
        if code == rpc::THREAD_ARCHIVED {
            lifecycle::start(fake.host(), id, lifecycle::Start::default())
                .await
                .unwrap();
            settled(&fake).await;
            let calls = fake.owner_calls.lock().unwrap();
            assert_ne!(calls[3].request_id, calls[4].request_id);
        }
    }

    // An explicit task:start permanent refusal also flags start_failed, drops its reservation,
    // and is not retried automatically on Hub restart.
    fake.owner_replies
        .lock()
        .unwrap()
        .push_back(TaskOwnerThreadReply::Permanent {
            code: rpc::ENVIRONMENT_MISSING.into(),
            message: "Missing host".into(),
        });
    let explicit = create(json!({})).await;
    run("UPDATE tasks SET status = 'todo' WHERE id = ?1", explicit).await;
    lifecycle::start(fake.host(), explicit, lifecycle::Start::default())
        .await
        .unwrap();
    settled(&fake).await;
    assert!(store::start_record(explicit).await.unwrap().is_none());
    assert_eq!(
        tasks::show(explicit).await.unwrap()["attention"]["reason"],
        "start_failed"
    );
    assert!(!store::unqueued_todo().await.unwrap().contains(&explicit));
}

#[laravel::test(app = app)]
async fn recovered_linux_copy_needs_an_owner_and_wakes_it_only_when_ready(_app: Application) {
    let fake = fake("awake").await;
    let id = create(json!({})).await;
    run(
        "UPDATE tasks SET status = 'todo', title = '  Fix' || char(10) || 'widget  ' WHERE id = ?1",
        id,
    )
    .await;
    store::reserve_instance(id, NAME).await.unwrap();
    store::request_start(id, Utc::now()).await.unwrap();
    run("INSERT INTO instances (id, project_id, name, branch) VALUES (?1, 1, 'task-1-copy', 'task-1-copy')",INSTANCE).await;
    run(
        "INSERT INTO conn_environments (instance_id, environment_id) VALUES (?1, 'guest')",
        INSTANCE,
    )
    .await;
    fake.recover_active_copy().await;
    lifecycle::resume_task(fake.host(), id, lifecycle::Claim::Wait).await;
    settled(&fake).await;
    assert_parked(id, UNCONFIGURED).await;
    configure(&fake, selection("host-a")).await.unwrap();
    settled(&fake).await;
    crate::deliveries::settled().await;
    let task = tasks::find(id).await.unwrap();
    assert_eq!(task.status, "running", "{task:?}");
    let owner = task.owner.unwrap();
    assert_eq!(fake.clone_calls(), 0);
    assert_eq!(pending(id).await, None);
    assert_eq!(
        *fake.filings.lock().unwrap(),
        [("host-a".into(), owner.thread_id, 1)]
    );
    let calls = fake.owner_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].title, "PPP-1 · Fix widget");
    assert_eq!(calls[0].model.effort.as_deref(), Some("high"));
    let events = fake.deliveries.lock().unwrap();
    let wake = events.iter().find(|e| e.wake).unwrap();
    assert_eq!(wake.event_kind, TaskEventKind::InstanceReady);
    let summary = wake.task.summary.as_deref().unwrap();
    for part in [
        "PPP-1",
        "task:show",
        "conn_thread_read",
        "Conn attaches each implementer and reviewer turn to this thread as a subagent and wakes you",
        "steer it with conn_thread_send",
        "Advance the task with task:step",
        "The Hub wakes you for its own outcomes",
        "Never attach these agents yourself, schedule polling monitors or use provider-native timers",
        "override_reason",
        "sccache",
        "Backlog task",
        "thread:mcp:00a20e45-02a5-4909-b4cc-fdbfb09d5d5b:c2d57744-2377-4e96-8ac8-f060cdcebf51:0",
        "--no-fail-fast",
    ] {
        assert!(summary.contains(part), "{summary}");
    }
    for forbidden in [
        "schedule_task",
        "bindToCurrentThread",
        "900000",
        "15-minute",
    ] {
        assert!(!summary.contains(forbidden), "{summary}");
    }
}

#[laravel::test(app = app)]
async fn a_bound_owner_is_silent_before_the_clone_and_survives_retry(_app: Application) {
    let fake = fake("awake").await;
    configure(&fake, selection("host-a")).await.unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.clone_gate.lock().unwrap() = Some(Arc::clone(&gate));
    fake.clone_succeeds.store(true, Ordering::SeqCst);
    let id = create(json!({})).await;
    sql("UPDATE tasks SET title = ?2 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .bind("界".repeat(255))
        .statement()
        .await
        .unwrap();
    tasks::update(id, &json!({"status": "todo"})).await.unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fake.clone_entered.notified(),
    )
    .await
    .unwrap();
    crate::deliveries::settled().await;
    assert_eq!(pending(id).await, None);
    assert_eq!(
        fake.owner_calls.lock().unwrap()[0].title.chars().count(),
        256
    );
    {
        let events = fake.deliveries.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, TaskEventKind::StateChanged);
        assert!(!events[0].wake);
    }
    gate.notify_one();
    settled(&fake).await;
    assert_eq!(fake.owner_calls.lock().unwrap().len(), 1);
}

#[laravel::test(app = app)]
async fn busy_owner_bound_with_pending_spawn_row_parks_instead_of_cloning(_app: Application) {
    let fake = fake("awake").await;
    configure(&fake, selection("host-a")).await.unwrap();
    let other = create(json!({"owner": thread("busy")})).await;
    running(other, 91).await;
    retry(&fake);
    let id = mac(&fake, 1).await;
    settled(&fake).await;
    assert_parked(id, UNAVAILABLE).await;
    assert!(pending(id).await.is_some());

    // Simulate a busy owner binding after admission (with the persisted spawn row still present),
    // then run the same admitted attempt through `ensure_owner` before cloning.
    let attempt = store::claim_attempt(id).await.unwrap().unwrap();
    tasks::update(id, &json!({"owner": thread("busy")}))
        .await
        .unwrap();
    let task = tasks::find(id).await.unwrap();
    assert!(task.owner.is_some());
    assert!(store::fence(id, &attempt).await.unwrap());
    let wait = lifecycle::ensure_owner_for_test(&fake.host(), &task, &attempt)
        .await
        .unwrap();
    assert_eq!(wait, Some(BUSY));
    assert_eq!(waits(id).await, BUSY);
    assert_eq!(pending(id).await, None);
    assert_eq!(fake.clone_calls(), 0);
    assert!(!store::start_record(id).await.unwrap().unwrap().slot_held);
}

#[laravel::test(app = app)]
async fn unbinding_during_clone_removes_the_copy_and_releases_the_reservation(_app: Application) {
    let fake = fake("awake").await;
    configure(&fake, selection("host-a")).await.unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.clone_gate.lock().unwrap() = Some(Arc::clone(&gate));
    fake.clone_succeeds.store(true, Ordering::SeqCst);
    let id = mac(&fake, 1).await;
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fake.clone_entered.notified(),
    )
    .await
    .unwrap();
    tasks::update(id, &json!({"owner": Value::Null}))
        .await
        .unwrap();
    gate.notify_one();
    settled(&fake).await;

    assert!(
        fake.calls().contains(&"instance_destroy"),
        "{:?}",
        fake.calls()
    );
    assert!(store::start_record(id).await.unwrap().is_none());
    let task = tasks::find(id).await.unwrap();
    assert_eq!(task.status, "todo");
    assert_eq!(
        task.attention.map(|a| a.reason),
        Some(crate::model::AttentionReason::StartFailed)
    );
    assert!(!store::unqueued_todo().await.unwrap().contains(&id));
}
