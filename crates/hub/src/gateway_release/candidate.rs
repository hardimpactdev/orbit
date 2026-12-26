//! A Hub that a release has just started on a database the previous Hub still knows, before it is certain to stay.
//!
//! `2026_12_26_120000_hub_release_names` renames records that an earlier release cannot find under their new names, and
//! that release's own helper switches back to it when this Hub does not become healthy. So this Hub leaves the database
//! alone while the helper decides: it rehearses the upgrade on a copy, reaches the broker and answers `/health`.
//!
//! That verdict is provisional. This Hub then upgrades the database and starts in full, and only a start that ends and
//! serves confirms it. When the start fails, does not end, or this Hub stops before that, it undoes the upgrade, which
//! keeps every row written since, withdraws the verdict and has the helper put the previous Hub back. That Hub settles
//! the release as switched back, with its pause.

use std::fs::{self, File};
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use axum::{Json, Router, http::StatusCode, routing::get};
use orbit_hub_core::db::hub_names;
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use uuid::Uuid;

use super::install::{LAYOUTS, Layout};
use super::swap::{self, Plan, Upgrade};
use super::{Health, Outcome, ResultRecord, VERSION, backup};
use crate::{app, db};

/// The most a start may take after the upgrade. It retries the broker's presence seed for 20 s.
const START_DEADLINE: Duration = Duration::from_secs(90);

/// An upgrade that this Hub undoes unless its start confirms it.
#[derive(Debug)]
pub(crate) struct Provisional {
    plan: Plan,
    database: PathBuf,
}

/// Returns once the database may be upgraded: at once, unless a release that can still switch back started this Hub.
pub(crate) async fn stand_by(
    listen: &str,
    database: &Path,
    serving: Option<&orbit_hub_core::Serving>,
    broker: impl AsyncFnOnce() -> Result<()>,
) -> Result<Option<Provisional>> {
    forget_rehearsals(database)?;
    let Some(plan) = open_release(&LAYOUTS).await? else {
        return Ok(None);
    };
    let started = matches!(plan.upgrade()?, Some(Upgrade::Started { .. }));
    let candidate = Provisional {
        plan,
        database: database.to_owned(),
    };
    if started {
        let reason = "the upgraded Hub stopped before it had started".to_owned();
        return Err(candidate.give_way(reason, swap::recover).await);
    }
    if !candidate.waits(&std::env::current_exe()?, VERSION).await? {
        return Ok(None);
    }
    let plan = &candidate.plan;
    tracing::info!(operation = %plan.operation, "standing by until the helper has decided");
    let address = app::listen_address(listen)?;
    prove(
        plan,
        tokio::net::TcpListener::bind(address).await?,
        database,
        serving,
        broker,
        swap::dispatch,
    )
    .await?;
    candidate.begin().await?;
    Ok(Some(candidate))
}

/// Runs `start`, which begins with the upgrade. A provisional one is confirmed once this Hub serves, or undone.
pub(crate) async fn start(
    provisional: Option<Provisional>,
    start: impl Future<Output = laravel::Result<()>>,
) -> laravel::Result<()> {
    let Some(candidate) = provisional else {
        return start.await;
    };
    candidate
        .finish(start, swap::recover)
        .await
        .map_err(|err| laravel::Error::msg(format!("{err:#}")))
        .map(|candidate| {
            laravel::task::spawn(async move {
                if let Err(err) = candidate.confirm(swap::serves, swap::recover).await {
                    // Its database is the previous Hub's again, so this one must not go on.
                    tracing::error!(err = %format!("{err:#}"), "the release did not stay");
                    std::process::exit(1);
                }
            });
        })
}

/// Whether the database holds `table`.
async fn has_table(table: &'static str) -> Result<bool> {
    let found = async {
        db::sql("SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)")?
            .bind(table)
            .scalar::<bool>()
            .await
    };
    Ok(found.await.map_err(laravel_error)? == Some(true))
}

