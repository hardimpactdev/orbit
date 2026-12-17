//! A task that only waits on its open pull request puts its task instance to sleep (`task/park-and-wake`): it parks
//! once the last step that needs the task instance ends, and not while any of them is pending, running or unsettled.
//! The steps run against the wake tests' fake Host.

use super::*;
use crate::park;

/// Looks at parking `task` now, as each step that can leave a task only waiting does.
async fn consider(fake: &Arc<Fake>, task: i64) -> bool {
    park::consider(&fake.host(), task).await.unwrap()
}

fn sleeps(fake: &Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|call| **call == "instance_sleep_frozen")
        .count()
}

/// Waits for a park looked at in the background to put the task instance to sleep.
async fn parked(fake: &Fake) {
    for _ in 0..400 {
        if fake.power() == "asleep" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the task did not park: {:?}", fake.calls());
}

/// `task` does not park: no sleep is asked for, and the task is left as it was.
async fn stays_awake(fake: &Arc<Fake>, task: i64) {
    let before = tasks::find(task).await.unwrap();
    assert!(!consider(fake, task).await);
    assert_eq!(sleeps(fake), 0, "{:?}", fake.calls());
    let after = tasks::find(task).await.unwrap();
    assert_eq!(attention(&after), attention(&before));
    assert_eq!(after.status, before.status);
}

/// `group` approved `HEAD` with its reviewer's receipt, in `pr_when_done` mode, and has not published it yet.
async fn approved(group: &Row) {
    let mut workflow = queue(
        group,
        group,
        TaskOrchestration::default(),
        Role::Reviewer,
        Some(commit(HEAD)),
        "Review.",
    )
    .await
    .unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the reviewer")
    };
    let review: Review = serde_json::from_value(json!({
        "verdict": "approved",
        "commit": HEAD,
        "blocking_findings": [],
        "title": "Fix checkout",
        "body": "Describe what changed.",
    }))
    .unwrap();
    store::handoff(
        group.id,
        group.id,
        active.id,
        "run-1",
        Receipt::Review(&review),
    )
    .await
    .unwrap();
    workflow.checked_mode = Some(publish::Mode::PrWhenDone);
    workflow.step = Step::Approved(commit(HEAD));
    store::save(group.id, &workflow).await.unwrap();
    store::progress(group.id, group.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
}

async fn edit(task: i64, change: impl FnOnce(&mut Workflow)) {
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    change(&mut workflow);
    store::save(task, &workflow).await.unwrap();
}

#[laravel::test(app = app)]
async fn a_task_parks_once_its_publication_ends_and_not_before(_app: Application) {
    let group = task_with_instance().await;
    approved(&group).await;
    let fake = fake("awake").await;
    // Approved but not yet published: the publication still needs the task instance.
    stays_awake(&fake, group.id).await;

    publish::schedule(fake.host(), group.id);
    parked(&fake).await;
    assert_eq!(
        fake.calls(),
        [
            "export_task_branch",
            "push_task_branch",
            "ready_task_pull_request",
            "instance_sleep_frozen"
        ]
    );
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(
        tasks::status_of(&task).unwrap(),
        TaskStatus::WaitingForReview
    );
    assert_eq!(attention(&task), None);
}

#[laravel::test(app = app)]
async fn a_task_waiting_on_its_open_pull_request_parks(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    assert!(consider(&fake, group.id).await);
    assert_eq!(fake.calls(), ["instance_sleep_frozen"]);
    assert_eq!(fake.power(), "asleep");
    // Asleep already: nothing more to do.
    assert!(!consider(&fake, group.id).await);
    assert_eq!(sleeps(&fake), 1);
}

#[laravel::test(app = app)]
async fn a_queued_fixup_turn_keeps_the_task_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    // Trusted feedback was recorded and its round's turn not sent yet.
    assert_eq!(
        record_feedback(group.id, feedback()).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn a_turn_that_ended_but_has_not_settled_keeps_the_task_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    feedback_round(&fake.host(), &group).await;
    // Conn reported the run's end, not yet that the agent's work settled.
    edit(group.id, |workflow| {
        let Step::Agent(ActiveAgent {
            turn: Turn::Accepted { ended, .. },
            ..
        }) = &mut workflow.step
        else {
            panic!("expected the accepted turn")
        };
        *ended = true;
    })
    .await;
    fake.calls.lock().unwrap().clear();
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn a_running_check_keeps_the_task_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    edit(group.id, |workflow| {
        workflow.step = Step::Checking {
            handoff: 1,
            commit: commit(BASE),
            operation: Some(Uuid::new_v4()),
        };
    })
    .await;
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn a_publication_step_in_flight_keeps_the_task_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    edit(group.id, |workflow| {
        workflow.publish_operation = Some(Uuid::new_v4());
    })
    .await;
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn an_approval_not_yet_republished_keeps_the_task_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    // A round's new commit is approved; the pull request still shows the earlier head.
    edit(group.id, |workflow| {
        workflow.feedback_base = Some(commit(BASE));
        workflow.step = Step::Approved(commit(BASE));
    })
    .await;
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn an_open_fixup_subtask_keeps_the_task_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    feedback::append(&group, &feedback()).await.unwrap();
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn a_requested_wake_keeps_the_task_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::request_wake(group.id, Utc::now())
        .await
        .unwrap();
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn a_flagged_task_stays_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::flag(
        group.id,
        AttentionReason::AgentQuestion,
        Some("The agent asked."),
        Utc::now(),
    )
    .await
    .unwrap();
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn a_task_instance_another_operation_holds_stays_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    *fake.sleeping.lock().unwrap() = true;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn a_merged_task_does_not_park(_app: Application) {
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
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn a_macos_task_vm_never_parks(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::sql(
        "UPDATE task_instances SET host = 'mini', slot_taken_at = ?2 WHERE task_id = ?1",
    )
    .unwrap()
    .bind(group.id)
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn an_approval_held_before_publication_stays_awake(_app: Application) {
    let group = task_with_instance().await;
    tasks_store::sql("UPDATE tasks SET pr_mode = 'review_before_pr' WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    approved(&group).await;
    edit(group.id, |workflow| workflow.checked_mode = None).await;
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
    // Nothing publishes it on its own, so nothing parks it later either.
    publish::schedule(fake.host(), group.id);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.calls(), Vec::<&str>::new());
}

#[laravel::test(app = app)]
async fn a_refused_sleep_leaves_the_task_awake_and_unflagged_until_the_next_event(
    _app: Application,
) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    for code in [
        "instance.sleep_would_stop",
        "instance.lifecycle_busy",
        "instance.sleep_failed",
    ] {
        *fake.sleep_refusal.lock().unwrap() = Some(code);
        assert!(!consider(&fake, group.id).await, "{code}");
        assert_eq!(fake.power(), "awake");
        let task = tasks::find(group.id).await.unwrap();
        assert_eq!(attention(&task), None, "{code}");
        assert_eq!(
            tasks::status_of(&task).unwrap(),
            TaskStatus::WaitingForReview
        );
    }
    // No retry runs on its own.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sleeps(&fake), 3);

    // The next event that leaves the task only waiting, here the Gateway's start, tries again.
    *fake.sleep_refusal.lock().unwrap() = None;
    reconcile(&fake.host()).await.unwrap();
    parked(&fake).await;
    assert_eq!(sleeps(&fake), 4);
}

#[laravel::test(app = app)]
async fn a_wake_with_nothing_left_to_do_parks_again(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::flag(
        group.id,
        AttentionReason::WakeFailed,
        Some("The wake failed."),
        Utc::now(),
    )
    .await
    .unwrap();
    let fake = fake("asleep").await;
    start(&fake.host(), group.id).await.unwrap();
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake", "instance_sleep_frozen"]);
    assert_eq!(fake.power(), "asleep");
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

#[laravel::test(app = app)]
async fn a_wake_for_a_fixup_round_does_not_park_while_the_round_runs(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    feedback_round(&fake.host(), &group).await;
    woken(&fake).await;

    // The round's turn went out after the wake: the task does not only wait, so it stays awake for the round.
    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert_eq!(fake.power(), "awake");
}

#[laravel::test(app = app)]
async fn a_merge_round_on_a_base_already_tried_parks_the_task_again(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let round = MergeRound {
        head: commit(HEAD),
        base: commit(BASE),
        base_branch: "main".into(),
    };
    let tried = round.clone();
    edit(group.id, |workflow| workflow.merge_round = Some(tried)).await;
    let fake = fake("awake").await;

    let refused = start_merge_round(&*fake.host(), group.id, round)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "tasks.merge_round_unavailable");
    parked(&fake).await;
    assert_eq!(fake.calls(), ["instance_sleep_frozen"]);
}

#[laravel::test(app = app)]
async fn gateway_start_parks_a_waiting_task_and_leaves_a_parked_one_asleep(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    // The Gateway stopped after the publication and before the park.
    let fake = fake("awake").await;
    reconcile(&fake.host()).await.unwrap();
    parked(&fake).await;
    assert_eq!(fake.calls(), ["instance_sleep_frozen"]);

    // Another restart while it is parked wakes nothing and asks for no second sleep.
    reconcile(&fake.host()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.calls(), ["instance_sleep_frozen"]);
    assert!(!tasks_store::wake_requested(group.id).await.unwrap());
}

#[laravel::test(app = app)]
async fn a_workflow_saved_before_parking_existed_parks(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    // The waiting state as a Gateway from before this change wrote it, with none of the later optional fields.
    let state = json!({
        "work": group.id,
        "orchestration": TaskOrchestration::default(),
        "step": {"Approved": HEAD},
    });
    tasks_store::sql("UPDATE task_workflows SET state = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(state.to_string())
        .statement()
        .await
        .unwrap();
    assert!(matches!(
        store::workflow(group.id).await.unwrap().unwrap().step,
        Step::Approved(_)
    ));
    let fake = fake("awake").await;
    assert!(consider(&fake, group.id).await);
}
