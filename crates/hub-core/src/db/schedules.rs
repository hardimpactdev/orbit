//! Schedules on Instances and a Project's Project schedules. A Schedule's command is a secret: it is stored encrypted,
//! and a Project schedule's spec, which holds the command, is too.

use crate::realtime::{self, Record};

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_extension::task_groups::{ScheduledTask, TaskEnd};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{
    Encrypted, Operation, Result, encrypt, instances, json, node_ids, opt_time, secret_map, sql,
    time, ts,
};
use crate::operations::kinds::schedules::RUN;
use crate::redact;
use crate::validation::schedule::OnCalendar;

/// A Schedule's lifecycle, as Orbit's `LifecycleStatus`: `provisioning` while its create runs, `active` once the timer
/// is installed, `failed` after a failed create or destroy, `removing` while its destroy runs.
pub mod status {
    pub const PROVISIONING: &str = "provisioning";
    pub const ACTIVE: &str = "active";
    pub const FAILED: &str = "failed";
    pub const REMOVING: &str = "removing";
}

/// A Schedule's desired timer state.
pub mod desired {
    pub const ENABLED: &str = "enabled";
    pub const DISABLED: &str = "disabled";
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Schedule {
    /// A lower-case UUID; it names the units in the container.
    pub id: String,
    pub instance_id: Option<i64>,
    pub node: Option<String>,
    pub working_directory: Option<String>,
    pub user: Option<String>,
    /// The Project schedule this Schedule was recorded from at `instance:create`.
    pub project_schedule_id: Option<String>,
    pub name: String,
    pub calendar: String,
    /// The shell command. A secret: never logged, and in Operation input only by reference.
    #[serde(skip)]
    pub command: String,
    pub timeout_seconds: i64,
    pub desired_timer_state: String,
    pub status: String,
    pub failed_step: Option<String>,
    pub error_code: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// The last run the node reported. [`save`] never writes it; [`record_run`] does.
    pub last_run: LastRun,
}

/// A Schedule's last ended run, as its node reported it (Orbit's `last_run_at` and `last_run_status`), with the exit
/// status and the timer's state after the run.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LastRun {
    pub last_run_at: Option<DateTime<Utc>>,
    /// `success` or `error` (Orbit's `ScheduleRunStatus`).
    pub last_run_status: Option<String>,
    /// The command's exit status; `None` when a signal or the timeout ended it.
    pub last_run_exit_code: Option<i64>,
    /// `enabled` when the timer was enabled and active after the run, else `disabled`.
    pub timer_state: Option<String>,
}

/// `SELECT <every column> FROM schedules <rest>`.
macro_rules! select {
    ($rest:literal) => {
        concat!(
            "SELECT id, instance_id, project_schedule_id, name, calendar, command, timeout_seconds, ",
            "desired_timer_state, status, failed_step, error_code, created_at, updated_at, ",
            "last_run_at, last_run_status, last_run_exit_code, timer_state, (SELECT name FROM nodes WHERE id = node), working_directory, user FROM schedules ",
            $rest
        )
    };
}

fn row(r: &Row) -> Result<Schedule> {
    Ok(Schedule {
        id: r.try_get(0)?,
        instance_id: r.try_get(1)?,
        project_schedule_id: r.try_get(2)?,
        name: r.try_get(3)?,
        calendar: r.try_get(4)?,
        command: r.try_get::<Encrypted<String>>(5)?.into_inner(),
        timeout_seconds: r.try_get(6)?,
        desired_timer_state: r.try_get(7)?,
        status: r.try_get(8)?,
        failed_step: r.try_get(9)?,
        error_code: r.try_get(10)?,
        created_at: time(r, 11)?,
        updated_at: time(r, 12)?,
        node: r.try_get(17)?,
        working_directory: r.try_get(18)?,
        user: r.try_get(19)?,
        last_run: LastRun {
            last_run_at: opt_time(r, 13)?,
            last_run_status: r.try_get(14)?,
            last_run_exit_code: r.try_get(15)?,
            timer_state: r.try_get(16)?,
        },
    })
}

pub async fn get(id: &str) -> Result<Option<Schedule>> {
    sql(select!("WHERE id = ?1"))?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(row)
        .transpose()
}

pub async fn by_name(instance_id: i64, name: &str) -> Result<Option<Schedule>> {
    sql(select!("WHERE instance_id = ?1 AND name = ?2"))?
        .bind(instance_id)
        .bind(name)
        .select_one()
        .await?
        .as_ref()
        .map(row)
        .transpose()
}

