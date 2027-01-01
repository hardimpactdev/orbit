//! Durable Hub pull request projection (`pr_sources` + `pull_requests`).

use base64::Engine as _;
use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_github_pr::normalize::{HeadChecks, MergeQueue};
use orbit_github_pr::wire::{
    HubPullRequestEntry, HubPullRequestsSyncStatus, PullRequestActor, PullRequestCheckCounts,
    PullRequestLabel, PullRequestState,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Result, opt_time, sql, time, ts};

pub mod over_time;

/// Health state of one tracked PR source repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceState {
    Current,
    Unknown,
    RateLimited,
}

impl SourceState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Unknown => "unknown",
            Self::RateLimited => "rate_limited",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        match s {
            "current" => Ok(Self::Current),
            "unknown" => Ok(Self::Unknown),
            "rate_limited" => Ok(Self::RateLimited),
            other => Err(laravel::Error::msg(format!(
                "stored pr_sources state {other:?}"
            ))),
        }
    }
}

/// One tracked Orbit Project PR source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSource {
    pub project_id: i64,
    pub installation_id: i64,
    pub repository_id: i64,
    pub repository: String,
    pub state: SourceState,
    pub retry_after: Option<DateTime<Utc>>,
    pub last_reconciled_at: Option<DateTime<Utc>>,
    pub degraded_reason: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// How much of a pull request a change can touch. Each level includes the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// Its checks, whether they and its base let it merge, and its place in the merge queue.
    Checks,
    /// Also what people write on it: title, state, labels, reviews, threads and comments.
    Discussion,
    /// Also its commits or base, and so its diff.
    Revision,
}

/// Input row written by the PR observer or on-demand lookup into `pull_requests`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertPullRequest {
    pub project_id: i64,
    pub repository_id: i64,
    pub number: i64,
    pub node_id: Option<String>,
    pub repository: String,
    pub title: String,
    pub url: String,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_branch: String,
    pub head_sha: String,
    pub base_branch: String,
    pub author: Option<PullRequestActor>,
    pub labels: Vec<PullRequestLabel>,
    pub requested_reviewers: Vec<String>,
    pub requested_teams: Vec<String>,
    pub review_decision: Option<String>,
    /// The head commit's checks. [`HeadChecks::Missing`] keeps the stored ones of the same head commit.
    pub checks: HeadChecks,
    pub mergeability: Option<String>,
    /// Its place in the merge queue. [`MergeQueue::Missing`] keeps the stored one.
    pub queue: MergeQueue,
    /// Why [`Self::queue`] is missing, when it is.
    pub queue_error: Option<String>,
    pub additions: i64,
    pub deletions: i64,
    pub changed_files: i64,
    pub comment_count: i64,
    pub created_at: String,
    pub updated_at: String,
    pub merged_at: Option<String>,
    pub closed_at: Option<String>,
    pub synced_at: DateTime<Utc>,
}

impl UpsertPullRequest {
    /// Counts and the merge queue join the hash only when known, so a row stored before they existed changes only when it
    /// gains them.
    fn row_hash(
        &self,
        checks_state: Option<&str>,
        counts: Option<PullRequestCheckCounts>,
        queue: QueueColumns,
    ) -> String {
        let mut hasher = Sha256::new();
        let mut fields = serde_json::json!([
            self.repository_id,
            self.number,
            self.repository,
            self.title,
            self.url,
            self.state.as_str(),
            self.is_draft,
            self.head_branch,
            self.head_sha,
            self.base_branch,
            self.author,
            self.labels,
            self.requested_reviewers,
            self.requested_teams,
            self.review_decision,
            checks_state,
            self.mergeability,
            self.additions,
            self.deletions,
            self.changed_files,
            self.comment_count,
            self.created_at,
            self.updated_at,
            self.merged_at,
            self.closed_at,
        ]);
        if let (Some(counts), Some(fields)) = (counts, fields.as_array_mut()) {
            fields.push(serde_json::json!([counts.passed, counts.total]));
        }
        if let ((Some(queued), position), Some(fields)) = (queue, fields.as_array_mut()) {
            fields.push(serde_json::json!({"mergeQueue": [queued, position]}));
        }
        hasher.update(fields.to_string().as_bytes());
        hex_lower(&hasher.finalize())
    }
}

/// `in_merge_queue` and `merge_queue_position`, both NULL while unknown.
pub type QueueColumns = (Option<bool>, Option<i64>);

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Filter options for `list_pull_requests`.
#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    /// `"open"`, `"closed"`, `"merged"`, or `"all"`.
    pub state: Option<String>,
    /// Optional Orbit project slug or numeric ID.
    pub project: Option<String>,
    /// Optional case-insensitive substring query.
    pub query: Option<String>,
    /// Maximum entries per page (clamped to `1..=100`).
    pub limit: usize,
    /// Optional opaque keyset cursor from the previous page.
    pub cursor: Option<String>,
}

