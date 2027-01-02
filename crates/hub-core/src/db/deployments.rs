//! The deployment history: one row per deploy or rollback of a production Instance or a Project's default, written when
//! its Operation starts and filled in when it ends. Each Instance keeps its 50 newest finished rows and every running
//! one. Rows hold no command output and no secret.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_extension::{
    DeploymentOutcome, DeploymentSettled, DeploymentSource, InstanceDeployed, ProductionRelease,
    ProductionReleases,
};
use serde::Serialize;
use serde_json::Value;

use super::{Result, json, opt_time, sql, time, ts};
use crate::release_assets::HUB_DOWNLOAD_UNAVAILABLE;

/// How many finished rows an Instance keeps.
pub const KEEP: i64 = 50;

pub mod kind {
    pub const DEPLOY: &str = "deploy";
    pub const ROLLBACK: &str = "rollback";
}

/// Who started the run: a caller of the API, or the Hub's automatic deployment tick.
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
pub async fn open_rollback(s: &Start<'_>, now: DateTime<Utc>) -> Result<()> {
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
pub async fn rollback_blocks(instance_id: i64) -> Result<Vec<String>> {
    sql("SELECT sha FROM deployment_rollback_blocks WHERE instance_id = ?1")?
        .bind(instance_id)
        .select()
        .await?
        .iter()
        .map(|row| row.try_get(0))
        .collect()
}

/// Sets the commit a running deploy resolved (the branch head when the caller named none). A run that ended keeps its row.
pub async fn set_commit(operation: &str, commit: &str) -> Result<()> {
    sql("UPDATE deployments SET target_commit = ?2 WHERE operation = ?1 AND status = ?3")?
        .bind(operation)
        .bind(commit)
        .bind(status::RUNNING)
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

/// Fills in a running run when it ends, drops the Instance's finished rows past the [`KEEP`] newest, and counts a deploy of
/// a production Instance ([`super::counters`]). The first outcome stands: a run that ended already keeps its row.
pub async fn finish(operation: &str, f: &Finish, now: DateTime<Utc>) -> Result<()> {
    super::transaction(async |_| finish_in_tx(operation, f, now).await).await
}

async fn finish_in_tx(operation: &str, f: &Finish, now: DateTime<Utc>) -> Result<()> {
    let events = if f.events.is_null() {
        "[]".to_owned()
    } else {
        f.events.to_string()
    };
    // The Project is read here, as the history may drop the row right away.
    let ended = sql(
        "UPDATE deployments SET status = ?2, failed_step = ?3, error_code = ?4, selected_release = ?5, events = ?6,
             best_effort_steps = ?7, finished_at = ?8
         WHERE operation = ?1 AND status = ?9
         RETURNING (SELECT i.project_id FROM instances i
                    WHERE i.id = instance_id AND i.kind = 'production' AND deployments.kind = ?10)",
    )?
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
    .bind(status::RUNNING)
    .bind(kind::DEPLOY)
    .select_one()
    .await?;
    let Some(ended) = ended else {
        return Ok(());
    };
    sql("DELETE FROM deployments WHERE status != ?2 AND instance_id = (SELECT instance_id FROM deployments WHERE operation = ?1)
         AND id NOT IN (SELECT id FROM deployments WHERE status != ?2
             AND instance_id = (SELECT instance_id FROM deployments WHERE operation = ?1) ORDER BY id DESC LIMIT ?3)")?
    .bind(operation)
    .bind(status::RUNNING)
    .bind(KEEP)
    .delete()
    .await?;
    match ended.try_get::<Option<i64>>(0)? {
        Some(project) => super::counters::count_deploy(project, f.succeeded).await,
        None => Ok(()),
    }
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

/// A finished deploy of a production Instance, named and without its phases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProductionDeploy {
    pub id: i64,
    pub instance_id: i64,
    pub instance: String,
    /// The slug of its Project.
    pub project: String,
    /// Its Operation. A deploy that was cancelled failed, and its Operation is `cancelled`.
    pub operation: String,
    pub status: String,
    pub failed_step: Option<String>,
    pub error_code: Option<String>,
    pub commit: Option<String>,
    pub triggered_by: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
}

/// Which finished deploys [`finished_production`] finds.
#[derive(Debug, Clone)]
pub struct ProductionFilter<'a> {
    pub succeeded: bool,
    /// When they finished, half-open.
    pub window: std::ops::Range<DateTime<Utc>>,
    /// The nodes whose Instances count, `None` for all: an Instance does when each node it is on does.
    pub nodes: Option<&'a [uuid::Uuid]>,
    /// Only those after this end and ID.
    pub after: Option<(String, i64)>,
}

/// The finished deploys of production Instances, the last one first and by ID when several finished at once, each with its end
/// exactly as it is stored, which a place in the list has to name. `deployments_finished` leads to them. An Instance keeps
/// only its [`KEEP`] newest rows.
pub async fn finished_production(
    f: &ProductionFilter<'_>,
    limit: usize,
) -> Result<Vec<(String, ProductionDeploy)>> {
    let nodes = f.nodes.map(super::json_list).transpose()?;
    // The end of the window is outside it, and no ID is below 1.
    let (at, id) = f.after.clone().unwrap_or_else(|| (ts(f.window.end), 0));
    sql(
        "SELECT d.finished_at, d.id, d.instance_id, i.name, p.slug, d.operation, d.status, d.failed_step, d.error_code,
                d.target_commit, d.origin, d.started_at
         FROM deployments d INDEXED BY deployments_finished
         JOIN instances i ON i.id = d.instance_id JOIN projects p ON p.id = i.project_id
         WHERE d.status = ?1 AND d.finished_at >= ?2 AND d.finished_at <= ?3 AND (d.finished_at < ?3 OR d.id < ?4)
           AND d.kind = ?5 AND i.kind = 'production'
           AND (?6 IS NULL OR (i.node IN (SELECT value FROM json_each(?6))
               AND (i.worker_node IS NULL OR i.worker_node IN (SELECT value FROM json_each(?6)))))
         ORDER BY d.finished_at DESC, d.id DESC LIMIT ?7",
    )?
    .bind(if f.succeeded {
        status::SUCCEEDED
    } else {
        status::FAILED
    })
    .bind(ts(f.window.start))
    .bind(at)
    .bind(id)
    .bind(kind::DEPLOY)
    .bind(nodes)
    .bind(limit as i64)
    .select()
    .await?
    .iter()
    .map(|r| {
        let deploy = ProductionDeploy {
            id: r.try_get(1)?,
            instance_id: r.try_get(2)?,
            instance: r.try_get(3)?,
            project: r.try_get(4)?,
            operation: r.try_get(5)?,
            status: r.try_get(6)?,
            failed_step: r.try_get(7)?,
            error_code: r.try_get(8)?,
            commit: r.try_get(9)?,
            triggered_by: r.try_get(10)?,
            started_at: time(r, 11)?,
            finished_at: time(r, 0)?,
        };
        Ok((r.try_get(0)?, deploy))
    })
    .collect()
}

/// The successful deploys of the production Instances of `project` that the history still has, the first one that finished
/// first. An Instance that has [`KEEP`] finished rows can have lost earlier ones.
pub async fn production_releases(project: i64) -> Result<ProductionReleases> {
    let rows = sql(
        "SELECT d.id, d.instance_id, d.kind, d.status, d.target_commit, d.finished_at
         FROM instances i JOIN deployments d ON d.instance_id = i.id
         WHERE i.project_id = ?1 AND i.kind = 'production' AND d.finished_at IS NOT NULL
         ORDER BY d.finished_at, d.id",
    )?
    .bind(project)
    .select()
    .await?;
    let mut releases = ProductionReleases::default();
    // Of each Instance: when the oldest run it keeps finished, and how many it keeps.
    let mut kept: HashMap<i64, (DateTime<Utc>, i64)> = HashMap::new();
    for r in &rows {
        let finished_at = time(r, 5)?;
        kept.entry(r.try_get(1)?).or_insert((finished_at, 0)).1 += 1;
        let of: (String, String) = (r.try_get(2)?, r.try_get(3)?);
        if (of.0.as_str(), of.1.as_str()) == (kind::DEPLOY, status::SUCCEEDED) {
            releases.found.push(ProductionRelease {
                release_id: release_id(r.try_get(0)?),
                commit: r.try_get(4)?,
                finished_at,
            });
        }
    }
    let full = kept.into_values().filter(|(_, count)| *count >= KEEP);
    releases.complete_since = full.map(|(oldest, _)| oldest).max();
    Ok(releases)
}

/// The Instance that deployment `id` is of.
pub async fn instance_of(id: i64) -> Result<Option<i64>> {
    sql("SELECT instance_id FROM deployments WHERE id = ?1")?
        .bind(id)
        .scalar()
        .await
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

/// Instance `i` serves its Project live: a production Instance, or the default of a Project with no production
/// Instance. Only these releases are [`DeploymentSettled`] signals; a feature or task Instance never is.
macro_rules! live_instance {
    () => {
        "(i.kind = 'production' OR (i.name = 'default' AND NOT EXISTS (
            SELECT 1 FROM instances x WHERE x.project_id = i.project_id AND x.kind = 'production')))"
    };
}

