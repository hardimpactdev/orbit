//! What is known of the source behind a Project's observation (`task_project_sources`): when it was last asked for, whether the
//! recorded inventory is what it had then, and which commits a push left behind.

use orbit_extension::{HostResult, ProjectFacts};
use orbit_proto::instance_check::Commit;

use super::{database_error, decode, encode, sql};

/// How many commits that were left behind are kept for a Project.
const KEPT: usize = 50;

/// What a signed webhook tells of a push to a Project's branch.
pub(crate) struct Push<'a> {
    pub(crate) branch: &'a str,
    pub(crate) before: Option<&'a Commit>,
    pub(crate) head: &'a Commit,
    /// GitHub's time of the push, in seconds. Deliveries can come late and out of order.
    pub(crate) pushed_at: Option<i64>,
}

/// The repository that an observation of `project` is recorded for: `owner/name` for one of the GitHub App, and host and path for
/// any other. `None` for a Project without a repository, which has nothing to observe.
pub(super) async fn repository(project: &ProjectFacts) -> HostResult<Option<String>> {
    if project.github_repository.is_some() {
        return Ok(project.github_repository.clone());
    }
    let identity = sql("SELECT repository_identity FROM projects WHERE id = ?1")?
        .bind(project.id)
        .scalar::<Option<String>>()
        .await
        .map_err(database_error)?;
    Ok(identity.flatten())
}

/// Every Project that has a repository.
pub(super) async fn projects() -> HostResult<Vec<i64>> {
    sql("SELECT id FROM projects WHERE repository_identity IS NOT NULL ORDER BY id")?
        .select()
        .await
        .map_err(database_error)?
        .iter()
        .map(|row| row.try_get(0).map_err(database_error))
        .collect()
}

/// The source that `project` is configured for.
pub(super) fn configured(project: &ProjectFacts, repository: &str) -> String {
    let branch = project.default_branch.as_deref().unwrap_or_default();
    format!("{repository} {branch}")
}

/// Whether the `source` of `project` was not asked for in the last `hours`.
pub(super) async fn is_due(project: i64, source: &str, hours: i64) -> HostResult<bool> {
    let recent = sql(
        "SELECT count(*) FROM task_project_sources
         WHERE project_id = ?1 AND attempted_source = ?2 AND julianday(attempted_at) > julianday('now') - ?3 / 24.0",
    )?
    .bind(project)
    .bind(source)
    .bind(hours)
    .scalar::<i64>()
    .await
    .map_err(database_error)?;
    Ok(recent == Some(0))
}

/// Records that `source` is asked for now. The next time does not depend on the answer: what a lockfile has must not show in when
/// anybody is asked.
pub(super) async fn attempt(project: i64, source: &str) -> HostResult<()> {
    sql(
        "INSERT INTO task_project_sources (project_id, attempted_at, attempted_source)
         VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?2)
         ON CONFLICT (project_id) DO UPDATE SET
            attempted_at = excluded.attempted_at,
            attempted_source = excluded.attempted_source",
    )?
    .bind(project)
    .bind(source)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// The commit that the source was at when it was last asked for. `None` when it could not be read.
pub(super) async fn read_commit(project: i64) -> HostResult<Option<String>> {
    let commit = sql("SELECT read_commit FROM task_project_sources WHERE project_id = ?1")?
        .bind(project)
        .scalar::<Option<String>>()
        .await
        .map_err(database_error)?;
    Ok(commit.flatten())
}

pub(super) async fn record_read(project: i64, commit: Option<&str>) -> HostResult<()> {
    sql("UPDATE task_project_sources SET read_commit = ?2 WHERE project_id = ?1")?
        .bind(project)
        .bind(commit)
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

/// The recorded findings stay to be seen, but nothing confirms them any more until the source is read again.
pub(super) async fn lose(project: i64) -> HostResult<()> {
    record_read(project, None).await?;
    sql("UPDATE task_project_observations SET evidence = NULL WHERE project_id = ?1")?
        .bind(project)
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

/// Whether a push left `commit` of `branch` behind.
pub(super) async fn is_superseded(project: i64, branch: &str, commit: &str) -> HostResult<bool> {
    let found = sql(
        "SELECT count(*) FROM task_project_sources s, json_each(s.superseded) c
         WHERE s.project_id = ?1 AND s.branch = ?2 AND c.value = ?3",
    )?
    .bind(project)
    .bind(branch)
    .bind(commit)
    .scalar::<i64>()
    .await
    .map_err(database_error)?;
    Ok(found != Some(0))
}

/// Whether the observation of `project` is of another commit of `branch` than `commit`.
pub(super) async fn has_other(project: i64, branch: &str, commit: &str) -> HostResult<bool> {
    let found = sql(
        "SELECT count(*) FROM task_project_observations WHERE project_id = ?1 AND branch = ?2 AND commit_sha <> ?3",
    )?
    .bind(project)
    .bind(branch)
    .bind(commit)
    .scalar::<i64>()
    .await
    .map_err(database_error)?;
    Ok(found != Some(0))
}

/// Records which commits `push` left behind, in the caller's transaction. Answers whether the source has to be read for it.
pub(super) async fn push(project: i64, push: &Push<'_>) -> HostResult<bool> {
    let row = sql(
        "SELECT pushed_commit, pushed_at, superseded FROM task_project_sources WHERE project_id = ?1 AND branch = ?2",
    )?
    .bind(project)
    .bind(push.branch)
    .select_one()
    .await
    .map_err(database_error)?;
    let (pushed, pushed_at, mut superseded) = match &row {
        Some(row) => (
            row.try_get::<Option<String>>(0).map_err(database_error)?,
            row.try_get::<Option<i64>>(1).map_err(database_error)?,
            decode::<Vec<String>>(&row.try_get::<String>(2).map_err(database_error)?)?,
        ),
        None => (None, None, Vec::new()),
    };
    let observed = sql(
        "SELECT commit_sha FROM task_project_observations WHERE project_id = ?1 AND branch = ?2",
    )?
    .bind(project)
    .bind(push.branch)
    .scalar::<String>()
    .await
    .map_err(database_error)?;
    // A late delivery tells of commits that the branch has left since. A branch can also go back: its last push counts, and not the
    // order of the commits.
    let late = push
        .pushed_at
        .zip(pushed_at)
        .is_some_and(|(of, last)| of < last);
    let told = push.head.as_str().to_owned();
    let head = match &pushed {
        Some(pushed) if late => pushed.clone(),
        _ => told.clone(),
    };
    let moved = pushed.as_ref() != Some(&head);
    let before = push.before.map(|commit| commit.as_str().to_owned());
    for left in [before, pushed, observed.clone(), Some(told)]
        .into_iter()
        .flatten()
    {
        superseded.retain(|commit| *commit != left);
        superseded.push(left);
    }
    superseded.retain(|commit| *commit != head);
    superseded.drain(..superseded.len().saturating_sub(KEPT));
    sql(
        "INSERT INTO task_project_sources (project_id, branch, pushed_commit, pushed_at, superseded) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (project_id) DO UPDATE SET
            branch = excluded.branch,
            pushed_commit = excluded.pushed_commit,
            pushed_at = excluded.pushed_at,
            superseded = excluded.superseded",
    )?
    .bind(project)
    .bind(push.branch)
    .bind(&head)
    .bind(push.pushed_at.max(pushed_at))
    .bind(encode(&superseded)?)
    .statement()
    .await
    .map_err(database_error)?;
    if observed.is_some_and(|commit| commit != head) {
        lose(project).await?;
    }
    // A delivery that comes late or twice moves nothing.
    Ok(moved)
}
