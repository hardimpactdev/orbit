//! Task delivery insights: the Conn Tasks panel report of `GET /api/v1/task-insights`, and the per-Project
//! [`TaskInsights`] summary that Metrics scrapes.
//!
//! The report follows the archived Orbit's task insights. A row is one top-level task that ended (completed, failed or
//! cancelled) or whose pull request merged. It counts at its merge when its pull request merged, as the per-Project
//! summary counts merges, and otherwise when it ended. A share with no sample is null, never 0.
//!
//! - Touchless: a merged row whose verified deploy settled (or whose Project deploys nothing it verifies), whose merged
//!   head Orbit produced, that no operator verb touched after it was ready ([`OPERATOR_VERBS`], from the Activities of
//!   `task` targets), and whose pull request no person changed by hand on GitHub (`external_touch`). Only tasks created
//!   since `track_touchless` was recorded count; a merged row still waiting for its deploy is not yet judged.
//! - First pass: a merged row whose first conclusive CI result (`task_first_ci`) passed, with no feedback fix-up,
//!   conflict round, failed Project check or outside commit. A row with no CI result recorded is not judged.
//! - Waste: every known token of a failed or cancelled row that did not merge, and of a merged row the tokens of the
//!   agents of its feedback fix-up subtasks. A completed row that did not merge wasted nothing.
//! - Open: the tasks that have not ended, now, apart from the window. One is stuck ([`stuck`]) while it needs
//!   attention, while it waits for review on a draft pull request, or while its pull request's last merge queue
//!   refusal has stood for [`STALE_REFUSAL`] with nothing else changing on the task.

use std::{collections::BTreeMap, ops::Range};

use axum::{
    Json,
    extract::{Query, rejection::QueryRejection},
};
use chrono::{DateTime, Datelike, DurationRound, SecondsFormat, TimeDelta, Utc};
use futures::future::BoxFuture;
use laravel::{container::Inject, db::Connection};
use orbit_extension::{
    Host, HostResult, Refusal,
    task_insights::{ProjectTaskInsights, TaskCycleTime, TaskInsights, TaskThroughput},
};
use orbit_proto::conn::{TurnFailureReason, Usage};
use serde::{Deserialize, Serialize};

use crate::problem::STALE_REFUSAL;

/// The trend covers this many whole UTC weeks, Monday to Monday, whatever the period.
const WEEKS: i32 = 12;

/// The Activities of an operator on a ready task that make it not touchless. Moving a task from the backlog to todo
/// (`task:update`) and the `task:finish` gate of an interactive task are its intended path, so they do not count.
const OPERATOR_VERBS: [&str; 8] = [
    "task:start",
    "task:wake",
    "task:turn",
    "task:resolve-conflicts",
    "task:complete",
    "task:request-changes",
    "task:model-set",
    "task:cancel",
];

/// The merge queue refusal of a pull request that is not open and ready for review, such as a draft.
const NOT_READY: &str = "tasks.pr_merge.not_ready";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
enum Period {
    #[serde(rename = "1h")]
    OneHour,
    #[serde(rename = "3h")]
    ThreeHours,
    #[serde(rename = "6h")]
    SixHours,
    #[serde(rename = "12h")]
    TwelveHours,
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[default]
    #[serde(rename = "30d")]
    Month,
}

impl Period {
    /// The period's duration and the step of its trend. The windows and the buckets both follow from it.
    fn span(self) -> (TimeDelta, TimeDelta) {
        match self {
            Self::OneHour => (TimeDelta::hours(1), TimeDelta::minutes(5)),
            Self::ThreeHours => (TimeDelta::hours(3), TimeDelta::minutes(15)),
            Self::SixHours => (TimeDelta::hours(6), TimeDelta::minutes(15)),
            Self::TwelveHours => (TimeDelta::hours(12), TimeDelta::minutes(30)),
            Self::Day => (TimeDelta::hours(24), TimeDelta::hours(1)),
            Self::Week => (TimeDelta::days(7), TimeDelta::days(1)),
            Self::Month => (TimeDelta::days(30), TimeDelta::days(1)),
        }
    }

    /// The previous and the current window. The current one ends at the next UTC boundary of the period's step, so it
    /// includes the bucket in progress; the previous one is as long and ends where the current one starts.
    fn windows(self, now: DateTime<Utc>) -> (Range<DateTime<Utc>>, Range<DateTime<Utc>>) {
        let (duration, step) = self.span();
        let to = truncate(now, step) + step;
        let from = to - duration;
        (from - duration..from, from..to)
    }

    /// The trend of the window that starts at `from`, oldest first, with every empty bucket: by day, or intraday for
    /// a period of hours. The other series is empty.
    fn series(self, rows: &[Row], from: DateTime<Utc>) -> (Vec<Day>, Vec<Hour>) {
        let (duration, step) = self.span();
        let to = from + duration;
        let buckets = std::iter::successors(Some(from), |start| Some(*start + step))
            .take_while(|start| *start < to)
            .map(|start| (start, summary(&within(rows, &(start..start + step)))));
        if step < TimeDelta::days(1) {
            let hourly = buckets.map(|(start, summary)| Hour {
                hour: rfc3339(start),
                summary,
            });
            (Vec::new(), hourly.collect())
        } else {
            let daily = buckets.map(|(start, summary)| Day {
                date: start.format("%Y-%m-%d").to_string(),
                summary,
            });
            (daily.collect(), Vec::new())
        }
    }
}

