//! Post-merge deployment verification (`crate::merged`, `task/publish-and-merge`) against the wake tests' fake Host,
//! whose GitHub answers only the commit pairs a test lists:
//! - a verified release containing the merge commit, exactly or as a descendant, records `deployed_at` once;
//! - a failed release blames only merges it brought over its baseline, and keeps `deployed_at` empty;
//! - a rollback off the merge commit clears `deployed_at`, a later verified release verifies it again, and an older
//!   release replayed after it changes nothing;
//! - a compare GitHub could not answer changes nothing;
//! - a merge into another branch, or without a full merge commit, records no merge commit;
//! - a Project on the Gateway's release repository follows Gateway releases only, any other its live Instance only;
//! - Gateway start and a delayed merge webhook apply releases that already settled.

use std::sync::atomic::Ordering;

use orbit_extension::{
    DeploymentOutcome, DeploymentSettled, DeploymentSource, task_pull_requests::TaskPullRequests,
};

use super::*;

const MERGE: &str = "1111111111111111111111111111111111111111";
const OLDER: &str = "2222222222222222222222222222222222222222";
const RELEASE: &str = "3333333333333333333333333333333333333333";
const BASELINE: &str = "4444444444444444444444444444444444444444";
const LATER: &str = "5555555555555555555555555555555555555555";

fn event(
    source: DeploymentSource,
    release_id: &str,
    outcome: DeploymentOutcome,
    target: Option<&str>,
    displaced: Option<&str>,
) -> DeploymentSettled {
    DeploymentSettled {
        source,
        project_id: (source == DeploymentSource::InstanceDeploy).then_some(1),
        release_id: release_id.to_owned(),
        outcome,
        target_commit: target.map(str::to_owned),
        displaced_commit: displaced.map(str::to_owned),
        settled_at: Utc::now(),
    }
}

fn deploy(
    release_id: &str,
    outcome: DeploymentOutcome,
    target: Option<&str>,
    displaced: Option<&str>,
) -> DeploymentSettled {
    event(
        DeploymentSource::InstanceDeploy,
        release_id,
        outcome,
        target,
        displaced,
    )
}

fn knows(fake: &Fake, pairs: &[(&str, &str, bool)]) {
    let mut ancestry = fake.ancestry.lock().unwrap();
    for (ancestor, descendant, answer) in pairs {
        ancestry.insert(((*ancestor).to_owned(), (*descendant).to_owned()), *answer);
    }
}

