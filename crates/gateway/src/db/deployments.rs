//! The deployment history: one row per deploy or rollback of a production Instance or a Project's default, written when
//! its Operation starts and filled in when it ends. Each Instance keeps its 50 newest finished rows and every running
//! one. Rows hold no command output and no secret.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::Serialize;
use serde_json::Value;

use super::{Result, json, opt_time, sql, time, ts};

/// How many finished rows an Instance keeps.
pub const KEEP: i64 = 50;

pub mod kind {
    pub const DEPLOY: &str = "deploy";
    pub const ROLLBACK: &str = "rollback";
}

/// Who started the run: a caller of the API, or the Gateway's automatic deployment tick.
pub mod origin {
    pub const MANUAL: &str = "manual";
    pub const AUTOMATIC: &str = "automatic";
}

pub mod status {
    pub const RUNNING: &str = "running";
    pub const SUCCEEDED: &str = "succeeded";
    pub const FAILED: &str = "failed";
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Deployment {
    pub id: i64,
    pub instance_id: i64,
    pub operation: String,
    /// [`kind::DEPLOY`] or [`kind::ROLLBACK`].
    pub kind: String,
    /// [`origin::MANUAL`] or [`origin::AUTOMATIC`].
    pub origin: String,
    pub branch: Option<String>,
    /// The commit the run deployed or rolled back to; empty until the run knows it.
    pub commit: Option<String>,
    /// The commit that served when the run started.
    pub from_commit: Option<String>,
    pub status: String,
    /// The phase a failed run stopped in.
    pub failed_step: Option<String>,
    pub error_code: Option<String>,
    /// The commit that served when the run ended, as the node read it back.
    pub selected_release: Option<String>,
    /// The phases the run went through: `{type: "phase", phase, state, seconds}`.
    pub events: Value,
    /// Best-effort deploy steps that failed: `[{name}]`; `null` when none ran.
    pub best_effort_steps: Option<Value>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl Deployment {
    /// The release a run made or chose: the commit's first 12 digits.
    pub fn release(&self) -> Option<&str> {
        self.commit.as_deref().map(|c| c.get(..12).unwrap_or(c))
    }

    pub fn duration_seconds(&self) -> Option<i64> {
        self.finished_at
            .map(|f| (f - self.started_at).num_seconds().max(0))
    }
}

/// The `deployments` columns [`row`] reads, in its order.
macro_rules! columns {
    () => {
        "id, instance_id, operation, kind, origin, branch, target_commit, from_commit, status, failed_step, \
         error_code, selected_release, events, best_effort_steps, started_at, finished_at"
    };
}

fn row(r: &Row) -> Result<Deployment> {
    Ok(Deployment {
        id: r.try_get(0)?,
        instance_id: r.try_get(1)?,
        operation: r.try_get(2)?,
        kind: r.try_get(3)?,
        origin: r.try_get(4)?,
        branch: r.try_get(5)?,
        commit: r.try_get(6)?,
        from_commit: r.try_get(7)?,
        status: r.try_get(8)?,
        failed_step: r.try_get(9)?,
        error_code: r.try_get(10)?,
        selected_release: r.try_get(11)?,
        events: json(r, 12)?,
        best_effort_steps: r
            .try_get::<Option<String>>(13)?
            .map(|t| serde_json::from_str(&t))
            .transpose()
            .map_err(|e| laravel::Error::msg(format!("stored best_effort_steps: {e}")))?,
        started_at: time(r, 14)?,
        finished_at: opt_time(r, 15)?,
    })
}

/// What a run records when it starts.
#[derive(Debug, Clone)]
pub struct Start<'a> {
    pub instance_id: i64,
    pub operation: &'a str,
    pub kind: &'a str,
    pub origin: &'a str,
    pub branch: Option<&'a str>,
    pub commit: Option<&'a str>,
    pub from_commit: Option<&'a str>,
}

/// Records a running deploy or rollback, once per Operation: a resumed Operation keeps its row. Answers the row's id.
pub async fn open(s: &Start<'_>, now: DateTime<Utc>) -> Result<i64> {
    sql("INSERT INTO deployments (instance_id, operation, kind, origin, branch, target_commit, from_commit, status,
             started_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT (operation) DO NOTHING")?
    .bind(s.instance_id)
    .bind(s.operation)
    .bind(s.kind)
    .bind(s.origin)
    .bind(s.branch)
    .bind(s.commit)
    .bind(s.from_commit)
    .bind(status::RUNNING)
    .bind(ts(now))
    .statement()
    .await?;
    sql("SELECT id FROM deployments WHERE operation = ?1")?
        .bind(s.operation)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("deployment row missing"))
}

/// Records the rollback and its auto-deploy block as part of admission.
pub(crate) async fn open_rollback(s: &Start<'_>, now: DateTime<Utc>) -> Result<()> {
    open(s, now).await?;
    if let Some(commit) = s.from_commit.filter(|commit| Some(*commit) != s.commit) {
        sql("INSERT OR IGNORE INTO deployment_rollback_blocks (instance_id, sha) VALUES (?1, ?2)")?
            .bind(s.instance_id)
            .bind(commit)
            .statement()
            .await?;
    }
    Ok(())
}

/// Rolled-away commits still blocked after their deployment history ages out.
pub(crate) async fn rollback_blocks(instance_id: i64) -> Result<Vec<String>> {
    sql("SELECT sha FROM deployment_rollback_blocks WHERE instance_id = ?1")?
        .bind(instance_id)
        .select()
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect()
}

/// Sets the commit a running deploy resolved (the branch head when the caller named none).
pub async fn set_commit(operation: &str, commit: &str) -> Result<()> {
    sql("UPDATE deployments SET target_commit = ?2 WHERE operation = ?1")?
        .bind(operation)
        .bind(commit)
        .statement()
        .await?;
    Ok(())
}

/// The commit already recorded for `operation`, when a resumed run already resolved it.
pub async fn commit_of(operation: &str) -> Result<Option<String>> {
    sql("SELECT target_commit FROM deployments WHERE operation = ?1")?
        .bind(operation)
        .select_one()
        .await?
        .map(|row| row.try_get::<Option<String>>(0))
        .transpose()
        .map(Option::flatten)
}

/// How a run ended.
#[derive(Debug, Clone, Default)]
pub struct Finish {
    pub succeeded: bool,
    pub failed_step: Option<String>,
    pub error_code: Option<String>,
    pub selected_release: Option<String>,
    pub events: Value,
    pub best_effort_steps: Option<Value>,
}

/// Fills in a run when it ends, then drops the Instance's finished rows past the [`KEEP`] newest.
pub async fn finish(operation: &str, f: &Finish, now: DateTime<Utc>) -> Result<()> {
    let events = if f.events.is_null() {
        "[]".to_owned()
    } else {
        f.events.to_string()
    };
    sql("UPDATE deployments SET status = ?2, failed_step = ?3, error_code = ?4, selected_release = ?5, events = ?6,
             best_effort_steps = ?7, finished_at = ?8
         WHERE operation = ?1")?
    .bind(operation)
    .bind(if f.succeeded {
        status::SUCCEEDED
    } else {
        status::FAILED
    })
    .bind(&f.failed_step)
    .bind(&f.error_code)
    .bind(&f.selected_release)
    .bind(events)
    .bind(f.best_effort_steps.as_ref().map(Value::to_string))
    .bind(ts(now))
    .statement()
    .await?;
    sql("DELETE FROM deployments WHERE status != ?2 AND instance_id = (SELECT instance_id FROM deployments WHERE operation = ?1)
         AND id NOT IN (SELECT id FROM deployments WHERE status != ?2
             AND instance_id = (SELECT instance_id FROM deployments WHERE operation = ?1) ORDER BY id DESC LIMIT ?3)")?
    .bind(operation)
    .bind(status::RUNNING)
    .bind(KEEP)
    .delete()
    .await?;
    Ok(())
}

/// The Instance's rows, newest first.
pub async fn for_instance(instance_id: i64) -> Result<Vec<Deployment>> {
    sql(concat!(
        "SELECT ",
        columns!(),
        " FROM deployments WHERE instance_id = ?1 ORDER BY started_at DESC, id DESC"
    ))?
    .bind(instance_id)
    .select()
    .await?
    .iter()
    .map(row)
    .collect()
}

pub async fn get(id: i64) -> Result<Option<Deployment>> {
    sql(concat!(
        "SELECT ",
        columns!(),
        " FROM deployments WHERE id = ?1"
    ))?
    .bind(id)
    .select_one()
    .await?
    .as_ref()
    .map(row)
    .transpose()
}

/// The newest row's id, 0 when there is none: where automatic deployment resumes.
pub async fn last_id(instance_id: i64) -> Result<i64> {
    Ok(
        sql("SELECT COALESCE(MAX(id), 0) FROM deployments WHERE instance_id = ?1")?
            .bind(instance_id)
            .scalar()
            .await?
            .unwrap_or(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::instances::tests::instance;
    use serde_json::json;

    fn start(instance_id: i64, operation: &str) -> Start<'_> {
        Start {
            instance_id,
            operation,
            kind: kind::DEPLOY,
            origin: origin::MANUAL,
            branch: Some("main"),
            commit: None,
            from_commit: None,
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_run_opens_once_and_finishes_with_its_outcome() {
        let i = instance("shop").await;
        let id = open(&start(i, "op-1"), Utc::now()).await.unwrap();
        assert_eq!(open(&start(i, "op-1"), Utc::now()).await.unwrap(), id);
        set_commit("op-1", &"a".repeat(40)).await.unwrap();
        finish(
            "op-1",
            &Finish {
                succeeded: false,
                failed_step: Some("ready".into()),
                error_code: Some("deployment.not_ready".into()),
                events: json!([{"type": "phase", "phase": "build"}]),
                ..Finish::default()
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let d = get(id).await.unwrap().unwrap();
        assert_eq!(d.status, status::FAILED);
        assert_eq!(d.release(), Some("aaaaaaaaaaaa"));
        assert_eq!(d.error_code.as_deref(), Some("deployment.not_ready"));
        assert_eq!(d.events[0]["phase"], "build");
        assert!(d.duration_seconds().is_some());
        assert_eq!(last_id(i).await.unwrap(), id);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn an_instance_keeps_its_fifty_newest_finished_runs_and_every_running_one() {
        let i = instance("shop").await;
        open(&start(i, "running"), Utc::now()).await.unwrap();
        for n in 0..(KEEP + 3) {
            let op = format!("op-{n}");
            open(&start(i, &op), Utc::now()).await.unwrap();
            finish(&op, &Finish::default(), Utc::now()).await.unwrap();
        }
        let rows = for_instance(i).await.unwrap();
        assert_eq!(rows.len() as i64, KEEP + 1);
        assert!(rows.iter().any(|d| d.operation == "running"));
        assert!(!rows.iter().any(|d| d.operation == "op-0"));
    }
}
