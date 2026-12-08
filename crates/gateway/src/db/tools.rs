//! Tools and apt repositories per node. A repository login is a secret: it lives only in the
//! encrypted `auth` column and never leaves this module except as the agent's input.

use chrono::{DateTime, Utc};
use laravel::db::AnyRow;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Encrypted, Result, encrypt, json, sql, time, ts};

/// The manager of the agent Tool every node has (`orbit-agent`).
pub const AGENT_MANAGER: &str = "agent";

/// A release Tool's pin: the tarball, its SHA-256, the binary in it and an optional unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub url: String,
    pub sha256: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub id: i64,
    pub node: String,
    pub manager: String,
    pub package: String,
    pub desired_version: Option<String>,
    /// A Composer range the installed version must meet (`orbit_proto::version`); apt Tools only.
    pub version_constraint: Option<String>,
    pub apt_repository_id: Option<i64>,
    /// The repository's name, read with the Tool.
    pub repository: Option<String>,
    pub release: Option<Release>,
    /// `installing`, `installed`, `updating`, `removing` or `failed`.
    pub status: String,
    pub installed_version: Option<String>,
    /// `install`, `update` or `remove`: what failed last.
    pub failed_operation: Option<String>,
    pub error_code: Option<String>,
    /// Orbit installed or adopted the package on this node.
    pub owned: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// What an installed Tool should be and is: what a write puts back when the agent rolls the Tool back to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    pub desired_version: Option<String>,
    pub apt_repository_id: Option<i64>,
    pub release: Option<Release>,
    pub installed_version: Option<String>,
}

impl Tool {
    /// The Tool's [`Intent`] now.
    pub fn intent(&self) -> Intent {
        Intent {
            desired_version: self.desired_version.clone(),
            apt_repository_id: self.apt_repository_id,
            release: self.release.clone(),
            installed_version: self.installed_version.clone(),
        }
    }

    /// The agent Tool: every node has it, and it cannot be removed.
    pub fn is_core(&self) -> bool {
        self.manager == AGENT_MANAGER
    }

    /// A removal that failed: the row only lets `tool:remove` run again, so converge leaves it out.
    pub fn withdrawn(&self) -> bool {
        self.status == "failed" && self.failed_operation.as_deref() == Some("remove")
    }
}

/// A Tool query: its columns and repository name, then `$rest`.
macro_rules! tool_select {
    ($rest:literal) => {
        concat!(
            "SELECT t.id, t.node, t.manager, t.package, t.desired_version, t.apt_repository_id, r.name, t.release,
                t.status, t.installed_version, t.failed_operation, t.error_code, t.owned, t.created_at, t.updated_at,
                t.version_constraint
             FROM tools t LEFT JOIN apt_repositories r ON r.id = t.apt_repository_id ",
            $rest
        )
    };
}

fn tool_row(r: &AnyRow) -> Result<Tool> {
    let release: Option<String> = r.try_get(7)?;
    Ok(Tool {
        id: r.try_get(0)?,
        node: r.try_get(1)?,
        manager: r.try_get(2)?,
        package: r.try_get(3)?,
        desired_version: r.try_get(4)?,
        version_constraint: r.try_get(15)?,
        apt_repository_id: r.try_get(5)?,
        repository: r.try_get(6)?,
        release: release
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| laravel::Error::msg(format!("stored release: {e}")))?,
        status: r.try_get(8)?,
        installed_version: r.try_get(9)?,
        failed_operation: r.try_get(10)?,
        error_code: r.try_get(11)?,
        owned: r.try_get::<i64>(12)? != 0,
        created_at: time(r, 13)?,
        updated_at: time(r, 14)?,
    })
}

pub async fn get(id: i64) -> Result<Option<Tool>> {
    sql(tool_select!("WHERE t.id = ?1"))?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(tool_row)
        .transpose()
}

pub async fn find(node: &str, manager: &str, package: &str) -> Result<Option<Tool>> {
    sql(tool_select!(
        "WHERE t.node = ?1 AND t.manager = ?2 AND t.package = ?3"
    ))?
    .bind(node)
    .bind(manager)
    .bind(package)
    .select_one()
    .await?
    .as_ref()
    .map(tool_row)
    .transpose()
}

