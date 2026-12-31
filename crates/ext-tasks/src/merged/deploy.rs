//! Post-merge deployment verification (`task/publish-and-merge`): what became of a merged task's commit in its Project's
//! live release. The task Instance still goes at the merge; this only follows the commit.
//!
//! The merge records `merge_commit_sha`, the commit GitHub's merge created on the default branch. Each live release
//! that settles ([`DeploymentSettled`]) is then checked against the merged tasks of its Project, by GitHub's compare of
//! the two commits ([`Host::commit_is_ancestor`]):
//!
//! - `verified` release of `T`: each merged task not yet deployed whose commit `T` contains records `deployed_at`,
//!   `deploy_commit = T`, its release and `deploy_outcome = verified` (or `deploy_outcome = untracked` with null
//!   `deployed_at`, `deploy_commit` and `deploy_release_id` for a pure non-Hub commit). A recorded `deployed_at` or
//!   `untracked` outcome is never overwritten.
//! - `failed` release of `T` over the serving `B`: each merged task not yet deployed whose commit `T` contains and `B`
//!   does not (or with no `B`, a first release) records `deploy_outcome = failed`; `deployed_at` stays empty. Pure
//!   non-Hub commits are skipped.
//! - `rolled_back` from `B` to `T`: each merged task whose commit `B` contains and `T` does not clears `deployed_at`
//!   and records `deploy_outcome = rolled_back` with `deploy_commit = B`. A later verified release verifies it again.
//!   Pure non-Hub commits are skipped.
//!
//! A Hub release verifies a merge once every Hub-managed runtime the merge changed is live. The new Hub serves before
//! the fleet takes the new Agent, so a merge that needs an Agent (alone, or beside a Hub or another runtime) waits for
//! the fleet converge that covers it ([`Host::hub_release_rolled_out`]). A merge that changed only shipped runtimes the
//! Hub does not deploy, such as Conn Server or an Apple app, is recorded `untracked` once a verified Hub release covers
//! it and is skipped by Hub release failures and rollbacks; one whose needs cannot be read waits until they can be.
//! This holds for a release that settles, for its replay, and for the reports below.
//!
//! The Hub reports its serving release as verified again when the fleet converged, and at a later main commit `V` once
//! main's checks passed there and no push up to `V` needs another Hub. Agent merges are recorded through the first,
//! merges that changed no shipped runtime, such as docs or tests, through the second with `deploy_commit = V`, and pure
//! non-Hub merges are marked `untracked` through the second.
//!
//! A production Instance that verifies a merge also decides its first production release and counts the time to it, once
//! ([`super::production`]). That changes nothing on the task.
//!
//! A compare GitHub could not answer changes nothing. A Project on the Hub's release repository (Orbit itself)
//! deploys through `hub.release`, so only Hub releases verify its tasks, never its default Instance; every
//! other Project follows its production Instance, or its default when it has none. A task merged before
//! `merge_commit_sha` was recorded is never looked at.
//!
//! The signal can be lost to a Hub restart, and `hub.release` restarts the Hub itself, so Hub start
//! replays the latest settled releases ([`reconcile_deployments`]); so does a newly recorded merge for its Project
//! ([`after_merge`]), in case its release settled before the merge webhook arrived. A release reads every merged task
//! it may concern, page by page, however old; a rollback asks GitHub only about tasks whose verified release the restored
//! commit does not already hold, and each pair of commits once. Releases apply one at a time, and a
//! replayed release never changes a task whose outcome a later release of the same kind recorded.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use orbit_extension::{
    DeploymentOutcome, DeploymentSettled, DeploymentSource, Host, HostResult, HubReleaseRollout,
};

use super::production::{Delivery, Production};
use crate::{SLUG, store, tasks, workflow};

/// One release applies at a time, so an older one never interleaves with a newer one.
static APPLY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How many merged tasks a release reads at a time, newest merge first; it reads them all, page by page.
const PAGE: i64 = 200;

/// A live release settled.
pub(crate) async fn settled(host: &dyn Host, event: &DeploymentSettled) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let _serial = APPLY.lock().await;
    apply(host, event, None).await
}

