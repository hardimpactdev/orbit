//! The UI preview of a delivery from its check to its reviewer's prompt and its pull request, with synthetic captures.
//! The steps run against the wake tests' fake Host.

use orbit_hub_operations::task::DeliveryStageState as State;
use orbit_proto::preview::{
    Capture, CaptureAction, CaptureOutcome, CapturedImage, CapturedView, Preview,
};

use super::*;
use crate::{
    evidence::{self, preview},
    model::TaskMode,
};

const START: &str = "1111111111111111111111111111111111111111";
const NEWER: &str = "89abcdef0123456789abcdef0123456789abcdef";
const SECRET: &str = "synthetic-secret";

/// A running automated task on a Linux Instance that started from [`START`].
async fn started() -> (Row, Arc<Fake>) {
    let group = task_with_instance().await;
    tasks_store::sql(
        "INSERT INTO instances (id, project_id, branch, starting_commit) VALUES (?1, 1, 'task-1', ?2)",
    )
    .unwrap()
    .bind(INSTANCE)
    .bind(START)
    .statement()
    .await
    .unwrap();
    let workflow = queue(&group, Role::Implementer, None, "Fix it.")
        .await
        .unwrap();
    store::save(group.id, &workflow).await.unwrap();
    (group, fake("awake").await)
}

/// A screenshot as the node reported it, whose bytes `png` are in its bucket, if any.
fn image(fake: &Fake, png: Option<&[u8]>) -> CapturedImage {
    let object = Uuid::new_v4();
    if let Some(png) = png {
        let mut bucket = fake.preview_images.lock().unwrap();
        bucket.insert(object, png.to_vec());
    }
    CapturedImage {
        object,
        bytes: 14,
        sha256: "a".repeat(64),
    }
}

/// The classification of a pull request that changed `paths`.
fn found(head: &str, paths: &[&str]) -> Preview {
    Preview::of(&commit(START), &commit(head), paths.iter().copied())
}

/// A capture of two views, one behind an invitation link. `arrived` says which screenshots reached the node's bucket.
fn capture(fake: &Fake, head: &str, outcome: CaptureOutcome, arrived: [bool; 2]) -> Capture {
    let view = |view: &str, action, arrived: bool| CapturedView {
        view: view.into(),
        action,
        image: Some(image(fake, arrived.then_some(b"\x89PNG synthetic"))),
    };
    Capture {
        commit: commit(head),
        outcome,
        views: vec![
            view(
                &format!("https://app.internal/invite/{SECRET}?next={SECRET}"),
                CaptureAction::Submit,
                arrived[0],
            ),
            view("/cart", CaptureAction::Click, arrived[1]),
        ],
    }
}

/// Delivers `head` and runs its check to its end, with `preview` and `capture` in the node's answer.
async fn check(
    fake: &Arc<Fake>,
    task: i64,
    run: &str,
    head: &str,
    (preview, capture): (Option<Preview>, Option<Capture>),
) {
    fake.check_results.lock().unwrap().push_back(Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: vec![],
        exit_code: 0,
        output: String::new(),
        report: None,
        preview,
        capture,
    }));
    crate::workflow::review_guard_tests::deliver(task, run, &commit(head)).await;
    let pending = pending_check(task).await.unwrap().unwrap();
    crate::check::start(&fake.host(), task, pending)
        .await
        .unwrap();
    let operation = *fake.check_operations().last().unwrap();
    let settled = fake.settle(operation).await.unwrap();
    assert_eq!(
        settled.status,
        OperationStatus::Succeeded,
        "{:?}",
        settled.error
    );
}

async fn stage(task: &Row, head: &str) -> orbit_hub_operations::task::DeliveryStage {
    preview::of(task, head).await.unwrap().unwrap().stage()
}

/// What the reviewer was sent and what the pull request says, once both happened.
async fn handed_on(fake: &Fake) -> (String, String) {
    wait_for_publication().await;
    let prompt = fake.prompts.lock().unwrap().last().unwrap().clone();
    let body = fake
        .pull_request_bodies
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    (prompt, body)
}

