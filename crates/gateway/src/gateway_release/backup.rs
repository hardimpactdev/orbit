use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use laravel::db::sqlx::{
    self, Connection as _, SqliteConnection, SqliteTransaction,
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::install::write_secret;

const DATABASE: &str = "gateway.db";
const SECRETS: [(&str, &str); 2] = [("APP_KEY", "app.key"), ("ORBIT_NATS_SEED", "nats.seed")];

/// VACUUM INTO sees committed WAL data while the Gateway is still serving.
pub(super) async fn snapshot(path: &Path) -> Result<()> {
    let secrets = SECRETS.map(|(variable, _)| {
        std::env::var(variable)
            .map(Zeroizing::new)
            .with_context(|| format!("{variable} is required"))
    });
    let [app_key, nats_seed] = secrets;
    snapshot_with_keys(path, [&app_key?, &nats_seed?]).await
}

async fn snapshot_with_keys(path: &Path, keys: [&str; 2]) -> Result<()> {
    if path.is_dir() {
        return Ok(()); // A durable retry reuses the already completed backup.
    }
    let parent = path.parent().context("missing backup parent")?;
    fs::create_dir_all(parent)?;
    let stage = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    vacuum(&stage.path().join(DATABASE)).await?;
    for ((_, name), value) in SECRETS.into_iter().zip(keys) {
        write_secret(&stage.path().join(name), value)?;
    }
    File::open(stage.path())?.sync_all()?;
    fs::rename(stage.path(), path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn laravel_error(err: laravel::Error) -> anyhow::Error {
    anyhow::anyhow!("{err}")
}

pub(super) async fn vacuum(destination: &Path) -> Result<()> {
    let path = destination.to_str().context("invalid backup path")?;
    crate::db::sql("VACUUM INTO ?1")
        .map_err(laravel_error)?
        .bind(path)
        .statement()
        .await
        .map_err(laravel_error)?;
    fs::set_permissions(destination, fs::Permissions::from_mode(0o600))?;
    File::open(destination)?.sync_all()?;
    Ok(())
}

/// A restore uses the running APP_KEY and NATS identity. A backup from before a key change needs
/// offline recovery with its matching secrets.
pub(super) fn check_restore(source: &Path, snapshot: &Path) -> Result<()> {
    ensure!(
        source.join(DATABASE).is_file(),
        "the previous release has no retained database backup"
    );
    for (_, name) in SECRETS {
        let saved = Zeroizing::new(fs::read(source.join(name))?);
        let current = Zeroizing::new(fs::read(snapshot.join(name))?);
        ensure!(
            saved == current,
            "the previous backup uses different Gateway keys"
        );
    }
    Ok(())
}

fn original_path(database: &Path, operation: Uuid) -> PathBuf {
    database.with_file_name(format!(".orbit-release-{operation}.db"))
}

fn options(path: &Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .busy_timeout(Duration::from_secs(5))
}

async fn close_wal(path: &Path) -> Result<()> {
    // Switching to DELETE checkpoints SQLite and refuses if a different process still holds the database.
    let mut conn =
        SqliteConnection::connect_with(&options(path).journal_mode(SqliteJournalMode::Delete))
            .await?;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&mut conn)
        .await?;
    ensure!(
        mode == "delete",
        "SQLite did not checkpoint the stopped Gateway database"
    );
    conn.close().await?;
    Ok(())
}

/// Called only with the Gateway unit stopped. Stage the restore on the database filesystem
/// and link the quiesced original before replacing it, so a failed boot can restore that exact database.
pub(super) async fn restore(database: &Path, source: &Path, operation: Uuid) -> Result<()> {
    close_wal(database).await?;
    let parent = database
        .parent()
        .context("missing Gateway database directory")?;
    let staged = tempfile::NamedTempFile::new_in(parent)?;
    tokio::fs::copy(source.join(DATABASE), staged.path()).await?;
    let mut conn = SqliteConnection::connect_with(&options(staged.path())).await?;
    copy_releases(&mut conn, database).await?;
    conn.close().await?;
    staged.as_file().sync_all()?;

    fs::hard_link(database, original_path(database, operation))?;
    File::open(parent)?.sync_all()?;
    staged.persist(database)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

async fn copy_releases(conn: &mut SqliteConnection, database: &Path) -> Result<()> {
    let source = database.to_str().context("invalid Gateway database path")?;
    // The source is stopped and SQLite already checkpointed it. A read-only URI also prevents
    // this connection from accidentally writing into it during the copy.
    let source = reqwest::Url::from_file_path(source)
        .map_err(|()| anyhow::anyhow!("invalid Gateway database URI"))?;
    sqlx::query("ATTACH DATABASE ? AS live")
        .bind(format!("{source}?mode=ro"))
        .execute(&mut *conn)
        .await?;
    let mut tx = conn.begin().await?;
    replace_release_records(&mut tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn replace_release_records(tx: &mut SqliteTransaction<'_>) -> Result<()> {
    // The snapshot includes the old release job that took it. Only the live release history
    // and its idempotency keys should survive a restore. Do not replay old, in-flight jobs.
    sqlx::raw_sql(
        "DELETE FROM gateway_releases;
         DELETE FROM operation_progress WHERE operation_id IN (SELECT id FROM operations WHERE kind = 'gateway.release');
         DELETE FROM operations WHERE kind = 'gateway.release';
         UPDATE operation_progress SET state = 'interrupted', updated_at = datetime('now')
           WHERE state = 'running' AND operation_id IN (SELECT id FROM operations WHERE status = 'running');
         DELETE FROM operation_steps WHERE operation IN (SELECT id FROM operations WHERE status = 'running');
         UPDATE operations SET status = 'failed', error = 'operation.interrupted_by_database_restore',
           finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE status = 'running';
         INSERT INTO operations (id, node, kind, params, status, result, error, created_at, finished_at)
           SELECT id, node, kind, params, status, result, error, created_at, finished_at
           FROM live.operations WHERE kind = 'gateway.release';
         INSERT INTO gateway_releases (
             id, operation_id, sha, trigger, previous, restore_from, outcome, snapshot, error_code, message, created_at, updated_at
           )
           SELECT id, operation_id, sha, trigger, previous, restore_from, outcome, snapshot, error_code, message, created_at, updated_at
           FROM live.gateway_releases;
         INSERT INTO operation_idempotency_keys (caller, scope, key, fingerprint, secret_verifier, operation_id, created_at)
           SELECT caller, scope, key, fingerprint, secret_verifier, operation_id, created_at
           FROM live.operation_idempotency_keys WHERE scope = 'gateway.release';",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Restores the exactly quiesced database after a failed explicit restore. The same hard link
/// can also be present before the replacement happened, in which case rename is a no-op.
pub(super) async fn undo_restore(database: &Path, operation: Uuid) -> Result<()> {
    let original = original_path(database, operation);
    if original.try_exists()? {
        close_wal(database).await?;
        fs::rename(original, database)?;
        File::open(
            database
                .parent()
                .context("missing Gateway database directory")?,
        )?
        .sync_all()?;
    }
    Ok(())
}

pub(super) fn forget_original(database: &Path, operation: Uuid) -> Result<()> {
    match fs::remove_file(original_path(database, operation)) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}
