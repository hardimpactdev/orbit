//! `orbit-hub broker-adopt` and `broker-unadopt`: adopt an installed NATS broker in place, and undo that record.
//!
//! `broker-adopt --node <name>` resolves the node, runs the read-only installed-broker probe
//! ([`orbit_hub_core::broker_probe::run_adoption`]) against the settings it would record, and only when all five
//! checks pass records the node's `nats` placement and those settings in one `BEGIN IMMEDIATE` transaction
//! ([`db::broker::adopt`]). A managed Linux node's Technician answers the probe's sealed `nats.inspect` call; the
//! agentless serving Hub, which runs no Technician, is read in this process
//! ([`orbit_hub_core::broker_probe::local_inspection`]). An agentless node that is not this serving Hub is refused:
//! reading a remote host over SSH is out of scope.
//!
//! `broker-unadopt --node <name>` puts back what the adoption recorded ([`db::broker::unadopt`]) when nothing changed
//! since.
//!
//! Neither command changes the broker: nothing installs packages, renders or writes a config or certificate, restarts
//! or signals `nats-server`, or touches `JetStream`. Neither starts a Gateway worker, builds a `Bus`, migrates the
//! database or goes through `node:add`, `node:role:add` or `node:converge`. The node record (its agent flag,
//! credentials, Tools and enrollment state) stays as it is.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use orbit_hub_core::broker_probe::{self, Adoption, Inputs, Report};
use orbit_hub_core::db;
use orbit_hub_core::db::broker::{BrokerOwner, BrokerSettings, NodeIdentity};
use orbit_hub_core::{EffectiveBroker, nats_auth, nats_config};

pub(crate) const ADOPT: &str = "broker-adopt";
pub(crate) const UNADOPT: &str = "broker-unadopt";

pub(crate) const ADOPT_USAGE: &str = "usage: orbit-hub broker-adopt --node <name> [--owner hub|external] \
     [--hub-url <url>] [--agent-url <url>] [--ca <root.pem>]";
pub(crate) const UNADOPT_USAGE: &str = "usage: orbit-hub broker-unadopt --node <name>";

/// `broker-adopt`'s arguments. Unset URLs default to the Hub's effective broker; an unset owner to `hub` for the
/// serving Hub and `external` for a managed node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AdoptArgs {
    pub node: String,
    pub owner: Option<BrokerOwner>,
    pub hub_url: Option<String>,
    pub agent_url: Option<String>,
    pub root_certificate: Option<PathBuf>,
}

impl AdoptArgs {
    pub(crate) fn parse(args: &[String]) -> anyhow::Result<Self> {
        let mut parsed = Self::default();
        let mut node = None;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || {
                args.next()
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!(ADOPT_USAGE))
            };
            match arg.as_str() {
                "--node" => node = Some(value()?),
                "--owner" => {
                    parsed.owner = Some(match value()?.as_str() {
                        "hub" => BrokerOwner::Hub,
                        "external" => BrokerOwner::External,
                        _ => anyhow::bail!(ADOPT_USAGE),
                    });
                }
                "--hub-url" => parsed.hub_url = Some(value()?),
                "--agent-url" => parsed.agent_url = Some(value()?),
                "--ca" => parsed.root_certificate = Some(PathBuf::from(value()?)),
                _ => anyhow::bail!(ADOPT_USAGE),
            }
        }
        parsed.node = node
            .filter(|n| orbit_proto::is_subject_token(n))
            .ok_or_else(|| anyhow::anyhow!(ADOPT_USAGE))?;
        Ok(parsed)
    }
}

pub(crate) fn parse_unadopt(args: &[String]) -> anyhow::Result<String> {
    match args {
        [flag, node] if flag == "--node" && orbit_proto::is_subject_token(node) => Ok(node.clone()),
        _ => anyhow::bail!(UNADOPT_USAGE),
    }
}

/// The Hub's serving host, from `ORBIT_SERVING_NODE` and `ORBIT_SERVING_ADDRESS`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ServingHub {
    pub node: Option<String>,
    pub address: Option<String>,
}

