//! Automatic retries (`task_retries`, [`crate::retries`]) against the wake tests' fake Host: a transient failure records
//! its retry beside its flag, the tick runs it within the kind's budget and clears both on success, a spent budget
//! leaves the flag for its manual verb, and holds or judgment calls never retry.

use orbit_extension::task_pull_requests::TaskPullRequests as _;

use crate::retries::{self, RetryKind};

use super::*;

/// Far enough ahead that every waiting retry is due.
fn later() -> DateTime<Utc> {
    Utc::now() + TimeDelta::hours(2)
}

async fn retry(task: i64, kind: RetryKind) -> Option<retries::Retry> {
    retries::get(task, kind).await.unwrap()
}

async fn rows(task: i64) -> i64 {
    tasks_store::sql("SELECT COUNT(*) FROM task_retries WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap_or_default()
}

/// Settles every Operation the background steps start until `done` holds, or fails after a while.
async fn until<F, Fut>(fake: &Fake, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..600 {
        let running: Vec<Uuid> = fake
            .operations
            .lock()
            .unwrap()
            .iter()
            .filter(|run| run.job.is_some())
            .map(|run| run.facts.id)
            .collect();
        for id in running {
            fake.settle(id).await;
        }
        if done().await {
            // Let the step's last transaction and any follow-up it spawned run.
            tokio::time::sleep(Duration::from_millis(30)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the background step did not finish: {:?}", fake.calls());
}

fn refused() -> Refusal {
    Refusal::new(502, "github.unavailable", "GitHub did not answer.")
}

/// `group` waits for review on an approval whose automatic publication GitHub refuses once.
async fn failed_publication(fake: &Arc<Fake>, group: &Row) {
    approved_unpublished(group, None).await;
    *fake.publish_refusal.lock().unwrap() = Some(refused());
    publish::schedule(fake.host(), group.id);
    until(fake, || async {
        retry(group.id, RetryKind::Publish).await.is_some()
    })
    .await;
}

#[laravel::test(app = app)]
async fn a_failed_publication_retries_within_its_budget_and_clears_on_success(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    failed_publication(&fake, &group).await;

    // The flag stays while the retry waits for its first backoff.
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::PublishFailed));
    let waiting = retry(group.id, RetryKind::Publish).await.unwrap();
    assert_eq!(waiting.attempts, 0);
    assert_eq!(
        waiting.last_error.as_deref(),
        Some("GitHub did not answer.")
    );
    retries::tick(&host).await.unwrap();
    assert_eq!(
        retry(group.id, RetryKind::Publish).await.unwrap().attempts,
        0
    );

    // Due: the tick publishes again, and the success clears the flag and the row.
    *fake.publish_refusal.lock().unwrap() = None;
    retries::tick_at(&host, later()).await.unwrap();
    until(&fake, || async {
        publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    })
    .await;
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert_eq!(rows(group.id).await, 0);
}

#[laravel::test(app = app)]
async fn repeated_publication_failures_stop_at_the_budget_and_keep_the_flag(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    failed_publication(&fake, &group).await;

    let budget = RetryKind::Publish.policy().max_attempts;
    let pushes = || {
        fake.calls()
            .iter()
            .filter(|call| **call == "ready_task_pull_request")
            .count()
    };
    for attempt in 1..=budget {
        let before = pushes();
        retries::tick_at(&host, later() + TimeDelta::hours(i64::from(attempt)))
            .await
            .unwrap();
        until(&fake, || async { pushes() > before }).await;
        let waiting = retry(group.id, RetryKind::Publish).await.unwrap();
        assert_eq!(waiting.attempts, attempt);
    }
    // Spent: the row goes, nothing is published, and the flag says so and names the manual verb.
    let before = pushes();
    retries::tick_at(&host, later() + TimeDelta::days(1))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(pushes(), before);
    assert!(retry(group.id, RetryKind::Publish).await.is_none());
    let task = tasks::find(group.id).await.unwrap();
    let flag = task.attention.unwrap();
    assert_eq!(flag.reason, AttentionReason::PublishFailed);
    let message = flag.message.unwrap();
    assert!(message.contains(retries::EXHAUSTED), "{message}");
    assert!(
        !publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    );
}

#[laravel::test(app = app)]
async fn a_conflict_round_publish_failed_is_never_retried_automatically(_app: Application) {
    let group = task_with_instance().await;
    approved_unpublished(&group, None).await;
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.merge_round = Some(MergeRound {
        head: commit(HEAD),
        base: commit(BASE),
        base_branch: "main".into(),
    });
    store::save(group.id, &workflow).await.unwrap();
    let fake = fake("awake").await;
    *fake.publish_refusal.lock().unwrap() = Some(refused());

    publish::release(&fake.host(), group.id).await.unwrap_err();
    assert!(
        fake.calls().contains(&"ready_task_pull_request"),
        "{:?}",
        fake.calls()
    );

    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::PublishFailed)
    );
    assert_eq!(rows(group.id).await, 0);
}

#[laravel::test(app = app)]
async fn a_failed_wake_retries_when_its_node_agent_returns(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    *fake.wake_error.lock().unwrap() = Some("instance.container_start_failed".into());
    let host = fake.host();
    feedback_round(&host, &group).await;
    woken(&fake).await;

    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::WakeFailed));
    let waiting = retry(group.id, RetryKind::Wake).await.unwrap();
    assert_eq!(waiting.node.as_deref(), Some("dev"));
    assert_eq!(waiting.attempts, 0);

    // The node's agent is back: the retry is due at once, wakes the task instance and sends the kept round.
    *fake.wake_error.lock().unwrap() = None;
    retries::tick_for_node(&host, "dev").await.unwrap();
    until(&fake, || async { fake.calls().contains(&"task_turn") }).await;
    assert_eq!(
        fake.calls(),
        ["instance_wake", "instance_wake", "task_turn"]
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert_eq!(rows(group.id).await, 0);
}

fn cleanup_attempts(fake: &Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|call| **call == "instance_destroy")
        .count()
}

async fn failed_cleanup(message: &str) -> (Arc<Fake>, i64) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    let fake = fake("awake").await;
    *fake.destroy_refusal.lock().unwrap() = Some(Refusal::new(503, "node.unavailable", message));

    crate::merged::schedule(group.id).await;
    until(&fake, || async {
        retry(group.id, RetryKind::Cleanup).await.is_some()
    })
    .await;
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::CleanupFailed));
    assert_eq!(tasks::status_of(&task).unwrap(), TaskStatus::Completed);
    assert!(task.ended_at.is_some());
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_some()
    );

    (fake, group.id)
}

async fn completed_cleanup(fake: &Fake, task: i64) {
    until(fake, || async {
        tasks_store::task_instance(task).await.unwrap().is_none()
            && attention(&tasks::find(task).await.unwrap()).is_none()
    })
    .await;
    let ended = tasks::find(task).await.unwrap();
    assert_eq!(tasks::status_of(&ended).unwrap(), TaskStatus::Completed);
    assert_eq!(rows(task).await, 0);
}

async fn spend_cleanup_budget(task: i64) {
    tasks_store::sql(
        "UPDATE task_retries SET attempts = ?2 WHERE task_id = ?1 AND kind = 'cleanup'",
    )
    .unwrap()
    .bind(task)
    .bind(i64::from(RetryKind::Cleanup.policy().max_attempts))
    .statement()
    .await
    .unwrap();
}