fn truncate(time: DateTime<Utc>, unit: TimeDelta) -> DateTime<Utc> {
    // Every step divides the UTC day, so its multiples since the Unix epoch are UTC boundaries and this cannot fail.
    time.duration_trunc(unit).unwrap_or(time)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Filters {
    #[serde(default)]
    period: Period,
    project_id: Option<i64>,
}

#[derive(Serialize)]
pub(super) struct Response {
    data: Report,
}

/// One period's numbers, the period before it, and their trends.
#[derive(Debug, Serialize)]
struct Report {
    period: Period,
    from: String,
    to: String,
    current: Summary,
    previous: Summary,
    /// The last 12 whole UTC weeks, oldest first.
    weekly: Vec<Week>,
    /// Each day of a `7d` or `30d` period, oldest first; empty for a period of hours.
    daily: Vec<Day>,
    /// Each intraday bucket ([`Period::span`]) of a period of hours, oldest first; empty for `7d` and `30d`.
    hourly: Vec<Hour>,
    breakdowns: Breakdowns,
    /// The per-Project summary of the same window, as Metrics reads it.
    projects: Vec<ProjectTaskInsights>,
    /// The tasks that have not ended, now.
    open: OpenSummary,
    /// The `needs_attention` flags raised in the window, by reason.
    attention_causes: AttentionCauses,
    /// Why agent runs failed, beside the unchanged `turn_failed` count of `attention_causes`.
    turn_failures: TurnFailures,
}

/// The top-level tasks that have not ended and are out of the backlog, as they are now.
#[derive(Debug, Default, PartialEq, Serialize)]
struct OpenSummary {
    total: u64,
    by_status: BTreeMap<String, u64>,
    /// Open tasks that are stuck ([`stuck`]): they need attention, wait for review on a draft, or hold a merge queue
    /// refusal that stood for [`STALE_REFUSAL`].
    stuck_count: u64,
    stuck_by_reason: BTreeMap<String, u64>,
    /// The nearest-rank median time since each open task was ready (or created, if it never was), by status.
    median_age_ms_by_status: BTreeMap<String, i64>,
    /// The open, unmerged task pull request whose recorded red check is the oldest.
    oldest_red_pr: Option<OldestRedPr>,
}

#[derive(Debug, PartialEq, Serialize)]
struct OldestRedPr {
    task_id: i64,
    project_id: i64,
    pull_request: i64,
    failed_at: String,
    failed_check: Option<String>,
    age_ms: i64,
}

/// `needs_attention` flags of top-level tasks raised in the window: still open, cleared since, and both.
#[derive(Debug, Default, PartialEq, Serialize)]
struct AttentionCauses {
    active: BTreeMap<String, u64>,
    cleared: BTreeMap<String, u64>,
    total: BTreeMap<String, u64>,
}

/// The most failed runs [`TurnFailures::runs`] names.
const FAILED_RUNS: i64 = 100;

/// Why agent runs of top-level tasks failed in the window, by typed reason.
///
/// `active`, `cleared` and `total` split the `turn_failed` flags of [`AttentionCauses`], one reason per flag, so each map
/// adds up to that count. A flag Conn gave no reason for, or from before reasons were kept, is `unknown`. `retried` and
/// `recovered` count failed runs instead: those Orbit continued without a flag, and those of a streak that ended in a
/// successful turn. Neither is an attention cause.
#[derive(Debug, Default, PartialEq, Serialize)]
struct TurnFailures {
    active: BTreeMap<String, u64>,
    cleared: BTreeMap<String, u64>,
    total: BTreeMap<String, u64>,
    retried: BTreeMap<String, u64>,
    recovered: BTreeMap<String, u64>,
    /// The newest failed runs of the window, at most [`FAILED_RUNS`], newest first.
    runs: Vec<FailedRun>,
}

#[derive(Debug, PartialEq, Serialize)]
struct FailedRun {
    task_id: i64,
    project_id: i64,
    run_id: String,
    reason: String,
    error_class: Option<String>,
    error_code: Option<String>,
    /// The automatic retries its streak had spent when it failed.
    retries: u64,
    /// What was done about it: `observed`, `waiting`, `retried`, `stopped` or `settled` (`task_turn_failures`).
    outcome: String,
    failed_at: String,
    recovered_at: Option<String>,
}

/// The numbers of the rows of one window. Shares run from 0 to 1, durations are nearest-rank medians in milliseconds.
#[derive(Debug, Default, PartialEq, Serialize)]
struct Summary {
    tasks: u64,
    completed: u64,
    merged: u64,
    failed_deploys: u64,
    settled_deploys: u64,
    failed_deploy_share: Option<f64>,
    maintenance_tasks: u64,
    maintenance_share: Option<f64>,
    /// Every known token of the rows; null when no row's tokens are known.
    tokens: Option<u64>,
    tokens_per_merged_pr: Option<u64>,
    /// Ready to merged, over merged rows.
    lead_time_ms: Option<i64>,
    /// Ready to verified deploy, over merged rows with a recorded deploy.
    delivery_time_ms: Option<i64>,
    /// Merged to verified deploy, over the same rows.
    deploy_wait_ms: Option<i64>,
    /// Pull request first published to merged, over merged rows with a recorded publication time.
    pr_merge_wait_ms: Option<i64>,
    /// Pull request first published to latest ready-for-review, over merged rows with both times recorded.
    pr_review_wait_ms: Option<i64>,
    /// Pull request latest ready-for-review to latest merge queue admission, over merged rows with both times recorded.
    pr_ready_to_enqueue_ms: Option<i64>,
    /// Pull request latest merge queue admission to merged, over merged rows with an observed queue admission.
    pr_queue_wait_ms: Option<i64>,
    /// Merged rows that passed their first CI with no rework, of merged rows with a recorded first CI result.
    pr_first_pass: Option<f64>,
    /// Wasted tokens of every known token.
    wasted_share: Option<f64>,
    /// Review verdicts per reviewed subtask.
    review_rounds: Option<f64>,
    /// Touchless rows of the judged rows of tracked tasks.
    touchless_share: Option<f64>,
}

#[derive(Debug, Serialize)]
struct Week {
    #[serde(rename = "week_start")]
    start: String,
    tasks: u64,
    merged: u64,
    tokens_per_merged_pr: Option<u64>,
}

#[derive(Debug, Serialize)]
struct Day {
    date: String,
    #[serde(flatten)]
    summary: Summary,
}

#[derive(Debug, Serialize)]
struct Hour {
    /// The UTC start of the bucket, which need not be a whole hour.
    hour: String,
    #[serde(flatten)]
    summary: Summary,
}

#[derive(Debug, Serialize)]
struct Breakdowns {
    /// By the model of each row's first implementer agent.
    model: Vec<BreakdownRow>,
}

#[derive(Debug, PartialEq, Serialize)]
struct BreakdownRow {
    key: String,
    label: String,
    tasks: u64,
    completed: u64,
    merged: u64,
    tokens_per_merged_pr: Option<u64>,
    lead_time_ms: Option<i64>,
    #[serde(rename = "yield")]
    merged_share: Option<f64>,
    touchless_share: Option<f64>,
}

pub(super) async fn show(
    host: Inject<dyn Host>,
    query: Result<Query<Filters>, QueryRejection>,
) -> HostResult<Json<Response>> {
    let invalid = || {
        Refusal::new(
            422,
            "validation_failed",
            "Use period 1h, 3h, 6h, 12h, 24h, 7d, or 30d and a positive Project ID.",
        )
    };
    let Query(filters) = query.map_err(|_| invalid())?;
    if filters.project_id.is_some_and(|id| id < 1) {
        return Err(invalid());
    }
    require_enabled(&*host).await?;
    let deployed_by_release = host.hub_release_projects().await?;
    let data = report(
        &host.database()?,
        Scope {
            project_id: filters.project_id,
            deployed_by_release: &deployed_by_release,
        },
        filters.period,
        Utc::now(),
    )
    .await
    .map_err(|error| read_failed(&error))?;
    Ok(Json(Response { data }))
}

async fn require_enabled(host: &dyn Host) -> HostResult<()> {
    if host.extension_enabled(crate::SLUG).await? {
        Ok(())
    } else {
        Err(Refusal::conflict(
            "extension.disabled",
            "The tasks extension is disabled.",
        ))
    }
}

fn read_failed(error: &laravel::Error) -> Refusal {
    tracing::error!(%error, "Could not read task insights");
    Refusal::new(500, "internal", "Could not read task insights.")
}

pub(super) struct Summarizer;

impl TaskInsights for Summarizer {
    fn summary<'a>(
        &'a self,
        host: &'a dyn Host,
        project_id: Option<i64>,
        window: Range<DateTime<Utc>>,
    ) -> BoxFuture<'a, HostResult<Vec<ProjectTaskInsights>>> {
        Box::pin(async move {
            require_enabled(host).await?;
            summarize(&host.database()?, project_id, window)
                .await
                .map_err(|error| read_failed(&error))
        })
    }
}

/// What the report reads: one Project or all, and the Projects a Hub release deploys.
#[derive(Clone, Copy)]
struct Scope<'a> {
    project_id: Option<i64>,
    deployed_by_release: &'a [i64],
}

/// The Monday 00:00 UTC that starts the week of `time`.
fn week_start(time: DateTime<Utc>) -> DateTime<Utc> {
    let day = truncate(time, TimeDelta::days(1));
    day - TimeDelta::days(i64::from(day.weekday().num_days_from_monday()))
}

async fn report(
    db: &Connection,
    scope: Scope<'_>,
    period: Period,
    now: DateTime<Utc>,
) -> laravel::Result<Report> {
    let project_id = scope.project_id;
    let (previous, window) = period.windows(now);
    let trend_start = week_start(now) - TimeDelta::weeks(i64::from(WEEKS - 1));
    let trend_end = trend_start + TimeDelta::weeks(WEEKS.into());
    let rows = rows(
        db,
        scope,
        trend_start.min(previous.start)..window.end.max(trend_end),
    )
    .await?;
    let current = within(&rows, &window);
    let (daily, hourly) = period.series(&rows, window.start);
    Ok(Report {
        period,
        from: rfc3339(window.start),
        to: rfc3339(window.end),
        weekly: (0..WEEKS)
            .map(|week| {
                let start = trend_start + TimeDelta::weeks(week.into());
                let rows = within(&rows, &(start..start + TimeDelta::weeks(1)));
                Week {
                    start: start.format("%Y-%m-%d").to_string(),
                    tasks: count(&rows, |_| true),
                    merged: count(&rows, |row| row.merged),
                    tokens_per_merged_pr: tokens_per_merged_pr(&rows),
                }
            })
            .collect(),
        daily,
        hourly,
        breakdowns: Breakdowns {
            model: by_model(&current),
        },
        previous: summary(&within(&rows, &previous)),
        current: summary(&current),
        projects: summarize(db, project_id, window.clone()).await?,
        open: open(db, project_id, now).await?,
        attention_causes: attention_causes(db, project_id, window.clone()).await?,
        turn_failures: turn_failures(db, project_id, window).await?,
    })
}

/// The rows that count in the half-open range.
fn within<'a>(rows: &'a [Row], range: &Range<DateTime<Utc>>) -> Vec<&'a Row> {
    let range = range.start.timestamp_millis()..range.end.timestamp_millis();
    rows.iter().filter(|row| range.contains(&row.at)).collect()
}

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// One top-level task, with the facts the report reads from it.
#[derive(Debug, Default)]
struct Row {
    /// When the row counts, in Unix milliseconds: when its pull request merged, or else when the task ended.
    at: i64,
    completed: bool,
    merged: bool,
    /// Failed or rolled back, over merges with a settled deploy only.
    failed_deploy: Option<bool>,
    work: Work,
    /// The model of the task's first implementer agent.
    model: Option<String>,
    /// The tokens of every agent of the task whose usage is known; null when none is.
    tokens: Option<u64>,
    /// Known tokens spent on work that did not land: all of a failed or cancelled task that did not merge, and the
    /// agents of the feedback fix-up subtasks of a merged one.
    wasted: Option<u64>,
    lead: Option<i64>,
    pr_merge_wait: Option<i64>,
    pr_review_wait: Option<i64>,
    pr_ready_to_enqueue: Option<i64>,
    pr_queue_wait: Option<i64>,
    /// Ready to verified deploy.
    delivery: Option<i64>,
    /// Merged to verified deploy.
    deploy_wait: Option<i64>,
    /// Whether a merged row passed its first CI with no rework; null when no first CI result is recorded.
    first_pass: Option<bool>,
    verdicts: u64,
    reviewed_subtasks: u64,
    /// Whether the row was touchless; null when it is not judged: an untracked task, or a merge waiting for its deploy.
    touchless: Option<bool>,
}