/// At Hub start: the releases that decide what serves now apply again in the order they settled, as their signal may
/// have been lost.
pub(crate) async fn reconcile_deployments(host: &dyn Host) -> HostResult<()> {
    let _serial = APPLY.lock().await;
    for event in host.recent_settled_deployments().await? {
        apply(host, &event, None).await?;
    }
    Ok(())
}

/// A merge recorded its commit on a task of `project`: a release that already settled may contain it.
pub(crate) async fn after_merge(host: &dyn Host, project: i64) -> HostResult<()> {
    let _serial = APPLY.lock().await;
    for event in host.recent_settled_deployments().await? {
        apply(host, &event, Some(project)).await?;
    }
    Ok(())
}

async fn apply(host: &dyn Host, event: &DeploymentSettled, only: Option<i64>) -> HostResult<()> {
    apply_paged(host, event, only, PAGE).await
}

/// [`settled`] reading merged tasks `page` at a time, so a test can cross pages with a few tasks.
#[cfg(test)]
pub(crate) async fn settled_paged(
    host: &dyn Host,
    event: &DeploymentSettled,
    page: i64,
) -> HostResult<()> {
    let _serial = APPLY.lock().await;
    apply_paged(host, event, None, page).await
}

async fn apply_paged(
    host: &dyn Host,
    event: &DeploymentSettled,
    only: Option<i64>,
    page: i64,
) -> HostResult<()> {
    let release_projects = host.hub_release_projects().await?;
    let projects = match event.source {
        DeploymentSource::HubRelease => release_projects,
        DeploymentSource::InstanceDeploy => event
            .project_id
            .filter(|project| !release_projects.contains(project))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    for project in projects {
        if only.is_none_or(|only| only == project) {
            let mut compare = Compare {
                host,
                project,
                answers: HashMap::new(),
                rollouts: HashMap::new(),
            };
            apply_to(&mut compare, event, page).await?;
        }
    }
    Ok(())
}

/// A merged task a release may concern.
pub(super) struct Merged {
    id: i64,
    pub(super) commit: String,
    /// `merged_at` of the task.
    pub(super) at: DateTime<Utc>,
    /// Set while a verified release holds the task deployed.
    deployed: bool,
    /// The release commit its outcome is about.
    deploy_commit: Option<String>,
}

/// Whether `recorded`, the release whose outcome a task carries, is a later release of the same kind than `release`:
/// replayed at Hub start, an older release never undoes a newer one's outcome.
fn superseded(recorded: Option<&str>, release: &str) -> bool {
    let parse = |id: &str| {
        id.split_once(':')
            .and_then(|(kind, number)| Some((kind.to_owned(), number.parse::<i64>().ok()?)))
    };
    match (recorded.and_then(parse), parse(release)) {
        (Some((kind, recorded)), Some((release_kind, release))) => {
            kind == release_kind && recorded > release
        }
        _ => false,
    }
}

/// GitHub's compares and rollout classifications for one release and Project, each pair or commit asked once.
struct Compare<'a> {
    host: &'a dyn Host,
    project: i64,
    answers: HashMap<(String, String), Option<bool>>,
    rollouts: HashMap<String, HubReleaseRollout>,
}

