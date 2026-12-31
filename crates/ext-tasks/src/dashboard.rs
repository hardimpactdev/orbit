//! Tasks' part of the Hub's Dashboard read: the tasks that need a person, and the last ones that were cancelled.
//!
//! Both are named without their briefs, messages and results. Each read takes one row more than it shows, from an
//! index that it names: the planner would rather go through every top-level task and sort.

use std::ops::Range;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use laravel::db::Row;
use orbit_extension::{
    Host,
    insights::{Gap, Item, Items, Reference, TaskItemsSource},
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
