//! Post-merge deployment verification (`task/publish-and-merge`): what became of a merged task's commit in its Project's
//! live release. The task Instance still goes at the merge; this only follows the commit.
//!
//! The merge records `merge_commit_sha`, the commit GitHub's merge created on the default branch. Each live release
//! that settles ([`DeploymentSettled`]) is then checked against the merged tasks of its Project, by GitHub's compare of
//! the two commits ([`Host::commit_is_ancestor`]):
//!
//! - `verified` release of `T`: each merged task not yet deployed whose commit `T` contains records `deployed_at`,
//!   `deploy_commit = T`, its release and `deploy_outcome = verified`. A recorded `deployed_at` is never overwritten.
//! - `failed` release of `T` over the serving `B`: each merged task not yet deployed whose commit `T` contains and `B`
//!   does not (or with no `B`, a first release) records `deploy_outcome = failed`; `deployed_at` stays empty.
//! - `rolled_back` from `B` to `T`: each merged task whose commit `B` contains and `T` does not clears `deployed_at`
//!   and records `deploy_outcome = rolled_back` with `deploy_commit = B`. A later verified release verifies it again.
//!
//! A compare GitHub could not answer changes nothing. A Project on the Gateway's release repository (Orbit itself)
//! deploys through `gateway.release`, so only Gateway releases verify its tasks, never its default Instance; every
//! other Project follows its production Instance, or its default when it has none. A task merged before
//! `merge_commit_sha` was recorded is never looked at.
//!
//! The signal can be lost to a Gateway restart, and `gateway.release` restarts the Gateway itself, so Gateway start
//! replays the latest settled releases ([`reconcile_deployments`]); so does a newly recorded merge for its Project
//! ([`after_merge`]), in case its release settled before the merge webhook arrived. Releases apply one at a time, and a
//! replayed release never changes a task whose outcome a later release of the same kind recorded.

use chrono::{TimeDelta, Utc};
use orbit_extension::{DeploymentOutcome, DeploymentSettled, DeploymentSource, Host, HostResult};

use crate::{SLUG, store, tasks, workflow};

/// One release applies at a time, so an older one never interleaves with a newer one.
static APPLY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// How far back a release looks for merged tasks, and how many it looks at, newest merge first.
const WINDOW: TimeDelta = TimeDelta::days(90);
const PENDING: i64 = 200;

/// A live release settled.
pub(crate) async fn settled(host: &dyn Host, event: &DeploymentSettled) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let _serial = APPLY.lock().await;
    apply(host, event, None).await
}

/// At Gateway start: the latest settled releases apply again, oldest first, as their signal may have been lost.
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
    let release_projects = host.gateway_release_projects().await?;
    let projects = match event.source {
        DeploymentSource::GatewayRelease => release_projects,
        DeploymentSource::InstanceDeploy => event
            .project_id
            .filter(|project| !release_projects.contains(project))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    for project in projects {
        if only.is_none_or(|only| only == project) {
            apply_to(host, event, project).await?;
        }
    }
    Ok(())
}

/// A merged task a release may concern.
struct Merged {
    id: i64,
    commit: String,
}

/// Whether `recorded`, the release whose outcome a task carries, is a later release of the same kind than `release`:
/// replayed at Gateway start, an older release never undoes a newer one's outcome.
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

