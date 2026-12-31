//! The arithmetic of the Tasks report (`GET /api/v1/task-insights`).
//!
//! The report follows the archived Orbit's task insights. A row is one top-level task that ended (completed, failed or
//! cancelled) or whose pull request merged. It counts at its merge when its pull request merged, as the per-Project
//! summary counts merges, and otherwise when it ended. A share with no sample is null, never 0.
//!
//! - Touchless: a merged row whose verified deploy settled (or whose Project deploys nothing it verifies), whose merged
//!   head Orbit produced, that no operator verb touched after it was ready ([`Facts::operated`]), and whose pull request no
//!   person changed by hand on GitHub (`external_touch`). Only tracked tasks count; a merged row still waiting for its
//!   deploy is not yet judged.
//! - First pass: a merged row with a pull request and complete revision history (recorded since
//!   [`REVISION_HISTORY_SINCE`]) that went from creation to merge with exactly one published revision and no review round
//!   that requested changes. Older rows whose revision history is incomplete are excluded from the denominator.
//! - Checks reruns: mean per merged row of Hub check reruns after the first executed run (`runs - 1`, never below 0),
//!   counting both same-commit reruns and runs triggered by a new revision. Null only when there are no merged rows.
//! - Stuck PRs: live count of open task pull requests created more than [`STUCK_PR_AGE`] ago, reported in `current`
//!   regardless of the requested period (`null` in `previous` and trends).
//! - Queue wait: apart from the rows, each top-level task that started in the window is one sample of its last wait in
//!   `todo`, split into the time with an unresolved blocker and the rest, provisioning included ([`Wait`]). A wait nothing
//!   tracked is in neither.
//! - Waste: every known token of a failed or cancelled row that did not merge, and of a merged row the tokens of the
//!   agents of its feedback fix-up subtasks. A completed row that did not merge wasted nothing.
//! - Open: the tasks that have not ended, now, apart from the window. One is stuck ([`stuck`]) while it needs
//!   attention, while it waits for review on a draft pull request, or while its pull request's last merge queue
//!   refusal has stood for [`STALE_REFUSAL`] with nothing else changing on the task.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use chrono::{DateTime, TimeDelta, Utc};
use orbit_proto::{
    conn::TurnFailureReason,
    task_insights::{
        Agent, AttentionCauses, BreakdownRow, Breakdowns, Day, Facts, FailedRun, Hour, OldestRedPr,
        OpenSummary, Period, ProjectInterventions, ProjectTaskInsights, Query, Report,
        RollingQuery, STALE_REFUSAL, Summary, TaskCycleTime, TaskThroughput, TurnFailures, Usage,
        WEEKS, Week, rfc3339, week_start,
    },
};

/// The merge queue refusal of a pull request that is not open and ready for review, such as a draft.
const NOT_READY: &str = "tasks.pr_merge.not_ready";

/// An open task pull request created more than this long ago counts as stuck in `current.stuck_prs`.
const STUCK_PR_AGE: TimeDelta = TimeDelta::hours(2);

/// Revision history before this point may be backfilled as a single revision (`2026-12-23T00:00:00Z`); the constant can be
/// deleted once those rows age out of the 30-day window.
const REVISION_HISTORY_SINCE: i64 = 1_797_984_000_000;

/// The most failed runs [`TurnFailures::runs`] names.
const FAILED_RUNS: usize = 100;

const TURN_FAILED: &str = "turn_failed";

/// The report that `query` asks for, over `tasks`.
pub(super) fn report(tasks: &BTreeMap<i64, Facts>, query: &Query) -> Report {
    let tasks = || {
        let own = |facts: &&Facts| query.project_id.is_none_or(|id| facts.project_id == id);
        tasks.values().filter(own)
    };
    let Query { period, now, .. } = *query;
    let (previous, window) = period.windows(now);
    let trend_start = week_start(now) - TimeDelta::weeks(i64::from(WEEKS - 1));
    let rows: Vec<Row> = tasks()
        .filter_map(|facts| Row::of(facts, &query.deploying))
        .collect();
    let waits: Vec<Wait> = tasks().filter_map(Wait::of).collect();
    let (daily, hourly) = series(period, &rows, &waits, window.start);
    let mut current = numbers(&rows, &waits, &window);
    current.stuck_prs = Some(stuck_prs(tasks(), now));
    let millis = millis(&window);
    Report {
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
            model: by_model(&within(&rows, &window)),
        },
        previous: numbers(&rows, &waits, &previous),
        current,
        projects: projects(tasks(), &millis),
        open: open(tasks(), now),
        attention_causes: attention_causes(tasks(), &millis),
        turn_failures: turn_failures(tasks(), &millis),
        interventions: interventions(tasks(), &millis),
    }
}