impl Compare<'_> {
    /// Whether `release` contains `commit`; `None` when GitHub could not tell.
    async fn contains(&mut self, commit: &str, release: &str) -> Option<bool> {
        if commit == release {
            return Some(true);
        }
        let key = (commit.to_owned(), release.to_owned());
        if let Some(answer) = self.answers.get(&key) {
            return *answer;
        }
        let answer = match self
            .host
            .commit_is_ancestor(self.project, commit, release)
            .await
        {
            Ok(answer) => answer,
            Err(error) => {
                tracing::warn!(
                    project = self.project,
                    code = error.code,
                    "Could not compare a merged commit with a release"
                );
                None
            }
        };
        self.answers.insert(key, answer);
        answer
    }

    /// What is known already about whether `release` contains `commit`, without asking GitHub.
    fn known(&self, commit: &str, release: &str) -> Option<bool> {
        if commit == release {
            return Some(true);
        }
        let key = (commit.to_owned(), release.to_owned());
        self.answers.get(&key).copied().flatten()
    }

    /// Whether nothing `commit` needs besides the released commit itself is still to come, or whether `commit` changed
    /// only runtimes the Hub does not deploy. Only a Hub release distinguishes fleet rollouts and untracked runtimes.
    async fn rolled_out(&mut self, event: &DeploymentSettled, commit: &str) -> HubReleaseRollout {
        if event.source != DeploymentSource::HubRelease {
            return HubReleaseRollout::RolledOut;
        }
        if let Some(status) = self.rollouts.get(commit) {
            return *status;
        }
        let status = match self.host.hub_release_rolled_out(self.project, commit).await {
            Ok(status) => status,
            Err(error) => {
                tracing::warn!(
                    project = self.project,
                    code = error.code,
                    "Could not tell whether the fleet runs a merged commit"
                );
                HubReleaseRollout::Waiting
            }
        };
        self.rollouts.insert(commit.to_owned(), status);
        status
    }

    /// `commit` is known not to be in `baseline`, or there was no baseline (a first release).
    async fn not_in(&mut self, commit: &str, baseline: Option<&str>) -> bool {
        match baseline {
            None => true,
            Some(baseline) => self.contains(commit, baseline).await == Some(false),
        }
    }
}

/// Which merged tasks a release reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Candidates {
    /// Not deployed: a verified or failed release.
    Undeployed,
    /// Any not verified after it: a rollback.
    Rollback,
}

async fn apply_to(
    compare: &mut Compare<'_>,
    event: &DeploymentSettled,
    page: i64,
) -> HostResult<()> {
    let target = event.target_commit.as_deref();
    let displaced = event.displaced_commit.as_deref();
    let candidates = match event.outcome {
        DeploymentOutcome::Verified | DeploymentOutcome::Failed if target.is_some() => {
            Candidates::Undeployed
        }
        DeploymentOutcome::RolledBack if displaced.is_some() => Candidates::Rollback,
        _ => return Ok(()),
    };
    let production = Production::of(compare.host, compare.project, event).await?;
    let mut cursor = None;
    loop {
        let (tasks, next) = batch(compare.project, event, candidates, cursor, page).await?;
        for task in tasks {
            match (event.outcome, target, displaced) {
                (DeploymentOutcome::Verified, Some(target), _) => {
                    // Check rollout status before spending a compare on commits still waiting on the fleet or a plan.
                    let outcome = match compare.rolled_out(event, &task.commit).await {
                        HubReleaseRollout::RolledOut => Some(Record::Verified),
                        HubReleaseRollout::Untracked => Some(Record::Untracked),
                        // `Waiting` (and any future variant) skips without spending a compare.
                        _ => None,
                    };
                    let Some(outcome) = outcome else { continue };
                    let contained = compare.contains(&task.commit, target).await;
                    let known = |release: &str| compare.known(&task.commit, release);
                    match (contained, &production) {
                        (Some(true), Some(production)) => {
                            let delivery = production.delivers(&task, known).await?;
                            let delivery = Some((compare.host, &delivery));
                            record(task.id, outcome, event, target, delivery).await?;
                        }
                        (Some(true), None) => record(task.id, outcome, event, target, None).await?,
                        (Some(false), Some(production)) => production.lacks(&task, known).await?,
                        _ => {}
                    }
                }
                (DeploymentOutcome::Failed, Some(target), _) => {
                    if compare.contains(&task.commit, target).await == Some(true)
                        && compare.not_in(&task.commit, displaced).await
                        && compare.rolled_out(event, &task.commit).await
                            != HubReleaseRollout::Untracked
                    {
                        record(task.id, Record::Failed, event, target, None).await?;
                    }
                }
                (DeploymentOutcome::RolledBack, _, Some(bad)) => {
                    // A task whose whole verified release the restored one holds is not in what the rollback removed.
                    if let (true, Some(verified), Some(target)) =
                        (task.deployed, task.deploy_commit.as_deref(), target)
                        && compare.contains(verified, target).await == Some(true)
                    {
                        continue;
                    }
                    if compare.contains(&task.commit, bad).await == Some(true)
                        && compare.not_in(&task.commit, target).await
                        && compare.rolled_out(event, &task.commit).await
                            != HubReleaseRollout::Untracked
                    {
                        record(task.id, Record::RolledBack, event, bad, None).await?;
                    }
                }
                _ => {}
            }
        }
        match next {
            Some(next) => cursor = Some(next),
            None => return Ok(()),
        }
    }
}

