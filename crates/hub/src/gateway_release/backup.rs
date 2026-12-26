use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use orbit_hub_core::state::DATABASE_NAMES;
use rusqlite::{Connection, OpenFlags, Transaction};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::install::write_secret;
use super::{Outcome, records};

/// The name new snapshots use. A snapshot of a release from before the rename holds the database
/// under the other of [`DATABASE_NAMES`], and still restores.
pub(crate) const DATABASE: &str = "hub.db";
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

pub(crate) async fn vacuum(destination: &Path) -> Result<()> {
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

/// The one database a snapshot holds, under either name.
fn saved_database(source: &Path) -> Result<PathBuf> {
    let mut found = DATABASE_NAMES
        .iter()
        .map(|name| source.join(name))
        .filter(|path| path.is_file());
    let database = found
        .next()
        .context("the previous release has no retained database backup")?;
    ensure!(
        found.next().is_none(),
        "the retained backup holds more than one Hub database"
    );
    Ok(database)
}

/// A restore uses the running APP_KEY and NATS identity. A backup from before a key change needs
/// offline recovery with its matching secrets.
pub(super) fn check_restore(source: &Path, snapshot: &Path) -> Result<()> {
    saved_database(source)?;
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

pub(super) fn original_path(database: &Path, operation: Uuid) -> PathBuf {
    database.with_file_name(format!(".orbit-release-{operation}.db"))
}

const HELD: &str = ".held.db";

fn held_path(database: &Path, operation: Uuid) -> PathBuf {
    database.with_file_name(format!(".orbit-release-{operation}{HELD}"))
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
    tokio::fs::copy(saved_database(source)?, staged.path()).await?;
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
    let (main, live) = (Names::of(&tx, "main")?, Names::of(&tx, "live")?);
    replace_release_records(&tx, main, live)?;
    copy_automation(&tx, main, live)?;
    copy_fleet_rollout(&tx, main, live)?;
    copy_webhook_events(&tx)?;
    copy_nats_user(&tx)?;
    tx.commit()?;
    conn.close().map_err(|(_, err)| err)?;
    Ok(())
}

/// What one database calls the release records. `2026_12_26_120000_hub_release_names` renamed them, and a rollback may
/// restore a database from before it for a Hub that knows only those names. What is copied takes the names of the
/// restored database, whichever the live one has.
struct Names {
    releases: &'static str,
    automation: &'static str,
    rollout: &'static str,
    rolled_out_sha: &'static str,
    /// The Operation kind of a release, and the scope of its idempotency keys.
    kind: &'static str,
    /// What an audit command starts with.
    commands: &'static str,
}

const PRESENT: Names = Names {
    releases: "hub_releases",
    automation: "hub_release_automation",
    rollout: "hub_fleet_rollout",
    rolled_out_sha: "last_rolled_out_hub_sha",
    kind: "hub.release",
    commands: "hub:",
};

const FORMER: Names = Names {
    releases: "gateway_releases",
    automation: "gateway_release_automation",
    rollout: "gateway_fleet_rollout",
    rolled_out_sha: "last_rolled_out_gateway_sha",
    kind: "gateway.release",
    commands: "gateway:",
};

/// Either [`Names::kind`], as SQL.
const KINDS: &str = "('hub.release', 'gateway.release')";

impl Names {
    /// The names the Hub that last served the database `schema` knows. An earlier Hub started on a renamed database makes
    /// its own tables beside the present ones, and a Hub that knows the present names keeps none of the former.
    fn of(tx: &Transaction<'_>, schema: &str) -> rusqlite::Result<&'static Self> {
        Ok(if has_table(tx, schema, FORMER.releases)? {
            &FORMER
        } else {
            &PRESENT
        })
    }

    fn former(&self) -> bool {
        self.kind == FORMER.kind
    }
}

fn has_table(tx: &Transaction<'_>, schema: &str, table: &str) -> rusqlite::Result<bool> {
    tx.query_row(
        &format!("SELECT EXISTS (SELECT 1 FROM {schema}.sqlite_schema WHERE type = 'table' AND name = ?1)"),
        [table],
        |row| row.get(0),
    )
}

fn copy_automation(tx: &Transaction<'_>, main: &Names, live: &Names) -> rusqlite::Result<()> {
    if !has_table(tx, "live", live.automation)? {
        return Ok(());
    }
    if main.former() {
        tx.execute_batch(crate::app::schema_migration::GATEWAY_RELEASE_AUTOMATION)?;
    }
    tx.execute_batch(&format!(
        "DELETE FROM main.{to};
         INSERT INTO main.{to} (id, enabled, revision, pause, last_tick, branch_head)
         SELECT id, enabled, revision, pause, last_tick, branch_head FROM live.{from};
         INSERT INTO main.activities (
             request_id, command, method, path, status, http_status, error_code, message, caller_node,
             caller_ip, target_node, target_type, target_id, operation_id, duration_ms, exit_code, properties, created_at
         )
         SELECT a.request_id, '{commands}' || a.name, a.method, a.path, a.status, a.http_status, a.error_code, a.message,
             a.caller_node, a.caller_ip, a.target_node, a.target_type, a.target_id, a.operation_id, a.duration_ms,
             a.exit_code, a.properties, a.created_at
         FROM (SELECT *, substr(command, instr(command, ':') + 1) AS name FROM live.activities
               WHERE command GLOB 'hub:auto-release:*' OR command GLOB 'gateway:auto-release:*') a
         WHERE NOT EXISTS (
             SELECT 1 FROM main.activities b
             WHERE b.request_id = a.request_id AND b.command IN ('hub:' || a.name, 'gateway:' || a.name)
         )
         ORDER BY a.id;",
        to = main.automation,
        from = live.automation,
        commands = main.commands,
    ))
}

fn copy_fleet_rollout(tx: &Transaction<'_>, main: &Names, live: &Names) -> rusqlite::Result<()> {
    if !has_table(tx, "live", live.rollout)? {
        return Ok(());
    }
    if main.former() {
        tx.execute_batch(orbit_hub_core::app::CREATE_FLEET_ROLLOUT)?;
    }
    tx.execute_batch(&format!(
        "DELETE FROM main.{to};
         INSERT INTO main.{to} (id, {to_sha}, last_rolled_out_agent_sha, latest)
         SELECT id, {from_sha}, last_rolled_out_agent_sha, latest FROM live.{from};

         INSERT INTO operations (id, node, kind, params, status, result, error, error_code, created_at, finished_at)
         SELECT id, node, kind, params, status, result, error, error_code, created_at, finished_at
         FROM live.operations
         WHERE kind = 'node.converge' AND id = (
             SELECT json_extract(latest, '$.operation_id') FROM main.{to}
         )
         ON CONFLICT(id) DO UPDATE SET status = excluded.status, result = excluded.result,
             error = excluded.error, error_code = excluded.error_code, finished_at = excluded.finished_at;

         UPDATE operations SET status = 'failed', error = 'operation.interrupted_by_database_restore',
           error_code = 'operation.interrupted_by_database_restore', finished_at = NULL
         WHERE status IN ('queued', 'running') AND id = (
             SELECT json_extract(latest, '$.operation_id') FROM main.{to}
         );",
        to = main.rollout,
        to_sha = main.rolled_out_sha,
        from = live.rollout,
        from_sha = live.rolled_out_sha,
    ))
}

fn copy_webhook_events(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let has_events = |database| {
        tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('github_app', ?1) WHERE name = 'webhook_events')",
        [database], |row| row.get::<_, bool>(0),
    )
    };
    if has_events("live")? {
        if !has_events("main")? {
            tx.execute_batch(orbit_hub_core::app::ADD_WEBHOOK_EVENTS)?;
        }
        tx.execute_batch(
            "UPDATE github_app SET webhook_events = live_app.webhook_events
             FROM live.github_app AS live_app WHERE github_app.app_id = live_app.app_id;",
        )?;
    }
    Ok(())
}

/// A restore does not turn the broker back, so the Hub keeps the NATS user the broker admits now.
fn copy_nats_user(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let has = |schema: &str| {
        tx.query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM {schema}.sqlite_schema WHERE name = 'hub_nats_user')"
            ),
            [],
            |row| row.get::<_, bool>(0),
        )
    };
    if has("live")? && has("main")? {
        tx.execute_batch(
            "DELETE FROM main.hub_nats_user;
             INSERT INTO main.hub_nats_user (id, phase, updated_at)
             SELECT id, phase, updated_at FROM live.hub_nats_user;",
        )?;
    }
    Ok(())
}

