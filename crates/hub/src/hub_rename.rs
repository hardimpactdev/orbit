//! `orbit-hub hub-rename`: moves the Hub's serving node from the name `gateway` to `hub`.
//!
//! The name is an identity a live fleet depends on, so `node:update` keeps refusing the rename (`node.rename_managed`) and
//! this command does it on the Hub's own host, as root, in steps that each leave a working Hub:
//!
//! 1. `check` reads everything that can refuse the move and changes nothing.
//! 2. `start` cuts over. It reserves the new name, lets the Hub admit no more Operations that involve the node, and
//!    refuses while one is open. Then it stops the Hub, takes a snapshot of its database and verifies it, renames the node
//!    in one transaction, changes `ORBIT_SERVING_NODE` and the Agent's `ORBIT_NODE`, starts the Hub, and waits until the
//!    Agent has a certificate for the message bus under its new name. Only then the Hub admits such Operations again.
//!    Whatever fails puts everything back.
//! 3. `rollback` puts everything back too, until `confirm`. It refuses while work is open under the new name.
//! 4. `confirm` ends the way back and frees the former name.
//!
//! Between `start` and the end of `rollback` or `confirm` the database reserves the name the node does not have
//! ([`records`]), so no other node takes it: the way back needs it.
//!
//! The journal beside the database records what `start` found before it changes anything, so a run that was cut off is
//! undone from any point: every step of the way back sets a state rather than reversing a change. Which name the serving
//! node has is read from its address, never assumed. A rollback renames the node back and never restores the snapshot,
//! which would lose what the Hub did since; the snapshot is for a database that turns out damaged.
//!
//! A serving node of any other name keeps it. One that is also the WireGuard hub is refused: the `vpn` role and
//! `vpn.hub_node` name their node, and this command leaves both alone.

use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use orbit_hub_core::db::{self, hub_rename as records};
use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE};
use serde::{Deserialize, Serialize};

use crate::hub_release;

pub(crate) const COMMAND: &str = "hub-rename";

const USAGE: &str = "usage: orbit-hub hub-rename <check|start|rollback|confirm>

Moves the Hub's serving node from the name gateway to hub. Run it as root on the Hub's host with the
Hub's own environment and binary.

  check     report what stands in the way; change nothing
  start     rename the node and verify it; a failure puts everything back
  rollback  put everything back; possible until confirm
  confirm   free the former name; there is no way back
";

/// The name the serving node leaves, and the one it takes.
const FORMER: &str = LEGACY_HUB_ROLE;
const NEXT: &str = HUB_ROLE;

const SERVING_NODE: &str = "ORBIT_SERVING_NODE";
const AGENT_NODE: &str = "ORBIT_NODE";

/// The folder beside the Hub's database that holds the journal and the snapshots.
const STATE_DIR: &str = "hub-rename";

/// How long the restarted Hub has to serve `/health`: its start waits up to 15 seconds for the message bus and its nodes.
const HEALTH_WINDOW: Duration = Duration::from_secs(90);
/// How long one process has to serve it without a pause.
const HEALTH_STABLE: Duration = Duration::from_secs(3);
/// How long the restarted Agent has to get a certificate for the message bus. The Hub gives it one as soon as it serves.
const AGENT_WINDOW: Duration = Duration::from_secs(60);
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
        ["check", "start", "rollback", "confirm"].contains(&command),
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
    let host = System {
        health_url: hub_release::health_url(
            &std::env::var("ORBIT_LISTEN").unwrap_or_else(|_| "127.0.0.1:8080".into()),
        )?,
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
                "start" => rename.start().await,
                "rollback" => rename.rollback().await,
                _ => rename.confirm().await,
            }
        })
}

/// How far a move got. Everything before [`Stage::Confirmed`] can be put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// `start` began and did not finish.
    Starting,
    /// The Hub serves under the new name, verified.
    Started,
    /// The way back began and did not finish.
    RollingBack,
    RolledBack,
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
    to: String,
    /// The node holds the Hub's role under its former name, which follows.
    renames_role: bool,
    unit: String,
    hub_env: PathBuf,
    /// None when the node runs no Agent.
    agent: Option<Agent>,
    /// The Agent was told its new name, so it may run under it.
    agent_left: bool,
    snapshot: Option<Snapshot>,
}

