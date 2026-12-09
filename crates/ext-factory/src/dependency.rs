//! Records the declared order so another internal caller cannot enqueue a group member on its own.

use laravel::db::default_connection;
use orbit_extension::{HostResult, Refusal};

pub(super) fn invalid_group() -> Refusal {
    Refusal::conflict(
        "tasks.dependency_merge.invalid_group",
        "Supply the complete group of distinct tasks from one Project in dependency order.",
    )
}

fn database_error(_: laravel::Error) -> Refusal {
    Refusal::new(
        500,
        "internal",
        "Could not access task dependency merge groups.",
    )
}

pub(super) async fn contains(project: i64, task: i64) -> HostResult<bool> {
    Ok(default_connection()
        .map_err(database_error)?
        .query("SELECT 1 FROM factory_dependency_merges WHERE project_id = ?1 AND task_id = ?2")
        .bind(project)
        .bind(task)
        .scalar::<i64>()
        .await
        .map_err(database_error)?
        .is_some())
}

pub(super) async fn group(project: i64, task: i64) -> HostResult<Vec<i64>> {
    default_connection()
        .map_err(database_error)?
        .query(
            "SELECT task_id FROM factory_dependency_merges
             WHERE project_id = ?1 AND group_id = (
                 SELECT group_id FROM factory_dependency_merges WHERE project_id = ?1 AND task_id = ?2
             ) ORDER BY position",
        )
        .bind(project)
        .bind(task)
        .select()
        .await
        .map_err(database_error)?
        .iter()
        .map(|row| row.try_get(0).map_err(database_error))
        .collect()
}

pub(super) async fn register(project: i64, group: &[i64]) -> HostResult<()> {
    let first = *group.first().ok_or_else(invalid_group)?;
    let db = default_connection().map_err(database_error)?;
    db.transaction(async |tx| {
        let existing = tx
            .query(
                "SELECT task_id FROM factory_dependency_merges
             WHERE project_id = ?1 AND group_id = ?2 ORDER BY position",
            )
            .bind(project)
            .bind(first)
            .select()
            .await?
            .iter()
            .map(|row| row.try_get::<i64>(0))
            .collect::<laravel::Result<Vec<_>>>()?;
        if existing == group {
            return Ok(());
        }
        let invalid = || laravel::Error::new(409, invalid_group());
        if !existing.is_empty() {
            return Err(invalid());
        }
        for (task, position) in group.iter().zip(0_i64..) {
            if tx.query(
                "INSERT INTO factory_dependency_merges (project_id, task_id, group_id, position)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING RETURNING task_id",
            )
            .bind(project).bind(*task).bind(first).bind(position)
            .scalar::<i64>().await?.is_none() {
                return Err(invalid());
            }
        }
        Ok(())
    })
    .await
    .map_err(|error| {
        error
            .downcast_ref::<Refusal>()
            .cloned()
            .unwrap_or_else(|| database_error(error))
    })
}
