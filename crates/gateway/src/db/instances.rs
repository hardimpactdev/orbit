//! Instances and their Projects' setup steps.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;

use super::{Encrypted, Result, encrypt, opt_time, sql, time, ts};
use serde::Serialize;
use serde_json::{Map, Value};

/// The name of a Project's default Instance, its seed.
pub const DEFAULT: &str = "default";

/// What an Instance is for: a development container (`development`, the default), or a production Instance served by
/// release containers.
pub mod kind {
    pub const PRODUCTION: &str = "production";
}

/// The Instance lifecycle: `creating`, then `active`, or `failed` when a create or destroy failed; `destroying` while
/// its destroy runs.
pub mod status {
    pub const CREATING: &str = "creating";
    pub const ACTIVE: &str = "active";
    pub const FAILED: &str = "failed";
    pub const DESTROYING: &str = "destroying";
}

/// Whether a development Instance's container runs or sleeps.
pub mod power {
    pub const AWAKE: &str = "awake";
    pub const ASLEEP: &str = "asleep";
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Instance {
    pub id: i64,
    pub project_id: i64,
    pub node: String,
    pub name: String,
    /// The branch the Instance follows; the origin's default branch until the create resolves it.
    pub branch: Option<String>,
    /// A web-root override of the Project's root.
    pub root: Option<String>,
    /// The Route domain the create asked for; the route family publishes it.
    pub domain: Option<String>,
    pub status: String,
    /// The Incus container, once the create made it.
    pub container: Option<String>,
    /// The container's IPv4 address on the node's Instance bridge.
    pub address: Option<String>,
    /// The commit the create checked out.
    pub starting_commit: Option<String>,
    /// The default whose seed a copy was made from.
    pub source_instance_id: Option<i64>,
    /// A default's seed snapshot, `seed-<commit>`, and its commit.
    pub seed_snapshot: Option<String>,
    pub seed_commit: Option<String>,
    /// The `.env` values the Gateway rendered. Secrets: never shown or logged.
    #[serde(skip)]
    pub environment: Map<String, Value>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// `development` or [`kind::PRODUCTION`].
    pub kind: String,
    /// The development Instance a production Instance was cloned from.
    pub candidate_instance_id: Option<i64>,
    /// A production Instance's serving and retained commits, and the live release's artifact, as its node read them
    /// back after the last release.
    pub release_live: Option<String>,
    pub release_old: Option<String>,
    pub release_artifact: Option<String>,
    /// A production Instance's deployment branch override; `None` deploys [`Instance::branch`].
    pub deployment_branch: Option<String>,
    /// A production Instance's shared paths; `None` is the Project type's default.
    pub shared_paths: Option<Vec<String>>,
    /// A production Instance's automatic deployment.
    pub auto_deploy: AutoDeploy,
    /// `awake`, or `asleep` after instance:sleep until a wake.
    pub power: String,
    /// Per-Instance override for idle sleep (`None` follows [`default_never_sleep`]).
    pub never_sleep: Option<bool>,
    /// Last wake that counts as activity (HTTP wake, manual wake, deploy/rollback); schedule wakes preserve it.
    pub last_woken_at: Option<DateTime<Utc>>,
    /// When the Instance entered `asleep`, if currently asleep.
    pub slept_at: Option<DateTime<Utc>>,
}

/// A node service attached to an Instance (such as PowerSync).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedNodeService {
    pub kind: String,
}

/// Default `never_sleep` value for an Instance given its attached node services:
/// `true` when any attached service is a PowerSync node service (ADR 0265).
pub fn default_never_sleep(services: &[AttachedNodeService]) -> bool {
    services
        .iter()
        .any(|s| s.kind.eq_ignore_ascii_case("powersync"))
}

/// Effective `never_sleep` value: an explicit per-Instance choice wins; otherwise [`default_never_sleep`].
pub fn effective_never_sleep(explicit: Option<bool>, services: &[AttachedNodeService]) -> bool {
    explicit.unwrap_or_else(|| default_never_sleep(services))
}

/// Node services attached to Instance `instance_id`.
/// Returns an empty list until the `prod-data` workstream adds the node-service attachment table.
pub async fn attached_node_services(_instance_id: i64) -> Result<Vec<AttachedNodeService>> {
    Ok(Vec::new())
}