async fn dev_returned() {
    orbit_extension::Extension::node_agent_returned(&crate::Tasks, "dev")
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn a_failed_cleanup_after_a_merge_retries_and_ends_the_task(_app: Application) {
    let (fake, task) = failed_cleanup("Node dev is offline.  ").await;
    let attention = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(
        attention.message.as_deref(),
        Some(
            "The pull request merged, but the task Instance could not be removed: Node dev is offline. Use task:complete to retry."
        )
    );
    assert_eq!(
        retry(task, RetryKind::Cleanup)
            .await
            .unwrap()
            .node
            .as_deref(),
        Some("dev")
    );

    *fake.destroy_refusal.lock().unwrap() = None;
    retries::tick_at(&fake.host(), later()).await.unwrap();
    completed_cleanup(&fake, task).await;
}

#[laravel::test(app = app)]
async fn only_the_hosting_node_brings_a_waiting_cleanup_forward(_app: Application) {
    let (fake, task) = failed_cleanup("node dev is offline").await;
    let attention = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(
        attention.message.as_deref(),
        Some(
            "The pull request merged, but the task Instance could not be removed: node dev is offline. Use task:complete to retry."
        )
    );

    // Even an already-due cleanup on `dev` must not run when an unrelated node returns.
    tasks_store::sql(
        "UPDATE task_retries SET next_at = ?2 WHERE task_id = ?1 AND kind = 'cleanup'",
    )
    .unwrap()
    .bind(task)
    .bind(tasks_store::ts(Utc::now() - TimeDelta::minutes(1)))
    .statement()
    .await
    .unwrap();
    *fake.destroy_refusal.lock().unwrap() = None;
    retries::tick_for_node(&fake.host(), "other").await.unwrap();
    orbit_extension::Extension::background_settled(&crate::Tasks).await;
    assert_eq!(retry(task, RetryKind::Cleanup).await.unwrap().attempts, 0);
    assert_eq!(cleanup_attempts(&fake), 1);

    dev_returned().await;
    completed_cleanup(&fake, task).await;
}

#[laravel::test(app = app)]
async fn node_return_backfills_the_host_and_keeps_remaining_budget(_app: Application) {
    let (fake, task) = failed_cleanup("Node dev is offline.").await;
    // Older rows have no node. The task Instance still identifies its host and keeps remaining budget.
    tasks_store::sql("UPDATE task_retries SET node = NULL, attempts = 2 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    dev_returned().await;
    until(&fake, || async {
        cleanup_attempts(&fake) == 2
            && retry(task, RetryKind::Cleanup)
                .await
                .is_some_and(|r| r.last_error.is_some())
    })
    .await;
    let waiting = retry(task, RetryKind::Cleanup).await.unwrap();
    assert_eq!(waiting.node.as_deref(), Some("dev"));
    assert_eq!(waiting.attempts, 3);
}

#[laravel::test(app = app)]
async fn node_return_skips_busy_cleanup_without_recreating_cleared_retries(_app: Application) {
    let (fake, task) = failed_cleanup("Node dev is offline.").await;
    // Simulate a manual `task:complete` that holds the task lock and already cleared retries.
    retries::clear(task).await.unwrap();
    fake.busy.lock().unwrap().push(task.to_string());
    dev_returned().await;
    orbit_extension::Extension::background_settled(&crate::Tasks).await;
    assert_eq!(rows(task).await, 0);
    assert_eq!(cleanup_attempts(&fake), 1);

    // If that manual attempt fails, it gets a fresh retry budget (`attempts = 0`).
    fake.busy.lock().unwrap().clear();
    let refused = lifecycle::end(
        fake.host(),
        task,
        lifecycle::End::Complete,
        crate::teardown::EndInput::default(),
    )
    .await
    .unwrap();
    let op = fake.operation_inputs().last().unwrap().0;
    assert!(refused.status().is_success());
    let settled = fake.settle(op).await.unwrap();
    assert_eq!(settled.status, OperationStatus::Failed);
    let fresh = retry(task, RetryKind::Cleanup).await.unwrap();
    assert_eq!(fresh.attempts, 0);
    assert_eq!(fresh.node.as_deref(), Some("dev"));
}

#[laravel::test(app = app)]
async fn manual_complete_during_node_return_handoff_supersedes_queued_cleanup(_app: Application) {
    let (fake, task) = failed_cleanup("Node dev is offline.").await;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    fake.task_lock_barriers
        .lock()
        .unwrap()
        .insert(task.to_string(), Arc::clone(&barrier));

    // Node return claims attempt 1 and spawns `MergedHead::Cleanup(1)`, which pauses at the task lock barrier.
    dev_returned().await;
    let claimed = retry(task, RetryKind::Cleanup).await.unwrap();
    assert_eq!((claimed.attempts, claimed.last_error), (1, None));

    // While the spawned cleanup waits to reacquire the lock, manual `task:complete` runs and fails,
    // replacing the claim with a fresh automatic retry budget (`attempts = 0`).
    let response = lifecycle::end(
        fake.host(),
        task,
        lifecycle::End::Complete,
        crate::teardown::EndInput::default(),
    )
    .await
    .unwrap();
    let op = fake.operation_inputs().last().unwrap().0;
    assert!(response.status().is_success());
    assert_eq!(
        fake.settle(op).await.unwrap().status,
        OperationStatus::Failed
    );
    assert_eq!(cleanup_attempts(&fake), 2);
    let fresh = retry(task, RetryKind::Cleanup).await.unwrap();
    assert_eq!(fresh.attempts, 0);
    assert!(fresh.last_error.is_some());

    // Releasing the queued node-return cleanup must observe the superseded claim and bow out.
    tokio::time::timeout(Duration::from_secs(5), barrier.wait())
        .await
        .expect("queued cleanup waits at task lock barrier");
    orbit_extension::Extension::background_settled(&crate::Tasks).await;
    assert_eq!(cleanup_attempts(&fake), 2);
    let after = retry(task, RetryKind::Cleanup).await.unwrap();
    assert_eq!(after.attempts, 0);
    assert!(after.last_error.is_some());
}

#[laravel::test(app = app)]
async fn node_return_retries_cleanup_during_the_final_backoff(_app: Application) {
    let (fake, task) = failed_cleanup("Node dev is offline.").await;
    spend_cleanup_budget(task).await;
    *fake.destroy_refusal.lock().unwrap() = None;
    dev_returned().await;
    completed_cleanup(&fake, task).await;
}

#[laravel::test(app = app)]
async fn a_failed_retry_on_node_return_does_not_restart_budget_or_repeat_owner_wakes(
    _app: Application,
) {
    let group = task_with_instance().await;
    published(&group).await;
    let sibling = todo_task("Sibling").await;
    tasks_store::sql(
        "UPDATE tasks SET owner_environment_id = ?2, owner_thread_id = ?3 WHERE id IN (?1, ?4)",
    )
    .unwrap()
    .bind(group.id)
    .bind("env")
    .bind("thread-1")
    .bind(sibling)
    .statement()
    .await
    .unwrap();
    let fake = fake("awake").await;
    tasks::transaction(async {
        crate::deliveries::observe(group.id).await?;
        crate::deliveries::observe(sibling).await
    })
    .await
    .unwrap();
    crate::deliveries::settled().await;

    tasks_store::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    *fake.destroy_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "node.unavailable",
        "Node dev is offline.",
    ));
    crate::merged::schedule(group.id).await;
    until(&fake, || async {
        retry(group.id, RetryKind::Cleanup).await.is_some()
    })
    .await;
    crate::deliveries::settled().await;
    let task = group.id;
    let merged_events = || {
        fake.deliveries
            .lock()
            .unwrap()
            .iter()
            .filter(|event| {
                event.task.task_id == task
                    && event.event_kind == orbit_proto::conn::TaskEventKind::Merged
            })
            .count()
    };
    let attention_wakes = || {
        fake.deliveries
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.task.task_id == task && event.wake && event.task.needs_attention)
            .count()
    };
    // Completion already notified the owner once; async cleanup failure emits no duplicate wake.
    assert_eq!(merged_events(), 1);
    assert_eq!(attention_wakes(), 0);

    // Exhaust the automatic cleanup budget: surfaces operator problem without waking the owner again.
    spend_cleanup_budget(task).await;
    retries::tick_at(&fake.host(), later()).await.unwrap();
    crate::deliveries::settled().await;
    assert_eq!(rows(task).await, 0);
    assert_eq!(merged_events(), 1);
    assert_eq!(attention_wakes(), 0);

    // Node returns while removal still fails: one attempt runs, leaves no retry row, keeps the
    // exhausted notice, and never emits a duplicate owner wake even when a sibling task changes.
    *fake.destroy_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "node.unavailable",
        "node dev is still offline",
    ));
    dev_returned().await;
    until(&fake, || async { cleanup_attempts(&fake) == 2 }).await;
    orbit_extension::Extension::background_settled(&crate::Tasks).await;
    tasks::transaction(crate::deliveries::observe(sibling))
        .await
        .unwrap();
    crate::deliveries::settled().await;

    assert_eq!(rows(task).await, 0);
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["problem"]["cause"], "Cleanup failed");
    assert_eq!(
        shown["attention"]["message"],
        format!(
            "The pull request merged, but the task Instance could not be removed: node dev is still offline. Use task:complete to retry. {}",
            retries::EXHAUSTED
        )
    );
    retries::tick_at(&fake.host(), later()).await.unwrap();
    crate::deliveries::settled().await;
    assert_eq!(rows(task).await, 0);
    assert_eq!(cleanup_attempts(&fake), 2);
    assert_eq!(merged_events(), 1);
    assert_eq!(attention_wakes(), 0);
}

#[laravel::test(app = app)]
async fn node_return_leaves_an_in_flight_cleanup_alone(_app: Application) {
    let (fake, task) = failed_cleanup("Node dev is offline.").await;
    let waiting = retry(task, RetryKind::Cleanup).await.unwrap();
    assert!(retries::claim(&waiting, later()).await.unwrap());
    let claimed = retry(task, RetryKind::Cleanup).await.unwrap();
    assert!(claimed.last_error.is_none());
    dev_returned().await;
    assert_eq!(retry(task, RetryKind::Cleanup).await.unwrap(), claimed);
    assert!(!retries::due(Utc::now()).await.unwrap().contains(&claimed));
    assert_eq!(cleanup_attempts(&fake), 1);
}

/// A repeated merged delivery (as the merge queue's tick sends it too) and Hub start, for task `group`.
async fn merged_again(fake: &Fake, group: &Row) {
    use orbit_extension::Extension as _;

    let before = fake.operations.lock().unwrap().len();
    crate::merged::PullRequests
        .merged(
            group.project_id,
            7,
            Some("main".into()),
            Some(commit(HEAD)),
            None,
            Some(Utc::now()),
        )
        .await
        .unwrap();
    crate::merged::reconcile().await.unwrap();
    crate::merged::schedule(group.id).await;
    crate::Tasks.background_settled().await;
    assert_eq!(fake.operations.lock().unwrap().len(), before);
}

#[laravel::test(app = app)]
async fn only_the_retry_runs_a_failed_cleanup_again_not_a_repeated_merge(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.destroy_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "node.unavailable",
        "Node dev is offline.",
    ));
    // The first merged delivery, with no flag yet, completes the task and attempts cleanup once.
    crate::merged::PullRequests
        .merged(
            group.project_id,
            7,
            Some("main".into()),
            Some(commit(HEAD)),
            None,
            Some(Utc::now()),
        )
        .await
        .unwrap();
    until(&fake, || async {
        retry(group.id, RetryKind::Cleanup).await.is_some()
    })
    .await;
    assert_eq!(cleanup_attempts(&fake), 1);

    // A removal would succeed now, yet while the retry waits for its backoff nothing else runs cleanup again.
    *fake.destroy_refusal.lock().unwrap() = None;
    merged_again(&fake, &group).await;
    assert_eq!(cleanup_attempts(&fake), 1);
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&task).unwrap(), TaskStatus::Completed);
    assert!(task.ended_at.is_some());
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(attention(&task), Some(AttentionReason::CleanupFailed));
    assert_eq!(
        retry(group.id, RetryKind::Cleanup).await.unwrap().attempts,
        0
    );

    // A spent budget drops the retry and keeps the flag: still nothing else runs cleanup again.
    spend_cleanup_budget(group.id).await;
    retries::tick_at(&host, later()).await.unwrap();
    assert_eq!(rows(group.id).await, 0);
    merged_again(&fake, &group).await;
    assert_eq!(cleanup_attempts(&fake), 1);
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&task).unwrap(), TaskStatus::Completed);
    assert!(task.ended_at.is_some());
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(attention(&task), Some(AttentionReason::CleanupFailed));

    assert!(
        task.attention
            .unwrap()
            .message
            .unwrap()
            .contains(retries::EXHAUSTED)
    );

    // The host's return grants one cleanup attempt even after the retry row is gone.
    dev_returned().await;
    completed_cleanup(&fake, group.id).await;
    assert_eq!(cleanup_attempts(&fake), 2);
}

