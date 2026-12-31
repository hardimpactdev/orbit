//! How long a merge took to reach production: from GitHub's time of the merge to the finish of the first production release
//! that has it.
//!
//! [`super::deploy`] follows each merge into the live releases of its Project, and this only uses what that finds out. A
//! production release is a deploy of a production Instance that succeeded ([`Host::production_releases`]). A default Instance,
//! a rollback and a Hub release are none, also where they verify a task. Whether a production release has a merge is known from
//!
//! - its commit, when that is the merge commit itself,
//! - the release commit a task records (`deploy_commit`), which always has the merge, whichever Instance served it and
//!   whether it was verified, failed or rolled back,
//! - what GitHub answered about the two while a release was applied.
//!
//! GitHub is asked nothing more. All of that passes: a task records its next release, an answer is gone with the event, and
//! the history drops old deploys. So `task_release_findings` keeps what was found out about each merge, whether or not its time
//! is known yet. The first release is decided once the time is known and every release between the merge and it is known not to
//! have the merge. Until then it stays open, and a later finding or the time can still decide it. A decision counts once.

use std::{collections::BTreeMap, time::Duration};

use chrono::{DateTime, Utc};
use orbit_extension::{Host, HostResult, ProductionReleases};

use super::full_commit;
use crate::{store, tasks};

/// A merge into the default branch whose first production release is not decided.
#[derive(Default)]
struct Merge {
    /// When GitHub says that it merged.
    at: Option<DateTime<Utc>>,
    /// The release commits that its tasks record.
    deployed: Vec<String>,
    findings: Vec<Finding>,
}

/// What is known about production releases and a merge.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    /// Whether the release has the merge. If not, no release after [`Self::since`] and up to this one has it.
    contained: bool,
    release_id: String,
    release_commit: String,
    /// The finish of the release before, or how far back the history went. `None` when there was none before.
    since: Option<DateTime<Utc>>,
    finished_at: DateTime<Utc>,
}

impl Finding {
    /// Whether it says that no release that finished at `at` has the merge.
    fn rules_out(&self, at: DateTime<Utc>) -> bool {
        !self.contained && at <= self.finished_at && self.since.is_none_or(|since| since < at)
    }
}

/// What the findings about a merge decide.
#[derive(Debug, PartialEq, Eq)]
enum Decision<'a> {
    /// This is the first release that has it.
    First(&'a Finding),
    /// The first one that has it finished before the merge, so no time can be measured.
    Early,
    Open,
}

/// Records what is known now about the undecided merges of `project`, and decides those it is enough for. `answered` tells
/// what GitHub answered about whether a release commit, the second one, contains a merge commit.
pub(super) async fn decide(
    host: &dyn Host,
    project: i64,
    answered: impl Fn(&str, &str) -> Option<bool>,
) -> HostResult<()> {
    let releases = host.production_releases(project).await?;
    let mut findings = findings(project).await?;
    if releases.found.is_empty() && findings.is_empty() {
        return Ok(());
    }
    for (commit, mut merge) in undecided(project).await? {
        merge.findings = findings.remove(&commit).unwrap_or_default();
        let has = |release: &str| {
            if release == commit || merge.deployed.iter().any(|one| one == release) {
                Some(true)
            } else {
                answered(&commit, release)
            }
        };
        for (replaced, finding) in find(&mut merge.findings, &releases, has) {
            keep(project, &commit, replaced.as_deref(), &finding).await?;
        }
        let Some(at) = merge.at else { continue };
        match judge(&merge.findings, at) {
            Decision::First(first) => record(host, project, &commit, at, Some(first)).await?,
            Decision::Early => record(host, project, &commit, at, None).await?,
            Decision::Open => {}
        }
    }
    Ok(())
}