/// Only maintenance explicitly recorded for the task's own Project is identifiable.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Work {
    #[default]
    Other,
    /// A dependency maintenance round or a shared base branch CI repair.
    AutomatedMaintenance,
}

/// What became of a merged row's deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deploy {
    /// A verified release contains the merge.
    Verified,
    /// The release with the merge failed or was rolled back.
    Failed,
    /// The Project deploys its merges, and no release has settled with the merge yet, or none ever can be verified
    /// because the merge commit is not recorded. A Hub release deploys the Project, or its live Instance deploys
    /// automatically: its production Instance, or its default when it has none, as releases are followed.
    Pending,
    /// Nothing deploys the merge automatically: no Hub release, and the live Instance does not deploy by itself.
    Untracked,
}

impl Deploy {
    fn parse(word: Option<&str>) -> Self {
        match word {
            Some("verified") => Self::Verified,
            Some("failed") => Self::Failed,
            Some("pending") => Self::Pending,
            _ => Self::Untracked,
        }
    }
}

/// How a row's task ended.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Not yet: its pull request merged while it is still open.
    #[default]
    Open,
    Completed,
    /// Failed or cancelled.
    Abandoned,
}

/// What an operator did to a row's task once it was ready.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Operator {
    /// The task predates `track_touchless`, so its operator Activities are not known.
    #[default]
    Untracked,
    Untouched,
    /// An operator verb succeeded on the task after it was ready.
    Touched,
}

/// A task agent: role, model, the latest Conn usage snapshot of each conversation it ran, each once, and whether it
/// works a feedback fix-up subtask. An agent with no kept conversation has its own row's usage as its only one.
type Agent = (String, String, Vec<Option<String>>, bool);

/// The facts of a row as SQLite read them, before the report judges them.
#[derive(Debug, Default)]
struct Facts {
    at: i64,
    end: End,
    ready: Option<i64>,
    merged: Option<i64>,
    published: Option<i64>,
    pr_ready: Option<i64>,
    pr_enqueued: Option<i64>,
    deployed: Option<i64>,
    deploy: Option<Deploy>,
    work: Work,
    /// `passed` or `failed`, the first conclusive CI result on the task's pull request.
    first_ci: Option<String>,
    /// A feedback fix-up, a conflict round, a failed Project check or an outside commit.
    reworked: bool,
    verdicts: u64,
    reviewed_subtasks: u64,
    /// The task's agents in order: role, model, the Conn usage of each of its conversations, and whether it works a
    /// feedback fix-up subtask.
    agents: Vec<Agent>,
    operator: Operator,
    external_commit: bool,
    /// A person changed the task's pull request by hand on GitHub.
    external_touch: bool,
}

impl Facts {
    fn row(self) -> Row {
        // Each agent's known tokens, the sum of its conversations with complete usage, and whether it worked a feedback
        // fix-up subtask. An agent none of whose conversations has complete usage is unknown.
        let known: Vec<(u64, bool)> = self
            .agents
            .iter()
            .filter_map(|(_, _, usages, fixup)| {
                let parts: Vec<u64> = usages
                    .iter()
                    .filter_map(|usage| agent_tokens(usage.as_deref()))
                    .collect();
                (!parts.is_empty()).then(|| (parts.iter().sum(), *fixup))
            })
            .collect();
        let tokens = (!known.is_empty()).then(|| known.iter().map(|(tokens, _)| tokens).sum());
        let merged = self.merged.is_some();
        let wasted = tokens.map(|tokens| {
            if merged {
                known
                    .iter()
                    .filter(|(_, fixup)| *fixup)
                    .map(|(tokens, _)| tokens)
                    .sum()
            } else if self.end == End::Abandoned {
                tokens
            } else {
                0
            }
        });
        // Only a merge with a recorded first CI result is judged, whatever rework it had.
        let first_pass = match (merged, self.first_ci.as_deref()) {
            (true, Some(outcome)) => Some(outcome == "passed" && !self.reworked),
            _ => None,
        };
        let touchless = if self.operator == Operator::Untracked || self.ready.is_none() {
            None
        } else if !merged {
            Some(false)
        } else {
            match self.deploy.unwrap_or(Deploy::Untracked) {
                Deploy::Pending => None,
                Deploy::Failed => Some(false),
                Deploy::Verified | Deploy::Untracked => Some(
                    self.operator == Operator::Untouched
                        && !self.external_commit
                        && !self.external_touch,
                ),
            }
        };
        Row {
            at: self.at,
            completed: self.end == End::Completed,
            merged,
            failed_deploy: match (merged, self.deploy) {
                (true, Some(Deploy::Failed)) => Some(true),
                (true, Some(Deploy::Verified)) => Some(false),
                _ => None,
            },
            work: self.work,
            model: self
                .agents
                .iter()
                .find(|(role, _, _, _)| role == "implementer")
                .map(|(_, model, _, _)| model.clone()),
            tokens,
            wasted,
            lead: span(self.ready, self.merged),
            pr_merge_wait: span(self.published, self.merged),
            pr_review_wait: span(self.published, self.pr_ready),
            pr_ready_to_enqueue: span(self.pr_ready, self.pr_enqueued),
            pr_queue_wait: span(self.pr_enqueued, self.merged),
            delivery: self.merged.and(span(self.ready, self.deployed)),
            deploy_wait: span(self.merged, self.deployed),
            first_pass,
            verdicts: self.verdicts,
            reviewed_subtasks: self.reviewed_subtasks,
            touchless,
        }
    }
}

