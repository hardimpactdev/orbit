//! The Tasks report, which the node that runs Metrics computes, and the facts about tasks it computes that from.
//!
//! The Hub's records are the only history. The node keeps a copy of what the report reads: one [`Facts`] for each top-level
//! task that is open or that a window of the report can still reach ([`Facts::matter`]). The facts say what happened and
//! when. They hold no title, brief, message or conversation, and nothing that is already added up over tasks.
//!
//! Every change of a task gives it the next revision of the Hub. The Hub sends the changed tasks in the order of their
//! revisions, in bounded pages ([`Changes`]), and the node answers how far it has come ([`Cursor`]). So the first copy, a
//! late correction and what a node missed while it was away are all the same: the pages after the node's cursor. A page
//! that does not follow the cursor leaves a gap, and the node answers no report until the missing pages came. A database
//! restore turns the revisions back and starts another epoch, and then the copy is made anew.
//!
//! A new copy begins with its seed: of the changes up to then, only the tasks that matter, and nothing about the others. Each
//! copy has an identity, and its first page names the copy it takes the place of. So a first page that comes again, however
//! late, takes the place of nothing.
//!
//! A question ([`Query`]) names the revision the answer has to include, so a node that is behind says so instead
//! ([`Reply::Behind`]).
//!
//! Metrics scrapes the same facts over the last [`ROLLING`] to the moment it asks ([`RollingQuery`]). No bucket rounds that
//! window, so its counts and percentiles are exact.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
    time::Duration,
};

use chrono::{DateTime, Datelike as _, DurationRound as _, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The form of [`Facts`]. A copy in another form is made anew. Raise it with every change of what a fact means.
pub const FORMAT: u32 = 1;

/// How long the Hub waits for the answer to either call. The node reads no other service for it.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// The most tasks in one page. With what one task holds, a page stays well below the megabyte of one message.
pub const PAGE: usize = 200;

/// How far back a rolling summary reaches ([`RollingQuery`]).
pub const ROLLING: TimeDelta = TimeDelta::days(30);

/// The trend covers this many whole UTC weeks, Monday to Monday, whatever the period.
pub const WEEKS: i32 = 12;

/// How far back any window of the report reaches: the weeks of the trend, and less for two windows of 30 days.
#[must_use]
pub fn horizon(now: DateTime<Utc>) -> DateTime<Utc> {
    now - TimeDelta::weeks(WEEKS.into()) - TimeDelta::days(1)
}

/// The Monday 00:00 UTC that starts the week of `time`.
#[must_use]
pub fn week_start(time: DateTime<Utc>) -> DateTime<Utc> {
    let day = truncate(time, TimeDelta::days(1));
    day - TimeDelta::days(i64::from(day.weekday().num_days_from_monday()))
}

fn truncate(time: DateTime<Utc>, unit: TimeDelta) -> DateTime<Utc> {
    // Every step divides the UTC day, so its multiples since the Unix epoch are UTC boundaries and this cannot fail.
    time.duration_trunc(unit).unwrap_or(time)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Period {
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
    #[must_use]
    pub fn span(self) -> (TimeDelta, TimeDelta) {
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
    #[must_use]
    pub fn windows(self, now: DateTime<Utc>) -> (Range<DateTime<Utc>>, Range<DateTime<Utc>>) {
        let (duration, step) = self.span();
        let to = truncate(now, step) + step;
        let from = to - duration;
        (from - duration..from, from..to)
    }
}

/// What the report reads of one top-level task. Times are Unix milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Facts {
    pub id: i64,
    pub project_id: i64,
    pub status: String,
    /// Whether its caller steers it, so that interventions count.
    pub manual: bool,
    pub created: Option<i64>,
    pub updated: Option<i64>,
    pub ready: Option<i64>,
    pub started: Option<i64>,
    pub ended: Option<i64>,
    pub merged: Option<i64>,
    /// When a verified release contained the merge.
    pub deployed: Option<i64>,
    pub deploy_outcome: Option<String>,
    /// The last entry to `todo`, how much of the wait since then was blocked, and up to when that is counted.
    pub queued: Option<i64>,
    pub blocked_ms: Option<i64>,
    pub blocked_until: Option<i64>,
    pub attention: Option<String>,
    /// The merge queue's refusal of its pull request.
    pub refusal: Option<String>,
    /// Whether the verbs of its operators were recorded from its creation on.
    pub tracked: bool,
    pub external_commit: bool,
    pub external_touch: bool,
    /// The newest operator verb that succeeded on it.
    pub operated: Option<i64>,
    /// Whether a dependency round or a shared repair of the base branch created it.
    pub maintenance: bool,
    pub changes_requested: bool,
    /// When each review gave its verdict. One that was blocked gave none.
    pub reviews: Vec<i64>,
    /// The subtasks with such a review.
    pub reviewed_subtasks: u64,
    /// The checks that ran to their end.
    pub check_runs: u64,
    pub publication: Option<Publication>,
    /// Its agents, in the order they were made.
    pub agents: Vec<Agent>,
    pub flags: Vec<Flag>,
    pub failures: Vec<Failure>,
    /// How often its callers changed its course, by kind.
    pub interventions: BTreeMap<String, u64>,
    /// Its pull request, while GitHub has it open.
    pub open_pull: Option<OpenPull>,
    /// The red check on record for its open pull request.
    pub red: Option<RedCheck>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Publication {
    pub published: Option<i64>,
    pub ready: Option<i64>,
    pub enqueued: Option<i64>,
    /// The revisions on record.
    pub revisions: u64,
}

/// One agent of a task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub role: String,
    pub model: String,
    /// Whether it worked on a feedback fix-up subtask.
    pub fixup: bool,
    /// What each of its conversations used, as far as a provider reported any of it.
    pub usage: Vec<Usage>,
}

/// The tokens of one conversation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Input with cache reads and writes, output with reasoning, and what the provider counted apart for subagents.
    pub tokens: u64,
    pub turns: u64,
    /// Turns whose usage the provider has not reported.
    pub missing: u64,
}

/// One time that a task needed attention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Flag {
    pub reason: String,
    pub at: i64,
    pub cleared: bool,
    /// The recorded reason of the failure that raised it.
    pub cause: Option<String>,
}

