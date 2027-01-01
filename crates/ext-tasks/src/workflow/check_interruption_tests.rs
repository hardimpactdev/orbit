//! A `tasks.check` a Hub restart interrupted (`operation.interrupted`) starts again on [`reconcile`] instead of
//! flagging `check_failed`, sending the first check's order again so the node never runs it twice; a check that failed,
//! was cancelled or was cut off by a database restore is flagged as before, and a task with another hold keeps it
//! untouched.

use super::*;

/// Task `group` checks `HEAD` under the check Operation `operation`, which ended before the restart.
async fn checking(group: &Row, operation: Uuid) {
    let mut workflow = queue(group, Role::Implementer, None, "Fix it.")
        .await
        .unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: commit(HEAD),
        operation: Some(operation),
        corrected: false,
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
        corrected: false,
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

/// A check held inside `instance_check` until released, so tests wait for it to enter before interrupting or inspecting.
struct GatedCheck {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl GatedCheck {
    /// Waits until the gated check has entered `instance_check` and recorded its call.
    async fn wait_entered(&self, fake: &Fake) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .expect("the gated check enters instance_check");
        *fake.check_entered.lock().unwrap() = None;
    }

    fn release(&self) {
        self.release.notify_one();
    }
}

/// Holds the next check in flight until released, notifying once it has entered `instance_check`.
fn gate_next_check(fake: &Fake) -> GatedCheck {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    *fake.check_entered.lock().unwrap() = Some(Arc::clone(&entered));
    fake.check_gates
        .lock()
        .unwrap()
        .push_back(Some(Arc::clone(&release)));
    GatedCheck { entered, release }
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
    let gate = gate_next_check(&fake);

    reconcile(&host).await.unwrap();
    gate.wait_entered(&fake).await;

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
    gate.release();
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
    let workflow = queue(&group, Role::Implementer, None, "Fix it.")
        .await
        .unwrap();
    store::save(group.id, &workflow).await.unwrap();
    crate::workflow::review_guard_tests::deliver(group.id, "delivery", &commit(HEAD)).await;

    // A new check sends its own Operation's next order.
    let first_gate = gate_next_check(&fake);
    let pending = pending_check(group.id).await.unwrap().unwrap();
    {
        let _lock = host.lock(SLUG, &group.id.to_string()).await.unwrap();
        crate::check::start(&host, group.id, pending).await.unwrap();
    }
    first_gate.wait_entered(&fake).await;
    let [first] = <[Uuid; 1]>::try_from(fake.check_operations()).unwrap();
    assert_eq!(order_operations(&fake), [None]);
    assert_eq!(recorded_order(&fake, first), None);

    // A restart cuts it off while the node runs it: the recovered check sends its order again.
    fake.interrupt(first).await;
    let second_gate = gate_next_check(&fake);
    reconcile(&host).await.unwrap();
    second_gate.wait_entered(&fake).await;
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
    assert_eq!(recorded_order(&fake, third), Some(json!(first.to_string())));
    assert_eq!(attention(group.id).await, None);

    // Only the last check settles: one kept result, and the reviewer is asked once.
    let facts = fake.settle(third).await.unwrap();
    assert_eq!(order_operations(&fake), [None, Some(first), Some(first)]);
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
    wait_for_publication().await;
    assert!(fake.calls().ends_with(&[
        "export_task_branch",
        "push_task_branch",
        "ready_task_pull_request",
        "task_turn"
    ]));
    assert_eq!(
        fake.calls()
            .into_iter()
            .filter(|call| *call == "task_turn")
            .count(),
        1
    );
}

const COMMAND: &str = "make private-check TOKEN=synthetic-private-value";

/// The node's clean answer to a check of the objective commands `b` and `a`.
fn clean_answer() -> Checked {
    serde_json::from_value(json!({
        "exit_code": 0, "output": "",
        "objective_results": [
            {"id": "b", "status": "passed", "exit_code": 0, "output": "ok", "seconds": 0.5},
            {"id": "a", "status": "passed", "exit_code": 0, "output": "ok", "seconds": 0.5},
        ],
    }))
    .unwrap()
}

/// A task with two objective commands whose delivery is checked while the Project's check command is `before`. The Hub
/// restarts twice during the check, and the setting is `after` before the first recovery. `answer` settles the last
/// recovery. Returns the task and that recovery's Operation, once nothing of it runs any more.
async fn recovered_after_an_edit(
    fake: &Arc<Fake>,
    before: Option<&str>,
    after: Option<&str>,
    answer: Checked,
) -> (Row, OperationFacts) {
    let host = fake.host();
    let mut group = task_with_instance().await;
    group.objectives = Some(
        serde_json::from_value(json!([
            {"id": "b", "position": 1, "title": "B", "verify_command": "true"},
            {"id": "a", "position": 2, "title": "A", "verify_command": "true"},
        ]))
        .unwrap(),
    );
    tasks_store::save(&group, Utc::now()).await.unwrap();
    crate::check::set_command(group.project_id, &json!(before))
        .await
        .unwrap();
    let workflow = queue(&group, Role::Implementer, None, "Fix it.")
        .await
        .unwrap();
    store::save(group.id, &workflow).await.unwrap();
    let mut receipt = crate::workflow::review_guard_tests::delivery_of(&commit(HEAD));
    receipt["objective_evidence"] =
        json!([{"id": "b", "evidence": "Ran it."}, {"id": "a", "evidence": "Ran it."}]);
    crate::workflow::review_guard_tests::deliver_receipt(group.id, "delivery", &receipt).await;

    let first_gate = gate_next_check(fake);
    let pending = pending_check(group.id).await.unwrap().unwrap();
    {
        let _lock = host.lock(SLUG, &group.id.to_string()).await.unwrap();
        crate::check::start(&host, group.id, pending).await.unwrap();
    }
    first_gate.wait_entered(fake).await;
    let first = *fake.check_operations().last().unwrap();
    crate::check::set_command(group.project_id, &json!(after))
        .await
        .unwrap();
    fake.interrupt(first).await;
    let second_gate = gate_next_check(fake);
    reconcile(&host).await.unwrap();
    second_gate.wait_entered(fake).await;
    let second = *fake.check_operations().last().unwrap();
    fake.interrupt(second).await;
    // Only the last recovery lives long enough to get the node's answer.
    fake.check_results.lock().unwrap().push_back(Ok(answer));
    reconcile(&host).await.unwrap();
    let third = *fake.check_operations().last().unwrap();
    assert_eq!(fake.check_operations(), [first, second, third]);
    let facts = fake.settle(third).await.unwrap();
    assert_eq!(order_operations(fake), [None, Some(first), Some(first)]);
    for (_, kind, input) in fake.operation_inputs() {
        assert!(
            !input.to_string().contains("private"),
            "{kind} names no command: {input}"
        );
    }
    (group, facts)
}

/// The recovered check of [`recovered_after_an_edit`] keeps what the first order had, in its Operation, the one kept
/// row, the review and the pull request.
async fn assert_recovered(fake: &Fake, group: &Row, facts: &OperationFacts, status: &str) {
    let configured = status == "passed";
    assert_eq!(facts.status, OperationStatus::Succeeded, "{facts:?}");
    wait_for_publication().await;
    let rows = task_checks::list(group.id, None).await.unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let exit_code = if configured { json!(0) } else { Value::Null };
    assert_eq!(
        (&rows[0]["status"], &rows[0]["exit_code"]),
        (&json!(status), &exit_code)
    );
    assert_eq!(rows[0]["operation_id"], facts.id.to_string());
    let results = rows[0]["objective_results"].as_array().unwrap();
    let ids: Vec<_> = results.iter().map(|result| &result["id"]).collect();
    assert_eq!(ids, ["b", "a"]);
    let warning = "Warning — No Project check configured. Verified the clean checkout of the candidate commit and 2 passing objective commands.";
    let prompt = fake.prompts.lock().unwrap().last().unwrap().clone();
    let text = fake.pull_text.lock().unwrap().clone();
    assert!(prompt.contains("Independently review checked commit"));
    assert!(
        prompt.contains(&format!("  - Status: {status}")),
        "{prompt}"
    );
    for shown in [rows[0]["summary"].as_str().unwrap(), &prompt, &text] {
        assert_eq!(shown.contains(warning), !configured, "{shown}");
        assert!(!shown.contains("private"), "{shown}");
    }
    assert_eq!(
        text.contains("Local checks passed on"),
        configured,
        "{text}"
    );
}

#[laravel::test(app = app)]
async fn a_recovered_check_stays_unconfigured_when_a_command_was_added_meanwhile(
    _app: Application,
) {
    let fake = fake("awake").await;
    let (group, facts) = recovered_after_an_edit(&fake, None, Some(COMMAND), clean_answer()).await;
    assert_recovered(&fake, &group, &facts, "unconfigured").await;
    // A node that lost the first order runs what that order had, never the command added since.
    for call in &*fake.check_calls.lock().unwrap() {
        assert_eq!(call.command, None);
    }
}

#[laravel::test(app = app)]
async fn a_recovered_check_keeps_its_pass_when_the_command_was_removed_meanwhile(
    _app: Application,
) {
    let fake = fake("awake").await;
    let (group, facts) = recovered_after_an_edit(&fake, Some(COMMAND), None, clean_answer()).await;
    assert_recovered(&fake, &group, &facts, "passed").await;
}

/// The node lost the first order's result and the command it ran is gone: the check cannot be repeated. That is an
/// error a start checks again under today's setting, never a pass of the removed command or a failure of the commit.
#[laravel::test(app = app)]
async fn a_recovered_check_that_cannot_repeat_its_removed_command_is_an_error(_app: Application) {
    let fake = fake("awake").await;
    // The node runs whatever the order now names, as an agent without a result of the first one does.
    let ran = Checked {
        objective_results: vec![],
        exit_code: 1,
        output: format!("{}\n", crate::check::COMMAND_REMOVED),
        ..clean_answer()
    };
    let (group, facts) = recovered_after_an_edit(&fake, Some(COMMAND), None, ran).await;
    let resent = fake.check_calls.lock().unwrap()[2].command.clone().unwrap();
    let shell = std::process::Command::new("/bin/bash")
        .args(["-ec", &resent])
        .output()
        .unwrap();
    assert_eq!(shell.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(shell.stdout).unwrap().trim(),
        crate::check::COMMAND_REMOVED
    );
    assert_eq!(facts.status, OperationStatus::Failed);
    let rows = task_checks::list(group.id, None).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (&rows[0]["status"], &rows[0]["exit_code"]),
        (&json!("error"), &Value::Null)
    );
    assert_eq!(
        attention(group.id).await,
        Some(AttentionReason::CheckFailed)
    );

    // The failed check schedules a background park; wait for it to finish and wake back up before retrying.
    rested(&fake).await;
    fake.check_results
        .lock()
        .unwrap()
        .push_back(Ok(clean_answer()));
    assert!(!prepare_start(group.id).await.unwrap());
    let pending = pending_check(group.id).await.unwrap().unwrap();
    let host = fake.host();
    {
        let _lock = host.lock(SLUG, &group.id.to_string()).await.unwrap();
        crate::check::start(&host, group.id, pending).await.unwrap();
    }
    let again = *fake.check_operations().last().unwrap();
    assert_ne!(again, facts.id);
    fake.settle(again).await.unwrap();
    assert_eq!(order_operations(&fake).last(), Some(&None), "a new order");
    let rows = task_checks::list(group.id, None).await.unwrap();
    assert_eq!(rows[1]["status"], "unconfigured");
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

/// Task `group` waits in the check of delivery 1 at `HEAD` for its setup recovery `count`, as a setup failure leaves
/// it while the Hub's recovery timer runs.
async fn awaiting_setup_recovery(group: &Row, count: u8) {
    let mut workflow = queue(group, Role::Implementer, None, "Fix it.")
        .await
        .unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: commit(HEAD),
        operation: None,
        corrected: false,
    };
    workflow.setup_recoveries = Some(SetupRecoveries { handoff: 1, count });
    store::save(group.id, &workflow).await.unwrap();
}

