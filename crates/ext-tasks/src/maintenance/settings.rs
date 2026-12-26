use futures::future::BoxFuture;
use laravel::db::default_connection;
use orbit_extension::{HostResult, Refusal, task_merge::TaskMergePolicy};
use serde_json::{Map, Value, json};

pub(crate) const AUTO_MERGE: &str = "auto_merge";
pub(crate) const MAINTENANCE: &str = "maintenance";
const OFF: &str = "off";

/// The merge queue policy that admits a pull request: `auto_merge` and dependency groups.
pub(super) struct Policy;

impl TaskMergePolicy for Policy {
    fn auto_merge(&self, project: i64) -> BoxFuture<'_, HostResult<bool>> {
        Box::pin(auto_merge(project))
    }

    fn auto_merge_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>> {
        Box::pin(auto_merge_projects())
    }

    fn dependency_group(&self, project: i64, task: i64) -> BoxFuture<'_, HostResult<Vec<i64>>> {
        Box::pin(super::dependency::group(project, task))
    }

    fn register_dependency_group(
        &self,
        project: i64,
        tasks: Vec<i64>,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move { super::dependency::register(project, &tasks).await })
    }
}

pub(super) async fn auto_merge(project: i64) -> HostResult<bool> {
    let value = default_connection()
        .map_err(database_error)?
        .query("SELECT auto_merge FROM task_project_settings WHERE project_id = ?1")
        .bind(project)
        .scalar::<String>()
        .await
        .map_err(database_error)?;
    Ok(value.as_deref() == Some("on"))
}

pub(super) async fn auto_merge_projects() -> HostResult<Vec<i64>> {
    default_connection()
        .map_err(database_error)?
        .query("SELECT project_id FROM task_project_settings WHERE auto_merge = 'on' ORDER BY project_id")
        .select()
        .await
        .map_err(database_error)?
        .iter()
        .map(|row| row.try_get(0).map_err(database_error))
        .collect()
}

pub(super) async fn maintained_projects() -> HostResult<Vec<i64>> {
    default_connection()
        .map_err(database_error)?
        .query("SELECT project_id FROM task_project_settings WHERE maintenance = 'on' ORDER BY project_id")
        .select()
        .await
        .map_err(database_error)?
        .iter()
        .map(|row| row.try_get(0).map_err(database_error))
        .collect()
}

pub(crate) async fn show(project: i64) -> HostResult<Map<String, Value>> {
    let row = default_connection()
        .map_err(database_error)?
        .query("SELECT auto_merge, maintenance FROM task_project_settings WHERE project_id = ?1")
        .bind(project)
        .select_one()
        .await
        .map_err(database_error)?;
    let (auto_merge, maintenance) = match row {
        Some(row) => (
            row.try_get::<String>(0).map_err(database_error)?,
            row.try_get::<String>(1).map_err(database_error)?,
        ),
        None => (OFF.to_owned(), OFF.to_owned()),
    };
    Ok(Map::from_iter([
        (AUTO_MERGE.to_owned(), Value::String(auto_merge)),
        (MAINTENANCE.to_owned(), Value::String(maintenance)),
    ]))
}

pub(crate) async fn update(project: i64, changes: &Map<String, Value>) -> HostResult<()> {
    let auto_merge = setting(changes, AUTO_MERGE)?;
    let maintenance = setting(changes, MAINTENANCE)?;
    default_connection()
        .map_err(database_error)?
        .query(
            "INSERT INTO task_project_settings (project_id, auto_merge, maintenance, updated_at)
             VALUES (?1, COALESCE(?2, ?4), COALESCE(?3, ?4), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT (project_id) DO UPDATE SET
                auto_merge = COALESCE(?2, auto_merge),
                maintenance = COALESCE(?3, maintenance),
                updated_at = excluded.updated_at",
        )
        .bind(project)
        .bind(auto_merge)
        .bind(maintenance)
        .bind(OFF)
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

pub(crate) async fn remove(project: i64) -> HostResult<()> {
    default_connection()
        .map_err(database_error)?
        .query("DELETE FROM task_project_settings WHERE project_id = ?1")
        .bind(project)
        .statement()
        .await
        .map_err(database_error)?;
    Ok(())
}

fn setting(changes: &Map<String, Value>, key: &str) -> HostResult<Option<&'static str>> {
    match changes.get(key) {
        None => Ok(None),
        Some(value) => match value.as_str() {
            Some("on") => Ok(Some("on")),
            Some(OFF) => Ok(Some(OFF)),
            _ => Err(
                Refusal::new(422, "validation.failed", "The request data is invalid.")
                    .with_details(json!({key: ["Use on or off."]})),
            ),
        },
    }
}

fn database_error(_: laravel::Error) -> Refusal {
    Refusal::new(
        500,
        "internal",
        "Could not access Project maintenance settings.",
    )
}
