//! A Hub that a release has just started on a database the previous Hub still knows, before it is certain to stay.
//!
//! `2026_12_29_000000_node_wire_names` lets the nodes move to identities that an earlier release refuses, as
//! `2026_12_28_990000_node_ids`, `2026_12_27_130000_scaleset_macos_agent_slot` and
//! `2027_01_01_960000_rebuild_project_observations` changed how what one reads is recorded, and that release's own helper
//! switches back to it when this Hub does not become healthy. So this Hub leaves the database alone while the helper
//! decides: it rehearses the upgrade on a copy, reaches the broker and answers `/health`.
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
use orbit_ext_tasks::project_observations;
use orbit_hub_core::{
    app::agent_slot_migration::RENAMES,
    db::{hub_names, node_ids, node_wire},
};
use uuid::Uuid;

use super::install::{LAYOUT, Layout};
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
    let Some(plan) = open_release(&LAYOUT).await? else {
        return Ok(None);
    };
    let started = plan.upgrade()? == Some(Upgrade::Started);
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

/// Runs `start`, which begins with the upgrade. A provisional one is confirmed once this Hub serves, which `stays` hears of, or undone.
pub(crate) async fn start(
    provisional: Option<Provisional>,
    start: impl Future<Output = laravel::Result<()>>,
    stays: impl FnOnce() + Send + 'static,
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
                if let Err(err) = candidate.confirm(swap::serves, swap::recover, stays).await {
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

/// The migrations after which an earlier release does not read the live database any more. One without the first cannot use a
/// backup either.
const PRESENT: [&str; 2] = [hub_names::MIGRATION, project_observations::MIGRATION];

/// Whether this database records what this Hub reads as this Hub does.
async fn is_upgraded() -> Result<bool> {
    let found = async {
        db::sql("SELECT count(*) = 2 FROM migrations WHERE migration IN (?1, ?2)")?
            .bind(PRESENT[0])
            .bind(PRESENT[1])
            .scalar::<bool>()
            .await
    };
    Ok(found.await.map_err(laravel_error)? == Some(true))
}

/// The plan of the release that is open in the journal.
async fn open_release(layout: &Layout) -> Result<Option<Plan>> {
    if !has_table("hub_releases").await? {
        return Ok(None);
    }
    let query = "SELECT operation_id FROM hub_releases WHERE outcome IN ('queued', 'running')";
    let open = async { db::sql(query)?.scalar::<String>().await };
    let Some(operation) = open.await.map_err(laravel_error)? else {
        return Ok(None);
    };
    swap::find_plan(
        layout,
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
        if self.plan.restore_from.is_some() || is_upgraded().await? {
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

    /// Records that the upgrade begins, and what the previous Hub migrated itself.
    async fn begin(&self) -> Result<()> {
        let previous = last_batch().await.map_err(laravel_error)?;
        self.plan.record_previous_batch(previous)?;
        self.plan.record_upgrade(&Upgrade::Started)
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
        stays: impl FnOnce(),
    ) -> Result<()> {
        match serves(&self.plan).await {
            Ok(()) => {
                self.plan.record_upgrade(&Upgrade::Confirmed)?;
                stays();
                Ok(())
            }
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
            undo_upgrade(&self.database, self.plan.previous_batch()?)
                .await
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

/// The batch of the newest migration in the database, which an upgrade of it comes after.
async fn last_batch() -> laravel::Result<i64> {
    let last = db::sql("SELECT max(batch) FROM migrations")?;
    Ok(last.scalar::<Option<i64>>().await?.flatten().unwrap_or(0))
}

/// Puts back what the previous Hub reads and keeps every row. What that Hub migrated itself, up to the batch `previous`, stays. The
/// next upgrade runs the other migrations again.
async fn undo_upgrade(database: &Path, previous: i64) -> Result<()> {
    const UNDO: &str = "undo";
    laravel::db::manager().add_connection(
        UNDO,
        app::sqlite(database.to_str().context("invalid database path")?),
    );
    laravel::db::using_connection(UNDO, async {
        let connection = laravel::db::default_connection()?;
        let undone = connection
            .schema()
            .without_foreign_key_constraints(async |tx| undo_migrations(tx, previous).await)
            .await;
        connection.close().await;
        undone
    })
    .await
    .map_err(laravel_error)
}

async fn undo_migrations(
    tx: &mut laravel::db::Transaction<'_>,
    previous: i64,
) -> laravel::Result<()> {
    // The newest first. An upgrade that was cut off did only some of them.
    for migration in [
        project_observations::MIGRATION,
        hub_names::MIGRATION,
        node_ids::upgrade::MIGRATION,
        hub_names::AGENT_SLOT,
    ] {
        let upgraded = tx
            .query("DELETE FROM migrations WHERE migration = ?1 AND batch > ?2")
            .bind(migration)
            .bind(previous)
            .update()
            .await?;
        if upgraded == 0 {
            continue;
        }
        match migration {
            project_observations::MIGRATION => project_observations::undo(tx).await?,
            hub_names::MIGRATION => node_wire::undo(tx).await?,
            node_ids::upgrade::MIGRATION => node_ids::upgrade::undo(tx).await?,
            _ => {
                for (_, undo) in RENAMES.iter().rev() {
                    tx.query(*undo).statement().await?;
                }
            }
        }
    }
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
            let previous = last_batch().await?;
            app::migrate().await?;
            db::secrets::reencrypt().await?;
            if let Some(serving) = serving {
                crate::access::record_serving(serving).await?;
            }
            Ok(previous)
        }
        .await;
        laravel::db::default_connection()?.close().await;
        upgraded
    })
    .await;
    undo_upgrade(&copy, upgraded.map_err(laravel_error)?).await
}

/// Whether the Hub `binary` can read the database it would serve from: the one this Hub serves from, or with `restore` the backup
/// that it left itself. A release from before the [`PRESENT`] records does not read the first. One from before their names reads no
/// backup either, as a restore copies the live fleet rollout into it. A binary holds the names of its migrations.
pub(super) fn reads_database(binary: &Path, restore: bool) -> Result<bool> {
    let needed = if restore { &PRESENT[..1] } else { &PRESENT[..] };
    for migration in needed {
        if !contains(binary, migration.as_bytes())? {
            return Ok(false);
        }
    }
    Ok(true)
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
    use std::collections::BTreeSet;
    use std::sync::LazyLock;

    use laravel::config::Env;

    use rusqlite::Connection;

    use super::*;
    use crate::hub_release::{install, records};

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
    fn launch(layout: &Layout, database: &Path, operation: Uuid, target: &str) {
        let root = &layout.root;
        fs::create_dir_all(swap::journal(root, operation)).unwrap();
        let plan = Plan {
            operation,
            root: root.clone(),
            previous_layout: layout.clone(),
            target_layout: layout.clone(),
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
    fn binary(layout: &Layout, commit: &str) -> PathBuf {
        let binary = install::binary(layout, commit);
        fs::create_dir_all(binary.parent().unwrap()).unwrap();
        fs::write(&binary, commit).unwrap();
        binary
    }

    /// What a Hub started from the installed `commit` finds, with that commit as its build stamp.
    async fn waiting(
        layout: &Layout,
        database: &Path,
        commit: &str,
    ) -> Result<Option<Provisional>> {
        let Some(plan) = open_release(layout).await? else {
            return Ok(None);
        };
        let candidate = Provisional {
            plan,
            database: database.to_owned(),
        };
        let waits = candidate.waits(&binary(layout, commit), commit).await?;
        Ok(waits.then_some(candidate))
    }

    /// Every column, index and trigger.
    fn schema(database: &Path) -> Vec<String> {
        rows(
            database,
            "SELECT m.name || '.' || p.name || ' ' || p.type || ' ' || p.\"notnull\" || ' ' || ifnull(p.dflt_value, '-')
                || ' ' || p.pk FROM sqlite_schema m, pragma_table_xinfo(m.name) p WHERE m.type = 'table'
             UNION ALL
             SELECT type || ' ' || name || ' ' || ifnull(sql, '-') FROM sqlite_schema
             WHERE type IN ('index', 'trigger', 'view')
             ORDER BY 1",
        )
    }

    /// What a line of [`schema`] is about: a column with its table, or an index, trigger or view.
    fn subject(line: &str) -> String {
        let column = line.split(' ').next().unwrap().contains('.');
        let words = if column { 1 } else { 2 };
        line.split(' ').take(words).collect::<Vec<_>>().join(" ")
    }

    /// The subjects that the upgrade only adds on top of the identities, read from the schemas with and without the
    /// migrations that do. The rebuilt observations are no addition: the way back takes all of them away.
    fn added() -> &'static BTreeSet<String> {
        static ADDED: LazyLock<BTreeSet<String>> = LazyLock::new(|| {
            let subjects = |left_out: Vec<&'static str>| {
                // The tests are inside a runtime already.
                let made = std::thread::spawn(move || {
                    let dir = tempfile::tempdir().unwrap();
                    let database = dir.path().join(backup::DATABASE);
                    laravel::testing::__run(hub(&database).scope(async || {
                        app::leave_out(&left_out).await.unwrap();
                        app::migrate().await.unwrap();
                        laravel::db::default_connection().unwrap().close().await;
                    }));
                    schema(&database)
                });
                let made = made.join().unwrap();
                made.iter()
                    .map(|line| subject(line))
                    .collect::<BTreeSet<_>>()
            };
            let without = subjects(app::built_on_identities());
            &subjects(vec![project_observations::MIGRATION]) - &without
        });
        &ADDED
    }

    /// [`schema`] after a switch back, without what the upgrade only [`added`] on top of the identities: the previous Hub
    /// ignores that, such as the transports of the orders and what strict access needs, and the next upgrade still finds it.
    fn returned(database: &Path) -> Vec<String> {
        let (kept, known): (Vec<_>, Vec<_>) = schema(database)
            .into_iter()
            .partition(|line| added().contains(&subject(line)));
        let kept: BTreeSet<_> = kept.iter().map(|line| subject(line)).collect();
        assert_eq!(&kept, added(), "the way back leaves all of it");
        for subject in [
            "order_transports.order_id",
            "order_transports.receipt",
            "operations.orders_pinned",
            "firewall_held_paths.node",
            "nodes.firewall_access",
            "websocket_app_targets.listener_node",
        ] {
            assert!(kept.contains(subject), "{subject}");
        }
        known
    }

    /// A database as the previous Hub left it when its updater started this one for `operation`, with a finished rollout
    /// and a quarantined macOS assignment.
    async fn released(layout: &Layout, database: &Path, operation: Uuid) -> laravel::Result<()> {
        app::migrate_without(&[hub_names::AGENT_SLOT]).await?;
        app::to_present_names().await?;
        write(
            database,
            &format!(
                "INSERT INTO nodes (name, host, created_at) VALUES ('n1', '10.0.0.1', '2026-12-26T10:00:00Z');
                 INSERT INTO operations (id, node, kind, params, status, created_at) VALUES
                    ('{operation}', 'n1', 'hub.release', '{{\"trigger\":\"auto\"}}', 'running', '2026-12-26T10:00:00Z'),
                    ('mac', 'n1', 'ci.scaleset_macos_native', '{{}}', 'failed', '2026-12-26T09:00:00Z');
                 INSERT INTO hub_releases (id, operation_id, sha, trigger, previous, outcome, created_at, updated_at)
                    VALUES (5, '{operation}', '{TARGET}', 'deploy', '{PREVIOUS}', 'running',
                        '2026-12-26T10:00:00Z', '2026-12-26T10:00:00Z');
                 UPDATE hub_fleet_rollout SET last_rolled_out_hub_sha = '{PREVIOUS}',
                    latest = '{{\"status\":\"succeeded\",\"gateway_sha\":\"{PREVIOUS}\",\"nodes\":[\"n1\"]}}';
                 UPDATE hub_release_automation SET enabled = 1, revision = 3;
                 INSERT INTO ci_scaleset_macos_assignments (operation_id, run_id, node, host_slot, organization,
                    organization_id, installation_id, repository, repository_id, scale_set_name, runner_group_id,
                    workflow_path, git_ref, head_sha, workflow_run_id, run_attempt, job_name, job_id, technician_slot,
                    phase, created_at, updated_at)
                    VALUES ('mac', 'run', 'n1', 0, 'acme', 1, 2, 'acme/app', 3, 'set', 1, 'ci.yml', 'refs/heads/main',
                        'sha', 4, 1, 'job', 5, 'slot-0', 'quarantined', 't', 't');
                 INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
                    VALUES (1, 'App', 'app', 'APP', 'generic', 'none', 't', 't');
                 INSERT INTO task_project_observations VALUES (1, 'acme/app', 'main', 'sha',
                    '{{\"packages\":[{{\"ecosystem\":\"npm\",\"name\":\"a\",\"version\":\"1.0.0\"}},{{\"ecosystem\":\"npm\",\"name\":\"a\",\"version\":\"2.0.0\"}}]}}',
                    '[{{\"ecosystem\":\"npm\",\"name\":\"a\",\"version\":\"2.0.0\",\"latest\":\"2.1.0\"}}]',
                    '[{{\"ecosystem\":\"npm\",\"name\":\"a\",\"version\":\"1.0.0\",\"id\":\"GHSA-1\"}}]');"
            ),
        );
        launch(layout, database, operation, TARGET);
        Ok(())
    }

    /// What the previous Hub reads of its fleet rollout, automation, releases, macOS assignments and Project observations.
    fn previous_reads(database: &Path) -> Vec<Vec<String>> {
        [
            "SELECT latest ->> '$.gateway_sha' || ' ' || (latest ->> '$.status') || ' ' || last_rolled_out_hub_sha
             FROM hub_fleet_rollout WHERE id = 1",
            "SELECT host_slot || ' ' || technician_slot || ' ' || phase FROM ci_scaleset_macos_assignments",
            "SELECT enabled || ' ' || revision FROM hub_release_automation WHERE id = 1",
            "SELECT id || ' ' || operation_id || ' ' || sha || ' ' || outcome FROM hub_releases ORDER BY id",
            "SELECT repository || branch || commit_sha || inventory || pending_updates || pending_advisories
             FROM task_project_observations",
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
        let layout = &install::layout(dir.path(), "orbit");
        let operation = Uuid::new_v4();
        hub(database)
            .scope(async || {
                released(layout, database, operation).await?;
                let (former, reads) = (schema(database), previous_reads(database));
                let mut state = crate::AppState::offline().await;
                state.nats = async_nats::connect(broker_with_an_account_only().await).await.unwrap();

                let candidate = waiting(layout, database, TARGET).await.unwrap().unwrap();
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
                                "UPDATE ci_scaleset_macos_assignments SET agent_slot = 'slot-1';
                                 UPDATE hub_fleet_rollout SET latest = json_set(latest, '$.status', 'busy');
                                 INSERT INTO nodes (id, name, host, created_at)
                                    VALUES ('00000000-0000-4000-8000-000000000002', 'n2', '10.0.0.2', 't');",
                            );
                            crate::presence::start(&state)
                                .await
                                .map_err(|err| laravel::Error::msg(format!("NATS KV: {err:#}")))
                        },
                        async |plan| {
                            assert_eq!(returned(database), former, "the database first");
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
                kept[0][0] = format!("{PREVIOUS} busy {PREVIOUS}");
                kept[1][0] = "0 slot-1 quarantined".into();
                assert_eq!(previous_reads(database), kept);
                assert_eq!(rows(database, "SELECT name FROM nodes ORDER BY name"), ["n1", "n2"]);
                let foreign = rows(database, "SELECT \"table\" FROM pragma_foreign_key_check");
                assert!(foreign.is_empty(), "{foreign:?}");

                // The next release's Hub upgrades it again, with nothing lost on the way.
                app::migrate().await?;
                assert_eq!(
                    rows(database, "SELECT latest ->> '$.hub_sha' || ' ' || (latest ->> '$.status') FROM hub_fleet_rollout"),
                    [format!("{PREVIOUS} busy")]
                );
                assert_eq!(rows(database, "SELECT agent_slot FROM ci_scaleset_macos_assignments"), ["slot-1"]);
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
    }

    /// The release before the observations were rebuilt has every earlier record already. A start that fails gives it those
    /// back, with the identities of the nodes as they are.
    #[tokio::test]
    async fn a_start_that_fails_undoes_only_what_it_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join(backup::DATABASE);
        let layout = &install::layout(dir.path(), "orbit");
        let operation = Uuid::new_v4();
        hub(database)
            .scope(async || {
                app::leave_out(&[project_observations::MIGRATION]).await?;
                app::migrate().await?;
                app::to_present_names().await?;
                let node = "00000000-0000-4000-8000-000000000001";
                write(
                    database,
                    &format!(
                        r#"INSERT INTO nodes (id, name, host, created_at) VALUES ('{node}', 'n1', '10.0.0.1', 't');
                         INSERT INTO operations (id, node, kind, params, status, created_at)
                            VALUES ('{operation}', '{node}', 'hub.release', '{{}}', 'running', 't');
                         INSERT INTO hub_releases (id, operation_id, sha, trigger, previous, outcome, created_at, updated_at)
                            VALUES (5, '{operation}', '{TARGET}', 'deploy', '{PREVIOUS}', 'running', 't', 't');
                         INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
                            VALUES (1, 'App', 'app', 'APP', 'generic', 'none', 't', 't');
                         INSERT INTO task_project_observations VALUES (1, 'acme/app', 'main', 'sha',
                            '{{"lockfiles":[],"packages":[{{"ecosystem":"npm","name":"a","version":"1.0.0"}},{{"ecosystem":"npm","name":"a","version":"2.0.0"}}]}}',
                            '[{{"ecosystem":"npm","name":"a","version":"2.0.0","latest":"2.1.0"}}]',
                            '[{{"ecosystem":"npm","name":"a","version":"1.0.0","id":"GHSA-1"}}]', '{{"npm":"revision"}}');"#
                    ),
                );
                launch(layout, database, operation, TARGET);
                let reads = || {
                    [
                        "SELECT migration || ' ' || batch FROM migrations ORDER BY migration",
                        "SELECT id || name || ifnull(legacy_wire_name, '-') FROM nodes WHERE name = 'n1'",
                        "SELECT node FROM operations",
                        "SELECT repository || commit_sha || inventory || pending_updates || pending_advisories || evidence
                         FROM task_project_observations",
                    ]
                    .map(|query| rows(database, query))
                };
                let former = (schema(database), reads());
                let recover = async |plan: &Plan| {
                    assert_eq!((schema(database), reads()), former, "the database first");
                    Ok(put_back(plan))
                };

                let candidate = waiting(layout, database, TARGET).await.unwrap();
                let candidate = candidate.expect("the previous Hub may still need the database");
                rehearse(database, None).await.unwrap();
                verified(&candidate.plan);
                candidate.begin().await.unwrap();
                // It stops before it has upgraded anything, and the next one after it has.
                let interrupted = Provisional { plan: open_release(layout).await.unwrap().unwrap(), database: database.clone() };
                interrupted.give_way("stopped".into(), recover).await;
                assert_eq!((schema(database), reads()), former);
                verified(&candidate.plan);
                let start = async {
                    app::migrate().await?;
                    assert_ne!(schema(database), former.0);
                    Err(laravel::Error::msg("no broker"))
                };
                let failed = candidate.finish(start, recover).await.unwrap_err();
                assert!(failed.to_string().contains("no broker"), "{failed:#}");
                assert_eq!((schema(database), reads()), former);

                // The release after that upgrades the same database.
                app::migrate().await?;
                assert!(is_upgraded().await.unwrap());
                assert_eq!(
                    rows(database, "SELECT pending_updates || pending_advisories || evidence FROM task_project_observations"),
                    [r#"[{"package_index":1,"latest":"2.1.0"}][{"package_index":0,"id":"GHSA-1"}]{"npm":"revision"}"#]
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
            let layout = &install::layout(&dir, "orbit");
            let operation = Uuid::new_v4();
            hub(database)
                .scope(async || {
                    released(layout, database, operation).await?;
                    let (former, reads) = (schema(database), previous_reads(database));
                    let candidate = waiting(layout, database, TARGET).await.unwrap().unwrap();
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
                                let plan = open_release(layout).await.unwrap().unwrap();
                                assert_eq!(plan.upgrade().unwrap(), Some(Upgrade::Started));
                                let next = Provisional {
                                    plan,
                                    database: database.clone(),
                                };
                                next.give_way("stopped".into(), recover).await;
                            }
                        }
                        "unhealthy" => {
                            candidate
                                .confirm(
                                    async |_| bail!("no /health"),
                                    recover,
                                    || panic!("it gives way"),
                                )
                                .await
                                .unwrap_err();
                        }
                        _ => {
                            let journal = swap::journal(&candidate.plan.root, operation);
                            let upgrade =
                                || fs::read_to_string(journal.join("target-upgrade.json"));
                            let mut told = None;
                            candidate
                                .confirm(
                                    async |_| Ok(()),
                                    async |_| panic!("it serves"),
                                    || {
                                        told = Some(upgrade());
                                    },
                                )
                                .await
                                .unwrap();
                            let told = told.expect("the Hub hears that it stays").unwrap();
                            assert_eq!(told, upgrade().unwrap(), "once that is recorded");
                            let plan = open_release(layout).await.unwrap().unwrap();
                            assert_eq!(plan.upgrade().unwrap(), Some(Upgrade::Confirmed));
                            assert!(waiting(layout, database, TARGET).await.unwrap().is_none());
                            assert!(is_upgraded().await.unwrap());
                            return Ok(());
                        }
                    }
                    assert_eq!(returned(database), former);
                    assert_eq!(previous_reads(database), reads);
                    Ok::<_, laravel::Error>(())
                })
                .await
                .unwrap();
        }
    }

    /// The Hub before stored an archive and a dump for a node and has not sent their orders yet. The next one starts in full on the same
    /// broker and disk, meets the node's agent under its name and as its identity, and then does not serve. The Hub that comes back
    /// finds both where it looks, whole, and an agent that is still itself. The release after that stays: the agent moves, reads both as
    /// its identity, and nothing is left under its name.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_switch_back_finds_what_was_stored_for_the_nodes() {
        use orbit_hub_core::bulk::Kind;
        use orbit_hub_core::objects::{self, Place, artifacts::Store};
        use orbit_hub_core::{db::node_wire, nats_auth, node_wire as moves};
        use orbit_proto::{identity, object, subject};
        use tokio::io::AsyncReadExt as _;

        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join(backup::DATABASE);
        let layout = &install::layout(dir.path(), "orbit");
        let live = nats_auth::tests::Live::boot().await;
        let key = nkeys::KeyPair::new_user();
        let archive: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let js = async_nats::jetstream::new(live.hub.clone());
        let as_whom = async |token: &str| {
            async_nats::ConnectOptions::with_nkey(key.seed().unwrap())
                .custom_inbox_prefix(subject::inbox(token))
                .name(identity::client(token))
                .connect(&live.url)
                .await
        };
        let read = async |agent: &async_nats::Client, token: &str| {
            let mut object = object::Reader::new(agent.clone(), "alt", token, "transfer-0001");
            let mut all = Vec::new();
            while let Some(chunk) = object.next().await.unwrap() {
                all.extend_from_slice(&chunk);
            }
            all
        };
        // This Hub on the broker and the disk of the one before.
        let started = async || {
            let mut state = crate::AppState::offline().await;
            state.nats = live.hub.clone();
            state.subject_prefix = "alt".into();
            state.nats_keys = std::sync::Arc::new(nats_auth::tests::keys());
            state.bus = std::sync::Arc::new(crate::bus::Bus::new(live.hub.clone(), "alt"));
            state.artifacts = Store::beside(database);
            state
        };
        let serves = async |state: &crate::AppState| {
            state.bus.setup().await.unwrap();
            orbit_hub_core::bulk::know_names(state).await.unwrap();
            let callout = nats_auth::subscribe(&state.nats).await.unwrap();
            let movers = moves::start(state).await.unwrap();
            [
                laravel::task::spawn({
                    let state = state.clone();
                    async move { drop(nats_auth::serve(state, callout).await) }
                }),
                laravel::task::spawn(moves::serve(state.clone(), movers)),
                laravel::task::spawn({
                    let hub = live.hub.clone();
                    async move { drop(objects::serve(hub, "alt".into()).await) }
                }),
                laravel::task::spawn(moves::resume(state.clone())),
            ]
        };
        let operation = Uuid::new_v4();
        hub(database)
            .scope(async || {
                released(layout, database, operation).await?;
                let public = key.public_key();
                write(
                    database,
                    &format!("UPDATE nodes SET agent = 1, nats_key = '{public}', seal_key = 'seal' WHERE name = 'n1'"),
                );
                let former = schema(database);
                let bucket = object::in_bucket("alt", "n1");
                objects::put_in(&live.hub, bucket.clone(), "transfer-0001", &mut &archive[..]).await.unwrap();
                let disk = Store::beside(database);
                let dump = &mut &b"dump"[..];
                disk.put(Place::In("n1"), "dump-0001", Kind::DatabaseDump, dump, 9).await.unwrap();
                // As the Hub before reads them.
                let kept = async || {
                    let mut all = Vec::new();
                    let store = js.get_object_store(&bucket).await.unwrap();
                    store.get("transfer-0001").await.unwrap().read_to_end(&mut all).await.unwrap();
                    assert!(all == archive, "{} of {} bytes", all.len(), archive.len());
                    let (_, stored) = Store::beside(database).open(Place::In("n1"), "dump-0001").unwrap();
                    assert_eq!(stored.bytes, 4);
                };

                let candidate = waiting(layout, database, TARGET).await.unwrap().unwrap();
                verified(&candidate.plan);
                candidate.begin().await.unwrap();
                let state = started().await;
                state.wires.stand_by();
                let candidate = candidate
                    .finish(
                        async {
                            app::migrate().await?;
                            let tasks = serves(&state).await;
                            let id = crate::db::node_ids::require("n1").await?.to_string();
                            let agent = as_whom("n1").await.unwrap();
                            assert!(read(&agent, "n1").await == archive, "its orders go on");
                            assert!(as_whom(&id).await.is_err(), "nobody moves yet");
                            assert_eq!(node_wire::token("n1").await?.as_deref(), Some("n1"));
                            for task in tasks {
                                task.abort();
                            }
                            Ok(())
                        },
                        async |_| panic!("the start ended"),
                    )
                    .await
                    .unwrap();
                candidate
                    .confirm(
                        async |_| bail!("no /health"),
                        async |plan| {
                            kept().await;
                            Ok(put_back(plan))
                        },
                        || panic!("it gives way"),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(returned(database), former);
                kept().await;

                // The next release's Hub stays.
                app::migrate().await?;
                let state = started().await;
                let _tasks = serves(&state).await;
                let id = crate::db::node_ids::require("n1").await?.to_string();
                let agent = as_whom("n1").await.unwrap();
                assert!(read(&agent, "n1").await == archive);
                drop(agent);
                let moved = async {
                    // A long way takes more than one try.
                    loop {
                        if let Ok(agent) = as_whom(&id).await {
                            break agent;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                };
                let agent = tokio::time::timeout(Duration::from_secs(20), moved).await.unwrap();
                assert!(read(&agent, &id).await == archive);
                assert!(js.get_object_store(&bucket).await.is_err());
                assert!(state.artifacts.open(Place::In(&id), "dump-0001").is_ok());
                assert!(Store::beside(database).open(Place::In("n1"), "dump-0001").is_err());
                assert_eq!(node_wire::token("n1").await?, Some(id));
                assert!(as_whom("n1").await.is_err(), "the name is worth nothing");
                Ok::<_, laravel::Error>(())
            })
            .await
            .unwrap();
    }

    /// The helper switches back from a target whose build stamp is not the commit it was installed as. That target must
    /// find out before it upgrades the database, and so must any other binary while the release is open.
    #[tokio::test]
    async fn a_target_with_another_build_stamp_leaves_the_database_alone() {
        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join(backup::DATABASE);
        let layout = &install::layout(dir.path(), "orbit");
        let operation = Uuid::new_v4();
        hub(database)
            .scope(async || {
                released(layout, database, operation).await?;
                let (former, reads) = (schema(database), previous_reads(database));
                let candidate = Provisional {
                    plan: open_release(layout).await.unwrap().unwrap(),
                    database: database.clone(),
                };
                let target = binary(layout, TARGET);
                let refused = candidate
                    .waits(&target, env!("CARGO_PKG_VERSION"))
                    .await
                    .unwrap_err();
                assert!(refused.to_string().contains("reports version"), "{refused}");
                let refused = candidate
                    .waits(&binary(layout, RETRY), TARGET)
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
    /// database as it was, with what was written meanwhile, settles the failed release with its pause and admits a retry.
    /// The retry's Hub then upgrades, and every record keeps its ID.
    #[tokio::test]
    async fn a_switch_back_leaves_the_previous_hub_its_database_and_the_next_upgrade_its_history() {
        let dir = tempfile::tempdir().unwrap();
        let database = &dir.path().join(backup::DATABASE);
        let layout = &install::layout(dir.path(), "orbit");
        let [failed, retry] = [Uuid::new_v4(), Uuid::new_v4()];
        let now = "2026-12-26T10:00:00Z";
        hub(database)
            .scope(async || {
                released(layout, database, failed).await?;
                let (former, mut reads) = (schema(database), previous_reads(database));
                let plan = waiting(layout, database, TARGET).await.unwrap().unwrap().plan;
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let address = listener.local_addr().unwrap();
                let refused = prove(&plan, listener, database, None, async || Ok(()), async |_| {
                    let answer = reqwest::get(format!("http://{address}/health")).await.unwrap();
                    let health: Health = answer.json().await.unwrap();
                    assert_eq!((health.status.as_str(), health.version.as_str()), ("ok", TARGET));
                    let other = reqwest::get(format!("http://{address}/api/v1/nodes")).await.unwrap();
                    assert_eq!(other.status(), 503);
                    // A write that a switch back must not lose.
                    write(database, "UPDATE hub_release_automation SET revision = 4");
                    Ok(ended(Outcome::SwitchedBack))
                })
                .await
                .unwrap_err();
                assert!(refused.to_string().contains("the previous Hub serves"), "{refused}");
                assert!(tokio::net::TcpListener::bind(address).await.is_ok(), "the address is free");
                assert_eq!(schema(database), former);
                reads[2][0] = "1 4".into();
                assert_eq!(previous_reads(database), reads);
                assert_eq!(plan.upgrade().unwrap(), None);

                // The previous Hub settles the release it resumed, pauses and admits a manual retry.
                write(
                    database,
                    &format!(
                        "UPDATE hub_releases SET outcome = 'switched_back' WHERE id = 5;
                         UPDATE hub_release_automation SET pause = '{{\"reason\":\"release_failed\",\"record\":5}}';
                         INSERT INTO operations (id, node, kind, params, status, created_at)
                            VALUES ('{retry}', 'n1', 'hub.release', '{{}}', 'running', '{now}');
                         INSERT INTO hub_releases (operation_id, sha, trigger, previous, outcome, created_at, updated_at)
                            VALUES ('{retry}', '{RETRY}', 'deploy', '{PREVIOUS}', 'running', '{now}', '{now}');"
                    ),
                );
                launch(layout, database, retry, RETRY);
                let plan = waiting(layout, database, RETRY).await.unwrap().unwrap().plan;
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                prove(&plan, listener, database, None, async || Ok(()), async |_| Ok(ended(Outcome::Verified)))
                    .await
                    .unwrap();
                assert_eq!(schema(database), former, "the upgrade is the start's");
                for _ in 0..2 {
                    app::migrate().await?;
                    assert!(waiting(layout, database, RETRY).await.unwrap().is_none());
                    for (id, operation, outcome) in
                        [(5, failed, Outcome::SwitchedBack), (6, retry, Outcome::Running)]
                    {
                        let record = records::by_id(id).await?.unwrap();
                        assert_eq!((record.operation_id, record.outcome), (operation, outcome));
                    }
                    assert_eq!(
                        rows(database, "SELECT pause ->> '$.reason' FROM hub_release_automation"),
                        ["release_failed"]
                    );
                }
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
        let layout = &install::layout(dir.path(), "orbit");
        let operation = Uuid::new_v4();
        hub(database)
            .scope(async || {
                released(layout, database, operation).await?;
                let plan = waiting(layout, database, TARGET)
                    .await
                    .unwrap()
                    .unwrap()
                    .plan;
                let attempt = async |broker: Result<()>| {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    prove(
                        &plan,
                        listener,
                        database,
                        None,
                        async || broker,
                        async |_| panic!("the helper must not see this Hub healthy"),
                    )
                    .await
                    .unwrap_err()
                    .to_string()
                };
                assert_eq!(
                    attempt(Err(anyhow::anyhow!("no broker"))).await,
                    "no broker"
                );
                write(
                    database,
                    "ALTER TABLE ci_scaleset_macos_assignments ADD COLUMN agent_slot TEXT",
                );
                assert_eq!(attempt(Ok(())).await, "rehearse the database upgrade");
                assert_eq!(
                    rows(database, "SELECT outcome FROM hub_releases"),
                    ["running"]
                );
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
            app::migrate_without(&[hub_names::MIGRATION]).await.unwrap();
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

    #[test]
    fn a_binary_from_before_the_present_records_does_not_read_the_live_database() {
        let dir = tempfile::tempdir().unwrap();
        let [earlier, flat, present] =
            ["earlier", "flat", "present"].map(|name| dir.path().join(name));
        // Across a block boundary, among other bytes.
        let mut bytes = vec![b'x'; 1024 * 1024 - 7];
        fs::write(&earlier, &bytes).unwrap();
        bytes.extend_from_slice(hub_names::MIGRATION.as_bytes());
        bytes.push(b'x');
        fs::write(&flat, &bytes).unwrap();
        bytes.extend_from_slice(project_observations::MIGRATION.as_bytes());
        fs::write(&present, bytes).unwrap();
        // The Hub itself holds the markers, as every one that runs the migrations does.
        let this = std::env::current_exe().unwrap();
        for (binary, live, backup) in [
            (earlier, false, false),
            (flat, false, true),
            (present, true, true),
            (this, true, true),
        ] {
            assert_eq!(reads_database(&binary, false).unwrap(), live, "{binary:?}");
            assert_eq!(reads_database(&binary, true).unwrap(), backup, "{binary:?}");
        }
    }
}
