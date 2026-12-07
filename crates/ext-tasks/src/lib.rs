//! The tasks extension (`tasks`, which needs `ai-router`): task and subtask records, the todo brief contract,
//! `needs_attention` and the `task_orchestration` Project setting.
//!
//! - Routes, relative to `/api/v1`: `GET /tasks` (`task:list`), `POST /tasks` (`task:create`), `GET /tasks/{task}`
//!   (`task:show`), `PATCH /tasks/{task}` (`task:update`) and `DELETE /tasks/{task}` (`task:destroy`).
//! - MCP tools: `task-list`, `task-create`, `task-show`, `task-update` and `task-destroy`, with the same JSON.
//! - Project setting: `task_orchestration`, shown by `project:show` and set with `project:update`.
//! - A Project with tasks that have not ended cannot be destroyed (`project.has_task_groups`); otherwise its task
//!   history goes with it.

mod brief;
mod deliverable;
mod model;
mod store;
mod tasks;

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use futures::future::BoxFuture;
use laravel::db::Migrations;
use laravel::routing::Router;
use orbit_extension::{Extension, Refusal, Registry, Tool, ToolResult};
use serde_json::{Map, Value, json};

pub use model::{AgentScope, AttentionReason, TaskOrchestration};

/// The switch slug.
pub const SLUG: &str = "tasks";

#[derive(Debug)]
struct Tasks;

impl Extension for Tasks {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Tasks: records with subtasks and deliverables, the todo brief contract, needs_attention and the task_orchestration Project setting."
    }

    fn dependencies(&self) -> &'static [&'static str] {
        &["ai-router"]
    }

    fn routes(&self, route: &mut Router) {
        route.get("/tasks", list_route);
        route.post("/tasks", create_route);
        route.get("/tasks/{task}", show_route);
        route.patch("/tasks/{task}", update_route);
        route.delete("/tasks/{task}", destroy_route);
    }

    fn tools(&self) -> Vec<Tool> {
        tools()
    }

    fn migrations(&self) -> Migrations {
        laravel::db::migrations!("database/migrations")
    }

    fn project_settings(&self) -> &'static [&'static str] {
        &[TaskOrchestration::NAME]
    }

    fn show_project_settings(
        &self,
        project: i64,
    ) -> BoxFuture<'_, Result<Map<String, Value>, Refusal>> {
        Box::pin(async move {
            let current = store::orchestration(project).await?;
            Ok(Map::from_iter([(
                TaskOrchestration::NAME.to_owned(),
                current.view(),
            )]))
        })
    }

    fn update_project_settings(
        &self,
        project: i64,
        changes: Map<String, Value>,
    ) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async move {
            if let Some(value) = changes.get(TaskOrchestration::NAME) {
                let next = store::orchestration(project).await?.changed(value)?;
                store::set_orchestration(project, next, Utc::now()).await?;
            }
            Ok(())
        })
    }

    fn destroying_project(&self, project: i64) -> BoxFuture<'_, Result<(), Refusal>> {
        Box::pin(async move {
            if store::open_tasks(project).await? > 0 {
                return Err(Refusal::conflict(
                    "project.has_task_groups",
                    "The Project still has tasks that have not ended. Cancel or complete them first.",
                ));
            }
            store::forget_project(project).await?;
            Ok(())
        })
    }
}

/// Adds the tasks extension to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(Tasks);
}

/// A Project's `task_orchestration`, the default when it has none of its own.
///
/// # Errors
///
/// A database failure.
pub async fn task_orchestration(project: i64) -> laravel::Result<TaskOrchestration> {
    store::orchestration(project).await
}

/// Marks a task as needing Nick, with why. A task that already needs attention takes the new reason and keeps the
/// time it first needed attention. Returns false when no task (not subtask) has this id.
///
/// # Errors
///
/// A database failure.
pub async fn flag_attention(
    task: i64,
    reason: AttentionReason,
    message: Option<&str>,
) -> laravel::Result<bool> {
    store::flag(task, reason, message, Utc::now()).await
}

/// Clears a task's `needs_attention`. Returns whether it needed attention.
///
/// # Errors
///
/// A database failure.
pub async fn clear_attention(task: i64) -> laravel::Result<bool> {
    store::clear(task, Utc::now()).await
}

// ---- HTTP ----

fn data(value: Value) -> Json<Value> {
    Json(Value::Object(Map::from_iter([("data".to_owned(), value)])))
}

fn rejected(message: String) -> Refusal {
    Refusal::validation(message)
}