async fn recovery_now(task: i64) -> Recovery {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    recovery(task, &workflow, &tasks::find(task).await.unwrap())
        .await
        .unwrap()
}

#[laravel::test(app = app)]
async fn a_restart_during_a_setup_recovery_backoff_runs_the_pending_check_without_spending_a_recovery(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    awaiting_setup_recovery(&group, 1).await;
    assert_eq!(recovery_now(group.id).await, Recovery::Check);
    assert!(check_start_pending(group.id).await.unwrap());

    // The check stays in flight, so its own result does not move the task on.
    let gate = gate_next_check(&fake);
    reconcile(&host).await.unwrap();
    gate.wait_entered(&fake).await;
    assert_eq!(fake.check_operations().len(), 1, "the pending check runs");
    assert_eq!(attention(group.id).await, None, "no check_failed flag");
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert_eq!(
        workflow.setup_recoveries,
        Some(SetupRecoveries {
            handoff: 1,
            count: 1
        }),
        "no recovery is spent"
    );
    assert!(matches!(
        workflow.step,
        Step::Checking {
            operation: Some(_),
            ..
        }
    ));
}

#[laravel::test(app = app)]
async fn a_setup_recovery_of_another_delivery_is_still_flagged_after_a_restart(_app: Application) {
    let group = task_with_instance().await;
    awaiting_setup_recovery(&group, 1).await;
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.setup_recoveries = Some(SetupRecoveries {
        handoff: 0,
        count: 1,
    });
    store::save(group.id, &workflow).await.unwrap();
    assert!(matches!(
        recovery_now(group.id).await,
        Recovery::Flag {
            reason: AttentionReason::CheckFailed,
            ..
        }
    ));
    assert!(!check_start_pending(group.id).await.unwrap());
}