/// The rows that count in the half-open window, in one SQLite read snapshot.
async fn rows(
    db: &Connection,
    scope: Scope<'_>,
    window: Range<DateTime<Utc>>,
) -> laravel::Result<Vec<Row>> {
    let rows = db
        .query(
            "WITH maintenance AS (
                SELECT r.project_id, j.value AS task_id
                FROM task_maintenance_rounds r, json_each(r.task_ids) j
                WHERE j.type = 'integer' AND (?1 IS NULL OR r.project_id = ?1)
                UNION ALL
                SELECT project_id, task_id FROM task_main_repairs WHERE ?1 IS NULL OR project_id = ?1
             ), groups AS (
                SELECT t.id, t.project_id, t.status, t.track_touchless, t.external_commit, t.external_touch, t.ready_at,
                       CAST(round(unixepoch(t.ready_at, 'subsec') * 1000) AS INTEGER) AS ready,
                       CAST(round(unixepoch(t.merged_at, 'subsec') * 1000) AS INTEGER) AS merged,
                       CAST(round(unixepoch(t.deployed_at, 'subsec') * 1000) AS INTEGER) AS deployed,
                       CAST(round(unixepoch(p.published_at, 'subsec') * 1000) AS INTEGER) AS published,
                       CAST(round(unixepoch(p.pr_ready_at, 'subsec') * 1000) AS INTEGER) AS pr_ready,
                       CAST(round(unixepoch(p.pr_enqueued_at, 'subsec') * 1000) AS INTEGER) AS pr_enqueued,
                       CAST(round(unixepoch(
                           CASE WHEN t.merged_at IS NOT NULL THEN t.merged_at
                                WHEN t.status IN ('completed', 'failed', 'cancelled') THEN t.ended_at END,
                           'subsec') * 1000) AS INTEGER) AS at,
                       CASE WHEN t.merged_at IS NULL THEN NULL
                            WHEN t.deployed_at IS NOT NULL THEN 'verified'
                            WHEN t.deploy_outcome IN ('failed', 'rolled_back') THEN 'failed'
                            WHEN t.project_id IN (SELECT value FROM json_each(?4))
                                 OR EXISTS (SELECT 1 FROM instances i
                                            WHERE i.project_id = t.project_id AND i.auto_deploy = 1
                                              AND i.status = 'active' AND (i.kind = 'production'
                                                  OR (i.name = 'default' AND NOT EXISTS (
                                                      SELECT 1 FROM instances x
                                                      WHERE x.project_id = i.project_id
                                                        AND x.kind = 'production'))))
                            THEN 'pending' ELSE 'untracked' END AS deploy
                FROM tasks t LEFT JOIN task_publications p ON p.task_id = t.id
                WHERE t.parent_id IS NULL AND (?1 IS NULL OR t.project_id = ?1)
             )
             SELECT at, status = 'completed', status IN ('failed', 'cancelled'), ready, merged, published, deployed,
                    deploy,
                    (SELECT c.outcome FROM task_first_ci c WHERE c.task_id = groups.id),
                    external_commit = 1
                       OR EXISTS (SELECT 1 FROM task_feedback_fixups f WHERE f.task_id = groups.id)
                       OR EXISTS (SELECT 1 FROM task_conflict_rounds r WHERE r.task_id = groups.id)
                       OR EXISTS (SELECT 1 FROM task_checks c
                                  WHERE c.task_id = groups.id AND c.kind = 'command' AND c.status = 'failed'),
                    (SELECT count(*) FROM task_handoffs h WHERE h.task_id = groups.id AND h.kind = 'review'
                       AND coalesce(json_extract(h.receipt, '$.verdict'), '') <> 'blocked'),
                    (SELECT count(DISTINCT h.work_id) FROM task_handoffs h
                     WHERE h.task_id = groups.id AND h.kind = 'review'
                       AND coalesce(json_extract(h.receipt, '$.verdict'), '') <> 'blocked'),
                    (SELECT json_group_array(json_array(a.role, a.model, json(a.usages),
                                                        json(CASE WHEN a.fixup THEN 'true' ELSE 'false' END)))
                     FROM (SELECT g.role, g.model,
                                  CASE WHEN EXISTS (SELECT 1 FROM task_agent_conversations c WHERE c.agent_id = g.id)
                                       THEN (SELECT json_group_array(c.usage) FROM task_agent_conversations c
                                             WHERE c.agent_id = g.id)
                                       ELSE json_array(g.usage) END AS usages,
                                  g.scope_id IN (SELECT f.subtask_id FROM task_feedback_fixups f
                                                 WHERE f.task_id = groups.id) AS fixup
                           FROM task_agents g WHERE g.task_id = groups.id ORDER BY g.id) a),
                    track_touchless = 1,
                    ready_at IS NOT NULL AND EXISTS (
                        SELECT 1 FROM activities v
                        WHERE v.target_type = 'task' AND v.target_id = CAST(groups.id AS TEXT)
                          AND v.command IN (SELECT value FROM json_each(?5))
                          AND v.method <> 'SYSTEM' AND v.http_status BETWEEN 200 AND 299
                          AND unixepoch(v.created_at, 'subsec') >= unixepoch(groups.ready_at, 'subsec')),
                    external_commit = 1,
                    external_touch = 1,
                    (project_id, id) IN (SELECT project_id, task_id FROM maintenance),
                    pr_ready,
                    pr_enqueued
             FROM groups
             WHERE at >= ?2 AND at < ?3
             ORDER BY id",
        )
        .bind(scope.project_id)
        .bind(window.start.timestamp_millis())
        .bind(window.end.timestamp_millis())
        .bind(json(&scope.deployed_by_release)?)
        .bind(json(&OPERATOR_VERBS)?)
        .select()
        .await?;
    rows.iter()
        .map(|row| {
            let agents: Vec<Agent> = serde_json::from_str(&row.try_get::<String>(12)?)
                .map_err(|error| laravel::Error::msg(error.to_string()))?;
            Ok(Facts {
                at: row.try_get(0)?,
                end: if row.try_get(1)? {
                    End::Completed
                } else if row.try_get(2)? {
                    End::Abandoned
                } else {
                    End::Open
                },
                ready: row.try_get(3)?,
                merged: row.try_get(4)?,
                published: row.try_get(5)?,
                pr_ready: row.try_get(18)?,
                pr_enqueued: row.try_get(19)?,
                deployed: row.try_get(6)?,
                deploy: row
                    .try_get::<Option<String>>(7)?
                    .map(|word| Deploy::parse(Some(&word))),
                first_ci: row.try_get(8)?,
                reworked: row.try_get(9)?,
                verdicts: row.try_get(10)?,
                reviewed_subtasks: row.try_get(11)?,
                agents,
                operator: match (row.try_get::<bool>(13)?, row.try_get::<bool>(14)?) {
                    (false, _) => Operator::Untracked,
                    (true, false) => Operator::Untouched,
                    (true, true) => Operator::Touched,
                },
                external_commit: row.try_get(15)?,
                external_touch: row.try_get(16)?,
                work: if row.try_get(17)? {
                    Work::AutomatedMaintenance
                } else {
                    Work::Other
                },
            }
            .row())
        })
        .collect()
}

fn json(value: &impl Serialize) -> laravel::Result<String> {
    serde_json::to_string(value).map_err(|error| laravel::Error::msg(error.to_string()))
}

/// An agent's tokens: input with cache reads and writes, output with reasoning, and the usage its provider counted
/// apart for subagents. Usage with no turn, or with a turn whose usage is missing, is unknown.
pub(crate) fn agent_tokens(usage: Option<&str>) -> Option<u64> {
    let usage: Usage = serde_json::from_str(usage?).ok()?;
    let totals = &usage.totals;
    (totals.turns > 0 && usage.turns_without_usage == 0).then(|| {
        totals.input_tokens
            + totals.output_tokens
            + totals.other_input_tokens
            + totals.other_output_tokens
    })
}

fn span(start: Option<i64>, end: Option<i64>) -> Option<i64> {
    let (start, end) = (start?, end?);
    (end >= start).then(|| end - start)
}

fn count(rows: &[&Row], keep: impl Fn(&Row) -> bool) -> u64 {
    rows.iter().filter(|row| keep(row)).map(|_| 1).sum()
}

fn summary(rows: &[&Row]) -> Summary {
    let merged: Vec<&Row> = rows.iter().copied().filter(|row| row.merged).collect();
    let known: Vec<&Row> = rows
        .iter()
        .copied()
        .filter(|row| row.tokens.is_some())
        .collect();
    let tokens = (!known.is_empty()).then(|| known.iter().filter_map(|row| row.tokens).sum());
    let wasted: u64 = known.iter().filter_map(|row| row.wasted).sum();
    let tasks = count(rows, |_| true);
    let failed_deploys = count(&merged, |row| row.failed_deploy == Some(true));
    let settled_deploys = count(&merged, |row| row.failed_deploy.is_some());
    let maintenance_tasks = count(rows, |row| row.work == Work::AutomatedMaintenance);
    Summary {
        tasks,
        failed_deploys,
        settled_deploys,
        failed_deploy_share: share(failed_deploys, settled_deploys),
        maintenance_tasks,
        maintenance_share: share(maintenance_tasks, tasks),
        completed: count(rows, |row| row.completed),
        merged: count(&merged, |_| true),
        tokens,
        tokens_per_merged_pr: tokens_per_merged_pr(rows),
        lead_time_ms: median(merged.iter().filter_map(|row| row.lead)),
        delivery_time_ms: median(merged.iter().filter_map(|row| row.delivery)),
        deploy_wait_ms: median(merged.iter().filter_map(|row| row.deploy_wait)),
        pr_merge_wait_ms: median(merged.iter().filter_map(|row| row.pr_merge_wait)),
        pr_review_wait_ms: median(merged.iter().filter_map(|row| row.pr_review_wait)),
        pr_ready_to_enqueue_ms: median(merged.iter().filter_map(|row| row.pr_ready_to_enqueue)),
        pr_queue_wait_ms: median(merged.iter().filter_map(|row| row.pr_queue_wait)),
        pr_first_pass: share(
            count(&merged, |row| row.first_pass == Some(true)),
            count(&merged, |row| row.first_pass.is_some()),
        ),
        wasted_share: share(wasted, tokens.unwrap_or(0)),
        review_rounds: share(
            rows.iter().map(|row| row.verdicts).sum(),
            rows.iter().map(|row| row.reviewed_subtasks).sum(),
        ),
        touchless_share: touchless_share(rows),
    }
}

/// Touchless rows of the rows judged; null when none is.
fn touchless_share(rows: &[&Row]) -> Option<f64> {
    share(
        count(rows, |row| row.touchless == Some(true)),
        count(rows, |row| row.touchless.is_some()),
    )
}

/// The known tokens of the rows over their merged rows with known tokens; null without such a row.
fn tokens_per_merged_pr(rows: &[&Row]) -> Option<u64> {
    let known: Vec<&Row> = rows
        .iter()
        .copied()
        .filter(|row| row.tokens.is_some())
        .collect();
    let merged = count(&known, |row| row.merged);
    (merged > 0).then(|| known.iter().filter_map(|row| row.tokens).sum::<u64>() / merged)
}

