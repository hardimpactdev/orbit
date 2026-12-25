//! The serving Gateway's hourly encrypted Hub backup: a `VACUUM INTO` copy of the live WAL
//! database, refused unless `PRAGMA integrity_check` says `ok`, then encrypted and promoted to
//! Hub's private S3 storage by [`orbit_hub_core::hub_backup::publish`].
//!
//! Without `ORBIT_HUB_BACKUP_KEY` or configured release storage the worker logs once and does
//! nothing. Every attempt that runs leaves its result in the single `hub_backup_status` row,
//! which survives restarts. This adds no HTTP endpoint.

#[cfg(test)]
mod tests;

use std::fs;
use std::future::Future;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_hub_core::hub_backup::{
    self, BackupError, BackupKey, KeyError, ObjectStore, Published, Snapshot, Stage,
};
use orbit_hub_core::release_storage;
use rusqlite::{Connection, OpenFlags};
use zeroize::Zeroizing;

use crate::db;

/// One backup per hour bounds data loss after a restore to an hour.
const PERIOD: Duration = Duration::from_hours(1);
/// Leaves startup work, such as recovery and NATS, the first minutes.
const FIRST_DELAY: Duration = Duration::from_mins(2);
/// Longest error text kept in the status row.
const MAX_ERROR_CHARS: usize = 500;
/// Secrets that must never reach the status row or logs, by environment variable.
const SECRET_ENV: [&str; 3] = [hub_backup::KEY_ENV, "APP_KEY", "ORBIT_NATS_SEED"];

/// What one tick did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The key or S3 storage is not configured.
    Disabled,
    /// An earlier run was still in progress.
    Skipped,
    /// A generation was promoted.
    Published { generation: String },
}

/// The persisted `hub_backup_status` row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Status {
    pub(crate) last_attempt_at: Option<String>,
    pub(crate) last_success_at: Option<String>,
    pub(crate) last_generation: Option<String>,
    pub(crate) last_failure_stage: Option<String>,
    pub(crate) last_error_sanitized: Option<String>,
}

/// Runs a backup every hour for as long as the Gateway serves.
pub(crate) async fn schedule() {
    match read_status().await {
        Ok(Some(status)) => tracing::info!(
            last_attempt_at = status.last_attempt_at.as_deref(),
            last_success_at = status.last_success_at.as_deref(),
            last_generation = status.last_generation.as_deref(),
            last_failure_stage = status.last_failure_stage.as_deref(),
            last_error = status.last_error_sanitized.as_deref(),
            "hub backup status"
        ),
        Ok(None) => {}
        Err(err) => tracing::warn!(%err, "could not read the hub backup status"),
    }
    run_every(FIRST_DELAY, PERIOD, run_guarded).await;
}

/// Calls `job` after `first`, then every `period`. Runs are sequential, so they never overlap;
/// a run longer than `period` skips the missed ticks instead of bursting. A failure is logged
/// and the next tick tries again.
async fn run_every<F, Fut>(first: Duration, period: Duration, mut job: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Outcome, BackupError>>,
{
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + first, period);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticks.tick().await;
        match job().await {
            Ok(Outcome::Published { generation }) => {
                tracing::info!(%generation, "hub backup promoted");
            }
            Ok(Outcome::Disabled | Outcome::Skipped) => {}
            Err(err) => {
                tracing::error!(stage = %err.stage, error = %sanitize(&err.message, &[]), "hub backup failed; retrying next hour");
            }
        }
    }
}

static RUNNING: AtomicBool = AtomicBool::new(false);

struct RunningGuard;

impl Drop for RunningGuard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::Release);
    }
}

/// Runs [`run_once`] unless another run in this process has not finished.
pub(crate) async fn run_guarded() -> Result<Outcome, BackupError> {
    guarded(run_once()).await
}

async fn guarded(
    run: impl Future<Output = Result<Outcome, BackupError>>,
) -> Result<Outcome, BackupError> {
    if RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        tracing::warn!("hub backup still running; skipping this tick");
        return Ok(Outcome::Skipped);
    }
    let _guard = RunningGuard;
    run.await
}

static DISABLED_LOGGED: AtomicBool = AtomicBool::new(false);

fn log_disabled_once(reason: &str) {
    if !DISABLED_LOGGED.swap(true, Ordering::Relaxed) {
        tracing::info!(reason, "hub backup disabled");
    }
}