fn taken(fake: &Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|call| **call == "take_preview_image")
        .count()
}

/// The link of the one result a commit has.
async fn link(task: i64, head: &str) -> String {
    let id =
        tasks_store::sql("SELECT id FROM task_previews WHERE task_id = ?1 AND commit_sha = ?2")
            .unwrap()
            .bind(task)
            .bind(head)
            .scalar::<i64>()
            .await
            .unwrap()
            .unwrap();
    format!("https://hub.orbit/api/v1/tasks/{task}/previews/{head}/{id}")
}

#[laravel::test(app = app)]
async fn preview_precedes_review_and_publication(_app: Application) {
    let (group, fake) = started().await;
    let shown = capture(&fake, HEAD, CaptureOutcome::Captured, [true, true]);
    let preview = found(HEAD, &["web/app.css", "src/lib.rs"]);
    check(
        &fake,
        group.id,
        "delivery",
        HEAD,
        (Some(preview), Some(shown)),
    )
    .await;

    // The complete diff is asked from the commit the Instance started at.
    assert_eq!(
        fake.check_calls.lock().unwrap()[0].preview_base,
        Some(commit(START))
    );
    let (prompt, body) = handed_on(&fake).await;
    let url = link(group.id, HEAD).await;
    let evidence = url.rsplit('/').next().unwrap();
    let stage = stage(&group, HEAD).await;
    assert_eq!(
        (stage.state, stage.url.as_deref()),
        (State::Verified, Some(url.as_str()))
    );

    // The reviewer gets both views of this commit and how to open them.
    let verified = format!("- UI preview of {HEAD}: Verified. 2 views captured on this commit.");
    assert!(prompt.contains(&verified), "{prompt}");
    for (number, view) in [
        (1, "/invite/:value · Submit a form"),
        (2, "/cart · Click a control"),
    ] {
        let open = format!(
            "  - {number}. {view}: open it with orbit_review_read, view preview, task {}, evidence {evidence}, image {number}\n",
            group.id
        );
        assert!(prompt.contains(&open), "{prompt}");
    }
    // The draft names the same commit and result, and one link opens both views.
    assert_eq!(body.matches("### UI preview").count(), 1, "{body}");
    assert!(
        body.contains(&format!("**Verified** at `{HEAD}`")),
        "{body}"
    );
    assert_eq!(body.matches(&url).count(), 1, "{body}");
    for row in [
        "| 1 | /invite/:value | Submit a form | captured |",
        "| 2 | /cart | Click a control | captured |",
    ] {
        assert!(body.contains(row), "{body}");
    }
    assert!(
        !body.contains("informational") && !body.contains("!["),
        "{body}"
    );
    // The receipt says the same, and the credential of the captured link reached nothing.
    let receipt = evidence::of(group.id, None).await.unwrap();
    assert_eq!(receipt["deliveries"][0]["preview"], json!(stage));
    let stored = tasks_store::sql("SELECT group_concat(view || action) FROM task_preview_views")
        .unwrap()
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    for text in [&prompt, &body, &receipt.to_string(), &stored] {
        assert!(
            !text.contains(SECRET) && !text.contains("app.internal"),
            "{text}"
        );
    }
}

