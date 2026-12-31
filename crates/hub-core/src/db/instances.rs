//! Instances and their Projects' setup steps.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use laravel::db::Row;

use super::{
    Encrypted, Result, encrypt, nested_fleets::task_slot_weight, sql, time, ts, websockets,
};
use crate::realtime::{self, Record};
use serde::Serialize;
use serde_json::{Map, Value};

/// The name of a Project's default Instance, its seed.
pub const DEFAULT: &str = "default";
/// An opt-in native build of a web project's default. It has its own Linux container
/// and seed, but follows the primary's deployment decision.
pub const ARM_DEFAULT: &str = "default-aarch64";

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

/// Whether a macOS VM's Remote Control accepts viewers, as its state link reports it.
pub mod remote_control {
    pub const READY: &str = "ready";
    pub const NOT_READY: &str = "not_ready";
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
    /// Optional separate `app-prod` node for a split production Instance's builds, Processes and Schedules.
    pub worker_node: Option<String>,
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
    /// The `.env` values the Hub rendered. Secrets: never shown or logged.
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
    /// Automatic deployment policy and status.
    pub auto_deploy: AutoDeploy,
    /// `awake`, or `asleep` after instance:sleep until a wake.
    pub power: String,
    /// Effective idle sleep exemption, including the default for attached Node services.
    pub never_sleep: bool,
    /// Effective `FrankenPHP` metrics setting. Defaults to enabled for production.
    pub metrics: bool,
    /// The Instance's PHP minor override; `None` takes its Project's.
    pub php_version: Option<String>,
    /// The Instance's Bun minor override; `None` takes its Project's.
    pub bun_version: Option<String>,
    /// A macOS VM's IPv4 address, as its state link last reported it; `None` until a link reported one.
    pub ip: Option<String>,
    /// Whether a macOS VM's Remote Control accepts viewers ([`remote_control`]), as its state link last reported it;
    /// `None` for an Instance whose link never opened.
    pub remote_control: Option<String>,
}

/// Automatic deployment policy for production and development default Instances. The deployment history
/// row it resumed after (manual deploys and rollbacks after it pause it), and the last tick's result.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AutoDeploy {
    pub enabled: bool,
    pub merge_check: Option<String>,
    pub resumed_after: i64,
    pub state: Option<Value>,
}

impl Instance {
    /// The branch a deploy follows. Production can override the branch it was created from.
    pub fn deployment_branch(&self) -> Option<&str> {
        if self.is_production() {
            self.deployment_branch.as_deref().or(self.branch.as_deref())
        } else {
            self.branch.as_deref()
        }
    }

    /// Whether this type of Instance supports manual and automatic deployment.
    pub fn supports_deploy(&self) -> bool {
        self.is_production() || self.is_default()
    }

    /// The commit last deployed or checked out during default Instance creation.
    pub fn deployed_commit(&self) -> Option<&str> {
        if self.is_production() {
            self.release_live.as_deref()
        } else {
            self.seed_commit
                .as_deref()
                .or(self.starting_commit.as_deref())
        }
    }

    pub fn is_arm_default(&self) -> bool {
        self.name == ARM_DEFAULT && !self.is_production() && self.source_instance_id.is_none()
    }

    pub fn has_own_seed(&self) -> bool {
        self.is_default() || self.is_arm_default()
    }

    pub fn is_default(&self) -> bool {
        self.name == DEFAULT && !self.is_production()
    }

    pub fn is_production(&self) -> bool {
        self.kind == kind::PRODUCTION
    }

    /// The node running this Instance's Processes and Schedules: `worker_node` when split, else `node`.
    pub fn effective_worker_node(&self) -> &str {
        self.worker_node.as_deref().unwrap_or(&self.node)
    }

    /// Whether this production Instance splits build/worker execution onto a separate node.
    pub fn is_split(&self) -> bool {
        self.worker_node.is_some()
    }
}

/// Whether Instance `$id` of a query is restricted for an owner whose Instance is a task Instance
/// ([`RestrictedGuestOwner::is_task`]).
macro_rules! task_guest {
    ($id:literal) => {
        concat!(
            "EXISTS (
             SELECT 1 FROM instance_restricted_guests AS r
             WHERE r.owner IN ('task', 'schedule_run') AND r.instance_id = ",
            $id,
            ")"
        )
    };
}
macro_rules! never_sleep {
    () => {
        "COALESCE(never_sleep, EXISTS (
            SELECT 1 FROM instance_node_service_targets AS target
            JOIN processes AS service ON service.id = target.process_id
            WHERE target.instance_id = instances.id
              AND (instances.kind = 'development'
                   OR service.name = 'powersync' OR service.name GLOB 'powersync-*')
        ))"
    };
}

macro_rules! effective_metrics {
    () => {
        "COALESCE(metrics, kind = 'production')"
    };
}

/// The `instances` columns [`row`] reads, in its order.
macro_rules! columns {
    () => {
        concat!("id, project_id, (SELECT name FROM nodes WHERE id = node), name, branch, root, domain, status, container, address, starting_commit, \
         source_instance_id, seed_snapshot, seed_commit, created_at, updated_at, kind, candidate_instance_id, \
         release_live, release_old, release_artifact, deployment_branch, shared_paths, auto_deploy, \
         auto_deploy_merge_check, auto_deploy_resumed_after, auto_deploy_state, power, ", never_sleep!(), ", \
         php_version, bun_version, (SELECT name FROM nodes WHERE id = worker_node), ", effective_metrics!(), ", ip, remote_control")
    };
}

/// An Instance row without its environment; [`load`] reads that from `instance_environment`.
fn row(r: &Row) -> Result<Instance> {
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
        never_sleep: r.try_get::<i64>(28)? != 0,
        php_version: r.try_get(29)?,
        bun_version: r.try_get(30)?,
        worker_node: r.try_get(31)?,
        metrics: r.try_get::<i64>(32)? != 0,
        ip: r.try_get(33)?,
        remote_control: r.try_get(34)?,
    })
}

/// Sets or clears a production Instance's build/worker node, and keeps any pre-release Process records aligned with
/// `effective_worker_node()`. What is on record about the worker's websocket listener is the former node's, a doubt and the paths
/// kept for it included. No release serves there, so none of it is the next one's and it goes. The same node keeps it.
pub async fn set_worker_node(id: i64, worker_node: Option<&str>, now: DateTime<Utc>) -> Result<()> {
    let now = ts(now);
    crate::db::transaction(async |_| {
        let moves = sql("SELECT worker_node IS NOT (SELECT id FROM nodes WHERE name = ?2) FROM instances WHERE id = ?1")?
            .bind(id)
            .bind(worker_node)
            .scalar::<bool>()
            .await?;
        if moves == Some(true) {
            websockets::bind(id, websockets::Side::Worker, &websockets::Binding::None).await?;
        }
        sql("UPDATE instances SET worker_node = COALESCE((SELECT id FROM nodes WHERE name = ?2), ?2), updated_at = ?3 WHERE id = ?1")?
            .bind(id)
            .bind(worker_node)
            .bind(&now)
            .update()
            .await?;
        realtime::updated(Record::Instance(id)).await?;
        let processes = sql("UPDATE processes
             SET node = COALESCE((SELECT id FROM nodes WHERE name = ?2), (SELECT node FROM instances WHERE id = ?1)), updated_at = ?3
             WHERE instance_id = ?1
               AND node != COALESCE((SELECT id FROM nodes WHERE name = ?2), (SELECT node FROM instances WHERE id = ?1))
             RETURNING id")?
        .bind(id)
        .bind(worker_node)
        .bind(&now)
        .select()
        .await?;
        for p in &processes {
            realtime::updated(Record::Process(p.try_get(0)?)).await?;
        }
        Ok(())
    })
    .await
}

/// Sets the Instance's PHP and Bun minor overrides; `None` takes the Project's minor.
pub async fn set_runtime(
    id: i64,
    php_version: Option<&str>,
    bun_version: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE instances SET php_version = ?2, bun_version = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(php_version)
        .bind(bun_version)
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Instance(id)).await
}

/// The PHP and Bun minors Instance `id` runs with: its overrides, else its Project's.
pub async fn selection(id: i64) -> Result<Option<orbit_proto::runtimes::Selection>> {
    sql(
        "SELECT COALESCE(i.php_version, p.php_version), COALESCE(i.bun_version, p.bun_version)
         FROM instances AS i JOIN projects AS p ON p.id = i.project_id WHERE i.id = ?1",
    )?
    .bind(id)
    .select_one()
    .await?
    .map(|r| {
        Ok(orbit_proto::runtimes::Selection {
            php: r.try_get(0)?,
            bun: r.try_get(1)?,
        })
    })
    .transpose()
}

/// The PHP and Bun minors node `node` serves: the default PHP minor and the minors every Instance it holds runs with,
/// whatever the Instance's status, so a retained or sleeping Instance keeps its runtime.
pub async fn node_runtimes(node: &str) -> Result<orbit_proto::runtimes::NodeRuntimes> {
    let rows = sql(
        "SELECT COALESCE(i.php_version, p.php_version), COALESCE(i.bun_version, p.bun_version)
         FROM instances AS i JOIN projects AS p ON p.id = i.project_id
         WHERE i.node = (SELECT id FROM nodes WHERE name = ?1) OR i.worker_node = (SELECT id FROM nodes WHERE name = ?1)",
    )?
    .bind(node)
    .select()
    .await?;
    let selections = rows
        .iter()
        .map(|r| {
            Ok(orbit_proto::runtimes::Selection {
                php: r.try_get(0)?,
                bun: r.try_get(1)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(orbit_proto::runtimes::NodeRuntimes::serving(&selections))
}

/// Sets the Instance's idle sleep override. A missing value follows its service-based default.
pub async fn set_never_sleep(id: i64, value: Option<bool>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE instances SET never_sleep = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(value.map(i64::from))
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Instance(id)).await
}

/// Sets or clears the Instance's `FrankenPHP` metrics override.
pub async fn set_metrics(id: i64, value: Option<bool>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE instances SET metrics = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(value.map(i64::from))
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Instance(id)).await
}

/// Returns awake web Instances eligible for `FrankenPHP` scraping on this node.
pub(crate) async fn metrics_web_instances(node: &str) -> Result<Vec<i64>> {
    sql(concat!(
        "SELECT id FROM instances WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status = 'active'
         AND power = 'awake' AND (address IS NOT NULL OR release_live IS NOT NULL)
         AND ",
        effective_metrics!(),
        " != 0 ORDER BY id"
    ))?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|row| row.try_get(0))
    .collect()
}

/// Reads the current idle sleep policy for an active Instance on its own node.
/// The restricted Instance of a task or a schedule run is never eligible for HTTP-idle sleep: its work runs over Conn
/// RPC without generating Caddy HTTP traffic, and task parking is managed exclusively by the tasks extension. One that a
/// caller created sleeps as any feature Instance.
pub async fn allows_idle_sleep(id: i64, node: &str) -> Result<bool> {
    Ok(sql(concat!(
        "SELECT NOT ",
        never_sleep!(),
        " FROM instances
         WHERE id = ?1
           AND node = (SELECT id FROM nodes WHERE name = ?2)
           AND status = 'active'
           AND NOT ",
        task_guest!("instances.id")
    ))?
    .bind(id)
    .bind(node)
    .scalar::<i64>()
    .await?
        == Some(1))
}

/// Reads the explicit `never_sleep` override column (`None` inherits the Node service default).
pub async fn never_sleep_override(id: i64) -> Result<Option<bool>> {
    let raw = sql("SELECT never_sleep FROM instances WHERE id = ?1")?
        .bind(id)
        .scalar::<Option<i64>>()
        .await?
        .flatten();
    Ok(raw.map(|v| v != 0))
}

/// Classifies an Instance for authoritative Linux development `default` automatic sleep on `node`.
/// Returns `Ineligible` for non-defaults, inactive rows, wrong node, production, or macOS VMs;
/// `Exempt` when `never_sleep` is effectively true (explicit override or attached Node service);
/// `Eligible` otherwise.
pub async fn default_auto_sleep_policy(
    id: i64,
    node: &str,
) -> Result<orbit_proto::DefaultSleepPolicy> {
    let never_sleep = sql(concat!(
        "SELECT ",
        never_sleep!(),
        " FROM instances
         WHERE id = ?1
           AND node = (SELECT id FROM nodes WHERE name = ?2)
           AND status = 'active'
           AND kind = 'development'
           AND (name = 'default' OR (name = 'default-aarch64' AND source_instance_id IS NULL))
           AND NOT EXISTS (SELECT 1 FROM instance_vm_templates WHERE instance_id = instances.id)"
    ))?
    .bind(id)
    .bind(node)
    .scalar::<i64>()
    .await?;
    Ok(match never_sleep {
        Some(0) => orbit_proto::DefaultSleepPolicy::Eligible,
        Some(_) => orbit_proto::DefaultSleepPolicy::Exempt,
        None => orbit_proto::DefaultSleepPolicy::Ineligible,
    })
}

/// Reads whether an Instance is an active authoritative Linux development `default` on `node`
/// that allows automatic sleep (honoring explicit `never_sleep` overrides and attached Node services).
pub async fn allows_default_auto_sleep(id: i64, node: &str) -> Result<bool> {
    Ok(default_auto_sleep_policy(id, node).await? == orbit_proto::DefaultSleepPolicy::Eligible)
}

/// The Instance with its `.env` values.
async fn load(r: &Row) -> Result<Instance> {
    let mut i = row(r)?;
    i.environment = environment(i.id).await?;
    Ok(i)
}

/// The Instance's `.env` values, one row per key.
/// Lightweight lifecycle and power state of an Instance for Process admission checks, without
/// loading or decrypting `instance_environment`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetState {
    pub status: String,
    pub kind: String,
    pub power: String,
}

