//! A task that only waits on its open pull request puts its task instance to sleep (`task/park-and-wake`): it parks
//! once the last step that needs the task instance ends, and not while any of them is pending, running or unsettled.
//! The steps run against the wake tests' fake Host.

use super::*;
use crate::park;
use crate::workflow::review_guard_tests::{approval_of, changes_on, sha};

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
pub(super) async fn parked(fake: &Fake) {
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

/// `group` approved `HEAD` with its reviewer's receipt and has not published it yet.
pub(super) async fn approved(group: &Row) {
    let mut workflow = queue(group, Role::Reviewer, Some(commit(HEAD)), "Review.")
        .await
        .unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the reviewer")
    };
    let review: Review = serde_json::from_value(json!({
        "verdict": "approved",
        "commit": HEAD,
        "blocking_findings": [], "objective_evidence":[{"id":"test","evidence":"Reviewed checkout"}],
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
    workflow.step = Step::Approved(commit(HEAD));
    store::save(group.id, &workflow).await.unwrap();
    store::progress(group.id, TaskStatus::WaitingForReview)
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

/// `group`'s published `HEAD` as a managed draft: its reviewer handed in `verdict` and ended its turn, and hosted CI has
/// no result yet.
async fn drafted(group: &Row, verdict: Value) {
    published(group).await;
    let mut workflow = queue(group, Role::Reviewer, Some(commit(HEAD)), "Review.")
        .await
        .unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected the reviewer")
    };
    let review: Review = serde_json::from_value(verdict).unwrap();
    let handoff = store::handoff(
        group.id,
        group.id,
        active.id,
        "run-1",
        Receipt::Review(&review),
    )
    .await
    .unwrap();
    active.turn = Turn::Accepted {
        run_id: "run-1".into(),
        requests: vec![],
        terminal: true,
        ended: true,
        later: vec![],
        accepted_at: None,
        last_progress_at: None,
        baseline_progress: None,
        progress: None,
        checkpoint: None,
        ended_at: None,
        unreachable: false,
    };
    workflow.review.draft = Some(Draft {
        head: commit(HEAD),
        needs_evidence: false,
        ci: None,
        reviewed: true,
        rejection: matches!(review, Review::ChangesRequested { .. }).then_some(handoff),
        ready: false,
        update_body: false,
    });
    workflow.only_work = Some(commit(HEAD));
    store::save(group.id, &workflow).await.unwrap();
    store::progress(group.id, TaskStatus::Reviewing)
        .await
        .unwrap();
}

/// CI of the parked or awake draft ends with `red`, or green without one, and the round that follows is sent.
async fn ci_ends(fake: &Arc<Fake>, task: i64, red: Option<&str>) {
    let outcome = if red.is_some() {
        CiOutcome::Red
    } else {
        CiOutcome::Green
    };
    observe_ci(task, &commit(HEAD), outcome, None)
        .await
        .unwrap();
    assert!(
        tasks::transaction(join(task, &commit(HEAD), red))
            .await
            .unwrap()
    );
    dispatch_with_host(&fake.host(), task).await.unwrap();
}

/// An approved draft holds no slot while hosted CI runs, and green CI needs no wake.
#[laravel::test(app = app)]
async fn an_approved_draft_parks_while_hosted_ci_runs_and_turns_ready_asleep(_app: Application) {
    let group = task_with_instance().await;
    drafted(&group, approval_of(&commit(HEAD))).await;
    let fake = fake("awake").await;
    let busy: [fn(&mut Workflow); 7] = [
        |w| w.review.draft.as_mut().unwrap().reviewed = false,
        // Red CI recorded before every check ended is about to start a repair.
        |w| w.review.draft.as_mut().unwrap().ci = Some(CiOutcome::Red),
        |w| w.review.draft.as_mut().unwrap().ci = Some(CiOutcome::Green),
        |w| w.review.draft.as_mut().unwrap().head = sha(9),
        |w| w.publish_operation = Some(Uuid::new_v4()),
        |w| w.review.held = true,
        |w| {
            let Step::Agent(active) = &mut w.step else {
                panic!("expected the reviewer")
            };
            let Turn::Accepted { terminal, .. } = &mut active.turn else {
                panic!("expected an accepted turn")
            };
            *terminal = false;
        },
    ];
    for change in busy {
        let saved = store::workflow(group.id).await.unwrap().unwrap();
        edit(group.id, change).await;
        stays_awake(&fake, group.id).await;
        store::save(group.id, &saved).await.unwrap();
    }

    assert!(consider(&fake, group.id).await);
    assert_eq!((fake.power().as_str(), sleeps(&fake)), ("asleep", 1));
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&task).unwrap(), TaskStatus::Reviewing);
    assert_eq!(attention(&task), None);
    assert!(!consider(&fake, group.id).await, "asleep already");

    ci_ends(&fake, group.id, None).await;
    ready(group.id, &commit(HEAD)).await.unwrap();
    crate::wake::settled_claims().await;
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(
        tasks::status_of(&task).unwrap(),
        TaskStatus::WaitingForReview
    );
    assert_eq!(fake.power(), "asleep");
    assert!(!fake.calls().contains(&"instance_wake"));
}

#[laravel::test(app = app)]
async fn a_parked_draft_wakes_for_the_repair_of_red_ci(_app: Application) {
    let group = task_with_instance().await;
    drafted(&group, approval_of(&commit(HEAD))).await;
    let fake = fake("awake").await;
    assert!(consider(&fake, group.id).await);
    assert_eq!(fake.power(), "asleep");

    ci_ends(&fake, group.id, Some("lint failed on this head")).await;
    woken(&fake).await;
    crate::wake::settled_claims().await;
    let turn = fake
        .calls()
        .iter()
        .filter(|call| **call == "task_turn")
        .count();
    assert_eq!(turn, 1, "{:?}", fake.calls());
    assert!(draft(group.id).await.unwrap().is_none());
    // The repair runs now: nothing parks it.
    assert!(!consider(&fake, group.id).await);
    assert_eq!((fake.power().as_str(), sleeps(&fake)), ("awake", 1));
}

/// A change request starts a repair, so its draft never parks, also one an earlier Hub saved without marking it.
#[laravel::test(app = app)]
async fn a_rejected_draft_stays_awake(_app: Application) {
    let group = task_with_instance().await;
    drafted(&group, changes_on(&commit(HEAD), "Validate the cart")).await;
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
    edit(group.id, |workflow| {
        workflow.review.draft.as_mut().unwrap().rejection = None;
    })
    .await;
    stays_awake(&fake, group.id).await;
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
            corrected: false,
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
async fn an_pending_fixup_keeps_the_task_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    feedback::append(group.id, "review:5", &feedback::brief(&feedback()))
        .await
        .unwrap();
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
async fn a_macos_task_vm_parks_and_releases_only_its_slot(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    mac_vm(&fake, group.id).await;
    assert!(!tasks_store::drop_slot(group.id).await.unwrap());
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .unwrap()
            .slot_held
    );
    assert!(consider(&fake, group.id).await);
    assert_eq!(fake.power(), "asleep");
    let binding = tasks_store::task_instance(group.id).await.unwrap().unwrap();
    assert_eq!(binding.host.as_deref(), Some("mini"));
    assert_eq!(binding.instance_id, Some(INSTANCE));
    assert!(!binding.slot_held);
}

#[laravel::test(app = app)]
async fn mac_attention_parks_but_an_uncertain_wake_keeps_the_slot(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::flag(group.id, AttentionReason::ReviewLimit, None, Utc::now())
        .await
        .unwrap();
    let fake = fake("awake").await;
    mac_vm(&fake, group.id).await;
    assert!(consider(&fake, group.id).await);
    assert!(
        !tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .unwrap()
            .slot_held
    );
    *fake.wake_error.lock().unwrap() = Some("Guest readiness failed".into());
    wake::retry(group.id).await.unwrap();
    woken(&fake).await;
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::WakeFailed)
    );
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .unwrap()
            .slot_held
    );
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

    // The next event that leaves the task only waiting, here the Hub's start, tries again.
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
    start_claimed(&fake.host(), group.id).await.unwrap();
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake", "instance_sleep_frozen"]);
    assert_eq!(fake.power(), "asleep");
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