/// The summary of each Project that `query` asks for, over `tasks`: exact for its window, as every task is one sample.
pub(super) fn rolling(
    tasks: &BTreeMap<i64, Facts>,
    query: &RollingQuery,
) -> Vec<ProjectTaskInsights> {
    projects(tasks.values(), &millis(&query.window()))
}

/// The trend of the window that starts at `from`, oldest first, with every empty bucket: by day, or intraday for a period of
/// hours. The other series is empty.
fn series(
    period: Period,
    rows: &[Row],
    waits: &[Wait],
    from: DateTime<Utc>,
) -> (Vec<Day>, Vec<Hour>) {
    let (duration, step) = period.span();
    let to = from + duration;
    let buckets = std::iter::successors(Some(from), |start| Some(*start + step))
        .take_while(|start| *start < to)
        .map(|start| (start, numbers(rows, waits, &(start..start + step))));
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

const fn millis(range: &Range<DateTime<Utc>>) -> Range<i64> {
    range.start.timestamp_millis()..range.end.timestamp_millis()
}

/// The rows that count in the half-open range.
fn within<'a>(rows: &'a [Row], range: &Range<DateTime<Utc>>) -> Vec<&'a Row> {
    let range = millis(range);
    rows.iter().filter(|row| range.contains(&row.at)).collect()
}

/// The numbers of one window: those of its rows, and the queue waits that ended in it.
fn numbers(rows: &[Row], waits: &[Wait], range: &Range<DateTime<Utc>>) -> Summary {
    let millis = millis(range);
    let started = || waits.iter().filter(|wait| millis.contains(&wait.started));
    Summary {
        unblocked_queue_wait_ms: median(started().map(|wait| wait.unblocked)),
        blocked_by_wait_ms: median(started().map(|wait| wait.blocked)),
        ..summary(&within(rows, range))
    }
}

/// One top-level task that counts, with what the report reads from it.
#[derive(Debug, Default)]
struct Row {
    /// When the row counts, in Unix milliseconds: when its pull request merged, or else when the task ended.
    at: i64,
    completed: bool,
    merged: bool,
    /// Failed or rolled back, over merges with a settled deploy only.
    failed_deploy: Option<bool>,
    maintenance: bool,
    /// The model of the task's first implementer agent.
    model: Option<String>,
    /// The tokens of every agent of the task whose usage is known; null when none is.
    tokens: Option<u64>,
    /// Known tokens spent on work that did not land: all of a failed or cancelled task that did not merge, and the
    /// agents of the feedback fix-up subtasks of a merged one.
    wasted: Option<u64>,
    /// Ready to started.
    wait: Option<i64>,
    lead: Option<i64>,
    pr_merge_wait: Option<i64>,
    pr_review_wait: Option<i64>,
    pr_ready_to_enqueue: Option<i64>,
    pr_queue_wait: Option<i64>,
    /// Started to done (merged, or completed without a merge).
    delivery: Option<i64>,
    /// Merged to verified deploy.
    deploy_wait: Option<i64>,
    /// Whether a merged row with complete revision history had 1 published revision and no changes-requested review round.
    first_pass: Option<bool>,
    /// Executed Hub check reruns after the first run (`runs - 1`, min 0) on a merged row.
    check_reruns: Option<u64>,
    verdicts: u64,
    reviewed_subtasks: u64,
    /// Whether the row was touchless; null when it is not judged: an untracked task, or a merge waiting for its deploy.
    touchless: Option<bool>,
}

/// What became of a merge's deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deploy {
    /// A verified release contains the merge.
    Verified,
    /// The release with the merge failed or was rolled back.
    Failed,
    /// The Project deploys its merges, and no release has settled with the merge yet, or none ever can be verified
    /// because the merge commit is not recorded.
    Pending,
    /// Nothing deploys the merge automatically.
    Untracked,
}

