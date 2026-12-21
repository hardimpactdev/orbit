//! Admission when the base branch has no GitHub merge queue (`task/publish-and-merge`): the queue read says so before any
//! `tasks.pr_merge` starts or any enqueue reaches GitHub, and admission resumes once GitHub enables the queue.

use super::reconcile::{auto_merge_project, owner, standalone, tick};
use super::webhook::{accepted, admission_refusal, operations};
use super::*;

const UNAVAILABLE: &str = "tasks.pr_merge.merge_queue_unavailable";

fn enqueues(github: &MockGitHub) -> Vec<u64> {
    github.lock().unwrap().enqueues.clone()
}

#[tokio::test]
async fn a_task_pull_request_waits_without_operations_until_github_enables_the_merge_queue() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let project = auto_merge_project(&s).await;
        let (task, _) = task(project, BRANCH, SERVING_NODE).await;
        publication(task, 61, HEAD).await;
        {
            let mut github = github.lock().unwrap();
            github.pulls.insert(61, pull_json(61, BRANCH));
            github.no_merge_queue = true;
        }

        // Every tick records the same refusal and starts nothing.
        for _ in 0..2 {
            tick().await;
            assert_eq!(admission_refusal(&s, task).await, UNAVAILABLE);
            assert!(operations("tasks.pr_merge").await.is_empty());
            assert!(enqueues(&github).is_empty());
        }

        github.lock().unwrap().no_merge_queue = false;
        tick().await;
        let op = operations("tasks.pr_merge").await.pop().unwrap();
        assert_eq!(
            settled(&app, op.id, task).await.status,
            db::Status::Succeeded
        );
        assert_eq!(github.lock().unwrap().queued, [61]);
        assert_eq!(enqueues(&github), [61]);
        assert_eq!(admission_refusal(&s, task).await, Value::Null);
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

        github.lock().unwrap().no_merge_queue = false;
        accepted(&s, "pull_request", &opened, "scheduled").await;
        assert_eq!(github.lock().unwrap().queued, [70]);
    })
    .await;
}

#[tokio::test]
async fn tasks_pr_merge_refuses_a_base_branch_without_a_merge_queue_before_enqueuing() {
    let github = MockGitHub::default();
    github.lock().unwrap().no_merge_queue = true;
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        let queue = app.resolve::<dyn TaskMergeQueue>().await;
        let project = auto_merge_project(&s).await;
        let (task, _) = task(project, BRANCH, SERVING_NODE).await;

        let op = run(&app, &*queue, task, 42).await;
        assert_eq!(op.status, db::Status::Failed);
        assert_eq!(op.error_code.as_deref(), Some(UNAVAILABLE));
        assert!(enqueues(&github).is_empty());

        github.lock().unwrap().no_merge_queue = false;
        let op = run(&app, &*queue, task, 42).await;
        assert_eq!(op.status, db::Status::Succeeded);
        assert_eq!(enqueues(&github), [42]);
    })
    .await;
}