#[laravel::test(app = app)]
async fn missing_proof_is_labelled_and_backend_work_takes_nothing(_app: Application) {
    let (group, fake) = started().await;
    let preview = found(HEAD, &["web/app.css"]);
    check(&fake, group.id, "delivery", HEAD, (Some(preview), None)).await;
    let (prompt, body) = handed_on(&fake).await;
    let reason = "No screenshots were taken. The change touches 1 web file.";
    for expected in [
        format!("Unverified (informational). {reason}"),
        "never a finding, a change request or a reason to withhold approval".into(),
        "Defects you observe in the code or a screenshot remain reviewable".into(),
    ] {
        assert!(prompt.contains(&expected), "{prompt}");
    }
    for expected in [
        format!("**Unverified (informational)** at `{HEAD}`. {reason}"),
        "It is no reason to request changes or to hold the merge.".into(),
    ] {
        assert!(body.contains(&expected), "{body}");
    }

    // A pull request body that quotes an older section keeps one, about the commit it is published for.
    let copied = format!("Fixes the cart.\n\n{}", body.split_once("\n\n").unwrap().1);
    let again = preview::body(&group, &commit(NEWER), &copied)
        .await
        .unwrap();
    assert!(again.starts_with("Fixes the cart.\n\n"), "{again}");
    let sections = again.matches("### UI preview").count();
    assert_eq!((sections, again.matches(HEAD).count()), (1, 0), "{again}");
    // The text on GitHub is right already, whatever line ends its editor stored; another head's is not.
    let stored = body.replace('\n', "\r\n");
    let head = commit(HEAD);
    assert_eq!(
        preview::refreshed(&group, &head, &stored).await.unwrap(),
        None
    );
    assert_eq!(
        preview::refreshed(&group, &head, "No section.")
            .await
            .unwrap(),
        None
    );
    let moved = preview::refreshed(&group, &commit(NEWER), &copied)
        .await
        .unwrap();
    assert_eq!(moved.as_deref(), Some(again.as_str()));
}

#[laravel::test(app = app)]
async fn a_backend_delivery_takes_no_screenshot(_app: Application) {
    let (group, fake) = started().await;
    let shown = capture(&fake, HEAD, CaptureOutcome::Captured, [true, true]);
    let backend = found(
        HEAD,
        &["src/lib.rs", "docs/app.html", "scripts/publish.mjs"],
    );
    check(
        &fake,
        group.id,
        "delivery",
        HEAD,
        (Some(backend), Some(shown)),
    )
    .await;
    let (prompt, body) = handed_on(&fake).await;
    // Nothing about one commit, so no later head can make it stale.
    let section = body.split_once("<!-- orbit:ui-preview -->").unwrap().1;
    assert!(
        section.contains("**Not applicable**. The change touches no web view."),
        "{body}"
    );
    assert!(
        !section.contains(HEAD) && !section.contains("previews/"),
        "{body}"
    );
    assert!(
        prompt.contains("Not applicable. The change touches no web view."),
        "{prompt}"
    );
    let stage = stage(&group, HEAD).await;
    assert_eq!((stage.state, stage.url), (State::NotApplicable, None));
    assert_eq!(taken(&fake), 0);
}

/// One recorded delivery of [`HEAD`], for the tests of what a repeated check may change.
struct Recorded {
    group: Row,
    fake: Arc<Fake>,
    handoff: i64,
}

impl Recorded {
    /// The next delivery of [`HEAD`], in run `run`.
    async fn deliver(group: Row, fake: Arc<Fake>, run: &str) -> Self {
        crate::workflow::review_guard_tests::deliver(group.id, run, &commit(HEAD)).await;
        let handoff = pending_check(group.id).await.unwrap().unwrap().handoff_id;
        Self {
            group,
            fake,
            handoff,
        }
    }

    async fn plan(&self) -> preview::Plan {
        let pending = pending_check(self.group.id).await.unwrap().unwrap();
        assert_eq!(pending.handoff_id, self.handoff);
        preview::plan(&self.group, &pending).await.unwrap().unwrap()
    }

    /// Records an answer as the check does and answers what the delivery shows then.
    async fn record(&self, preview: Option<Preview>, capture: Option<Capture>) -> (State, String) {
        let head = commit(HEAD);
        let delivery = preview::Delivery {
            task: self.group.id,
            instance: INSTANCE,
            handoff: self.handoff,
            commit: &head,
        };
        let plan = self.plan().await;
        preview::record(&*self.fake, delivery, &plan, preview, capture).await;
        let stage = self.stage().await;
        (stage.state, stage.detail.unwrap())
    }