/// One failed agent run, or the cause of a flag that no run raised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    /// Its place in the order in which the Hub learned of failures.
    pub id: i64,
    /// `None` for one that is no run of Conn.
    pub run_id: Option<String>,
    pub reason: String,
    pub error_class: Option<String>,
    pub error_code: Option<String>,
    pub retries: u64,
    pub outcome: String,
    pub at: i64,
    pub recovered: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenPull {
    pub number: i64,
    pub created: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedCheck {
    pub pull_request: i64,
    pub check: Option<String>,
    /// The time as the Hub stores it, which the report shows.
    pub failed_at: String,
    pub at: Option<i64>,
}

impl Facts {
    /// Whether a report from `since` on can still count the task: it is open, or something of it is that new. The Hub sends
    /// no other task, and the node keeps none.
    #[must_use]
    pub fn matter(&self, since: DateTime<Utc>) -> bool {
        let since = since.timestamp_millis();
        let open = self.ended.is_none() && (self.status != "backlog" || self.red.is_some());
        let unmerged = self.merged.is_none() && self.open_pull.is_some();
        let times = [self.started, self.ended, self.merged]
            .into_iter()
            .flatten();
        let flags = self.flags.iter().map(|flag| flag.at);
        let failures = self.failures.iter().map(|failure| failure.at);
        let mut times = times.chain(flags).chain(failures);
        open || unmerged || times.any(|at| at >= since)
    }
}

/// One page of changed tasks, in the order of their revisions. It holds every task whose latest revision is after
/// [`Self::after`] and up to [`Self::upto`]. In the seed of a copy ([`Start::seed`]) it leaves out those that do not matter,
/// as the copy never had them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Changes {
    /// [`FORMAT`] of the Hub.
    pub format: u32,
    /// The epoch the revisions are of.
    pub epoch: Uuid,
    /// The copy that the page is for.
    pub copy: Uuid,
    /// The page is the first one of that copy.
    pub start: Option<Start>,
    pub after: u64,
    pub upto: u64,
    /// When the Hub read the page. It ends what [`Facts::matter`] keeps.
    pub at: DateTime<Utc>,
    pub tasks: Vec<Change>,
}

/// How a new copy begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Start {
    /// The copy that the node said it has, which goes. A node with another one keeps that.
    pub replaces: Option<Uuid>,
    /// The newest revision when the copy began.
    pub seed: u64,
}

