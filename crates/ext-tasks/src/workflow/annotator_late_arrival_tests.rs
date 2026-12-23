//! Late annotation batches ([`crate::annotation`]) against the wake tests' fake Host, one test per stage of the task
//! that holds the Project's annotator reservation: pending, interactive editing, finishing (and back to editing),
//! finishing until its pull request opens, and ended.

use super::*;
use crate::annotation::{self, Arrival, Route, Stage};
use crate::reservation;

const FIRST: &str = "batch-a";
const LATE: &str = "batch-b";
const NOTE: &str = "PROOF-ANNOTATION-B: the header overlaps the logo.";

/// Accepts `batch` with `text` for Project 1; a free Project gets `task` as the batch's new task.
async fn arrive(fake: &Arc<Fake>, batch: &str, text: &str, task: i64) -> HostResult<Arrival> {
    annotation::arrive(&fake.host(), 1, batch, text, || async move { Ok(task) }).await
}

/// `task` took the free Project with the first batch.
async fn first(fake: &Arc<Fake>, task: i64) {
    let arrival = arrive(fake, FIRST, "Fix the footer.", task).await.unwrap();
    assert_eq!(
        arrival,
        Arrival {
            task,
            route: Route::Created,
            stage: None,
            replayed: false,
            carried: Vec::new(),
        }
    );
}

async fn owner() -> Option<i64> {
    reservation::owner(1, reservation::Kind::Annotator)
        .await
        .unwrap()
        .map(|owner| owner.task)
}

async fn new_task(status: &str) -> i64 {
    tasks_store::insert(
        &tasks_store::New {
            objectives: None,
            project_id: 1,
            parent: None,
            title: "Annotations",
            brief: "Work the annotations.",
            status,
            deliverables: None,
            issue: None,
            runner: None,
            mode: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
}

async fn workflow_json(task: i64) -> String {
    serde_json::to_string(&store::workflow(task).await.unwrap().unwrap()).unwrap()
}

async fn corrections(task: i64) -> Vec<(String, String)> {
    tasks_store::sql(
        "SELECT request_id, feedback FROM task_corrections WHERE task_id = ?1 ORDER BY round",
    )
    .unwrap()
    .bind(task)
    .select()
    .await
    .unwrap()
    .iter()
    .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
    .collect()
}

async fn delivery_of(batch: &str) -> Option<String> {
    tasks_store::sql("SELECT delivery_id FROM task_annotation_batches WHERE batch_id = ?1")
        .unwrap()
        .bind(batch)
        .scalar::<String>()
        .await
        .unwrap()
}

fn turns(fake: &Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|call| **call == "task_turn")
        .count()
}

#[laravel::test(app = app)]
async fn annotator_late_arrival_appends_to_a_pending_task(_app: Application) {
    tasks_store::sql(
        "INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let fake = fake("awake").await;
    let task = new_task("backlog").await;
    first(&fake, task).await;

    let late = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert_eq!(
        late,
        Arrival {
            task,
            route: Route::Held,
            stage: Some(Stage::Pending),
            replayed: false,
            carried: Vec::new(),
        }
    );
    assert_eq!(annotation::held(task).await.unwrap(), [LATE]);
    assert_eq!(annotation::drain(&fake.host(), task).await.unwrap(), 0);
    assert_eq!(annotation::held(task).await.unwrap(), [LATE]);
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());

    // The same batch again answers its placement; with other text it is refused; the creating batch replays its task.
    let replay = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert!(replay.replayed);
    assert_eq!((replay.task, replay.route), (task, Route::Held));
    let refused = arrive(&fake, LATE, "Other text.", 0).await.unwrap_err();
    assert_eq!(refused.code, "tasks.idempotency_conflict");
    let creator = arrive(&fake, FIRST, "Fix the footer.", 0).await.unwrap();
    assert_eq!(
        (creator.task, creator.route, creator.replayed),
        (task, Route::Created, true)
    );
    assert_eq!(annotation::held(task).await.unwrap(), [LATE]);
    assert_eq!(owner().await, Some(task));
}

#[laravel::test(app = app)]
async fn annotator_late_arrival_goes_as_one_idempotent_turn_while_editing(_app: Application) {
    let group = interactive_idle().await;
    let fake = fake("awake").await;
    first(&fake, group.id).await;

    let late = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert_eq!(
        late,
        Arrival {
            task: group.id,
            route: Route::Turn,
            stage: Some(Stage::Editing),
            replayed: false,
            carried: Vec::new(),
        }
    );
    assert_eq!(turns(&fake), 1);
    let prompt = fake.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(prompt.contains(NOTE), "{prompt}");
    assert!(prompt.contains(LATE), "{prompt}");
    // The turn went under the batch's delivery ID, through task:turn's admission.
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    let request = workflow
        .interactive
        .unwrap()
        .last_request
        .unwrap()
        .request_id;
    assert_eq!(delivery_of(LATE).await, Some(request.to_string()));
    assert_eq!(
        annotation::held(group.id).await.unwrap(),
        Vec::<String>::new()
    );

    // A retried batch sends nothing again.
    let replay = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.route, Route::Turn);
    assert_eq!(annotation::drain(&fake.host(), group.id).await.unwrap(), 0);
    assert_eq!(turns(&fake), 1);
}