impl TargetState {
    pub fn is_production(&self) -> bool {
        self.kind == kind::PRODUCTION
    }
}

/// Reads the lifecycle status, kind, and power state of Instance `id`.
pub async fn target_state(id: i64) -> Result<Option<TargetState>> {
    sql("SELECT status, kind, power FROM instances WHERE id = ?1")?
        .bind(id)
        .select_one()
        .await?
        .map(|r| {
            Ok(TargetState {
                status: r.try_get(0)?,
                kind: r.try_get(1)?,
                power: r.try_get(2)?,
            })
        })
        .transpose()
}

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
pub async fn put_environment(id: i64, key: &str, value: &Value) -> Result<()> {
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

/// Removes one stored `.env` key from an Instance.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn delete_environment(id: i64, key: &str) -> Result<()> {
    sql("DELETE FROM instance_environment WHERE instance_id = ?1 AND key = ?2")?
        .bind(id)
        .bind(key)
        .delete()
        .await?;
    Ok(())
}

/// What a create records before its Operation starts.
#[derive(Debug, Clone)]
pub struct NewInstance {
    pub project_id: i64,
    pub node: String,
    pub worker_node: Option<String>,
    pub name: String,
    pub branch: Option<String>,
    pub root: Option<String>,
    pub domain: Option<String>,
    pub source_instance_id: Option<i64>,
    pub environment: Map<String, Value>,
}

pub async fn insert(n: &NewInstance, now: DateTime<Utc>) -> Result<Instance> {
    let now = ts(now);
    let id = crate::db::transaction(async |_| {
        let id = sql("INSERT INTO instances (project_id, node, worker_node, name, branch, root, domain, status, source_instance_id,
                 created_at, updated_at)
             VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), COALESCE((SELECT id FROM nodes WHERE name = ?3), ?3), ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10) RETURNING id")?
        .bind(n.project_id)
        .bind(&n.node)
        .bind(&n.worker_node)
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
        realtime::created(Record::Instance(id)).await?;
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

/// An Instance's lifecycle record with its task markers, without its `.env` values.
#[derive(Debug, Clone)]
pub struct TaskCopy {
    pub id: i64,
    pub project_id: i64,
    pub node: String,
    pub name: String,
    pub branch: Option<String>,
    pub domain: Option<String>,
    pub production: bool,
    pub restricted: bool,
    pub status: String,
    pub power: String,
    pub starting_commit: Option<String>,
    pub vm_template: Option<String>,
}

/// The Instances of `ids` and those that `named` finds by Project and name, in one query.
pub async fn records(ids: &[i64], named: &[(i64, String)]) -> Result<Vec<TaskCopy>> {
    sql("SELECT i.id, i.project_id, (SELECT name FROM nodes WHERE id = i.node), i.name, i.branch, i.domain, i.kind = ?3,
                EXISTS (SELECT 1 FROM instance_restricted_guests g WHERE g.instance_id = i.id),
                i.status, i.power, i.starting_commit,
                (SELECT v.template FROM instance_vm_templates v WHERE v.instance_id = i.id)
         FROM instances i
         WHERE i.id IN (SELECT value FROM json_each(?1))
            OR (i.project_id, i.name) IN (
                SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(?2))")?
    .bind(super::json_list(ids)?)
    .bind(super::json_list(named)?)
    .bind(kind::PRODUCTION)
    .select()
    .await?
    .iter()
    .map(|r| {
        Ok(TaskCopy {
            id: r.try_get(0)?,
            project_id: r.try_get(1)?,
            node: r.try_get(2)?,
            name: r.try_get(3)?,
            branch: r.try_get(4)?,
            domain: r.try_get(5)?,
            production: r.try_get(6)?,
            restricted: r.try_get(7)?,
            status: r.try_get(8)?,
            power: r.try_get(9)?,
            starting_commit: r.try_get(10)?,
            vm_template: r.try_get(11)?,
        })
    })
    .collect()
}

/// The default branch of `project`: the one it names, else the one its default Instance follows. `None` while neither
/// is known.
pub async fn default_branch(project: &super::projects::Project) -> Result<Option<String>> {
    if let Some(branch) = project.default_branch.as_ref().filter(|b| !b.is_empty()) {
        return Ok(Some(branch.clone()));
    }
    Ok(by_name(project.id, DEFAULT).await?.and_then(|i| i.branch))
}

/// Native development builds that may have missed a deployment during a restart or outage.
pub async fn arm_builds(node: Option<&str>) -> Result<Vec<i64>> {
    sql(
        "SELECT id FROM instances WHERE name = ?1 AND status = 'active'
         AND kind = 'development' AND source_instance_id IS NULL
         AND (?2 IS NULL OR node = (SELECT id FROM nodes WHERE name = ?2))",
    )?
    .bind(ARM_DEFAULT)
    .bind(node)
    .select()
    .await?
    .iter()
    .map(|row| row.try_get(0))
    .collect()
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
         WHERE (?1 IS NULL OR project_id = ?1) AND (?2 IS NULL OR node = (SELECT id FROM nodes WHERE name = ?2)) AND (?3 IS NULL OR id > ?3)
         ORDER BY id LIMIT ?4"))?.bind(f.project_id).bind(f.node).bind(f.after).bind(limit as i64).select().await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(load(r).await?);
    }
    Ok(out)
}

/// Who a restricted Instance is for. It never changes, and the guest credential restrictions are the same for all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestrictedGuestOwner {
    /// A task: the copy or macOS VM that the tasks extension cloned.
    Task,
    /// The run of a `workflow` Project schedule.
    ScheduleRun,
    /// The caller of `instance:create`, who named it: a feature Instance without guest credentials.
    Caller,
}

impl RestrictedGuestOwner {
    fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::ScheduleRun => "schedule_run",
            Self::Caller => "caller",
        }
    }

    /// Whether its Instance is a task Instance: on Linux it takes `task_slots`. [`task_guest!`] says the same in SQL.
    pub fn is_task(self) -> bool {
        match self {
            Self::Task | Self::ScheduleRun => true,
            Self::Caller => false,
        }
    }
}

/// Disables guest credentials as part of the Instance's admission transaction, for `owner`.
pub async fn restrict_guest(id: i64, owner: RestrictedGuestOwner) -> Result<()> {
    sql("INSERT INTO instance_restricted_guests (instance_id, owner) VALUES (?1, ?2)")?
        .bind(id)
        .bind(owner.as_str())
        .statement()
        .await?;
    Ok(())
}

/// Who restricted Instance `id` is for; none for an unrestricted one.
pub async fn guest_owner(id: i64) -> Result<Option<RestrictedGuestOwner>> {
    sql("SELECT owner FROM instance_restricted_guests WHERE instance_id = ?1")?
        .bind(id)
        .scalar::<String>()
        .await?
        .map(|owner| match owner.as_str() {
            "task" => Ok(RestrictedGuestOwner::Task),
            "schedule_run" => Ok(RestrictedGuestOwner::ScheduleRun),
            "caller" => Ok(RestrictedGuestOwner::Caller),
            _ => Err(laravel::Error::msg("unknown restricted guest owner")),
        })
        .transpose()
}

/// Whether Instance `id` has guest credential restrictions, whoever it is for.
pub async fn restricted_guest(id: i64) -> Result<bool> {
    Ok(
        sql("SELECT 1 FROM instance_restricted_guests WHERE instance_id = ?1")?
            .bind(id)
            .select_one()
            .await?
            .is_some(),
    )
}

/// Records the `VMPal` template a macOS Instance is cloned from.
pub async fn set_vm_template(id: i64, template: &str) -> Result<()> {
    sql("INSERT INTO instance_vm_templates (instance_id, template) VALUES (?1, ?2)")?
        .bind(id)
        .bind(template)
        .statement()
        .await?;
    Ok(())
}

/// The `VMPal` template of a macOS Instance; none for a Linux Instance.
pub async fn vm_template(id: i64) -> Result<Option<String>> {
    sql("SELECT template FROM instance_vm_templates WHERE instance_id = ?1")?
        .bind(id)
        .scalar::<String>()
        .await
}

/// A failed Instance alone is insufficient: a failed rollback can leave its VM running.
/// Only the latest create's completed refusal before or at the clone (the VM limit, or a template not verified for the
/// approved provider CLIs) permits a fresh placement.
pub async fn vm_create_refused(id: i64) -> Result<bool> {
    let create = super::latest_instance_operation(id, crate::operations::instances::CREATE).await?;
    Ok(create.is_some_and(|op| {
        op.status == super::Status::Failed
            && matches!(
                op.error_code.as_deref(),
                Some(
                    orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED
                        | orbit_proto::instance::INSTANCE_VM_TEMPLATE_UNVERIFIED
                )
            )
    }))
}

/// One snapshot of every Instance on an enrolled Node, including in-flight and parked VMs.
/// A left join distinguishes an empty inventory from a removed or revoked Node.
pub(crate) async fn inventory_ids(node: &str) -> Result<Vec<u64>> {
    let rows = sql(
        "SELECT i.id FROM nodes n LEFT JOIN instances i ON i.node = n.id
         WHERE n.name = ?1 AND n.nats_key IS NOT NULL ORDER BY i.id",
    )?
    .bind(node)
    .select()
    .await?;
    if rows.is_empty() {
        return Err(laravel::Error::msg(
            "Instance inventory requires an enrolled Node",
        ));
    }
    let mut ids = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(id) = row.try_get::<Option<i64>>(0)? {
            if id <= 0 {
                return Err(laravel::Error::msg("invalid Instance ID"));
            }
            ids.push(id.unsigned_abs());
        }
    }
    Ok(ids)
}

/// How many task VMs each node holds, of all nodes that hold any, in one query. A task runner gets its `VMPal` clone
/// record at admission, before the VM boots.
pub async fn task_vm_counts() -> Result<HashMap<String, usize>> {
    sql(
        "SELECT (SELECT name FROM nodes WHERE id = i.node), COUNT(*) FROM instances i JOIN instance_vm_templates v ON v.instance_id = i.id
         WHERE i.kind != ?1 AND i.status IN (?2, ?3) GROUP BY i.node",
    )?
    .bind(kind::PRODUCTION)
    .bind(status::CREATING)
    .bind(status::ACTIVE)
    .select()
    .await?
    .iter()
    .map(|r| {
        let count: i64 = r.try_get(1)?;
        Ok((r.try_get(0)?, usize::try_from(count).unwrap_or(0)))
    })
    .collect()
}

/// The `instances AS i` identity filter for a Linux task Instance eligible to hold a `task_slots`
/// slot. The owner of its restriction ([`task_guest!`]) is what makes it a task Instance: core
/// writes it in the create transaction, so a feature Instance never matches, also not a restricted
/// one that a caller created. Binds `?2` production kind and `?3` default name.
macro_rules! linux_task_copy_identity {
    () => {
        concat!(
            "i.kind != ?2
         AND i.name != ?3
         AND NOT EXISTS (
             SELECT 1 FROM instance_nested AS n
             WHERE n.instance_id = i.id AND n.candidate = 1
         )
         AND NOT EXISTS (
             SELECT 1 FROM project_previous_defaults AS pd
             WHERE pd.instance_id = i.id
         )
         AND NOT EXISTS (
             SELECT 1 FROM instance_vm_templates AS v
             WHERE v.instance_id = i.id
         )
         AND ",
            task_guest!("i.id")
        )
    };
}

/// [`linux_task_copy_identity!`] plus status and power filters (`?4..?6` counted statuses, `?7`
/// power: awake, or asleep for one whose wake holds a slot).
macro_rules! counted_linux_task_copy {
    () => {
        concat!(
            "i.status IN (?4, ?5, ?6) AND i.power = ?7 AND ",
            linux_task_copy_identity!()
        )
    };
}

/// Whether `status` keeps an awake Linux task Instance occupying a `task_slots` slot.
fn status_counts_linux_slot(value: &str) -> bool {
    matches!(
        value,
        status::CREATING | status::ACTIVE | status::DESTROYING
    )
}

async fn is_counted_linux_task_copy(id: i64) -> Result<bool> {
    is_linux_task_copy(id, power::AWAKE).await
}

/// Whether Instance `id` is a sleeping Linux task Instance, whose open wake holds one of its node's `task_slots`
/// ([`waking_linux_task_slots`]). A feature Instance's wake holds none.
pub(crate) async fn is_sleeping_linux_task_copy(id: i64) -> Result<bool> {
    is_linux_task_copy(id, power::ASLEEP).await
}