/// What became of one task at a revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub task: i64,
    pub revision: u64,
    /// `None` when it was deleted or no longer matters.
    pub facts: Option<Facts>,
}

/// How far a node has come.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    /// `None` without a copy.
    pub epoch: Option<Uuid>,
    pub copy: Option<Uuid>,
    /// [`Start::seed`] of the copy.
    pub seed: u64,
    /// Every change up to this one is in the copy.
    pub revision: u64,
    /// Whether later changes came without the ones before them.
    pub gap: bool,
}

/// What the Hub tells the node about its copy of the facts. The answer is the node's [`Cursor`] after that.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FactsCall {
    /// Nothing. It only asks.
    Ask,
    Apply(Changes),
    /// Metrics left the node, so the copy goes.
    Forget,
}

/// What the Hub asks for one caller, who has access to all of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    /// One Project, or `None` for all.
    pub project_id: Option<i64>,
    pub period: Period,
    pub now: DateTime<Utc>,
    pub epoch: Uuid,
    /// The change that the answer has to include, with all before it.
    pub revision: u64,
    /// The Projects whose merges are deployed by themselves now, so that one without an outcome still waits for its deploy.
    pub deploying: BTreeSet<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Report(Box<Report>),
    /// The node has not come as far as the question asks, or has a gap.
    Behind(Cursor),
}

/// What the Hub asks for a scrape: the summary of every Project over the last [`ROLLING`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollingQuery {
    /// Where the window ends. It does not include this moment.
    pub until: DateTime<Utc>,
    pub epoch: Uuid,
    /// The change that the answer has to include, with all before it.
    pub revision: u64,
}

impl RollingQuery {
    /// The half-open window.
    #[must_use]
    pub fn window(&self) -> Range<DateTime<Utc>> {
        self.until - ROLLING..self.until
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollingReply {
    Summary(Rolling),
    /// The node has not come as far as the question asks, or has a gap.
    Behind(Cursor),
}

/// The answer to a [`RollingQuery`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rolling {
    /// [`RollingQuery::until`] of the question that it answers.
    pub until: DateTime<Utc>,
    /// Each Project with something in the window.
    pub projects: Vec<ProjectTaskInsights>,
}

/// One period's numbers, the period before it, and their trends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub period: Period,
    pub from: String,
    pub to: String,
    pub current: Summary,
    pub previous: Summary,
    /// The last 12 whole UTC weeks, oldest first.
    pub weekly: Vec<Week>,
    /// Each day of a `7d` or `30d` period, oldest first; empty for a period of hours.
    pub daily: Vec<Day>,
    /// Each intraday bucket ([`Period::span`]) of a period of hours, oldest first; empty for `7d` and `30d`.
    pub hourly: Vec<Hour>,
    pub breakdowns: Breakdowns,
    /// The per-Project summary of the same window. Metrics scrapes one of a window of its own ([`Rolling`]).
    pub projects: Vec<ProjectTaskInsights>,
    /// The tasks that have not ended, now.
    pub open: OpenSummary,
    /// The `needs_attention` flags raised in the window, by reason.
    pub attention_causes: AttentionCauses,
    /// Why agent runs failed, beside the unchanged `turn_failed` count of `attention_causes`.
    pub turn_failures: TurnFailures,
    /// How often callers changed the course of the manual tasks that ended or merged in the window, by Project.
    pub interventions: Vec<ProjectInterventions>,
}

impl Report {
    /// Whether it answers `query`: its period and window, and nothing of a Project that `query` does not name.
    #[must_use]
    pub fn answers(&self, query: &Query) -> bool {
        let (_, window) = query.period.windows(query.now);
        let own = |id: i64| query.project_id.is_none_or(|project| project == id);
        self.period == query.period
            && self.from == rfc3339(window.start)
            && self.to == rfc3339(window.end)
            && self.projects.iter().all(|one| own(one.project_id))
            && self.interventions.iter().all(|one| own(one.project_id))
            && self
                .turn_failures
                .runs
                .iter()
                .all(|one| own(one.project_id))
            && self
                .open
                .oldest_red_pr
                .iter()
                .all(|one| own(one.project_id))
    }
}