#[laravel::test(app = app)]
async fn annotator_late_arrival_waits_for_a_waking_editor_then_replays_the_same_turn(
    _app: Application,
) {
    let group = interactive_idle().await;
    let fake = fake("asleep").await;
    first(&fake, group.id).await;

    // The task instance sleeps: task:turn's admission refuses, and the batch stays held under its delivery ID.
    let late = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert_eq!(
        (late.route, late.stage),
        (Route::Held, Some(Stage::Editing))
    );
    assert_eq!(annotation::held(group.id).await.unwrap(), [LATE]);
    let delivery = delivery_of(LATE).await.unwrap();
    assert_eq!(turns(&fake), 0);
    woken(&fake).await;

    *fake.power.lock().unwrap() = "awake";
    annotation::drain_all(&fake.host()).await.unwrap();
    assert_eq!(
        annotation::held(group.id).await.unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(turns(&fake), 1);
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    let request = workflow
        .interactive
        .unwrap()
        .last_request
        .unwrap()
        .request_id;
    assert_eq!(request.to_string(), delivery);
}

#[laravel::test(app = app)]
async fn annotator_late_arrival_is_held_while_finishing_and_goes_when_review_returns_to_editing(
    _app: Application,
) {
    let group = interactive_idle().await;
    let fake = fake("awake").await;
    first(&fake, group.id).await;
    // task:finish froze the candidate.
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.interactive.as_mut().unwrap().finished_commit = Some(commit(HEAD));
    store::save(group.id, &workflow).await.unwrap();
    let frozen = workflow_json(group.id).await;

    let late = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert_eq!(
        (late.route, late.stage),
        (Route::Held, Some(Stage::Finishing))
    );
    annotation::drain_all(&fake.host()).await.unwrap();
    assert_eq!(annotation::held(group.id).await.unwrap(), [LATE]);
    // Nothing touched the frozen candidate or sent a turn.
    assert_eq!(workflow_json(group.id).await, frozen);
    assert_eq!(turns(&fake), 0);

    // Review sends the task back to editing: the held batch goes with the next turn.
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.interactive.as_mut().unwrap().finished_commit = None;
    store::save(group.id, &workflow).await.unwrap();
    assert_eq!(annotation::drain(&fake.host(), group.id).await.unwrap(), 1);
    assert_eq!(
        annotation::held(group.id).await.unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(turns(&fake), 1);
    let prompt = fake.prompts.lock().unwrap().last().cloned().unwrap();
    assert!(prompt.contains(NOTE), "{prompt}");
}

#[laravel::test(app = app)]
async fn annotator_late_arrival_is_held_until_the_pull_request_opens_then_corrects_it(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    first(&fake, group.id).await;
    // Approved and not yet published: the candidate is frozen for publication.
    super::park_tests::approved(&group).await;
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    workflow.review_approval_id = Some("approval-1".into());
    store::save(group.id, &workflow).await.unwrap();
    let frozen = workflow_json(group.id).await;

    let late = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert_eq!(
        (late.route, late.stage),
        (Route::Held, Some(Stage::Finishing))
    );
    let also = arrive(&fake, "batch-c", "Fix the contrast.", 0)
        .await
        .unwrap();
    assert_eq!(also.route, Route::Held);
    annotation::drain_all(&fake.host()).await.unwrap();
    assert_eq!(workflow_json(group.id).await, frozen);
    assert_eq!(corrections(group.id).await, Vec::new());

    // The pull request opens on the approved head: both batches go as one correction round on it.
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
        mergeable: Some(true),
        queued: false,
    });
    assert_eq!(
        annotation::stage(&tasks::find(group.id).await.unwrap())
            .await
            .unwrap(),
        Stage::PullRequestOpen
    );
    annotation::drain_all(&fake.host()).await.unwrap();
    assert_eq!(
        annotation::held(group.id).await.unwrap(),
        Vec::<String>::new()
    );
    let rounds = corrections(group.id).await;
    assert_eq!(rounds.len(), 1, "{rounds:?}");
    assert_eq!(Some(rounds[0].0.clone()), delivery_of(LATE).await);
    assert_eq!(delivery_of("batch-c").await, delivery_of(LATE).await);
    assert!(rounds[0].1.contains(NOTE), "{}", rounds[0].1);
    assert!(rounds[0].1.contains("Fix the contrast."), "{}", rounds[0].1);
    // The round revoked the approval: a fix-up after the approved head runs now.
    assert!(held_approval(group.id).await.unwrap().is_none());

    // A batch that arrives during the round waits for its approval, then for the open pull request again.
    let during = arrive(&fake, "batch-d", "One more.", 0).await.unwrap();
    assert_eq!(during.route, Route::Held);
    assert_eq!(corrections(group.id).await.len(), 1);
    assert_eq!(owner().await, Some(group.id));
}

