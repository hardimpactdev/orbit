//! Tasks' part of the Hub's Dashboard read: the tasks that need a person, and the last ones that were cancelled. Of the read of pull
//! requests over time: where the time of those that tasks published went.
//!
//! Both are named without their briefs, messages and results. Each read takes one row more than it shows, from an
//! index that it names: the planner would rather go through every top-level task and sort.

use std::ops::Range;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use laravel::db::Row;
use orbit_extension::{
    Host,
    dashboard::{Window, nearest_rank},
    insights::{
        ConnectedRepository, Gap, Item, Items, PullRequestWaits, PullRequestWaitsSource, Reference,
        TaskItemsSource,
    },
};

use crate::{
    SLUG,
    model::{AttentionReason, TaskStatus},
    store,
};

pub(crate) struct Source;

impl TaskItemsSource for Source {
    fn blockers<'a>(
        &'a self,
        host: &'a dyn Host,
        limit: usize,
    ) -> BoxFuture<'a, Result<(Items, u64), Gap>> {
        Box::pin(async move {
            enabled(host).await?;
            blockers(limit).await.map_err(|error| unread(&error))
        })
    }

    fn cancelled<'a>(
        &'a self,
        host: &'a dyn Host,
        window: Range<DateTime<Utc>>,
        limit: usize,
    ) -> BoxFuture<'a, Result<Items, Gap>> {
        Box::pin(async move {
            enabled(host).await?;
            let found = cancelled(&window, limit).await;
            found.map_err(|error| unread(&error))
        })
    }
}

impl PullRequestWaitsSource for Source {
    fn waits<'a>(
        &'a self,
        host: &'a dyn Host,
        repositories: &'a [ConnectedRepository],
        windows: [Window; 2],
    ) -> BoxFuture<'a, Result<[PullRequestWaits; 2], Gap>> {
        Box::pin(async move {
            enabled(host).await?;
            let found = waits(repositories, windows).await;
            found.map_err(|error| unread(&error))
        })
    }
}

async fn enabled(host: &dyn Host) -> Result<(), Gap> {
    match host.extension_enabled(SLUG).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(Gap::Disabled),
        Err(_) => Err(Gap::Unavailable),
    }
}

fn unread(error: &store::Error) -> Gap {
    tracing::error!(?error, "Could not read the tasks of the Dashboard");
    Gap::Unavailable
}

/// One row more than `limit`, which says that there are more.
fn one_more(limit: usize) -> i64 {
    i64::try_from(limit).map_or(i64::MAX, |limit| limit.saturating_add(1))
}

async fn blockers(limit: usize) -> store::Result<(Items, u64)> {
    let rows = store::sql(
        "SELECT t.id, t.title, (SELECT slug FROM projects WHERE id = t.project_id), t.status, t.attention_since, t.attention_reason
         FROM tasks t INDEXED BY tasks_attention WHERE t.parent_id IS NULL AND t.attention_reason IS NOT NULL
         ORDER BY t.attention_since, t.id LIMIT ?1",
    )?
    .bind(one_more(limit))
    .select()
    .await?;
    let all = store::sql(
        "SELECT count(*) FROM tasks INDEXED BY tasks_attention WHERE parent_id IS NULL AND attention_reason IS NOT NULL",
    )?
    .scalar::<i64>()
    .await?;
    let code = |row: &Row| {
        let reason = AttentionReason::stored(&row.try_get::<String>(5)?);
        Ok(Some(reason.as_str().to_owned()))
    };
    let all = u64::try_from(all.unwrap_or(0)).unwrap_or(0);
    Ok((items(&rows, limit, code)?, all))
}

async fn cancelled(window: &Range<DateTime<Utc>>, limit: usize) -> store::Result<Items> {
    let rows = store::sql(
        "SELECT t.id, t.title, (SELECT slug FROM projects WHERE id = t.project_id), t.status, t.ended_at
         FROM tasks t INDEXED BY tasks_ended WHERE t.parent_id IS NULL AND t.status = ?1 AND t.ended_at >= ?2 AND t.ended_at < ?3
         ORDER BY t.ended_at DESC, t.id DESC LIMIT ?4",
    )?
    .bind(TaskStatus::Cancelled.as_str())
    .bind(store::ts(window.start))
    .bind(store::ts(window.end))
    .bind(one_more(limit))
    .select()
    .await?;
    items(&rows, limit, |_| Ok(None))
}

