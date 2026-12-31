//! How long a merge took to reach production: from GitHub's time of the merge to the finish of the first production release
//! that has it.
//!
//! [`super::deploy`] follows each merge into the live releases of its Project, and this only uses what that finds out. After
//! each release of a live Instance, [`decide`] looks at the merges whose first production release is not decided yet, and at
//! the deploys of production Instances in the history ([`Host::production_releases`]). A default Instance, a rollback and a
//! Hub release are none of those, also where they verify a task. Whether a deploy has a merge is known from
//!
//! - its commit, when that is the merge commit itself,
//! - the release commit a task records (`deploy_commit`), which always has the merge, whichever Instance served it and
//!   whether it was verified, failed or rolled back,
//! - what GitHub answered about the two while the release was applied.
//!
//! GitHub is asked nothing more. The first release is known when every one between the merge and it is known not to have the
//! merge. Until then it stays open, and a later answer can still decide it, such as that of a rollback. `task_first_releases`
//! keeps up to when no release has the merge, and the decision, which counts once.

use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_extension::{Host, HostResult, ProductionRelease, ProductionReleases};

use super::full_commit;
use crate::{store, tasks};

/// A merge into the default branch at a time that GitHub gave, whose first production release is not decided.
struct Merge {
    commit: String,
    at: DateTime<Utc>,
    /// The release commit that a task of it records.
    deploy_commit: Option<String>,
    absent_until: Option<DateTime<Utc>>,
}

/// What the production releases say about a merge.
#[derive(Debug, PartialEq, Eq)]
enum Finding<'a> {
    /// This is the first one that has it.
    First(&'a ProductionRelease),
    /// One that finished before the merge has it, so no time can be measured.
    Early,
    /// No release up to then has it, and what the next one has is not known.
    AbsentUntil(DateTime<Utc>),
    /// Nothing new.
    Open,
}

/// Decides the first production release of each merge of `project` that enough is known of now. `answered` tells what GitHub
/// answered about whether a release commit, the second one, contains a merge commit.
pub(super) async fn decide(
    host: &dyn Host,
    project: i64,
    answered: impl Fn(&str, &str) -> Option<bool>,
) -> HostResult<()> {
    let releases = host.production_releases(project).await?;
    if releases.found.is_empty() {
        return Ok(());
    }
    for merge in open(project, &releases).await? {
        let has = |release: &str| {
            if release == merge.commit || merge.deploy_commit.as_deref() == Some(release) {
                Some(true)
            } else {
                answered(&merge.commit, release)
            }
        };
        match find(&releases, merge.at, merge.absent_until, has) {
            Finding::First(release) => record(host, project, &merge, Some(release)).await?,
            Finding::Early => record(host, project, &merge, None).await?,
            Finding::AbsentUntil(until) => absent(project, &merge, until).await?,
            Finding::Open => {}
        }
    }
    Ok(())
}

/// The merges of `project` that `releases` can still decide: not those whose first releases the history may have lost.
async fn open(project: i64, releases: &ProductionReleases) -> HostResult<Vec<Merge>> {
    let rows = store::sql(
        "SELECT t.merge_commit_sha, t.merge_time, t.deploy_commit, f.absent_until
         FROM tasks t LEFT JOIN task_first_releases f
             ON f.project_id = t.project_id AND f.merge_commit_sha = t.merge_commit_sha
         WHERE t.project_id = ?1 AND t.parent_id IS NULL AND t.merged_at IS NOT NULL AND t.merge_commit_sha IS NOT NULL
           AND t.merge_time IS NOT NULL AND f.judged_at IS NULL
           AND (?2 IS NULL OR t.merge_time > ?2 OR f.absent_until >= ?2)
         ORDER BY t.id",
    )?
    .bind(project)
    .bind(releases.complete_since.map(store::ts))
    .select()
    .await
    .map_err(crate::database_error)?;
    let read = |row: &laravel::db::Row| -> store::Result<Merge> {
        let absent_until: Option<String> = row.try_get(3)?;
        Ok(Merge {
            commit: row.try_get(0)?,
            at: store::parse_time(&row.try_get::<String>(1)?)?,
            deploy_commit: row.try_get(2)?,
            absent_until: absent_until.as_deref().map(store::parse_time).transpose()?,
        })
    };
    Ok(rows.iter().map(read).collect::<store::Result<_>>()?)
}

/// What `releases` say about a merge at `merged_at` that none up to `absent_until` has. `has` tells whether a commit has it,
/// when that is known.
fn find(
    releases: &ProductionReleases,
    merged_at: DateTime<Utc>,
    absent_until: Option<DateTime<Utc>>,
    has: impl Fn(&str) -> Option<bool>,
) -> Finding<'_> {
    // A commit that is not whole names none.
    let has = |release: &ProductionRelease| {
        let commit = release.commit.as_deref().and_then(full_commit)?;
        has(&commit)
    };
    let mut early = releases.found.iter();
    if early.any(|one| one.finished_at < merged_at && has(one) == Some(true)) {
        return Finding::Early;
    }
    let open = |at: DateTime<Utc>| at >= merged_at && absent_until.is_none_or(|until| at > until);
    if releases.complete_since.is_some_and(open) {
        return Finding::Open;
    }
    let mut finding = Finding::Open;
    for release in releases.found.iter().filter(|one| open(one.finished_at)) {
        match has(release) {
            Some(true) => return Finding::First(release),
            Some(false) => finding = Finding::AbsentUntil(release.finished_at),
            None => break,
        }
    }
    finding
}