    async fn stage(&self) -> orbit_hub_operations::task::DeliveryStage {
        let found = preview::of_delivery(&self.group, self.handoff, HEAD).await;
        found.unwrap().unwrap().stage()
    }
}

#[laravel::test(app = app)]
async fn a_delivery_keeps_its_diff_and_only_stronger_proof_replaces_a_result(_app: Application) {
    let (group, fake) = started().await;
    let one = Recorded::deliver(group, fake, "delivery").await;
    let fake = &one.fake;
    let web = || Some(found(HEAD, &["web/app.css"]));
    let unknown = (
        State::Unverified,
        "The change could not be compared with its base, so whether it touches the UI is unknown."
            .to_owned(),
    );

    // Before anything is recorded, and while the diff is unknown, nothing claims that there is no UI. It is asked again.
    assert_eq!(one.stage().await.state, State::Unverified);
    assert_eq!(one.record(None, None).await, unknown);
    let mut stranger = found(HEAD, &[]);
    stranger.base = commit(NEWER);
    assert_eq!(one.record(Some(stranger), None).await, unknown);
    assert_eq!(one.plan().await.base, Some(commit(START)));

    let first = one.record(web(), None).await;
    assert_eq!(
        first.1,
        "No screenshots were taken. The change touches 1 web file."
    );
    let before = one.stage().await;
    // Known now, so no later check of this delivery reads it, and one without news changes neither reason nor time.
    assert_eq!(one.plan().await.base, None);
    assert_eq!(one.record(None, None).await, first);
    assert_eq!(one.stage().await, before);

    for (outcome, state, detail) in [
        (
            CaptureOutcome::RuntimeMissing,
            State::InfraUnavailable,
            "The task instance has no browser runtime.",
        ),
        (
            CaptureOutcome::ServiceUnavailable,
            State::InfraUnavailable,
            "The app or a service it needs did not run.",
        ),
        (
            CaptureOutcome::TimedOut,
            State::Unverified,
            "The capture timed out.",
        ),
        (
            CaptureOutcome::Failed,
            State::Unverified,
            "The capture failed.",
        ),
        // The capture says it worked, and no screenshot reached the Hub.
        (
            CaptureOutcome::Captured,
            State::Unverified,
            "The capture is incomplete: 0 of 2 screenshots arrived.",
        ),
    ] {
        let capture = capture(fake, HEAD, outcome, [false, false]);
        let recorded = one.record(None, Some(capture)).await;
        assert_eq!(recorded, (state, detail.into()), "{outcome:?}");
        assert_eq!(one.plan().await.base, None, "{outcome:?}");
        assert_eq!(one.record(None, None).await, recorded, "{outcome:?}");
    }
    let other = capture(fake, NEWER, CaptureOutcome::Captured, [true, true]);
    assert_eq!(one.record(None, Some(other)).await.0, State::Unverified);

    let partial = capture(fake, HEAD, CaptureOutcome::Captured, [true, false]);
    let kept = one.record(None, Some(partial)).await;
    assert_eq!(
        kept.1,
        "The capture is incomplete: 1 of 2 screenshots arrived."
    );
    let failed = capture(fake, HEAD, CaptureOutcome::Failed, [false, false]);
    assert_eq!(one.record(None, Some(failed)).await, kept);
    // Only full proof replaces what was held, and nothing replaces full proof. The link stays the same throughout.
    let whole = capture(fake, HEAD, CaptureOutcome::Captured, [true, true]);
    assert_eq!(one.record(None, Some(whole)).await.0, State::Verified);
    let verified = one.stage().await;
    assert_eq!(verified.url, before.url);
    let later = capture(fake, HEAD, CaptureOutcome::Captured, [true, true]);
    let transfers = taken(fake);
    one.record(web(), Some(later)).await;
    assert_eq!(one.stage().await, verified);
    assert_eq!(taken(fake), transfers);

    // Screenshots end with the task's evidence. The result stays, without claiming proof.
    preview::expire(Utc::now()).await.unwrap();
    assert_eq!(one.stage().await, verified, "the task has not ended");
    tasks::transaction(preview::purge(one.group.id))
        .await
        .unwrap();
    let purged = one.stage().await;
    assert_eq!(purged.state, State::Unverified);
    assert!(
        purged
            .detail
            .unwrap()
            .starts_with("The screenshots were removed")
    );
    let left = tasks_store::sql("SELECT COUNT(*) FROM task_preview_views WHERE png IS NOT NULL")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(left, Some(0));
}