/// The node's Tools ordered by id.
pub async fn list(node: &str) -> Result<Vec<Tool>> {
    sql(tool_select!("WHERE t.node = ?1 ORDER BY t.id"))?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(tool_row)
        .collect()
}

/// The fields a new Tool record holds.
#[derive(Debug, Clone)]
pub struct NewTool<'a> {
    pub node: &'a str,
    pub manager: &'a str,
    pub package: &'a str,
    pub desired_version: Option<&'a str>,
    pub version_constraint: Option<&'a str>,
    pub apt_repository_id: Option<i64>,
    pub release: Option<&'a Release>,
    pub status: &'a str,
    pub installed_version: Option<&'a str>,
    pub owned: bool,
}

fn release_text(release: Option<&Release>) -> Option<String> {
    release.map(|r| serde_json::to_string(r).expect("a release serializes"))
}

pub async fn insert(t: &NewTool<'_>, now: DateTime<Utc>) -> Result<Tool> {
    let id = sql(
        "INSERT INTO tools (node, manager, package, desired_version, apt_repository_id, release, status,
             installed_version, owned, created_at, updated_at, version_constraint)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11) RETURNING id",
    )?
    .bind(t.node)
    .bind(t.manager)
    .bind(t.package)
    .bind(t.desired_version)
    .bind(t.apt_repository_id)
    .bind(release_text(t.release))
    .bind(t.status)
    .bind(t.installed_version)
    .bind(i64::from(t.owned))
    .bind(ts(now))
    .bind(t.version_constraint)
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
    Ok(get(id).await?.expect("inserted tool"))
}

