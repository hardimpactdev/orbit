//! `orbit-hub hub-rename`: moves the Hub's serving node from the name `gateway` to `hub`, and the Hub's NATS user from
//! `orbit-nats-user:gateway` to `orbit-nats-user:hub`.
//!
//! Both are identities a live fleet depends on, so `node:update` refuses the rename (`node.serving_host`) and
//! this command does it on the Hub's own host, as root, in steps that each leave a working Hub:
//!
//! 1. `check` reads everything that can refuse the move and changes nothing.
//! 2. `prepare` makes the broker admit both NATS users ([`Phase::Admitted`]). The Hub's own broker takes them here, with
//!    a restart, because `nats-server` cannot reload them. The broker of a `nats` node takes them from a
//!    `node:converge` of that role ([`CONVERGE`]).
//! 3. `start` cuts over. It refuses while the broker does not admit the new user, reserves the new name, lets the Hub
//!    admit no more Operations that involve the node, and refuses while one is open. Then it stops the Hub, takes a
//!    snapshot of its database and verifies it, renames the node in one transaction, changes `ORBIT_SERVING_NODE` and
//!    the Agent's `ORBIT_NODE`, starts the Hub as the new user, and waits for the Agent to connect under its new name.
//!    Only then the Hub admits such Operations again. Whatever fails puts everything back.
//! 4. `rollback` puts everything back too, until `confirm`. It refuses while work is open under the new name.
//! 5. `confirm` ends the way back. It is done once the live broker refuses the former user, not once it was told to.
//!
//! Between `start` and the end of `rollback` or `confirm` the database reserves the name the node does not have
//! ([`records`]), so no other node takes it: the way back needs it, and what the broker keeps under it is deleted.
//!
//! The journal beside the database records what `start` found before it changes anything, so a run that was cut off is
//! undone from any point: every step of the way back sets a state rather than reversing a change. Which name the serving
//! node has is read from its address, never assumed. A rollback renames the node back and never restores the snapshot,
//! which would lose what the Hub did since; the snapshot is for a database that turns out damaged.
//!
//! An Agent that moved to the node's identity ([`node_wire`]) is that on NATS before and after: the rename then changes only
//! what people call the node, and restarts no Agent.
//!
//! A serving node of any other name keeps it, and only the NATS user rotates. One that is also the WireGuard hub is
//! refused: this command leaves the `vpn` role and `vpn.hub_node` alone.

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use orbit_hub_core::db::{
    self, hub_rename as records,
    nats_user::{self, Phase},
    node_wire, order_transports,
};
use orbit_hub_core::{EffectiveBroker, bus::Bus, nats_auth::Keys, presence};
use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE};
use serde::{Deserialize, Serialize};

use crate::hub_release::{self, broker_config};

pub(crate) const COMMAND: &str = "hub-rename";

