//! Project schedule routes (`project:schedule:*`): a Project's named Schedule specs, found by name. Each Instance
//! created for an environment an enabled Project schedule names gets one Schedule from it, its timer disabled.
//!
//! Rules follow Orbit's `ScheduleDefinitionRequest` and its actions: a name, one or two environments, and a spec
//! `{command, calendar, timeout_seconds}` that passes the Schedule rules. An update replaces all three and keeps the
//! optional `enabled` and `concurrency` it leaves out. `target_kind` is `command`, `operation`, `task` or `workflow` and
//! never changes.
//! `enable` and `disable` also set the timers of the Schedules already recorded from it, `run` starts each of them once,
//! and `runs` lists the history. Orbit allows only `production`; Orbit's Instances are development ones, so
//! `development` is allowed too, as for Project processes. The command is a secret: the spec is stored encrypted and a
//! list leaves the command out.
//!
//! An `operation` reaches no Instance and names no environment. Its spec is `{operation, calendar}`: the Hub starts that
//! native Operation itself ([`orbit_hub_schedules::scheduler`]), for a Project that may schedule it.
//!
//! A `task` names no environment either. Its spec is `{calendar, title, brief, objectives, runner, excluded_changes,
//! mode}`: the Hub's scheduler creates one autopilot task for each run. The Tasks extension owns the rules of those fields
//! and which Project may have tasks ([`TaskGroups::check_scheduled`]).
//!
//! A `workflow` names no environment either. Its spec is `{calendar, workflow, inputs, publish_branch, timeout_seconds}`.
//! The Hub only queues its runs: it does not know the workflow, and calls nothing that does. Its `inputs` are no place for
//! secrets, and a list or an MCP result redacts what looks like one.

use axum::{
    Json,
    extract::{Extension, Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_extension::task_groups::TaskGroups;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::find_project;
use crate::validation::schedule::{OnCalendar, check_spec};
use crate::{
    AppState,
    api::{ApiError, ApiResult, data, decode_cursor, encode_cursor, page, page_limit},
    db::{
        idempotency::is_valid_key,
        instances::default_branch,
        parse_time,
        projects::Project,
        schedules::{self as sdb, Concurrency, ProjectSchedule, ProjectScheduleSpec, TargetKind},
        ts,
    },
    validation::ToolCall,
};
use orbit_hub_core::operations::kinds::SCHEDULABLE;
use orbit_hub_schedules::{
    api::schedules::{RUN_ACTIVE, run_project_schedule, set_project_timers},
    scheduler::check_workflow,
};

const ENVIRONMENTS: [&str; 2] = ["production", "development"];
/// How long a `workflow` may take, in seconds, and how long unless its spec says so.
const WORKFLOW_TIMEOUTS: std::ops::RangeInclusive<i64> = 60..=86400;
const WORKFLOW_TIMEOUT: i64 = 1800;
/// The most bytes the `inputs` of a `workflow` may have as JSON.
const WORKFLOW_INPUTS_MAX: usize = 16 * 1024;

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.get(
        "project:schedule:list",
        "/projects/{project}/schedules",
        list,
    );
    route.post(
        "project:schedule:create",
        "/projects/{project}/schedules",
        create,
    );
    route.get(
        "project:schedule:show",
        "/projects/{project}/schedules/{schedule}",
        show,
    );
    route.put(
        "project:schedule:update",
        "/projects/{project}/schedules/{schedule}",
        update,
    );
    route.delete(
        "project:schedule:destroy",
        "/projects/{project}/schedules/{schedule}",
        destroy,
    );
    route.post(
        "project:schedule:enable",
        "/projects/{project}/schedules/{schedule}/enable",
        enable,
    );
    route.post(
        "project:schedule:disable",
        "/projects/{project}/schedules/{schedule}/disable",
        disable,
    );
    route.post(
        "project:schedule:run",
        "/projects/{project}/schedules/{schedule}/run",
        run,
    );
    route.get(
        "project:schedule:runs",
        "/projects/{project}/schedules/{schedule}/runs",
        runs,
    );
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    calendar: String,
    command: Option<String>,
    timeout_seconds: Option<i64>,
    operation: Option<String>,
    title: Option<Value>,
    brief: Option<Value>,
    objectives: Option<Value>,
    runner: Option<Value>,
    excluded_changes: Option<Value>,
    mode: Option<Value>,
    workflow: Option<String>,
    inputs: Option<Value>,
    publish_branch: Option<String>,
}

impl Spec {
    /// Whether it has a field that only a `workflow` has.
    fn names_workflow(&self) -> bool {
        self.workflow.is_some() || self.inputs.is_some() || self.publish_branch.is_some()
    }

    /// Takes the fields that only a `task` has.
    fn take_task(&mut self) -> Map<String, Value> {
        [
            ("title", self.title.take()),
            ("brief", self.brief.take()),
            ("objectives", self.objectives.take()),
            ("runner", self.runner.take()),
            ("excluded_changes", self.excluded_changes.take()),
            ("mode", self.mode.take()),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value?)))
        .collect()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    name: String,
    #[serde(default)]
    environments: Vec<String>,
    target_kind: Option<TargetKind>,
    enabled: Option<bool>,
    concurrency: Option<Concurrency>,
    spec: Spec,
}

