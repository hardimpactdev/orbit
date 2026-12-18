//! A signed event that finds GitHub's mergeability unknown checks again in the background a bounded number of times
//! (`task/resolve-conflicts`), while `task:resolve-conflicts` answers the refusal to its caller and checks nothing
//! again. The checks run against the wake tests' fake Host and merge queue, with no real delays.

use std::time::Duration;

use orbit_extension::task_merge::{ConflictCheck, LivePullRequest};

use super::{park_tests::approved, *};
use crate::conflict;

const NO_DELAYS: &[Duration] = &[Duration::ZERO; 3];
/// A target commit older than `BASE`, the target's tip.
const OLD: &str = "0123456789abcdef0123456789abcdef01234569";

/// A published, approved task whose implementer delivered `HEAD`: only GitHub's answer decides a conflict round.
async fn published_for_a_round() -> Row {
    let group = task_with_instance().await;
    approved(&group).await;
    let implementer = store::agent_for(
        group.id,
        group.id,
        Role::Implementer,
        Role::Implementer.scope(TaskOrchestration::default()),
    )
    .await
    .unwrap();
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
        "verification_summary": "Ready.",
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
    group
}

/// The task's pull request as GitHub answers it, with `mergeable` computed against `base`.
fn live(mergeable: Option<bool>, base: &str) -> LivePullRequest {
    LivePullRequest {
        number: 7,
        head: commit(HEAD),
        head_branch: NAME.into(),
        base: commit(base),
        base_branch: "main".into(),
        base_tip: commit(BASE),
        open: true,
        draft: false,
        mergeable,
        queued: false,
    }
}

/// GitHub answers `answers` in order, then `rest` on every later read.
async fn github(answers: Vec<LivePullRequest>, rest: LivePullRequest) -> Arc<MergeQueue> {
    let queue = laravel::container::resolve::<MergeQueue>().await.unwrap();
    *queue.reads.lock().unwrap() = 0;
    *queue.answers.lock().unwrap() = answers.into();
    *queue.live.lock().unwrap() = Some(rest);
    queue.into()
}

fn reads(queue: &MergeQueue) -> usize {
    *queue.reads.lock().unwrap()
}

async fn rounds(task: i64) -> i64 {
    tasks_store::sql("SELECT COUNT(*) FROM task_conflict_rounds WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap_or(0)
}

/// Runs the event with no delays: answers the event's own answer and how many checks its re-check ran.
async fn event(fake: &Arc<Fake>, task: i64) -> (ConflictCheck, Option<usize>) {
    let (check, recheck) = conflict::rechecked(fake.host(), task, 7, NO_DELAYS)
        .await
        .unwrap();
    let attempts = match recheck {
        Some(recheck) => Some(recheck.await.unwrap()),
        None => None,
    };
    (check, attempts)
}

#[laravel::test(app = app)]
async fn an_event_that_finds_mergeability_unknown_starts_the_round_once_github_reports_the_conflict(
    _app: Application,
) {
    let group = published_for_a_round().await;
    let fake = fake("awake").await;
    // GitHub answers `null`, then a clean answer for a base older than the target's tip, then the conflict.
    let queue = github(
        vec![live(None, BASE), live(Some(true), OLD)],
        live(Some(false), BASE),
    )
    .await;

    let (check, recheck) = conflict::rechecked(fake.host(), group.id, 7, NO_DELAYS)
        .await
        .unwrap();
    // The event answers at once, having started nothing.
    assert_eq!(check, ConflictCheck::None);
    assert_eq!(rounds(group.id).await, 0);

    assert_eq!(recheck.expect("a re-check").await.unwrap(), 3);
    assert_eq!(reads(&queue), 3);
    assert_eq!(rounds(group.id).await, 1);
}

#[laravel::test(app = app)]
async fn a_mergeability_that_stays_unknown_ends_after_three_more_checks(_app: Application) {
    let group = published_for_a_round().await;
    let fake = fake("awake").await;
    let queue = github(Vec::new(), live(None, BASE)).await;

    assert_eq!(event(&fake, group.id).await, (ConflictCheck::None, Some(4)));
    assert_eq!(reads(&queue), 4);
    assert_eq!(rounds(group.id).await, 0);
}

#[laravel::test(app = app)]
async fn a_clean_answer_or_another_refusal_stops_the_recheck(_app: Application) {
    let group = published_for_a_round().await;
    let fake = fake("awake").await;
    let queue = github(vec![live(None, BASE)], live(Some(true), BASE)).await;
    assert_eq!(event(&fake, group.id).await, (ConflictCheck::None, Some(2)));
    assert_eq!(reads(&queue), 2);

    // The pull request's head moved: `tasks.publication_moved` is no unknown mergeability either.
    let mut moved = live(None, BASE);
    moved.head = commit(OLD);
    let queue = github(vec![live(None, BASE)], moved).await;
    assert_eq!(event(&fake, group.id).await, (ConflictCheck::None, Some(2)));
    assert_eq!(reads(&queue), 2);
    assert_eq!(rounds(group.id).await, 0);
}

#[laravel::test(app = app)]
async fn an_event_that_github_answers_at_once_starts_no_recheck(_app: Application) {
    let group = published_for_a_round().await;
    let fake = fake("awake").await;
    let queue = github(Vec::new(), live(Some(false), BASE)).await;

    assert_eq!(event(&fake, group.id).await, (ConflictCheck::Started, None));
    assert_eq!(reads(&queue), 1);
}

#[laravel::test(app = app)]
async fn resolve_conflicts_answers_unknown_mergeability_and_checks_nothing_again(
    _app: Application,
) {
    let group = published_for_a_round().await;
    let fake = fake("awake").await;
    let queue = github(Vec::new(), live(None, BASE)).await;

    let refused = conflict::request(fake.host(), group.id).await.unwrap_err();
    assert_eq!(refused.code, "tasks.mergeability_unknown", "{refused:?}");
    // `request` returns the refusal itself; only `event` starts a re-check, so nothing reads GitHub again.
    tokio::task::yield_now().await;
    assert_eq!(reads(&queue), 1);
    assert_eq!(rounds(group.id).await, 0);
}