/// Which way the serving node and the Hub's NATS user move.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    Forth,
    Back,
}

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
    orbit_hub_core::state::check_database(&database)?;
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
        health_url: hub_release::health_url(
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
    /// The way back began and did not finish.
    RollingBack,
    /// The Hub serves under its former identities again, both verified. Only what the broker keeps under the new name is
    /// left to delete.
    Restored,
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
    /// Whether `unit` runs, so that stopping it would interrupt the Hub.
    async fn hub_runs(&mut self, unit: &str) -> Result<bool>;
    async fn stop_hub(&mut self, unit: &str) -> Result<()>;
    /// Starts the Hub and waits until it serves.
    async fn start_hub(&mut self, unit: &str) -> Result<()>;
    async fn restart_agent(&mut self, unit: &str) -> Result<()>;
    /// Brings the config of the Hub's own broker to the users the stored phase admits; `restart` restarts the broker
    /// even when the config has them. False when another host runs the broker.
    async fn converge_broker(&mut self, restart: bool) -> Result<bool>;
    /// Whether the running broker lets in the user the Hub connects as in `phase`. An error when it does not say.
    async fn admits(&mut self, phase: Phase) -> Result<bool>;
    /// How many orders of the node that is `node` on NATS wait there, and how many its Agent took and has not finished.
    async fn unfinished_orders(&mut self, node: &str) -> Result<(u64, u64)>;
    /// Deletes the orders of `node` that wait.
    async fn drop_orders(&mut self, node: &str) -> Result<()>;
    /// Makes the durable consumer the Agent of `node` pulls its orders from.
    async fn add_node(&mut self, node: &str) -> Result<()>;
    /// Deletes what the broker keeps under the name `node`.
    async fn forget_node(&mut self, node: &str) -> Result<()>;
    /// Whether the Agent with `nats_key` is connected as one of `tokens` at the moment.
    async fn agent_connected(&mut self, tokens: &[String], nats_key: &str) -> Result<bool>;
    /// Waits until the Agent with `nats_key` is connected as one of `tokens`.
    async fn await_agent(&mut self, tokens: &[String], nats_key: &str) -> Result<()>;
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
            Some(Stage::Starting | Stage::RollingBack | Stage::Restored) => {
                bail!("hub_rename.interrupted: an earlier run was cut off; run rollback first")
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
        let (serving, conflicts, vpn_hub, handoff) = self
            .db(async move || {
                let renames = name != next;
                let conflicts = if renames {
                    records::conflicts(&name, &next, &address).await?
                } else {
                    Vec::new()
                };
                Ok((
                    records::serving(&name).await?,
                    conflicts,
                    renames && records::is_vpn_hub(&name).await?,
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
        ensure!(!vpn_hub, vpn_hub_refusal(&from));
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
            ensure!(
                serving.nats_key.is_some(),
                "hub_rename.no_agent: node {from}'s Agent has no NATS key"
            );
            agent = Some(Agent {
                env: self.agent_env.clone(),
                unit: self.agent_unit.clone(),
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
            Phase::Admitted if self.host.admits(Phase::Active).await? => "run start".to_owned(),
            Phase::Admitted => format!("{CONVERGE}, then run start"),
            Phase::Active | Phase::Retired => bail!(already(phase)),
        };
        Ok(format!("ready: {}; {next}", plan.subject()))
    }

    /// Whether the running broker admits exactly the users of `phase`: it lets each of them in and turns the other away.
    async fn broker_runs(&mut self, phase: Phase) -> Result<bool> {
        Ok(self.host.admits(Phase::Active).await? == phase.admits_hub()
            && self.host.admits(Phase::Legacy).await? == phase.admits_legacy())
    }

    /// Brings the broker to the users of the stored `phase` and asks the running broker whether it has them. A config
    /// that matches proves nothing: an earlier run may have been cut off before the restart. False when the broker of
    /// another host does not have them yet.
    async fn settle_broker(&mut self, phase: Phase) -> Result<bool> {
        let own = self.host.converge_broker(false).await?;
        if self.broker_runs(phase).await? {
            return Ok(true);
        }
        if !own {
            return Ok(false);
        }
        self.host.converge_broker(true).await?;
        ensure!(
            self.broker_runs(phase).await?,
            "the broker restarted on its new config, but does not admit exactly the Hub's {} user(s)",
            phase.as_str()
        );
        Ok(true)
    }

    async fn prepare(&mut self) -> Result<String> {
        self.refuse_open()?;
        self.inspect().await?;
        let before = nats_user::read_stored(&self.database)?;
        ensure!(!before.connects_as_hub(), already(before));
        self.set_phase(Phase::Admitted).await?;
        match self.settle_broker(Phase::Admitted).await {
            Ok(true) => Ok("the broker admits both NATS users; run start".into()),
            Ok(false) => Ok(format!(
                "another host runs the broker: {CONVERGE}, which restarts the broker, then run start"
            )),
            Err(err) => {
                // A broker that kept its previous users must not get others from the Hub's next release.
                if self
                    .host
                    .admits(Phase::Active)
                    .await
                    .is_ok_and(|admitted| !admitted)
                {
                    self.set_phase(before).await?;
                }
                Err(err.context("hub_rename.broker_failed: let the broker admit both users"))
            }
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
        ensure!(
            self.host.admits(Phase::Active).await?,
            "hub_rename.nats_not_admitted: the broker does not admit orbit-nats-user:hub yet; {CONVERGE}"
        );
        self.record(&mut journal, Stage::Starting)?;
        if let Err(err) = self.quiesce(&journal).await {
            // The Hub still serves as it did, so there is nothing to put back.
            self.db(records::finish).await?;
            self.record(&mut journal, Stage::RolledBack)?;
            return Err(err);
        }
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

    /// Reserves the new name, lets the serving Hub admit nothing more that involves the node, and refuses while
    /// something is open.
    async fn quiesce(&mut self, journal: &Journal) -> Result<()> {
        if journal.renames() {
            let (from, to) = (journal.from.clone(), journal.to.clone());
            self.db(async move || records::begin(&from, &to).await)
                .await
                .context("hub_rename.name_taken: reserve the new name")?;
        }
        self.refuse_operations(&journal.from).await?;
        if journal.agent.is_some() {
            let (waiting, taken) = self.unfinished_orders(&journal.from).await?;
            ensure!(
                waiting + taken == 0,
                "hub_rename.orders_open: {} order(s) for {} are not finished; try again once they are",
                waiting + taken,
                journal.from
            );
        }
        Ok(())
    }

    async fn cut_over(&mut self, journal: &mut Journal) -> Result<()> {
        self.host.stop_hub(&journal.unit).await?;
        // Only the Hub admits Operations and sends orders: what is open now stays all there is.
        self.refuse_operations(&journal.from).await?;
        self.refuse_taken_orders(journal, &journal.from).await?;
        journal.snapshot = Some(self.snapshot(&journal.from).await?);
        self.record(journal, Stage::Starting)?;
        self.verify_snapshot(journal).await?;

        self.shift(journal, Way::Forth).await?;
        set_names(journal, &journal.to)?;
        if journal.agent.is_some() && self.wire(&journal.to).await?.legacy.is_some() {
            self.host.add_node(&journal.to).await?;
        }
        self.host.start_hub(&journal.unit).await?;
        self.reconnect_agent(journal, &journal.to).await?;
        self.db(records::resume).await?;
        self.record(journal, Stage::Started)
    }

    /// Moves the node's records and the Hub's NATS user one way.
    async fn shift(&self, journal: &Journal, way: Way) -> Result<()> {
        let (phase, role) = match way {
            Way::Forth => (Phase::Active, HUB_ROLE),
            Way::Back => (Phase::Admitted, LEGACY_HUB_ROLE),
        };
        if !journal.renames() {
            return self.set_phase(phase).await;
        }
        let (mut old, mut new) = (journal.from.clone(), journal.to.clone());
        if way == Way::Back {
            std::mem::swap(&mut old, &mut new);
        }
        let role = journal.renames_role.then_some(role);
        let address = self.address.clone();
        self.db(async move || records::apply(&old, &new, &address, role, phase).await)
            .await
            .context("rename the serving node")
    }

    /// How many orders of `node` wait, and how many its Agent took and has not finished, on NATS and on the message bus. The
    /// records know those on the bus, whoever waited for them. The Hub asks the Agent what became of each while it serves; one
    /// that ends while the Hub is stopped still counts, until the Hub is back.
    async fn unfinished_orders(&mut self, node: &str) -> Result<(u64, u64)> {
        let (mut waiting, mut taken) = (0, 0);
        for token in self.wire(node).await?.ever() {
            let orders = self.host.unfinished_orders(&token).await?;
            waiting += orders.0;
            taken += orders.1;
        }
        let name = node.to_owned();
        let on_bus = self
            .db(async move || order_transports::unfinished_on(&name, chrono::Utc::now()).await)
            .await?;
        Ok((waiting, taken + on_bus))
    }

    /// Refuses while the node's Agent works on an order, with the Hub stopped. The orders it has not taken go: no
    /// Operation waits for them, and it must not take one while it changes its name.
    async fn refuse_taken_orders(&mut self, journal: &Journal, node: &str) -> Result<()> {
        if journal.agent.is_none() {
            return Ok(());
        }
        let (_, taken) = self.unfinished_orders(node).await?;
        ensure!(
            taken == 0,
            "hub_rename.orders_open: the Agent of {node} works on {taken} order(s); try again once they are finished"
        );
        if self.wire(node).await?.legacy.is_none() {
            // They are for the node's identity, which stays.
            return Ok(());
        }
        self.host.drop_orders(node).await
    }

    /// Brings the Agent of `node` back as who the node is on NATS now. One that is connected as that never left it and may be
    /// at work, so it is not restarted. So neither is one that moved to the node's identity, which a rename does not change.
    async fn reconnect_agent(&mut self, journal: &Journal, node: &str) -> Result<()> {
        let Some(agent) = &journal.agent else {
            return Ok(());
        };
        let nats_key = self.agent_key(node).await?;
        let tokens = self.wire(node).await?.ever();
        if self.host.agent_connected(&tokens, &nats_key).await? {
            return Ok(());
        }
        self.host.restart_agent(&agent.unit).await?;
        self.host.await_agent(&tokens, &nats_key).await
    }

    /// Who `node` is on NATS, as the records have it.
    async fn wire(&self, node: &str) -> Result<node_wire::Wire> {
        let name = node.to_owned();
        self.db(async move || node_wire::of(&name).await)
            .await?
            .with_context(|| format!("the Hub has no node {node}"))
    }

    /// The public nkey the Agent of `node` connects with.
    async fn agent_key(&self, node: &str) -> Result<String> {
        let name = node.to_owned();
        self.db(async move || records::serving(&name).await)
            .await?
            .and_then(|serving| serving.nats_key)
            .with_context(|| format!("node {node}'s Agent has no NATS key"))
    }

    /// The name the serving node has now, which is one of the journal's two.
    async fn current_name(&self, journal: &Journal) -> Result<String> {
        let address = self.address.clone();
        let name = self
            .db(async move || records::name_at(&address).await)
            .await?;
        match name {
            Some(name) if name == journal.from || name == journal.to => Ok(name),
            other => bail!(
                "hub_rename.other_host: {} is at ORBIT_SERVING_ADDRESS ({}), neither {} nor {}",
                other.as_deref().unwrap_or("no node"),
                self.address,
                journal.from,
                journal.to
            ),
        }
    }

    /// Refuses while work is open under the name `current`, which the serving node has now.
    async fn refuse_open_work(&mut self, journal: &Journal, current: &str) -> Result<()> {
        self.refuse_operations(current).await?;
        if journal.agent.is_some() {
            let (_, taken) = self.unfinished_orders(current).await?;
            ensure!(
                taken == 0,
                "hub_rename.orders_open: the Agent of {current} works on {taken} order(s); try again once they are \
                 finished"
            );
        }
        Ok(())
    }

    /// Refuses to take the new name away from the WireGuard hub.
    async fn refuse_reverse(&self, journal: &Journal) -> Result<()> {
        let to = journal.to.clone();
        let vpn_hub = self
            .db(async move || records::is_vpn_hub(&to).await)
            .await?;
        ensure!(!vpn_hub, vpn_hub_refusal(&journal.to));
        Ok(())
    }

    /// Brings every identity back to the ones the journal recorded, from wherever the move stopped. The broker keeps
    /// admitting both users, so the Hub's former one works at once and the next `start` needs no other `prepare`.
    ///
    /// It interrupts a serving Hub, or takes a name away, only while no work is open under the name the node has now,
    /// whichever of the two that is. It checks with the Hub serving, and again with the Hub stopped, which then serves
    /// again as it did. Once both identities are back ([`Stage::Restored`]), a repeat only cleans up.
    async fn put_back(&mut self, journal: &mut Journal) -> Result<()> {
        if journal.stage == Stage::Restored {
            return self.finish_rollback(journal).await;
        }
        let current = if journal.renames() {
            self.current_name(journal).await?
        } else {
            journal.from.clone()
        };
        let reverses = current != journal.from;
        let serves = self.host.hub_runs(&journal.unit).await?;
        if serves && self.untouched(journal, reverses).await? {
            return self.record(journal, Stage::RolledBack);
        }
        if serves || reverses {
            self.refuse_open_work(journal, &current).await?;
        }
        if reverses {
            self.refuse_reverse(journal).await?;
        }
        if serves {
            self.host.stop_hub(&journal.unit).await?;
        }
        let stage = journal.stage;
        let restored = async {
            if serves || reverses {
                self.refuse_open_work(journal, &current).await?;
            }
            if reverses {
                self.refuse_reverse(journal).await?;
                if journal.agent.is_some() && self.wire(&current).await?.legacy.is_some() {
                    self.host.drop_orders(&current).await?;
                }
            }
            self.record(journal, Stage::RollingBack)?;
            if reverses {
                self.shift(journal, Way::Back).await
            } else {
                self.set_phase(Phase::Admitted).await
            }
        };
        if let Err(err) = restored.await {
            self.record(journal, stage)?;
            self.host
                .start_hub(&journal.unit)
                .await
                .with_context(|| format!("start the Hub again after a refusal ({err:#})"))?;
            return Err(err);
        }
        set_names(journal, &journal.from)?;
        self.host.start_hub(&journal.unit).await?;
        self.reconnect_agent(journal, &journal.from).await?;
        self.record(journal, Stage::Restored)?;
        self.finish_rollback(journal).await
    }

    /// Whether the run was cut off before it changed anything: the Hub still runs as it did, and nothing is reserved.
    async fn untouched(&self, journal: &Journal, reverses: bool) -> Result<bool> {
        Ok(journal.stage == Stage::Starting
            && !reverses
            && nats_user::read_stored(&self.database)? == Phase::Admitted
            && self.db(records::reserved).await?.is_none())
    }

    /// What is left once the Hub serves under its former identities: admits Operations on the node again, and deletes
    /// what the broker keeps under the new name. It touches neither the Hub nor the Agent, which may be at work by now.
    async fn finish_rollback(&mut self, journal: &mut Journal) -> Result<()> {
        self.db(records::resume).await?;
        self.forget(&journal.to).await?;
        self.record(journal, Stage::RolledBack)
    }

    /// Deletes what the broker keeps under `name` and frees it. Only a name still reserved for the serving node is its
    /// own to clean up; any other may belong to another node by now.
    async fn forget(&mut self, name: &str) -> Result<()> {
        if self.db(records::reserved).await?.as_deref() == Some(name) {
            self.host.forget_node(name).await?;
            self.db(records::finish).await?;
        }
        Ok(())
    }

    async fn rollback(&mut self) -> Result<String> {
        let mut journal = match self.journal()? {
            Some(journal)
                if matches!(
                    journal.stage,
                    Stage::Starting | Stage::Started | Stage::RollingBack | Stage::Restored
                ) =>
            {
                journal
            }
            Some(journal) if matches!(journal.stage, Stage::Confirming | Stage::Confirmed) => {
                bail!(
                    "hub_rename.confirmed: the former NATS user is being retired, so there is no way back"
                )
            }
            _ => bail!("hub_rename.not_started: there is no move to roll back"),
        };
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
            Some(journal) if journal.stage != Stage::RolledBack => {
                bail!("hub_rename.interrupted: an earlier run was cut off; run rollback first")
            }
            _ => bail!("hub_rename.not_started: run start first"),
        };
        if journal.renames() {
            let current = self.current_name(&journal).await?;
            ensure!(
                current == journal.to,
                "hub_rename.interrupted: the serving node is {current} again; run rollback"
            );
        }
        if journal.stage == Stage::Started {
            self.host.hub_unit().await?;
            if journal.agent.is_some() {
                let nats_key = self.agent_key(&journal.to).await?;
                let tokens = self.wire(&journal.to).await?.ever();
                self.host.await_agent(&tokens, &nats_key).await?;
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
        match self.settle_broker(Phase::Retired).await {
            Ok(true) => {}
            Ok(false) => bail!(
                "hub_rename.retirement_pending: the broker still admits orbit-nats-user:gateway; {CONVERGE}, then run \
                 confirm again"
            ),
            Err(err) => {
                // The way back needs a broker that lets the former user in; anything else has to go on.
                if self
                    .host
                    .admits(Phase::Legacy)
                    .await
                    .is_ok_and(|admitted| admitted)
                {
                    self.set_phase(Phase::Active).await?;
                    self.record(&mut journal, Stage::Started)?;
                }
                return Err(err.context(
                    "hub_rename.broker_failed: retire orbit-nats-user:gateway; run confirm again",
                ));
            }
        }
        if journal.renames() {
            self.forget(&journal.from).await?;
        }
        self.record(&mut journal, Stage::Confirmed)?;
        Ok("orbit-nats-user:gateway is retired: the broker refuses it".into())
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
            hub_release::backup::vacuum(&copy)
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

fn vpn_hub_refusal(node: &str) -> String {
    format!(
        "hub_rename.vpn_hub: node {node} is also the WireGuard hub, whose role and settings name it; move the vpn role \
         to another node first (node:role:relocate)"
    )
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
        let out = hub_release::systemctl(&["show", "--property", name, "--value", unit]).await?;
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
                    orbit_http::read_bounded_json::<hub_release::Health>(response, 64 * 1024)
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
        let (unit, pid) = hub_release::running_unit().await?;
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

    async fn hub_runs(&mut self, unit: &str) -> Result<bool> {
        // A unit that is starting counts: it may resume work already.
        let state = self.property(unit, "ActiveState").await?;
        Ok(!["inactive", "failed"].contains(&state.as_str()))
    }

    async fn stop_hub(&mut self, unit: &str) -> Result<()> {
        hub_release::systemctl(&["stop", unit]).await?;
        Ok(())
    }

    async fn start_hub(&mut self, unit: &str) -> Result<()> {
        // A unit that failed too often would refuse to start.
        let _ = hub_release::systemctl(&["reset-failed", unit]).await;
        hub_release::systemctl(&["start", unit]).await?;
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
        hub_release::systemctl(&["restart", unit]).await?;
        Ok(())
    }

    async fn converge_broker(&mut self, restart: bool) -> Result<bool> {
        let (_, pid) = hub_release::running_unit().await?;
        let binary = std::env::current_exe()?;
        let applied = broker_config::apply_on_host(&binary, pid, &self.database, restart).await?;
        Ok(applied.is_some())
    }

    async fn admits(&mut self, phase: Phase) -> Result<bool> {
        let seed =
            zeroize::Zeroizing::new(Keys::from_seed(&self.seed)?.in_phase(phase).connect_seed());
        let ask = async {
            let mut ticks = tokio::time::interval(Duration::from_millis(500));
            loop {
                ticks.tick().await;
                let connected = async_nats::ConnectOptions::with_nkey(seed.to_string())
                    .name("orbit-hub-rename")
                    .connect(self.broker.hub_url())
                    .await;
                match connected {
                    Ok(_) => return true,
                    // Only the broker's own answer is a refusal. A broker that is restarting gives none.
                    Err(err)
                        if err.kind() == async_nats::ConnectErrorKind::AuthorizationViolation =>
                    {
                        return false;
                    }
                    Err(err) => tracing::debug!(%err, "the broker does not answer yet"),
                }
            }
        };
        tokio::time::timeout(BROKER_WINDOW, ask)
            .await
            .with_context(|| {
                format!(
                    "the broker at {} did not answer within {}s",
                    self.broker.hub_url(),
                    BROKER_WINDOW.as_secs()
                )
            })
    }

    async fn unfinished_orders(&mut self, node: &str) -> Result<(u64, u64)> {
        let (_, bus) = self.bus().await?;
        bus.unfinished_orders(node)
            .await
            .map_err(anyhow::Error::msg)
    }

    async fn drop_orders(&mut self, node: &str) -> Result<()> {
        let (_, bus) = self.bus().await?;
        bus.drop_orders(node).await.map_err(anyhow::Error::msg)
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

    async fn agent_connected(&mut self, tokens: &[String], nats_key: &str) -> Result<bool> {
        let client = self.connect(Phase::Active).await?;
        presence::agent_connected(&client, tokens, nats_key).await
    }

    async fn await_agent(&mut self, tokens: &[String], nats_key: &str) -> Result<()> {
        let client = self.connect(Phase::Active).await?;
        presence::await_agent(&client, tokens, nats_key, AGENT_WINDOW).await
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