/// The plan of the release that is open in the journal, under either name.
async fn open_release(layouts: &[Layout; 2]) -> Result<Option<Plan>> {
    let query = if has_table("hub_releases").await? {
        "SELECT operation_id FROM hub_releases WHERE outcome IN ('queued', 'running')"
    } else if has_table("gateway_releases").await? {
        "SELECT operation_id FROM gateway_releases WHERE outcome IN ('queued', 'running')"
    } else {
        return Ok(None);
    };
    let open = async { db::sql(query)?.scalar::<String>().await };
    let Some(operation) = open.await.map_err(laravel_error)? else {
        return Ok(None);
    };
    swap::find_plan(
        layouts,
        operation.parse::<Uuid>().context("invalid open release")?,
    )
}

impl Provisional {
    /// Whether the previous Hub may still need the database as it is. A restore keeps the database it replaced and puts
    /// that back, so nothing waits for it.
    ///
    /// The installed binary says who this Hub is, not its build stamp: the helper switches back from a target with the
    /// wrong stamp, so that one must stop before it changes anything.
    async fn waits(&self, exe: &Path, version: &str) -> Result<bool> {
        if self.plan.restore_from.is_some() || has_table("hub_releases").await? {
            return Ok(false);
        }
        ensure!(
            self.plan.is_target(exe),
            "release {} is open and this binary is not its target; the database stays as it is",
            self.plan.operation
        );
        ensure!(
            self.plan.target == version,
            "the installed release {} reports version {version}; the database stays as it is",
            self.plan.target
        );
        Ok(true)
    }

    /// Records that the upgrade begins, and what undoing it needs. The previous Hub has stopped, so nothing is added.
    async fn begin(&self) -> Result<()> {
        let former_commands = hub_names::former_commands().await.map_err(laravel_error)?;
        self.plan
            .record_upgrade(&Upgrade::Started { former_commands })
    }

    async fn finish(
        self,
        start: impl Future<Output = laravel::Result<()>>,
        recover: impl AsyncFnOnce(&Plan) -> Result<ResultRecord>,
    ) -> Result<Self> {
        let reason = match tokio::time::timeout(START_DEADLINE, start).await {
            Ok(Ok(())) => return Ok(self),
            Ok(Err(err)) => format!("the upgraded Hub did not start: {err}"),
            Err(_) => format!(
                "the upgraded Hub did not start within {}s",
                START_DEADLINE.as_secs()
            ),
        };
        Err(self.give_way(reason, recover).await)
    }

    async fn confirm(
        self,
        serves: impl AsyncFnOnce(&Plan) -> Result<()>,
        recover: impl AsyncFnOnce(&Plan) -> Result<ResultRecord>,
    ) -> Result<()> {
        match serves(&self.plan).await {
            Ok(()) => self.plan.record_upgrade(&Upgrade::Confirmed),
            Err(err) => Err(self.give_way(format!("{err:#}"), recover).await),
        }
    }

    /// Gives the previous Hub its database back, then its place. Every step can be repeated: until the previous Hub
    /// serves, a restart of this one comes back here.
    async fn give_way(
        &self,
        reason: String,
        recover: impl AsyncFnOnce(&Plan) -> Result<ResultRecord>,
    ) -> anyhow::Error {
        tracing::error!(operation = %self.plan.operation, "{reason}; switching back");
        let given = async {
            let database = self.database.clone();
            let Some(Upgrade::Started { former_commands }) = self.plan.upgrade()? else {
                bail!("the journal does not hold the upgrade to undo");
            };
            tokio::task::spawn_blocking(move || undo_upgrade(&database, &former_commands))
                .await?
                .context("undo the database upgrade")?;
            self.plan.withdraw(reason.clone())?;
            recover(&self.plan)
                .await
                .context("put the previous Hub back")
        };
        match given.await {
            Ok(_) => anyhow::anyhow!("{reason}; the previous Hub serves"),
            Err(err) => err.context(reason),
        }
    }
}

