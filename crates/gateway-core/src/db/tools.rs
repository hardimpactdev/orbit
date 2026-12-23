//! Tools and apt repositories per node. A repository login is a secret: it lives only in the
//! encrypted `auth` column and never leaves this module except as the agent's input.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_proto::state::ToolUpdateState;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::realtime::{self, Record};

use super::{Encrypted, Result, encrypt, json, opt_time, sql, time, ts};

/// The unified Orbit-managed Tool Manager (`orbit-agent` core tool and Orbit-delivered apps).
pub const ORBIT_MANAGER: &str = "orbit";
/// Legacy alias for the core `orbit-agent` manager (normalized to [`ORBIT_MANAGER`]).
pub const AGENT_MANAGER: &str = "agent";
pub const AGENT_PACKAGE: &str = "orbit-agent";

/// Returns `true` when `manager` is the unified Orbit manager or its legacy `agent` alias.
#[must_use]
pub fn is_orbit_or_agent_manager(manager: &str) -> bool {
    matches!(manager, ORBIT_MANAGER | AGENT_MANAGER)
}

/// Returns `true` for the core `orbit-agent` Tool under either `orbit` or legacy `agent` manager.
#[must_use]
pub fn is_core_tool(manager: &str, package: &str) -> bool {
    is_orbit_or_agent_manager(manager) && package == AGENT_PACKAGE
}

/// A release Tool's pin: the tarball, its SHA-256, the binary in it and an optional unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub url: String,
    pub sha256: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// The promoted release manifest entry this pin was taken from (`technician`, `linux-x86_64`), which the agent
    /// checks before activating the binary. Pins from before it, and manual pins, have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Box<ReleaseManifest>>,
}

/// A pin's promoted release manifest entry identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    /// The entry's component, such as `technician`.
    pub component: String,
    /// The entry's platform, such as `linux-x86_64` or `darwin-arm64`.
    pub platform: String,
    /// The SHA-256 of the executable the archive unpacks, distinct from the archive's own `sha256`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tool {
    pub id: i64,
    /// Whether nightly maintenance skips this Tool.
    pub pinned: bool,
    pub node: String,
    pub manager: String,
    pub package: String,
    /// Optional human-readable display name (e.g. `"Bear"` for `mas` package `"1091189122"`).
    pub display_name: Option<String>,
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
    /// Newer upstream version reported by the node's Tool Manager when outdated, or `None`.
    pub available_version: Option<String>,
    /// Whether updating this Tool requires quitting a running macOS desktop app.
    pub needs_quit: bool,
    /// UTC timestamp when the node last checked upstream update availability for this Tool.
    pub updates_checked_at: Option<DateTime<Utc>>,
    /// `install`, `update` or `remove`: what failed last.
    pub failed_operation: Option<String>,
    pub error_code: Option<String>,
    /// Orbit installed or adopted the package on this node.
    pub owned: bool,
    /// The last installed and confirmed [`Intent`] a rolled-back write puts back.
    pub confirmed_intent: Option<Intent>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// What an installed Tool should be and is: what a write puts back when the agent rolls the Tool back to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    pub desired_version: Option<String>,
    #[serde(default)]
    pub version_constraint: Option<String>,
    pub apt_repository_id: Option<i64>,
    pub release: Option<Release>,
    pub installed_version: Option<String>,
    /// The running binary confirmed for this agent release pin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_sha256: Option<String>,
}

impl Tool {
    /// The Tool's [`Intent`] now.
    pub fn intent(&self) -> Intent {
        Intent {
            desired_version: self.desired_version.clone(),
            version_constraint: self.version_constraint.clone(),
            apt_repository_id: self.apt_repository_id,
            release: self.release.clone(),
            installed_version: self.installed_version.clone(),
            binary_sha256: None,
        }
    }

    /// The agent Tool: every node has it, and it cannot be removed.
    pub fn is_core(&self) -> bool {
        is_core_tool(&self.manager, &self.package)
    }

    /// Only a digest confirmed for the current pin can be used to check the running agent.
    pub fn confirmed_agent_binary(&self) -> Option<&str> {
        let intent = self.confirmed_intent.as_ref()?;
        let current = self.release.as_ref()?;
        let confirmed = intent.release.as_ref()?;
        (current.sha256 == confirmed.sha256
            && current.source == confirmed.source
            && intent.desired_version == self.desired_version)
            .then_some(intent.binary_sha256.as_deref())
            .flatten()
    }

