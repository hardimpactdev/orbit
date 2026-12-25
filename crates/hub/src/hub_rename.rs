//! `orbit-hub hub-rename`: moves the Hub's serving node from the name `gateway` to `hub`, and the Hub's NATS user from
//! `orbit-nats-user:gateway` to `orbit-nats-user:hub`.
//!
//! Both are identities a live fleet depends on, so `node:update` keeps refusing the rename (`node.rename_managed`) and
//! this command does it on the Hub's own host, as root, in steps that each leave a working Hub:
//!
//! 1. `check` reads everything that can refuse the move and changes nothing.
//! 2. `prepare` makes the broker admit both NATS users ([`Phase::Admitted`]). The Hub's own broker takes them here, with
//!    a restart, because `nats-server` cannot reload them. The broker of a `nats` node takes them from a
//!    `node:converge` of that role ([`CONVERGE`]).
//! 3. `start` cuts over. It refuses while an Operation needs the node or the broker does not admit the new user, stops
//!    the Hub so that nothing more is admitted, takes a snapshot of its database and verifies it. Then it renames the
//!    node in one transaction, changes `ORBIT_SERVING_NODE` and the Agent's `ORBIT_NODE`, starts the Hub as the new
//!    user, and waits for the Agent to connect under its new name. Whatever fails puts everything back.
//! 4. `rollback` puts everything back too, until the move is confirmed.
//! 5. `confirm` ends the way back: the broker stops admitting the former user, once no connection uses it.
//!
//! The journal beside the database records what `start` found before it changes anything, so a run that was cut off is
//! undone from any point: every step of the way back sets a state rather than reversing a change. A rollback renames the
//! node back and never restores the snapshot, which would lose what the Hub did since; the snapshot is for a database
//! that turns out damaged.
//!
//! A serving node of any other name keeps it, and only the NATS user rotates.

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use orbit_hub_core::db::{
    self, hub_rename as records,
    nats_user::{self, Phase},
};
use orbit_hub_core::{EffectiveBroker, bus::Bus, nats_auth::Keys, presence};
use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE};
use serde::{Deserialize, Serialize};

use crate::gateway_release::{self, broker_config};

pub(crate) const COMMAND: &str = "hub-rename";

const USAGE: &str = "usage: orbit-hub hub-rename <check|prepare|start|rollback|confirm>

Moves the Hub's serving node from the name gateway to hub, and the Hub's NATS user from
orbit-nats-user:gateway to orbit-nats-user:hub. Run it as root on the Hub's host with the Hub's own
environment and binary.

  check     report what stands in the way; change nothing
  prepare   let the broker admit both NATS users
  start     rename the node, switch the user and verify both; a failure puts everything back
  rollback  put everything back; possible until confirm
  confirm   retire the former NATS user; there is no way back
";

/// The name the serving node leaves, and the one it takes.
const FORMER: &str = LEGACY_HUB_ROLE;
const NEXT: &str = HUB_ROLE;

/// How the broker on a `nats` node takes the users of the stored phase. A plain converge skips a role that matches what
/// the node last applied, so it would send that broker nothing.
const CONVERGE: &str =
    "run node:converge on the node that holds the nats role, with roles [\"nats\"] and full true";

const SERVING_NODE: &str = "ORBIT_SERVING_NODE";
const AGENT_NODE: &str = "ORBIT_NODE";

/// The folder beside the Hub's database that holds the journal and the snapshots.
const STATE_DIR: &str = "hub-rename";

/// How long the restarted Hub has to serve `/health`: its start waits up to 20 seconds for the broker alone.
const HEALTH_WINDOW: Duration = Duration::from_secs(90);
/// How long one process has to serve it without a pause.
const HEALTH_STABLE: Duration = Duration::from_secs(3);
/// How long the restarted Agent has to connect. The callout admits it as soon as the Hub serves.
const AGENT_WINDOW: Duration = Duration::from_secs(60);
/// How long a broker has to admit a user, its restart included.
const BROKER_WINDOW: Duration = Duration::from_secs(if cfg!(test) { 4 } else { 20 });