async fn list_route(
    query: Result<Query<Map<String, Value>>, QueryRejection>,
) -> Result<Json<Value>, Refusal> {
    let Query(query) = query.map_err(|e| rejected(e.body_text()))?;
    Ok(Json(tasks::list(&tasks::ListArgs::parse(&query)?).await?))
}

async fn create_route(body: Result<Json<Value>, JsonRejection>) -> Result<Response, Refusal> {
    let Json(body) = body.map_err(|e| rejected(e.body_text()))?;
    Ok((StatusCode::CREATED, data(tasks::create(&body).await?)).into_response())
}

async fn show_route(Path(task): Path<String>) -> Result<Json<Value>, Refusal> {
    Ok(data(tasks::show(tasks::task_id(&json!(task))?).await?))
}

async fn update_route(
    Path(task): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Json<Value>, Refusal> {
    let Json(body) = body.map_err(|e| rejected(e.body_text()))?;
    Ok(data(
        tasks::update(tasks::task_id(&json!(task))?, &body).await?,
    ))
}

async fn destroy_route(Path(task): Path<String>) -> Result<Json<Value>, Refusal> {
    Ok(data(tasks::destroy(tasks::task_id(&json!(task))?).await?))
}

// ---- MCP ----

fn task_argument(arguments: &Value) -> Result<i64, Refusal> {
    tasks::task_id(&arguments["task"])
}

/// The tool arguments without `task`, as the request body.
fn body_without_task(arguments: &Value) -> Value {
    let mut body = arguments.as_object().cloned().unwrap_or_default();
    body.remove("task");
    Value::Object(body)
}

fn deliverables_schema() -> Value {
    json!({
        "type": "array",
        "description": "Typed deliverables. Each has id (lower-case words joined by -), type and description. file: path and change (created, modified or any). command: command, optional directory (default .), optional fails_on_base with paths (test files). review: confirmed by the reviewer.",
        "items": {"type": "object"},
    })
}

fn tools() -> Vec<Tool> {
    let task = json!({"type": "integer", "minimum": 1, "description": "The task or subtask id."});
    vec![
        Tool::new(
            "task-list",
            "List tasks (not subtasks), newest first, each with its Project, status, needs_attention and attention reason, own deliverables, subtasks, todo_readiness while in backlog, and times. Filters: project_id, status, needs_attention; limit (1-200, default 50) and cursor from meta.next_cursor.",
            json!({
                "type": "object",
                "properties": {
                    "project_id": {"type": "integer", "minimum": 1},
                    "status": {"type": "string", "enum": model::TaskStatus::ALL.iter().map(|s| s.as_str()).collect::<Vec<_>>()},
                    "needs_attention": {"type": "boolean"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": tasks::PAGE_MAX},
                    "cursor": {"type": "string"},
                },
            }),
            async |arguments| -> ToolResult {
                let args = arguments.as_object().cloned().unwrap_or_default();
                tasks::list(&tasks::ListArgs::parse(&args)?).await
            },
        )
        .read_only(),
        Tool::new(
            "task-create",
            "Create a task in backlog (default) or todo, with its own deliverables (preferred: one small task, one PR) or two or more subtasks, each with a **Slice:** section. Or append a subtask to a task with parent_id. Moving to todo needs **Problem:**, **Expected outcome:** and **Guardrails:** sections with list items, no <Owner: markers, and a command deliverable unless the brief has a **Proof:** section with a list item. A backlog task shows its todo_readiness.",
            json!({
                "type": "object",
                "properties": {
                    "project_id": {"type": "integer", "minimum": 1, "description": "The Project's id; required for a task."},
                    "parent_id": {"type": "integer", "minimum": 1, "description": "Append a subtask to this task."},
                    "title": {"type": "string", "maxLength": 160},
                    "brief": {"type": "string", "maxLength": 8000},
                    "status": {"type": "string", "enum": ["backlog", "todo"]},
                    "issue": {"type": "integer", "minimum": 1, "description": "The GitHub issue the task's pull request closes."},
                    "deliverables": deliverables_schema(),
                    "subtasks": {
                        "type": "array",
                        "maxItems": 50,
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {"type": "string", "maxLength": 160},
                                "brief": {"type": "string", "maxLength": 8000},
                                "deliverables": deliverables_schema(),
                            },
                            "required": ["title", "brief"],
                        },
                    },
                },
                "required": ["title", "brief"],
            }),
            async |arguments| -> ToolResult { Ok(json!({"data": tasks::create(&arguments).await?})) },
        ),
        Tool::new(
            "task-show",
            "Show one task with its Project, status, needs_attention and attention reason, own deliverables, subtasks, todo_readiness while in backlog, and times; or one subtask.",
            json!({"type": "object", "properties": {"task": task}, "required": ["task"]}),
            async |arguments| -> ToolResult {
                Ok(json!({"data": tasks::show(task_argument(&arguments)?).await?}))
            },
        )
        .read_only(),
        Tool::new(
            "task-update",
            "Change a task's title and brief (backlog only), status (backlog or todo; todo checks the todo brief contract) or own deliverables; or a subtask's title, brief, position and deliverables (backlog, or a todo subtask of a started task under the contract).",
            json!({
                "type": "object",
                "properties": {
                    "task": task,
                    "title": {"type": "string", "maxLength": 160},
                    "brief": {"type": "string", "maxLength": 8000},
                    "status": {"type": "string", "enum": ["backlog", "todo"]},
                    "position": {"type": "integer", "minimum": 1, "description": "A subtask's new position."},
                    "deliverables": deliverables_schema(),
                },
                "required": ["task"],
            }),
            async |arguments| -> ToolResult {
                let id = task_argument(&arguments)?;
                Ok(json!({"data": tasks::update(id, &body_without_task(&arguments)).await?}))
            },
        ),
        Tool::new(
            "task-destroy",
            "Delete a subtask while its task is in backlog; the later subtasks move up. Answers the deleted subtask.",
            json!({"type": "object", "properties": {"task": task}, "required": ["task"]}),
            async |arguments| -> ToolResult {
                Ok(json!({"data": tasks::destroy(task_argument(&arguments)?).await?}))
            },
        ),
    ]
}

