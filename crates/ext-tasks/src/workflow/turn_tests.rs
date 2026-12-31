//! Failed Conn runs and deliveries of the task Instance's starting commit.

use std::sync::atomic::Ordering;

use orbit_proto::conn::OpenRequest;

use super::*;
use crate::park;

async fn failed_turn(class: Option<&str>, code: Option<&str>) -> String {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), group.id).await.unwrap();
    let failure = Event::TurnFailed {
        run_id: "run-1".into(),
        error_class: class.map(str::to_owned),
        error_code: code.map(str::to_owned),
        error_reason: None,
    };
    let mut event = tests::observation(&thread_of(group.id).await, "failed", failure);
    event.instance_id = u64::try_from(INSTANCE).unwrap();
    // An older agent says only that the thread's work is settled.
    conn_answers(
        &fake,
        Some(ThreadActivity {
            run: None,
            ..run_answer("run-1", "failed", None)
        }),
    );
    for _ in 0..2 {
        observe(fake.host(), &event).await.unwrap();
    }
    let flag = tasks::find(group.id).await.unwrap().attention.unwrap();
    assert_eq!(flag.reason, AttentionReason::TurnFailed);
    assert!(
        !crate::retries::pending_stalled_turn(group.id)
            .await
            .unwrap()
    );
    flag.message.unwrap()
}

#[laravel::test(app = app)]
async fn hub_turn_failed_shows_conn_error_class_and_code(_app: Application) {
    assert_eq!(
        failed_turn(Some("provider_error"), Some("overloaded")).await,
        "The agent turn failed in Conn (provider_error: overloaded)."
    );
}

#[laravel::test(app = app)]
async fn hub_turn_failed_without_conn_details_keeps_todays_message(_app: Application) {
    assert_eq!(
        failed_turn(None, None).await,
        "The agent turn failed in Conn."
    );
}

#[laravel::test(app = app)]
async fn turn_failure_roundtrip_never_shows_untrusted_error_details(_app: Application) {
    // A provider's class and code are untrusted: one that is no plain word is left out whole.
    let code = format!(
        "busy\nTOKEN=synthetic-test-value\u{2029}{}",
        "é".repeat(32_000)
    );
    assert_eq!(
        failed_turn(Some("provider\rerror\u{2028}"), Some(&code)).await,
        TURN_FAILED_MESSAGE
    );
    let task = tasks_store::sql("SELECT task_id FROM task_turn_failures WHERE run_id = 'run-1'")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap();
    // A row written by an older Hub must also be safe when read back through task:show.
    tasks_store::sql(
        "UPDATE task_turn_failures SET error_code = 'invalid provider text' WHERE run_id = 'run-1'",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let shown = tasks::show(task).await.unwrap();
    let failure = &shown["attention"]["failure"];
    assert_eq!(failure["run_id"], "run-1");
    assert!(failure["error_code"].is_null());
}

/// `turn_failure_reconciles_real_state`: what each answer of Conn means for the run Orbit asked about.
#[test]
fn turn_failure_reconciles_real_state_from_conns_answer_about_that_run() {
    use TurnFailureReason::{ServerError, TransportLost, Unknown};
    let observed = TurnFailure::only(ServerError);
    let failed = run_answer("run-1", "failed", Some(ServerError));
    let told = TurnFailure::of_run(failed.run.as_ref().unwrap());
    let judged = |activity: ThreadActivity| judge("run-1", Some(&observed), Some(&activity));

    assert_eq!(judged(failed.clone()), Judged::Failed(told));
    assert_eq!(judge("run-1", None, None), Judged::Unproven);
    for (activity, want) in [
        // Work goes on, whatever the run's own state is.
        (
            ThreadActivity {
                active_run_id: Some("run-2".into()),
                ..failed.clone()
            },
            Judged::Busy,
        ),
        (
            ThreadActivity {
                work_settled: Some(false),
                ..failed.clone()
            },
            Judged::Busy,
        ),
        // An older agent or Conn Server leaves something out, or the answer is about another run.
        (
            ThreadActivity {
                work_settled: None,
                ..failed.clone()
            },
            Judged::Unproven,
        ),
        (
            ThreadActivity {
                latest_run_id: None,
                ..failed.clone()
            },
            Judged::Unproven,
        ),
        (
            ThreadActivity {
                run: None,
                ..failed.clone()
            },
            Judged::Unproven,
        ),
        (
            run_answer("run-2", "failed", Some(ServerError)),
            Judged::Unproven,
        ),
        (run_answer("run-1", "completed", None), Judged::Completed),
    ] {
        assert_eq!(judged(activity.clone()), want, "{activity:?}");
    }
    for contradiction in [
        run_answer("run-1", "failed", Some(TransportLost)),
        run_answer("run-1", "failed", None),
        run_answer("run-1", "interrupted", None),
        run_answer("run-1", "cancelled", None),
    ] {
        let Judged::Unsafe(failure, _) = judged(contradiction.clone()) else {
            panic!("{contradiction:?}")
        };
        assert_eq!(failure.reason, Unknown, "{contradiction:?}");
    }
    let superseded = ThreadActivity {
        latest_run_id: Some("run-2".into()),
        ..failed
    };
    assert!(matches!(judged(superseded), Judged::Unsafe(..)));
    // The account reported a spent window only after the event.
    let spent = run_answer("run-1", "failed", Some(TurnFailureReason::QuotaExhausted));
    assert!(
        matches!(judged(spent), Judged::Failed(f) if f.reason == TurnFailureReason::QuotaExhausted)
    );
    // A run that was stopped without a failure, and a cause that does not pass from a peer that knows no run state.
    for stopped in ["interrupted", "cancelled", "rolled_back"] {
        let answer = run_answer("run-1", stopped, None);
        assert_eq!(
            judge("run-1", None, Some(&answer)),
            Judged::Stopped,
            "{stopped}"
        );
    }
    let auth = TurnFailure::only(TurnFailureReason::AuthFailed);
    let older = ThreadActivity {
        run: None,
        ..run_answer("run-1", "failed", None)
    };
    assert_eq!(
        judge("run-1", Some(&auth), Some(&older)),
        Judged::Failed(auth.clone())
    );
}

/// Starts a task whose first run Conn says failed for a passing cause, while Conn answers `activity` about it.
async fn observed_failure(activity: Option<ThreadActivity>) -> (i64, Arc<Fake>) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    conn_answers(&fake, activity);
    let event = failed_event(task, "run-1", Some(TurnFailureReason::ServerError)).await;
    for _ in 0..2 {
        observe(fake.host(), &event).await.unwrap();
    }
    (task, fake)
}

/// The delivery went on to its reviewer, whom the publication prompts in the background, and the implementer got no other
/// prompt than its first.
async fn assert_only_reviewed(fake: &Fake) {
    let reviewed = async {
        while prompts(fake).len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let reviewed = tokio::time::timeout(Duration::from_secs(10), reviewed).await;
    let prompts = prompts(fake);
    reviewed.unwrap_or_else(|_| panic!("no reviewer was prompted: {prompts:?}"));
    let review = format!("Independently review checked commit {HEAD}.");
    let to_reviewer: Vec<_> = prompts.iter().map(|text| text.contains(&review)).collect();
    assert_eq!(to_reviewer, [false, true], "{prompts:?}");
}

/// Run task:start through the provisioning Operation, including admission and the task lock.
async fn start_offline(fake: &Arc<Fake>, task: i64) -> OperationFacts {
    assert!(tasks::find(task).await.unwrap().node_offline());
    let index = fake.operation_inputs().len();
    lifecycle::start(fake.host(), task, lifecycle::Start::default())
        .await
        .unwrap();
    let id = fake.operation_inputs()[index].0;
    tokio::time::timeout(Duration::from_secs(5), fake.settle(id))
        .await
        .unwrap()
        .unwrap()
}

async fn offline() -> (i64, Arc<Fake>) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    hears(&fake, task, current("run-1", Standing::Unreachable, &[])).await;
    (task, fake)
}