pub(crate) fn main(args: &[String]) -> ExitCode {
    let command = match args {
        [command] => command.as_str(),
        _ => "",
    };
    if ["--help", "-h"].contains(&command) {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(command) {
        Ok(report) => {
            println!("{report}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("orbit-hub {COMMAND}: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: &str) -> Result<String> {
    ensure!(
        ["check", "prepare", "start", "rollback", "confirm"].contains(&command),
        USAGE
    );
    let var = |name: &str| std::env::var(name).with_context(|| format!("{name} is required"));
    let database = std::path::absolute(var("ORBIT_DB")?)?;
    ensure!(
        database.is_file(),
        "no Hub database at {}",
        database.display()
    );
    let prefix = std::env::var("ORBIT_NAME_PREFIX")
        .unwrap_or_else(|_| orbit_proto::DEFAULT_NAME_PREFIX.to_owned());
    ensure!(
        orbit_proto::is_name_prefix(&prefix),
        "ORBIT_NAME_PREFIX is not a valid name prefix"
    );
    let seed = zeroize::Zeroizing::new(var("ORBIT_NATS_SEED")?);
    Keys::from_seed(&seed)?;
    let host = System {
        broker: EffectiveBroker::resolve(
            &database,
            std::env::var("ORBIT_NATS_URL").ok(),
            std::env::var("ORBIT_AGENT_NATS_URL").ok(),
        )?,
        health_url: gateway_release::health_url(
            &std::env::var("ORBIT_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into()),
        )?,
        subject_prefix: std::env::var("ORBIT_SUBJECT_PREFIX")
            .unwrap_or_else(|_| orbit_proto::DEFAULT_SUBJECT_PREFIX.to_owned()),
        seed,
        database: database.clone(),
    };
    let mut rename = Rename {
        address: orbit_hub_core::access::WireGuardNetwork::from_env()?
            .address(&var("ORBIT_SERVING_ADDRESS")?)
            .context("ORBIT_SERVING_ADDRESS must lie inside ORBIT_WIREGUARD_CIDR")?
            .to_string(),
        agent_env: PathBuf::from(format!("/etc/{prefix}/agent.env")),
        agent_unit: format!("{prefix}-agent.service"),
        database,
        host,
    };
    let _lock = rename.lock()?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            match command {
                "check" => rename.check().await,
                "prepare" => rename.prepare().await,
                "start" => rename.start().await,
                "rollback" => rename.rollback().await,
                _ => rename.confirm().await,
            }
        })
}

/// How far a move got. Everything before [`Stage::Confirming`] can be put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// `start` began and did not finish.
    Starting,
    /// The Hub serves under the new identities, both verified.
    Started,
    RolledBack,
    /// `confirm` began: the former NATS user is being retired.
    Confirming,
    Confirmed,
}

/// The serving node's Agent on this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Agent {
    env: PathBuf,
    unit: String,
    /// The public nkey it connects with, under either name.
    nats_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Snapshot {
    path: PathBuf,
    sha256: String,
}

/// What `start` found and does: enough to finish the way back without asking the host again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Journal {
    stage: Stage,
    from: String,
    /// `from` again when the node keeps its name.
    to: String,
    /// The node holds the Hub's role under its former name, which follows.
    renames_role: bool,
    unit: String,
    hub_env: PathBuf,
    /// None when the node keeps its name or runs no Agent.
    agent: Option<Agent>,
    snapshot: Option<Snapshot>,
}

impl Journal {
    fn renames(&self) -> bool {
        self.from != self.to
    }

    fn subject(&self) -> String {
        if self.renames() {
            format!("the serving node moves from {} to {}", self.from, self.to)
        } else {
            format!("the serving node keeps its name {}", self.from)
        }
    }
}

/// What the move does on the Hub's host and its broker.
trait Host {
    /// The unit that runs the Hub, once it is this very build.
    async fn hub_unit(&mut self) -> Result<String>;
    /// The one environment file of `unit` that names the serving node.
    async fn hub_env(&mut self, unit: &str) -> Result<PathBuf>;
    async fn stop_hub(&mut self, unit: &str) -> Result<()>;
    /// Starts the Hub and waits until it serves.
    async fn start_hub(&mut self, unit: &str) -> Result<()>;
    async fn restart_agent(&mut self, unit: &str) -> Result<()>;
    /// Brings the Hub's own broker to the users the stored phase admits. False when another host runs the broker.
    async fn converge_broker(&mut self) -> Result<bool>;
    /// Waits until the broker admits the user the Hub connects as in `phase`.
    async fn admits(&mut self, phase: Phase) -> Result<()>;
    async fn unfinished_orders(&mut self, node: &str) -> Result<u64>;
    /// Makes the durable consumer the Agent of `node` pulls its orders from.
    async fn add_node(&mut self, node: &str) -> Result<()>;
    /// Deletes what the broker keeps under the name `node`.
    async fn forget_node(&mut self, node: &str) -> Result<()>;
    /// Waits until the Agent with `nats_key` is connected as `node`.
    async fn await_agent(&mut self, node: &str, nats_key: &str) -> Result<()>;
    /// The live connections of the former NATS user.
    async fn legacy_connections(&mut self) -> Result<Vec<String>>;
}

struct Rename<H> {
    database: PathBuf,
    /// `ORBIT_SERVING_ADDRESS`.
    address: String,
    agent_env: PathBuf,
    agent_unit: String,
    host: H,
}

impl<H: Host> Rename<H> {
    fn state_dir(&self) -> PathBuf {
        self.database.with_file_name(STATE_DIR)
    }

    /// One command at a time.
    fn lock(&self) -> Result<fs::File> {
        let dir = self.state_dir();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("create {}", dir.display()))?;
        let lock = fs::File::create(dir.join("lock"))?;
        lock.try_lock()
            .map_err(|_| anyhow::anyhow!("another {COMMAND} is running"))?;
        Ok(lock)
    }

    fn journal(&self) -> Result<Option<Journal>> {
        let path = self.state_dir().join("journal.json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .with_context(|| format!("read {}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
        }
    }

    fn record(&self, journal: &mut Journal, stage: Stage) -> Result<()> {
        journal.stage = stage;
        let path = self.state_dir().join("journal.json");
        orbit_atomic_file::publish_file(&path, &serde_json::to_vec_pretty(journal)?, 0o600)
            .with_context(|| format!("write {}", path.display()))
    }

    /// Runs `work` on the Hub's database on a connection of its own.
    async fn db<T: 'static>(
        &self,
        work: impl AsyncFnOnce() -> laravel::Result<T> + 'static,
    ) -> Result<T> {
        crate::app::offline_tool(&self.database, false)
            .scope(async move || {
                let result = work().await;
                laravel::db::default_connection()?.close().await;
                result
            })
            .await
            .map_err(|err| anyhow::anyhow!("{err}"))
    }

    async fn set_phase(&self, phase: Phase) -> Result<()> {
        self.db(async move || nats_user::set(phase).await).await
    }

    /// Refuses while an earlier move is open, and once one is confirmed.
    fn refuse_open(&self) -> Result<()> {
        match self.journal()?.map(|journal| journal.stage) {
            None | Some(Stage::RolledBack) => Ok(()),
            Some(Stage::Starting) => {
                bail!("hub_rename.interrupted: an earlier start was cut off; run rollback first")
            }
            Some(Stage::Started) => bail!(
                "hub_rename.started: the Hub already serves under its new identities; run confirm or rollback"
            ),
            Some(Stage::Confirming) => {
                bail!("hub_rename.confirming: an earlier confirm was cut off; run it again")
            }
            Some(Stage::Confirmed) => bail!("hub_rename.confirmed: the move is done"),
        }
    }

    /// Everything that can refuse the move and does not pass by itself, read without a change.
    async fn inspect(&mut self) -> Result<Journal> {
        let unit = self.host.hub_unit().await?;
        let hub_env = self.host.hub_env(&unit).await?;
        let from = env_value(&hub_env, SERVING_NODE)?
            .with_context(|| format!("{} names no {SERVING_NODE}", hub_env.display()))?;
        let to = if from == FORMER { NEXT } else { &from }.to_owned();
        let (name, next, address) = (from.clone(), to.clone(), self.address.clone());
        let (serving, conflicts, handoff) = self
            .db(async move || {
                let conflicts = if name == next {
                    Vec::new()
                } else {
                    records::conflicts(&name, &next, &address).await?
                };
                Ok((
                    records::serving(&name).await?,
                    conflicts,
                    db::broker::handoff().await?.is_some(),
                ))
            })
            .await?;
        let serving = serving
            .with_context(|| format!("hub_rename.no_serving_node: the Hub has no node {from}"))?;
        ensure!(
            serving.wireguard_ip.as_deref() == Some(self.address.as_str()),
            "hub_rename.other_host: node {from} is not at ORBIT_SERVING_ADDRESS ({})",
            self.address
        );
        ensure!(
            conflicts.is_empty(),
            "hub_rename.name_taken: {to} is not free: {}. Remove it or give it another name first",
            conflicts.join(", ")
        );
        ensure!(
            !handoff,
            "hub_rename.broker_moving: the nats role is moving to another node; let that finish first"
        );
        let mut agent = None;
        if serving.agent && from != to {
            ensure!(
                env_value(&self.agent_env, AGENT_NODE)?.as_deref() == Some(from.as_str()),
                "hub_rename.no_agent: node {from} runs an Agent, but {} does not name it",
                self.agent_env.display()
            );
            agent = Some(Agent {
                env: self.agent_env.clone(),
                unit: self.agent_unit.clone(),
                nats_key: serving.nats_key.with_context(|| {
                    format!("hub_rename.no_agent: node {from}'s Agent has no NATS key")
                })?,
            });
        }
        Ok(Journal {
            stage: Stage::Starting,
            renames_role: from != to && serving.role.as_deref() == Some(LEGACY_HUB_ROLE),
            from,
            to,
            unit,
            hub_env,
            agent,
            snapshot: None,
        })
    }

    /// Refuses while an Operation needs `node`.
    async fn refuse_operations(&self, node: &str) -> Result<()> {
        let name = node.to_owned();
        let open = self
            .db(async move || records::open_operations(&name).await)
            .await?;
        ensure!(
            open.is_empty(),
            "hub_rename.operations_open: wait for these Operations or cancel them: {}",
            open.join(", ")
        );
        Ok(())
    }

    async fn check(&mut self) -> Result<String> {
        self.refuse_open()?;
        let plan = self.inspect().await?;
        let phase = nats_user::read_stored(&self.database)?;
        self.refuse_operations(&plan.from).await?;
        let next = match phase {
            Phase::Legacy => "run prepare".to_owned(),
            Phase::Admitted => match self.host.admits(Phase::Active).await {
                Ok(()) => "run start".to_owned(),
                Err(_) => format!("{CONVERGE}, then run start"),
            },
            Phase::Active | Phase::Retired => bail!(already(phase)),
        };
        Ok(format!("ready: {}; {next}", plan.subject()))
    }

    async fn prepare(&mut self) -> Result<String> {
        self.refuse_open()?;
        self.inspect().await?;
        let before = nats_user::read_stored(&self.database)?;
        ensure!(!before.connects_as_hub(), already(before));
        self.set_phase(Phase::Admitted).await?;
        let own = match self.host.converge_broker().await {
            Ok(own) => own,
            Err(err) => {
                // Its previous config is back, so the Hub must not render another one at its next release.
                self.set_phase(before).await?;
                return Err(
                    err.context("hub_rename.broker_failed: let the broker admit both users")
                );
            }
        };
        match self.host.admits(Phase::Active).await {
            Ok(()) => Ok("the broker admits both NATS users; run start".into()),
            Err(_) if !own => Ok(format!(
                "another host runs the broker: {CONVERGE}, which restarts the broker, then run start"
            )),
            Err(err) => Err(err.context(
                "hub_rename.nats_not_admitted: the broker has its new config but refuses the new user; restart its unit and run prepare again",
            )),
        }
    }

    async fn start(&mut self) -> Result<String> {
        self.refuse_open()?;
        let mut journal = self.inspect().await?;
        match nats_user::read_stored(&self.database)? {
            Phase::Admitted => {}
            Phase::Legacy => bail!("hub_rename.not_prepared: run prepare first"),
            phase => bail!(already(phase)),
        }
        self.refuse_operations(&journal.from).await?;
        self.host.admits(Phase::Active).await.with_context(|| {
            format!(
                "hub_rename.nats_not_admitted: the broker does not admit orbit-nats-user:hub yet; {CONVERGE}"
            )
        })?;
        if journal.agent.is_some() {
            let orders = self.host.unfinished_orders(&journal.from).await?;
            ensure!(
                orders == 0,
                "hub_rename.orders_open: {orders} order(s) for {} are not finished; try again once they are",
                journal.from
            );
        }
        self.record(&mut journal, Stage::Starting)?;
        if let Err(err) = self.cut_over(&mut journal).await {
            return Err(match self.put_back(&mut journal).await {
                Ok(()) => err.context(format!(
                    "hub_rename.rolled_back: the move failed and the Hub serves as {} again",
                    journal.from
                )),
                Err(undo) => err.context(format!(
                    "hub_rename.rollback_failed: the move failed, and so did the way back ({undo:#}); correct that \
                     and run rollback"
                )),
            });
        }
        let snapshot = journal.snapshot.as_ref().map(|s| s.path.display());
        Ok(format!(
            "the Hub serves as {} and connects as orbit-nats-user:hub. Check the fleet, then run confirm, or rollback \
             to go back. The database from before is at {}",
            journal.to,
            snapshot.map_or_else(String::new, |path| path.to_string())
        ))
    }

    async fn cut_over(&mut self, journal: &mut Journal) -> Result<()> {
        self.host.stop_hub(&journal.unit).await?;
        // The Hub is the only one that admits Operations: from here on none can appear.
        self.refuse_operations(&journal.from).await?;
        journal.snapshot = Some(self.snapshot(&journal.from).await?);
        self.record(journal, Stage::Starting)?;
        self.verify_snapshot(journal).await?;

        let (from, to) = (journal.from.clone(), journal.to.clone());
        let role = journal.renames_role.then_some(HUB_ROLE);
        self.db(async move || records::apply(&from, &to, role, Phase::Active).await)
            .await
            .context("rename the serving node")?;
        set_names(journal, &journal.to)?;
        if journal.agent.is_some() {
            self.host.add_node(&journal.to).await?;
        }
        self.host.start_hub(&journal.unit).await?;
        self.reconnect_agent(journal, &journal.to).await?;
        self.record(journal, Stage::Started)
    }

    async fn reconnect_agent(&mut self, journal: &Journal, node: &str) -> Result<()> {
        let Some(agent) = &journal.agent else {
            return Ok(());
        };
        self.host.restart_agent(&agent.unit).await?;
        self.host.await_agent(node, &agent.nats_key).await
    }

    /// Brings every identity back to the ones the journal recorded, from wherever the move stopped. The broker keeps
    /// admitting both users, so the Hub's former one works at once and the next `start` needs no other `prepare`.
    async fn put_back(&mut self, journal: &mut Journal) -> Result<()> {
        self.host.stop_hub(&journal.unit).await?;
        let (from, to) = (journal.from.clone(), journal.to.clone());
        let role = journal.renames_role.then_some(LEGACY_HUB_ROLE);
        self.db(async move || {
            let renamed = from != to && db::get_node(&from).await?.is_none();
            if renamed {
                records::apply(&to, &from, role, Phase::Admitted).await
            } else {
                nats_user::set(Phase::Admitted).await
            }
        })
        .await
        .context("give the serving node its former name")?;
        set_names(journal, &journal.from)?;
        self.host.start_hub(&journal.unit).await?;
        self.reconnect_agent(journal, &journal.from).await?;
        if journal.agent.is_some() {
            self.host.forget_node(&journal.to).await?;
        }
        self.record(journal, Stage::RolledBack)
    }

    async fn rollback(&mut self) -> Result<String> {
        let mut journal = match self.journal()? {
            Some(journal) if matches!(journal.stage, Stage::Starting | Stage::Started) => journal,
            Some(journal) if matches!(journal.stage, Stage::Confirming | Stage::Confirmed) => {
                bail!(
                    "hub_rename.confirmed: the former NATS user is retired, so there is no way back"
                )
            }
            _ => bail!("hub_rename.not_started: there is no move to roll back"),
        };
        if journal.stage == Stage::Started {
            self.refuse_operations(&journal.to).await?;
        }
        self.put_back(&mut journal).await?;
        Ok(format!(
            "the Hub serves as {} and connects as orbit-nats-user:gateway again",
            journal.from
        ))
    }

    async fn confirm(&mut self) -> Result<String> {
        let mut journal = match self.journal()? {
            Some(journal) if matches!(journal.stage, Stage::Started | Stage::Confirming) => journal,
            Some(journal) if journal.stage == Stage::Confirmed => {
                return Ok("the move is already confirmed".into());
            }
            _ => bail!("hub_rename.not_started: run start first"),
        };
        if journal.stage == Stage::Started {
            self.host.hub_unit().await?;
            if let Some(agent) = &journal.agent {
                self.host.await_agent(&journal.to, &agent.nats_key).await?;
            }
            let former = self.host.legacy_connections().await?;
            ensure!(
                former.is_empty(),
                "hub_rename.former_user_connected: orbit-nats-user:gateway still has connections: {}",
                former.join(", ")
            );
            self.record(&mut journal, Stage::Confirming)?;
        }
        self.set_phase(Phase::Retired).await?;
        let own = match self.host.converge_broker().await {
            Ok(own) => own,
            Err(err) => {
                self.set_phase(Phase::Active).await?;
                self.record(&mut journal, Stage::Started)?;
                return Err(err.context(
                    "hub_rename.broker_failed: the broker still admits both users; run confirm again or rollback",
                ));
            }
        };
        self.host.admits(Phase::Retired).await?;
        if journal.renames() {
            self.host.forget_node(&journal.from).await?;
        }
        self.record(&mut journal, Stage::Confirmed)?;
        Ok(if own {
            "orbit-nats-user:gateway is retired".into()
        } else {
            format!("{CONVERGE}: its broker admits orbit-nats-user:gateway until then")
        })
    }

    /// A copy of the stopped Hub's database, in a folder only root reads.
    async fn snapshot(&self, node: &str) -> Result<Snapshot> {
        let name = format!(
            "{node}-{}.db",
            chrono::Utc::now().format("%Y%m%dT%H%M%S%.6fZ")
        );
        let path = self.state_dir().join(name);
        let copy = path.clone();
        self.db(async move || {
            gateway_release::backup::vacuum(&copy)
                .await
                .map_err(|err| laravel::Error::msg(format!("{err:#}")))
        })
        .await
        .context("hub_rename.snapshot_failed: copy the Hub's database")?;
        Ok(Snapshot {
            sha256: orbit_broker_inspect::sha256_file(&path)?,
            path,
        })
    }

    /// Refuses to go on without a snapshot that is whole and holds the serving node under its former name.
    async fn verify_snapshot(&self, journal: &Journal) -> Result<()> {
        let verify = async {
            let snapshot = journal.snapshot.as_ref().context("there is none")?;
            ensure!(
                orbit_broker_inspect::sha256_file(&snapshot.path)? == snapshot.sha256,
                "it changed since it was taken"
            );
            crate::hub_backup::check_integrity(&snapshot.path)
                .await
                .map_err(|err| anyhow::anyhow!("{}", err.message))?;
            let conn = rusqlite::Connection::open_with_flags(
                &snapshot.path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            let named: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM nodes WHERE name = ?1)",
                [&journal.from],
                |row| row.get(0),
            )?;
            ensure!(named, "it has no node {}", journal.from);
            Ok(())
        };
        verify
            .await
            .context("hub_rename.snapshot_failed: verify the snapshot of the Hub's database")
    }
}