fn replace_release_records(
    tx: &Transaction<'_>,
    main: &Names,
    live: &Names,
) -> rusqlite::Result<()> {
    // What an earlier Hub's own tables stand beside belongs to the release history that the live one replaces.
    if main.former() && has_table(tx, "main", PRESENT.releases)? {
        tx.execute_batch(&format!("DELETE FROM main.{}", PRESENT.releases))?;
    }
    // The snapshot includes the old release job that took it. Only the live release history
    // and its idempotency keys should survive a restore. Do not replay old, in-flight jobs: each ends `failed` with
    // no `finished_at`, so the next startup puts the records it captured (a Route `removing`) back once
    // (`interrupt::release_restored`).
    tx.execute_batch(&format!(
        "DELETE FROM main.{to};
         DELETE FROM operation_progress WHERE operation_id IN (SELECT id FROM operations WHERE kind IN {KINDS});
         DELETE FROM operations WHERE kind IN {KINDS};
         UPDATE operation_progress SET state = 'interrupted', updated_at = datetime('now')
           WHERE state = 'running' AND operation_id IN (SELECT id FROM operations WHERE status = 'running');
         DELETE FROM operation_steps WHERE operation IN (SELECT id FROM operations WHERE status = 'running');
         UPDATE operations SET status = 'failed', error = 'operation.interrupted_by_database_restore',
           error_code = 'operation.interrupted_by_database_restore', finished_at = NULL WHERE status IN ('queued', 'running');
         INSERT INTO operations (id, node, kind, params, status, result, error, error_code, created_at, finished_at)
           SELECT id, node, '{kind}', params, status, result, error, error_code, created_at, finished_at
           FROM live.operations WHERE kind IN {KINDS};
         INSERT INTO main.{to} (
             id, operation_id, sha, trigger, previous, restore_from, outcome, snapshot, error_code, message, created_at, updated_at
           )
           SELECT id, operation_id, sha, trigger, previous, restore_from, outcome, snapshot, error_code, message, created_at, updated_at
           FROM live.{from};
         INSERT INTO operation_idempotency_keys (caller, scope, key, fingerprint, secret_verifier, operation_id, created_at)
           SELECT caller, '{kind}', key, fingerprint, secret_verifier, operation_id, created_at
           FROM live.operation_idempotency_keys WHERE scope IN {KINDS};",
        to = main.releases,
        from = live.releases,
        kind = main.kind,
    ))
}

