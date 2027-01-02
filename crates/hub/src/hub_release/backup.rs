use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use orbit_hub_core::db::hub_names;
use rusqlite::{Connection, OpenFlags, Transaction};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::install::write_secret;
use super::{Outcome, records};

/// The name of the database in a snapshot.
pub(crate) const DATABASE: &str = "hub.db";
const SECRETS: [(&str, &str); 2] = [("APP_KEY", "app.key"), ("ORBIT_NATS_SEED", "nats.seed")];

/// VACUUM INTO sees committed WAL data while the Hub is still serving.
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

/// The database a snapshot holds. Only one with the Hub's present records restores: a release from before them is never a
/// target, and nothing copies the live release history and rollout under other names.
fn saved_database(source: &Path) -> Result<PathBuf> {
    let database = source.join(DATABASE);
    ensure!(
        database.is_file(),
        "the previous release has no retained database backup"
    );
    let saved = Connection::open_with_flags(&database, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let present: bool = saved.query_row(
        "SELECT EXISTS (SELECT 1 FROM migrations WHERE migration = ?1)",
        [hub_names::MIGRATION],
        |row| row.get(0),
    )?;
    ensure!(
        present,
        "the retained backup is from before the Hub's records were renamed"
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
            "the previous backup uses different Hub keys"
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

pub(super) fn open_database(path: &Path) -> rusqlite::Result<Connection> {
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
            "SQLite did not checkpoint the stopped Hub database"
        );
        conn.close().map_err(|(_, err)| err)?;
        Ok(())
    })
    .await?
}

/// Called only with the Hub unit stopped. Stage the restore on the database filesystem
/// and link the quiesced original before replacing it, so a failed boot can restore that exact database.
pub(super) async fn restore(database: &Path, source: &Path, operation: Uuid) -> Result<()> {
    close_wal(database).await?;
    let parent = database
        .parent()
        .context("missing Hub database directory")?;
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
    let source = database.to_str().context("invalid Hub database path")?;
    // The source is stopped and SQLite already checkpointed it. A read-only URI also prevents
    // this connection from accidentally writing into it during the copy.
    let source = reqwest::Url::from_file_path(source)
        .map_err(|()| anyhow::anyhow!("invalid Hub database URI"))?;
    let mut conn = open_database(staged)?;
    conn.execute("ATTACH DATABASE ? AS live", [format!("{source}?mode=ro")])?;
    let tx = conn.transaction()?;
    replace_release_records(&tx)?;
    copy_automation(&tx)?;
    copy_fleet_rollout(&tx)?;
    copy_webhook_events(&tx)?;
    copy_nats_user(&tx)?;
    copy_firewall_numbers(&tx)?;
    start_counter_epoch(&tx)?;
    tx.commit()?;
    conn.close().map_err(|(_, err)| err)?;
    Ok(())
}

/// The restored event counters are behind the ones Prometheus read, so they start another epoch at zero. A database from before
/// them gets its first epoch from the migration.
pub(crate) fn start_counter_epoch(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let counts = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE name = 'counter_epoch')",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if counts {
        tx.execute_batch(orbit_hub_core::db::counters::ROTATE)?;
    }
    Ok(())
}

fn copy_automation(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DELETE FROM main.hub_release_automation;
         INSERT INTO main.hub_release_automation (id, enabled, revision, pause, last_tick, branch_head)
         SELECT id, enabled, revision, pause, last_tick, branch_head FROM live.hub_release_automation;
         INSERT INTO main.activities (
             request_id, command, method, path, status, http_status, error_code, message, caller_node,
             caller_ip, target_node, target_type, target_id, operation_id, duration_ms, exit_code, properties, created_at
         )
         SELECT a.request_id, a.command, a.method, a.path, a.status, a.http_status, a.error_code, a.message,
             a.caller_node, a.caller_ip, a.target_node, a.target_type, a.target_id, a.operation_id, a.duration_ms,
             a.exit_code, a.properties, a.created_at
         FROM live.activities a
         WHERE a.command GLOB 'hub:auto-release:*' AND NOT EXISTS (
             SELECT 1 FROM main.activities b WHERE b.request_id = a.request_id AND b.command = a.command
         )
         ORDER BY a.id;",
    )
}

fn copy_fleet_rollout(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DELETE FROM main.hub_fleet_rollout;
         INSERT INTO main.hub_fleet_rollout (id, last_rolled_out_hub_sha, last_rolled_out_agent_sha, latest)
         SELECT id, last_rolled_out_hub_sha, last_rolled_out_agent_sha, latest FROM live.hub_fleet_rollout;

         INSERT INTO operations (id, node, kind, params, status, result, error, error_code, created_at, finished_at)
         SELECT id, node, kind, params, status, result, error, error_code, created_at, finished_at
         FROM live.operations
         WHERE kind = 'node.converge' AND id = (
             SELECT json_extract(latest, '$.operation_id') FROM main.hub_fleet_rollout
         )
         ON CONFLICT(id) DO UPDATE SET status = excluded.status, result = excluded.result,
             error = excluded.error, error_code = excluded.error_code, finished_at = excluded.finished_at;

         UPDATE operations SET status = 'failed', error = 'operation.interrupted_by_database_restore',
           error_code = 'operation.interrupted_by_database_restore', finished_at = NULL
         WHERE status IN ('queued', 'running') AND id = (
             SELECT json_extract(latest, '$.operation_id') FROM main.hub_fleet_rollout
         );",
    )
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

