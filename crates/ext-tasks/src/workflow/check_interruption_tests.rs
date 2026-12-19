//! A `tasks.check` a Gateway restart interrupted (`operation.interrupted`) starts again on [`reconcile`] instead of
//! flagging `check_failed`; a check that failed, was cancelled or was cut off by a database restore is flagged as
//! before, and a task with another hold never restarts it.

use super::*;

/// Task `group` checks `HEAD` under the check Operation `operation`, which ended before the restart.
async fn checking(group: &Row, operation: Uuid) {
    let mut workflow = queue(
        group,
        group,
        TaskOrchestration::default(),
        Role::Implementer,
        None,
        "Fix it.",
    )
    .await
    .unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: commit(HEAD),
        operation: Some(operation),
    };
    store::save(group.id, &workflow).await.unwrap();
}

/// Points task `task`'s check at `operation` again.
async fn check_operation(task: i64, operation: Uuid) {
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: commit(HEAD),
        operation: Some(operation),
    };
    store::save(task, &workflow).await.unwrap();
}

async fn attention(task: i64) -> Option<AttentionReason> {
    tasks::find(task)
        .await
        .unwrap()
        .attention
        .map(|attention| attention.reason)
}

#[laravel::test(app = app)]
async fn an_interrupted_check_restarts_on_reconcile_without_flagging(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let interrupted = fake.ended_operation(
        "tasks.check",
        OperationStatus::Failed,
        Some("operation.interrupted"),
    );
    checking(&group, interrupted).await;
    // The restarted check stays in flight while the test looks.
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.check_gates
        .lock()
        .unwrap()
        .push_back(Some(Arc::clone(&gate)));

    reconcile(&host).await.unwrap();

    let operations = fake.check_operations();
    assert_eq!(operations.len(), 2, "{operations:?}");
    assert_eq!(operations[0], interrupted);
    let restarted = operations[1];
    assert_eq!(
        pending_check(group.id).await.unwrap().unwrap().operation,
        Some(restarted)
    );
    assert_eq!(attention(group.id).await, None);

    // The restarted check ends as any check does.
    gate.notify_one();
    let facts = fake.settle(restarted).await.unwrap();
    assert_eq!(facts.status, OperationStatus::Succeeded);
    assert_eq!(fake.check_operations().len(), 2);
}

#[laravel::test(app = app)]
async fn a_failed_cancelled_or_restore_interrupted_check_still_flags_check_failed(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    let group = task_with_instance().await;
    checking(&group, Uuid::new_v4()).await;
    for (kind, code) in [
        ("tasks.check", Some("instance.check_unavailable")),
        ("tasks.check", None),
        ("tasks.check", Some("operation.cancelled")),
        (
            "tasks.check",
            Some("operation.interrupted_by_database_restore"),
        ),
        // An interruption of another kind is no check to restart.
        ("tasks.publish", Some("operation.interrupted")),
    ] {
        tasks_store::clear(group.id, Utc::now()).await.unwrap();
        let ended = fake.ended_operation(kind, OperationStatus::Failed, code);
        check_operation(group.id, ended).await;
        let before = fake.check_operations();

        reconcile(&host).await.unwrap();

        assert_eq!(fake.check_operations(), before, "{kind} {code:?}");
        assert_eq!(
            attention(group.id).await,
            Some(AttentionReason::CheckFailed),
            "{kind} {code:?}"
        );
        assert_eq!(
            pending_check(group.id).await.unwrap().unwrap().operation,
            Some(ended),
            "{kind} {code:?}"
        );
    }
}

#[laravel::test(app = app)]
async fn a_task_with_another_hold_never_restarts_its_interrupted_check(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let interrupted = fake.ended_operation(
        "tasks.check",
        OperationStatus::Failed,
        Some("operation.interrupted"),
    );
    checking(&group, interrupted).await;
    tasks_store::flag(
        group.id,
        AttentionReason::NodeOffline,
        Some("The node is offline."),
        Utc::now(),
    )
    .await
    .unwrap();

    reconcile(&host).await.unwrap();

    // No check runs while the other hold stands; the restart flags the stopped check as it did before.
    assert_eq!(fake.check_operations(), [interrupted]);
    assert!(fake.check_calls.lock().unwrap().is_empty());
    assert_eq!(
        pending_check(group.id).await.unwrap().unwrap().operation,
        Some(interrupted)
    );
    assert_eq!(
        attention(group.id).await,
        Some(AttentionReason::CheckFailed)
    );
}
