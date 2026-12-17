//! Durable per-`(node_id, app_id)` delivery ledger for automated macOS `.app` installs.
//!
//! Tracks `desired_revision`, `installed_revision`, and rollback-eligible `previous_revision`
//! (all 40-char commit SHAs) so the S3/local release retention pruner protects every revision
//! currently installed, in-flight, or rollback-pinned on any enrolled macOS node.

use chrono::{DateTime, Utc};
use laravel::db::Row;
use serde::{Deserialize, Serialize};

use super::{Result, opt_time, sql, time, ts};

/// Closed lifecycle status stored in `macos_app_deliveries.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Pending,
    Running,
    Installed,
    DeferredBusy,
    Failed,
}

impl DeliveryStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Installed => "installed",
            Self::DeferredBusy => "deferred_busy",
            Self::Failed => "failed",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "running" => Some(Self::Running),
            "installed" => Some(Self::Installed),
            "deferred_busy" => Some(Self::DeferredBusy),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// One durable row in `macos_app_deliveries`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MacosAppDelivery {
    pub node_id: String,
    pub app_id: String,
    pub desired_revision: String,
    pub installed_revision: Option<String>,
    pub previous_revision: Option<String>,
    pub status: DeliveryStatus,
    pub last_operation_id: Option<String>,
    pub last_error: Option<String>,
    pub attempts: u32,
    pub updated_at: DateTime<Utc>,
    pub installed_at: Option<DateTime<Utc>>,
}

fn parse_row(r: &Row) -> Result<MacosAppDelivery> {
    let status_raw: String = r.try_get(5)?;
    let status = DeliveryStatus::parse(&status_raw)
        .ok_or_else(|| laravel::Error::msg(format!("unknown delivery status {status_raw:?}")))?;
    let attempts_i64: i64 = r.try_get(8)?;
    let attempts = u32::try_from(attempts_i64.max(0)).unwrap_or(u32::MAX);
    Ok(MacosAppDelivery {
        node_id: r.try_get(0)?,
        app_id: r.try_get(1)?,
        desired_revision: r.try_get(2)?,
        installed_revision: r.try_get(3)?,
        previous_revision: r.try_get(4)?,
        status,
        last_operation_id: r.try_get(6)?,
        last_error: r.try_get(7)?,
        attempts,
        updated_at: time(r, 9)?,
        installed_at: opt_time(r, 10)?,
    })
}

/// Fetches the delivery row for `(node_id, app_id)`, if any.
pub async fn get(node_id: &str, app_id: &str) -> Result<Option<MacosAppDelivery>> {
    sql(
        "SELECT node_id, app_id, desired_revision, installed_revision, previous_revision,
                status, last_operation_id, last_error, attempts, updated_at, installed_at
         FROM macos_app_deliveries
         WHERE node_id = ?1 AND app_id = ?2",
    )?
    .bind(node_id)
    .bind(app_id)
    .select_one()
    .await?
    .as_ref()
    .map(parse_row)
    .transpose()
}

/// Lists all delivery rows for one `app_id`, ordered by `node_id ASC`.
pub async fn list_for_app(app_id: &str) -> Result<Vec<MacosAppDelivery>> {
    sql(
        "SELECT node_id, app_id, desired_revision, installed_revision, previous_revision,
                status, last_operation_id, last_error, attempts, updated_at, installed_at
         FROM macos_app_deliveries
         WHERE app_id = ?1
         ORDER BY node_id ASC",
    )?
    .bind(app_id)
    .select()
    .await?
    .iter()
    .map(parse_row)
    .collect()
}

