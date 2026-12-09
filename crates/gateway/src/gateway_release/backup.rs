use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, OpenFlags, Transaction};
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

fn open_database(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "foreign_keys", true)?;
    Ok(conn)
}

async fn close_wal(path: &Path) -> Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        // Switching to DELETE checkpoints SQLite and refuses if a different process still holds the database.
        let conn = open_database(&path)?;
        let mode: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
        ensure!(
            mode == "delete",
            "SQLite did not checkpoint the stopped Gateway database"
        );
        conn.close().map_err(|(_, err)| err)?;
        Ok(())
    })
    .await?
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
    let live = database.to_owned();
    let staged = tokio::task::spawn_blocking(move || {
        copy_releases(staged.path(), &live)?;
        Ok::<_, anyhow::Error>(staged)
    })
    .await??;
    staged.as_file().sync_all()?;

    fs::hard_link(database, original_path(database, operation))?;
    File::open(parent)?.sync_all()?;
    staged.persist(database)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

fn copy_releases(staged: &Path, database: &Path) -> Result<()> {
    let source = database.to_str().context("invalid Gateway database path")?;
    // The source is stopped and SQLite already checkpointed it. A read-only URI also prevents
    // this connection from accidentally writing into it during the copy.
    let source = reqwest::Url::from_file_path(source)
        .map_err(|()| anyhow::anyhow!("invalid Gateway database URI"))?;
    let mut conn = open_database(staged)?;
    conn.execute("ATTACH DATABASE ? AS live", [format!("{source}?mode=ro")])?;
    let tx = conn.transaction()?;
    replace_release_records(&tx)?;
    if tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM live.sqlite_schema WHERE name = 'gateway_release_automation')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        tx.execute_batch(crate::app::schema_migration::GATEWAY_RELEASE_AUTOMATION)?;
        tx.execute_batch(
            "DELETE FROM gateway_release_automation;
             INSERT INTO gateway_release_automation (id, enabled, revision, pause, last_tick, branch_head)
             SELECT id, enabled, revision, pause, last_tick, branch_head FROM live.gateway_release_automation;
             INSERT INTO activities (
                 request_id, command, method, path, status, http_status, error_code, message, caller_node,
                 caller_ip, target_node, target_type, target_id, operation_id, duration_ms, exit_code, properties, created_at
             )
             SELECT a.request_id, a.command, a.method, a.path, a.status, a.http_status, a.error_code, a.message,
                 a.caller_node, a.caller_ip, a.target_node, a.target_type, a.target_id, a.operation_id, a.duration_ms,
                 a.exit_code, a.properties, a.created_at
             FROM live.activities a
             WHERE a.command GLOB 'gateway:auto-release:*'
               AND NOT EXISTS (
                   SELECT 1 FROM activities b WHERE b.request_id = a.request_id AND b.command = a.command
               );",
        )?;
    }
    tx.commit()?;
    conn.close().map_err(|(_, err)| err)?;
    Ok(())
}