#[laravel::test(app = app)]
async fn unanswered_probes_flag_node_offline_and_an_answer_clears_their_count(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Unknown);

    // Two unanswered probes are counted, then an answer drops the count.
    for expected in 1..=2 {
        assert!(
            !reconcile_active_turn(&host, group.id, Utc::now())
                .await
                .unwrap()
        );
        let waiting = retry(group.id, RetryKind::Probe).await.unwrap();
        assert_eq!(waiting.attempts, expected);
        assert_eq!(waiting.node.as_deref(), Some("dev"));
    }
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
        usage: None,
        line_diff: None,
        activity: None,
    });
    reconcile_active_turn(&host, group.id, Utc::now())
        .await
        .unwrap();
    assert!(retry(group.id, RetryKind::Probe).await.is_none());
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);

    // The budget of unanswered probes in a row flags `node_offline`, which never parks, and the turn is kept.
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Unknown);
    let budget = RetryKind::Probe.policy().max_attempts;
    for _ in 1..budget {
        reconcile_active_turn(&host, group.id, Utc::now())
            .await
            .unwrap();
        assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    }
    // The last probe comes from the retry tick.
    retries::tick_at(&host, later()).await.unwrap();
    let task = tasks::find(group.id).await.unwrap();
    let flag = task.attention.unwrap();
    assert_eq!(flag.reason, AttentionReason::NodeOffline);
    assert!(flag.message.unwrap().contains("task:start"));
    assert!(!is_parkable_attention_reason(AttentionReason::NodeOffline));
    assert_eq!(rows(group.id).await, 0);
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
    // Expired, it counts nothing more and nothing retries it.
    reconcile_active_turn(&host, group.id, Utc::now())
        .await
        .unwrap();
    assert_eq!(rows(group.id).await, 0);

    // The node answers again with the turn running: the flag clears.
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Active {
        usage: None,
        line_diff: None,
        activity: None,
    });
    reconcile_active_turn(&host, group.id, Utc::now())
        .await
        .unwrap();
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

async fn observe_owner(fake: &Fake, task: i64) {
    tasks_store::sql(
        "UPDATE tasks SET owner_environment_id = 'env-1', owner_thread_id = 'owner' WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .statement()
    .await
    .unwrap();
    tasks::transaction(changed(task)).await.unwrap();
    crate::deliveries::settled().await;
    fake.deliveries.lock().unwrap().clear();
}

async fn no_failure_wake(fake: &Fake, task: i64) {
    crate::deliveries::settled().await;
    let count = tasks_store::sql(
        "SELECT COUNT(*) FROM task_deliveries WHERE task_id = ?1
         AND kind IN ('start_failed', 'turn_failed', 'publish_failed', 'needs_attention')",
    )
    .unwrap()
    .bind(task)
    .scalar::<i64>()
    .await
    .unwrap();
    assert_eq!(count, Some(0));
    assert!(
        fake.deliveries
            .lock()
            .unwrap()
            .iter()
            .all(|event| !event.wake || !event.task.needs_attention)
    );
}

#[laravel::test(app = app)]
async fn a_spent_stall_resend_wakes_on_permanent_refusal(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    observe_owner(&fake, task).await;
    let (agent, _) = active_turn(task).await;
    fail_active_turn(
        task,
        agent,
        "The turn stalled.",
        StallRecovery::RetryOnce,
        Found::Ended(TurnFailureReason::Stalled),
    )
    .await
    .unwrap();
    no_failure_wake(&fake, task).await;
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        422,
        orbit_proto::rpc::TASK_MODEL_REFUSED,
        "The model is not available.",
    ));
    retries::tick_at(&fake.host(), later()).await.unwrap();
    let spent = retry(task, RetryKind::StalledTurn).await.unwrap();
    assert_eq!((spent.attempts, spent.last_error), (1, None));
    assert!(retry(task, RetryKind::TurnDispatch).await.is_none());
    crate::deliveries::settled().await;
    let events = fake.deliveries.lock().unwrap();
    let wakes: Vec<_> = events.iter().filter(|event| event.wake).collect();
    assert_eq!(wakes.len(), 1);
    assert!(wakes[0].event_key.ends_with(":turn_failed"));
}

/// The owner follows the run as a subagent, but Conn never reports an end of a run that hangs.
#[laravel::test(app = app)]
async fn a_stalled_attached_run_still_wakes_its_owner_from_the_hub(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    observe_owner(&fake, task).await;
    let (agent, _) = active_turn(task).await;
    fail_active_turn(
        task,
        agent,
        "The turn stalled.",
        StallRecovery::None,
        Found::Ended(TurnFailureReason::Stalled),
    )
    .await
    .unwrap();
    crate::deliveries::settled().await;
    let events = fake.deliveries.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert!(events[0].wake && events[0].event_key.ends_with(":turn_failed"));
}

#[laravel::test(app = app)]
async fn manual_start_takes_over_a_start_retry_while_provisioning(_app: Application) {
    let task = waiting_start().await;
    tasks_store::end_request(task).await.unwrap();
    let fake = fake("awake").await;
    observe_owner(&fake, task).await;
    tasks::transaction(async {
        retries::record(task, RetryKind::Start, "No answer.", None).await?;
        tasks_store::flag(task, AttentionReason::StartFailed, None, Utc::now()).await?;
        changed(task).await
    })
    .await
    .unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.clone_gate.lock().unwrap() = Some(Arc::clone(&gate));
    fake.clone_succeeds
        .store(true, std::sync::atomic::Ordering::SeqCst);
    lifecycle::start(fake.host(), task, lifecycle::Start::default())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), fake.clone_entered.notified())
        .await
        .unwrap();
    assert_eq!(rows(task).await, 0);
    tasks::transaction(changed(task)).await.unwrap();
    no_failure_wake(&fake, task).await;
    gate.notify_one();
    let done = fake.settle(fake.operation_inputs()[0].0).await.unwrap();
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    no_failure_wake(&fake, task).await;
}

#[laravel::test(app = app)]
async fn manual_start_takes_over_a_dispatch_retry_without_a_failure_wake(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    observe_owner(&fake, task).await;
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.unavailable", "No answer."));
    start_claimed(&fake.host(), task).await.unwrap();
    assert!(retry(task, RetryKind::TurnDispatch).await.is_some());
    *fake.turn_refusal.lock().unwrap() = None;
    *fake.power.lock().unwrap() = "asleep";
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let index = fake.operation_inputs().len();
    lifecycle::start(fake.host(), task, lifecycle::Start::default())
        .await
        .unwrap();
    let done = fake.settle(fake.operation_inputs()[index].0).await.unwrap();
    assert_eq!(done.status, OperationStatus::Succeeded);
    assert_eq!(rows(task).await, 0);
    assert!(tasks_store::wake_requested(task).await.unwrap());
    tasks::transaction(changed(task)).await.unwrap();
    no_failure_wake(&fake, task).await;
    gate.notify_one();
    woken(&fake).await;
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    assert!(turn_accepted(
        &store::workflow(task).await.unwrap().unwrap()
    ));
    no_failure_wake(&fake, task).await;
}

#[laravel::test(app = app)]
async fn manual_wake_takes_over_a_publish_retry_without_a_failure_wake(_app: Application) {
    let group = task_with_instance().await;
    let task = group.id;
    approved_unpublished(&group, None).await;
    let fake = fake("asleep").await;
    observe_owner(&fake, task).await;
    tasks::transaction(async {
        retries::record(task, RetryKind::Publish, "Publication refused.", None).await?;
        tasks_store::flag(task, AttentionReason::PublishFailed, None, Utc::now()).await?;
        changed(task).await
    })
    .await
    .unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    let id = explicit_request(&fake.host(), task, Uuid::new_v4())
        .await
        .unwrap();
    assert_eq!(rows(task).await, 0);
    assert!(tasks_store::wake_operation(task).await.unwrap().is_some());
    no_failure_wake(&fake, task).await;
    gate.notify_one();
    assert_eq!(
        fake.settle(id).await.unwrap().status,
        OperationStatus::Succeeded
    );
    assert!(
        publish::already_published(task, &commit(HEAD))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    no_failure_wake(&fake, task).await;
}

async fn todo_task(title: &str) -> i64 {
    tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("look", "Check totals.")]),
            project_id: 1,
            title,
            brief: "## Problem\n- Fix checkout\n## Expected outcome\n- Works\n## Guardrails\n- Keep cart\n## Proof\n- Check totals",
            status: "todo",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
}

#[laravel::test(app = app)]
async fn manual_start_held_by_dependency_clears_retries_without_a_failure_wake(_app: Application) {
    let task = waiting_start().await;
    tasks_store::end_request(task).await.unwrap();
    let blocker = todo_task("Blocker").await;
    tasks_store::sql(
        "INSERT INTO task_dependencies (task_id, blocker_id, position) VALUES (?1, ?2, 1)",
    )
    .unwrap()
    .bind(task)
    .bind(blocker)
    .statement()
    .await
    .unwrap();
    let fake = fake("awake").await;
    observe_owner(&fake, task).await;
    tasks::transaction(async {
        retries::record(task, RetryKind::Start, "No answer.", None).await?;
        tasks_store::sql(
            "UPDATE task_retries SET attempts = 3 WHERE task_id = ?1 AND kind = 'start'",
        )?
        .bind(task)
        .statement()
        .await
        .map_err(crate::database_error)?;
        tasks_store::flag(task, AttentionReason::StartFailed, None, Utc::now()).await?;
        changed(task).await
    })
    .await
    .unwrap();

    lifecycle::start(fake.host(), task, lifecycle::Start::default())
        .await
        .unwrap();
    let done = fake.settle(fake.operation_inputs()[0].0).await.unwrap();
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
    assert_eq!(rows(task).await, 0);
    assert!(
        tasks_store::start_record(task)
            .await
            .unwrap()
            .is_some_and(|start| start.requested)
    );
    no_failure_wake(&fake, task).await;
}

