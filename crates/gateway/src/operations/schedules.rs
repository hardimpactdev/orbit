//! The Schedule Operations and the Schedules an Instance gets at `instance.create`. Each sends the agent one
//! `schedule.*` action (`dev/schedules-contract.md`) and records what it answers:
//!
//! - `schedule.create`: installs the Schedule and sets its timer to its desired state; the Schedule becomes `active`, or
//!   `failed` with the agent's code.
//! - `schedule.enable` and `schedule.disable`: set the timer and record the new desired state.
//! - `schedule.run`: starts one run now.
//! - `schedule.destroy`: removes the Schedule's files, then the record goes; a failure leaves it `failed`.
//!
//! The command is a secret: it reaches the agent in the action's params only, never an Operation's input, result or
//! error.
//!
//! A production Instance's Schedule acts in its live release container (`"flavor": "production"`). Before its first
//! release there is none: a change is only recorded, and each release installs the Instance's Schedules
//! ([`release_definitions`]) with their timers disabled; the switch starts the enabled timers in the release that serves
//! and stops them in the one before (Orbit's handover).

use crate::operations::JobError;

use chrono::Utc;
use orbit_proto::{ScheduleDefinition, ScheduleTimerState, action};
use serde_json::{Value, json};

use super::{Job, JobResult, db_err, require_online, send_action, send_step};
use crate::{
    AppState,
    db::{
        instances::{self as idb, Instance},
        projects::{self as pdb, Project},
        schedules::{self as sdb, Schedule, desired, status},
    },
    operations::instances::{WORKSPACE, application},
};

pub const CREATE: &str = "schedule.create";
pub const ENABLE: &str = "schedule.enable";
pub const DISABLE: &str = "schedule.disable";
pub const RUN: &str = "schedule.run";
pub const DESTROY: &str = "schedule.destroy";
pub const INSTALL: &str = action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS;

/// Every kind that changes or runs a Schedule. Each records `instance_id` in its Operation input.
pub const ALL: [&str; 6] = [CREATE, ENABLE, DISABLE, RUN, DESTROY, INSTALL];

/// The environment of the Instances Omega creates: a Project schedule reaches an Instance when it names it.
pub const DEVELOPMENT: &str = "development";

/// The environment a production Instance's Project schedules name.
pub const PRODUCTION: &str = "production";

/// The agent's params for a Schedule of `i`, or `None` when `i` is a production Instance without a live release.
pub fn placed(i: &Instance, mut params: Value) -> Option<Value> {
    if !i.is_production() {
        return Some(params);
    }
    i.release_live.as_ref()?;
    params["flavor"] = json!("production");
    Some(params)
}

/// The answer of a change that waits for the Instance's first release.
fn pending() -> Value {
    json!({"release": "pending"})
}

/// Every Schedule of `i` that a release installs, as `schedule.install_instance_definitions` takes it. Holds the
/// commands: secrets.
pub async fn release_definitions(
    i: &Instance,
    p: &Project,
) -> Result<Vec<ScheduleDefinition>, JobError> {
    let dir = working_directory(i, p);
    sdb::for_instance(i.id)
        .await
        .map_err(db_err)?
        .iter()
        .filter(|s| s.status != status::REMOVING)
        .map(|s| definition(s, &dir))
        .collect()
}

/// Where a Schedule's command runs (Orbit's rule): the application folder for a Laravel source, else the workspace.
pub fn working_directory(i: &Instance, p: &Project) -> String {
    if p.kind.starts_with("laravel") {
        application(i, p)
    } else {
        WORKSPACE.to_owned()
    }
}

/// The Schedule as `schedule.create` and `schedule.install_instance_definitions` take it. Holds the command: a secret.
fn definition(s: &Schedule, working_directory: &str) -> Result<ScheduleDefinition, JobError> {
    let desired = match s.desired_timer_state.as_str() {
        desired::ENABLED => ScheduleTimerState::Enabled,
        desired::DISABLED => ScheduleTimerState::Disabled,
        _ => {
            return Err(JobError::coded(
                "schedule.invalid",
                "the desired timer state is invalid",
            ));
        }
    };
    let timeout_seconds = u32::try_from(s.timeout_seconds).map_err(|_| {
        JobError::coded(
            "schedule.timeout_invalid",
            "the Schedule timeout is invalid",
        )
    })?;
    Ok(ScheduleDefinition {
        schedule_id: s.id.clone(),
        working_directory: working_directory.to_owned(),
        calendar: s.calendar.clone(),
        command: s.command.clone(),
        timeout_seconds,
        desired,
    })
}

#[derive(serde::Serialize)]
struct CreateOrder {
    instance_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(flatten)]
    definition: ScheduleDefinition,
}