async fn is_linux_task_copy(id: i64, power: &str) -> Result<bool> {
    Ok(sql(concat!(
        "SELECT 1 FROM instances AS i WHERE i.id = ?1 AND ",
        counted_linux_task_copy!()
    ))?
    .bind(id)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(status::CREATING)
    .bind(status::ACTIVE)
    .bind(status::DESTROYING)
    .bind(power)
    .select_one()
    .await?
    .is_some())
}

pub async fn set_status(id: i64, next_status: &str, now: DateTime<Utc>) -> Result<()> {
    crate::db::transaction(async |_| {
        let freed_linux_slot = if !status_counts_linux_slot(next_status) {
            is_counted_linux_task_copy(id).await?
        } else {
            false
        };
        sql("UPDATE instances SET status = ?2, updated_at = ?3 WHERE id = ?1")?
            .bind(id)
            .bind(next_status)
            .bind(ts(now))
            .update()
            .await?;
        if freed_linux_slot {
            crate::extensions::linux_task_capacity_changed().await?;
        }
        realtime::updated(Record::Instance(id)).await
    })
    .await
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
    realtime::updated(Record::Instance(id)).await
}

/// Records a macOS Instance's VM as `instance.create` answered it: its clone name, its NAT address when the host reports
/// one (Conn is reached on the host's forwarded loopback port either way), its branch and its commit.
pub async fn set_vm(
    id: i64,
    container: &str,
    address: Option<&str>,
    branch: &str,
    commit: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE instances SET container = ?2, address = ?3, branch = ?4, starting_commit = ?5, updated_at = ?6
         WHERE id = ?1")?.bind(id).bind(container).bind(address).bind(branch).bind(commit).bind(ts(now)).update().await?;
    realtime::updated(Record::Instance(id)).await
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
    realtime::updated(Record::Instance(id)).await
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
    realtime::updated(Record::Instance(id)).await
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
    realtime::updated(Record::Instance(id)).await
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
    crate::extensions::copy_admission_may_reopen(id).await?;
    realtime::updated(Record::Instance(id)).await
}

/// Stores the check run whose success gates an automatic deployment; `None` deploys every new head.
pub async fn set_merge_check(id: i64, merge_check: Option<&str>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE instances SET auto_deploy_merge_check = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(merge_check)
        .bind(ts(now))
        .statement()
        .await?;
    crate::extensions::copy_admission_may_reopen(id).await?;
    realtime::updated(Record::Instance(id)).await
}

