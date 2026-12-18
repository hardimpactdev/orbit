//! Automatic retries (`task_retries`, [`crate::retries`]) against the wake tests' fake Host: a transient failure records
//! its retry beside its flag, the tick runs it within the kind's budget and clears both on success, a spent budget
//! leaves the flag for its manual verb, and holds or judgment calls never retry.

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

/// `group` waits for review on an approval in `pr_when_done`, whose automatic publication GitHub refuses once.
async fn failed_publication(fake: &Arc<Fake>, group: &Row) {
    approved_unpublished(group, Some(publish::Mode::PrWhenDone), None).await;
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
    approved_unpublished(&group, Some(publish::Mode::PrWhenDone), None).await;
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

#[laravel::test(app = app)]
async fn a_failed_cleanup_after_a_merge_retries_and_ends_the_task(_app: Application) {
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
    let host = fake.host();
    *fake.destroy_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "node.unavailable",
        "Node dev is offline.",
    ));

    crate::merged::schedule(group.id);
    until(&fake, || async {
        retry(group.id, RetryKind::Cleanup).await.is_some()
    })
    .await;
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::CleanupFailed));
    assert_eq!(
        tasks::status_of(&task).unwrap(),
        TaskStatus::WaitingForReview
    );

    *fake.destroy_refusal.lock().unwrap() = None;
    retries::tick_at(&host, later()).await.unwrap();
    until(&fake, || async {
        tasks::find(group.id).await.unwrap().ended_at.is_some()
    })
    .await;
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&task).unwrap(), TaskStatus::Completed);
    assert_eq!(rows(group.id).await, 0);
}

#[laravel::test(app = app)]
async fn unanswered_probes_flag_node_offline_and_an_answer_clears_their_count(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start(&host, group.id, None).await.unwrap();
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
    let _ = start(&host, group.id, None).await;
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
    assert!(retry(group.id, RetryKind::TurnDispatch).await.is_some());

    *fake.turn_refusal.lock().unwrap() = None;
    retries::tick_at(&host, later()).await.unwrap();
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
    assert_eq!(rows(group.id).await, 0);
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
        AttentionReason::ReviewBlocked,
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
    assert_eq!(rows(group.id).await, 0);
    woken(&fake).await;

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
