//! A Hub that a release has just started on a database the previous Hub still knows, before it is certain to stay.
//!
//! `2026_12_26_120000_hub_release_names` renames records that an earlier release cannot find under their new names, and
//! that release's own helper switches back to it when this Hub does not become healthy. So this Hub leaves the database
//! alone until the switch is final: it rehearses the upgrade on a copy, reaches the broker and answers `/health`, and
//! only then upgrades and serves. Whatever ends the attempt before that, the previous Hub continues on its own records.

use std::fs::{self, File};
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use axum::{Json, Router, http::StatusCode, routing::get};
use orbit_hub_core::db::hub_names;
use rusqlite::{Connection, OpenFlags};
use uuid::Uuid;

use super::install::{LAYOUTS, Layout};
use super::swap::{self, Plan};
use super::{Health, Outcome, ResultRecord, VERSION, backup};
use crate::{app, db};

/// Returns once the database may be upgraded: at once, unless a release that can still switch back started this Hub.
pub(crate) async fn stand_by(
    listen: &str,
    database: &Path,
    serving: Option<&orbit_hub_core::Serving>,
    broker: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    forget_rehearsals(database)?;
    let Some(plan) = unsettled(&LAYOUTS, VERSION).await? else {
        return Ok(());
    };
    tracing::info!(operation = %plan.operation, "standing by until the release is final");
    let address = app::listen_address(listen)?;
    prove(
        &plan,
        tokio::net::TcpListener::bind(address).await?,
        database,
        serving,
        broker,
        swap::dispatch,
    )
    .await
}

/// The plan of the open release that started this Hub, `version`, on a database from before the present names. A restore
/// keeps the database it replaced and puts that back, so nothing waits for it.
async fn unsettled(layouts: &[Layout; 2], version: &str) -> Result<Option<Plan>> {
    let former = async {
        db::sql(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'gateway_releases')
                AND NOT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'hub_releases')",
        )?
        .scalar::<bool>()
        .await
    };
    if former.await.map_err(laravel_error)? != Some(true) {
        return Ok(None);
    }
    let open = async {
        db::sql("SELECT operation_id FROM gateway_releases WHERE outcome IN ('queued', 'running')")?
            .scalar::<String>()
            .await
    };
    let Some(operation) = open.await.map_err(laravel_error)? else {
        return Ok(None);
    };
    let operation: Uuid = operation.parse().context("invalid open release")?;
    Ok(swap::find_plan(layouts, operation)?
        .filter(|plan| plan.target == version && plan.restore_from.is_none()))
}

/// Shows the helper that this Hub can serve, then waits for the final result. An error ends this process with the
/// database as it was.
async fn prove(
    plan: &Plan,
    listener: tokio::net::TcpListener,
    database: &Path,
    serving: Option<&orbit_hub_core::Serving>,
    broker: impl AsyncFnOnce() -> Result<()>,
    verdict: impl AsyncFnOnce(&Plan) -> Result<ResultRecord>,
) -> Result<()> {
    rehearse(database, serving)
        .await
        .context("rehearse the database upgrade")?;
    broker().await?;
    let health = Router::new()
        .route(
            "/health",
            get(async |version: axum::Extension<String>| {
                Json(Health {
                    status: "ok".into(),
                    version: version.0,
                })
            }),
        )
        .fallback(async || {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": {
                    "code": "hub.starting", "message": "The Hub is starting. Retry in a few seconds."
                }})),
            )
        })
        .layer(axum::Extension(plan.target.clone()));
    let server = tokio::spawn(async move { axum::serve(listener, health).await });
    let result = verdict(plan).await;
    // The Hub's own listener takes the address next.
    server.abort();
    let _ = server.await;
    match result?.outcome {
        Outcome::Verified => Ok(()),
        // Neither Hub was confirmed to serve, and nothing switches again. This one is running, so it serves.
        Outcome::Failed => Ok(()),
        outcome => bail!(
            "this release ended {}; the previous Hub serves",
            outcome.as_str()
        ),
    }
}

const REHEARSALS: &str = ".orbit-rehearsal-";