/// Stores the last automatic deployment tick's result. It changes no `updated_at`: the tick reads, it changes nothing.
pub async fn set_auto_deploy_state(id: i64, state: &Value, public_changed: bool) -> Result<()> {
    sql("UPDATE instances SET auto_deploy_state = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(state.to_string())
        .statement()
        .await?;
    if public_changed {
        // A tick result such as `deploying` turning `up_to_date` or `gate_pending` may let waiting copies start.
        crate::extensions::copy_admission_may_reopen(id).await?;
        realtime::updated(Record::Instance(id)).await?;
    }
    Ok(())
}

/// Active production and default Instances with automatic deployment on, in id order, without their environment.
pub async fn auto_deploying() -> Result<Vec<Instance>> {
    let rows = sql(concat!(
        "SELECT ",
        columns!(),
        " FROM instances WHERE (kind = ?1 OR name = ?2) AND auto_deploy = 1 AND status = ?3 ORDER BY id"
    ))?
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(status::ACTIVE)
    .select()
    .await?;
    rows.iter().map(row).collect()
}

/// Each active development Instance on `node` with its recorded address (the container's site upstream), in id order.
pub async fn development_addresses(node: &str) -> Result<Vec<(i64, String)>> {
    let rows = sql("SELECT id, address FROM instances
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND kind IS NOT ?2 AND status = ?3 AND address IS NOT NULL ORDER BY id")?
    .bind(node)
    .bind(kind::PRODUCTION)
    .bind(status::ACTIVE)
    .select()
    .await?;
    rows.iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}

/// The project's production Instance on `node`, if any.
pub async fn production_on(project_id: i64, node: &str) -> Result<Option<i64>> {
    sql("SELECT id FROM instances WHERE project_id = ?1 AND node = (SELECT id FROM nodes WHERE name = ?2) AND kind = ?3")?
        .bind(project_id)
        .bind(node)
        .bind(kind::PRODUCTION)
        .scalar()
        .await
}

pub async fn set_seed(id: i64, snapshot: &str, commit: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE instances SET seed_snapshot = ?2, seed_commit = ?3, seed_revision = seed_revision + 1, updated_at = ?4 WHERE id = ?1",
    )?
    .bind(id)
    .bind(snapshot)
    .bind(commit)
    .bind(ts(now))
    .update()
    .await?;
    realtime::updated(Record::Instance(id)).await
}

/// Replaces the Instance's stored `.env` values.
pub async fn set_environment(
    id: i64,
    environment: &Map<String, Value>,
    now: DateTime<Utc>,
) -> Result<()> {
    crate::db::transaction(async |_| {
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
        realtime::updated(Record::Instance(id)).await
    })
    .await
}

pub async fn set_power(id: i64, next_power: &str, now: DateTime<Utc>) -> Result<()> {
    crate::db::transaction(async |_| {
        // A task copy that someone else woke needs no wake of its own any more: a deferred one is looked at again.
        let changed_linux_slots = if next_power == power::AWAKE {
            is_sleeping_linux_task_copy(id).await?
        } else {
            is_counted_linux_task_copy(id).await?
        };
        sql("UPDATE instances SET power = ?2, updated_at = ?3 WHERE id = ?1")?
            .bind(id)
            .bind(next_power)
            .bind(ts(now))
            .update()
            .await?;
        if changed_linux_slots {
            crate::extensions::linux_task_capacity_changed().await?;
        }
        realtime::updated(Record::Instance(id)).await
    })
    .await
}

/// What the Hub holds of an active Instance that a node's VM observation may change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmState {
    pub id: i64,
    pub power: String,
    pub ip: Option<String>,
    pub remote_control: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// The active Instances on `node`, with their power, VM address and Remote Control status.
pub async fn vm_states(node: &str) -> Result<Vec<VmState>> {
    sql("SELECT id, power, ip, remote_control, updated_at FROM instances WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND status = 'active'")?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(|r| {
            Ok(VmState {
                id: r.try_get(0)?,
                power: r.try_get(1)?,
                ip: r.try_get(2)?,
                remote_control: r.try_get(3)?,
                updated_at: time(r, 4)?,
            })
        })
        .collect()
}

/// Records an active Instance's VM address and Remote Control status and announces the change. False when the
/// Instance is no longer active or already holds both.
pub async fn set_vm_observation(
    id: i64,
    ip: Option<&str>,
    remote_control: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    crate::db::transaction(async |_| {
        let changed = sql("UPDATE instances SET ip = ?2, remote_control = ?3, updated_at = ?4
                 WHERE id = ?1 AND status = 'active' AND (ip IS NOT ?2 OR remote_control IS NOT ?3)")?
        .bind(id)
        .bind(ip)
        .bind(remote_control)
        .bind(ts(now))
        .update()
        .await?
            > 0;
        if changed {
            realtime::updated_observed(Record::Instance(id)).await?;
        }
        Ok(changed)
    })
    .await
}

/// Whether moving Instance `id` to `destination` can change Linux task placement capacity:
/// true only when the node actually changes and the Instance is either a counted awake Linux task
/// copy (freeing a slot on the source node) or a development `default` (changing a Project's
/// default placement node). Ordinary feature Instances and sleeping/failed task copies return false.
async fn move_affects_linux_task_capacity(id: i64, destination: &str) -> Result<bool> {
    let moved_node = sql("SELECT 1 FROM instances WHERE id = ?1 AND node IS NOT (SELECT id FROM nodes WHERE name = ?2)")?
        .bind(id)
        .bind(destination)
        .select_one()
        .await?
        .is_some();
    if !moved_node {
        return Ok(false);
    }
    if is_counted_linux_task_copy(id).await? {
        return Ok(true);
    }
    Ok(
        sql("SELECT 1 FROM instances WHERE id = ?1 AND kind != ?2 AND name = ?3")?
            .bind(id)
            .bind(kind::PRODUCTION)
            .bind(DEFAULT)
            .select_one()
            .await?
            .is_some(),
    )
}

/// Records a transfer's move: the Instance, its Processes and its Routes now live on `node` in `container` at `address`,
/// awake. A default's seed snapshot stays behind on the source, so it is no longer recorded.
///
/// Only the Processes on the Instance's current node move. A split production Instance's `worker_node` stays as it
/// is, and with it its worker Processes and its Schedules (which run on `worker_node`): only the web half moves.
pub async fn move_to(
    id: i64,
    node: &str,
    container: &str,
    address: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let now = ts(now);
    crate::db::transaction(async |_| {
        let capacity_changed = move_affects_linux_task_capacity(id, node).await?;
        // Before the Instance's node changes: the Processes on its current (web) node move, a worker's stay.
        let processes = sql("UPDATE processes SET node = (SELECT id FROM nodes WHERE name = ?2), updated_at = ?3
             WHERE instance_id = ?1 AND node = (SELECT node FROM instances WHERE id = ?1) RETURNING id")?
        .bind(id)
        .bind(node)
        .bind(&now)
        .select()
        .await?;
        sql("UPDATE instances SET node = (SELECT id FROM nodes WHERE name = ?2), container = ?3, address = ?4, power = 'awake', seed_snapshot = NULL,
             seed_commit = NULL, updated_at = ?5 WHERE id = ?1")?
        .bind(id)
        .bind(node)
        .bind(container)
        .bind(address)
        .bind(&now)
        .update()
        .await?;
        if capacity_changed {
            crate::extensions::linux_task_capacity_changed().await?;
        }
        realtime::updated(Record::Instance(id)).await?;
        for p in &processes {
            realtime::updated(Record::Process(p.try_get(0)?)).await?;
        }
        let routes = sql("UPDATE routes SET node = (SELECT id FROM nodes WHERE name = ?2), updated_at = ?3 WHERE instance_id = ?1 RETURNING id")?
            .bind(id)
            .bind(node)
            .bind(&now)
            .select()
            .await?;
        for r in &routes {
            realtime::updated(Record::Route(r.try_get(0)?)).await?;
        }
        Ok(())
    })
    .await
}

/// Sets or clears an Instance's recorded Route domain.
pub async fn set_domain(id: i64, domain: Option<&str>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE instances SET domain = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(domain)
        .bind(ts(now))
        .update()
        .await?;
    realtime::updated(Record::Instance(id)).await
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
    realtime::updated(Record::Instance(id)).await
}

/// Deletes the Instance and, by its foreign key, its Processes; clients hear of both.
pub async fn delete(id: i64) -> Result<()> {
    // One transaction, so a failed delete drops its queued events.
    crate::db::transaction(async |_| {
        let freed_linux_slot = is_counted_linux_task_copy(id).await?;
        let processes = sql("SELECT id FROM processes WHERE instance_id = ?1")?
            .bind(id)
            .select()
            .await?
            .iter()
            .map(|r| r.try_get::<i64>(0))
            .collect::<Result<Vec<_>>>()?;
        realtime::processes_deleted(&processes).await?;
        realtime::deleted(Record::Instance(id)).await?;
        super::conn::release_ports(id).await?;
        // Deleting the Instance clears its annotations' instance_id.
        super::annotations::record_destination_change(
            super::annotations::Destination::Instance(id),
            Utc::now(),
        )
        .await?;
        sql("DELETE FROM instances WHERE id = ?1")?
            .bind(id)
            .update()
            .await?;
        if freed_linux_slot {
            crate::extensions::linux_task_capacity_changed().await?;
        }
        Ok(())
    })
    .await
}

/// The `task_slots` the awake Linux task Instances on `node` take across all Projects, each by its Project's
/// [weight](super::nested_fleets::slot_weight): the restricted copies of tasks and schedule runs ([`RestrictedGuestOwner::is_task`]), in
/// `creating`, `active`, or `destroying` until deletion commits or the status turns uncounted such as
/// `failed`. Feature Instances, also the restricted ones that a caller created, defaults, staged and previous defaults, production Instances, macOS
/// VMs and sleeping task Instances never count.
pub async fn awake_linux_task_slots(node: &str) -> Result<usize> {
    let slots: i64 = sql(concat!(
        "SELECT COALESCE(SUM(",
        task_slot_weight!(),
        "), 0) FROM instances AS i WHERE i.node = (SELECT id FROM nodes WHERE name = ?1) AND ",
        counted_linux_task_copy!()
    ))?
    .bind(node)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(status::CREATING)
    .bind(status::ACTIVE)
    .bind(status::DESTROYING)
    .bind(power::AWAKE)
    .scalar()
    .await?
    .unwrap_or(0);
    Ok(usize::try_from(slots).unwrap_or(0))
}

/// [`awake_linux_task_slots`] of every node at once. Nodes with no awake task copy are omitted from the returned map.
pub async fn awake_linux_task_slots_by_node() -> Result<std::collections::HashMap<String, usize>> {
    let rows = sql(concat!(
        "SELECT (SELECT name FROM nodes WHERE id = i.node), SUM(",
        task_slot_weight!(),
        ") FROM instances AS i WHERE ?1 = 1 AND ",
        counted_linux_task_copy!(),
        " GROUP BY i.node"
    ))?
    .bind(1_i64)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(status::CREATING)
    .bind(status::ACTIVE)
    .bind(status::DESTROYING)
    .bind(power::AWAKE)
    .select()
    .await?;
    let mut by_node = std::collections::HashMap::with_capacity(rows.len());
    for row in &rows {
        let node: String = row.try_get(0)?;
        let slots: i64 = row.try_get(1)?;
        by_node.insert(node, usize::try_from(slots).unwrap_or(0));
    }
    Ok(by_node)
}

/// Node views report awake usage only. Linux task instances take their Project's weight.
/// A macOS task instance occupies one VM regardless of the Project's Linux configuration.
macro_rules! awake_task_usage {
    () => {
        concat!(
            "SELECT i.node, ",
            task_slot_weight!(),
            " AS slots FROM instances AS i WHERE ",
            counted_linux_task_copy!(),
            " UNION ALL
             SELECT i.node, 1 FROM instances AS i
             WHERE i.kind != ?2 AND i.name != ?3 AND i.status IN (?4, ?5, ?6) AND i.power = ?7
             AND EXISTS (SELECT 1 FROM instance_vm_templates AS v WHERE v.instance_id = i.id)
             AND ",
            task_guest!("i.id")
        )
    };
}

/// Slots used by awake task instances on one node, excluding reservations.
pub async fn awake_task_slots(node: &str) -> Result<usize> {
    let slots: i64 = sql(concat!(
        "SELECT COALESCE(SUM(slots), 0) FROM (",
        awake_task_usage!(),
        ") WHERE node = (SELECT id FROM nodes WHERE name = ?1)"
    ))?
    .bind(node)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(status::CREATING)
    .bind(status::ACTIVE)
    .bind(status::DESTROYING)
    .bind(power::AWAKE)
    .scalar()
    .await?
    .unwrap_or(0);
    Ok(usize::try_from(slots).unwrap_or(0))
}

/// [`awake_task_slots`] for all nodes with at least one awake task instance.
pub async fn awake_task_slots_by_node() -> Result<HashMap<String, usize>> {
    sql(concat!(
        "SELECT n.name, SUM(u.slots) FROM (",
        awake_task_usage!(),
        ") AS u JOIN nodes AS n ON n.id = u.node WHERE ?1 = 1 GROUP BY u.node"
    ))?
    .bind(1_i64)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(status::CREATING)
    .bind(status::ACTIVE)
    .bind(status::DESTROYING)
    .bind(power::AWAKE)
    .select()
    .await?
    .iter()
    .map(|row| {
        let slots: i64 = row.try_get(1)?;
        Ok((row.try_get(0)?, usize::try_from(slots).unwrap_or(0)))
    })
    .collect()
}

/// The `task_slots` on `node` that running `instance.transfer` Operations hold for the restricted Linux task Instances
/// they move there, until their records cut over to `node`, so concurrent transfers or creates into the same
/// destination cannot race past `task_slots`.
pub async fn incoming_linux_task_slots(node: &str) -> Result<usize> {
    let slots: i64 = sql(concat!(
        "SELECT COALESCE(SUM(",
        task_slot_weight!(),
        "), 0)
         FROM instances AS i
         WHERE i.id IN (
               SELECT json_extract(o.params, '$.instance_id') FROM operations AS o
               WHERE o.status = 'running'
                 AND o.kind = 'instance.transfer'
                 AND json_extract(o.params, '$.destination') = (SELECT id FROM nodes WHERE name = ?1)
           )
           AND i.node IS NOT (SELECT id FROM nodes WHERE name = ?1)
           AND ",
        linux_task_copy_identity!()
    ))?
    .bind(node)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .scalar()
    .await?
    .unwrap_or(0);
    Ok(usize::try_from(slots).unwrap_or(0))
}

/// Whether a running `instance.transfer` moves a production Instance onto `node` and has not yet cut it over there.
pub async fn incoming_production_transfer(node: &str) -> Result<bool> {
    Ok(sql("SELECT EXISTS (
         SELECT 1 FROM operations AS o
         JOIN instances AS i ON i.id = json_extract(o.params, '$.instance_id')
         WHERE o.status = 'running'
           AND o.kind = 'instance.transfer'
           AND json_extract(o.params, '$.destination') = (SELECT id FROM nodes WHERE name = ?1)
           AND i.node IS NOT (SELECT id FROM nodes WHERE name = ?1)
           AND i.kind = ?2)")?
    .bind(node)
    .bind(kind::PRODUCTION)
    .scalar()
    .await?
    .unwrap_or(false))
}

/// The Linux `task_slots` that awake task Instances on `node` and task Instances on their way there
/// ([`incoming_linux_task_slots`]) take, read from one SQLite snapshot so a transfer cutover cannot
/// drop a copy between separate queries. Wakes come beside them ([`waking_linux_task_slots`]).
pub async fn reserved_linux_task_slots(node: &str) -> Result<usize> {
    let slots: i64 = sql(concat!(
        "SELECT COALESCE(SUM(",
        task_slot_weight!(),
        "), 0) FROM instances AS i WHERE ",
        linux_task_copy_identity!(),
        " AND (
             (i.node = (SELECT id FROM nodes WHERE name = ?1)
              AND i.status IN (?4, ?5, ?6)
              AND i.power = ?7)
             OR (i.node IS NOT (SELECT id FROM nodes WHERE name = ?1)
                 AND i.id IN (
                     SELECT json_extract(o.params, '$.instance_id') FROM operations AS o
                     WHERE o.status = 'running'
                       AND o.kind = 'instance.transfer'
                       AND json_extract(o.params, '$.destination') = (SELECT id FROM nodes WHERE name = ?1)
                 ))
         )"
    ))?
    .bind(node)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(status::CREATING)
    .bind(status::ACTIVE)
    .bind(status::DESTROYING)
    .bind(power::AWAKE)
    .scalar()
    .await?
    .unwrap_or(0);
    Ok(usize::try_from(slots).unwrap_or(0))
}

/// The Linux `task_slots` on `node` taken by awake task Instances, incoming task transfers, and
/// sleeping task Instances whose wake is on its way (excluding `except`), read from one SQLite
/// snapshot so a concurrent wake completing or transfer cutting over cannot drop a counted copy
/// between separate queries.
pub async fn taken_linux_task_slots(
    node: &str,
    claimed: &[i64],
    except: Option<i64>,
) -> Result<usize> {
    let slots: i64 = sql(concat!(
        "SELECT COALESCE(SUM(",
        task_slot_weight!(),
        "), 0) FROM instances AS i WHERE ",
        linux_task_copy_identity!(),
        " AND (
             (i.node = (SELECT id FROM nodes WHERE name = ?1)
              AND i.status IN (?4, ?5, ?6)
              AND (
                  i.power = ?7
                  OR (i.power = ?8
                      AND i.id IS NOT ?11
                      AND (i.id IN (SELECT value FROM json_each(?10))
                           OR EXISTS (
                               SELECT 1 FROM operations AS o
                               WHERE o.kind = ?9
                                 AND o.status IN ('queued', 'running')
                                 AND json_extract(o.params, '$.instance_id') = i.id
                           )))
              ))
             OR (i.node IS NOT (SELECT id FROM nodes WHERE name = ?1)
                 AND i.id IN (
                     SELECT json_extract(o.params, '$.instance_id') FROM operations AS o
                     WHERE o.status = 'running'
                       AND o.kind = 'instance.transfer'
                       AND json_extract(o.params, '$.destination') = (SELECT id FROM nodes WHERE name = ?1)
                 ))
         )"
    ))?
    .bind(node)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(status::CREATING)
    .bind(status::ACTIVE)
    .bind(status::DESTROYING)
    .bind(power::AWAKE)
    .bind(power::ASLEEP)
    .bind(crate::operations::kinds::INSTANCE_WAKE)
    .bind(serde_json::json!(claimed).to_string())
    .bind(except)
    .scalar()
    .await?
    .unwrap_or(0);
    Ok(usize::try_from(slots).unwrap_or(0))
}

/// The `task_slots` the sleeping Linux task Instances on `node` take whose wake is on its way, each counted once: those
/// with an open `instance.wake` Operation, and those of `claimed`, whose wake the tasks extension admitted and may not
/// have recorded yet. Instance `except` is left out. [`reserved_linux_task_slots`] does not count them.
pub async fn waking_linux_task_slots(
    node: &str,
    claimed: &[i64],
    except: Option<i64>,
) -> Result<usize> {
    let slots: i64 = sql(concat!(
        "SELECT COALESCE(SUM(",
        task_slot_weight!(),
        "), 0) FROM instances AS i WHERE i.node = (SELECT id FROM nodes WHERE name = ?1) AND ",
        counted_linux_task_copy!(),
        " AND i.id IS NOT ?10 AND (i.id IN (SELECT value FROM json_each(?9))
               OR EXISTS (
                   SELECT 1 FROM operations AS o
                   WHERE o.kind = ?8
                     AND o.status IN ('queued', 'running')
                     AND json_extract(o.params, '$.instance_id') = i.id
               ))"
    ))?
    .bind(node)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(status::CREATING)
    .bind(status::ACTIVE)
    .bind(status::DESTROYING)
    .bind(power::ASLEEP)
    .bind(crate::operations::kinds::INSTANCE_WAKE)
    .bind(serde_json::json!(claimed).to_string())
    .bind(except)
    .scalar()
    .await?
    .unwrap_or(0);
    Ok(usize::try_from(slots).unwrap_or(0))
}

/// Whether Instance `instance_id` is a Linux task Instance still residing off
/// `destination` (so an ended pre-cutover `instance.transfer` targeting `destination` just
/// released its reserved slot there).
pub(crate) async fn holds_incoming_task_slot(instance_id: i64, destination: &str) -> Result<bool> {
    Ok(sql(concat!(
        "SELECT 1 FROM instances AS i
         WHERE i.id = ?1 AND i.node IS NOT (SELECT id FROM nodes WHERE name = ?4) AND ",
        linux_task_copy_identity!()
    ))?
    .bind(instance_id)
    .bind(kind::PRODUCTION)
    .bind(DEFAULT)
    .bind(destination)
    .select_one()
    .await?
    .is_some())
}

/// How many Instances were copied from the default `id`.
pub async fn copies(id: i64) -> Result<i64> {
    sql("SELECT COUNT(*) FROM instances WHERE source_instance_id = ?1")?
        .bind(id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

/// The development Instances `node` owns, in id order: what an `app-dev` relocation moves off it.
pub async fn development_on(node: &str) -> Result<Vec<Instance>> {
    let rows = sql(concat!(
        "SELECT ",
        columns!(),
        " FROM instances WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND kind <> ?2 ORDER BY id"
    ))?
    .bind(node)
    .bind(kind::PRODUCTION)
    .select()
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(load(r).await?);
    }
    Ok(out)
}

/// The production Instances placed on `node`, as their web node or their worker node, in id order: what an `app-prod`
/// relocation must account for before `node` loses the role. A split Instance whose worker runs on `node` is among them,
/// so a relocation never strands its worker.
pub async fn production_placed_on(node: &str) -> Result<Vec<Instance>> {
    let rows = sql(concat!(
        "SELECT ",
        columns!(),
        " FROM instances WHERE (node = (SELECT id FROM nodes WHERE name = ?1) OR worker_node = (SELECT id FROM nodes WHERE name = ?1)) AND kind = ?2 ORDER BY id"
    ))?
    .bind(node)
    .bind(kind::PRODUCTION)
    .select()
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        out.push(load(r).await?);
    }
    Ok(out)
}

/// The id and node of every Instance copied from `id`, in id order.
pub async fn copy_nodes(id: i64) -> Result<Vec<(i64, String)>> {
    sql("SELECT id, (SELECT name FROM nodes WHERE id = node) FROM instances WHERE source_instance_id = ?1 ORDER BY id")?
        .bind(id)
        .select()
        .await?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect()
}

/// How many Instances the Project has.
pub async fn count_for_project(project_id: i64) -> Result<i64> {
    sql("SELECT COUNT(*) FROM instances WHERE project_id = ?1")?
        .bind(project_id)
        .scalar()
        .await?
        .ok_or_else(|| laravel::Error::msg("query returned no row"))
}

/// Whether a running `instance.clone` holds the Instance as its candidate.
pub async fn clone_candidate(id: i64) -> Result<bool> {
    sql(
        "SELECT EXISTS (SELECT 1 FROM operations WHERE status = 'running'
             AND kind = 'instance.clone' AND json_extract(params, '$.candidate_instance_id') = ?1)",
    )?
    .bind(id)
    .scalar()
    .await?
    .ok_or_else(|| laravel::Error::msg("query returned no row"))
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
    crate::db::transaction(async |_| {
        sql("DELETE FROM project_setup_steps WHERE project_id = ?1")?.bind(project_id).update().await?;
        for (position, s) in steps.iter().enumerate() {
            sql("INSERT INTO project_setup_steps (project_id, position, name, command, timeout_seconds, inputs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)")?.bind(project_id).bind(position as i64).bind(&s.name).bind(&encrypt(s.command.clone()).await?).bind(s.timeout_seconds).bind(Value::from(s.inputs.clone()).to_string()).update().await?;
        }
        Ok(())
    })
    .await
}

