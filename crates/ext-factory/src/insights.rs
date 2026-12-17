//! Task delivery insights: the Conn Tasks panel report of `GET /api/v1/task-insights`, and the per-Project
//! [`TaskInsights`] summary that Metrics scrapes.
//!
//! The report follows the archived Orbit's task insights. A row is one top-level task that ended (completed, failed or
//! cancelled) or whose pull request merged, at the time it ended, or at its merge while it is still open. A number
//! with no sample is null, never 0.

use std::{collections::BTreeMap, ops::Range};

use axum::{
    Json,
    extract::{Query, rejection::QueryRejection},
};
use chrono::{DateTime, DurationRound, SecondsFormat, TimeDelta, Utc};
use futures::future::BoxFuture;
use laravel::{container::Inject, db::Connection};
use orbit_extension::{
    Host, HostResult, Refusal,
    task_insights::{ProjectTaskInsights, TaskCycleTime, TaskInsights, TaskThroughput},
};
use orbit_proto::conn::Usage;
use serde::{Deserialize, Serialize};

/// The trend covers this many whole UTC weeks, whatever the period.
const WEEKS: i32 = 12;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
enum Period {
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[default]
    #[serde(rename = "30d")]
    Month,
}

impl Period {
    fn days(self) -> i64 {
        match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 30,
        }
    }

    /// `24h` counts whole UTC hours up to the end of the current hour; the others count whole UTC days up to the end
    /// of today.
    fn window(self, now: DateTime<Utc>) -> Range<DateTime<Utc>> {
        let unit = self.bucket();
        let end = truncate(now, unit) + unit;
        end - TimeDelta::days(self.days())..end
    }

    fn bucket(self) -> TimeDelta {
        match self {
            Self::Day => TimeDelta::hours(1),
            Self::Week | Self::Month => TimeDelta::days(1),
        }
    }
}

fn truncate(time: DateTime<Utc>, unit: TimeDelta) -> DateTime<Utc> {
    // Whole hours and days since the Unix epoch are UTC hours and days, so this cannot fail.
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
    /// Each day of a `7d` or `30d` period, oldest first; empty for `24h`.
    daily: Vec<Day>,
    /// Each hour of a `24h` period, oldest first; empty for `7d` and `30d`.
    hourly: Vec<Hour>,
    breakdowns: Breakdowns,
    /// The per-Project summary of the same window, as Metrics reads it.
    projects: Vec<ProjectTaskInsights>,
}

/// The numbers of the rows of one window. Shares run from 0 to 1, durations are nearest-rank medians in milliseconds.
#[derive(Debug, Default, PartialEq, Serialize)]
struct Summary {
    tasks: u64,
    completed: u64,
    merged: u64,
    /// Every known token of the rows; null when no row's tokens are known.
    tokens: Option<u64>,
    tokens_per_merged_pr: Option<u64>,
    /// Ready to merged, over merged rows.
    lead_time_ms: Option<i64>,
    /// Ready to deployed. Orbit records no deploy of a merged task yet, so this stays null.
    delivery_time_ms: Option<i64>,
    /// Merged to deployed. Null for the same reason.
    deploy_wait_ms: Option<i64>,
    /// Pull request first published to merged, over merged rows with a recorded publication time.
    pr_merge_wait_ms: Option<i64>,
    /// Merged rows that needed no feedback fixup.
    pr_first_pass: Option<f64>,
    /// Tokens of rows that did not merge, of every known token.
    wasted_share: Option<f64>,
    /// Review verdicts per reviewed subtask.
    review_rounds: Option<f64>,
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
}

pub(super) async fn show(
    host: Inject<dyn Host>,
    query: Result<Query<Filters>, QueryRejection>,
) -> HostResult<Json<Response>> {
    let invalid = || {
        Refusal::new(
            422,
            "validation_failed",
            "Use period 24h, 7d, or 30d and a positive Project ID.",
        )
    };
    let Query(filters) = query.map_err(|_| invalid())?;
    if filters.project_id.is_some_and(|id| id < 1) {
        return Err(invalid());
    }
    require_factory(&*host).await?;
    let data = report(
        &host.database()?,
        filters.period,
        filters.project_id,
        Utc::now(),
    )
    .await
    .map_err(|error| read_failed(&error))?;
    Ok(Json(Response { data }))
}

async fn require_factory(host: &dyn Host) -> HostResult<()> {
    if host.extension_enabled(crate::SLUG).await? {
        Ok(())
    } else {
        Err(Refusal::conflict(
            "extension.disabled",
            "The Factory extension is disabled.",
        ))
    }
}

fn read_failed(error: &laravel::Error) -> Refusal {
    tracing::error!(%error, "Could not read Factory task insights");
    Refusal::new(500, "internal", "Could not read Factory task insights.")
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
            require_factory(host).await?;
            summarize(&host.database()?, project_id, window)
                .await
                .map_err(|error| read_failed(&error))
        })
    }
}