#[laravel::test(app = app)]
async fn task_start_node_offline_waits_for_a_wake_before_probing(_app: Application) {
    let (task, fake) = offline().await;
    *fake.power.lock().unwrap() = "asleep";
    let gate = Arc::new(tokio::sync::Notify::new());
    *fake.gate.lock().unwrap() = Some(Arc::clone(&gate));
    conn_answers(
        &fake,
        Some(ThreadActivity {
            active_run_id: Some("run-1".into()),
            ..run_answer("run-1", "running", None)
        }),
    );
    let done = start_offline(&fake, task).await;
    assert_eq!(done.error_code.as_deref(), Some(wake::waking().code));
    assert!(tasks::find(task).await.unwrap().node_offline());
    assert_eq!(fake.turn_status_reads.load(Ordering::SeqCst), 0);
    gate.notify_one();
    woken(&fake).await;
    assert_eq!(fake.turn_status_reads.load(Ordering::SeqCst), 1);
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    assert_eq!(active_run(task).await, ("run-1".into(), false));
    assert_eq!(prompts(&fake).len(), 1);
}

#[laravel::test(app = app)]
async fn task_start_node_offline_skips_a_wake_on_an_offline_node(_app: Application) {
    let (task, fake) = offline().await;
    *fake.node_offline.lock().unwrap() = true;
    for (power, busy) in [("asleep", false), ("awake", true)] {
        *fake.power.lock().unwrap() = power;
        *fake.sleeping.lock().unwrap() = busy;
        let done = start_offline(&fake, task).await;
        assert_eq!(done.error_code.as_deref(), Some("tasks.node_offline"));
        assert!(!tasks_store::wake_requested(task).await.unwrap());
        assert_eq!(wake_operations(&fake), 0);
        assert!(tasks::find(task).await.unwrap().node_offline());
    }
    assert_eq!(fake.turn_status_reads.load(Ordering::SeqCst), 0);
    assert_eq!(prompts(&fake).len(), 1);
}

#[laravel::test(app = app)]
async fn task_start_node_offline_keeps_the_run_when_the_wake_fails(_app: Application) {
    let (task, fake) = offline().await;
    *fake.sleeping.lock().unwrap() = true;
    fake.fail_wakes(Some("Wake refused."));
    let done = start_offline(&fake, task).await;
    assert_eq!(done.error_code.as_deref(), Some(wake::waking().code));
    woken(&fake).await;
    assert_eq!(wake_operations(&fake), 1);
    assert!(fake.calls().contains(&"instance_wake"));
    assert!(tasks::find(task).await.unwrap().node_offline());
    assert!(!tasks_store::wake_requested(task).await.unwrap());
    assert!(tasks_store::wake_operation(task).await.unwrap().is_none());
    assert!(
        crate::retries::get(task, crate::retries::RetryKind::Wake)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(active_run(task).await, ("run-1".into(), false));
    assert_eq!(prompts(&fake).len(), 1);
}

#[laravel::test(app = app)]
async fn task_start_node_offline_refuses_guidance_and_an_unanswered_probe(_app: Application) {
    let (task, fake) = offline().await;
    let guidance = lifecycle::Start::parse(br#"{"guidance":"Repair the check."}"#).unwrap();
    let refused = lifecycle::start(fake.host(), task, guidance)
        .await
        .unwrap_err();
    assert_eq!(refused.code, "tasks.guidance_unused");
    assert_eq!(fake.turn_status_reads.load(Ordering::SeqCst), 0);
    conn_answers(&fake, None);
    let done = start_offline(&fake, task).await;
    assert_eq!(
        done.error_code.as_deref(),
        Some("tasks.node_offline"),
        "{done:?}"
    );
    assert!(tasks::find(task).await.unwrap().node_offline());
    assert_eq!(active_run(task).await, ("run-1".into(), false));
    assert_eq!(prompts(&fake).len(), 1);
    turn_failures::assert_causes(task, &[]).await;
}

#[laravel::test(app = app)]
async fn task_start_node_offline_resumes_the_same_run_while_waiting_for_review(_app: Application) {
    let (task, fake) = offline().await;
    tasks_store::sql("UPDATE tasks SET status = 'waiting_for_review' WHERE id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    conn_answers(
        &fake,
        Some(ThreadActivity {
            active_run_id: Some("run-1".into()),
            ..run_answer("run-1", "running", None)
        }),
    );
    let done = start_offline(&fake, task).await;
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    assert_eq!(active_run(task).await, ("run-1".into(), false));
    assert_eq!(prompts(&fake).len(), 1);
}

#[laravel::test(app = app)]
async fn task_start_node_offline_settles_a_valid_delivery_without_relocking(_app: Application) {
    let (task, fake) = offline().await;
    let handoff = handoff_in(&prompts(&fake)[0]);
    fake.receipts
        .lock()
        .unwrap()
        .insert(handoff, valid_delivery());
    conn_answers(&fake, Some(run_answer("run-1", "completed", None)));
    // Only the check's background completion may take the task lock again, after start returns.
    let settlement = Arc::new(tokio::sync::Barrier::new(2));
    fake.task_lock_barriers
        .lock()
        .unwrap()
        .insert(task.to_string(), Arc::clone(&settlement));
    let done = start_offline(&fake, task).await;
    tokio::time::timeout(Duration::from_secs(5), settlement.wait())
        .await
        .unwrap();
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
    assert!(!tasks::find(task).await.unwrap().node_offline());
    assert_delivered(task, &fake).await;
}

#[laravel::test(app = app)]
async fn task_start_node_offline_records_a_missing_thread(_app: Application) {
    let (task, fake) = offline().await;
    *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Failed {
        message: "The thread is gone.".into(),
    });
    let done = start_offline(&fake, task).await;
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
    assert_eq!(
        attention(&tasks::find(task).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
    assert_eq!(active_run(task).await, ("run-1".into(), true));
    assert_eq!(prompts(&fake).len(), 1);
    park::settled().await;
}

#[laravel::test(app = app)]
async fn task_start_node_offline_schedules_a_transient_run_failure_once(_app: Application) {
    let (task, fake) = offline().await;
    conn_answers(&fake, Some(failed_run()));
    let done = start_offline(&fake, task).await;
    assert_eq!(done.status, OperationStatus::Succeeded, "{done:?}");
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    assert_eq!(streak(task).await.unwrap().1.as_deref(), Some("run-1"));
    assert_eq!(prompts(&fake).len(), 1);
}

fn failed_run() -> ThreadActivity {
    run_answer("run-1", "failed", Some(TurnFailureReason::ServerError))
}

/// While a run or its background work goes on, nothing is scheduled or flagged. The settle decides, and the retry
/// waits without a flag.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_waits_for_work_that_goes_on(_app: Application) {
    let (task, fake) = observed_failure(Some(ThreadActivity {
        active_run_id: Some("run-1".into()),
        ..failed_run()
    }))
    .await;
    let host = fake.host();
    let undecided = async || {
        assert_eq!(active_run(task).await, ("run-1".to_owned(), false));
        assert_eq!(streak(task).await, None);
        assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    };
    undecided().await;
    conn_answers(
        &fake,
        Some(ThreadActivity {
            work_settled: Some(false),
            ..failed_run()
        }),
    );
    crate::retries::tick(&host).await.unwrap();
    undecided().await;

    conn_answers(&fake, Some(failed_run()));
    let mut settled = tests::observation(
        &thread_of(task).await,
        "settled-1",
        tests::settled("run-1", &[]).0,
    );
    settled.instance_id = u64::try_from(INSTANCE).unwrap();
    observe(Arc::clone(&host), &settled).await.unwrap();
    assert_eq!(active_run(task).await, ("run-1".to_owned(), true));
    let (spent, run, _) = streak(task).await.unwrap();
    assert_eq!((spent, run.as_deref()), (0, Some("run-1")));
    let waiting = tasks::show(task).await.unwrap();
    assert_eq!(waiting["needs_attention"], false);
    assert_eq!(waiting["status"], "running");
    assert_eq!(prompts(&fake).len(), 1);
}

/// The run failed after its agent handed in a valid result, or it completed and its end was lost: the task advances once.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_takes_a_valid_receipt(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    let handoff = handoff_in(&prompts(&fake)[0]);
    fake.receipts
        .lock()
        .unwrap()
        .insert(handoff, valid_delivery());
    conn_answers(&fake, Some(failed_run()));
    let event = failed_event(task, "run-1", Some(TurnFailureReason::ServerError)).await;
    for _ in 0..2 {
        observe(fake.host(), &event).await.unwrap();
    }
    assert_delivered(task, &fake).await;
    assert_only_reviewed(&fake).await;
    assert_eq!(streak(task).await, None);
}

#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_advances_a_completed_run(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    let handoff = handoff_in(&prompts(&fake)[0]);
    fake.receipts
        .lock()
        .unwrap()
        .insert(handoff, valid_delivery());
    conn_answers(&fake, Some(run_answer("run-1", "completed", None)));
    assert!(
        reconcile_active_turn(&fake.host(), task, Utc::now())
            .await
            .unwrap()
    );
    assert_delivered(task, &fake).await;
}