/// Uses the agent's Schedule code when present, or the verb's code for other failures.
pub(crate) fn failure<'a>(
    error: &'a JobError,
    verb: &'a str,
    fallback: &'static str,
) -> (&'a str, &'a str) {
    let code = error.code();
    let code = if code.starts_with("schedule.") {
        code
    } else {
        fallback
    };
    (error.phase().unwrap_or(verb), code)
}

pub fn key(id: &str) -> crate::locks::Key {
    crate::locks::Key::new(crate::locks::ResourceKind::Schedule, id)
}

async fn load(id: &str) -> Result<Schedule, String> {
    sdb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("schedule {id} was removed"))
}

async fn instance_of(s: &Schedule) -> Result<Option<Instance>, String> {
    let Some(id) = s.instance_id else {
        return Ok(None);
    };
    idb::get(id)
        .await
        .map_err(db_err)?
        .map(Some)
        .ok_or_else(|| format!("instance {id} was removed"))
}

fn place(
    s: &Schedule,
    i: Option<&Instance>,
    params: Value,
) -> Result<Option<(String, Value)>, String> {
    if let Some(i) = i {
        return Ok(placed(i, params).map(|p| (i.node.clone(), p)));
    }
    let node = s
        .node
        .clone()
        .ok_or_else(|| format!("schedule {} has no placement", s.id))?;
    Ok(Some((node, params)))
}

/// The in-flight job of a Schedule mutation started by an API request.
pub fn job(state: AppState, kind: &str, id: String) -> Option<Job> {
    Some(match kind {
        CREATE => Box::pin(create(state, id)),
        ENABLE => Box::pin(set_timer(state, id, true)),
        DISABLE => Box::pin(set_timer(state, id, false)),
        RUN => Box::pin(run(state, id)),
        DESTROY => Box::pin(destroy(state, id)),
        _ => return None,
    })
}

/// schedule.create: installs the Schedule with its full values; `active` on success, `failed` with the agent's code.
pub async fn create(state: AppState, id: String) -> JobResult {
    let res = async {
        let s = load(&id).await?;
        let i = instance_of(&s).await?;
        let directory = if let Some(i) = &i {
            let p = pdb::get_project_by_id(i.project_id)
                .await
                .map_err(db_err)?
                .ok_or_else(|| format!("project {} was removed", i.project_id))?;
            working_directory(i, &p)
        } else {
            s.working_directory
                .clone()
                .ok_or_else(|| format!("schedule {id} has no working directory"))?
        };
        let params = json!(CreateOrder {
            instance_id: s.instance_id,
            user: s.user.clone(),
            definition: definition(&s, &directory)?,
        });
        let Some((node, params)) = place(&s, i.as_ref(), params)? else {
            return Ok(pending());
        };
        require_online(&state, &node).await?;
        send_action(&state, &node, action::SCHEDULE_CREATE, params).await
    }
    .await;
    let (next, error) = match &res {
        Ok(_) => (status::ACTIVE, None),
        Err(e) => (
            status::FAILED,
            Some(failure(e, "create", "schedule.install_failed")),
        ),
    };
    sdb::set_state(&id, next, error, Utc::now())
        .await
        .map_err(db_err)?;
    res.map(|out| json!({"schedule_id": id, "timer": out}))
}

/// schedule.enable and schedule.disable: set the timer, then record the desired state. A failure keeps the Schedule
/// `active` with the agent's code.
pub async fn set_timer(state: AppState, id: String, enable: bool) -> JobResult {
    let (kind, verb, want) = if enable {
        (action::SCHEDULE_ENABLE, "enable", desired::ENABLED)
    } else {
        (action::SCHEDULE_DISABLE, "disable", desired::DISABLED)
    };
    let res = control(&state, &id, kind).await;
    match &res {
        Ok(_) => sdb::set_desired(&id, want, Utc::now()).await,
        Err(e) => {
            let error = failure(e, verb, "schedule.activation_failed");
            sdb::set_state(&id, status::ACTIVE, Some(error), Utc::now()).await
        }
    }
    .map_err(db_err)?;
    res.map(|out| json!({"schedule_id": id, "timer": out}))
}

/// schedule.run: starts one run now; it is not waited for.
pub async fn run(state: AppState, id: String) -> JobResult {
    let res = control(&state, &id, action::SCHEDULE_RUN).await;
    if let Err(e) = &res {
        let error = failure(e, "run", "schedule.run_failed");
        sdb::set_state(&id, status::ACTIVE, Some(error), Utc::now())
            .await
            .map_err(db_err)?;
    }
    res.map(|out| json!({"schedule_id": id, "run": out}))
}