/// Adds to `findings` what `has` tells about `releases`, up to the first one that has the merge: what comes after it does not
/// matter. Answers each new finding, and the release of the one whose place it takes.
fn find(
    findings: &mut Vec<Finding>,
    releases: &ProductionReleases,
    has: impl Fn(&str) -> Option<bool>,
) -> Vec<(Option<String>, Finding)> {
    let mut new = Vec::new();
    let mut before = None;
    for release in &releases.found {
        let at = release.finished_at;
        // The history of another Instance can have lost a release since the one before.
        let lost = releases.complete_since.map(|since| since.min(at));
        let since = before.replace(at).max(lost);
        if findings
            .iter()
            .any(|one| one.contained && one.finished_at <= at)
        {
            break;
        }
        let known = |one: &Finding| one.rules_out(at) || one.release_id == release.release_id;
        if findings.iter().any(known) {
            continue;
        }
        // A commit that is not whole names none.
        let commit = release.commit.as_deref().and_then(full_commit);
        let Some(commit) = commit else { continue };
        let Some(contained) = has(&commit) else {
            continue;
        };
        let mut finding = Finding {
            contained,
            release_id: release.release_id.clone(),
            release_commit: commit,
            since,
            finished_at: at,
        };
        // One that goes on where another one without the merge ends is one with it.
        let joined = since.filter(|_| !contained);
        let joined = joined.and_then(|since| findings.iter().position(|one| one.rules_out(since)));
        let replaced = joined.map(|place| {
            let other = findings.remove(place);
            finding.since = other.since;
            other.release_id
        });
        findings.push(finding.clone());
        new.push((replaced, finding));
    }
    new
}

/// What `findings` decide about a merge at `merged_at`.
fn judge(findings: &[Finding], merged_at: DateTime<Utc>) -> Decision<'_> {
    let with = findings.iter().filter(|one| one.contained);
    let Some(first) = with.min_by_key(|one| one.finished_at) else {
        return Decision::Open;
    };
    if first.finished_at < merged_at {
        return Decision::Early;
    }
    // Back from the release to the merge, without a gap.
    let mut before = first.since;
    while let Some(at) = before.filter(|at| *at >= merged_at) {
        let Some(without) = findings.iter().find(|one| one.rules_out(at)) else {
            return Decision::Open;
        };
        before = without.since;
    }
    Decision::First(first)
}

/// The findings about the merges of `project`, by merge commit.
async fn findings(project: i64) -> HostResult<BTreeMap<String, Vec<Finding>>> {
    let rows = store::sql(
        "SELECT merge_commit_sha, contained, release_id, release_commit, since, finished_at FROM task_release_findings
         WHERE project_id = ?1",
    )?
    .bind(project)
    .select()
    .await
    .map_err(crate::database_error)?;
    let mut found: BTreeMap<String, Vec<Finding>> = BTreeMap::new();
    let read = |row: &laravel::db::Row| -> store::Result<(String, Finding)> {
        let since: Option<String> = row.try_get(4)?;
        let finding = Finding {
            contained: row.try_get(1)?,
            release_id: row.try_get(2)?,
            release_commit: row.try_get(3)?,
            since: since.as_deref().map(store::parse_time).transpose()?,
            finished_at: store::parse_time(&row.try_get::<String>(5)?)?,
        };
        Ok((row.try_get(0)?, finding))
    };
    for row in &rows {
        let (commit, finding) = read(row)?;
        found.entry(commit).or_default().push(finding);
    }
    Ok(found)
}

/// The merges of `project` whose first release is not decided, by merge commit. Two tasks can have the same merge.
async fn undecided(project: i64) -> HostResult<BTreeMap<String, Merge>> {
    let rows = store::sql(
        "SELECT t.merge_commit_sha, t.merge_time, t.deploy_commit FROM tasks t
         WHERE t.project_id = ?1 AND t.parent_id IS NULL AND t.merged_at IS NOT NULL AND t.merge_commit_sha IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM task_first_releases f
                           WHERE f.project_id = t.project_id AND f.merge_commit_sha = t.merge_commit_sha)",
    )?
    .bind(project)
    .select()
    .await
    .map_err(crate::database_error)?;
    let mut merges: BTreeMap<String, Merge> = BTreeMap::new();
    let mut read = |row: &laravel::db::Row| -> store::Result<()> {
        let time: Option<String> = row.try_get(1)?;
        let time = time.as_deref().map(store::parse_time).transpose()?;
        let merge = merges.entry(row.try_get(0)?).or_default();
        merge.at = merge.at.or(time);
        merge.deployed.extend(row.try_get::<Option<String>>(2)?);
        Ok(())
    };
    for row in &rows {
        read(row)?;
    }
    Ok(merges)
}