/// What the move does on the Hub's host.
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

    /// Refuses while an earlier move is open, and once one is confirmed.
    fn refuse_open(&self) -> Result<()> {
        match self.journal()?.map(|journal| journal.stage) {
            None | Some(Stage::RolledBack) => Ok(()),
            Some(Stage::Starting | Stage::RollingBack) => {
                bail!("hub_rename.interrupted: an earlier run was cut off; run rollback first")
            }
            Some(Stage::Started) => bail!(
                "hub_rename.started: the Hub already serves under its new name; run confirm or rollback"
            ),
            Some(Stage::Confirmed) => bail!("hub_rename.confirmed: the move is done"),
        }
    }

    /// Everything that can refuse the move and does not pass by itself, read without a change.
    async fn inspect(&mut self) -> Result<Journal> {
        let unit = self.host.hub_unit().await?;
        let hub_env = self.host.hub_env(&unit).await?;
        let from = env_value(&hub_env, SERVING_NODE)?
            .with_context(|| format!("{} names no {SERVING_NODE}", hub_env.display()))?;
        ensure!(
            from == FORMER,
            "hub_rename.nothing_to_rename: the serving node is {from}, not {FORMER}"
        );
        let to = NEXT.to_owned();
        let (name, next, address) = (from.clone(), to.clone(), self.address.clone());
        let (serving, conflicts, vpn_hub) = self
            .db(async move || {
                Ok((
                    records::serving(&name).await?,
                    records::conflicts(&name, &next, &address).await?,
                    records::is_vpn_hub(&name).await?,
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
        let mut agent = None;
        if serving.agent {
            ensure!(
                env_value(&self.agent_env, AGENT_NODE)?.as_deref() == Some(from.as_str()),
                "hub_rename.no_agent: node {from} runs an Agent, but {} does not name it",
                self.agent_env.display()
            );
            ensure!(
                serving.node_key.is_some(),
                "hub_rename.no_agent: node {from}'s Agent has no key"
            );
            agent = Some(Agent {
                env: self.agent_env.clone(),
                unit: self.agent_unit.clone(),
            });
        }
        Ok(Journal {
            stage: Stage::Starting,
            renames_role: serving.role.as_deref() == Some(LEGACY_HUB_ROLE),
            from,
            to,
            unit,
            hub_env,
            agent,
            agent_left: false,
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
        self.refuse_operations(&plan.from).await?;
        Ok(format!(
            "ready: the serving node moves from {} to {}; run start",
            plan.from, plan.to
        ))
    }

    async fn start(&mut self) -> Result<String> {
        self.refuse_open()?;
        let mut journal = self.inspect().await?;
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
            "the Hub serves as {}. Check the fleet, then run confirm, or rollback to go back. The database from before \
             is at {}",
            journal.to,
            snapshot.map_or_else(String::new, |path| path.to_string())
        ))
    }

    /// Reserves the new name, lets the serving Hub admit nothing more that involves the node, and refuses while
    /// something is open.
    async fn quiesce(&self, journal: &Journal) -> Result<()> {
        let (from, to) = (journal.from.clone(), journal.to.clone());
        self.db(async move || records::begin(&from, &to).await)
            .await
            .context("hub_rename.name_taken: reserve the new name")?;
        self.refuse_operations(&journal.from).await
    }

    async fn cut_over(&mut self, journal: &mut Journal) -> Result<()> {
        self.host.stop_hub(&journal.unit).await?;
        // Only the Hub admits Operations: what is open now stays all there is.
        self.refuse_operations(&journal.from).await?;
        journal.snapshot = Some(self.snapshot(&journal.from).await?);
        self.record(journal, Stage::Starting)?;
        self.verify_snapshot(journal).await?;

        self.shift(journal, records::Way::Forth).await?;
        journal.agent_left = journal.agent.is_some();
        self.record(journal, Stage::Starting)?;
        set_names(journal, &journal.to)?;
        self.host.start_hub(&journal.unit).await?;
        self.reconnect_agent(journal, &journal.to).await?;
        self.db(records::resume).await?;
        self.record(journal, Stage::Started)
    }

    /// Moves the node's records one way.
    async fn shift(&self, journal: &Journal, way: records::Way) -> Result<()> {
        let (mut old, mut new) = (journal.from.clone(), journal.to.clone());
        let mut role = HUB_ROLE;
        if way == records::Way::Back {
            std::mem::swap(&mut old, &mut new);
            role = LEGACY_HUB_ROLE;
        }
        let role = journal.renames_role.then_some(role);
        let address = self.address.clone();
        self.db(async move || records::apply(way, &old, &new, &address, role).await)
            .await
            .context("rename the serving node")
    }

    /// Brings the Agent back as `node`. One that was never told another name may be at work, so it is not restarted. The Hub
    /// gives a certificate only to the Agent that signs with the node's key and names itself `node`.
    async fn reconnect_agent(&mut self, journal: &Journal, node: &str) -> Result<()> {
        let Some(agent) = journal.agent.as_ref().filter(|_| journal.agent_left) else {
            return Ok(());
        };
        let before = self.certified(node).await?;
        self.host.restart_agent(&agent.unit).await?;
        let mut ticks = tokio::time::interval(Duration::from_millis(500));
        let certified = async {
            loop {
                ticks.tick().await;
                let now = self.certified(node).await?;
                if now.is_some() && now != before {
                    return Ok(());
                }
            }
        };
        tokio::time::timeout(AGENT_WINDOW, certified)
            .await
            .with_context(|| {
                format!(
                    "the Agent did not ask the Hub for a certificate as {node} within {}s",
                    AGENT_WINDOW.as_secs()
                )
            })?
    }

    /// The end of the newest certificate the Agent of `node` got with the key the Hub records for it.
    async fn certified(&self, node: &str) -> Result<Option<String>> {
        let name = node.to_owned();
        self.db(async move || db::bus_access::newest(&name).await)
            .await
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

    /// Refuses to take the new name away from records that the way back would touch or meet.
    async fn refuse_reverse(&self, journal: &Journal) -> Result<()> {
        let (from, to) = (journal.from.clone(), journal.to.clone());
        let (vpn_hub, left) = self
            .db(async move || {
                Ok((
                    records::is_vpn_hub(&to).await?,
                    records::leftovers(&from).await?,
                ))
            })
            .await?;
        ensure!(!vpn_hub, vpn_hub_refusal(&journal.to));
        ensure!(
            left.is_empty(),
            "hub_rename.name_taken: {} is not free: {}. Remove it or give it another name first",
            journal.from,
            left.join(", ")
        );
        Ok(())
    }

    /// Brings the name back to the one the journal recorded, from wherever the move stopped.
    ///
    /// It interrupts a serving Hub, or takes a name away, only while no work is open under the name the node has now,
    /// whichever of the two that is. It checks with the Hub serving, and again with the Hub stopped, which then serves
    /// again as it did.
    async fn put_back(&mut self, journal: &mut Journal) -> Result<()> {
        let current = self.current_name(journal).await?;
        let reverses = current != journal.from;
        let serves = self.host.hub_runs(&journal.unit).await?;
        // Cut off before it changed anything: the Hub still runs as it did, and nothing is reserved.
        if serves
            && journal.stage == Stage::Starting
            && !reverses
            && self.db(records::reserved).await?.is_none()
        {
            return self.record(journal, Stage::RolledBack);
        }
        if serves || reverses {
            self.refuse_operations(&current).await?;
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
                self.refuse_operations(&current).await?;
            }
            if reverses {
                self.refuse_reverse(journal).await?;
            }
            self.record(journal, Stage::RollingBack)?;
            if reverses {
                self.shift(journal, records::Way::Back).await?;
            }
            Ok(())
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
        // Admits Operations on the node again, and frees the new name.
        self.free(&journal.to).await?;
        self.record(journal, Stage::RolledBack)
    }

    /// Ends the reservation of `name`. Only a name still reserved for the serving node is its own to free; any other may
    /// belong to another node by now.
    async fn free(&self, name: &str) -> Result<()> {
        if self.db(records::reserved).await?.as_deref() == Some(name) {
            self.db(records::finish).await?;
        }
        Ok(())
    }

    async fn rollback(&mut self) -> Result<String> {
        let mut journal = match self.journal()? {
            Some(journal) if journal.stage == Stage::Confirmed => {
                bail!("hub_rename.confirmed: the former name is free, so there is no way back")
            }
            Some(journal) if journal.stage != Stage::RolledBack => journal,
            _ => bail!("hub_rename.not_started: there is no move to roll back"),
        };
        self.put_back(&mut journal).await?;
        Ok(format!("the Hub serves as {} again", journal.from))
    }

    async fn confirm(&mut self) -> Result<String> {
        let mut journal = match self.journal()? {
            Some(journal) if journal.stage == Stage::Started => journal,
            Some(journal) if journal.stage == Stage::Confirmed => {
                return Ok("the move is already confirmed".into());
            }
            Some(journal) if journal.stage != Stage::RolledBack => {
                bail!("hub_rename.interrupted: an earlier run was cut off; run rollback first")
            }
            _ => bail!("hub_rename.not_started: run start first"),
        };
        let current = self.current_name(&journal).await?;
        ensure!(
            current == journal.to,
            "hub_rename.interrupted: the serving node is {current} again; run rollback"
        );
        self.host.hub_unit().await?;
        self.free(&journal.from).await?;
        self.record(&mut journal, Stage::Confirmed)?;
        Ok(format!("the name {} is free", journal.from))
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
            sha256: sha256_file(&path)?,
            path,
        })
    }

    /// Refuses to go on without a snapshot that is whole and holds the serving node under its former name.
    async fn verify_snapshot(&self, journal: &Journal) -> Result<()> {
        let verify = async {
            let snapshot = journal.snapshot.as_ref().context("there is none")?;
            ensure!(
                sha256_file(&snapshot.path)? == snapshot.sha256,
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

fn sha256_file(path: &Path) -> Result<String> {
    use sha2::Digest as _;

    let mut hash = sha2::Sha256::new();
    let mut file = fs::File::open(path).with_context(|| format!("read {}", path.display()))?;
    std::io::copy(&mut file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

/// Names the serving node `node` for the Hub and, when it runs one, its Agent.
fn set_names(journal: &Journal, node: &str) -> Result<()> {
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

/// This host.
struct System {
    health_url: String,
}

impl System {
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
}

#[cfg(test)]
#[path = "hub_rename_tests.rs"]
mod tests;