#[laravel::test(app = app)]
async fn wake_repark_running_task_with_nothing_to_run_parks(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    mac_vm(&fake, group.id).await;
    failed_turn(&fake, group.id).await;
    assert!(consider(&fake, group.id).await);
    fake.calls.lock().unwrap().clear();

    // The wake resumes the existing step without task:start queuing a replacement turn.
    wake::retry(group.id).await.unwrap();
    woken(&fake).await;

    assert_eq!(
        fake.calls(),
        ["instance_wake", "task_history", "instance_sleep_frozen"]
    );
    assert_eq!(fake.power(), "asleep");
    let binding = tasks_store::task_instance(group.id).await.unwrap().unwrap();
    assert!(!binding.slot_held);
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&task).unwrap(), TaskStatus::Running);
    assert_eq!(attention(&task), Some(AttentionReason::TurnFailed));
}

#[laravel::test(app = app)]
async fn wake_repark_running_task_with_pending_turn_stays_awake(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("asleep").await;
    // A missing acknowledgement leaves the turn pending even after dispatch.
    *fake.turn_refusal.lock().unwrap() =
        Some(Refusal::new(503, "conn.unavailable", "No acknowledgement."));
    start_claimed(&fake.host(), group.id).await.unwrap();
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake", "task_turn"]);
    assert!(turn_pending(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
    assert_eq!(fake.power(), "awake");
}

#[laravel::test(app = app)]
async fn wake_repark_inspection_wake_stays_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    explicit_request(&fake.host(), group.id, Uuid::new_v4())
        .await
        .unwrap();
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake"]);
    assert_eq!(fake.power(), "awake");
}

#[laravel::test(app = app)]
async fn wake_repark_interactive_task_stays_awake(_app: Application) {
    let group = interactive_started().await;
    let fake = fake("awake").await;
    failed_turn(&fake, group.id).await;
    *fake.power.lock().unwrap() = "asleep";
    wake::retry(group.id).await.unwrap();
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake"]);
    assert_eq!(fake.power(), "awake");
}

#[laravel::test(app = app)]
async fn wake_repark_waiting_for_review_still_parks(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("asleep").await;
    wake::retry(group.id).await.unwrap();
    woken(&fake).await;

    assert_eq!(fake.calls(), ["instance_wake", "instance_sleep_frozen"]);
    assert_eq!(fake.power(), "asleep");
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
    approved(&group).await;
    let implementer = store::agent_for(group.id, Role::Implementer).await.unwrap();
    store::accept(
        implementer,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: "thread-impl".into(),
            run_id: "run-impl".into(),
        },
    )
    .await
    .unwrap();
    let delivery: Delivery = serde_json::from_value(json!({
        "candidate_commit": HEAD,
        "check_results": [],
        "objective_evidence":[{"id":"test","evidence":"Checked checkout"}],"verification_summary": "Ready.",
    }))
    .unwrap();
    store::handoff(
        group.id,
        group.id,
        implementer,
        "run-impl",
        Receipt::Delivery(&delivery),
    )
    .await
    .unwrap();
    tasks_store::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)",
    )
    .unwrap()
    .bind(group.id)
    .bind(
        json!({"number": 7, "url": "https://github.com/acme/shop/pull/7", "commit": HEAD})
            .to_string(),
    )
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    tasks_store::sql(
        "INSERT INTO task_conflict_rounds (task_id, pull_request, head, base, base_branch, operation_id, source,
             request_id, created_at)
         VALUES (?1, 7, ?2, ?3, 'main', ?4, 'request', ?4, ?5)",
    )
    .unwrap()
    .bind(group.id)
    .bind(HEAD)
    .bind(BASE)
    .bind(Uuid::new_v4().to_string())
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    let queue = laravel::container::resolve::<MergeQueue>().await.unwrap();
    *queue.live.lock().unwrap() = Some(orbit_extension::task_merge::LivePullRequest {
        number: 7,
        head: commit(HEAD),
        head_branch: NAME.into(),
        base: commit(BASE),
        base_branch: "main".into(),
        base_tip: commit(BASE),
        open: true,
        draft: false,
        mergeable: Some(false),
        queued: false,
    });
    let fake = fake("awake").await;

    let refused = crate::conflict::request(fake.host(), group.id)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "tasks.merge_round_unavailable", "{refused:?}");
    assert!(
        refused.message.contains("already had a conflict round"),
        "{refused:?}"
    );
    parked(&fake).await;
    assert_eq!(fake.calls(), ["task_history", "instance_sleep_frozen"]);
}