/// Records a busy deferral for `(node_id, app_id)` without burning retry attempts and without
/// overwriting a live `running` row.
///
/// If a newer `desired_revision` is now targeted compared to the stored row, `attempts` resets to
/// `0` and `last_error` is cleared.
pub async fn record_deferred_busy(
    node_id: &str,
    app_id: &str,
    desired_revision: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let now_ts = ts(now);
    sql("INSERT INTO macos_app_deliveries
            (node_id, app_id, desired_revision, status, attempts, updated_at)
         VALUES (?1, ?2, ?3, 'deferred_busy', 0, ?4)
         ON CONFLICT (node_id, app_id) DO UPDATE SET
            attempts = CASE
                WHEN macos_app_deliveries.desired_revision != excluded.desired_revision THEN 0
                ELSE macos_app_deliveries.attempts
            END,
            last_error = CASE
                WHEN macos_app_deliveries.desired_revision != excluded.desired_revision THEN NULL
                ELSE macos_app_deliveries.last_error
            END,
            desired_revision = excluded.desired_revision,
            status = 'deferred_busy',
            updated_at = excluded.updated_at
         WHERE macos_app_deliveries.status != 'running'")?
    .bind(node_id)
    .bind(app_id)
    .bind(desired_revision)
    .bind(&now_ts)
    .update()
    .await?;
    Ok(())
}

/// Atomically claims `(node_id, app_id)` as `running` for `desired_revision` if it is not already
/// `running` (or unconditionally if `allow_reclaim_stale_running` is `true`, after verifying its
/// recorded operation is no longer open).
///
/// Resets `attempts` to `0` and clears `last_error` when `desired_revision` advances to a newer
/// revision. Returns `true` when the claim succeeded.
pub async fn claim_running(
    node_id: &str,
    app_id: &str,
    desired_revision: &str,
    operation_id: &str,
    allow_reclaim_stale_running: bool,
    now: DateTime<Utc>,
) -> Result<bool> {
    let now_ts = ts(now);
    let inserted = sql("INSERT OR IGNORE INTO macos_app_deliveries
            (node_id, app_id, desired_revision, status, last_operation_id, attempts, updated_at)
         VALUES (?1, ?2, ?3, 'running', ?4, 0, ?5)")?
    .bind(node_id)
    .bind(app_id)
    .bind(desired_revision)
    .bind(operation_id)
    .bind(&now_ts)
    .update()
    .await?;
    if inserted > 0 {
        return Ok(true);
    }

    let updated = if allow_reclaim_stale_running {
        sql("UPDATE macos_app_deliveries
             SET attempts = CASE WHEN desired_revision != ?3 THEN 0 ELSE attempts END,
                 last_error = CASE WHEN desired_revision != ?3 THEN NULL ELSE last_error END,
                 desired_revision = ?3,
                 status = 'running',
                 last_operation_id = ?4,
                 updated_at = ?5
             WHERE node_id = ?1 AND app_id = ?2")?
        .bind(node_id)
        .bind(app_id)
        .bind(desired_revision)
        .bind(operation_id)
        .bind(&now_ts)
        .update()
        .await?
    } else {
        sql("UPDATE macos_app_deliveries
             SET attempts = CASE WHEN desired_revision != ?3 THEN 0 ELSE attempts END,
                 last_error = CASE WHEN desired_revision != ?3 THEN NULL ELSE last_error END,
                 desired_revision = ?3,
                 status = 'running',
                 last_operation_id = ?4,
                 updated_at = ?5
             WHERE node_id = ?1 AND app_id = ?2 AND status != 'running'")?
        .bind(node_id)
        .bind(app_id)
        .bind(desired_revision)
        .bind(operation_id)
        .bind(&now_ts)
        .update()
        .await?
    };

    Ok(updated > 0)
}

/// Marks `(node_id, app_id)` as `installed` at `commit`, shifting the prior `installed_revision`
/// (when distinct from `commit`) into `previous_revision`, clearing `last_error`, and resetting
/// `attempts` to `0`.
///
/// Returns `true` when `installed_revision` or `previous_revision` changed (meaning protected S3
/// retention pins may have shifted).
pub async fn mark_installed(
    node_id: &str,
    app_id: &str,
    commit: &str,
    receipt_previous_commit: Option<&str>,
    operation_id: Option<&str>,
    now: DateTime<Utc>,
) -> Result<bool> {
    let existing = get(node_id, app_id).await?;
    let old_installed = existing
        .as_ref()
        .and_then(|row| row.installed_revision.as_deref());
    let old_previous = existing
        .as_ref()
        .and_then(|row| row.previous_revision.as_deref());

    let new_previous = match old_installed {
        Some(prev) if prev != commit => Some(prev.to_owned()),
        _ => match receipt_previous_commit {
            Some(prev) if prev != commit => Some(prev.to_owned()),
            _ => old_previous.map(str::to_owned),
        },
    };
    let pins_shifted = old_installed != Some(commit) || old_previous != new_previous.as_deref();

    let now_ts = ts(now);
    sql(
        "INSERT INTO macos_app_deliveries
            (node_id, app_id, desired_revision, installed_revision, previous_revision,
             status, last_operation_id, last_error, attempts, updated_at, installed_at)
         VALUES (?1, ?2, ?3, ?3, ?4, 'installed', ?5, NULL, 0, ?6, ?6)
         ON CONFLICT (node_id, app_id) DO UPDATE SET
            desired_revision = excluded.desired_revision,
            installed_revision = excluded.installed_revision,
            previous_revision = excluded.previous_revision,
            status = 'installed',
            last_operation_id = COALESCE(excluded.last_operation_id, macos_app_deliveries.last_operation_id),
            last_error = NULL,
            attempts = 0,
            updated_at = excluded.updated_at,
            installed_at = excluded.installed_at",
    )?
    .bind(node_id)
    .bind(app_id)
    .bind(commit)
    .bind(new_previous.as_deref())
    .bind(operation_id)
    .bind(&now_ts)
    .update()
    .await?;

    Ok(pins_shifted)
}

/// Records a delivery failure for `(node_id, app_id)`, incrementing `attempts` for the same
/// `desired_revision` (or resetting to `1` if `desired_revision` changed) and storing the already
/// redacted `last_error`.
pub async fn mark_failed(
    node_id: &str,
    app_id: &str,
    desired_revision: &str,
    operation_id: Option<&str>,
    redacted_error: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let now_ts = ts(now);
    sql(
        "INSERT INTO macos_app_deliveries
            (node_id, app_id, desired_revision, status, last_operation_id, last_error, attempts, updated_at)
         VALUES (?1, ?2, ?3, 'failed', ?4, ?5, 1, ?6)
         ON CONFLICT (node_id, app_id) DO UPDATE SET
            attempts = CASE
                WHEN macos_app_deliveries.desired_revision != excluded.desired_revision THEN 1
                ELSE macos_app_deliveries.attempts + 1
            END,
            desired_revision = excluded.desired_revision,
            status = 'failed',
            last_operation_id = COALESCE(excluded.last_operation_id, macos_app_deliveries.last_operation_id),
            last_error = excluded.last_error,
            updated_at = excluded.updated_at",
    )?
    .bind(node_id)
    .bind(app_id)
    .bind(desired_revision)
    .bind(operation_id)
    .bind(redacted_error)
    .bind(&now_ts)
    .update()
    .await?;
    Ok(())
}

/// Releases a `running` delivery row interrupted by a Gateway restart back to `pending` without
/// burning retry attempts, only when its `last_operation_id` still matches `operation_id`.
pub async fn release_interrupted(
    node_id: &str,
    app_id: &str,
    operation_id: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    let now_ts = ts(now);
    sql("UPDATE macos_app_deliveries
         SET status = 'pending', updated_at = ?4
         WHERE node_id = ?1 AND app_id = ?2
           AND status = 'running'
           AND last_operation_id = ?3")?
    .bind(node_id)
    .bind(app_id)
    .bind(operation_id)
    .bind(&now_ts)
    .update()
    .await?;
    Ok(())
}