/// `time` as the report shows it.
#[must_use]
pub fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The manual tasks of one Project, and what their callers changed (`task_interventions`). A Project whose tasks are
/// mostly untouched is ready for autopilot.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectInterventions {
    pub project_id: i64,
    pub manual_tasks: u64,
    /// Those no caller intervened in.
    pub untouched_tasks: u64,
    pub untouched_share: Option<f64>,
    pub by_kind: BTreeMap<String, u64>,
}

/// The top-level tasks that have not ended and are out of the backlog, as they are now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenSummary {
    pub total: u64,
    pub by_status: BTreeMap<String, u64>,
    /// Open tasks that are stuck: they need attention, wait for review on a draft, or hold a merge queue refusal that
    /// stood for [`STALE_REFUSAL`].
    pub stuck_count: u64,
    pub stuck_by_reason: BTreeMap<String, u64>,
    /// The nearest-rank median time since each open task was ready (or created, if it never was), by status.
    pub median_age_ms_by_status: BTreeMap<String, i64>,
    /// The open, unmerged task pull request whose recorded red check is the oldest.
    pub oldest_red_pr: Option<OldestRedPr>,
}

/// How long a refusal of the merge queue stands before it is a problem and no longer the queue at work.
pub const STALE_REFUSAL: TimeDelta = TimeDelta::hours(1);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OldestRedPr {
    pub task_id: i64,
    pub project_id: i64,
    pub pull_request: i64,
    pub failed_at: String,
    pub failed_check: Option<String>,
    pub age_ms: i64,
}

/// `needs_attention` flags of top-level tasks raised in the window: still open, cleared since, and both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionCauses {
    pub active: BTreeMap<String, u64>,
    pub cleared: BTreeMap<String, u64>,
    pub total: BTreeMap<String, u64>,
}

/// Why agent runs of top-level tasks failed in the window, by typed reason.
///
/// `active`, `cleared` and `total` split the `turn_failed` flags of [`AttentionCauses`], one reason per flag, so each map
/// adds up to that count. A flag whose run Conn gave no reason for, or from before reasons were kept, is `unknown`. `retried`
/// and `recovered` count failed runs instead: those Orbit continued without a flag, and those of a streak that ended in a
/// successful turn. Neither is an attention cause.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnFailures {
    pub active: BTreeMap<String, u64>,
    pub cleared: BTreeMap<String, u64>,
    pub total: BTreeMap<String, u64>,
    pub retried: BTreeMap<String, u64>,
    pub recovered: BTreeMap<String, u64>,
    /// The newest failed Conn runs of the window, at most 100, newest first.
    pub runs: Vec<FailedRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedRun {
    pub task_id: i64,
    pub project_id: i64,
    pub run_id: String,
    pub reason: String,
    pub error_class: Option<String>,
    pub error_code: Option<String>,
    /// The automatic retries its streak had spent when it failed.
    pub retries: u64,
    /// What was done about it: `observed`, `waiting`, `retried`, `stopped` or `settled` (`task_turn_failures`).
    pub outcome: String,
    pub failed_at: String,
    pub recovered_at: Option<String>,
}