#[laravel::test(app = app)]
async fn hub_start_parks_a_waiting_task_and_leaves_a_parked_one_asleep(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    // The Hub stopped after the publication and before the park.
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
    // The waiting state as a Hub from before this change wrote it, with none of the later optional fields.
    let state = json!({
        "work": group.id,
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

/// Starts a park in the background while the node holds its sleep, and waits until the sleep Operation runs.
async fn park_held(
    fake: &Arc<Fake>,
    task: i64,
) -> (Arc<tokio::sync::Notify>, tokio::task::JoinHandle<bool>) {
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.sleep_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let host = fake.host();
    let parking = laravel::task::spawn(async move { park::consider(&host, task).await.unwrap() });
    for _ in 0..400 {
        if sleeps(fake) == 1 {
            return (gate, parking);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the park did not start its sleep: {:?}", fake.calls());
}

#[laravel::test(app = app)]
async fn a_park_lets_go_of_the_task_while_the_node_puts_it_to_sleep(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    let (gate, parking) = park_held(&fake, group.id).await;

    // The sleep runs on the node and no task lock is held: every other step can take the task.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fake.task_locks.load(std::sync::atomic::Ordering::SeqCst), 0);
    gate.notify_one();
    assert!(parking.await.unwrap());
    assert!(!*fake.locked_during_sleep.lock().unwrap());
    assert_eq!(fake.power(), "asleep");
}

#[laravel::test(app = app)]
async fn a_second_park_during_a_sleep_in_flight_starts_no_second_sleep(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    let (gate, parking) = park_held(&fake, group.id).await;

    // The running sleep holds the task instance, so a second trigger finds nothing to park.
    assert!(!consider(&fake, group.id).await);
    reconcile(&fake.host()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sleeps(&fake), 1);

    gate.notify_one();
    assert!(parking.await.unwrap());
    assert_eq!(sleeps(&fake), 1);
}

#[laravel::test(app = app)]
async fn feedback_during_a_held_sleep_is_recorded_at_once_and_its_round_runs_after_a_wake(
    _app: Application,
) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    let (gate, parking) = park_held(&fake, group.id).await;

    // The round is recorded while the node still freezes the task instance; its turn waits for a wake.
    tokio::time::timeout(Duration::from_secs(2), feedback_round(&fake.host(), &group))
        .await
        .expect("the feedback waited for the sleep");
    assert!(tasks_store::wake_requested(group.id).await.unwrap());
    assert!(!fake.calls().contains(&"task_turn"));

    // The sleep ends, the wake waits for it and wakes the task instance, and the round's turn goes out.
    gate.notify_one();
    assert!(parking.await.unwrap());
    woken(&fake).await;
    assert_eq!(
        fake.calls(),
        ["instance_sleep_frozen", "instance_wake", "task_turn"]
    );
    assert_eq!(fake.power(), "awake");
    assert!(turn_accepted(
        &store::workflow(group.id).await.unwrap().unwrap()
    ));
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

/// The task instance still reads awake while the node freezes it, so feedback that comes then asks for no slot. Once it
/// sleeps, its wake takes its turn behind the older one that waits for two slots.
#[laravel::test(app = app)]
async fn feedback_during_a_held_sleep_waits_behind_an_older_deferred_wake(_app: Application) {
    use super::deferred_wakes::{OTHER, another, ask, reserved, signal, slots, waiting};

    let group = task_with_instance().await;
    published(&group).await;
    let older = another().await;
    published(&tasks::find(older).await.unwrap()).await;
    let fake = fake("awake").await;
    *fake.instance_override.lock().unwrap() = Some(Box::new(|facts| {
        if facts.id == OTHER {
            facts.power = "asleep".into();
        }
    }));
    fake.needed_task_slots.lock().unwrap().insert(OTHER, 2);
    slots(&fake, 2, 2);
    ask(&fake, older).await;
    let (gate, parking) = park_held(&fake, group.id).await;
    feedback_round(&fake.host(), &group).await;
    wake::settled_claims().await;
    assert_eq!(waiting(group.id).await, Value::Null);

    // The sleep frees one slot; another task instance keeps the other.
    *fake.used_task_slots.lock().unwrap() = 1;
    gate.notify_one();
    assert!(parking.await.unwrap());
    woken(&fake).await;
    crate::queue::settled().await;
    signal(&fake).await;
    let shown = waiting(group.id).await;
    let message = shown["message"].as_str().unwrap();
    assert!(message.contains("an older wake waits"), "{message}");
    assert!(tasks_store::wake_requested(group.id).await.unwrap());
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert_eq!(fake.power(), "asleep");
    assert_eq!(reserved().await, ["dev"]);
    assert!(!fake.calls().contains(&"task_turn"));

    // Both slots are free: the older wake claims them.
    let wakes = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&wakes));
    *fake.used_task_slots.lock().unwrap() = 0;
    signal(&fake).await;
    assert_eq!(wake::claimed_on("dev").await, [OTHER]);
    assert_eq!(waiting(group.id).await["since"], shown["since"]);
}

#[laravel::test(app = app)]
async fn a_finished_edit_loop_parks_once_it_is_published(_app: Application) {
    let group = interactive_started().await;
    // The user finished: the finished commit was checked, approved and published, and the task waits for review.
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.interactive = Some(InteractiveWorkflow {
        turns: 2,
        last_request: None,
        last_run_id: None,
        finished_commit: Some(commit(HEAD)),
        recovered_request_id: None,
    });
    workflow.step = Step::Approved(commit(HEAD));
    store::save(group.id, &workflow).await.unwrap();
    store::progress(group.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
    tasks_store::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)",
    )
    .unwrap()
    .bind(group.id)
    .bind(
        json!({"number": 7, "url": "https://github.com/acme/shop/pull/7", "commit": HEAD})
            .to_string(),
    )
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    // Its copy is a Linux task instance, with no macOS host.
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .unwrap()
            .host
            .is_none()
    );
    let fake = fake("awake").await;
    assert!(consider(&fake, group.id).await);
    assert_eq!(sleeps(&fake), 1);
}

#[laravel::test(app = app)]
async fn a_task_another_step_holds_at_hub_start_still_parks_once_it_is_let_go(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    // A GitHub delivery the Hub's start catches up on holds the task while the startup pass runs.
    fake.busy.lock().unwrap().push(group.id.to_string());
    reconcile(&fake.host()).await.unwrap();
    fake.busy.lock().unwrap().clear();
    parked(&fake).await;
    assert_eq!(fake.calls(), ["instance_sleep_frozen"]);
}

#[laravel::test(app = app)]
async fn a_node_whose_agent_comes_back_parks_its_waiting_tasks_once(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    // The agent refused the freeze-only sleep while it was old.
    *fake.sleep_refusal.lock().unwrap() = Some("action.unknown");
    assert!(!consider(&fake, group.id).await);
    assert_eq!(fake.power(), "awake");

    // Another node's agent coming back changes nothing here.
    *fake.sleep_refusal.lock().unwrap() = None;
    reconcile_on_node(&fake.host(), "other").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sleeps(&fake), 1);

    // The task instance's node runs the new agent: the waiting task parks.
    reconcile_on_node(&fake.host(), "dev").await.unwrap();
    parked(&fake).await;
    assert_eq!(sleeps(&fake), 2);
}