fn already(phase: Phase) -> String {
    format!(
        "hub_rename.rotated: the Hub already connects as orbit-nats-user:hub ({})",
        phase.as_str()
    )
}

/// Names the serving node `node` for the Hub and, when it moves with it, the Agent.
fn set_names(journal: &Journal, node: &str) -> Result<()> {
    if !journal.renames() {
        return Ok(());
    }
    set_env_value(&journal.hub_env, SERVING_NODE, node)?;
    if let Some(agent) = &journal.agent {
        set_env_value(&agent.env, AGENT_NODE, node)?;
    }
    Ok(())
}

/// The variable a line of a systemd `EnvironmentFile` sets, and its value as written.
fn assignment(line: &str) -> Option<(&str, &str)> {
    let (name, value) = line.split_once('=')?;
    let name = name.trim();
    (!name.starts_with(['#', ';'])).then_some((name, value.trim()))
}

/// The value the environment file at `path` gives `name`. The last assignment wins, as systemd reads it.
fn env_value(path: &Path, name: &str) -> Result<Option<String>> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    Ok(text
        .lines()
        .filter_map(assignment)
        .filter(|(found, _)| *found == name)
        .map(|(_, value)| value.trim_matches(['"', '\'']).to_owned())
        .next_back())
}

/// Gives `name` the value `value` in the environment file at `path`, in one replace that keeps every other line, the
/// owner and the mode.
fn set_env_value(path: &Path, name: &str, value: &str) -> Result<()> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let meta = fs::metadata(path)?;
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if assignment(line).is_some_and(|(found, _)| found == name) {
            out.push_str(&format!("{name}={value}\n"));
        } else {
            out.push_str(line);
        }
    }
    if out == text {
        return Ok(());
    }
    orbit_atomic_file::Publish::new(meta.mode() & 0o7777)
        .owner(meta.uid(), meta.gid())
        .write(path, out.as_bytes())
        .with_context(|| format!("write {}", path.display()))
}

