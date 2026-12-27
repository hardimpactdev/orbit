//! The UI preview of a delivery from its check to its reviewer's prompt and its pull request, with synthetic captures.
//! The steps run against the wake tests' fake Host.

use orbit_hub_operations::task::DeliveryStageState as State;
use orbit_proto::preview::{Capture, CaptureOutcome, CapturedImage, CapturedView, Preview};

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

fn found(head: &str, paths: &[&str], capture: Option<Capture>) -> Preview {
    Preview {
        capture,
        ..Preview::of(&commit(START), &commit(head), paths.iter().copied())
    }
}

/// A capture of two views. `arrived` says which screenshots reached the node's bucket.
fn capture(fake: &Fake, head: &str, outcome: CaptureOutcome, arrived: [bool; 2]) -> Capture {
    let view = |view: &str, action: &str, arrived: bool| CapturedView {
        view: view.into(),
        action: action.into(),
        image: Some(image(fake, arrived.then_some(b"\x89PNG synthetic"))),
    };
    Capture {
        commit: commit(head),
        outcome,
        views: vec![
            view(
                &format!("https://app.internal/settings?token={SECRET}"),
                "Open the menu",
                arrived[0],
            ),
            view("/cart", "Add an item | @everyone", arrived[1]),
        ],
    }
}

