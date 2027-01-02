//! Tools and apt repositories per node. A repository login is a secret: it lives only in the
//! encrypted `auth` column and never leaves this module except as the agent's input.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_proto::packages::Observation;
use orbit_proto::state::{ToolUpdateState, covers};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::realtime::{self, Record};

use super::{Encrypted, Result, encrypt, json, opt_time, sql, time, ts};

pub(crate) mod observed;
pub use observed::{Change, Packages, record_scan};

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
    /// The promoted release manifest entry this pin was taken from (`agent`, `linux-x86_64`), which the agent
    /// checks before activating the binary. Pins from before it, and manual pins, have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Box<ReleaseManifest>>,
}

/// A pin's promoted release manifest entry identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseManifest {
    /// The entry's component, such as `agent`.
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
    /// Orbit has this Tool. False for a package the node's manager reported and nobody installed or adopted through
    /// Orbit: only [`get_any`] and [`list_all`] return those.
    pub managed: bool,
    /// What the node last said of the package, whoever manages it.
    pub observation: Option<Observation>,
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
    /// `pending`, `installing`, `installed`, `updating`, `removing` or `failed`.
    pub status: String,
    pub installed_version: Option<String>,
    /// Previously installed version retained for rollback and S3 retention pruning (Orbit apps).
    pub previous_version: Option<String>,
    /// UTC timestamp when the current installed version was delivered (Orbit apps).
    pub installed_at: Option<DateTime<Utc>>,
    /// Consecutive failed delivery attempts for the current `desired_version` (Orbit apps).
    pub delivery_attempts: i64,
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
    /// The Hub recorded this Tool only for the Mac's Simulators ([`set_for_devices`]). No caller asked for it, so the Mac
    /// writes it only while its Orbit user owns the console.
    pub for_devices: bool,
    /// [`Self::for_devices`], and Simulators are off: the package and
    /// its record stay, but nothing converges or updates it.
    pub resting: bool,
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

    /// A non-core Orbit-delivered app Tool (`manager = "orbit"`, `package != "orbit-agent"`).
    pub fn is_orbit_app(&self) -> bool {
        is_orbit_or_agent_manager(&self.manager) && !self.is_core()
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
            "SELECT t.id, (SELECT name FROM nodes WHERE id = t.node), t.manager, t.package, t.desired_version, t.apt_repository_id, r.name, t.release,
                t.status, t.installed_version, t.failed_operation, t.error_code, t.owned, t.created_at, t.updated_at,
                t.version_constraint, t.confirmed_intent, t.pinned, t.display_name,
                t.available_version, t.needs_quit, t.updates_checked_at,
                t.previous_version, t.installed_at, t.delivery_attempts,
                t.for_devices = 1 AND NOT EXISTS (SELECT 1 FROM nodes d
                    WHERE d.id = t.node AND json_extract(d.settings, '$.devices') = 1),
                t.for_devices, t.managed, t.observed_at, t.observation
             FROM tools t LEFT JOIN apt_repositories r ON r.id = t.apt_repository_id ",
            $rest
        )
    };
}

fn tool_row(r: &Row) -> Result<Tool> {
    let release: Option<String> = r.try_get(7)?;
    let confirmed_intent: Option<String> = r.try_get(16)?;
    let managed = r.try_get::<i64>(27)? != 0;
    let observation = match opt_time(r, 28)? {
        Some(observed_at) => Some(Observation {
            observed_at,
            installed: json(r, 29)?,
        }),
        None => None,
    };
    Ok(Tool {
        id: r.try_get(0)?,
        managed,
        observation,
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
        previous_version: r.try_get(22)?,
        installed_at: opt_time(r, 23)?,
        delivery_attempts: r.try_get(24)?,
        available_version: r.try_get(19)?,
        needs_quit: r.try_get::<i64>(20)? != 0,
        updates_checked_at: opt_time(r, 21)?,
        // On a package that was only seen it is a mark for the previous release of the Hub, and nothing failed.
        failed_operation: r.try_get::<Option<String>>(10)?.filter(|_| managed),
        error_code: r.try_get(11)?,
        owned: r.try_get::<i64>(12)? != 0,
        resting: r.try_get::<i64>(25)? != 0,
        for_devices: r.try_get::<i64>(26)? != 0,
        confirmed_intent: confirmed_intent
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| laravel::Error::msg(format!("stored confirmed_intent: {e}")))?,
        created_at: time(r, 13)?,
        updated_at: time(r, 14)?,
    })
}

pub async fn get(id: i64) -> Result<Option<Tool>> {
    Ok(get_any(id).await?.filter(|tool| tool.managed))
}

/// The Tool or the observed package `id`. For reads only: nothing may act on a package because it was seen.
pub async fn get_any(id: i64) -> Result<Option<Tool>> {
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
        "WHERE t.node = (SELECT id FROM nodes WHERE name = ?1) AND t.manager = ?2 AND t.package = ?3
           AND t.managed = 1"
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
    sql(tool_select!(
        "WHERE t.node = (SELECT id FROM nodes WHERE name = ?1) AND t.managed = 1 ORDER BY t.id"
    ))?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(tool_row)
    .collect()
}