/// A restore does not turn the nodes' firewalls back. Notes for each node the higher number that the stopped Hub gave it. The
/// restored one decides at its start whether it goes on from there or leaves the node to an operator
/// (`firewall::snapshot::take_up_restored`).
///
/// The policy of a number leaves out the paths of websocket listeners in doubt. A doubt that came up since the backup is one that the
/// restored Hub knows nothing of: it would close a path that a container may use. And a path that the backup keeps opens again to the
/// address that its consumer had then. When that one is gone or has another address since, the node may have let go of the former for
/// somebody else to take. So neither node gets a note, and an operator decides.
fn copy_firewall_numbers(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let has = |schema: &str, table: &str, column: &str| {
        tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?2, ?1) WHERE name = ?3)",
            [schema, table, column],
            |row| row.get::<_, bool>(0),
        )
    };
    // A number that the stopped Hub gave out or reserved since is another snapshot's, whatever became of it.
    if has("live", "nodes", "firewall_highest")? && has("main", "nodes", "firewall_highest")? {
        tx.execute_batch(
            "UPDATE main.nodes SET firewall_highest = max(nodes.firewall_highest, l.firewall_highest, l.firewall_revision)
             FROM live.nodes l WHERE l.id = nodes.id;",
        )?;
    }
    let numbers = |schema| has(schema, "nodes", "firewall_ahead");
    let doubts = |schema| has(schema, "instance_unfinished_environments", "side");
    if !numbers("live")? || !numbers("main")? {
        return Ok(());
    }
    // A policy that is not of the row's own revision says nothing: an earlier release gave that number. Nor does a node
    // that waits for a rule change, or holds something its Hub never sent it.
    tx.execute_batch(
        "UPDATE main.nodes SET firewall_ahead = NULL;
         UPDATE main.nodes SET firewall_ahead = json_object(
             'revision', l.firewall_revision, 'digest', l.firewall_digest,
             'exposures', substr(l.firewall_exposures, instr(l.firewall_exposures, ' ') + 1),
             'peer_addresses', json(l.firewall_peer_addresses),
             'sources', json(CASE WHEN json_extract(l.firewall_sources, '$.revision') = l.firewall_revision
                 THEN json_extract(l.firewall_sources, '$.addresses') END),
             'recorded', substr(l.firewall_recorded, instr(l.firewall_recorded, ' ') + 1))
         FROM live.nodes l
         WHERE l.id = nodes.id AND l.firewall_revision > nodes.firewall_revision
           AND l.firewall_change IS NULL AND l.firewall_conflict = 0
           AND l.firewall_recorded GLOB l.firewall_revision || ' *';",
    )?;
    let kept = doubts("main")?;
    if kept {
        tx.execute_batch(
            "UPDATE main.nodes SET firewall_ahead = NULL WHERE id IN (
                 SELECT p.node FROM main.firewall_held_paths p
                 JOIN main.instance_unfinished_environments u ON u.id = p.unfinished_id AND u.side IS NOT NULL
                 JOIN main.nodes b ON b.id = p.consumer_node LEFT JOIN live.nodes l ON l.id = b.id
                 WHERE CASE p.zone WHEN 'cluster_lan' THEN l.lan_ip IS NOT b.lan_ip
                       ELSE l.wireguard_ip IS NOT b.wireguard_ip END);",
        )?;
    }
    if doubts("live")? {
        let ways = |schema: &str| {
            format!(
                "SELECT p.node, p.consumer_node, p.service, p.zone, p.port, p.protocol, p.path
                 FROM {schema}.firewall_held_paths p
                 JOIN {schema}.instance_unfinished_environments u ON u.id = p.unfinished_id AND u.side IS NOT NULL"
            )
        };
        let known = match kept {
            true => format!(" EXCEPT {}", ways("main")),
            false => String::new(),
        };
        tx.execute_batch(&format!(
            "UPDATE main.nodes SET firewall_ahead = NULL WHERE id IN (SELECT node FROM ({}{known}));",
            ways("live"),
        ))?;
    }
    Ok(())
}

fn replace_release_records(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    // The snapshot includes the old release job that took it. Only the live release history
    // and its idempotency keys should survive a restore. Do not replay old, in-flight jobs: each ends `failed` with
    // no `finished_at`, so the next startup puts the records it captured (a Route `removing`) back once
    // (`interrupt::release_restored`).
    tx.execute_batch(
        "DELETE FROM main.hub_releases;
         DELETE FROM operation_progress WHERE operation_id IN (SELECT id FROM operations WHERE kind = 'hub.release');
         DELETE FROM operations WHERE kind = 'hub.release';
         UPDATE operation_progress SET state = 'interrupted', updated_at = datetime('now')
           WHERE state = 'running' AND operation_id IN (SELECT id FROM operations WHERE status = 'running');
         DELETE FROM operation_steps WHERE operation IN (SELECT id FROM operations WHERE status = 'running');
         UPDATE operations SET status = 'failed', error = 'operation.interrupted_by_database_restore',
           error_code = 'operation.interrupted_by_database_restore', finished_at = NULL WHERE status IN ('queued', 'running');
         INSERT INTO operations (id, node, kind, params, status, result, error, error_code, created_at, finished_at)
           SELECT id, node, kind, params, status, result, error, error_code, created_at, finished_at
           FROM live.operations WHERE kind = 'hub.release';
         INSERT INTO main.hub_releases (
             id, operation_id, sha, trigger, previous, restore_from, outcome, snapshot, error_code, message, created_at, updated_at
           )
           SELECT id, operation_id, sha, trigger, previous, restore_from, outcome, snapshot, error_code, message, created_at, updated_at
           FROM live.hub_releases;
         INSERT INTO operation_idempotency_keys (caller, scope, key, fingerprint, secret_verifier, operation_id, created_at)
           SELECT caller, scope, key, fingerprint, secret_verifier, operation_id, created_at
           FROM live.operation_idempotency_keys WHERE scope = 'hub.release';",
    )
}

