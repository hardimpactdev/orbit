//! Post-merge deployment verification (`crate::merged`, `task/publish-and-merge`) against the wake tests' fake Host,
//! whose GitHub answers only the commit pairs a test lists:
//! - a verified release containing the merge commit, exactly or as a descendant, records `deployed_at` once;
//! - a failed release blames only merges it brought over its baseline, and keeps `deployed_at` empty;
//! - a rollback off the merge commit clears `deployed_at`, a later verified release verifies it again, and an older
//!   release replayed after it changes nothing;
//! - a compare GitHub could not answer changes nothing;
//! - a merge into another branch, or without a full merge commit, records no merge commit;
//! - a Project on the Hub's release repository follows Hub releases only, any other its live Instance only;
//! - Hub start and a delayed merge webhook apply releases that already settled, a rollback after the latest
//!   verified release included;
//! - a release reads merged tasks of any age, page by page, and a rollback skips, without asking GitHub per task, a
//!   task whose verified release the restored commit holds;
//! - each merge counts once, with the time to the first production release that has it, and only when that is known.

use std::sync::atomic::Ordering;

use orbit_extension::{
    DeploymentOutcome, DeploymentSettled, DeploymentSource, ProductionRelease,
    task_pull_requests::TaskPullRequests,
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

/// A top-level task in Project 1 whose pull request merged at `merge_commit_sha`, at a time that GitHub gave.
async fn merged_task(merge_commit_sha: Option<&str>) -> i64 {
    let id = merged_at_commit(merge_commit_sha).await;
    tasks_store::sql("UPDATE tasks SET merge_time = merged_at WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    id
}

/// [`merged_task`] as the release before `merge_time` recorded it.
async fn merged_before(merge_commit_sha: &str) -> i64 {
    merged_at_commit(Some(merge_commit_sha)).await
}

async fn merged_at_commit(merge_commit_sha: Option<&str>) -> i64 {
    tasks_store::sql(
        "INSERT OR IGNORE INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let id = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: None,
            project_id: 1,
            title: "Work",
            brief: "Fix checkout",
            status: "completed",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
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
    *tasks::find(task).await.unwrap().deploy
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
    let hub = |id: &str, outcome, target, displaced| {
        event(
            DeploymentSource::HubRelease,
            id,
            outcome,
            Some(target),
            Some(displaced),
        )
    };
    let verified = hub(
        "hub_release:1",
        DeploymentOutcome::Verified,
        RELEASE,
        BASELINE,
    );
    settle(&host, &verified).await;
    assert_eq!(
        deploy_state(task).await.outcome.as_deref(),
        Some("verified")
    );

    // `hub.release` switched back from RELEASE to BASELINE (or a rollback to BASELINE).
    let rollback = DeploymentSettled {
        settled_at: Utc::now() + TimeDelta::seconds(1),
        ..hub(
            "hub_release:2",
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
    assert_eq!(state.release_id.as_deref(), Some("hub_release:2"));
    // A merge the restored release still holds stays deployed.
    assert_eq!(
        deploy_state(unaffected).await.outcome.as_deref(),
        Some("verified")
    );

    // Replayed at Hub start, the older verified release does not undo the rollback.
    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    *fake.settled_deployments.lock().unwrap() = vec![verified.clone(), rollback.clone()];
    crate::merged::reconcile_deployments(&*host).await.unwrap();
    let replayed = deploy_state(task).await;
    assert_eq!(replayed.outcome.as_deref(), Some("rolled_back"));
    assert_eq!(replayed.release_id.as_deref(), Some("hub_release:2"));
    // Only the merge the restored release still holds is asked about: its verified release against the restored
    // commit (GitHub cannot tell here), then its own commit against both.
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), reads + 3);

    settle(
        &host,
        &DeploymentSettled {
            settled_at: Utc::now() + TimeDelta::seconds(2),
            ..hub(
                "hub_release:3",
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
async fn the_release_project_follows_hub_releases_and_others_their_live_instance(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    let task = merged_task(Some(MERGE)).await;

    // Orbit's own Project: its default Instance deploying the merge is not the live Hub.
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
        DeploymentSource::HubRelease,
        "hub_release:5",
        DeploymentOutcome::Verified,
        Some(MERGE),
        Some(BASELINE),
    );
    settle(&host, &release).await;
    assert_eq!(
        deploy_state(task).await.release_id.as_deref(),
        Some("hub_release:5")
    );

    // Any other Project: a Hub release is not its release; its live Instance is.
    let other = merged_task(Some(MERGE)).await;
    fake.release_projects.lock().unwrap().clear();
    settle(
        &host,
        &DeploymentSettled {
            release_id: "hub_release:6".into(),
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
async fn hub_start_verifies_a_merge_the_release_that_booted_it_carried(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.release_projects.lock().unwrap() = vec![1];
    let task = merged_task(Some(MERGE)).await;
    knows(&fake, &[(MERGE, RELEASE, true)]);
    *fake.settled_deployments.lock().unwrap() = vec![event(
        DeploymentSource::HubRelease,
        "hub_release:11",
        DeploymentOutcome::Verified,
        Some(RELEASE),
        Some(BASELINE),
    )];

    crate::merged::reconcile_deployments(&*host).await.unwrap();

    let state = deploy_state(task).await;
    assert!(state.deployed_at.is_some());
    assert_eq!(state.release_id.as_deref(), Some("hub_release:11"));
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
    deliver_at(group, base, merge_commit_sha, Some(Utc::now())).await;
}

/// [`deliver`] with the time of the merge that the delivery gives, if any.
async fn deliver_at(
    group: &Row,
    base: &str,
    merge_commit_sha: Option<&str>,
    merged_at: Option<DateTime<Utc>>,
) {
    crate::merged::PullRequests
        .merged(
            group.project_id,
            7,
            Some(base.to_owned()),
            Some(commit(BASELINE)),
            merge_commit_sha.map(str::to_owned),
            merged_at,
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

async fn external_commit(task: i64) -> bool {
    tasks_store::sql("SELECT external_commit = 1 FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<bool>()
        .await
        .unwrap()
        .unwrap()
}

/// A backlog task of Project 1 that published pull request `number` at [`HEAD`], so its merge only records.
async fn backlog_publication(number: u64) -> i64 {
    let id = merged_task(None).await;
    tasks_store::sql(
        "UPDATE tasks SET status = 'backlog', merged_at = NULL, ended_at = NULL WHERE id = ?1",
    )
    .unwrap()
    .bind(id)
    .statement()
    .await
    .unwrap();
    tasks_store::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, ?3)",
    )
    .unwrap()
    .bind(id)
    .bind(
        json!({"number": number, "url": "https://github.com/acme/shop/pull/1", "commit": HEAD})
            .to_string(),
    )
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    id
}

async fn merge_at(number: u64, head: Option<&str>) {
    crate::merged::PullRequests
        .merged(
            1,
            number,
            Some("main".to_owned()),
            head.map(commit),
            None,
            Some(Utc::now()),
        )
        .await
        .unwrap();
}

#[laravel::test(app = app)]
async fn a_merged_head_orbit_never_produced_records_an_outside_commit(_app: Application) {
    fake("awake").await;
    let (published, delivered, pushed, unknown) = (
        backlog_publication(1).await,
        backlog_publication(2).await,
        backlog_publication(3).await,
        backlog_publication(4).await,
    );
    // An agent delivered `LATER` on the second task: Orbit produced it too.
    tasks_store::sql(
        "INSERT INTO task_agents (task_id, scope_id, role, scope, provider, model, effort, state, created_at)
         VALUES (?1, ?1, 'implementer', 'per_task_group', 'codex', 'm', 'high', 'done', ?2)",
    )
    .unwrap()
    .bind(delivered)
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    tasks_store::sql(
        "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         SELECT ?1, ?1, id, 'run', 'delivery', ?2, '{}', ?3 FROM task_agents WHERE task_id = ?1",
    )
    .unwrap()
    .bind(delivered)
    .bind(LATER)
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();

    merge_at(1, Some(HEAD)).await;
    merge_at(2, Some(LATER)).await;
    // A head no publication, delivery or conflict round recorded: someone pushed to the branch.
    merge_at(3, Some(BASELINE)).await;
    // A delivery without its head says nothing about who pushed it.
    merge_at(4, None).await;
    for (task, outside) in [
        (published, false),
        (delivered, false),
        (pushed, true),
        (unknown, false),
    ] {
        assert!(tasks::find(task).await.unwrap().merged_at.is_some());
        assert_eq!(external_commit(task).await, outside, "task {task}");
    }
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

/// Sets task `task` as a verified release `release_id` of `commit` left it, merged `age` ago.
async fn verified_long_ago(task: i64, age: TimeDelta, commit: &str, release_id: &str) {
    let at = Utc::now() - age;
    tasks_store::sql(
        "UPDATE tasks SET merged_at = ?2, merge_time = ?2, deployed_at = ?3, deploy_commit = ?4, deploy_release_id = ?5,
             deploy_outcome = 'verified'
         WHERE id = ?1",
    )
    .unwrap()
    .bind(task)
    .bind(tasks_store::ts(at))
    .bind(tasks_store::ts(at + TimeDelta::hours(1)))
    .bind(commit)
    .bind(release_id)
    .statement()
    .await
    .unwrap();
}

fn nth(n: u32) -> String {
    format!("{n:040x}")
}

/// `A` verified, `B` verified, `R` rolled `B` back to `A`, then `C` failed. A merge webhook that arrives after all four
/// replays them in order: the merge `B` brought ends `failed`, not `verified`, while one `A` already held stays verified.
#[laravel::test(app = app)]
async fn a_delayed_merge_replays_the_rollback_after_the_latest_verified_release(_app: Application) {
    let fake = fake("awake").await;
    let group = running_publication().await;
    let held = merged_task(Some(OLDER)).await;
    let (a, b, c) = (BASELINE, RELEASE, LATER);
    knows(
        &fake,
        &[
            (OLDER, b, true),
            (OLDER, a, true),
            (OLDER, c, true),
            (MERGE, b, true),
            (MERGE, a, false),
            (MERGE, c, true),
        ],
    );
    let at = |seconds| Utc::now() + TimeDelta::seconds(seconds);
    *fake.settled_deployments.lock().unwrap() = vec![
        DeploymentSettled {
            settled_at: at(1),
            ..deploy("deployment:2", DeploymentOutcome::Verified, Some(b), None)
        },
        DeploymentSettled {
            settled_at: at(2),
            ..deploy(
                "deployment:3",
                DeploymentOutcome::RolledBack,
                Some(a),
                Some(b),
            )
        },
        DeploymentSettled {
            settled_at: at(3),
            ..deploy("deployment:4", DeploymentOutcome::Failed, Some(c), Some(a))
        },
    ];

    deliver(&group, "main", Some(MERGE)).await;

    until_task(group.id, |task| {
        task.deploy.outcome.as_deref() == Some("failed")
    })
    .await;
    let brought = deploy_state(group.id).await;
    assert_eq!(brought.deployed_at, None);
    assert_eq!(brought.release_id.as_deref(), Some("deployment:4"));
    let kept = deploy_state(held).await;
    assert_eq!(kept.outcome.as_deref(), Some("verified"));
    assert_eq!(kept.release_id.as_deref(), Some("deployment:2"));
    assert!(kept.deployed_at.is_some());
    until_task(group.id, |task| {
        attention(task) == Some(AttentionReason::PullRequestMerged)
    })
    .await;
}

#[laravel::test(app = app)]
async fn a_release_reads_merges_of_any_age_page_by_page(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let (restored, bad, kept) = (BASELINE, RELEASE, LATER);

    // Five merges a release of `bad` verified, the oldest over a year ago: three pages of two.
    let mut served = Vec::new();
    for n in 1..=5 {
        let task = merged_task(Some(&nth(n))).await;
        verified_long_ago(
            task,
            TimeDelta::days(400 - i64::from(n)),
            bad,
            "deployment:1",
        )
        .await;
        knows(&fake, &[(&nth(n), bad, true), (&nth(n), restored, false)]);
        served.push(task);
    }
    // One verified at a commit the restored release holds, and one verified at the restored commit itself.
    let inside = merged_task(Some(&nth(6))).await;
    verified_long_ago(inside, TimeDelta::days(300), kept, "deployment:1").await;
    let at_restored = merged_task(Some(&nth(7))).await;
    verified_long_ago(at_restored, TimeDelta::days(200), restored, "deployment:1").await;
    knows(&fake, &[(bad, restored, false), (kept, restored, true)]);

    let rollback = deploy(
        "deployment:2",
        DeploymentOutcome::RolledBack,
        Some(restored),
        Some(bad),
    );
    crate::merged::settled_paged(&*host, &rollback, 2)
        .await
        .unwrap();

    for task in &served {
        let state = deploy_state(*task).await;
        assert_eq!(state.outcome.as_deref(), Some("rolled_back"), "task {task}");
        assert_eq!(state.deployed_at, None, "task {task}");
    }
    for task in [inside, at_restored] {
        assert_eq!(
            deploy_state(task).await.outcome.as_deref(),
            Some("verified")
        );
    }
    // `bad` against `restored` once, two compares per merge it removed, and `kept` against `restored` once.
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), 1 + 2 * 5 + 1);

    // A verified release of `bad` again verifies every one of them, across pages too.
    let verified = DeploymentSettled {
        settled_at: Utc::now() + TimeDelta::seconds(1),
        ..deploy("deployment:3", DeploymentOutcome::Verified, Some(bad), None)
    };
    crate::merged::settled_paged(&*host, &verified, 2)
        .await
        .unwrap();
    for task in &served {
        assert_eq!(
            deploy_state(*task).await.release_id.as_deref(),
            Some("deployment:3"),
            "task {task}"
        );
    }
}

/// Release IDs, not clocks, order releases. Verified release 2 stamped after rollback 3 is still undone by it, and
/// rollback 3 replayed with a stamp after verified release 4 does not undo release 4.
#[laravel::test(app = app)]
async fn clock_skew_never_reorders_a_rollback_and_a_verified_release(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let task = merged_task(Some(MERGE)).await;
    let (restored, bad) = (BASELINE, RELEASE);
    knows(
        &fake,
        &[
            (MERGE, bad, true),
            (MERGE, restored, false),
            (bad, restored, false),
            (MERGE, LATER, true),
        ],
    );
    let at = |seconds| Utc::now() + TimeDelta::seconds(seconds);

    settle(
        &host,
        &DeploymentSettled {
            settled_at: at(60),
            ..deploy("deployment:2", DeploymentOutcome::Verified, Some(bad), None)
        },
    )
    .await;
    assert_eq!(
        deploy_state(task).await.outcome.as_deref(),
        Some("verified")
    );
    let rollback = DeploymentSettled {
        settled_at: at(0),
        ..deploy(
            "deployment:3",
            DeploymentOutcome::RolledBack,
            Some(restored),
            Some(bad),
        )
    };
    settle(&host, &rollback).await;
    let state = deploy_state(task).await;
    assert_eq!(state.outcome.as_deref(), Some("rolled_back"));
    assert_eq!(state.deployed_at, None);
    assert_eq!(state.release_id.as_deref(), Some("deployment:3"));

    settle(
        &host,
        &DeploymentSettled {
            settled_at: at(-60),
            ..deploy(
                "deployment:4",
                DeploymentOutcome::Verified,
                Some(LATER),
                None,
            )
        },
    )
    .await;
    settle(
        &host,
        &DeploymentSettled {
            settled_at: at(120),
            ..rollback
        },
    )
    .await;
    let state = deploy_state(task).await;
    assert_eq!(state.outcome.as_deref(), Some("verified"));
    assert_eq!(state.release_id.as_deref(), Some("deployment:4"));
    assert!(state.deployed_at.is_some());
}

/// The serving Hub release, reported again at a later main commit that needed no build of its own, verifies the merges
/// up to that commit, and only those.
#[laravel::test(app = app)]
async fn a_hub_release_reported_at_a_later_commit_verifies_merges_without_a_build(
    _app: Application,
) {
    const HEAD: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const SERVING: &str = "ffffffffffffffffffffffffffffffffffffffff";
    let fake = fake("awake").await;
    let host = fake.host();
    let docs_only = merged_task(Some(MERGE)).await;
    let later = merged_task(Some(OLDER)).await;
    *fake.release_projects.lock().unwrap() = vec![1];
    knows(
        &fake,
        &[
            (MERGE, SERVING, false),
            (OLDER, SERVING, false),
            (MERGE, HEAD, true),
            (OLDER, HEAD, false),
        ],
    );
    let verified = |target| {
        event(
            DeploymentSource::HubRelease,
            "hub_release:7",
            DeploymentOutcome::Verified,
            Some(target),
            None,
        )
    };
    settle(&host, &verified(SERVING)).await;
    assert_eq!(deploy_state(docs_only).await.outcome, None);
    settle(&host, &verified(HEAD)).await;
    let state = deploy_state(docs_only).await;
    assert_eq!(state.outcome.as_deref(), Some("verified"));
    assert_eq!(state.commit.as_deref(), Some(HEAD));
    assert_eq!(state.release_id.as_deref(), Some("hub_release:7"));
    assert_eq!(deploy_state(later).await.outcome, None);
}

/// Agent merge `A`, then Hub merge `B`: the Hub serves `B` while the fleet still runs the Agent from before `A`. The same
/// goes for a merge that changed both. Nothing that needs the new Agent is deployed until the fleet runs it, whether the
/// release settles, is replayed at Hub start, or is replayed for a merge recorded late.
#[laravel::test(app = app)]
async fn a_hub_release_verifies_agent_merges_only_once_the_fleet_runs_them(_app: Application) {
    const BOTH: &str = LATER;
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.release_projects.lock().unwrap() = vec![1];
    let agent_only = merged_task(Some(OLDER)).await;
    let hub_only = merged_task(Some(MERGE)).await;
    let both = merged_task(Some(BOTH)).await;
    knows(
        &fake,
        &[
            (OLDER, RELEASE, true),
            (MERGE, RELEASE, true),
            (BOTH, RELEASE, true),
        ],
    );
    fake.not_rolled_out
        .lock()
        .unwrap()
        .extend([OLDER.to_owned(), BOTH.to_owned()]);
    let release = event(
        DeploymentSource::HubRelease,
        "hub_release:7",
        DeploymentOutcome::Verified,
        Some(RELEASE),
        Some(BASELINE),
    );
    *fake.settled_deployments.lock().unwrap() = vec![release.clone()];

    settle(&host, &release).await;
    crate::merged::reconcile_deployments(&*host).await.unwrap();
    crate::merged::after_merge(&*host, 1).await.unwrap();
    assert_eq!(
        deploy_state(hub_only).await.outcome.as_deref(),
        Some("verified"),
        "the Hub alone deploys a Hub merge"
    );
    for waits in [agent_only, both] {
        let state = deploy_state(waits).await;
        assert_eq!((state.outcome, state.deployed_at), (None, None));
    }

    // The fleet converged: the same release, reported again or replayed, now verifies them.
    fake.not_rolled_out.lock().unwrap().remove(OLDER);
    settle(&host, &release).await;
    assert_eq!(
        deploy_state(agent_only).await.outcome.as_deref(),
        Some("verified")
    );
    assert_eq!(deploy_state(both).await.outcome, None);
    fake.not_rolled_out.lock().unwrap().clear();
    crate::merged::reconcile_deployments(&*host).await.unwrap();
    let state = deploy_state(both).await;
    assert_eq!(state.outcome.as_deref(), Some("verified"));
    assert_eq!(state.release_id.as_deref(), Some("hub_release:7"));
}

/// A pure non-Hub merge (such as Conn or an Apple app only) records terminal `deploy_outcome = untracked` with null
/// `deployed_at`, `deploy_commit` and `deploy_release_id` once a verified Hub release covers it, while a mixed merge
/// verifies normally. Subsequent releases skip the untracked task without re-reading GitHub.
#[laravel::test(app = app)]
async fn a_pure_non_hub_merge_records_untracked_and_stays_excluded_from_later_releases(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.release_projects.lock().unwrap() = vec![1];
    let pure_other = merged_task(Some(MERGE)).await;
    let mixed_hub = merged_task(Some(OLDER)).await;
    knows(
        &fake,
        &[
            (MERGE, RELEASE, true),
            (OLDER, RELEASE, true),
            (MERGE, LATER, true),
            (MERGE, BASELINE, false),
        ],
    );
    fake.untracked.lock().unwrap().insert(MERGE.to_owned());

    let verified = event(
        DeploymentSource::HubRelease,
        "hub_release:7",
        DeploymentOutcome::Verified,
        Some(RELEASE),
        Some(BASELINE),
    );
    settle(&host, &verified).await;

    let other_state = deploy_state(pure_other).await;
    assert_eq!(other_state.outcome.as_deref(), Some("untracked"));
    assert_eq!(other_state.deployed_at, None);
    assert_eq!(other_state.commit, None);
    assert_eq!(other_state.release_id, None);

    let hub_state = deploy_state(mixed_hub).await;
    assert_eq!(hub_state.outcome.as_deref(), Some("verified"));
    assert!(hub_state.deployed_at.is_some());
    assert_eq!(hub_state.commit.as_deref(), Some(RELEASE));
    assert_eq!(hub_state.release_id.as_deref(), Some("hub_release:7"));

    // Later verified releases and rollbacks exclude the untracked task in SQL and never overwrite it.
    let ancestry_before = fake.ancestry_reads.load(Ordering::SeqCst);
    let rollout_before = fake.rollout_reads.load(Ordering::SeqCst);
    settle(
        &host,
        &event(
            DeploymentSource::HubRelease,
            "hub_release:8",
            DeploymentOutcome::Verified,
            Some(LATER),
            Some(RELEASE),
        ),
    )
    .await;
    assert_eq!(
        fake.ancestry_reads.load(Ordering::SeqCst),
        ancestry_before,
        "untracked task must not trigger ancestry compares on later verified releases"
    );
    assert_eq!(
        fake.rollout_reads.load(Ordering::SeqCst),
        rollout_before,
        "untracked task must not trigger rollout reads on later verified releases"
    );

    // Even a rollback over RELEASE leaves the untracked task untouched.
    settle(
        &host,
        &event(
            DeploymentSource::HubRelease,
            "hub_release:9",
            DeploymentOutcome::RolledBack,
            Some(BASELINE),
            Some(RELEASE),
        ),
    )
    .await;
    let after_rollback = deploy_state(pure_other).await;
    assert_eq!(after_rollback.outcome.as_deref(), Some("untracked"));
    assert_eq!(after_rollback.deployed_at, None);
    assert_eq!(after_rollback.commit, None);
    assert_eq!(after_rollback.release_id, None);
}

/// Hub release failures and rollbacks skip pure non-Hub (`Untracked`) commits, while still blaming `Waiting` Hub
/// commits and without calling `hub_release_rolled_out` for commits outside the affected range.
#[laravel::test(app = app)]
async fn a_hub_failure_or_rollback_skips_untracked_merges_but_still_blames_waiting_ones(
    _app: Application,
) {
    let fake = fake("awake").await;
    let host = fake.host();
    *fake.release_projects.lock().unwrap() = vec![1];
    let waiting_hub = merged_task(Some(MERGE)).await;
    let pure_other = merged_task(Some(OLDER)).await;
    let already_serving = merged_task(Some(BASELINE)).await;
    knows(
        &fake,
        &[
            (MERGE, RELEASE, true),
            (MERGE, BASELINE, false),
            (OLDER, RELEASE, true),
            (OLDER, BASELINE, false),
            (BASELINE, RELEASE, true),
            (OLDER, LATER, true),
        ],
    );
    fake.not_rolled_out.lock().unwrap().insert(MERGE.to_owned());
    fake.untracked
        .lock()
        .unwrap()
        .extend([OLDER.to_owned(), BASELINE.to_owned()]);

    settle(
        &host,
        &event(
            DeploymentSource::HubRelease,
            "hub_release:20",
            DeploymentOutcome::Failed,
            Some(RELEASE),
            Some(BASELINE),
        ),
    )
    .await;

    let failed_state = deploy_state(waiting_hub).await;
    assert_eq!(failed_state.outcome.as_deref(), Some("failed"));
    assert_eq!(failed_state.commit.as_deref(), Some(RELEASE));
    assert_eq!(failed_state.release_id.as_deref(), Some("hub_release:20"));
    assert_eq!(failed_state.deployed_at, None);

    assert_eq!(deploy_state(pure_other).await.outcome, None);
    assert_eq!(deploy_state(already_serving).await.outcome, None);
    // `already_serving` is in BASELINE, so `not_in` rejects it before `hub_release_rolled_out` is called.
    assert_eq!(
        fake.rollout_reads.load(Ordering::SeqCst),
        2,
        "only commits in (BASELINE..RELEASE] should query hub_release_rolled_out"
    );

    // A Hub rollback over RELEASE also blames the Waiting Hub commit and skips the pure non-Hub commit.
    settle(
        &host,
        &event(
            DeploymentSource::HubRelease,
            "hub_release:21",
            DeploymentOutcome::RolledBack,
            Some(BASELINE),
            Some(RELEASE),
        ),
    )
    .await;
    let rolled_back = deploy_state(waiting_hub).await;
    assert_eq!(rolled_back.outcome.as_deref(), Some("rolled_back"));
    assert_eq!(rolled_back.commit.as_deref(), Some(RELEASE));
    assert_eq!(rolled_back.release_id.as_deref(), Some("hub_release:21"));
    assert_eq!(rolled_back.deployed_at, None);
    assert_eq!(deploy_state(pure_other).await.outcome, None);

    // A later verified Hub release covering `pure_other` marks it `untracked` with null release metadata.
    settle(
        &host,
        &event(
            DeploymentSource::HubRelease,
            "hub_release:22",
            DeploymentOutcome::Verified,
            Some(LATER),
            Some(BASELINE),
        ),
    )
    .await;
    let settled_other = deploy_state(pure_other).await;
    assert_eq!(settled_other.outcome.as_deref(), Some("untracked"));
    assert_eq!(settled_other.deployed_at, None);
    assert_eq!(settled_other.commit, None);
    assert_eq!(settled_other.release_id, None);
}

/// A verified deploy of `commit` that finished `minutes` after the merges of [`merged_task`], in the history of a production
/// Instance.
fn production(fake: &Fake, id: i64, commit: &str, minutes: i64) -> DeploymentSettled {
    let release = DeploymentSettled {
        settled_at: Utc::now() + TimeDelta::minutes(minutes - 5),
        ..deploy(
            &format!("deployment:{id}"),
            DeploymentOutcome::Verified,
            Some(commit),
            None,
        )
    };
    let mut releases = fake.production.lock().unwrap();
    releases.found.push(ProductionRelease {
        release_id: release.release_id.clone(),
        commit: release.target_commit.clone(),
        finished_at: release.settled_at,
    });
    releases.found.sort_by_key(|one| one.finished_at);
    release
}

/// The whole minutes that each counted merge took.
fn delivered(fake: &Fake) -> Vec<u64> {
    let delivered = fake.delivered.lock().unwrap();
    assert!(delivered.iter().all(|(project, _)| *project == 1));
    delivered
        .iter()
        .map(|(_, took)| took.as_secs() / 60)
        .collect()
}

/// The recorded first release of the merge `commit`: whether it was decided, and which one it is.
async fn first_release(commit: &str) -> Option<(bool, Option<String>)> {
    let row = tasks_store::sql(
        "SELECT judged_at IS NOT NULL, release_id FROM task_first_releases WHERE merge_commit_sha = ?1",
    )
    .unwrap()
    .bind(commit)
    .select_one()
    .await
    .unwrap()?;
    Some((row.try_get(0).unwrap(), row.try_get(1).unwrap()))
}

#[laravel::test(app = app)]
async fn each_merge_counts_once_with_the_time_to_its_first_production_release(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let tasks = [
        merged_task(Some(MERGE)).await,
        merged_task(Some(OLDER)).await,
        // Another task of the same merge.
        merged_task(Some(MERGE)).await,
    ];
    knows(
        &fake,
        &[
            (MERGE, BASELINE, false),
            (OLDER, BASELINE, false),
            (MERGE, RELEASE, true),
            (OLDER, RELEASE, true),
            (MERGE, LATER, true),
            (OLDER, LATER, true),
        ],
    );
    // One that was under way at the merge brings neither.
    settle(&host, &production(&fake, 1, BASELINE, 1)).await;
    assert_eq!(delivered(&fake), [0_u64; 0]);
    assert_eq!(first_release(MERGE).await, None);

    // Two merges land in one release.
    let first = production(&fake, 2, RELEASE, 10);
    settle(&host, &first).await;
    assert_eq!(delivered(&fake), [10, 10]);
    let decided = Some((true, Some("deployment:2".to_owned())));
    assert_eq!(first_release(MERGE).await, decided);
    assert_eq!(first_release(OLDER).await, decided);

    // Its replay, a rollback and another delivery follow the tasks as ever, and count nothing again.
    *fake.settled_deployments.lock().unwrap() = vec![first.clone()];
    crate::merged::reconcile_deployments(&*host).await.unwrap();
    crate::merged::after_merge(&*host, 1).await.unwrap();
    let rollback = deploy(
        "deployment:3",
        DeploymentOutcome::RolledBack,
        Some(BASELINE),
        Some(RELEASE),
    );
    settle(&host, &rollback).await;
    for task in tasks {
        let state = deploy_state(task).await;
        assert_eq!(state.outcome.as_deref(), Some("rolled_back"));
        assert_eq!(state.deployed_at, None);
    }
    settle(&host, &production(&fake, 4, LATER, 60)).await;
    for task in tasks {
        let state = deploy_state(task).await;
        assert_eq!(state.outcome.as_deref(), Some("verified"));
        assert_eq!(state.release_id.as_deref(), Some("deployment:4"));
    }
    assert_eq!(delivered(&fake), [10, 10]);
    // The history can drop the deploy: the record of it stays.
    fake.production.lock().unwrap().found.clear();
    assert_eq!(first_release(MERGE).await, decided);
}

#[laravel::test(app = app)]
async fn what_is_no_first_production_release_counts_nothing(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let verified = async |task: i64| {
        assert_eq!(
            deploy_state(task).await.outcome.as_deref(),
            Some("verified"),
            "the task follows its release as ever"
        );
        assert_eq!(delivered(&fake), [0_u64; 0]);
    };

    // The default Instance of a Project without a production one: its deploys are in no production history.
    let by_default = merged_task(Some(&nth(1))).await;
    let default = deploy(
        "deployment:1",
        DeploymentOutcome::Verified,
        Some(&nth(1)),
        None,
    );
    settle(&host, &default).await;
    verified(by_default).await;
    assert_eq!(first_release(&nth(1)).await, None);

    // A Hub release has a Project of its own, which has no production deploy either.
    fake.release_projects.lock().unwrap().push(1);
    let by_hub = merged_task(Some(&nth(2))).await;
    let release = event(
        DeploymentSource::HubRelease,
        "hub_release:1",
        DeploymentOutcome::Verified,
        Some(&nth(2)),
        None,
    );
    settle(&host, &release).await;
    verified(by_hub).await;
    fake.release_projects.lock().unwrap().clear();

    // A release that finished before the merge.
    let early = merged_task(Some(&nth(3))).await;
    settle(&host, &production(&fake, 2, &nth(3), -1)).await;
    verified(early).await;
    assert_eq!(first_release(&nth(3)).await, Some((true, None)));

    // GitHub did not say whether the release at minute 10 has the merge. The next one has it, and may not be the first.
    let unsure = merged_task(Some(MERGE)).await;
    settle(&host, &production(&fake, 3, RELEASE, 10)).await;
    assert_eq!(deploy_state(unsure).await.outcome, None);
    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    settle(&host, &production(&fake, 4, MERGE, 20)).await;
    verified(unsure).await;
    assert_eq!(first_release(MERGE).await, None);
    assert_eq!(
        fake.ancestry_reads.load(Ordering::SeqCst),
        reads,
        "the first release takes no lookup of its own"
    );
}

/// GitHub answers about a release only when it is replayed: the time is still the one at which that release finished.
#[laravel::test(app = app)]
async fn a_late_confirmation_counts_the_time_the_release_finished(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    merged_task(Some(MERGE)).await;
    let release = production(&fake, 1, RELEASE, 3);
    settle(&host, &release).await;
    assert_eq!(delivered(&fake), [0_u64; 0]);
    knows(&fake, &[(MERGE, RELEASE, true)]);
    *fake.settled_deployments.lock().unwrap() = vec![release];
    crate::merged::reconcile_deployments(&*host).await.unwrap();
    assert_eq!(delivered(&fake), [3]);
}

/// The migration runs over merges that are there already, one settled and one that waits. It cannot tell which of them have
/// GitHub's time, so it gives none to either. A release after the upgrade is then not taken for the first one of them.
#[laravel::test(app = app)]
async fn the_upgrade_takes_no_earlier_delivery_for_a_first_one(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let run = async |statement: &'static str| {
        let done = tasks_store::sql(statement).unwrap().statement().await;
        done.unwrap_or_else(|error| panic!("{statement}: {error}"));
    };
    // The schema of the release before.
    for statement in [
        "ALTER TABLE tasks DROP COLUMN merge_time",
        "DROP TABLE task_first_releases",
        "DROP TABLE task_release_findings",
    ] {
        run(statement).await;
    }
    let settled = merged_before(MERGE).await;
    let waiting = merged_before(OLDER).await;
    tasks_store::sql(
        "UPDATE tasks SET deployed_at = ?2, deploy_commit = ?3, deploy_release_id = 'deployment:1',
             deploy_outcome = 'verified' WHERE id = ?1",
    )
    .unwrap()
    .bind(settled)
    .bind(tasks_store::ts(Utc::now()))
    .bind(RELEASE)
    .statement()
    .await
    .unwrap();

    for statement in crate::first_releases_migration::STATEMENTS {
        run(statement).await;
    }
    for task in [settled, waiting] {
        assert!(tasks::find(task).await.unwrap().merged_at.is_some());
        assert_eq!(merge_time(task).await, None, "task {task}");
    }

    knows(&fake, &[(OLDER, MERGE, true)]);
    settle(&host, &production(&fake, 2, MERGE, 10)).await;
    assert_eq!(
        deploy_state(waiting).await.outcome.as_deref(),
        Some("verified")
    );
    assert_eq!(delivered(&fake), [0_u64; 0]);
    assert_eq!(first_release(MERGE).await, None);
    assert_eq!(first_release(OLDER).await, None);
}

/// GitHub's time of the merge of `task`, as recorded.
async fn merge_time(task: i64) -> Option<DateTime<Utc>> {
    let time = tasks_store::sql("SELECT merge_time FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<Option<String>>()
        .await
        .unwrap()
        .flatten();
    time.map(|time| tasks_store::parse_time(&time).unwrap())
}

/// A delivery without the time of the merge leaves the way to production unmeasured. One that gives it later measures from
/// that time to the release that finished meanwhile.
#[laravel::test(app = app)]
async fn a_merge_is_measured_from_the_time_that_github_gives(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let group = running_publication().await;
    deliver_at(&group, "main", Some(MERGE), None).await;
    let recorded = tasks::find(group.id).await.unwrap().merged_at;
    assert!(recorded.is_some(), "the task merged");
    let release = production(&fake, 1, MERGE, 10);
    settle(&host, &release).await;
    until_task(group.id, |task| task.deploy.deployed_at.is_some()).await;
    assert_eq!(delivered(&fake), [0_u64; 0]);

    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    *fake.settled_deployments.lock().unwrap() = vec![release.clone()];
    let merged_at = release.settled_at - TimeDelta::minutes(7);
    for _ in 0..2 {
        deliver_at(&group, "main", Some(MERGE), Some(merged_at)).await;
        crate::merged::after_merge(&*host, 1).await.unwrap();
        assert_eq!(delivered(&fake), [7]);
    }
    assert_eq!(tasks::find(group.id).await.unwrap().merged_at, recorded);
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), reads);
}

/// A default Instance verifies two merges before the Project has a production one. Its commit then goes to production: that
/// is the first production release of both, which takes no lookup, and the tasks stay as the default left them.
#[laravel::test(app = app)]
async fn merges_a_default_verified_count_at_their_first_production_release(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let tasks = [
        merged_task(Some(MERGE)).await,
        merged_task(Some(OLDER)).await,
    ];
    knows(&fake, &[(OLDER, MERGE, true)]);
    let default = deploy(
        "deployment:1",
        DeploymentOutcome::Verified,
        Some(MERGE),
        None,
    );
    settle(&host, &default).await;
    let before = [deploy_state(tasks[0]).await, deploy_state(tasks[1]).await];
    assert!(before.iter().all(|state| state.deployed_at.is_some()));
    assert_eq!(delivered(&fake), [0_u64; 0]);

    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    let release = production(&fake, 2, MERGE, 30);
    for _ in 0..2 {
        settle(&host, &release).await;
        assert_eq!(delivered(&fake), [30, 30]);
    }
    *fake.settled_deployments.lock().unwrap() = vec![release];
    crate::merged::reconcile_deployments(&*host).await.unwrap();
    assert_eq!(delivered(&fake), [30, 30]);
    assert_eq!(
        [deploy_state(tasks[0]).await, deploy_state(tasks[1]).await],
        before
    );
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), reads);
}

/// GitHub does not answer about the first release. The rollback of it asks whether it had the merge, as ever, and that
/// answer decides the first release too.
#[laravel::test(app = app)]
async fn a_rollback_that_finds_the_merge_in_the_first_release_counts_it(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let task = merged_task(Some(MERGE)).await;
    let first = production(&fake, 1, RELEASE, 10);
    settle(&host, &first).await;
    assert_eq!(deploy_state(task).await.outcome, None);
    assert_eq!(delivered(&fake), [0_u64; 0]);

    knows(&fake, &[(MERGE, RELEASE, true), (MERGE, BASELINE, false)]);
    let rollback = deploy(
        "deployment:2",
        DeploymentOutcome::RolledBack,
        Some(BASELINE),
        Some(RELEASE),
    );
    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    settle(&host, &rollback).await;
    // Whether the release has it, and whether the restored one does: what a rollback always asked.
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), reads + 2);
    let state = deploy_state(task).await;
    assert_eq!(state.outcome.as_deref(), Some("rolled_back"));
    assert_eq!(state.deployed_at, None);
    assert_eq!(delivered(&fake), [10]);
    let decided = Some((true, Some("deployment:1".to_owned())));
    assert_eq!(first_release(MERGE).await, decided);

    *fake.settled_deployments.lock().unwrap() = vec![first, rollback];
    crate::merged::reconcile_deployments(&*host).await.unwrap();
    assert_eq!(deploy_state(task).await, state);
    knows(&fake, &[(MERGE, LATER, true)]);
    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    settle(&host, &production(&fake, 3, LATER, 60)).await;
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), reads + 1);
    let again = deploy_state(task).await;
    assert_eq!(again.outcome.as_deref(), Some("verified"));
    assert_eq!(again.release_id.as_deref(), Some("deployment:3"));
    assert_eq!(delivered(&fake), [10]);
    assert_eq!(first_release(MERGE).await, decided);
}

/// Ends the held task `group`, as its end leaves it.
async fn end(group: &Row) {
    until_task(group.id, |task| {
        attention(task) == Some(AttentionReason::PullRequestMerged)
    })
    .await;
    tasks_store::sql("UPDATE tasks SET status = 'completed', ended_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(group.id)
        .bind(tasks_store::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
}

/// Waits until as many merges were counted as `minutes` has, and holds them against it.
async fn until_delivered(fake: &Fake, minutes: &[u64]) {
    for _ in 0..200 {
        if delivered(fake).len() >= minutes.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(delivered(fake), minutes);
}

/// Gives what a delivery started in the background the time to end.
async fn background_ended() {
    tokio::time::sleep(Duration::from_millis(200)).await;
}

/// The task has ended when GitHub's time of its merge arrives. Meanwhile its first production release was rolled back, the
/// merge went live again, and the history lost the first one. What was found out about that one still measures the merge.
#[laravel::test(app = app)]
async fn a_time_after_the_end_measures_to_the_first_release_that_was_found(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let group = running_publication().await;
    deliver_at(&group, "main", Some(MERGE), None).await;
    end(&group).await;
    knows(
        &fake,
        &[
            (MERGE, OLDER, false),
            (MERGE, RELEASE, true),
            (MERGE, BASELINE, false),
            (MERGE, LATER, true),
        ],
    );
    // One that was under way at the merge, the first one that has it, its rollback, and another delivery.
    settle(&host, &production(&fake, 1, OLDER, 6)).await;
    let first = production(&fake, 2, RELEASE, 10);
    settle(&host, &first).await;
    let rollback = deploy(
        "deployment:3",
        DeploymentOutcome::RolledBack,
        Some(BASELINE),
        Some(RELEASE),
    );
    settle(&host, &rollback).await;
    let again = production(&fake, 4, LATER, 60);
    settle(&host, &again).await;
    {
        let mut history = fake.production.lock().unwrap();
        history
            .found
            .retain(|one| one.release_id == again.release_id);
        history.complete_since = Some(again.settled_at);
    }
    let before = tasks::find(group.id).await.unwrap();
    assert_eq!(before.deploy.release_id.as_deref(), Some("deployment:4"));
    assert_eq!(delivered(&fake), [0_u64; 0]);

    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    let merged_at = first.settled_at - TimeDelta::minutes(5);
    // Another branch and another merge commit are about something else, and no time says nothing new.
    deliver_at(&group, "release", Some(MERGE), Some(merged_at)).await;
    deliver_at(&group, "main", Some(OLDER), Some(merged_at)).await;
    deliver_at(&group, "main", Some(MERGE), None).await;
    background_ended().await;
    assert_eq!(merge_time(group.id).await, None);
    assert_eq!(delivered(&fake), [0_u64; 0]);

    deliver_at(&group, "main", Some(MERGE), Some(merged_at)).await;
    until_delivered(&fake, &[5]).await;
    // A repeat, also one with another time, and a replay change nothing.
    let other = merged_at - TimeDelta::minutes(1);
    deliver_at(&group, "main", Some(MERGE), Some(other)).await;
    *fake.settled_deployments.lock().unwrap() = vec![again];
    crate::merged::reconcile_deployments(&*host).await.unwrap();
    background_ended().await;
    assert_eq!(delivered(&fake), [5]);
    let decided = Some((true, Some("deployment:2".to_owned())));
    assert_eq!(first_release(MERGE).await, decided);

    let after = tasks::find(group.id).await.unwrap();
    assert_eq!(after.deploy, before.deploy);
    assert_eq!(
        (after.merged_at, after.ended_at, after.status),
        (before.merged_at, before.ended_at, before.status)
    );
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), reads);
}

/// The live release was compared already and lacks the merge. The time of the merge alone asks nothing about it again, nor
/// about another merge that waits. What was answered before still counts when the merge goes live.
#[laravel::test(app = app)]
async fn a_time_alone_compares_nothing_again(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let group = running_publication().await;
    let other = merged_task(Some(BASELINE)).await;
    knows(&fake, &[(MERGE, OLDER, false), (BASELINE, OLDER, false)]);
    let live = production(&fake, 1, OLDER, 6);
    *fake.settled_deployments.lock().unwrap() = vec![live.clone()];
    deliver_at(&group, "main", Some(MERGE), None).await;
    until_task(group.id, |task| {
        attention(task) == Some(AttentionReason::PullRequestMerged)
    })
    .await;
    background_ended().await;
    let reads = fake.ancestry_reads.load(Ordering::SeqCst);
    assert_eq!(reads, 2, "each merge once");
    let states = [deploy_state(group.id).await, deploy_state(other).await];

    let merged_at = live.settled_at - TimeDelta::minutes(4);
    deliver_at(&group, "main", Some(MERGE), Some(merged_at)).await;
    background_ended().await;
    assert_eq!(merge_time(group.id).await, Some(merged_at));
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), reads);
    assert_eq!(
        [deploy_state(group.id).await, deploy_state(other).await],
        states
    );
    assert_eq!(delivered(&fake), [0_u64; 0]);

    knows(&fake, &[(BASELINE, MERGE, false)]);
    settle(&host, &production(&fake, 2, MERGE, 14)).await;
    assert_eq!(
        delivered(&fake),
        [12],
        "the release before is known to lack it"
    );
    // Only the other merge had to be compared with that release.
    assert_eq!(fake.ancestry_reads.load(Ordering::SeqCst), reads + 1);
}

/// A time after the finish of the release that has the merge leaves nothing to measure, also not to a later release.
#[laravel::test(app = app)]
async fn a_time_after_the_first_release_measures_nothing(_app: Application) {
    let fake = fake("awake").await;
    let host = fake.host();
    let group = running_publication().await;
    deliver_at(&group, "main", Some(MERGE), None).await;
    end(&group).await;
    let first = production(&fake, 1, MERGE, 6);
    settle(&host, &first).await;
    let late = first.settled_at + TimeDelta::minutes(1);
    deliver_at(&group, "main", Some(MERGE), Some(late)).await;
    settle(&host, &production(&fake, 2, MERGE, 20)).await;
    background_ended().await;
    assert_eq!(delivered(&fake), [0_u64; 0]);
}
