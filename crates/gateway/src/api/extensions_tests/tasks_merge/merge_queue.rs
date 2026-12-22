//! Task admission with and without a merge queue on the base branch.

use super::reconcile::{auto_merge_project, owner, standalone, tick};
use super::webhook::{accepted, admission_refusal, operations};
use super::*;

const REFUSED: &str = "tasks.pr_merge.direct_merge_refused";

fn enqueues(github: &MockGitHub) -> Vec<u64> {
    github.lock().unwrap().enqueues.clone()
}

fn merges(github: &MockGitHub) -> Vec<(u64, String)> {
    github.lock().unwrap().merges.clone()
}

async fn published(s: &TestState, github: &MockGitHub) -> i64 {
    let project = auto_merge_project(s).await;
    let (task, _) = task(project, BRANCH, SERVING_NODE).await;
    publication(task, 61, HEAD).await;
    let mut pull = pull_json(61, BRANCH);
    pull["mergeable"] = json!(true);
    let mut github = github.lock().unwrap();
    github.pulls.insert(61, pull);
    github.no_merge_queue = true;
    task
}

async fn tick_operation(app: &Application, task: i64) -> db::Operation {
    let before = operations("tasks.pr_merge").await;
    tick().await;
    let after = operations("tasks.pr_merge").await;
    assert_eq!(after.len(), before.len() + 1);
    let op = after
        .iter()
        .find(|op| !before.iter().any(|old| old.id == op.id))
        .unwrap();
    settled(app, op.id, task).await
}

#[tokio::test]
async fn an_available_queue_enqueues_once_and_never_merges_directly() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().no_merge_queue = false;
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        tick().await;
        assert_eq!(operations("tasks.pr_merge").await.len(), 1);
        assert_eq!(enqueues(&github), [61]);
        assert!(merges(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn without_a_queue_unknown_mergeability_waits_then_merges_the_reviewed_head_once() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = Value::Null;
        for _ in 0..2 {
            tick().await;
            assert_eq!(admission_refusal(&s, task).await, Value::Null);
            assert!(operations("tasks.pr_merge").await.is_empty());
            assert!(merges(&github).is_empty());
        }
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        assert!(enqueues(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn retargeting_a_reviewed_head_to_release_blocks_automatic_and_manual_direct_merge() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().pulls.get_mut(&61).unwrap()["base"]["ref"] = json!("release");

        tick().await;
        assert!(operations("tasks.pr_merge").await.is_empty());
        assert_eq!(
            admission_refusal(&s, task).await,
            "tasks.pr_merge.outside_task"
        );
        assert!(merges(&github).is_empty());

        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let op = run(&app, &*queue, task, 61).await;
        assert_eq!(
            op.error_code.as_deref(),
            Some("tasks.pr_merge.outside_task")
        );
        assert!(merges(&github).is_empty());
        assert!(enqueues(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn without_a_queue_red_ci_conflicts_and_unreviewed_pushes_never_merge() {
    for (red, mergeable, head) in [
        (true, true, HEAD),
        (false, false, HEAD),
        (false, true, MOVED),
    ] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let s = state(&app).await;
            published(&s, &github).await;
            {
                let mut github = github.lock().unwrap();
                github.failing_ci = red;
                github.moved_green = true;
                let pull = github.pulls.get_mut(&61).unwrap();
                pull["mergeable"] = json!(mergeable);
                pull["head"]["sha"] = json!(head);
            }
            tick().await;
            assert!(operations("tasks.pr_merge").await.is_empty());
            assert!(merges(&github).is_empty());
            assert!(enqueues(&github).is_empty());
        })
        .await;
    }
}

#[tokio::test]
async fn without_a_queue_dependency_merge_squashes_only_the_first_ready_pull_request() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let tasks = group(&s, &github, None).await.map(|(task, _)| task);
        register(&app, &tasks).await.unwrap();
        {
            let mut github = github.lock().unwrap();
            github.no_merge_queue = true;
            for pull in github.pulls.values_mut() {
                pull["mergeable"] = json!(true);
            }
        }
        assert!(advance(&app, tasks[1]).await.is_none());
        let op = advance(&app, tasks[0]).await.unwrap();
        assert_eq!(op.status, db::Status::Succeeded);
        assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        assert!(enqueues(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_405_holds_only_the_refused_head_across_ticks() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        github.lock().unwrap().merge_status = StatusCode::METHOD_NOT_ALLOWED;
        let op = tick_operation(&app, task).await;
        assert_eq!(op.error_code.as_deref(), Some(REFUSED));
        github.lock().unwrap().merge_status = StatusCode::OK;
        for _ in 0..2 {
            tick().await;
            assert_eq!(admission_refusal(&s, task).await, REFUSED);
            assert_eq!(operations("tasks.pr_merge").await.len(), 1);
            assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        }
        approve(task, MOVED).await;
        publication(task, 61, MOVED).await;
        {
            let mut github = github.lock().unwrap();
            github.moved_green = true;
            github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(MOVED);
        }
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
        assert_eq!(
            merges(&github),
            [(61, HEAD.to_owned()), (61, MOVED.to_owned())]
        );
    })
    .await;
}

#[tokio::test]
async fn a_409_or_server_error_records_no_refusal_and_leaves_no_hold() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        for status in [StatusCode::CONFLICT, StatusCode::BAD_GATEWAY] {
            github.lock().unwrap().merge_status = status;
            let op = tick_operation(&app, task).await;
            assert_eq!(op.error_code.as_deref(), Some("tasks.pr_merge.github"));
            assert_eq!(admission_refusal(&s, task).await, Value::Null);
        }
        github.lock().unwrap().merge_status = StatusCode::OK;
        assert_eq!(
            tick_operation(&app, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(
            merges(&github),
            [
                (61, HEAD.to_owned()),
                (61, HEAD.to_owned()),
                (61, HEAD.to_owned())
            ]
        );
    })
    .await;
}

#[tokio::test]
async fn a_standalone_pull_request_is_left_alone_until_github_enables_the_merge_queue() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        auto_merge_project(&s).await;
        {
            let mut github = github.lock().unwrap();
            github.pulls.insert(70, standalone(70, owner()));
            github.no_merge_queue = true;
        }
        let opened =
            json!({"action": "opened", "pull_request": {"number": 70, "head": {"sha": HEAD}}});
        accepted(&s, "pull_request", &opened, "ignored").await;
        tick().await;
        assert!(enqueues(&github).is_empty());
        assert!(merges(&github).is_empty());

        github.lock().unwrap().no_merge_queue = false;
        accepted(&s, "pull_request", &opened, "scheduled").await;
        assert_eq!(github.lock().unwrap().queued, [70]);
    })
    .await;
}

#[tokio::test]
async fn manual_pr_merge_squashes_the_reviewed_head_without_a_queue() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let op = run(&app, &*queue, task, 61).await;
        assert_eq!(op.status, db::Status::Succeeded);
        assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        assert!(enqueues(&github).is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_manual_405_holds_the_head_on_the_next_manual_attempt() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let task = published(&s, &github).await;
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        github.lock().unwrap().merge_status = StatusCode::METHOD_NOT_ALLOWED;
        for _ in 0..2 {
            let op = run(&app, &*queue, task, 61).await;
            assert_eq!(op.error_code.as_deref(), Some(REFUSED));
            github.lock().unwrap().merge_status = StatusCode::OK;
            assert_eq!(merges(&github), [(61, HEAD.to_owned())]);
        }
    })
    .await;
}
