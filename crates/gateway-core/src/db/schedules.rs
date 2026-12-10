//! Schedules on Instances and a Project's Project schedules. A Schedule's command is a secret: it is stored encrypted,
//! and a Project schedule's spec, which holds the command, is too.

use crate::realtime::{self, Record};

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::Serialize;
use serde_json::{Value, json};

use super::{Encrypted, Result, encrypt, json, opt_time, secret_map, sql, time, ts};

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
            "last_run_at, last_run_status, last_run_exit_code, timer_state, node, working_directory, user FROM schedules ",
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
    sql(select!("WHERE node = ?1 AND name = ?2"))?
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

/// Schedules ordered by name, then id, as Orbit lists them.
pub async fn list(f: &Filter, limit: usize) -> Result<Vec<Schedule>> {
    let (name, id) = f.after.clone().unzip();
    sql(select!(
        "WHERE (?1 IS NULL OR instance_id = ?1) AND (?2 IS NULL OR name > ?2 OR (name = ?2 AND id > ?3))
            AND (?5 IS NULL OR node = ?5)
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
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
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

/// A Project schedule: one Schedule each matching Instance gets when it is created.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSchedule {
    pub id: String,
    pub project_id: i64,
    pub name: String,
    pub environments: Vec<String>,
    /// `{command, calendar, timeout_seconds}`. The command is a secret.
    pub spec: ProjectScheduleSpec,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectScheduleSpec {
    pub command: String,
    pub calendar: String,
    pub timeout_seconds: i64,
}

impl ProjectScheduleSpec {
    fn to_value(&self) -> Value {
        json!({"command": self.command, "calendar": self.calendar, "timeout_seconds": self.timeout_seconds})
    }

    fn from_map(m: &serde_json::Map<String, Value>) -> Result<Self> {
        let bad = || laravel::Error::msg("a stored Project schedule spec is incomplete");
        Ok(Self {
            command: m
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(bad)?
                .to_owned(),
            calendar: m
                .get("calendar")
                .and_then(Value::as_str)
                .ok_or_else(bad)?
                .to_owned(),
            timeout_seconds: m
                .get("timeout_seconds")
                .and_then(Value::as_i64)
                .ok_or_else(bad)?,
        })
    }
}

fn project_schedule_row(r: &Row) -> Result<ProjectSchedule> {
    Ok(ProjectSchedule {
        id: r.try_get(0)?,
        project_id: r.try_get(1)?,
        name: r.try_get(2)?,
        environments: json(r, 3)?,
        spec: ProjectScheduleSpec::from_map(&secret_map(r, 4)?)?,
    })
}

pub async fn get_project_schedule(project_id: i64, name: &str) -> Result<Option<ProjectSchedule>> {
    sql("SELECT id, project_id, name, environments, spec FROM project_schedules WHERE project_id = ?1 AND name = ?2")?
        .bind(project_id)
        .bind(name)
        .select_one()
        .await?
        .as_ref()
        .map(project_schedule_row)
        .transpose()
}

/// The Project's schedules ordered by name, after `after`.
pub async fn list_project_schedules(
    project_id: i64,
    after: Option<&str>,
    limit: usize,
) -> Result<Vec<ProjectSchedule>> {
    sql(
        "SELECT id, project_id, name, environments, spec FROM project_schedules
         WHERE project_id = ?1 AND (?2 IS NULL OR name > ?2) ORDER BY name LIMIT ?3",
    )?
    .bind(project_id)
    .bind(after)
    .bind(limit as i64)
    .select()
    .await?
    .iter()
    .map(project_schedule_row)
    .collect()
}

pub async fn save_project_schedule(d: &ProjectSchedule, now: DateTime<Utc>) -> Result<()> {
    sql("INSERT INTO project_schedules (id, project_id, name, environments, spec, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
         ON CONFLICT (id) DO UPDATE SET name = excluded.name, environments = excluded.environments,
             spec = excluded.spec, updated_at = excluded.updated_at")?
    .bind(&d.id)
    .bind(d.project_id)
    .bind(&d.name)
    .bind(serde_json::to_string(&d.environments).expect("list of strings"))
    .bind(&encrypt(d.spec.to_value()).await?)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

pub async fn delete_project_schedule(id: &str) -> Result<()> {
    sql("DELETE FROM project_schedules WHERE id = ?1")?
        .bind(id)
        .delete()
        .await?;
    Ok(())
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

    #[laravel::test(app = crate::testing::testing)]
    async fn project_schedules_keep_their_spec_encrypted() {
        let p = project("shop").await;
        let d = ProjectSchedule {
            id: uuid::Uuid::new_v4().to_string(),
            project_id: p,
            name: "scheduler".into(),
            environments: vec!["development".into()],
            spec: ProjectScheduleSpec {
                command: "php artisan schedule:run --token=s3cret".into(),
                calendar: "minutely".into(),
                timeout_seconds: 60,
            },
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
}
