use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use laravel::db::Transaction;

/// `tasks.number`, a top-level task's permanent number within its Project, and `tasks.todo_since`, when it last entered
/// `todo`. `task_number_counters` holds the last number each Project gave out; it never goes down, so a deleted task's
/// number is not given again. A historical subtask keeps a null number and uses none up.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE tasks ADD COLUMN number INTEGER",
        "ALTER TABLE tasks ADD COLUMN todo_since TEXT",
        "CREATE TABLE task_number_counters (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            last_number INTEGER NOT NULL
        )",
        "CREATE UNIQUE INDEX tasks_number ON tasks (project_id, number)",
    ] {
        tx.query(statement).statement().await?;
    }
    backfill(tx).await
}

/// Numbers the existing top-level tasks of each Project in creation order, by ID where the times are equal, and starts
/// `todo_since` from `ready_at`.
pub(crate) async fn backfill(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let rows = tx
        .query("SELECT project_id, created_at, id FROM tasks WHERE parent_id IS NULL")
        .select()
        .await?;
    // The two stored formats do not sort together as text, so compare the instants.
    let mut tasks = rows
        .iter()
        .map(|row| {
            Ok((
                row.try_get::<i64>(0)?,
                instant(&row.try_get::<String>(1)?)?,
                row.try_get::<i64>(2)?,
            ))
        })
        .collect::<laravel::Result<Vec<_>>>()?;
    tasks.sort_unstable();
    let mut last = BTreeMap::<i64, i64>::new();
    for (project, _, task) in tasks {
        let number = last.entry(project).or_default();
        *number += 1;
        tx.query("UPDATE tasks SET number = ?2 WHERE id = ?1")
            .bind(task)
            .bind(*number)
            .statement()
            .await?;
    }
    for (project, number) in last {
        tx.query("INSERT INTO task_number_counters (project_id, last_number) VALUES (?1, ?2)")
            .bind(project)
            .bind(number)
            .statement()
            .await?;
    }
    tx.query("UPDATE tasks SET todo_since = ready_at")
        .statement()
        .await?;
    Ok(())
}

/// `2026-12-18 10:00:00.123+00:00`, or RFC 3339.
fn instant(text: &str) -> laravel::Result<DateTime<Utc>> {
    DateTime::parse_from_str(text, "%F %T%.f%:z")
        .or_else(|_| DateTime::parse_from_rfc3339(text))
        .map(|time| time.with_timezone(&Utc))
        .map_err(|error| laravel::Error::msg(format!("stored timestamp {text:?}: {error}")))
}