/// The Project schedule as a list shows it: without the command, and without the long texts of a `task`.
fn list_view(d: &ProjectSchedule) -> Value {
    let mut listed = view(d, false);
    if let Some(spec) = listed["spec"].as_object_mut() {
        for long in ["brief", "objectives", "excluded_changes"] {
            spec.remove(long);
        }
    }
    listed
}

/// The Project schedule as the API shows it; `with_command: false` leaves the command out, and redacts what looks like a
/// credential in the `inputs` of a `workflow` (MCP results).
fn view(d: &ProjectSchedule, with_command: bool) -> Value {
    let mut spec = json!(d.spec);
    if !with_command && let Some(spec) = spec.as_object_mut() {
        spec.remove("command");
        if let Some(inputs) = spec.get_mut("inputs") {
            *inputs = orbit_hub_core::redact::sanitize(inputs);
        }
    }
    json!({
        "id": d.id,
        "project_id": d.project_id,
        "name": d.name,
        "environments": d.environments,
        "target_kind": d.target_kind,
        "enabled": d.enabled,
        "concurrency": d.concurrency,
        "next_run_at": d.runs.next_run_at,
        "last_run_at": d.runs.last_run_at,
        "last_run_status": d.runs.last_run_status,
        "spec": spec,
    })
}

/// Checks the body and answers the Project schedule it makes: a new one, or `stored` with its optional fields kept where
/// the body leaves them out.
async fn validate(
    b: Body,
    project: &Project,
    stored: Option<ProjectSchedule>,
) -> ApiResult<ProjectSchedule> {
    let kept = stored.as_ref().map(|d| d.target_kind);
    let target_kind = b.target_kind.or(kept).unwrap_or_default();
    if kept.is_some_and(|kept| kept != target_kind) {
        return Err(ApiError::validation(
            "target_kind",
            "cannot change; create another Project schedule",
        ));
    }
    if !crate::validation::schedule::valid_name(&b.name) {
        return Err(ApiError::validation(
            "name",
            "must be 1 to 63 lowercase letters or digits in hyphen-joined parts",
        ));
    }
    let spec = match target_kind {
        TargetKind::Command => {
            check_environments(&b.environments)?;
            command_spec(&b.name, b.spec)?
        }
        TargetKind::Operation | TargetKind::Task | TargetKind::Workflow
            if !b.environments.is_empty() =>
        {
            return Err(ApiError::validation(
                "environments",
                "must be left out: only a command runs in Instances",
            ));
        }
        TargetKind::Operation => operation_spec(b.spec)?,
        TargetKind::Task => task_spec(project.id, b.spec).await?,
        TargetKind::Workflow => workflow_spec(project, b.spec).await?,
    };
    Ok(match stored {
        Some(stored) => {
            let mut changed = ProjectSchedule {
                name: b.name,
                environments: b.environments,
                enabled: b.enabled.unwrap_or(stored.enabled),
                concurrency: b.concurrency.unwrap_or(stored.concurrency),
                spec,
                ..stored.clone()
            };
            // An edit that leaves the times alone does not skip one that is due now.
            if changed.enabled != stored.enabled
                || changed.spec.calendar() != stored.spec.calendar()
            {
                changed.runs.next_run_at = changed.next_run(Utc::now());
            }
            changed
        }
        None => {
            let mut created = ProjectSchedule {
                id: Uuid::new_v4().to_string(),
                project_id: project.id,
                name: b.name,
                environments: b.environments,
                target_kind,
                enabled: b.enabled.unwrap_or(true),
                concurrency: b.concurrency.unwrap_or_default(),
                spec,
                runs: Default::default(),
            };
            created.runs.next_run_at = created.next_run(Utc::now());
            created
        }
    })
}