/// Another run followed, or Conn says the run was stopped: a person decides, and nothing is sent.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_never_competes_with_a_later_run(_app: Application) {
    let (task, fake) = observed_failure(Some(ThreadActivity {
        latest_run_id: Some("run-9".into()),
        ..failed_run()
    }))
    .await;
    assert_eq!(streak(task).await, None);
    let flag = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(flag.reason, AttentionReason::TurnFailed);
    assert!(flag.message.unwrap().contains("Another run followed it"));
    crate::retries::tick_at(&fake.host(), Utc::now() + TimeDelta::hours(1))
        .await
        .unwrap();
    assert_eq!(prompts(&fake).len(), 1);
}

/// A prompt that never went out names its cause too: a review whose earlier findings are lost, and a follow-up edit whose
/// send a restart cut off.
#[laravel::test(app = app)]
async fn turn_failure_causes_name_a_prompt_that_never_went_out(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    let host = fake.host();
    let mut review = queue(&group, Role::Reviewer, Some(commit(HEAD)), "Review.")
        .await
        .unwrap();
    review.review.history.lose(1, None);
    store::save(group.id, &review).await.unwrap();
    let refused = dispatch_inner(&*host, Some(&host), group.id, None)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.code, "tasks.review_history_incomplete");
    turn_failures::assert_causes(
        group.id,
        &[("dispatch_failed", Some("review_history_incomplete"))],
    )
    .await;

    let mut workflow = first_turn(group.id).await.unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected the first turn")
    };
    let Turn::Pending { prompt, .. } = &mut active.turn else {
        panic!("expected a pending turn")
    };
    *prompt = None;
    store::save(group.id, &workflow).await.unwrap();
    tasks_store::clear(group.id, Utc::now()).await.unwrap();
    reconcile(&host).await.unwrap();
    turn_failures::assert_causes(
        group.id,
        &[
            ("dispatch_failed", Some("review_history_incomplete")),
            ("dispatch_failed", None),
        ],
    )
    .await;
    assert_eq!(prompts(&fake), Vec::<String>::new());
}

/// A run that ended in Conn without a failure, a thread that is gone and a missing Instance each name their own cause. None
/// of them is tried again.
#[laravel::test(app = app)]
async fn turn_failure_causes_name_a_run_orbit_gave_up(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let task = task_with_instance().await.id;
    start_claimed(&host, task).await.unwrap();
    let mut expected = Vec::new();
    for (case, reason) in [
        ("interrupted", "stopped"),
        ("cancelled", "stopped"),
        ("gone", "instance_unavailable"),
        ("unbound", "instance_unavailable"),
    ] {
        if !expected.is_empty() {
            start_claimed(&host, task).await.unwrap();
        }
        let (run, _) = active_run(task).await;
        match case {
            "gone" => {
                *fake.turn_status.lock().unwrap() = Some(TaskTurnStatus::Failed {
                    message: "The agent's Conn thread no longer exists.".into(),
                });
            }
            "unbound" => {
                tasks_store::sql("UPDATE task_instances SET instance_id = NULL WHERE task_id = ?1")
                    .unwrap()
                    .bind(task)
                    .statement()
                    .await
                    .unwrap();
            }
            status => conn_answers(&fake, Some(run_answer(&run, status, None))),
        }
        assert!(
            reconcile_active_turn(&host, task, Utc::now())
                .await
                .unwrap(),
            "{case}"
        );
        expected.push((reason, None));
        turn_failures::assert_causes(task, &expected).await;
        let shown = tasks::show(task).await.unwrap();
        assert_eq!(shown["attention"]["failure"]["run_id"], run, "{case}");
        assert_eq!(shown["attention"]["failure"]["reason"], reason, "{case}");
        assert_eq!(streak(task).await, None, "{case}");
        assert!(
            !crate::retries::pending_stalled_turn(task).await.unwrap(),
            "{case}"
        );
    }
}

/// A Conn Server or agent that cannot say what became of the run is asked again for a bounded time, then a person looks.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_stops_when_nothing_confirms_it(_app: Application) {
    let (task, fake) = observed_failure(Some(ThreadActivity {
        run: None,
        ..failed_run()
    }))
    .await;
    let host = fake.host();
    let start = Utc::now();
    for minutes in 1..15 {
        crate::retries::tick_at(&host, start + TimeDelta::minutes(minutes))
            .await
            .unwrap();
    }
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    assert_eq!(streak(task).await, None);
    crate::retries::tick_at(&host, start + TimeDelta::minutes(17))
        .await
        .unwrap();
    let flag = tasks::find(task).await.unwrap().attention.unwrap();
    assert!(flag.message.unwrap().contains("did not confirm"));
    assert_eq!(prompts(&fake).len(), 1);
    // The probe's tick stopped it, so the tick also frees its slot.
    park_tests::parked(&fake).await;
}

/// Before the prompt goes out Conn is asked again: an answer that does not come waits, and a thread that went on takes
/// the retry back, with nothing sent.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_again_before_dispatch(_app: Application) {
    let (task, fake) = observed_failure(Some(failed_run())).await;
    let host = fake.host();
    let (_, _, due) = streak(task).await.unwrap();
    conn_answers(&fake, None);
    crate::retries::tick_at(&host, due).await.unwrap();
    let (spent, run, next) = streak(task).await.unwrap();
    assert_eq!((spent, run.as_deref()), (0, Some("run-1")));
    assert_eq!(next, due + TimeDelta::minutes(1));

    conn_answers(
        &fake,
        Some(ThreadActivity {
            active_run_id: Some("run-9".into()),
            latest_run_id: Some("run-9".into()),
            ..failed_run()
        }),
    );
    crate::retries::tick_at(&host, next).await.unwrap();
    assert_eq!(active_run(task).await, ("run-1".to_owned(), false));
    let (spent, run, _) = streak(task).await.unwrap();
    assert_eq!((spent, run), (0, None));
    assert_eq!(prompts(&fake).len(), 1);
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
}

/// A task that ended, or whose turn moved on, while its retry waited starts nothing.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_drops_a_cancelled_tasks_retry(_app: Application) {
    let (task, fake) = observed_failure(Some(failed_run())).await;
    let host = fake.host();
    assert!(streak(task).await.unwrap().1.is_some());
    // A retry that names another run than the saved turn's is taken back.
    tasks_store::sql("UPDATE task_retries SET scheduled_run = 'run-0' WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    let later = Utc::now() + TimeDelta::hours(1);
    crate::retries::tick_at(&host, later).await.unwrap();
    assert_eq!(streak(task).await.unwrap().1, None);
    tasks_store::sql("UPDATE task_retries SET scheduled_run = 'run-1' WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    tasks_store::end(task, TaskStatus::Cancelled, Utc::now())
        .await
        .unwrap();
    crate::retries::tick_at(&host, later).await.unwrap();
    assert_eq!(prompts(&fake).len(), 1);
    assert_eq!(
        history(task, "run-1").await.unwrap().1,
        "waiting",
        "a retry that never ran is no retry"
    );
}

/// Conn's answer after its server restarted during run-1: that run is cancelled, and run-2 continued and ended the work.
fn restarted() -> ThreadActivity {
    ThreadActivity {
        latest_run_id: Some("run-2".into()),
        ..run_answer("run-1", "cancelled", None)
    }
}

/// A Conn restart cancels the accepted run and continues it in another one, with no failure event. The work is never sent
/// again: neither while the continuation runs, nor when it stalls past the watchdog's limit.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_never_resends_a_run_a_restart_cut_off(
    _app: Application,
) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    conn_answers(
        &fake,
        Some(ThreadActivity {
            active_run_id: Some("run-2".into()),
            work_settled: Some(false),
            ..restarted()
        }),
    );
    let start = Utc::now();
    for minutes in [0, 5, 24] {
        assert!(
            !reconcile_active_turn(&host, task, start + TimeDelta::minutes(minutes))
                .await
                .unwrap()
        );
    }
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    let stalled = start + TimeDelta::minutes(40);
    assert!(reconcile_active_turn(&host, task, stalled).await.unwrap());
    assert_eq!(
        attention(&tasks::find(task).await.unwrap()),
        Some(AttentionReason::TurnFailed)
    );
    assert!(!crate::retries::pending_stalled_turn(task).await.unwrap());
    crate::retries::tick_at(&host, stalled + TimeDelta::hours(1))
        .await
        .unwrap();
    assert_eq!(prompts(&fake).len(), 1);
}