#[laravel::test(app = app)]
async fn manual_start_on_awake_instance_keeps_sibling_observation_silent_until_dispatch_settles(
    _app: Application,
) {
    let task = task_with_instance().await.id;
    let sibling = todo_task("Sibling").await;
    let fake = fake("awake").await;
    observe_owner(&fake, task).await;
    observe_owner(&fake, sibling).await;
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.unavailable", "No answer."));
    start_claimed(&fake.host(), task).await.unwrap();
    assert!(retry(task, RetryKind::TurnDispatch).await.is_some());

    *fake.turn_refusal.lock().unwrap() = None;
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.turn_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let index = fake.operation_inputs().len();
    lifecycle::start(fake.host(), task, lifecycle::Start::default())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), fake.turn_entered.notified())
        .await
        .unwrap();
    assert_eq!(rows(task).await, 0);

    // A sibling task owned by the same thread observes `task` while its dispatch RPC is in flight.
    tasks::transaction(changed(sibling)).await.unwrap();
    no_failure_wake(&fake, task).await;

    gate.notify_one();
    let done = fake.settle(fake.operation_inputs()[index].0).await.unwrap();
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    assert!(turn_accepted(
        &store::workflow(task).await.unwrap().unwrap()
    ));
    no_failure_wake(&fake, task).await;
}

#[laravel::test(app = app)]
async fn manual_start_permanent_failure_after_clearing_retry_wakes_owner_once(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    observe_owner(&fake, task).await;
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.unavailable", "No answer."));
    start_claimed(&fake.host(), task).await.unwrap();
    assert!(retry(task, RetryKind::TurnDispatch).await.is_some());
    no_failure_wake(&fake, task).await;

    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        422,
        orbit_proto::rpc::TASK_MODEL_REFUSED,
        "The model is not available.",
    ));
    let index = fake.operation_inputs().len();
    lifecycle::start(fake.host(), task, lifecycle::Start::default())
        .await
        .unwrap();
    let done = fake.settle(fake.operation_inputs()[index].0).await.unwrap();
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
    assert_eq!(rows(task).await, 0);
    assert_eq!(
        attention(&tasks::find(task).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
    crate::deliveries::settled().await;
    let events = fake.deliveries.lock().unwrap();
    let wakes: Vec<_> = events.iter().filter(|event| event.wake).collect();
    assert_eq!(wakes.len(), 1);
    assert!(wakes[0].event_key.ends_with(":turn_failed"));
}

#[laravel::test(app = app)]
async fn a_turn_dispatch_retry_wakes_the_owner_only_on_exhaustion(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    observe_owner(&fake, task).await;
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(503, "conn.unavailable", "No answer."));
    let _ = start_claimed(&fake.host(), task).await;
    assert!(tasks::find(task).await.unwrap().attention.is_none());
    assert_eq!(
        store::agents(task, None).await.unwrap()[0].state,
        AgentState::Working.as_str()
    );
    turn_failures::assert_causes(task, &[]).await;
    crate::deliveries::settled().await;
    let events = std::mem::take(&mut *fake.deliveries.lock().unwrap());
    assert!(events.iter().all(|e| e.task.attention_reason.is_none()));
    assert!(events.iter().all(|e| !e.wake));
    let kind = RetryKind::TurnDispatch;
    tasks_store::sql(
        "UPDATE task_retries SET attempts = ?2 WHERE task_id = ?1 AND kind = 'turn_dispatch'",
    )
    .unwrap()
    .bind(task)
    .bind(i64::from(kind.policy().max_attempts))
    .statement()
    .await
    .unwrap();
    retries::tick_at(&fake.host(), later()).await.unwrap();
    assert!(retry(task, kind).await.is_none());
    let flagged = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(flagged.reason, AttentionReason::TurnFailed);
    assert_eq!(
        flagged.message.as_deref(),
        Some(
            "Conn did not acknowledge the agent prompt. Use task:start to retry it. Orbit's automatic retries are exhausted."
        )
    );
    assert_eq!(
        store::agents(task, None).await.unwrap()[0].state,
        AgentState::Failed.as_str()
    );
    turn_failures::assert_causes(task, &[("dispatch_failed", Some("unavailable"))]).await;
    tasks::transaction(changed(task)).await.unwrap();
    crate::deliveries::settled().await;
    let events = fake.deliveries.lock().unwrap();
    assert_eq!(events.len(), 1);
    assert!(events[0].wake && events[0].event_key.ends_with(":turn_failed"));
}

#[laravel::test(app = app)]
async fn an_unacknowledged_prompt_is_sent_again_by_the_retry(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "conn.unavailable",
        "The Conn Server did not answer.",
    ));
    let _ = start_claimed(&host, group.id).await;
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert_eq!(
        store::agents(group.id, None).await.unwrap()[0].state,
        AgentState::Working.as_str()
    );
    turn_failures::assert_causes(group.id, &[]).await;
    assert!(retry(group.id, RetryKind::TurnDispatch).await.is_some());

    *fake.turn_refusal.lock().unwrap() = None;
    retries::tick_at(&host, later()).await.unwrap();
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
    assert_eq!(rows(group.id).await, 0);
    turn_failures::assert_causes(group.id, &[]).await;
}