/// The columns [`instance_settled`] reads, in its order.
macro_rules! instance_columns {
    () => {
        "SELECT d.id, i.project_id, d.kind, d.status, d.target_commit, d.from_commit, d.finished_at
         FROM deployments d JOIN instances i ON i.id = d.instance_id"
    };
}

/// The live release Operation `operation` of kind `kind` settled as, once its record was filled in: `None` for any
/// other Operation, a release of a non-live Instance, or a run that changed nothing that serves. A Hub release whose
/// binary could not be downloaded settles nothing either: automation tries that commit again.
pub async fn settled(kind: &str, operation: &str) -> Result<Option<DeploymentSettled>> {
    use crate::operations::kinds::{HUB_RELEASE, INSTANCE_ROLLBACK, instances::DEPLOY};
    match kind {
        DEPLOY | INSTANCE_ROLLBACK => sql(concat!(
            instance_columns!(),
            " WHERE d.operation = ?1 AND ",
            live_instance!()
        ))?
        .bind(operation)
        .select_one()
        .await?
        .map(|r| instance_settled(&r))
        .transpose()
        .map(Option::flatten),
        HUB_RELEASE => sql(
            "SELECT id, sha, trigger, previous, outcome, updated_at
                                FROM hub_releases WHERE operation_id = ?1 AND error_code IS NOT ?2",
        )?
        .bind(operation)
        .bind(HUB_DOWNLOAD_UNAVAILABLE)
        .select_one()
        .await?
        .map(|r| release_settled(&r))
        .transpose()
        .map(Option::flatten),
        _ => Ok(None),
    }
}

