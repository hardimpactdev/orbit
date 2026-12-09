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
    task_insights::{ProjectTaskInsights, TaskCycleTime, TaskInsights, TaskThroughput},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Deserialize)]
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
    fn duration(&self) -> TimeDelta {
        TimeDelta::days(match self {
            Self::Day => 1,
            Self::Week => 7,
            Self::Month => 30,
        })
    }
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
    data: Vec<ProjectTaskInsights>,
}

pub(super) async fn show(
    host: Inject<dyn Host>,
    insights: Inject<dyn TaskInsights>,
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
    let now = Utc::now();
    let data = insights
        .summary(
            &*host,
            filters.project_id,
            now - filters.period.duration()..now,
        )
        .await?;
    Ok(Json(Response { data }))
}

pub(super) struct Summary;

impl TaskInsights for Summary {
    fn summary<'a>(
        &'a self,
        host: &'a dyn Host,
        project_id: Option<i64>,
        window: Range<DateTime<Utc>>,
    ) -> BoxFuture<'a, HostResult<Vec<ProjectTaskInsights>>> {
        Box::pin(async move {
            if !host.extension_enabled(crate::SLUG).await? {
                return Err(Refusal::conflict(
                    "extension.disabled",
                    "The Factory extension is disabled.",
                ));
            }
            summarize(&host.database()?, project_id, window)
                .await
                .map_err(|error| {
                    tracing::error!(%error, "Could not read Factory task insights");
                    Refusal::new(500, "internal", "Could not read Factory task insights.")
                })
        })
    }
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
}