async fn control(state: &AppState, id: &str, kind: &str) -> JobResult {
    let s = load(id).await?;
    let i = instance_of(&s).await?;
    let params = json!({"instance_id": s.instance_id, "schedule_id": s.id, "user": s.user});
    let Some((node, params)) = place(&s, i.as_ref(), params)? else {
        if kind == action::SCHEDULE_RUN {
            return Err(JobError::coded(
                "schedule.target_unavailable",
                format_args!("production Schedule {} has no live release yet", s.id),
            ));
        }
        return Ok(pending());
    };
    require_online(state, &node).await?;
    send_action(state, &node, kind, params).await
}

/// schedule.destroy: the node removes the Schedule's files, then the record goes. A run still active refuses
/// (`schedule.run_active`) and leaves the Schedule `failed`.
pub async fn destroy(state: AppState, id: String) -> JobResult {
    let res = async {
        let s = load(&id).await?;
        let i = instance_of(&s).await?;
        let params = json!({"instance_id": s.instance_id, "schedule_id": s.id, "user": s.user, "cascade": false});
        let Some((node, params)) = place(&s, i.as_ref(), params)? else {
            return Ok(json!({"removed": false, "release": "pending"}));
        };
        require_online(&state, &node).await?;
        send_action(&state, &node, action::SCHEDULE_DESTROY, params).await
    }
    .await;
    match &res {
        Ok(_) => sdb::delete(&id).await,
        Err(e) => {
            let error = failure(e, "destroy", "schedule.remove_failed");
            sdb::set_state(&id, status::FAILED, Some(error), Utc::now()).await
        }
    }
    .map_err(db_err)?;
    res.map(|out| json!({"schedule_id": id, "removed": out["removed"]}))
}

/// Records the Instance's Schedules from the Project schedules that name its environment (`development`, or
/// `production` for a production Instance), each with its timer `disabled` (Orbit's `captureSchedule`), and adopts the
/// ones an earlier try of the same create recorded. A name the Instance already holds for something else refuses
/// `schedule.retry_conflict`.
pub async fn record_for_instance(i: &Instance, p: &Project) -> Result<Vec<Schedule>, JobError> {
    let environment = if i.is_production() {
        PRODUCTION
    } else {
        DEVELOPMENT
    };
    let definitions = sdb::list_project_schedules(p.id, None, 10_000)
        .await
        .map_err(db_err)?;
    for d in definitions
        .into_iter()
        .filter(|d| d.environments.iter().any(|e| e == environment))
    {
        let now = Utc::now();
        let s = match sdb::by_name(i.id, &d.name).await.map_err(db_err)? {
            Some(s) if s.project_schedule_id.as_deref() == Some(d.id.as_str()) => Schedule {
                calendar: d.spec.calendar,
                command: d.spec.command,
                timeout_seconds: d.spec.timeout_seconds,
                updated_at: now,
                ..s
            },
            Some(_) => {
                return Err(JobError::coded(
                    "schedule.retry_conflict",
                    format_args!(
                        "Schedule {} already exists and cannot be adopted as a Project schedule copy",
                        d.name
                    ),
                ));
            }
            None => Schedule {
                id: uuid::Uuid::new_v4().to_string(),
                instance_id: Some(i.id),
                node: None,
                working_directory: None,
                user: None,
                project_schedule_id: Some(d.id),
                name: d.name,
                calendar: d.spec.calendar,
                command: d.spec.command,
                timeout_seconds: d.spec.timeout_seconds,
                desired_timer_state: desired::DISABLED.into(),
                status: status::PROVISIONING.into(),
                failed_step: None,
                error_code: None,
                created_at: now,
                updated_at: now,
                last_run: Default::default(),
            },
        };
        sdb::save(&s).await.map_err(db_err)?;
    }
    Ok(sdb::for_instance(i.id).await.map_err(db_err)?)
}

/// The `instance.clone` hook of a production Instance: records its Schedules, `active` with nothing on the node, since
/// it has no release yet; each release installs them.
pub async fn record_for_production(i: &Instance, p: &Project) -> Result<usize, JobError> {
    let schedules = record_for_instance(i, p).await?;
    for s in &schedules {
        sdb::set_state(&s.id, status::ACTIVE, None, Utc::now())
            .await
            .map_err(db_err)?;
    }
    Ok(schedules.len())
}

