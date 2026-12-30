//! The task a Project schedule creates on each run: an ordinary autopilot task without subtasks, under the rules of a
//! `task:create` in `todo`. The Hub's scheduler owns the runs and calls this module through
//! [`orbit_extension::task_groups::TaskGroups`].
//!
//! Each task names its run in its source link, so a Hub that stopped between the two finds the task again. A run has at
//! most one task, and two runs never share a link.
//!
//! The run of a `workflow` may instead end in a task that repairs what it committed, in the Instance the run already has
//! ([`create_prepared`]).

use chrono::Utc;
use orbit_extension::{
    Host, HostResult, Refusal,
    task_groups::{PreparedInstance, ReadyTaskGroup, ScheduledTask, TaskEnd},
};
use orbit_hub_operations::task::TaskObjective;
use serde_json::{Map, Value, json};

use crate::{
    brief::draft,
    lifecycle,
    model::{TaskMode, TaskStatus},
    runner::{self, Runner},
    store::{self, sql},
    tasks::{self, BRIEF_MAX, NewTask, TITLE_MAX},
    validation::Errors,
};

fn source_link(run: &str) -> String {
    format!("orbit:schedule-run:{run}")
}

struct Parsed {
    title: String,
    brief: String,
    objectives: Vec<TaskObjective>,
    runner: Option<Runner>,
    excluded_changes: Vec<String>,
}

fn parse(fields: &Map<String, Value>) -> HostResult<Parsed> {
    let mut e = Errors::default();
    let title = e.required_text(fields, "", "title", TITLE_MAX);
    let brief = e.required_text(fields, "", "brief", BRIEF_MAX);
    let objectives = crate::objective::parse(&mut e, fields.get("objectives"));
    if !fields.contains_key("objectives") {
        e.add("objectives", "is required");
    }
    let excluded_changes = draft::excluded(&mut e, fields.get("excluded_changes"));
    if fields
        .get("mode")
        .is_some_and(|mode| mode != TaskMode::Autopilot.as_str())
    {
        e.add("mode", "must be autopilot");
    }
    let runner = runner::field(fields)?.and_then(runner::Change::runner);
    e.finish()?;
    let (Some(title), Some(brief), Some(objectives)) = (title, brief, objectives) else {
        unreachable!("every missing field added an error");
    };
    Ok(Parsed {
        title,
        brief,
        objectives,
        runner,
        excluded_changes,
    })
}

/// Everything that can be judged without a task: its shape, the Project, the todo brief contract and the runner it would
/// start on.
pub(crate) async fn check(project: i64, fields: &Map<String, Value>) -> HostResult<ScheduledTask> {
    let checked = async {
        let mut task = parse(fields)?;
        tasks::check_ready(project, &task.brief, &task.objectives).await?;
        if let Some(runner) = &mut task.runner {
            runner::check_override(project, runner).await?;
        }
        let host = laravel::resolve::<dyn Host>()
            .await
            .map_err(crate::database_error)?;
        lifecycle::admit_later(&*host, project, task.runner.as_ref()).await?;
        Ok(ScheduledTask {
            title: task.title,
            brief: task.brief,
            objectives: task.objectives.iter().map(|item| json!(item)).collect(),
            runner: task.runner.map(|runner| json!(runner)),
            excluded_changes: task.excluded_changes,
            mode: TaskMode::Autopilot.as_str().to_owned(),
        })
    };
    checked.await.map_err(redacted)
}

/// Creates and queues the task of `run` in the caller's transaction. The rules are judged again, because the Project can
/// have changed since the Project schedule was saved.
pub(crate) async fn create(project: i64, run: &str, task: &ScheduledTask) -> HostResult<i64> {
    let created = async {
        let Value::Object(fields) = json!(task) else {
            return Err(crate::validation("spec: is not a task"));
        };
        let Parsed {
            title,
            brief,
            objectives,
            mut runner,
            excluded_changes,
        } = parse(&fields)?;
        if let Some(runner) = &mut runner {
            runner::check_override(project, runner).await?;
        }
        let id = tasks::insert_task(NewTask {
            project_id: project,
            title,
            brief,
            status: TaskStatus::Todo,
            mode: TaskMode::Autopilot,
            issue: None,
            runner,
            objectives,
            blocked_by: Vec::new(),
            owner: None,
            approved_by: None,
        })
        .await?;
        let provenance = draft::Provenance {
            excluded_changes,
            source_link: Some(source_link(run)),
            ..draft::Provenance::default()
        };
        draft::record_provenance(id, &provenance, Utc::now()).await?;
        Ok(id)
    };
    created.await.map_err(redacted)
}

/// Creates the task that repairs the work of `run` in its own Instance, in the caller's transaction
/// ([`lifecycle::bind_prepared`]).
pub(crate) async fn create_prepared(
    project: i64,
    run: &str,
    draft: ReadyTaskGroup,
    prepared: &PreparedInstance,
) -> HostResult<i64> {
    let id = tasks::record_ready(project, draft).await?;
    let provenance = draft::Provenance {
        source_link: Some(source_link(run)),
        ..draft::Provenance::default()
    };
    draft::record_provenance(id, &provenance, Utc::now()).await?;
    lifecycle::bind_prepared(id, prepared).await?;
    tasks::publish(tasks::CREATED, id).await?;
    Ok(id)
}

/// The task [`create`] or [`create_prepared`] made for `run`.
pub(crate) async fn find(project: i64, run: &str) -> HostResult<Option<i64>> {
    Ok(sql(
        "SELECT t.id FROM task_provenance p JOIN tasks t ON t.id = p.task_id
         WHERE p.source_link = ?1 AND t.project_id = ?2 ORDER BY t.id LIMIT 1",
    )?
    .bind(source_link(run))
    .bind(project)
    .scalar()
    .await
    .map_err(store::Error::from)?)
}

/// Whether a task is bound to Instance `instance` or reserved `name`.
pub(crate) async fn names_instance(name: &str, instance: i64) -> HostResult<bool> {
    let named =
        sql("SELECT EXISTS (SELECT 1 FROM task_instances WHERE name = ?1 OR instance_id = ?2)")?
            .bind(name)
            .bind(instance)
            .scalar()
            .await
            .map_err(store::Error::from)?;
    Ok(named.unwrap_or(false))
}

/// How task `id` ended. Every other status, a historical one too, is open.
pub(crate) async fn ended(id: i64) -> HostResult<Option<TaskEnd>> {
    Ok(match store::get(id).await? {
        None => Some(TaskEnd::Deleted),
        Some(task) => match task.status.as_str() {
            "completed" => Some(TaskEnd::Completed),
            "failed" => Some(TaskEnd::Failed),
            "cancelled" => Some(TaskEnd::Cancelled),
            _ => None,
        },
    })
}

/// A refusal of a scheduled task can reach a run's history long after the request, so no text of it keeps a credential
/// that a field held.
fn redacted(refusal: Refusal) -> Refusal {
    fn clean(value: &mut Value) {
        match value {
            Value::String(text) => *text = orbit_redact::redact_credentials(text),
            Value::Array(items) => items.iter_mut().for_each(clean),
            Value::Object(fields) => fields.values_mut().for_each(clean),
            _ => {}
        }
    }
    let mut refusal = refusal;
    refusal.message = orbit_redact::redact_credentials(&refusal.message);
    if let Some(details) = &mut refusal.details {
        clean(details);
    }
    refusal
}

#[cfg(test)]
mod tests;