/// Runs before the Hub listens. A helper of a retained release drops the original as soon as this Hub answers healthy,
/// while the release can still be switched back. A second link holds that database until the release settles.
pub(crate) async fn hold_original(database: &Path) -> Result<()> {
    // As the swap plan names it: `gateway.db` may be a link.
    let database = &database.canonicalize()?;
    let folder = database
        .parent()
        .context("missing Gateway database directory")?;
    if let Some(release) = records::unfinished().await.map_err(laravel_error)?
        && release.restore_from.is_some()
    {
        let operation = release.operation_id;
        match fs::hard_link(
            original_path(database, operation),
            held_path(database, operation),
        ) {
            // Held by an earlier start, or no restore reached the database.
            Err(err) if matches!(err.kind(), ErrorKind::AlreadyExists | ErrorKind::NotFound) => {}
            result => result.context("hold the stopped Gateway database")?,
        }
    }
    // A release that a retained Gateway settled leaves its link. A failed one may hold the only copy.
    for entry in fs::read_dir(folder)? {
        let name = entry?.file_name();
        let Some(operation) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".orbit-release-")?.strip_suffix(HELD))
            .and_then(|id| id.parse().ok())
        else {
            continue;
        };
        let release = records::by_operation(operation)
            .await
            .map_err(laravel_error)?;
        if release.is_some_and(|r| r.outcome.finished() && r.outcome != Outcome::Failed) {
            fs::remove_file(folder.join(name))?;
        }
    }
    File::open(folder)?.sync_all()?;
    Ok(())
}