/// The continuation hands in its result under the original handoff ID: the task advances. Without one a person looks, at
/// once and with nothing sent.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_settles_a_run_a_restart_continued(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let handoff = handoff_in(&prompts(&fake)[0]);
    fake.receipts
        .lock()
        .unwrap()
        .insert(handoff, valid_delivery());
    conn_answers(&fake, Some(restarted()));
    assert!(
        reconcile_active_turn(&host, task, Utc::now())
            .await
            .unwrap()
    );
    assert_delivered(task, &fake).await;
    assert_only_reviewed(&fake).await;
}

#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_stops_a_cut_off_run_without_a_receipt(
    _app: Application,
) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    conn_answers(&fake, Some(restarted()));
    let now = Utc::now();
    assert!(reconcile_active_turn(&host, task, now).await.unwrap());
    let flag = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(flag.reason, AttentionReason::TurnFailed);
    assert!(flag.message.unwrap().contains("stopped in Conn"));
    crate::retries::tick_at(&host, now + TimeDelta::hours(1))
        .await
        .unwrap();
    assert_eq!(prompts(&fake).len(), 1);
    let (reason, outcome, retries, _, recovered) = history(task, "run-1").await.unwrap();
    assert_eq!((reason.as_str(), outcome.as_str()), ("stopped", "stopped"));
    assert_eq!((retries, recovered), (0, false));
}

/// The agent handed in its result and then its next call hit a cause that does not pass: the result counts, whether the
/// event arrives or not, and nothing is sent again.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_takes_a_receipt_before_a_hard_stop(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let quota = Some(TurnFailureReason::QuotaExhausted);
    // The work goes on at first, so the settle after the event decides.
    conn_answers(
        &fake,
        Some(ThreadActivity {
            work_settled: Some(false),
            ..run_answer("run-1", "failed", quota)
        }),
    );
    let event = failed_event(task, "run-1", quota).await;
    observe(Arc::clone(&host), &event).await.unwrap();
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    receipt_reads(&fake, valid_delivery());
    conn_answers(&fake, Some(run_answer("run-1", "failed", quota)));
    let mut settled = tests::observation(
        &thread_of(task).await,
        "settled-1",
        tests::settled("run-1", &[]).0,
    );
    settled.instance_id = u64::try_from(INSTANCE).unwrap();
    observe(Arc::clone(&host), &settled).await.unwrap();
    assert_delivered(task, &fake).await;
    assert_only_reviewed(&fake).await;
    let (reason, outcome, retries, at, recovered) = history(task, "run-1").await.unwrap();
    assert_eq!(
        (reason.as_str(), outcome.as_str()),
        ("quota_exhausted", "settled")
    );
    assert_eq!((retries, at, recovered), (0, event.occurred_at, true));
}

/// Sets what the node answers for the first prompt's receipt.
fn receipt_reads(fake: &Fake, file: ReceiptFile) {
    let handoff = handoff_in(&prompts(fake)[0]);
    fake.receipts.lock().unwrap().insert(handoff, file);
}

/// A receipt the node cannot read proves nothing: no retry is scheduled, and the valid one read later advances the task.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_waits_for_an_unreadable_receipt(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    receipt_reads(&fake, ReceiptFile::Unreadable);
    let now = Utc::now();
    assert!(!run_fails(&fake, task, TurnFailureReason::ServerError, now).await);
    assert_eq!(streak(task).await, None);
    assert_eq!(active_run(task).await, ("run-1".to_owned(), false));
    receipt_reads(&fake, valid_delivery());
    crate::retries::tick_at(&host, now + TimeDelta::minutes(2))
        .await
        .unwrap();
    assert_delivered(task, &fake).await;
    assert_only_reviewed(&fake).await;
}

/// The task checkout at [`HEAD`] with `pending` not committed.
fn leaves(fake: &Fake, pending: &[&str]) {
    let row = checkout_row(orbit_proto::INSTANCE_WORKSPACE, pending, 1, 0);
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work("dirty", &[row])));
}

/// A receipt beside uncommitted work hands nothing in: the failed run is continued, and its settle then gets the one
/// correction. A complete handoff read before the retry goes out advances the task instead.
#[laravel::test(app = app)]
async fn turn_failure_with_an_incomplete_handoff_is_retried_and_then_corrected(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let thread = thread_of(task).await;
    receipt_reads(&fake, valid_delivery());
    leaves(&fake, &["wip.rs"]);
    let now = Utc::now();
    assert!(!run_fails(&fake, task, TurnFailureReason::ServerError, now).await);
    assert_eq!(streak(task).await.unwrap().1.as_deref(), Some("run-1"));
    assert!(fake.check_calls.lock().unwrap().is_empty());
    crate::retries::tick_at(&host, now + TimeDelta::seconds(15))
        .await
        .unwrap();
    let sent = prompts(&fake);
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("Continue the same work"));

    Box::pin(end_turn(&fake, &thread, "run-2", &[])).await;
    let sent = prompts(&fake);
    assert_eq!(sent.len(), 3);
    assert!(sent[2].contains("\n- \"wip.rs\"\n"), "{}", sent[2]);

    // The correction's own run fails too. By the time its retry is due the handoff is complete.
    let now = Utc::now();
    let event = failed_event(task, "run-3", Some(TurnFailureReason::ServerError)).await;
    conn_answers(
        &fake,
        Some(run_answer(
            "run-3",
            "failed",
            Some(TurnFailureReason::ServerError),
        )),
    );
    observe(Arc::clone(&host), &event).await.unwrap();
    assert_eq!(streak(task).await.unwrap().1.as_deref(), Some("run-3"));
    leaves(&fake, &[]);
    crate::retries::tick_at(&host, now + TimeDelta::minutes(5))
        .await
        .unwrap();
    assert_eq!(prompts(&fake).len(), 3, "nothing more is sent");
    assert_eq!(fake.check_operations().len(), 1);
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
}

/// A checkout the node cannot read proves the receipt neither complete nor missing: nothing is retried or flagged yet.
#[laravel::test(app = app)]
async fn turn_failure_beside_an_unreadable_checkout_waits_for_its_handoff(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    receipt_reads(&fake, valid_delivery());
    *fake.work_reply.lock().unwrap() =
        Some(Err(Refusal::new(502, "conn.work_failed", "no answer")));
    let now = Utc::now();
    assert!(!run_fails(&fake, task, TurnFailureReason::Fatal, now).await);
    assert_eq!(streak(task).await, None);
    assert_eq!(active_run(task).await, ("run-1".to_owned(), false));
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    leaves(&fake, &[]);
    crate::retries::tick_at(&host, now + TimeDelta::minutes(2))
        .await
        .unwrap();
    assert_delivered(task, &fake).await;
    assert_only_reviewed(&fake).await;
}

/// Orbit learns of a failure an hour late: the wait for its receipt still starts at the first look, both before the retry
/// is scheduled and before it goes out.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_bounds_the_wait_from_its_first_look(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let now = Utc::now();
    let mut answer = failed_run();
    answer.run.as_mut().unwrap().completed_at = Some(now - TimeDelta::hours(1));
    conn_answers(&fake, Some(answer));
    receipt_reads(&fake, ReceiptFile::Unreadable);
    assert!(!reconcile_active_turn(&host, task, now).await.unwrap());
    assert_eq!(streak(task).await, None);
    fake.receipts.lock().unwrap().clear();
    let later = now + TimeDelta::minutes(2);
    assert!(!reconcile_active_turn(&host, task, later).await.unwrap());
    let (_, run, due) = streak(task).await.unwrap();
    assert_eq!(run.as_deref(), Some("run-1"));
    receipt_reads(&fake, ReceiptFile::Unreadable);
    crate::retries::tick_at(&host, due).await.unwrap();
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    assert_eq!(streak(task).await.unwrap().1.as_deref(), Some("run-1"));
}

