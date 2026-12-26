//! Failed Conn runs and deliveries of the task Instance's starting commit.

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
    };
    let event = tests::observation(&thread_of(group.id).await, "failed", failure);
    assert!(tests::apply(group.id, &event).await);
    assert!(!tests::apply(group.id, &event).await);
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
async fn hub_turn_failed_cleans_untrusted_error_details(_app: Application) {
    let synthetic = "TOKEN=synthetic-test-value";
    let safe = conn_refusal(&Refusal::new(502, rpc::TASK_MODEL_REFUSED, synthetic)).unwrap();
    let code = format!("busy\n{}\u{2029}\u{1b}{}", synthetic, "é".repeat(32_000));
    let message = failed_turn(Some("provider\rerror\u{2028}"), Some(&code)).await;
    assert!(message.starts_with("The agent turn failed in Conn (provider error: busy "));
    assert!(message.contains(safe.strip_prefix("model_refused ").unwrap()));
    assert!(!message.contains(['\u{2028}', '\u{2029}']));
    assert!(!message.chars().any(char::is_control));
    assert!(message.ends_with("…)."));
    assert!(
        message.len()
            <= "The agent turn failed in Conn (provider error: ).".len() + receipt::MAX_DIAGNOSIS
    );
    assert_eq!(
        conn_failure(Some(" \n"), Some("\u{2028}")),
        TURN_FAILED_MESSAGE
    );
}

async fn delivery_task(base: Option<&str>) -> i64 {
    let group = task_with_instance().await;
    tasks_store::sql(
        "INSERT INTO instances (id, project_id, node, branch, starting_commit)
         VALUES (?1, 1, 'dev', ?2, ?3)",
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