/// Delivers `head` and runs its check to its end, with `preview` in the node's answer.
async fn check(fake: &Arc<Fake>, task: i64, run: &str, head: &str, preview: Option<Preview>) {
    fake.check_results.lock().unwrap().push_back(Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: vec![],
        exit_code: 0,
        output: String::new(),
        report: None,
        preview,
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

#[laravel::test(app = app)]
async fn preview_precedes_review_and_publication(_app: Application) {
    let (group, fake) = started().await;
    let shown = capture(&fake, HEAD, CaptureOutcome::Captured, [true, true]);
    let preview = found(HEAD, &["web/app.css", "src/lib.rs"], Some(shown));
    check(&fake, group.id, "delivery", HEAD, Some(preview)).await;

    // The complete diff is asked from the commit the Instance started at.
    assert_eq!(
        fake.check_calls.lock().unwrap()[0].preview_base,
        Some(commit(START))
    );
    let (prompt, body) = handed_on(&fake).await;
    let url = format!(
        "https://hub.orbit/api/v1/tasks/{}/previews/{HEAD}",
        group.id
    );
    let stage = stage(&group, HEAD).await;
    assert_eq!(
        (stage.state, stage.url.as_deref()),
        (State::Verified, Some(url.as_str()))
    );

    // The reviewer gets both views of this commit and how to open them.
    assert!(
        prompt.contains(&format!(
            "- UI preview of {HEAD}: Verified. 2 views captured on this commit."
        )),
        "{prompt}"
    );
    for (view, number) in [
        ("/settings · Open the menu", 1),
        ("/cart · Add an item _ _everyone", 2),
    ] {
        let open = format!(
            "  - {view}: open it with orbit_review_read, view preview, task {}, image {number}\n",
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
    assert!(
        body.contains("| /settings | Open the menu | captured |"),
        "{body}"
    );
    assert!(
        body.contains("| /cart | Add an item _ _everyone | captured |"),
        "{body}"
    );
    assert!(
        !body.contains("informational") && !body.contains("!["),
        "{body}"
    );
    for text in [&prompt, &body] {
        assert!(
            !text.contains(SECRET) && !text.contains("app.internal"),
            "{text}"
        );
    }
    // The receipt says the same.
    let receipt = evidence::of(group.id, None).await.unwrap();
    assert_eq!(receipt["deliveries"][0]["preview"], json!(stage));
}

#[laravel::test(app = app)]
async fn missing_proof_is_labelled_and_backend_work_takes_nothing(_app: Application) {
    let (group, fake) = started().await;
    let preview = found(HEAD, &["web/app.css"], None);
    check(&fake, group.id, "delivery", HEAD, Some(preview)).await;
    let (prompt, body) = handed_on(&fake).await;
    let reason = "No screenshots were taken. The change touches 1 web file.";
    assert!(
        prompt.contains(&format!("Unverified (informational). {reason}")),
        "{prompt}"
    );
    assert!(
        prompt.contains("never a finding, a change request or a reason to withhold approval"),
        "{prompt}"
    );
    assert!(
        prompt.contains("Defects you observe in the code or a screenshot remain reviewable"),
        "{prompt}"
    );
    assert!(
        body.contains(&format!(
            "**Unverified (informational)** at `{HEAD}`. {reason}"
        )),
        "{body}"
    );
    assert!(
        body.contains("It is no reason to request changes or to hold the merge."),
        "{body}"
    );

    // A pull request body that quotes an older section keeps one, about the commit it is published for.
    let copied = format!("Fixes the cart.\n\n{}", body.split_once("\n\n").unwrap().1);
    let again = preview::body(&group, &commit(NEWER), &copied)
        .await
        .unwrap();
    assert!(again.starts_with("Fixes the cart.\n\n"), "{again}");
    assert_eq!(
        (
            again.matches("### UI preview").count(),
            again.matches(HEAD).count()
        ),
        (1, 0),
        "{again}"
    );

    let backend = found(
        NEWER,
        &["src/lib.rs", "docs/app.html"],
        Some(capture(
            &fake,
            NEWER,
            CaptureOutcome::Captured,
            [true, true],
        )),
    );
    let (base, head) = (commit(START), commit(NEWER));
    preview::record(&*fake, group.id, INSTANCE, (1, &head, &base), Some(backend)).await;
    let stage = stage(&group, NEWER).await;
    assert_eq!((stage.state, stage.url), (State::NotApplicable, None));
    assert_eq!(
        stage.detail.as_deref(),
        Some("The change touches no web view.")
    );
    assert_eq!(taken(&fake), 0);
}

#[laravel::test(app = app)]
async fn a_preview_result_belongs_to_one_commit_and_survives_repeats(_app: Application) {
    let (group, fake) = started().await;
    let (base, head) = (commit(START), commit(HEAD));
    crate::workflow::review_guard_tests::deliver(group.id, "delivery", &head).await;
    let handoff = pending_check(group.id).await.unwrap().unwrap().handoff_id;
    let record = async |preview: Option<Preview>| {
        preview::record(&*fake, group.id, INSTANCE, (handoff, &head, &base), preview).await;
        let stage = stage(&group, HEAD).await;
        (stage.state, stage.detail.unwrap())
    };
    let web = ["web/app.css"];
    let with = |capture| Some(found(HEAD, &web, Some(capture)));
    let unknown =
        "The change could not be compared with its base, so whether it touches the UI is unknown.";

    // Before anything is recorded, and while the diff is unknown, nothing claims that there is no UI.
    assert_eq!(stage(&group, HEAD).await.state, State::Unverified);
    assert_eq!(record(None).await, (State::Unverified, unknown.into()));
    let mut stranger = found(HEAD, &[], None);
    stranger.base = commit(NEWER);
    assert_eq!(
        record(Some(stranger)).await,
        (State::Unverified, unknown.into())
    );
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
        let capture = capture(&fake, HEAD, outcome, [false, false]);
        assert_eq!(
            record(with(capture)).await,
            (state, detail.into()),
            "{outcome:?}"
        );
    }
    let other = capture(&fake, NEWER, CaptureOutcome::Captured, [true, true]);
    assert_eq!(record(with(other)).await.0, State::Unverified);

    let partial = capture(&fake, HEAD, CaptureOutcome::Captured, [true, false]);
    let kept = (
        State::Unverified,
        "The capture is incomplete: 1 of 2 screenshots arrived.".to_owned(),
    );
    assert_eq!(record(with(partial)).await, kept);
    // A repeated check that knows less keeps what was held. Only full proof replaces it, and stays.
    assert_eq!(record(None).await, kept);
    let whole = capture(&fake, HEAD, CaptureOutcome::Captured, [true, true]);
    assert_eq!(record(with(whole)).await.0, State::Verified);
    for lesser in [None, Some(found(HEAD, &web, None))] {
        assert_eq!(record(lesser).await.0, State::Verified);
    }
    let pending = pending_check(group.id).await.unwrap().unwrap();
    assert_eq!(
        preview::base(&group, &pending).await.unwrap(),
        None,
        "nothing left to find out"
    );

    // An approval may move to a clean update of this head. Its screenshots do not.
    let newer = commit(NEWER);
    tasks::transaction(preview::moved(group.id, &head, &newer))
        .await
        .unwrap();
    let moved = stage(&group, NEWER).await;
    assert_eq!(moved.state, State::Unverified);
    assert!(
        moved
            .detail
            .unwrap()
            .contains("Those of an earlier revision do not count.")
    );
    let page = preview::body(&group, &newer, "").await.unwrap();
    assert!(
        page.contains(NEWER) && !page.contains(HEAD) && !page.contains("| View |"),
        "{page}"
    );

    // Screenshots end with the task's evidence. The result stays, without claiming proof.
    preview::expire(Utc::now()).await.unwrap();
    assert_eq!(
        stage(&group, HEAD).await.state,
        State::Verified,
        "the task has not ended"
    );
    tasks::transaction(preview::purge(group.id)).await.unwrap();
    let purged = stage(&group, HEAD).await;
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

#[laravel::test(app = app)]
async fn only_automated_linux_tasks_have_a_recorded_preview(_app: Application) {
    let (group, _fake) = started().await;
    crate::workflow::review_guard_tests::deliver(group.id, "delivery", &commit(HEAD)).await;
    let mut pending = pending_check(group.id).await.unwrap().unwrap();
    assert_eq!(
        preview::base(&group, &pending).await.unwrap(),
        Some(commit(START))
    );
    // A conflict round merged this commit of the target: its own changes are not the task's.
    pending.merge_round = Some(MergeRound {
        head: commit(HEAD),
        base: commit(NEWER),
        base_branch: "main".into(),
    });
    assert_eq!(
        preview::base(&group, &pending).await.unwrap(),
        Some(commit(NEWER))
    );
    let interactive = Row {
        mode: TaskMode::Interactive,
        ..group.clone()
    };
    assert_eq!(preview::base(&interactive, &pending).await.unwrap(), None);
    assert!(preview::of(&interactive, HEAD).await.unwrap().is_none());
    assert_eq!(
        preview::body(&interactive, &commit(HEAD), "As is.")
            .await
            .unwrap(),
        "As is."
    );
    tasks_store::sql("UPDATE task_instances SET host = 'mini' WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    assert!(preview::of(&group, HEAD).await.unwrap().is_none());
}