/// A leftover background wait keeps the thread of a cut-off run unsettled: its valid receipt still advances the task.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_takes_a_cut_off_runs_receipt_past_a_leftover_wait(
    _app: Application,
) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    receipt_reads(&fake, valid_delivery());
    conn_answers(
        &fake,
        Some(ThreadActivity {
            work_settled: Some(false),
            ..restarted()
        }),
    );
    assert!(
        reconcile_active_turn(&fake.host(), task, Utc::now())
            .await
            .unwrap()
    );
    assert_delivered(task, &fake).await;
    assert_only_reviewed(&fake).await;
}

/// The receipts are read again before a due retry goes out. One that cannot be read spends nothing, and a valid one
/// advances the task instead.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_reads_the_receipt_again_before_dispatch(
    _app: Application,
) {
    let (task, fake) = observed_failure(Some(failed_run())).await;
    let host = fake.host();
    let (_, _, due) = streak(task).await.unwrap();
    receipt_reads(&fake, ReceiptFile::Unreadable);
    crate::retries::tick_at(&host, due).await.unwrap();
    let (spent, run, next) = streak(task).await.unwrap();
    assert_eq!((spent, run.as_deref()), (0, Some("run-1")));
    assert_eq!(prompts(&fake).len(), 1);
    receipt_reads(&fake, valid_delivery());
    crate::retries::tick_at(&host, next).await.unwrap();
    assert_delivered(task, &fake).await;
    assert_only_reviewed(&fake).await;
    assert_eq!(streak(task).await, None);
}

/// A receipt that stays unreadable stops the task in the end, and is never taken as none.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_stops_when_a_receipt_stays_unreadable(
    _app: Application,
) {
    let (task, fake) = observed_failure(Some(failed_run())).await;
    let host = fake.host();
    receipt_reads(&fake, ReceiptFile::Unreadable);
    let start = Utc::now();
    for minutes in 1..18 {
        crate::retries::tick_at(&host, start + TimeDelta::minutes(minutes))
            .await
            .unwrap();
    }
    let flag = tasks::find(task).await.unwrap().attention.unwrap();
    assert!(flag.message.unwrap().contains("could not read"));
    assert_eq!(prompts(&fake).len(), 1);
    assert_eq!(streak(task).await.unwrap().0, 0);
}

/// A failure whose event was lost is dated by Conn, keeps the retries its streak had spent, and stays in the history when
/// a receipt advances the task.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_keeps_a_lost_failures_own_time(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let now = Utc::now();
    assert!(!run_fails(&fake, task, TurnFailureReason::ServerError, now).await);
    assert_eq!(history(task, "run-1").await.unwrap().1, "waiting");
    let later = now + TimeDelta::seconds(15);
    crate::retries::tick_at(&host, later).await.unwrap();
    let (_, outcome, retries, _, _) = history(task, "run-1").await.unwrap();
    assert_eq!((outcome.as_str(), retries), ("retried", 1));

    let failed_at = "2026-12-27T08:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let mut answer = run_answer("run-2", "failed", Some(TurnFailureReason::TransportLost));
    answer.run.as_mut().unwrap().completed_at = Some(failed_at);
    conn_answers(&fake, Some(answer));
    receipt_reads(&fake, valid_delivery());
    assert!(reconcile_active_turn(&host, task, later).await.unwrap());
    assert_delivered(task, &fake).await;
    assert_eq!(
        history(task, "run-2").await.unwrap(),
        (
            "transport_lost".into(),
            "settled".into(),
            1,
            failed_at,
            true
        )
    );
    assert!(history(task, "run-1").await.unwrap().4, "it recovered too");
}

/// The failure event is lost, the receipt is valid, and an awaited command still holds the settle: the task advances, and
/// the history keeps the failed run once, as recovered.
#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_records_a_lost_failure_behind_background_work(
    _app: Application,
) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let failed_at = "2026-12-27T08:00:00Z".parse::<DateTime<Utc>>().unwrap();
    let mut answer = ThreadActivity {
        work_settled: Some(false),
        ..run_answer("run-1", "failed", Some(TurnFailureReason::ServerError))
    };
    answer.run.as_mut().unwrap().completed_at = Some(failed_at);
    conn_answers(&fake, Some(answer));
    // The first look finds no receipt yet: the work goes on, and the failure is already kept.
    let now = Utc::now();
    assert!(!reconcile_active_turn(&host, task, now).await.unwrap());
    assert_eq!(history(task, "run-1").await.unwrap().1, "observed");
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);

    receipt_reads(&fake, valid_delivery());
    assert!(
        reconcile_active_turn(&host, task, now + TimeDelta::minutes(5))
            .await
            .unwrap()
    );
    assert_delivered(task, &fake).await;
    assert_eq!(
        history(task, "run-1").await.unwrap(),
        ("server_error".into(), "settled".into(), 0, failed_at, true)
    );
    let kept = tasks_store::sql("SELECT count(*) FROM task_turn_failures WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(kept, Some(1));
    assert_eq!(streak(task).await, None);
    assert_eq!(prompts(&fake).len(), 1);
}

/// How Orbit learns that a run failed.
#[derive(PartialEq, Eq)]
enum Learned {
    ByEvent,
    ByState,
}

/// An interactive edit whose run failed after it handed in a receipt stays failed, also when only Conn's state of the run
/// tells of it: `task:finish` refuses it either way, and the streak of failed turns stays.
async fn interactive_edit_fails(learned: Learned, activity: ThreadActivity) {
    let task = interactive_started().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    dispatch_with_host(&host, task).await.unwrap();
    receipt_reads(&fake, valid_delivery());
    conn_answers(&fake, Some(activity));
    if learned == Learned::ByEvent {
        let failed = failed_event(task, "run-1", Some(TurnFailureReason::ServerError)).await;
        observe(Arc::clone(&host), &failed).await.unwrap();
    } else {
        assert!(
            reconcile_active_turn(&host, task, Utc::now())
                .await
                .unwrap()
        );
    }
    let row = tasks::find(task).await.unwrap();
    assert_eq!(attention(&row), Some(AttentionReason::TurnFailed));
    let refused = check_interactive_finish(&*host, &row, &InteractiveFinishInput::Normal)
        .await
        .unwrap_err();
    assert_eq!((refused.status, refused.code), (409, "tasks.turn_failed"));
    assert_eq!(active_run(task).await, ("run-1".to_owned(), true));
    let (reason, outcome, ..) = history(task, "run-1").await.unwrap();
    assert_eq!(
        (reason.as_str(), outcome.as_str()),
        ("server_error", "stopped")
    );
    assert_eq!(prompts(&fake).len(), 1);
}

#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_keeps_an_interactive_failure_from_its_event(
    _app: Application,
) {
    Box::pin(interactive_edit_fails(Learned::ByEvent, failed_run())).await;
}

#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_keeps_an_interactive_failure_whose_event_was_lost(
    _app: Application,
) {
    Box::pin(interactive_edit_fails(Learned::ByState, failed_run())).await;
}

#[laravel::test(app = app)]
async fn turn_failure_reconciles_real_state_keeps_an_interactive_failure_behind_background_work(
    _app: Application,
) {
    let busy = ThreadActivity {
        work_settled: Some(false),
        ..failed_run()
    };
    Box::pin(interactive_edit_fails(Learned::ByState, busy)).await;
}

async fn delivery_task(base: Option<&str>) -> i64 {
    let group = task_with_instance().await;
    tasks_store::sql(
        "INSERT INTO instances (id, project_id, node, branch, starting_commit)
         VALUES (?1, 1, (SELECT id FROM nodes WHERE name = 'dev'), ?2, ?3)",
    )
    .unwrap()
    .bind(INSTANCE)
    .bind(NAME)
    .bind(base)
    .statement()
    .await
    .unwrap();
    group.id
}