/// Keeps `finding` about the merge `commit`, in the place of the one about the release `replaced`.
async fn keep(
    project: i64,
    commit: &str,
    replaced: Option<&str>,
    finding: &Finding,
) -> HostResult<()> {
    tasks::transaction(async {
        store::sql(
            "DELETE FROM task_release_findings WHERE project_id = ?1 AND merge_commit_sha = ?2 AND release_id = ?3",
        )?
        .bind(project)
        .bind(commit)
        .bind(replaced)
        .statement()
        .await
        .map_err(crate::database_error)?;
        store::sql(
            "INSERT OR REPLACE INTO task_release_findings (project_id, merge_commit_sha, release_id, release_commit, since,
                 finished_at, contained)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .bind(project)
        .bind(commit)
        .bind(&finding.release_id)
        .bind(&finding.release_commit)
        .bind(finding.since.map(store::ts))
        .bind(store::ts(finding.finished_at))
        .bind(finding.contained)
        .statement()
        .await
        .map_err(crate::database_error)?;
        Ok(())
    })
    .await
}

/// Decides the first release of the merge `commit` at `merged_at`, once, and counts the time to it. The findings about it have
/// done their work.
async fn record(
    host: &dyn Host,
    project: i64,
    commit: &str,
    merged_at: DateTime<Utc>,
    first: Option<&Finding>,
) -> HostResult<()> {
    tasks::transaction(async {
        let decided = store::sql(
            "INSERT INTO task_first_releases (project_id, merge_commit_sha, merged_at, judged_at, release_id,
                 release_commit, released_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT DO NOTHING",
        )?
        .bind(project)
        .bind(commit)
        .bind(store::ts(merged_at))
        .bind(store::ts(Utc::now()))
        .bind(first.map(|release| &release.release_id))
        .bind(first.map(|release| &release.release_commit))
        .bind(first.map(|release| store::ts(release.finished_at)))
        .update()
        .await
        .map_err(crate::database_error)?;
        store::sql("DELETE FROM task_release_findings WHERE project_id = ?1 AND merge_commit_sha = ?2")?
            .bind(project)
            .bind(commit)
            .statement()
            .await
            .map_err(crate::database_error)?;
        let delay = |release: &Finding| -> Option<Duration> {
            (release.finished_at - merged_at).to_std().ok()
        };
        match first.and_then(delay) {
            Some(delay) if decided > 0 => host.count_delivered_merge(project, delay).await,
            _ => Ok(()),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use orbit_extension::ProductionRelease;

    use super::*;

    const HAS: &str = "1111111111111111111111111111111111111111";
    const LACKS: &str = "2222222222222222222222222222222222222222";
    const UNKNOWN: &str = "3333333333333333333333333333333333333333";

    fn at(minute: i64) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + TimeDelta::minutes(minute)
    }

    /// Adds to `findings` what `deploys`, each a minute and a commit, tell about the merge.
    fn learn(findings: &mut Vec<Finding>, deploys: &[(i64, &str)], complete_since: Option<i64>) {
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
        find(findings, &releases, |commit| match commit {
            HAS => Some(true),
            LACKS => Some(false),
            _ => None,
        });
    }

    /// What `findings` say about a merge at minute 10.
    fn judged(findings: &[Finding]) -> String {
        match judge(findings, at(10)) {
            Decision::First(first) => format!("first {}", first.release_id),
            Decision::Early => "early".into(),
            Decision::Open => "open".into(),
        }
    }

    fn found(deploys: &[(i64, &str)], complete_since: Option<i64>) -> String {
        let mut findings = Vec::new();
        learn(&mut findings, deploys, complete_since);
        judged(&findings)
    }

    #[test]
    fn the_first_release_is_known_only_when_every_one_before_it_was_decided() {
        assert_eq!(found(&[(12, HAS)], None), "first 12");
        assert_eq!(found(&[(12, LACKS), (15, HAS)], None), "first 15");
        // The same commit went out again before the merge was recorded.
        assert_eq!(found(&[(12, HAS), (15, HAS)], None), "first 12");
        assert_eq!(found(&[(12, UNKNOWN), (15, HAS)], None), "open");
        assert_eq!(found(&[(12, LACKS), (15, UNKNOWN)], None), "open");
        assert_eq!(
            found(&[(11, LACKS), (12, UNKNOWN), (15, HAS)], None),
            "open"
        );
        // What finished before the merge does not matter, unless it has the merge: then the times are of no use, also for the
        // next one.
        assert_eq!(found(&[(9, UNKNOWN), (15, HAS)], None), "first 15");
        assert_eq!(found(&[(9, HAS)], None), "early");
        assert_eq!(found(&[(9, HAS), (15, HAS)], None), "early");
        // The history dropped releases after the merge.
        assert_eq!(found(&[(15, HAS)], Some(14)), "open");
        assert_eq!(found(&[(15, HAS)], Some(9)), "first 15");
        // Also between two that it still has, of another Instance.
        assert_eq!(found(&[(11, LACKS), (15, HAS)], Some(13)), "open");
        assert_eq!(found(&[(11, LACKS), (15, HAS)], Some(11)), "open");
        assert_eq!(found(&[(11, LACKS), (15, HAS)], Some(9)), "first 15");
        // A truncated commit is none.
        assert_eq!(found(&[(12, &HAS[..12])], None), "open");
        assert_eq!(found(&[(12, &HAS[..12]), (15, HAS)], None), "open");
    }

    /// What was found out stays known when it cannot be found out again, whatever comes in between.
    #[test]
    fn what_was_found_out_about_a_release_stays_known() {
        // One release after the other that lacks the merge is one finding.
        let mut findings = Vec::new();
        for history in [
            &[(8, UNKNOWN), (12, LACKS)][..],
            &[(8, UNKNOWN), (12, UNKNOWN), (13, LACKS)],
            &[(12, UNKNOWN), (13, UNKNOWN), (14, LACKS)],
        ] {
            learn(&mut findings, history, None);
            assert_eq!((findings.len(), &*judged(&findings)), (1, "open"));
        }
        learn(
            &mut findings,
            &[(13, UNKNOWN), (14, UNKNOWN), (15, HAS)],
            None,
        );
        assert_eq!(judged(&findings), "first 15");
        // Neither a later release nor the end of the history changes the first one.
        learn(&mut findings, &[(15, UNKNOWN), (20, HAS)], Some(15));
        learn(&mut findings, &[(30, LACKS)], Some(30));
        assert_eq!((findings.len(), &*judged(&findings)), (2, "first 15"));

        // The answer about one in between comes last, such as that of a rollback.
        let mut findings = Vec::new();
        learn(
            &mut findings,
            &[(12, LACKS), (13, UNKNOWN), (15, HAS)],
            None,
        );
        assert_eq!(judged(&findings), "open");
        let mut without = findings.clone();
        learn(
            &mut without,
            &[(12, UNKNOWN), (13, LACKS), (15, UNKNOWN)],
            None,
        );
        assert_eq!(judged(&without), "first 15");
        learn(
            &mut findings,
            &[(12, UNKNOWN), (13, HAS), (15, UNKNOWN)],
            None,
        );
        assert_eq!(judged(&findings), "first 13");

        // What the history lost since the last finding is not known.
        let mut findings = Vec::new();
        learn(&mut findings, &[(12, LACKS)], None);
        let mut lost = findings.clone();
        learn(&mut lost, &[(15, HAS)], Some(14));
        assert_eq!(judged(&lost), "open");
        learn(&mut findings, &[(15, HAS)], Some(12));
        assert_eq!(judged(&findings), "first 15");
    }
}
