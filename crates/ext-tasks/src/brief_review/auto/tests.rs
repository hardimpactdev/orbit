//! The automatic brief review against a fake read-only reviewer.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use laravel::Application;
use orbit_ext_ai_router::{BriefReviewFailure, BriefReviewRequest, BriefReviewer};
use orbit_extension::Host;
use serde_json::{Value, json};

use super::*;
use crate::workflow::wake_tests::{self, Fake};

/// Answers queued per call, in order. While gated, each call waits for one permit after it says it entered.
#[derive(Default)]
struct FakeReviewer {
    answers: Mutex<VecDeque<Result<String, BriefReviewFailure>>>,
    requests: Mutex<Vec<BriefReviewRequest>>,
    gate: Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    entered: tokio::sync::Notify,
}

impl BriefReviewer for FakeReviewer {
    fn review<'a>(
        &'a self,
        _host: &'a dyn Host,
        request: &'a BriefReviewRequest,
    ) -> futures::future::BoxFuture<'a, Result<String, BriefReviewFailure>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request.clone());
            let answer = self.answers.lock().unwrap().pop_front();
            let gate = self.gate.lock().unwrap().clone();
            self.entered.notify_one();
            if let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            answer.unwrap_or_else(|| Err(BriefReviewFailure::Failed("no answer queued".into())))
        })
    }
}

impl FakeReviewer {
    fn answer(&self, answer: Result<&str, BriefReviewFailure>) {
        self.answers
            .lock()
            .unwrap()
            .push_back(answer.map(str::to_owned));
    }

    fn gate(&self) -> Arc<tokio::sync::Semaphore> {
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        *self.gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn app() -> Application {
    crate::tests::app_with(|services| {
        wake_tests::register(services);
        services.instance(Reviews::default());
        services.singleton(|_| async { Ok(FakeReviewer::default()) });
        services.singleton_as(|app| async move {
            let fake: Arc<FakeReviewer> = app.resolve::<FakeReviewer>().await?;
            let fake: Arc<dyn BriefReviewer> = fake;
            Ok(fake)
        });
    })
}

async fn reviewer() -> Arc<FakeReviewer> {
    laravel::container::resolve::<FakeReviewer>()
        .await
        .unwrap()
        .into()
}

const BRIEF: &str = "**Problem:**\n- It is broken.\n\n**Expected outcome:**\n- It works.\n\n**Guardrails:**\n- Must hold: nothing else changes.";
const APPROVED: &str = r#"{"verdict": "approved"}"#;
const CHANGES: &str = r#"{"verdict": "changes_requested", "findings": "Name the failing test."}"#;

async fn setup() -> (Arc<Fake>, Arc<FakeReviewer>) {
    let fake = wake_tests::fake("awake").await;
    sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    (fake, reviewer().await)
}

/// A Save and start of a brief that meets the todo contract. Answers the task id; its check runs after commit.
async fn save_and_start(fake: &Arc<Fake>, submission: &str) -> i64 {
    let host: Arc<dyn Host> = Arc::<Fake>::clone(fake);
    let caller = orbit_extension::Caller::Node("operator".into());
    tasks::create(
        Some(tasks::Reader {
            host: &*host,
            caller: &caller,
        }),
        &json!({
            "project_id": 1, "title": "Work", "brief": BRIEF,
            "deliverables": [{"id": "tests", "type": "command", "description": "Tests pass.", "command": "cargo test"}],
            "submission_id": submission, "start": true,
        }),
    )
    .await
    .unwrap()["id"]
        .as_i64()
        .unwrap()
}

const FIRST: &str = "0193f6d2-7a41-7c3e-9a55-3f1c2b7d8e91";
const SECOND: &str = "0193f6d2-7a41-7c3e-9a55-3f1c2b7d8e92";

async fn status(task: i64) -> String {
    tasks::find(task).await.unwrap().status
}

async fn run(task: i64, version: i64) -> Option<(String, Option<String>)> {
    sql("SELECT state, code FROM task_brief_review_runs WHERE task_id = ?1 AND version = ?2")
        .unwrap()
        .bind(task)
        .bind(version)
        .select_one()
        .await
        .unwrap()
        .map(|r| (r.try_get(0).unwrap(), r.try_get(1).unwrap()))
}

fn shown_state(view: &Value) -> &str {
    view["brief_review"]["state"].as_str().unwrap()
}

#[laravel::test(app = app)]
async fn brief_review_auto_approval_promotes_to_todo_with_no_clone_before_it(_app: Application) {
    let (fake, reviewer) = setup().await;
    let gate = reviewer.gate();
    reviewer.answer(Ok(APPROVED));
    let task = save_and_start(&fake, FIRST).await;

    // The model is being asked: the task is still in backlog, and nothing was cloned, provisioned or started.
    reviewer.entered.notified().await;
    assert_eq!(status(task).await, "backlog");
    assert_eq!(fake.clone_calls(), 0);
    assert_eq!(fake.operation_inputs().len(), 0, "no Operation started");
    assert!(
        store::task_instance(task)
            .await
            .unwrap()
            .is_some_and(|b| b.instance_id.is_none() && !b.slot_held)
    );
    assert_eq!(run(task, 1).await, Some(("running".into(), None)));

    // It read only version 1's snapshot, with the reviewer role's built-in selection.
    let request = reviewer.requests.lock().unwrap()[0].clone();
    let stored: String =
        sql("SELECT snapshot FROM task_brief_versions WHERE task_id = ?1 AND version = 1")
            .unwrap()
            .bind(task)
            .scalar()
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        request,
        BriefReviewRequest {
            provider: "claudeAgent".into(),
            model: "claude-opus-5-5".into(),
            effort: Some("high".into()),
            snapshot: stored,
        }
    );

    gate.add_permits(1);
    settled().await;
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["status"], "todo");
    assert!(shown["ready_at"].is_string());
    assert_eq!(shown_state(&shown), "approved");
    assert_eq!(
        shown["brief_review"]["verdict"]["reviewer"],
        "brief-reviewer:claudeAgent/claude-opus-5-5"
    );
    assert_eq!(run(task, 1).await, Some(("reviewed".into(), None)));
    crate::lifecycle::starts_settled().await;
    assert_eq!(reviewer.calls(), 1);
}