#[laravel::test(app = app)]
async fn holds_and_judgment_calls_are_never_retried(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    let host = fake.host();
    for reason in [
        AttentionReason::AgentQuestion,
        AttentionReason::Approval,
        AttentionReason::ReviewLimit,
        AttentionReason::MissingReceipt,
        AttentionReason::PullRequestMerged,
        AttentionReason::CheckFailed,
        AttentionReason::NodeOffline,
    ] {
        tasks_store::flag(group.id, reason, Some("held"), Utc::now())
            .await
            .unwrap();
        // Whatever recorded the rows, a held task retries none of them.
        for kind in [
            RetryKind::Start,
            RetryKind::Wake,
            RetryKind::Publish,
            RetryKind::Cleanup,
            RetryKind::TurnDispatch,
            RetryKind::CheckStart,
        ] {
            retries::record(group.id, kind, "x", Some("dev"))
                .await
                .unwrap();
        }
        retries::tick_at(&host, later()).await.unwrap();
        assert_eq!(rows(group.id).await, 0, "{reason}");
        let task = tasks::find(group.id).await.unwrap();
        assert_eq!(attention(&task), Some(reason));
        assert_eq!(task.attention.unwrap().message.as_deref(), Some("held"));
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

/// The flags that only say that the task's owner cannot be told of its events.
const OWNER_UNREACHABLE: [AttentionReason; 3] = [
    AttentionReason::OwnerThreadMissing,
    AttentionReason::OwnerThreadArchived,
    AttentionReason::OwnerEnvironmentMissing,
];

async fn owner_unreachable(task: i64, reason: AttentionReason) {
    tasks_store::flag(task, reason, Some("nobody hears"), Utc::now())
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn an_owner_that_cannot_be_told_holds_up_no_check_or_dispatch_retry(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    for (n, reason) in OWNER_UNREACHABLE.into_iter().enumerate() {
        let mut workflow = queue(&group, Role::Implementer, None, "Fix it.")
            .await
            .unwrap();
        workflow.step = Step::Checking {
            handoff: 1,
            commit: commit(HEAD),
            operation: None,
            corrected: false,
        };
        workflow.feedback_base = Some(commit(BASE));
        workflow.feedback_source = Some("correction:1".into());
        store::save(group.id, &workflow).await.unwrap();
        retries::record(group.id, RetryKind::CheckStart, "x", None)
            .await
            .unwrap();
        owner_unreachable(group.id, reason).await;
        retries::tick_at(&host, later()).await.unwrap();
        assert_eq!(fake.check_operations().len(), n + 1, "{reason}");
        assert_eq!(rows(group.id).await, 0, "{reason}");
    }

    for (n, reason) in OWNER_UNREACHABLE.into_iter().enumerate() {
        let workflow = queue(&group, Role::Implementer, None, "Fix it.")
            .await
            .unwrap();
        store::save(group.id, &workflow).await.unwrap();
        retries::record(group.id, RetryKind::TurnDispatch, "x", None)
            .await
            .unwrap();
        owner_unreachable(group.id, reason).await;
        retries::tick_at(&host, later()).await.unwrap();
        assert_eq!(prompts(&fake).len(), n + 1, "{reason}");
        assert_eq!(rows(group.id).await, 0, "{reason}");
    }
}

#[laravel::test(app = app)]
async fn an_owner_that_cannot_be_told_holds_up_no_retry_of_a_failed_turn(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let mut now = Utc::now();
    for (n, reason) in OWNER_UNREACHABLE.into_iter().enumerate() {
        assert!(!run_fails(&fake, task, TurnFailureReason::ServerError, now).await);
        owner_unreachable(task, reason).await;
        let (_, run, due) = streak(task).await.unwrap();
        assert!(run.is_some());
        retries::tick_at(&host, due).await.unwrap();
        assert_eq!(prompts(&fake).len(), n + 2, "{reason}");
        now = due + TimeDelta::minutes(2);
    }
}

#[laravel::test(app = app)]
async fn a_busy_task_keeps_its_row_for_the_next_tick(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    retries::record(group.id, RetryKind::Wake, "x", None)
        .await
        .unwrap();
    fake.busy.lock().unwrap().push(group.id.to_string());

    retries::tick_at(&host, later()).await.unwrap();

    assert_eq!(retry(group.id, RetryKind::Wake).await.unwrap().attempts, 0);
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[laravel::test(app = app)]
async fn task_start_and_the_end_of_a_task_clear_its_retries(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    tasks_store::flag(
        group.id,
        AttentionReason::WakeFailed,
        Some("The task instance could not be woken."),
        Utc::now(),
    )
    .await
    .unwrap();
    retries::record(group.id, RetryKind::Wake, "x", Some("dev"))
        .await
        .unwrap();
    retries::record(group.id, RetryKind::Probe, "x", Some("dev"))
        .await
        .unwrap();

    lifecycle::start(fake.host(), group.id, lifecycle::Start::default())
        .await
        .unwrap();
    let done = fake.settle(fake.operation_inputs()[0].0).await.unwrap();
    assert_eq!(done.status, OperationStatus::Succeeded);
    assert_eq!(rows(group.id).await, 0);

    retries::record(group.id, RetryKind::Cleanup, "x", None)
        .await
        .unwrap();
    tasks::transaction(async {
        Ok(tasks_store::end(group.id, TaskStatus::Cancelled, Utc::now()).await?)
    })
    .await
    .unwrap();
    assert_eq!(rows(group.id).await, 0);
}

/// A `todo` task whose requested start waits for the Project's default.
async fn waiting_start() -> i64 {
    tasks_store::sql(
        "INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let id = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("look","Check totals.")]),
            project_id: 1,
            title: "Work",
            brief: "## Problem\n- Fix checkout\n## Expected outcome\n- Works\n## Guardrails\n- Keep cart\n## Proof\n- Check totals",
            status: "todo",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    tasks_store::reserve_instance(id, NAME).await.unwrap();
    crate::brief_review::approve_for_test(id).await;
    tasks_store::request_start(id, Utc::now()).await.unwrap();
    tasks_store::wait(
        id,
        "instance.default_seed_in_flight",
        "The default refreshes.",
        Utc::now(),
    )
    .await
    .unwrap();
    id
}

#[laravel::test(app = app)]
async fn a_transient_start_failure_retries_and_a_permanent_one_ends_the_retry(_app: Application) {
    let id = waiting_start().await;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.clone_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "instance.unavailable",
        "Core did not answer.",
    ));
    lifecycle::resume_waiting(&host, None, lifecycle::Claim::Wait)
        .await
        .unwrap();
    until(&fake, || async {
        retry(id, RetryKind::Start).await.is_some()
    })
    .await;
    assert_eq!(
        attention(&tasks::find(id).await.unwrap()),
        Some(AttentionReason::StartFailed)
    );

    // Even with its reservation gone, as a refused macOS copy's goes, the retry resumes.
    tasks_store::release_reservation(id).await.unwrap();
    retries::tick_at(&host, later()).await.unwrap();
    until(&fake, || async {
        fake.clones.load(std::sync::atomic::Ordering::SeqCst) == 2
            && tasks_store::task_instance(id)
                .await
                .unwrap()
                .is_some_and(|binding| !binding.requested)
    })
    .await;
    assert_eq!(retry(id, RetryKind::Start).await.unwrap().attempts, 1);

    // A refusal no wait fixes ends the retry.
    *fake.clone_refusal.lock().unwrap() = Some(Refusal::conflict(
        "instance.default_missing",
        "The Project has no default Instance.",
    ));
    retries::tick_at(&host, later() + TimeDelta::days(1))
        .await
        .unwrap();
    until(&fake, || async {
        retry(id, RetryKind::Start).await.is_none()
    })
    .await;
    assert_eq!(fake.clones.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(
        attention(&tasks::find(id).await.unwrap()),
        Some(AttentionReason::StartFailed)
    );
}

#[laravel::test(app = app)]
async fn a_stale_snapshot_of_a_claimed_retry_dispatches_nothing(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    failed_publication(&fake, &group).await;
    *fake.publish_refusal.lock().unwrap() = None;
    let pushes = || {
        fake.calls()
            .iter()
            .filter(|call| **call == "ready_task_pull_request")
            .count()
    };
    // Both ticks read the due row; the first claims and runs it.
    let snapshot = retries::due(later()).await.unwrap();
    assert_eq!(snapshot.len(), 1);
    let before = pushes();
    retries::run(&host, &snapshot[0], later()).await.unwrap();
    until(&fake, || async { pushes() > before }).await;

    retries::run(&host, &snapshot[0], later()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(pushes(), before + 1);
}

/// While automatic `TurnDispatch` retries wait, no `stopped` failure row is recorded; exhausting
/// retries records the latest cause once, an open flag keeps its first cause across later refusals,
/// and clearing the flag records the next failure as its own cause.
#[laravel::test(app = app)]
async fn turn_failure_causes_follow_each_refused_dispatch(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    let refuse = |status, code| {
        *fake.turn_refusal.lock().unwrap() =
            Some(Refusal::new(status, code, "TOKEN=synthetic-test-value"));
    };
    refuse(503, "conn.unavailable");
    let _ = start_claimed(&host, task).await;
    assert!(tasks::find(task).await.unwrap().attention.is_none());
    turn_failures::assert_causes(task, &[]).await;
    assert!(retry(task, RetryKind::TurnDispatch).await.is_some());

    refuse(502, "conn.prompt_failed");
    let _ = dispatch_with_host(&host, task).await;
    assert!(tasks::find(task).await.unwrap().attention.is_none());
    turn_failures::assert_causes(task, &[]).await;
    assert!(retry(task, RetryKind::TurnDispatch).await.is_some());

    // Exhausting `TurnDispatch` raises the flag once with the latest pending cause.
    tasks_store::sql(
        "UPDATE task_retries SET attempts = ?2 WHERE task_id = ?1 AND kind = 'turn_dispatch'",
    )
    .unwrap()
    .bind(task)
    .bind(i64::from(RetryKind::TurnDispatch.policy().max_attempts))
    .statement()
    .await
    .unwrap();
    retries::tick_at(&host, later()).await.unwrap();
    turn_failures::assert_causes(task, &[("dispatch_failed", Some("prompt_failed"))]).await;
    assert!(retry(task, RetryKind::TurnDispatch).await.is_none());

    // A later non-retryable refusal on the same open flag keeps the flag's first cause.
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        422,
        orbit_proto::rpc::TASK_MODEL_REFUSED,
        "The model is not available.",
    ));
    let _ = dispatch_with_host(&host, task).await;
    turn_failures::assert_causes(task, &[("dispatch_failed", Some("prompt_failed"))]).await;

    // Clearing the flag and refusing again records a second cause.
    tasks_store::clear(task, Utc::now()).await.unwrap();
    let _ = dispatch_with_host(&host, task).await;
    turn_failures::assert_causes(
        task,
        &[
            ("dispatch_failed", Some("prompt_failed")),
            ("dispatch_failed", Some("model_refused")),
        ],
    )
    .await;
    // No run failed, so no streak of failed runs starts.
    assert_eq!(streak(task).await, None);
    assert_eq!(rows(task).await, 0);
}

/// Everything `work` logs.
async fn logged(work: impl Future<Output = ()>) -> String {
    use tracing::instrument::WithSubscriber as _;

    // With a single subscriber alive, a line first written by another test's thread counts as one nobody wants, for good.
    // A second one that stays makes `tracing` ask them all.
    static ANOTHER: std::sync::LazyLock<tracing::Dispatch> =
        std::sync::LazyLock::new(|| tracing_subscriber::registry().into());
    std::sync::LazyLock::force(&ANOTHER);

    let file = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file.reopen().unwrap()))
        .finish();
    work.with_subscriber(subscriber).await;
    std::fs::read_to_string(file.path()).unwrap()
}

/// The warning of a turn that did not start names the refused Conn tool and its code beside the Hub's own code. A message
/// that is not exactly that text is left out, and none of it reaches the log or the task's attention.
#[laravel::test(app = app)]
async fn a_refused_dispatch_logs_the_conn_tool_and_code_and_no_free_text(_app: Application) {
    const TOOL: &str = "conn.prompt_refused: Conn refused conn_thread_launch";
    const SECRET: &str = "synthetic-test-value";
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    let mut first = true;
    for (message, refusal) in [
        (
            format!("{TOOL} (folder_owned_by_other_project)"),
            Some("conn_thread_launch (folder_owned_by_other_project)"),
        ),
        (TOOL.to_owned(), Some("conn_thread_launch")),
        (format!("{TOOL} (folder_owned) TOKEN={SECRET}"), None),
        (format!("{TOOL} (TOKEN={SECRET})"), None),
        (format!("{TOOL} ({})", "x".repeat(65)), None),
        (format!("{TOOL} (folder\nowned)"), None),
        (format!("{TOOL} (földer)"), None),
        (format!("{TOOL} ()"), None),
        (format!("{TOOL}: {SECRET}"), None),
        (format!("conn.unavailable: {TOOL} {SECRET}"), None),
        (format!("TOKEN={SECRET}"), None),
    ] {
        *fake.turn_refusal.lock().unwrap() =
            Some(Refusal::new(502, "conn.prompt_failed", message.clone()));
        let logs = logged(Box::pin(async {
            if std::mem::take(&mut first) {
                let _ = start_claimed(&host, task).await;
            } else {
                let _ = dispatch_with_host(&host, task).await;
            }
        }))
        .await;
        let warnings: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("Could not start task agent turn"))
            .collect();
        let [warning] = warnings[..] else {
            panic!("expected one warning for {message:?}: {logs}");
        };
        assert!(warning.contains("code=\"conn.prompt_failed\""), "{warning}");
        match refusal {
            Some(refusal) => assert!(
                warning.contains(&format!("refusal=\"{refusal}\"")),
                "{warning}"
            ),
            None => assert!(!warning.contains("refusal="), "{warning}"),
        }
        assert!(!logs.contains(SECRET), "{logs}");
        // While `TurnDispatch` retries wait, the task stays unflagged; exhausting retries surfaces
        // only the fixed generic message with zero free text or secret leakage.
        assert!(tasks::find(task).await.unwrap().attention.is_none());
        tasks_store::sql(
            "UPDATE task_retries SET attempts = ?2 WHERE task_id = ?1 AND kind = 'turn_dispatch'",
        )
        .unwrap()
        .bind(task)
        .bind(i64::from(RetryKind::TurnDispatch.policy().max_attempts))
        .statement()
        .await
        .unwrap();
        retries::tick_at(&host, later()).await.unwrap();
        let shown = tasks::find(task).await.unwrap().attention.unwrap();
        let shown_message = shown.message.unwrap();
        assert!(!shown_message.contains(SECRET), "{shown_message}");
        assert_eq!(
            shown_message,
            "Conn did not acknowledge the agent prompt. Use task:start to retry it. Orbit's automatic retries are exhausted."
        );
    }
}