#[laravel::test(app = app)]
async fn a_late_observation_does_not_start_a_check_waiting_out_its_setup_recovery(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    awaiting_setup_recovery(&group, 1).await;
    let late = |id: &str| Observation {
        instance_id: u64::try_from(INSTANCE).unwrap(),
        event_id: id.into(),
        thread_id: "another-thread".into(),
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event: super::super::tests::finished("run-late"),
    };
    observe(Arc::clone(&host), &late("late-1")).await.unwrap();
    assert!(fake.check_operations().is_empty(), "the backoff holds");
    assert_eq!(setup_recovery_attempt(group.id, 1).await.unwrap(), Some(1));

    // Without a setup recovery the same observation starts the pending check, as before.
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.setup_recoveries = None;
    store::save(group.id, &workflow).await.unwrap();
    observe(Arc::clone(&host), &late("late-2")).await.unwrap();
    assert_eq!(fake.check_operations().len(), 1);
}

#[laravel::test(app = app)]
async fn a_late_observation_does_not_restart_a_check_whose_setup_recoveries_are_spent(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    // Three setup failures in a row: the recoveries are spent and the task waits for `task:start`.
    awaiting_setup_recovery(&group, SETUP_FAILURE_RECOVERY_LIMIT + 1).await;
    check_attention(
        group.id,
        "The Project check could not set up 3 times in a row.",
    )
    .await
    .unwrap();
    assert_eq!(setup_recovery_attempt(group.id, 1).await.unwrap(), None);

    let late = Observation {
        instance_id: u64::try_from(INSTANCE).unwrap(),
        event_id: "late-after-cap".into(),
        thread_id: "another-thread".into(),
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event: super::super::tests::finished("run-late"),
    };
    observe(Arc::clone(&host), &late).await.unwrap();
    assert!(fake.check_operations().is_empty(), "the cap holds");
    assert_eq!(
        attention(group.id).await,
        Some(AttentionReason::CheckFailed)
    );
    assert!(matches!(
        store::workflow(group.id).await.unwrap().unwrap().step,
        Step::Checking {
            operation: None,
            ..
        }
    ));
}