impl ServingHub {
    fn from_env() -> Self {
        Self {
            node: std::env::var("ORBIT_SERVING_NODE").ok(),
            address: std::env::var("ORBIT_SERVING_ADDRESS").ok(),
        }
    }
}

/// How the node's broker host is read, from its record: a managed Linux node through its Technician, the agentless
/// serving Hub locally. Refuses every other node with a `broker.adopt_*` code.
pub(crate) fn host_read(identity: &NodeIdentity, serving: &ServingHub) -> anyhow::Result<Adoption> {
    let node = &identity.name;
    anyhow::ensure!(
        identity.platform == "linux",
        "broker.adopt_not_linux: node {node} is a {} node; only a Linux node runs the broker",
        identity.platform
    );
    if identity.agent {
        anyhow::ensure!(
            identity.seal_key.is_some(),
            "broker.adopt_not_checked_in: node {node}'s Technician has not checked in, so it cannot be asked"
        );
        return Ok(Adoption {
            node: node.clone(),
            local: false,
            seal_key: identity.seal_key.clone(),
        });
    }
    let this_hub = serving.node.as_deref() == Some(node.as_str())
        && serving
            .address
            .as_deref()
            .is_some_and(|address| identity.wireguard_ip.as_deref() == Some(address));
    anyhow::ensure!(
        this_hub,
        "broker.adopt_remote_agentless: node {node} runs no Technician and is not this serving Hub \
         (ORBIT_SERVING_NODE and ORBIT_SERVING_ADDRESS); run broker-adopt on that host's own Hub, since reading a \
         remote agentless host is not supported"
    );
    Ok(Adoption {
        node: node.clone(),
        local: true,
        seal_key: None,
    })
}

/// Runs `work` on the Gateway's database at `db_path`, without migrating it. `read_only` opens it read-only.
fn on_database<T: 'static>(
    db_path: &Path,
    read_only: bool,
    work: impl AsyncFnOnce() -> laravel::Result<T>,
) -> anyhow::Result<T> {
    anyhow::ensure!(
        db_path.exists(),
        "no Gateway database at {}; set ORBIT_DB",
        db_path.display()
    );
    let app = crate::app::offline_tool(db_path, read_only);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async move || {
            schema_ready().await?;
            work().await
        }))
        .map_err(|err| anyhow::anyhow!("{err}"))
}

/// Refuses a database this release's Gateway has not migrated yet: the commands never migrate it themselves.
async fn schema_ready() -> laravel::Result<()> {
    let ready = db::sql(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('hub_broker_settings') WHERE name = 'adopted_at')
            AND EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'node_roles_single_nats')",
    )?
    .scalar::<bool>()
    .await?
    .unwrap_or(false);
    if ready {
        Ok(())
    } else {
        Err(laravel::Error::msg(
            "broker.adopt_schema: the Hub database predates broker adoption; start this release's Gateway once so \
             it migrates, then run the command again",
        ))
    }
}

/// What `broker-adopt` prints: the probe's report, and what was recorded when it passed.
#[derive(Debug)]
pub(crate) struct AdoptOutcome {
    pub report: Report,
    pub recorded: Option<db::broker::Adopted>,
    pub secrets: Vec<String>,
}

impl AdoptOutcome {
    pub(crate) fn render(&self) -> String {
        let mut out = self.report.render(&self.secrets);
        let line = match self.recorded {
            Some(db::broker::Adopted::Recorded { placement_created }) => serde_json::json!({
                "adopted": true, "node": self.report.node, "placement_created": placement_created,
            }),
            Some(db::broker::Adopted::Unchanged) => serde_json::json!({
                "adopted": true, "node": self.report.node, "unchanged": true,
            }),
            None => serde_json::json!({"adopted": false, "node": self.report.node}),
        };
        out.push_str(&line.to_string());
        out.push('\n');
        out
    }

    pub(crate) fn adopted(&self) -> bool {
        self.recorded.is_some()
    }
}