/// The numbers of the rows of one window. Shares run from 0 to 1, durations are nearest-rank medians in milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub tasks: u64,
    pub completed: u64,
    pub merged: u64,
    pub failed_deploys: u64,
    pub settled_deploys: u64,
    pub failed_deploy_share: Option<f64>,
    pub maintenance_tasks: u64,
    pub maintenance_share: Option<f64>,
    /// Every known token of the rows; null when no row's tokens are known.
    pub tokens: Option<u64>,
    pub tokens_per_merged_pr: Option<u64>,
    /// Ready (`ready_at`) to started (`started_at`), over rows with both times.
    pub wait_time_ms: Option<i64>,
    /// Time in `todo` with no unresolved blocker until the start, over the tasks that started in the window.
    pub unblocked_queue_wait_ms: Option<i64>,
    /// Time in `todo` with an unresolved blocker, over the same tasks.
    pub blocked_by_wait_ms: Option<i64>,
    /// Ready to merged, over merged rows.
    pub lead_time_ms: Option<i64>,
    /// Started (`started_at`) to done (`merged_at`, or `ended_at` when completed without a merge).
    pub delivery_time_ms: Option<i64>,
    /// Merged to verified deploy, over merged rows with a recorded deploy.
    pub deploy_wait_ms: Option<i64>,
    /// Pull request first published to merged, over merged rows with a recorded publication time.
    pub pr_merge_wait_ms: Option<i64>,
    /// Pull request first published to latest ready-for-review, over merged rows with both times recorded.
    pub pr_review_wait_ms: Option<i64>,
    /// Pull request latest ready-for-review to latest merge queue admission, over merged rows with both times recorded.
    pub pr_ready_to_enqueue_ms: Option<i64>,
    /// Pull request latest merge queue admission to merged, over merged rows with an observed queue admission.
    pub pr_queue_wait_ms: Option<i64>,
    /// Share of merged rows with a PR and complete revision history that had 1 published revision and no changes-requested review round.
    pub pr_first_pass: Option<f64>,
    /// Wasted tokens of every known token.
    pub wasted_share: Option<f64>,
    /// Review verdicts per reviewed subtask.
    pub review_rounds: Option<f64>,
    /// Mean per merged row of executed Hub check reruns after the first run (`runs - 1`, min 0); null without merges.
    pub checks_reruns: Option<f64>,
    /// Live count of open task PRs created more than two hours ago; present in `current`, null in `previous` and trends.
    pub stuck_prs: Option<u64>,
    /// Touchless rows of the judged rows of tracked tasks.
    pub touchless_share: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Week {
    #[serde(rename = "week_start")]
    pub start: String,
    pub tasks: u64,
    pub merged: u64,
    pub tokens_per_merged_pr: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Day {
    pub date: String,
    #[serde(flatten)]
    pub summary: Summary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hour {
    /// The UTC start of the bucket, which need not be a whole hour.
    pub hour: String,
    #[serde(flatten)]
    pub summary: Summary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Breakdowns {
    /// By the model of each row's first implementer agent.
    pub model: Vec<BreakdownRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BreakdownRow {
    pub key: String,
    pub label: String,
    pub tasks: u64,
    pub completed: u64,
    pub merged: u64,
    pub tokens_per_merged_pr: Option<u64>,
    pub wait_time_ms: Option<i64>,
    pub lead_time_ms: Option<i64>,
    pub delivery_time_ms: Option<i64>,
    pub checks_reruns: Option<f64>,
    #[serde(rename = "yield")]
    pub merged_share: Option<f64>,
    pub touchless_share: Option<f64>,
}

/// Recorded task delivery for a Project over the requested window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectTaskInsights {
    /// The stable Project ID.
    pub project_id: i64,
    /// Lifecycle outcomes and PR merges recorded in the window.
    pub throughput: TaskThroughput,
    /// Elapsed time from task start to merge or completion.
    pub cycle_time_seconds: TaskCycleTime,
    /// For each task started in the window, the part of its last wait in `todo` with no unresolved blocker.
    pub unblocked_queue_wait_seconds: TaskCycleTime,
    /// For the same tasks, the part of that wait with an unresolved blocker.
    pub blocked_by_wait_seconds: TaskCycleTime,
    /// Recorded review receipts for the included task groups, including subtask reviews.
    pub review_rounds: u64,
    /// The `needs_attention` flags of the Project's top-level tasks raised in the window, by reason, whether still open
    /// or cleared since.
    pub failure_causes: BTreeMap<String, u64>,
}

/// Counts of top-level task events. A task may both complete and merge in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TaskThroughput {
    /// Tasks completed in the window.
    pub completed: u64,
    /// Tasks failed in the window.
    pub failed: u64,
    /// Tasks whose pull request merged in the window.
    pub merged: u64,
}

/// Nearest-rank percentiles in seconds, with at most one sample per task.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TaskCycleTime {
    /// Tasks with a recorded, nonnegative elapsed time.
    pub samples: usize,
    /// 50th percentile, absent when there are no samples.
    pub p50: Option<f64>,
    /// 90th percentile, absent when there are no samples.
    pub p90: Option<f64>,
    /// 95th percentile, absent when there are no samples.
    pub p95: Option<f64>,
}

impl TaskCycleTime {
    /// The percentiles of `seconds`.
    #[must_use]
    pub fn of(mut seconds: Vec<f64>) -> Self {
        seconds.sort_unstable_by(f64::total_cmp);
        let percentile = |p: usize| {
            let rank = (seconds.len() * p).div_ceil(100);
            seconds.get(rank.saturating_sub(1)).copied()
        };
        Self {
            samples: seconds.len(),
            p50: percentile(50),
            p90: percentile(90),
            p95: percentile(95),
        }
    }
}