/// The `instance.create` hook: records the Instance's Schedules, then sends `schedule.install_instance_definitions` with
/// every one of them, also an empty list, so the agent removes the Schedules a copy brought from its seed. On success
/// they are `active`; on failure `failed` with the agent's code, and the create fails.
pub async fn install_for_instance(
    state: &AppState,
    i: &Instance,
    p: &Project,
    step: &str,
) -> JobResult {
    let (definitions, mut op) = crate::db::transaction(async |_| {
        // Keep definition capture and its Operation in the same commit.
        let schedules = record_for_instance(i, p)
            .await
            .map_err(|error| laravel::Error::new(409, error))?;
        let dir = working_directory(i, p);
        let definitions = schedules
            .iter()
            .map(|s| definition(s, &dir))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| laravel::Error::new(409, error))?;
        let op = super::record(
            &i.node,
            INSTALL,
            json!({
                "instance_id": i.id,
                "parent_operation_id": super::current_operation(),
            }),
        )
        .await?;
        Ok((definitions, op))
    })
    .await
    .map_err(|error| {
        error
            .downcast_ref::<JobError>()
            .cloned()
            .unwrap_or_else(|| db_err(error).into())
    })?;
    let params = json!({"instance_id": i.id, "schedules": definitions});
    // The durable instance.create owns the order id and cancellation of this step.
    let outcome = send_step(state, &i.node, INSTALL, step, params).await;
    let (next, error) = match &outcome {
        Ok(_) => (status::ACTIVE, None),
        Err(e) => (
            status::FAILED,
            Some(failure(e, "install", "schedule.install_failed")),
        ),
    };
    crate::db::transaction(async |_| {
        for definition in &definitions {
            sdb::set_state(&definition.schedule_id, next, error, Utc::now()).await?;
        }
        super::conclude(&mut op, outcome.clone());
        if let (crate::db::Status::Succeeded, Some(parent), Ok(result)) =
            (op.status, super::current_operation(), &outcome)
        {
            crate::db::put_operation_step(parent, step, result, Utc::now()).await?;
        }
        crate::db::finish_operation_in_tx(&op).await
    })
    .await
    .map_err(db_err)?;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schedules::{ProjectSchedule, ProjectScheduleSpec};

    #[test]
    fn failures_keep_the_agents_code_and_step() {
        assert_eq!(
            failure(
                &JobError::coded("schedule.failed", "a Schedule step failed in the container")
                    .with_step("daemon-reload"),
                "create",
                "schedule.install_failed"
            ),
            ("daemon-reload", "schedule.failed")
        );
        assert_eq!(
            failure(
                &JobError::coded(
                    "schedule.run_active",
                    "a run of the Schedule is still active"
                ),
                "destroy",
                "schedule.remove_failed"
            ),
            ("destroy", "schedule.run_active")
        );
        assert_eq!(
            failure(
                &JobError::from("node n1 is offline"),
                "run",
                "schedule.run_failed"
            ),
            ("run", "schedule.run_failed")
        );
    }

    fn definition_named(project_id: i64, name: &str, environments: &[&str]) -> ProjectSchedule {
        ProjectSchedule {
            id: uuid::Uuid::new_v4().to_string(),
            project_id,
            name: name.into(),
            environments: environments.iter().map(|e| (*e).to_owned()).collect(),
            spec: ProjectScheduleSpec {
                command: "php artisan schedule:run".into(),
                calendar: "minutely".into(),
                timeout_seconds: 60,
            },
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn an_instance_records_its_development_project_schedules_disabled() {
        let pid = crate::db::instances::tests::project("shop").await;
        let iid = crate::db::schedules::tests::instance(pid).await;
        let dev = definition_named(pid, "scheduler", &["development", "production"]);
        let prod = definition_named(pid, "report", &["production"]);
        sdb::save_project_schedule(&dev, Utc::now()).await.unwrap();
        sdb::save_project_schedule(&prod, Utc::now()).await.unwrap();
        let i = idb::get(iid).await.unwrap().unwrap();
        let p = pdb::get_project_by_id(pid).await.unwrap().unwrap();
        let recorded = record_for_instance(&i, &p).await.unwrap();
        assert_eq!(recorded.len(), 1);
        let s = &recorded[0];
        assert_eq!(s.name, "scheduler");
        assert_eq!(s.desired_timer_state, desired::DISABLED);
        assert_eq!(s.project_schedule_id.as_deref(), Some(dev.id.as_str()));
        assert_eq!(s.command, "php artisan schedule:run");
        // A resumed create adopts what it recorded before.
        let again = record_for_instance(&i, &p).await.unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].id, s.id);
        // A name the Instance holds for something else refuses.
        let mut other = s.clone();
        other.project_schedule_id = None;
        sdb::save(&other).await.unwrap();
        let err = record_for_instance(&i, &p).await.unwrap_err();
        assert!(
            err.message().starts_with("schedule.retry_conflict:"),
            "{err}"
        );
    }
}