/// Removes the copy of a Hub that was stopped while it rehearsed.
fn forget_rehearsals(database: &Path) -> Result<()> {
    let folder = database.parent().context("missing database directory")?;
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(REHEARSALS))
        {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// Does to a copy of the database everything a start does to the database itself.
async fn rehearse(database: &Path, serving: Option<&orbit_hub_core::Serving>) -> Result<()> {
    const REHEARSAL: &str = "rehearsal";
    let folder = database.parent().context("missing database directory")?;
    let dir = tempfile::Builder::new()
        .prefix(REHEARSALS)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(folder)?;
    let copy = dir.path().join(backup::DATABASE);
    backup::vacuum(&copy).await?;
    laravel::db::manager().add_connection(
        REHEARSAL,
        app::sqlite(copy.to_str().context("invalid database path")?),
    );
    let upgraded = laravel::db::using_connection(REHEARSAL, async {
        let upgraded = async {
            app::migrate().await?;
            db::secrets::reencrypt().await?;
            match serving {
                Some(serving) => crate::access::record_serving(serving).await,
                None => Ok(()),
            }
        }
        .await;
        laravel::db::default_connection()?.close().await;
        upgraded
    })
    .await;
    upgraded.map_err(laravel_error)
}

/// Whether the Hub `binary` can start on the database it would get: the backup `restore_from`, or the one that serves
/// now. A Hub from before the present names finds no records under them. A binary holds the names of its migrations.
pub(super) fn reads_database(binary: &Path, restore_from: Option<&Path>) -> Result<bool> {
    if let Some(source) = restore_from {
        let saved = Connection::open_with_flags(
            backup::saved_database(source)?,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        if !saved.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'hub_releases')",
            [],
            |row| row.get(0),
        )? {
            return Ok(true);
        }
    }
    contains(binary, hub_names::MIGRATION.as_bytes())
}

fn contains(file: &Path, needle: &[u8]) -> Result<bool> {
    let mut file = File::open(file)?;
    let mut kept = Vec::new();
    let mut block = vec![0; 1024 * 1024];
    loop {
        let read = file.read(&mut block)?;
        if read == 0 {
            return Ok(false);
        }
        kept.extend_from_slice(&block[..read]);
        if kept.windows(needle.len()).any(|bytes| bytes == needle) {
            return Ok(true);
        }
        // A match may begin in this block and end in the next one.
        kept.drain(..kept.len().saturating_sub(needle.len() - 1));
    }
}

fn laravel_error(err: laravel::Error) -> anyhow::Error {
    anyhow::anyhow!("{err}")
}

#[cfg(test)]
mod tests {
    use laravel::config::Env;

    use super::*;
    use crate::gateway_release::{automation, install, records};

    const TARGET: &str = "cccccccccccccccccccccccccccccccccccccccc";
    const RETRY: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const PREVIOUS: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn hub(database: &Path) -> laravel::Application {
        let key = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
        app::configure(
            "127.0.0.1:8080",
            Env::from_iter([("APP_KEY", key)]),
            app::sqlite(database.to_str().unwrap()),
        )
        .create()
    }

    /// The journal the previous Hub leaves for its release of `target`.
    fn launch(layouts: &[Layout; 2], database: &Path, operation: Uuid, target: &str) {
        let root = &install::legacy(layouts).root;
        fs::create_dir_all(swap::journal(root, operation)).unwrap();
        let plan = Plan {
            operation,
            root: root.clone(),
            previous_layout: None,
            target_layout: None,
            previous: PREVIOUS.into(),
            target: target.into(),
            snapshot: root.join("snapshot"),
            restore_from: None,
            rollback: false,
            database: database.into(),
            health_url: "http://127.0.0.1:8080/health".into(),
        };
        install::write_json(&swap::plan_path(root, operation), &plan).unwrap();
    }