/// What a reader must replay after a restart to rebuild what each live release source serves now: of the Hub, and of
/// each live Instance. Per source, in `id` order: its latest verified deploy, every rollback after it (a Hub release
/// switched back counts), and the latest failed deploy after it; with no verified deploy yet, every rollback and the
/// latest failed deploy. The Hub's come first, then each Instance's: a Project follows Hub releases or its
/// live Instance, never both, so only the order within a source matters, and `id` decides it, not the clock.
pub async fn recent_settled() -> Result<Vec<DeploymentSettled>> {
    let mut out = Vec::new();
    let releases = sql(
        "WITH verified AS (
             SELECT COALESCE(MAX(id), 0) AS id FROM hub_releases WHERE trigger = 'deploy' AND outcome = 'verified')
         SELECT g.id, g.sha, g.trigger, g.previous, g.outcome, g.updated_at FROM hub_releases g, verified v
         WHERE g.id = v.id
            OR (g.id > v.id AND ((g.trigger = 'deploy' AND g.outcome = 'switched_back')
                                 OR (g.trigger = 'rollback' AND g.outcome = 'verified')))
            OR g.id = (SELECT MAX(f.id) FROM hub_releases f
                       WHERE f.trigger = 'deploy' AND f.outcome = 'failed' AND f.id > v.id
                         AND f.error_code IS NOT ?1)
         ORDER BY g.id",
    )?
    .bind(HUB_DOWNLOAD_UNAVAILABLE)
    .select()
    .await?;
    for r in &releases {
        out.extend(release_settled(r)?);
    }
    let deployments = sql(concat!(
        "WITH verified AS (
             SELECT i.id AS instance_id, COALESCE(
                 (SELECT MAX(x.id) FROM deployments x
                  WHERE x.instance_id = i.id AND x.kind = 'deploy' AND x.status = 'succeeded'), 0) AS id
             FROM instances i)
         SELECT d.id, i.project_id, d.kind, d.status, d.target_commit, d.from_commit, d.finished_at
         FROM deployments d JOIN instances i ON i.id = d.instance_id JOIN verified v ON v.instance_id = i.id
         WHERE ",
        live_instance!(),
        " AND (d.id = v.id
                OR (d.id > v.id AND d.kind = 'rollback' AND d.status = 'succeeded')
                OR d.id = (SELECT MAX(f.id) FROM deployments f
                           WHERE f.instance_id = i.id AND f.kind = 'deploy' AND f.status = 'failed' AND f.id > v.id))
         ORDER BY i.id, d.id"
    ))?
    .select()
    .await?;
    for r in &deployments {
        out.extend(instance_settled(r)?);
    }
    Ok(out)
}