impl Deploy {
    fn of(facts: &Facts, deploying: &BTreeSet<i64>) -> Self {
        match facts.deploy_outcome.as_deref() {
            _ if facts.deployed.is_some() => Self::Verified,
            Some("failed" | "rolled_back") => Self::Failed,
            Some("untracked") => Self::Untracked,
            _ if deploying.contains(&facts.project_id) => Self::Pending,
            _ => Self::Untracked,
        }
    }
}

/// How a row's task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// Not yet: its pull request merged while it is still open.
    Open,
    Completed,
    /// Failed or cancelled.
    Abandoned,
}

impl End {
    fn of(facts: &Facts) -> Self {
        match facts.status.as_str() {
            "completed" => Self::Completed,
            "failed" | "cancelled" => Self::Abandoned,
            _ => Self::Open,
        }
    }
}

impl Row {
    /// The row of a task that merged or ended.
    fn of(facts: &Facts, deploying: &BTreeSet<i64>) -> Option<Self> {
        let end = End::of(facts);
        let ended = facts.ended.filter(|_| end != End::Open);
        let at = facts.merged.or(ended)?;
        // Each agent's known tokens, the sum of its conversations with complete usage, and whether it worked a feedback
        // fix-up subtask. An agent none of whose conversations has complete usage is unknown.
        let known: Vec<(u64, bool)> = facts
            .agents
            .iter()
            .filter_map(|agent| Some((agent_tokens(agent)?, agent.fixup)))
            .collect();
        let tokens = (!known.is_empty()).then(|| known.iter().map(|(tokens, _)| tokens).sum());
        let merge = facts.merged.map(|_| Deploy::of(facts, deploying));
        let merged = merge.is_some();
        let wasted = tokens.map(|tokens| {
            if merged {
                let fixups = known.iter().filter(|(_, fixup)| *fixup);
                fixups.map(|(tokens, _)| tokens).sum()
            } else if end == End::Abandoned {
                tokens
            } else {
                0
            }
        });
        let publication = facts.publication.clone().unwrap_or_default();
        // Only merged tasks with a PR and complete revision history (at least one recorded revision) are judged.
        let whole = publication
            .published
            .is_some_and(|at| at >= REVISION_HISTORY_SINCE)
            && publication.revisions >= 1;
        let done = facts
            .merged
            .or_else(|| ended.filter(|_| end == End::Completed));
        // Not judged before it was ready, and not without its operators' verbs on record.
        let judged = facts.ready.filter(|_| facts.tracked);
        let touchless = judged.and_then(|ready| match merge {
            None | Some(Deploy::Failed) => Some(false),
            Some(Deploy::Pending) => None,
            Some(Deploy::Verified | Deploy::Untracked) => Some(
                facts.operated.is_none_or(|at| at < ready)
                    && !facts.external_commit
                    && !facts.external_touch,
            ),
        });
        Some(Self {
            at,
            completed: end == End::Completed,
            merged,
            failed_deploy: match merge {
                Some(Deploy::Failed) => Some(true),
                Some(Deploy::Verified) => Some(false),
                _ => None,
            },
            maintenance: facts.maintenance,
            model: facts
                .agents
                .iter()
                .find(|agent| agent.role == "implementer")
                .map(|agent| agent.model.clone()),
            tokens,
            wasted,
            wait: span(facts.ready, facts.started),
            lead: span(facts.ready, facts.merged),
            pr_merge_wait: span(publication.published, facts.merged),
            pr_review_wait: span(publication.published, publication.ready),
            pr_ready_to_enqueue: span(publication.ready, publication.enqueued),
            pr_queue_wait: span(publication.enqueued, facts.merged),
            delivery: span(facts.started, done),
            deploy_wait: span(facts.merged, facts.deployed),
            first_pass: (merged && whole)
                .then_some(publication.revisions == 1 && !facts.changes_requested),
            check_reruns: merged.then(|| facts.check_runs.saturating_sub(1)),
            verdicts: total(facts.reviews.len()),
            reviewed_subtasks: facts.reviewed_subtasks,
            touchless,
        })
    }
}

const fn total(count: usize) -> u64 {
    count as u64
}

/// The known tokens of `agent`: those of its conversations with complete usage. `None` when none is complete.
fn agent_tokens(agent: &Agent) -> Option<u64> {
    let mut known = agent.usage.iter().filter(|usage| complete(usage));
    let first = known.next()?;
    Some(first.tokens + known.map(|usage| usage.tokens).sum::<u64>())
}