/// Whether a wake counts as visitor/lifecycle activity for the idle sleep window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeActivity {
    /// Advance `last_woken_at` (HTTP wake, manual `instance:wake`, deploy/rollback).
    Count,
    /// Leave `last_woken_at` unchanged (due Schedule wake, so idle sleep resumes on the next sweep).
    Preserve,
}

/// Automatic deployment of a production Instance: on or off, the check run that gates a commit, the deployment history
/// row it resumed after (manual deploys and rollbacks after it pause it), and the last tick's result.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AutoDeploy {
    pub enabled: bool,
    pub merge_check: Option<String>,
    pub resumed_after: i64,
    pub state: Option<Value>,
}

impl Instance {
    /// The branch a production deploy takes: the override, else the branch the clone took.
    pub fn deployment_branch(&self) -> Option<&str> {
        self.deployment_branch.as_deref().or(self.branch.as_deref())
    }

    pub fn is_default(&self) -> bool {
        self.name == DEFAULT && !self.is_production()
    }

    pub fn is_production(&self) -> bool {
        self.kind == kind::PRODUCTION
    }
}

/// The `instances` columns [`row`] reads, in its order.
macro_rules! columns {
    () => {
        "id, project_id, node, name, branch, root, domain, status, container, address, starting_commit, \
         source_instance_id, seed_snapshot, seed_commit, created_at, updated_at, kind, candidate_instance_id, \
         release_live, release_old, release_artifact, deployment_branch, shared_paths, auto_deploy, \
         auto_deploy_merge_check, auto_deploy_resumed_after, auto_deploy_state, power, never_sleep, \
         last_woken_at, slept_at"
    };
}

/// An Instance row without its environment; [`load`] reads that from `instance_environment`.
fn row(r: &AnyRow) -> Result<Instance> {
    Ok(Instance {
        id: r.try_get(0)?,
        project_id: r.try_get(1)?,
        node: r.try_get(2)?,
        name: r.try_get(3)?,
        branch: r.try_get(4)?,
        root: r.try_get(5)?,
        domain: r.try_get(6)?,
        status: r.try_get(7)?,
        container: r.try_get(8)?,
        address: r.try_get(9)?,
        starting_commit: r.try_get(10)?,
        source_instance_id: r.try_get(11)?,
        seed_snapshot: r.try_get(12)?,
        seed_commit: r.try_get(13)?,
        environment: Map::new(),
        created_at: time(r, 14)?,
        updated_at: time(r, 15)?,
        kind: r.try_get(16)?,
        candidate_instance_id: r.try_get(17)?,
        release_live: r.try_get(18)?,
        release_old: r.try_get(19)?,
        release_artifact: r.try_get(20)?,
        deployment_branch: r.try_get(21)?,
        shared_paths: r
            .try_get::<Option<String>>(22)?
            .map(|t| serde_json::from_str(&t))
            .transpose()
            .map_err(|e| laravel::Error::msg(format!("stored shared_paths: {e}")))?,
        auto_deploy: AutoDeploy {
            enabled: r.try_get::<i64>(23)? != 0,
            merge_check: r.try_get(24)?,
            resumed_after: r.try_get(25)?,
            state: r
                .try_get::<Option<String>>(26)?
                .map(|t| serde_json::from_str(&t))
                .transpose()
                .map_err(|e| laravel::Error::msg(format!("stored auto_deploy_state: {e}")))?,
        },
        power: r.try_get(27)?,
        never_sleep: r.try_get::<Option<i64>>(28)?.map(|v| v != 0),
        last_woken_at: opt_time(r, 29)?,
        slept_at: opt_time(r, 30)?,
    })
}

/// The Instance with its `.env` values.
async fn load(r: &AnyRow) -> Result<Instance> {
    let mut i = row(r)?;
    i.environment = environment(i.id).await?;
    Ok(i)
}

/// The Instance's `.env` values, one row per key.
pub async fn environment(id: i64) -> Result<Map<String, Value>> {
    let rows =
        sql("SELECT key, value FROM instance_environment WHERE instance_id = ?1 ORDER BY key")?
            .bind(id)
            .select()
            .await?;
    rows.iter()
        .map(|r| {
            let value = r.try_get::<Encrypted<String>>(1)?.into_inner();
            Ok((r.try_get::<String>(0)?, Value::String(value)))
        })
        .collect()
}