async fn reset_task_with_instance() -> i64 {
    tasks_store::sql("DELETE FROM tasks")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let id = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("test", "Check checkout")]),
            project_id: 1,
            title: "Work",
            brief: "Fix checkout",
            status: "running",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    tasks_store::reserve_instance(id, NAME).await.unwrap();
    tasks_store::provisioned(id, INSTANCE, Utc::now())
        .await
        .unwrap();
    id
}

#[laravel::test(app = app)]
async fn pre_conn_refusal_retries_without_flagging_and_reports_accurate_message_on_exhaustion(
    _app: Application,
) {
    const SECRET: &str = "TOKEN=synthetic-test-value";
    let fake = fake("awake").await;
    let host = fake.host();

    // 1. Recovery before exhaustion leaves zero `turn_failed` flags and zero `stopped` rows.
    let recovering = task_with_instance().await.id;
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.prompt_failed",
        format!(
            "conn.provider_cli_missing: shark does not hold the approved codex CLI yet {SECRET}"
        ),
    ));
    start_claimed(&host, recovering).await.unwrap();
    assert!(tasks::find(recovering).await.unwrap().attention.is_none());
    assert_eq!(
        store::agents(recovering, None).await.unwrap()[0].state,
        AgentState::Working.as_str()
    );
    turn_failures::assert_causes(recovering, &[]).await;
    assert!(retry(recovering, RetryKind::TurnDispatch).await.is_some());

    *fake.turn_refusal.lock().unwrap() = None;
    retries::tick_at(&host, later()).await.unwrap();
    assert!(tasks::find(recovering).await.unwrap().attention.is_none());
    assert!(turn_accepted(
        &store::workflow(recovering).await.unwrap().unwrap()
    ));
    assert_eq!(rows(recovering).await, 0);
    turn_failures::assert_causes(recovering, &[]).await;

    // 2. Exhausting all 3 retries flags `turn_failed` right on the final failed retry with the
    //    honest pre-Conn diagnostic (never claiming Conn failed to acknowledge an unsent prompt)
    //    and records a single `stopped` failure row without leaking free text.
    let failing = reset_task_with_instance().await;
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.prompt_failed",
        format!(
            "conn.provider_cli_missing: shark does not hold the approved codex CLI yet {SECRET}"
        ),
    ));
    start_claimed(&host, failing).await.unwrap();
    let max = RetryKind::TurnDispatch.policy().max_attempts;
    for step in 1..max {
        retries::tick_at(&host, Utc::now() + TimeDelta::hours(i64::from(step)))
            .await
            .unwrap();
        assert!(
            tasks::find(failing).await.unwrap().attention.is_none(),
            "attempt {step} must remain unflagged"
        );
        assert_eq!(
            store::agents(failing, None).await.unwrap()[0].state,
            AgentState::Working.as_str()
        );
        turn_failures::assert_causes(failing, &[]).await;
    }
    retries::tick_at(&host, Utc::now() + TimeDelta::hours(i64::from(max)))
        .await
        .unwrap();
    assert!(retry(failing, RetryKind::TurnDispatch).await.is_none());
    let flagged = tasks::find(failing).await.unwrap().attention.unwrap();
    assert_eq!(flagged.reason, AttentionReason::TurnFailed);
    let message = flagged.message.unwrap();
    assert!(!message.contains("Conn did not acknowledge"), "{message}");
    assert!(!message.contains(SECRET), "{message}");
    assert_eq!(
        message,
        "The node does not have the approved provider CLI ready yet, so the prompt was not sent to Conn. Use task:start to retry it. Orbit's automatic retries are exhausted."
    );
    assert_eq!(
        store::agents(failing, None).await.unwrap()[0].state,
        AgentState::Failed.as_str()
    );
    turn_failures::assert_causes(
        failing,
        &[("dispatch_failed", Some("provider_cli_missing"))],
    )
    .await;

    // 3. Every other pre-Conn refusal also names its own cause accurately and never leaks text.
    for (refusal, expected_prefix, expected_reason, expected_code) in [
        (
            Refusal::new(
                502,
                "conn.prompt_failed",
                format!("conn.environment_asleep: instance 7 is asleep {SECRET}"),
            ),
            "The task instance is asleep, so the prompt was not sent to Conn.",
            "instance_unavailable",
            "environment_asleep",
        ),
        (
            Refusal::new(
                502,
                "conn.prompt_failed",
                format!("conn.environment_missing: instance 7 has no container {SECRET}"),
            ),
            "The task instance has no running Conn Server, so the prompt was not sent to Conn.",
            "instance_unavailable",
            "environment_missing",
        ),
        (
            Refusal::new(
                502,
                "conn.prompt_failed",
                format!("tasks.receipt_files_failed: disk full {SECRET}"),
            ),
            "The node could not update the task receipt files, so the prompt was not sent to Conn.",
            "dispatch_failed",
            "receipt_files_failed",
        ),
        (
            Refusal::new(503, "conn.node_unavailable", format!("offline {SECRET}")),
            "The task instance's node is unavailable, so the prompt was not sent to Conn.",
            "dispatch_failed",
            "node_unavailable",
        ),
    ] {
        let task = reset_task_with_instance().await;
        *fake.turn_refusal.lock().unwrap() = Some(refusal);
        start_claimed(&host, task).await.unwrap();
        assert!(tasks::find(task).await.unwrap().attention.is_none());
        tasks_store::sql(
            "UPDATE task_retries SET attempts = ?2 WHERE task_id = ?1 AND kind = 'turn_dispatch'",
        )
        .unwrap()
        .bind(task)
        .bind(i64::from(max))
        .statement()
        .await
        .unwrap();
        retries::tick_at(&host, later()).await.unwrap();
        let message = tasks::find(task)
            .await
            .unwrap()
            .attention
            .unwrap()
            .message
            .unwrap();
        assert!(message.starts_with(expected_prefix), "{message}");
        assert!(message.ends_with(retries::EXHAUSTED), "{message}");
        assert!(!message.contains("Conn did not acknowledge"), "{message}");
        assert!(!message.contains(SECRET), "{message}");
        turn_failures::assert_causes(task, &[(expected_reason, Some(expected_code))]).await;
    }
}

#[laravel::test(app = app)]
async fn a_restart_keeps_the_backoff_and_budget_of_a_turn_dispatch_retry(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.prompt_failed",
        "conn.provider_cli_missing: shark does not hold the approved codex CLI yet",
    ));
    start_claimed(&host, task).await.unwrap();
    assert_eq!(prompts(&fake).len(), 1);
    assert_eq!(
        retry(task, RetryKind::TurnDispatch).await.unwrap().attempts,
        0
    );

    // Not due: Hub restart respects backoff and does not dispatch early or spend budget.
    reconcile(&host).await.unwrap();
    assert_eq!(prompts(&fake).len(), 1);
    assert_eq!(
        retry(task, RetryKind::TurnDispatch).await.unwrap().attempts,
        0
    );
    assert!(tasks::find(task).await.unwrap().attention.is_none());

    // Due: Hub restart claims one attempt and dispatches once.
    tasks_store::sql("UPDATE task_retries SET next_at = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .bind(tasks_store::ts(Utc::now() - TimeDelta::minutes(1)))
        .statement()
        .await
        .unwrap();
    reconcile(&host).await.unwrap();
    assert_eq!(prompts(&fake).len(), 2);
    assert_eq!(
        retry(task, RetryKind::TurnDispatch).await.unwrap().attempts,
        1
    );
    assert!(tasks::find(task).await.unwrap().attention.is_none());

    // Spent and due: Hub restart exhausts without sending another prompt.
    tasks_store::sql(
        "UPDATE task_retries SET attempts = ?2, next_at = ?3 WHERE task_id = ?1 AND kind = 'turn_dispatch'",
    )
    .unwrap()
    .bind(task)
    .bind(i64::from(RetryKind::TurnDispatch.policy().max_attempts))
    .bind(tasks_store::ts(Utc::now() - TimeDelta::minutes(1)))
    .statement()
    .await
    .unwrap();
    reconcile(&host).await.unwrap();
    assert_eq!(prompts(&fake).len(), 2);
    assert!(retry(task, RetryKind::TurnDispatch).await.is_none());
    let flagged = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(flagged.reason, AttentionReason::TurnFailed);
    assert_eq!(
        flagged.message.as_deref(),
        Some(
            "The node does not have the approved provider CLI ready yet, so the prompt was not sent to Conn. Use task:start to retry it. Orbit's automatic retries are exhausted."
        )
    );
}

