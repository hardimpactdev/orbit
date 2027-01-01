//! Hub-wide selection for the Conn thread that steers an unowned manual task.

use std::sync::Arc;

use chrono::Utc;
use orbit_extension::{Host, HostResult};
use serde_json::{Value, json};

use crate::{
    database_error as db, lifecycle,
    roles::Selection,
    store::{self, sql, ts},
    tasks,
    validation::Errors,
};

pub(crate) const UNCONFIGURED: &str = "tasks.orchestrator_unconfigured";
pub(crate) const UNAVAILABLE: &str = "tasks.orchestrator_unavailable";

pub(crate) struct Config {
    pub environment_id: String,
    pub selection: Selection,
    updated_at: String,
}

pub(crate) async fn config() -> HostResult<Option<Config>> {
    sql("SELECT environment_id, provider, model, effort, updated_at FROM task_orchestrator WHERE id = 1")?
        .select_one().await.map_err(db)?.map(|row| {
            Ok(Config {
                environment_id: row.try_get(0).map_err(db)?,
                selection: Selection::from_row(&row, 1)?,
                updated_at: row.try_get(4).map_err(db)?,
            })
        }).transpose()
}

pub(crate) async fn show() -> HostResult<Value> {
    let Some(config) = config().await? else {
        return Ok(Value::Null);
    };
    Ok(json!({
        "environment_id": config.environment_id,
        "provider_instance_id": config.selection.provider,
        "model": config.selection.model,
        "effort": config.selection.effort,
        "updated_at": store::parse_time(&config.updated_at)?,
    }))
}

/// Save the whole selection and release its waits atomically. A restart between commit and
/// the callback sees ordinary requested starts, even if the old wait was unconfigured.
pub(crate) async fn update(host: &dyn Host, body: &Value) -> HostResult<Value> {
    let map = body
        .as_object()
        .ok_or_else(|| crate::validation("Send a task orchestrator object."))?;
    let mut errors = Errors::default();
    let clear = map.get("environment_id").is_some_and(Value::is_null);
    for (field, value) in map {
        if !matches!(
            field.as_str(),
            "environment_id" | "provider_instance_id" | "model" | "effort"
        ) {
            errors.add(field, "is not an orchestrator field");
        } else if clear && !value.is_null() {
            errors.add(
                field,
                "must be null or omitted when clearing the orchestrator",
            );
        }
    }
    if clear {
        errors.finish()?;
        sql("DELETE FROM task_orchestrator")?
            .statement()
            .await
            .map_err(db)?;
    } else {
        let environment = errors.required_text(map, "", "environment_id", 200);
        let selection = Selection::read(map, "", &mut errors);
        let (Some(environment), Some(selection)) = (environment, selection) else {
            return Err(errors.refusal());
        };
        let id = environment.trim();
        if id.is_empty()
            || environment.chars().any(char::is_control)
            || !host.host_conn_environment_exists(id).await?
        {
            errors.add("environment_id", "must name a registered host Conn Server");
        }
        errors.finish()?;
        sql("INSERT INTO task_orchestrator (id, environment_id, provider, model, effort, updated_at)
             VALUES (1, ?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (id) DO UPDATE SET environment_id = excluded.environment_id, provider = excluded.provider,
                 model = excluded.model, effort = excluded.effort, updated_at = excluded.updated_at")?
            .bind(id).bind(selection.provider).bind(selection.model).bind(selection.effort).bind(ts(Utc::now()))
            .statement().await.map_err(db)?;
    }
    let ids = waiting(Parked::All).await?;
    for &id in &ids {
        store::clear_wait(id).await?;
        tasks::publish(tasks::UPDATED, id).await?;
    }
    if !ids.is_empty() {
        laravel::db::after_commit(move || async move {
            resume(ids)
                .await
                .map_err(|e| laravel::Error::msg(e.message))
        })
        .await
        .map_err(db)?;
    }
    show().await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Parked {
    Unavailable,
    All,
}

async fn waiting(scope: Parked) -> HostResult<Vec<i64>> {
    sql(
        "SELECT b.task_id FROM task_starts b JOIN tasks t ON t.id = b.task_id
         WHERE t.status = 'todo' AND b.start_requested_at IS NOT NULL AND b.instance_id IS NULL
           AND (b.waiting_code = ?1 OR (?2 AND b.waiting_code = ?3))
         ORDER BY t.ready_at, t.id",
    )?
    .bind(UNAVAILABLE)
    .bind(scope == Parked::All)
    .bind(UNCONFIGURED)
    .select()
    .await
    .map_err(db)?
    .iter()
    .map(|r| r.try_get(0).map_err(db))
    .collect()
}

async fn resume(ids: Vec<i64>) -> HostResult<()> {
    if !ids.is_empty() {
        let host: Arc<dyn Host> = laravel::resolve::<dyn Host>().await.map_err(db)?.into();
        lifecycle::spawn_counted(async move {
            for id in ids {
                lifecycle::resume_task(Arc::clone(&host), id, lifecycle::Claim::Wait).await;
            }
        })
        .await;
    }
    Ok(())
}

pub(crate) async fn retry_unavailable() -> HostResult<()> {
    resume(waiting(Parked::Unavailable).await?).await
}

pub(crate) async fn returned(environments: &[String]) -> HostResult<()> {
    if let Some(config) = config().await?
        && environments.contains(&config.environment_id)
    {
        retry_unavailable().await?;
    }
    Ok(())
}