async fn start_delivery(base: Option<&str>) -> (i64, Arc<Fake>) {
    let task = delivery_task(base).await;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    (task, fake)
}

async fn deliver(task: i64, fake: &Arc<Fake>, summary: &str) {
    let (run, handoff) = {
        let prompts = fake.prompts.lock().unwrap();
        (
            format!("run-{}", prompts.len()),
            handoff_in(prompts.last().unwrap()),
        )
    };
    let file = ReceiptFile::Present(
        json!({
            "candidate_commit": HEAD, "check_results": [], "objective_evidence":[{"id":"test","evidence":"Checked checkout."}], "verification_summary": summary
        })
        .to_string(),
    );
    Box::pin(end_turn(
        fake,
        &thread_of(task).await,
        &run,
        &[(&handoff, file)],
    ))
    .await;
}

/// An agent may store one observation twice. The repeat of a run's end and of a settle changes nothing: the first settle
/// sends one nudge, and the nudge's settle makes one handoff and starts one check.
#[laravel::test(app = app)]
async fn hub_turn_observation_delivered_twice_advances_the_task_once(_app: Application) {
    let (task, fake) = start_delivery(None).await;
    let host = fake.host();
    let twice = async |id: &str, event: Event| {
        let mut observation = tests::observation(&thread_of(task).await, id, event);
        observation.instance_id = u64::try_from(INSTANCE).unwrap();
        for _ in 0..2 {
            Box::pin(observe(Arc::clone(&host), &observation))
                .await
                .unwrap();
        }
    };
    twice("finished-1", tests::finished("run-1")).await;
    twice("settled-1", tests::settled("run-1", &[]).0).await;
    let prompts = fake.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2, "one nudge");

    fake.receipts.lock().unwrap().insert(
        handoff_in(&prompts[1]),
        ReceiptFile::Present(
            json!({
                "candidate_commit": HEAD, "check_results": [], "objective_evidence":[{"id":"test","evidence":"Checked checkout."}], "verification_summary": "Done."
            })
            .to_string(),
        ),
    );
    twice("finished-2", tests::finished("run-2")).await;
    twice("settled-2", tests::settled("run-2", &[]).0).await;
    assert_eq!(fake.prompts.lock().unwrap().len(), 2);
    assert_eq!(fake.check_operations().len(), 1, "one check");
    assert!(tasks::find(task).await.unwrap().attention.is_none());
}

#[laravel::test(app = app)]
async fn hub_turn_starting_commit_delivery_starts_no_check(_app: Application) {
    let (task, fake) = start_delivery(Some(HEAD)).await;
    // A receipt written after a nudge still has to advance the starting commit.
    Box::pin(end_turn(&fake, &thread_of(task).await, "run-1", &[])).await;
    assert_eq!(fake.prompts.lock().unwrap().len(), 2);
    let summary = format!(
        "No changes\nor commits made.\u{2028}{}",
        "x".repeat(100_000)
    );
    deliver(task, &fake, &summary).await;
    park::settled().await;
    assert_eq!(fake.check_operations(), Vec::<Uuid>::new());
    assert!(!store::has_handoffs(task).await.unwrap());
    assert!(!crate::retries::pending_stalled_turn(task).await.unwrap());
    let flag = tasks::find(task).await.unwrap().attention.unwrap();
    assert_eq!(flag.reason, AttentionReason::TurnFailed);
    turn_failures::assert_causes(task, &[("no_changes", None)]).await;
    let message = flag.message.unwrap();
    let summary = message
        .strip_prefix("The delivery names the task's starting commit, so nothing changed. ")
        .unwrap();
    assert!(summary.starts_with("No changes or commits made. "));
    assert!(summary.ends_with('…'));
    assert!(summary.len() <= receipt::MAX_DIAGNOSIS);
    let Step::Agent(active) = store::workflow(task).await.unwrap().unwrap().step else {
        panic!("expected failed agent");
    };
    assert!(matches!(active.turn, Turn::Accepted { terminal: true, .. }));
    assert_eq!(store::agent(active.id).await.unwrap().state, "failed");
}

#[laravel::test(app = app)]
async fn hub_turn_starting_commit_delivery_parks_and_resends_on_task_start(_app: Application) {
    let (task, fake) = start_delivery(Some(HEAD)).await;
    crate::retries::record(
        task,
        crate::retries::RetryKind::StalledTurn,
        "stalled",
        None,
    )
    .await
    .unwrap();
    deliver(task, &fake, "No changes or commits made.").await;
    assert!(!crate::retries::pending_stalled_turn(task).await.unwrap());
    park_tests::parked(&fake).await;
    assert_eq!(fake.prompts.lock().unwrap().len(), 1);
    start_claimed(&fake.host(), task).await.unwrap();
    woken(&fake).await;
    assert!(tasks::find(task).await.unwrap().attention.is_none());
    assert_eq!(fake.check_operations(), Vec::<Uuid>::new());
    let prompts = fake.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("Retry the previous failed turn."));
    assert!(!prompts[1].contains("No changes or commits made."));
}

#[laravel::test(app = app)]
async fn hub_turn_new_commit_delivery_still_runs_check(_app: Application) {
    let (task, fake) = start_delivery(Some(BASE)).await;
    deliver(task, &fake, "Checked.").await;
    assert_delivered(task, &fake).await;
}

#[laravel::test(app = app)]
async fn hub_turn_without_recorded_starting_commit_runs_check(_app: Application) {
    let (task, fake) = start_delivery(None).await;
    deliver(task, &fake, "Checked.").await;
    assert_delivered(task, &fake).await;
}

#[laravel::test(app = app)]
async fn hub_turn_round_delivery_of_starting_commit_keeps_round_behaviour(_app: Application) {
    let task = delivery_task(Some(HEAD)).await;
    let mut fixup = first_turn(task).await.unwrap();
    fixup.feedback_base = Some(commit(HEAD));
    let mut merge = first_turn(task).await.unwrap();
    merge.merge_round = Some(MergeRound {
        head: commit(HEAD),
        base: commit(BASE),
        base_branch: "main".into(),
    });
    for (workflow, run, reason) in [
        (fixup, "fixup", "The fix-up must deliver"),
        (merge, "merge", "The conflict round must deliver"),
    ] {
        store::save(task, &workflow).await.unwrap();
        review_guard_tests::deliver(task, run, &commit(HEAD)).await;
        let pending = pending_check(task).await.unwrap().expect("round check");
        assert!(
            check::refusal(task, &pending)
                .await
                .unwrap()
                .unwrap()
                .starts_with(reason)
        );
        assert!(review_guard_tests::run_check(task).await.is_some());
        assert!(turn_pending(&store::workflow(task).await.unwrap().unwrap()));
        assert!(tasks::find(task).await.unwrap().attention.is_none());
    }
}

/// An observation of the task's active thread.
async fn told(task: i64, id: &str, event: Event) -> Observation {
    let mut observation = tests::observation(&thread_of(task).await, id, event);
    observation.instance_id = u64::try_from(INSTANCE).unwrap();
    observation
}

/// The node's statement of the chat, with its open questions.
fn current(run: &str, standing: Standing, questions: &[&str]) -> Event {
    let request = |id: &&str| OpenRequest {
        request_id: (*id).into(),
        kind: RequestKind::Input,
        run_id: Some(run.into()),
    };
    Event::Current {
        run_id: run.into(),
        standing,
        requests: questions.iter().map(request).collect(),
    }
}

/// Has the Hub observe `event` of the task's active thread.
async fn hears(fake: &Arc<Fake>, task: i64, event: Event) {
    let id = Uuid::now_v7().to_string();
    observe(fake.host(), &told(task, &id, event).await)
        .await
        .unwrap();
}

/// What the task's readers see of its agent: the phase, the agent's state and the attention reason.
async fn seen(task: i64) -> (String, String, Option<AttentionReason>) {
    let row = tasks::find(task).await.unwrap();
    let view = interactive_view(&row).await.unwrap();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    (
        text(&view["phase"]),
        text(&view["agent"]["state"]),
        attention(&row),
    )
}

fn view(
    phase: &str,
    agent: &str,
    reason: Option<AttentionReason>,
) -> (String, String, Option<AttentionReason>) {
    (phase.to_owned(), agent.to_owned(), reason)
}