#[laravel::test(app = app)]
async fn brief_review_auto_changes_requested_holds_until_the_brief_changes(_app: Application) {
    let (fake, reviewer) = setup().await;
    reviewer.answer(Ok(CHANGES));
    reviewer.answer(Ok(APPROVED));
    let task = save_and_start(&fake, FIRST).await;
    settled().await;
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["status"], "backlog");
    assert_eq!(shown_state(&shown), "changes_requested");
    assert_eq!(
        shown["brief_review"]["verdict"]["findings"],
        "Name the failing test."
    );

    // Restarts and repeated triggers never ask about the same version again.
    for _ in 0..2 {
        recover().await.unwrap();
        settled().await;
    }
    assert_eq!(reviewer.calls(), 1);
    assert_eq!(status(task).await, "backlog");
    assert_eq!(fake.operation_inputs().len(), 0, "no Operation started");

    // The edited brief is version 2, which is reviewed and approved.
    tasks::update(
        task,
        &json!({"brief": format!("{BRIEF}\n- Must hold: the failing test is named.")}),
    )
    .await
    .unwrap();
    settled().await;
    assert_eq!(reviewer.calls(), 2);
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(
        (
            shown["status"].as_str(),
            shown["brief_review"]["version"].as_i64()
        ),
        (Some("todo"), Some(2))
    );
    crate::lifecycle::starts_settled().await;
}

