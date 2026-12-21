//! `task:annotator-batch:create` ([`crate::annotator_batch`]) against the wake tests' fake Host: Entry 1 from an
//! owning thread, Entry 2 from an external Annotator, the automatic brief review after the reservation's commit, and a
//! late batch held while the task is pending and delivered once as a turn when it edits.

use std::collections::VecDeque;

use orbit_ext_ai_router::{BriefReviewFailure, BriefReviewRequest, BriefReviewer};
use orbit_extension::Caller;
use serde_json::{Value, json};

use super::*;
use crate::annotation;
use crate::annotator_batch;
use crate::brief::draft;
use crate::brief_review::auto;
use crate::reservation;

/// Answers queued per call, in order.
#[derive(Default)]
struct FakeReviewer {
    answers: Mutex<VecDeque<String>>,
    calls: std::sync::atomic::AtomicUsize,
}

impl BriefReviewer for FakeReviewer {
    fn review<'a>(
        &'a self,
        _host: &'a dyn Host,
        _request: &'a BriefReviewRequest,
    ) -> BoxFuture<'a, Result<String, BriefReviewFailure>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let answer = self.answers.lock().unwrap().pop_front();
        Box::pin(async move {
            answer.ok_or_else(|| BriefReviewFailure::Failed("no answer queued".into()))
        })
    }
}