/// One backup attempt with the live configuration.
async fn run_once() -> Result<Outcome, BackupError> {
    let key = match BackupKey::from_env() {
        Ok(key) => key,
        Err(KeyError::Missing) => {
            log_disabled_once("ORBIT_HUB_BACKUP_KEY is not set");
            return Ok(Outcome::Disabled);
        }
        Err(err) => {
            return fail(Utc::now(), BackupError::new(Stage::Config, err.to_string())).await;
        }
    };
    let config = match release_storage::config::load_config().await {
        Ok(Some(config)) => config,
        Ok(None) => {
            log_disabled_once("release artifact storage is not configured");
            return Ok(Outcome::Disabled);
        }
        Err(err) => {
            return fail(Utc::now(), BackupError::new(Stage::Config, err.to_string())).await;
        }
    };
    let http = match release_storage::http_client() {
        Ok(http) => http,
        Err(err) => {
            return fail(Utc::now(), BackupError::new(Stage::Config, err.to_string())).await;
        }
    };
    let store = config.s3(&http);
    let credentials = config.credentials();
    let secrets = [credentials.access_key_id, credentials.secret_access_key];
    run_with(&store, &key, &work_parent(), &secrets).await
}

/// The Gateway database directory: the snapshot stays on its filesystem, never on a tmpfs.
fn work_parent() -> PathBuf {
    let database = PathBuf::from(std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into()));
    database
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_owned)
}

/// Records the attempt, snapshots, checks, publishes and records the result.
async fn run_with(
    store: &impl ObjectStore,
    key: &BackupKey,
    work_parent: &Path,
    secrets: &[&str],
) -> Result<Outcome, BackupError> {
    let now = Utc::now();
    record_attempt(now)
        .await
        .map_err(|err| BackupError::new(Stage::Config, format!("record attempt: {err}")))?;
    match snapshot_and_publish(store, key, work_parent, now).await {
        Ok(published) => {
            let generation = published.latest.generation.clone();
            record_success(now, &published, secrets)
                .await
                .map_err(|err| {
                    BackupError::new(Stage::Promote, format!("record success: {err}"))
                })?;
            if let Some(err) = &published.prune_error {
                tracing::warn!(error = %sanitize(&err.message, secrets), "hub backup promoted but pruning failed");
            }
            Ok(Outcome::Published { generation })
        }
        Err(err) => {
            let sanitized = BackupError::new(err.stage, sanitize(&err.message, secrets));
            fail(now, sanitized).await
        }
    }
}

async fn fail(now: DateTime<Utc>, err: BackupError) -> Result<Outcome, BackupError> {
    if let Err(db_err) = record_failure(now, &err).await {
        tracing::error!(%db_err, "could not record the hub backup failure");
    }
    Err(err)
}

async fn snapshot_and_publish(
    store: &impl ObjectStore,
    key: &BackupKey,
    work_parent: &Path,
    created_at: DateTime<Utc>,
) -> Result<Published, BackupError> {
    let bytes = checked_snapshot(work_parent).await?;
    let serving = serving_identity()
        .await
        .map_err(|err| BackupError::new(Stage::Snapshot, format!("read serving host: {err}")))?;
    hub_backup::publish(
        store,
        key,
        Snapshot {
            bytes: &bytes,
            created_at,
            serving,
        },
    )
    .await
}

/// The serving host (`ORBIT_SERVING_NODE`) with the WireGuard address its `nodes` row holds, which
/// startup's `record_serving` matched to `ORBIT_SERVING_ADDRESS`. A restore compares it with the
/// new host.
async fn serving_identity() -> db::Result<Option<hub_backup::ServingIdentity>> {
    let Some(node) = std::env::var("ORBIT_SERVING_NODE")
        .ok()
        .filter(|node| !node.is_empty())
    else {
        return Ok(None);
    };
    let address = db::sql("SELECT wireguard_ip FROM nodes WHERE name = ?1")?
        .bind(&node)
        .scalar::<Option<String>>()
        .await?
        .flatten();
    Ok(address.map(|address| hub_backup::ServingIdentity { node, address }))
}