/// Whether the provider reported the usage of every turn, and there was one.
const fn complete(usage: &Usage) -> bool {
    usage.missing == 0 && usage.turns > 0
}

fn span(start: Option<i64>, end: Option<i64>) -> Option<i64> {
    let (start, end) = (start?, end?);
    (end >= start).then(|| end - start)
}

fn count(rows: &[&Row], keep: impl Fn(&Row) -> bool) -> u64 {
    total(rows.iter().filter(|row| keep(row)).count())
}

/// The numbers of `rows` alone, with neither queue wait ([`numbers`]).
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
    let maintenance_tasks = count(rows, |row| row.maintenance);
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
        wait_time_ms: median(rows.iter().filter_map(|row| row.wait)),
        unblocked_queue_wait_ms: None,
        blocked_by_wait_ms: None,
        lead_time_ms: median(merged.iter().filter_map(|row| row.lead)),
        delivery_time_ms: median(rows.iter().filter_map(|row| row.delivery)),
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
        checks_reruns: checks_reruns(&merged),
        stuck_prs: None,
        touchless_share: touchless_share(rows),
    }
}

/// Mean executed Hub check reruns (`runs - 1`, min 0) over merged rows; null when there are no merged rows.
fn checks_reruns(merged: &[&Row]) -> Option<f64> {
    share(
        merged.iter().filter_map(|row| row.check_reruns).sum(),
        count(merged, |row| row.check_reruns.is_some()),
    )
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
            let merged_rows: Vec<&Row> = rows.iter().copied().filter(|row| row.merged).collect();
            let merged = count(&merged_rows, |_| true);
            BreakdownRow {
                key: model.to_owned(),
                label: if model.is_empty() { "Unknown" } else { model }.to_owned(),
                tasks: count(&rows, |_| true),
                completed: count(&rows, |row| row.completed),
                merged,
                tokens_per_merged_pr: tokens_per_merged_pr(&rows),
                wait_time_ms: median(rows.iter().filter_map(|row| row.wait)),
                lead_time_ms: median(merged_rows.iter().filter_map(|row| row.lead)),
                delivery_time_ms: median(rows.iter().filter_map(|row| row.delivery)),
                checks_reruns: checks_reruns(&merged_rows),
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

/// A share needs no precision beyond `f64`, and counts stay far below 2^53.
fn share(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| part as f64 / whole as f64)
}

/// The last wait in `todo` of one top-level task that started, in milliseconds. Its two parts add up to the whole.
#[derive(Debug, PartialEq, Eq)]
struct Wait {
    /// When the task started, in Unix milliseconds.
    started: i64,
    unblocked: i64,
    blocked: i64,
}

impl Wait {
    /// The queue wait of a task that started. A wait that nothing tracked, that was not counted up to this start, or whose
    /// times are missing or reversed is none.
    fn of(facts: &Facts) -> Option<Self> {
        let (started, blocked) = (facts.started?, facts.blocked_ms?);
        let whole = started - facts.queued?;
        let counted = facts.blocked_until? == started && (0..=whole).contains(&blocked);
        counted.then(|| Self {
            started,
            unblocked: whole - blocked,
            blocked,
        })
    }
}

#[derive(Default)]
struct ProjectTotals {
    throughput: TaskThroughput,
    cycle_seconds: Vec<f64>,
    unblocked_seconds: Vec<f64>,
    blocked_seconds: Vec<f64>,
    review_rounds: u64,
    failure_causes: BTreeMap<String, u64>,
}

/// The summary of each Project with a completion, failure, merge, flag or tracked start in the window. A merge counts at its
/// `merged_at`, as the report's rows do, and the end of the same task when it ended.
fn projects<'a>(
    tasks: impl Iterator<Item = &'a Facts>,
    window: &Range<i64>,
) -> Vec<ProjectTaskInsights> {
    let mut projects: BTreeMap<i64, ProjectTotals> = BTreeMap::new();
    let within = |at: Option<i64>| at.filter(|at| window.contains(at));
    let seconds = |millis: i64| TimeDelta::milliseconds(millis).as_seconds_f64();
    for facts in tasks {
        let ended = |status: &str| within(facts.ended.filter(|_| facts.status == status));
        let (completed, failed) = (ended("completed"), ended("failed"));
        let merged = within(facts.merged);
        if completed.or(failed).or(merged).is_some() {
            let project = projects.entry(facts.project_id).or_default();
            project.throughput.completed += u64::from(completed.is_some());
            project.throughput.failed += u64::from(failed.is_some());
            project.throughput.merged += u64::from(merged.is_some());
            if let Some(cycle) = span(facts.started, merged.or(completed)) {
                project.cycle_seconds.push(seconds(cycle));
            }
            let reviews = facts.reviews.iter().filter(|at| **at < window.end);
            project.review_rounds += total(reviews.count());
        }
        for flag in facts.flags.iter().filter(|flag| window.contains(&flag.at)) {
            let project = projects.entry(facts.project_id).or_default();
            *project
                .failure_causes
                .entry(flag.reason.clone())
                .or_default() += 1;
        }
        if let Some(wait) = Wait::of(facts).filter(|wait| window.contains(&wait.started)) {
            let project = projects.entry(facts.project_id).or_default();
            project.unblocked_seconds.push(seconds(wait.unblocked));
            project.blocked_seconds.push(seconds(wait.blocked));
        }
    }
    projects
        .into_iter()
        .map(|(project_id, project)| ProjectTaskInsights {
            project_id,
            throughput: project.throughput,
            cycle_time_seconds: TaskCycleTime::of(project.cycle_seconds),
            unblocked_queue_wait_seconds: TaskCycleTime::of(project.unblocked_seconds),
            blocked_by_wait_seconds: TaskCycleTime::of(project.blocked_seconds),
            review_rounds: project.review_rounds,
            failure_causes: project.failure_causes,
        })
        .collect()
}