fn check_environments(envs: &[String]) -> ApiResult<()> {
    if envs.is_empty() || envs.len() > 2 {
        return Err(ApiError::validation(
            "environments",
            "must be a list of 1 or 2 environments",
        ));
    }
    if envs.iter().any(|e| !ENVIRONMENTS.contains(&e.as_str())) {
        return Err(ApiError::validation(
            "environments",
            "each must be production or development",
        ));
    }
    if envs.len() == 2 && envs[0] == envs[1] {
        return Err(ApiError::validation(
            "environments",
            "must not repeat an environment",
        ));
    }
    Ok(())
}

fn command_spec(name: &str, mut spec: Spec) -> ApiResult<ProjectScheduleSpec> {
    let other = !spec.take_task().is_empty() || spec.names_workflow();
    let (Some(command), Some(timeout_seconds), None, false) =
        (spec.command, spec.timeout_seconds, spec.operation, other)
    else {
        return Err(ApiError::validation(
            "spec",
            "must hold command, calendar and timeout_seconds",
        ));
    };
    check_spec(name, &spec.calendar, &command, timeout_seconds)
        .map_err(|(_, m)| ApiError::validation("spec", m))?;
    Ok(ProjectScheduleSpec::Command {
        command,
        calendar: spec.calendar,
        timeout_seconds,
    })
}

/// The messages never repeat what was sent: a caller that mixed up the targets may have sent a command.
fn operation_spec(mut spec: Spec) -> ApiResult<ProjectScheduleSpec> {
    let other = !spec.take_task().is_empty() || spec.names_workflow();
    let (Some(operation), None, None, false) =
        (spec.operation, spec.command, spec.timeout_seconds, other)
    else {
        return Err(ApiError::validation(
            "spec",
            "must hold operation and calendar",
        ));
    };
    if !SCHEDULABLE.contains(&operation.as_str()) {
        return Err(ApiError::validation(
            "spec",
            format!("operation must be one of: {}", SCHEDULABLE.join(", ")),
        ));
    }
    check_calendar(&spec.calendar)?;
    Ok(ProjectScheduleSpec::Operation {
        operation,
        calendar: spec.calendar,
    })
}

/// A calendar the Hub evaluates itself.
fn check_calendar(calendar: &str) -> ApiResult<()> {
    match calendar.parse::<OnCalendar>() {
        Ok(_) => Ok(()),
        Err((_, m)) => Err(ApiError::validation("spec", m)),
    }
}

/// Refuses a Project that may not have tasks, too.
async fn task_spec(project: i64, mut spec: Spec) -> ApiResult<ProjectScheduleSpec> {
    let fields = spec.take_task();
    if spec.command.is_some()
        || spec.timeout_seconds.is_some()
        || spec.operation.is_some()
        || spec.names_workflow()
    {
        return Err(ApiError::validation(
            "spec",
            "must hold calendar, title, brief and objectives, and optionally runner, excluded_changes and mode",
        ));
    }
    check_calendar(&spec.calendar)?;
    let groups = laravel::resolve::<dyn TaskGroups>().await?;
    Ok(ProjectScheduleSpec::Task {
        calendar: spec.calendar,
        task: groups.check_scheduled(project, &fields).await?,
    })
}