async fn report(
    db: &Connection,
    period: Period,
    project_id: Option<i64>,
    now: DateTime<Utc>,
) -> laravel::Result<Report> {
    let window = period.window(now);
    let length = TimeDelta::days(period.days());
    let previous = window.start - length..window.start;
    let trend_start =
        truncate(now, TimeDelta::days(1)) + TimeDelta::days(1) - TimeDelta::weeks(WEEKS.into());
    let rows = rows(db, project_id, trend_start.min(previous.start)..window.end).await?;
    let within = |range: Range<DateTime<Utc>>| -> Vec<&Row> {
        let range = range.start.timestamp_millis()..range.end.timestamp_millis();
        rows.iter().filter(|row| range.contains(&row.at)).collect()
    };
    let current = within(window.clone());
    let buckets = |count: i64| {
        (0..count).map(|index| {
            let start = window.start + period.bucket() * i32::try_from(index).unwrap_or(0);
            (start, summary(&within(start..start + period.bucket())))
        })
    };
    let (daily, hourly) = match period {
        Period::Day => (
            Vec::new(),
            buckets(24)
                .map(|(start, summary)| Hour {
                    hour: start.format("%Y-%m-%dT%H:00:00Z").to_string(),
                    summary,
                })
                .collect(),
        ),
        Period::Week | Period::Month => (
            buckets(period.days())
                .map(|(start, summary)| Day {
                    date: start.format("%Y-%m-%d").to_string(),
                    summary,
                })
                .collect(),
            Vec::new(),
        ),
    };
    Ok(Report {
        period,
        from: rfc3339(window.start),
        to: rfc3339(window.end),
        weekly: (0..WEEKS)
            .map(|week| {
                let start = trend_start + TimeDelta::weeks(week.into());
                let rows = within(start..start + TimeDelta::weeks(1));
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
        previous: summary(&within(previous)),
        current: summary(&current),
        projects: summarize(db, project_id, window).await?,
    })
}

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// One top-level task, with the facts the report reads from it.
#[derive(Debug)]
struct Row {
    /// When the row counts, in Unix milliseconds: when the task ended, or when its pull request merged while it is open.
    at: i64,
    completed: bool,
    merged: bool,
    /// The model of the task's first implementer agent.
    model: Option<String>,
    /// The tokens of every agent of the task whose usage is known; null when none is.
    tokens: Option<u64>,
    /// Tokens spent on work that did not merge.
    wasted: Option<u64>,
    lead: Option<i64>,
    pr_merge_wait: Option<i64>,
    /// The task has no feedback fixup subtask.
    first_pass: bool,
    verdicts: u64,
    reviewed_subtasks: u64,
}

/// The rows that count in the half-open window, in one SQLite read snapshot.
async fn rows(
    db: &Connection,
    project_id: Option<i64>,
    window: Range<DateTime<Utc>>,
) -> laravel::Result<Vec<Row>> {
    let rows = db
        .query(
            "WITH groups AS (
                SELECT t.id, t.status,
                       CAST(round(unixepoch(t.ready_at, 'subsec') * 1000) AS INTEGER) AS ready,
                       CAST(round(unixepoch(t.merged_at, 'subsec') * 1000) AS INTEGER) AS merged,
                       CAST(round(unixepoch(p.published_at, 'subsec') * 1000) AS INTEGER) AS published,
                       CAST(round(unixepoch(
                           CASE WHEN t.status IN ('completed', 'failed', 'cancelled') AND t.ended_at IS NOT NULL
                                THEN t.ended_at ELSE t.merged_at END, 'subsec') * 1000) AS INTEGER) AS at
                FROM tasks t LEFT JOIN task_publications p ON p.task_id = t.id
                WHERE t.parent_id IS NULL AND (?1 IS NULL OR t.project_id = ?1)
             )
             SELECT at, status = 'completed', ready, merged, published,
                    NOT EXISTS (SELECT 1 FROM task_feedback_fixups f WHERE f.task_id = groups.id),
                    (SELECT count(*) FROM task_handoffs h WHERE h.task_id = groups.id AND h.kind = 'review'
                       AND coalesce(json_extract(h.receipt, '$.verdict'), '') <> 'blocked'),
                    (SELECT count(DISTINCT h.work_id) FROM task_handoffs h
                     WHERE h.task_id = groups.id AND h.kind = 'review'
                       AND coalesce(json_extract(h.receipt, '$.verdict'), '') <> 'blocked'),
                    (SELECT json_group_array(json_array(a.role, a.model, a.usage))
                     FROM (SELECT role, model, usage FROM task_agents WHERE task_id = groups.id ORDER BY id) a)
             FROM groups
             WHERE at >= ?2 AND at < ?3
             ORDER BY id",
        )
        .bind(project_id)
        .bind(window.start.timestamp_millis())
        .bind(window.end.timestamp_millis())
        .select()
        .await?;
    rows.iter()
        .map(|row| {
            let ready = row.try_get::<Option<i64>>(2)?;
            let merged_at = row.try_get::<Option<i64>>(3)?;
            let published = row.try_get::<Option<i64>>(4)?;
            let agents: Vec<(String, String, Option<String>)> =
                serde_json::from_str(&row.try_get::<String>(8)?)
                    .map_err(|error| laravel::Error::msg(error.to_string()))?;
            let known: Vec<u64> = agents
                .iter()
                .filter_map(|(_, _, usage)| agent_tokens(usage.as_deref()))
                .collect();
            let tokens = (!known.is_empty()).then(|| known.iter().sum());
            let merged = merged_at.is_some();
            Ok(Row {
                at: row.try_get(0)?,
                completed: row.try_get(1)?,
                merged,
                model: agents
                    .iter()
                    .find(|(role, _, _)| role == "implementer")
                    .map(|(_, model, _)| model.clone()),
                tokens,
                // Tasks keeps one agent per subtask and role and continues it in place, so a merged task has no
                // replaced agent whose tokens went to waste.
                wasted: tokens.map(|tokens| if merged { 0 } else { tokens }),
                lead: span(ready, merged_at),
                pr_merge_wait: span(published, merged_at),
                first_pass: row.try_get(5)?,
                verdicts: row.try_get(6)?,
                reviewed_subtasks: row.try_get(7)?,
            })
        })
        .collect()
}

/// An agent's tokens: input with cache reads and writes, output with reasoning, and the usage its provider counted
/// apart for subagents. Usage with no turn, or with a turn whose usage is missing, is unknown.
fn agent_tokens(usage: Option<&str>) -> Option<u64> {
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
    Summary {
        tasks: count(rows, |_| true),
        completed: count(rows, |row| row.completed),
        merged: count(&merged, |_| true),
        tokens,
        tokens_per_merged_pr: tokens_per_merged_pr(rows),
        lead_time_ms: median(merged.iter().filter_map(|row| row.lead)),
        delivery_time_ms: None,
        deploy_wait_ms: None,
        pr_merge_wait_ms: median(merged.iter().filter_map(|row| row.pr_merge_wait)),
        pr_first_pass: share(
            count(&merged, |row| row.first_pass),
            count(&merged, |_| true),
        ),
        wasted_share: share(wasted, tokens.unwrap_or(0)),
        review_rounds: share(
            rows.iter().map(|row| row.verdicts).sum(),
            rows.iter().map(|row| row.reviewed_subtasks).sum(),
        ),
    }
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
    // Keep the task outcomes and receipt counts in one SQLite read snapshot.
    let rows = db
        .query(
            "WITH outcomes AS (
                SELECT id, project_id, status, attention_reason,
                       unixepoch(started_at, 'subsec') AS started,
                       unixepoch(ended_at, 'subsec') AS ended,
                       unixepoch(merged_at, 'subsec') AS merged
                FROM tasks
                WHERE parent_id IS NULL AND (?1 IS NULL OR project_id = ?1)
             ), in_window AS (
                SELECT id, project_id, started, attention_reason,
                       CASE WHEN status = 'completed' AND ended >= ?2 / 1000.0 AND ended < ?3 / 1000.0
                            THEN ended END AS completed,
                       CASE WHEN status = 'failed' AND ended >= ?2 / 1000.0 AND ended < ?3 / 1000.0
                            THEN ended END AS failed,
                       CASE WHEN merged >= ?2 / 1000.0 AND merged < ?3 / 1000.0 THEN merged END AS merged
                FROM outcomes
             )
             SELECT project_id, completed IS NOT NULL, failed IS NOT NULL, merged IS NOT NULL,
                    round(coalesce(merged, completed) - started, 3) AS cycle_seconds,
                    attention_reason,
                    (SELECT count(*) FROM task_handoffs h
                     WHERE h.task_id = in_window.id AND h.kind = 'review'
                       AND coalesce(json_extract(h.receipt, '$.verdict'), '') <> 'blocked'
                       AND unixepoch(h.created_at, 'subsec') < ?3 / 1000.0)
             FROM in_window
             WHERE completed IS NOT NULL OR failed IS NOT NULL OR merged IS NOT NULL",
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
        if row.try_get::<bool>(2)? {
            project.throughput.failed += 1;
            let cause = row.try_get::<Option<String>>(5)?;
            *project
                .failure_causes
                .entry(cause.unwrap_or_else(|| "unknown".into()))
                .or_default() += 1;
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

    #[test]
    fn periods_align_to_whole_utc_hours_and_days() {
        let now = DateTime::parse_from_rfc3339("2026-12-12T10:42:05.5Z")
            .unwrap()
            .to_utc();
        let at = |text| DateTime::parse_from_rfc3339(text).unwrap().to_utc();
        assert_eq!(
            Period::Day.window(now),
            at("2026-12-11T11:00:00Z")..at("2026-12-12T11:00:00Z")
        );
        assert_eq!(
            Period::Week.window(now),
            at("2026-12-06T00:00:00Z")..at("2026-12-13T00:00:00Z")
        );
        assert_eq!(
            Period::Month.window(now),
            at("2026-11-13T00:00:00Z")..at("2026-12-13T00:00:00Z")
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