    /// The last installed and confirmed [`Intent`] a rolled-back write can put back.
    pub fn rollback_intent(&self) -> Option<Intent> {
        if !self.owned {
            return None;
        }
        if self.status == "installed" && !self.is_core() {
            Some(self.intent())
        } else {
            self.confirmed_intent.clone()
        }
    }

    /// A removal that failed: the row only lets `tool:remove` run again, so converge leaves it out.
    pub fn withdrawn(&self) -> bool {
        self.status == "failed" && self.failed_operation.as_deref() == Some("remove")
    }

    /// A removal is in flight or failed: the Tool is no longer desired and only `tool:remove`
    /// may finish it.
    pub fn is_removing(&self) -> bool {
        self.status == "removing" || self.failed_operation.as_deref() == Some("remove")
    }
}

/// A Tool query: its columns and repository name, then `$rest`.
macro_rules! tool_select {
    ($rest:literal) => {
        concat!(
            "SELECT t.id, t.node, t.manager, t.package, t.desired_version, t.apt_repository_id, r.name, t.release,
                t.status, t.installed_version, t.failed_operation, t.error_code, t.owned, t.created_at, t.updated_at,
                t.version_constraint, t.confirmed_intent, t.pinned, t.display_name,
                t.available_version, t.needs_quit, t.updates_checked_at
             FROM tools t LEFT JOIN apt_repositories r ON r.id = t.apt_repository_id ",
            $rest
        )
    };
}