#[cfg(test)]
mod tests {
    use laravel::Application;
    use laravel::config::{Env, database::ConnectionConfig};

    use super::*;

    /// An in-memory database with the extension's tables and the Project columns it reads.
    fn app() -> Application {
        let mut migrations = laravel::db::migrations!("database/test_migrations");
        migrations.add(Tasks.migrations());
        Application::configure()
            .replace_env(Env::from_iter([("APP_ENV", "testing".to_owned())]))
            .with_config(|config, _| {
                config
                    .database
                    .add_connection("tasks", ConnectionConfig::new("sqlite::memory:"));
                config.database.default = "tasks".into();
            })
            .with_migrations(migrations)
            .refresh_database()
            .create()
    }

    async fn task(parent: Option<(i64, i64)>) -> i64 {
        store::insert(
            &store::New {
                project_id: 1,
                parent,
                title: "t",
                brief: "b",
                status: "backlog",
                deliverables: None,
                issue: None,
                ready_at: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
    }

    #[laravel::test(app = app)]
    async fn attention_is_flagged_with_a_reason_and_cleared(_app: Application) {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        let id = task(None).await;
        let subtask = task(Some((id, 1))).await;

        assert!(
            flag_attention(id, AttentionReason::AgentQuestion, Some("Which table?"))
                .await
                .unwrap()
        );
        let first = store::get(id).await.unwrap().unwrap().attention.unwrap();
        assert_eq!(first.reason, "agent_question");
        assert_eq!(first.message.as_deref(), Some("Which table?"));

        // A new reason keeps the time the task first needed attention.
        assert!(
            flag_attention(id, AttentionReason::TurnFailed, None)
                .await
                .unwrap()
        );
        let second = store::get(id).await.unwrap().unwrap().attention.unwrap();
        assert_eq!(second.reason, "turn_failed");
        assert_eq!(second.message, None);
        assert_eq!(second.since, first.since);

        // Attention is the task's, never a subtask's.
        assert!(
            !flag_attention(subtask, AttentionReason::Approval, None)
                .await
                .unwrap()
        );
        assert!(clear_attention(id).await.unwrap());
        assert!(store::get(id).await.unwrap().unwrap().attention.is_none());
        assert!(!clear_attention(id).await.unwrap());
    }

    #[laravel::test(app = app)]
    async fn task_orchestration_defaults_and_stores(_app: Application) {
        laravel::db::default_connection()
            .unwrap()
            .query("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .statement()
            .await
            .unwrap();
        assert_eq!(
            task_orchestration(1).await.unwrap(),
            TaskOrchestration::default()
        );
        let per_group = TaskOrchestration {
            implementer_agent: AgentScope::PerTaskGroup,
            reviewer_agent: AgentScope::PerTaskGroup,
        };
        store::set_orchestration(1, Some(per_group), Utc::now())
            .await
            .unwrap();
        assert_eq!(task_orchestration(1).await.unwrap(), per_group);
        store::set_orchestration(1, None, Utc::now()).await.unwrap();
        assert_eq!(
            task_orchestration(1).await.unwrap(),
            TaskOrchestration::default()
        );
    }
}