#[cfg(any(test, feature = "test-fixtures"))]
pub mod tests {
    use super::*;
    use crate::db::{
        self,
        projects::{ProjectFields, insert_project},
    };

    pub async fn project(slug: &str) -> i64 {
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
            mail: orbit_proto::DevelopmentMail::default(),
            php_version: Some("8.5".into()),
            bun_version: None,
        };
        insert_project(&f, Utc::now())
            .await
            .expect("insert the fixture project")
            .id
    }

    /// A node `n1`, a Project `slug` and its production Instance `production` on it. Answers the Instance's id.
    pub async fn instance(slug: &str) -> i64 {
        if db::get_node("n1")
            .await
            .expect("look up the fixture node")
            .is_none()
        {
            db::insert_node("n1", "h", &[], Utc::now())
                .await
                .expect("insert the fixture node");
        }
        let p = project(slug).await;
        let i = insert(&new(p, "production", None), Utc::now())
            .await
            .expect("insert the production instance");
        set_production(i.id, i.id, "main", &"c".repeat(40), Utc::now())
            .await
            .expect("set the production instance");
        i.id
    }

    pub(super) fn new(project_id: i64, name: &str, source: Option<i64>) -> NewInstance {
        NewInstance {
            project_id,
            node: "n1".into(),
            worker_node: None,
            name: name.into(),
            branch: None,
            root: None,
            domain: None,
            source_instance_id: source,
            environment: Map::from_iter([("APP_KEY".into(), Value::from("k"))]),
        }
    }
}

#[cfg(test)]
mod unit_tests {
    use super::tests::{instance, new, project};
    use super::*;
    use crate::db;

