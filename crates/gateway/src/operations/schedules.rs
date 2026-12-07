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

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Value, json};

use super::{Job, JobResult, db_err, require_online, send_action};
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

/// The environment of the Instances Omega creates: a Project schedule reaches an Instance when it names it.
pub const DEVELOPMENT: &str = "development";

/// Where a Schedule's command runs (Orbit's rule): the application folder for a Laravel source, else the workspace.
pub fn working_directory(i: &Instance, p: &Project) -> String {
    if p.kind.starts_with("laravel") {
        application(i, p)
    } else {
        WORKSPACE.to_owned()
    }
}

/// The Schedule as `schedule.create` and `schedule.install_instance_definitions` take it. Holds the command: a secret.
fn definition(s: &Schedule, working_directory: &str) -> Value {
    json!({
        "schedule_id": s.id,
        "working_directory": working_directory,
        "calendar": s.calendar,
        "command": s.command,
        "timeout_seconds": s.timeout_seconds,
        "desired": s.desired_timer_state,
    })
}

/// The code and step of an agent failure, `"<code>: <summary> (step <step>)"`. A failure without a `schedule.*` code
/// (the node did not answer) takes `fallback`, Orbit's code for the verb.
pub fn failure<'a>(error: &'a str, verb: &'a str, fallback: &'static str) -> (&'a str, &'a str) {
    let code = error
        .split_once(':')
        .map(|(c, _)| c)
        .filter(|c| c.starts_with("schedule.") && !c.contains(' '))
        .unwrap_or(fallback);
    let step = error
        .rfind("(step ")
        .and_then(|at| error[at + 6..].strip_suffix(')'))
        .unwrap_or(verb);
    (step, code)
}

enum Loaded {
    Instance(Box<Schedule>, Box<Instance>, Box<Project>),
    Node(Box<Schedule>, String),
}

impl Loaded {
    fn node(&self) -> &str {
        match self {
            Self::Instance(_, i, _) => &i.node,
            Self::Node(_, node) => node,
        }
    }

    fn schedule(&self) -> &Schedule {
        match self {
            Self::Instance(s, _, _) | Self::Node(s, _) => s,
        }
    }

    fn target_params(&self) -> Value {
        let s = self.schedule();
        match self {
            Self::Instance(_, i, _) => json!({"instance_id": i.id, "schedule_id": s.id}),
            Self::Node(_, _) => json!({"schedule_id": s.id}),
        }
    }
}

async fn load(id: &str) -> Result<Loaded, String> {
    let s = sdb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("schedule {id} was removed"))?;
    if let Some(iid) = s.instance_id {
        let i = idb::get(iid)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("instance {iid} was removed"))?;
        let p = pdb::get_project_by_id(i.project_id)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("project {} was removed", i.project_id))?;
        Ok(Loaded::Instance(Box::new(s), Box::new(i), Box::new(p)))
    } else if let Some(node) = s.node.clone() {
        Ok(Loaded::Node(Box::new(s), node))
    } else {
        Err(format!("schedule {id} has no target"))
    }
}

/// The job of a Schedule Operation `kind`, for a start or a resume after a Gateway restart.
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
        let loaded = load(&id).await?;
        let node = loaded.node().to_owned();
        require_online(&state, &node).await?;
        let params = match &loaded {
            Loaded::Instance(s, i, p) => {
                let mut params = definition(s, &working_directory(i, p));
                params["instance_id"] = json!(i.id);
                params
            }
            Loaded::Node(s, _) => {
                let dir = s.working_directory.as_deref().unwrap_or("/");
                let mut params = definition(s, dir);
                if let Some(user) = &s.user {
                    params["user"] = json!(user);
                }
                params
            }
        };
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
    let loaded = load(id).await?;
    require_online(state, loaded.node()).await?;
    send_action(state, loaded.node(), kind, loaded.target_params()).await
}