/// Stores one `.env` value, encrypted with `APP_KEY`. A value that is not a string is stored as its
/// JSON text.
pub(crate) async fn put_environment(id: i64, key: &str, value: &Value) -> Result<()> {
    let value = value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned);
    sql(
        "INSERT INTO instance_environment (instance_id, key, value) VALUES (?1, ?2, ?3)
         ON CONFLICT (instance_id, key) DO UPDATE SET value = excluded.value",
    )?
    .bind(id)
    .bind(key)
    .bind(&encrypt(value).await?)
    .statement()
    .await?;
    Ok(())
}

/// What a create records before its Operation starts.
#[derive(Debug, Clone)]
pub struct NewInstance {
    pub project_id: i64,
    pub node: String,
    pub name: String,
    pub branch: Option<String>,
    pub root: Option<String>,
    pub domain: Option<String>,
    pub source_instance_id: Option<i64>,
    pub environment: Map<String, Value>,
}

pub async fn insert(n: &NewInstance, now: DateTime<Utc>) -> Result<Instance> {
    let now = ts(now);
    let id = laravel::db::transaction(async |_| {
        let id = sql("INSERT INTO instances (project_id, node, name, branch, root, domain, status, source_instance_id,
                 created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9) RETURNING id")?
        .bind(n.project_id)
        .bind(&n.node)
        .bind(&n.name)
        .bind(&n.branch)
        .bind(&n.root)
        .bind(&n.domain)
        .bind(status::CREATING)
        .bind(n.source_instance_id)
        .bind(&now)
        .insert_returning_id()
        .await?
        .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
        for (key, value) in &n.environment {
            put_environment(id, key, value).await?;
        }
        Ok(id)
    })
    .await?;
    Ok(get(id).await?.expect("inserted instance"))
}

pub async fn get(id: i64) -> Result<Option<Instance>> {
    match sql(concat!(
        "SELECT ",
        columns!(),
        " FROM instances WHERE id = ?1"
    ))?
    .bind(id)
    .select_one()
    .await?
    {
        Some(r) => Ok(Some(load(&r).await?)),
        None => Ok(None),
    }
}

pub async fn by_name(project_id: i64, name: &str) -> Result<Option<Instance>> {
    match sql(concat!(
        "SELECT ",
        columns!(),
        " FROM instances WHERE project_id = ?1 AND name = ?2"
    ))?
    .bind(project_id)
    .bind(name)
    .select_one()
    .await?
    {
        Some(r) => Ok(Some(load(&r).await?)),
        None => Ok(None),
    }
}

#[derive(Debug, Default)]
pub struct Filter<'a> {
    pub project_id: Option<i64>,
    pub node: Option<&'a str>,
    /// Only Instances with a larger id (the list cursor).
    pub after: Option<i64>,
}