/// Has the active turn run in `run`.
async fn runs_in(task: i64, run: &str) {
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Accepted { run_id, .. },
        ..
    }) = &mut workflow.step
    else {
        panic!("expected an accepted turn")
    };
    run.clone_into(run_id);
    store::save(task, &workflow).await.unwrap();
}

/// A run that was stopped is no result: Conn is asked at once what became of it, and again once the work after it settled.
#[laravel::test(app = app)]
async fn a_stopped_run_is_decided_at_once_by_what_conn_says(_app: Application) {
    let stopped = |run: &str| current(run, Standing::Stopped, &[]);
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    let asked = || fake.turn_status_reads.load(Ordering::SeqCst);

    // Its delegated work goes on: nothing is decided yet.
    let cancelled = run_answer("run-1", "cancelled", None);
    conn_answers(
        &fake,
        Some(ThreadActivity {
            work_settled: Some(false),
            ..cancelled.clone()
        }),
    );
    hears(&fake, task, stopped("run-1")).await;
    assert_eq!(asked(), 1);
    assert_eq!(active_run(task).await, ("run-1".to_owned(), false));
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);

    conn_answers(&fake, Some(cancelled));
    let mut other = told(task, "other", stopped("run-1")).await;
    other.thread_id = "another-thread".into();
    let unrelated = told(task, "unrelated", stopped("run-9")).await;
    let running = told(task, "running", current("run-1", Standing::Running, &[])).await;
    for observation in [other, unrelated, running] {
        observe(fake.host(), &observation).await.unwrap();
    }
    assert_eq!(asked(), 1, "none says that the turn's run was stopped");

    hears(&fake, task, tests::settled("run-1", &[]).0).await;
    assert_eq!(active_run(task).await, ("run-1".to_owned(), true));
    turn_failures::assert_causes(task, &[("stopped", None)]).await;
    assert_eq!(prompts(&fake).len(), 1, "it is never sent again");
}

/// The Conn Server is gone and stays away: nobody reads the agent as at work, nor its turn as over. Once the node or the
/// watchdog finds the same run at work, it is shown so again.
#[laravel::test(app = app)]
async fn an_agent_is_not_shown_at_work_while_its_conn_server_is_gone(_app: Application) {
    let task = interactive_started().await.id;
    let fake = fake("awake").await;
    let host = fake.host();
    start_claimed(&host, task).await.unwrap();
    let working = view("working", "working", None);
    let unreachable = view("unreachable", "stopped", Some(AttentionReason::NodeOffline));
    let gone = || current("run-1", Standing::Unreachable, &[]);
    assert_eq!(seen(task).await, working);

    conn_answers(&fake, None);
    for _ in 0..2 {
        hears(&fake, task, gone()).await;
        reconcile_active_turn(&host, task, Utc::now())
            .await
            .unwrap();
        assert_eq!(seen(task).await, unreachable);
    }
    // The turn is as it was: neither settled nor failed, and it can not be finished.
    assert_eq!(active_run(task).await, ("run-1".to_owned(), false));
    turn_failures::assert_causes(task, &[]).await;
    let row = tasks::find(task).await.unwrap();
    let refused = check_interactive_finish(&*host, &row, &InteractiveFinishInput::Normal).await;
    assert_eq!(refused.unwrap_err().code, "tasks.turn_in_progress");

    hears(&fake, task, current("run-1", Standing::Running, &[])).await;
    assert_eq!(seen(task).await, working);

    hears(&fake, task, gone()).await;
    assert_eq!(seen(task).await, unreachable);
    let running = ThreadActivity {
        active_run_id: Some("run-1".into()),
        ..run_answer("run-1", "running", None)
    };
    conn_answers(&fake, Some(running));
    reconcile_active_turn(&host, task, Utc::now())
        .await
        .unwrap();
    assert_eq!(seen(task).await, working);

    // It comes back with the question that it went away with.
    hears(&fake, task, gone()).await;
    hears(&fake, task, current("run-1", Standing::Running, &["q1"])).await;
    let question = Some(AttentionReason::AgentQuestion);
    let asking = view("waiting_for_input", "asking_for_input", question);
    assert_eq!(seen(task).await, asking);
    // Or it is gone while the question is open: the agent waits, whoever is there.
    hears(
        &fake,
        task,
        current("run-1", Standing::Unreachable, &["q1"]),
    )
    .await;
    assert_eq!(seen(task).await, asking);
}

/// The run ended and settled without a receipt while nobody could tell of it. Whatever the node tells first, the agent that
/// gets the reminder is at work again, and nothing says that its machine is away.
#[laravel::test(app = app)]
async fn an_agent_reminded_after_an_outage_is_shown_at_work(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    hears(&fake, task, current("run-1", Standing::Unreachable, &[])).await;
    let offline = Some(AttentionReason::NodeOffline);
    assert_eq!(attention(&tasks::find(task).await.unwrap()), offline);
    hears(&fake, task, tests::finished("run-1")).await;
    hears(&fake, task, tests::settled("run-1", &[]).0).await;
    hears(&fake, task, current("run-1", Standing::Settled, &[])).await;
    assert_eq!(prompts(&fake).len(), 2, "the reminder went out");
    assert_eq!(attention(&tasks::find(task).await.unwrap()), None);
    let agents = store::agents(task, None).await.unwrap();
    assert_eq!(agents[0].state, "working");
}

/// The agent of the node started anew, and what it says is open is all that is: an answered question goes, one that is open
/// stays, and one the Hub never heard of shows.
#[laravel::test(app = app)]
async fn the_open_requests_are_those_the_node_states(_app: Application) {
    let task = interactive_started().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    let asks = |id: &str| Event::Input {
        request_id: id.into(),
        run_id: Some("run-1".into()),
    };
    let question = Some(AttentionReason::AgentQuestion);
    let asking = view("waiting_for_input", "asking_for_input", question);
    let working = view("working", "working", None);
    let open = async || {
        let workflow = store::workflow(task).await.unwrap().unwrap();
        let Step::Agent(ActiveAgent {
            turn: Turn::Accepted { requests, .. },
            ..
        }) = workflow.step
        else {
            panic!("expected an accepted turn")
        };
        requests.into_iter().map(|it| it.id).collect::<Vec<_>>()
    };
    hears(&fake, task, asks("answered")).await;
    hears(&fake, task, asks("open")).await;
    for (stated, shown) in [
        (&["open"][..], &asking),
        (&["open", "new"], &asking),
        (&[], &working),
    ] {
        hears(&fake, task, current("run-1", Standing::Running, stated)).await;
        assert_eq!(open().await, stated);
        assert_eq!(seen(task).await, *shown, "{stated:?}");
    }
}

/// A run that began after the turn's own is no settle and no end of the turn, and one from before it says nothing of it.
#[laravel::test(app = app)]
async fn a_newer_run_at_work_neither_ends_nor_settles_the_turn(_app: Application) {
    let task = interactive_started().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    let thread = thread_of(task).await;
    let run = |n: u32| format!("run:{thread}:{n}");
    runs_in(task, &run(2)).await;
    let ask = Event::Input {
        request_id: "q".into(),
        run_id: Some(run(2)),
    };
    hears(&fake, task, ask).await;
    let asking = seen(task).await;
    for standing in [Standing::Settled, Standing::Unreachable] {
        hears(&fake, task, current(&run(1), standing, &[])).await;
        assert_eq!(seen(task).await, asking, "{standing:?} before the turn");
    }
    hears(&fake, task, current(&run(3), Standing::Running, &[])).await;
    assert_eq!(seen(task).await, view("working", "working", None));
    assert_eq!(active_run(task).await, (run(2), false));
    hears(&fake, task, current(&run(3), Standing::Unreachable, &[])).await;
    assert_eq!(seen(task).await.0, "unreachable");
}

