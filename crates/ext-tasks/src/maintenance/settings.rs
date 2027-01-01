use futures::future::BoxFuture;
use laravel::db::default_connection;
use orbit_extension::{HostResult, Refusal, task_merge::TaskMergePolicy};
use serde_json::{Map, Value, json};

use crate::model::TaskMode;

pub(crate) const AUTO_MERGE: &str = "auto_merge";
pub(crate) const MAINTENANCE: &str = "maintenance";
/// The mode of the Project's new tasks.
pub(crate) const TASK_MODE: &str = "task_mode";
/// A Project without the setting has its tasks steered until someone finds them ready for autopilot.
const DEFAULT_MODE: TaskMode = TaskMode::Manual;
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

pub(crate) async fn auto_merge(project: i64) -> HostResult<bool> {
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
        .query("SELECT auto_merge, maintenance, task_mode FROM task_project_settings WHERE project_id = ?1")
        .bind(project)
        .select_one()
        .await
        .map_err(database_error)?;
    let (auto_merge, maintenance, task_mode) = match row {
        Some(row) => (
            row.try_get::<String>(0).map_err(database_error)?,
            row.try_get::<String>(1).map_err(database_error)?,
            row.try_get::<Option<String>>(2).map_err(database_error)?,
        ),
        None => (OFF.to_owned(), OFF.to_owned(), None),
    };
    Ok(Map::from_iter([
        (AUTO_MERGE.to_owned(), Value::String(auto_merge)),
        (MAINTENANCE.to_owned(), Value::String(maintenance)),
        (
            TASK_MODE.to_owned(),
            Value::String(task_mode.unwrap_or_else(|| DEFAULT_MODE.as_str().to_owned())),
        ),
    ]))
}

/// The mode of a new task of `project` that names none.
pub(crate) async fn task_mode(project: i64) -> HostResult<TaskMode> {
    default_connection()
        .map_err(database_error)?
        .query("SELECT task_mode FROM task_project_settings WHERE project_id = ?1")
        .bind(project)
        .scalar::<Option<String>>()
        .await
        .map_err(database_error)?
        .flatten()
        .map_or(Ok(DEFAULT_MODE), |mode| {
            mode.parse()
                .map_err(|error: String| database_error(laravel::Error::msg(error)))
        })
}

pub(crate) async fn update(project: i64, changes: &Map<String, Value>) -> HostResult<()> {
    let auto_merge = setting(changes, AUTO_MERGE)?;
    let maintenance = setting(changes, MAINTENANCE)?;
    let task_mode = mode_setting(changes)?;
    default_connection()
        .map_err(database_error)?
        .query(
            "INSERT INTO task_project_settings (project_id, auto_merge, maintenance, task_mode, updated_at)
             VALUES (?1, COALESCE(?2, ?4), COALESCE(?3, ?4), ?5, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
             ON CONFLICT (project_id) DO UPDATE SET
                auto_merge = COALESCE(?2, auto_merge),
                maintenance = COALESCE(?3, maintenance),
                task_mode = COALESCE(?5, task_mode),
                updated_at = excluded.updated_at",
        )
        .bind(project)
        .bind(auto_merge)
        .bind(maintenance)
        .bind(OFF)
        .bind(task_mode.map(TaskMode::as_str))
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

fn mode_setting(changes: &Map<String, Value>) -> HostResult<Option<TaskMode>> {
    let Some(value) = changes.get(TASK_MODE) else {
        return Ok(None);
    };
    match value.as_str().map(str::parse::<TaskMode>) {
        Some(Ok(mode)) => Ok(Some(mode)),
        _ => Err(
            Refusal::new(422, "validation.failed", "The request data is invalid.")
                .with_details(json!({TASK_MODE: ["Use manual or autopilot."]})),
        ),
    }
}

fn database_error(_: laravel::Error) -> Refusal {
    Refusal::new(
        500,
        "internal",
        "Could not access Project maintenance settings.",
    )
}