    #[laravel::test(app = crate::testing::testing)]
    async fn frankenphp_metrics_follow_instance_kind_until_overridden() {
        let prod = instance("prod-shop").await;
        let dev = insert(&new(project("dev-shop").await, "dev", None), Utc::now())
            .await
            .unwrap()
            .id;
        sql("UPDATE instances SET status = 'active', address = '10.253.0.8'")
            .unwrap()
            .statement()
            .await
            .unwrap();

        assert!(!get(dev).await.unwrap().unwrap().metrics);
        assert!(get(prod).await.unwrap().unwrap().metrics);
        assert_eq!(metrics_web_instances("n1").await.unwrap(), vec![prod]);

        set_metrics(dev, Some(true), Utc::now()).await.unwrap();
        set_metrics(prod, Some(false), Utc::now()).await.unwrap();
        assert_eq!(metrics_web_instances("n1").await.unwrap(), vec![dev]);

        for id in [dev, prod] {
            set_metrics(id, None, Utc::now()).await.unwrap();
        }
        assert_eq!(metrics_web_instances("n1").await.unwrap(), vec![prod]);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn production_idle_sleep_follows_the_powersync_attachment_until_overridden() {
        let id = instance("shop").await;
        set_status(id, status::ACTIVE, Utc::now()).await.unwrap();
        set_production(id, id, "main", &"1".repeat(40), Utc::now())
            .await
            .unwrap();
        let request = orbit_proto::IdleSleepRequest {
            idle_instance_id: id.unsigned_abs(),
        };
        let eligible = || crate::power_notices::idle_eligibility("n1", request);
        let process = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "n1".into(),
                instance_id: None,
                project_process_id: None,
                name: "powersync-shop".into(),
                runtime: "docker".into(),
                spec: Map::new(),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        assert!(!get(id).await.unwrap().unwrap().never_sleep);
        sql("INSERT INTO instance_node_service_targets (instance_id, process_id, node, address, port, host_env_key, port_env_key)
            VALUES (?1, ?2, (SELECT id FROM nodes WHERE name = 'n1'), '192.0.2.1', 8080, 'POWERSYNC_HOST', 'POWERSYNC_PORT')")
            .unwrap().bind(id).bind(process.id).statement().await.unwrap();
        assert!(get(id).await.unwrap().unwrap().never_sleep);
        assert!(!eligible().await.eligible);
        set_never_sleep(id, Some(false), Utc::now()).await.unwrap();
        assert!(!get(id).await.unwrap().unwrap().never_sleep);
        assert!(eligible().await.eligible);
        assert!(!allows_idle_sleep(id, "other-node").await.unwrap());
        set_never_sleep(id, None, Utc::now()).await.unwrap();
        assert!(get(id).await.unwrap().unwrap().never_sleep);
        sql("DELETE FROM instance_node_service_targets WHERE instance_id = ?1")
            .unwrap()
            .bind(id)
            .statement()
            .await
            .unwrap();
        assert!(!get(id).await.unwrap().unwrap().never_sleep);
        set_never_sleep(id, Some(true), Utc::now()).await.unwrap();
        assert!(get(id).await.unwrap().unwrap().never_sleep);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn awake_linux_task_slots_count_awake_task_instances_only() {
        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        db::insert_node("n2", "10.44.0.6", &[], now).await.unwrap();
        let p1 = project("alpha").await;
        let p2 = project("beta").await;

        // Excluded: default on n1.
        let def = insert(&new(p1, DEFAULT, None), now).await.unwrap();
        set_status(def.id, status::ACTIVE, now).await.unwrap();

        // Excluded: staged default candidate on n1.
        let staged = insert(&new(p1, "staged-default", None), now).await.unwrap();
        set_status(staged.id, status::ACTIVE, now).await.unwrap();
        db::nested_fleets::mark(staged.id, true).await.unwrap();

        // Excluded: production on n1.
        let prod = insert(&new(p1, "production", None), now).await.unwrap();
        set_production(prod.id, def.id, "main", &"a".repeat(40), now)
            .await
            .unwrap();
        set_status(prod.id, status::ACTIVE, now).await.unwrap();

        // Excluded: feature Instances on n1, creating, active and nested, however many.
        let creating_feat = insert(&new(p1, "feat-creating", Some(def.id)), now)
            .await
            .unwrap();
        let mut features = vec![creating_feat.id];
        for name in ["feat-a", "feat-b", "feat-c"] {
            let feat = insert(&new(p1, name, Some(def.id)), now).await.unwrap();
            set_status(feat.id, status::ACTIVE, now).await.unwrap();
            features.push(feat.id);
        }
        let nested_feat = insert(&new(p1, "feat-nested", Some(def.id)), now)
            .await
            .unwrap();
        db::nested_fleets::mark(nested_feat.id, false)
            .await
            .unwrap();
        set_status(nested_feat.id, status::ACTIVE, now)
            .await
            .unwrap();
        features.push(nested_feat.id);

        // Counted (#1): creating task Instance in project 1.
        let creating_task = insert(&new(p1, "task-1-creating", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(creating_task.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        // Counted (#2): active task Instance in project 2.
        let active_task = insert(&new(p2, "task-2-abc", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(active_task.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(active_task.id, status::ACTIVE, now)
            .await
            .unwrap();
        // Counted (#3): active nested non-candidate task Instance on n1.
        let nested_task = insert(&new(p1, "task-3-nested", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(nested_task.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        db::nested_fleets::mark(nested_task.id, false)
            .await
            .unwrap();
        set_status(nested_task.id, status::ACTIVE, now)
            .await
            .unwrap();

        // Excluded: asleep task Instance on n1.
        let asleep = insert(&new(p1, "task-4-asleep", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(asleep.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(asleep.id, status::ACTIVE, now).await.unwrap();
        set_power(asleep.id, power::ASLEEP, now).await.unwrap();

        // Excluded: failed task Instance on n1.
        let failed = insert(&new(p1, "task-5-failed", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(failed.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(failed.id, status::FAILED, now).await.unwrap();

        // Counted on n2 only: an active task Instance and a feature Instance there.
        let mut on_n2 = new(p1, "task-6-n2", Some(def.id));
        on_n2.node = "n2".into();
        let other = insert(&on_n2, now).await.unwrap();
        restrict_guest(other.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(other.id, status::ACTIVE, now).await.unwrap();
        let mut feat_n2 = new(p1, "feat-n2", Some(def.id));
        feat_n2.node = "n2".into();
        let feat_n2 = insert(&feat_n2, now).await.unwrap();
        set_status(feat_n2.id, status::ACTIVE, now).await.unwrap();

        // Excluded: awake `previous_default` (`default-<id>` in `project_previous_defaults`).
        let prev_def = insert(&new(p2, DEFAULT, None), now).await.unwrap();
        set_status(prev_def.id, status::ACTIVE, now).await.unwrap();
        let staged_p2 = insert(&new(p2, "staged-p2", None), now).await.unwrap();
        set_status(staged_p2.id, status::ACTIVE, now).await.unwrap();
        db::nested_fleets::mark(staged_p2.id, true).await.unwrap();
        db::nested_fleets::promote(p2, staged_p2.id, Some(prev_def.id), now)
            .await
            .unwrap();
        assert_eq!(
            get(prev_def.id).await.unwrap().unwrap().name,
            format!("default-{}", prev_def.id)
        );
        assert_eq!(
            db::nested_fleets::previous_default(p2).await.unwrap(),
            Some(prev_def.id)
        );

        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 3);
        assert_eq!(awake_linux_task_slots("n2").await.unwrap(), 1);
        let all_counts = awake_linux_task_slots_by_node().await.unwrap();
        assert_eq!(all_counts.get("n1").copied(), Some(3));
        assert_eq!(all_counts.get("n2").copied(), Some(1));
        assert_eq!(all_counts.len(), 2);

        // A feature Instance never holds a slot, so its sleep, wake, failure or destroy frees none and never signals.
        for &id in &features {
            assert!(!is_counted_linux_task_copy(id).await.unwrap());
        }
        set_power(features[1], power::ASLEEP, now).await.unwrap();
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 3);
        set_power(features[1], power::AWAKE, now).await.unwrap();
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 3);
        delete(features[2]).await.unwrap();
        set_status(creating_feat.id, status::FAILED, now)
            .await
            .unwrap();
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 3);
        assert!(is_counted_linux_task_copy(active_task.id).await.unwrap());

        // `active -> destroying` stays counted until deletion commits or destroy fails.
        set_status(nested_task.id, status::DESTROYING, now)
            .await
            .unwrap();
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 3);

        // `destroying -> failed` releases the slot; failing a creating task Instance and sleeping an active one release
        // theirs.
        set_status(nested_task.id, status::FAILED, now)
            .await
            .unwrap();
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 2);
        set_status(creating_task.id, status::FAILED, now)
            .await
            .unwrap();
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 1);
        set_power(active_task.id, power::ASLEEP, now).await.unwrap();
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 0);
        // Waking it takes its slot back.
        set_power(active_task.id, power::AWAKE, now).await.unwrap();
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 1);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn awake_task_slots_count_each_mac_task_vm_once() {
        let now = Utc::now();
        db::access::insert_operator_node("n1", "10.44.0.5", "macos", now)
            .await
            .unwrap();
        let project = project("fleet").await;
        let fleet = serde_json::from_value(
            serde_json::json!({"api": "http://10.0.0.1:8080", "nodes": ["n"]}),
        )
        .unwrap();
        db::nested_fleets::set(project, Some(&fleet)).await.unwrap();
        let ids = restricted_copies(project, now).await;
        for &id in &ids {
            set_vm_template(id, "template").await.unwrap();
        }
        let feature = insert(&new(project, "feature", None), now).await.unwrap();
        set_vm_template(feature.id, "template").await.unwrap();
        for name in [DEFAULT, "production"] {
            let vm = insert(&new(project, name, None), now).await.unwrap();
            if name == "production" {
                set_production(vm.id, feature.id, "main", &"a".repeat(40), now)
                    .await
                    .unwrap();
            }
            restrict_guest(vm.id, RestrictedGuestOwner::Task)
                .await
                .unwrap();
            set_vm_template(vm.id, "template").await.unwrap();
        }
        let used = async |expected: usize| {
            assert_eq!(awake_task_slots("n1").await.unwrap(), expected);
            let all = awake_task_slots_by_node().await.unwrap();
            assert_eq!(all.get("n1").copied(), (expected > 0).then_some(expected));
            assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 0);
            assert!(awake_linux_task_slots_by_node().await.unwrap().is_empty());
        };
        for status in [status::CREATING, status::ACTIVE, status::DESTROYING] {
            set_status(ids[0], status, now).await.unwrap();
            used(2).await;
        }
        set_power(ids[1], power::ASLEEP, now).await.unwrap();
        used(1).await;
        set_status(ids[0], status::FAILED, now).await.unwrap();
        used(0).await;
    }

    /// Every Linux count weighs a task instance by its Project: two slots with a `nested_fleet`, one without. A wake counts
    /// once, claimed, recorded or both, and stops counting as a wake once its Instance is awake.
    #[laravel::test(app = crate::testing::testing)]
    async fn every_slot_count_weighs_a_nested_fleet_project_twice() {
        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        db::insert_node("n2", "10.44.0.6", &[], now).await.unwrap();
        let plain = project("alpha").await;
        let orbit = project("orbit").await;
        let fleet = serde_json::from_value(
            serde_json::json!({"api": "http://10.0.0.1:8080", "nodes": ["n"]}),
        )
        .unwrap();
        db::nested_fleets::set(orbit, Some(&fleet)).await.unwrap();
        assert_eq!(db::nested_fleets::slot_weight(plain).await.unwrap(), 1);
        assert_eq!(db::nested_fleets::slot_weight(orbit).await.unwrap(), 2);

        let mut ids = Vec::new();
        for (project, name) in [(plain, "task-1"), (orbit, "task-2")] {
            let copy = insert(&new(project, name, None), now).await.unwrap();
            restrict_guest(copy.id, RestrictedGuestOwner::Task)
                .await
                .unwrap();
            set_status(copy.id, status::ACTIVE, now).await.unwrap();
            ids.push(copy.id);
        }
        let nested = ids[1];
        assert_eq!(awake_task_slots("n1").await.unwrap(), 3);
        assert_eq!(
            awake_task_slots_by_node().await.unwrap(),
            HashMap::from([("n1".to_owned(), 3)])
        );
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 3);
        assert_eq!(
            awake_linux_task_slots_by_node().await.unwrap(),
            HashMap::from([("n1".to_owned(), 3)])
        );

        let open = |kind: &str, input: Value| db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: kind.into(),
            input,
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: now,
            finished_at: None,
        };
        // On its way to n2, it holds its two slots there as well.
        let transfer = open(
            crate::operations::kinds::INSTANCE_TRANSFER,
            serde_json::json!({"instance_id": nested, "source": "n1", "destination": "n2"}),
        );
        db::insert_operation(&transfer).await.unwrap();
        assert_eq!(incoming_linux_task_slots("n2").await.unwrap(), 2);
        assert_eq!(reserved_linux_task_slots("n2").await.unwrap(), 2);
        assert_eq!(taken_linux_task_slots("n2", &[], None).await.unwrap(), 2);
        assert_eq!(awake_linux_task_slots("n2").await.unwrap(), 0);

        set_power(nested, power::ASLEEP, now).await.unwrap();
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 1);
        let waking = async |claimed: &[i64], except| {
            waking_linux_task_slots("n1", claimed, except)
                .await
                .unwrap()
        };
        let taken = async |claimed: &[i64], except| {
            taken_linux_task_slots("n1", claimed, except).await.unwrap()
        };
        assert_eq!(waking(&[], None).await, 0, "asleep, it takes none");
        assert_eq!(taken(&[], None).await, 1, "only awake sibling taken");
        assert_eq!(waking(&[nested], None).await, 2, "claimed");
        assert_eq!(
            taken(&[nested], None).await,
            3,
            "awake sibling + claimed wake"
        );
        let wake = open(
            crate::operations::kinds::INSTANCE_WAKE,
            serde_json::json!({"instance_id": nested}),
        );
        db::insert_operation(&wake).await.unwrap();
        assert_eq!(waking(&[nested], None).await, 2, "claimed and recorded");
        assert_eq!(
            taken(&[nested], None).await,
            3,
            "claimed and recorded counted once"
        );
        assert_eq!(waking(&[], None).await, 2, "recorded");
        assert_eq!(taken(&[], None).await, 3, "recorded wake counted");
        assert_eq!(waking(&[nested], Some(nested)).await, 0, "left out");
        assert_eq!(
            taken(&[nested], Some(nested)).await,
            1,
            "waking copy left out"
        );
        set_power(nested, power::AWAKE, now).await.unwrap();
        assert_eq!(waking(&[nested], None).await, 0, "awake");
        assert_eq!(
            taken(&[nested], None).await,
            3,
            "awake + stale claim counted once"
        );
        assert_eq!(
            taken(&[], Some(nested)).await,
            3,
            "awake copy not hidden by except"
        );
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 3);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn allows_idle_sleep_excludes_restricted_task_copies() {
        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        let pid = project("alpha").await;
        let def = insert(&new(pid, DEFAULT, None), now).await.unwrap();
        set_status(def.id, status::ACTIVE, now).await.unwrap();

        let feature = insert(&new(pid, "feat-1", Some(def.id)), now)
            .await
            .unwrap();
        set_status(feature.id, status::ACTIVE, now).await.unwrap();

        let task = insert(&new(pid, "task-1-work", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(task.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(task.id, status::ACTIVE, now).await.unwrap();

        assert!(allows_idle_sleep(feature.id, "n1").await.unwrap());
        assert!(
            crate::power_notices::idle_eligibility(
                "n1",
                orbit_proto::IdleSleepRequest {
                    idle_instance_id: feature.id.unsigned_abs(),
                },
            )
            .await
            .eligible
        );

        assert!(!allows_idle_sleep(task.id, "n1").await.unwrap());
        assert!(
            !crate::power_notices::idle_eligibility(
                "n1",
                orbit_proto::IdleSleepRequest {
                    idle_instance_id: task.id.unsigned_abs(),
                },
            )
            .await
            .eligible
        );

        // Even an explicit `never_sleep = false` override must not make a restricted task copy
        // eligible for HTTP-idle sleep.
        set_never_sleep(task.id, Some(false), now).await.unwrap();
        assert!(!allows_idle_sleep(task.id, "n1").await.unwrap());
        assert!(
            !crate::power_notices::idle_eligibility(
                "n1",
                orbit_proto::IdleSleepRequest {
                    idle_instance_id: task.id.unsigned_abs(),
                },
            )
            .await
            .eligible
        );
    }

    const OWNERS: [RestrictedGuestOwner; 3] = [
        RestrictedGuestOwner::Task,
        RestrictedGuestOwner::ScheduleRun,
        RestrictedGuestOwner::Caller,
    ];

    /// An active restricted copy of `project` on `n1` for each owner, in the order of [`OWNERS`].
    async fn restricted_copies(project: i64, now: DateTime<Utc>) -> Vec<i64> {
        let mut ids = Vec::new();
        for owner in OWNERS {
            let name = format!("copy-{}", owner.as_str().replace('_', "-"));
            let copy = insert(&new(project, &name, None), now).await.unwrap();
            restrict_guest(copy.id, owner).await.unwrap();
            set_status(copy.id, status::ACTIVE, now).await.unwrap();
            assert_eq!(guest_owner(copy.id).await.unwrap(), Some(owner));
            ids.push(copy.id);
        }
        ids
    }

    fn running(kind: &str, input: Value, now: DateTime<Utc>) -> db::Operation {
        db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: kind.into(),
            input,
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: now,
            finished_at: None,
        }
    }

    /// The upgrade tells the restricted Instances from before apart by what made them, never by a loose name prefix.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_owner_migration_names_who_each_restricted_instance_is_for() {
        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        let shop = project("shop").await;
        let blog = project("blog").await;
        let exec = async |statement: &'static str| {
            sql(statement).unwrap().statement().await.unwrap();
        };
        exec("ALTER TABLE instance_restricted_guests DROP COLUMN owner").await;
        exec("DELETE FROM migrations WHERE migration = '2026_12_30_140000_restricted_guest_owner'")
            .await;

        let hex = "0123456789abcdef0123456789abcdef";
        let run = uuid::Uuid::new_v4();
        let cases = [
            // A run names its Instance by id, whatever the name.
            (shop, "bound".to_owned(), "schedule_run"),
            // A claimed run reserved the name and has no id yet, in this Project only.
            (shop, "claimed".into(), "schedule_run"),
            (blog, "claimed".into(), "caller"),
            // A bound run no longer speaks for the name.
            (shop, "renamed".into(), "caller"),
            (shop, format!("sched-{run}-0123abcd"), "schedule_run"),
            (shop, format!("task-7-{hex}"), "task"),
            (shop, format!("task-1234567-{hex}"), "task"),
            // A caller's names may collide with the prefixes.
            (shop, "task-demo".into(), "caller"),
            (shop, "run-demo".into(), "caller"),
            (shop, "probe".into(), "caller"),
            (shop, "task-7".into(), "caller"),
            (shop, format!("task-{hex}"), "caller"),
            (shop, format!("task--{hex}"), "caller"),
            (shop, format!("task-x7-{hex}"), "caller"),
            (shop, format!("task-7-8-{hex}"), "caller"),
            (shop, format!("task-7-{}", &hex[1..]), "caller"),
            (shop, format!("task-7-0{hex}"), "caller"),
            (shop, format!("task-7-{}g", &hex[1..]), "caller"),
            (shop, format!("my-task-7-{hex}"), "caller"),
        ];
        let mut ids = Vec::new();
        for (project, name, _) in &cases {
            let id = insert(&new(*project, name, None), now).await.unwrap().id;
            sql("INSERT INTO instance_restricted_guests (instance_id) VALUES (?1)")
                .unwrap()
                .bind(id)
                .statement()
                .await
                .unwrap();
            ids.push(id);
        }
        let unrestricted = insert(&new(blog, "sched-plain", None), now).await.unwrap();
        sql("INSERT INTO project_schedules (id, project_id, name, environments, spec, target_kind, created_at, updated_at)
             VALUES ('nightly', ?1, 'nightly', '[]', 'synthetic', 'workflow', 't', 't')")
        .unwrap()
        .bind(shop)
        .statement()
        .await
        .unwrap();
        for (id, instance, name) in [
            ("bound", Some(ids[0]), "sched-other"),
            ("claimed", None, "claimed"),
            ("renamed", Some(9999), "renamed"),
        ] {
            sql("INSERT INTO project_schedule_runs
                     (id, project_schedule_id, trigger, status, created_at, lifecycle_phase, instance_id, instance_name)
                 VALUES (?1, 'nightly', 'manual', 'running', 't', 'running', ?2, ?3)")
            .unwrap()
            .bind(id)
            .bind(instance)
            .bind(name)
            .statement()
            .await
            .unwrap();
        }

        crate::app::migrate().await.unwrap();

        for ((project, name, expected), id) in cases.iter().zip(&ids) {
            let owner = guest_owner(*id).await.unwrap().unwrap();
            assert_eq!(owner.as_str(), *expected, "{name} of Project {project}");
        }
        assert_eq!(guest_owner(unrestricted.id).await.unwrap(), None);

        // The previous release names no owner after a rollback, and counts every restricted Instance as a task's.
        let restrict = async |values: &str| {
            sql("DELETE FROM instance_restricted_guests WHERE instance_id = ?1")
                .unwrap()
                .bind(ids[0])
                .delete()
                .await
                .unwrap();
            let statement = format!("INSERT INTO instance_restricted_guests {values}");
            laravel::db::default_connection()
                .unwrap()
                .query(laravel::db::AssertSqlSafe(statement))
                .bind(ids[0])
                .statement()
                .await
        };
        restrict("(instance_id) VALUES (?1)").await.unwrap();
        let owner = guest_owner(ids[0]).await.unwrap();
        assert_eq!(owner, Some(RestrictedGuestOwner::Task));
        let unknown = restrict("(instance_id, owner) VALUES (?1, 'run')").await;
        assert!(unknown.is_err(), "an owner nobody knows is no owner");
    }

    /// The restricted Instance of a task or a schedule run takes a slot wherever a slot counts, and gives it back with a
    /// signal. One that a caller created never does either.
    #[laravel::test(app = crate::testing::testing)]
    async fn only_task_and_schedule_run_copies_take_task_slots() {
        use crate::extensions::count_linux_task_capacity_signals as count;

        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        db::insert_node("n2", "10.44.0.6", &[], now).await.unwrap();
        let ids = restricted_copies(project("alpha").await, now).await;
        assert_eq!(awake_linux_task_slots("n1").await.unwrap(), 2);
        assert_eq!(
            awake_linux_task_slots_by_node().await.unwrap(),
            HashMap::from([("n1".to_owned(), 2)])
        );
        assert_eq!(reserved_linux_task_slots("n1").await.unwrap(), 2);
        assert_eq!(taken_linux_task_slots("n1", &[], None).await.unwrap(), 2);

        for (owner, id) in OWNERS.into_iter().zip(ids) {
            let slots = usize::from(owner != RestrictedGuestOwner::Caller);
            assert!(restricted_guest(id).await.unwrap(), "{owner:?}");
            assert_eq!(
                is_counted_linux_task_copy(id).await.unwrap(),
                slots == 1,
                "{owner:?}"
            );
            let end = async |mut op: db::Operation| {
                op.status = db::Status::Failed;
                op.finished_at = Some(now);
                let (ended, signals) = count(db::finish_operation(&op)).await;
                ended.unwrap();
                signals
            };

            // A transfer on its way to n2, then its failure before the cutover.
            let transfer = running(
                crate::operations::kinds::INSTANCE_TRANSFER,
                serde_json::json!({"instance_id": id, "source": "n1", "destination": "n2"}),
                now,
            );
            db::insert_operation(&transfer).await.unwrap();
            let incoming = [
                incoming_linux_task_slots("n2").await.unwrap(),
                reserved_linux_task_slots("n2").await.unwrap(),
                taken_linux_task_slots("n2", &[], None).await.unwrap(),
                usize::from(holds_incoming_task_slot(id, "n2").await.unwrap()),
            ];
            assert_eq!(incoming, [slots; 4], "{owner:?}");
            assert_eq!(end(transfer).await, slots, "{owner:?}: failed transfer");

            // Asleep, then with a wake on its way that fails.
            let (slept, signals) = count(set_power(id, power::ASLEEP, now)).await;
            slept.unwrap();
            assert_eq!(signals, slots, "{owner:?}: sleep");
            let taken = taken_linux_task_slots("n1", &[], None).await.unwrap();
            let wake = running(
                crate::operations::kinds::INSTANCE_WAKE,
                serde_json::json!({"instance_id": id}),
                now,
            );
            db::insert_operation(&wake).await.unwrap();
            let waking = waking_linux_task_slots("n1", &[id], None).await.unwrap();
            assert_eq!(waking, slots, "{owner:?}");
            let with_wake = taken_linux_task_slots("n1", &[id], None).await.unwrap();
            assert_eq!(with_wake, taken + slots, "{owner:?}");
            assert_eq!(end(wake).await, slots, "{owner:?}: failed wake");

            // Awake again, it fails, recovers, moves and goes.
            set_power(id, power::AWAKE, now).await.unwrap();
            let (failed, signals) = count(set_status(id, status::FAILED, now)).await;
            failed.unwrap();
            assert_eq!(signals, slots, "{owner:?}: failure");
            set_status(id, status::ACTIVE, now).await.unwrap();
            let (moved, signals) = count(move_to(id, "n2", "c", "10.253.1.2", now)).await;
            moved.unwrap();
            assert_eq!(signals, slots, "{owner:?}: move");
            let (deleted, signals) = count(delete(id)).await;
            deleted.unwrap();
            assert_eq!(signals, slots, "{owner:?}: delete");
        }
    }

    /// The restricted Instance that a caller created sleeps when idle as any feature Instance, unless it is told not to.
    #[laravel::test(app = crate::testing::testing)]
    async fn only_a_callers_restricted_copy_sleeps_when_idle() {
        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        let ids = restricted_copies(project("alpha").await, now).await;
        for (owner, id) in OWNERS.into_iter().zip(ids) {
            for (never_sleep, sleeps) in [(None, true), (Some(true), false), (Some(false), true)] {
                set_never_sleep(id, never_sleep, now).await.unwrap();
                let expected = sleeps && owner == RestrictedGuestOwner::Caller;
                let request = orbit_proto::IdleSleepRequest {
                    idle_instance_id: id.unsigned_abs(),
                };
                assert_eq!(
                    allows_idle_sleep(id, "n1").await.unwrap(),
                    expected,
                    "{owner:?} {never_sleep:?}"
                );
                assert_eq!(
                    crate::power_notices::idle_eligibility("n1", request)
                        .await
                        .eligible,
                    expected,
                    "{owner:?} {never_sleep:?}"
                );
            }
        }
    }

    /// No restricted Instance gets a GitHub App token, whoever it is for. An unrestricted one beside it does.
    #[laravel::test(app = crate::testing::testing)]
    async fn no_owner_of_a_restricted_instance_gets_its_repository() {
        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        let project = project("alpha").await;
        let ids = restricted_copies(project, now).await;
        let control = insert(&new(project, "control", None), now).await.unwrap();
        set_status(control.id, status::ACTIVE, now).await.unwrap();
        assert_eq!(
            db::github::instance_repository("n1", control.id)
                .await
                .unwrap()
                .as_deref(),
            Some("github.com/a/alpha")
        );
        for (owner, id) in OWNERS.into_iter().zip(ids) {
            let repository = db::github::instance_repository("n1", id).await.unwrap();
            assert_eq!(repository, None, "{owner:?}");
        }
    }

    /// A split production Instance's transfer moves only its web half: the web Processes and Routes go to the
    /// destination, while `worker_node`, the worker's Processes and its Schedules stay on the worker.
    #[laravel::test(app = crate::testing::testing)]
    async fn move_to_keeps_a_split_instances_worker_processes_and_schedules() {
        let now = Utc::now();
        for (name, host) in [
            ("n1", "10.44.0.5"),
            ("n2", "10.44.0.6"),
            ("w1", "10.44.0.7"),
        ] {
            db::insert_node(name, host, &[], now).await.unwrap();
        }
        let pid = project("split").await;
        let i = insert(
            &NewInstance {
                worker_node: Some("w1".into()),
                ..new(pid, "production", None)
            },
            now,
        )
        .await
        .unwrap();
        let process = |node: &str, name: &str| db::processes::NewProcess {
            node: node.into(),
            instance_id: Some(i.id),
            project_process_id: None,
            name: name.into(),
            runtime: "systemd".into(),
            spec: Map::new(),
            desired_state: "running".into(),
        };
        let worker = db::processes::insert_process(&process("w1", "horizon"), now)
            .await
            .unwrap();
        let web = db::processes::insert_process(&process("n1", "web-helper"), now)
            .await
            .unwrap();
        sql("INSERT INTO schedules (id, instance_id, name, calendar, command, timeout_seconds, desired_timer_state,
                 status, created_at, updated_at)
             VALUES ('s1', ?1, 'nightly', 'daily', 'php artisan x', 60, 'enabled', 'active', ?2, ?2)")
        .unwrap()
        .bind(i.id)
        .bind(ts(now))
        .statement()
        .await
        .unwrap();
        let route = db::routes::insert(
            &db::routes::NewRoute {
                domain: "split.test".into(),
                publication: "public".into(),
                node: "n1".into(),
                instance_id: Some(i.id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();

        move_to(i.id, "n2", "instance-1-abc", "10.253.1.9", now)
            .await
            .unwrap();

        let moved = get(i.id).await.unwrap().unwrap();
        assert_eq!(moved.node, "n2");
        assert_eq!(moved.worker_node.as_deref(), Some("w1"));
        assert_eq!(moved.effective_worker_node(), "w1");
        assert_eq!(moved.container.as_deref(), Some("instance-1-abc"));
        assert_eq!(moved.address.as_deref(), Some("10.253.1.9"));
        let node_of = async |id| db::processes::get_process(id).await.unwrap().unwrap().node;
        assert_eq!(node_of(worker.id).await, "w1");
        assert_eq!(node_of(web.id).await, "n2");
        let schedule_node =
            sql("SELECT (SELECT name FROM nodes WHERE id = node) FROM schedules WHERE id = 's1'")
                .unwrap()
                .scalar::<Option<String>>()
                .await
                .unwrap()
                .flatten();
        assert_eq!(
            schedule_node, None,
            "the Schedule keeps following worker_node"
        );
        let route_node =
            sql("SELECT (SELECT name FROM nodes WHERE id = node) FROM routes WHERE id = ?1")
                .unwrap()
                .bind(route)
                .scalar::<String>()
                .await
                .unwrap();
        assert_eq!(route_node.as_deref(), Some("n2"));
    }

    /// An `app-prod` relocation reads every production Instance a node serves, as web node or as worker node, and no
    /// development Instance.
    #[laravel::test(app = crate::testing::testing)]
    async fn production_placed_on_reads_web_and_worker_placements_in_id_order() {
        let now = Utc::now();
        for name in ["n1", "n2", "w1"] {
            db::insert_node(name, "h", &[], now).await.unwrap();
        }
        let production = async |slug: &str, node: &str, worker: Option<&str>| {
            let i = insert(
                &NewInstance {
                    node: node.into(),
                    worker_node: worker.map(Into::into),
                    ..new(project(slug).await, "production", None)
                },
                now,
            )
            .await
            .unwrap();
            set_production(i.id, i.id, "main", &"c".repeat(40), now)
                .await
                .unwrap();
            i.id
        };
        let single = production("single", "n1", None).await;
        let split_web = production("splitweb", "n1", Some("w1")).await;
        let worker_owned = production("workerown", "n2", Some("n1")).await;
        let elsewhere = production("elsewhere", "n2", Some("w1")).await;
        insert(&new(project("devshop").await, "dev", None), now)
            .await
            .unwrap();

        let ids = |rows: Vec<Instance>| rows.into_iter().map(|i| i.id).collect::<Vec<_>>();
        assert_eq!(
            ids(production_placed_on("n1").await.unwrap()),
            vec![single, split_web, worker_owned]
        );
        assert_eq!(
            ids(production_placed_on("w1").await.unwrap()),
            vec![split_web, elsewhere]
        );
        assert!(development_on("n1").await.unwrap().len() == 1);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn delete_and_move_to_only_signal_linux_task_capacity_when_capacity_changes() {
        use crate::extensions::count_linux_task_capacity_signals as count;

        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        db::insert_node("n2", "10.44.0.6", &[], now).await.unwrap();
        let pid = project("alpha").await;
        let def = insert(&new(pid, DEFAULT, None), now).await.unwrap();
        set_status(def.id, status::ACTIVE, now).await.unwrap();

        // Feature Instance: moving and deleting emit zero capacity wakeups.
        let feature = insert(&new(pid, "feat-1", Some(def.id)), now)
            .await
            .unwrap();
        set_status(feature.id, status::ACTIVE, now).await.unwrap();
        let (res, signals) = count(move_to(feature.id, "n2", "c-feat", "10.253.1.2", now)).await;
        res.unwrap();
        assert_eq!(signals, 0, "moving a feature Instance must not wake tasks");
        let (res, signals) = count(delete(feature.id)).await;
        res.unwrap();
        assert_eq!(
            signals, 0,
            "deleting a feature Instance must not wake tasks"
        );

        // Sleeping task copy: moving and deleting emit zero capacity wakeups.
        let sleeping_task = insert(&new(pid, "task-sleep", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(sleeping_task.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(sleeping_task.id, status::ACTIVE, now)
            .await
            .unwrap();
        set_power(sleeping_task.id, power::ASLEEP, now)
            .await
            .unwrap();
        let (res, signals) = count(delete(sleeping_task.id)).await;
        res.unwrap();
        assert_eq!(
            signals, 0,
            "deleting a sleeping task copy must not emit a capacity wakeup"
        );

        // Moving a sleeping task copy frees no slot on the source node.
        let sleeping_move = insert(&new(pid, "task-sleep-move", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(sleeping_move.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(sleeping_move.id, status::ACTIVE, now)
            .await
            .unwrap();
        set_power(sleeping_move.id, power::ASLEEP, now)
            .await
            .unwrap();
        let (res, signals) =
            count(move_to(sleeping_move.id, "n2", "c-sm", "10.253.1.3", now)).await;
        res.unwrap();
        assert_eq!(
            signals, 0,
            "moving a sleeping task copy frees no slot on the source node"
        );
        // After move_to it is awake on n2, so deleting it now DOES free a slot.
        let (res, signals) = count(delete(sleeping_move.id)).await;
        res.unwrap();
        assert_eq!(signals, 1, "deleting an awake task copy frees a slot");

        // Failed task copy: deleting emits zero capacity wakeups.
        let failed_task = insert(&new(pid, "task-failed", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(failed_task.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(failed_task.id, status::FAILED, now)
            .await
            .unwrap();
        let (res, signals) = count(delete(failed_task.id)).await;
        res.unwrap();
        assert_eq!(
            signals, 0,
            "deleting a failed task copy must not emit a capacity wakeup"
        );

        // Awake task copy: same-node move emits 0; cross-node move emits 1; delete emits 1.
        let awake_task = insert(&new(pid, "task-awake", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(awake_task.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(awake_task.id, status::ACTIVE, now)
            .await
            .unwrap();
        let (res, signals) = count(move_to(awake_task.id, "n1", "c-aw", "10.253.0.4", now)).await;
        res.unwrap();
        assert_eq!(signals, 0, "same-node move must not emit a capacity wakeup");
        let (res, signals) = count(move_to(awake_task.id, "n2", "c-aw", "10.253.1.4", now)).await;
        res.unwrap();
        assert_eq!(
            signals, 1,
            "moving an awake task copy frees a slot on source"
        );
        let (res, signals) = count(delete(awake_task.id)).await;
        res.unwrap();
        assert_eq!(signals, 1, "deleting an awake task copy frees its slot");

        // Moving a development default to another node emits 1 capacity wakeup.
        let (res, signals) = count(move_to(def.id, "n2", "c-def", "10.253.1.5", now)).await;
        res.unwrap();
        assert_eq!(
            signals, 1,
            "moving a default Instance changes project placement node and must emit a wakeup"
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn failed_incoming_task_transfer_signals_capacity_wakeup_only_before_cutover() {
        use crate::extensions::count_linux_task_capacity_signals as count;

        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        db::insert_node("n2", "10.44.0.6", &[], now).await.unwrap();
        let pid = project("alpha").await;
        let def = insert(&new(pid, DEFAULT, None), now).await.unwrap();
        set_status(def.id, status::ACTIVE, now).await.unwrap();

        let task = insert(&new(pid, "task-transfer", Some(def.id)), now)
            .await
            .unwrap();
        restrict_guest(task.id, RestrictedGuestOwner::Task)
            .await
            .unwrap();
        set_status(task.id, status::ACTIVE, now).await.unwrap();

        let feature = insert(&new(pid, "feat-transfer", Some(def.id)), now)
            .await
            .unwrap();
        set_status(feature.id, status::ACTIVE, now).await.unwrap();

        // 1. Pre-cutover running task transfer into `n2` reserves 1 slot in
        //    `reserved_linux_task_slots("n2")`; failing it drops the slot and emits 1 wakeup.
        let mut op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: crate::operations::kinds::INSTANCE_TRANSFER.into(),
            input: serde_json::json!({
                "instance_id": task.id,
                "source": "n1",
                "destination": "n2",
            }),
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: now,
            finished_at: None,
        };
        db::insert_operation(&op).await.unwrap();
        assert_eq!(awake_linux_task_slots("n2").await.unwrap(), 0);
        assert_eq!(incoming_linux_task_slots("n2").await.unwrap(), 1);
        assert_eq!(reserved_linux_task_slots("n2").await.unwrap(), 1);

        op.status = db::Status::Failed;
        op.finished_at = Some(now);
        let (res, signals) = count(db::finish_operation(&op)).await;
        res.unwrap();
        assert_eq!(
            signals, 1,
            "failing a pre-cutover task transfer must emit a capacity wakeup"
        );
        assert_eq!(reserved_linux_task_slots("n2").await.unwrap(), 0);

        // 2. Failing a feature Instance transfer emits 0 wakeups.
        let mut feat_op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: crate::operations::kinds::INSTANCE_TRANSFER.into(),
            input: serde_json::json!({
                "instance_id": feature.id,
                "source": "n1",
                "destination": "n2",
            }),
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: now,
            finished_at: None,
        };
        db::insert_operation(&feat_op).await.unwrap();
        assert_eq!(reserved_linux_task_slots("n2").await.unwrap(), 0);
        feat_op.status = db::Status::Failed;
        feat_op.finished_at = Some(now);
        let (res, signals) = count(db::finish_operation(&feat_op)).await;
        res.unwrap();
        assert_eq!(
            signals, 0,
            "failing a feature Instance transfer must not emit a capacity wakeup"
        );

        // 3. Failing a post-cutover task transfer (where `task.node == destination`) emits 0
        //    extra wakeups because the slot on `n2` was NOT freed.
        let mut post_op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: crate::operations::kinds::INSTANCE_TRANSFER.into(),
            input: serde_json::json!({
                "instance_id": task.id,
                "source": "n1",
                "destination": "n2",
            }),
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: now,
            finished_at: None,
        };
        db::insert_operation(&post_op).await.unwrap();
        move_to(task.id, "n2", "c-moved", "10.253.1.9", now)
            .await
            .unwrap();
        assert_eq!(awake_linux_task_slots("n2").await.unwrap(), 1);
        assert_eq!(incoming_linux_task_slots("n2").await.unwrap(), 0);
        assert_eq!(reserved_linux_task_slots("n2").await.unwrap(), 1);
        post_op.status = db::Status::Failed;
        post_op.finished_at = Some(now);
        let (res, signals) = count(db::finish_operation(&post_op)).await;
        res.unwrap();
        assert_eq!(
            signals, 0,
            "failing a post-cutover task transfer does not free a destination slot"
        );
    }

    /// A start that waits for an app-dev relocation hears of its end. Another role's relocation holds no task start up.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_ended_app_dev_relocation_signals_capacity() {
        use crate::extensions::count_linux_task_capacity_signals as count;

        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        for (role, wanted) in [("app-dev", 1), ("ingress", 0)] {
            let mut op = db::Operation {
                id: uuid::Uuid::new_v4(),
                node: "n1".into(),
                kind: crate::operations::kinds::ROLE_RELOCATE.into(),
                input: serde_json::json!({"role": role, "from": "n1"}),
                status: db::Status::Running,
                result: None,
                error: None,
                error_code: None,
                created_at: now,
                finished_at: None,
            };
            db::insert_operation(&op).await.unwrap();
            op.status = db::Status::Failed;
            op.finished_at = Some(now);
            let (res, signals) = count(db::finish_operation(&op)).await;
            res.unwrap();
            assert_eq!(signals, wanted, "{role}");
        }
    }

    /// Only the wake of a sleeping task Instance holds a slot, so only its failure gives one back.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_failed_wake_signals_capacity_only_for_a_task_instance() {
        use crate::extensions::count_linux_task_capacity_signals as count;

        let now = Utc::now();
        db::insert_node("n1", "10.44.0.5", &[], now).await.unwrap();
        let pid = project("alpha").await;
        let def = insert(&new(pid, DEFAULT, None), now).await.unwrap();
        for (name, slots) in [("task-asleep", 1), ("feat-asleep", 0)] {
            let copy = insert(&new(pid, name, Some(def.id)), now).await.unwrap();
            if slots == 1 {
                restrict_guest(copy.id, RestrictedGuestOwner::Task)
                    .await
                    .unwrap();
            }
            set_status(copy.id, status::ACTIVE, now).await.unwrap();
            set_power(copy.id, power::ASLEEP, now).await.unwrap();
            for end in [db::Status::Failed, db::Status::Cancelled] {
                let mut op = db::Operation {
                    id: uuid::Uuid::new_v4(),
                    node: "n1".into(),
                    kind: crate::operations::kinds::INSTANCE_WAKE.into(),
                    input: serde_json::json!({"instance_id": copy.id}),
                    status: db::Status::Running,
                    result: None,
                    error: None,
                    error_code: None,
                    created_at: now,
                    finished_at: None,
                };
                db::insert_operation(&op).await.unwrap();
                assert_eq!(
                    waking_linux_task_slots("n1", &[], None).await.unwrap(),
                    slots
                );
                op.status = end;
                op.finished_at = Some(now);
                let (res, signals) = count(db::finish_operation(&op)).await;
                res.unwrap();
                assert_eq!(signals, slots, "{name} {end:?}");
                assert_eq!(waking_linux_task_slots("n1", &[], None).await.unwrap(), 0);
            }
        }
    }

    #[laravel::test(app = crate::testing::testing)]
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

    #[laravel::test(app = crate::testing::testing)]
    async fn busy_reads_the_holds_of_running_operations_of_the_instance() {
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: "instance.create".into(),
            input: serde_json::json!({"instance_id": 4}),
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        db::insert_operation(&op).await.unwrap();
        assert!(
            crate::operations::kinds::instances::busy(4, &["instance.create", "instance.destroy"])
                .await
        );
        assert!(!crate::operations::kinds::instances::busy(5, &["instance.create"]).await);
        assert!(!crate::operations::kinds::instances::busy(4, &["instance.destroy"]).await);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn busy_holds_the_previous_instance_of_a_route_target_change() {
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let op = db::Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: "route.target_set".into(),
            input: serde_json::json!({"route_id": 1, "instance_id": 8, "previous_instance_id": 6}),
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: Utc::now(),
            finished_at: None,
        };
        db::insert_operation(&op).await.unwrap();
        assert!(crate::operations::kinds::instances::busy(8, &["route.target_set"]).await);
        assert!(crate::operations::kinds::instances::busy(6, &["route.target_set"]).await);
        assert!(!crate::operations::kinds::instances::busy(7, &["route.target_set"]).await);
    }

    #[laravel::test(app = crate::testing::testing)]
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

    #[laravel::test(app = crate::testing::testing)]
    async fn an_instance_runs_its_override_else_its_project_and_a_node_serves_them_all(
        _app: laravel::Application,
    ) {
        use orbit_proto::runtimes::{NodeRuntimes, Selection};
        let bun = orbit_proto::runtimes::bun().default.to_owned();
        db::insert_node("n1", "h", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        db::insert_node("n2", "h", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        // A node without Instances serves the default PHP minor alone.
        assert_eq!(node_runtimes("n1").await.unwrap(), NodeRuntimes::default());

        let pid = project("shop").await;
        let mut first = new(pid, "default", None);
        first.node = "n1".into();
        let a = insert(&first, Utc::now()).await.unwrap();
        let mut second = new(pid, "feature", None);
        second.node = "n1".into();
        let b = insert(&second, Utc::now()).await.unwrap();
        assert_eq!(
            selection(a.id).await.unwrap(),
            Some(Selection {
                php: Some("8.5".into()),
                bun: None
            })
        );
        // An override wins over the Project's minor; `None` takes the Project's again.
        set_runtime(b.id, None, Some(&bun), Utc::now())
            .await
            .unwrap();
        let b = get(b.id).await.unwrap().unwrap();
        assert_eq!(b.bun_version.as_deref(), Some(bun.as_str()));
        assert_eq!(
            selection(b.id).await.unwrap().unwrap().bun.as_deref(),
            Some(bun.as_str())
        );
        let served = node_runtimes("n1").await.unwrap();
        assert_eq!(served.php, ["8.5".to_owned()].into());
        assert_eq!(served.bun, [bun.clone()].into());
        // Another node's Instances do not count.
        assert_eq!(node_runtimes("n2").await.unwrap(), NodeRuntimes::default());
        set_runtime(b.id, None, None, Utc::now()).await.unwrap();
        assert_eq!(node_runtimes("n1").await.unwrap(), NodeRuntimes::default());
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn split_worker_node_model_guards_runtimes_processes_access_and_rename(
        app: laravel::Application,
    ) {
        use crate::access::{Caller, Scope, admit};
        use crate::db::{node_removal, node_settings, processes as pdb};

        let now = Utc::now();
        for name in ["web", "worker", "caller"] {
            db::insert_node(name, "h", &["app-prod".into()], now)
                .await
                .unwrap();
        }
        let pid = project("shop").await;
        let mut req = new(pid, "production", None);
        req.node = "web".into();
        req.worker_node = Some("worker".into());
        let i = insert(&req, now).await.unwrap();
        set_production(i.id, i.id, "main", &"a".repeat(40), now)
            .await
            .unwrap();
        let bun = orbit_proto::runtimes::bun().default.to_owned();
        set_runtime(i.id, Some("8.5"), Some(&bun), now)
            .await
            .unwrap();

        let loaded = get(i.id).await.unwrap().unwrap();
        assert!(loaded.is_split());
        assert_eq!(loaded.effective_worker_node(), "worker");

        // Worker node converges the split Instance's runtimes.
        assert_eq!(node_runtimes("worker").await.unwrap().bun, [bun].into());

        // Processes resolve to effective_worker_node().
        assert_eq!(
            pdb::instance_node(i.id).await.unwrap().as_deref(),
            Some("worker")
        );
        let proc = pdb::insert_process(
            &pdb::NewProcess {
                node: "worker".into(),
                instance_id: Some(i.id),
                project_process_id: None,
                name: "horizon".into(),
                runtime: "systemd".into(),
                spec: Map::new(),
                desired_state: "running".into(),
            },
            now,
        )
        .await
        .unwrap();

        // Node removal and app-prod role removal refuse on the worker node too.
        assert_eq!(
            node_removal::refusal_for("worker", false)
                .await
                .unwrap()
                .unwrap()
                .code,
            "node.has_instances"
        );
        assert_eq!(
            node_removal::role_refusal("worker", "app-prod")
                .await
                .unwrap()
                .unwrap()
                .code,
            "instance.host_busy"
        );

        // Scope::Instance requires grants to BOTH web and worker nodes.
        let state = crate::api::tests::state(&app).await;
        let node_id = db::node_ids::require("caller").await.unwrap();
        let caller = Caller {
            node_id,
            node: "caller".into(),
            idempotency_scope: node_id.to_string(),
            generation: Default::default(),
        };
        db::access::add_grant("caller", "web", now).await.unwrap();
        assert_eq!(
            admit(&state, &caller, &Scope::Instance(i.id))
                .await
                .unwrap(),
            Err(crate::access::Refused {
                serving: Some("worker".into())
            })
        );
        db::access::add_grant("caller", "worker", now)
            .await
            .unwrap();
        assert_eq!(
            admit(&state, &caller, &Scope::Instance(i.id))
                .await
                .unwrap(),
            Ok(())
        );

        // Node rename updates instances.worker_node via FK introspection.
        db::transaction(async |_| {
            node_settings::rename(db::node_ids::require("worker").await?, "worker-renamed").await
        })
        .await
        .unwrap();
        let renamed = get(i.id).await.unwrap().unwrap();
        assert_eq!(renamed.worker_node.as_deref(), Some("worker-renamed"));

        // Clearing worker_node reverts to single-node and realigns pre-release Processes.
        set_worker_node(i.id, None, Utc::now()).await.unwrap();
        let single = get(i.id).await.unwrap().unwrap();
        assert!(!single.is_split());
        assert_eq!(single.effective_worker_node(), "web");
        assert_eq!(
            pdb::get_process(proc.id).await.unwrap().unwrap().node,
            "web"
        );
    }
}