#[laravel::test(app = app)]
async fn a_flapping_agent_starts_no_second_sleep_while_one_runs(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.sleep_gate.lock().unwrap() = Some(Arc::clone(&gate));
    reconcile_on_node(&fake.host(), "dev").await.unwrap();
    for _ in 0..400 {
        if sleeps(&fake) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The agent drops off and comes back while the node still freezes the task instance.
    reconcile_on_node(&fake.host(), "dev").await.unwrap();
    reconcile_on_node(&fake.host(), "dev").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sleeps(&fake), 1);
    gate.notify_one();
    parked(&fake).await;
    assert_eq!(sleeps(&fake), 1);
}

#[laravel::test(app = app)]
async fn an_agent_coming_back_parks_no_task_that_must_stay_awake(_app: Application) {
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
    reconcile_on_node(&fake.host(), "dev").await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sleeps(&fake), 0);
}

#[laravel::test(app = app)]
async fn a_park_reads_usage_before_it_takes_the_task_so_a_start_meanwhile_is_not_refused(
    _app: Application,
) {
    let group = task_with_instance().await;
    published(&group).await;
    // The reviewer's thread is known, so the park takes a usage reading from the task instance first.
    tasks_store::sql(
        "UPDATE task_agents SET environment_id = 'env', conversation_id = 'thread-1' WHERE task_id = ?1",
    )
    .unwrap()
    .bind(group.id)
    .statement()
    .await
    .unwrap();
    let fake = fake("awake").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.metrics_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let host = fake.host();
    let parking =
        laravel::task::spawn(async move { park::consider(&host, group.id).await.unwrap() });
    for _ in 0..400 {
        if fake.metrics_reads.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(fake.metrics_reads.load(std::sync::atomic::Ordering::SeqCst) > 0);

    // The Conn Server is slow to answer: the task lock is free all along, so `task:start` or `task:complete`
    // (which take it with `try_lock`) is not refused `extension.busy`.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fake.task_locks.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(sleeps(&fake), 0);
    gate.notify_one();
    assert!(parking.await.unwrap());
    assert_eq!(fake.power(), "asleep");
}

#[laravel::test(app = app)]
async fn a_round_that_starts_during_the_usage_reading_keeps_the_task_awake(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::sql(
        "UPDATE task_agents SET environment_id = 'env', conversation_id = 'thread-1' WHERE task_id = ?1",
    )
    .unwrap()
    .bind(group.id)
    .statement()
    .await
    .unwrap();
    let fake = fake("awake").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.metrics_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let host = fake.host();
    let parking =
        laravel::task::spawn(async move { park::consider(&host, group.id).await.unwrap() });
    for _ in 0..400 {
        if fake.metrics_reads.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Feedback arrives while the park reads usage: the check under the task lock sees the round and does not park.
    *fake.metrics_gate.lock().unwrap() = None;
    assert_eq!(
        record_feedback(group.id, feedback()).await.unwrap(),
        FeedbackAdmission::Recorded
    );
    gate.notify_one();
    assert!(!parking.await.unwrap());
    assert_eq!(sleeps(&fake), 0);
    assert_eq!(fake.power(), "awake");
}

#[laravel::test(app = app)]
async fn a_check_failed_task_parks_and_wakes_on_task_start(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agents(group.id, None).await.unwrap()[0].id;
    let delivery: Delivery = serde_json::from_value(json!({
        "candidate_commit": HEAD,
        "check_results": [],
        "objective_evidence":[{"id":"test","evidence":"Checked checkout"}],"verification_summary": "Ready.",
    }))
    .unwrap();
    let handoff = store::handoff(
        group.id,
        group.id,
        agent,
        "run-1",
        Receipt::Delivery(&delivery),
    )
    .await
    .unwrap();
    // A check that could not run, with no repair attempt spent: `task:start` runs it again.
    edit(group.id, |workflow| {
        workflow.step = Step::Checking {
            handoff,
            commit: commit(HEAD),
            operation: None,
            corrected: false,
        };
    })
    .await;
    tasks_store::flag(
        group.id,
        AttentionReason::CheckFailed,
        Some("instance.check_candidate_unavailable: The checkout is not clean."),
        Utc::now(),
    )
    .await
    .unwrap();
    fake.calls.lock().unwrap().clear();

    assert!(consider(&fake, group.id).await);
    assert_eq!(fake.calls(), ["task_history", "instance_sleep_frozen"]);
    assert_eq!(fake.power(), "asleep");

    // `task:start` wakes the parked `check_failed` task and re-runs the pending check.
    start_claimed(&host, group.id).await.unwrap();
    woken(&fake).await;
    assert_eq!(fake.power(), "awake");
    assert!(fake.calls().contains(&"instance_wake"));
    assert!(fake.calls().contains(&"instance_check"));
}

async fn failed_turn(fake: &Arc<Fake>, task: i64) {
    start_claimed(&fake.host(), task).await.unwrap();
    edit(task, |workflow| {
        let Step::Agent(ActiveAgent {
            turn: Turn::Accepted { terminal, .. },
            ..
        }) = &mut workflow.step
        else {
            panic!("expected an accepted turn");
        };
        *terminal = true;
    })
    .await;
    tasks_store::flag(
        task,
        AttentionReason::TurnFailed,
        Some("The agent turn failed in Conn."),
        Utc::now(),
    )
    .await
    .unwrap();
    fake.calls.lock().unwrap().clear();
}

#[laravel::test(app = app)]
async fn a_turn_failed_task_parks_and_wakes_on_task_start(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    failed_turn(&fake, group.id).await;

    assert!(consider(&fake, group.id).await);
    assert_eq!(fake.calls(), ["task_history", "instance_sleep_frozen"]);
    assert_eq!(fake.power(), "asleep");

    // `task:start` wakes the parked instance and retries the failed turn.
    start_claimed(&host, group.id).await.unwrap();
    woken(&fake).await;
    assert_eq!(
        fake.calls(),
        [
            "task_history",
            "instance_sleep_frozen",
            "instance_wake",
            "task_turn"
        ]
    );
    assert_eq!(fake.power(), "awake");
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

#[laravel::test(app = app)]
async fn a_publish_failed_task_parks_and_cancels_after_one_safety_wake(_app: Application) {
    // 1. Background publish failure automatically parks and frees its slot; cancel wakes it once to read its unsaved
    //    work, then destroys it.
    let group = task_with_instance().await;
    approved(&group).await;
    let fake = fake("awake").await;
    *fake.publish_refusal.lock().unwrap() = Some(Refusal::conflict(
        "tasks.publish_failed",
        "GitHub rejected the push.",
    ));
    publish::schedule(fake.host(), group.id);
    parked(&fake).await;
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::PublishFailed)
    );
    assert_eq!(fake.power(), "asleep");

    // Cancelling a parked `publish_failed` task spends its one safety wake without the task lock, reads its work once
    // the task instance is awake, and destroys it.
    let before = fake.calls().len();
    let waiting = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        crate::teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(waiting.code, crate::teardown::WAKING);
    woken(&fake).await;
    let after = &fake.calls()[before..];
    assert_eq!(
        after
            .iter()
            .filter(|call| **call == "instance_wake")
            .count(),
        1,
        "{after:?}"
    );
    let read = after.iter().position(|call| *call == "task_work").unwrap();
    let destroyed = after
        .iter()
        .position(|call| *call == "instance_destroy")
        .unwrap();
    assert!(read < destroyed, "{after:?}");
    assert_eq!(
        tasks::status_of(&tasks::find(group.id).await.unwrap()).unwrap(),
        TaskStatus::Cancelled
    );
}

/// Whoever takes the task lock after a failed publication can wait for its park: it counts before the lock is free.
#[laravel::test(app = app)]
async fn a_failed_publications_park_is_counted_before_the_task_lock_is_free(_app: Application) {
    let group = task_with_instance().await;
    approved(&group).await;
    let fake = fake("awake").await;
    *fake.publish_refusal.lock().unwrap() = Some(Refusal::conflict(
        "tasks.publish_failed",
        "GitHub rejected the push.",
    ));
    let host = fake.host();
    publish::schedule(Arc::clone(&host), group.id);
    while attention(&tasks::find(group.id).await.unwrap()).is_none() {
        tokio::task::yield_now().await;
    }
    drop(host.lock(SLUG, &group.id.to_string()).await.unwrap());
    park::settled().await;
    assert_eq!(sleeps(&fake), 1, "{:?}", fake.calls());
}

#[laravel::test(app = app)]
async fn a_parked_publish_failed_task_wakes_and_publishes_on_retry(_app: Application) {
    let group = task_with_instance().await;
    approved(&group).await;
    let fake = fake("awake").await;
    tasks_store::flag(
        group.id,
        AttentionReason::PublishFailed,
        Some("Temporary GitHub error."),
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(consider(&fake, group.id).await);
    assert_eq!(fake.power(), "asleep");

    // `task:complete` asks `publish::release`, which requests a wake and returns `tasks.instance_waking`;
    // the wake then publishes the approved commit and re-parks.
    let err = publish::release(&fake.host(), group.id).await.unwrap_err();
    assert_eq!(err.code, "tasks.instance_waking");
    woken(&fake).await;
    assert!(fake.calls().contains(&"instance_wake"));
    assert!(fake.calls().contains(&"ready_task_pull_request"));
    assert!(
        publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
}

#[laravel::test(app = app)]
async fn a_review_limit_task_parks_and_wakes_on_task_start(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let mut workflow = queue(&group, Role::Implementer, None, "Fix review findings.")
        .await
        .unwrap();
    workflow.review.held = true;
    store::save(group.id, &workflow).await.unwrap();
    tasks_store::flag(
        group.id,
        AttentionReason::ReviewLimit,
        Some(REVIEW_LIMIT_MESSAGE),
        Utc::now(),
    )
    .await
    .unwrap();
    fake.calls.lock().unwrap().clear();

    assert!(consider(&fake, group.id).await);
    assert_eq!(fake.calls(), ["task_history", "instance_sleep_frozen"]);
    assert_eq!(fake.power(), "asleep");

    start_claimed(&host, group.id).await.unwrap();
    woken(&fake).await;
    assert_eq!(
        fake.calls(),
        [
            "task_history",
            "instance_sleep_frozen",
            "instance_wake",
            "task_turn"
        ]
    );
    assert_eq!(fake.power(), "awake");
}

#[laravel::test(app = app)]
async fn an_approval_flag_stays_awake_for_the_operator(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    tasks_store::flag(
        group.id,
        AttentionReason::Approval,
        Some("Approval needed in Conn."),
        Utc::now(),
    )
    .await
    .unwrap();
    let fake = fake("awake").await;
    stays_awake(&fake, group.id).await;
}

#[laravel::test(app = app)]
async fn turn_finished_after_turn_failed_does_not_schedule_spurious_park_before_work_settled(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, group.id).await.unwrap();
    let agent = store::agent(store::agents(group.id, None).await.unwrap()[0].id)
        .await
        .unwrap();
    let thread_id = agent.conversation_id.unwrap();
    let run_id = match &store::workflow(group.id).await.unwrap().unwrap().step {
        Step::Agent(active) => match &active.turn {
            Turn::Accepted { run_id, .. } => run_id.clone(),
            Turn::Pending { .. } => panic!("expected accepted turn"),
        },
        _ => panic!("expected agent step"),
    };

    // Refuse freeze-sleep so the instance remains awake while observing the late `TurnFinished`.
    *fake.sleep_refusal.lock().unwrap() = Some("action.unknown");
    let obs = |id: &str, event| orbit_proto::conn::Observation {
        instance_id: u64::try_from(INSTANCE).unwrap(),
        event_id: id.into(),
        thread_id: thread_id.clone(),
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event,
    };

    conn_answers(&fake, Some(run_answer(&run_id, "failed", None)));
    observe(
        Arc::clone(&host),
        &obs(
            "failed",
            orbit_proto::conn::Event::TurnFailed {
                run_id: run_id.clone(),
                error_class: Some("provider".into()),
                error_code: None,
                error_reason: None,
            },
        ),
    )
    .await
    .unwrap();
    park::settled().await;
    assert_eq!(
        attention(&tasks::find(group.id).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );

    fake.calls.lock().unwrap().clear();
    let reads_before = fake.metrics_reads.load(std::sync::atomic::Ordering::SeqCst);

    // `TurnFinished` (`Transition::Ended`) arrives right before `WorkSettled`: must refresh metrics
    // exactly once and must NOT schedule a spurious attention park (no second metrics pull or sleep).
    observe(
        Arc::clone(&host),
        &obs(
            "finished",
            orbit_proto::conn::Event::TurnFinished { run_id },
        ),
    )
    .await
    .unwrap();
    park::settled().await;

    assert_eq!(
        fake.metrics_reads.load(std::sync::atomic::Ordering::SeqCst),
        reads_before + 1
    );
    assert!(
        !fake.calls().contains(&"instance_sleep_frozen"),
        "unexpected park scheduled on TurnFinished: {:?}",
        fake.calls()
    );
}

/// `task:start` on an awake task flagged `publish_failed` retries the publication at once. Once the start lets go of
/// the task lock, the task parks whether the retry failed again, keeping its error, or published; only a publication
/// tells the merge queue, as a retried head may bring no new GitHub event.
#[laravel::test(app = app)]
async fn an_awake_publish_failed_retry_parks_either_way_and_tells_the_merge_queue_once_published(
    _app: Application,
) {
    let group = task_with_instance().await;
    publish_failed(&group).await;
    let fake = fake("awake").await;
    let host = fake.host();
    let queue = laravel::container::resolve::<MergeQueue>().await.unwrap();

    *fake.publish_refusal.lock().unwrap() =
        Some(Refusal::conflict("github.refused", "GitHub refused again."));
    let refused = start_claimed(&host, group.id).await.unwrap_err();
    assert_eq!(refused.code, "github.refused", "{refused:?}");
    parked(&fake).await;
    assert_eq!(fake.calls()[..3], PUBLICATION);
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::PublishFailed));
    assert!(
        task.attention
            .unwrap()
            .message
            .is_some_and(|message| message.contains("GitHub refused again."))
    );
    assert!(queue.published.lock().unwrap().is_empty());

    *fake.publish_refusal.lock().unwrap() = None;
    *fake.power.lock().unwrap() = "awake";
    start_claimed(&host, group.id).await.unwrap();
    parked(&fake).await;
    assert!(!fake.calls().contains(&"instance_wake"));
    assert!(
        publish::already_published(group.id, &commit(HEAD))
            .await
            .unwrap()
    );
    assert_eq!(attention(&tasks::find(group.id).await.unwrap()), None);
    assert_eq!(*queue.published.lock().unwrap(), [group.id]);
}

/// `task:start` on a sleeping task flagged `publish_failed` whose wake succeeds but whose publication fails again keeps
/// the flag with the new error and still parks the idle task instance; the merge queue is not told.
#[laravel::test(app = app)]
async fn an_asleep_publish_failed_retry_that_fails_again_still_parks(_app: Application) {
    let group = task_with_instance().await;
    publish_failed(&group).await;
    let fake = fake("asleep").await;
    let host = fake.host();
    let queue = laravel::container::resolve::<MergeQueue>().await.unwrap();

    *fake.publish_refusal.lock().unwrap() =
        Some(Refusal::conflict("github.refused", "GitHub refused again."));
    let refused = start_claimed(&host, group.id).await.unwrap_err();
    assert_eq!(refused.code, "tasks.instance_waking", "{refused:?}");
    woken(&fake).await;
    parked(&fake).await;
    let calls = fake.calls();
    assert_eq!(
        calls[..4],
        [
            "instance_wake",
            PUBLICATION[0],
            PUBLICATION[1],
            PUBLICATION[2]
        ],
        "{calls:?}"
    );
    assert!(calls.contains(&"instance_sleep_frozen"), "{calls:?}");
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(attention(&task), Some(AttentionReason::PublishFailed));
    assert!(
        task.attention
            .unwrap()
            .message
            .is_some_and(|message| message.contains("GitHub refused again."))
    );
    assert!(queue.published.lock().unwrap().is_empty());
}

#[laravel::test(app = app)]
async fn a_pending_turn_dispatch_retry_keeps_the_task_instance_awake(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.prompt_failed",
        "conn.provider_cli_missing: shark does not hold the approved codex CLI yet",
    ));
    start_claimed(&host, group.id).await.unwrap();
    assert!(
        crate::retries::pending_turn_dispatch(group.id)
            .await
            .unwrap()
    );
    fake.calls.lock().unwrap().clear();

    assert!(!consider(&fake, group.id).await);
    assert_eq!(fake.power(), "awake");
    assert!(!fake.calls().contains(&"instance_sleep_frozen"));
}