/// A top-level task in Project 1 whose pull request merged at `merge_commit_sha`.
async fn merged_task(merge_commit_sha: Option<&str>) -> i64 {
    tasks_store::sql(
        "INSERT OR IGNORE INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let id = tasks_store::insert(
        &tasks_store::New {
            project_id: 1,
            parent: None,
            title: "Work",
            brief: "Fix checkout",
            status: "completed",
            deliverables: None,
            issue: None,
            pr_mode: Some(publish::Mode::PrWhenDone),
            runner: None,
            mode: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    tasks_store::sql("UPDATE tasks SET merged_at = ?2, merge_commit_sha = ?3 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .bind(tasks_store::ts(Utc::now() - TimeDelta::minutes(5)))
        .bind(merge_commit_sha)
        .statement()
        .await
        .unwrap();
    id
}

async fn deploy_state(task: i64) -> tasks_store::Deploy {
    tasks::find(task).await.unwrap().deploy
}

async fn settle(host: &Arc<dyn Host>, event: &DeploymentSettled) {
    crate::merged::deployment_settled(&**host, event)
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn a_verified_release_containing_the_merge_records_it_deployed_once(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let exact = merged_task(Some(MERGE)).await;
    let descendant = merged_task(Some(OLDER)).await;
    knows(&fake, &[(OLDER, MERGE, true)]);

    let first = deploy(
        "deployment:7",
        DeploymentOutcome::Verified,
        Some(MERGE),
        None,
    );
    settle(&host, &first).await;

    for task in [exact, descendant] {
        let state = deploy_state(task).await;
        assert_eq!(
            state.deployed_at.map(|t| t.timestamp_millis()),
            Some(first.settled_at.timestamp_millis())
        );
        assert_eq!(state.commit.as_deref(), Some(MERGE));
        assert_eq!(state.release_id.as_deref(), Some("deployment:7"));
        assert_eq!(state.outcome.as_deref(), Some("verified"));
    }
    // The exact match needs no GitHub compare.
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), 1);

    // A later release keeps the first verification.
    knows(&fake, &[(MERGE, LATER, true), (OLDER, LATER, true)]);
    settle(
        &host,
        &deploy(
            "deployment:8",
            DeploymentOutcome::Verified,
            Some(LATER),
            None,
        ),
    )
    .await;
    let state = deploy_state(exact).await;
    assert_eq!(state.release_id.as_deref(), Some("deployment:7"));
    assert_eq!(state.commit.as_deref(), Some(MERGE));
}

#[laravel::test(app = app)]
async fn a_failed_release_blames_only_the_merges_it_brought(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let new = merged_task(Some(MERGE)).await;
    let serving = merged_task(Some(OLDER)).await;
    knows(
        &fake,
        &[
            (MERGE, RELEASE, true),
            (MERGE, BASELINE, false),
            (OLDER, RELEASE, true),
            (OLDER, BASELINE, true),
        ],
    );

    settle(
        &host,
        &deploy(
            "deployment:9",
            DeploymentOutcome::Failed,
            Some(RELEASE),
            Some(BASELINE),
        ),
    )
    .await;

    let state = deploy_state(new).await;
    assert_eq!(state.deployed_at, None);
    assert_eq!(state.outcome.as_deref(), Some("failed"));
    assert_eq!(state.commit.as_deref(), Some(RELEASE));
    assert_eq!(state.release_id.as_deref(), Some("deployment:9"));
    assert_eq!(
        deploy_state(serving).await,
        tasks_store::Deploy {
            merge_commit_sha: Some(OLDER.into()),
            ..Default::default()
        }
    );

    // A first release, with nothing serving before it, blames every merge it carried.
    settle(
        &host,
        &deploy(
            "deployment:10",
            DeploymentOutcome::Failed,
            Some(RELEASE),
            None,
        ),
    )
    .await;
    assert_eq!(
        deploy_state(serving).await.outcome.as_deref(),
        Some("failed")
    );
}

#[laravel::test(app = app)]
async fn a_rollback_clears_the_deploy_and_a_later_release_verifies_it_again(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.release_projects.lock().unwrap() = vec![1];
    let task = merged_task(Some(MERGE)).await;
    let unaffected = merged_task(Some(OLDER)).await;
    knows(
        &fake,
        &[
            (OLDER, RELEASE, true),
            (MERGE, RELEASE, true),
            (MERGE, BASELINE, false),
            (OLDER, BASELINE, true),
            (MERGE, LATER, true),
        ],
    );
    let gateway = |id: &str, outcome, target, displaced| {
        event(
            DeploymentSource::GatewayRelease,
            id,
            outcome,
            Some(target),
            Some(displaced),
        )
    };
    let verified = gateway(
        "gateway_release:1",
        DeploymentOutcome::Verified,
        RELEASE,
        BASELINE,
    );
    settle(&host, &verified).await;
    assert_eq!(
        deploy_state(task).await.outcome.as_deref(),
        Some("verified")
    );

    // `gateway.release` switched back from RELEASE to BASELINE (or a rollback to BASELINE).
    let rollback = DeploymentSettled {
        settled_at: Utc::now() + TimeDelta::seconds(1),
        ..gateway(
            "gateway_release:2",
            DeploymentOutcome::RolledBack,
            BASELINE,
            RELEASE,
        )
    };
    settle(&host, &rollback).await;
    let state = deploy_state(task).await;
    assert_eq!(state.deployed_at, None);
    assert_eq!(state.outcome.as_deref(), Some("rolled_back"));
    assert_eq!(state.commit.as_deref(), Some(RELEASE));
    assert_eq!(state.release_id.as_deref(), Some("gateway_release:2"));
    // A merge the restored release still holds stays deployed.
    assert_eq!(
        deploy_state(unaffected).await.outcome.as_deref(),
        Some("verified")
    );

    // Replayed at Gateway start, the older verified release does not undo the rollback.
    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    *fake.settled_deployments.lock().unwrap() = vec![verified.clone(), rollback.clone()];
    crate::merged::reconcile_deployments(&*host).await.unwrap();
    let replayed = deploy_state(task).await;
    assert_eq!(replayed.outcome.as_deref(), Some("rolled_back"));
    assert_eq!(replayed.release_id.as_deref(), Some("gateway_release:2"));
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), reads + 2);

    settle(
        &host,
        &DeploymentSettled {
            settled_at: Utc::now() + TimeDelta::seconds(2),
            ..gateway(
                "gateway_release:3",
                DeploymentOutcome::Verified,
                LATER,
                BASELINE,
            )
        },
    )
    .await;
    let state = deploy_state(task).await;
    assert!(state.deployed_at.is_some());
    assert_eq!(state.outcome.as_deref(), Some("verified"));
    assert_eq!(state.commit.as_deref(), Some(LATER));
}