/// Instances in id order.
pub async fn list(f: &Filter<'_>, limit: usize) -> Result<Vec<Instance>> {
    let rows = sql(concat!("SELECT ", columns!(), " FROM instances
         WHERE (?1 IS NULL OR project_id = ?1) AND (?2 IS NULL OR node = ?2) AND (?3 IS NULL OR id > ?3)
         ORDER BY id LIMIT ?4"))?.bind(f.project_id).bind(f.node).bind(f.after).bind(limit as i64).select().await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(load(r).await?);
    }
    Ok(out)
}

pub async fn set_status(id: i64, status: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE instances SET status = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(status)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Records what the create made: the container, its address, the branch and the commit.
pub async fn set_container(
    id: i64,
    container: &str,
    address: &str,
    branch: &str,
    commit: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE instances SET container = ?2, address = ?3, branch = ?4, starting_commit = ?5, updated_at = ?6
         WHERE id = ?1")?.bind(id).bind(container).bind(address).bind(branch).bind(commit).bind(ts(now)).update().await?;
    Ok(())
}

/// Marks a new Instance as production, cloned from `candidate` at `commit` on `branch`.
pub async fn set_production(
    id: i64,
    candidate: i64,
    branch: &str,
    commit: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE instances SET kind = ?2, candidate_instance_id = ?3, branch = ?4, starting_commit = ?5, updated_at = ?6
         WHERE id = ?1")?
    .bind(id)
    .bind(kind::PRODUCTION)
    .bind(candidate)
    .bind(branch)
    .bind(commit)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// What a production Instance's node read back: the serving container and its address, the live and retained commits
/// and the live artifact.
pub struct Release<'a> {
    pub container: Option<&'a str>,
    pub address: Option<&'a str>,
    pub live: Option<&'a str>,
    pub old: Option<&'a str>,
    pub artifact: Option<&'a str>,
}

pub async fn set_release(id: i64, r: &Release<'_>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE instances SET container = ?2, address = ?3, release_live = ?4, release_old = ?5, release_artifact = ?6,
         updated_at = ?7 WHERE id = ?1")?
    .bind(id)
    .bind(r.container)
    .bind(r.address)
    .bind(r.live)
    .bind(r.old)
    .bind(r.artifact)
    .bind(ts(now))
    .statement()
    .await?;
    Ok(())
}

/// Stores a production Instance's deployment settings: the branch override and the shared paths (`None` is the
/// default).
pub async fn set_deployment(
    id: i64,
    branch: Option<&str>,
    shared_paths: Option<&[String]>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE instances SET deployment_branch = ?2, shared_paths = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(branch)
        .bind(shared_paths.map(|p| serde_json::to_string(p).expect("list of strings")))
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Turns automatic deployment on (resuming after deployment history row `resumed_after`) or off.
pub async fn set_auto_deploy(
    id: i64,
    enabled: bool,
    resumed_after: i64,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE instances SET auto_deploy = ?2, auto_deploy_resumed_after = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(i64::from(enabled))
        .bind(resumed_after)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Stores the check run whose success gates an automatic deployment; `None` deploys every new head.
pub async fn set_merge_check(id: i64, merge_check: Option<&str>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE instances SET auto_deploy_merge_check = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(merge_check)
        .bind(ts(now))
        .statement()
        .await?;
    Ok(())
}

/// Stores the last automatic deployment tick's result. It changes no `updated_at`: the tick reads, it changes nothing.
pub async fn set_auto_deploy_state(id: i64, state: &Value) -> Result<()> {
    sql("UPDATE instances SET auto_deploy_state = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(state.to_string())
        .statement()
        .await?;
    Ok(())
}

/// Active production Instances with automatic deployment on, in id order.
pub async fn auto_deploying() -> Result<Vec<Instance>> {
    let rows = sql(concat!(
        "SELECT ",
        columns!(),
        " FROM instances WHERE kind = ?1 AND auto_deploy = 1 AND status = ?2 ORDER BY id"
    ))?
    .bind(kind::PRODUCTION)
    .bind(status::ACTIVE)
    .select()
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(load(r).await?);
    }
    Ok(out)
}

/// The project's production Instance on `node`, if any.
pub async fn production_on(project_id: i64, node: &str) -> Result<Option<i64>> {
    sql("SELECT id FROM instances WHERE project_id = ?1 AND node = ?2 AND kind = ?3")?
        .bind(project_id)
        .bind(node)
        .bind(kind::PRODUCTION)
        .scalar()
        .await
}

pub async fn set_seed(id: i64, snapshot: &str, commit: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE instances SET seed_snapshot = ?2, seed_commit = ?3, updated_at = ?4 WHERE id = ?1",
    )?
    .bind(id)
    .bind(snapshot)
    .bind(commit)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Replaces the Instance's stored `.env` values.
pub async fn set_environment(
    id: i64,
    environment: &Map<String, Value>,
    now: DateTime<Utc>,
) -> Result<()> {
    laravel::db::transaction(async |_| {
        sql("DELETE FROM instance_environment WHERE instance_id = ?1")?
            .bind(id)
            .delete()
            .await?;
        for (key, value) in environment {
            put_environment(id, key, value).await?;
        }
        sql("UPDATE instances SET updated_at = ?2 WHERE id = ?1")?
            .bind(id)
            .bind(ts(now))
            .update()
            .await?;
        Ok(())
    })
    .await
}

pub async fn set_power(id: i64, power: &str, now: DateTime<Utc>) -> Result<()> {
    set_power_state(id, power, now, WakeActivity::Count).await
}

/// Updates an Instance's power state (`awake` or `asleep`) and its sleep/wake timestamps.
pub async fn set_power_state(
    id: i64,
    next_power: &str,
    now: DateTime<Utc>,
    activity: WakeActivity,
) -> Result<()> {
    let ts_now = ts(now);
    if next_power == power::ASLEEP {
        sql("UPDATE instances SET power = ?2, slept_at = ?3, updated_at = ?3 WHERE id = ?1")?
            .bind(id)
            .bind(next_power)
            .bind(&ts_now)
            .update()
            .await?;
    } else if activity == WakeActivity::Count {
        sql(
            "UPDATE instances SET power = ?2, last_woken_at = ?3, slept_at = NULL, updated_at = ?3 WHERE id = ?1",
        )?
        .bind(id)
        .bind(next_power)
        .bind(&ts_now)
        .update()
        .await?;
    } else {
        sql("UPDATE instances SET power = ?2, slept_at = NULL, updated_at = ?3 WHERE id = ?1")?
            .bind(id)
            .bind(next_power)
            .bind(&ts_now)
            .update()
            .await?;
    }
    Ok(())
}

/// Sets or clears an Instance's `never_sleep` override (`None` restores the service-based default).
pub async fn set_never_sleep(
    id: i64,
    never_sleep: Option<bool>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE instances SET never_sleep = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(never_sleep.map(i64::from))
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Active Instances considered by the idle sleep sweep, in id order.
pub async fn list_active_for_sweep() -> Result<Vec<Instance>> {
    let rows = sql(concat!(
        "SELECT ",
        columns!(),
        " FROM instances WHERE status = ?1 ORDER BY id"
    ))?
    .bind(status::ACTIVE)
    .select()
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(row(r)?);
    }
    Ok(out)
}

/// Active asleep production Instances with a live release, in id order (for due-Schedule wake checks).
pub async fn list_asleep_production() -> Result<Vec<Instance>> {
    let rows = sql(concat!(
        "SELECT ",
        columns!(),
        " FROM instances WHERE kind = ?1 AND status = ?2 AND power = ?3 AND release_live IS NOT NULL ORDER BY id"
    ))?
    .bind(kind::PRODUCTION)
    .bind(status::ACTIVE)
    .bind(power::ASLEEP)
    .select()
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(row(r)?);
    }
    Ok(out)
}

/// Records a transfer's move: the Instance, its Processes and its Routes now live on `node` in `container` at `address`,
/// awake. A default's seed snapshot stays behind on the source, so it is no longer recorded.
pub async fn move_to(
    id: i64,
    node: &str,
    container: &str,
    address: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let now = ts(now);
    laravel::db::transaction(async |_| {
        sql("UPDATE instances SET node = ?2, container = ?3, address = ?4, power = 'awake', seed_snapshot = NULL,
             seed_commit = NULL, updated_at = ?5 WHERE id = ?1")?
        .bind(id)
        .bind(node)
        .bind(container)
        .bind(address)
        .bind(&now)
        .update()
        .await?;
        sql("UPDATE processes SET node = ?2, updated_at = ?3 WHERE instance_id = ?1")?
            .bind(id)
            .bind(node)
            .bind(&now)
            .update()
            .await?;
        sql("UPDATE routes SET node = ?2, updated_at = ?3 WHERE instance_id = ?1")?
            .bind(id)
            .bind(node)
            .bind(&now)
            .update()
            .await?;
        Ok(())
    })
    .await
}

/// Records instance:rename: the branch the checkout follows and the domain of its own Route.
pub async fn rename(
    id: i64,
    branch: Option<&str>,
    domain: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE instances SET branch = coalesce(?2, branch), domain = coalesce(?3, domain), updated_at = ?4
         WHERE id = ?1")?
    .bind(id)
    .bind(branch)
    .bind(domain)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

pub async fn delete(id: i64) -> Result<()> {
    sql("DELETE FROM instances WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

/// How many Instances were copied from the default `id`.
pub async fn copies(id: i64) -> Result<i64> {
    sql("SELECT COUNT(*) FROM instances WHERE source_instance_id = ?1")?
        .bind(id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

/// How many Instances the Project has.
pub async fn count_for_project(project_id: i64) -> Result<i64> {
    sql("SELECT COUNT(*) FROM instances WHERE project_id = ?1")?
        .bind(project_id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

/// Whether an Operation of `kinds` still runs for the Instance.
pub async fn busy(id: i64, kinds: &[&str]) -> Result<bool> {
    let kinds = Value::from(kinds.to_vec()).to_string();
    sql("SELECT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
             AND kind IN (SELECT value FROM json_each(?2)) AND json_extract(params, '$.instance_id') = ?1)")?.bind(id).bind(kinds).scalar().await?.ok_or_else(|| laravel::Error::msg("query returned no row"))
}

// ---- setup steps ----

/// One named setup step of a Project. Its command may hold secrets: it is stored encrypted and never logged.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SetupStep {
    pub name: String,
    pub command: String,
    pub timeout_seconds: i64,
    /// Workspace paths whose Git object IDs decide whether a deploy runs the step again.
    pub inputs: Vec<String>,
}

/// The Project's setup steps in run order.
pub async fn setup_steps(project_id: i64) -> Result<Vec<SetupStep>> {
    sql("SELECT name, command, timeout_seconds, inputs FROM project_setup_steps WHERE project_id = ?1 ORDER BY position")?.bind(project_id).select().await?.iter().map(|r| {
        let inputs: String = r.try_get(3)?;
        Ok(SetupStep {
            name: r.try_get(0)?,
            command: r.try_get::<Encrypted<String>>(1)?.into_inner(),
            timeout_seconds: r.try_get(2)?,
            inputs: serde_json::from_str(&inputs).map_err(|e| laravel::Error::msg(format!("setup step inputs: {e}")))?,
        })
    }).collect()
}

/// Replaces the Project's setup steps with `steps`, in order.
pub async fn save_setup_steps(project_id: i64, steps: &[SetupStep]) -> Result<()> {
    laravel::db::transaction(async |_| {
        sql("DELETE FROM project_setup_steps WHERE project_id = ?1")?.bind(project_id).update().await?;
        for (position, s) in steps.iter().enumerate() {
            sql("INSERT INTO project_setup_steps (project_id, position, name, command, timeout_seconds, inputs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?.bind(project_id).bind(position as i64).bind(&s.name).bind(&encrypt(s.command.clone()).await?).bind(s.timeout_seconds).bind(Value::from(s.inputs.clone()).to_string()).update().await?;
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::{
        self,
        projects::{ProjectFields, insert_project},
    };

    pub(crate) async fn project(slug: &str) -> i64 {
        let f = ProjectFields {
            name: slug.into(),
            slug: slug.into(),
            code: slug.to_uppercase()[..3].into(),
            kind: "laravel-app".into(),
            repository_url: Some(format!("https://github.com/a/{slug}")),
            repository_identity: Some(format!("github.com/a/{slug}")),
            source_access: "github_app".into(),
            default_branch: Some("main".into()),
            root: Some("public".into()),
            node: None,
            instructions: None,
        };
        insert_project(&f, Utc::now()).await.unwrap().id
    }

    /// A node `n1`, a Project `slug` and its production Instance `production` on it. Answers the Instance's id.
    pub(crate) async fn instance(slug: &str) -> i64 {
        if db::get_node("n1").await.unwrap().is_none() {
            db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        }
        let p = project(slug).await;
        let i = insert(&new(p, "production", None), Utc::now())
            .await
            .unwrap();
        set_production(i.id, i.id, "main", &"c".repeat(40), Utc::now())
            .await
            .unwrap();
        i.id
    }

    fn new(project_id: i64, name: &str, source: Option<i64>) -> NewInstance {
        NewInstance {
            project_id,
            node: "n1".into(),
            name: name.into(),
            branch: None,
            root: None,
            domain: None,
            source_instance_id: source,
            environment: Map::from_iter([("APP_KEY".into(), Value::from("k"))]),
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn instances_count_for_their_project_and_default() {
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let p = project("shop").await;
        let d = insert(&new(p, DEFAULT, None), Utc::now()).await.unwrap();
        assert_eq!(d.status, status::CREATING);
        assert_eq!(d.environment["APP_KEY"], "k");
        let c = insert(&new(p, "feature", Some(d.id)), Utc::now())
            .await
            .unwrap();
        assert_eq!(count_for_project(p).await.unwrap(), 2);
        assert_eq!(
            crate::db::projects::project_instance_count(p)
                .await
                .unwrap(),
            2
        );
        assert_eq!(copies(d.id).await.unwrap(), 1);
        assert!(insert(&new(p, "feature", None), Utc::now()).await.is_err());
        assert_eq!(by_name(p, "feature").await.unwrap().unwrap().id, c.id);
        let page = list(
            &Filter {
                after: Some(d.id),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
        assert_eq!(page.len(), 1);
        // A Project with Instances cannot be deleted.
        assert!(crate::db::projects::delete_project(p).await.is_err());
        delete(c.id).await.unwrap();
        // A destroyed Instance's id never comes back.
        let again = insert(&new(p, "feature", Some(d.id)), Utc::now())
            .await
            .unwrap();
        assert!(again.id > c.id);
        delete(again.id).await.unwrap();
        delete(d.id).await.unwrap();
        assert_eq!(count_for_project(p).await.unwrap(), 0);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn busy_reads_running_operations_of_the_instance() {
        let op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: "instance.create".into(),
            input: serde_json::json!({"instance_id": 4}),
            status: db::Status::Running,
            result: None,
            error: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        db::insert_operation(&op).await.unwrap();
        assert!(
            busy(4, &["instance.create", "instance.destroy"])
                .await
                .unwrap()
        );
        assert!(!busy(5, &["instance.create"]).await.unwrap());
        assert!(!busy(4, &["instance.destroy"]).await.unwrap());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn setup_steps_keep_their_order_and_store_commands_encrypted() {
        let p = project("shop").await;
        let steps = vec![
            SetupStep {
                name: "b".into(),
                command: "composer install --token=s3cret".into(),
                timeout_seconds: 10,
                inputs: vec!["composer.lock".into()],
            },
            SetupStep {
                name: "a".into(),
                command: "y".into(),
                timeout_seconds: 20,
                inputs: Vec::new(),
            },
        ];
        save_setup_steps(p, &steps).await.unwrap();
        assert_eq!(setup_steps(p).await.unwrap(), steps);
        for r in sql("SELECT command FROM project_setup_steps")
            .unwrap()
            .select()
            .await
            .unwrap()
        {
            let raw: String = r.try_get(0).unwrap();
            assert!(!raw.contains("s3cret") && !raw.contains("composer") && raw != "y");
        }
        crate::db::projects::delete_project(p).await.unwrap();
        assert!(setup_steps(p).await.unwrap().is_empty());
    }

    #[test]
    fn never_sleep_defaults_on_for_powersync_and_respects_explicit_override() {
        let none: Vec<AttachedNodeService> = Vec::new();
        let ps = vec![AttachedNodeService {
            kind: "powersync".into(),
        }];
        let other = vec![AttachedNodeService {
            kind: "redis".into(),
        }];
        assert!(!default_never_sleep(&none));
        assert!(!default_never_sleep(&other));
        assert!(default_never_sleep(&ps));

        assert!(effective_never_sleep(None, &ps));
        assert!(!effective_never_sleep(None, &none));
        assert!(!effective_never_sleep(Some(false), &ps));
        assert!(effective_never_sleep(Some(true), &none));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn power_state_and_never_sleep_persist_and_preserve_activity_on_schedule_wake() {
        let id = instance("sleepdb").await;
        let t1 = Utc::now() - chrono::TimeDelta::hours(2);
        let t2 = Utc::now() - chrono::TimeDelta::hours(1);
        let t3 = Utc::now();

        set_never_sleep(id, Some(true), t1).await.unwrap();
        assert_eq!(get(id).await.unwrap().unwrap().never_sleep, Some(true));
        set_never_sleep(id, None, t1).await.unwrap();
        assert_eq!(get(id).await.unwrap().unwrap().never_sleep, None);

        set_power_state(id, power::AWAKE, t1, WakeActivity::Count)
            .await
            .unwrap();
        let after_count = get(id).await.unwrap().unwrap();
        assert_eq!(after_count.power, power::AWAKE);
        assert!(after_count.last_woken_at.is_some());

        set_power_state(id, power::ASLEEP, t2, WakeActivity::Preserve)
            .await
            .unwrap();
        let asleep = get(id).await.unwrap().unwrap();
        assert_eq!(asleep.power, power::ASLEEP);
        assert!(asleep.slept_at.is_some());
        assert_eq!(asleep.last_woken_at, after_count.last_woken_at);

        // Schedule wake preserves last_woken_at so the HTTP idle window is not reset.
        set_power_state(id, power::AWAKE, t3, WakeActivity::Preserve)
            .await
            .unwrap();
        let preserved = get(id).await.unwrap().unwrap();
        assert_eq!(preserved.power, power::AWAKE);
        assert!(preserved.slept_at.is_none());
        assert_eq!(preserved.last_woken_at, after_count.last_woken_at);
    }
}