/// The deployments that succeeded of a production Instance or a Project's default, which [`InstanceDeployed`] tells of.
macro_rules! deployed {
    () => {
        "SELECT d.instance_id, d.id, d.target_commit FROM deployments d JOIN instances i ON i.id = d.instance_id
         WHERE d.status = 'succeeded' AND (i.kind = 'production' OR i.name = 'default')"
    };
}

fn instance_deployed(r: &Row) -> Result<InstanceDeployed> {
    Ok(InstanceDeployed {
        instance_id: r.try_get(0)?,
        deployment_id: r.try_get(1)?,
        commit: r.try_get(2)?,
    })
}

/// What Operation `operation` of kind `kind` deployed, once its record was filled in: `None` for any other Operation, one of a
/// feature or task Instance, or one that failed.
pub async fn deployed(kind: &str, operation: &str) -> Result<Option<InstanceDeployed>> {
    use crate::operations::kinds::{INSTANCE_ROLLBACK, instances::DEPLOY};
    if !matches!(kind, DEPLOY | INSTANCE_ROLLBACK) {
        return Ok(None);
    }
    sql(concat!(deployed!(), " AND d.operation = ?1"))?
        .bind(operation)
        .select_one()
        .await?
        .as_ref()
        .map(instance_deployed)
        .transpose()
}

/// The last one that succeeded of Instance `id`.
pub async fn deployed_instance(id: i64) -> Result<Option<InstanceDeployed>> {
    sql(concat!(
        deployed!(),
        " AND d.instance_id = ?1 ORDER BY d.id DESC LIMIT 1"
    ))?
    .bind(id)
    .select_one()
    .await?
    .as_ref()
    .map(instance_deployed)
    .transpose()
}

/// The last one that succeeded of each Instance.
pub async fn deployed_instances() -> Result<Vec<InstanceDeployed>> {
    sql(concat!(
        deployed!(),
        " AND d.id = (SELECT MAX(x.id) FROM deployments x WHERE x.instance_id = i.id AND x.status = 'succeeded')
         ORDER BY d.id"
    ))?
    .select()
    .await?
    .iter()
    .map(instance_deployed)
    .collect()
}

/// What a [`DeploymentSettled`] calls deployment `id`.
fn release_id(id: i64) -> String {
    format!("deployment:{id}")
}

fn instance_settled(r: &Row) -> Result<Option<DeploymentSettled>> {
    let id: i64 = r.try_get(0)?;
    let target: Option<String> = r.try_get(4)?;
    let from: Option<String> = r.try_get(5)?;
    let outcome = match (
        r.try_get::<String>(2)?.as_str(),
        r.try_get::<String>(3)?.as_str(),
    ) {
        (kind::DEPLOY, status::SUCCEEDED) => DeploymentOutcome::Verified,
        (kind::DEPLOY, status::FAILED) => DeploymentOutcome::Failed,
        (kind::ROLLBACK, status::SUCCEEDED) => DeploymentOutcome::RolledBack,
        _ => return Ok(None),
    };
    Ok(Some(DeploymentSettled {
        source: DeploymentSource::InstanceDeploy,
        project_id: Some(r.try_get(1)?),
        release_id: release_id(id),
        outcome,
        displaced_commit: (outcome != DeploymentOutcome::Verified)
            .then_some(from)
            .flatten(),
        target_commit: target,
        settled_at: opt_time(r, 6)?.unwrap_or_else(Utc::now),
    }))
}