/// Where the next page of merged tasks starts: after this `(merged_at, id)`, newest merge first.
type Cursor = (String, i64);

/// One page of the Project's merged tasks with a recorded merge commit that `event` has not already judged, newest
/// merge first from `cursor`, and the cursor of the next page when this one was full. A task whose outcome a later
/// release recorded is left out of the answer, but not out of the paging.
///
/// - [`Candidates::Undeployed`]: those with no `deployed_at`.
/// - [`Candidates::Rollback`]: those not verified at the commit it restored. Release IDs, not clocks, decide which
///   release came later.
async fn batch(
    project: i64,
    event: &DeploymentSettled,
    candidates: Candidates,
    cursor: Option<Cursor>,
    page: i64,
) -> HostResult<(Vec<Merged>, Option<Cursor>)> {
    let (after, before) = cursor.unzip();
    let query = match candidates {
        Candidates::Undeployed => store::sql(
            "SELECT id, merge_commit_sha, deploy_release_id, merged_at, deployed_at IS NOT NULL, deploy_commit
             FROM tasks
             WHERE project_id = ?1 AND parent_id IS NULL AND merged_at IS NOT NULL AND merge_commit_sha IS NOT NULL
               AND deployed_at IS NULL AND deploy_outcome IS NOT 'untracked'
               AND deploy_release_id IS NOT ?2
               AND (?3 IS NULL OR merged_at < ?3 OR (merged_at = ?3 AND id < ?4))
             ORDER BY merged_at DESC, id DESC LIMIT ?5",
        )?,
        Candidates::Rollback => store::sql(
            "SELECT id, merge_commit_sha, deploy_release_id, merged_at, deployed_at IS NOT NULL, deploy_commit
             FROM tasks
             WHERE project_id = ?1 AND parent_id IS NULL AND merged_at IS NOT NULL AND merge_commit_sha IS NOT NULL
               AND deploy_outcome IS NOT 'untracked'
               AND deploy_release_id IS NOT ?2
               AND (?3 IS NULL OR merged_at < ?3 OR (merged_at = ?3 AND id < ?4))
               AND (?6 IS NULL OR deploy_commit IS NOT ?6)
             ORDER BY merged_at DESC, id DESC LIMIT ?5",
        )?,
    };
    let mut query = query
        .bind(project)
        .bind(&event.release_id)
        .bind(after)
        .bind(before)
        .bind(page);
    if candidates == Candidates::Rollback {
        query = query.bind(event.target_commit.as_deref());
    }
    let rows = query.select().await.map_err(crate::database_error)?;
    let read = |row: &laravel::db::Row| -> store::Result<(Merged, Option<String>, Cursor)> {
        let merged_at = store::parse_time(&row.try_get::<String>(3)?)?;
        Ok((
            Merged {
                id: row.try_get(0)?,
                commit: row.try_get(1)?,
                at: merged_at,
                deployed: row.try_get(4)?,
                deploy_commit: row.try_get(5)?,
            },
            row.try_get(2)?,
            (row.try_get(3)?, row.try_get(0)?),
        ))
    };
    let mut tasks = Vec::with_capacity(rows.len());
    let mut last = None;
    for row in &rows {
        let (task, recorded, at) = read(row)?;
        last = Some(at);
        if !superseded(recorded.as_deref(), &event.release_id) {
            tasks.push(task);
        }
    }
    let full = i64::try_from(rows.len()).is_ok_and(|read| read >= page);
    Ok((tasks, last.filter(|_| full)))
}

/// What a release records on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Record {
    Verified,
    Failed,
    RolledBack,
    Untracked,
}