/// This host and the fleet's broker.
struct System {
    database: PathBuf,
    broker: EffectiveBroker,
    seed: zeroize::Zeroizing<String>,
    subject_prefix: String,
    health_url: String,
}

impl System {
    async fn connect(&self, phase: Phase) -> Result<async_nats::Client> {
        let seed = Keys::from_seed(&self.seed)?.in_phase(phase).connect_seed();
        // The client's own retry waits for a broker that is restarting.
        let connect = async {
            let client = async_nats::ConnectOptions::with_nkey(seed)
                .name("orbit-hub-rename")
                .retry_on_initial_connect()
                .connect(self.broker.hub_url())
                .await?;
            client.flush().await?;
            Ok::<_, anyhow::Error>(client)
        };
        tokio::time::timeout(BROKER_WINDOW, connect)
            .await
            .with_context(|| {
                let user = if phase.connects_as_hub() {
                    "hub"
                } else {
                    "gateway"
                };
                format!(
                    "the broker at {} did not admit orbit-nats-user:{user} within {}s",
                    self.broker.hub_url(),
                    BROKER_WINDOW.as_secs()
                )
            })?
    }

    /// The broker admits the new user from `prepare` on, whatever the Hub itself connects as.
    async fn bus(&self) -> Result<(async_nats::Client, Bus)> {
        let client = self.connect(Phase::Active).await?;
        let bus = Bus::new(client.clone(), &self.subject_prefix);
        Ok((client, bus))
    }