/// The node's Tools and the packages that were only observed on it, ordered by id. For reads only, as [`get_any`].
pub async fn list_all(node: &str) -> Result<Vec<Tool>> {
    sql(tool_select!(
        "WHERE t.node = (SELECT id FROM nodes WHERE name = ?1) ORDER BY t.id"
    ))?
    .bind(node)
    .select()
    .await?
    .iter()
    .map(tool_row)
    .collect()
}

// ---- Orbit-delivered macOS app helpers ----

/// Lists all non-core `manager = 'orbit'` app rows across all nodes, ordered by `(node, package)`.
pub async fn list_orbit_apps() -> Result<Vec<Tool>> {
    sql(tool_select!(
        "WHERE t.manager = ?1 AND t.package != ?2 ORDER BY (SELECT name FROM nodes WHERE id = t.node) ASC, t.package ASC"
    ))?
    .bind(ORBIT_MANAGER)
    .bind(AGENT_PACKAGE)
    .select()
    .await?
    .iter()
    .map(tool_row)
    .collect()
}

/// Lists non-core `manager = 'orbit'` app rows enrolled on `ios` or `ipados` nodes whose `package`
/// matches any slug in `packages`, ordered deterministically by `(node, id)`.
pub async fn list_orbit_ios_apps_for_packages(packages: &[&str]) -> Result<Vec<Tool>> {
    let mut unique: Vec<&str> = Vec::new();
    for pkg in packages {
        if !pkg.is_empty() && *pkg != AGENT_PACKAGE && !unique.contains(pkg) {
            unique.push(pkg);
        }
    }
    if unique.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sql(tool_select!(
        "WHERE t.manager = ?1 AND t.package != ?2
           AND EXISTS (SELECT 1 FROM nodes n WHERE n.id = t.node AND n.platform IN ('ios', 'ipados'))
         ORDER BY (SELECT name FROM nodes WHERE id = t.node) ASC, t.id ASC"
    ))?
    .bind(ORBIT_MANAGER)
    .bind(AGENT_PACKAGE)
    .select()
    .await?;
    let mut out = Vec::new();
    for row in &rows {
        let tool = tool_row(row)?;
        if unique.contains(&tool.package.as_str()) {
            out.push(tool);
        }
    }
    Ok(out)
}

/// Finds the non-core `manager = 'orbit'` app Tool for `(node, package)`, if enrolled.
pub async fn find_orbit_app(node: &str, package: &str) -> Result<Option<Tool>> {
    find(node, ORBIT_MANAGER, package).await
}