fn by_model(rows: &[&Row]) -> Vec<BreakdownRow> {
    let mut models: BTreeMap<&str, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        models
            .entry(row.model.as_deref().unwrap_or_default())
            .or_default()
            .push(row);
    }
    models
        .into_iter()
        .map(|(model, rows)| {
            let merged = count(&rows, |row| row.merged);
            BreakdownRow {
                key: model.to_owned(),
                label: if model.is_empty() { "Unknown" } else { model }.to_owned(),
                tasks: count(&rows, |_| true),
                completed: count(&rows, |row| row.completed),
                merged,
                tokens_per_merged_pr: tokens_per_merged_pr(&rows),
                lead_time_ms: median(
                    rows.iter()
                        .filter(|row| row.merged)
                        .filter_map(|row| row.lead),
                ),
                merged_share: share(merged, count(&rows, |_| true)),
                touchless_share: touchless_share(&rows),
            }
        })
        .collect()
}

/// The nearest-rank median.
fn median(values: impl Iterator<Item = i64>) -> Option<i64> {
    let mut values: Vec<i64> = values.collect();
    values.sort_unstable();
    values
        .get(values.len().div_ceil(2).checked_sub(1)?)
        .copied()
}

#[expect(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "a share needs no precision beyond f64 and counts stay far below 2^53"
)]
fn share(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| part as f64 / whole as f64)
}

async fn summarize(
    db: &Connection,
    project_id: Option<i64>,
    window: Range<DateTime<Utc>>,
) -> laravel::Result<Vec<ProjectTaskInsights>> {
    // Keep the task outcomes, receipt counts and attention flags in one SQLite read snapshot. A merge counts at its
    // `merged_at`, as the report's rows do.
    let rows = db
        .query(
            "WITH outcomes AS (
                SELECT id, project_id, status,
                       unixepoch(started_at, 'subsec') AS started,
                       unixepoch(ended_at, 'subsec') AS ended,
                       unixepoch(merged_at, 'subsec') AS merged
                FROM tasks
                WHERE parent_id IS NULL AND (?1 IS NULL OR project_id = ?1)
             ), in_window AS (
                SELECT id, project_id, started,
                       CASE WHEN status = 'completed' AND ended >= ?2 / 1000.0 AND ended < ?3 / 1000.0
                            THEN ended END AS completed,
                       CASE WHEN status = 'failed' AND ended >= ?2 / 1000.0 AND ended < ?3 / 1000.0
                            THEN ended END AS failed,
                       CASE WHEN merged >= ?2 / 1000.0 AND merged < ?3 / 1000.0 THEN merged END AS merged
                FROM outcomes
             )
             SELECT project_id, completed IS NOT NULL, failed IS NOT NULL, merged IS NOT NULL,
                    round(coalesce(merged, completed) - started, 3) AS cycle_seconds,
                    NULL,
                    (SELECT count(*) FROM task_handoffs h
                     WHERE h.task_id = in_window.id AND h.kind = 'review'
                       AND coalesce(json_extract(h.receipt, '$.verdict'), '') <> 'blocked'
                       AND unixepoch(h.created_at, 'subsec') < ?3 / 1000.0)
             FROM in_window
             WHERE completed IS NOT NULL OR failed IS NOT NULL OR merged IS NOT NULL
             UNION ALL
             SELECT t.project_id, 0, 0, 0, NULL, e.reason, 0
             FROM task_attention_events e JOIN tasks t ON t.id = e.task_id
             WHERE t.parent_id IS NULL AND (?1 IS NULL OR t.project_id = ?1)
               AND unixepoch(e.flagged_at, 'subsec') >= ?2 / 1000.0
               AND unixepoch(e.flagged_at, 'subsec') < ?3 / 1000.0",
        )
        .bind(project_id)
        .bind(window.start.timestamp_millis())
        .bind(window.end.timestamp_millis())
        .select()
        .await?;
    let mut projects: BTreeMap<i64, ProjectTotals> = BTreeMap::new();
    for row in rows {
        let project = projects.entry(row.try_get(0)?).or_default();
        project.throughput.completed += row.try_get::<u64>(1)?;
        project.throughput.merged += row.try_get::<u64>(3)?;
        project.throughput.failed += row.try_get::<u64>(2)?;
        if let Some(reason) = row.try_get::<Option<String>>(5)? {
            *project.failure_causes.entry(reason).or_default() += 1;
        }
        if let Some(seconds) = row.try_get::<Option<f64>>(4)?
            && seconds >= 0.0
        {
            project.cycle_seconds.push(seconds);
        }
        project.review_rounds += row.try_get::<u64>(6)?;
    }
    Ok(projects
        .into_iter()
        .map(|(project_id, project)| ProjectTaskInsights {
            project_id,
            throughput: project.throughput,
            cycle_time_seconds: cycle_time(project.cycle_seconds),
            review_rounds: project.review_rounds,
            failure_causes: project.failure_causes,
        })
        .collect())
}

/// The open top-level tasks out of the backlog, now, and the oldest red check on an open task pull request.
async fn open(
    db: &Connection,
    project_id: Option<i64>,
    now: DateTime<Utc>,
) -> laravel::Result<OpenSummary> {
    let now_ms = now.timestamp_millis();
    let tasks = db
        .query(
            "SELECT status, attention_reason,
                    CAST(round(unixepoch(coalesce(ready_at, created_at), 'subsec') * 1000) AS INTEGER),
                    admission_refusal,
                    CAST(round(unixepoch(updated_at, 'subsec') * 1000) AS INTEGER)
             FROM tasks
             WHERE parent_id IS NULL AND ended_at IS NULL AND status <> 'backlog'
               AND (?1 IS NULL OR project_id = ?1)",
        )
        .bind(project_id)
        .select()
        .await?;
    let mut open = OpenSummary::default();
    let mut ages: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for row in tasks {
        let status: String = row.try_get(0)?;
        open.total += 1;
        *open.by_status.entry(status.clone()).or_default() += 1;
        if let Some(reason) = stuck(
            &status,
            row.try_get(1)?,
            row.try_get(3)?,
            row.try_get(4)?,
            now_ms,
        ) {
            open.stuck_count += 1;
            *open.stuck_by_reason.entry(reason).or_default() += 1;
        }
        if let Some(since) = row.try_get::<Option<i64>>(2)? {
            ages.entry(status)
                .or_default()
                .push(now_ms.saturating_sub(since).max(0));
        }
    }
    open.median_age_ms_by_status = ages
        .into_iter()
        .filter_map(|(status, ages)| Some((status, median(ages.into_iter())?)))
        .collect();
    open.oldest_red_pr = db
        .query(
            "SELECT t.id, t.project_id, s.pull_request, s.failed_at, s.failed_check,
                    CAST(round(unixepoch(s.failed_at, 'subsec') * 1000) AS INTEGER) AS failed
             FROM tasks t
             JOIN task_publications p ON p.task_id = t.id
             JOIN task_pull_state s ON s.project_id = t.project_id
                  AND s.pull_request = json_extract(p.pull_request, '$.number')
             WHERE t.parent_id IS NULL AND t.ended_at IS NULL AND t.merged_at IS NULL
               AND s.open = 1 AND s.failed_at IS NOT NULL AND (?1 IS NULL OR t.project_id = ?1)
             ORDER BY failed, t.id
             LIMIT 1",
        )
        .bind(project_id)
        .select()
        .await?
        .first()
        .map(|row| -> laravel::Result<OldestRedPr> {
            let failed: Option<i64> = row.try_get(5)?;
            Ok(OldestRedPr {
                task_id: row.try_get(0)?,
                project_id: row.try_get(1)?,
                pull_request: row.try_get(2)?,
                failed_at: row.try_get(3)?,
                failed_check: row.try_get(4)?,
                age_ms: failed.map_or(0, |failed| now_ms.saturating_sub(failed).max(0)),
            })
        })
        .transpose()?;
    Ok(open)
}

/// Why an open task is stuck, if it is: its `attention` reason first; then waiting for review on a pull request that is
/// not ready, such as a draft (`pr_not_ready`); then a merge queue `refusal` that has stood since the task's last
/// change (`updated`, ms) for [`STALE_REFUSAL`], under its code. A fresh refusal is the queue still at work.
fn stuck(
    status: &str,
    attention: Option<String>,
    refusal: Option<String>,
    updated: Option<i64>,
    now_ms: i64,
) -> Option<String> {
    if attention.is_some() {
        return attention;
    }
    let refusal = refusal?;
    if status == "waiting_for_review" && refusal == NOT_READY {
        return Some("pr_not_ready".to_owned());
    }
    updated
        .is_some_and(|updated| now_ms.saturating_sub(updated) >= STALE_REFUSAL.num_milliseconds())
        .then_some(refusal)
}