#[laravel::test(app = app)]
async fn brief_review_auto_failures_store_no_verdict(_app: Application) {
    let (fake, reviewer) = setup().await;
    let cases = [
        (Ok("Looks fine to me."), "failed", "malformed_verdict"),
        (Ok(r#"{"verdict": "maybe"}"#), "failed", "malformed_verdict"),
        (
            Ok(r#"{"verdict": "changes_requested"}"#),
            "failed",
            "malformed_verdict",
        ),
        (
            Ok(r#"{"verdict": "approved", "tools": ["write"]}"#),
            "failed",
            "malformed_verdict",
        ),
        (Err(BriefReviewFailure::Timeout), "failed", "timeout"),
        (
            Err(BriefReviewFailure::Failed("502".into())),
            "failed",
            "model_failed",
        ),
    ];
    let mut held = Vec::new();
    for (i, (answer, state, code)) in cases.into_iter().enumerate() {
        reviewer.answer(answer);
        let task =
            save_and_start(&fake, &format!("0193f6d2-7a41-7c3e-9a55-3f1c2b7d8e{i:02}")).await;
        settled().await;
        let shown = tasks::show(task).await.unwrap();
        assert_eq!(shown["status"], "backlog", "{code}");
        assert_eq!(shown_state(&shown), "pending", "{code}");
        assert!(shown["start_requested_at"].is_string());
        assert_eq!(run(task, 1).await, Some((state.into(), Some(code.into()))));
        held.push(task);
    }
    let reviews: i64 = sql("SELECT count(*) FROM task_brief_reviews")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reviews, 0);

    // A failed version is not asked about again on restart.
    let calls = reviewer.calls();
    recover().await.unwrap();
    settled().await;
    assert_eq!(reviewer.calls(), calls);

    // A task:brief-review approval of the held version moves it on without asking the model.
    super::super::submit(
        held[0],
        VerdictSubmission {
            version: 1,
            verdict: BriefVerdict::Approved,
            reviewer: "operator".into(),
            findings: None,
        },
    )
    .await
    .unwrap();
    settled().await;
    assert_eq!(status(held[0]).await, "todo");
    assert_eq!(reviewer.calls(), calls);
    crate::lifecycle::starts_settled().await;
}

#[laravel::test(app = app)]
async fn brief_review_auto_unsupported_selection_holds_and_is_checked_again(_app: Application) {
    let (fake, reviewer) = setup().await;
    reviewer.answer(Err(BriefReviewFailure::Unsupported("no route".into())));
    reviewer.answer(Ok(APPROVED));
    let task = save_and_start(&fake, FIRST).await;
    settled().await;
    assert_eq!(status(task).await, "backlog");
    assert_eq!(
        run(task, 1).await,
        Some(("unsupported".into(), Some("unsupported_selection".into())))
    );
    // It made no model call, so a later trigger checks the selection again.
    recover().await.unwrap();
    settled().await;
    assert_eq!(reviewer.calls(), 2);
    assert_eq!(status(task).await, "todo");
    crate::lifecycle::starts_settled().await;
}

#[laravel::test(app = app)]
async fn brief_review_auto_concurrent_edit_invalidates_the_verdict(_app: Application) {
    let (fake, reviewer) = setup().await;
    let gate = reviewer.gate();
    // Version 1's call answers approved; version 2's call answers changes requested.
    reviewer.answer(Ok(APPROVED));
    reviewer.answer(Ok(CHANGES));
    let task = save_and_start(&fake, FIRST).await;
    reviewer.entered.notified().await;
    tasks::update(task, &json!({"title": "Work, renamed"}))
        .await
        .unwrap();
    gate.add_permits(2);
    settled().await;
    assert_eq!(reviewer.calls(), 2);
    assert_eq!(
        run(task, 1).await,
        Some(("stale".into(), Some("brief_changed".into())))
    );
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["status"], "backlog");
    assert_eq!(
        (
            shown["brief_review"]["version"].as_i64(),
            shown_state(&shown)
        ),
        (Some(2), "changes_requested")
    );
    let on_v1: i64 =
        sql("SELECT count(*) FROM task_brief_reviews WHERE task_id = ?1 AND version = 1")
            .unwrap()
            .bind(task)
            .scalar()
            .await
            .unwrap()
            .unwrap();
    assert_eq!(
        on_v1, 0,
        "the approval of the edited-away version was never stored"
    );
    assert_eq!(fake.operation_inputs().len(), 0, "no Operation started");
}

#[laravel::test(app = app)]
async fn brief_review_auto_duplicate_triggers_review_once(_app: Application) {
    let (fake, reviewer) = setup().await;
    let gate = reviewer.gate();
    reviewer.answer(Ok(CHANGES));
    let task = save_and_start(&fake, FIRST).await;
    reviewer.entered.notified().await;
    // A retried Save and start and two restart sweeps while the model is asked.
    save_and_start(&fake, FIRST).await;
    recover().await.unwrap();
    recover().await.unwrap();
    gate.add_permits(4);
    settled().await;
    assert_eq!(reviewer.calls(), 1);
    assert_eq!(status(task).await, "backlog");
    let runs: i64 = sql("SELECT count(*) FROM task_brief_review_runs")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(runs, 1);
}

/// A saved Backlog task whose start is requested without the triggers, as a restart finds it.
async fn requested_without_trigger(fake: &Arc<Fake>) -> i64 {
    let host: Arc<dyn Host> = Arc::<Fake>::clone(fake);
    let caller = orbit_extension::Caller::Node("operator".into());
    let task = tasks::create(
        Some(tasks::Reader {
            host: &*host,
            caller: &caller,
        }),
        &json!({
            "project_id": 1, "title": "Work", "brief": BRIEF,
            "deliverables": [{"id": "tests", "type": "command", "description": "Tests pass.", "command": "cargo test"}],
            "submission_id": SECOND,
        }),
    )
    .await
    .unwrap()["id"]
        .as_i64()
        .unwrap();
    settled().await;
    crate::lifecycle::record_start_request(task).await.unwrap();
    task
}

#[laravel::test(app = app)]
async fn brief_review_auto_restart_takes_over_a_run_cut_off(_app: Application) {
    let (fake, reviewer) = setup().await;
    reviewer.answer(Ok(APPROVED));
    let task = requested_without_trigger(&fake).await;
    // The previous Gateway process claimed version 1 and stopped before the model answered.
    sql("INSERT INTO task_brief_review_runs (task_id, version, state, owner, created_at, updated_at)
         VALUES (?1, 1, 'running', 'previous-gateway', '2026-12-19 00:00:00+00:00', '2026-12-19 00:00:00+00:00')")
    .unwrap()
    .bind(task)
    .statement()
    .await
    .unwrap();
    assert_eq!(store::requested_backlog().await.unwrap(), vec![task]);
    recover().await.unwrap();
    settled().await;
    assert_eq!(reviewer.calls(), 1);
    assert_eq!(status(task).await, "todo");
    assert_eq!(run(task, 1).await, Some(("reviewed".into(), None)));
    assert_eq!(store::requested_backlog().await.unwrap(), Vec::<i64>::new());
    crate::lifecycle::starts_settled().await;
}

#[laravel::test(app = app)]
async fn brief_review_auto_restart_promotes_an_already_approved_request(_app: Application) {
    let (fake, reviewer) = setup().await;
    let task = requested_without_trigger(&fake).await;
    assert!(
        super::super::insert(
            task,
            1,
            BriefVerdict::Approved,
            "brief-reviewer:claudeAgent/claude-opus-5-5",
            None,
            Utc::now()
        )
        .await
        .unwrap()
    );
    assert_eq!(status(task).await, "backlog");
    recover().await.unwrap();
    settled().await;
    assert_eq!(status(task).await, "todo");
    assert_eq!(reviewer.calls(), 0, "the model was not asked again");
    crate::lifecycle::starts_settled().await;
}

#[test]
fn brief_review_auto_verdict_follows_the_submission_rules() {
    let request = BriefReviewRequest {
        provider: "codex".into(),
        model: "gpt".into(),
        effort: None,
        snapshot: "{}".into(),
    };
    let fenced = verdict("```json\n{\"verdict\": \"approved\"}\n```", 3, &request).unwrap();
    assert_eq!(
        (fenced.version, fenced.verdict, fenced.reviewer.as_str()),
        (3, BriefVerdict::Approved, "brief-reviewer:codex/gpt")
    );
    let changes = verdict(CHANGES, 1, &request).unwrap();
    assert_eq!(changes.findings.as_deref(), Some("Name the failing test."));
    let long = json!({"verdict": "changes_requested", "findings": "x".repeat(8001)}).to_string();
    for text in [
        "",
        "[]",
        r#"{"verdict": "approved", "version": 9}"#,
        r#"{"verdict": "approved", "reviewer": "system:create_ready"}"#,
        r#"{"verdict": "changes_requested", "findings": "  "}"#,
        long.as_str(),
    ] {
        assert!(verdict(text, 1, &request).is_err(), "{text}");
    }
}

#[laravel::test(app = app)]
async fn hub_task_models_retry_unsupported_only_after_reviewer_commit(_app: Application) {
    let (fake, reviewer) = setup().await;
    let initial = json!({"reviewer":{"provider_instance_id":"codex","model":"gpt-old"}});
    tasks::transaction(crate::update_hub_models(&initial))
        .await
        .unwrap();
    reviewer.answer(Err(BriefReviewFailure::Unsupported("no route".into())));
    reviewer.answer(Ok(CHANGES));
    let task = save_and_start(&fake, FIRST).await;
    settled().await;
    assert_eq!(reviewer.calls(), 1);
    assert_eq!(status(task).await, "backlog");

    for patch in [
        initial,
        json!({"implementer":{"provider_instance_id":"codex","model":"gpt-other"}}),
    ] {
        tasks::transaction(crate::update_hub_models(&patch))
            .await
            .unwrap();
    }
    let invalid = json!({"reviewer":null,"unknown":null});
    assert!(
        tasks::transaction(crate::update_hub_models(&invalid))
            .await
            .is_err()
    );
    let clear = json!({"reviewer":null});
    let rollback: Result<(), _> = tasks::transaction(async {
        crate::update_hub_models(&clear).await?;
        Err(crate::validation("abort transaction"))
    })
    .await;
    assert!(rollback.is_err());
    settled().await;
    assert_eq!(reviewer.calls(), 1);
    assert_eq!(
        crate::roles::hub_view().await.unwrap()["reviewer"]["model"],
        "gpt-old"
    );

    tasks::transaction(crate::update_hub_models(&clear))
        .await
        .unwrap();
    settled().await;
    assert_eq!(reviewer.calls(), 2);
    assert_eq!(
        reviewer.requests.lock().unwrap()[1].model,
        "claude-opus-5-5"
    );
}

#[laravel::test(app = app)]
async fn task_family_brief_review_retries_unavailable_pin_and_records_release(_app: Application) {
    let (fake, reviewer) = setup().await;
    roles::set_hub(
        &json!({"reviewer":{"provider_instance_id":"codex","model":"astra","effort":"high"}}),
    )
    .await
    .unwrap();
    wake_tests::catalog("unavailable").await;
    let task = save_and_start(&fake, FIRST).await;
    settled().await;
    assert_eq!(reviewer.calls(), 0);
    assert_eq!(
        run(task, 1).await,
        Some(("unsupported".into(), Some("unsupported_selection".into())))
    );
    wake_tests::catalog("pin").await;
    reviewer.answer(Ok(CHANGES));
    recover().await.unwrap();
    settled().await;
    assert_eq!(reviewer.calls(), 1);
    let request = reviewer.requests.lock().unwrap()[0].clone();
    assert_eq!(request.provider, "codex");
    assert_eq!(request.model, "gpt-6.3-astra");
    assert_eq!(request.effort.as_deref(), Some("high"));
    let stored = sql("SELECT model FROM task_brief_review_runs WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored, request.model);
    assert_eq!(
        roles::hub_view().await.unwrap()["reviewer"]["model"],
        "astra"
    );
}