#[laravel::test(app = app)]
async fn a_compare_github_could_not_answer_changes_nothing(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let task = merged_task(Some(MERGE)).await;
    let before = deploy_state(task).await;

    for outcome in [
        DeploymentOutcome::Verified,
        DeploymentOutcome::Failed,
        DeploymentOutcome::RolledBack,
    ] {
        settle(
            &host,
            &deploy("deployment:3", outcome, Some(RELEASE), Some(LATER)),
        )
        .await;
    }
    assert_eq!(deploy_state(task).await, before);
    assert!(fake.ancestry_reads.load(Ordering::SeqCst) >= 3);
}

#[laravel::test(app = app)]
async fn a_task_merged_without_a_merge_commit_is_never_verified(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let task = merged_task(None).await;
    settle(
        &host,
        &deploy(
            "deployment:4",
            DeploymentOutcome::Verified,
            Some(MERGE),
            None,
        ),
    )
    .await;
    assert_eq!(deploy_state(task).await, tasks_store::Deploy::default());
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), 0);
}

#[laravel::test(app = app)]
async fn the_release_project_follows_gateway_releases_and_others_their_live_instance(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    let task = merged_task(Some(MERGE)).await;

    // Orbit's own Project: its default Instance deploying the merge is not the live Gateway.
    *fake.release_projects.lock().unwrap() = vec![1];
    settle(
        &host,
        &deploy(
            "deployment:5",
            DeploymentOutcome::Verified,
            Some(MERGE),
            None,
        ),
    )
    .await;
    assert_eq!(deploy_state(task).await.deployed_at, None);
    let release = event(
        DeploymentSource::GatewayRelease,
        "gateway_release:5",
        DeploymentOutcome::Verified,
        Some(MERGE),
        Some(BASELINE),
    );
    settle(&host, &release).await;
    assert_eq!(
        deploy_state(task).await.release_id.as_deref(),
        Some("gateway_release:5")
    );

    // Any other Project: a Gateway release is not its release; its live Instance is.
    let other = merged_task(Some(MERGE)).await;
    fake.release_projects.lock().unwrap().clear();
    settle(
        &host,
        &DeploymentSettled {
            release_id: "gateway_release:6".into(),
            ..release
        },
    )
    .await;
    assert_eq!(deploy_state(other).await.deployed_at, None);
    settle(
        &host,
        &deploy(
            "deployment:6",
            DeploymentOutcome::Verified,
            Some(MERGE),
            None,
        ),
    )
    .await;
    assert_eq!(
        deploy_state(other).await.release_id.as_deref(),
        Some("deployment:6")
    );
}