fn reviewed_app() -> Application {
    crate::tests::app_with(|services| {
        register(services);
        services.instance(auto::Reviews::default());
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

const APPROVED: &str = r#"{"verdict": "approved"}"#;
const CHANGES: &str = r#"{"verdict": "changes_requested", "findings": "The footer annotation conflicts with the brand guide."}"#;
const NOTE: &str = "PROOF-ANNOTATION-B: the header overlaps the logo.";

async fn project() {
    tasks_store::sql(
        "INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
}

fn operator() -> Caller {
    Caller::Node("operator".into())
}

async fn send(fake: &Arc<Fake>, caller: &Caller, body: Value) -> Result<(bool, Value), Refusal> {
    annotator_batch::create(&fake.host(), caller, &body).await
}

async fn count(table: &str) -> i64 {
    let query: &'static str = format!("SELECT COUNT(*) FROM {table}").leak();
    tasks_store::sql(query)
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// Nothing was written: no task, reservation or batch.
async fn nothing_recorded() {
    for table in [
        "tasks",
        "task_project_reservations",
        "task_annotation_batches",
    ] {
        assert_eq!(count(table).await, 0, "{table}");
    }
}

fn thread_batch(environment: &str) -> Value {
    json!({
        "project_id": 1, "batch_id": "thread-a", "entry": "thread",
        "annotations": "Fix the footer.\nAlign the logo.",
        "source_environment_id": environment, "source_thread_id": "thread-7",
    })
}

#[laravel::test(app = reviewed_app)]
async fn annotator_entry_one_creates_an_interactive_backlog_task_promoted_after_commit(
    _app: Application,
) {
    project().await;
    let fake = fake("awake").await;
    // A web-serving Project starts an interactive task on a Linux copy.
    fake.serves_web
        .store(true, std::sync::atomic::Ordering::SeqCst);
    fake.environments.lock().unwrap().extend([
        ("env-ok".to_owned(), ConnEnvironmentAccess::Allowed),
        ("env-denied".to_owned(), ConnEnvironmentAccess::Denied),
    ]);
    let reviewer = reviewer().await;

    // A Conn environment the caller cannot reach, a missing one, and a caller without Gateway access are refused
    // before anything is written.
    for environment in ["env-denied", "env-missing"] {
        let refused = send(&fake, &operator(), thread_batch(environment))
            .await
            .unwrap_err();
        assert_eq!(
            (refused.status, refused.code),
            (403, "tasks.source_environment_denied")
        );
    }
    let guest = Caller::Node("guest".into());
    let refused = send(&fake, &guest, thread_batch("env-ok"))
        .await
        .unwrap_err();
    assert_eq!(
        (refused.status, refused.code),
        (403, "node_access.required")
    );
    let refused = send(&fake, &Caller::Unidentified, thread_batch("env-ok"))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "peer.identity_unknown");
    nothing_recorded().await;
    assert_eq!(reviewer.calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    reviewer.answers.lock().unwrap().push_back(APPROVED.into());
    let (created, answer) = send(&fake, &operator(), thread_batch("env-ok"))
        .await
        .unwrap();
    assert!(created, "{answer}");
    let task = answer["task_id"].as_i64().unwrap();
    assert_eq!(
        answer,
        json!({"task_id": task, "route": "created", "stage": null, "replayed": false, "carried": [],
            "held_batches": [], "status": "backlog"})
    );
    let row = tasks::find(task).await.unwrap();
    assert_eq!(row.mode, crate::model::TaskMode::Interactive);
    assert_eq!(row.title, "Annotations: Fix the footer.");
    assert_eq!(
        draft::view(task, draft::SourceLink::Shown).await.unwrap()["source_link"],
        "orbit://thread/env-ok/thread-7"
    );
    assert_eq!(
        draft::view(task, draft::SourceLink::Hidden).await.unwrap()["source_link"],
        Value::Null
    );
    assert!(
        tasks_store::task_instance(task)
            .await
            .unwrap()
            .is_some_and(|binding| binding.requested && binding.requested_at.is_some())
    );
    assert_eq!(
        reservation::owner(1, reservation::Kind::Annotator)
            .await
            .unwrap()
            .map(|owner| owner.task),
        Some(task)
    );

    // The review the reservation's commit triggered approves version 1: the default deliverable meets the todo brief
    // contract and the task moves to todo.
    auto::settled().await;
    assert_eq!(reviewer.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["status"], "todo", "{shown}");
    assert_eq!(shown["brief_review"]["state"], "approved");
    crate::lifecycle::starts_settled().await;
}

#[laravel::test(app = reviewed_app)]
async fn annotator_entry_two_reserves_the_project_caps_its_brief_and_replays(_app: Application) {
    project().await;
    let fake = fake("awake").await;
    let reviewer = reviewer().await;
    reviewer.answers.lock().unwrap().push_back(CHANGES.into());
    let annotations = format!(
        "{}\n{}",
        "Header ".repeat(40),
        "- The footer overlaps. ".repeat(450)
    );
    assert!(annotations.chars().count() > tasks::BRIEF_MAX);
    let batch = json!({
        "project_id": 1, "batch_id": "ext-a", "entry": "annotator", "annotations": annotations,
    });

    let mut threaded = batch.clone();
    threaded["source_thread_id"] = json!("thread-7");
    let refused = send(&fake, &operator(), threaded).await.unwrap_err();
    assert_eq!((refused.status, refused.code), (422, "validation_failed"));
    assert!(refused.message.contains("source_thread_id"), "{refused:?}");
    nothing_recorded().await;

    let (created, answer) = send(&fake, &Caller::Unidentified, batch.clone())
        .await
        .unwrap();
    assert!(created);
    let task = answer["task_id"].as_i64().unwrap();
    let row = tasks::find(task).await.unwrap();
    assert_eq!(row.title.chars().count(), tasks::TITLE_MAX);
    assert!(row.title.ends_with('…'));
    assert!(row.brief.chars().count() <= tasks::BRIEF_MAX);
    assert!(row.brief.contains("- The footer overlaps."));
    assert_eq!(
        row.deliverables.unwrap(),
        [crate::deliverable::Deliverable::Review {
            id: "annotations-addressed".into(),
            description: "Verify every annotation in the batch is addressed without regressions."
                .into(),
        }]
    );
    assert_eq!(
        draft::view(task, draft::SourceLink::Shown).await.unwrap(),
        Value::Null,
        "an external batch records no source link"
    );
    assert_eq!(
        reservation::owner(1, reservation::Kind::Annotator)
            .await
            .unwrap(),
        Some(reservation::Owner {
            task,
            batch: "ext-a".into()
        })
    );

    // The review asks about the scope: the task stays in backlog with its findings.
    auto::settled().await;
    let shown = tasks::show(task).await.unwrap();
    assert_eq!(shown["status"], "backlog");
    assert_eq!(shown["brief_review"]["state"], "changes_requested");

    // The same batch again answers the same task; other text under its ID is refused.
    let (created, replayed) = send(&fake, &Caller::Unidentified, batch.clone())
        .await
        .unwrap();
    assert!(!created);
    assert_eq!(
        (
            &replayed["task_id"],
            &replayed["route"],
            &replayed["replayed"]
        ),
        (&json!(task), &json!("created"), &json!(true))
    );
    let mut changed = batch;
    changed["annotations"] = json!("Other text.");
    let refused = send(&fake, &Caller::Unidentified, changed)
        .await
        .unwrap_err();
    assert_eq!(
        (refused.status, refused.code),
        (409, "tasks.idempotency_conflict")
    );
    assert_eq!(count("tasks").await, 1);
    assert_eq!(reviewer.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[laravel::test(app = app)]
async fn annotator_late_batch_stays_held_while_pending_then_goes_once_as_a_turn(_app: Application) {
    project().await;
    let fake = fake("awake").await;
    fake.missing_projects.lock().unwrap().push(7);
    let refused = send(
        &fake,
        &operator(),
        json!({"project_id": 7, "batch_id": "a", "entry": "annotator", "annotations": "Fix it."}),
    )
    .await
    .unwrap_err();
    assert_eq!((refused.status, refused.code), (404, "not_found"));
    nothing_recorded().await;

    let first = json!({"project_id": 1, "batch_id": "a", "entry": "annotator", "annotations": "Fix the footer."});
    let (_, answer) = send(&fake, &operator(), first).await.unwrap();
    let task = answer["task_id"].as_i64().unwrap();
    let brief = tasks::find(task).await.unwrap().brief;

    let late = json!({"project_id": 1, "batch_id": "b", "entry": "annotator", "annotations": NOTE});
    let (created, answer) = send(&fake, &operator(), late).await.unwrap();
    assert!(!created);
    assert_eq!(
        answer,
        json!({"task_id": task, "route": "held", "stage": "pending", "replayed": false, "carried": [],
            "held_batches": ["b"], "status": "backlog"})
    );
    // The brief stays as the first batch made it, with one version: the late batch never joins it.
    assert_eq!(tasks::find(task).await.unwrap().brief, brief);
    assert!(!brief.contains(NOTE));
    assert_eq!(count("task_brief_versions").await, 1);
    assert_eq!(turns(&fake), 0);

    // The task starts and its first turn ends: it now edits, and the held batch goes as one turn.
    tasks_store::sql("UPDATE task_instances SET name = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .bind(NAME)
        .statement()
        .await
        .unwrap();
    crate::brief_review::approve_for_test(task).await;
    tasks_store::provisioned(task, INSTANCE, Utc::now())
        .await
        .unwrap();
    assert!(prepare_start(task, None).await.unwrap());
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the first turn")
    };
    workflow.step = Step::InteractiveIdle {
        agent_id: active.id,
        candidate: None,
    };
    store::save(task, &workflow).await.unwrap();

    assert_eq!(annotation::drain(&fake.host(), task).await.unwrap(), 1);
    assert_eq!(turns(&fake), 1);
    let prompt = fake.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(prompt.contains(NOTE), "{prompt}");
    assert_eq!(annotation::held(task).await.unwrap(), Vec::<String>::new());
    assert_eq!(annotation::drain(&fake.host(), task).await.unwrap(), 0);
    assert_eq!(turns(&fake), 1);
}

fn turns(fake: &Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|call| **call == "task_turn")
        .count()
}