/// Decides the first release of `merge`, once, and counts the time to it: two tasks of one merge, a replay and a later
/// delivery find it decided.
async fn record(
    host: &dyn Host,
    project: i64,
    merge: &Merge,
    first: Option<&ProductionRelease>,
) -> HostResult<()> {
    tasks::transaction(async {
        let decided = store::sql(
            "INSERT INTO task_first_releases (project_id, merge_commit_sha, merged_at, judged_at, release_id,
                 release_commit, released_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT DO UPDATE SET merged_at = excluded.merged_at, judged_at = excluded.judged_at,
                 release_id = excluded.release_id, release_commit = excluded.release_commit,
                 released_at = excluded.released_at
             WHERE judged_at IS NULL",
        )?
        .bind(project)
        .bind(&merge.commit)
        .bind(store::ts(merge.at))
        .bind(store::ts(Utc::now()))
        .bind(first.map(|release| &release.release_id))
        .bind(first.and_then(|release| release.commit.as_ref()))
        .bind(first.map(|release| store::ts(release.finished_at)))
        .update()
        .await
        .map_err(crate::database_error)?;
        let delay = |release: &ProductionRelease| -> Option<Duration> {
            (release.finished_at - merge.at).to_std().ok()
        };
        match first.and_then(delay) {
            Some(delay) if decided > 0 => host.count_delivered_merge(project, delay).await,
            _ => Ok(()),
        }
    })
    .await
}

/// Remembers that no production release up to `until` has `merge`.
async fn absent(project: i64, merge: &Merge, until: DateTime<Utc>) -> HostResult<()> {
    store::sql(
        "INSERT INTO task_first_releases (project_id, merge_commit_sha, merged_at, absent_until)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT DO UPDATE SET absent_until = excluded.absent_until WHERE judged_at IS NULL",
    )?
    .bind(project)
    .bind(&merge.commit)
    .bind(store::ts(merge.at))
    .bind(store::ts(until))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;

    use super::*;

    const HAS: &str = "1111111111111111111111111111111111111111";
    const LACKS: &str = "2222222222222222222222222222222222222222";
    const UNKNOWN: &str = "3333333333333333333333333333333333333333";

    /// What `deploys`, each a minute and a commit, say about a merge at minute 10: the minute of the first release that has
    /// it, or the finding.
    fn found(
        deploys: &[(i64, &str)],
        absent_until: Option<i64>,
        complete_since: Option<i64>,
    ) -> String {
        let at = |minute| DateTime::UNIX_EPOCH + TimeDelta::minutes(minute);
        let releases = ProductionReleases {
            found: deploys
                .iter()
                .map(|(minute, commit)| ProductionRelease {
                    release_id: minute.to_string(),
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
        match find(&releases, at(10), absent_until.map(at), has) {
            Finding::First(release) => format!("first {}", release.release_id),
            Finding::Early => "early".into(),
            Finding::AbsentUntil(until) => {
                format!("absent {}", (until - DateTime::UNIX_EPOCH).num_minutes())
            }
            Finding::Open => "open".into(),
        }
    }

    #[test]
    fn the_first_release_is_known_only_when_every_one_before_it_was_decided() {
        assert_eq!(found(&[(12, HAS)], None, None), "first 12");
        assert_eq!(found(&[(12, LACKS), (15, HAS)], None, None), "first 15");
        // The same commit went out again before the merge was recorded.
        assert_eq!(found(&[(12, HAS), (15, HAS)], None, None), "first 12");
        assert_eq!(found(&[(12, UNKNOWN), (15, HAS)], None, None), "open");
        assert_eq!(
            found(&[(12, LACKS), (15, UNKNOWN)], None, None),
            "absent 12"
        );
        // What is decided needs no second look, and what finished before the merge does not matter.
        assert_eq!(
            found(&[(12, UNKNOWN), (15, HAS)], Some(12), None),
            "first 15"
        );
        assert_eq!(found(&[(9, UNKNOWN), (15, HAS)], None, None), "first 15");
        // Unless it has the merge: then the times are of no use, also for the next one.
        assert_eq!(found(&[(9, HAS)], None, None), "early");
        assert_eq!(found(&[(9, HAS), (15, HAS)], None, None), "early");
        // The history dropped releases after the merge, unless they were decided.
        assert_eq!(found(&[(15, HAS)], None, Some(14)), "open");
        assert_eq!(found(&[(15, HAS)], Some(14), Some(14)), "first 15");
        assert_eq!(found(&[(15, HAS)], None, Some(9)), "first 15");
        // A truncated commit is none.
        assert_eq!(found(&[(12, &HAS[..12])], None, None), "open");
        assert_eq!(found(&[(12, &HAS[..12]), (15, HAS)], None, None), "open");
    }
}
