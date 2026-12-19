//! A `tasks.check` a Gateway restart interrupted (`operation.interrupted`) starts again on [`reconcile`] instead of
//! flagging `check_failed`, sending the first check's order again so the node never runs it twice; a check that failed,
//! was cancelled or was cut off by a database restore is flagged as before, and a task with another hold keeps it
//! untouched.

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

/// The `order_operation` each `instance.check` call named, in order.
fn order_operations(fake: &Fake) -> Vec<Option<Uuid>> {
    fake.check_calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.order_operation)
        .collect()
}

/// The `order_operation` Operation `id` recorded in its input.
fn recorded_order(fake: &Fake, id: Uuid) -> Option<Value> {
    fake.operation_inputs()
        .into_iter()
        .find(|(op, ..)| *op == id)
        .and_then(|(_, _, input)| input.get("order_operation").cloned())
}

/// Holds the next check in flight until the returned gate is notified.
fn gate_next_check(fake: &Fake) -> Arc<tokio::sync::Notify> {
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.check_gates
        .lock()
        .unwrap()
        .push_back(Some(Arc::clone(&gate)));
    gate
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
    // It sends the interrupted check's order again, and records whose.
    assert_eq!(order_operations(&fake), [Some(interrupted)]);
    assert_eq!(
        recorded_order(&fake, restarted),
        Some(json!(interrupted.to_string()))
    );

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
async fn consecutive_restarts_keep_sending_the_first_checks_order(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let mut workflow = queue(
        &group,
        &group,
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
        operation: None,
    };
    store::save(group.id, &workflow).await.unwrap();

    // A new check sends its own Operation's next order.
    let _first_gate = gate_next_check(&fake);
    let pending = pending_check(group.id).await.unwrap().unwrap();
    crate::check::start(&host, group.id, pending).await.unwrap();
    let [first] = <[Uuid; 1]>::try_from(fake.check_operations()).unwrap();
    assert_eq!(order_operations(&fake), [None]);
    assert_eq!(recorded_order(&fake, first), None);

    // A restart cuts it off while the node runs it: the recovered check sends its order again.
    fake.interrupt(first).await;
    let _second_gate = gate_next_check(&fake);
    reconcile(&host).await.unwrap();
    let second = *fake.check_operations().last().unwrap();
    assert_ne!(second, first);
    assert_eq!(order_operations(&fake), [None, Some(first)]);
    assert_eq!(
        recorded_order(&fake, second),
        Some(json!(first.to_string()))
    );

    // A second restart cuts off the recovered check: still the first check's order, never the second's.
    fake.interrupt(second).await;
    reconcile(&host).await.unwrap();
    let third = *fake.check_operations().last().unwrap();
    assert_eq!(fake.check_operations(), [first, second, third]);
    assert_eq!(order_operations(&fake), [None, Some(first), Some(first)]);
    assert_eq!(recorded_order(&fake, third), Some(json!(first.to_string())));
    assert_eq!(attention(group.id).await, None);

    // Only the last check settles: one kept result, and the reviewer is asked once.
    let facts = fake.settle(third).await.unwrap();
    assert_eq!(
        facts.status,
        OperationStatus::Succeeded,
        "{:?}",
        facts.error
    );
    let kept = tasks_store::sql("SELECT COUNT(*) FROM task_checks WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(kept, Some(1));
    assert_eq!(
        fake.calls()
            .into_iter()
            .filter(|call| *call == "task_turn")
            .count(),
        1
    );
}

#[laravel::test(app = app)]
async fn another_hold_stays_untouched_by_an_interrupted_check(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let interrupted = fake.ended_operation(
        "tasks.check",
        OperationStatus::Failed,
        Some("operation.interrupted"),
    );
    checking(&group, interrupted).await;
    for (reason, message) in [
        (AttentionReason::NodeOffline, "The node is offline."),
        (
            AttentionReason::PullRequestMerged,
            "The pull request merged while the task ran.",
        ),
    ] {
        tasks_store::clear(group.id, Utc::now()).await.unwrap();
        tasks_store::flag(group.id, reason, Some(message), Utc::now())
            .await
            .unwrap();
        let before = tasks::find(group.id).await.unwrap().attention.unwrap();

        reconcile(&host).await.unwrap();

        // No check runs while the other hold stands, and the hold keeps its reason, message and time.
        let after = tasks::find(group.id).await.unwrap().attention.unwrap();
        assert_eq!(
            (after.reason, after.message.as_deref(), after.since),
            (reason, Some(message), before.since),
            "{reason:?}"
        );
        assert_eq!(fake.check_operations(), [interrupted], "{reason:?}");
        assert!(fake.check_calls.lock().unwrap().is_empty(), "{reason:?}");
        assert_eq!(
            pending_check(group.id).await.unwrap().unwrap().operation,
            Some(interrupted),
            "{reason:?}"
        );
    }
}