/// The message bus was away while the turn's run ended and a later one followed: only that one's end is told. The turn is
/// decided all the same, and an end from before the turn decides nothing.
#[laravel::test(app = app)]
async fn the_end_of_a_later_run_decides_the_turn_it_followed(_app: Application) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    let thread = thread_of(task).await;
    let run = |n: u32| format!("run:{thread}:{n}");
    runs_in(task, &run(2)).await;
    let handoff = handoff_in(&prompts(&fake)[0]);
    fake.receipts
        .lock()
        .unwrap()
        .insert(handoff, valid_delivery());
    conn_answers(
        &fake,
        Some(ThreadActivity {
            latest_run_id: Some(run(3)),
            ..run_answer(&run(2), "completed", None)
        }),
    );

    let earlier = told(task, "earlier", tests::finished(&run(1))).await;
    observe(fake.host(), &earlier).await.unwrap();
    assert_eq!(fake.turn_status_reads.load(Ordering::SeqCst), 0);
    assert_eq!(active_run(task).await, (run(2), false));

    let later = told(task, "later", tests::finished(&run(3))).await;
    observe(fake.host(), &later).await.unwrap();
    assert_delivered(task, &fake).await;
    assert_only_reviewed(&fake).await;
}

/// The bus was away while the question of the turn's run was answered, that run ended and a later one ended and settled. The
/// node tells the last end, its settle and the statement, as `a_chat_that_ended_while_the_bus_was_away_ends_up_finished` in the
/// agent has them. They decide the turn, also while the Hub still holds the question: no tick and no repeat is needed.
#[laravel::test(app = app)]
async fn what_a_reconnect_tells_decides_a_turn_that_still_held_a_question(_app: Application) {
    let task = interactive_started().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    let thread = thread_of(task).await;
    let run = |n: u32| format!("run:{thread}:{n}");
    let asks = |n: u32| Event::Input {
        request_id: "q1".into(),
        run_id: Some(run(n)),
    };
    runs_in(task, &run(1)).await;
    hears(&fake, task, asks(1)).await;
    assert_eq!(seen(task).await.0, "waiting_for_input");
    let handoff = handoff_in(&prompts(&fake)[0]);
    fake.receipts
        .lock()
        .unwrap()
        .insert(handoff, valid_delivery());

    // Run 2 is at work: the turn goes on, whatever ended before.
    let completed = ThreadActivity {
        latest_run_id: Some(run(2)),
        ..run_answer(&run(1), "completed", None)
    };
    conn_answers(
        &fake,
        Some(ThreadActivity {
            active_run_id: Some(run(2)),
            work_settled: Some(false),
            ..completed.clone()
        }),
    );
    hears(&fake, task, current(&run(2), Standing::Running, &[])).await;
    assert_eq!(seen(task).await, view("working", "working", None));
    assert_eq!(active_run(task).await, (run(1), false));

    hears(&fake, task, asks(1)).await;
    conn_answers(&fake, Some(completed));
    hears(&fake, task, tests::finished(&run(2))).await;
    hears(&fake, task, tests::settled(&run(2), &[]).0).await;
    hears(&fake, task, current(&run(2), Standing::Settled, &[])).await;
    assert_eq!(seen(task).await, view("idle", "idle", None));
    let row = tasks::find(task).await.unwrap();
    assert_eq!(
        interactive_view(&row).await.unwrap()["ready_to_finish"],
        true
    );
    check_interactive_finish(&*fake.host(), &row, &InteractiveFinishInput::Normal)
        .await
        .unwrap();
}

/// The same with one run that ended as `status` while its question was still held: the last thing the node tells, that the chat
/// stands as `standing`, decides it for `cause`.
async fn decided_with_a_held_question(status: &str, standing: Standing, cause: &str) {
    let task = task_with_instance().await.id;
    let fake = fake("awake").await;
    start_claimed(&fake.host(), task).await.unwrap();
    let asks = Event::Input {
        request_id: "q1".into(),
        run_id: Some("run-1".into()),
    };
    hears(&fake, task, asks).await;
    let reason = (status == "failed").then_some(TurnFailureReason::AuthFailed);
    conn_answers(&fake, Some(run_answer("run-1", status, reason)));
    if reason.is_some() {
        let failed = failed_event(task, "run-1", reason).await;
        observe(fake.host(), &failed).await.unwrap();
    }
    if standing == Standing::Settled {
        hears(&fake, task, tests::settled("run-1", &[]).0).await;
    }
    assert_eq!(active_run(task).await, ("run-1".to_owned(), false));
    hears(&fake, task, current("run-1", standing, &[])).await;
    assert_eq!(active_run(task).await, ("run-1".to_owned(), true));
    let failed = Some(AttentionReason::TurnFailed);
    assert_eq!(attention(&tasks::find(task).await.unwrap()), failed);
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["attention"]["failure"]["reason"], cause);
}

#[laravel::test(app = app)]
async fn a_failed_and_settled_run_is_decided_past_a_held_question(_app: Application) {
    decided_with_a_held_question("failed", Standing::Settled, "auth_failed").await;
}

#[laravel::test(app = app)]
async fn a_failed_run_is_decided_past_a_held_question(_app: Application) {
    decided_with_a_held_question("failed", Standing::Ended, "auth_failed").await;
}

#[laravel::test(app = app)]
async fn a_stopped_and_settled_run_is_decided_past_a_held_question(_app: Application) {
    decided_with_a_held_question("cancelled", Standing::Settled, "stopped").await;
}

#[laravel::test(app = app)]
async fn a_stopped_run_is_decided_past_a_held_question(_app: Application) {
    decided_with_a_held_question("cancelled", Standing::Stopped, "stopped").await;
}

/// The watchdog finds the work settled before the node is back. What that decides stays, though nobody could tell of the turn
/// until then: only a run that is found at work is shown so. The agent then has `state`, and it and the task `reason`.
async fn decided_after_an_outage(
    (task, fake): (i64, Arc<Fake>),
    receipt: Option<ReceiptFile>,
    state: &str,
    reason: Option<AttentionReason>,
) {
    let (run, _) = active_run(task).await;
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent { id: agent, .. }) = workflow.step else {
        panic!("expected an agent")
    };
    let settled = told(task, "late", current(&run, Standing::Settled, &[])).await;
    hears(&fake, task, current(&run, Standing::Unreachable, &[])).await;
    assert_eq!(store::agent(agent).await.unwrap().state, "stopped");
    if let Some(receipt) = receipt {
        let handoff = handoff_in(prompts(&fake).last().unwrap());
        fake.receipts.lock().unwrap().insert(handoff, receipt);
    }
    conn_answers(&fake, Some(run_answer(&run, "completed", None)));
    reconcile_active_turn(&fake.host(), task, Utc::now())
        .await
        .unwrap();
    // The node is back later, and what it tells changes nothing.
    for late in [None, Some(settled)] {
        if let Some(late) = late {
            observe(fake.host(), &late).await.unwrap();
        }
        assert_eq!(store::agent(agent).await.unwrap().state, state);
        assert_eq!(attention(&tasks::find(task).await.unwrap()), reason);
        let held = store::agent_attention(task).await.unwrap();
        assert_eq!(held.map(|(_, reason, _)| reason), reason);
    }
}

#[laravel::test(app = app)]
async fn an_outage_hides_no_delivery_of_the_starting_commit(_app: Application) {
    let turn = start_delivery(Some(HEAD)).await;
    let task = turn.0;
    let failed = Some(AttentionReason::TurnFailed);
    Box::pin(decided_after_an_outage(
        turn,
        Some(valid_delivery()),
        "failed",
        failed,
    ))
    .await;
    turn_failures::assert_causes(task, &[("no_changes", None)]).await;
}

#[laravel::test(app = app)]
async fn an_outage_hides_no_missing_receipt(_app: Application) {
    let (task, fake) = start_delivery(None).await;
    // The one reminder is spent.
    Box::pin(end_turn(&fake, &thread_of(task).await, "run-1", &[])).await;
    let missing = Some(AttentionReason::MissingReceipt);
    Box::pin(decided_after_an_outage(
        (task, fake),
        None,
        "failed",
        missing,
    ))
    .await;
}

#[laravel::test(app = app)]
async fn an_outage_leaves_no_done_agent_at_work(_app: Application) {
    let (task, fake) = start_delivery(None).await;
    // Hold the check, so that only the implementer's turn is decided.
    let gate = Arc::new(tokio::sync::Notify::new());
    fake.check_gates.lock().unwrap().push_back(Some(gate));
    Box::pin(decided_after_an_outage(
        (task, fake),
        Some(valid_delivery()),
        "done",
        None,
    ))
    .await;
}