/// The `needs_attention` flags of top-level tasks raised in the window, by reason: still open, and cleared since.
async fn attention_causes(
    db: &Connection,
    project_id: Option<i64>,
    window: Range<DateTime<Utc>>,
) -> laravel::Result<AttentionCauses> {
    let rows = db
        .query(
            "SELECT e.reason, e.cleared_at IS NULL, count(*)
             FROM task_attention_events e JOIN tasks t ON t.id = e.task_id
             WHERE t.parent_id IS NULL AND (?1 IS NULL OR t.project_id = ?1)
               AND unixepoch(e.flagged_at, 'subsec') >= ?2 / 1000.0
               AND unixepoch(e.flagged_at, 'subsec') < ?3 / 1000.0
             GROUP BY 1, 2",
        )
        .bind(project_id)
        .bind(window.start.timestamp_millis())
        .bind(window.end.timestamp_millis())
        .select()
        .await?;
    let mut causes = AttentionCauses::default();
    for row in rows {
        let reason: String = row.try_get(0)?;
        let count: u64 = row.try_get(2)?;
        let side = if row.try_get::<bool>(1)? {
            &mut causes.active
        } else {
            &mut causes.cleared
        };
        *side.entry(reason.clone()).or_default() += count;
        *causes.total.entry(reason).or_default() += count;
    }
    Ok(causes)
}

async fn turn_failures(
    db: &Connection,
    project_id: Option<i64>,
    window: Range<DateTime<Utc>>,
) -> laravel::Result<TurnFailures> {
    let (from, to) = (
        window.start.timestamp_millis(),
        window.end.timestamp_millis(),
    );
    let mut failures = TurnFailures::default();
    // One row per flag, as `attention_causes` counts them: the newest failed run it was raised for names its reason.
    let flags = db
        .query(
            "SELECT coalesce((SELECT f.reason FROM task_turn_failures f WHERE f.attention_event_id = e.id
                              ORDER BY f.id DESC LIMIT 1), 'unknown'),
                    e.cleared_at IS NULL, count(*)
             FROM task_attention_events e JOIN tasks t ON t.id = e.task_id
             WHERE t.parent_id IS NULL AND e.reason = 'turn_failed' AND (?1 IS NULL OR t.project_id = ?1)
               AND unixepoch(e.flagged_at, 'subsec') >= ?2 / 1000.0
               AND unixepoch(e.flagged_at, 'subsec') < ?3 / 1000.0
             GROUP BY 1, 2",
        )
        .bind(project_id)
        .bind(from)
        .bind(to)
        .select()
        .await?;
    for row in flags {
        let reason = typed(&row.try_get::<String>(0)?);
        let count: u64 = row.try_get(2)?;
        let side = if row.try_get::<bool>(1)? {
            &mut failures.active
        } else {
            &mut failures.cleared
        };
        *side.entry(reason.clone()).or_default() += count;
        *failures.total.entry(reason).or_default() += count;
    }
    let runs = db
        .query(
            "SELECT f.reason, sum(f.outcome = 'retried'), sum(f.recovered_at IS NOT NULL)
             FROM task_turn_failures f JOIN tasks t ON t.id = f.task_id
             WHERE t.parent_id IS NULL AND (?1 IS NULL OR t.project_id = ?1)
               AND unixepoch(f.failed_at, 'subsec') >= ?2 / 1000.0
               AND unixepoch(f.failed_at, 'subsec') < ?3 / 1000.0
             GROUP BY 1",
        )
        .bind(project_id)
        .bind(from)
        .bind(to)
        .select()
        .await?;
    for row in runs {
        let reason = typed(&row.try_get::<String>(0)?);
        for (side, count) in [
            (&mut failures.retried, row.try_get::<u64>(1)?),
            (&mut failures.recovered, row.try_get::<u64>(2)?),
        ] {
            if count > 0 {
                *side.entry(reason.clone()).or_default() += count;
            }
        }
    }
    let newest = db
        .query(
            "SELECT f.task_id, t.project_id, f.run_id, f.reason, f.error_class, f.error_code, f.retries, f.outcome,
                    strftime('%Y-%m-%dT%H:%M:%SZ', f.failed_at), strftime('%Y-%m-%dT%H:%M:%SZ', f.recovered_at)
             FROM task_turn_failures f JOIN tasks t ON t.id = f.task_id
             WHERE t.parent_id IS NULL AND (?1 IS NULL OR t.project_id = ?1)
               AND unixepoch(f.failed_at, 'subsec') >= ?2 / 1000.0
               AND unixepoch(f.failed_at, 'subsec') < ?3 / 1000.0
             ORDER BY unixepoch(f.failed_at, 'subsec') DESC, f.id DESC LIMIT ?4",
        )
        .bind(project_id)
        .bind(from)
        .bind(to)
        .bind(FAILED_RUNS)
        .select()
        .await?;
    for row in newest {
        failures.runs.push(FailedRun {
            task_id: row.try_get(0)?,
            project_id: row.try_get(1)?,
            run_id: row.try_get(2)?,
            reason: typed(&row.try_get::<String>(3)?),
            error_class: row.try_get(4)?,
            error_code: row.try_get(5)?,
            retries: row.try_get(6)?,
            outcome: row.try_get(7)?,
            failed_at: row.try_get(8)?,
            recovered_at: row.try_get(9)?,
        });
    }
    Ok(failures)
}

/// A stored reason as this version knows it: one a later version stored is `unknown`.
fn typed(reason: &str) -> String {
    TurnFailureReason::parse(reason).as_str().to_owned()
}

#[derive(Default)]
struct ProjectTotals {
    throughput: TaskThroughput,
    cycle_seconds: Vec<f64>,
    review_rounds: u64,
    failure_causes: BTreeMap<String, u64>,
}