#[laravel::test(app = app)]
async fn gateway_start_verifies_a_merge_the_release_that_booted_it_carried(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.release_projects.lock().unwrap() = vec![1];
    let task = merged_task(Some(MERGE)).await;
    knows(&fake, &[(MERGE, RELEASE, true)]);
    *fake.settled_deployments.lock().unwrap() = vec![event(
        DeploymentSource::GatewayRelease,
        "gateway_release:11",
        DeploymentOutcome::Verified,
        Some(RELEASE),
        Some(BASELINE),
    )];

    crate::merged::reconcile_deployments(&*host).await.unwrap();

    let state = deploy_state(task).await;
    assert!(state.deployed_at.is_some());
    assert_eq!(state.release_id.as_deref(), Some("gateway_release:11"));
}

/// A running task that published pull request 7 at [`HEAD`]: a merge at another head holds it instead of ending it, so
/// it stays open across repeated deliveries.
async fn running_publication() -> Row {
    let group = task_with_instance().await;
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

/// Delivers the merge of `group`'s pull request 7 into `base`, at a head other than its publication, through the Tasks
/// extension's own handler.
async fn deliver(group: &Row, base: &str, merge_commit_sha: Option<&str>) {
    crate::merged::PullRequests
        .merged(
            group.project_id,
            7,
            Some(base.to_owned()),
            Some(commit(BASELINE)),
            merge_commit_sha.map(str::to_owned),
            Utc::now(),
        )
        .await
        .unwrap();
}

/// Waits until `done` holds for task `task`, or fails after a while.
async fn until_task(task: i64, done: impl Fn(&Row) -> bool) {
    for _ in 0..600 {
        if done(&tasks::find(task).await.unwrap()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("task {task} did not get there");
}

#[laravel::test(app = app)]
async fn only_a_full_merge_commit_into_the_default_branch_is_recorded(_app: Application) {
    fake("awake").await;
    let group = running_publication().await;

    // Retargeted to another branch: nothing is recorded.
    deliver(&group, "release", Some(MERGE)).await;
    let task = tasks::find(group.id).await.unwrap();
    assert_eq!(task.merged_at, None);
    assert_eq!(task.deploy.merge_commit_sha, None);

    // Not a full commit: the merge records, its commit does not; the head never stands in for it.
    deliver(&group, "main", Some("abc123")).await;
    let task = tasks::find(group.id).await.unwrap();
    assert!(task.merged_at.is_some());
    assert_eq!(task.deploy.merge_commit_sha, None);

    // A repeated delivery that names it fills it in, normalized.
    let upper = "ABCDEF0123456789ABCDEF0123456789ABCDEF01";
    deliver(&group, "main", Some(upper)).await;
    assert_eq!(
        tasks::find(group.id).await.unwrap().deploy.merge_commit_sha,
        Some(upper.to_ascii_lowercase())
    );
    until_task(group.id, |task| {
        attention(task) == Some(AttentionReason::PullRequestMerged)
    })
    .await;
}

#[laravel::test(app = app)]
async fn a_merge_webhook_after_its_release_settled_is_verified(_app: Application) {
    let fake = fake("awake").await;
    let group = running_publication().await;
    knows(&fake, &[(MERGE, RELEASE, true)]);
    *fake.settled_deployments.lock().unwrap() = vec![deploy(
        "deployment:12",
        DeploymentOutcome::Verified,
        Some(RELEASE),
        None,
    )];

    deliver(&group, "main", Some(MERGE)).await;

    until_task(group.id, |task| task.deploy.deployed_at.is_some()).await;
    let state = deploy_state(group.id).await;
    assert_eq!(state.merge_commit_sha.as_deref(), Some(MERGE));
    assert_eq!(state.release_id.as_deref(), Some("deployment:12"));
    assert_eq!(state.outcome.as_deref(), Some("verified"));
    until_task(group.id, |task| {
        attention(task) == Some(AttentionReason::PullRequestMerged)
    })
    .await;
}