#[laravel::test(app = app)]
async fn annotator_late_arrival_held_through_a_merge_reaches_the_fresh_task(_app: Application) {
    use orbit_extension::task_pull_requests::TaskPullRequests as _;

    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    first(&fake, group.id).await;
    let held = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert_eq!(held.task, group.id);
    crate::merged::PullRequests
        .merged(
            1,
            7,
            Some("main".into()),
            Some(commit(HEAD)),
            None,
            Utc::now(),
        )
        .await
        .unwrap();
    assert_eq!(owner().await, None);

    // The merge released the Project while LATE still waited for the correction checks (no approval was offered).
    assert_eq!(annotation::held(group.id).await.unwrap(), [LATE]);
    assert_eq!(annotation::drain(&fake.host(), group.id).await.unwrap(), 0);

    // The next batch's fresh task takes LATE over as a late batch of its own.
    let fresh = new_task("backlog").await;
    let arrival = arrive(&fake, "batch-e", "Fix the menu.", fresh)
        .await
        .unwrap();
    assert_eq!((arrival.task, arrival.route), (fresh, Route::Created));
    assert_eq!(arrival.carried, [LATE]);
    assert_eq!(owner().await, Some(fresh));
    assert_eq!(annotation::held(fresh).await.unwrap(), [LATE]);
    assert_eq!(
        annotation::held(group.id).await.unwrap(),
        Vec::<String>::new()
    );
    // LATE sent again answers the task that holds it now, and creates nothing.
    let replay = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert!(replay.replayed);
    assert_eq!((replay.task, replay.route), (fresh, Route::Held));
}

#[laravel::test(app = app)]
async fn annotator_late_arrival_held_through_a_cancel_reaches_the_next_task(_app: Application) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    first(&fake, group.id).await;
    // The task is at work: LATE is held.
    let late = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert_eq!(
        (late.route, late.stage),
        (Route::Held, Some(Stage::Finishing))
    );
    // task:cancel gives the Project back before the Instance is removed; the removal still fails.
    *fake.destroy_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "node.unavailable",
        "Node dev is offline.",
    ));
    lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        crate::teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(owner().await, None);
    assert!(tasks::find(group.id).await.unwrap().ended_at.is_none());
    // The cancelling task sends nothing more, however long its teardown takes.
    annotation::drain_all(&fake.host()).await.unwrap();
    assert_eq!(annotation::held(group.id).await.unwrap(), [LATE]);

    // The next batch's task takes LATE over; it goes by that task's stage, pending for now.
    let fresh = new_task("backlog").await;
    let arrival = arrive(&fake, "batch-c", "Fix the menu.", fresh)
        .await
        .unwrap();
    assert_eq!((arrival.task, arrival.route), (fresh, Route::Created));
    assert_eq!(arrival.carried, [LATE]);
    assert_eq!(owner().await, Some(fresh));
    assert_eq!(annotation::held(fresh).await.unwrap(), [LATE]);
    assert_eq!(
        annotation::held(group.id).await.unwrap(),
        Vec::<String>::new()
    );
}

#[laravel::test(app = app)]
async fn annotator_late_arrival_held_by_an_ended_task_sent_again_starts_the_next_task(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    first(&fake, group.id).await;
    let late = arrive(&fake, LATE, NOTE, 0).await.unwrap();
    assert_eq!(late.route, Route::Held);
    tasks_store::end(group.id, TaskStatus::Cancelled, Utc::now())
        .await
        .unwrap();
    assert_eq!(owner().await, None);

    // No other batch came: LATE sent again creates the next task itself, as that task's own batch.
    let fresh = new_task("backlog").await;
    let arrival = arrive(&fake, LATE, NOTE, fresh).await.unwrap();
    assert_eq!(
        arrival,
        Arrival {
            task: fresh,
            route: Route::Created,
            stage: None,
            replayed: false,
            carried: Vec::new(),
        }
    );
    assert_eq!(owner().await, Some(fresh));
    assert_eq!(annotation::held(fresh).await.unwrap(), Vec::<String>::new());
    // Its other text is still refused.
    let refused = arrive(&fake, LATE, "Other text.", 0).await.unwrap_err();
    assert_eq!(refused.code, "tasks.idempotency_conflict");
}

#[laravel::test(app = app)]
async fn annotator_late_arrival_after_a_cut_off_cancel_releases_and_starts_afresh(
    _app: Application,
) {
    let group = task_with_instance().await;
    let fake = fake("awake").await;
    first(&fake, group.id).await;
    // The task was cancelled, yet its reservation stayed (an end a crash cut off before its release).
    tasks_store::sql("UPDATE tasks SET status = 'cancelled', ended_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    assert_eq!(owner().await, Some(group.id));

    let fresh = new_task("backlog").await;
    let arrival = arrive(&fake, LATE, NOTE, fresh).await.unwrap();
    assert_eq!(
        arrival,
        Arrival {
            task: fresh,
            route: Route::Created,
            stage: None,
            replayed: false,
            carried: Vec::new(),
        }
    );
    assert_eq!(owner().await, Some(fresh));
    assert_eq!(
        annotation::held(group.id).await.unwrap(),
        Vec::<String>::new()
    );
}