/// Looks up the name within the Node's own schedules.
pub async fn by_node_name(node: &str, name: &str) -> Result<Option<Schedule>> {
    sql(select!(
        "WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND name = ?2"
    ))?
    .bind(node)
    .bind(name)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// The Instance's Schedules by name.
pub async fn for_instance(instance_id: i64) -> Result<Vec<Schedule>> {
    sql(select!("WHERE instance_id = ?1 ORDER BY name"))?
        .bind(instance_id)
        .select()
        .await?
        .iter()
        .map(row)
        .collect()
}

#[derive(Debug, Default)]
pub struct Filter {
    pub instance_id: Option<i64>,
    pub node: Option<String>,
    pub target_type: Option<String>,
    /// Only Schedules after this `(name, id)` (the list cursor).
    pub after: Option<(String, String)>,
}

/// The Schedules that belong on an Instance of `environment`, by name: its own, and those recorded from a Project
/// schedule that is an enabled `command` and still names the environment.
pub async fn installable(instance_id: i64, environment: &str) -> Result<Vec<Schedule>> {
    sql(select!(
        "WHERE instance_id = ?1 AND status != 'removing' AND (project_schedule_id IS NULL OR project_schedule_id IN
            (SELECT p.id FROM project_schedules p WHERE p.enabled = 1 AND p.target_kind = 'command'
                AND EXISTS (SELECT 1 FROM json_each(p.environments) WHERE value = ?2)))
         ORDER BY name"
    ))?
    .bind(instance_id)
    .bind(environment)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// The Schedules recorded from Project schedule `id`, by Instance.
pub async fn for_project_schedule(id: &str) -> Result<Vec<Schedule>> {
    sql(select!(
        "WHERE project_schedule_id = ?1 ORDER BY instance_id"
    ))?
    .bind(id)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// Schedules ordered by name, then id, as Orbit lists them.
pub async fn list(f: &Filter, limit: usize) -> Result<Vec<Schedule>> {
    let (name, id) = f.after.clone().unzip();
    sql(select!(
        "WHERE (?1 IS NULL OR instance_id = ?1) AND (?2 IS NULL OR name > ?2 OR (name = ?2 AND id > ?3))
            AND (?5 IS NULL OR node = (SELECT id FROM nodes WHERE name = ?5))
            AND (?6 IS NULL OR (?6 = 'node' AND node IS NOT NULL) OR (?6 = 'instance' AND instance_id IS NOT NULL))
         ORDER BY name, id LIMIT ?4"
    ))?
    .bind(f.instance_id)
    .bind(name)
    .bind(id)
    .bind(limit as i64)
    .bind(&f.node)
    .bind(&f.target_type)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

/// Inserts the Schedule or replaces every column of the one with its id.
pub async fn save(s: &Schedule) -> Result<()> {
    let exists = sql("SELECT EXISTS (SELECT 1 FROM schedules WHERE id = ?1)")?
        .bind(&s.id)
        .scalar::<bool>()
        .await?
        .unwrap_or(false);
    sql(
        "INSERT INTO schedules (id, instance_id, project_schedule_id, name, calendar, command, timeout_seconds,
             desired_timer_state, status, failed_step, error_code, created_at, updated_at, node, working_directory, user)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, (SELECT id FROM nodes WHERE name = ?14), ?15, ?16)
         ON CONFLICT (id) DO UPDATE SET project_schedule_id = excluded.project_schedule_id, calendar = excluded.calendar,
             command = excluded.command, timeout_seconds = excluded.timeout_seconds,
             working_directory = excluded.working_directory, user = excluded.user,
             desired_timer_state = excluded.desired_timer_state, status = excluded.status,
             failed_step = excluded.failed_step, error_code = excluded.error_code, updated_at = excluded.updated_at",
    )?
    .bind(&s.id)
    .bind(s.instance_id)
    .bind(&s.project_schedule_id)
    .bind(&s.name)
    .bind(&s.calendar)
    .bind(&encrypt(s.command.clone()).await?)
    .bind(s.timeout_seconds)
    .bind(&s.desired_timer_state)
    .bind(&s.status)
    .bind(&s.failed_step)
    .bind(&s.error_code)
    .bind(ts(s.created_at))
    .bind(ts(s.updated_at))
    .bind(&s.node)
    .bind(&s.working_directory)
    .bind(&s.user)
    .statement()
    .await?;
    if exists {
        realtime::updated(Record::Schedule(&s.id)).await
    } else {
        realtime::created(Record::Schedule(&s.id)).await
    }
}

/// Sets the status and the failure, if any: `error` is `(failed_step, error_code)`.
pub async fn set_state(
    id: &str,
    status: &str,
    error: Option<(&str, &str)>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE schedules SET status = ?2, failed_step = ?3, error_code = ?4, updated_at = ?5 WHERE id = ?1")?
        .bind(id)
        .bind(status)
        .bind(error.map(|e| e.0))
        .bind(error.map(|e| e.1))
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Schedule(id)).await
}

pub async fn set_desired(id: &str, desired: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE schedules SET desired_timer_state = ?2, failed_step = NULL, error_code = NULL, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(desired)
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Schedule(id)).await
}

/// Records a run that ended at `run.last_run_at`, unless the Schedule is being removed or already holds that run or a
/// later one. Answers whether it recorded it.
pub async fn record_run(id: &str, run: &LastRun, now: DateTime<Utc>) -> Result<bool> {
    let at = run
        .last_run_at
        .ok_or_else(|| laravel::Error::msg("a recorded run has its end time"))?;
    let changed = sql(
        "UPDATE schedules SET last_run_at = ?2, last_run_status = ?3, last_run_exit_code = ?4, timer_state = COALESCE(?5, timer_state),
             updated_at = ?6
         WHERE id = ?1 AND status != 'removing' AND (last_run_at IS NULL OR julianday(last_run_at) < julianday(?2))",
    )?
    .bind(id)
    .bind(ts(at))
    .bind(&run.last_run_status)
    .bind(run.last_run_exit_code)
    .bind(&run.timer_state)
    .bind(ts(now))
    .update()
    .await?;
    if changed > 0 {
        realtime::updated(Record::Schedule(id)).await?;
    }
    Ok(changed > 0)
}

pub async fn delete(id: &str) -> Result<()> {
    crate::db::transaction(async |_| {
        realtime::deleted(Record::Schedule(id)).await?;
        sql("DELETE FROM schedules WHERE id = ?1")?
            .bind(id)
            .delete()
            .await?;
        Ok(())
    })
    .await
}

// ---- Project schedules ----

/// What a Project schedule starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    /// A shell command in each matching Instance, from a systemd timer.
    #[default]
    Command,
    Operation,
    Task,
    Workflow,
}

/// Whether a run may start while an earlier one of the same Project schedule goes on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Concurrency {
    #[default]
    Forbid,
    Allow,
}

/// A stored word of `T`, as serde names it.
fn word<T: DeserializeOwned>(r: &Row, i: usize) -> Result<T> {
    serde_json::from_value(Value::String(r.try_get(i)?))
        .map_err(|e| laravel::Error::msg(format!("stored word in column {i}: {e}")))
}

fn stored_word<T: Serialize>(value: T) -> String {
    match json!(value) {
        Value::String(word) => word,
        other => other.to_string(),
    }
}

/// A Project schedule: one Schedule each matching Instance gets when it is created.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSchedule {
    pub id: String,
    pub project_id: i64,
    pub name: String,
    pub environments: Vec<String>,
    pub target_kind: TargetKind,
    pub enabled: bool,
    pub concurrency: Concurrency,
    pub spec: ProjectScheduleSpec,
    /// When the Hub starts it next, never for a `command`, which systemd timers run, and how its last run ended.
    /// [`save_project_schedule`] writes only `next_run_at`.
    pub runs: ProjectScheduleRuns,
}