fn replace_release_records(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    // The snapshot includes the old release job that took it. Only the live release history
    // and its idempotency keys should survive a restore. Do not replay old, in-flight jobs.
    tx.execute_batch(
        "DELETE FROM gateway_releases;
         DELETE FROM operation_progress WHERE operation_id IN (SELECT id FROM operations WHERE kind = 'gateway.release');
         DELETE FROM operations WHERE kind = 'gateway.release';
         UPDATE operation_progress SET state = 'interrupted', updated_at = datetime('now')
           WHERE state = 'running' AND operation_id IN (SELECT id FROM operations WHERE status = 'running');
         DELETE FROM operation_steps WHERE operation IN (SELECT id FROM operations WHERE status = 'running');
         UPDATE operations SET status = 'failed', error = 'operation.interrupted_by_database_restore',
           error_code = 'operation.interrupted_by_database_restore', finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE status IN ('queued', 'running');
         INSERT INTO operations (id, node, kind, params, status, result, error, error_code, created_at, finished_at)
           SELECT id, node, kind, params, status, result, error, error_code, created_at, finished_at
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app, db,
        gateway_release::records::{self, Admission, Trigger},
        operations,
    };

    const FIRST: &str = "1111111111111111111111111111111111111111";
    const SECOND: &str = "2222222222222222222222222222222222222222";

    #[tokio::test]
    async fn vacuum_copies_committed_wal_data_and_keeps_keys_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.db");
        let target = dir.path().join("backup");
        let app = app::tool(path.to_str().unwrap(), None);

        app.scope(async || {
            db::sql("CREATE TABLE sample (n INTEGER)")?
                .statement()
                .await?;
            db::sql("INSERT INTO sample VALUES (42)")?
                .statement()
                .await?;
            assert!(path.with_extension("db-wal").is_file());
            snapshot_with_keys(&target, ["test app key", "test seed"])
                .await
                .unwrap();
            db::sql("INSERT INTO sample VALUES (7)")?
                .statement()
                .await?;
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();

        for (name, value) in [("app.key", "test app key\n"), ("nats.seed", "test seed\n")] {
            assert_eq!(fs::read_to_string(target.join(name)).unwrap(), value);
            assert_eq!(
                fs::metadata(target.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let backup = open_database(&target.join(DATABASE)).unwrap();
        let mut query = backup.prepare("SELECT n FROM sample").unwrap();
        let data: Vec<i64> = query
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(data, [42]);
    }

    #[tokio::test]
    async fn explicit_restore_preserves_the_live_release_operation_and_can_restore_the_exact_original()
     {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.db");
        let target = dir.path().join("backup");
        let app = app::tool(path.to_str().unwrap(), None);
        let operation = app
            .scope(async || {
                app::migrate().await?;
                db::sql("CREATE TABLE sample (n INTEGER)")?
                    .statement()
                    .await?;
                db::sql("INSERT INTO sample VALUES (1)")?
                    .statement()
                    .await?;
                operations::record("gateway", "node.add", serde_json::json!({})).await?;
                let (old_op, _) = records::admit(
                    "gateway",
                    Admission {
                        commit: SECOND,
                        trigger: Trigger::Deploy,
                        previous: FIRST,
                        restore_from: None,
                    },
                )
                .await?;
                snapshot_with_keys(&target, ["test app key", "test seed"])
                    .await
                    .unwrap();
                open_database(&target.join(DATABASE))
                    .unwrap()
                    .execute_batch("DROP TABLE gateway_release_automation")
                    .unwrap();
                crate::gateway_release::automation::change(crate::gateway_release::automation::Change::Enable).await?;
                records::finish(
                    old_op.id,
                    &super::super::ResultRecord::failed("gateway.release_prepare_failed", "bad artifact".into()),
                    chrono::Utc::now(),
                )
                .await?;
                db::sql("UPDATE operations SET status = 'failed', error_code = 'gateway.release_prepare_failed' WHERE id = ?1")?
                    .bind(old_op.id.to_string())
                    .update()
                    .await?;
                db::sql("UPDATE sample SET n = 2")?.statement().await?;
                let (op, _) = records::admit(
                    "gateway",
                    Admission {
                        commit: FIRST,
                        trigger: Trigger::Rollback,
                        previous: SECOND,
                        restore_from: Some(target.clone()),
                    },
                )
                .await?;
                // Match systemd stopping the Gateway: wait for SQLite's worker to close the file.
                laravel::db::default_connection()?.close().await;
                Ok::<_, laravel::Error>(op.id)
            })
            .await
            .unwrap();
        drop(app);

        restore(&path, &target, operation).await.unwrap();
        let db = open_database(&path).unwrap();
        let sample: i64 = db
            .query_row("SELECT n FROM sample", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sample, 1);
        let (id, status, outcome): (String, String, String) = db.query_row(
            "SELECT operation_id, status, outcome FROM gateway_releases JOIN operations ON operation_id = operations.id WHERE outcome = 'queued'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(id, operation.to_string());
        assert_eq!(status, "running");
        assert_eq!(outcome, "queued");
        let (enabled, reason): (bool, String) = db
            .query_row(
                "SELECT enabled, json_extract(pause, '$.reason') FROM gateway_release_automation",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(enabled);
        assert_eq!(reason, "rollback");
        let activity: String = db
            .query_row(
                "SELECT operation_id FROM activities WHERE command = 'gateway:auto-release:pause'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(activity, operation.to_string());
        let stale: (String, String) = db
            .query_row(
                "SELECT status, error_code FROM operations WHERE kind = 'node.add'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stale.0, "failed");
        assert_eq!(stale.1, "operation.interrupted_by_database_restore");
        let (operation_code, release_code): (String, String) = db
            .query_row(
                "SELECT operations.error_code, gateway_releases.error_code FROM gateway_releases
             JOIN operations ON operation_id = operations.id WHERE outcome = 'failed'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(operation_code, "gateway.release_prepare_failed");
        assert_eq!(release_code, operation_code);
        db.close().unwrap();

        undo_restore(&path, operation).await.unwrap();
        let db = open_database(&path).unwrap();
        let sample: i64 = db
            .query_row("SELECT n FROM sample", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sample, 2);
    }
}