/// `VACUUM INTO` a private directory beside the database, check the copy independently and
/// return its bytes. The plaintext copy is removed before this returns.
async fn checked_snapshot(work_parent: &Path) -> Result<Zeroizing<Vec<u8>>, BackupError> {
    let snapshot_err =
        |err: &dyn std::fmt::Display| BackupError::new(Stage::Snapshot, err.to_string());
    fs::create_dir_all(work_parent).map_err(|err| snapshot_err(&err))?;
    let stage = tempfile::Builder::new()
        .prefix(".orbit-hub-backup-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(work_parent)
        .map_err(|err| snapshot_err(&err))?;
    let copy = stage.path().join(crate::gateway_release::backup::DATABASE);
    crate::gateway_release::backup::vacuum(&copy)
        .await
        .map_err(|err| snapshot_err(&err))?;
    check_integrity(&copy).await?;
    let bytes = tokio::fs::read(&copy)
        .await
        .map_err(|err| snapshot_err(&err))?;
    drop(stage);
    Ok(Zeroizing::new(bytes))
}

/// Opens `path` on its own read-only connection and requires `PRAGMA integrity_check` to answer
/// exactly `ok`.
pub(crate) async fn check_integrity(path: &Path) -> Result<(), BackupError> {
    let path = path.to_owned();
    let refuse = |message: String| BackupError::new(Stage::Integrity, message);
    let rows = tokio::task::spawn_blocking(move || -> rusqlite::Result<Vec<String>> {
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mut statement = conn.prepare("PRAGMA integrity_check")?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
    .await
    .map_err(|err| refuse(format!("integrity check did not finish: {err}")))?
    .map_err(|err| refuse(format!("integrity check failed: {err}")))?;
    if rows == ["ok"] {
        Ok(())
    } else {
        let first = rows.first().map_or("no result", String::as_str);
        Err(refuse(format!(
            "PRAGMA integrity_check refused the snapshot ({} problem(s), first: {first})",
            rows.len()
        )))
    }
}

/// Removes secret values, URLs and presigned query strings, then caps the length.
pub(crate) fn sanitize(message: &str, extra_secrets: &[&str]) -> String {
    let mut secrets: Vec<String> = SECRET_ENV
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .chain(extra_secrets.iter().map(|s| (*s).to_owned()))
        .map(|value| value.trim().to_owned())
        .filter(|value| value.len() >= 8)
        .collect();
    secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
    let without_secrets = orbit_redact::redact_values(message, &secrets);
    let without_urls = without_secrets
        .split(' ')
        .map(|word| {
            let lower = word.to_ascii_lowercase();
            if lower.contains("://") || lower.contains("x-amz-") || lower.contains("signature=") {
                "[url]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let redacted = orbit_redact::redact_text(&without_urls);
    redacted.chars().take(MAX_ERROR_CHARS).collect()
}

async fn record_attempt(now: DateTime<Utc>) -> db::Result<()> {
    db::sql(
        "INSERT INTO hub_backup_status (id, last_attempt_at) VALUES (1, ?1)
         ON CONFLICT(id) DO UPDATE SET last_attempt_at = excluded.last_attempt_at",
    )?
    .bind(db::ts(now))
    .statement()
    .await?;
    Ok(())
}

async fn record_success(
    now: DateTime<Utc>,
    published: &Published,
    secrets: &[&str],
) -> db::Result<()> {
    let prune = published.prune_error.as_ref();
    db::sql(
        "INSERT INTO hub_backup_status
             (id, last_attempt_at, last_success_at, last_generation, last_failure_stage, last_error_sanitized)
         VALUES (1, ?1, ?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET last_attempt_at = excluded.last_attempt_at,
             last_success_at = excluded.last_success_at, last_generation = excluded.last_generation,
             last_failure_stage = excluded.last_failure_stage,
             last_error_sanitized = excluded.last_error_sanitized",
    )?
    .bind(db::ts(now))
    .bind(&published.latest.generation)
    .bind(prune.map(|err| err.stage.as_str()))
    .bind(prune.map(|err| sanitize(&err.message, secrets)))
    .statement()
    .await?;
    Ok(())
}

/// `err.message` must already be sanitized; it is sanitized again as a safeguard.
async fn record_failure(now: DateTime<Utc>, err: &BackupError) -> db::Result<()> {
    db::sql(
        "INSERT INTO hub_backup_status (id, last_attempt_at, last_failure_stage, last_error_sanitized)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET last_attempt_at = excluded.last_attempt_at,
             last_failure_stage = excluded.last_failure_stage,
             last_error_sanitized = excluded.last_error_sanitized",
    )?
    .bind(db::ts(now))
    .bind(err.stage.as_str())
    .bind(sanitize(&err.message, &[]))
    .statement()
    .await?;
    Ok(())
}

/// Reads the status row; `None` before the first attempt.
pub(crate) async fn read_status() -> db::Result<Option<Status>> {
    let row = db::sql(
        "SELECT last_attempt_at, last_success_at, last_generation, last_failure_stage, last_error_sanitized
         FROM hub_backup_status WHERE id = 1",
    )?
    .select_one()
    .await?;
    row.map(|row| {
        Ok(Status {
            last_attempt_at: row.try_get(0)?,
            last_success_at: row.try_get(1)?,
            last_generation: row.try_get(2)?,
            last_failure_stage: row.try_get(3)?,
            last_error_sanitized: row.try_get(4)?,
        })
    })
    .transpose()
}