/// A `workflow` slug: 1 to 128 letters, digits, `.`, `_` or `-`, with a letter or a digit first.
fn valid_workflow(name: &str) -> bool {
    name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The messages never repeat what was sent, as in [`operation_spec`].
async fn workflow_spec(project: &Project, mut spec: Spec) -> ApiResult<ProjectScheduleSpec> {
    let refused = |message: &str| ApiError::validation("spec", message);
    let task = spec.take_task();
    let (Some(workflow), None, None, true) =
        (spec.workflow, spec.command, spec.operation, task.is_empty())
    else {
        return Err(refused(
            "must hold calendar and workflow, and optionally inputs, publish_branch and timeout_seconds",
        ));
    };
    if !valid_workflow(&workflow) {
        return Err(refused(
            "workflow must have 1 to 128 characters from A-Z a-z 0-9 . _ -, with a letter or a digit first",
        ));
    }
    check_calendar(&spec.calendar)?;
    let timeout_seconds = spec.timeout_seconds.unwrap_or(WORKFLOW_TIMEOUT);
    if !WORKFLOW_TIMEOUTS.contains(&timeout_seconds) {
        return Err(refused("timeout_seconds must be from 60 to 86400"));
    }
    let inputs = match spec.inputs {
        None => None,
        Some(Value::Object(inputs)) => {
            if json!(inputs).to_string().len() > WORKFLOW_INPUTS_MAX {
                return Err(refused("inputs must have at most 16384 bytes"));
            }
            Some(inputs)
        }
        Some(_) => return Err(refused("inputs must be an object")),
    };
    if let Some(branch) = &spec.publish_branch {
        if !super::rules::valid_branch(branch) {
            return Err(refused("publish_branch is not a valid Git branch name"));
        }
        if default_branch(project).await?.as_ref() == Some(branch) {
            return Err(refused(
                "publish_branch must not be the Project's default branch",
            ));
        }
    }
    Ok(ProjectScheduleSpec::Workflow {
        workflow,
        calendar: spec.calendar,
        timeout_seconds,
        inputs,
        publish_branch: spec.publish_branch,
    })
}

/// Refuses an Operation or a workflow that this Project may not schedule.
async fn check_target(state: &AppState, d: &ProjectSchedule) -> ApiResult<()> {
    let operation = match &d.spec {
        ProjectScheduleSpec::Operation { operation, .. } => operation,
        ProjectScheduleSpec::Workflow { publish_branch, .. } => {
            return check_workflow(d.project_id, publish_branch.as_deref()).await;
        }
        ProjectScheduleSpec::Command { .. } | ProjectScheduleSpec::Task { .. } => return Ok(()),
    };
    match state.hooks.check_scheduled_operation {
        Some(check) => check(operation, d.project_id).await,
        None => Err(laravel::Error::msg("no Operation can be scheduled").into()),
    }
}

fn name_taken() -> ApiError {
    ApiError::conflict(
        "project_schedule.name_taken",
        "a Project schedule of this Project already uses this name",
    )
}

async fn find(project_id: i64, name: &str) -> ApiResult<ProjectSchedule> {
    sdb::get_project_schedule(project_id, name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("project schedule {name} not found")))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

/// Project schedules ordered by name, each as [`list_view`] shows it.
async fn list(
    Path(project): Path<String>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let p = find_project(&project).await?;
    let mut rows = sdb::list_project_schedules(p.id, after.as_deref(), limit + 1).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|d| encode_cursor(&d.name))
    } else {
        None
    };
    Ok(page(rows.iter().map(list_view).collect::<Vec<_>>(), next))
}

async fn show(
    Path((project, name)): Path<(String, String)>,
    tool: Option<Extension<ToolCall>>,
) -> ApiResult {
    let p = find_project(&project).await?;
    Ok(data(view(&find(p.id, &name).await?, tool.is_none())))
}

async fn create(
    state: Inject<AppState>,
    Path(project): Path<String>,
    tool: Option<Extension<ToolCall>>,
    body: Result<Json<Body>, JsonRejection>,
) -> ApiResult<Response> {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let Json(b) = body?;
        let d = validate(b, &p, None).await?;
        if sdb::get_project_schedule(p.id, &d.name).await?.is_some() {
            return Err(name_taken());
        }
        check_target(&state, &d).await?;
        sdb::save_project_schedule(&d, Utc::now()).await?;
        Ok((StatusCode::CREATED, data(view(&d, tool.is_none()))).into_response())
    })
    .await
}

/// Replaces the name, environments and spec, and the optional fields it names. Schedules already recorded from it keep
/// their values and their timers.
async fn update(
    state: Inject<AppState>,
    Path((project, name)): Path<(String, String)>,
    tool: Option<Extension<ToolCall>>,
    body: Result<Json<Body>, JsonRejection>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let stored = find(p.id, &name).await?;
        let Json(b) = body?;
        let d = validate(b, &p, Some(stored)).await?;
        if d.name != name && sdb::get_project_schedule(p.id, &d.name).await?.is_some() {
            return Err(name_taken());
        }
        check_target(&state, &d).await?;
        sdb::save_project_schedule(&d, Utc::now()).await?;
        Ok(data(view(&d, tool.is_none())))
    })
    .await
}

