//! How long a merge took to reach production: from `merged_at` to the finish of the first production release that has it.
//!
//! [`super::deploy`] decides whether a release has a merge, and this asks GitHub nothing more. It only follows those
//! decisions for the deploys of production Instances ([`Host::production_releases`]), so a default Instance, a rollback and a
//! Hub release never count, also where they verify a task.
//!
//! A task's own `deployed_at` does not tell the first release: a rollback clears it, and a release that GitHub could not be
//! asked about, or whose signal was lost, leaves it to a later one. So `task_first_releases` has a row for each merge. It
//! holds up to when every production release is known not to have the merge, and then the first one that has it. That is only
//! known when each release between the two was decided. Otherwise the first release stays unknown, and nothing is counted.

use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_extension::{DeploymentOutcome, DeploymentSettled, DeploymentSource, Host, HostResult};
use orbit_extension::{ProductionRelease, ProductionReleases};

use super::{deploy::Merged, full_commit};
use crate::store;

/// A verified production release, among the others of its Project.
pub(super) struct Production {
    project: i64,
    releases: ProductionReleases,
    /// The place of the release in [`ProductionReleases::found`].
    own: usize,
}

/// What a verified production release says about a merge that it has.
pub(super) struct Delivery {
    project: i64,
    commit: String,
    merged_at: DateTime<Utc>,
    /// The first production release that has it, unless that is not known.
    first: Option<ProductionRelease>,
}

impl Production {
    /// `event` as a production release of `project`; `None` when it is none.
    pub(super) async fn of(
        host: &dyn Host,
        project: i64,
        event: &DeploymentSettled,
    ) -> HostResult<Option<Self>> {
        if (event.source, event.outcome)
            != (
                DeploymentSource::InstanceDeploy,
                DeploymentOutcome::Verified,
            )
        {
            return Ok(None);
        }
        let releases = host.production_releases(project).await?;
        let mut found = releases.found.iter();
        let own = found.position(|one| one.release_id == event.release_id);
        Ok(own.map(|own| Self {
            project,
            releases,
            own,
        }))
    }

    /// The release has `merge`: which one had it first. `has` tells what is already known of another release commit.
    pub(super) async fn delivers(
        &self,
        merge: &Merged,
        has: impl Fn(&str) -> Option<bool>,
    ) -> HostResult<Delivery> {
        let absent_until = self.absent_until(merge).await?;
        let first = first(&self.releases, self.own, merge.at, absent_until, has);
        Ok(Delivery {
            project: self.project,
            commit: merge.commit.clone(),
            merged_at: merge.at,
            first: first.cloned(),
        })
    }

    /// The release does not have `merge`. Remembers that when the same is known of every one before it.
    pub(super) async fn lacks(
        &self,
        merge: &Merged,
        has: impl Fn(&str) -> Option<bool>,
    ) -> HostResult<()> {
        let absent_until = self.absent_until(merge).await?;
        // With every earlier one known to lack it, the search gets as far as this one.
        let reached = first(&self.releases, self.own, merge.at, absent_until, has);
        let own = &self.releases.found[self.own];
        if reached != Some(own) {
            return Ok(());
        }
        store::sql(
            "INSERT INTO task_first_releases (project_id, merge_commit_sha, merged_at, absent_until)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT DO UPDATE SET absent_until = excluded.absent_until WHERE judged_at IS NULL",
        )?
        .bind(self.project)
        .bind(&merge.commit)
        .bind(store::ts(merge.at))
        .bind(store::ts(own.finished_at))
        .statement()
        .await
        .map_err(crate::database_error)?;
        Ok(())
    }

    async fn absent_until(&self, merge: &Merged) -> HostResult<Option<DateTime<Utc>>> {
        let until = store::sql(
            "SELECT absent_until FROM task_first_releases WHERE project_id = ?1 AND merge_commit_sha = ?2",
        )?
        .bind(self.project)
        .bind(&merge.commit)
        .scalar::<Option<String>>()
        .await
        .map_err(crate::database_error)?
        .flatten();
        Ok(until.as_deref().map(store::parse_time).transpose()?)
    }
}