/// `broker-adopt`.
pub(crate) fn adopt(args: &[String]) -> anyhow::Result<AdoptOutcome> {
    let args = AdoptArgs::parse(args)?;
    let db_path = PathBuf::from(std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into()));
    let seed = zeroize::Zeroizing::new(
        std::env::var("ORBIT_NATS_SEED").context("ORBIT_NATS_SEED is required")?,
    );
    let keys = nats_auth::Keys::from_seed(&seed)?.in_phase(db::nats_user::read_stored(&db_path)?);
    let secrets = vec![seed.to_string(), keys.connect_seed()];
    let effective = EffectiveBroker::resolve(
        &db_path,
        std::env::var("ORBIT_NATS_URL").ok(),
        std::env::var("ORBIT_AGENT_NATS_URL").ok(),
    )?;
    let subject_prefix = std::env::var("ORBIT_SUBJECT_PREFIX")
        .unwrap_or_else(|_| orbit_proto::DEFAULT_SUBJECT_PREFIX.to_owned());
    anyhow::ensure!(
        orbit_proto::is_subject_token(&subject_prefix),
        "ORBIT_SUBJECT_PREFIX must be a single NATS subject token"
    );
    let environment = Inputs {
        db_path,
        broker: effective,
        keys,
        subject_prefix,
        realtime_url: nats_config::realtime_url()?,
        root_certificate: None,
    };
    adopt_with(args, environment, &ServingHub::from_env(), secrets)
}

/// `broker-adopt` with its environment read (`environment.broker` being the Hub's effective broker): resolve, probe
/// read-only, and record only after the probe passed.
pub(crate) fn adopt_with(
    args: AdoptArgs,
    environment: Inputs,
    serving: &ServingHub,
    secrets: Vec<String>,
) -> anyhow::Result<AdoptOutcome> {
    let db_path = environment.db_path.clone();
    let db_path = db_path.as_path();
    let effective = &environment.broker;
    let node = args.node.clone();
    let identity = on_database(db_path, true, async move || {
        db::broker::node_identity(&node).await
    })?
    .ok_or_else(|| anyhow::anyhow!("broker.adopt_node_missing: no node {}", args.node))?;
    let adoption = host_read(&identity, serving)?;
    let owner = args.owner.unwrap_or(if adoption.local {
        BrokerOwner::Hub
    } else {
        BrokerOwner::External
    });
    let settings = BrokerSettings::new(
        owner,
        args.hub_url.as_deref().unwrap_or(effective.hub_url()),
        args.agent_url.as_deref().unwrap_or(effective.agent_url()),
    )?;
    let inputs = Inputs {
        broker: EffectiveBroker::from_stored(&settings),
        root_certificate: args.root_certificate,
        ..environment
    };
    let local: &broker_probe::LocalRead = &broker_probe::local_inspection;
    let report = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(broker_probe::run_adoption(&inputs, &adoption, Some(local)));
    if !report.passed {
        return Ok(AdoptOutcome {
            report,
            recorded: None,
            secrets,
        });
    }
    let recorded = on_database(db_path, false, async move || {
        db::broker::adopt(&identity, &settings, chrono::Utc::now())
            .await
            .map_err(laravel::Error::from)
    })?;
    Ok(AdoptOutcome {
        report,
        recorded: Some(recorded),
        secrets,
    })
}

/// `broker-unadopt`: the JSON line it prints.
pub(crate) fn unadopt(args: &[String]) -> anyhow::Result<String> {
    let node = parse_unadopt(args)?;
    let db_path = PathBuf::from(std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into()));
    unadopt_at(&db_path, node)
}

pub(crate) fn unadopt_at(db_path: &Path, node: String) -> anyhow::Result<String> {
    let name = node.clone();
    let undone = on_database(db_path, false, async move || {
        db::broker::unadopt(&name)
            .await
            .map_err(laravel::Error::from)
    })?;
    Ok(serde_json::json!({
        "unadopted": true,
        "node": node,
        "placement_removed": undone.placement_removed,
        "settings": undone.restored.as_ref().map_or("removed", |_| "restored"),
    })
    .to_string()
        + "\n")
}

#[cfg(test)]
#[path = "broker_adopt_tests.rs"]
mod tests;