/// A check that could not set up runs again on its own. The node reads the pull request's paths once for both.
#[laravel::test(app = app)]
async fn a_setup_recovery_reuses_the_classification_and_accepts_a_capture(_app: Application) {
    let (group, fake) = started().await;
    let setup: Checked = serde_json::from_value(json!({
        "exit_code": 2, "output": "",
        "report": {"status": "setup_failure", "exit_code": 2, "failures": {"check": 0, "setup": 1}, "steps": []},
        "preview": found(HEAD, &["web/app.css"]),
    }))
    .unwrap();
    let passed: Checked = serde_json::from_value(json!({
        "exit_code": 0, "output": "",
        "capture": capture(&fake, HEAD, CaptureOutcome::Captured, [true, true]),
    }))
    .unwrap();
    fake.check_results
        .lock()
        .unwrap()
        .extend([Ok(setup), Ok(passed)]);
    crate::workflow::review_guard_tests::deliver(group.id, "delivery", &commit(HEAD)).await;
    let pending = pending_check(group.id).await.unwrap().unwrap();
    crate::check::start(&fake.host(), group.id, pending)
        .await
        .unwrap();
    let first = fake.check_operations()[0];
    fake.settle(first).await.unwrap();
    let waiting = stage(&group, HEAD).await;
    let recovered = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(second) = fake.check_operations().get(1) {
                break *second;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the Hub checks the delivery again");
    let settled = fake.settle(recovered).await.unwrap();
    assert_eq!(settled.status, OperationStatus::Succeeded);
    // Only a base in the order makes the node read the changed paths.
    let bases: Vec<_> = fake
        .check_calls
        .lock()
        .unwrap()
        .iter()
        .map(|call| call.preview_base.clone())
        .collect();
    assert_eq!(bases, [Some(commit(START)), None]);
    // No check of it had passed yet, so the commit alone named no result to review.
    assert_eq!(waiting.url, None);
    let (prompt, _) = handed_on(&fake).await;
    assert!(
        prompt.contains("Verified. 2 views captured on this commit."),
        "{prompt}"
    );
    let affected = tasks_store::sql("SELECT affected FROM task_previews")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap();
    assert_eq!(affected, Some(1));
}

/// A failed check may be answered with the same commit again. Each delivery keeps what was seen of it.
#[laravel::test(app = app)]
async fn deliveries_of_the_same_commit_keep_their_own_evidence(_app: Application) {
    let (group, fake) = started().await;
    let web = || Some(found(HEAD, &["web/app.css"]));
    let one = Recorded::deliver(group.clone(), Arc::clone(&fake), "first").await;
    let seen = capture(&fake, HEAD, CaptureOutcome::Captured, [true, true]);
    assert_eq!(one.record(web(), Some(seen)).await.0, State::Verified);
    let first = one.stage().await;
    let failed: Checked =
        serde_json::from_value(json!({"exit_code": 1, "output": "flaky"})).unwrap();
    let refused = crate::workflow::setup_failure_tests::settle(group.id, failed).await;
    assert_eq!(refused.unwrap().code, "tasks.check_failed");

    let missing = capture(&fake, HEAD, CaptureOutcome::RuntimeMissing, [false, false]);
    check(&fake, group.id, "second", HEAD, (web(), Some(missing))).await;
    let (prompt, body) = handed_on(&fake).await;
    // The first receipt still has its own result, link and time. The second does not borrow its proof.
    assert_eq!(one.stage().await, first);
    let receipt = evidence::of(group.id, None).await.unwrap();
    let deliveries = receipt["deliveries"].as_array().unwrap();
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0]["preview"], json!(first));
    let second = stage(&group, HEAD).await;
    assert_eq!(deliveries[1]["preview"], json!(second));
    assert_eq!(second.state, State::InfraUnavailable);
    assert_ne!(second.url, first.url);
    // The delivery whose check passed is the one that is reviewed and published.
    for text in [&prompt, &body] {
        assert!(
            text.contains("The task instance has no browser runtime."),
            "{text}"
        );
        assert!(!text.contains("Verified."), "{text}");
    }
    assert!(
        body.contains(&second.url.unwrap()) && !body.contains(&first.url.unwrap()),
        "{body}"
    );
}