/// Idempotently ensures a `(node, 'orbit', package)` app row exists (`owned = true`, initial
/// `status = 'pending'`), emitting `realtime::created` only when a new row is inserted and
/// backfilling `display_name` when previously unset.
pub async fn ensure_orbit_app_enrolled(
    node: &str,
    package: &str,
    display_name: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Tool> {
    let now_ts = ts(now);
    let inserted = sql("INSERT OR IGNORE INTO tools
            (node, manager, package, display_name, status, owned, created_at, updated_at)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, 'pending', 1, ?5, ?5)")?
    .bind(node)
    .bind(ORBIT_MANAGER)
    .bind(package)
    .bind(display_name)
    .bind(&now_ts)
    .update()
    .await?;

    let tool = find_orbit_app(node, package)
        .await?
        .ok_or_else(|| laravel::Error::msg("ensured orbit app tool missing"))?;
    if inserted > 0 {
        realtime::created(Record::Tool(tool.id)).await?;
        return Ok(tool);
    }
    if tool.display_name.is_none()
        && let Some(name) = display_name
    {
        set_display_name(tool.id, Some(name)).await?;
        return Ok(get(tool.id).await?.unwrap_or(tool));
    }
    Ok(tool)
}

/// Atomically claims an Orbit app Tool row for delivery of `desired_revision`, transitioning its
/// status to `'installing'` (first install) or `'updating'` (upgrade), clearing any prior failure
/// state, and resetting `delivery_attempts` when `desired_revision` advances.
///
/// Returns `true` when the claim succeeded.
pub async fn claim_orbit_app_delivery(
    tool_id: i64,
    desired_revision: &str,
    allow_reclaim_stale: bool,
    now: DateTime<Utc>,
) -> Result<bool> {
    let now_ts = ts(now);
    let updated = if allow_reclaim_stale {
        sql(
            "UPDATE tools
             SET delivery_attempts = CASE WHEN desired_version IS NOT ?2 THEN 0 ELSE delivery_attempts END,
                 desired_version = ?2,
                 status = CASE WHEN installed_version IS NULL THEN 'installing' ELSE 'updating' END,
                 failed_operation = NULL,
                 error_code = NULL,
                 updated_at = ?3
             WHERE id = ?1",
        )?
        .bind(tool_id)
        .bind(desired_revision)
        .bind(&now_ts)
        .update()
        .await?
    } else {
        sql(
            "UPDATE tools
             SET delivery_attempts = CASE WHEN desired_version IS NOT ?2 THEN 0 ELSE delivery_attempts END,
                 desired_version = ?2,
                 status = CASE WHEN installed_version IS NULL THEN 'installing' ELSE 'updating' END,
                 failed_operation = NULL,
                 error_code = NULL,
                 updated_at = ?3
             WHERE id = ?1 AND status NOT IN ('installing', 'updating')",
        )?
        .bind(tool_id)
        .bind(desired_revision)
        .bind(&now_ts)
        .update()
        .await?
    };

    if updated > 0 {
        realtime::updated(Record::Tool(tool_id)).await?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Marks an Orbit app Tool as `'installed'` at `revision`, shifting the prior `installed_version`
/// (when distinct from `revision`, or falling back to `receipt_previous_version`) into
/// `previous_version`, clearing `available_version`/`failed_operation`/`error_code`, resetting
/// `delivery_attempts` to `0`, and updating `installed_at` and `needs_quit`.
///
/// Returns `true` when `installed_version` or `previous_version` shifted (so S3 retention pruning
/// can re-evaluate protected pins). Returns `Ok(false)` if the row was concurrently deleted.
pub async fn mark_orbit_app_installed(
    tool_id: i64,
    revision: &str,
    receipt_previous_version: Option<&str>,
    needs_quit: bool,
    now: DateTime<Utc>,
) -> Result<bool> {
    let Some(existing) = get(tool_id).await? else {
        return Ok(false);
    };
    let old_installed = existing.installed_version.as_deref();
    let old_previous = existing.previous_version.as_deref();

    let new_previous = match old_installed {
        Some(prev) if prev != revision => Some(prev.to_owned()),
        _ => match receipt_previous_version {
            Some(prev) if prev != revision => Some(prev.to_owned()),
            _ => old_previous.map(str::to_owned),
        },
    };
    let pins_shifted = old_installed != Some(revision) || old_previous != new_previous.as_deref();

    let now_ts = ts(now);
    let updated = sql("UPDATE tools
         SET previous_version = ?2,
             installed_version = ?3,
             desired_version = ?3,
             installed_at = ?4,
             delivery_attempts = 0,
             available_version = NULL,
             needs_quit = ?5,
             status = 'installed',
             owned = 1,
             failed_operation = NULL,
             error_code = NULL,
             updated_at = ?4
         WHERE id = ?1")?
    .bind(tool_id)
    .bind(new_previous.as_deref())
    .bind(revision)
    .bind(&now_ts)
    .bind(i64::from(needs_quit))
    .update()
    .await?;
    if updated > 0 {
        realtime::updated(Record::Tool(tool_id)).await?;
    }
    Ok(pins_shifted)
}

/// Records an Orbit app delivery failure on `tools`, incrementing `delivery_attempts` when
/// `desired_version` already matched `desired_revision` (or resetting to `1` on a new revision).
pub async fn mark_orbit_app_failed(
    tool_id: i64,
    desired_revision: &str,
    operation_verb: &str,
    error_code: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let now_ts = ts(now);
    let updated = sql("UPDATE tools
         SET delivery_attempts = CASE
                 WHEN desired_version IS NOT ?2 THEN 1
                 ELSE delivery_attempts + 1
             END,
             desired_version = ?2,
             status = 'failed',
             failed_operation = ?3,
             error_code = ?4,
             updated_at = ?5
         WHERE id = ?1")?
    .bind(tool_id)
    .bind(desired_revision)
    .bind(operation_verb)
    .bind(error_code)
    .bind(&now_ts)
    .update()
    .await?;
    if updated > 0 {
        realtime::updated(Record::Tool(tool_id)).await?;
    }
    Ok(())
}

/// Records an available newer revision for an Orbit app Tool (when `pinned`, inside the 15-minute
/// coalescing cooldown, or deferred while the node is busy), emitting `realtime::updated` only
/// when `available_version` or the first-ever `updates_checked_at` changes.
pub async fn mark_orbit_app_available(
    tool_id: i64,
    available_revision: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let Some(existing) = get(tool_id).await? else {
        return Ok(false);
    };
    let available_changed = existing.available_version.as_deref() != Some(available_revision);
    let first_check = existing.updates_checked_at.is_none();
    let visible_changed = available_changed || first_check;
    let now_ts = ts(now);

    if visible_changed {
        let updated = sql("UPDATE tools
             SET available_version = ?2,
                 updates_checked_at = ?3,
                 updated_at = ?3
             WHERE id = ?1")?
        .bind(tool_id)
        .bind(available_revision)
        .bind(&now_ts)
        .update()
        .await?;
        if updated > 0 {
            realtime::updated(Record::Tool(tool_id)).await?;
            return Ok(true);
        }
    } else if existing.updates_checked_at != Some(now) {
        sql("UPDATE tools SET updates_checked_at = ?2 WHERE id = ?1")?
            .bind(tool_id)
            .bind(&now_ts)
            .update()
            .await?;
    }
    Ok(false)
}

/// Clears backoff attempts, cooldown timestamp, and any failed status on an Orbit app Tool so a
/// manual `POST /tools/{id}/update` pushes immediately without waiting on cooldown or backoff.
pub async fn reset_orbit_app_for_force_update(tool_id: i64, now: DateTime<Utc>) -> Result<bool> {
    let Some(existing) = get(tool_id).await? else {
        return Ok(false);
    };
    let needs_change = existing.delivery_attempts != 0
        || existing.installed_at.is_some()
        || existing.status == "failed"
        || existing.failed_operation.is_some()
        || existing.error_code.is_some();
    if !needs_change {
        return Ok(false);
    }
    let now_ts = ts(now);
    let updated = sql(
        "UPDATE tools
         SET delivery_attempts = 0,
             installed_at = NULL,
             status = CASE
                 WHEN status = 'failed' THEN CASE WHEN installed_version IS NOT NULL THEN 'installed' ELSE 'pending' END
                 ELSE status
             END,
             failed_operation = CASE WHEN status = 'failed' THEN NULL ELSE failed_operation END,
             error_code = CASE WHEN status = 'failed' THEN NULL ELSE error_code END,
             updated_at = ?2
         WHERE id = ?1",
    )?
    .bind(tool_id)
    .bind(&now_ts)
    .update()
    .await?;
    if updated > 0 {
        realtime::updated(Record::Tool(tool_id)).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Releases a single non-core Orbit app Tool stuck in `'installing'` or `'updating'` after a
/// Hub restart back to `'installed'` (if `installed_version` is present) or `'pending'`.
pub async fn release_interrupted_orbit_app(
    node: &str,
    package: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    if package == AGENT_PACKAGE {
        return Ok(false);
    }
    let Some(existing) = find_orbit_app(node, package).await? else {
        return Ok(false);
    };
    if !matches!(existing.status.as_str(), "installing" | "updating") {
        return Ok(false);
    }
    let next_status = if existing.installed_version.is_some() {
        "installed"
    } else {
        "pending"
    };
    let now_ts = ts(now);
    let updated = sql("UPDATE tools
         SET status = ?2, updated_at = ?3
         WHERE id = ?1 AND status IN ('installing', 'updating')")?
    .bind(existing.id)
    .bind(next_status)
    .bind(&now_ts)
    .update()
    .await?;
    if updated > 0 {
        realtime::updated(Record::Tool(existing.id)).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Releases all non-core `manager = 'orbit'` Tool rows stuck in `'installing'` or `'updating'` on
/// Hub startup that have no open (`queued`/`running`) `macos.ios_delivery` or
/// `macos.app_install` Operation, resetting them back to `'installed'` (if `installed_version IS
/// NOT NULL`) or `'pending'`.
///
/// Actively resumed durable `macos.ios_delivery` (and any open `macos.app_install`) Operations
/// retain their `'installing'`/`'updating'` Tool rows so mid-flight `DELETE`/`UPDATE` guards stay
/// intact across Hub restarts.
pub async fn release_interrupted_orbit_apps(now: DateTime<Utc>) -> Result<usize> {
    let stuck: Vec<(i64, bool)> = sql("SELECT t.id, t.installed_version IS NOT NULL
         FROM tools t
         WHERE t.manager = ?1
           AND t.package != ?2
           AND t.status IN ('installing', 'updating')
           AND NOT EXISTS (
               SELECT 1 FROM operations o
               WHERE o.status IN ('queued', 'running')
                 AND (
                     (o.kind = ?3 AND (
                         json_extract(o.params, '$.tool_id') = t.id
                         OR (json_extract(o.params, '$.device_node') = t.node
                             AND json_extract(o.params, '$.package') = t.package)
                     ))
                     OR (o.kind = ?4 AND o.node = t.node
                         AND (json_extract(o.params, '$.package') = t.package
                              OR json_extract(o.params, '$.app') = t.package))
                 )
           )")?
    .bind(ORBIT_MANAGER)
    .bind(AGENT_PACKAGE)
    .bind(crate::operations::kinds::MACOS_IOS_DELIVERY)
    .bind(crate::operations::kinds::MACOS_APP_INSTALL)
    .select()
    .await?
    .into_iter()
    .map(|row| Ok((row.try_get::<i64>(0)?, row.try_get::<i64>(1)? != 0)))
    .collect::<Result<Vec<_>>>()?;

    let now_ts = ts(now);
    let mut released = 0usize;
    for (id, has_installed) in stuck {
        let next_status = if has_installed {
            "installed"
        } else {
            "pending"
        };
        let updated = sql("UPDATE tools
             SET status = ?2, updated_at = ?3
             WHERE id = ?1 AND status IN ('installing', 'updating')")?
        .bind(id)
        .bind(next_status)
        .bind(&now_ts)
        .update()
        .await?;
        if updated > 0 {
            realtime::updated(Record::Tool(id)).await?;
            released += 1;
        }
    }
    Ok(released)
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

/// Records a new Tool. A package that was only observed until now becomes this Tool, with its evidence.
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
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12)
         ON CONFLICT (node, manager, package) DO UPDATE SET managed = 1, desired_version = excluded.desired_version,
             apt_repository_id = excluded.apt_repository_id, release = excluded.release, status = excluded.status,
             installed_version = excluded.installed_version, owned = excluded.owned, failed_operation = NULL,
             display_name = NULL, available_version = NULL, updates_checked_at = NULL,
             created_at = excluded.created_at, updated_at = excluded.updated_at,
             version_constraint = excluded.version_constraint, confirmed_intent = excluded.confirmed_intent
         WHERE managed = 0
         RETURNING id",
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

/// Records whether the Hub keeps Tool `id` only for the Mac's Simulators. A caller who installs, updates or adopts it makes
/// it their own, and it then outlives the switch.
pub async fn set_for_devices(id: i64, for_devices: bool) -> Result<()> {
    sql("UPDATE tools SET for_devices = ?2 WHERE id = ?1")?
        .bind(id)
        .bind(i64::from(for_devices))
        .update()
        .await?;
    Ok(())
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
/// A Tool that the manager's check did not cover keeps what the last one said, with its time, while its version is the one
/// that check was about. A version that no check looked at or offered has neither an offer nor a time.
///
/// Every installed package, in `observed_packages`, also keeps its evidence ([`observed`]), without becoming a Tool:
/// adoption and removal remain explicit operations. Emits `tool.updated` (without echoing `managed.changed` back to the
/// node) only when a visible field or the first-ever `updates_checked_at` changes. Returns `true`
/// when any visible field changed.
pub async fn refresh_macos_observed(
    node: &str,
    observed_tools: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    observed_packages: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, Vec<String>>,
    >,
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
        for (manager, versions) in observed_packages
            .iter()
            .filter(|(manager, _)| MACOS_MANAGERS.contains(&manager.as_str()))
        {
            observed::record_versions(
                node,
                manager,
                versions,
                observed_names.get(manager),
                observed_updates.get(manager).zip(updates_checked_at),
                now,
            )
            .await?;
        }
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
                if let Some(mgr_updates) = observed_updates
                    .get(&t.manager)
                    .filter(|updates| covers(updates, &t.package, version))
                {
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
                } else if t.installed_version.as_deref() != Some(version.as_str()) {
                    // No check looked at this version or offered it, so the last one says nothing of it.
                    (None, false, None)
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
/// this confirmed intent for future rollbacks. What the last check said stays only while it is about `version`.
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
             updates_checked_at = CASE
                 WHEN ?2 IS NOT NULL AND installed_version IS NOT ?2 AND available_version IS NOT ?2 THEN NULL
                 ELSE updates_checked_at END,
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
         WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND manager = ?2 AND package = ?3 AND installed_version IS NOT ?4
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

/// Records an adoption: installed at `version` and owned. What the last check said stays only while it is about `version`.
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
             owned = 1, failed_operation = NULL, error_code = NULL, confirmed_intent = ?5, updated_at = ?6,
             available_version = iif(installed_version IS ?4, available_version, NULL),
             needs_quit = iif(installed_version IS ?4, needs_quit, 0),
             updates_checked_at = iif(installed_version IS ?4 OR available_version IS ?4, updates_checked_at, NULL)
         WHERE id = ?1")?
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
            "SELECT r.id, (SELECT name FROM nodes WHERE id = r.node), r.name, r.definition, r.auth, r.status, r.error_code,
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
    sql(repository_select!(
        "WHERE r.node = (SELECT id FROM nodes WHERE name = ?1) AND r.name = ?2"
    ))?
    .bind(node)
    .bind(name)
    .select_one()
    .await?
    .as_ref()
    .map(repository_row)
    .transpose()
}

pub async fn list_repositories(node: &str) -> Result<Vec<AptRepository>> {
    sql(repository_select!(
        "WHERE r.node = (SELECT id FROM nodes WHERE name = ?1) ORDER BY r.id"
    ))?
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
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, 'adding', ?5, ?5)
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
                component: "agent".into(),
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

#[cfg(test)]
mod orbit_app_tests {
    use chrono::Utc;

    use crate::db::{self, tools as tdb};

    #[laravel::test(app = crate::testing::testing)]
    async fn migration_backfills_and_drops_macos_app_deliveries_idempotently() {
        const CREATE_LEGACY: &str = "2026_12_17_160000_macos_app_deliveries";
        const BACKFILL: &str = "2026_12_23_130000_orbit_app_delivery_tools";
        const DROP_LEGACY: &str = "2026_12_23_150000_drop_macos_app_deliveries";

        let has_legacy_table = async || -> bool {
            db::sql(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'macos_app_deliveries'",
            )
            .unwrap()
            .scalar::<String>()
            .await
            .unwrap()
            .is_some()
        };

        // Fresh databases drop `macos_app_deliveries` by the end of the migration chain.
        assert!(!has_legacy_table().await);

        let now = Utc::now();
        db::insert_node("mac-mig", "10.44.0.21", &[], now)
            .await
            .unwrap();
        let c1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let c2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let c3 = "cccccccccccccccccccccccccccccccccccccccc";
        let ts = db::ts(now);

        // Recreate the legacy table via its historical migration to verify upgrading databases
        // still backfill cleanly before the drop migration removes it.
        db::sql("DELETE FROM migrations WHERE migration = ?1")
            .unwrap()
            .bind(CREATE_LEGACY)
            .statement()
            .await
            .unwrap();
        crate::app::migrate().await.unwrap();
        assert!(has_legacy_table().await);

        // Seed legacy `macos_app_deliveries` rows covering installed, running (upgrade), failed,
        // and deferred_busy statuses, plus re-running backfill to prove idempotency.
        for (app_id, desired, installed, prev, status, last_err, attempts, installed_at) in [
            (
                "commander",
                c2,
                Some(c2),
                Some(c1),
                "installed",
                None,
                0i64,
                Some(ts.as_str()),
            ),
            (
                "station",
                c3,
                Some(c2),
                Some(c1),
                "running",
                None,
                0i64,
                Some(ts.as_str()),
            ),
            (
                "orbit",
                c1,
                None,
                None,
                "failed",
                Some("download_failed"),
                2i64,
                None,
            ),
            (
                "remote-control",
                c1,
                None,
                None,
                "deferred_busy",
                None,
                0i64,
                None,
            ),
        ] {
            db::sql(
                "INSERT INTO macos_app_deliveries
                    (node_id, app_id, desired_revision, installed_revision, previous_revision,
                     status, last_error, attempts, updated_at, installed_at)
                 VALUES ('mac-mig', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .unwrap()
            .bind(app_id)
            .bind(desired)
            .bind(installed)
            .bind(prev)
            .bind(status)
            .bind(last_err)
            .bind(attempts)
            .bind(&ts)
            .bind(installed_at)
            .statement()
            .await
            .unwrap();
        }

        for _ in 0..2 {
            crate::testing::before_node_ids().await;
            db::sql("DELETE FROM migrations WHERE migration = ?1")
                .unwrap()
                .bind(BACKFILL)
                .statement()
                .await
                .unwrap();
            crate::app::migrate().await.unwrap();
        }

        // Dropping `macos_app_deliveries` is idempotent and preserves all backfilled `tools` rows.
        for _ in 0..2 {
            db::sql("DELETE FROM migrations WHERE migration = ?1")
                .unwrap()
                .bind(DROP_LEGACY)
                .statement()
                .await
                .unwrap();
            crate::app::migrate().await.unwrap();
            assert!(!has_legacy_table().await);
        }

        let cmd = tdb::find_orbit_app("mac-mig", "commander")
            .await
            .unwrap()
            .expect("Conn backfilled");
        assert_eq!(cmd.status, "installed");
        assert_eq!(cmd.display_name.as_deref(), Some("Commander"));
        assert_eq!(cmd.desired_version.as_deref(), Some(c2));
        assert_eq!(cmd.installed_version.as_deref(), Some(c2));
        assert_eq!(cmd.previous_version.as_deref(), Some(c1));
        assert!(cmd.installed_at.is_some());
        assert_eq!(cmd.delivery_attempts, 0);
        assert!(cmd.owned);

        let sta = tdb::find_orbit_app("mac-mig", "station")
            .await
            .unwrap()
            .expect("Conn Server backfilled");
        assert_eq!(sta.status, "updating");
        assert_eq!(sta.installed_version.as_deref(), Some(c2));
        assert_eq!(sta.previous_version.as_deref(), Some(c1));

        let orb = tdb::find_orbit_app("mac-mig", "orbit")
            .await
            .unwrap()
            .expect("orbit backfilled");
        assert_eq!(orb.status, "failed");
        assert_eq!(orb.failed_operation.as_deref(), Some("install"));
        assert_eq!(orb.error_code.as_deref(), Some("download_failed"));
        assert_eq!(orb.delivery_attempts, 2);

        let rc = tdb::find_orbit_app("mac-mig", "remote-control")
            .await
            .unwrap()
            .expect("remote-control backfilled");
        assert_eq!(rc.status, "pending");
        assert_eq!(rc.delivery_attempts, 0);

        // Release interrupted Orbit apps resets stuck `updating` -> `installed` and `installing` -> `pending`.
        let extra = tdb::ensure_orbit_app_enrolled("mac-mig", "sample-app", Some("Sample"), now)
            .await
            .unwrap();
        assert!(
            tdb::claim_orbit_app_delivery(extra.id, c1, false, now)
                .await
                .unwrap()
        );
        assert_eq!(
            tdb::get(extra.id).await.unwrap().unwrap().status,
            "installing"
        );

        let released = tdb::release_interrupted_orbit_apps(now).await.unwrap();
        assert_eq!(released, 2);
        assert_eq!(tdb::get(sta.id).await.unwrap().unwrap().status, "installed");
        assert_eq!(tdb::get(extra.id).await.unwrap().unwrap().status, "pending");
    }

    /// Every Mac's rows take their present packages and names. A Mac that has both rows keeps the present one with the newer
    /// install, whichever row that is on, and a pin on either. Rows of other apps and devices stay.
    #[laravel::test(app = crate::testing::testing)]
    async fn mac_app_rows_take_their_present_packages_without_conflicts() {
        const RENAME: &str = "2026_12_28_110000_mac_app_names";
        let [former_conn, former_server] = ["commander", "station"];
        let older = Utc::now() - chrono::TimeDelta::hours(2);
        let newer = older + chrono::TimeDelta::hours(1);
        let [c1, c2, c3] = ["a", "b", "c"].map(|c| c.repeat(40));
        for (node, platform) in [
            ("only-former", "macos"),
            ("former-newer", "macos"),
            ("present-newer", "macos"),
            ("never-installed", "macos"),
            ("phone", "ios"),
        ] {
            db::insert_node(node, "10.44.0.21", &[], older)
                .await
                .unwrap();
            db::sql("UPDATE nodes SET platform = ?2 WHERE name = ?1")
                .unwrap()
                .bind(node)
                .bind(platform)
                .statement()
                .await
                .unwrap();
        }
        // Enrolls `package` on `node`, installed at each of `installs`.
        let seed = async |node: &str, package: &str, name, installs: &[(&str, _)]| {
            let tool = tdb::ensure_orbit_app_enrolled(node, package, name, older)
                .await
                .unwrap();
            for (commit, at) in installs {
                tdb::mark_orbit_app_installed(tool.id, commit, None, false, *at)
                    .await
                    .unwrap();
            }
            tool.id
        };
        let pin = async |id: i64| {
            db::sql("UPDATE tools SET pinned = 1 WHERE id = ?1")
                .unwrap()
                .bind(id)
                .statement()
                .await
                .unwrap();
        };
        let former_name = Some("Former name");
        let conn = seed(
            "only-former",
            former_conn,
            Some("Former name"),
            &[(&c1, older), (&c2, newer)],
        )
        .await;
        let server = seed("only-former", former_server, former_name, &[(&c3, older)]).await;
        seed("only-former", "orbit", Some("Orbit"), &[(&c1, older)]).await;
        seed(
            "former-newer",
            former_conn,
            None,
            &[(&c1, older), (&c2, newer)],
        )
        .await;
        let present = seed("former-newer", "conn", None, &[(&c3, older)]).await;
        pin(present).await;
        pin(seed("present-newer", former_server, former_name, &[(&c1, older)]).await).await;
        seed("present-newer", "conn_server", None, &[(&c3, newer)]).await;
        seed("never-installed", former_conn, None, &[(&c1, older)]).await;
        seed("never-installed", "conn", None, &[]).await;
        seed("phone", former_conn, Some("Former name"), &[(&c1, older)]).await;

        let rows = async || {
            tdb::list_orbit_apps()
                .await
                .unwrap()
                .into_iter()
                .map(|t| {
                    let installed = t.installed_version.unwrap_or_default();
                    (
                        (t.node, t.package, t.display_name.unwrap_or_default()),
                        (t.status, installed, t.previous_version, t.pinned),
                    )
                })
                .collect::<Vec<_>>()
        };
        let row = |node: &str,
                   package: &str,
                   name: &str,
                   installed: &str,
                   previous: Option<&str>,
                   pinned| {
            (
                (node.to_owned(), package.to_owned(), name.to_owned()),
                (
                    "installed".to_owned(),
                    installed.to_owned(),
                    previous.map(str::to_owned),
                    pinned,
                ),
            )
        };
        let (mac, server_name) = ("Conn for Mac", "Conn Server");
        let expected = [
            row("former-newer", "conn", mac, &c2, Some(&c1), true),
            row("never-installed", "conn", mac, &c1, None, false),
            row("only-former", "conn", mac, &c2, Some(&c1), false),
            row("only-former", "conn_server", server_name, &c3, None, false),
            row("only-former", "orbit", "Orbit", &c1, None, false),
            row("phone", former_conn, "Former name", &c1, None, false),
            row("present-newer", "conn_server", server_name, &c3, None, true),
        ];
        for _ in 0..2 {
            crate::testing::before_node_ids().await;
            db::sql("DELETE FROM migrations WHERE migration = ?1")
                .unwrap()
                .bind(RENAME)
                .statement()
                .await
                .unwrap();
            crate::app::migrate().await.unwrap();
            assert_eq!(rows().await, expected);
        }
        // A renamed row is the same row.
        for (id, package) in [(conn, "conn"), (server, "conn_server")] {
            assert_eq!(tdb::get(id).await.unwrap().unwrap().package, package);
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn release_interrupted_orbit_apps_preserves_open_durable_ios_delivery() {
        let now = Utc::now();
        let c1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let c2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        db::insert_node("relay-mac", "10.44.0.20", &[], now)
            .await
            .unwrap();
        db::access::insert_operator_node("phone-1", "10.44.0.31", "ios", now)
            .await
            .unwrap();
        db::access::insert_operator_node("tablet-1", "10.44.0.32", "ipados", now)
            .await
            .unwrap();

        let active_phone =
            tdb::ensure_orbit_app_enrolled("phone-1", "acme-ios", Some("Acme iOS"), now)
                .await
                .unwrap();
        assert!(
            tdb::claim_orbit_app_delivery(active_phone.id, c1, false, now)
                .await
                .unwrap()
        );

        let orphan_tablet =
            tdb::ensure_orbit_app_enrolled("tablet-1", "acme-ios", Some("Acme iOS"), now)
                .await
                .unwrap();
        tdb::mark_orbit_app_installed(orphan_tablet.id, c1, None, false, now)
            .await
            .unwrap();
        assert!(
            tdb::claim_orbit_app_delivery(orphan_tablet.id, c2, false, now)
                .await
                .unwrap()
        );

        // Open running durable `macos.ios_delivery` operation for `phone-1` (no open op for `tablet-1`).
        let open_op = crate::operations::record(
            "relay-mac",
            crate::operations::kinds::MACOS_IOS_DELIVERY,
            serde_json::json!({
                "pipeline_id": "acme-ios",
                "device_alias": "phone-1",
                "device_node": "phone-1",
                "package": "acme-ios",
                "tool_id": active_phone.id,
            }),
        )
        .await
        .unwrap();
        assert!(open_op.status.is_open());

        let released = tdb::release_interrupted_orbit_apps(now).await.unwrap();
        assert_eq!(
            released, 1,
            "only the orphaned tablet row should be released"
        );
        assert_eq!(
            tdb::get(active_phone.id).await.unwrap().unwrap().status,
            "installing",
            "actively resumed durable iOS delivery must keep its installing status"
        );
        assert_eq!(
            tdb::get(orphan_tablet.id).await.unwrap().unwrap().status,
            "installed",
            "interrupted row without an open operation must reset to installed"
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn orbit_app_delivery_helpers_track_lifecycle_and_force_reset() {
        let now = Utc::now();
        db::insert_node("mac-life", "10.44.0.22", &[], now)
            .await
            .unwrap();
        let c1 = "1111111111111111111111111111111111111111";
        let c2 = "2222222222222222222222222222222222222222";

        let tool =
            tdb::ensure_orbit_app_enrolled("mac-life", "sample-app", Some("Sample App"), now)
                .await
                .unwrap();
        assert_eq!(tool.status, "pending");
        assert!(tool.owned);
        assert!(tool.is_orbit_app());

        assert!(
            tdb::claim_orbit_app_delivery(tool.id, c1, false, now)
                .await
                .unwrap()
        );
        assert!(
            !tdb::claim_orbit_app_delivery(tool.id, c1, false, now)
                .await
                .unwrap()
        );

        let shifted = tdb::mark_orbit_app_installed(tool.id, c1, None, true, now)
            .await
            .unwrap();
        assert!(shifted);
        let after_v1 = tdb::get(tool.id).await.unwrap().unwrap();
        assert_eq!(after_v1.status, "installed");
        assert_eq!(after_v1.installed_version.as_deref(), Some(c1));
        assert!(after_v1.previous_version.is_none());
        assert!(after_v1.needs_quit);
        assert!(after_v1.installed_at.is_some());

        // Recording available_version sets updates_checked_at and only emits on change.
        assert!(
            tdb::mark_orbit_app_available(tool.id, c2, now)
                .await
                .unwrap()
        );
        assert!(
            !tdb::mark_orbit_app_available(tool.id, c2, now)
                .await
                .unwrap()
        );

        // Failure increments delivery_attempts for same commit, then resets on force update.
        tdb::mark_orbit_app_failed(
            tool.id,
            c2,
            "update",
            "macos_app_install.download_failed",
            now,
        )
        .await
        .unwrap();
        tdb::mark_orbit_app_failed(
            tool.id,
            c2,
            "update",
            "macos_app_install.download_failed",
            now,
        )
        .await
        .unwrap();
        let failed = tdb::get(tool.id).await.unwrap().unwrap();
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.delivery_attempts, 2);

        assert!(
            tdb::reset_orbit_app_for_force_update(tool.id, now)
                .await
                .unwrap()
        );
        let reset = tdb::get(tool.id).await.unwrap().unwrap();
        assert_eq!(reset.status, "installed");
        assert_eq!(reset.delivery_attempts, 0);
        assert!(reset.installed_at.is_none());
        assert!(reset.error_code.is_none());
    }
}