/// Refused while a run of it owns an Instance: the run goes with the Project schedule, and only the run leads to that
/// Instance.
async fn destroy(
    Path((project, name)): Path<(String, String)>,
    tool: Option<Extension<ToolCall>>,
) -> ApiResult {
    crate::api::transaction(async move || {
        let p = find_project(&project).await?;
        let d = find(p.id, &name).await?;
        if sdb::workflow::owns_instance(&d.id).await? {
            return Err(ApiError::conflict(
                RUN_ACTIVE,
                "a run of this Project schedule still has its Instance; complete the run first",
            ));
        }
        sdb::delete_project_schedule(&d.id).await?;
        Ok(data(view(&d, tool.is_none())))
    })
    .await
}

async fn enable(
    state: Inject<AppState>,
    Path((project, name)): Path<(String, String)>,
    tool: Option<Extension<ToolCall>>,
) -> ApiResult {
    set_enabled(&state, &project, &name, tool.is_none(), true).await
}

async fn disable(
    state: Inject<AppState>,
    Path((project, name)): Path<(String, String)>,
    tool: Option<Extension<ToolCall>>,
) -> ApiResult {
    set_enabled(&state, &project, &name, tool.is_none(), false).await
}

/// Stores the state first, so new Instances and releases follow it whatever becomes of the timers. Asked again for the
/// state it has, it goes over the timers again, which reaches those skipped before.
async fn set_enabled(
    state: &AppState,
    project: &str,
    name: &str,
    with_command: bool,
    enabled: bool,
) -> ApiResult {
    let d = crate::api::transaction(async || {
        let p = find_project(project).await?;
        let d = find(p.id, name).await?;
        let changed = d.enabled != enabled;
        let mut d = ProjectSchedule { enabled, ..d };
        let now = Utc::now();
        if changed {
            d.runs.next_run_at = d.next_run(now);
        }
        sdb::set_project_schedule_enabled(&d.id, enabled, d.runs.next_run_at, now).await?;
        Ok(d)
    })
    .await?;
    let mut answer = view(&d, with_command);
    answer["timers"] = json!(set_project_timers(state, &d.id, enabled).await?);
    Ok(data(answer))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunBody {
    idempotency_key: Option<String>,
}

/// Starts one run on each linked Instance that can take it, and names the others. Refuses when it reaches none. An
/// `operation`, a `task` or a `workflow` has one run.
async fn run(
    state: Inject<AppState>,
    Path((project, name)): Path<(String, String)>,
    body: Result<Option<Json<RunBody>>, JsonRejection>,
) -> ApiResult {
    let key = body?.and_then(|Json(b)| b.idempotency_key);
    if key.as_deref().is_some_and(|key| !is_valid_key(key)) {
        return Err(ApiError::validation(
            "idempotency_key",
            "must have 1 to 128 characters from A-Z a-z 0-9 . _ : -",
        ));
    }
    let p = find_project(&project).await?;
    let d = find(p.id, &name).await?;
    let started = run_project_schedule(&state, &d, key.as_deref()).await?;
    if started.runs.is_empty() {
        let mut message = format!("no Instance can run Project schedule {name} now");
        for target in &started.unavailable {
            let id = target.instance_id.unwrap_or_default();
            message.push_str(&format!("; instance {id}: {}", target.error_code));
        }
        return Err(ApiError::conflict("schedule.target_unavailable", message));
    }
    Ok(data(started))
}

/// The runs, newest first.
async fn runs(
    Path((project, name)): Path<(String, String)>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = match q.cursor.as_deref().map(decode_cursor).transpose()? {
        None => None,
        Some(c) => Some(
            c.split_once('\n')
                .and_then(|(at, id)| Some((parse_time(at).ok()?, id.to_owned())))
                .ok_or_else(|| ApiError::validation("cursor", "invalid cursor"))?,
        ),
    };
    let p = find_project(&project).await?;
    let d = find(p.id, &name).await?;
    let mut rows = sdb::list_project_schedule_runs(&d.id, after, limit + 1).await?;
    let next = if rows.len() > limit {
        rows.truncate(limit);
        rows.last()
            .map(|run| encode_cursor(&format!("{}\n{}", ts(run.created_at), run.id)))
    } else {
        None
    };
    Ok(page(rows, next))
}