    async fn property(&self, unit: &str, name: &str) -> Result<String> {
        let out =
            gateway_release::systemctl(&["show", "--property", name, "--value", unit]).await?;
        Ok(String::from_utf8(out)?.trim().to_owned())
    }

    /// Waits until one process of `unit` has served `/health` for [`HEALTH_STABLE`].
    async fn serves(&self, unit: &str) -> Result<()> {
        let http = orbit_http::hardened_client(Duration::from_secs(2), Duration::from_secs(2))
            .timeout(Duration::from_secs(2))
            .build()?;
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        let mut healthy: Option<(String, tokio::time::Instant)> = None;
        loop {
            ticks.tick().await;
            let pid = self.property(unit, "MainPID").await?;
            let ok = match http.get(&self.health_url).send().await {
                Ok(response) if response.status().is_success() => {
                    orbit_http::read_bounded_json::<gateway_release::Health>(response, 64 * 1024)
                        .await
                        .is_ok_and(|health| health.status == "ok")
                }
                _ => false,
            };
            healthy = match healthy {
                _ if !ok || pid == "0" => None,
                Some((serving, since)) if serving == pid => {
                    if since.elapsed() >= HEALTH_STABLE {
                        return Ok(());
                    }
                    Some((serving, since))
                }
                _ => Some((pid, tokio::time::Instant::now())),
            };
        }
    }
}