fn cycle_time(mut seconds: Vec<f64>) -> TaskCycleTime {
    seconds.sort_unstable_by(f64::total_cmp);
    let percentile = |p: usize| {
        let rank = (seconds.len() * p).div_ceil(100);
        seconds.get(rank.saturating_sub(1)).copied()
    };
    TaskCycleTime {
        samples: seconds.len(),
        p50: percentile(50),
        p90: percentile(90),
        p95: percentile(95),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycle_time_uses_nearest_rank_and_has_no_percentiles_without_samples() {
        assert_eq!(
            cycle_time(vec![
                10.0, 60.0, 80.0, 30.0, 70.0, 50.0, 100.0, 40.0, 90.0, 20.0
            ]),
            TaskCycleTime {
                samples: 10,
                p50: Some(50.0),
                p90: Some(90.0),
                p95: Some(100.0)
            },
        );
        assert_eq!(
            cycle_time(vec![]),
            TaskCycleTime {
                samples: 0,
                p50: None,
                p90: None,
                p95: None
            },
        );
    }

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().to_utc()
    }

    #[test]
    fn windows_end_at_the_next_utc_boundary_and_follow_an_equal_previous_one() {
        for (period, now, before, from, to) in [
            // A nonzero minute: the step's bucket in progress is included.
            (
                Period::OneHour,
                "2026-12-12T10:42:05.5Z",
                "2026-12-12T08:45:00Z",
                "2026-12-12T09:45:00Z",
                "2026-12-12T10:45:00Z",
            ),
            (
                Period::ThreeHours,
                "2026-12-12T10:42:05.5Z",
                "2026-12-12T04:45:00Z",
                "2026-12-12T07:45:00Z",
                "2026-12-12T10:45:00Z",
            ),
            (
                Period::SixHours,
                "2026-12-12T10:42:05.5Z",
                "2026-12-11T22:45:00Z",
                "2026-12-12T04:45:00Z",
                "2026-12-12T10:45:00Z",
            ),
            (
                Period::TwelveHours,
                "2026-12-12T10:42:05.5Z",
                "2026-12-11T11:00:00Z",
                "2026-12-11T23:00:00Z",
                "2026-12-12T11:00:00Z",
            ),
            (
                Period::Day,
                "2026-12-12T10:42:05.5Z",
                "2026-12-10T11:00:00Z",
                "2026-12-11T11:00:00Z",
                "2026-12-12T11:00:00Z",
            ),
            (
                Period::Week,
                "2026-12-12T10:42:05.5Z",
                "2026-11-29T00:00:00Z",
                "2026-12-06T00:00:00Z",
                "2026-12-13T00:00:00Z",
            ),
            (
                Period::Month,
                "2026-12-12T10:42:05.5Z",
                "2026-10-14T00:00:00Z",
                "2026-11-13T00:00:00Z",
                "2026-12-13T00:00:00Z",
            ),
            // The last bucket of a UTC day and year ends at midnight.
            (
                Period::OneHour,
                "2026-12-31T23:58:59Z",
                "2026-12-31T22:00:00Z",
                "2026-12-31T23:00:00Z",
                "2027-01-01T00:00:00Z",
            ),
            // On a boundary, the bucket that starts there is the one in progress.
            (
                Period::OneHour,
                "2027-01-01T00:00:00Z",
                "2026-12-31T22:05:00Z",
                "2026-12-31T23:05:00Z",
                "2027-01-01T00:05:00Z",
            ),
        ] {
            assert_eq!(
                period.windows(at(now)),
                (at(before)..at(from), at(from)..at(to)),
                "{period:?} at {now}"
            );
        }
    }

    #[test]
    fn trends_cover_the_window_with_every_bucket_and_add_up_to_its_summary() {
        let now = at("2026-12-12T00:07:30Z");
        for (period, count, second, last) in [
            (
                Period::OneHour,
                12,
                "2026-12-11T23:15:00Z",
                "2026-12-12T00:05:00Z",
            ),
            (
                Period::ThreeHours,
                12,
                "2026-12-11T21:30:00Z",
                "2026-12-12T00:00:00Z",
            ),
            (
                Period::SixHours,
                24,
                "2026-12-11T18:30:00Z",
                "2026-12-12T00:00:00Z",
            ),
            (
                Period::TwelveHours,
                24,
                "2026-12-11T13:00:00Z",
                "2026-12-12T00:00:00Z",
            ),
            (
                Period::Day,
                24,
                "2026-12-11T02:00:00Z",
                "2026-12-12T00:00:00Z",
            ),
            (Period::Week, 7, "2026-12-07", "2026-12-12"),
            (Period::Month, 30, "2026-11-14", "2026-12-12"),
        ] {
            let (previous, current) = period.windows(now);
            let row = |time: DateTime<Utc>, millis: i64| {
                let time = time.timestamp_millis() + millis;
                Facts {
                    at: time,
                    ready: Some(time - 1000),
                    merged: Some(time),
                    ..merged()
                }
                .row()
            };
            // A window holds its start and its last millisecond, and its end belongs to the next one.
            let rows = [
                row(previous.start, -1),
                row(previous.start, 0),
                row(current.start, -1),
                row(current.start, 0),
                row(current.end, -1),
                row(current.end, 0),
            ];
            let total = summary(&within(&rows, &current));
            assert_eq!((total.tasks, total.tokens), (2, Some(200)), "{period:?}");
            assert_eq!(summary(&within(&rows, &previous)).tasks, 2, "{period:?}");

            let (daily, hourly) = period.series(&rows, current.start);
            let intraday = !matches!(period, Period::Week | Period::Month);
            assert_eq!(
                (daily.is_empty(), hourly.is_empty()),
                (intraday, !intraday),
                "{period:?}"
            );
            let buckets: Vec<(String, Summary)> = daily
                .into_iter()
                .map(|day| (day.date, day.summary))
                .chain(hourly.into_iter().map(|hour| (hour.hour, hour.summary)))
                .collect();
            assert_eq!(buckets.len(), count, "{period:?}");
            assert!(buckets.is_sorted_by(|a, b| a.0 < b.0), "{period:?}");
            assert_eq!(buckets[1].0, second, "{period:?}");
            assert_eq!(buckets[count - 1].0, last, "{period:?}");
            // One row in the first bucket and one in the last; the others are empty, with null where nothing counts.
            assert_eq!(buckets[0].1.tasks, 1, "{period:?}");
            assert_eq!(buckets[count - 1].1.tasks, 1, "{period:?}");
            assert!(
                buckets[1..count - 1]
                    .iter()
                    .all(|(_, bucket)| *bucket == Summary::default()),
                "{period:?}"
            );
            let sum = |read: fn(&Summary) -> u64| -> u64 {
                buckets.iter().map(|(_, bucket)| read(bucket)).sum()
            };
            assert_eq!(sum(|bucket| bucket.tasks), total.tasks, "{period:?}");
            assert_eq!(sum(|bucket| bucket.merged), total.merged, "{period:?}");
            assert_eq!(
                sum(|bucket| bucket.tokens.unwrap_or(0)),
                total.tokens.unwrap_or(0),
                "{period:?}"
            );
        }
    }

    #[test]
    fn weeks_start_on_monday_at_midnight_utc() {
        // 2026-12-12 is a Saturday, 2026-12-07 its Monday.
        assert_eq!(
            week_start(at("2026-12-12T10:42:05Z")),
            at("2026-12-07T00:00:00Z")
        );
        assert_eq!(
            week_start(at("2026-12-07T00:00:00Z")),
            at("2026-12-07T00:00:00Z")
        );
        assert_eq!(
            week_start(at("2026-12-13T23:59:59Z")),
            at("2026-12-07T00:00:00Z")
        );
        assert_eq!(
            week_start(at("2026-12-14T00:00:00Z")),
            at("2026-12-14T00:00:00Z")
        );
    }

    /// The usage of an agent with `tokens` complete tokens.
    fn usage(tokens: u64) -> String {
        serde_json::json!({
            "threadId": "t",
            "totals": {"inputTokens": tokens, "cachedInputTokens": 0, "cacheCreationTokens": 0,
                       "outputTokens": 0, "reasoningTokens": 0, "otherInputTokens": 0,
                       "otherOutputTokens": 0, "turns": 1},
            "models": [], "turnsWithoutUsage": 0, "costUsd": null, "costSource": "unreported"
        })
        .to_string()
    }

    /// An implementer agent with `tokens` known tokens on the task's own work.
    fn agent(tokens: u64) -> Agent {
        (
            "implementer".into(),
            "m".into(),
            vec![Some(usage(tokens))],
            false,
        )
    }

    /// An implementer agent with `tokens` known tokens on a feedback fix-up subtask.
    fn fixup_agent(tokens: u64) -> Agent {
        (
            "implementer".into(),
            "m".into(),
            vec![Some(usage(tokens))],
            true,
        )
    }

    /// A tracked task, ready at 1000 and merged at 5000 with no deploy to verify.
    fn merged() -> Facts {
        Facts {
            ready: Some(1000),
            merged: Some(5000),
            deploy: Some(Deploy::Untracked),
            operator: Operator::Untouched,
            agents: vec![agent(100)],
            ..Facts::default()
        }
    }

    #[test]
    fn delivery_and_deploy_wait_run_to_the_verified_deploy() {
        let row = Facts {
            deployed: Some(9000),
            deploy: Some(Deploy::Verified),
            ..merged()
        }
        .row();
        assert_eq!(
            (row.lead, row.delivery, row.deploy_wait),
            (Some(4000), Some(8000), Some(4000))
        );
        let row = merged().row();
        assert_eq!((row.delivery, row.deploy_wait), (None, None));
        let summary = summary(&[
            &Facts {
                deployed: Some(9000),
                ..merged()
            }
            .row(),
            &Facts {
                deployed: Some(7000),
                ..merged()
            }
            .row(),
            &merged().row(),
        ]);
        assert_eq!(
            (summary.delivery_time_ms, summary.deploy_wait_ms),
            (Some(6000), Some(2000))
        );
    }

    #[test]
    fn deploys_require_settled_merges_but_maintenance_counts_all_rows() {
        let merge = |deploy| {
            Facts {
                merged: Some(5000),
                deploy: Some(deploy),
                ..Facts::default()
            }
            .row()
        };
        let verified = merge(Deploy::Verified);
        let failed = merge(Deploy::Failed);
        let abandoned = Facts {
            end: End::Abandoned,
            deploy: Some(Deploy::Failed),
            work: Work::AutomatedMaintenance,
            ..Facts::default()
        }
        .row();
        let mixed = summary(&[
            &verified,
            &failed,
            &merge(Deploy::Failed),
            &merge(Deploy::Pending),
            &merge(Deploy::Untracked),
            &abandoned,
        ]);
        assert_eq!((mixed.failed_deploys, mixed.settled_deploys), (2, 3));
        assert_eq!(mixed.failed_deploy_share, Some(2.0 / 3.0));
        assert_eq!((mixed.maintenance_tasks, mixed.tasks), (1, 6));
        assert_eq!(mixed.maintenance_share, Some(1.0 / 6.0));
        let zero = summary(&[&verified]);
        assert_eq!(zero.failed_deploy_share, Some(0.0));
        assert_eq!(zero.maintenance_share, Some(0.0));
        assert_eq!(summary(&[&abandoned]).failed_deploy_share, None);
        assert_eq!(summary(&[]), Summary::default());
    }

    #[test]
    fn first_pass_needs_a_passed_first_ci_and_no_rework() {
        let first = |facts: Facts| facts.row().first_pass;
        let passed = || Facts {
            first_ci: Some("passed".into()),
            ..merged()
        };
        assert_eq!(first(passed()), Some(true));
        assert_eq!(
            first(Facts {
                first_ci: Some("failed".into()),
                ..merged()
            }),
            Some(false)
        );
        // A fix-up, a conflict round, a failed Project check or an outside commit is rework.
        assert_eq!(
            first(Facts {
                reworked: true,
                ..passed()
            }),
            Some(false)
        );
        // No first CI result: not judged, rather than a first pass or a rework, as for a merge before it was recorded.
        assert_eq!(
            first(Facts {
                reworked: true,
                ..merged()
            }),
            None
        );
        assert_eq!(first(merged()), None);
        assert_eq!(
            first(Facts {
                merged: None,
                ..passed()
            }),
            None
        );
        // Of the judged merges, one passed and one was reworked; the two without a result are left out.
        let rows = [
            passed().row(),
            Facts {
                reworked: true,
                ..passed()
            }
            .row(),
            merged().row(),
            Facts {
                reworked: true,
                ..merged()
            }
            .row(),
        ];
        assert_eq!(
            summary(&rows.iter().collect::<Vec<_>>()).pr_first_pass,
            Some(0.5)
        );
        assert_eq!(summary(&[&merged().row()]).pr_first_pass, None);
    }

    #[test]
    fn an_agent_counts_each_of_its_conversations_with_complete_usage() {
        let tokens = |usages: Vec<Option<String>>| {
            Facts {
                agents: vec![("reviewer".into(), "m".into(), usages, false)],
                ..merged()
            }
            .row()
            .tokens
        };
        assert_eq!(tokens(vec![Some(usage(500)), Some(usage(300))]), Some(800));
        // A conversation with no usage yet adds nothing and hides none of the others.
        assert_eq!(tokens(vec![Some(usage(500)), None]), Some(500));
        assert_eq!(tokens(vec![None]), None);
    }

    #[test]
    fn only_abandoned_work_and_fixup_agents_are_waste() {
        let wasted = |facts: Facts| facts.row().wasted;
        let unmerged = || Facts {
            merged: None,
            agents: vec![agent(100), agent(50)],
            ..merged()
        };
        // Completed without a pull request: nothing went to waste.
        assert_eq!(
            wasted(Facts {
                end: End::Completed,
                ..unmerged()
            }),
            Some(0)
        );
        assert_eq!(
            wasted(Facts {
                end: End::Abandoned,
                ..unmerged()
            }),
            Some(150)
        );
        // Merged: only the agents of its feedback fix-up subtasks.
        assert_eq!(
            wasted(Facts {
                agents: vec![agent(100), fixup_agent(40)],
                ..merged()
            }),
            Some(40)
        );
        assert_eq!(wasted(merged()), Some(0));
        assert_eq!(
            wasted(Facts {
                agents: vec![],
                ..merged()
            }),
            None
        );
        let rows = [
            Facts {
                agents: vec![agent(100), fixup_agent(40)],
                ..merged()
            }
            .row(),
            Facts {
                end: End::Abandoned,
                ..unmerged()
            }
            .row(),
            Facts {
                end: End::Completed,
                ..unmerged()
            }
            .row(),
        ];
        assert_eq!(
            summary(&rows.iter().collect::<Vec<_>>()).wasted_share,
            Some(190.0 / 440.0)
        );
    }

    #[test]
    fn touchless_counts_tracked_untouched_merges_whose_deploy_settled() {
        let touchless = |facts: Facts| facts.row().touchless;
        assert_eq!(touchless(merged()), Some(true));
        assert_eq!(
            touchless(Facts {
                deploy: Some(Deploy::Verified),
                ..merged()
            }),
            Some(true)
        );
        // Waiting for its deploy: not judged yet. A failed or rolled back deploy is not touchless.
        assert_eq!(
            touchless(Facts {
                deploy: Some(Deploy::Pending),
                ..merged()
            }),
            None
        );
        assert_eq!(
            touchless(Facts {
                deploy: Some(Deploy::Failed),
                ..merged()
            }),
            Some(false)
        );
        assert_eq!(
            touchless(Facts {
                operator: Operator::Touched,
                ..merged()
            }),
            Some(false)
        );
        assert_eq!(
            touchless(Facts {
                external_commit: true,
                ..merged()
            }),
            Some(false)
        );
        assert_eq!(
            touchless(Facts {
                external_touch: true,
                ..merged()
            }),
            Some(false)
        );
        assert_eq!(
            touchless(Facts {
                merged: None,
                end: End::Abandoned,
                ..merged()
            }),
            Some(false)
        );
        // A legacy task, or one never ready, is not judged.
        assert_eq!(
            touchless(Facts {
                operator: Operator::Untracked,
                ..merged()
            }),
            None
        );
        assert_eq!(
            touchless(Facts {
                ready: None,
                ..merged()
            }),
            None
        );
        let legacy = Facts {
            operator: Operator::Untracked,
            ..merged()
        }
        .row();
        assert_eq!(summary(&[&legacy]).touchless_share, None);
        let rows = [
            merged().row(),
            Facts {
                operator: Operator::Touched,
                ..merged()
            }
            .row(),
            legacy,
        ];
        assert_eq!(
            summary(&rows.iter().collect::<Vec<_>>()).touchless_share,
            Some(0.5)
        );
    }

    #[test]
    fn a_touch_on_github_is_not_touchless_but_still_a_first_pass() {
        let touched = Facts {
            external_touch: true,
            first_ci: Some("passed".into()),
            ..merged()
        }
        .row();
        assert_eq!(
            (touched.touchless, touched.first_pass),
            (Some(false), Some(true))
        );
        let untouched = Facts {
            first_ci: Some("passed".into()),
            ..merged()
        }
        .row();
        let rows = [&touched, &untouched];
        let numbers = summary(&rows);
        assert_eq!(
            (numbers.touchless_share, numbers.pr_first_pass),
            (Some(0.5), Some(1.0))
        );
    }

    #[test]
    fn an_open_task_is_stuck_on_attention_a_draft_or_a_refusal_that_stood_an_hour() {
        let now = 10 * 3_600_000;
        let hour = 3_600_000;
        let stuck = |status: &str, attention: Option<&str>, refusal: Option<&str>, age: i64| {
            stuck(
                status,
                attention.map(Into::into),
                refusal.map(Into::into),
                Some(now - age),
                now,
            )
        };
        // Attention comes first, whatever the refusal.
        assert_eq!(
            stuck(
                "waiting_for_review",
                Some("check_failed"),
                Some(NOT_READY),
                0
            )
            .as_deref(),
            Some("check_failed")
        );
        // Waiting for review on a draft: stuck at once.
        assert_eq!(
            stuck("waiting_for_review", None, Some(NOT_READY), 0).as_deref(),
            Some("pr_not_ready")
        );
        // A refusal still fresh is the queue at work; one that stood an hour is stuck under its code.
        let waiting = "tasks.pr_merge.ci_not_green";
        assert_eq!(
            stuck("waiting_for_review", None, Some(waiting), hour - 1),
            None
        );
        assert_eq!(
            stuck("waiting_for_review", None, Some(waiting), hour).as_deref(),
            Some(waiting)
        );
        assert_eq!(stuck("running", None, Some(NOT_READY), 0), None);
        assert_eq!(
            stuck("running", None, Some(NOT_READY), 2 * hour).as_deref(),
            Some(NOT_READY)
        );
        // No refusal, however old.
        assert_eq!(stuck("waiting_for_review", None, None, 5 * hour), None);
        assert_eq!(
            super::stuck("waiting_for_review", None, Some(waiting.into()), None, now),
            None
        );
    }

    #[test]
    fn median_takes_the_lower_middle_and_is_null_without_samples() {
        assert_eq!(median([30, 10, 20, 40].into_iter()), Some(20));
        assert_eq!(median([5].into_iter()), Some(5));
        assert_eq!(median(std::iter::empty()), None);
    }

    #[test]
    fn agent_tokens_count_every_reported_token_and_only_complete_usage() {
        let usage = |turns: u64, without: u64| {
            serde_json::json!({
                "threadId": "t",
                "totals": {
                    "inputTokens": 1000, "cachedInputTokens": 600, "cacheCreationTokens": 100,
                    "outputTokens": 200, "reasoningTokens": 50,
                    "otherInputTokens": 30, "otherOutputTokens": 7, "turns": turns
                },
                "models": [],
                "turnsWithoutUsage": without,
                "costUsd": null,
                "costSource": "unreported"
            })
            .to_string()
        };
        assert_eq!(agent_tokens(Some(&usage(2, 0))), Some(1237));
        assert_eq!(agent_tokens(Some(&usage(2, 1))), None);
        assert_eq!(agent_tokens(Some(&usage(0, 0))), None);
        assert_eq!(agent_tokens(None), None);
    }
}