/// Records the intent of an install or update: what the Tool should be, and that work starts.
pub async fn set_intent(
    id: i64,
    desired_version: Option<&str>,
    apt_repository_id: Option<i64>,
    release: Option<&Release>,
    status: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE tools SET desired_version = ?2, apt_repository_id = ?3, release = ?4, status = ?5, updated_at = ?6 WHERE id = ?1")?
        .bind(id)
        .bind(desired_version)
        .bind(apt_repository_id)
        .bind(release_text(release))
        .bind(status)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Records the constraint a Tool keeps from now on (an install names it on a Tool that had none).
pub async fn set_constraint(id: i64, version_constraint: Option<&str>) -> Result<()> {
    sql("UPDATE tools SET version_constraint = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(version_constraint)
        .update()
        .await?;
    Ok(())
}

/// Gives up the ownership of a Tool's package: its removal then only forgets the record.
pub async fn relinquish(id: i64) -> Result<()> {
    sql("UPDATE tools SET owned = 0 WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    Ok(())
}

pub async fn set_status(id: i64, status: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE tools SET status = ?2, updated_at = ?3 WHERE id = ?1")?
        .bind(id)
        .bind(status)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Records a write the agent finished: installed at `version`, owned, nothing failed.
pub async fn set_installed(id: i64, version: Option<&str>, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE tools SET status = 'installed', installed_version = coalesce(?2, installed_version), owned = 1,
             failed_operation = NULL, error_code = NULL, updated_at = ?3 WHERE id = ?1")?
    .bind(id)
    .bind(version)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Puts back the intent `before` of Tool `id` after the agent rolled the Tool back to it: installed, with `code` kept as
/// the last error.
pub async fn restore(id: i64, before: &Intent, code: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE tools SET desired_version = ?2, apt_repository_id = ?3, release = ?4, status = 'installed',
             installed_version = ?5, failed_operation = NULL, error_code = ?6, updated_at = ?7 WHERE id = ?1")?
    .bind(id)
    .bind(&before.desired_version)
    .bind(before.apt_repository_id)
    .bind(release_text(before.release.as_ref()))
    .bind(&before.installed_version)
    .bind(code)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

/// Records a failed step.
pub async fn set_failed(id: i64, operation: &str, code: &str, now: DateTime<Utc>) -> Result<()> {
    sql("UPDATE tools SET status = 'failed', failed_operation = ?2, error_code = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(operation)
        .bind(code)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

/// Records an adoption: installed at `version` and owned.
pub async fn adopt(
    id: i64,
    desired_version: Option<&str>,
    apt_repository_id: Option<i64>,
    version: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE tools SET status = 'installed', desired_version = ?2, apt_repository_id = ?3, installed_version = ?4,
             owned = 1, failed_operation = NULL, error_code = NULL, updated_at = ?5 WHERE id = ?1")?
    .bind(id)
    .bind(desired_version)
    .bind(apt_repository_id)
    .bind(version)
    .bind(ts(now))
    .update()
    .await?;
    Ok(())
}

pub async fn delete(id: i64) -> Result<()> {
    sql("DELETE FROM tools WHERE id = ?1")?
        .bind(id)
        .delete()
        .await?;
    Ok(())
}

/// The Processes that run this Tool's program.
pub async fn dependents(id: i64) -> Result<Vec<i64>> {
    sql("SELECT id FROM processes WHERE tool_id = ?1 ORDER BY id")?
        .bind(id)
        .select()
        .await?
        .iter()
        .map(|r| r.try_get(0))
        .collect()
}

/// The Processes that run this Tool's program and that a Tool write restarts and checks, as the agent's `processes`
/// input takes them: each with its placement (`instance_id`, and `flavor: "production"` for a live production release)
/// and `health_check` when its record has one.
///
/// Only a Process that is `active` and meant to run takes part, on the node or on an `active`, awake Instance. A
/// Process the user stopped stays stopped, a failed one cannot judge the new version, and a sleeping or failed
/// Instance, or a production Instance waiting for its first release, has no container to restart it in.
pub async fn dependent_processes(id: i64) -> Result<Vec<Value>> {
    use super::instances::{power, status};
    let mut out = Vec::new();
    for process in dependents(id).await? {
        let Some(p) = super::processes::get_process(process).await? else {
            continue;
        };
        if p.status != "active" || p.desired_state != crate::operations::processes::RUNNING {
            continue;
        }
        let mut entry = serde_json::json!({"process_id": p.id, "name": p.name});
        if let Some(instance) = p.instance_id {
            let Some(inst) = super::instances::get(instance).await? else {
                continue;
            };
            if inst.status != status::ACTIVE || inst.power != power::AWAKE {
                continue;
            }
            if inst.is_production() {
                if inst.release_live.is_none() {
                    continue;
                }
                entry["flavor"] = "production".into();
            }
            entry["instance_id"] = instance.into();
        }
        if let Some(check) = p.spec.get("health_check").filter(|c| !c.is_null()) {
            entry["health_check"] = check.clone();
        }
        out.push(entry);
    }
    Ok(out)
}

/// Records the Tool a Process runs, or none.
pub async fn set_process_tool(process: i64, tool: Option<i64>) -> Result<()> {
    sql("UPDATE processes SET tool_id = ?2 WHERE id = ?1")?
        .bind(process)
        .bind(tool)
        .update()
        .await?;
    Ok(())
}

/// The Tool a Process runs.
#[cfg(test)]
pub async fn process_tool(process: i64) -> Result<Option<i64>> {
    Ok(sql("SELECT tool_id FROM processes WHERE id = ?1")?
        .bind(process)
        .select_one()
        .await?
        .map(|r| r.try_get::<Option<i64>>(0))
        .transpose()?
        .flatten())
}

/// The owned packages of a repository on its node, `but` left out.
pub async fn repository_packages(repository_id: i64, but: Option<i64>) -> Result<Vec<String>> {
    sql("SELECT package FROM tools WHERE apt_repository_id = ?1 AND owned = 1 AND (?2 IS NULL OR id != ?2)
         AND NOT (status = 'failed' AND failed_operation = 'remove') ORDER BY package")?
    .bind(repository_id)
    .bind(but)
    .select()
    .await?
    .iter()
    .map(|r| r.try_get(0))
    .collect()
}

// ---- apt repositories ----

/// A repository's definition without its name and login: `uris`, `suites`, `components`,
/// `architectures`, `signing_key`.
#[derive(Debug, Clone)]
pub struct AptRepository {
    pub id: i64,
    pub node: String,
    pub name: String,
    pub definition: Value,
    /// `{"login", "password"}`; encrypted with `APP_KEY` and never shown.
    pub auth: Option<Encrypted<Value>>,
    /// `adding`, `ready`, `removing` or `failed`.
    pub status: String,
    pub error_code: Option<String>,
    pub tool_count: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl AptRepository {
    /// The definition the agent takes: with its name and its login.
    pub fn agent_input(&self) -> Value {
        let mut out = self.definition.clone();
        out["name"] = Value::String(self.name.clone());
        if let Some(auth) = &self.auth {
            out["auth"] = auth.clone().into_inner();
        }
        out
    }
}

/// A repository query: its columns and Tool count, then `$rest`.
macro_rules! repository_select {
    ($rest:literal) => {
        concat!(
            "SELECT r.id, r.node, r.name, r.definition, r.auth, r.status, r.error_code,
                (SELECT COUNT(*) FROM tools t WHERE t.apt_repository_id = r.id), r.created_at, r.updated_at
             FROM apt_repositories r ",
            $rest
        )
    };
}

fn repository_row(r: &AnyRow) -> Result<AptRepository> {
    Ok(AptRepository {
        id: r.try_get(0)?,
        node: r.try_get(1)?,
        name: r.try_get(2)?,
        definition: json(r, 3)?,
        auth: r.try_get::<Option<Encrypted<Value>>>(4)?,
        status: r.try_get(5)?,
        error_code: r.try_get(6)?,
        tool_count: r.try_get(7)?,
        created_at: time(r, 8)?,
        updated_at: time(r, 9)?,
    })
}

pub async fn get_repository(id: i64) -> Result<Option<AptRepository>> {
    sql(repository_select!("WHERE r.id = ?1"))?
        .bind(id)
        .select_one()
        .await?
        .as_ref()
        .map(repository_row)
        .transpose()
}

pub async fn find_repository(node: &str, name: &str) -> Result<Option<AptRepository>> {
    sql(repository_select!("WHERE r.node = ?1 AND r.name = ?2"))?
        .bind(node)
        .bind(name)
        .select_one()
        .await?
        .as_ref()
        .map(repository_row)
        .transpose()
}

pub async fn list_repositories(node: &str) -> Result<Vec<AptRepository>> {
    sql(repository_select!("WHERE r.node = ?1 ORDER BY r.id"))?
        .bind(node)
        .select()
        .await?
        .iter()
        .map(repository_row)
        .collect()
}

/// Records a repository as `adding`, or puts an existing one with this name back to `adding`.
pub async fn upsert_repository(
    node: &str,
    name: &str,
    definition: &Value,
    auth: Option<Value>,
    now: DateTime<Utc>,
) -> Result<AptRepository> {
    let auth = match auth {
        Some(a) => Some(encrypt(a).await?),
        None => None,
    };
    sql("INSERT INTO apt_repositories (node, name, definition, auth, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 'adding', ?5, ?5)
         ON CONFLICT (node, name) DO UPDATE SET definition = ?3, auth = ?4, status = 'adding', error_code = NULL, updated_at = ?5")?
    .bind(node)
    .bind(name)
    .bind(definition.to_string())
    .bind(&auth)
    .bind(ts(now))
    .update()
    .await?;
    Ok(find_repository(node, name)
        .await?
        .expect("upserted repository"))
}

pub async fn set_repository_status(
    id: i64,
    status: &str,
    error_code: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    sql("UPDATE apt_repositories SET status = ?2, error_code = ?3, updated_at = ?4 WHERE id = ?1")?
        .bind(id)
        .bind(status)
        .bind(error_code)
        .bind(ts(now))
        .update()
        .await?;
    Ok(())
}

pub async fn delete_repository(id: i64) -> Result<()> {
    sql("DELETE FROM apt_repositories WHERE id = ?1")?
        .bind(id)
        .delete()
        .await?;
    Ok(())
}