impl Host for System {
    async fn hub_unit(&mut self) -> Result<String> {
        let (unit, pid) = gateway_release::running_unit().await?;
        let serving = fs::read_link(format!("/proc/{pid}/exe"))
            .context("read the running Hub's binary; run this as root")?;
        ensure!(
            serving == std::env::current_exe()?.canonicalize()?,
            "hub_rename.other_build: {unit} runs {}; run this command with that binary",
            serving.display()
        );
        Ok(unit.to_owned())
    }

    async fn hub_env(&mut self, unit: &str) -> Result<PathBuf> {
        // Never print this property: a unit may hold a secret in it.
        let inline = self.property(unit, "Environment").await?;
        ensure!(
            !inline.contains(&format!("{SERVING_NODE}=")),
            "hub_rename.no_environment_file: {unit} sets {SERVING_NODE} itself; set it in its EnvironmentFile"
        );
        let files = self.property(unit, "EnvironmentFiles").await?;
        let mut naming = Vec::new();
        for line in files.lines() {
            let path = PathBuf::from(line.rsplit_once(" (").map_or(line, |(path, _)| path));
            if path.is_file() && env_value(&path, SERVING_NODE)?.is_some() {
                naming.push(path);
            }
        }
        ensure!(
            naming.len() == 1,
            "hub_rename.no_environment_file: {} of {unit}'s environment files set {SERVING_NODE}, not one",
            naming.len()
        );
        Ok(naming.remove(0))
    }