fn release_settled(r: &Row) -> Result<Option<DeploymentSettled>> {
    let id: i64 = r.try_get(0)?;
    let sha: String = r.try_get(1)?;
    let previous: String = r.try_get(3)?;
    let (outcome, target, displaced) = match (
        r.try_get::<String>(2)?.as_str(),
        r.try_get::<String>(4)?.as_str(),
    ) {
        ("deploy", "verified") => (DeploymentOutcome::Verified, sha, previous),
        ("deploy", "failed") => (DeploymentOutcome::Failed, sha, previous),
        // The new release failed its check and the Hub switched back to `previous`.
        ("deploy", "switched_back") => (DeploymentOutcome::RolledBack, previous, sha),
        // A rollback to `sha` took `previous` out of service.
        ("rollback", "verified") => (DeploymentOutcome::RolledBack, sha, previous),
        _ => return Ok(None),
    };
    Ok(Some(DeploymentSettled {
        source: DeploymentSource::HubRelease,
        project_id: None,
        release_id: format!("hub_release:{id}"),
        outcome,
        target_commit: Some(target),
        displaced_commit: Some(displaced),
        settled_at: time(r, 5)?,
    }))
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

    #[laravel::test(app = crate::testing::testing)]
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
        let project = super::super::instances::get(i)
            .await
            .unwrap()
            .unwrap()
            .project_id
            .to_string();
        assert_eq!(counted(&project).await, [0, 1]);

        // A run that is replayed before its Operation settles keeps its first outcome, whatever the second one is.
        let succeeded = Finish {
            succeeded: true,
            ..Finish::default()
        };
        finish("op-1", &succeeded, Utc::now()).await.unwrap();
        assert_eq!(get(id).await.unwrap().unwrap(), d);
        assert_eq!(counted(&project).await, [0, 1]);

        // Nor does a replay give the row the commit it finds: this run ended before it knew one. While it runs, it can.
        let unresolved = open(&start(i, "op-unresolved"), Utc::now()).await.unwrap();
        let failed = Finish {
            error_code: Some("deployment_config.unavailable".into()),
            ..Finish::default()
        };
        finish("op-unresolved", &failed, Utc::now()).await.unwrap();
        let ended = get(unresolved).await.unwrap().unwrap();
        assert_eq!(ended.commit, None);
        set_commit("op-unresolved", &"c".repeat(40)).await.unwrap();
        finish("op-unresolved", &succeeded, Utc::now())
            .await
            .unwrap();
        assert_eq!(get(unresolved).await.unwrap().unwrap(), ended);
        assert_eq!(counted(&project).await, [0, 2]);

        // The count goes with the transaction that ends the run.
        open(&start(i, "op-2"), Utc::now()).await.unwrap();
        let rolled_back = crate::db::transaction(async |_| {
            finish("op-2", &succeeded, Utc::now()).await?;
            assert_eq!(counted(&project).await, [1, 2]);
            Err::<(), _>(laravel::Error::msg("roll back"))
        })
        .await;
        assert!(rolled_back.is_err());
        assert_eq!(counted(&project).await, [0, 2]);
        finish("op-2", &succeeded, Utc::now()).await.unwrap();
        assert_eq!(counted(&project).await, [1, 2]);

        // Neither a rollback nor a deploy of a development default is a production deploy.
        let commit = "b".repeat(40);
        run(i, "back", kind::ROLLBACK, true, &commit, None).await;
        let default = sibling(i, "default").await;
        run(default, "development", kind::DEPLOY, true, &commit, None).await;
        assert_eq!(counted(&project).await, [1, 2]);

        // None of these runs says that a merge went live. One that does counts apart from the deploys, with its transaction.
        assert_eq!(delivered(&project).await, (0, 0));
        let minutes = |minutes: u64| std::time::Duration::from_secs(minutes * 60);
        let id = project.parse().unwrap();
        let rolled_back = crate::db::transaction(async |_| {
            crate::db::counters::count_delivery(id, minutes(4)).await?;
            Err::<(), _>(laravel::Error::msg("roll back"))
        })
        .await;
        assert!(rolled_back.is_err());
        assert_eq!(delivered(&project).await, (0, 0));
        for delay in [minutes(4), minutes(60 * 24 * 40)] {
            crate::db::counters::count_delivery(id, delay)
                .await
                .unwrap();
        }
        assert_eq!(delivered(&project).await, (1, 2));
        assert_eq!(counted(&project).await, [1, 2]);

        // Only the succeeded deploy of the production Instance is a production release, at the time it finished.
        let releases = production_releases(id).await.unwrap();
        let [release] = &*releases.found else {
            panic!("{releases:?}")
        };
        let run = for_instance(i).await.unwrap();
        let run = run.iter().find(|run| run.operation == "op-2").unwrap();
        assert_eq!(release.release_id, format!("deployment:{}", run.id));
        assert_eq!(Some(release.finished_at), run.finished_at);
        assert_eq!(releases.complete_since, None);
    }

    /// The counted merges of a Project: those that took five minutes at most, and all.
    async fn delivered(project: &str) -> (u64, u64) {
        let all = crate::db::counters::read().await.unwrap();
        let own = all.deliveries.iter().find(|one| one.labels[0] == project);
        own.map_or((0, 0), |own| (own.cumulative[2], own.cumulative[12]))
    }

    /// The counted production deploys of a Project: succeeded and failed.
    async fn counted(project: &str) -> [u64; 2] {
        let all = crate::db::counters::read().await.unwrap();
        [status::SUCCEEDED, status::FAILED].map(|result| {
            let mut found = all.deploys.iter();
            let one = found.find(|one| one.labels == [project, result]);
            one.map_or(0, |one| one.value)
        })
    }

    #[laravel::test(app = crate::testing::testing)]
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
        // What the history dropped, it cannot tell of.
        let project = super::super::instances::get(i).await.unwrap().unwrap();
        let releases = production_releases(project.project_id).await.unwrap();
        let oldest = rows.iter().filter_map(|run| run.finished_at).min();
        assert_eq!((releases.found, releases.complete_since), (vec![], oldest));
        // The counter keeps what the history dropped.
        let all = crate::db::counters::read().await.unwrap();
        let failed: Vec<_> = all.deploys.iter().filter(|one| one.value > 0).collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].labels[1], status::FAILED);
        assert_eq!(failed[0].value as i64, KEEP + 3);
    }

    async fn run(
        instance: i64,
        op: &str,
        kind: &'static str,
        succeeded: bool,
        target: &str,
        from: Option<&str>,
    ) {
        open(
            &Start {
                kind,
                commit: Some(target),
                from_commit: from,
                ..start(instance, op)
            },
            Utc::now(),
        )
        .await
        .unwrap();
        finish(
            op,
            &Finish {
                succeeded,
                ..Finish::default()
            },
            Utc::now(),
        )
        .await
        .unwrap();
    }

    async fn sibling(of: i64, name: &str) -> i64 {
        let project = super::super::instances::get(of)
            .await
            .unwrap()
            .unwrap()
            .project_id;
        super::super::instances::insert(
            &super::super::instances::NewInstance {
                project_id: project,
                node: "n1".into(),
                worker_node: None,
                name: name.into(),
                branch: Some("main".into()),
                root: None,
                domain: None,
                source_instance_id: None,
                environment: serde_json::Map::new(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .id
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_live_instance_release_settles_as_its_outcome() {
        use crate::operations::kinds::{INSTANCE_ROLLBACK, instances::DEPLOY};
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let production = instance("shop").await;
        run(production, "deployed", kind::DEPLOY, true, &a, Some(&c)).await;
        let verified = settled(DEPLOY, "deployed").await.unwrap().unwrap();
        assert_eq!(verified.source, DeploymentSource::InstanceDeploy);
        assert_eq!(verified.outcome, DeploymentOutcome::Verified);
        assert_eq!(verified.target_commit.as_deref(), Some(a.as_str()));
        assert_eq!(verified.displaced_commit, None);
        assert!(verified.release_id.starts_with("deployment:"));
        assert!(verified.project_id.is_some());

        run(production, "broken", kind::DEPLOY, false, &b, Some(&a)).await;
        let failed = settled(DEPLOY, "broken").await.unwrap().unwrap();
        assert_eq!(failed.outcome, DeploymentOutcome::Failed);
        assert_eq!(failed.target_commit.as_deref(), Some(b.as_str()));
        assert_eq!(failed.displaced_commit.as_deref(), Some(a.as_str()));

        run(production, "rolled", kind::ROLLBACK, true, &c, Some(&a)).await;
        let rolled = settled(INSTANCE_ROLLBACK, "rolled").await.unwrap().unwrap();
        assert_eq!(rolled.outcome, DeploymentOutcome::RolledBack);
        assert_eq!(rolled.target_commit.as_deref(), Some(c.as_str()));
        assert_eq!(rolled.displaced_commit.as_deref(), Some(a.as_str()));

        // A failed rollback changed nothing that serves; another Operation kind is no release.
        run(production, "unrolled", kind::ROLLBACK, false, &c, Some(&a)).await;
        assert_eq!(settled(INSTANCE_ROLLBACK, "unrolled").await.unwrap(), None);
        assert_eq!(settled("instance.create", "deployed").await.unwrap(), None);

        // The replay at Hub start: the latest verified run, then the failed run and the rollback after it.
        let recent = recent_settled().await.unwrap();
        let ids: Vec<_> = recent.iter().map(|e| e.release_id.clone()).collect();
        assert_eq!(
            ids,
            [verified.release_id, failed.release_id, rolled.release_id]
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn only_a_live_instance_sends_a_release() {
        use crate::operations::kinds::instances::DEPLOY;
        let a = "a".repeat(40);
        let production = instance("shop").await;
        // A feature Instance, and the default of a Project that has a production Instance, are not live.
        let feature = sibling(production, "feature-x").await;
        run(feature, "feature", kind::DEPLOY, true, &a, None).await;
        assert_eq!(settled(DEPLOY, "feature").await.unwrap(), None);
        let default = sibling(production, "default").await;
        run(default, "default", kind::DEPLOY, true, &a, None).await;
        assert_eq!(settled(DEPLOY, "default").await.unwrap(), None);

        // The default of a Project without one is.
        let other = instance("blog").await;
        demote(other).await;
        let default = sibling(other, "default").await;
        run(default, "blog-default", kind::DEPLOY, true, &a, None).await;
        assert!(settled(DEPLOY, "blog-default").await.unwrap().is_some());
    }

    /// The default of a Project with a production Instance tells of its own success, which no merge follows.
    #[laravel::test(app = crate::testing::testing)]
    async fn only_the_success_of_a_default_or_production_instance_is_deployed() {
        use crate::operations::kinds::{INSTANCE_ROLLBACK, instances::DEPLOY};
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let production = instance("shop").await;
        let default = sibling(production, "default").await;
        let feature = sibling(production, "feature-x").await;
        run(default, "default", kind::DEPLOY, true, &b, None).await;
        run(feature, "feature", kind::DEPLOY, true, &a, None).await;
        run(production, "first", kind::DEPLOY, true, &a, None).await;
        run(production, "second", kind::DEPLOY, true, &b, Some(&a)).await;
        run(production, "broken", kind::DEPLOY, false, &a, Some(&b)).await;
        run(production, "back", kind::ROLLBACK, true, &a, Some(&b)).await;
        run(production, "stuck", kind::ROLLBACK, false, &b, Some(&a)).await;
        for (kind, operation) in [
            (DEPLOY, "feature"),
            (DEPLOY, "broken"),
            (INSTANCE_ROLLBACK, "stuck"),
            ("instance.create", "default"),
        ] {
            assert_eq!(
                deployed(kind, operation).await.unwrap(),
                None,
                "{operation}"
            );
        }
        let told = async |kind, operation| deployed(kind, operation).await.unwrap().unwrap();
        let development = told(DEPLOY, "default").await;
        assert_eq!(settled(DEPLOY, "default").await.unwrap(), None);
        assert_eq!(
            (development.instance_id, development.commit.as_ref()),
            (default, Some(&b))
        );
        let second = told(DEPLOY, "second").await;
        let back = told(INSTANCE_ROLLBACK, "back").await;
        assert_eq!(
            (back.instance_id, back.commit.as_ref()),
            (production, Some(&a))
        );
        assert!(back.deployment_id > second.deployment_id);
        // Only the last one of each counts, whatever failed since.
        for (instance, last) in [
            (default, Some(&development)),
            (production, Some(&back)),
            (feature, None),
        ] {
            assert_eq!(deployed_instance(instance).await.unwrap().as_ref(), last);
        }
        assert_eq!(deployed_instances().await.unwrap(), [development, back]);
    }

    /// Turns Instance `id` into a plain development Instance.
    async fn demote(id: i64) {
        sql("UPDATE instances SET kind = 'development', name = 'staging' WHERE id = ?1")
            .unwrap()
            .bind(id)
            .statement()
            .await
            .unwrap();
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn a_hub_release_settles_as_its_outcome() {
        use crate::operations::kinds::HUB_RELEASE;
        let (sha, previous) = ("a".repeat(40), "b".repeat(40));
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        let mut events = Vec::new();
        for (trigger, outcome, error) in [
            ("deploy", "verified", None),
            ("deploy", "switched_back", None),
            ("deploy", "failed", None),
            ("rollback", "verified", None),
            ("rollback", "failed", None),
            // Nothing was judged: automation downloads that commit again.
            ("deploy", "failed", Some(HUB_DOWNLOAD_UNAVAILABLE)),
        ] {
            let op = crate::operations::record("n1", HUB_RELEASE, json!({}))
                .await
                .unwrap();
            sql("INSERT INTO hub_releases (operation_id, sha, trigger, previous, outcome, created_at, updated_at, error_code)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)")
            .unwrap()
            .bind(op.id.to_string())
            .bind(&sha)
            .bind(trigger)
            .bind(&previous)
            .bind(outcome)
            .bind(ts(Utc::now()))
            .bind(error)
            .statement()
            .await
            .unwrap();
            events.push(settled(HUB_RELEASE, &op.id.to_string()).await.unwrap());
        }
        let shape = |e: &Option<DeploymentSettled>| {
            e.as_ref().map(|e| {
                (
                    e.source,
                    e.outcome,
                    e.target_commit.clone().unwrap(),
                    e.displaced_commit.clone().unwrap(),
                )
            })
        };
        let release = DeploymentSource::HubRelease;
        assert_eq!(
            events.iter().map(shape).collect::<Vec<_>>(),
            [
                Some((
                    release,
                    DeploymentOutcome::Verified,
                    sha.clone(),
                    previous.clone()
                )),
                Some((
                    release,
                    DeploymentOutcome::RolledBack,
                    previous.clone(),
                    sha.clone()
                )),
                Some((
                    release,
                    DeploymentOutcome::Failed,
                    sha.clone(),
                    previous.clone()
                )),
                Some((
                    release,
                    DeploymentOutcome::RolledBack,
                    sha.clone(),
                    previous.clone()
                )),
                None,
                None,
            ]
        );
        // The replay: the verified release, then in order the switch back, the failed deploy and the rollback after it.
        let recent: Vec<_> = recent_settled()
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.outcome)
            .collect();
        assert_eq!(
            recent,
            [
                DeploymentOutcome::Verified,
                DeploymentOutcome::RolledBack,
                DeploymentOutcome::Failed,
                DeploymentOutcome::RolledBack
            ]
        );
    }

    /// Records a settled Hub release of `sha` over `previous`; answers its `release_id`.
    async fn release(trigger: &str, outcome: &str, sha: &str, previous: &str) -> String {
        let op = crate::operations::record("n1", crate::operations::kinds::HUB_RELEASE, json!({}))
            .await
            .unwrap();
        let id: i64 = sql("INSERT INTO hub_releases (operation_id, sha, trigger, previous, outcome, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6) RETURNING id")
        .unwrap()
        .bind(op.id.to_string())
        .bind(sha)
        .bind(trigger)
        .bind(previous)
        .bind(outcome)
        .bind(ts(Utc::now()))
        .scalar()
        .await
        .unwrap()
        .unwrap();
        format!("hub_release:{id}")
    }

    /// `A` verified, `B` verified, `R` rolled `B` back to `A`, then `C` failed: the replay keeps the rollback, so a
    /// reader does not leave `B`'s commits verified while `A` serves. Each rollback after the latest verified release
    /// comes back, in `id` order, also several in a row.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_replay_keeps_every_rollback_after_the_latest_verified_release() {
        let (a, b, c, z) = (
            "a".repeat(40),
            "b".repeat(40),
            "c".repeat(40),
            "e".repeat(40),
        );
        crate::db::insert_node("n1", "h", &[], Utc::now())
            .await
            .unwrap();
        release("deploy", "verified", &a, &z).await;
        let verified_b = release("deploy", "verified", &b, &a).await;
        let back_to_a = release("rollback", "verified", &a, &b).await;
        let back_to_z = release("rollback", "verified", &z, &a).await;
        release("deploy", "failed", &c, &z).await;
        let failed_c = release("deploy", "failed", &c, &z).await;

        let production = instance("shop").await;
        run(production, "a", kind::DEPLOY, true, &a, None).await;
        run(production, "b", kind::DEPLOY, true, &b, Some(&a)).await;
        run(production, "r", kind::ROLLBACK, true, &a, Some(&b)).await;
        run(production, "c", kind::DEPLOY, false, &c, Some(&a)).await;
        let mut ids = Vec::new();
        for op in ["b", "r", "c"] {
            let id: i64 = sql("SELECT id FROM deployments WHERE operation = ?1")
                .unwrap()
                .bind(op)
                .scalar()
                .await
                .unwrap()
                .unwrap();
            ids.push(format!("deployment:{id}"));
        }
        let [deployed_b, rolled_r, failed_run_c] = <[String; 3]>::try_from(ids).unwrap();

        let replay: Vec<_> = recent_settled()
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.release_id, e.outcome, e.target_commit, e.displaced_commit))
            .collect();
        assert_eq!(
            replay,
            [
                (
                    verified_b,
                    DeploymentOutcome::Verified,
                    Some(b.clone()),
                    Some(a.clone())
                ),
                (
                    back_to_a,
                    DeploymentOutcome::RolledBack,
                    Some(a.clone()),
                    Some(b.clone())
                ),
                (
                    back_to_z,
                    DeploymentOutcome::RolledBack,
                    Some(z.clone()),
                    Some(a.clone())
                ),
                (
                    failed_c,
                    DeploymentOutcome::Failed,
                    Some(c.clone()),
                    Some(z.clone())
                ),
                (
                    deployed_b,
                    DeploymentOutcome::Verified,
                    Some(b.clone()),
                    None
                ),
                (
                    rolled_r,
                    DeploymentOutcome::RolledBack,
                    Some(a.clone()),
                    Some(b.clone())
                ),
                (
                    failed_run_c,
                    DeploymentOutcome::Failed,
                    Some(c.clone()),
                    Some(a.clone())
                ),
            ]
        );
    }
}