/// Records the release's outcome on task `task`, about release commit `commit`, unless the task changed since it was
/// read: a verified `deployed_at` or `untracked` outcome stays, and a rollback never undoes an outcome a later release
/// of the same kind recorded ([`superseded`], by release ID, so clock skew between releases does not matter). What a
/// production release delivers with it is recorded in the same transaction.
async fn record(
    task: i64,
    record: Record,
    event: &DeploymentSettled,
    commit: &str,
    delivery: Option<(&dyn Host, &Delivery)>,
) -> HostResult<()> {
    let settled = store::ts(event.settled_at);
    let now = store::ts(Utc::now());
    tasks::transaction(async {
        if record == Record::RolledBack {
            let recorded: Option<String> =
                store::sql("SELECT deploy_release_id FROM tasks WHERE id = ?1")?
                    .bind(task)
                    .scalar::<Option<String>>()
                    .await
                    .map_err(crate::database_error)?
                    .flatten();
            if superseded(recorded.as_deref(), &event.release_id) {
                return Ok(());
            }
        }
        let changed = match record {
            Record::Verified => store::sql(
                "UPDATE tasks SET deployed_at = ?2, deploy_commit = ?3, deploy_release_id = ?4,
                     deploy_outcome = 'verified', updated_at = ?5
                 WHERE id = ?1 AND merge_commit_sha IS NOT NULL AND deployed_at IS NULL
                   AND deploy_outcome IS NOT 'untracked'",
            )?
            .bind(task)
            .bind(&settled)
            .bind(commit)
            .bind(&event.release_id)
            .bind(&now),
            Record::Failed => store::sql(
                "UPDATE tasks SET deploy_commit = ?2, deploy_release_id = ?3, deploy_outcome = 'failed',
                     updated_at = ?4
                 WHERE id = ?1 AND merge_commit_sha IS NOT NULL AND deployed_at IS NULL
                   AND deploy_outcome IS NOT 'untracked' AND deploy_release_id IS NOT ?3",
            )?
            .bind(task)
            .bind(commit)
            .bind(&event.release_id)
            .bind(&now),
            Record::RolledBack => store::sql(
                "UPDATE tasks SET deployed_at = NULL, deploy_commit = ?2, deploy_release_id = ?3,
                     deploy_outcome = 'rolled_back', updated_at = ?4
                 WHERE id = ?1 AND merge_commit_sha IS NOT NULL AND deploy_outcome IS NOT 'untracked'
                   AND deploy_release_id IS NOT ?3",
            )?
            .bind(task)
            .bind(commit)
            .bind(&event.release_id)
            .bind(&now),
            Record::Untracked => store::sql(
                "UPDATE tasks SET deployed_at = NULL, deploy_commit = NULL, deploy_release_id = NULL,
                     deploy_outcome = 'untracked', updated_at = ?2
                 WHERE id = ?1 AND merge_commit_sha IS NOT NULL AND deployed_at IS NULL
                   AND deploy_outcome IS NOT 'untracked'",
            )?
            .bind(task)
            .bind(&now),
        }
        .update()
        .await
        .map_err(crate::database_error)?;
        if changed > 0 {
            workflow::changed(task).await?;
            if let Some((host, delivery)) = delivery {
                delivery.record(host).await?;
            }
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::superseded;

    #[test]
    fn only_a_later_release_of_the_same_kind_supersedes() {
        assert!(superseded(Some("hub_release:9"), "hub_release:8"));
        assert!(!superseded(Some("hub_release:8"), "hub_release:8"));
        assert!(!superseded(Some("hub_release:7"), "hub_release:8"));
        assert!(!superseded(Some("deployment:9"), "hub_release:8"));
        assert!(!superseded(None, "deployment:1"));
        // A production release: a replay of it or of an earlier one, and a later one.
        assert!(superseded(Some("deployment:9"), "deployment:8"));
        assert!(!superseded(Some("deployment:8"), "deployment:8"));
        assert!(!superseded(Some("deployment:8"), "deployment:9"));
        assert!(!superseded(Some("hub_release:9"), "deployment:8"));
        assert!(!superseded(Some("nonsense"), "deployment:1"));
    }
}