    async fn stop_hub(&mut self, unit: &str) -> Result<()> {
        gateway_release::systemctl(&["stop", unit]).await?;
        Ok(())
    }

    async fn start_hub(&mut self, unit: &str) -> Result<()> {
        // A unit that failed too often would refuse to start.
        let _ = gateway_release::systemctl(&["reset-failed", unit]).await;
        gateway_release::systemctl(&["start", unit]).await?;
        tokio::time::timeout(HEALTH_WINDOW, self.serves(unit))
            .await
            .with_context(|| {
                format!(
                    "{unit} did not serve /health within {}s",
                    HEALTH_WINDOW.as_secs()
                )
            })?
    }

    async fn restart_agent(&mut self, unit: &str) -> Result<()> {
        gateway_release::systemctl(&["restart", unit]).await?;
        Ok(())
    }

    async fn converge_broker(&mut self) -> Result<bool> {
        let (_, pid) = gateway_release::running_unit().await?;
        let binary = std::env::current_exe()?;
        let applied = broker_config::apply_on_host(&binary, pid, &self.database).await?;
        Ok(applied.is_some())
    }

    async fn admits(&mut self, phase: Phase) -> Result<()> {
        self.connect(phase).await.map(drop)
    }

    async fn unfinished_orders(&mut self, node: &str) -> Result<u64> {
        let (_, bus) = self.bus().await?;
        bus.unfinished_orders(node)
            .await
            .map_err(anyhow::Error::msg)
    }

    async fn add_node(&mut self, node: &str) -> Result<()> {
        let (_, bus) = self.bus().await?;
        bus.ensure_node(node).await.map_err(anyhow::Error::msg)
    }

    async fn forget_node(&mut self, node: &str) -> Result<()> {
        let (client, bus) = self.bus().await?;
        bus.forget_node(&client, node)
            .await
            .map_err(anyhow::Error::msg)
    }

    async fn await_agent(&mut self, node: &str, nats_key: &str) -> Result<()> {
        let client = self.connect(Phase::Active).await?;
        presence::await_agent(&client, node, nats_key, AGENT_WINDOW).await
    }

    async fn legacy_connections(&mut self) -> Result<Vec<String>> {
        let client = self.connect(Phase::Active).await?;
        let user = Keys::from_seed(&self.seed)?.legacy_user();
        presence::connected_as(&client, &user).await
    }
}

#[cfg(test)]
#[path = "hub_rename_tests.rs"]
mod tests;