#[laravel::test(app = app)]
async fn interactive_editing_pre_conn_refusal_flags_at_once_with_accurate_message_and_no_retry(
    _app: Application,
) {
    let group = interactive_started().await;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.prompt_failed",
        "conn.provider_cli_missing: shark does not hold the approved codex CLI yet",
    ));
    start_claimed(&host, group.id).await.unwrap();
    assert!(retry(group.id, RetryKind::TurnDispatch).await.is_none());
    let task = tasks::find(group.id).await.unwrap();
    let flagged = task.attention.as_ref().unwrap();
    assert_eq!(flagged.reason, AttentionReason::TurnFailed);
    assert_eq!(
        flagged.message.as_deref(),
        Some(
            "The node does not have the approved provider CLI ready yet, so the prompt was not sent to Conn. Use task:start to retry it."
        )
    );
    assert_eq!(
        interactive_view(&task).await.unwrap()["phase"],
        "dispatch_failed"
    );
    turn_failures::assert_causes(
        group.id,
        &[("dispatch_failed", Some("provider_cli_missing"))],
    )
    .await;
}

#[laravel::test(app = app)]
async fn turn_dispatch_waits_while_wake_runs_and_exhausts_when_final_post_wake_dispatch_fails(
    _app: Application,
) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.prompt_failed",
        "conn.provider_cli_missing: shark does not hold the approved codex CLI yet",
    ));
    start_claimed(&host, task).await.unwrap();
    let budget = RetryKind::TurnDispatch.policy().max_attempts;
    assert_eq!(budget, 3);
    for attempt in 1..budget {
        retries::tick_at(&host, later() + TimeDelta::hours(i64::from(attempt)))
            .await
            .unwrap();
        assert_eq!(
            retry(task, RetryKind::TurnDispatch).await.unwrap().attempts,
            attempt
        );
    }
    assert!(tasks::find(task).await.unwrap().attention.is_none());

    // Final retry attempt wakes a sleeping task instance behind a gate: while the wake waits,
    // ticks and Hub startup reconciliation spend no attempts and do not exhaust the task.
    *fake.power.lock().unwrap() = "asleep";
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    retries::tick_at(&host, later() + TimeDelta::hours(i64::from(budget)))
        .await
        .unwrap();
    assert!(tasks_store::wake_requested(task).await.unwrap());
    let waiting = retry(task, RetryKind::TurnDispatch).await.unwrap();
    assert_eq!(waiting.attempts, budget);
    assert!(waiting.last_error.is_none());
    assert!(tasks::find(task).await.unwrap().attention.is_none());

    retries::tick_at(&host, later() + TimeDelta::days(1))
        .await
        .unwrap();
    reconcile(&host).await.unwrap();
    assert_eq!(
        retry(task, RetryKind::TurnDispatch).await.unwrap().attempts,
        budget
    );
    assert!(tasks::find(task).await.unwrap().attention.is_none());

    // Once the wake finishes and the final post-wake dispatch fails, `wake_and_resume` exhausts
    // the retry immediately instead of waiting another backoff window.
    *fake.gate.lock().unwrap() = None;
    gate.notify_one();
    woken(&fake).await;
    assert!(retry(task, RetryKind::TurnDispatch).await.is_none());
    let flagged = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(flagged.reason, AttentionReason::TurnFailed);
    let message = flagged.message.unwrap();
    assert_eq!(
        message,
        "The node does not have the approved provider CLI ready yet, so the prompt was not sent to Conn. Use task:start to retry it. Orbit's automatic retries are exhausted."
    );
    assert!(!message.contains("shark"));
    let state = tasks_store::sql("SELECT state FROM task_agents WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<String>()
        .await
        .unwrap();
    assert_eq!(state.as_deref(), Some("failed"));
    turn_failures::assert_causes(task, &[("dispatch_failed", Some("provider_cli_missing"))]).await;
}

#[laravel::test(app = app)]
async fn a_positive_refusal_ends_the_dispatch_retry(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "conn.unavailable",
        "The Conn Server did not answer.",
    ));
    let _ = start_claimed(&host, group.id).await;
    assert!(retry(group.id, RetryKind::TurnDispatch).await.is_some());

    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        422,
        orbit_proto::rpc::TASK_MODEL_REFUSED,
        "The model is not available.",
    ));
    let _ = dispatch_with_host(&host, group.id).await;
    assert!(retry(group.id, RetryKind::TurnDispatch).await.is_none());
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
}

/// The active turn's agent and Conn run.
async fn active_turn(task: i64) -> (i64, String) {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected an agent step")
    };
    let Turn::Accepted { run_id, .. } = &active.turn else {
        panic!("expected an accepted turn")
    };
    (active.id, run_id.clone())
}

#[laravel::test(app = app)]
async fn a_returning_node_probes_once_and_a_stale_reply_counts_nothing(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Unknown);
    reconcile_active_turn(&host, group.id, Utc::now())
        .await
        .unwrap();
    assert_eq!(retry(group.id, RetryKind::Probe).await.unwrap().attempts, 1);

    // The node's return probes its active turn once; its retry tick does not probe it again.
    orbit_extension::Extension::node_agent_returned(&crate::Tasks, "dev")
        .await
        .unwrap();
    assert_eq!(retry(group.id, RetryKind::Probe).await.unwrap().attempts, 2);

    // A reply about another run of the turn counts nothing; one about this run does.
    let (agent, run) = active_turn(group.id).await;
    retries::probe_unknown(
        &*host,
        group.id,
        Some(INSTANCE),
        retries::Probed {
            agent,
            run: "an-earlier-run",
        },
    )
    .await
    .unwrap();
    assert_eq!(retry(group.id, RetryKind::Probe).await.unwrap().attempts, 2);
    retries::probe_unknown(
        &*host,
        group.id,
        Some(INSTANCE),
        retries::Probed { agent, run: &run },
    )
    .await
    .unwrap();
    assert_eq!(retry(group.id, RetryKind::Probe).await.unwrap().attempts, 3);
}

#[laravel::test(app = app)]
async fn a_deferred_wake_spends_nothing_and_a_spent_budget_ends_it(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    let host = fake.host();
    tasks_store::flag(
        group.id,
        AttentionReason::WakeFailed,
        Some("The task instance could not be woken."),
        Utc::now(),
    )
    .await
    .unwrap();
    retries::record(group.id, RetryKind::Wake, "x", Some("dev"))
        .await
        .unwrap();
    // The retried wake waits for a node task slot.
    tasks_store::request_wake(group.id, Utc::now())
        .await
        .unwrap();

    retries::tick_at(&host, later()).await.unwrap();
    assert_eq!(retry(group.id, RetryKind::Wake).await.unwrap().attempts, 0);
    assert!(tasks_store::wake_requested(group.id).await.unwrap());

    // The last attempt's wake still waits for its slot: the budget is not spent while it waits.
    let budget = RetryKind::Wake.policy().max_attempts;
    tasks_store::sql("UPDATE task_retries SET attempts = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(i64::from(budget))
        .statement()
        .await
        .unwrap();
    retries::tick_at(&host, later()).await.unwrap();
    assert_eq!(
        retry(group.id, RetryKind::Wake).await.unwrap().attempts,
        budget
    );
    assert!(tasks_store::wake_requested(group.id).await.unwrap());

    // The wake ended and failed, as its end clears the request: the spent budget leaves the flag for task:start.
    tasks_store::clear_wake(group.id).await.unwrap();
    retries::tick_at(&host, later()).await.unwrap();
    assert_eq!(rows(group.id).await, 0);
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
    let flag = tasks::find(group.id).await.unwrap().attention.unwrap();
    assert_eq!(flag.reason, AttentionReason::WakeFailed);
    assert!(flag.message.unwrap().contains(retries::EXHAUSTED));
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[laravel::test(app = app)]
async fn a_cleanup_retry_ends_a_task_still_at_work_instead_of_holding_it(_app: Application) {
    let group = task_with_instance().await;
    tasks_store::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    tasks_store::flag(
        group.id,
        AttentionReason::CleanupFailed,
        Some("The task Instance could not be removed."),
        Utc::now(),
    )
    .await
    .unwrap();
    retries::record(group.id, RetryKind::Cleanup, "x", None)
        .await
        .unwrap();
    let fake = fake("awake").await;
    let host = fake.host();

    retries::tick_at(&host, later()).await.unwrap();
    until(&fake, || async {
        tasks::find(group.id).await.unwrap().ended_at.is_some()
            && tasks_store::task_instance(group.id)
                .await
                .unwrap()
                .is_none()
    })
    .await;
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&task).unwrap(), TaskStatus::Completed);
    assert!(
        fake.calls().contains(&"instance_destroy"),
        "{:?}",
        fake.calls()
    );
}

#[laravel::test(app = app)]
async fn the_end_of_a_hold_runs_a_failed_cleanup_of_a_task_still_at_work(_app: Application) {
    let group = task_with_instance().await;
    tasks_store::sql("UPDATE tasks SET merged_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    tasks_store::flag(
        group.id,
        AttentionReason::CleanupFailed,
        Some("The task Instance could not be removed."),
        Utc::now(),
    )
    .await
    .unwrap();
    let fake = fake("awake").await;
    assert!(
        tasks::status_of(&tasks::find(group.id).await.unwrap())
            .unwrap()
            .active()
    );

    // The cleanup was authorized: the end of the park or wake that refused it runs it, never a held merge's flag.
    crate::merged::after_hold(group.id).await.unwrap();
    until(&fake, || async {
        tasks::find(group.id).await.unwrap().ended_at.is_some()
            && tasks_store::task_instance(group.id)
                .await
                .unwrap()
                .is_none()
    })
    .await;
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&task).unwrap(), TaskStatus::Completed);
    assert!(
        fake.calls().contains(&"instance_destroy"),
        "{:?}",
        fake.calls()
    );
}