/// schedule.destroy: the node removes the Schedule's files, then the record goes. A run still active refuses
/// (`schedule.run_active`) and leaves the Schedule `failed`.
pub async fn destroy(state: AppState, id: String) -> JobResult {
    let res = async {
        let loaded = load(&id).await?;
        require_online(&state, loaded.node()).await?;
        let mut params = loaded.target_params();
        params["cascade"] = json!(false);
        send_action(&state, loaded.node(), action::SCHEDULE_DESTROY, params).await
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

/// Records the Instance's Schedules from the Project schedules that name `development`, each with its timer
/// `disabled` (Orbit's `captureSchedule`), and adopts the ones an earlier try of the same create recorded. A name the
/// Instance already holds for something else refuses `schedule.retry_conflict`.
pub async fn record_for_instance(i: &Instance, p: &Project) -> Result<Vec<Schedule>, String> {
    let definitions = sdb::list_project_schedules(p.id, None, 10_000)
        .await
        .map_err(db_err)?;
    for d in definitions
        .into_iter()
        .filter(|d| d.environments.iter().any(|e| e == DEVELOPMENT))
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
                return Err(format!(
                    "schedule.retry_conflict: Schedule {} already exists and cannot be adopted as a Project schedule copy",
                    d.name
                ));
            }
            None => Schedule {
                id: uuid::Uuid::new_v4().to_string(),
                instance_id: Some(i.id),
                node: None,
                project_schedule_id: Some(d.id),
                name: d.name,
                calendar: d.spec.calendar,
                command: d.spec.command,
                timeout_seconds: d.spec.timeout_seconds,
                desired_timer_state: desired::DISABLED.into(),
                status: status::PROVISIONING.into(),
                failed_step: None,
                error_code: None,
                working_directory: None,
                user: None,
                replaced_timer: None,
                created_at: now,
                updated_at: now,
                last_run: Default::default(),
            },
        };
        sdb::save(&s).await.map_err(db_err)?;
    }
    sdb::for_instance(i.id).await.map_err(db_err)
}

/// The `instance.create` hook: records the Instance's Schedules, then sends `schedule.install_instance_definitions` with
/// every one of them, also an empty list, so the agent removes the Schedules a copy brought from its seed. On success
/// they are `active`; on failure `failed` with the agent's code, and the create fails.
pub async fn install_for_instance(state: &AppState, i: &Instance, p: &Project) -> JobResult {
    let schedules = record_for_instance(i, p).await?;
    let dir = working_directory(i, p);
    let params = json!({
        "instance_id": i.id,
        "schedules": schedules.iter().map(|s| definition(s, &dir)).collect::<Vec<_>>(),
    });
    let res = send_action(
        state,
        &i.node,
        action::SCHEDULE_INSTALL_INSTANCE_DEFINITIONS,
        params,
    )
    .await;
    let (next, error) = match &res {
        Ok(_) => (status::ACTIVE, None),
        Err(e) => (
            status::FAILED,
            Some(failure(e, "install", "schedule.install_failed")),
        ),
    };
    for s in &schedules {
        sdb::set_state(&s.id, next, error, Utc::now())
            .await
            .map_err(db_err)?;
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schedules::{ProjectSchedule, ProjectScheduleSpec};

    #[test]
    fn failures_keep_the_agents_code_and_step() {
        assert_eq!(
            failure(
                "schedule.failed: a Schedule step failed in the container (step daemon-reload)",
                "create",
                "schedule.install_failed"
            ),
            ("daemon-reload", "schedule.failed")
        );
        assert_eq!(
            failure(
                "schedule.run_active: a run of the Schedule is still active",
                "destroy",
                "schedule.remove_failed"
            ),
            ("destroy", "schedule.run_active")
        );
        assert_eq!(
            failure("node n1 is offline", "run", "schedule.run_failed"),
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
        assert!(err.starts_with("schedule.retry_conflict:"), "{err}");
    }
}