/// Open task pull requests created more than [`STUCK_PR_AGE`] ago, right now, independent of the requested period.
fn stuck_prs<'a>(tasks: impl Iterator<Item = &'a Facts>, now: DateTime<Utc>) -> u64 {
    let cutoff = (now - STUCK_PR_AGE).timestamp_millis();
    let stuck = tasks
        .filter(|facts| facts.merged.is_none())
        .filter_map(|facts| Some((facts.project_id, facts.open_pull?)))
        .filter(|(_, pull)| pull.created.is_some_and(|at| at < cutoff))
        .map(|(project, pull)| (project, pull.number));
    total(stuck.collect::<BTreeSet<_>>().len())
}

/// The open top-level tasks out of the backlog, now, and the oldest red check on an open task pull request.
fn open<'a>(tasks: impl Iterator<Item = &'a Facts>, now: DateTime<Utc>) -> OpenSummary {
    let now = now.timestamp_millis();
    let mut open = OpenSummary::default();
    let mut ages: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    let mut oldest = None;
    for facts in tasks.filter(|facts| facts.ended.is_none()) {
        if let Some(red) = facts.red.as_ref().filter(|_| facts.merged.is_none()) {
            let order = (red.at, facts.id);
            if oldest.as_ref().is_none_or(|(first, _, _)| order < *first) {
                oldest = Some((order, facts, red));
            }
        }
        if facts.status == "backlog" {
            continue;
        }
        open.total += 1;
        *open.by_status.entry(facts.status.clone()).or_default() += 1;
        if let Some(reason) = stuck(facts, now) {
            open.stuck_count += 1;
            *open.stuck_by_reason.entry(reason.to_owned()).or_default() += 1;
        }
        if let Some(since) = facts.ready.or(facts.created) {
            let ages = ages.entry(facts.status.clone()).or_default();
            ages.push(now.saturating_sub(since).max(0));
        }
    }
    open.median_age_ms_by_status = ages
        .into_iter()
        .filter_map(|(status, ages)| Some((status, median(ages.into_iter())?)))
        .collect();
    open.oldest_red_pr = oldest.map(|(_, facts, red)| OldestRedPr {
        task_id: facts.id,
        project_id: facts.project_id,
        pull_request: red.pull_request,
        failed_at: red.failed_at.clone(),
        failed_check: red.check.clone(),
        age_ms: red.at.map_or(0, |at| now.saturating_sub(at).max(0)),
    });
    open
}

/// Why an open task is stuck, if it is: its attention reason first; then waiting for review on a pull request that is
/// not ready, such as a draft (`pr_not_ready`); then a merge queue refusal that has stood since the task's last
/// change for [`STALE_REFUSAL`], under its code. A fresh refusal is the queue still at work.
fn stuck(facts: &Facts, now: i64) -> Option<&str> {
    if facts.attention.is_some() {
        return facts.attention.as_deref();
    }
    let refusal = facts.refusal.as_deref()?;
    if facts.status == "waiting_for_review" && refusal == NOT_READY {
        return Some("pr_not_ready");
    }
    let stale = |at: i64| now.saturating_sub(at) >= STALE_REFUSAL.num_milliseconds();
    facts.updated.is_some_and(stale).then_some(refusal)
}