fn tool_row(r: &Row) -> Result<Tool> {
    let release: Option<String> = r.try_get(7)?;
    let confirmed_intent: Option<String> = r.try_get(16)?;
    Ok(Tool {
        id: r.try_get(0)?,
        pinned: r.try_get::<i64>(17)? != 0,
        node: r.try_get(1)?,
        manager: r.try_get(2)?,
        package: r.try_get(3)?,
        display_name: r.try_get(18)?,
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
        available_version: r.try_get(19)?,
        needs_quit: r.try_get::<i64>(20)? != 0,
        updates_checked_at: opt_time(r, 21)?,
        failed_operation: r.try_get(10)?,
        error_code: r.try_get(11)?,
        owned: r.try_get::<i64>(12)? != 0,
        confirmed_intent: confirmed_intent
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| laravel::Error::msg(format!("stored confirmed_intent: {e}")))?,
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

fn intent_text(intent: Option<&Intent>) -> Option<String> {
    intent.map(|i| serde_json::to_string(i).expect("an intent serializes"))
}

pub async fn insert(t: &NewTool<'_>, now: DateTime<Utc>) -> Result<Tool> {
    let confirmed = (t.status == "installed" && t.owned).then(|| Intent {
        desired_version: t.desired_version.map(str::to_owned),
        version_constraint: t.version_constraint.map(str::to_owned),
        apt_repository_id: t.apt_repository_id,
        release: t.release.cloned(),
        installed_version: t.installed_version.map(str::to_owned),
        binary_sha256: None,
    });
    let id = sql(
        "INSERT INTO tools (node, manager, package, desired_version, apt_repository_id, release, status,
             installed_version, owned, created_at, updated_at, version_constraint, confirmed_intent)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12) RETURNING id",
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
    .bind(intent_text(confirmed.as_ref()))
    .insert_returning_id()
    .await?
    .ok_or_else(|| laravel::Error::msg("insert returned no id"))?;
    realtime::created(Record::Tool(id)).await?;
    Ok(get(id).await?.expect("inserted tool"))
}

/// Sets the nightly maintenance policy without changing the installed package.
pub async fn set_pinned(id: i64, pinned: bool) -> Result<()> {
    sql("UPDATE tools SET pinned = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(i64::from(pinned))
        .statement()
        .await?;
    realtime::updated(Record::Tool(id)).await?;
    Ok(())
}

/// Sets or clears a Tool's optional human-readable display name.
pub async fn set_display_name(id: i64, display_name: Option<&str>) -> Result<()> {
    sql("UPDATE tools SET display_name = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(display_name)
        .statement()
        .await?;
    realtime::updated(Record::Tool(id)).await?;
    Ok(())
}

/// Sets a Tool's observed upstream update availability fields (used when adopting from fresh state).
pub async fn set_update_availability(
    id: i64,
    available_version: Option<&str>,
    needs_quit: bool,
    updates_checked_at: Option<DateTime<Utc>>,
) -> Result<()> {
    sql(
        "UPDATE tools SET available_version = ?2, needs_quit = ?3, updates_checked_at = ?4
         WHERE id = ?1",
    )?
    .bind(id)
    .bind(available_version)
    .bind(i64::from(needs_quit))
    .bind(updates_checked_at.map(ts))
    .statement()
    .await?;
    realtime::updated(Record::Tool(id)).await?;
    Ok(())
}

/// macOS package managers whose adopted Tools refresh their observed version and display name.
pub const MACOS_MANAGERS: &[&str] = &[
    "brew",
    "brew-cask",
    "mas",
    "composer",
    "bun",
    "vp",
    "uv",
    "cargo",
    "pnpm",
    "npm",
];

/// Refreshes observed fields (`installed_version`, `display_name`, `available_version`,
/// `needs_quit`, `updates_checked_at`) on already-adopted macOS Tools from a node's latest state.
/// After a failed update, only a successful manager check refreshes `available_version` and
/// `updates_checked_at`. All other fields retain their values from the failed operation.
///
/// Unadopted packages are never inserted and existing rows are never deleted; adoption and removal
/// remain explicit operations. Emits `tool.updated` (without echoing `managed.changed` back to the
/// node) only when a visible field or the first-ever `updates_checked_at` changes. Returns `true`
/// when any visible field changed.
pub async fn refresh_macos_observed(
    node: &str,
    observed_tools: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    observed_names: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    observed_updates: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, ToolUpdateState>,
    >,
    updates_checked_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Result<bool> {
    if !MACOS_MANAGERS
        .iter()
        .any(|mgr| observed_tools.contains_key(*mgr))
    {
        return Ok(false);
    }
    super::transaction(async |_| {
        let existing = list(node).await?;
        let mut changed = false;

        for t in existing
            .iter()
            .filter(|t| t.owned && MACOS_MANAGERS.contains(&t.manager.as_str()))
        {
            let failed_update = match (t.status.as_str(), t.failed_operation.as_deref()) {
                ("installed", _) => false,
                ("failed", Some("update")) => true,
                _ => continue,
            };
            let Some(version) = observed_tools
                .get(&t.manager)
                .and_then(|pkgs| pkgs.get(&t.package))
                .filter(|v| !v.is_empty())
            else {
                continue;
            };
            let display_name = observed_names
                .get(&t.manager)
                .and_then(|m| m.get(&t.package))
                .map(String::as_str);
            let (available_version, needs_quit, next_checked_at) =
                if let Some(mgr_updates) = observed_updates.get(&t.manager) {
                    let pending = mgr_updates.get(&t.package).filter(|u| {
                        u.available_version
                            .as_deref()
                            .is_some_and(|avail| avail != version.as_str())
                    });
                    (
                        pending.and_then(|u| u.available_version.as_deref()),
                        pending.is_some_and(|u| u.needs_quit),
                        updates_checked_at.or(t.updates_checked_at),
                    )
                } else if failed_update {
                    continue;
                } else if t.available_version.as_deref() == Some(version.as_str()) {
                    (None, false, t.updates_checked_at)
                } else {
                    (
                        t.available_version.as_deref(),
                        t.needs_quit,
                        t.updates_checked_at,
                    )
                };

            let version_changed = t.installed_version.as_deref() != Some(version.as_str());
            let name_changed = t.display_name.as_deref() != display_name;
            let available_changed = t.available_version.as_deref() != available_version;
            let needs_quit_changed = t.needs_quit != needs_quit;
            let first_check = t.updates_checked_at.is_none() && next_checked_at.is_some();
            let checked_at_changed = t.updates_checked_at != next_checked_at;
            let visible_changed = available_changed
                || first_check
                || (!failed_update && (version_changed || name_changed || needs_quit_changed));

            if !visible_changed && !checked_at_changed {
                continue;
            }

            if failed_update {
                sql("UPDATE tools SET available_version = ?2, updates_checked_at = ?3 WHERE id = ?1")?
                    .bind(t.id)
                    .bind(available_version)
                    .bind(next_checked_at.map(ts))
                    .update()
                    .await?;
            } else if version_changed {
                let confirmed = Intent {
                    desired_version: t.desired_version.clone(),
                    version_constraint: t.version_constraint.clone(),
                    apt_repository_id: t.apt_repository_id,
                    release: t.release.clone(),
                    installed_version: Some(version.clone()),
                    binary_sha256: None,
                };
                sql("UPDATE tools
                     SET installed_version = ?2, display_name = ?3, available_version = ?4,
                         needs_quit = ?5, updates_checked_at = ?6, confirmed_intent = ?7,
                         updated_at = ?8
                     WHERE id = ?1")?
                .bind(t.id)
                .bind(version)
                .bind(display_name)
                .bind(available_version)
                .bind(i64::from(needs_quit))
                .bind(next_checked_at.map(ts))
                .bind(intent_text(Some(&confirmed)))
                .bind(ts(now))
                .update()
                .await?;
            } else if visible_changed {
                sql("UPDATE tools
                     SET display_name = ?2, available_version = ?3, needs_quit = ?4,
                         updates_checked_at = ?5, updated_at = ?6
                     WHERE id = ?1")?
                .bind(t.id)
                .bind(display_name)
                .bind(available_version)
                .bind(i64::from(needs_quit))
                .bind(next_checked_at.map(ts))
                .bind(ts(now))
                .update()
                .await?;
            } else {
                sql("UPDATE tools SET updates_checked_at = ?2 WHERE id = ?1")?
                    .bind(t.id)
                    .bind(next_checked_at.map(ts))
                    .update()
                    .await?;
            }

            if visible_changed {
                realtime::updated_observed(Record::Tool(t.id)).await?;
                changed = true;
            }
        }
        Ok(changed)
    })
    .await
}

/// Records the intent of an install or update: what the Tool should be, and that work starts.
/// When a confirmed installed Tool starts a write, its installed intent is kept as
/// `confirmed_intent` so a retry after a failed write still knows what to roll back to.
pub async fn set_intent(
    id: i64,
    desired_version: Option<&str>,
    apt_repository_id: Option<i64>,
    release: Option<&Release>,
    status: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let confirmed = match get(id).await? {
        Some(t) if t.is_core() => t.confirmed_intent,
        Some(t) if status == "installed" && t.owned => Some(Intent {
            desired_version: desired_version.map(str::to_owned),
            version_constraint: t.version_constraint,
            apt_repository_id,
            release: release.cloned(),
            installed_version: t.installed_version,
            binary_sha256: None,
        }),
        Some(t) if t.status == "installed" && t.owned => Some(t.intent()),
        Some(t) => t.confirmed_intent,
        None => None,
    };
    sql(
        "UPDATE tools SET desired_version = ?2, apt_repository_id = ?3, release = ?4, status = ?5,
             confirmed_intent = ?6, updated_at = ?7 WHERE id = ?1",
    )?
    .bind(id)
    .bind(desired_version)
    .bind(apt_repository_id)
    .bind(release_text(release))
    .bind(status)
    .bind(intent_text(confirmed.as_ref()))
    .bind(ts(now))
    .update()
    .await?;
    realtime::updated(Record::Tool(id)).await?;
    Ok(())
}

/// Records the constraint a Tool keeps from now on (an install names it on a Tool that had none).
pub async fn set_constraint(id: i64, version_constraint: Option<&str>) -> Result<()> {
    sql("UPDATE tools SET version_constraint = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(version_constraint)
        .update()
        .await?;
    realtime::updated(Record::Tool(id)).await?;
    Ok(())
}

/// Gives up the ownership of a Tool's package: its removal then only forgets the record.
pub async fn relinquish(id: i64) -> Result<()> {
    sql("UPDATE tools SET owned = 0, confirmed_intent = NULL WHERE id = ?1")?
        .bind(id)
        .update()
        .await?;
    realtime::updated(Record::Tool(id)).await?;
    Ok(())
}

pub async fn set_status(id: i64, status: &str, now: DateTime<Utc>) -> Result<()> {
    sql(
        "UPDATE tools SET status = ?2, updated_at = ?3,
             confirmed_intent = CASE WHEN status = 'installed' AND owned = 1
                 AND NOT (manager IN (?4, ?5) AND package = ?6) THEN
                 json_object('desired_version', desired_version, 'version_constraint', version_constraint,
                     'apt_repository_id', apt_repository_id, 'release', json(release),
                     'installed_version', installed_version)
                 ELSE confirmed_intent END WHERE id = ?1",
    )?
        .bind(id)
        .bind(status)
        .bind(ts(now))
        .bind(AGENT_MANAGER)
        .bind(ORBIT_MANAGER)
        .bind(AGENT_PACKAGE)
        .update()
        .await?;
    realtime::updated(Record::Tool(id)).await?;
    Ok(())
}

/// Records a write the agent finished: installed at `version`, owned, nothing failed, and keeps
/// this confirmed intent for future rollbacks.
pub async fn set_installed(
    id: i64,
    version: Option<&str>,
    binary_sha256: Option<&str>,
    now: DateTime<Utc>,
) -> Result<()> {
    let confirmed = get(id).await?.map(|t| Intent {
        desired_version: t.desired_version,
        version_constraint: t.version_constraint,
        apt_repository_id: t.apt_repository_id,
        release: t.release,
        installed_version: version.map(str::to_owned).or(t.installed_version),
        binary_sha256: binary_sha256.map(str::to_owned),
    });
    sql("UPDATE tools SET status = 'installed', installed_version = coalesce(?2, installed_version), owned = 1,
             available_version = CASE
                 WHEN ?2 IS NOT NULL AND (available_version = ?2 OR installed_version IS NOT ?2) THEN NULL
                 ELSE available_version END,
             needs_quit = CASE
                 WHEN ?2 IS NOT NULL AND (available_version = ?2 OR installed_version IS NOT ?2) THEN 0
                 ELSE needs_quit END,
             failed_operation = NULL, error_code = NULL, confirmed_intent = ?3, updated_at = ?4 WHERE id = ?1")?
    .bind(id)
    .bind(version)
    .bind(intent_text(confirmed.as_ref()))
    .bind(ts(now))
    .update()
    .await?;
    realtime::updated(Record::Tool(id)).await?;
    Ok(())
}

/// Projects the running agent independently of its desired pin and any in-flight Tool operation.
pub(super) async fn record_agent_version(
    node: &str,
    version: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let updated = sql("UPDATE tools SET installed_version = ?4, updated_at = ?5
         WHERE node = ?1 AND manager = ?2 AND package = ?3 AND installed_version IS NOT ?4
         RETURNING id")?
    .bind(node)
    .bind(ORBIT_MANAGER)
    .bind(AGENT_PACKAGE)
    .bind(version)
    .bind(ts(now))
    .scalar::<i64>()
    .await?;
    if let Some(id) = updated {
        realtime::updated_observed(Record::Tool(id)).await?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Puts back the intent `before` of Tool `id` after the agent rolled the Tool back to it: installed, with `code` kept as
/// the last error.
pub async fn restore(id: i64, before: &Intent, code: &str, now: DateTime<Utc>) -> Result<()> {
    let repo_id = match before.apt_repository_id {
        Some(rid) if get_repository(rid).await?.is_some() => Some(rid),
        _ => None,
    };
    let restored = Intent {
        apt_repository_id: repo_id,
        ..before.clone()
    };
    sql("UPDATE tools SET desired_version = ?2, apt_repository_id = ?3, release = ?4, status = 'installed',
             installed_version = ?5, failed_operation = NULL, error_code = ?6, confirmed_intent = ?7,
             updated_at = ?8, version_constraint = ?9 WHERE id = ?1")?
    .bind(id)
    .bind(&restored.desired_version)
    .bind(restored.apt_repository_id)
    .bind(release_text(restored.release.as_ref()))
    .bind(&restored.installed_version)
    .bind(code)
    .bind(intent_text(Some(&restored)))
    .bind(ts(now))
    .bind(&restored.version_constraint)
    .update()
    .await?;
    realtime::updated(Record::Tool(id)).await?;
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
    realtime::updated(Record::Tool(id)).await?;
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
    let confirmed = Intent {
        desired_version: desired_version.map(str::to_owned),
        version_constraint: get(id).await?.and_then(|t| t.version_constraint),
        apt_repository_id,
        release: None,
        installed_version: Some(version.to_owned()),
        binary_sha256: None,
    };
    sql("UPDATE tools SET status = 'installed', desired_version = ?2, apt_repository_id = ?3, installed_version = ?4,
             owned = 1, failed_operation = NULL, error_code = NULL, confirmed_intent = ?5, updated_at = ?6 WHERE id = ?1")?
    .bind(id)
    .bind(desired_version)
    .bind(apt_repository_id)
    .bind(version)
    .bind(intent_text(Some(&confirmed)))
    .bind(ts(now))
    .update()
    .await?;
    realtime::updated(Record::Tool(id)).await?;
    Ok(())
}

pub async fn delete(id: i64) -> Result<()> {
    super::transaction(async |_| {
        realtime::deleted(Record::Tool(id)).await?;
        sql("DELETE FROM tools WHERE id = ?1")?
            .bind(id)
            .delete()
            .await?;
        Ok(())
    })
    .await
}

/// Whether a `tool.remove` Operation for `tool_id` is still running.
pub async fn has_open_removal(tool_id: i64) -> Result<bool> {
    let found = sql("SELECT 1 FROM operations
         WHERE kind = 'tool.remove'
           AND status = 'running'
           AND json_extract(params, '$.tool_id') = ?1
         LIMIT 1")?
    .bind(tool_id)
    .select_one()
    .await?;
    Ok(found.is_some())
}

/// Every Process that names this Tool, whatever its state: `tool:show` lists them and
/// `tool:remove` refuses while any exists.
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
        if p.runtime != "systemd"
            || p.status != "active"
            || p.desired_state != crate::operations::kinds::PROCESS_RUNNING
        {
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
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn process_tool(process: i64) -> Result<Option<i64>> {
    Ok(sql("SELECT tool_id FROM processes WHERE id = ?1")?
        .bind(process)
        .select_one()
        .await?
        .map(|r| r.try_get::<Option<i64>>(0))
        .transpose()?
        .flatten())
}

/// Owned packages last confirmed on a repository, excluding `but` and pending removals.
pub async fn repository_packages(repository_id: i64, but: Option<i64>) -> Result<Vec<String>> {
    sql("SELECT package FROM tools WHERE
         CASE WHEN confirmed_intent IS NULL THEN apt_repository_id
              ELSE json_extract(confirmed_intent, '$.apt_repository_id') END = ?1
         AND owned = 1 AND (?2 IS NULL OR id != ?2)
         AND status != 'removing' AND coalesce(failed_operation, '') != 'remove' ORDER BY package")?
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
                (SELECT COUNT(*) FROM tools t WHERE t.node = r.node AND
                    (t.apt_repository_id = r.id OR (t.owned = 1 AND
                     json_extract(t.confirmed_intent, '$.apt_repository_id') = r.id))),
                r.created_at, r.updated_at
             FROM apt_repositories r ",
            $rest
        )
    };
}

fn repository_row(r: &Row) -> Result<AptRepository> {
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

#[cfg(test)]
mod release_tests {
    use serde_json::json;

    use super::{Release, ReleaseManifest};

    #[test]
    fn a_stored_pin_without_manifest_identity_still_decodes_and_encodes_unchanged() {
        let stored =
            json!({"url": "https://x/a.tar.gz", "sha256": "a".repeat(64), "source": "orbit-agent"});
        let release: Release = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(release.manifest, None);
        assert_eq!(serde_json::to_value(&release).unwrap(), stored);
    }

    #[test]
    fn a_manifest_pin_round_trips_and_unknown_fields_stay_refused() {
        let release = Release {
            url: "https://x/a.tar.gz".into(),
            sha256: "a".repeat(64),
            source: "orbit-agent".into(),
            unit: None,
            manifest: Some(Box::new(ReleaseManifest {
                component: "technician".into(),
                platform: "linux-x86_64".into(),
                binary_sha256: Some("b".repeat(64)),
            })),
        };
        let value = serde_json::to_value(&release).unwrap();
        assert_eq!(value["manifest"]["platform"], "linux-x86_64");
        assert_eq!(
            serde_json::from_value::<Release>(value.clone()).unwrap(),
            release
        );
        let mut unknown = value.clone();
        unknown["manifest"]["extra"] = json!(1);
        assert!(serde_json::from_value::<Release>(unknown).is_err());
        let mut unknown = value;
        unknown["extra"] = json!(1);
        assert!(serde_json::from_value::<Release>(unknown).is_err());
    }
}