/// Runs before the Hub listens. A helper of a retained release drops the original as soon as this Hub answers healthy,
/// while the release can still be switched back. A second link holds that database until the release settles.
pub(crate) async fn hold_original(database: &Path) -> Result<()> {
    // As the swap plan names it: the configured database may be a link.
    let database = &database.canonicalize()?;
    let folder = database
        .parent()
        .context("missing Hub database directory")?;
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
            result => result.context("hold the stopped Hub database")?,
        }
    }
    // A release that a retained Hub settled leaves its link. A failed one may hold the only copy.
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
/// backup: that was taken while the Hub still served, so it lacks the last writes.
pub(super) fn recover_original(database: &Path, operation: Uuid) -> Result<()> {
    let original = original_path(database, operation);
    if !original.try_exists()? {
        fs::rename(held_path(database, operation), &original)
            .context("the stopped Hub database is not held")?;
        File::open(
            database
                .parent()
                .context("missing Hub database directory")?,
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
                .context("missing Hub database directory")?,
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
        hub_release::records::{Admission, Trigger},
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
        let app = app::tool(
            path.to_str().unwrap(),
            orbit_hub_core::access::WireGuardNetwork::testing(),
        );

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

    /// A backup from before the Hub's records were renamed is refused while the Hub still serves, before any switch.
    #[test]
    fn only_a_snapshot_with_the_present_names_restores() {
        let dir = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let folder = dir.path().join(name);
            fs::create_dir(&folder).unwrap();
            for (_, secret) in SECRETS {
                fs::write(folder.join(secret), secret).unwrap();
            }
            folder
        };
        let snapshot = folder("snapshot");
        for (name, migration, refusal) in [
            ("empty", None, Some("no retained database backup")),
            (
                "earlier",
                Some(hub_names::AGENT_SLOT),
                Some("records were renamed"),
            ),
            ("present", Some(hub_names::MIGRATION), None),
        ] {
            let source = folder(name);
            if let Some(migration) = migration {
                Connection::open(source.join(DATABASE))
                    .unwrap()
                    .execute_batch(&format!(
                        "CREATE TABLE migrations (migration TEXT);
                         INSERT INTO migrations VALUES ('{migration}')"
                    ))
                    .unwrap();
            }
            let refused = check_restore(&source, &snapshot)
                .err()
                .map(|err| err.to_string());
            match refusal {
                Some(reason) => assert!(refused.unwrap().contains(reason), "{name}"),
                None => assert_eq!(refused, None, "{name}"),
            }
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
        let app = app::tool(
            live.to_str().unwrap(),
            orbit_hub_core::access::WireGuardNetwork::testing(),
        );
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

    /// What happens between the backup and the restore.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Since {
        Nothing,
        /// An Operation closes one of its paths early.
        Closed,
        /// It opens another one.
        Opened,
        /// It closes one, and a grant is revoked as well.
        Revoked,
        /// It closes one, and a grant is revoked that the backup has and the node had yet to hear of.
        Withdrawn,
        /// The first Operation opens its paths: the backup has none.
        First,
        /// It closes one while it installs a role, which the backup has under way.
        Installing,
        /// The node was away when a Cluster elsewhere changed, which marked it, and then came the backup. Once it is back,
        /// nothing about it turned out to be different, and an Operation closes a path.
        Away,
        /// The same, but then the node itself joins that Cluster.
        Joined,
    }

    /// The backup is taken while the Hub serves, so it holds the paths of the Operations that run then. None of them runs again.
    #[tokio::test]
    async fn a_restore_ends_the_paths_of_the_operations_it_ends() {
        restored(Since::Nothing).await;
    }

    /// The node applied another revision since the backup, which differs in nothing but such a path.
    #[tokio::test]
    async fn a_restore_ends_the_paths_of_a_node_that_went_on_since() {
        restored(Since::Closed).await;
        restored(Since::Opened).await;
        restored(Since::First).await;
        restored(Since::Installing).await;
    }

    /// A change of the LAN records marks every node whose peers dial it, also one that it does not touch.
    #[tokio::test]
    async fn a_restore_ends_the_paths_of_a_node_that_a_change_elsewhere_marked() {
        restored(Since::Away).await;
    }

    /// A policy that somebody decided since the backup is not the backup's to undo: an operator has to.
    #[tokio::test]
    async fn a_restore_leaves_a_node_with_another_policy_as_it_is() {
        restored(Since::Revoked).await;
        restored(Since::Withdrawn).await;
        restored(Since::Joined).await;
    }

    async fn restored(since: Since) {
        use orbit_hub_core::db::held_paths;
        use orbit_hub_core::firewall::exposures::{Opening, Records, refresh};
        use orbit_hub_core::firewall::fake;
        use orbit_hub_core::operations::interrupt;
        use orbit_proto::firewall::exposure::{Path, Protocol, Source, Zone};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.db");
        let target = dir.path().join("backup");
        let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
        // The node keeps its firewall while the Hub stops, restores and starts.
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
        let hub = || app::testing_on(&path, &key, std::sync::Arc::clone(&agent));
        let held = || agent.firewall("data", |f| f.held.clone()).unwrap();
        // The ways of `dev`; what a role opens is for everyone.
        let ports = || -> Vec<u16> {
            let exposures = held().exposures.into_iter();
            let named = exposures.filter(|e| e.source != Source::Any);
            named.map(|e| e.port.get()).collect()
        };
        let reports = async |state: &crate::AppState| {
            let report = fake::report(state, "data");
            let now = chrono::Utc::now();
            let taken = crate::presence::test_report(state, report, now).await;
            taken.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let starts = async |state: &crate::AppState| {
            fake::announce_strict(state, "data").await;
            // As every agent that can render strict access, it also keeps grants.
            let mut known = state.node_states.known_roles("data");
            let grants = orbit_proto::FIREWALL_GRANTS_CAPABILITY;
            known.capabilities.push(grants.into());
            state.node_states.record_known_roles("data", known);
            let now = chrono::Utc::now();
            let online = crate::presence::test_come_online(state, "data", now).await;
            online.unwrap();
        };
        let opening = |service: &str, port| Opening {
            node: "data".into(),
            consumer: Some("dev".into()),
            service: service.into(),
            zone: Zone::Wireguard,
            port,
            protocol: Protocol::Tcp,
            path: Path::Docker,
            at: None,
        };

        let app = hub();
        let operation = app
            .scope(async || {
                let state = app.resolve::<crate::AppState>().await;
                let now = chrono::Utc::now();
                let settings = orbit_proto::RoleSettings::default();
                for (name, address) in [("data", "10.44.0.10"), ("dev", "10.44.0.11")] {
                    let at = Some(address);
                    db::insert_node_with_settings(name, address, &[], &settings, at, now).await?;
                }
                db::set_nats_key("data", "synthetic-data").await?;
                db::record_seal_key("data", &agent.seal_key("data")).await?;
                agent.keep_firewall("data", fake::Node::default());
                let serving = orbit_hub_core::testing::SERVING_NODE;
                if since == Since::Revoked {
                    db::access::add_grant("dev", serving, now).await?;
                }
                if since == Since::Installing {
                    db::set_role("data", "ingress", "pending", now).await?;
                }
                starts(&state).await;
                refresh(&state).await;
                let installs = orbit_hub_core::operations::kind::ROLE_ADD;
                let role = serde_json::json!({"role": "ingress"});
                let op = match since {
                    Since::Installing => operations::record("data", installs, role).await?,
                    _ => operations::record("dev", "proof.path", serde_json::json!({})).await?,
                };
                let both = [opening("cache", 5432), opening("database", 5433)];
                if since != Since::First {
                    held_paths::hold(op.id, &both).await?;
                    refresh(&state).await;
                    assert_eq!(ports(), [5432, 5433]);
                }
                if since == Since::Withdrawn {
                    db::access::add_grant("dev", serving, now).await?;
                }
                let marked = matches!(since, Since::Away | Since::Joined);
                let elsewhere = if marked {
                    crate::presence::test_go_offline(&state, "data", now).await;
                    let fields = db::clusters::Fields {
                        name: "elsewhere".into(),
                        tld: Some("elsewhere".into()),
                    };
                    let cluster = db::clusters::insert(&fields, now).await?;
                    for (name, last) in [("router", 20), ("member", 21)] {
                        let address = format!("10.44.0.{last}");
                        let at = Some(address.as_str());
                        db::insert_node_with_settings(name, &address, &[], &settings, at, now)
                            .await?;
                        let lan = [192, 168, 6, last].into();
                        db::node_settings::set_lan_ip(name, Some(lan)).await?;
                        db::clusters::add_member(cluster, name, now).await?;
                    }
                    let active = db::clusters::State::Active;
                    let router = Some("router");
                    db::clusters::set_router(cluster, router, Some("active"), None, active, now)
                        .await?;
                    Some(cluster)
                } else {
                    None
                };
                let node = db::get_node("data").await?.unwrap();
                assert_eq!(node.firewall.stale, marked, "{since:?}");
                snapshot_with_keys(&target, ["test app key", "test seed"])
                    .await
                    .unwrap();
                let backup = held().revision;
                if marked {
                    starts(&state).await;
                    reports(&state).await;
                    let node = db::get_node("data").await?.unwrap();
                    assert!(!node.firewall.stale, "{since:?}");
                    assert_eq!(held().revision, backup, "nothing changed for it");
                }
                if since == Since::Joined {
                    let lan = [192, 168, 6, 10].into();
                    db::node_settings::set_lan_ip("data", Some(lan)).await?;
                    db::clusters::add_member(elsewhere.unwrap(), "data", now).await?;
                    reports(&state).await;
                }
                let left = match since {
                    Since::Nothing => vec![5432, 5433],
                    Since::First => {
                        held_paths::hold(op.id, &both).await?;
                        vec![5432, 5433]
                    }
                    Since::Opened => {
                        // For a node that the backup does not know.
                        let at = Some("10.44.0.12");
                        db::insert_node_with_settings("new", "10.44.0.12", &[], &settings, at, now)
                            .await?;
                        let later = Opening {
                            consumer: Some("new".into()),
                            ..opening("later", 5434)
                        };
                        held_paths::hold(op.id, &[later]).await?;
                        // The new node marked `data`, which its next report settles.
                        reports(&state).await;
                        vec![5432, 5433, 5434]
                    }
                    _ => {
                        held_paths::close(op.id, "cache").await?;
                        vec![5433]
                    }
                };
                if matches!(since, Since::Revoked | Since::Withdrawn) {
                    db::access::remove_grant("dev", serving).await?;
                }
                refresh(&state).await;
                assert_eq!(ports(), left, "{since:?}");
                if since == Since::Joined {
                    assert!(held().revision > backup && !held().cluster_lan.is_empty());
                } else {
                    let ahead = u64::from(since != Since::Nothing);
                    assert_eq!(held().revision, backup + ahead, "{since:?}");
                }
                let admission = Admission {
                    commit: FIRST,
                    trigger: Trigger::Rollback,
                    previous: SECOND,
                    restore_from: Some(target.clone()),
                };
                let (op, _) = records::admit("data", admission).await?;
                laravel::db::default_connection()?.close().await;
                Ok::<_, laravel::Error>(op.id)
            })
            .await
            .unwrap();
        drop(app);
        let before = held();
        restore(&path, &target, operation).await.unwrap();
        let count = "SELECT count(*) FROM firewall_held_paths";
        let database = open_database(&path).unwrap();
        let count: i64 = database.query_row(count, [], |row| row.get(0)).unwrap();
        let backed_up = if since == Since::First { 0 } else { 2 };
        assert_eq!(count, backed_up, "what the backup holds");
        database.close().unwrap();

        for start in 1..=2 {
            let app = hub();
            app.scope(async || {
                let state = app.resolve::<crate::AppState>().await;
                starts(&state).await;
                // The node reports before the Hub looked at what it got since.
                reports(&state).await;
                interrupt::release_restored(&state).await?;
                assert_eq!(held_paths::list().await?, [], "{since:?} {start}");
                // Nobody else gets that node's address while `data` admits it as that one.
                let waiting = async || {
                    db::address_waits::waiting("10.44.0.12", "another")
                        .await
                        .unwrap()
                };
                let admits = since == Since::Opened && start == 1;
                assert_eq!(
                    waiting().await.len(),
                    usize::from(admits),
                    "{since:?} {start}"
                );
                operations::resume(&state).await?;
                let records = Records::load(&state, None).await.unwrap();
                let derived = records.derive(records.node("data").unwrap());
                assert_eq!(derived.exposures, [], "{since:?} {start}");
                reports(&state).await;
                refresh(&state).await;
                reports(&state).await;
                assert!(waiting().await.is_empty(), "{since:?} {start}");
                let node = db::get_node("data").await?.unwrap();
                if matches!(since, Since::Revoked | Since::Withdrawn | Since::Joined) {
                    assert_eq!(held(), before, "{start}");
                    assert!(node.firewall.conflict, "{start}");
                } else {
                    assert_eq!(held().exposures, [], "{since:?} {start}");
                    assert!(held().revision > before.revision);
                    assert!(!node.firewall.conflict, "{since:?} {start}");
                }
                laravel::db::default_connection()?.close().await;
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
        }
    }

    /// What becomes of a switch of the node's access around the backup.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Switched {
        /// It begins and is confirmed since.
        Since,
        /// The backup has it under way, and it is confirmed since.
        During,
        /// It begins since, and the node puts it back.
        PutBack,
    }

    /// The node says which access it confirmed, whatever the backup has, and no number since the backup is given out again.
    #[tokio::test]
    async fn a_restore_keeps_the_access_that_a_node_confirmed_and_reuses_no_number() {
        for switched in [Switched::Since, Switched::During, Switched::PutBack] {
            access_restored(switched).await;
        }
    }

    async fn access_restored(switched: Switched) {
        use orbit_hub_core::db::Status;
        use orbit_hub_core::firewall::{fake, snapshot};
        use orbit_hub_core::operations::interrupt;
        use orbit_proto::firewall::exposure::Access;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.db");
        let target = dir.path().join("backup");
        let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
        let hub = || app::testing_on(&path, &key, std::sync::Arc::clone(&agent));
        let held = || agent.firewall("data", |f| f.held.clone()).unwrap();
        let starts = async |state: &crate::AppState| {
            fake::announce_access(state, "data");
            let now = chrono::Utc::now();
            let online = crate::presence::test_come_online(state, "data", now).await;
            online.unwrap();
        };
        let app = hub();
        let (operation, switch, highest) = app
            .scope(async || {
                let state = app.resolve::<crate::AppState>().await;
                let now = chrono::Utc::now();
                let settings = orbit_proto::RoleSettings::default();
                let at = Some("10.44.0.10");
                db::insert_node_with_settings("data", "10.44.0.10", &[], &settings, at, now)
                    .await?;
                db::set_nats_key("data", "synthetic-data").await?;
                db::record_seal_key("data", &agent.seal_key("data")).await?;
                let node = fake::Node {
                    tells_access: true,
                    reverts: (switched == Switched::PutBack)
                        .then_some(("firewall.unconfirmed", "no answer")),
                    ..fake::Node::default()
                };
                agent.keep_firewall("data", node);
                starts(&state).await;
                snapshot::deliver(&state, "data").await.unwrap();
                let backs_up = async || {
                    snapshot_with_keys(&target, ["test app key", "test seed"])
                        .await
                        .unwrap();
                };
                let begins = async || {
                    let begun = fake::switch(&state, "data", Access::Strict).await;
                    begun.unwrap().unwrap()
                };
                let switch = if switched == Switched::During {
                    agent.hold(true);
                    let switch = begins().await;
                    agent.wait_for_held_receipt().await;
                    backs_up().await;
                    agent.hold(false);
                    for (node, receipt) in agent.drain_pending() {
                        assert!(state.bus.deliver_receipt(&node, receipt));
                    }
                    switch
                } else {
                    backs_up().await;
                    begins().await
                };
                let limit = Duration::from_secs(10);
                let ended = operations::wait_settled(&state, switch.id, limit).await;
                let ended = ended.map_err(|_| laravel::Error::msg("still open"))?;
                let kept = switched != Switched::PutBack;
                assert_eq!(ended.status == Status::Succeeded, kept, "{switched:?}");
                let highest = db::get_node("data").await?.unwrap().firewall.highest;
                assert_eq!(highest, 2, "{switched:?}");
                let admission = Admission {
                    commit: FIRST,
                    trigger: Trigger::Rollback,
                    previous: SECOND,
                    restore_from: Some(target.clone()),
                };
                let (op, _) = records::admit("data", admission).await?;
                laravel::db::default_connection()?.close().await;
                Ok::<_, laravel::Error>((op.id, switch.id, highest))
            })
            .await
            .unwrap();
        drop(app);
        let before = held();
        restore(&path, &target, operation).await.unwrap();

        let app = hub();
        app.scope(async || {
            let state = app.resolve::<crate::AppState>().await;
            starts(&state).await;
            interrupt::release_restored(&state).await?;
            operations::resume(&state).await?;
            let node = db::get_node("data").await?.unwrap();
            assert_eq!(node.firewall.access, Access::Legacy, "as the backup has it");
            assert_eq!(node.firewall.switch, None, "{switched:?}");
            assert_eq!(node.firewall.highest, highest, "{switched:?}");
            if switched == Switched::During {
                let ended = db::get_operation(switch).await?.unwrap();
                assert_eq!(ended.status, Status::Failed);
            }
            let _ = snapshot::deliver(&state, "data").await.unwrap();
            assert_eq!(held(), before, "nothing goes to the node, {switched:?}");
            let node = db::get_node("data").await?.unwrap();
            let kept = switched != Switched::PutBack;
            assert_eq!(node.firewall.conflict, kept, "{switched:?}");
            assert_eq!(node.firewall.access == Access::Strict, kept, "{switched:?}");
            snapshot::overrule(&state, "data").await.unwrap();
            assert_eq!(held().access, before.access, "{switched:?}");
            // The next number is one that nobody ever got.
            let rule = db::firewall::NewRule {
                node: "data",
                action: "deny",
                port: "25",
                protocol: "tcp",
                source: "any",
                label: None,
            };
            let rule = db::firewall::insert(&rule, chrono::Utc::now()).await?;
            let deny = operations::record(
                "data",
                "firewall.deny",
                serde_json::json!({"rule_id": rule}),
            );
            let change = db::firewall::Change {
                operation: deny.await?.id,
                rule,
                removes: false,
                held: false,
            };
            snapshot::change(&state, "data", &change).await.unwrap();
            assert!(held().revision > highest, "{switched:?}");
            assert_eq!(held().access, before.access, "{switched:?}");
            laravel::db::default_connection()?.close().await;
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
    }

    /// What happens to the listener of a worker between the backup and the restore.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Listener {
        /// The backup has it in doubt, and it is settled on the former listener since.
        Settled,
        /// The same, and a grant is revoked as well.
        Revoked,
        /// It is certain in the backup, and in doubt since.
        Doubted,
        /// It is settled since, and the worker was taken off and removed. Once both nodes confirmed that, another node got its address.
        Removed,
        /// The same, but the worker stays and has another address.
        Readdressed,
    }

    /// A move of Reverb left the worker with a listener that nobody knows, before the backup. That was settled since, and the target
    /// closed. The restored Hub knows only what the backup says, so both listeners let the worker in again until it is settled once
    /// more, which closes the one alone that it does not use.
    #[tokio::test]
    async fn a_restore_opens_both_listeners_of_an_unresolved_side_again() {
        listener_restored(Listener::Settled).await;
    }

    /// Another policy since the backup is an operator's to decide about. So is a path that the restored Hub knows nothing of, and that
    /// the worker may use: the node keeps it.
    #[tokio::test]
    async fn a_restore_leaves_a_listener_with_another_policy_or_a_later_doubt_as_it_is() {
        listener_restored(Listener::Revoked).await;
        listener_restored(Listener::Doubted).await;
    }

    /// The path in the backup is the worker's, and its address is another node's by now. That one never gets in with it.
    #[tokio::test]
    async fn a_restore_opens_no_listener_to_the_next_owner_of_an_address() {
        listener_restored(Listener::Removed).await;
        listener_restored(Listener::Readdressed).await;
    }

    async fn listener_restored(since: Listener) {
        use orbit_hub_core::db::held_paths;
        use orbit_hub_core::db::websockets::{Binding, Side, bind, doubt_keeping};
        use orbit_hub_core::firewall::exposures::{Opening, refresh};
        use orbit_hub_core::firewall::fake;
        use orbit_hub_core::operations::interrupt;
        use orbit_proto::firewall::exposure::{Path, Protocol, Zone};

        const NODES: [&str; 2] = ["old", "next"];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.db");
        let target = dir.path().join("backup");
        let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
        // Both nodes keep their firewalls while the Hub stops, restores and starts.
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
        let hub = || app::testing_on(&path, &key, std::sync::Arc::clone(&agent));
        let held = || NODES.map(|node| agent.firewall(node, |f| f.held.clone()).unwrap());
        // Whether each node lets in whoever has the worker's first address to Reverb, by the snapshot that it applied.
        let admits = || {
            held().map(|held| {
                let mut exposures = held.exposures.iter();
                exposures.any(|e| {
                    let orbit_proto::firewall::exposure::Source::Set(set) = &e.source else {
                        return false;
                    };
                    let worker: std::net::IpAddr = [10, 44, 0, 13].into();
                    e.port.get() == 8443 && held.source_sets[set].contains(&worker)
                })
            })
        };
        let reports = async |state: &crate::AppState| {
            for node in NODES {
                let now = chrono::Utc::now();
                let report = fake::report(state, node);
                let taken = crate::presence::test_report(state, report, now).await;
                taken.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        };
        let settles = async |state: &crate::AppState| {
            reports(state).await;
            refresh(state).await;
            reports(state).await;
        };
        let starts = async |state: &crate::AppState| {
            for node in NODES {
                fake::announce_strict(state, node).await;
                let mut known = state.node_states.known_roles(node);
                let grants = orbit_proto::FIREWALL_GRANTS_CAPABILITY;
                known.capabilities.push(grants.into());
                state.node_states.record_known_roles(node, known);
                let now = chrono::Utc::now();
                let online = crate::presence::test_come_online(state, node, now).await;
                online.unwrap();
            }
        };
        let side = Side::Worker;
        // The worker's order to take the listener on `next` gets no answer.
        let doubts = async |state: &crate::AppState, instance: i64| {
            let moves = operations::record("old", "proof.moves", serde_json::json!({})).await?;
            let moved = operations::run_and_wait(state, moves, move |_| async move {
                let ways = NODES.map(|node| Opening {
                    node: node.into(),
                    consumer: Some("worker".into()),
                    service: "reverb".into(),
                    zone: Zone::Wireguard,
                    port: 8443,
                    protocol: Protocol::Tcp,
                    path: Path::Host,
                    at: None,
                });
                let next = Binding::To("next".into());
                let doubted = doubt_keeping(instance, side, &next, &ways).await;
                doubted.map_err(|e| e.to_string())?;
                Err("no answer in time".into())
            });
            assert_eq!(moved.await?.status, db::Status::Failed);
            Ok::<_, laravel::Error>(())
        };
        let old = Binding::To("old".into());

        let app = hub();
        let (operation, instance) = app
            .scope(async || {
                let state = app.resolve::<crate::AppState>().await;
                let now = chrono::Utc::now();
                let settings = orbit_proto::RoleSettings::default();
                for (name, last) in [("old", 10), ("next", 11), ("web", 12), ("worker", 13)] {
                    let address = format!("10.44.0.{last}");
                    let at = Some(address.as_str());
                    db::insert_node_with_settings(name, &address, &[], &settings, at, now).await?;
                }
                for node in NODES {
                    db::set_nats_key(node, &format!("synthetic-{node}")).await?;
                    db::record_seal_key(node, &agent.seal_key(node)).await?;
                    agent.keep_firewall(node, fake::Node::default());
                }
                db::set_role("old", "websocket", "active", now).await?;
                db::set_role("next", "websocket", "failed", now).await?;
                let serving = orbit_hub_core::testing::SERVING_NODE;
                db::access::add_grant("web", serving, now).await?;
                let active = db::instances::status::ACTIVE;
                let instance =
                    crate::api::tests::instance_on("web", "shop", "laravel-app", active).await;
                db::instances::set_worker_node(instance, Some("worker"), now).await?;
                bind(instance, side, &old).await?;
                starts(&state).await;
                if since != Listener::Doubted {
                    Box::pin(doubts(&state, instance)).await?;
                }
                Box::pin(settles(&state)).await;
                assert_eq!(admits(), [true, since != Listener::Doubted]);
                snapshot_with_keys(&target, ["test app key", "test seed"])
                    .await
                    .unwrap();
                let backup = held()[1].revision;
                match since {
                    Listener::Doubted => Box::pin(doubts(&state, instance)).await?,
                    _ => bind(instance, side, &old).await?,
                }
                if since == Listener::Revoked {
                    db::access::remove_grant("web", serving).await?;
                }
                let reused = [Listener::Removed, Listener::Readdressed].contains(&since);
                if since == Listener::Removed {
                    db::instances::set_worker_node(instance, None, now).await?;
                    assert!(db::node_removal::delete("worker", false).await?);
                } else if since == Listener::Readdressed {
                    db::access::set_address("worker", Some("10.44.0.15")).await?;
                }
                // The nodes applied that before the restore.
                Box::pin(settles(&state)).await;
                if reused {
                    let address = "10.44.0.13";
                    // A node confirms with a report of its own that it let go of the address.
                    let waiting = async || db::address_waits::waiting(address, "peer").await;
                    for _ in 0..20 {
                        if waiting().await?.is_empty() {
                            break;
                        }
                        Box::pin(settles(&state)).await;
                    }
                    assert!(waiting().await?.is_empty(), "{since:?}");
                    let at = Some(address);
                    db::insert_node_with_settings("peer", address, &[], &settings, at, now).await?;
                    Box::pin(settles(&state)).await;
                }
                assert_eq!(admits(), [!reused, since == Listener::Doubted]);
                assert!(held()[1].revision > backup);
                let admission = Admission {
                    commit: FIRST,
                    trigger: Trigger::Rollback,
                    previous: SECOND,
                    restore_from: Some(target.clone()),
                };
                let (op, _) = records::admit("old", admission).await?;
                laravel::db::default_connection()?.close().await;
                Ok::<_, laravel::Error>((op.id, instance))
            })
            .await
            .unwrap();
        drop(app);
        let before = held();
        restore(&path, &target, operation).await.unwrap();

        for start in 1..=2 {
            let app = hub();
            app.scope(async || {
                let state = app.resolve::<crate::AppState>().await;
                starts(&state).await;
                // The nodes report before the Hub looked at what they got since.
                reports(&state).await;
                interrupt::release_restored(&state).await?;
                operations::resume(&state).await?;
                Box::pin(settles(&state)).await;
                let node = db::get_node("next").await?.unwrap();
                if since == Listener::Settled {
                    assert!(!node.firewall.conflict, "{start}");
                    assert_eq!(admits(), [true, true], "{start}");
                    assert!(held()[1].revision > before[1].revision);
                } else {
                    assert!(node.firewall.conflict, "{since:?} {start}");
                    assert_eq!(held()[1], before[1], "{since:?} {start}");
                    let still = [Listener::Revoked, Listener::Doubted].contains(&since);
                    assert_eq!(admits(), [still, since == Listener::Doubted], "{since:?}");
                }
                if since == Listener::Settled && start == 2 {
                    bind(instance, side, &old).await?;
                    Box::pin(settles(&state)).await;
                    assert_eq!(admits(), [true, false]);
                    assert_eq!(held_paths::list().await?, []);
                }
                laravel::db::default_connection()?.close().await;
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn explicit_restore_preserves_the_live_release_operation_and_can_restore_the_exact_original()
     {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.db");
        let target = dir.path().join("backup");
        let app = app::tool(
            path.to_str().unwrap(),
            orbit_hub_core::access::WireGuardNetwork::testing(),
        );
        let operation = app
            .scope(async || {
                app::migrate().await?;
                for name in ["hub", "test"] {
                    orbit_hub_core::testing::ensure_node(name).await;
                }
                db::sql("CREATE TABLE sample (n INTEGER)")?
                    .statement()
                    .await?;
                db::sql("INSERT INTO sample VALUES (1)")?
                    .statement()
                    .await?;
                operations::record("hub", "node.add", serde_json::json!({})).await?;
                ended("test.before").await?;
                let (old_op, _) = records::admit(
                    "hub",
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
                crate::hub_release::automation::change(crate::hub_release::automation::Change::Enable).await?;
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
                ended("test.before").await?;
                ended("test.after").await?;
                let (op, _) = records::admit(
                    "hub",
                    Admission {
                        commit: FIRST,
                        trigger: Trigger::Rollback,
                        previous: SECOND,
                        restore_from: Some(target.clone()),
                    },
                )
                .await?;
                // Match systemd stopping the Hub: wait for SQLite's worker to close the file.
                laravel::db::default_connection()?.close().await;
                Ok::<_, laravel::Error>(op.id)
            })
            .await
            .unwrap();
        drop(app);
        let live = counters(&path);
        let saved = counters(&target.join(DATABASE));
        assert_eq!(saved.0, live.0, "the snapshot is of the live epoch");
        assert_eq!([total(&saved), total(&live)], [1, 3]);
        let commands = |of: &Counters| {
            let mut commands = of.1.iter();
            let labels = "commands node:update test failed";
            commands.find(|one| one.0 == labels).map(|one| one.1)
        };
        assert_eq!([commands(&saved), commands(&live)], [Some(1), Some(3)]);

        // A restore that fails before it replaced the database leaves the live epoch and its counts.
        let broken = dir.path().join("broken");
        fs::create_dir(&broken).unwrap();
        fs::copy(target.join(DATABASE), broken.join(DATABASE)).unwrap();
        open_database(&broken.join(DATABASE))
            .unwrap()
            .execute_batch("DROP TABLE hub_fleet_rollout")
            .unwrap();
        assert!(restore(&path, &broken, operation).await.is_err());
        assert_eq!(counters(&path), live);

        restore(&path, &target, operation).await.unwrap();
        // The older counts do not go on as if they were the live ones: every known series is at zero in another epoch.
        let restored = counters(&path);
        assert_ne!(restored.0, live.0);
        assert_eq!(total(&restored), 0);
        assert_eq!(commands(&restored), Some(0));
        assert!(restored.1.iter().all(|(_, value, _)| *value == 0));
        let labels = |of: &Counters| -> Vec<String> {
            of.1.iter().map(|(labels, ..)| labels.clone()).collect()
        };
        assert_eq!(labels(&restored), labels(&saved));
        assert!(restored.1.iter().all(|(_, _, from_zero)| *from_zero));
        assert_eq!(counters(&target.join(DATABASE)), saved);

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
        let (hub_sha, agent_sha, fleet_status, fleet_error): (String, String, String, String) = db.query_row(
            "SELECT last_rolled_out_hub_sha, last_rolled_out_agent_sha, status, error_code
             FROM hub_fleet_rollout JOIN operations ON operations.id = json_extract(latest, '$.operation_id')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
        assert_eq!(hub_sha, FIRST);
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
        db.close().unwrap();
        assert_eq!(counters(&path), live, "the live epoch goes on");

        // A snapshot from before the counters gets its first epoch from the migration, with the release that runs then.
        open_database(&target.join(DATABASE))
            .unwrap()
            .execute_batch(
                "DROP TABLE counters; DROP TABLE counter_labels; DROP TABLE counter_epoch;
                 DELETE FROM migrations WHERE migration = '2026_12_30_130000_event_counters';",
            )
            .unwrap();
        restore(&path, &target, operation).await.unwrap();
        let network = orbit_hub_core::access::WireGuardNetwork::testing();
        let app = app::tool(path.to_str().unwrap(), network);
        app.scope(async || {
            app::migrate().await?;
            laravel::db::default_connection()?.close().await;
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
        let first = counters(&path);
        assert!(![&live.0, &restored.0].contains(&&first.0));
        assert_eq!(total(&first), 0);
        let release = |(labels, _, from_zero): &(String, i64, bool)| {
            *from_zero && labels.starts_with("operations hub.release ")
        };
        assert_eq!(first.1.iter().filter(|one| release(one)).count(), 3);
    }

    /// Records an Operation of `kind` on the Hub's node and ends it, and a command that failed.
    async fn ended(kind: &str) -> laravel::Result<()> {
        db::activities::insert(&db::activities::NewActivity {
            request_id: uuid::Uuid::new_v4().to_string(),
            command: "node:update".into(),
            method: "PATCH".into(),
            path: "/api/v1/nodes/test".into(),
            status: "failed",
            http_status: Some(409),
            error_code: Some("node.unreachable".into()),
            message: None,
            caller_node: Some("test".into()),
            caller_ip: None,
            target_node: None,
            target_type: None,
            target_id: None,
            operation_id: None,
            duration_ms: 2,
            properties: serde_json::json!({}),
            created_at: chrono::Utc::now(),
        })
        .await?;
        let mut op = operations::record("hub", kind, serde_json::json!({})).await?;
        op.status = db::Status::Succeeded;
        op.finished_at = Some(chrono::Utc::now());
        db::finish_operation(&op).await
    }

    /// The epoch in a database file, and each series with its labels, its count and whether it stood at zero first.
    type Counters = (String, Vec<(String, i64, bool)>);

    fn counters(path: &Path) -> Counters {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let epoch = conn.query_row("SELECT epoch FROM counter_epoch", [], |row| row.get(0));
        let mut rows = conn
            .prepare(
                "SELECT concat_ws(' ', series, label_1, label_2, label_3), value, from_zero FROM counters ORDER BY 1",
            )
            .unwrap();
        let rows = rows
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap();
        (epoch.unwrap(), rows.map(Result::unwrap).collect())
    }

    /// How many Operations the counters hold.
    fn total((_, series): &Counters) -> i64 {
        let operations = series.iter().filter(|(l, ..)| l.starts_with("operations "));
        operations.map(|(_, value, _)| value).sum()
    }

    #[tokio::test]
    async fn a_held_database_outlives_the_original_until_its_release_settles() {
        for outcome in [Outcome::Verified, Outcome::SwitchedBack, Outcome::Failed] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(DATABASE);
            let app = app::tool(
                path.to_str().unwrap(),
                orbit_hub_core::access::WireGuardNetwork::testing(),
            );
            app.scope(async || {
                app::migrate().await?;
                for name in ["hub", "test"] {
                    orbit_hub_core::testing::ensure_node(name).await;
                }
                let admission = Admission {
                    commit: FIRST,
                    trigger: Trigger::Rollback,
                    previous: SECOND,
                    restore_from: Some(dir.path().join("backup")),
                };
                let (op, _) = records::admit("hub", admission).await?;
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