    fn rows(database: &Path, query: &str) -> Vec<String> {
        let db = Connection::open(database).unwrap();
        db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        db.prepare(query)
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn write(database: &Path, statements: &str) {
        let db = Connection::open(database).unwrap();
        db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        db.execute_batch(statements).unwrap();
    }

    fn ended(outcome: Outcome) -> ResultRecord {
        ResultRecord {
            outcome,
            error_code: None,
            message: None,
            snapshot: None,
        }
    }

    /// The Hub an automatic release started fails its health check after it stood by. The previous one finds its
    /// database as it was, with what was written meanwhile: its fleet and Project reads work, it settles the failed
    /// release with its pause and tick, and numbers its retry on. The retry's Hub then upgrades: every record keeps its
    /// ID, and the pause and failed tick are still there after a restart.
    #[tokio::test]
    async fn a_switch_back_leaves_the_previous_hub_its_database_and_the_next_upgrade_its_history() {
        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join(backup::DATABASE);
        let layouts = &install::layouts(dir.path(), "orbit");
        let schema = "SELECT ifnull(sql, name) FROM sqlite_schema ORDER BY name";
        let [first, failed, retry] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let now = "2026-12-26T10:00:00Z";
        hub(database)
            .scope(async || {
                app::migrate_to_former_names().await?;
                app::to_present_names().await?;
                assert!(unsettled(layouts, TARGET).await.unwrap().is_none(), "no open release");
                write(
                    database,
                    &format!(
                        "INSERT INTO nodes (name, host, created_at) VALUES ('n1', '10.0.0.1', '{now}');
                         INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
                            VALUES (1, 'Shop', 'shop', 'SHP', 'generic', 'none', 't', 't');
                         INSERT INTO factory_project_settings VALUES (1, 'on', 'off');
                         INSERT INTO factory_ci_places (node, place, project_id, repository, runner)
                            VALUES ('n1', 1, 1, 'acme/shop', 'orbit-ci-1');
                         INSERT INTO operations (id, node, kind, params, status, created_at) VALUES
                            ('{first}', 'n1', 'gateway.release', '{{}}', 'succeeded', '{now}'),
                            ('{failed}', 'n1', 'gateway.release', '{{\"trigger\":\"auto\"}}', 'running', '{now}');
                         INSERT INTO gateway_releases
                            (id, operation_id, sha, trigger, previous, outcome, created_at, updated_at) VALUES
                            (4, '{first}', '{PREVIOUS}', 'deploy', '{RETRY}', 'verified', '{now}', '{now}'),
                            (5, '{failed}', '{TARGET}', 'deploy', '{PREVIOUS}', 'running', '{now}', '{now}');
                         UPDATE gateway_fleet_rollout SET last_rolled_out_gateway_sha = '{PREVIOUS}';
                         UPDATE gateway_release_automation SET enabled = 1, revision = 3, last_tick =
                            '{{\"checked_at\":\"{now}\",\"result\":\"queued\",\"sha\":\"{TARGET}\",\"record\":5,
                               \"error_code\":null,\"message\":null}}';"
                    ),
                );
                let former = rows(database, schema);

                launch(layouts, database, failed, TARGET);
                assert!(unsettled(layouts, PREVIOUS).await.unwrap().is_none(), "not its release");
                let plan = unsettled(layouts, TARGET).await.unwrap().unwrap();
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let refused = prove(&plan, listener, database, None, async || Ok(()), async |_| {
                    let answer = reqwest::get(format!("http://{address}/health")).await.unwrap();
                    let health: Health = answer.json().await.unwrap();
                    assert_eq!((health.status.as_str(), health.version.as_str()), ("ok", TARGET));
                    let other = reqwest::get(format!("http://{address}/api/v1/nodes")).await.unwrap();
                    assert_eq!(other.status(), 503);
                    // A write that a switch back must not lose.
                    write(database, "UPDATE factory_project_settings SET maintenance = 'on'");
                    Ok(ended(Outcome::SwitchedBack))
                })
                .await
                .unwrap_err();
                assert!(refused.to_string().contains("the previous Hub serves"), "{refused}");
                assert!(tokio::net::TcpListener::bind(address).await.is_ok(), "the address is free");
                assert_eq!(rows(database, schema), former);

                // The previous Hub's own queries.
                for (query, expected) in [
                    ("SELECT last_rolled_out_gateway_sha FROM gateway_fleet_rollout WHERE id = 1", PREVIOUS),
                    ("SELECT enabled || ' ' || revision FROM gateway_release_automation WHERE id = 1", "1 3"),
                    ("SELECT auto_merge || ' ' || maintenance FROM factory_project_settings WHERE project_id = 1", "on on"),
                    ("SELECT runner FROM factory_ci_places WHERE project_id = 1", "orbit-ci-1"),
                    ("SELECT kind FROM operations WHERE status = 'running'", "gateway.release"),
                ] {
                    assert_eq!(rows(database, query), [expected], "{query}");
                }
                // It settles the release it resumed, and admits a manual retry.
                write(
                    database,
                    &format!(
                        "UPDATE operations SET status = 'failed', error_code = 'hub.release_switched_back',
                            finished_at = '{now}' WHERE id = '{failed}';
                         UPDATE gateway_releases SET outcome = 'switched_back', error_code = 'hub.release_switched_back'
                            WHERE id = 5;
                         UPDATE gateway_release_automation SET revision = 4,
                            last_tick = json_set(last_tick, '$.result', 'failed'),
                            pause = '{{\"reason\":\"release_failed\",\"since\":\"{now}\",\"record\":5,\"release\":\"cccccccccccc\",
                               \"sha\":\"{TARGET}\",\"error_code\":\"hub.release_switched_back\",\"snapshot\":null}}';
                         INSERT INTO operations (id, node, kind, params, status, created_at)
                            VALUES ('{retry}', 'n1', 'gateway.release', '{{}}', 'running', '{now}');
                         INSERT INTO gateway_releases (operation_id, sha, trigger, previous, outcome, created_at, updated_at)
                            VALUES ('{retry}', '{RETRY}', 'deploy', '{PREVIOUS}', 'running', '{now}', '{now}');"
                    ),
                );
                assert_eq!(
                    rows(database, &format!("SELECT CAST(id AS TEXT) FROM gateway_releases WHERE operation_id = '{retry}'")),
                    ["6"]
                );

                launch(layouts, database, retry, RETRY);
                let plan = unsettled(layouts, RETRY).await.unwrap().unwrap();
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                prove(&plan, listener, database, None, async || Ok(()), async |_| Ok(ended(Outcome::Verified)))
                    .await
                    .unwrap();
                assert_eq!(rows(database, schema), former, "the upgrade is the start's");
                for _ in 0..2 {
                    app::migrate().await?;
                    assert!(unsettled(layouts, RETRY).await.unwrap().is_none());
                    for (id, operation, outcome) in [
                        (4, first, Outcome::Verified),
                        (5, failed, Outcome::SwitchedBack),
                        (6, retry, Outcome::Running),
                    ] {
                        let record = records::by_id(id).await?.unwrap();
                        assert_eq!((record.operation_id, record.outcome), (operation, outcome));
                    }
                    assert_eq!(
                        rows(database, "SELECT json_extract(pause, '$.reason') || ' ' || json_extract(pause, '$.record')
                                || ' ' || json_extract(last_tick, '$.result') FROM hub_release_automation"),
                        ["release_failed 5 failed"]
                    );
                    automation::state().await?;
                    assert_eq!(rows(database, "SELECT auto_merge || ' ' || maintenance FROM task_project_settings"), ["on on"]);
                }
                // The next release does not take an ID that was given out.
                records::finish(retry, &ended(Outcome::Verified), chrono::Utc::now()).await?;
                let (_, next) = records::admit(
                    "n1",
                    records::Admission {
                        commit: TARGET,
                        trigger: records::Trigger::Deploy,
                        previous: RETRY,
                        restore_from: None,
                    },
                )
                .await?;
                assert_eq!(next.id, 7);
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
        let rehearsals = || {
            fs::read_dir(dir.path())
                .unwrap()
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_str().unwrap().starts_with(REHEARSALS)
                })
                .count()
        };
        assert_eq!(rehearsals(), 0);
        // One that was stopped half way leaves its copy to the next start.
        fs::create_dir(dir.path().join(format!("{REHEARSALS}x"))).unwrap();
        forget_rehearsals(database).unwrap();
        assert_eq!(rehearsals(), 0);
        assert!(database.is_file());
    }

    /// An upgrade that would fail, or a broker out of reach, ends the attempt before `/health` ever answers.
    #[tokio::test]
    async fn a_hub_that_cannot_upgrade_never_answers_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join(backup::DATABASE);
        let layouts = &install::layouts(dir.path(), "orbit");
        let operation = Uuid::new_v4();
        hub(database)
            .scope(async || {
                app::migrate_to_former_names().await?;
                app::to_present_names().await?;
                write(
                    database,
                    &format!(
                        "INSERT INTO operations (id, node, kind, params, status, created_at)
                            VALUES ('{operation}', 'n1', 'gateway.release', '{{}}', 'running', 't');
                         INSERT INTO gateway_releases (operation_id, sha, trigger, previous, outcome, created_at, updated_at)
                            VALUES ('{operation}', '{TARGET}', 'deploy', '{PREVIOUS}', 'running', 't', 't');"
                    ),
                );
                launch(layouts, database, operation, TARGET);
                let plan = unsettled(layouts, TARGET).await.unwrap().unwrap();
                let attempt = async |broker: Result<()>| {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    prove(&plan, listener, database, None, async || broker, async |_| {
                        panic!("the helper must not see this Hub healthy")
                    })
                    .await
                    .unwrap_err()
                    .to_string()
                };
                assert_eq!(attempt(Err(anyhow::anyhow!("no broker"))).await, "no broker");
                write(database, "CREATE TABLE hub_fleet_rollout (id INTEGER)");
                assert_eq!(attempt(Ok(())).await, "rehearse the database upgrade");
                assert_eq!(rows(database, "SELECT outcome FROM gateway_releases"), ["running"]);
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
    }

    /// The helper renders the broker's config with this Hub's binary while the previous Hub still serves: making the
    /// missing Fleet Root CA must not upgrade its database.
    #[test]
    fn rendering_the_broker_config_does_not_upgrade_the_previous_hubs_database() {
        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join(backup::DATABASE);
        let app = hub(database);
        laravel::testing::__run(app.scope(async || {
            app::migrate_to_former_names().await.unwrap();
            app::to_present_names().await.unwrap();
            laravel::db::default_connection().unwrap().close().await;
        }));
        let schema = "SELECT ifnull(sql, name) FROM sqlite_schema ORDER BY name";
        let former = rows(database, schema);
        assert_eq!(rows(database, "SELECT certificate FROM fleet_ca"), [""; 0]);
        let root = crate::nats_config::testing::root_of(&hub(database), database).unwrap();
        assert_eq!(
            rows(database, "SELECT certificate FROM fleet_ca"),
            [root.certificate]
        );
        assert_eq!(rows(database, schema), former);
    }

    /// A release from before the present names is a target only with a backup it knows.
    #[test]
    fn an_earlier_binary_reads_only_a_backup_from_before_the_present_names() {
        let dir = tempfile::tempdir().unwrap();
        let [earlier, present] = ["earlier", "present"].map(|name| dir.path().join(name));
        // Across a block boundary, among other bytes.
        let mut bytes = vec![b'x'; 1024 * 1024 - 7];
        fs::write(&earlier, &bytes).unwrap();
        bytes.extend_from_slice(hub_names::MIGRATION.as_bytes());
        bytes.push(b'x');
        fs::write(&present, bytes).unwrap();
        let backup = |table: &str| {
            let source = dir.path().join(table);
            fs::create_dir(&source).unwrap();
            write(
                &source.join(backup::DATABASE),
                &format!("CREATE TABLE {table} (id INTEGER)"),
            );
            source
        };
        let (former, renamed) = (backup("gateway_releases"), backup("hub_releases"));
        for (binary, restore_from, reads) in [
            (&earlier, None, false),
            (&earlier, Some(&renamed), false),
            (&earlier, Some(&former), true),
            (&present, None, true),
            (&present, Some(&renamed), true),
            (&present, Some(&former), true),
        ] {
            assert_eq!(
                reads_database(binary, restore_from.map(|path| path.as_path())).unwrap(),
                reads,
                "{binary:?} {restore_from:?}"
            );
        }
        // The Hub itself holds the marker, as every one that runs the migration does.
        assert!(reads_database(&std::env::current_exe().unwrap(), None).unwrap());
    }
}