/// Decoded keyset cursor `(updated_at, repository_id, number)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeysetCursor {
    updated_at: String,
    repository_id: i64,
    number: i64,
}

impl KeysetCursor {
    fn encode(&self) -> String {
        let raw = serde_json::to_vec(self).unwrap_or_default();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
    }

    fn decode(encoded: &str) -> Option<Self> {
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .ok()?;
        serde_json::from_slice(&raw).ok()
    }
}

/// Result page from `list_pull_requests`.
#[derive(Debug, Clone)]
pub struct ListPage {
    pub entries: Vec<HubPullRequestEntry>,
    pub truncated: bool,
    pub next_cursor: Option<String>,
}

fn source_row(r: &Row) -> Result<PrSource> {
    Ok(PrSource {
        project_id: r.try_get(0)?,
        installation_id: r.try_get(1)?,
        repository_id: r.try_get(2)?,
        repository: r.try_get(3)?,
        state: SourceState::parse(&r.try_get::<String>(4)?)?,
        retry_after: opt_time(r, 5)?,
        last_reconciled_at: opt_time(r, 6)?,
        degraded_reason: r.try_get(7)?,
        updated_at: time(r, 8)?,
    })
}

/// Whether `identity` (`github.com/owner/name`) is the repository that the Project has now. What a read found says something about
/// the Project only then: it can have got another repository while GitHub answered.
async fn has_repository(project_id: i64, identity: &str) -> Result<bool> {
    let found =
        sql("SELECT 1 FROM projects WHERE id = ?1 AND repository_identity = ?2 COLLATE NOCASE")?
            .bind(project_id)
            .bind(identity)
            .scalar::<i64>()
            .await?;
    Ok(found.is_some())
}

/// Upserts a tracked PR source that was read as the repository `identity` of its Project, and returns whether it still is that. If
/// `repository_id` changed (another repository under the same name), old PR rows for the previous repository ID under this project
/// are immediately purged so stale client PRs never leak. Only [`set_merge_queue_error`] changes what is recorded about the merge
/// queue of the same repository. The source is connected since its first read, and a complete one ends what was withheld.
pub async fn upsert_source(source: &PrSource, identity: &str) -> Result<bool> {
    super::transaction(async |_| {
        if !has_repository(source.project_id, identity).await? {
            return Ok(false);
        }
        store_source(source).await?;
        for name in [
            &*source.repository,
            identity.trim_start_matches("github.com/"),
        ] {
            record_name(source, name).await?;
        }
        Ok(true)
    })
    .await
}