impl Delivery {
    /// Decides the first release of the merge, once, and counts the time to it when it is known. Joins the caller's
    /// transaction, last: two tasks of one merge, a replay and a later delivery find it decided.
    pub(super) async fn record(&self, host: &dyn Host) -> HostResult<()> {
        let first = self.first.as_ref();
        let decided = store::sql(
            "INSERT INTO task_first_releases (project_id, merge_commit_sha, merged_at, judged_at, release_id,
                 release_commit, released_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT DO UPDATE SET judged_at = excluded.judged_at, release_id = excluded.release_id,
                 release_commit = excluded.release_commit, released_at = excluded.released_at
             WHERE judged_at IS NULL",
        )?
        .bind(self.project)
        .bind(&self.commit)
        .bind(store::ts(self.merged_at))
        .bind(store::ts(Utc::now()))
        .bind(first.map(|release| &release.release_id))
        .bind(first.and_then(|release| release.commit.as_ref()))
        .bind(first.map(|release| store::ts(release.finished_at)))
        .update()
        .await
        .map_err(crate::database_error)?;
        match first.and_then(|release| self.delay(release)) {
            Some(delay) if decided > 0 => host.count_delivered_merge(self.project, delay).await,
            _ => Ok(()),
        }
    }

    /// `None` when the release finished before the merge.
    fn delay(&self, release: &ProductionRelease) -> Option<Duration> {
        (release.finished_at - self.merged_at).to_std().ok()
    }
}

/// The first of `releases` up to the one at `own` that has a merge of `merged_at`, when `own` has it and no release up to
/// `absent_until` does. `has` tells what is known of the commits in between. `None` when one of them is not known, when the
/// history can have lost one, or when `own` finished before the merge.
fn first(
    releases: &ProductionReleases,
    own: usize,
    merged_at: DateTime<Utc>,
    absent_until: Option<DateTime<Utc>>,
    has: impl Fn(&str) -> Option<bool>,
) -> Option<&ProductionRelease> {
    let open = |at: DateTime<Utc>| at >= merged_at && absent_until.is_none_or(|until| at > until);
    if releases.complete_since.is_some_and(open) {
        return None;
    }
    let before = releases.found[..own].iter();
    for release in before.filter(|release| open(release.finished_at)) {
        let commit = release.commit.as_deref().and_then(full_commit)?;
        if has(&commit)? {
            return Some(release);
        }
    }
    let own = &releases.found[own];
    own.commit.as_deref().and_then(full_commit)?;
    open(own.finished_at).then_some(own)
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use super::*;

    const HAS: &str = "1111111111111111111111111111111111111111";
    const LACKS: &str = "2222222222222222222222222222222222222222";
    const UNKNOWN: &str = "3333333333333333333333333333333333333333";

    /// The first release, by its place, of a merge at minute 10 whose own release is the last of `deploys`, each a minute
    /// and a commit.
    fn place(
        deploys: &[(i64, &str)],
        absent_until: Option<i64>,
        complete_since: Option<i64>,
    ) -> Option<usize> {
        let at = |minute| DateTime::UNIX_EPOCH + TimeDelta::minutes(minute);
        let found = deploys.iter().enumerate();
        let releases = ProductionReleases {
            found: found
                .map(|(place, (minute, commit))| ProductionRelease {
                    release_id: place.to_string(),
                    commit: Some((*commit).to_owned()),
                    finished_at: at(*minute),
                })
                .collect(),
            complete_since: complete_since.map(at),
        };
        let has = |commit: &str| match commit {
            HAS => Some(true),
            LACKS => Some(false),
            _ => None,
        };
        let own = deploys.len() - 1;
        first(&releases, own, at(10), absent_until.map(at), has)
            .map(|one| one.release_id.parse().unwrap())
    }

    #[test]
    fn the_first_release_is_known_only_when_every_one_before_it_was_decided() {
        assert_eq!(place(&[(12, HAS)], None, None), Some(0));
        assert_eq!(place(&[(12, LACKS), (15, HAS)], None, None), Some(1));
        // The same commit went out again before the merge was recorded.
        assert_eq!(place(&[(12, HAS), (15, HAS)], None, None), Some(0));
        assert_eq!(place(&[(12, UNKNOWN), (15, HAS)], None, None), None);
        // What is decided needs no second look, and what finished before the merge does not matter.
        assert_eq!(place(&[(12, UNKNOWN), (15, HAS)], Some(12), None), Some(1));
        assert_eq!(place(&[(9, UNKNOWN), (15, HAS)], None, None), Some(1));
        // A release that finished before the merge measures nothing.
        assert_eq!(place(&[(9, HAS)], None, None), None);
        // The history dropped releases after the merge, unless they were decided.
        assert_eq!(place(&[(15, HAS)], None, Some(14)), None);
        assert_eq!(place(&[(15, HAS)], Some(14), Some(14)), Some(0));
        assert_eq!(place(&[(15, HAS)], None, Some(9)), Some(0));
        // A truncated commit is none.
        assert_eq!(place(&[(12, &HAS[..12])], None, None), None);
        assert_eq!(place(&[(12, &HAS[..12]), (15, HAS)], None, None), None);
    }
}
