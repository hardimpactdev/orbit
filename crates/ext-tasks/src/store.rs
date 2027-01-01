//! The extension's SQL on the Hub's default connection. Every function joins the caller's transaction when there
//! is one.

pub(crate) mod card;
pub(crate) mod summary;

use std::collections::HashMap;
use std::ops::Range;

use crate::runner::Runner;
use chrono::{DateTime, Utc};
use laravel::db::{Query, Row as SqlRow};
use orbit_extension::{NodeFacts, Refusal, TaskName};
use orbit_hub_operations::task::TaskObjective;
use orbit_proto::instance::{INSTANCE_AGENT_UPGRADE_REQUIRED, INSTANCE_VM_LIMIT_REACHED};

use crate::model::{AttentionReason, HoldReason, TaskMode};
use crate::problem::Decision;

#[derive(Debug)]
pub(crate) struct Error(laravel::Error);

impl From<laravel::Error> for Error {
    fn from(error: laravel::Error) -> Self {
        Self(error)
    }
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        crate::database_error(error.0)
    }
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
tokio::task_local! {
    pub(crate) static QUERIES: std::cell::RefCell<Vec<&'static str>>;
}

pub(crate) fn sql(sql: &'static str) -> Result<Query<'static>> {
    #[cfg(test)]
    let _ = QUERIES.try_with(|queries| queries.borrow_mut().push(sql));
    Ok(laravel::db::default_connection()?.query(sql))
}

/// The Hub's stored time format, so stored times sort and compare as text.
pub(crate) fn ts(t: DateTime<Utc>) -> String {
    t.format("%F %T%.f%:z").to_string()
}

pub(crate) fn parse_time(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_str(s, "%F %T%.f%:z")
        .or_else(|_| DateTime::parse_from_rfc3339(s))
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| laravel::Error::msg(format!("stored timestamp {s:?}: {e}")).into())
}

pub(crate) fn opt_time(r: &SqlRow, i: usize) -> Result<Option<DateTime<Utc>>> {
    r.try_get::<Option<String>>(i)?
        .map(|s| parse_time(&s))
        .transpose()
}

/// Why a task needs attention, and since when.
#[derive(Debug, Clone)]
pub(crate) struct Attention {
    pub reason: AttentionReason,
    pub message: Option<String>,
    pub since: DateTime<Utc>,
}

/// One row of `tasks`: a task (no parent) or a subtask.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub id: i64,
    pub project_id: i64,
    /// The task's permanent number within its Project; a historical subtask has none.
    pub number: Option<i64>,
    pub parent_id: Option<i64>,
    pub position: Option<i64>,
    pub title: String,
    pub brief: String,
    pub status: String,
    pub objectives: Option<Vec<TaskObjective>>,
    pub deliverables: Option<Vec<serde_json::Value>>,
    pub issue: Option<i64>,
    /// The task's own macOS runner; none inherits its Project's.
    pub runner: Option<crate::runner::Runner>,
    pub mode: TaskMode,
    /// The Conn thread that steers the task, if one is bound.
    pub owner: Option<crate::owner::Owner>,
    /// Boxed so a task row stays small.
    pub attention: Option<Box<Attention>>,
    /// When the task first entered `todo`. The queue order uses it.
    pub ready_at: Option<DateTime<Utc>>,
    /// When the task last entered `todo`.
    pub todo_since: Option<DateTime<Utc>>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// When the task's pull request merged, as the webhook recorded it.
    pub merged_at: Option<DateTime<Utc>>,
    /// Why the merge queue last refused the task's pull request, until it is queued.
    pub admission_refusal: Option<String>,
    /// What else is known of the pull request's way to its merge, boxed so a task row stays small.
    pub merge: Box<Merge>,
    /// When `task:archive` deleted the task's temporary conversation history. Orbit never sets it by itself.
    pub archived_at: Option<DateTime<Utc>>,
    /// Post-merge deployment verification (`crate::merged`), boxed so a task row stays small.
    pub deploy: Box<Deploy>,
}

/// Only historical subtasks lack a Project number.
pub(crate) fn task_key(code: &str, number: Option<i64>) -> String {
    number.map_or_else(|| code.to_owned(), |number| format!("{code}-{number}"))
}

/// What the numbered tasks among `ids` are called, in one query.
pub(crate) async fn names(ids: &[i64]) -> Result<HashMap<i64, TaskName>> {
    sql(
        "SELECT t.id, p.code, t.number, t.title, t.created_at FROM tasks t JOIN projects p ON p.id = t.project_id
         WHERE t.id IN (SELECT value FROM json_each(?1)) AND t.number IS NOT NULL",
    )?
    .bind(id_list(ids))
    .select()
    .await?
    .iter()
    .map(|row| {
        let name = TaskName {
            identifier: task_key(&row.try_get::<String>(1)?, row.try_get(2)?),
            title: row.try_get(3)?,
            created_at: parse_time(&row.try_get::<String>(4)?)?,
        };
        Ok((row.try_get(0)?, name))
    })
    .collect()
}

impl Row {
    pub(crate) async fn project(&self) -> Result<Project> {
        Ok(project(self.project_id)
            .await?
            .ok_or_else(|| laravel::Error::msg("the task's Project is gone"))?)
    }

    pub(crate) async fn key(&self) -> Result<String> {
        Ok(task_key(&self.project().await?.code, self.number))
    }

    /// The attention that holds the task's work: any but one that is only about its owner
    /// ([`AttentionReason::owner_unreachable`]). Whatever decides if work goes on asks this, never `attention` itself.
    pub(crate) fn hold(&self) -> Option<&Attention> {
        self.attention
            .as_deref()
            .filter(|attention| !attention.reason.owner_unreachable())
    }

    pub(crate) fn node_offline(&self) -> bool {
        self.attention
            .as_ref()
            .is_some_and(|a| a.reason == AttentionReason::NodeOffline)
    }

    /// Whether the task's attention is only about its owner, whom no event reaches.
    pub(crate) fn owner_unreachable(&self) -> bool {
        self.attention.is_some() && self.hold().is_none()
    }
}

/// When and for which published commit the merge queue last refused the task's pull request, and what only a person can
/// end (`crate::problem`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Merge {
    pub refused_at: Option<DateTime<Utc>>,
    pub refused_head: Option<String>,
    pub hold: Option<Hold>,
}

/// A recorded [`HoldReason`], as stored.
#[derive(Debug, Clone)]
pub(crate) struct Hold {
    pub reason: String,
    pub since: DateTime<Utc>,
    pub head: Option<String>,
}

/// What became of a merged task's commit in its Project's live release (`crate::merged`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Deploy {
    /// The commit GitHub's merge created on the default branch; `None` for a task merged before it was recorded.
    pub merge_commit_sha: Option<String>,
    /// When a verified live release containing it settled; cleared by a rollback.
    pub deployed_at: Option<DateTime<Utc>>,
    /// The release commit the outcome is about.
    pub commit: Option<String>,
    /// `hub_release:<id>` or `deployment:<id>`.
    pub release_id: Option<String>,
    /// `verified`, `failed`, `rolled_back` or `untracked`.
    pub outcome: Option<String>,
}

pub(crate) const DONE_TIME: &str = "%F %T%.9f";

fn row(r: &SqlRow) -> Result<Row> {
    row_with_key(r).map(|(_, row)| row)
}

/// The generated key is the only interpretation of `ended_at`. Empty means missing or invalid.
fn row_with_key(r: &SqlRow) -> Result<(String, Row)> {
    let key: String = r.try_get("done_key")?;
    let ended_at = if key.is_empty() {
        None
    } else {
        Some(
            chrono::NaiveDateTime::parse_from_str(&key, DONE_TIME)
                .map_err(|e| laravel::Error::msg(format!("invalid task end key: {e}")))?
                .and_utc(),
        )
    };
    let attention = match r.try_get::<Option<String>>(9)? {
        Some(reason) => Some(Box::new(Attention {
            reason: AttentionReason::stored(&reason),
            message: r.try_get(10)?,
            since: parse_time(&r.try_get::<String>(11)?)?,
        })),
        None => None,
    };
    let mode: String = r.try_get(19)?;
    let mode = mode
        .parse::<TaskMode>()
        .map_err(|error| laravel::Error::msg(format!("stored task mode {mode:?}: {error}")))?;
    let task = Row {
        id: r.try_get(0)?,
        project_id: r.try_get(1)?,
        number: r.try_get(29)?,
        parent_id: r.try_get(2)?,
        position: r.try_get(3)?,
        title: r.try_get(4)?,
        brief: r.try_get(5)?,
        status: r.try_get(6)?,
        deliverables: r
            .try_get::<Option<String>>(7)?
            .map(|text| {
                serde_json::from_str(&text)
                    .map_err(|_| laravel::Error::msg("Invalid historical task data"))
            })
            .transpose()?,
        objectives: r
            .try_get::<Option<String>>(28)?
            .as_deref()
            .map(crate::objective::from_stored)
            .transpose()?,
        issue: r.try_get(8)?,
        runner: crate::runner::Runner::from_columns(r.try_get(36)?, r.try_get(17)?, r.try_get(18)?),
        mode,
        owner: crate::owner::Owner::from_columns(r.try_get(37)?, r.try_get(38)?),
        attention,
        ready_at: opt_time(r, 12)?,
        todo_since: opt_time(r, 30)?,
        started_at: opt_time(r, 13)?,
        ended_at,
        created_at: parse_time(&r.try_get::<String>(15)?)?,
        updated_at: parse_time(&r.try_get::<String>(16)?)?,
        merged_at: opt_time(r, 20)?,
        admission_refusal: r.try_get(21)?,
        merge: Box::new(Merge {
            refused_at: opt_time(r, 31)?,
            refused_head: r.try_get(32)?,
            hold: match (r.try_get(33)?, opt_time(r, 34)?) {
                (Some(reason), Some(since)) => Some(Hold {
                    reason,
                    since,
                    head: r.try_get(35)?,
                }),
                _ => None,
            },
        }),
        archived_at: opt_time(r, 22)?,
        deploy: Box::new(Deploy {
            merge_commit_sha: r.try_get(23)?,
            deployed_at: opt_time(r, 24)?,
            commit: r.try_get(25)?,
            release_id: r.try_get(26)?,
            outcome: r.try_get(27)?,
        }),
    };
    Ok((key, task))
}

/// Keep both list projections in the column order [`row`] reads.
macro_rules! select {
    ($tail:expr) => {
        select!($tail, "brief", "deliverables", "objectives")
    };
    ($tail:expr, $brief:literal, $deliverables:literal, $objectives:literal) => {
        sql(concat!(
            "SELECT id, project_id, parent_id, position, title, ", $brief, ", status, ", $deliverables, ", issue, \
             attention_reason, attention_message, attention_since, ready_at, started_at, ended_at, created_at, updated_at, \
             COALESCE((SELECT name FROM node_names WHERE id = runner_node), runner_node), runner_template, task_mode, merged_at, admission_refusal, archived_at, \
             merge_commit_sha, deployed_at, deploy_commit, deploy_release_id, deploy_outcome, ", $objectives, ", number, todo_since, \
             admission_refused_at, admission_refused_head, merge_hold, merge_hold_at, merge_hold_head, runner_node, owner_environment_id, owner_thread_id, done_key FROM tasks ",
            $tail
        ))
    };
}

