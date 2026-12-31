//! Task delivery insights: the Conn Tasks panel report of `GET /api/v1/task-insights`, and the per-Project
//! [`TaskInsights`] summary that Metrics scrapes.
//!
//! The node that runs Metrics computes the report from its copy of the task facts ([`super::facts`]). The Hub admits the
//! caller, says what the answer has to include, and passes it on as it is. It never computes the report itself: while the
//! node has no answer, the request is refused ([`Unavailable`]). The summary is still read from the Hub's own records, as
//! its scrape does not depend on that copy.

use std::{collections::BTreeMap, ops::Range};

use axum::{
    Json,
    extract::{Query, rejection::QueryRejection},
};
use chrono::{DateTime, TimeDelta, Utc};
use futures::future::BoxFuture;
use laravel::{container::Inject, db::Connection};
use orbit_extension::{
    Host, HostResult, Refusal,
    task_insights::{
        self, MetricsNode, PAGE, Period, ProjectTaskInsights, Reply, Report, TaskCycleTime,
        TaskInsights, TaskThroughput, Unavailable,
    },
};
use orbit_proto::conn::Usage;
use serde::{Deserialize, Serialize};

use super::facts;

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
    let node = node(&*host)
        .await?
        .ok_or_else(|| Unavailable::Metrics.refusal())?;
    let data = report(&*host, &node, &filters).await?;
    Ok(Json(Response { data }))
}

/// The identity of the node that computes the report. `None` while Metrics is off or placed on none.
pub(super) async fn node(host: &dyn Host) -> HostResult<Option<String>> {
    let metrics = laravel::resolve::<dyn MetricsNode>()
        .await
        .map_err(crate::database_error)?;
    metrics.find(host).await
}

/// The report of `node`, with every change that is on record now. A node that misses only the last few gets them first. The
/// rest of a copy is never sent for a request: [`facts::tick`] does that.
async fn report(host: &dyn Host, node: &str, filters: &Filters) -> HostResult<Report> {
    let db = host.database()?;
    let head = facts::head(&db)
        .await
        .map_err(|error| read_failed(&error))?;
    let query = task_insights::Query {
        project_id: filters.project_id,
        period: filters.period,
        now: Utc::now(),
        epoch: head.epoch,
        revision: head.revision,
        deploying: facts::deploying(host, &db).await?,
    };
    let mut reply = host.metrics_task_report(node, &query).await?;
    if let Reply::Behind(cursor) = reply {
        let missing = head.revision.saturating_sub(cursor.revision);
        if !head.follows(cursor) || !usize::try_from(missing).is_ok_and(|missing| missing <= PAGE) {
            return Err(Unavailable::CatchingUp.refusal());
        }
        facts::step(host, &db, node, cursor).await?;
        reply = host.metrics_task_report(node, &query).await?;
    }
    match reply {
        Reply::Report(report) if report.answers(&query) => Ok(*report),
        Reply::Report(_) => Err(Unavailable::Node.refusal()),
        Reply::Behind(_) => Err(Unavailable::CatchingUp.refusal()),
    }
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

pub(super) fn json(value: &impl Serialize) -> laravel::Result<String> {
    serde_json::to_string(value).map_err(|error| laravel::Error::msg(error.to_string()))
}

/// Whether the provider reported the usage of every turn, and there was one.
pub(crate) fn complete(usage: &Usage) -> bool {
    usage.turns_without_usage == 0 && usage.totals.turns > 0
}

/// The same tokens as far as the provider reported them: a turn whose usage is missing, such as one that just started,
/// adds nothing and hides nothing. A live card shows them; the report counts complete usage only.
pub(crate) fn reported_tokens(usage: &Usage) -> Option<u64> {
    let totals = &usage.totals;
    (totals.turns > 0).then(|| {
        totals.input_tokens
            + totals.output_tokens
            + totals.other_input_tokens
            + totals.other_output_tokens
    })
}

/// The last wait in `todo` of one top-level task that started, in milliseconds. Its two parts add up to the whole.
#[derive(Debug, PartialEq, Eq)]
struct Wait {
    project_id: i64,
    unblocked: i64,
    blocked: i64,
}

/// The queue wait of each top-level task that started in the half-open window. A wait that nothing tracked, that was
/// not counted up to this start, or whose times are missing or reversed is left out.
async fn waits(
    db: &Connection,
    project_id: Option<i64>,
    window: Range<DateTime<Utc>>,
) -> laravel::Result<Vec<Wait>> {
    db.query(
        "WITH starts AS (
            SELECT id, project_id, blocked_wait_ms AS blocked,
                   CAST(round(unixepoch(todo_since, 'subsec') * 1000) AS INTEGER) AS since,
                   CAST(round(unixepoch(blocked_wait_at, 'subsec') * 1000) AS INTEGER) AS counted,
                   CAST(round(unixepoch(started_at, 'subsec') * 1000) AS INTEGER) AS started
            FROM tasks
            WHERE parent_id IS NULL AND (?1 IS NULL OR project_id = ?1)
         )
         SELECT project_id, started - since - blocked, blocked
         FROM starts
         WHERE started >= ?2 AND started < ?3 AND counted = started
           AND blocked BETWEEN 0 AND started - since
         ORDER BY id",
    )
    .bind(project_id)
    .bind(window.start.timestamp_millis())
    .bind(window.end.timestamp_millis())
    .select()
    .await?
    .iter()
    .map(|row| {
        Ok(Wait {
            project_id: row.try_get(0)?,
            unblocked: row.try_get(1)?,
            blocked: row.try_get(2)?,
        })
    })
    .collect()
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
    let seconds = |millis| TimeDelta::milliseconds(millis).as_seconds_f64();
    for wait in waits(db, project_id, window).await? {
        let project = projects.entry(wait.project_id).or_default();
        project.unblocked_seconds.push(seconds(wait.unblocked));
        project.blocked_seconds.push(seconds(wait.blocked));
    }
    Ok(projects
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
        .collect())
}

#[cfg(test)]
pub(super) mod fixture;