/// Records that GitHub has the repository of `source` under `name`, unless it was the last one that had it. The ID is what stays when
/// GitHub renames it. A source without one was not answered yet.
async fn record_name(source: &PrSource, name: &str) -> Result<()> {
    sql("INSERT INTO pr_source_names (project_id, name, since, repository_id)
         SELECT ?1, ?2, ?3, ?4 WHERE ?4 > 0 AND ?4 IS NOT (
             SELECT repository_id FROM pr_source_names WHERE project_id = ?1 AND name = ?2 ORDER BY since DESC LIMIT 1
         )
         ON CONFLICT DO UPDATE SET repository_id = excluded.repository_id")?
    .bind(source.project_id)
    .bind(name)
    .bind(ts(source.updated_at))
    .bind(source.repository_id)
    .statement()
    .await?;
    Ok(())
}

async fn store_source(source: &PrSource) -> Result<()> {
    sql("DELETE FROM pull_requests WHERE project_id = ?1 AND repository_id != ?2")?
        .bind(source.project_id)
        .bind(source.repository_id)
        .statement()
        .await?;
    sql("INSERT INTO pr_sources (
            project_id, installation_id, repository_id, repository, state,
            retry_after, last_reconciled_at, degraded_reason, updated_at, connected_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
        ON CONFLICT (project_id) DO UPDATE SET
            installation_id = excluded.installation_id,
            merge_queue_error = CASE WHEN pr_sources.repository_id = excluded.repository_id
                THEN pr_sources.merge_queue_error END,
            merge_queue_refused_at = CASE WHEN pr_sources.repository_id = excluded.repository_id
                THEN pr_sources.merge_queue_refused_at END,
            connected_at = CASE WHEN pr_sources.repository_id = excluded.repository_id
                THEN COALESCE(pr_sources.connected_at, excluded.connected_at) ELSE excluded.connected_at END,
            withheld = pr_sources.withheld AND excluded.last_reconciled_at IS NULL
                AND pr_sources.repository_id = excluded.repository_id,
            last_reconciled_at = CASE WHEN pr_sources.repository_id = excluded.repository_id
                THEN COALESCE(excluded.last_reconciled_at, pr_sources.last_reconciled_at) ELSE excluded.last_reconciled_at END,
            repository_id = excluded.repository_id,
            repository = excluded.repository,
            state = excluded.state,
            retry_after = excluded.retry_after,
            degraded_reason = excluded.degraded_reason,
            updated_at = excluded.updated_at")?
    .bind(source.project_id)
    .bind(source.installation_id)
    .bind(source.repository_id)
    .bind(&source.repository)
    .bind(source.state.as_str())
    .bind(source.retry_after.map(ts))
    .bind(source.last_reconciled_at.map(ts))
    .bind(source.degraded_reason.as_deref())
    .bind(ts(source.updated_at))
    .statement()
    .await?;
    forget_unread(source.project_id).await
}

/// Forgets why nothing was stored of a Project's repository.
async fn forget_unread(project_id: i64) -> Result<()> {
    sql("DELETE FROM pr_unread WHERE project_id = ?1")?
        .bind(project_id)
        .statement()
        .await?;
    Ok(())
}

/// Ends what is recorded for a Project that gets the repository `identity`, or reads its source in another way from now on. A
/// source of another repository goes with its pull requests. One that GitHub already calls by the new name is the same repository.
/// What happens while the App does not read it is not known later, so the next read starts again.
pub(super) async fn project_changes(
    project_id: i64,
    identity: Option<&str>,
    access: &str,
) -> Result<()> {
    let had = sql(
        "SELECT repository_identity IS NOT ?2, source_access <> ?3 FROM projects WHERE id = ?1",
    )?
    .bind(project_id)
    .bind(identity)
    .bind(access)
    .select_one()
    .await?;
    let Some(had) = had else {
        return Ok(());
    };
    if had.try_get(0)? {
        forget_unread(project_id).await?;
        let gone = sql("DELETE FROM pr_sources WHERE project_id = ?1
             AND ('github.com/' || repository = ?2 COLLATE NOCASE) IS NOT TRUE")?
        .bind(project_id)
        .bind(identity)
        .delete()
        .await?;
        if gone > 0 {
            crate::realtime::pull_request_invalidated().await?;
        }
    }
    if had.try_get(1)? {
        sql("UPDATE pr_sources SET connected_at = NULL WHERE project_id = ?1")?
            .bind(project_id)
            .statement()
            .await?;
    }
    Ok(())
}

/// Records that GitHub left pull requests out of a full sync of a tracked source, or refused one of its lists as a whole. Only a
/// complete one ends that ([`upsert_source`]): a later look at some of the lists proves nothing about the others.
pub async fn mark_withheld(project_id: i64) -> Result<()> {
    sql("UPDATE pr_sources SET withheld = 1 WHERE project_id = ?1")?
        .bind(project_id)
        .statement()
        .await?;
    Ok(())
}

/// Lists all tracked PR sources.
pub async fn list_sources() -> Result<Vec<PrSource>> {
    sql(
        "SELECT project_id, installation_id, repository_id, repository, state,
                retry_after, last_reconciled_at, degraded_reason, updated_at
         FROM pr_sources ORDER BY project_id",
    )?
    .select()
    .await?
    .iter()
    .map(source_row)
    .collect()
}

/// Records that GitHub's rate limit pauses the repository `identity` of a Project until `retry_after`. The rows of its source stay.
/// Without a source yet, the limit met its first read, and that is recorded alone.
pub async fn mark_rate_limited(
    project_id: i64,
    identity: &str,
    retry_after: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<()> {
    if !has_repository(project_id, identity).await? {
        return Ok(());
    }
    let stored = sql(
        "UPDATE pr_sources SET state = ?2, retry_after = ?3, degraded_reason = ?4, updated_at = ?5
         WHERE project_id = ?1",
    )?
    .bind(project_id)
    .bind(SourceState::RateLimited.as_str())
    .bind(ts(retry_after))
    .bind("GitHub rate limit active; showing cached pull requests.")
    .bind(ts(now))
    .update()
    .await?;
    if stored == 0 {
        set_unread(project_id, SourceState::RateLimited.as_str()).await?;
    }
    Ok(())
}

/// Records why nothing is stored of a Project's repository. The time of its last complete read stays, when there was one.
async fn set_unread(project_id: i64, state: &str) -> Result<()> {
    sql("INSERT INTO pr_unread (project_id, state, last_reconciled_at)
         SELECT p.id, ?2, s.last_reconciled_at FROM projects p LEFT JOIN pr_sources s ON s.project_id = p.id WHERE p.id = ?1
         ON CONFLICT (project_id) DO UPDATE SET state = excluded.state,
            last_reconciled_at = COALESCE(excluded.last_reconciled_at, pr_unread.last_reconciled_at)")?
    .bind(project_id)
    .bind(state)
    .statement()
    .await?;
    Ok(())
}

/// Records why GitHub left pull requests out of a tracked source's list, or that it did not. `refused_at` is the time of a
/// list that it refused as a whole. Only a list without any error ends that: another failure proves no row. Returns whether
/// the error is new.
pub async fn set_merge_queue_error(
    project_id: i64,
    error: Option<&str>,
    refused_at: Option<DateTime<Utc>>,
) -> Result<bool> {
    let changed = sql("UPDATE pr_sources SET merge_queue_error = ?2
         WHERE project_id = ?1 AND merge_queue_error IS NOT ?2")?
    .bind(project_id)
    .bind(error)
    .update()
    .await?;
    sql(
        "UPDATE pr_sources SET merge_queue_refused_at = CASE WHEN merge_queue_error IS NOT NULL
            THEN COALESCE(?2, merge_queue_refused_at) END
         WHERE project_id = ?1",
    )?
    .bind(project_id)
    .bind(refused_at.map(ts))
    .statement()
    .await?;
    Ok(changed > 0)
}

/// Records why the merge queue facts of a stored pull request could not be read. They stay as they were. Returns whether
/// the row exists.
pub async fn mark_queue_unread(project_id: i64, number: i64, error: &str) -> Result<bool> {
    let rows = sql("UPDATE pull_requests SET merge_queue_error = ?3
         WHERE project_id = ?1 AND number = ?2")?
    .bind(project_id)
    .bind(number)
    .bind(error)
    .update()
    .await?;
    Ok(rows > 0)
}

/// Why the last read of an open pull request could not tell its merge queue facts, when it could not: its own, or a later
/// list that GitHub refused as a whole.
pub async fn queue_error(project_id: i64, number: i64) -> Result<Option<String>> {
    let row = sql(
        "SELECT COALESCE(pr.merge_queue_error, CASE WHEN s.merge_queue_refused_at > pr.synced_at
                THEN s.merge_queue_error END)
         FROM pull_requests pr JOIN pr_sources s ON s.project_id = pr.project_id
         WHERE pr.project_id = ?1 AND pr.number = ?2 AND pr.state = 'open'",
    )?
    .bind(project_id)
    .bind(number)
    .select_one()
    .await?;
    row.map_or(Ok(None), |row| row.try_get(0))
}

/// Whether a stored pull request is in a merge queue, and where, as far as known.
pub async fn queue_place(project_id: i64, number: i64) -> Result<QueueColumns> {
    let row = sql(
        "SELECT in_merge_queue, merge_queue_position FROM pull_requests
         WHERE project_id = ?1 AND number = ?2",
    )?
    .bind(project_id)
    .bind(number)
    .select_one()
    .await?;
    row.map_or(Ok((None, None)), |row| queue_columns(&row, 0))
}

/// [`purge_project`] because GitHub refused the repository `identity`, unless the Project has another one by now.
pub async fn refused(project_id: i64, identity: &str) -> Result<u64> {
    if has_repository(project_id, identity).await? {
        purge_project(project_id).await
    } else {
        Ok(0)
    }
}

/// Immediately purges a project's PR source and all projected pull requests, because GitHub ended the access to them (e.g., on
/// uninstall or repo removal). That it did, and when they were last read completely, stays recorded until the next read.
pub async fn purge_project(project_id: i64) -> Result<u64> {
    set_unread(project_id, "refused").await?;
    sql("DELETE FROM pr_sources WHERE project_id = ?1")?
        .bind(project_id)
        .delete()
        .await
}

/// Immediately purges every tracked source whose `installation_id` is not in `active_installation_ids`
/// (e.g., after an `installation` webhook reports uninstall or suspension).
pub async fn purge_inactive_installations(active_installation_ids: &[i64]) -> Result<u64> {
    let sources = list_sources().await?;
    let mut removed = 0u64;
    for source in sources {
        if !active_installation_ids.contains(&source.installation_id) {
            removed += purge_project(source.project_id).await?;
        }
    }
    Ok(removed)
}

/// Upserts one pull request row. Returns what changed when the row is new or its visible `row_hash` moved, and `None`
/// for a no-op (allowing callers to skip its invalidation during check storms).
pub async fn upsert_pr(pr: &UpsertPullRequest) -> Result<Option<Change>> {
    let existing = sql(
        "SELECT row_hash, head_sha, checks_state, checks_passed, checks_total,
                base_branch, additions, deletions, changed_files, updated_at,
                in_merge_queue, merge_queue_position, merge_queue_error
         FROM pull_requests
         WHERE project_id = ?1 AND repository_id = ?2 AND number = ?3",
    )?
    .bind(pr.project_id)
    .bind(pr.repository_id)
    .bind(pr.number)
    .select_one()
    .await?;
    let (checks_state, counts) = match (&pr.checks, &existing) {
        (HeadChecks::Known { state, counts }, _) => (state.clone(), *counts),
        (HeadChecks::Missing, Some(row)) if row.try_get::<String>(1)? == pr.head_sha => {
            (row.try_get(2)?, check_counts(row, 3)?)
        }
        (HeadChecks::Missing, _) => (None, None),
    };
    let queue = match (pr.queue, &existing) {
        (MergeQueue::Missing, Some(row)) => queue_columns(row, 10)?,
        (queue, _) => (queue.is_queued(), queue.position()),
    };
    let hash = pr.row_hash(checks_state.as_deref(), counts, queue);
    let change = match &existing {
        // The list and the lookup also say whether the facts could be read.
        Some(row) if row.try_get::<String>(0)? == hash => {
            let unread = row.try_get::<Option<String>>(12)?.is_some();
            (unread != pr.queue_error.is_some()).then_some(Change::Checks)
        }
        Some(row) => Some(changed_since(row, pr)?),
        None => Some(Change::Revision),
    };

    let author_json = pr
        .author
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| laravel::Error::msg(format!("encode author_json: {e}")))?;
    let labels_json = serde_json::to_string(&pr.labels)
        .map_err(|e| laravel::Error::msg(format!("encode labels_json: {e}")))?;
    let requested_reviewers_json = serde_json::to_string(&pr.requested_reviewers)
        .map_err(|e| laravel::Error::msg(format!("encode requested_reviewers_json: {e}")))?;
    let requested_teams_json = serde_json::to_string(&pr.requested_teams)
        .map_err(|e| laravel::Error::msg(format!("encode requested_teams_json: {e}")))?;

    sql("INSERT INTO pull_requests (
            project_id, repository_id, number, node_id, repository, title, url, state, is_draft,
            head_branch, head_sha, base_branch, author_json, labels_json,
            requested_reviewers_json, requested_teams_json, review_decision, checks_state,
            mergeability, additions, deletions, changed_files, comment_count,
            created_at, updated_at, merged_at, closed_at, synced_at, row_hash,
            checks_passed, checks_total, in_merge_queue, merge_queue_position, merge_queue_error
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
            ?10, ?11, ?12, ?13, ?14,
            ?15, ?16, ?17, ?18,
            ?19, ?20, ?21, ?22, ?23,
            ?24, ?25, ?26, ?27, ?28, ?29,
            ?30, ?31, ?32, ?33, ?34
        )
        ON CONFLICT (project_id, repository_id, number) DO UPDATE SET
            node_id = excluded.node_id,
            repository = excluded.repository,
            title = excluded.title,
            url = excluded.url,
            state = excluded.state,
            is_draft = excluded.is_draft,
            head_branch = excluded.head_branch,
            head_sha = excluded.head_sha,
            base_branch = excluded.base_branch,
            author_json = excluded.author_json,
            labels_json = excluded.labels_json,
            requested_reviewers_json = excluded.requested_reviewers_json,
            requested_teams_json = excluded.requested_teams_json,
            review_decision = excluded.review_decision,
            checks_state = excluded.checks_state,
            mergeability = excluded.mergeability,
            additions = excluded.additions,
            deletions = excluded.deletions,
            changed_files = excluded.changed_files,
            comment_count = excluded.comment_count,
            created_at = excluded.created_at,
            updated_at = excluded.updated_at,
            merged_at = excluded.merged_at,
            closed_at = excluded.closed_at,
            synced_at = excluded.synced_at,
            row_hash = excluded.row_hash,
            checks_passed = excluded.checks_passed,
            checks_total = excluded.checks_total,
            in_merge_queue = excluded.in_merge_queue,
            merge_queue_position = excluded.merge_queue_position,
            merge_queue_error = excluded.merge_queue_error")?
    .bind(pr.project_id)
    .bind(pr.repository_id)
    .bind(pr.number)
    .bind(pr.node_id.as_deref())
    .bind(&pr.repository)
    .bind(&pr.title)
    .bind(&pr.url)
    .bind(pr.state.as_str())
    .bind(i64::from(pr.is_draft))
    .bind(&pr.head_branch)
    .bind(&pr.head_sha)
    .bind(&pr.base_branch)
    .bind(author_json.as_deref())
    .bind(&labels_json)
    .bind(&requested_reviewers_json)
    .bind(&requested_teams_json)
    .bind(pr.review_decision.as_deref())
    .bind(checks_state.as_deref())
    .bind(pr.mergeability.as_deref())
    .bind(pr.additions)
    .bind(pr.deletions)
    .bind(pr.changed_files)
    .bind(pr.comment_count)
    .bind(&pr.created_at)
    .bind(&pr.updated_at)
    .bind(pr.merged_at.as_deref())
    .bind(pr.closed_at.as_deref())
    .bind(ts(pr.synced_at))
    .bind(&hash)
    .bind(counts.map(|counts| counts.passed))
    .bind(counts.map(|counts| counts.total))
    .bind(queue.0.map(i64::from))
    .bind(queue.1)
    .bind(pr.queue_error.as_deref())
    .statement()
    .await?;

    Ok(change)
}

/// What differs between a stored `row` of [`upsert_pr`] and the read that replaces it. GitHub moves `updated_at` for
/// everything but checks, mergeability and the position in the merge queue.
fn changed_since(row: &Row, pr: &UpsertPullRequest) -> Result<Change> {
    let same_diff = row.try_get::<String>(1)? == pr.head_sha
        && row.try_get::<String>(5)? == pr.base_branch
        && row.try_get::<i64>(6)? == pr.additions
        && row.try_get::<i64>(7)? == pr.deletions
        && row.try_get::<i64>(8)? == pr.changed_files;
    Ok(if !same_diff {
        Change::Revision
    } else if row.try_get::<String>(9)? != pr.updated_at {
        Change::Discussion
    } else {
        Change::Checks
    })
}

/// Returns projected PR numbers currently stored as `open` for `(project_id, repository_id)`.
pub async fn open_numbers(project_id: i64, repository_id: i64) -> Result<Vec<i64>> {
    let rows = sql("SELECT number FROM pull_requests
         WHERE project_id = ?1 AND repository_id = ?2 AND state = 'open'
         ORDER BY number")?
    .bind(project_id)
    .bind(repository_id)
    .select()
    .await?;
    rows.iter().map(|r| r.try_get(0)).collect()
}

/// The open pull requests of a project that were last read in the merge queue of `base_branch`, or in any.
pub async fn queued_numbers(project_id: i64, base_branch: Option<&str>) -> Result<Vec<i64>> {
    let rows = sql("SELECT number FROM pull_requests
         WHERE project_id = ?1 AND (?2 IS NULL OR base_branch = ?2) AND state = 'open' AND in_merge_queue = 1
         ORDER BY number")?
    .bind(project_id)
    .bind(base_branch)
    .select()
    .await?;
    rows.iter().map(|r| r.try_get(0)).collect()
}

/// The open pull requests of a project whose merge queue facts the last read could not tell.
pub async fn queue_unread_numbers(project_id: i64) -> Result<Vec<i64>> {
    let rows = sql("SELECT number FROM pull_requests
         WHERE project_id = ?1 AND state = 'open' AND merge_queue_error IS NOT NULL
         ORDER BY number")?
    .bind(project_id)
    .select()
    .await?;
    rows.iter().map(|r| r.try_get(0)).collect()
}

/// Resolves all projected pull requests matching `(repository_id, head_sha)`.
pub async fn find_numbers_by_head_sha(repository_id: i64, head_sha: &str) -> Result<Vec<i64>> {
    let rows = sql("SELECT number FROM pull_requests
         WHERE repository_id = ?1 AND head_sha = ?2
         ORDER BY number")?
    .bind(repository_id)
    .bind(head_sha)
    .select()
    .await?;
    rows.iter().map(|r| r.try_get(0)).collect()
}

/// The open pull requests of a head branch, each with its stored head commit.
pub async fn open_heads(repository_id: i64, head_branch: &str) -> Result<Vec<(i64, String)>> {
    let rows = sql("SELECT number, head_sha FROM pull_requests
         WHERE repository_id = ?1 AND head_branch = ?2 AND state = 'open'
         ORDER BY number")?
    .bind(repository_id)
    .bind(head_branch)
    .select()
    .await?;
    rows.iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}

/// The counts in columns `at` (passed) and `at + 1` (total).
fn check_counts(r: &Row, at: usize) -> Result<Option<PullRequestCheckCounts>> {
    let passed: Option<i64> = r.try_get(at)?;
    let total: Option<i64> = r.try_get(at + 1)?;
    Ok(passed
        .zip(total)
        .map(|(passed, total)| PullRequestCheckCounts { passed, total }))
}

/// The [`QueueColumns`] in columns `at` and `at + 1`.
fn queue_columns(r: &Row, at: usize) -> Result<QueueColumns> {
    let queued: Option<i64> = r.try_get(at)?;
    Ok((queued.map(|queued| queued != 0), r.try_get(at + 1)?))
}

fn entry_from_row(r: &Row) -> Result<HubPullRequestEntry> {
    let project_id: i64 = r.try_get(0)?;
    let state_raw: String = r.try_get(9)?;
    let state = match state_raw.as_str() {
        "closed" => PullRequestState::Closed,
        "merged" => PullRequestState::Merged,
        _ => PullRequestState::Open,
    };
    // An ended pull request waits in no queue, also in a row older than the columns.
    let (is_in_merge_queue, merge_queue_position) = match state {
        PullRequestState::Open => queue_columns(r, 32)?,
        PullRequestState::Closed | PullRequestState::Merged => (Some(false), None),
    };
    let author_json: Option<String> = r.try_get(14)?;
    let author = author_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<PullRequestActor>(s).ok());
    let labels_json: String = r.try_get(15)?;
    let labels = serde_json::from_str::<Vec<PullRequestLabel>>(&labels_json).unwrap_or_default();
    let reviewers_json: String = r.try_get(16)?;
    let requested_reviewers =
        serde_json::from_str::<Vec<String>>(&reviewers_json).unwrap_or_default();
    let teams_json: String = r.try_get(17)?;
    let requested_teams = serde_json::from_str::<Vec<String>>(&teams_json).unwrap_or_default();

    Ok(HubPullRequestEntry {
        project_id: project_id.to_string(),
        project_slug: r.try_get(1)?,
        project_title: r.try_get(2)?,
        project_code: r.try_get(3)?,
        repository_id: r.try_get(4)?,
        host: "github.com".to_owned(),
        repository: r.try_get(5)?,
        number: r.try_get(6)?,
        title: r.try_get(7)?,
        url: r.try_get(8)?,
        state,
        is_draft: r.try_get::<i64>(10)? != 0,
        head_branch: r.try_get(11)?,
        head_sha: r.try_get(12)?,
        base_branch: r.try_get(13)?,
        author,
        labels,
        requested_reviewers,
        requested_teams,
        review_decision: r.try_get(18)?,
        checks_state: r.try_get(19)?,
        check_counts: check_counts(r, 30)?,
        task: None,
        mergeability: r.try_get(20)?,
        is_in_merge_queue,
        merge_queue_position,
        additions: r.try_get(21)?,
        deletions: r.try_get(22)?,
        changed_files: r.try_get(23)?,
        comment_count: r.try_get(24)?,
        linked_task_ids: Vec::new(),
        viewer_review_requested: false,
        created_at: r.try_get(25)?,
        updated_at: r.try_get(26)?,
        merged_at: r.try_get(27)?,
        closed_at: r.try_get(28)?,
        synced_at: r.try_get(29)?,
    })
}

/// Direct lookup of a projected pull request by repository (`owner/name`, case-insensitive) and number.
pub async fn find_by_repository_and_number(
    repository: &str,
    number: i64,
) -> Result<Option<HubPullRequestEntry>> {
    let row = sql(
        "SELECT pr.project_id, p.slug, p.name, p.code, pr.repository_id, pr.repository, pr.number,
                pr.title, pr.url, pr.state, pr.is_draft, pr.head_branch, pr.head_sha, pr.base_branch,
                pr.author_json, pr.labels_json, pr.requested_reviewers_json, pr.requested_teams_json,
                pr.review_decision, pr.checks_state, pr.mergeability,
                pr.additions, pr.deletions, pr.changed_files, pr.comment_count,
                pr.created_at, pr.updated_at, pr.merged_at, pr.closed_at, pr.synced_at,
                pr.checks_passed, pr.checks_total, pr.in_merge_queue, pr.merge_queue_position
         FROM pull_requests pr
         JOIN projects p ON p.id = pr.project_id
         WHERE pr.repository = ?1 COLLATE NOCASE AND pr.number = ?2
         LIMIT 1",
    )?
    .bind(repository)
    .bind(number)
    .select_one()
    .await?;
    row.as_ref().map(entry_from_row).transpose()
}

/// Lists projected pull requests with stable keyset pagination ordered by
/// `(updated_at DESC, repository_id ASC, number DESC)`.
pub async fn list_pull_requests(filter: &ListFilter) -> Result<ListPage> {
    let limit = filter.limit.clamp(1, 100);
    let fetch_limit = (limit + 1) as i64;
    let state_filter = match filter.state.as_deref() {
        Some("open") | None => Some("open"),
        Some("closed") => Some("closed"),
        Some("merged") => Some("merged"),
        Some("all") => None,
        Some(_) => Some("open"),
    };
    let cursor = filter.cursor.as_deref().and_then(KeysetCursor::decode);
    let project_filter = filter
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let query_filter = filter
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|q| format!("%{}%", q.to_lowercase()));

    let rows = sql(
        "SELECT pr.project_id, p.slug, p.name, p.code, pr.repository_id, pr.repository, pr.number,
                pr.title, pr.url, pr.state, pr.is_draft, pr.head_branch, pr.head_sha, pr.base_branch,
                pr.author_json, pr.labels_json, pr.requested_reviewers_json, pr.requested_teams_json,
                pr.review_decision, pr.checks_state, pr.mergeability,
                pr.additions, pr.deletions, pr.changed_files, pr.comment_count,
                pr.created_at, pr.updated_at, pr.merged_at, pr.closed_at, pr.synced_at,
                pr.checks_passed, pr.checks_total, pr.in_merge_queue, pr.merge_queue_position
         FROM pull_requests pr
         JOIN projects p ON p.id = pr.project_id
         WHERE (?1 IS NULL OR pr.state = ?1)
           AND (?2 IS NULL OR p.slug = ?2 COLLATE NOCASE OR CAST(pr.project_id AS TEXT) = ?2)
           AND (
               ?3 IS NULL
               OR LOWER(pr.title) LIKE ?3
               OR LOWER(pr.repository) LIKE ?3
               OR LOWER(pr.head_branch) LIKE ?3
               OR LOWER(p.name) LIKE ?3
               OR LOWER(COALESCE(pr.author_json, '')) LIKE ?3
               OR CAST(pr.number AS TEXT) LIKE ?3
           )
           AND (
               ?4 IS NULL
               OR pr.updated_at < ?4
               OR (pr.updated_at = ?4 AND pr.repository_id > ?5)
               OR (pr.updated_at = ?4 AND pr.repository_id = ?5 AND pr.number < ?6)
           )
         ORDER BY pr.updated_at DESC, pr.repository_id ASC, pr.number DESC
         LIMIT ?7",
    )?
    .bind(state_filter)
    .bind(project_filter)
    .bind(query_filter.as_deref())
    .bind(cursor.as_ref().map(|c| c.updated_at.as_str()))
    .bind(cursor.as_ref().map(|c| c.repository_id))
    .bind(cursor.as_ref().map(|c| c.number))
    .bind(fetch_limit)
    .select()
    .await?;

    let mut entries: Vec<HubPullRequestEntry> = rows
        .iter()
        .map(entry_from_row)
        .collect::<Result<Vec<_>>>()?;
    let truncated = entries.len() > limit;
    if truncated {
        entries.truncate(limit);
    }
    let next_cursor = if truncated {
        entries.last().map(|last| {
            KeysetCursor {
                updated_at: last.updated_at.clone(),
                repository_id: last.repository_id,
                number: last.number,
            }
            .encode()
        })
    } else {
        None
    };

    Ok(ListPage {
        entries,
        truncated,
        next_cursor,
    })
}

/// Computes the aggregate Hub sync freshness across all GitHub App projects.
pub async fn sync_summary() -> Result<HubPullRequestsSyncStatus> {
    let tracked_projects: i64 = sql("SELECT COUNT(*) FROM projects
         WHERE source_access = 'github_app'
           AND repository_identity IS NOT NULL
           AND repository_identity LIKE 'github.com/%'")?
    .scalar()
    .await?
    .unwrap_or(0);
    let sources = list_sources().await?;
    let synced_projects = sources
        .iter()
        .filter(|s| s.last_reconciled_at.is_some())
        .count();
    let last_synced_at = sources
        .iter()
        .filter_map(|s| s.last_reconciled_at)
        .max()
        .map(ts);
    let degraded_source = sources.iter().find(|s| s.state != SourceState::Current);
    let degraded = degraded_source.is_some();
    let notice = degraded_source.map(|s| match (&s.state, &s.degraded_reason) {
        (_, Some(reason)) => reason.clone(),
        (SourceState::RateLimited, None) => {
            format!(
                "GitHub rate limit active for {}; showing cached pull requests.",
                s.repository
            )
        }
        (SourceState::Unknown, None) => {
            format!("GitHub access could not be verified for {}.", s.repository)
        }
        (SourceState::Current, None) => String::new(),
    });
    let queue_notice = sql("SELECT repository, error FROM (
            SELECT s.project_id, s.repository, COALESCE(s.merge_queue_error, (
                SELECT pr.merge_queue_error FROM pull_requests pr
                WHERE pr.project_id = s.project_id AND pr.state = 'open' AND pr.merge_queue_error IS NOT NULL
                ORDER BY pr.number LIMIT 1
            )) AS error FROM pr_sources s
         ) WHERE error IS NOT NULL ORDER BY project_id LIMIT 1")?
    .select_one()
    .await?
    .map(|r| -> Result<String> {
        Ok(format!(
            "The merge queue of {} could not be read; showing what was last known. {}",
            r.try_get::<String>(0)?,
            r.try_get::<String>(1)?
        ))
    })
    .transpose()?;
    let degraded = degraded || queue_notice.is_some();
    Ok(HubPullRequestsSyncStatus {
        tracked_projects: usize::try_from(tracked_projects.max(0)).unwrap_or(0),
        synced_projects,
        last_synced_at,
        degraded,
        notice: notice.filter(|s| !s.is_empty()).or(queue_notice),
    })
}