pub(crate) async fn get(id: i64) -> Result<Option<Row>> {
    select!("WHERE id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .map(|r| row(&r))
        .transpose()
}

/// A task's subtasks in position order.
pub(crate) async fn subtasks(parent: i64) -> Result<Vec<Row>> {
    select!("WHERE parent_id = ?1 ORDER BY position, id")?
        .bind(parent)
        .select()
        .await?
        .iter()
        .map(row)
        .collect()
}

/// The subtasks of each task in the JSON list `ids`, by position, in one query.
pub(crate) async fn subtasks_of(ids: &str) -> Result<Vec<Row>> {
    select!(
        "WHERE parent_id IN (SELECT value FROM json_each(?1)) ORDER BY parent_id, position, id"
    )?
    .bind(ids)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// `ids` as the JSON list a `json_each` parameter reads, so one statement takes any number of tasks.
pub(crate) fn id_list(ids: &[i64]) -> String {
    serde_json::to_string(ids).expect("integer ids serialize")
}

/// The filters of `task:list`.
#[derive(Debug, Default, Clone)]
pub(crate) struct Filter {
    pub summary: bool,
    pub project_id: Option<i64>,
    pub status: Option<String>,
    pub lane: Option<String>,
    pub needs_attention: Option<bool>,
    pub mode: Option<TaskMode>,
    /// Only tasks that ended in this half-open span, the last one first. [`Self::status`] is one that ends a task then.
    pub ended: Option<Range<DateTime<Utc>>>,
}

// Keep the SQL mapping shared by page selection and counts. Reserved and settling are
// board statuses even though the current lifecycle no longer writes either one.
macro_rules! task_lane {
    () => {
        "CASE WHEN status = 'backlog' THEN 'backlog'
              WHEN status IN ('todo','reserved') THEN 'todo'
              WHEN status IN ('running','reviewing','settling','waiting_for_review') THEN 'in_progress'
              WHEN status IN ('completed','failed','cancelled') THEN 'done' END"
    };
}

macro_rules! board_filter {
    () => {
        "WHERE parent_id IS NULL
           AND (?1 IS NULL OR project_id = ?1)
           AND (?2 IS NULL OR (attention_reason IS NOT NULL) = ?2)
           AND (?3 IS NULL OR task_mode = ?3) "
    };
}

impl Filter {
    fn board(&self, query: Query<'static>) -> Query<'static> {
        query
            .bind(self.project_id)
            .bind(self.needs_attention)
            .bind(self.mode.map(TaskMode::as_str))
    }
}

/// Tasks (not subtasks), newest first, with an id below `before`.
pub(crate) async fn list(filter: &Filter, before: Option<i64>, limit: usize) -> Result<Vec<Row>> {
    // Only the readiness and start guards need the brief and objectives. Never fetch
    // historical deliverables for the summary, or parse ended tasks' objectives.
    let query = select!(concat!(
        board_filter!(),
        "AND (?4 IS NULL OR id < ?4)
         AND (?5 IS NULL OR status = ?5)
         AND (?6 IS NULL OR CASE WHEN ?6 = 'open' THEN status NOT IN ('completed','failed','cancelled')
                                 ELSE ", task_lane!(), " = ?6 END)
         ORDER BY id DESC LIMIT ?7"
    ),
        "CASE WHEN ?8 AND status NOT IN ('backlog','todo') THEN '' ELSE brief END",
        "CASE WHEN ?8 THEN NULL ELSE deliverables END",
        "CASE WHEN ?8 AND status IN ('completed','failed','cancelled') THEN NULL ELSE objectives END"
    )?;
    filter
        .board(query)
        .bind(before)
        .bind(filter.status.clone())
        .bind(filter.lane.clone())
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(filter.summary)
        .select()
        .await?
        .iter()
        .map(row)
        .collect()
}

/// The Done lane combines all terminal statuses, ordered by the UTC instant and then ID.
/// The indexed key is empty for a missing end, including when a page ends on such a row.
pub(crate) async fn list_done(
    filter: &Filter,
    after: Option<&(String, i64)>,
    limit: usize,
) -> Result<Vec<(String, Row)>> {
    macro_rules! page {
        ($seek:literal) => {
            select!(
                concat!(
                    "INDEXED BY tasks_done ",
                    board_filter!(),
                    "AND ",
                    task_lane!(),
                    " = 'done' ",
                    $seek,
                    " ORDER BY done_key DESC, id DESC LIMIT ?4"
                ),
                "CASE WHEN ?5 THEN '' ELSE brief END",
                "CASE WHEN ?5 THEN NULL ELSE deliverables END",
                "CASE WHEN ?5 THEN NULL ELSE objectives END"
            )
        };
    }
    let query = match after {
        None => page!("")?,
        Some(_) => page!("AND (done_key, id) < (?6, ?7)")?,
    };
    let mut query = filter
        .board(query)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(filter.summary);
    if let Some((at, id)) = after {
        query = query.bind(at.clone()).bind(*id);
    }
    query.select().await?.iter().map(row_with_key).collect()
}

/// The tasks that `filter` finds in `ended`, the last end first, after the place `after`. Ends that are the same are ordered by ID,
/// so no page misses or repeats a task. Each comes with its end exactly as it is stored, which a place has to
/// name: the same time can be written in more than one way. `tasks_ended` leads right to the first one, and only `limit` rows are read when no
/// other filter leaves some out.
pub(crate) async fn list_ended(
    filter: &Filter,
    ended: &Range<DateTime<Utc>>,
    after: Option<&(String, i64)>,
    limit: usize,
) -> Result<Vec<(String, Row)>> {
    // The end of the span is no end of a task in it, and no task has an ID below 1.
    let (at, id) = after.cloned().unwrap_or_else(|| (ts(ended.end), 0));
    let query = select!(
        concat!(
            "INDEXED BY tasks_ended ",
            board_filter!(),
            "AND status = ?4 AND ended_at >= ?5 AND ended_at <= ?6 AND (ended_at < ?6 OR id < ?7)
             ORDER BY ended_at DESC, id DESC LIMIT ?8"
        ),
        "CASE WHEN ?9 THEN '' ELSE brief END",
        "CASE WHEN ?9 THEN NULL ELSE deliverables END",
        "CASE WHEN ?9 THEN NULL ELSE objectives END"
    )?;
    filter
        .board(query)
        .bind(filter.status.clone())
        .bind(ts(ended.start))
        .bind(at)
        .bind(id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .bind(filter.summary)
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(14)?, row(r)?)))
        .collect()
}

pub(crate) async fn lane_counts(
    filter: &Filter,
) -> Result<orbit_hub_operations::task::TaskLaneCounts> {
    let rows = filter
        .board(sql(concat!(
            "SELECT ",
            task_lane!(),
            " AS lane, COUNT(*) FROM tasks ",
            board_filter!(),
            "GROUP BY lane"
        ))?)
        .select()
        .await?;
    let mut counts = orbit_hub_operations::task::TaskLaneCounts::default();
    for row in rows {
        let n = row.try_get(1)?;
        match row.try_get::<String>(0)?.as_str() {
            "backlog" => counts.backlog = n,
            "todo" => counts.todo = n,
            "in_progress" => counts.in_progress = n,
            "done" => counts.done = n,
            _ => return Err(laravel::Error::msg("Unknown task lane").into()),
        }
    }
    Ok(counts)
}

pub(crate) fn objectives_text(items: Option<&[TaskObjective]>) -> Option<String> {
    items.map(|items| serde_json::to_string(items).expect("objectives serialize"))
}

#[derive(Debug)]
pub(crate) struct New<'a> {
    pub project_id: i64,
    #[cfg(test)]
    pub parent: Option<(i64, i64)>,
    pub title: &'a str,
    pub brief: &'a str,
    pub status: &'a str,
    pub objectives: Option<&'a [TaskObjective]>,
    pub issue: Option<i64>,
    pub runner: Option<&'a crate::runner::Runner>,
    pub mode: Option<TaskMode>,
    pub owner: Option<&'a crate::owner::Owner>,
    pub ready_at: Option<DateTime<Utc>>,
}

/// `tasks.mode` for `mode`, in the words every Hub that shares the database reads. `tasks.task_mode` is read from it.
fn stored_mode(mode: TaskMode) -> Option<&'static str> {
    match mode {
        TaskMode::Autopilot => None,
        TaskMode::Manual => Some("interactive"),
    }
}

/// Takes the Project's next task number, in the transaction that inserts the task. The counter only grows, so a deleted
/// task's number is never given again; a rollback gives the number back with the insert.
async fn next_number(project: i64) -> Result<i64> {
    Ok(sql(
        "INSERT INTO task_number_counters (project_id, last_number) VALUES (?1, 1)
         ON CONFLICT (project_id) DO UPDATE SET last_number = last_number + 1
         RETURNING last_number",
    )?
    .bind(project)
    .scalar::<i64>()
    .await?
    .ok_or_else(|| laravel::Error::msg("the task number counter returned no number"))?)
}

pub(crate) async fn insert(new: &New<'_>, now: DateTime<Utc>) -> Result<i64> {
    #[cfg(not(test))]
    let number = Some(next_number(new.project_id).await?);
    #[cfg(test)]
    let number = match new.parent {
        Some(_) => None,
        None => Some(next_number(new.project_id).await?),
    };
    let id = sql(
        "INSERT INTO tasks (project_id, title, brief, status, issue, ready_at, todo_since,
             created_at, updated_at, runner_node, runner_template, mode, objectives, number,
             blocked_wait_ms, blocked_wait_at, owner_environment_id, owner_thread_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?7, ?8, ?9, ?10, ?11, ?12,
             CASE WHEN ?6 IS NOT NULL THEN 0 END, ?6, ?13, ?14) RETURNING id",
    )?
    .bind(new.project_id)
    .bind(new.title)
    .bind(new.brief)
    .bind(new.status)
    .bind(new.issue)
    .bind(new.ready_at.map(ts))
    .bind(ts(now))
    .bind(new.runner.and_then(|r| r.hint_id.as_deref()))
    .bind(new.runner.map(|r| r.vm_template.as_str()))
    .bind(new.mode.and_then(stored_mode))
    .bind(objectives_text(new.objectives))
    .bind(number)
    .bind(new.owner.map(|owner| owner.environment_id.as_str()))
    .bind(new.owner.map(|owner| owner.thread_id.as_str()))
    .insert_returning_id()
    .await?;
    let id = id.ok_or_else(|| laravel::Error::msg("the task insert returned no id"))?;
    #[cfg(test)]
    if let Some((parent, position)) = new.parent {
        sql("UPDATE tasks SET parent_id=?2, position=?3 WHERE id=?1")?
            .bind(id)
            .bind(parent)
            .bind(position)
            .statement()
            .await?;
    }
    Ok(id)
}

/// Writes the fields `task:update` changes.
pub(crate) async fn save(r: &Row, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE tasks SET title = ?2, brief = ?3, status = ?4, ready_at = ?5, updated_at = ?6,
            runner_node = ?7, runner_template = ?8, mode = ?9, objectives = ?10, todo_since = ?11,
            owner_environment_id = ?12, owner_thread_id = ?13
         WHERE id = ?1",
    )?
    .bind(r.id)
    .bind(&r.title)
    .bind(&r.brief)
    .bind(&r.status)
    .bind(r.ready_at.map(ts))
    .bind(ts(now))
    .bind(r.runner.as_ref().and_then(|r| r.hint_id.as_deref()))
    .bind(r.runner.as_ref().map(|r| r.vm_template.as_str()))
    .bind(stored_mode(r.mode))
    .bind(objectives_text(r.objectives.as_deref()))
    .bind(r.todo_since.map(ts))
    .bind(r.owner.as_ref().map(|owner| owner.environment_id.as_str()))
    .bind(r.owner.as_ref().map(|owner| owner.thread_id.as_str()))
    .update()
    .await?;
    Ok(())
}

/// Starts the blocked wait of a task that just entered `todo` at its saved `todo_since`, dropping any earlier one.
pub(crate) async fn track_blocked_wait(task: i64) -> Result<()> {
    sql("UPDATE tasks SET blocked_wait_ms = 0, blocked_wait_at = todo_since WHERE id = ?1")?
        .bind(task)
        .statement()
        .await?;
    Ok(())
}

/// SQL predicate matching an unresolved row of `task_dependencies d LEFT JOIN tasks x ON x.id = d.blocker_id`
/// for a dependent task aliased as `$task`.
///
/// A cross-Project blocker resolves once it is `completed`. A same-Project blocker that published a pull request and
/// completed without a merge (`auto_merge: off`) stays unresolved until GitHub records its merge, because the
/// dependant's starting commit must contain the blocker's merge commit.
macro_rules! unresolved_blocker {
    ($task:literal) => {
        concat!(
            "(d.blocker_deleted_at IS NOT NULL OR x.id IS NULL OR x.status != 'completed' \
             OR (x.project_id = ",
            $task,
            ".project_id AND x.merge_commit_sha IS NULL AND x.merged_at IS NULL \
                AND EXISTS (SELECT 1 FROM task_publications p WHERE p.task_id = x.id)))"
        )
    };
}
pub(crate) use unresolved_blocker;