async fn apply_to(host: &dyn Host, event: &DeploymentSettled, project: i64) -> HostResult<()> {
    let target = event.target_commit.as_deref();
    let displaced = event.displaced_commit.as_deref();
    match event.outcome {
        DeploymentOutcome::Verified => {
            let Some(target) = target else {
                return Ok(());
            };
            for task in undeployed(project, event).await? {
                if contains(host, project, &task.commit, target).await == Some(true) {
                    record(task.id, Record::Verified, event, target).await?;
                }
            }
        }
        DeploymentOutcome::Failed => {
            let Some(target) = target else {
                return Ok(());
            };
            for task in undeployed(project, event).await? {
                if contains(host, project, &task.commit, target).await == Some(true)
                    && not_in(host, project, &task.commit, displaced).await
                {
                    record(task.id, Record::Failed, event, target).await?;
                }
            }
        }
        DeploymentOutcome::RolledBack => {
            let Some(bad) = displaced else {
                return Ok(());
            };
            for task in rollback_candidates(project, event).await? {
                if contains(host, project, &task.commit, bad).await == Some(true)
                    && not_in(host, project, &task.commit, target).await
                {
                    record(task.id, Record::RolledBack, event, bad).await?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Whether `release` contains `commit`; `None` when GitHub could not tell.
async fn contains(host: &dyn Host, project: i64, commit: &str, release: &str) -> Option<bool> {
    if commit == release {
        return Some(true);
    }
    match host.commit_is_ancestor(project, commit, release).await {
        Ok(answer) => answer,
        Err(error) => {
            tracing::warn!(
                project,
                code = error.code,
                "Could not compare a merged commit with a release"
            );
            None
        }
    }
}

/// `commit` is known not to be in `baseline`, or there was no baseline (a first release).
async fn not_in(host: &dyn Host, project: i64, commit: &str, baseline: Option<&str>) -> bool {
    match baseline {
        None => true,
        Some(baseline) => contains(host, project, commit, baseline).await == Some(false),
    }
}

/// The Project's merged tasks with a recorded merge commit and no `deployed_at`, that this release has not already
/// judged.
async fn undeployed(project: i64, event: &DeploymentSettled) -> HostResult<Vec<Merged>> {
    rows(
        store::sql(
            "SELECT id, merge_commit_sha, deploy_release_id FROM tasks
             WHERE project_id = ?1 AND parent_id IS NULL AND merged_at IS NOT NULL AND merged_at >= ?2
               AND merge_commit_sha IS NOT NULL AND deployed_at IS NULL AND deploy_release_id IS NOT ?3
             ORDER BY merged_at DESC, id DESC LIMIT ?4",
        )?
        .bind(project)
        .bind(store::ts(event.settled_at - WINDOW))
        .bind(&event.release_id)
        .bind(PENDING),
        &event.release_id,
    )
    .await
}

/// The Project's merged tasks with a recorded merge commit that a rollback may concern: not already rolled back by it,
/// and not verified by a release that settled after it.
async fn rollback_candidates(project: i64, event: &DeploymentSettled) -> HostResult<Vec<Merged>> {
    rows(
        store::sql(
            "SELECT id, merge_commit_sha, deploy_release_id FROM tasks
             WHERE project_id = ?1 AND parent_id IS NULL AND merged_at IS NOT NULL AND merged_at >= ?2
               AND merge_commit_sha IS NOT NULL AND deploy_release_id IS NOT ?3
               AND (deployed_at IS NULL OR deployed_at <= ?4)
             ORDER BY merged_at DESC, id DESC LIMIT ?5",
        )?
        .bind(project)
        .bind(store::ts(event.settled_at - WINDOW))
        .bind(&event.release_id)
        .bind(store::ts(event.settled_at))
        .bind(PENDING),
        &event.release_id,
    )
    .await
}

/// The tasks `query` reads, but those whose outcome a later release than `release` recorded.
async fn rows(query: laravel::db::Query<'_>, release: &str) -> HostResult<Vec<Merged>> {
    let mut out = Vec::new();
    for row in query.select().await.map_err(crate::database_error)? {
        let recorded: Option<String> = row.try_get(2).map_err(crate::database_error)?;
        if !superseded(recorded.as_deref(), release) {
            out.push(Merged {
                id: row.try_get(0).map_err(crate::database_error)?,
                commit: row.try_get(1).map_err(crate::database_error)?,
            });
        }
    }
    Ok(out)
}

/// What a release records on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Record {
    Verified,
    Failed,
    RolledBack,
}

/// Records the release's outcome on task `task`, about release commit `commit`, unless the task changed since it was
/// read: a verified `deployed_at` stays, and a rollback never clears one a later release recorded.
async fn record(
    task: i64,
    record: Record,
    event: &DeploymentSettled,
    commit: &str,
) -> HostResult<()> {
    let settled = store::ts(event.settled_at);
    tasks::transaction(async {
        let query = match record {
            Record::Verified => store::sql(
                "UPDATE tasks SET deployed_at = ?2, deploy_commit = ?3, deploy_release_id = ?4,
                     deploy_outcome = 'verified', updated_at = ?5
                 WHERE id = ?1 AND merge_commit_sha IS NOT NULL AND deployed_at IS NULL",
            )?,
            Record::Failed => store::sql(
                "UPDATE tasks SET deploy_commit = ?3, deploy_release_id = ?4, deploy_outcome = 'failed',
                     updated_at = ?5
                 WHERE id = ?1 AND merge_commit_sha IS NOT NULL AND deployed_at IS NULL
                   AND deploy_release_id IS NOT ?4 AND ?2 IS NOT NULL",
            )?,
            Record::RolledBack => store::sql(
                "UPDATE tasks SET deployed_at = NULL, deploy_commit = ?3, deploy_release_id = ?4,
                     deploy_outcome = 'rolled_back', updated_at = ?5
                 WHERE id = ?1 AND merge_commit_sha IS NOT NULL AND deploy_release_id IS NOT ?4
                   AND (deployed_at IS NULL OR deployed_at <= ?2)",
            )?,
        };
        let changed = query
            .bind(task)
            .bind(&settled)
            .bind(commit)
            .bind(&event.release_id)
            .bind(store::ts(Utc::now()))
            .update()
            .await
            .map_err(crate::database_error)?;
        if changed > 0 {
            workflow::changed(task).await?;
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
        assert!(superseded(Some("gateway_release:9"), "gateway_release:8"));
        assert!(!superseded(Some("gateway_release:8"), "gateway_release:8"));
        assert!(!superseded(Some("gateway_release:7"), "gateway_release:8"));
        assert!(!superseded(Some("deployment:9"), "gateway_release:8"));
        assert!(!superseded(None, "deployment:1"));
        assert!(!superseded(Some("nonsense"), "deployment:1"));
    }
}