/// Puts the held database back where [`undo_restore`] of any release looks for the original. Never substitutes a
/// backup: that was taken while the Gateway still served, so it lacks the last writes.
pub(super) fn recover_original(database: &Path, operation: Uuid) -> Result<()> {
    let original = original_path(database, operation);
    if !original.try_exists()? {
        fs::rename(held_path(database, operation), &original)
            .context("the stopped Gateway database is not held")?;
        File::open(
            database
                .parent()
                .context("missing Gateway database directory")?,
        )?
        .sync_all()?;
    }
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
    for path in [
        original_path(database, operation),
        held_path(database, operation),
    ] {
        match fs::remove_file(path) {
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            result => result?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app, db,
        gateway_release::records::{Admission, Trigger},
        operations,
    };

    /// The broker is not restored with the database, so the Hub keeps the NATS user the broker admits.
    #[test]
    fn a_restore_keeps_the_live_phase_of_the_nats_user() {
        let dir = tempfile::tempdir().unwrap();
        let database = |name: &str, phase: &str| {
            let path = dir.path().join(name);
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(orbit_hub_core::db::nats_user::CREATE_TABLE)
                .unwrap();
            conn.execute(
                "INSERT INTO hub_nats_user (id, phase, updated_at) VALUES (1, ?1, 't')",
                [phase],
            )
            .unwrap();
            path
        };
        let live = database("live.db", "retired");
        let mut staged = Connection::open(database("staged.db", "admitted")).unwrap();
        staged
            .execute("ATTACH DATABASE ?1 AS live", [live.to_str().unwrap()])
            .unwrap();
        let tx = staged.transaction().unwrap();
        copy_nats_user(&tx).unwrap();
        tx.commit().unwrap();
        let phase: String = staged
            .query_row("SELECT phase FROM main.hub_nats_user", [], |row| row.get(0))
            .unwrap();
        assert_eq!(phase, "retired");
    }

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

    #[test]
    fn a_snapshot_restores_from_either_database_name_but_never_from_two() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("snapshot");
        fs::create_dir(&snapshot).unwrap();
        for (_, name) in SECRETS {
            fs::write(snapshot.join(name), name).unwrap();
        }
        for name in DATABASE_NAMES {
            let source = dir.path().join(format!("source-{name}"));
            fs::create_dir(&source).unwrap();
            for (_, secret) in SECRETS {
                fs::write(source.join(secret), secret).unwrap();
            }
            assert!(check_restore(&source, &snapshot).is_err(), "no database");
            fs::write(source.join(name), "db").unwrap();
            check_restore(&source, &snapshot).unwrap();
            assert_eq!(saved_database(&source).unwrap(), source.join(name));
            for other in DATABASE_NAMES {
                fs::write(source.join(other), "db").unwrap();
            }
            assert!(check_restore(&source, &snapshot).is_err(), "two databases");
        }
    }

    #[tokio::test]
    async fn failed_rollback_discards_candidate_wal_and_reinstates_the_original_file() {
        use rusqlite::config::DbConfig;
        use std::os::unix::fs::MetadataExt as _;

        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join(DATABASE);
        let source = dir.path().join("backup");
        let operation = Uuid::new_v4();
        let app = app::tool(live.to_str().unwrap(), None);
        app.scope(async || {
            app::migrate().await?;
            snapshot_with_keys(&source, ["test app key", "test seed"])
                .await
                .unwrap();
            laravel::db::default_connection()?.close().await;
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
        drop(app);
        assert!(source.join("hub.db").is_file());
        // A release from before the rename saved its database as `gateway.db`.
        fs::rename(source.join(DATABASE), source.join("gateway.db")).unwrap();

        // Model a stopped process with committed writes still in the WAL.
        let leave_wal = |value: i64| {
            let db = open_database(&live).unwrap();
            db.pragma_update(None, "journal_mode", "WAL").unwrap();
            db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
                .unwrap();
            db.execute("CREATE TABLE sample (n INTEGER)", []).unwrap();
            db.execute("INSERT INTO sample VALUES (?)", [value])
                .unwrap();
            db.close().unwrap();
            assert!(live.with_extension("db-wal").is_file());
        };
        leave_wal(42);
        let inode = fs::metadata(&live).unwrap().ino();
        restore(&live, &source, operation).await.unwrap();
        assert_ne!(fs::metadata(&live).unwrap().ino(), inode);
        leave_wal(99);

        undo_restore(&live, operation).await.unwrap();
        assert_eq!(fs::metadata(&live).unwrap().ino(), inode);
        assert!(!original_path(&live, operation).exists());
        assert!(!live.with_extension("db-wal").exists());
        assert!(!live.with_extension("db-shm").exists());
        let db = open_database(&live).unwrap();
        let value: i64 = db
            .query_row("SELECT n FROM sample", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, 42);
        let integrity: String = db
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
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
                db::sql("INSERT INTO github_app (id, app_id, slug, name, owner, owner_type, url, private_key, created_at)
                         VALUES (1, 77, 'app', 'App', 'acme', 'organization', 'https://github.com/apps/app', 'fixture', 't')")?
                    .statement().await?;
                snapshot_with_keys(&target, ["test app key", "test seed"])
                    .await
                    .unwrap();
                open_database(&target.join(DATABASE))
                    .unwrap()
                    .execute_batch("ALTER TABLE github_app DROP COLUMN webhook_events")
                    .unwrap();
                crate::gateway_release::automation::change(crate::gateway_release::automation::Change::Enable).await?;
                records::finish(
                    old_op.id,
                    &super::super::ResultRecord::failed("hub.release_prepare_failed", "bad artifact".into()),
                    chrono::Utc::now(),
                )
                .await?;
                db::sql("UPDATE operations SET status = 'failed', error_code = 'hub.release_prepare_failed' WHERE id = ?1")?
                    .bind(old_op.id.to_string())
                    .update()
                    .await?;
                let fleet = operations::record("*", "node.converge", serde_json::json!({"nodes": ["test"], "full": true})).await?;
                db::sql("UPDATE hub_fleet_rollout SET last_rolled_out_hub_sha = ?1,
                         last_rolled_out_agent_sha = ?2, latest = json_object('operation_id', ?3) WHERE id = 1")?
                    .bind(FIRST).bind(SECOND).bind(fleet.id.to_string()).update().await?;
                db::github::observe_webhook_events(77, Some(&["release".into()])).await?;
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
            "SELECT operation_id, status, outcome FROM hub_releases JOIN operations ON operation_id = operations.id WHERE outcome = 'queued'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(id, operation.to_string());
        assert_eq!(status, "running");
        assert_eq!(outcome, "queued");
        let (enabled, reason): (bool, String) = db
            .query_row(
                "SELECT enabled, json_extract(pause, '$.reason') FROM hub_release_automation",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert!(enabled);
        assert_eq!(reason, "rollback");
        let (gateway_sha, agent_sha, fleet_status, fleet_error): (String, String, String, String) = db.query_row(
            "SELECT last_rolled_out_hub_sha, last_rolled_out_agent_sha, status, error_code
             FROM hub_fleet_rollout JOIN operations ON operations.id = json_extract(latest, '$.operation_id')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(gateway_sha, FIRST);
        assert_eq!(agent_sha, SECOND);
        assert_eq!(fleet_status, "failed");
        assert_eq!(fleet_error, "operation.interrupted_by_database_restore");
        let events: String = db
            .query_row("SELECT webhook_events FROM github_app", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(events, r#"["release"]"#);
        let activity: String = db
            .query_row(
                "SELECT operation_id FROM activities WHERE command = 'hub:auto-release:pause'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(activity, operation.to_string());
        let stale: (String, String, Option<String>) = db
            .query_row(
                "SELECT status, error_code, finished_at FROM operations WHERE kind = 'node.add'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(stale.0, "failed");
        assert_eq!(stale.1, "operation.interrupted_by_database_restore");
        assert_eq!(stale.2, None, "the next startup releases its records");
        let (operation_code, release_code): (String, String) = db
            .query_row(
                "SELECT operations.error_code, hub_releases.error_code FROM hub_releases
             JOIN operations ON operation_id = operations.id WHERE outcome = 'failed'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(operation_code, "hub.release_prepare_failed");
        assert_eq!(release_code, operation_code);
        db.close().unwrap();

        undo_restore(&path, operation).await.unwrap();
        let db = open_database(&path).unwrap();
        let sample: i64 = db
            .query_row("SELECT n FROM sample", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sample, 2);
    }

    /// A snapshot from before the release records took the Hub's names is restored for a Hub that knows only the former
    /// ones: it finds the live release history, automation, pause and rollout under them, also in a snapshot so old that
    /// it has no automation or rollout yet. Released again, this Hub gives all of it the present names.
    #[tokio::test]
    async fn a_snapshot_under_the_former_names_takes_the_live_release_state_and_upgrades_again() {
        for older in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(DATABASE);
            let target = dir.path().join("backup");
            let app = app::tool(path.to_str().unwrap(), None);
            let operation = app
                .scope(async || {
                    app::migrate_to_former_names().await?;
                    app::to_present_names().await?;
                    let conn = open_database(&path).unwrap();
                    conn.execute_batch(
                        "INSERT INTO operations (id, node, kind, params, status, created_at)
                            VALUES ('old', 'n1', 'gateway.release', '{}', 'running', '2026-12-01T00:00:00Z');
                         INSERT INTO gateway_releases (operation_id, sha, trigger, previous, outcome, created_at, updated_at)
                            VALUES ('old', printf('%.40c', '2'), 'deploy', printf('%.40c', '1'), 'running',
                                '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z');
                         INSERT INTO operation_idempotency_keys (caller, scope, key, fingerprint, operation_id, created_at)
                            VALUES ('c', 'gateway.release', 'old-key', 'f', 'old', 't');
                         INSERT INTO activities (request_id, command, method, path, status, properties, created_at)
                            VALUES ('both', 'gateway:auto-release:pause', 'SYSTEM', '/p', 'succeeded', '{}', 't');",
                    )
                    .unwrap();
                    snapshot_with_keys(&target, ["test app key", "test seed"])
                        .await
                        .unwrap();
                    if older {
                        open_database(&target.join(DATABASE))
                            .unwrap()
                            .execute_batch(
                                "DROP TABLE gateway_release_automation; DROP TABLE gateway_fleet_rollout",
                            )
                            .unwrap();
                    }
                    // The release that snapshot was taken for starts this Hub, which settles it.
                    app::migrate().await?;
                    conn.execute_batch(
                        "UPDATE hub_releases SET outcome = 'verified';
                         UPDATE operations SET status = 'succeeded';
                         UPDATE hub_fleet_rollout SET last_rolled_out_hub_sha = 'hub-sha', last_rolled_out_agent_sha = 'agent-sha';",
                    )
                    .unwrap();
                    conn.close().unwrap();
                    crate::gateway_release::automation::change(
                        crate::gateway_release::automation::Change::Enable,
                    )
                    .await?;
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
                    laravel::db::default_connection()?.close().await;
                    Ok::<_, laravel::Error>(op.id)
                })
                .await
                .unwrap();
            drop(app);

            restore(&path, &target, operation).await.unwrap();
            let read = |query: &str| -> Vec<String> {
                let db = open_database(&path).unwrap();
                let mut rows = db.prepare(query).unwrap();
                rows.query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap()
            };
            let history = ["old verified".to_owned(), format!("{operation} queued")];
            let kinds = "SELECT DISTINCT kind FROM operations WHERE kind GLOB '*.release'";
            let commands = "SELECT command FROM activities WHERE command GLOB '*:auto-release:*' ORDER BY command";
            assert!(read("SELECT name FROM sqlite_schema WHERE name GLOB 'hub_release*' OR name = 'hub_fleet_rollout'")
                .is_empty());
            assert_eq!(
                read("SELECT operation_id || ' ' || outcome FROM gateway_releases ORDER BY id"),
                history
            );
            assert_eq!(read(kinds), ["gateway.release"]);
            assert_eq!(
                read("SELECT scope || ' ' || key FROM operation_idempotency_keys"),
                ["gateway.release old-key"]
            );
            assert_eq!(
                read(
                    "SELECT enabled || ' ' || json_extract(pause, '$.reason') FROM gateway_release_automation"
                ),
                ["1 rollback"]
            );
            assert_eq!(
                read(
                    "SELECT last_rolled_out_gateway_sha || ' ' || last_rolled_out_agent_sha FROM gateway_fleet_rollout"
                ),
                ["hub-sha agent-sha"]
            );
            // The one both databases hold comes once.
            assert_eq!(read(commands), ["gateway:auto-release:pause"; 2]);

            // A later release starts this Hub on it again.
            let app = app::tool(path.to_str().unwrap(), None);
            app.scope(async || {
                app::migrate().await?;
                let open = records::unfinished().await?.unwrap();
                assert_eq!(open.operation_id, operation);
                laravel::db::default_connection()?.close().await;
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
            assert_eq!(
                read("SELECT operation_id || ' ' || outcome FROM hub_releases ORDER BY id"),
                history
            );
            assert_eq!(read(kinds), ["hub.release"]);
            assert_eq!(
                read(
                    "SELECT last_rolled_out_hub_sha || ' ' || last_rolled_out_agent_sha FROM hub_fleet_rollout"
                ),
                ["hub-sha agent-sha"]
            );
        }
    }

    /// An earlier Hub that ran on a renamed database after a switch back made its own release tables there. A snapshot it
    /// took is restored for that same Hub, so the history goes where it looks.
    #[tokio::test]
    async fn a_snapshot_an_earlier_hub_took_of_a_renamed_database_restores_for_that_hub() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DATABASE);
        let source = dir.path().join("backup");
        fs::create_dir(&source).unwrap();
        let app = app::tool(path.to_str().unwrap(), None);
        app.scope(async || {
            app::migrate().await?;
            records::admit(
                "gateway",
                Admission {
                    commit: SECOND,
                    trigger: Trigger::Deploy,
                    previous: FIRST,
                    restore_from: None,
                },
            )
            .await?;
            vacuum(&source.join(DATABASE)).await.unwrap();
            laravel::db::default_connection()?.close().await;
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
        drop(app);
        open_database(&source.join(DATABASE))
            .unwrap()
            .execute_batch("CREATE TABLE gateway_releases AS SELECT * FROM hub_releases WHERE 0")
            .unwrap();

        restore(&path, &source, Uuid::new_v4()).await.unwrap();
        let count = |table: &str| -> i64 {
            open_database(&path)
                .unwrap()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        assert_eq!((count("gateway_releases"), count("hub_releases")), (1, 0));
        assert_eq!(count("gateway_fleet_rollout"), 1);

        let app = app::tool(path.to_str().unwrap(), None);
        app.scope(async || app::migrate().await).await.unwrap();
        assert_eq!(count("hub_releases"), 1);
        assert_eq!(count("sqlite_schema WHERE name GLOB 'gateway_*'"), 0);
    }

    #[tokio::test]
    async fn a_held_database_outlives_the_original_until_its_release_settles() {
        for outcome in [Outcome::Verified, Outcome::SwitchedBack, Outcome::Failed] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(DATABASE);
            let app = app::tool(path.to_str().unwrap(), None);
            app.scope(async || {
                app::migrate().await?;
                let admission = Admission {
                    commit: FIRST,
                    trigger: Trigger::Rollback,
                    previous: SECOND,
                    restore_from: Some(dir.path().join("backup")),
                };
                let (op, _) = records::admit("gateway", admission).await?;
                let [original, held] = [original_path, held_path].map(|name| name(&path, op.id));
                hold_original(&path).await.unwrap();
                assert!(!held.exists(), "no restore reached the database");

                fs::write(&original, "stopped").unwrap();
                hold_original(&path).await.unwrap();
                fs::remove_file(&original).unwrap();
                // A restart before the release settles keeps it.
                hold_original(&path).await.unwrap();
                assert_eq!(fs::read_to_string(&held).unwrap(), "stopped");

                let result = super::super::ResultRecord {
                    outcome,
                    error_code: None,
                    message: None,
                    snapshot: None,
                };
                records::finish(op.id, &result, chrono::Utc::now()).await?;
                hold_original(&path).await.unwrap();
                assert_eq!(held.exists(), outcome == Outcome::Failed);
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
        }
    }
}