impl ProjectSchedule {
    /// The first time after `after` that the Hub starts it by its calendar; `None` while it is disabled, and for a
    /// target the Hub does not start itself.
    pub fn next_run(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match &self.spec {
            ProjectScheduleSpec::Operation { calendar, .. }
            | ProjectScheduleSpec::Task { calendar, .. }
            | ProjectScheduleSpec::Workflow { calendar, .. }
                if self.enabled =>
            {
                calendar
                    .parse::<OnCalendar>()
                    .ok()
                    .and_then(|calendar| calendar.next_after(after))
            }
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProjectScheduleRuns {
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_run_status: Option<String>,
}

/// What a Project schedule starts, and when. Stored encrypted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProjectScheduleSpec {
    Command {
        /// A secret.
        command: String,
        calendar: String,
        timeout_seconds: i64,
    },
    Operation {
        /// The kind, one of [`crate::operations::kinds::SCHEDULABLE`].
        operation: String,
        /// Evaluated by the Hub itself ([`OnCalendar`]).
        calendar: String,
    },
    Task {
        /// Evaluated by the Hub itself ([`OnCalendar`]).
        calendar: String,
        #[serde(flatten)]
        task: ScheduledTask,
    },
    Workflow {
        /// The name of the workflow. The Hub does not know what it does.
        workflow: String,
        /// Evaluated by the Hub itself ([`OnCalendar`]).
        calendar: String,
        /// How long a run waits for its workflow, and how long the workflow may then take.
        timeout_seconds: i64,
        /// What the workflow takes. No secrets.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inputs: Option<serde_json::Map<String, Value>>,
        /// The branch the workflow's result goes to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        publish_branch: Option<String>,
    },
}

impl ProjectScheduleSpec {
    pub fn calendar(&self) -> &str {
        match self {
            Self::Command { calendar, .. }
            | Self::Operation { calendar, .. }
            | Self::Task { calendar, .. }
            | Self::Workflow { calendar, .. } => calendar,
        }
    }

    fn from_map(m: serde_json::Map<String, Value>) -> Result<Self> {
        serde_json::from_value(Value::Object(m))
            .map_err(|_| laravel::Error::msg("a stored Project schedule spec is incomplete"))
    }
}

/// `SELECT <every column> FROM project_schedules <rest>`.
macro_rules! select_project_schedule {
    ($rest:literal) => {
        concat!(
            "SELECT id, project_id, name, environments, spec, target_kind, enabled, concurrency, ",
            "next_run_at, last_run_at, last_run_status FROM project_schedules ",
            $rest
        )
    };
}

/// The Mac that a stored spec asks for: its identity, so another one that takes its name is not asked instead.
pub(super) fn hinted(spec: &mut serde_json::Map<String, Value>) -> Option<&mut String> {
    match spec.get_mut("runner")?.get_mut("node")? {
        Value::String(node) => Some(node),
        _ => None,
    }
}

/// The schedules of `rows`, with the Mac each asks for as it is called now, or by its identity once it is gone.
async fn project_schedules_of(rows: &[Row]) -> Result<Vec<ProjectSchedule>> {
    let mut schedules = Vec::with_capacity(rows.len());
    for row in rows {
        let mut schedule = project_schedule_row(row)?;
        if let ProjectScheduleSpec::Task { task, .. } = &mut schedule.spec
            && let Some(Value::String(node)) = task
                .runner
                .as_mut()
                .and_then(|runner| runner.get_mut("node"))
            && let Ok(id) = node.parse()
            && let Some(name) = node_ids::name(id).await?
        {
            *node = name;
        }
        schedules.push(schedule);
    }
    Ok(schedules)
}

fn project_schedule_row(r: &Row) -> Result<ProjectSchedule> {
    Ok(ProjectSchedule {
        id: r.try_get(0)?,
        project_id: r.try_get(1)?,
        name: r.try_get(2)?,
        environments: json(r, 3)?,
        spec: ProjectScheduleSpec::from_map(secret_map(r, 4)?)?,
        target_kind: word(r, 5)?,
        enabled: r.try_get(6)?,
        concurrency: word(r, 7)?,
        runs: ProjectScheduleRuns {
            next_run_at: opt_time(r, 8)?,
            last_run_at: opt_time(r, 9)?,
            last_run_status: r.try_get(10)?,
        },
    })
}

pub async fn get_project_schedule(project_id: i64, name: &str) -> Result<Option<ProjectSchedule>> {
    let rows = sql(select_project_schedule!(
        "WHERE project_id = ?1 AND name = ?2"
    ))?
    .bind(project_id)
    .bind(name)
    .select()
    .await?;
    Ok(project_schedules_of(&rows).await?.pop())
}

/// The Project's schedules ordered by name, after `after`.
pub async fn list_project_schedules(
    project_id: i64,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<ProjectSchedule>> {
    let rows = sql(select_project_schedule!(
        "WHERE project_id = ?1 AND (?2 IS NULL OR name > ?2) ORDER BY name LIMIT ?3"
    ))?
    .bind(project_id)
    .bind(after)
    .bind(limit as i64)
    .select()
    .await?;
    project_schedules_of(&rows).await
}

pub async fn save_project_schedule(d: &ProjectSchedule, now: DateTime<Utc>) -> Result<()> {
    let mut spec = json!(d.spec);
    if let Some(node) = spec.as_object_mut().and_then(hinted) {
        // One that is gone was read by its identity, and stays that.
        let id = node_ids::locked(&[std::mem::take(node)]).await?.remove(0);
        *node = id.to_string();
    }
    sql("INSERT INTO project_schedules (id, project_id, name, environments, spec, target_kind, enabled, concurrency,
             next_run_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?10, ?9, ?9)
         ON CONFLICT (id) DO UPDATE SET name = excluded.name, environments = excluded.environments,
             spec = excluded.spec, target_kind = excluded.target_kind, enabled = excluded.enabled,
             concurrency = excluded.concurrency, next_run_at = excluded.next_run_at,
             updated_at = excluded.updated_at")?
    .bind(&d.id)
    .bind(d.project_id)
    .bind(&d.name)
    .bind(serde_json::to_string(&d.environments).expect("list of strings"))
    .bind(&encrypt(spec).await?)
    .bind(stored_word(d.target_kind))
    .bind(d.enabled)
    .bind(stored_word(d.concurrency))
    .bind(ts(now))
    .bind(d.runs.next_run_at.map(ts))
    .update()
    .await?;
    Ok(())
}

/// Stores the state, and with it when the Hub starts it next.
pub async fn set_project_schedule_enabled(
    id: &str,
    enabled: bool,
    next_run_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE project_schedules SET enabled = ?2, next_run_at = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(enabled)
        .bind(next_run_at.map(ts))
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn project_schedule_by_id(id: &str) -> Result<Option<ProjectSchedule>> {
    let rows = sql(select_project_schedule!("WHERE id = ?1"))?
        .bind(id)
        .select()
        .await?;
    Ok(project_schedules_of(&rows).await?.pop())
}

/// The Project schedules the Hub has to start by `now`, longest due first. Never a `command`: its systemd timers are the
/// only thing that starts it.
pub async fn due_project_schedules(now: DateTime<Utc>) -> Result<Vec<String>> {
    sql(
        "SELECT id FROM project_schedules
         WHERE enabled = 1 AND target_kind != 'command' AND next_run_at IS NOT NULL AND next_run_at <= ?1
         ORDER BY next_run_at, id",
    )?
    .bind(ts(now))
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

/// Moves Project schedule `id` on from the calendar time `slot`. Answers `false` when it no longer waits for `slot`.
pub async fn advance_project_schedule(
    id: &str,
    slot: DateTime<Utc>,
    next: Option<DateTime<Utc>>,
) -> Result<bool> {
    let advanced = sql("UPDATE project_schedules SET next_run_at = ?3
         WHERE id = ?1 AND next_run_at = ?2 AND enabled = 1 AND target_kind != 'command'")?
    .bind(id)
    .bind(ts(slot))
    .bind(next.map(ts))
    .update()
    .await?;
    Ok(advanced > 0)
}

/// Whether Project schedule `id` is enabled; `None` when it is gone.
pub async fn project_schedule_enabled(id: &str) -> Result<Option<bool>> {
    sql("SELECT enabled FROM project_schedules WHERE id = ?1")?
        .bind(id)
        .scalar()
        .await
}

pub async fn delete_project_schedule(id: &str) -> Result<()> {
    sql("DELETE FROM project_schedules WHERE id = ?1")?
        .bind(id)
        .delete()
        .await?;
    Ok(())
}

// ---- Project schedule runs ----

/// What started a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    /// The calendar.
    Scheduled,
    /// A request.
    Manual,
}

/// How a run ended, or `skipped` when it never started. A run that an Operation carries has the status of that Operation
/// ([`super::Status`]), so it is `queued` or `running` first and may end `cancelled`. The run of a `task` is `running`
/// while its task is open, that of a `workflow` from its claim until its Instance is gone ([`workflow::Phase`]).
pub mod run_status {
    pub const QUEUED: &str = "queued";
    pub const SUCCEEDED: &str = "succeeded";
    pub const FAILED: &str = "failed";
    pub const SKIPPED: &str = "skipped";
}

/// The most characters a run's `summary` or `error` keeps.
pub const RUN_TEXT_MAX: usize = 500;

/// One run of a Project schedule, with links to what it started. A run the Hub starts has no `schedule_id`; a `command`
/// has one run per Instance's Schedule.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProjectScheduleRun {
    pub id: String,
    pub project_schedule_id: String,
    pub trigger: RunTrigger,
    /// The calendar time a Hub-started run is for.
    pub scheduled_for: Option<DateTime<Utc>>,
    pub idempotency_key: Option<String>,
    pub status: String,
    /// What happened, and why it failed: redacted and at most [`RUN_TEXT_MAX`] characters ([`run_text`]).
    pub summary: Option<String>,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub schedule_id: Option<String>,
    pub operation_id: Option<String>,
    pub task_id: Option<i64>,
    pub workflow_run_id: Option<String>,
    /// When it was requested; for a run a node reported, when it started. The history is ordered by it.
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Only for the run of a `workflow`.
    #[serde(flatten)]
    pub workflow: Option<WorkflowRun>,
}

/// `SELECT <every column> FROM project_schedule_runs <rest>`.
macro_rules! select_run {
    ($rest:literal) => {
        concat!(
            "SELECT id, project_schedule_id, trigger, scheduled_for, idempotency_key, status, error_code, ",
            "schedule_id, operation_id, task_id, workflow_run_id, created_at, started_at, finished_at, summary, ",
            "error, lifecycle_phase, outcome, instance_name, instance_id, base_commit, publish_branch, ",
            "queue_expires_at, timeout_at, head_commit, publish_state, publish_attempts, publish_next_retry_at, ",
            "pr_number, pr_url FROM project_schedule_runs ",
            $rest
        )
    };
}

pub mod workflow;
pub use workflow::WorkflowRun;

fn run_row(r: &Row) -> Result<ProjectScheduleRun> {
    Ok(ProjectScheduleRun {
        id: r.try_get(0)?,
        project_schedule_id: r.try_get(1)?,
        trigger: word(r, 2)?,
        scheduled_for: opt_time(r, 3)?,
        idempotency_key: r.try_get(4)?,
        status: r.try_get(5)?,
        error_code: r.try_get(6)?,
        schedule_id: r.try_get(7)?,
        operation_id: r.try_get(8)?,
        task_id: r.try_get(9)?,
        workflow_run_id: r.try_get(10)?,
        created_at: time(r, 11)?,
        started_at: opt_time(r, 12)?,
        finished_at: opt_time(r, 13)?,
        summary: r.try_get(14)?,
        error: r.try_get(15)?,
        workflow: WorkflowRun::from_row(r, 16)?,
    })
}

/// Records a new run. Answers `false`, and records nothing, when the run is already there: the same calendar time of a
/// Hub-started run, the same key for the same Schedule, or the same start of a Schedule's timer run.
pub async fn insert_project_schedule_run(run: &ProjectScheduleRun) -> Result<bool> {
    let workflow = run.workflow.as_ref();
    let inserted = sql(
        "INSERT INTO project_schedule_runs (id, project_schedule_id, trigger, scheduled_for, idempotency_key, status,
             error_code, schedule_id, operation_id, task_id, workflow_run_id, created_at, started_at, finished_at,
             summary, error, lifecycle_phase, publish_branch, queue_expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
         ON CONFLICT DO NOTHING",
    )?
    .bind(&run.id)
    .bind(&run.project_schedule_id)
    .bind(stored_word(run.trigger))
    .bind(run.scheduled_for.map(ts))
    .bind(&run.idempotency_key)
    .bind(&run.status)
    .bind(&run.error_code)
    .bind(&run.schedule_id)
    .bind(&run.operation_id)
    .bind(run.task_id)
    .bind(&run.workflow_run_id)
    .bind(ts(run.created_at))
    .bind(run.started_at.map(ts))
    .bind(run.finished_at.map(ts))
    .bind(&run.summary)
    .bind(&run.error)
    .bind(workflow.map(|w| stored_word(w.lifecycle_phase)))
    .bind(workflow.and_then(|w| w.publish_branch.as_deref()))
    .bind(workflow.and_then(|w| w.queue_expires_at).map(ts))
    .update()
    .await?;
    Ok(inserted > 0)
}

/// The runs of Project schedule `id`, newest first, from the one after `after`, a run's `(created_at, id)`.
pub async fn list_project_schedule_runs(
    id: &str,
    after: Option<(DateTime<Utc>, String)>,
    limit: usize,
) -> Result<Vec<ProjectScheduleRun>> {
    let (at, after) = after.unzip();
    sql(select_run!(
        "WHERE project_schedule_id = ?1 AND (?2 IS NULL OR (created_at, id) < (?2, ?3))
         ORDER BY created_at DESC, id DESC LIMIT ?4"
    ))?
    .bind(id)
    .bind(at.map(ts))
    .bind(after)
    .bind(limit as i64)
    .select()
    .await?
    .iter()
    .map(run_row)
    .collect()
}

/// The runs a request with `key` recorded for Project schedule `id`, one per Schedule.
pub async fn project_schedule_runs_for_key(id: &str, key: &str) -> Result<Vec<ProjectScheduleRun>> {
    sql(select_run!(
        "WHERE project_schedule_id = ?1 AND idempotency_key = ?2 ORDER BY created_at, id"
    ))?
    .bind(id)
    .bind(key)
    .select()
    .await?
    .iter()
    .map(run_row)
    .collect()
}

/// The run by hand of Schedule `schedule_id` that has not ended.
pub async fn open_manual_run(schedule_id: &str) -> Result<Option<ProjectScheduleRun>> {
    sql(select_run!(
        "WHERE schedule_id = ?1 AND trigger = 'manual' AND status IN ('queued', 'running')
         ORDER BY created_at DESC LIMIT 1"
    ))?
    .bind(schedule_id)
    .select_one()
    .await?
    .as_ref()
    .map(run_row)
    .transpose()
}

/// The newest run the Hub itself started for Project schedule `id` that has not ended.
pub async fn open_hub_run(id: &str) -> Result<Option<ProjectScheduleRun>> {
    sql(select_run!(
        "WHERE project_schedule_id = ?1 AND schedule_id IS NULL AND status IN ('queued', 'running')
         ORDER BY created_at DESC, id DESC LIMIT 1"
    ))?
    .bind(id)
    .select_one()
    .await?
    .as_ref()
    .map(run_row)
    .transpose()
}

/// Every run the Hub itself starts, of any Project schedule but a `command`, that has not ended, oldest first.
pub async fn open_hub_runs() -> Result<Vec<ProjectScheduleRun>> {
    sql(select_run!(
        "WHERE status IN ('queued', 'running')
             AND project_schedule_id IN (SELECT id FROM project_schedules WHERE target_kind != 'command')
         ORDER BY created_at, id"
    ))?
    .select()
    .await?
    .iter()
    .map(run_row)
    .collect()
}

pub async fn get_project_schedule_run(id: &str) -> Result<Option<ProjectScheduleRun>> {
    sql(select_run!("WHERE id = ?1"))?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(run_row)
        .transpose()
}

/// The Operation of `kind` that names run `id` in its input ([`RUN_INPUT`]).
pub async fn operation_of_run(id: &str, kind: &str) -> Result<Option<Operation>> {
    let operation: Option<String> = sql(
        "SELECT id FROM operations WHERE kind = ?1 AND json_extract(params, '$.schedule_run_id') = ?2
         ORDER BY rowid LIMIT 1",
    )?
    .bind(kind)
    .bind(id)
    .scalar()
    .await?;
    match operation.and_then(|id| id.parse().ok()) {
        Some(id) => super::get_operation(id).await,
        None => Ok(None),
    }
}

/// The Operation input field that names the run the Operation carries.
pub const RUN_INPUT: &str = "schedule_run_id";

/// Links queued run `id` to the Operation that carries it, in the transaction that records `op`. Answers `false` when the
/// run started or ended before, so its caller starts nothing twice.
pub async fn link_operation_run(id: &str, op: &Operation) -> Result<bool> {
    let queued = op.status == super::Status::Queued;
    let linked = sql(
        "UPDATE project_schedule_runs SET operation_id = ?2, status = ?3, started_at = ?4
         WHERE id = ?1 AND status = 'queued' AND operation_id IS NULL",
    )?
    .bind(id)
    .bind(op.id.to_string())
    .bind(if queued { "queued" } else { "running" })
    .bind((!queued).then(|| ts(op.created_at)))
    .update()
    .await?;
    Ok(linked > 0)
}

/// Ends open `run`, as it was read, without the outcome of an Operation or a task: `skipped` beside the
/// Operation `active`, or `failed`. Does nothing when the run moved on.
pub async fn close_run(
    run: &ProjectScheduleRun,
    closing: Closing<'_>,
    now: DateTime<Utc>,
) -> Result<()> {
    let (status, active, code, summary, error) = match closing {
        Closing::Skipped {
            active,
            code,
            summary,
        } => (run_status::SKIPPED, active, code, summary, None),
        Closing::Failed {
            code,
            summary,
            error,
        } => (
            run_status::FAILED,
            None,
            code,
            summary,
            Some(run_text(None, error).await?),
        ),
    };
    let closed = sql(
        "UPDATE project_schedule_runs
         SET status = ?3, operation_id = COALESCE(?4, operation_id), error_code = ?5, summary = ?6, error = ?7,
             finished_at = ?8,
             lifecycle_phase = CASE WHEN lifecycle_phase IS NULL THEN NULL ELSE 'terminal' END
         WHERE id = ?1 AND status IN ('queued', 'running') AND operation_id IS ?2 AND task_id IS ?9
             AND (lifecycle_phase IS NULL OR lifecycle_phase IN ('queued', 'handed_off'))
         RETURNING started_at",
    )?
    .bind(&run.id)
    .bind(&run.operation_id)
    .bind(status)
    .bind(active)
    .bind(code)
    .bind(summary)
    .bind(error)
    .bind(ts(now))
    .bind(run.task_id)
    .select_one()
    .await?;
    match closed {
        Some(closed) if status == run_status::FAILED => {
            let id = &run.project_schedule_id;
            if run.schedule_id.is_some() {
                return finish_project_schedule(id, status, now).await;
            }
            finish_hub_run(id, status, opt_time(&closed, 0)?, now).await
        }
        _ => Ok(()),
    }
}

/// Names the task that running Operation `operation` creates on the run it carries, in the transaction that creates the
/// task. The run keeps it however the Operation ends, also when a restart loses the Operation's result.
pub async fn link_run_task(operation: uuid::Uuid, task: i64) -> Result<()> {
    sql("UPDATE project_schedule_runs SET task_id = ?2
         WHERE operation_id = ?1 AND status IN ('queued', 'running')")?
    .bind(operation.to_string())
    .bind(task)
    .update()
    .await?;
    Ok(())
}

/// Links queued run `id` to the task it created, in the transaction that creates the task. Answers `false` when the run
/// started or ended before, or is gone, so its caller creates nothing twice.
pub async fn link_task_run(id: &str, task: i64, now: DateTime<Utc>) -> Result<bool> {
    let linked = sql(
        "UPDATE project_schedule_runs SET task_id = ?2, status = 'running', started_at = ?3, summary = ?4
         WHERE id = ?1 AND status = 'queued' AND operation_id IS NULL AND task_id IS NULL",
    )?
    .bind(id)
    .bind(task)
    .bind(ts(now))
    .bind(format!("Task {task} is open."))
    .update()
    .await?;
    Ok(linked > 0)
}

/// The code of a run whose task was deleted.
pub const TASK_DELETED: &str = "tasks.deleted";

/// Ends the run that created `task`, or that handed its Instance to it ([`workflow::hand_off`]), as the task ended. Does
/// nothing when no Project schedule created it, or the run has ended. A `skipped` run that only names the task stays
/// `skipped`, and the run of an Operation ends with that Operation.
pub async fn finish_task_run(task: i64, end: TaskEnd, now: DateTime<Utc>) -> Result<()> {
    let (status, code, how) = match end {
        TaskEnd::Completed => (run_status::SUCCEEDED, None, "was completed"),
        TaskEnd::Failed => (run_status::FAILED, Some("tasks.failed"), "failed"),
        TaskEnd::Cancelled => (run_status::FAILED, Some("tasks.cancelled"), "was cancelled"),
        TaskEnd::Deleted => (run_status::FAILED, Some(TASK_DELETED), "was deleted"),
    };
    let summary = format!("Task {task} {how}.");
    let ended = sql("UPDATE project_schedule_runs
         SET status = ?2, error_code = ?3, summary = ?4, error = ?5, finished_at = ?6,
             lifecycle_phase = CASE WHEN lifecycle_phase IS NULL THEN NULL ELSE 'terminal' END
         WHERE task_id = ?1 AND status IN ('queued', 'running') AND operation_id IS NULL
         RETURNING project_schedule_id, started_at")?
    .bind(task)
    .bind(status)
    .bind(code)
    .bind(&summary)
    .bind(code.map(|_| &summary))
    .bind(ts(now))
    .select()
    .await?;
    for run in &ended {
        let id: String = run.try_get(0)?;
        finish_hub_run(&id, status, opt_time(run, 1)?, now).await?;
    }
    Ok(())
}

/// How [`close_run`] ends a run.
#[derive(Debug, Clone, Copy)]
pub enum Closing<'a> {
    Skipped {
        active: Option<&'a str>,
        code: &'a str,
        summary: &'a str,
    },
    Failed {
        code: &'a str,
        summary: &'a str,
        error: &'a str,
    },
}

/// Forgets run `id`, whose request was refused before anything started, so its key can be used again.
pub async fn withdraw_run(id: &str) -> Result<()> {
    sql("DELETE FROM project_schedule_runs WHERE id = ?1 AND status = 'queued' AND operation_id IS NULL")?
        .bind(id)
        .delete()
        .await?;
    Ok(())
}

/// `text` as a run keeps it: without the Schedule's command, its Instance's environment values and anything that looks
/// like a credential, then cut to [`RUN_TEXT_MAX`] characters.
async fn run_text(schedule: Option<&Schedule>, text: &str) -> Result<String> {
    let mut values = Vec::new();
    if let Some(s) = schedule {
        if let Some(id) = s.instance_id
            && let Some(i) = instances::get(id).await?
        {
            values = redact::values([&i.environment]);
        }
        values.push(s.command.clone());
    }
    Ok(redact::log_text(text, &values)
        .chars()
        .take(RUN_TEXT_MAX)
        .collect())
}

/// Records and counts the end of a run that the Hub started for Project schedule `id`, in the caller's transaction. The run of
/// a `command` is not one: it counts when its node reports it, whether or not the Hub knows that it started.
async fn finish_hub_run(
    id: &str,
    status: &str,
    started_at: Option<DateTime<Utc>>,
    at: DateTime<Utc>,
) -> Result<()> {
    finish_project_schedule(id, status, at).await?;
    super::counters::count_schedule_run(id, status, started_at, at).await
}

/// Records how a run of Project schedule `id` ended at `at`, unless a later end is recorded.
async fn finish_project_schedule(id: &str, status: &str, at: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE project_schedules SET last_run_at = ?2, last_run_status = ?3
         WHERE id = ?1 AND (last_run_at IS NULL OR last_run_at < ?2)",
    )?
    .bind(id)
    .bind(ts(at))
    .bind(status)
    .update()
    .await?;
    Ok(())
}

/// Records the ended timer run that the node of `s` reported, when `s` was recorded from a Project schedule. Its start
/// names it, so a report sent again is the same run.
pub async fn record_timer_run(
    s: &Schedule,
    started_at: DateTime<Utc>,
    finished_at: DateTime<Utc>,
    succeeded: bool,
    summary: &str,
) -> Result<()> {
    let Some(project_schedule_id) = &s.project_schedule_id else {
        return Ok(());
    };
    let text = run_text(Some(s), summary).await?;
    let status = if succeeded {
        run_status::SUCCEEDED
    } else {
        run_status::FAILED
    };
    let recorded = insert_project_schedule_run(&ProjectScheduleRun {
        id: uuid::Uuid::new_v4().to_string(),
        project_schedule_id: project_schedule_id.clone(),
        trigger: RunTrigger::Scheduled,
        scheduled_for: None,
        idempotency_key: None,
        status: status.into(),
        error: (!succeeded).then(|| text.clone()),
        summary: Some(text),
        error_code: None,
        schedule_id: Some(s.id.clone()),
        operation_id: None,
        task_id: None,
        workflow_run_id: None,
        created_at: started_at,
        started_at: Some(started_at),
        finished_at: Some(finished_at),
        workflow: None,
    })
    .await?;
    if recorded {
        finish_project_schedule(project_schedule_id, status, finished_at).await?;
    }
    Ok(())
}

/// The queued run whose Operation `id` starts now runs too.
pub async fn start_operation_run(id: uuid::Uuid, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE project_schedule_runs SET status = 'running', started_at = ?2
         WHERE operation_id = ?1 AND status = 'queued'",
    )?
    .bind(id.to_string())
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Ends the run that `op` carries as `op` ended. Does nothing for an open Operation or one that carries no run, or when
/// the run has ended. A `skipped` run that only names `op` stays `skipped`.
pub async fn finish_operation_run(op: &Operation) -> Result<()> {
    let carries = op.kind == RUN || op.input[RUN_INPUT].is_string();
    if !carries || op.status.is_open() {
        return Ok(());
    }
    let Some(run) = sql(select_run!(
        "WHERE operation_id = ?1 AND status IN ('queued', 'running')"
    ))?
    .bind(op.id.to_string())
    .select_one()
    .await?
    .as_ref()
    .map(run_row)
    .transpose()?
    else {
        return Ok(());
    };
    let schedule = match &run.schedule_id {
        Some(id) => get(id).await?,
        None => None,
    };
    let error = match &op.error {
        Some(error) => Some(run_text(schedule.as_ref(), error).await?),
        None => None,
    };
    let task = run.task_id;
    let summary = match (op.status, task) {
        (super::Status::Succeeded, _) if op.kind == RUN => "The node started the command.".into(),
        (super::Status::Succeeded, Some(task)) => format!("{} created task {task}.", op.kind),
        (super::Status::Succeeded, None) => format!("{} ended and created no task.", op.kind),
        (super::Status::Cancelled, None) => "The run was cancelled.".into(),
        (super::Status::Cancelled, Some(task)) => {
            format!("The run was cancelled after it created task {task}.")
        }
        (_, None) => format!("The {} Operation failed.", op.kind),
        (_, Some(task)) => format!(
            "The {} Operation failed after it created task {task}.",
            op.kind
        ),
    };
    let at = op.finished_at.unwrap_or_else(Utc::now);
    let status = op.status.as_str();
    sql(
        "UPDATE project_schedule_runs SET status = ?2, summary = ?3, error = ?4, error_code = ?5, finished_at = ?6
         WHERE id = ?1",
    )?
    .bind(&run.id)
    .bind(status)
    .bind(summary)
    .bind(error)
    .bind(&op.error_code)
    .bind(ts(at))
    .update()
    .await?;
    if run.schedule_id.is_some() {
        return finish_project_schedule(&run.project_schedule_id, status, at).await;
    }
    // On the heap: Operations end at the bottom of deep jobs too.
    Box::pin(finish_hub_run(
        &run.project_schedule_id,
        status,
        run.started_at,
        at,
    ))
    .await
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::db::{
        self,
        instances::{self as idb, tests::project},
    };

    pub async fn instance(project_id: i64) -> i64 {
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        idb::insert(
            &idb::NewInstance {
                project_id,
                node: "n1".into(),
                worker_node: None,
                name: "default".into(),
                branch: None,
                root: None,
                domain: None,
                source_instance_id: None,
                environment: Default::default(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .id
    }

    fn schedule(instance_id: i64, name: &str) -> Schedule {
        Schedule {
            id: uuid::Uuid::new_v4().to_string(),
            instance_id: Some(instance_id),
            node: None,
            working_directory: None,
            user: None,
            project_schedule_id: None,
            name: name.into(),
            calendar: "minutely".into(),
            command: "php artisan schedule:run --token=s3cret".into(),
            timeout_seconds: 60,
            desired_timer_state: desired::DISABLED.into(),
            status: status::PROVISIONING.into(),
            failed_step: None,
            error_code: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            last_run: LastRun::default(),
        }
    }

    fn ended(at: &str, status: &str, exit: Option<i64>) -> LastRun {
        LastRun {
            last_run_at: Some(
                DateTime::parse_from_rfc3339(at)
                    .unwrap()
                    .with_timezone(&Utc),
            ),
            last_run_status: Some(status.into()),
            last_run_exit_code: exit,
            timer_state: Some(desired::ENABLED.into()),
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn runs_record_the_newest_and_survive_a_save() {
        let i = instance(project("shop").await).await;
        let s = schedule(i, "a");
        save(&s).await.unwrap();
        assert_eq!(
            get(&s.id).await.unwrap().unwrap().last_run,
            LastRun::default()
        );
        let first = ended("2026-12-07T10:00:00Z", "error", Some(3));
        assert!(record_run(&s.id, &first, Utc::now()).await.unwrap());
        assert_eq!(get(&s.id).await.unwrap().unwrap().last_run, first);
        // The same run again, or an older one, changes nothing.
        assert!(!record_run(&s.id, &first, Utc::now()).await.unwrap());
        let older = ended("2026-12-07T09:59:59Z", "success", Some(0));
        assert!(!record_run(&s.id, &older, Utc::now()).await.unwrap());
        let newer = ended("2026-12-07T10:00:01Z", "success", Some(0));
        assert!(record_run(&s.id, &newer, Utc::now()).await.unwrap());
        // An update of the Schedule keeps its last run.
        save(&Schedule {
            calendar: "daily".into(),
            ..get(&s.id).await.unwrap().unwrap()
        })
        .await
        .unwrap();
        assert_eq!(get(&s.id).await.unwrap().unwrap().last_run, newer);
        // A Schedule being removed takes no run.
        set_state(&s.id, status::REMOVING, None, Utc::now())
            .await
            .unwrap();
        let later = ended("2026-12-07T11:00:00Z", "success", Some(0));
        assert!(!record_run(&s.id, &later, Utc::now()).await.unwrap());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn schedules_list_by_name_and_store_the_command_encrypted() {
        let p = project("shop").await;
        let i = instance(p).await;
        let b = schedule(i, "b");
        let a = schedule(i, "a");
        save(&b).await.unwrap();
        save(&a).await.unwrap();
        assert!(
            save(&schedule(i, "a")).await.is_err(),
            "names are unique per Instance"
        );
        let all = list(&Filter::default(), 10).await.unwrap();
        assert_eq!(
            all.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        let after = list(
            &Filter {
                instance_id: Some(i),
                after: Some((a.name.clone(), a.id.clone())),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
        assert_eq!(after, vec![b.clone()]);
        assert_eq!(get(&a.id).await.unwrap().unwrap().command, a.command);
        let raw: String = sql("SELECT command FROM schedules WHERE id = ?1")
            .unwrap()
            .bind(&a.id)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert!(!raw.contains("s3cret"));
        set_state(
            &a.id,
            status::FAILED,
            Some(("schedule.create", "schedule.calendar_invalid")),
            Utc::now(),
        )
        .await
        .unwrap();
        let failed = get(&a.id).await.unwrap().unwrap();
        assert_eq!(
            failed.error_code.as_deref(),
            Some("schedule.calendar_invalid")
        );
        set_desired(&a.id, desired::ENABLED, Utc::now())
            .await
            .unwrap();
        assert_eq!(get(&a.id).await.unwrap().unwrap().error_code, None);
        // An Instance's Schedules go with it.
        idb::delete(i).await.unwrap();
        assert!(for_instance(i).await.unwrap().is_empty());
    }

    /// The mode of a scheduled task is no saved choice: a schedule from before the mode was called `autopilot` runs on it.
    #[test]
    fn a_saved_task_schedule_runs_on_autopilot_whatever_mode_it_names() {
        for mode in [json!("automated"), json!("autopilot"), Value::Null] {
            let saved = json!({
                "calendar": "hourly", "title": "Refresh the catalog", "brief": "Private brief.",
                "objectives": [{"id": "tests"}], "excluded_changes": ["prices"], "mode": mode,
            });
            let spec = ProjectScheduleSpec::from_map(saved.as_object().unwrap().clone()).unwrap();
            assert_eq!(json!(spec)["mode"], "autopilot");
            assert_eq!(json!(spec)["excluded_changes"], json!(["prices"]));
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn project_schedules_keep_their_spec_encrypted() {
        let p = project("shop").await;
        let d = ProjectSchedule {
            id: uuid::Uuid::new_v4().to_string(),
            project_id: p,
            name: "scheduler".into(),
            environments: vec!["development".into()],
            target_kind: TargetKind::Command,
            enabled: false,
            concurrency: Concurrency::Allow,
            spec: ProjectScheduleSpec::Command {
                command: "php artisan schedule:run --token=s3cret".into(),
                calendar: "minutely".into(),
                timeout_seconds: 60,
            },
            runs: ProjectScheduleRuns::default(),
        };
        save_project_schedule(&d, Utc::now()).await.unwrap();
        assert_eq!(
            get_project_schedule(p, "scheduler").await.unwrap(),
            Some(d.clone())
        );
        let raw: String = sql("SELECT spec FROM project_schedules")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert!(!raw.contains("s3cret"));
        assert_eq!(list_project_schedules(p, None, 10).await.unwrap().len(), 1);
        delete_project_schedule(&d.id).await.unwrap();
        assert!(
            list_project_schedules(p, None, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// A Hub that ran before keeps its Project schedules as enabled commands.
    #[laravel::test(app = crate::testing::testing)]
    async fn earlier_project_schedules_become_enabled_commands() {
        let p = project("shop").await;
        for statement in [
            "DROP TABLE project_schedule_runs",
            "ALTER TABLE project_schedules DROP COLUMN target_kind",
            "ALTER TABLE project_schedules DROP COLUMN enabled",
            "ALTER TABLE project_schedules DROP COLUMN concurrency",
            "ALTER TABLE project_schedules DROP COLUMN next_run_at",
            "ALTER TABLE project_schedules DROP COLUMN last_run_at",
            "ALTER TABLE project_schedules DROP COLUMN last_run_status",
        ] {
            sql(statement).unwrap().statement().await.unwrap();
        }
        assert_eq!(
            sql("DELETE FROM migrations WHERE migration IN
                 ('2026_12_27_120000_project_schedule_targets', '2026_12_27_130000_project_schedule_run_details',
                  '2026_12_28_000000_workflow_schedule_runs', '2026_12_28_200000_workflow_publish_retry')")
                .unwrap()
                .delete()
                .await
                .unwrap(),
            4
        );
        let spec = ProjectScheduleSpec::Command {
            command: "php artisan schedule:run --no-interaction".into(),
            calendar: "minutely".into(),
            timeout_seconds: 60,
        };
        sql("INSERT INTO project_schedules (id, project_id, name, environments, spec, created_at, updated_at)
             VALUES ('old', ?1, 'laravel-scheduler', '[\"production\"]', ?2, ?3, ?3)")
        .unwrap()
        .bind(p)
        .bind(encrypt(json!(spec)).await.unwrap())
        .bind(ts(Utc::now()))
        .statement()
        .await
        .unwrap();

        crate::app::migrate().await.unwrap();

        assert_eq!(
            list_project_schedules(p, None, 10).await.unwrap(),
            [ProjectSchedule {
                id: "old".into(),
                project_id: p,
                name: "laravel-scheduler".into(),
                environments: vec!["production".into()],
                target_kind: TargetKind::Command,
                enabled: true,
                concurrency: Concurrency::Forbid,
                spec,
                runs: ProjectScheduleRuns::default(),
            }]
        );
        assert!(
            list_project_schedule_runs("old", None, 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn project_schedule_runs_are_recorded_once() {
        let p = project("shop").await;
        for id in ["a", "b"] {
            let d = ProjectSchedule {
                id: id.into(),
                project_id: p,
                name: id.into(),
                environments: vec!["development".into()],
                target_kind: TargetKind::Command,
                enabled: true,
                concurrency: Concurrency::Forbid,
                spec: ProjectScheduleSpec::Command {
                    command: "true".into(),
                    calendar: "minutely".into(),
                    timeout_seconds: 60,
                },
                runs: ProjectScheduleRuns::default(),
            };
            save_project_schedule(&d, Utc::now()).await.unwrap();
        }
        let at = ended("2026-12-27T10:00:00Z", "success", None).last_run_at;
        let record = async |project_schedule: &str, change: &dyn Fn(&mut ProjectScheduleRun)| {
            let mut run = ProjectScheduleRun {
                id: uuid::Uuid::new_v4().to_string(),
                project_schedule_id: project_schedule.into(),
                trigger: RunTrigger::Manual,
                scheduled_for: None,
                idempotency_key: None,
                status: "running".into(),
                summary: Some("s".into()),
                error: Some("e".into()),
                error_code: None,
                schedule_id: None,
                operation_id: Some("op".into()),
                task_id: Some(7),
                workflow_run_id: Some("wf".into()),
                created_at: at.unwrap(),
                started_at: at,
                finished_at: None,
                workflow: None,
            };
            change(&mut run);
            let inserted = insert_project_schedule_run(&run).await.unwrap();
            let stored = list_project_schedule_runs(project_schedule, None, 50)
                .await
                .unwrap();
            assert_eq!(stored.contains(&run), inserted);
            inserted
        };

        // One Hub-started run per calendar time and Project schedule.
        let due = |run: &mut ProjectScheduleRun| {
            run.trigger = RunTrigger::Scheduled;
            run.scheduled_for = at;
        };
        assert!(record("a", &due).await);
        assert!(!record("a", &due).await);
        assert!(record("b", &due).await);

        // One request fans out to a run per Schedule, and a repeat adds none.
        let keyed = |schedule: Option<&'static str>| {
            move |run: &mut ProjectScheduleRun| {
                run.idempotency_key = Some("k".into());
                run.schedule_id = schedule.map(str::to_owned);
            }
        };
        assert!(record("a", &keyed(Some("s1"))).await);
        assert!(record("a", &keyed(Some("s2"))).await);
        assert!(!record("a", &keyed(Some("s1"))).await);
        assert!(record("a", &keyed(None)).await);
        assert!(!record("a", &keyed(None)).await);
        assert!(record("b", &keyed(Some("s1"))).await);

        // A timer run a node reports twice is one run; another Schedule's at the same time is its own.
        let reported = |schedule: &'static str| {
            move |run: &mut ProjectScheduleRun| {
                due(run);
                run.schedule_id = Some(schedule.into());
            }
        };
        assert!(record("a", &reported("s1")).await);
        assert!(record("a", &reported("s2")).await);
        assert!(!record("a", &reported("s1")).await);
        // Without a key or a calendar time, every run counts.
        assert!(record("a", &|_| ()).await);
        assert!(record("a", &|_| ()).await);

        // Runs go with their Project schedule only.
        delete_project_schedule("a").await.unwrap();
        assert!(
            list_project_schedule_runs("a", None, 50)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            list_project_schedule_runs("b", None, 50)
                .await
                .unwrap()
                .len(),
            2
        );
    }
}