#[laravel::test(app = app)]
async fn a_restart_keeps_the_backoff_of_a_check_start_retry(_app: Application) {
    let group = task_with_instance().await;
    let mut workflow = queue(&group, Role::Implementer, None, "Fix it.")
        .await
        .unwrap();
    workflow.step = Step::Checking {
        handoff: 1,
        commit: commit(HEAD),
        operation: None,
        corrected: false,
    };
    workflow.feedback_base = Some(commit(BASE));
    workflow.feedback_source = Some("correction:1".into());
    store::save(group.id, &workflow).await.unwrap();
    retries::record(group.id, RetryKind::CheckStart, "x", None)
        .await
        .unwrap();
    let fake = fake("awake").await;
    let host = fake.host();

    // Not due: the restart starts nothing and spends nothing.
    reconcile(&host).await.unwrap();
    assert_eq!(fake.check_operations(), Vec::<Uuid>::new());
    assert_eq!(
        retry(group.id, RetryKind::CheckStart)
            .await
            .unwrap()
            .attempts,
        0
    );

    // Due: the restart claims one attempt and starts the check, whose start ends the retry.
    tasks_store::sql("UPDATE task_retries SET next_at = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(tasks_store::ts(Utc::now() - TimeDelta::minutes(1)))
        .statement()
        .await
        .unwrap();
    reconcile(&host).await.unwrap();
    assert_eq!(fake.check_operations().len(), 1);
    assert!(retry(group.id, RetryKind::CheckStart).await.is_none());
}

#[laravel::test(app = app)]
async fn a_probe_answer_while_another_step_holds_the_task_keeps_the_count(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Unknown);
    reconcile_active_turn(&host, group.id, Utc::now())
        .await
        .unwrap();
    assert_eq!(retry(group.id, RetryKind::Probe).await.unwrap().attempts, 1);

    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Failed {
        message: "The run failed.".into(),
    });
    fake.busy.lock().unwrap().push(group.id.to_string());
    assert!(
        !reconcile_active_turn(&host, group.id, Utc::now())
            .await
            .unwrap()
    );
    assert_eq!(retry(group.id, RetryKind::Probe).await.unwrap().attempts, 1);
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

/// The owner token and generation of the attempt that owns the task's start.
async fn start_owner(task: i64) -> (Option<String>, i64) {
    let row = tasks_store::sql(
        "SELECT active_owner, attempt_generation FROM task_instances WHERE task_id = ?1",
    )
    .unwrap()
    .bind(task)
    .select_one()
    .await
    .unwrap()
    .unwrap();
    (row.try_get(0).unwrap(), row.try_get(1).unwrap())
}

#[laravel::test(app = app)]
async fn an_automatic_start_retry_claims_the_start_from_the_attempt_that_failed(_app: Application) {
    let id = waiting_start().await;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.clone_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "instance.unavailable",
        "Core did not answer.",
    ));
    lifecycle::resume_waiting(&host, None, lifecycle::Claim::Wait)
        .await
        .unwrap();
    until(&fake, || async {
        retry(id, RetryKind::Start).await.is_some()
    })
    .await;
    let (failed_owner, failed_generation) = start_owner(id).await;
    assert!(failed_owner.is_some());
    let failed = tasks_store::Attempt {
        owner: failed_owner.clone().unwrap(),
        generation: failed_generation,
    };

    retries::tick_at(&host, later()).await.unwrap();
    until(&fake, || async {
        fake.clones.load(std::sync::atomic::Ordering::SeqCst) == 2
    })
    .await;
    let (owner, generation) = start_owner(id).await;
    assert!(generation > failed_generation);
    assert_ne!(owner, failed_owner);
    // The failed attempt's copy, had it come back now, binds nothing.
    let refused = lifecycle::bind(id, INSTANCE, &failed).await.unwrap_err();
    assert_eq!(refused.code, lifecycle::ATTEMPT_SUPERSEDED);
    assert_eq!(
        tasks_store::task_instance(id)
            .await
            .unwrap()
            .unwrap()
            .instance_id,
        None
    );
}

/// The task's `problem` waits for the last automatic retry to fail, not for the tick that drops the spent retry, and goes
/// with the publication that succeeds.
#[laravel::test(app = app)]
async fn a_failed_publication_is_a_problem_once_its_last_retry_failed(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let problem = async || tasks::show(group.id).await.unwrap()["problem"].clone();
    failed_publication(&fake, &group).await;
    let budget = RetryKind::Publish.policy().max_attempts;
    for attempt in 1..=budget {
        assert_eq!(problem().await, Value::Null, "before attempt {attempt}");
        retries::tick_at(&host, later() + TimeDelta::hours(i64::from(attempt)))
            .await
            .unwrap();
        until(&fake, || async {
            retry(group.id, RetryKind::Publish)
                .await
                .is_some_and(|retry| retry.last_error.is_some())
        })
        .await;
    }
    let shown = problem().await;
    assert_eq!(shown["cause"], "Work not published", "{shown}");
    let flagged = tasks::find(group.id).await.unwrap().attention.unwrap();
    assert_eq!(shown["since"], json!(flagged.since));
    retries::tick_at(&host, later() + TimeDelta::days(1))
        .await
        .unwrap();
    assert_eq!(problem().await, shown);

    // The waiting task parked meanwhile; the manual publication clears the problem.
    *fake.publish_refusal.lock().unwrap() = None;
    *fake.power.lock().unwrap() = "awake";
    publish::release(&host, group.id).await.unwrap();
    assert_eq!(problem().await, Value::Null);
}

/// `turn_failure_budget_survives_restart`: four consecutive passing failures, each for another cause, give three retries
/// after 15, 60 and 180 seconds, then `turn_failed`. No repeat, race, restart, start or accepted dispatch adds one.
#[laravel::test(app = app)]
async fn turn_failure_budget_survives_restart(_app: Application) {
    use TurnFailureReason::{RateLimited, ServerError, TransportLost};
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    // Budgets of other steps that are already spent say nothing about this one.
    retries::record(task, RetryKind::StalledTurn, "stalled", None)
        .await
        .unwrap();
    let mut now = Utc::now();
    for (spent, (reason, wait)) in [(ServerError, 15), (RateLimited, 60), (TransportLost, 180)]
        .into_iter()
        .enumerate()
    {
        let (run, _) = active_run(task).await;
        assert!(!run_fails(&fake, task, reason, now).await);
        // A repeated event and a later look at the same run change nothing.
        let event = failed_event(task, &run, Some(reason)).await;
        observe(Arc::clone(&host), &event).await.unwrap();
        reconcile_active_turn(&host, task, now + TimeDelta::seconds(5))
            .await
            .unwrap();
        let due = now + TimeDelta::seconds(wait);
        let waiting = streak(task).await.unwrap();
        assert_eq!(waiting, (i64::try_from(spent).unwrap(), Some(run), due));
        assert_eq!(attention(&tasks::find(task).await.unwrap()), None);

        // Not due yet, also across a Hub restart.
        retries::tick_at(&host, due - TimeDelta::seconds(1))
            .await
            .unwrap();
        reconcile(&host).await.unwrap();
        assert_eq!(streak(task).await.unwrap(), waiting);
        assert_eq!(prompts(&fake).len(), spent + 1);

        // Two ticks race for the due row: one prompt goes out, and its acceptance keeps the count.
        let (one, two) = futures::join!(retries::tick_at(&host, due), retries::tick_at(&host, due));
        one.unwrap();
        two.unwrap();
        assert_eq!(prompts(&fake).len(), spent + 2);
        let (attempts, run, _) = streak(task).await.unwrap();
        assert_eq!((attempts, run), (i64::try_from(spent + 1).unwrap(), None));
        retries::tick_at(&host, due + TimeDelta::seconds(1))
            .await
            .unwrap();
        assert_eq!(prompts(&fake).len(), spent + 2);
        now = due + TimeDelta::minutes(2);
    }

    assert!(run_fails(&fake, task, ServerError, now).await);
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["attention"]["reason"], "turn_failed");
    assert_eq!(shown["attention"]["failure"]["retries"], 3);
    assert_eq!(shown["attention"]["failure"]["reason"], "server_error");
    assert!(
        shown["attention"]["message"]
            .as_str()
            .unwrap()
            .contains(retries::EXHAUSTED)
    );
    assert!(!shown["problem"].is_null(), "a person must act");
    retries::tick_at(&host, now + TimeDelta::days(1))
        .await
        .unwrap();
    reconcile(&host).await.unwrap();
    assert_eq!(prompts(&fake).len(), 4);
    crate::park::settled().await;

    // The manual start sends the turn, but its next passing failure stops at once.
    start_claimed(&host, task).await.unwrap();
    woken(&fake).await;
    assert_eq!(prompts(&fake).len(), 5);
    assert!(run_fails(&fake, task, RateLimited, now).await);
    crate::park::settled().await;
    start_claimed(&host, task).await.unwrap();
    woken(&fake).await;

    // A turn that ends well ends the streak: the next failure has the whole budget again.
    let (run, _) = active_run(task).await;
    let handoff = handoff_in(prompts(&fake).last().unwrap());
    let thread = thread_of(task).await;
    Box::pin(end_turn(
        &fake,
        &thread,
        &run,
        &[(&handoff, valid_delivery())],
    ))
    .await;
    assert_eq!(streak(task).await, None);
    assert_eq!(
        retries::schedule_failed_turn(task, "run-next", "failed", now)
            .await
            .unwrap(),
        Some(0)
    );
}

/// A task held by a failed turn from before failures were typed stays held: no row appears and nothing is sent.
#[laravel::test(app = app)]
async fn turn_failure_budget_leaves_an_older_hold_alone(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected the first turn")
    };
    let agent = active.id;
    if let Turn::Accepted { terminal, .. } = &mut active.turn {
        *terminal = true;
    }
    store::save(task, &workflow).await.unwrap();
    flag_agent(
        task,
        agent,
        AgentState::Failed,
        AttentionReason::TurnFailed,
        "The agent turn failed in Conn (provider_error: api_error_529).",
    )
    .await
    .unwrap();
    conn_answers(
        &fake,
        Some(run_answer(
            "run-1",
            "failed",
            Some(TurnFailureReason::ServerError),
        )),
    );
    reconcile(&host).await.unwrap();
    retries::tick_at(&host, later()).await.unwrap();
    assert_eq!(rows(task).await, 0);
    assert_eq!(prompts(&fake).len(), 1);
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["attention"]["reason"], "turn_failed");
    assert_eq!(shown["attention"]["failure"], Value::Null);
}