/// The `needs_attention` flags raised in the window, by reason: still open, and cleared since.
fn attention_causes<'a>(
    tasks: impl Iterator<Item = &'a Facts>,
    window: &Range<i64>,
) -> AttentionCauses {
    let mut causes = AttentionCauses::default();
    let flags = tasks.flat_map(|facts| &facts.flags);
    for flag in flags.filter(|flag| window.contains(&flag.at)) {
        let side = if flag.cleared {
            &mut causes.cleared
        } else {
            &mut causes.active
        };
        *side.entry(flag.reason.clone()).or_default() += 1;
        *causes.total.entry(flag.reason.clone()).or_default() += 1;
    }
    causes
}

fn interventions<'a>(
    tasks: impl Iterator<Item = &'a Facts>,
    window: &Range<i64>,
) -> Vec<ProjectInterventions> {
    let mut projects: BTreeMap<i64, ProjectInterventions> = BTreeMap::new();
    let counts = |facts: &&Facts| {
        let at = facts.merged.or(facts.ended);
        facts.manual && at.is_some_and(|at| window.contains(&at))
    };
    for facts in tasks.filter(counts) {
        let project = projects.entry(facts.project_id).or_default();
        project.project_id = facts.project_id;
        project.manual_tasks += 1;
        project.untouched_tasks += u64::from(facts.interventions.is_empty());
        for (kind, times) in &facts.interventions {
            *project.by_kind.entry(kind.clone()).or_default() += times;
        }
    }
    let share = |mut project: ProjectInterventions| {
        project.untouched_share = share(project.untouched_tasks, project.manual_tasks);
        project
    };
    projects.into_values().map(share).collect()
}

fn turn_failures<'a>(tasks: impl Iterator<Item = &'a Facts>, window: &Range<i64>) -> TurnFailures {
    let mut failures = TurnFailures::default();
    let mut runs = Vec::new();
    for facts in tasks {
        // One count per flag, as `attention_causes` has them: the newest cause recorded for it names its reason.
        let raised = |flag: &&_| {
            let flag: &orbit_proto::task_insights::Flag = flag;
            flag.reason == TURN_FAILED && window.contains(&flag.at)
        };
        for flag in facts.flags.iter().filter(raised) {
            let reason = typed(flag.cause.as_deref().unwrap_or("unknown"));
            let side = if flag.cleared {
                &mut failures.cleared
            } else {
                &mut failures.active
            };
            *side.entry(reason.clone()).or_default() += 1;
            *failures.total.entry(reason).or_default() += 1;
        }
        for failure in &facts.failures {
            if !window.contains(&failure.at) {
                continue;
            }
            for (side, counts) in [
                (&mut failures.retried, failure.outcome == "retried"),
                (&mut failures.recovered, failure.recovered.is_some()),
            ] {
                if counts {
                    *side.entry(typed(&failure.reason)).or_default() += 1;
                }
            }
            if let Some(run_id) = &failure.run_id {
                runs.push((facts, failure, run_id));
            }
        }
    }
    runs.sort_unstable_by_key(|(_, failure, _)| Reverse((failure.at, failure.id)));
    let time = |millis: i64| DateTime::from_timestamp_millis(millis).map(rfc3339);
    let runs = runs.into_iter().take(FAILED_RUNS);
    failures.runs = runs
        .map(|(facts, failure, run_id)| FailedRun {
            task_id: facts.id,
            project_id: facts.project_id,
            run_id: run_id.clone(),
            reason: typed(&failure.reason),
            error_class: failure.error_class.clone(),
            error_code: failure.error_code.clone(),
            retries: failure.retries,
            outcome: failure.outcome.clone(),
            failed_at: time(failure.at).unwrap_or_default(),
            recovered_at: failure.recovered.and_then(time),
        })
        .collect();
    failures
}

/// A stored reason as this version knows it: one a later version stored is `unknown`.
fn typed(reason: &str) -> String {
    TurnFailureReason::parse(reason).as_str().to_owned()
}

#[cfg(test)]
mod tests;