/// The times between the steps of each merged pull request, as `task-insights` takes them: one that is missing or goes back is none.
/// A merge ends a task by the number of its pull request, so the link tells whether that was one of this repository: it
/// names the one that had the name when the task published.
async fn waits(
    repositories: &[ConnectedRepository],
    windows: [Window; 2],
) -> store::Result<[PullRequestWaits; 2]> {
    let repositories: Vec<_> = repositories
        .iter()
        .flat_map(|one| {
            one.names.iter().map(|name| {
                let link = format!("https://github.com/{}/pull/", name.name);
                let [from, until] = [name.from, name.until].map(|at| at.map(store::ts));
                (one.project, store::ts(one.since), link, from, until)
            })
        })
        .collect();
    let windows: Vec<_> = windows
        .iter()
        .map(|one| (store::ts(one.start), store::ts(one.end)))
        .collect();
    let rows = store::sql(
        "WITH own AS MATERIALIZED (
                  SELECT value ->> 0 AS id, value ->> 1 AS since, value ->> 2 AS link, value ->> 3 AS named, value ->> 4 AS unnamed
                  FROM json_each(?1)),
              spans AS (SELECT key AS at, value ->> 0 AS start, value ->> 1 AS until FROM json_each(?2)),
              merged AS (
                  SELECT w.at, unixepoch(p.published_at, 'subsec') AS published, unixepoch(p.pr_ready_at, 'subsec') AS ready,
                         unixepoch(p.pr_enqueued_at, 'subsec') AS enqueued, unixepoch(t.merged_at, 'subsec') AS merged
                  FROM spans w CROSS JOIN tasks t INDEXED BY tasks_group_merged
                       ON t.parent_id IS NULL AND t.merged_at >= w.start AND t.merged_at < w.until
                  CROSS JOIN own o ON o.id = t.project_id AND t.merged_at >= o.since
                  CROSS JOIN task_publications p ON p.task_id = t.id
                       AND instr(lower(p.pull_request ->> 'url'), lower(o.link)) = 1
                       AND (o.named IS NULL OR coalesce(p.published_at, p.pr_ready_at, p.pr_enqueued_at) >= o.named)
                       AND (o.unnamed IS NULL OR coalesce(p.published_at, p.pr_ready_at, p.pr_enqueued_at) < o.unnamed)
              )
         SELECT at, json_group_array(CAST(round((ready - published) * 1000) AS INTEGER)) FILTER (WHERE ready >= published),
                json_group_array(CAST(round((enqueued - ready) * 1000) AS INTEGER)) FILTER (WHERE enqueued >= ready),
                json_group_array(CAST(round((merged - enqueued) * 1000) AS INTEGER)) FILTER (WHERE merged >= enqueued)
         FROM merged GROUP BY at",
    )?
    .bind(json(&repositories)?)
    .bind(json(&windows)?)
    .select()
    .await?;
    let mut waits = [PullRequestWaits::default(); 2];
    for row in &rows {
        let median = |at| -> store::Result<Option<i64>> {
            let mut times: Vec<i64> = serde_json::from_str(&row.try_get::<String>(at)?)
                .map_err(|error| laravel::Error::msg(error.to_string()))?;
            times.sort_unstable();
            Ok(nearest_rank(&times, 50))
        };
        // A window is named by its place.
        waits[usize::from(row.try_get::<i64>(0)? == 1)] = PullRequestWaits {
            review: median(1)?,
            ready_to_enqueue: median(2)?,
            queue: median(3)?,
        };
    }
    Ok(waits)
}

fn json(value: &impl serde::Serialize) -> store::Result<String> {
    Ok(serde_json::to_string(value).map_err(|error| laravel::Error::msg(error.to_string()))?)
}

fn items(
    rows: &[Row],
    limit: usize,
    code: impl Fn(&Row) -> store::Result<Option<String>>,
) -> store::Result<Items> {
    let item = |row: &Row| {
        let id = row.try_get(0)?;
        Ok(Item {
            reference: Reference::Task(id),
            name: row.try_get(1)?,
            place: row.try_get(2)?,
            status: row.try_get(3)?,
            code: code(row)?,
            at: store::parse_time(&row.try_get::<String>(4)?)?,
            path: Some(format!("/api/v1/tasks/{id}")),
        })
    };
    Ok(Items {
        found: rows
            .iter()
            .take(limit)
            .map(item)
            .collect::<store::Result<_>>()?,
        more: rows.len() > limit,
    })
}