/// Undoes every recorded migration after which an earlier release no longer finds its records. The next upgrade runs
/// them again.
fn undo_upgrade(database: &Path, former_commands: &[(i64, i64)]) -> Result<()> {
    let core: (&str, &[&str]) = (hub_names::MIGRATION, &hub_names::UNDO);
    let mut migrations = vec![core];
    for extension in crate::extensions::registry().iter() {
        migrations.extend(extension.undo_migrations());
    }
    migrations.sort_unstable_by_key(|(name, _)| std::cmp::Reverse(*name));
    let mut conn = backup::open_database(database)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (name, statements) in migrations {
        if tx.execute("DELETE FROM migrations WHERE migration = ?1", [name])? > 0 {
            for statement in statements {
                tx.execute_batch(statement)
                    .with_context(|| format!("undo {name}"))?;
            }
            if name == hub_names::MIGRATION {
                for range in former_commands {
                    tx.execute(hub_names::UNDO_COMMANDS, *range)?;
                }
            }
        }
    }
    tx.commit()?;
    Ok(())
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

/// Does to a copy of the database everything a start does to the database itself, and undoes the upgrade again.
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
            let former_commands = hub_names::former_commands().await?;
            app::migrate().await?;
            db::secrets::reencrypt().await?;
            if let Some(serving) = serving {
                crate::access::record_serving(serving).await?;
            }
            Ok(former_commands)
        }
        .await;
        laravel::db::default_connection()?.close().await;
        upgraded
    })
    .await;
    undo_upgrade(&copy, &upgraded.map_err(laravel_error)?)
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
        let layout = install::legacy(layouts);
        let root = &layout.root;
        fs::create_dir_all(swap::journal(root, operation)).unwrap();
        let plan = Plan {
            operation,
            root: root.clone(),
            previous_layout: Some(layout.clone()),
            target_layout: Some(layout.clone()),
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

    /// The installed binary of `commit`, where the previous Hub's plan expects it.
    fn binary(layouts: &[Layout; 2], commit: &str) -> PathBuf {
        let binary = install::binary(install::legacy(layouts), commit);
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, commit).unwrap();
        binary
    }

    /// What a Hub started from the installed `commit` finds, with that commit as its build stamp.
    async fn waiting(
        layouts: &[Layout; 2],
        database: &Path,
        commit: &str,
    ) -> Result<Option<Provisional>> {
        let Some(plan) = open_release(layouts).await? else {
            return Ok(None);
        };
        let candidate = Provisional {
            plan,
            database: database.to_owned(),
        };
        let waits = candidate.waits(&binary(layouts, commit), commit).await?;
        Ok(waits.then_some(candidate))
    }

    /// Every column, index and trigger, but the three tables nothing reads, which an undone upgrade does not bring back.
    fn schema(database: &Path) -> Vec<String> {
        rows(
            database,
            "SELECT m.name || '.' || p.name || ' ' || p.type || ' ' || p.\"notnull\" || ' ' || ifnull(p.dflt_value, '-')
                || ' ' || p.pk FROM sqlite_schema m, pragma_table_xinfo(m.name) p
             WHERE m.type = 'table' AND m.name NOT IN ('factory_pull_state', 'factory_main_repairs', 'factory_first_ci')
             UNION ALL
             SELECT type || ' ' || name || ' ' || ifnull(sql, '-') FROM sqlite_schema
             WHERE type IN ('index', 'trigger', 'view')
               AND tbl_name NOT IN ('factory_pull_state', 'factory_main_repairs', 'factory_first_ci')
             ORDER BY 1",
        )
    }

    /// A database as the previous Hub left it when its updater started this one for `operation`.
    async fn released(
        layouts: &[Layout; 2],
        database: &Path,
        operation: Uuid,
    ) -> laravel::Result<()> {
        app::migrate_to_former_names().await?;
        app::to_present_names().await?;
        write(
            database,
            &format!(
                "INSERT INTO nodes (name, host, created_at) VALUES ('n1', '10.0.0.1', '2026-12-26T10:00:00Z');
                 INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at) VALUES
                    (1, 'Shop', 'shop', 'SHP', 'generic', 'none', 't', 't'),
                    (2, 'Blog', 'blog', 'BLG', 'generic', 'none', 't', 't');
                 INSERT INTO task_project_settings VALUES (1, 'claude', 'codex', 't1');
                 INSERT INTO factory_project_settings VALUES (1, 'on', 'off'), (2, 'off', 'on');
                 INSERT INTO factory_ci_places (node, place, project_id, repository, runner)
                    VALUES ('n1', 1, 1, 'acme/shop', 'orbit-ci-1');
                 INSERT INTO tasks (id, project_id, number, title, brief, status, deploy_release_id, created_at, updated_at)
                    VALUES (11, 1, 1, 'Hub', 'b', 'completed', 'gateway_release:4', 't', 't');
                 INSERT INTO operations (id, node, kind, params, status, created_at)
                    VALUES ('{operation}', 'n1', 'gateway.release', '{{}}', 'running', '2026-12-26T10:00:00Z');
                 INSERT INTO gateway_releases (id, operation_id, sha, trigger, previous, outcome, created_at, updated_at)
                    VALUES (5, '{operation}', '{TARGET}', 'deploy', '{PREVIOUS}', 'running',
                        '2026-12-26T10:00:00Z', '2026-12-26T10:00:00Z');
                 INSERT INTO operation_idempotency_keys (caller, scope, key, fingerprint, operation_id, created_at)
                    VALUES ('10.44.0.5 t', 'gateway.release', 'k1', 'f', '{operation}', 't'),
                           ('gateway', 'gateway.release-automation.fleet-retry', 'k2', 'f', '{operation}', 't');
                 INSERT INTO activities
                    (id, request_id, command, method, path, status, operation_id, properties, created_at) VALUES
                    (1, 'r1', 'gateway:status', 'GET', '/p', 'succeeded', NULL, '{{}}', '2026-12-26T10:00:00Z'),
                    (2, 'r2', 'node:list', 'GET', '/p', 'succeeded', NULL, '{{}}', '2026-12-26T10:00:00Z'),
                    (3, 'r3', 'gateway:auto-release:pause', 'SYSTEM', '/p', 'succeeded', NULL, '{{}}', '2026-12-26T10:00:00Z'),
                    (4, 'r4', 'hub:status', 'GET', '/p', 'succeeded', NULL, '{{}}', '2026-12-26T10:00:00Z'),
                    (5, 'r5', 'gateway:auto-release:pause', 'SYSTEM', '/p', 'succeeded', NULL, '{{}}', '2026-12-26T10:00:00Z'),
                    (6, 'r6', 'hub:auto-release:deploy', 'SYSTEM', '/p', 'succeeded', '{operation}', '{{}}', '2026-12-26T10:00:00Z');
                 UPDATE gateway_fleet_rollout SET last_rolled_out_gateway_sha = '{PREVIOUS}';
                 UPDATE gateway_release_automation SET enabled = 1, revision = 3;"
            ),
        );
        launch(layouts, database, operation, TARGET);
        Ok(())
    }

    /// What the previous Hub reads of its fleet, automation, Projects, runners, tasks and keys.
    fn previous_reads(database: &Path) -> Vec<Vec<String>> {
        [
            "SELECT last_rolled_out_gateway_sha FROM gateway_fleet_rollout WHERE id = 1",
            "SELECT enabled || ' ' || revision FROM gateway_release_automation WHERE id = 1",
            "SELECT id || ' ' || operation_id || ' ' || sha || ' ' || outcome FROM gateway_releases ORDER BY id",
            "SELECT id || ' ' || kind || ' ' || status FROM operations ORDER BY id",
            "SELECT project_id || ' ' || auto_merge || ' ' || maintenance FROM factory_project_settings ORDER BY project_id",
            "SELECT project_id || ' ' || implementer_agent || ' ' || reviewer_agent || ' ' || updated_at
             FROM task_project_settings ORDER BY project_id",
            "SELECT runner FROM factory_ci_places ORDER BY place",
            "SELECT deploy_release_id FROM tasks ORDER BY id",
            "SELECT caller || ' ' || scope || ' ' || key FROM operation_idempotency_keys ORDER BY key",
            "SELECT id || ' ' || command || ' ' || ifnull(operation_id, '-') FROM activities ORDER BY id",
        ]
        .map(|query| rows(database, query))
        .into()
    }

    /// The previous Hub's helper, as it leaves the journal when it is asked to recover.
    fn put_back(plan: &Plan) -> ResultRecord {
        let journal = swap::journal(&plan.root, plan.operation);
        assert!(
            !journal.join("result.json").exists(),
            "the verdict is withdrawn first"
        );
        let boot = fs::read_to_string(journal.join("boot.json")).unwrap();
        assert!(boot.contains("refused"), "{boot}");
        ended(Outcome::SwitchedBack)
    }

    fn verified(plan: &Plan) {
        install::write_json(
            &swap::journal(&plan.root, plan.operation).join("result.json"),
            &ended(Outcome::Verified),
        )
        .unwrap();
    }

    /// A NATS server that answers the `JetStream` account query and has no one to answer any other request, as a broker
    /// that fails between the two.
    async fn broker_with_an_account_only() -> String {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

        const ACCOUNT: &str = r#"{"type":"io.nats.jetstream.api.v1.account_info_response","memory":0,"storage":0,
            "reserved_memory":0,"reserved_storage":0,"streams":0,"consumers":0,"limits":{"max_memory":-1,"max_storage":-1,
            "max_streams":-1,"max_consumers":-1,"max_bytes_required":false,"max_ack_pending":-1,
            "memory_max_stream_bytes":-1,"storage_max_stream_bytes":-1},"api":{"total":0,"errors":0}}"#;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let info = "INFO {\"server_id\":\"t\",\"version\":\"2.11.0\",\"max_payload\":1048576,\"proto\":1,\
                                \"headers\":true,\"jetstream\":true}\r\n";
                    stream.write_all(info.as_bytes()).await.unwrap();
                    let mut inbox = String::new();
                    let mut line = String::new();
                    while stream.read_line(&mut line).await.is_ok_and(|read| read > 0) {
                        let words: Vec<String> =
                            line.split_whitespace().map(str::to_owned).collect();
                        line.clear();
                        match words.first().map(String::as_str) {
                            Some("PING") => stream.write_all(b"PONG\r\n").await.unwrap(),
                            Some("SUB") if words[1].starts_with("_INBOX") => {
                                inbox.clone_from(&words[2])
                            }
                            Some("PUB" | "HPUB") => {
                                let size: usize = words.last().unwrap().parse().unwrap();
                                let mut payload = vec![0; size + 2];
                                stream.read_exact(&mut payload).await.unwrap();
                                let Some(reply) =
                                    words.get(2).filter(|reply| reply.starts_with("_INBOX"))
                                else {
                                    continue;
                                };
                                let answer = if words[1] == "$JS.API.INFO" {
                                    format!(
                                        "MSG {reply} {inbox} {}\r\n{ACCOUNT}\r\n",
                                        ACCOUNT.len()
                                    )
                                } else {
                                    format!(
                                        "HMSG {reply} {inbox} 16 16\r\nNATS/1.0 503\r\n\r\n\r\n"
                                    )
                                };
                                stream.write_all(answer.as_bytes()).await.unwrap();
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
        format!("nats://{address}")
    }

    /// The helper verified the release on the strength of the account query, and then the presence seed of the full start
    /// fails. The previous Hub gets back the schema it knows with every row, also those written since the upgrade, and a
    /// withdrawn verdict to settle. The release after that upgrades the same database.
    #[tokio::test]
    async fn a_start_that_fails_after_the_verdict_gives_the_previous_hub_its_database_back() {
        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join(backup::DATABASE);
        let layouts = &install::layouts(dir.path(), "orbit");
        let operation = Uuid::new_v4();
        hub(database)
            .scope(async || {
                released(layouts, database, operation).await?;
                let (former, reads) = (schema(database), previous_reads(database));
                let mut state = crate::AppState::offline().await;
                state.nats = async_nats::connect(broker_with_an_account_only().await).await.unwrap();

                let candidate = waiting(layouts, database, TARGET).await.unwrap().unwrap();
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let account = async || {
                    async_nats::jetstream::new(state.nats.clone()).query_account().await?;
                    Ok(())
                };
                prove(&candidate.plan, listener, database, None, account, async |plan| {
                    verified(plan);
                    Ok(ended(Outcome::Verified))
                })
                .await
                .unwrap();
                candidate.begin().await.unwrap();
                let journal = swap::journal(&candidate.plan.root, operation);

                let failed = candidate
                    .finish(
                        async {
                            app::migrate().await?;
                            // What the Hub writes between the upgrade and the failure stays.
                            write(
                                database,
                                "UPDATE task_project_settings SET maintenance = 'on' WHERE project_id = 1;
                                 INSERT INTO nodes (name, host, created_at) VALUES ('n2', '10.0.0.2', 't');
                                 INSERT INTO activities (id, request_id, command, method, path, status, properties, created_at)
                                    VALUES (7, 'r7', 'hub:release:show', 'GET', '/p', 'succeeded', '{}', 't');",
                            );
                            crate::presence::start(&state)
                                .await
                                .map_err(|err| laravel::Error::msg(format!("NATS KV: {err:#}")))
                        },
                        async |plan| {
                            assert_eq!(schema(database), former, "the database first");
                            Ok(put_back(plan))
                        },
                    )
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(failed.contains("did not start: NATS KV"), "{failed}");
                assert!(failed.ends_with("the previous Hub serves"), "{failed}");
                assert!(fs::read_to_string(journal.join("boot.json")).unwrap().contains("NATS KV"));

                let mut kept = reads;
                kept[4][0] = "1 on on".into();
                kept[9].push("7 hub:release:show -".into());
                assert_eq!(previous_reads(database), kept);
                // The previous Hub finds the deployment it admitted by its command, as its command filter does.
                let deploys = db::activities::list(
                    &db::activities::Filter {
                        command: Some("hub:auto-release:deploy"),
                        ..Default::default()
                    },
                    10,
                )
                .await?;
                let found: Vec<_> = deploys.iter().map(|row| (row.id, row.operation_id.clone())).collect();
                assert_eq!(found, [(6, Some(operation.to_string()))]);
                assert_eq!(rows(database, "SELECT name FROM nodes ORDER BY name"), ["n1", "n2"]);
                let foreign = rows(database, "SELECT \"table\" FROM pragma_foreign_key_check");
                assert!(foreign.is_empty(), "{foreign:?}");

                // The next release's Hub upgrades it again, with nothing lost on the way.
                app::migrate().await?;
                assert!(rows(database, "SELECT command FROM activities WHERE command GLOB 'gateway:*'").is_empty());
                assert_eq!(rows(database, "SELECT id || ' ' || operation_id FROM hub_releases"), [format!("5 {operation}")]);
                assert_eq!(
                    rows(database, "SELECT project_id || ' ' || ifnull(implementer_agent, '-') || ' ' || auto_merge
                            || ' ' || maintenance FROM task_project_settings ORDER BY project_id"),
                    ["1 claude on on", "2 - off on"]
                );
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
    }

    /// A Hub that died before its start was confirmed, or that starts and does not serve, gives way too; one that serves
    /// is confirmed, and later starts leave the database alone.
    #[tokio::test]
    async fn only_a_hub_that_serves_confirms_the_upgrade() {
        let dir = tempfile::tempdir().unwrap();
        for case in ["stopped", "unhealthy", "healthy"] {
            let dir = dir.path().join(case);
            fs::create_dir(&dir).unwrap();
            let database = &dir.join(backup::DATABASE);
            let layouts = &install::layouts(&dir, "orbit");
            let operation = Uuid::new_v4();
            hub(database)
                .scope(async || {
                    released(layouts, database, operation).await?;
                    let (former, reads) = (schema(database), previous_reads(database));
                    let candidate = waiting(layouts, database, TARGET).await.unwrap().unwrap();
                    verified(&candidate.plan);
                    candidate.begin().await.unwrap();
                    let candidate = candidate
                        .finish(app::migrate(), async |_| panic!("the start ended"))
                        .await
                        .unwrap();
                    let recover = async |plan: &Plan| Ok(put_back(plan));
                    match case {
                        "stopped" => {
                            // The next start finds the journal as the one before left it, and so does one after that.
                            drop(candidate);
                            for _ in 0..2 {
                                let plan = open_release(layouts).await.unwrap().unwrap();
                                assert!(matches!(
                                    plan.upgrade().unwrap(),
                                    Some(Upgrade::Started { .. })
                                ));
                                let next = Provisional {
                                    plan,
                                    database: database.clone(),
                                };
                                next.give_way("stopped".into(), recover).await;
                            }
                        }
                        "unhealthy" => {
                            candidate
                                .confirm(async |_| bail!("no /health"), recover)
                                .await
                                .unwrap_err();
                        }
                        _ => {
                            candidate
                                .confirm(async |_| Ok(()), async |_| panic!("it serves"))
                                .await
                                .unwrap();
                            let plan = open_release(layouts).await.unwrap().unwrap();
                            assert_eq!(plan.upgrade().unwrap(), Some(Upgrade::Confirmed));
                            assert!(waiting(layouts, database, TARGET).await.unwrap().is_none());
                            assert!(has_table("hub_releases").await.unwrap());
                            return Ok(());
                        }
                    }
                    assert_eq!(schema(database), former);
                    assert_eq!(previous_reads(database), reads);
                    Ok::<_, laravel::Error>(())
                })
                .await
                .unwrap();
        }
    }

    /// The helper switches back from a target whose build stamp is not the commit it was installed as. That target must
    /// find out before it upgrades the database, and so must any other binary while the release is open.
    #[tokio::test]
    async fn a_target_with_another_build_stamp_leaves_the_database_alone() {
        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join(backup::DATABASE);
        let layouts = &install::layouts(dir.path(), "orbit");
        let operation = Uuid::new_v4();
        hub(database)
            .scope(async || {
                released(layouts, database, operation).await?;
                let (former, reads) = (schema(database), previous_reads(database));
                let candidate = Provisional {
                    plan: open_release(layouts).await.unwrap().unwrap(),
                    database: database.clone(),
                };
                let target = binary(layouts, TARGET);
                let refused = candidate
                    .waits(&target, env!("CARGO_PKG_VERSION"))
                    .await
                    .unwrap_err();
                assert!(refused.to_string().contains("reports version"), "{refused}");
                let refused = candidate
                    .waits(&binary(layouts, RETRY), TARGET)
                    .await
                    .unwrap_err();
                assert!(
                    refused.to_string().contains("is not its target"),
                    "{refused}"
                );
                assert!(candidate.waits(&target, TARGET).await.unwrap());
                assert_eq!(schema(database), former);
                assert_eq!(previous_reads(database), reads);
                assert_eq!(candidate.plan.upgrade().unwrap(), None);
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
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
                assert!(waiting(layouts, database, TARGET).await.unwrap().is_none(), "no open release");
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
                let plan = waiting(layouts, database, TARGET).await.unwrap().unwrap().plan;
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
                let plan = waiting(layouts, database, RETRY).await.unwrap().unwrap().plan;
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                prove(&plan, listener, database, None, async || Ok(()), async |_| Ok(ended(Outcome::Verified)))
                    .await
                    .unwrap();
                assert_eq!(rows(database, schema), former, "the upgrade is the start's");
                for _ in 0..2 {
                    app::migrate().await?;
                    assert!(waiting(layouts, database, RETRY).await.unwrap().is_none());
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
                let plan = waiting(layouts, database, TARGET).await.unwrap().unwrap().plan;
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