#[laravel::test(app = app)]
async fn an_approval_moves_to_a_new_head_without_the_screenshots(_app: Application) {
    let (group, fake) = started().await;
    let shown = capture(&fake, HEAD, CaptureOutcome::Captured, [true, true]);
    let preview = found(HEAD, &["web/app.css"]);
    check(
        &fake,
        group.id,
        "delivery",
        HEAD,
        (Some(preview), Some(shown)),
    )
    .await;
    let (_, body) = handed_on(&fake).await;
    let newer = commit(NEWER);
    for _ in 0..2 {
        tasks::transaction(preview::moved(group.id, &commit(HEAD), &newer))
            .await
            .unwrap();
    }
    let moved = stage(&group, NEWER).await;
    assert_eq!(moved.state, State::Unverified);
    let detail = moved.detail.unwrap();
    assert!(
        detail.contains("Those of an earlier revision do not count."),
        "{detail}"
    );
    assert_eq!(moved.url, Some(link(group.id, NEWER).await));
    let whole = preview::refreshed(&group, &newer, &body)
        .await
        .unwrap()
        .unwrap();
    // The rest of the text stays: what the local checks said is still about the commit they ran on.
    let (text, refreshed) = whole.split_once("<!-- orbit:ui-preview -->").unwrap();
    assert!(
        text.contains(HEAD) && !refreshed.contains("<!-- orbit:ui-preview -->"),
        "{whole}"
    );
    assert!(
        refreshed.contains(NEWER) && !refreshed.contains(HEAD),
        "{refreshed}"
    );
    assert!(
        !refreshed.contains("| View |") && !refreshed.contains("**Verified**"),
        "{refreshed}"
    );
    assert_eq!(
        stage(&group, HEAD).await.state,
        State::Verified,
        "the earlier one keeps its own"
    );
}

#[laravel::test(app = app)]
async fn only_automated_linux_tasks_have_a_recorded_preview(_app: Application) {
    let (group, _fake) = started().await;
    crate::workflow::review_guard_tests::deliver(group.id, "delivery", &commit(HEAD)).await;
    let mut pending = pending_check(group.id).await.unwrap().unwrap();
    let base = |commit| Some(preview::Plan { base: Some(commit) });
    assert_eq!(
        preview::plan(&group, &pending).await.unwrap(),
        base(commit(START))
    );
    // A conflict round merged this commit of the target: its own changes are not the task's.
    pending.merge_round = Some(MergeRound {
        head: commit(HEAD),
        base: commit(NEWER),
        base_branch: "main".into(),
    });
    assert_eq!(
        preview::plan(&group, &pending).await.unwrap(),
        base(commit(NEWER))
    );
    let interactive = Row {
        mode: TaskMode::Interactive,
        ..group.clone()
    };
    assert_eq!(preview::plan(&interactive, &pending).await.unwrap(), None);
    assert!(preview::of(&interactive, HEAD).await.unwrap().is_none());
    let body = preview::body(&interactive, &commit(HEAD), "As is.").await;
    assert_eq!(body.unwrap(), "As is.");
    tasks_store::sql("UPDATE task_instances SET host = 'mini' WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    assert!(preview::of(&group, HEAD).await.unwrap().is_none());
}