/// Adds the time since the last count in which `todo` task `task` had an unresolved blocker to its blocked wait, up to
/// `now`. Call it in the transaction that changes the task's blockers, before the change, and in the one that starts it.
///
/// Every blocker counts from the last count until it resolved (`ended_at`, or `merged_at` when a same-Project
/// `auto_merge: off` blocker completed on publication and merged later), or until `now` while it has not, so the
/// longest one is the union of them all. A deleted blocker never resolves. The wait becomes untracked when the clock
/// went back or a completed blocker has no end, and an untracked wait stays so.
pub(crate) async fn count_blocked_wait(task: i64, now: DateTime<Utc>) -> Result<()> {
    sql("WITH span AS (
            SELECT project_id,
                   CAST(round(unixepoch(blocked_wait_at, 'subsec') * 1000) AS INTEGER) AS since,
                   CAST(round(unixepoch(?2, 'subsec') * 1000) AS INTEGER) AS now
            FROM tasks WHERE id = ?1
         ), blockers AS (
            SELECT CASE WHEN d.blocker_deleted_at IS NULL AND b.status = 'completed'
                             AND NOT (b.project_id = span.project_id AND b.merge_commit_sha IS NULL
                                      AND b.merged_at IS NULL
                                      AND EXISTS (SELECT 1 FROM task_publications p WHERE p.task_id = b.id))
                        THEN min(CAST(round(unixepoch(
                            CASE WHEN b.project_id = span.project_id AND b.merged_at IS NOT NULL
                                      AND b.ended_at IS NOT NULL AND b.merged_at > b.ended_at
                                 THEN b.merged_at ELSE b.ended_at END, 'subsec') * 1000) AS INTEGER), span.now)
                        ELSE span.now END AS until
            FROM span JOIN task_dependencies d ON d.task_id = ?1 LEFT JOIN tasks b ON b.id = d.blocker_id
         )
         UPDATE tasks SET blocked_wait_at = ?2, blocked_wait_ms = blocked_wait_ms + (
            SELECT CASE WHEN now >= since AND NOT EXISTS (SELECT 1 FROM blockers WHERE until IS NULL)
                        THEN max(coalesce((SELECT max(until) FROM blockers), since) - since, 0) END
            FROM span)
         WHERE id = ?1 AND status = 'todo' AND blocked_wait_ms IS NOT NULL")?
    .bind(task)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

pub(crate) async fn delete(id: i64) -> Result<()> {
    sql("DELETE FROM tasks WHERE id = ?1")?
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

/// The Project a task names, as tasks show it.
#[derive(Debug, Clone)]
pub(crate) struct Project {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub code: String,
    pub source_access: String,
}

pub(crate) async fn project(id: i64) -> Result<Option<Project>> {
    sql("SELECT id, slug, name, code, source_access FROM projects WHERE id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(project_row)
        .transpose()
}

fn project_row(r: &SqlRow) -> Result<Project> {
    Ok(Project {
        id: r.try_get(0)?,
        slug: r.try_get(1)?,
        name: r.try_get(2)?,
        code: r.try_get(3)?,
        source_access: r.try_get(4)?,
    })
}

/// The top-level tasks that will disappear with a deleted Project.
pub(crate) async fn project_task_ids(project: i64) -> Result<Vec<i64>> {
    sql("SELECT id FROM tasks WHERE project_id = ?1 AND parent_id IS NULL ORDER BY id")?
        .bind(project)
        .select()
        .await?
        .iter()
        .map(|row| row.try_get(0).map_err(Error::from))
        .collect()
}

/// A Project's tasks that have not ended.
pub(crate) async fn open_tasks(project: i64) -> Result<i64> {
    Ok(sql(
        "SELECT COUNT(*) FROM tasks WHERE project_id = ?1 AND parent_id IS NULL
           AND status NOT IN ('completed', 'failed', 'cancelled')",
    )?
    .bind(project)
    .scalar::<i64>()
    .await?
    .unwrap_or(0))
}

/// Marks a task as needing attention. A task that already needs attention keeps the time it first did. A trigger on
/// `tasks` records the flag in `task_attention_events` in the same statement: a new reason closes the open event and
/// opens one, and the same reason again opens no second one.
pub(crate) async fn flag(
    task: i64,
    reason: AttentionReason,
    message: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    Ok(sql(
        "UPDATE tasks SET attention_reason = ?2, attention_message = ?3,
             attention_since = coalesce(attention_since, ?4), updated_at = ?4
         WHERE id = ?1 AND parent_id IS NULL",
    )?
    .bind(task)
    .bind(reason.as_str())
    .bind(message)
    .bind(ts(now))
    .update()
    .await?
        > 0)
}

/// Clears a task's attention. Returns whether it changed. A merge's own flags stay until the task ends
/// (`crate::merged`): `pull_request_merged` and `cleanup_failed` are never cleared here, and clearing another reason on
/// a task whose merge is held shows `pull_request_merged` again, so an agent's finished turn cannot hide the hold.
/// The same trigger closes the cleared reason's open event, and opens a `pull_request_merged` one when the hold shows.
pub(crate) async fn clear(task: i64, now: DateTime<Utc>) -> Result<bool> {
    Ok(sql(
        "UPDATE tasks SET
             attention_reason = CASE WHEN merge_held_at IS NULL THEN NULL ELSE 'pull_request_merged' END,
             attention_message = CASE WHEN merge_held_at IS NULL THEN NULL ELSE ?3 END,
             attention_since = merge_held_at,
             updated_at = ?2
         WHERE id = ?1 AND attention_reason IS NOT NULL
           AND attention_reason NOT IN ('pull_request_merged', 'cleanup_failed')",
    )?
    .bind(task)
    .bind(ts(now))
    .bind(crate::merged::HELD)
    .update()
    .await?
        > 0)
}

/// Records `hold` on the task's pull request as published now. The same hold on the same commit keeps its time, and a
/// hold of the base branch's repair never replaces another one. Returns whether it changed. It is no change of the task
/// itself, so `updated_at`, the clock of a stuck refusal, stays.
pub(crate) async fn hold_merge(
    task: i64,
    decision: Decision,
    hold: HoldReason,
    now: DateTime<Utc>,
) -> Result<bool> {
    Ok(sql(
        "UPDATE tasks SET merge_hold = ?2, merge_hold_at = ?3, merge_hold_head = published.head
         FROM (SELECT (SELECT json_extract(pull_request, '$.commit') FROM task_publications WHERE task_id = ?1) AS head)
              AS published
         WHERE id = ?1 AND parent_id IS NULL AND ended_at IS NULL
           AND (merge_hold IS NULL OR merge_hold_head IS NOT published.head OR (?4 AND merge_hold IS NOT ?2))",
    )?
    .bind(task)
    .bind(hold.as_str())
    .bind(ts(now))
    .bind(!matches!(
        decision,
        Decision::BaseRepair | Decision::Policy
    ))
    .update()
    .await?
        > 0)
}

/// Drops the hold `decision` recorded on the task's pull request, or any hold. Returns whether there was one.
pub(crate) async fn release_merge(task: i64, decision: Option<Decision>) -> Result<bool> {
    Ok(sql(
        "UPDATE tasks SET merge_hold = NULL, merge_hold_at = NULL, merge_hold_head = NULL
         WHERE id = ?1 AND merge_hold IS NOT NULL
           AND (?2 IS NULL OR merge_hold IN (SELECT value FROM json_each(?2)))",
    )?
    .bind(task)
    .bind(decision.map(|decision| {
        let own = HoldReason::ALL
            .iter()
            .filter(|hold| hold.decision() == decision)
            .map(|hold| hold.as_str());
        serde_json::Value::from_iter(own).to_string()
    }))
    .update()
    .await?
        > 0)
}

/// Drops any recorded error admission refusal and base-check wait once recovery or a new turn takes the task on.
/// Preserves `tasks.pr_merge.auto_merge_off`, which records a Project-level policy rather than a transient PR error.
pub(crate) async fn clear_admission_refusal(task: i64) -> Result<bool> {
    Ok(sql("UPDATE tasks
         SET admission_refusal = NULL,
             admission_refused_at = NULL,
             admission_refused_head = NULL,
             base_checks = NULL
         WHERE id = ?1
           AND COALESCE(admission_refusal, '') <> 'tasks.pr_merge.auto_merge_off'
           AND (admission_refusal IS NOT NULL
                OR admission_refused_at IS NOT NULL
                OR admission_refused_head IS NOT NULL
                OR base_checks IS NOT NULL)")?
    .bind(task)
    .update()
    .await?
        > 0)
}

/// Records `head` as the live head of the task's pull request. Another head than the last one read ends what was recorded
/// for that one: the hold, the time of the refusal and the base branch's checks it waited for. The refusal itself, which admission decides on, stays. Returns whether the
/// head changed.
pub(crate) async fn observe_head(task: i64, head: &str) -> Result<bool> {
    let changed = sql(
        "UPDATE tasks SET pull_head = ?2, merge_hold = NULL, merge_hold_at = NULL, merge_hold_head = NULL,
             admission_refused_at = NULL, admission_refused_head = NULL, base_checks = NULL
         WHERE id = ?1 AND pull_head <> ?2",
    )?
    .bind(task)
    .bind(head)
    .update()
    .await?
        > 0;
    if !changed {
        sql("UPDATE tasks SET pull_head = ?2 WHERE id = ?1 AND pull_head IS NULL")?
            .bind(task)
            .bind(head)
            .statement()
            .await?;
    }
    Ok(changed)
}

/// Base branch and concrete checks a task is waiting on during a shared base-branch repair.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub(crate) struct AwaitedBase {
    pub branch: String,
    pub checks: Vec<String>,
}

/// Records which `checks` of base branch `branch` the task waits for, so a read finds the shared repairs that concern it.
pub(crate) async fn await_base(task: i64, branch: &str, checks: &[&str]) -> Result<()> {
    sql("UPDATE tasks SET base_checks = ?2 WHERE id = ?1")?
        .bind(task)
        .bind(serde_json::json!({"branch": branch, "checks": checks}).to_string())
        .statement()
        .await?;
    Ok(())
}

/// Reads the base branch and checks recorded by [`await_base`], if any.
pub(crate) async fn awaited_base(task: i64) -> Result<Option<AwaitedBase>> {
    let raw: Option<String> =
        sql("SELECT base_checks FROM tasks WHERE id = ?1 AND base_checks IS NOT NULL")?
            .bind(task)
            .scalar()
            .await?;
    Ok(raw.and_then(|json| serde_json::from_str(&json).ok()))
}

/// The reserved clone name survives an interrupted create. The ID is set only once the clone is ready.
#[derive(Clone)]
pub(crate) struct TaskInstance {
    pub reserved: bool,
    pub name: String,
    pub instance_id: Option<i64>,
    /// Whether a start was requested and has not yet gone through or failed for good.
    pub requested: bool,
    /// When that start was requested (`start_requested_at`).
    pub requested_at: Option<DateTime<Utc>>,
    /// A requested start that waits for the Project's default to refresh its seed.
    pub waiting: Option<Waiting>,
    /// The Mac selected at admission. Queued starts have no host.
    pub host: Option<String>,
    /// Whether the task's Instance holds one of the host's slots.
    pub slot_held: bool,
}

/// Why a requested start or wake waits, and since when.
#[derive(Debug, Clone)]
pub(crate) struct Waiting {
    pub code: String,
    pub message: String,
    pub since: DateTime<Utc>,
}

pub(crate) async fn task_instance(task: i64) -> Result<Option<TaskInstance>> {
    Ok(start_record(task).await?.filter(|b| b.reserved))
}

/// Read the request wherever it is in its lifecycle, including before reservation.
pub(crate) async fn start_record(task: i64) -> Result<Option<TaskInstance>> {
    sql(
        "SELECT name, instance_id, waiting_code, waiting_message, waiting_since,
            start_requested_at IS NOT NULL AS requested,
            COALESCE((SELECT name FROM node_names WHERE id = task_starts.host), task_starts.host), slot_taken_at IS NOT NULL AS slot_held, start_requested_at, reserved
         FROM task_starts WHERE task_id = ?1 ORDER BY reserved DESC LIMIT 1",
    )?
    .bind(task)
    .select_one()
    .await?
    .as_ref()
    .map(start_row)
    .transpose()
}

/// The wait whose code, message and time are the columns from `at` on.
fn waiting(r: &SqlRow, at: usize) -> Result<Option<Waiting>> {
    let code: Option<String> = r.try_get(at)?;
    Ok(match (code, opt_time(r, at + 2)?) {
        (Some(code), Some(since)) => Some(Waiting {
            code,
            message: r.try_get::<Option<String>>(at + 1)?.unwrap_or_default(),
            since,
        }),
        _ => None,
    })
}

fn start_row(r: &SqlRow) -> Result<TaskInstance> {
    let waiting = waiting(r, 2)?;
    Ok(TaskInstance {
        reserved: r.try_get::<i64>(9)? != 0,
        name: r.try_get(0)?,
        instance_id: r.try_get(1)?,
        waiting,
        requested: r.try_get::<i64>(5)? != 0,
        requested_at: opt_time(r, 8)?,
        host: r.try_get(6)?,
        slot_held: r.try_get::<i64>(7)? != 0,
    })
}

/// Transfer the request, including its original FIFO time, in the caller's transaction.
pub(crate) async fn reserve_queued(task: i64) -> Result<()> {
    sql("INSERT INTO task_instances (task_id, name, start_requested_at, waiting_code, waiting_message, waiting_since, queued_at)
         SELECT task_id, name, start_requested_at, waiting_code, waiting_message, waiting_since, queued_at
         FROM task_start_queue WHERE task_id = ?1")?
        .bind(task).statement().await?;
    dequeue(task).await
}

pub(crate) async fn dequeue(task: i64) -> Result<()> {
    sql("DELETE FROM task_start_queue WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await?;
    Ok(())
}

/// Only a fenced admission that made no copy can return the request to the editable queue.
pub(crate) async fn return_to_queue(task: i64) -> Result<()> {
    let transferred = sql("INSERT INTO task_start_queue (task_id, name, start_requested_at, waiting_code, waiting_message, waiting_since, queued_at)
         SELECT task_id, name, start_requested_at, waiting_code, waiting_message, waiting_since, queued_at
         FROM task_instances WHERE task_id = ?1 AND instance_id IS NULL AND slot_taken_at IS NULL")?
        .bind(task).update().await?;
    if transferred > 0 {
        release_reservation(task).await?;
    }
    Ok(())
}

pub(crate) async fn enqueue(task: i64, name: &str, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO task_start_queue (task_id, name, start_requested_at) VALUES (?1, ?2, ?3)")?
        .bind(task)
        .bind(name)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

pub(crate) async fn reserve_instance(task: i64, name: &str) -> Result<()> {
    sql("INSERT INTO task_instances (task_id, name) VALUES (?1, ?2)")?
        .bind(task)
        .bind(name)
        .statement()
        .await?;
    Ok(())
}

/// Gives back the name a start reserved when core refused the copy before any Instance existed, so the task is
/// configurable again and no reservation outlives the refusal. Returns whether a reservation went.
pub(crate) async fn release_reservation(task: i64) -> Result<bool> {
    Ok(
        sql("DELETE FROM task_instances WHERE task_id = ?1 AND instance_id IS NULL")?
            .bind(task)
            .update()
            .await?
            > 0,
    )
}

/// The provisioning attempt that owns a task's start: the unique owner token it claimed and the reservation's
/// `attempt_generation` it advanced to. Only the attempt whose token and generation both still match may write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Attempt {
    pub owner: String,
    pub generation: i64,
}

/// Claims the task's reservation for a new provisioning attempt, in the caller's transaction: a new unique owner token
/// and the next generation. Every earlier attempt stops matching at once, so its late writes change nothing. `None`
/// when the task has no reservation.
pub(crate) async fn claim_attempt(task: i64) -> Result<Option<Attempt>> {
    let owner = uuid::Uuid::new_v4().simple().to_string();
    let claimed = sql(
        "UPDATE task_instances SET active_owner = ?2, attempt_generation = attempt_generation + 1
         WHERE task_id = ?1",
    )?
    .bind(task)
    .bind(&owner)
    .update()
    .await?;
    if claimed == 0 {
        return Ok(None);
    }
    let generation = sql("SELECT attempt_generation FROM task_instances WHERE task_id = ?1")?
        .bind(task)
        .scalar::<i64>()
        .await?
        .unwrap_or_default();
    Ok(Some(Attempt { owner, generation }))
}

/// Whether `attempt` still owns the task's start, checked in the caller's transaction by a write that changes nothing,
/// so the check holds the database's write lock until the transaction ends and no newer claim can come between it and
/// the attempt's writes. A deleted reservation, or one made again, never matches: its owner token is new.
pub(crate) async fn fence(task: i64, attempt: &Attempt) -> Result<bool> {
    Ok(sql(
        "UPDATE task_instances SET attempt_generation = attempt_generation
         WHERE task_id = ?1 AND active_owner = ?2 AND attempt_generation = ?3",
    )?
    .bind(task)
    .bind(&attempt.owner)
    .bind(attempt.generation)
    .update()
    .await?
        > 0)
}

/// Ends the ownership of whatever attempt owns the task's start, as a cancel or complete does before its teardown, so
/// no attempt still running can bind, wait, retry or release the reservation afterwards. Returns whether an attempt
/// owned it.
pub(crate) async fn invalidate_attempt(task: i64) -> Result<bool> {
    Ok(sql(
        "UPDATE task_instances SET active_owner = NULL, attempt_generation = attempt_generation + 1
         WHERE task_id = ?1 AND active_owner IS NOT NULL",
    )?
    .bind(task)
    .update()
    .await?
        > 0)
}

/// Records that a start was requested, before it asks for its copy: a copy-admission signal that comes before the
/// wait is recorded still finds the task.
pub(crate) async fn request_start(task: i64, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE task_instances SET start_requested_at = COALESCE(start_requested_at, ?2) WHERE task_id = ?1")?
        .bind(task)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Records that a step of the task waits for its task instance to be woken, keeping the first request's time.
pub(crate) async fn request_wake(task: i64, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE task_instances SET wake_requested_at = COALESCE(wake_requested_at, ?2) WHERE task_id = ?1")?
        .bind(task)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Whether a step of the task waits for its task instance to be woken.
pub(crate) async fn wake_requested(task: i64) -> Result<bool> {
    Ok(
        sql("SELECT wake_requested_at IS NOT NULL FROM task_instances WHERE task_id = ?1")?
            .bind(task)
            .scalar::<bool>()
            .await?
            .unwrap_or(false),
    )
}

/// A task's place among its node's requested wakes: published pull requests come ahead of unpublished tasks, then
/// oldest request first.
pub(crate) struct WakePlace {
    pub published: bool,
    pub requested_at: String,
}

/// The task's priority and request time among its node's wakes; `None` without a request.
pub(crate) async fn wake_place(task: i64) -> Result<Option<WakePlace>> {
    sql(
        "SELECT EXISTS (SELECT 1 FROM task_publications p WHERE p.task_id = b.task_id), b.wake_requested_at
         FROM task_instances b
         WHERE b.task_id = ?1 AND b.wake_requested_at IS NOT NULL",
    )?
    .bind(task)
    .select_one()
    .await?
    .map(|r| {
        Ok(WakePlace {
            published: r.try_get(0)?,
            requested_at: r.try_get(1)?,
        })
    })
    .transpose()
}

/// The wake ended: its waiting steps resume or are flagged. Call it in a transaction. Answers whether the wake still
/// waited for slots, so the caller tells whoever its reservation held back.
pub(crate) async fn clear_wake(task: i64) -> Result<bool> {
    let waited = clear_wake_waiting(task).await?;
    sql("UPDATE task_instances SET wake_requested_at = NULL WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await?;
    Ok(waited)
}

/// Records, in the caller's transaction, why the requested wake waits, keeping the time it first began waiting.
/// A task without a requested wake records nothing. Answers whether the wait or its message changed.
pub(crate) async fn defer_wake(
    task: i64,
    code: &str,
    message: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    Ok(sql(
        "UPDATE task_instances SET wake_waiting_code = ?2, wake_waiting_message = ?3,
            wake_waiting_since = COALESCE(wake_waiting_since, ?4)
         WHERE task_id = ?1 AND wake_requested_at IS NOT NULL
           AND (wake_waiting_code IS NOT ?2 OR wake_waiting_message IS NOT ?3)",
    )?
    .bind(task)
    .bind(code)
    .bind(message)
    .bind(ts(now))
    .update()
    .await?
        > 0)
}

/// Clears any wake wait. Answers whether it changed.
pub(crate) async fn clear_wake_waiting(task: i64) -> Result<bool> {
    Ok(sql(
        "UPDATE task_instances SET wake_waiting_code = NULL, wake_waiting_message = NULL,
            wake_waiting_since = NULL
         WHERE task_id = ?1 AND wake_waiting_code IS NOT NULL",
    )?
    .bind(task)
    .update()
    .await?
        > 0)
}

/// The persisted reason `task`'s requested wake waits, if any.
pub(crate) async fn wake_waiting_code(task: i64) -> Result<Option<String>> {
    Ok(
        sql("SELECT wake_waiting_code FROM task_instances WHERE task_id = ?1")?
            .bind(task)
            .scalar::<Option<String>>()
            .await?
            .flatten(),
    )
}

/// A requested wake of a Linux task instance.
pub(crate) struct LinuxWake {
    pub task: i64,
    pub instance: i64,
    pub requested_at: String,
    /// It was refused its slots and waits for them.
    pub waiting_for_slots: bool,
    /// Whether the task already has a published pull request (prioritized ahead of unpublished wakes).
    pub published: bool,
}

/// The requested Linux wakes, published pull requests first, then in request order.
pub(crate) async fn linux_wakes() -> Result<Vec<LinuxWake>> {
    sql(
        "SELECT b.task_id, b.instance_id, b.wake_requested_at, b.wake_waiting_code IS ?1,
                EXISTS (SELECT 1 FROM task_publications p WHERE p.task_id = b.task_id)
         FROM task_instances b
         WHERE b.wake_requested_at IS NOT NULL AND b.host IS NULL AND b.instance_id IS NOT NULL
         ORDER BY EXISTS (SELECT 1 FROM task_publications p WHERE p.task_id = b.task_id) DESC,
                  b.wake_requested_at, b.task_id",
    )?
    .bind(orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(LinuxWake {
            task: r.try_get(0)?,
            instance: r.try_get(1)?,
            requested_at: r.try_get(2)?,
            waiting_for_slots: r.try_get(3)?,
            published: r.try_get(4)?,
        })
    })
    .collect()
}

/// The `tasks.wake` Operation last started for the task, while it may still run. Its status decides whether it runs.
pub(crate) async fn wake_operation(task: i64) -> Result<Option<String>> {
    Ok(
        sql("SELECT wake_operation_id FROM task_instances WHERE task_id = ?1")?
            .bind(task)
            .scalar::<Option<String>>()
            .await?
            .flatten(),
    )
}

/// Records the task's running `tasks.wake` Operation; `None` once it ended. An admitted wake no longer waits:
/// call it in the transaction that admits it. Answers whether the wake was waiting.
pub(crate) async fn set_wake_operation(task: i64, operation: Option<&str>) -> Result<bool> {
    let waited = operation.is_some() && clear_wake_waiting(task).await?;
    sql("UPDATE task_instances SET wake_operation_id = ?2 WHERE task_id = ?1")?
        .bind(task)
        .bind(operation)
        .statement()
        .await?;
    Ok(waited)
}

/// What an explicit wake request recorded under `request`: its task, the task instance it named and the Operation it
/// answered.
pub(crate) struct WakeRequest {
    pub task: i64,
    pub instance: i64,
    pub operation: String,
}

/// The explicit wake request recorded under `request`.
pub(crate) async fn wake_request(request: &str) -> Result<Option<WakeRequest>> {
    sql("SELECT task_id, instance_id, operation_id FROM task_wake_requests WHERE request_id = ?1")?
        .bind(request)
        .select_one()
        .await?
        .map(|r| {
            Ok(WakeRequest {
                task: r.try_get(0)?,
                instance: r.try_get(1)?,
                operation: r.try_get(2)?,
            })
        })
        .transpose()
}

/// Records that explicit wake request `request` on `task` and its task instance `instance` answered `operation`.
pub(crate) async fn record_wake_request(
    request: &str,
    task: i64,
    instance: i64,
    operation: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("INSERT INTO task_wake_requests (request_id, task_id, instance_id, operation_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5)")?
        .bind(request)
        .bind(task)
        .bind(instance)
        .bind(operation)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Whether destroy needs to run commands in the guest. The commands themselves stay encrypted.
pub(crate) async fn has_teardown_steps(project: i64) -> Result<bool> {
    Ok(
        sql("SELECT EXISTS(SELECT 1 FROM project_teardown_steps WHERE project_id = ?1)")?
            .bind(project)
            .scalar::<bool>()
            .await?
            .unwrap_or(false),
    )
}

/// The end (`cancel` or `complete`) whose teardown waits for its one safety wake, if any.
pub(crate) async fn teardown(task: i64) -> Result<Option<String>> {
    Ok(
        sql("SELECT teardown_end FROM task_instances WHERE task_id = ?1")?
            .bind(task)
            .scalar::<Option<String>>()
            .await?
            .flatten(),
    )
}

/// An explicit `task:cancel` starts a new attempt, which may wake a sleeping task instance once however often earlier
/// ones did. An attempt that still waits for its wake keeps it: a request meanwhile joins that attempt.
pub(crate) async fn open_cancel_attempt(task: i64) -> Result<()> {
    sql("UPDATE task_instances SET safety_wake_cancel_at = NULL
         WHERE task_id = ?1 AND teardown_end IS NULL")?
    .bind(task)
    .statement()
    .await?;
    Ok(())
}

/// Records, in the caller's transaction, that `end`'s teardown waits for the safety wake it spends now: the end, the
/// spent wake and the wake request. Answers `false`, recording nothing, when `end`'s safety wake was spent before: by any
/// completion of the task, or by the same cancellation attempt ([`open_cancel_attempt`]).
pub(crate) async fn request_safety_wake(task: i64, end: &str, now: DateTime<Utc>) -> Result<bool> {
    let statement = match safety_wake_end(end)? {
        SafetyWake::Cancel => {
            "UPDATE task_instances SET teardown_end = ?2, safety_wake_cancel_at = ?3,
                 wake_requested_at = COALESCE(wake_requested_at, ?3)
             WHERE task_id = ?1 AND safety_wake_cancel_at IS NULL"
        }
        SafetyWake::Complete => {
            "UPDATE task_instances SET teardown_end = ?2, safety_wake_complete_at = ?3,
                 wake_requested_at = COALESCE(wake_requested_at, ?3)
             WHERE task_id = ?1 AND safety_wake_complete_at IS NULL"
        }
    };
    let recorded = sql(statement)?
        .bind(task)
        .bind(end)
        .bind(ts(now))
        .update()
        .await?;
    Ok(recorded > 0)
}

/// The teardown that waited for its safety wake runs now, or was held: it waits no more. The spent wake stays.
pub(crate) async fn clear_teardown(task: i64) -> Result<()> {
    sql("UPDATE task_instances SET teardown_end = NULL WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await?;
    Ok(())
}

enum SafetyWake {
    Cancel,
    Complete,
}

fn safety_wake_end(end: &str) -> Result<SafetyWake> {
    match end {
        "cancel" => Ok(SafetyWake::Cancel),
        "complete" => Ok(SafetyWake::Complete),
        _ => Err(Error(laravel::Error::msg(format!(
            "unknown teardown end {end:?}"
        )))),
    }
}

/// Waiting wakes with published pull requests prioritized ahead of unpublished tasks, then oldest request first.
/// Mac VMs belong to the shared VM drain.
pub(crate) async fn requested_wakes() -> Result<Vec<(i64, bool)>> {
    sql("SELECT b.task_id, b.host IS NOT NULL FROM task_instances b
         WHERE b.wake_requested_at IS NOT NULL
         ORDER BY EXISTS (SELECT 1 FROM task_publications p WHERE p.task_id = b.task_id) DESC,
                  b.wake_requested_at, b.task_id")?
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
    .collect()
}

/// Records that a requested start waits, keeping the first time it began to wait.
pub(crate) async fn wait(task: i64, code: &str, message: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE task_instances SET waiting_code = ?2, waiting_message = ?3,
            waiting_since = COALESCE(waiting_since, ?4)
         WHERE task_id = ?1",
    )?
    .bind(task)
    .bind(code)
    .bind(message)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Rewords the wait of a start still queued with no slot, wherever its request is kept. Its FIFO place and waiting time
/// stay. Answers whether the message changed.
pub(crate) async fn reword_queued_wait(task: i64, message: &str) -> Result<bool> {
    let queued = sql("UPDATE task_start_queue SET waiting_message = ?2
         WHERE task_id = ?1 AND waiting_message IS NOT ?2")?
    .bind(task)
    .bind(message)
    .update()
    .await?;
    let reserved = sql("UPDATE task_instances SET waiting_message = ?2
         WHERE task_id = ?1 AND slot_taken_at IS NULL AND waiting_message IS NOT ?2")?
    .bind(task)
    .bind(message)
    .update()
    .await?;
    Ok(queued + reserved > 0)
}

/// Records that a Linux task start waits for capacity in the FIFO queue, preserving both
/// `waiting_since` and `queued_at` across requeues, retries, and restarts.
pub(crate) async fn wait_linux_capacity(
    task: i64,
    code: &str,
    message: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let now = ts(now);
    sql("UPDATE task_instances
         SET host = NULL,
             slot_taken_at = NULL,
             waiting_code = ?2,
             waiting_message = ?3,
             waiting_since = COALESCE(waiting_since, ?4),
             queued_at = COALESCE(queued_at, ?4)
         WHERE task_id = ?1")?
    .bind(task)
    .bind(code)
    .bind(message)
    .bind(&now)
    .statement()
    .await?;
    Ok(())
}

/// Clears any recorded wait and Linux queue entry once core has admitted the clone, while keeping
/// `start_requested_at` until provisioning finishes so a Hub restart still resumes.
pub(crate) async fn clear_wait(task: i64) -> Result<bool> {
    if sql("UPDATE task_start_queue SET waiting_code=NULL, waiting_message=NULL, waiting_since=NULL, queued_at=NULL
        WHERE task_id=?1 AND waiting_code IS NOT NULL")?.bind(task).update().await? > 0 {
        return Ok(true);
    }
    Ok(sql("UPDATE task_instances
         SET waiting_code = NULL,
             waiting_message = NULL,
             waiting_since = NULL,
             queued_at = CASE WHEN host IS NULL THEN NULL ELSE queued_at END
         WHERE task_id = ?1
           AND (waiting_code IS NOT NULL OR (host IS NULL AND queued_at IS NOT NULL))")?
    .bind(task)
    .update()
    .await?
        > 0)
}

/// Keep the fenced start while abandoning an obsolete Mac queue or slot.
pub(crate) async fn clear_vm_placement(task: i64) -> Result<()> {
    sql("UPDATE task_instances
         SET host = NULL, slot_taken_at = NULL, queued_at = NULL,
             waiting_code = NULL, waiting_message = NULL, waiting_since = NULL
         WHERE task_id = ?1 AND instance_id IS NULL")?
    .bind(task)
    .statement()
    .await?;
    Ok(())
}

/// Parks a requested start on `code` in the caller's transaction: it stays requested (requested now if it was not) and
/// waits with `code`, and gives up its host, VM slot and place in any start queue. Keeps `waiting_since` while the code
/// stays the same. Answers the macOS host whose slot the start gave back, if any.
pub(crate) async fn park_start(
    task: i64,
    code: &str,
    message: &str,
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    let freed = sql(
        "SELECT COALESCE((SELECT name FROM node_names WHERE id = task_instances.host), task_instances.host) FROM task_instances WHERE task_id = ?1 AND instance_id IS NULL AND slot_taken_at IS NOT NULL",
    )?
    .bind(task)
    .scalar::<Option<String>>()
    .await?
    .flatten();
    let now = ts(now);
    if sql("UPDATE task_start_queue SET queued_at = NULL, waiting_code = ?2, waiting_message = ?3,
            waiting_since = CASE WHEN waiting_code IS ?2 THEN COALESCE(waiting_since, ?4) ELSE ?4 END
            WHERE task_id = ?1")?
        .bind(task).bind(code).bind(message).bind(&now).update().await? > 0 {
        return Ok(None);
    }
    sql("UPDATE task_instances
         SET host = NULL, slot_taken_at = NULL, queued_at = NULL,
             waiting_code = ?2, waiting_message = ?3,
             waiting_since = CASE WHEN waiting_code IS ?2 THEN COALESCE(waiting_since, ?4) ELSE ?4 END,
             start_requested_at = COALESCE(start_requested_at, ?4)
         WHERE task_id = ?1 AND instance_id IS NULL")?
    .bind(task)
    .bind(code)
    .bind(message)
    .bind(&now)
    .statement()
    .await?;
    Ok(freed)
}

/// Ends a start's request and any wait, and its place in the Mac FIFO. Returns whether it was waiting. A held slot
/// stays: [`give_back_slot`] returns it once no VM can exist.
pub(crate) async fn end_request(task: i64) -> Result<bool> {
    if sql("DELETE FROM task_start_queue WHERE task_id = ?1")?
        .bind(task)
        .update()
        .await?
        > 0
    {
        return Ok(true);
    }
    Ok(sql("UPDATE task_instances
            SET start_requested_at = NULL, waiting_code = NULL, waiting_message = NULL, waiting_since = NULL,
                queued_at = NULL
            WHERE task_id = ?1 AND (start_requested_at IS NOT NULL OR waiting_code IS NOT NULL OR queued_at IS NOT NULL)")?
    .bind(task)
    .update()
    .await?
        > 0)
}

/// The `todo` tasks with a requested start that has not gone through or failed for good, of one Project or of all,
/// oldest ready first. A
/// macOS start that still queues for a slot and a Linux start waiting in the Linux capacity FIFO queue are excluded:
/// their dedicated queues drain them in FIFO order ([`crate::queue`]). A start that waits for its blockers, or has a
/// blocker that has not completed, is excluded too: its blockers' end releases it ([`crate::dependencies`]).
pub(crate) async fn requested_starts(project: Option<i64>) -> Result<Vec<i64>> {
    sql(concat!(
        "SELECT b.task_id FROM task_starts b JOIN tasks t ON t.id = b.task_id
         WHERE b.start_requested_at IS NOT NULL AND t.status = 'todo' AND (?1 IS NULL OR t.project_id = ?1)
            AND (
                (b.host IS NULL AND (b.waiting_code IS NULL OR b.waiting_code NOT IN (?2, ?3, ?4, ?5, ?6)))
                OR b.slot_taken_at IS NOT NULL
            )
            AND NOT EXISTS (SELECT 1 FROM task_dependencies d LEFT JOIN tasks x ON x.id = d.blocker_id
                WHERE d.task_id = t.id AND ",
        unresolved_blocker!("t"),
        ")
         ORDER BY t.ready_at, b.task_id"
    ))?
    .bind(project)
    .bind(orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    .bind(crate::dependencies::BLOCKED)
    .bind(INSTANCE_VM_LIMIT_REACHED)
    .bind(crate::orchestrator::UNCONFIGURED)
    .bind(crate::orchestrator::UNAVAILABLE)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0).map_err(Error::from))
    .collect()
}

/// Requested backlog starts without an Instance, oldest first.
pub(crate) async fn requested_backlog() -> Result<Vec<i64>> {
    sql(
        "SELECT t.id FROM tasks t JOIN task_starts b ON b.task_id = t.id
         WHERE t.parent_id IS NULL AND t.status = 'backlog'
            AND b.start_requested_at IS NOT NULL AND b.instance_id IS NULL
         ORDER BY b.start_requested_at, t.id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0).map_err(Error::from))
    .collect()
}

/// The top-level `todo` tasks whose start is not queued, oldest ready first (`ready_at`, then id): no requested start
/// and no Instance. A flagged task waits for its operator's `task:start`, unless the flag is only about its owner
/// ([`Row::hold`]), and a task with a blocker that has not completed waits for it ([`crate::dependencies::recover`] holds
/// it).
pub(crate) async fn unqueued_todo() -> Result<Vec<i64>> {
    sql(concat!(
        "SELECT t.id FROM tasks t LEFT JOIN task_starts b ON b.task_id = t.id
         WHERE t.parent_id IS NULL AND t.status = 'todo'
            AND (t.attention_reason IS NULL OR t.attention_reason IN
                ('owner_thread_missing', 'owner_thread_archived', 'owner_environment_missing'))
            AND b.instance_id IS NULL AND b.start_requested_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM task_dependencies d LEFT JOIN tasks x ON x.id = d.blocker_id
                WHERE d.task_id = t.id AND ",
        unresolved_blocker!("t"),
        ")
         ORDER BY t.ready_at, t.id"
    ))?
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0).map_err(Error::from))
    .collect()
}

/// The `running` top-level tasks bound to an Instance that have no workflow and are not yet flagged `turn_failed`.
/// Binding sets `running` (`provisioned`), and only a workflow moves a task on to `reviewing` or `waiting_for_review`,
/// so a start cut off between binding and saving its first turn is always `running`.
pub(crate) async fn stranded() -> Result<Vec<i64>> {
    sql(
        "SELECT t.id FROM tasks t JOIN task_instances b ON b.task_id = t.id
         WHERE t.parent_id IS NULL AND t.status = 'running'
            AND b.instance_id IS NOT NULL
            AND t.attention_reason IS NOT 'turn_failed'
            AND NOT EXISTS (SELECT 1 FROM task_workflows w WHERE w.task_id = t.id)
         ORDER BY t.id",
    )?
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0).map_err(Error::from))
    .collect()
}

/// Records what the task's copy actually started from, in the caller's fenced transaction. A value the copy did not
/// report keeps the one recorded before, so a replayed start never erases it.
pub(crate) async fn record_actual_base(
    task: i64,
    commit: Option<&str>,
    vm_template: Option<&str>,
) -> Result<()> {
    sql(
        "UPDATE task_instances SET actual_base_commit = COALESCE(?2, actual_base_commit),
            actual_vm_template = COALESCE(?3, actual_vm_template)
         WHERE task_id = ?1",
    )?
    .bind(task)
    .bind(commit)
    .bind(vm_template)
    .statement()
    .await?;
    Ok(())
}

/// The commit and `VMPal` template the task's copy was recorded starting from, if any.
pub(crate) async fn actual_base(task: i64) -> Result<(Option<String>, Option<String>)> {
    let Some(row) = sql(
        "SELECT actual_base_commit, actual_vm_template FROM task_instances WHERE task_id = ?1",
    )?
    .bind(task)
    .select_one()
    .await?
    else {
        return Ok((None, None));
    };
    Ok((row.try_get(0)?, row.try_get(1)?))
}

/// Binds `instance` to `task` and starts it at `now`, which ends its wait in `todo`.
pub(crate) async fn provisioned(task: i64, instance: i64, now: DateTime<Utc>) -> Result<()> {
    count_blocked_wait(task, now).await?;
    sql(
        "UPDATE task_instances SET instance_id = ?2, start_requested_at = NULL, waiting_code = NULL,
            waiting_message = NULL, waiting_since = NULL,
            queued_at = CASE WHEN host IS NULL THEN NULL ELSE queued_at END
         WHERE task_id = ?1",
    )?
    .bind(task)
    .bind(instance)
    .statement()
    .await?;
    sql("UPDATE tasks SET status = ?2, started_at = ?3, updated_at = ?3 WHERE id = ?1")?
        .bind(task)
        .bind(crate::model::TaskStatus::Running.as_str())
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Whether ending a task deletes its `task_instances` row or keeps it while async Instance removal runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstanceRow {
    Remove,
    Keep,
}

/// Ends a task with `status`, clearing its attention, which closes its open `task_attention_events` row. Returns whether the
/// task was open until now: a repeated end counts nothing.
#[cfg(test)]
pub(crate) async fn end(
    task: i64,
    status: crate::model::TaskStatus,
    now: DateTime<Utc>,
) -> Result<bool> {
    end_keeping_instance(task, status, now, InstanceRow::Remove).await
}

/// [`end`], optionally keeping the `task_instances` binding (name, instance ID, host and VM slot) while asynchronous
/// Instance removal runs or retries after completion. When `instance` is [`InstanceRow::Keep`], start/wake/teardown
/// requests on the binding are cleared, and [`finish_cleanup`] removes the row once `instance.destroy` confirms the
/// Instance gone.
pub(crate) async fn end_keeping_instance(
    task: i64,
    status: crate::model::TaskStatus,
    now: DateTime<Utc>,
    instance: InstanceRow,
) -> Result<bool> {
    let now = ts(now);
    let open =
        sql("SELECT status NOT IN ('completed', 'failed', 'cancelled') FROM tasks WHERE id = ?1")?
            .bind(task)
            .scalar::<bool>()
            .await?
            .unwrap_or(false);
    sql(
        "UPDATE tasks SET status = ?2, ended_at = COALESCE(ended_at, ?3), updated_at = ?3,
            attention_reason = NULL, attention_message = NULL, attention_since = NULL
         WHERE id = ?1 AND status != ?2",
    )?
    .bind(task)
    .bind(status.as_str())
    .bind(&now)
    .statement()
    .await?;
    sql(
        "UPDATE tasks SET status = 'cancelled', ended_at = ?2, updated_at = ?2
         WHERE parent_id = ?1 AND status IN ('todo', 'running', 'reviewing')",
    )?
    .bind(task)
    .bind(&now)
    .statement()
    .await?;
    dequeue(task).await?;
    match instance {
        InstanceRow::Keep => {
            sql("UPDATE task_instances
                 SET active_owner = NULL, attempt_generation = attempt_generation + 1,
                     start_requested_at = NULL, waiting_code = NULL, waiting_message = NULL,
                     waiting_since = NULL, queued_at = NULL,
                     wake_requested_at = NULL, wake_operation_id = NULL,
                     wake_waiting_code = NULL, wake_waiting_message = NULL, wake_waiting_since = NULL,
                     teardown_end = NULL
                 WHERE task_id = ?1")?
            .bind(task)
            .statement()
            .await?;
        }
        InstanceRow::Remove => {
            sql("DELETE FROM task_instances WHERE task_id = ?1")?
                .bind(task)
                .statement()
                .await?;
        }
    }
    // An ended task holds no Project reservation; one its successor holds stays.
    crate::reservation::release(task).await?;
    // An ended task retries nothing (a failed async cleanup records a fresh `cleanup` retry afterwards).
    sql("DELETE FROM task_retries WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await?;
    Ok(open)
}

/// Completes asynchronous cleanup of an ended task once its task Instance is confirmed removed: deletes its retained
/// `task_instances` row (releasing any held VM slot), removes any `cleanup` retry row, and clears `cleanup_failed`.
pub(crate) async fn finish_cleanup(task: i64, now: DateTime<Utc>) -> Result<()> {
    let now = ts(now);
    sql("DELETE FROM task_instances WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await?;
    sql("DELETE FROM task_retries WHERE task_id = ?1 AND kind = 'cleanup'")?
        .bind(task)
        .statement()
        .await?;
    sql(
        "UPDATE tasks SET attention_reason = NULL, attention_message = NULL, attention_since = NULL,
            updated_at = ?2
         WHERE id = ?1 AND attention_reason = 'cleanup_failed'",
    )?
    .bind(task)
    .bind(&now)
    .statement()
    .await?;
    Ok(())
}

/// Task groups that still own a running workflow's Instance.
pub(crate) async fn conn_instances() -> Result<Vec<i64>> {
    sql("SELECT b.instance_id FROM task_instances b JOIN tasks t ON t.id = b.task_id
         WHERE b.instance_id IS NOT NULL AND t.status IN ('running', 'reviewing', 'waiting_for_review')
         ORDER BY b.instance_id")?
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0).map_err(Error::from))
        .collect()
}

/// What the host's VM slots answered a start.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    /// The start holds a slot and may ask for its copy.
    Slot(String),
    /// No slot is free, or starts are queued ahead; the start waits at this 1-based place.
    Queued { position: i64 },
}

/// Claim a parked VM's original host in the transaction recording its wake. A wake
/// waiting behind a sleep can already own this slot. A held template refresh never stops it:
/// the refresh is sent only once the Mac keeps no task binding, so no wake is left to claim.
pub(crate) async fn claim_vm_slot(task: i64, instance: i64, node: &NodeFacts) -> Result<bool> {
    if !node.online || node.platform != "macos" {
        return Ok(false);
    }
    let free = slots_held(&node.name).await? < i64::from(node.max_concurrent_vms);
    Ok(sql(
        "UPDATE task_instances SET slot_taken_at = COALESCE(slot_taken_at, ?4)
            WHERE task_id = ?1 AND instance_id = ?2 AND host = (SELECT id FROM nodes WHERE name = ?3)
              AND (slot_taken_at IS NOT NULL OR ?5)",
    )?
    .bind(task)
    .bind(instance)
    .bind(&node.name)
    .bind(ts(Utc::now()))
    .bind(free)
    .update()
    .await?
        > 0)
}

/// The node refused to start this VM. Keep its placement and any waiting step.
pub(crate) async fn release_refused_slot(task: i64, instance: i64) -> Result<()> {
    sql("UPDATE task_instances SET slot_taken_at = NULL
         WHERE task_id = ?1 AND instance_id = ?2 AND host IS NOT NULL")?
    .bind(task)
    .bind(instance)
    .statement()
    .await?;
    Ok(())
}

/// A stopped VM keeps its placement. Power alone cannot prove the VM stopped:
/// a failed or interrupted wake can start it before Hub records it awake.
/// Test the binding, active claims and last power order in the release itself. A wake the agent was too old to run
/// changed nothing, so the order before it decides: a sleep or a start refused at the VM limit left the VM stopped.
pub(crate) async fn release_parked_slot(task: i64, instance: i64) -> Result<bool> {
    Ok(sql(
        "UPDATE task_instances SET slot_taken_at = NULL
        WHERE task_id = ?1 AND instance_id = ?2 AND host IS NOT NULL AND slot_taken_at IS NOT NULL
          AND EXISTS (SELECT 1 FROM instances i WHERE i.id = ?2 AND i.node = task_instances.host
                        AND i.power = 'asleep')
          AND (wake_operation_id IS NULL OR EXISTS (
              SELECT 1 FROM operations WHERE id = task_instances.wake_operation_id
                AND status IN ('succeeded', 'failed', 'cancelled')))
          AND (SELECT finished_at IS NOT NULL AND ((kind = 'instance.sleep' AND status = 'succeeded')
                 OR (kind = 'instance.wake' AND status = 'failed' AND error_code IS ?4))
               FROM operations WHERE kind IN ('instance.sleep', 'instance.wake')
                 AND json_extract(params, '$.instance_id') = ?2
                 AND NOT (kind = 'instance.wake' AND status = 'failed' AND error_code IS ?3)
               ORDER BY rowid DESC LIMIT 1)
          AND NOT EXISTS (SELECT 1 FROM operations WHERE kind = 'instance.wake'
               AND status IN ('queued', 'running') AND json_extract(params, '$.instance_id') = ?2)",
    )?
    .bind(task)
    .bind(instance)
    .bind(INSTANCE_AGENT_UPGRADE_REQUIRED)
    .bind(INSTANCE_VM_LIMIT_REACHED)
    .update()
    .await?
        > 0)
}

/// Recover a sleep that committed without a live park waiter, including one resumed at boot.
pub(crate) async fn reconcile_parked_slots(node: Option<&str>) -> Result<()> {
    let rows = sql("SELECT b.task_id, b.instance_id FROM task_instances b
          JOIN instances i ON i.id = b.instance_id AND i.node = b.host
          WHERE b.slot_taken_at IS NOT NULL AND i.power = 'asleep'
            AND (?1 IS NULL OR b.host = (SELECT id FROM nodes WHERE name = ?1))")?
    .bind(node)
    .select()
    .await?;
    for row in rows {
        release_parked_slot(row.try_get(0)?, row.try_get(1)?).await?;
    }
    Ok(())
}

/// A template refresh whose turn came (a running single-node converge) holds its Mac: it takes
/// no new task. A queued one waits in the Mac FIFO and holds nothing. An ordinary converge or
/// provider CLI install never claims task capacity.
async fn maintenance_held(host: &str) -> Result<bool> {
    Ok(sql(
        "SELECT EXISTS(SELECT 1 FROM operations WHERE node = (SELECT id FROM nodes WHERE name = ?1)
        AND kind = 'node.converge' AND status = 'running'
        AND json_type(params, '$.provider_template') = 'object')",
    )?
    .bind(host)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// The templates of the Macs a template refresh holds: what each reports, and the one it refreshes,
/// which its report can miss while the Mac swaps it.
async fn held_templates(nodes: &[NodeFacts]) -> Result<Vec<String>> {
    let mut templates = Vec::new();
    for held in sql(
        "SELECT COALESCE((SELECT name FROM node_names WHERE id = node), node), json_extract(params, '$.provider_template.name') FROM operations
         WHERE kind = 'node.converge' AND status = 'running'
           AND json_type(params, '$.provider_template') = 'object'",
    )?
    .select()
    .await?
    {
        let host: String = held.try_get(0)?;
        templates.push(held.try_get(1)?);
        if let Some(node) = nodes.iter().find(|node| node.name == host) {
            templates.extend(node.vm_templates.iter().cloned());
        }
    }
    Ok(templates)
}

/// The Macs that template refreshes queued before `at` keep from a start of `runner` queued at `at`,
/// as an older start does. Once a held Mac serves the same template, they keep nothing from it:
/// their Macs share its work, so they wait for that refresh to end ([`provider_template_turn`]).
pub(crate) async fn refreshes_ahead(
    runner: &Runner,
    nodes: &[NodeFacts],
    at: &str,
) -> Result<Vec<String>> {
    if held_templates(nodes).await?.contains(&runner.vm_template) {
        return Ok(Vec::new());
    }
    Ok(queued_refreshes()
        .await?
        .into_iter()
        .filter(|(_, host, template, since)| {
            since.as_str() < at
                && nodes
                    .iter()
                    .any(|node| node.name == *host && may_hold(node, template))
        })
        .map(|(_, host, ..)| host)
        .collect())
}

/// Whether `node` can hold `template`: it reports it, or lists no templates at all (neither stopped nor running), as
/// right after its agent starts. A refresh of a template its Mac's list lacks keeps its place but nothing from others.
fn may_hold(node: &NodeFacts, template: &str) -> bool {
    (node.vm_templates.is_empty() && node.running_vm_templates.is_empty())
        || node.vm_templates.iter().any(|name| name == template)
}

/// Called inside the Hub transaction that claims the queued template refresh `operation`. Goes
/// through all queued refreshes, oldest first, and gives each its Mac when:
/// - the Mac reports the template, and no older refresh waits for the same Mac;
/// - no start queued before it can use that Mac;
/// - no Mac that a refresh holds, or that an older one gets here, reports a template this Mac
///   reports too and still takes tasks for: one of the Macs that can run a task stays available.
///   A Mac whose template a rollout withdrew takes none, so it never waits for another Mac's task.
///
/// So whichever refresh checks first, the oldest that can go takes a shared turn, and one that
/// cannot go yet delays only its own Mac. From its turn on the Mac takes no new task, while its
/// running and parked tasks continue.
pub(crate) async fn provider_template_turn(
    nodes: &[NodeFacts],
    operation: &str,
) -> orbit_extension::HostResult<bool> {
    let mut taken = held_templates(nodes).await?;
    let starts = mac_waiters().await?;
    let mut waited_for = Vec::new();
    for (id, host, template, since) in queued_refreshes().await? {
        let Some(node) = nodes
            .iter()
            .find(|node| node.name == host && may_hold(node, &template))
        else {
            continue;
        };
        let turn = !waited_for.contains(&host)
            && node.online
            && node.in_mac_task_pool()
            && node.vm_templates.contains(&template)
            && !node
                .vm_templates
                .iter()
                .any(|name| taken.contains(name) && takes_tasks(node, name))
            && !starts.iter().any(|(_, queued, runner)| {
                queued < &since && runner.as_ref().is_some_and(|r| r.accepts(node))
            });
        if id == operation {
            return Ok(turn);
        }
        if turn {
            taken.extend(node.vm_templates.iter().cloned());
        }
        waited_for.push(host);
    }
    Ok(false)
}

/// The templates the next task VMs are cloned from: each Project's runner and the runners of tasks not started yet.
pub(crate) async fn runner_templates() -> Result<Vec<String>> {
    sql("SELECT vm_template FROM task_project_runners
         UNION SELECT runner_template FROM tasks WHERE status = 'todo' AND runner_template IS NOT NULL")?
    .select()
    .await?
    .iter()
    .map(|r| Ok(r.try_get(0)?))
    .collect()
}

/// Whether new tasks may still start from `template` on `node`.
fn takes_tasks(node: &NodeFacts, template: &String) -> bool {
    node.ready_templates
        .as_ref()
        .is_none_or(|ready| ready.contains(template))
}

/// The queued template refreshes in FIFO order: Operation, Mac, template and request time.
async fn queued_refreshes() -> Result<Vec<(String, String, String, String)>> {
    sql(
        "SELECT id, COALESCE((SELECT name FROM node_names WHERE id = node), node), json_extract(params, '$.provider_template.name'), created_at FROM operations
         WHERE kind = 'node.converge' AND status = 'queued'
           AND json_type(params, '$.provider_template') = 'object'
         ORDER BY created_at, rowid",
    )?
    .select()
    .await?
    .iter()
    .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?, r.try_get(3)?)))
    .collect()
}

/// Whether a VM of a failed Instance may remain on `node`. A create that failed or was cancelled
/// and rolled back confirmed its VM gone and keeps only the record, for a retry. After any other
/// failure (the rollback's destroy, an interrupted create, a later destroy) only a person removes
/// the VM. An Instance with an open Operation is not settled yet.
async fn failed_vm_remains(node: &str) -> Result<bool> {
    Ok(sql("SELECT EXISTS(SELECT 1 FROM instances i JOIN instance_vm_templates v ON v.instance_id = i.id
         WHERE i.node = (SELECT id FROM nodes WHERE name = ?1) AND i.status = 'failed'
           AND NOT EXISTS (SELECT 1 FROM operations o WHERE o.status IN ('queued','running')
                 AND json_extract(o.params, '$.instance_id') = i.id)
           AND NOT COALESCE((SELECT o.status IN ('failed','cancelled') AND o.error_code NOT IN
                     (?2, 'operation.interrupted', 'operation.interrupted_by_database_restore')
                 FROM operations o WHERE o.kind = 'instance.create'
                   AND json_extract(o.params, '$.instance_id') = i.id
                 ORDER BY o.rowid DESC LIMIT 1), 0))")?
    .bind(node)
    .bind(orbit_proto::instance::INSTANCE_ROLLBACK_DESTROY_FAILED)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// Called inside the Hub transaction that sends the held template refresh: the Mac runs and
/// keeps no task VM. The Mac's own inspection then judges the template. A parked VM still owns its
/// placement, even after returning its running slot. Starts that did not reach the Mac cannot reach
/// it while the refresh holds it. Refuses
/// `provider_template.unavailable` when a failed VM may remain: no queued work ends it, so waiting
/// would hold the Mac for good.
pub(crate) async fn provider_template_idle(node: &NodeFacts) -> orbit_extension::HostResult<bool> {
    if failed_vm_remains(&node.name).await? {
        return Err(Refusal::conflict(
            "provider_template.unavailable",
            "A failed VM on the Mac may still exist. Destroy its Instance, then ask again.",
        ));
    }
    if !node.online || !node.in_mac_task_pool() || node.task_vm_count != 0 {
        return Ok(false);
    }
    let busy = sql(
        "SELECT EXISTS(
        SELECT 1 FROM task_instances b LEFT JOIN instances i ON i.id = b.instance_id
        WHERE i.node = (SELECT id FROM nodes WHERE name = ?1) OR (b.host = (SELECT id FROM nodes WHERE name = ?1) AND (b.slot_taken_at IS NOT NULL OR b.instance_id IS NOT NULL
            OR b.start_requested_at IS NOT NULL OR b.wake_requested_at IS NOT NULL OR b.wake_operation_id IS NOT NULL))
        UNION ALL SELECT 1 FROM instances i JOIN instance_vm_templates v ON v.instance_id = i.id
        WHERE i.node = (SELECT id FROM nodes WHERE name = ?1) AND (i.status != 'failed' OR EXISTS (
            SELECT 1 FROM operations o WHERE o.status IN ('queued','running')
              AND json_extract(o.params, '$.instance_id') = i.id))
        UNION ALL SELECT 1 FROM operations o WHERE o.status IN ('queued','running')
          AND ((o.node = (SELECT id FROM nodes WHERE name = ?1) AND o.kind IN ('instance.create','instance.wake'))
            OR EXISTS (SELECT 1 FROM capacity_reservations c WHERE c.operation_id = o.id AND c.node = (SELECT id FROM nodes WHERE name = ?1)))
        )",
    )?
    .bind(&node.name)
    .scalar::<bool>()
    .await
    .map_err(crate::database_error)?
    .unwrap_or(false);
    Ok(!busy)
}

/// Counts the slots held on `host`.
async fn slots_held(host: &str) -> Result<i64> {
    Ok(
        sql("SELECT COUNT(*) FROM task_instances WHERE host = (SELECT id FROM nodes WHERE name = ?1) AND slot_taken_at IS NOT NULL")?
            .bind(host)
            .scalar::<i64>()
            .await?
            .unwrap_or(0),
    )
}

/// Rank only free, compatible hosts. The caller holds the same transaction through the slot write.
pub(crate) async fn select_mac_task_placement<'a>(
    runner: &Runner,
    nodes: &'a [NodeFacts],
    excluded: &[String],
) -> Result<Option<&'a str>> {
    let mut best = None;
    for node in nodes {
        if excluded.contains(&node.name)
            || !runner.accepts(node)
            || maintenance_held(&node.name).await?
        {
            continue;
        }
        let held = slots_held(&node.name).await?;
        if held < i64::from(node.max_concurrent_vms) {
            let rank = (
                node.task_priority,
                held,
                node.max_concurrent_vms,
                std::cmp::Reverse(node.name.as_str()),
            );
            best = Some(best.map_or(rank, |previous| std::cmp::max(previous, rank)));
        }
    }
    Ok(best.map(|(_, _, _, std::cmp::Reverse(name))| name))
}

pub(crate) async fn take_slot(task: i64, host: &str, now: DateTime<Utc>) -> Result<()> {
    let taken = sql("UPDATE task_instances SET host = n.id, queued_at = COALESCE(queued_at, ?3), slot_taken_at = ?3
         FROM nodes n WHERE task_id = ?1 AND n.name = ?2")?
        .bind(task)
        .bind(host)
        .bind(ts(now))
        .update()
        .await?;
    // A slot without its Mac would be held and never given back.
    if taken == 0 {
        return Err(laravel::Error::msg(format!("task {task} took no slot on node {host}")).into());
    }
    Ok(())
}

/// The task's place in the Mac FIFO; `now` when it has none yet.
async fn queued_since(task: i64, now: DateTime<Utc>) -> Result<String> {
    Ok(
        sql("SELECT queued_at FROM task_instances WHERE task_id = ?1 AND queued_at IS NOT NULL")?
            .bind(task)
            .scalar::<String>()
            .await?
            .unwrap_or_else(|| ts(now)),
    )
}

/// Move an uncreated VM to another free Mac under the same attempt fence. It may not take a Mac
/// from a template refresh queued before it.
pub(crate) async fn spillover(
    task: i64,
    runner: &Runner,
    nodes: &[NodeFacts],
    excluded: &[String],
    now: DateTime<Utc>,
) -> Result<Option<String>> {
    let mut excluded = excluded.to_vec();
    excluded.extend(refreshes_ahead(runner, nodes, &queued_since(task, now).await?).await?);
    let Some(node) = select_mac_task_placement(runner, nodes, &excluded).await? else {
        return Ok(None);
    };
    take_slot(task, node, now).await?;
    Ok(Some(node.to_owned()))
}

/// Resolve the current task override or Project default. An override without a hint never inherits
/// the Project hint. A changed execution policy must go back through lifecycle validation.
pub(crate) async fn mac_waiters() -> Result<Vec<(i64, String, Option<Runner>)>> {
    sql(concat!(
        "SELECT b.task_id, COALESCE(b.queued_at, b.start_requested_at),
            CASE WHEN t.runner_template IS NULL THEN r.node ELSE t.runner_node END,
            CASE WHEN t.runner_template IS NULL THEN COALESCE((SELECT name FROM node_names WHERE id = r.node), r.node)
                 ELSE COALESCE((SELECT name FROM node_names WHERE id = t.runner_node), t.runner_node) END,
            CASE WHEN e.execution = 'web_lab' OR (e.execution = 'mac_runner' AND r.vm_template IS NULL)
                 THEN NULL ELSE COALESCE(t.runner_template, r.vm_template) END
         FROM task_starts b JOIN tasks t ON t.id = b.task_id
         LEFT JOIN task_project_runners r ON r.project_id = t.project_id
         LEFT JOIN task_project_execution e ON e.project_id = t.project_id
         WHERE b.host IS NULL AND b.instance_id IS NULL AND b.start_requested_at IS NOT NULL
            AND t.status = 'todo'
            AND b.slot_taken_at IS NULL AND b.queued_at IS NOT NULL AND b.waiting_code = ?1
            AND NOT EXISTS (SELECT 1 FROM task_dependencies d LEFT JOIN tasks x ON x.id = d.blocker_id
                WHERE d.task_id = t.id AND ",
        unresolved_blocker!("t"),
        ")
         ORDER BY b.queued_at, b.task_id"
    ))?
        .bind(INSTANCE_VM_LIMIT_REACHED).select().await?.iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, Runner::from_columns(r.try_get(2)?, r.try_get(3)?, r.try_get(4)?))))
        .collect()
}

/// Only an unused claim may be surrendered. Count this claim against
/// the current limit, keeping its FIFO place if it needs to move. A claim taken before a
/// template refresh's turn keeps its Mac: the refresh waits for it.
pub(crate) async fn revalidate_claim(
    task: i64,
    host: &str,
    runner: &Runner,
    nodes: &[NodeFacts],
) -> Result<bool> {
    if let Some(node) = nodes
        .iter()
        .find(|node| node.name == host && runner.accepts(node))
        && slots_held(host).await? <= i64::from(node.max_concurrent_vms)
    {
        return Ok(false);
    }
    give_back_slot(task).await
}

/// Preserve a preclaimed slot, also on a Mac a template refresh holds since. Older starts and
/// older template refreshes have first claim on any Mac they can use.
pub(crate) async fn admit(
    task: i64,
    runner: &Runner,
    nodes: &[NodeFacts],
    now: DateTime<Utc>,
) -> Result<Admission> {
    if let Some(host) =
        sql("SELECT COALESCE((SELECT name FROM node_names WHERE id = task_instances.host), task_instances.host) FROM task_instances WHERE task_id = ?1 AND slot_taken_at IS NOT NULL")?
            .bind(task)
            .scalar::<String>()
            .await?
    {
        return Ok(Admission::Slot(host));
    }
    let at = queued_since(task, now).await?;
    let waiters = mac_waiters().await?;
    let ahead = waiters
        .iter()
        .take_while(|(id, queued, _)| (queued, *id) < (&at, task))
        .collect::<Vec<_>>();
    let mut reserved = nodes
        .iter()
        .filter(|node| {
            ahead
                .iter()
                .any(|(_, _, older)| older.as_ref().is_some_and(|r| r.accepts(node)))
        })
        .map(|node| node.name.clone())
        .collect::<Vec<_>>();
    reserved.extend(refreshes_ahead(runner, nodes, &at).await?);
    if let Some(host) = select_mac_task_placement(runner, nodes, &reserved).await? {
        take_slot(task, host, now).await?;
        return Ok(Admission::Slot(host.to_owned()));
    }
    sql("UPDATE task_instances SET host = NULL, queued_at = ?2, waiting_code = ?3 WHERE task_id = ?1")?
        .bind(task).bind(&at).bind(INSTANCE_VM_LIMIT_REACHED).statement().await?;
    Ok(Admission::Queued {
        position: queued_ahead(INSTANCE_VM_LIMIT_REACHED, &at, task).await? + 1,
    })
}

/// Gives a held slot back and keeps the start queued at its original place, with its wait recorded.
pub(crate) async fn requeue(
    task: i64,
    code: &str,
    message: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE task_instances SET host = NULL, slot_taken_at = NULL WHERE task_id = ?1")?
        .bind(task)
        .statement()
        .await?;
    wait(task, code, message, now).await
}

/// Leaves the Mac FIFO and gives a held slot back, as a failure that waiting cannot fix does: the start's request
/// ends next. Returns whether a slot was held. A task that already has its Instance keeps its slot: its VM exists.
pub(crate) async fn drop_slot(task: i64) -> Result<bool> {
    Ok(sql(
        "UPDATE task_instances SET host = NULL, slot_taken_at = NULL, queued_at = NULL
            WHERE task_id = ?1 AND instance_id IS NULL
                AND (slot_taken_at IS NOT NULL OR queued_at IS NOT NULL)",
    )?
    .bind(task)
    .update()
    .await?
        > 0)
}

/// Gives a slot taken for a start that did not begin back, and keeps the start queued at its original place.
pub(crate) async fn give_back_slot(task: i64) -> Result<bool> {
    Ok(sql("UPDATE task_instances SET host = NULL, slot_taken_at = NULL WHERE task_id = ?1 AND slot_taken_at IS NOT NULL AND instance_id IS NULL")?
        .bind(task)
        .update()
        .await?
        > 0)
}

/// Releases the slot a task Instance held on `node` once core destroyed it: the Instance named `name` in `project`, as the
/// task reserved it. A failed rollback destroy left the slot held; a later destroy that succeeds frees it. Returns
/// whether a slot was released.
pub(crate) async fn release_destroyed_slot(project: i64, name: &str, node: &str) -> Result<bool> {
    Ok(sql("UPDATE task_instances SET slot_taken_at = NULL
         WHERE name = ?2 AND host = (SELECT id FROM nodes WHERE name = ?3) AND slot_taken_at IS NOT NULL
            AND task_id IN (SELECT id FROM tasks WHERE project_id = ?1)")?
    .bind(project)
    .bind(name)
    .bind(node)
    .update()
    .await?
        > 0)
}

/// A queued start's 1-based place in the shared Mac FIFO or the Linux capacity FIFO queue, or
/// none when it is not queued.
#[cfg(test)]
pub(crate) async fn position(task: i64) -> Result<Option<i64>> {
    let Some(row) = sql("SELECT queued_at, waiting_code FROM task_starts
         WHERE task_id = ?1 AND slot_taken_at IS NULL AND queued_at IS NOT NULL
           AND start_requested_at IS NOT NULL AND instance_id IS NULL")?
    .bind(task)
    .select_one()
    .await?
    else {
        return Ok(None);
    };
    let queued_at: String = row.try_get(0)?;
    let waiting_code: Option<String> = row.try_get(1)?;
    if let Some(
        code @ (INSTANCE_VM_LIMIT_REACHED | orbit_extension::INSTANCE_TASK_CAPACITY_REACHED),
    ) = waiting_code.as_deref()
    {
        return Ok(Some(queued_ahead(code, &queued_at, task).await? + 1));
    }
    Ok(None)
}

/// Waiting capacity-queued starts that sort before (`queued_at`, `task`).
pub(crate) async fn queued_ahead(code: &str, queued_at: &str, task: i64) -> Result<i64> {
    Ok(sql(
        "SELECT COUNT(*) FROM task_starts b JOIN tasks t ON t.id = b.task_id
         WHERE b.host IS NULL AND b.slot_taken_at IS NULL AND b.queued_at IS NOT NULL
           AND b.waiting_code = ?1 AND b.start_requested_at IS NOT NULL
           AND b.instance_id IS NULL AND t.status = 'todo'
           AND (CASE WHEN ?1 = ?4 THEN NOT EXISTS (
                 SELECT 1 FROM project_nested_fleets f WHERE f.project_id = t.project_id
               ) ELSE 0 END, b.queued_at, b.task_id)
             < (CASE WHEN ?1 = ?4 THEN NOT EXISTS (
                 SELECT 1 FROM project_nested_fleets f JOIN tasks x ON x.project_id = f.project_id WHERE x.id = ?3
               ) ELSE 0 END, ?2, ?3)",
    )?
    .bind(code)
    .bind(queued_at)
    .bind(task)
    .bind(orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    .scalar::<i64>()
    .await?
    .unwrap_or(0))
}

/// Nested fleets need x86 nodes. Give them first use of shared capacity, FIFO within each group.
pub(crate) async fn linux_queued_starts() -> Result<Vec<i64>> {
    sql(concat!(
        "SELECT b.task_id FROM task_starts b JOIN tasks t ON t.id = b.task_id
         WHERE b.host IS NULL AND b.slot_taken_at IS NULL AND b.queued_at IS NOT NULL
           AND b.waiting_code = ?1 AND b.start_requested_at IS NOT NULL
           AND b.instance_id IS NULL AND t.status = 'todo'
           AND NOT EXISTS (SELECT 1 FROM task_dependencies d LEFT JOIN tasks x ON x.id = d.blocker_id
                WHERE d.task_id = t.id AND ",
        unresolved_blocker!("t"),
        ")
         ORDER BY EXISTS (SELECT 1 FROM project_nested_fleets f WHERE f.project_id = t.project_id) DESC,
                  b.queued_at ASC, b.task_id ASC"
    ))?
    .bind(orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0).map_err(Error::from))
    .collect()
}

/// Whether at least one Linux task start is waiting in the FIFO capacity queue.
pub(crate) async fn has_linux_queued_starts() -> Result<bool> {
    Ok(sql(
        "SELECT 1 FROM task_starts b JOIN tasks t ON t.id = b.task_id
         WHERE b.host IS NULL AND b.slot_taken_at IS NULL AND b.queued_at IS NOT NULL
           AND b.waiting_code = ?1 AND b.start_requested_at IS NOT NULL
           AND b.instance_id IS NULL AND t.status = 'todo'
         LIMIT 1",
    )?
    .bind(orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    .select_one()
    .await?
    .is_some())
}

/// Whether another Linux task start (excluding `task`) is waiting in the FIFO capacity queue.
pub(crate) async fn has_other_linux_queued_starts(task: i64) -> Result<bool> {
    Ok(sql(
        "SELECT 1 FROM task_starts b JOIN tasks t ON t.id = b.task_id
         WHERE b.task_id != ?1 AND b.host IS NULL AND b.slot_taken_at IS NULL AND b.queued_at IS NOT NULL
           AND b.waiting_code = ?2 AND b.start_requested_at IS NOT NULL
           AND b.instance_id IS NULL AND t.status = 'todo'
         LIMIT 1",
    )?
    .bind(task)
    .bind(orbit_extension::INSTANCE_TASK_CAPACITY_REACHED)
    .select_one()
    .await?
    .is_some())
}

/// Whether a startup drain has Mac work.
pub(crate) async fn has_mac_queued_starts() -> Result<bool> {
    Ok(!mac_waiters().await?.is_empty())
}
