//! The Orbit node agent: one binary. `observer` reports node state and events; `executor` carries out actions.

mod credentials;
mod executor;
mod observer;

use anyhow::Context;
use chrono::{DateTime, Utc};
use orbit_proto::{
    DEFAULT_AGENT_UNIT, DEFAULT_NAME_PREFIX, DEFAULT_SUBJECT_PREFIX, is_name_prefix,
    is_subject_token, subject,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Config {
    pub nats_url: String,
    /// `ORBIT_NATS_CREDENTIALS`: the file with the node's NATS nkey seed.
    pub nats_credentials: std::path::PathBuf,
    pub node: String,
    pub subject_prefix: String,
    pub agent_unit: String,
    pub roles: executor::roles::Settings,
}

impl Config {
    fn from_env() -> anyhow::Result<Self> {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        let port = |name: &str, default: u16| -> anyhow::Result<u16> {
            match std::env::var(name) {
                Ok(v) => v
                    .parse()
                    .ok()
                    .filter(|p| *p > 0)
                    .with_context(|| format!("{name} must be a port number")),
                Err(_) => Ok(default),
            }
        };
        let opt_str = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let prefix = var("ORBIT_NAME_PREFIX", DEFAULT_NAME_PREFIX);
        Ok(Self {
            roles: executor::roles::Settings {
                http_port: orbit_proto::role_settings::DEFAULT_CADDY_HTTP_PORT,
                https_port: orbit_proto::role_settings::DEFAULT_CADDY_HTTPS_PORT,
                websocket_port: port("ORBIT_WEBSOCKET_PORT", 8790)?,
                postgres_port: port("ORBIT_POSTGRES_PORT", 5432)?,
                mailpit_smtp_port: orbit_proto::role_settings::DEFAULT_MAILPIT_SMTP_PORT,
                mailpit_ui_port: orbit_proto::role_settings::DEFAULT_MAILPIT_UI_PORT,
                state: format!("/var/lib/{prefix}/agent"),
                instance_proxy: opt_str("ORBIT_INSTANCE_PROXY"),
                instance_project: None,
                instance_pool: None,
                zfs_parent_dataset: None,
                zfs_arc_max: None,
                role_settings: None,
                agent: executor::roles::AgentBinary::current()
                    .context("read the running agent binary")?,
                prefix,
            },
            nats_url: var("ORBIT_NATS_URL", "nats://127.0.0.1:4222"),
            nats_credentials: std::env::var_os("ORBIT_NATS_CREDENTIALS")
                .context(
                    "ORBIT_NATS_CREDENTIALS is required: the file with the node's NATS nkey seed",
                )?
                .into(),
            node: std::env::var("ORBIT_NODE").context("ORBIT_NODE is required")?,
            subject_prefix: var("ORBIT_SUBJECT_PREFIX", DEFAULT_SUBJECT_PREFIX),
            agent_unit: var("ORBIT_AGENT_UNIT", DEFAULT_AGENT_UNIT),
        })
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            is_subject_token(&self.node),
            "ORBIT_NODE must be a single NATS subject token"
        );
        anyhow::ensure!(
            is_subject_token(&self.subject_prefix),
            "ORBIT_SUBJECT_PREFIX must be a single NATS subject token"
        );
        anyhow::ensure!(
            is_name_prefix(&self.roles.prefix),
            "ORBIT_NAME_PREFIX must be 1-26 lowercase letters, digits or hyphens, starting with a letter"
        );
        anyhow::ensure!(
            executor::node_remove::valid_unit_name(&self.agent_unit),
            "ORBIT_AGENT_UNIT must be a systemd unit name"
        );
        Ok(())
    }
}

fn main() -> anyhow::Result<std::process::ExitCode> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    // The agent Tool's swap and node.remove finish run this binary in their own transient units.
    let args: Vec<_> = std::env::args_os().collect();
    if let [_, mode, plan] = args.as_slice() {
        if mode == executor::agent_install::SWAP_ARG {
            return Ok(executor::agent_install::swap::main(std::path::Path::new(
                plan,
            )));
        }
        if mode == executor::node_remove::FINISH_ARG {
            return Ok(executor::node_remove::finish_main(std::path::Path::new(
                plan,
            )));
        }
    }
    tokio::runtime::Runtime::new()?.block_on(serve())?;
    Ok(std::process::ExitCode::SUCCESS)
}

async fn serve() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    config.validate()?;
    let started_at: DateTime<Utc> = Utc::now();
    let agent_env = std::path::PathBuf::from(format!("{}/agent.env", config.roles.etc()));
    if executor::role::seed_role_settings_if_missing(&config.roles, &agent_env, |key| {
        std::env::var(key).ok()
    })
    .map_err(anyhow::Error::msg)
    .context("seed role-settings.json from agent.env")?
    {
        tracing::info!(
            path = %config.roles.role_settings_path(),
            "seeded role-settings.json from agent.env"
        );
    }
    let seal = std::sync::Arc::new(credentials::seal_key(&credentials::seal_key_path(
        &config.roles.state,
    ))?);
    // The node's own nkey; its NATS user may receive replies only under its own inbox prefix.
    let client =
        async_nats::ConnectOptions::with_nkey(credentials::nats_seed(&config.nats_credentials)?)
            .custom_inbox_prefix(subject::inbox(&config.node))
            .name(format!("orbit-agent {}", config.node))
            .connect(&config.nats_url)
            .await
            .with_context(|| format!("connect to NATS at {}", config.nats_url))?;
    tracing::info!(
        node = %config.node,
        nats = %config.nats_url,
        subjects = %config.subject_prefix,
        unit = %config.agent_unit,
        names = %config.roles.prefix,
        "orbit-agent started"
    );

    // Presence and state are raw puts on the node's own KV keys; the node holds no JetStream API.
    let js = async_nats::jetstream::new(client.clone());
    let observer = tokio::spawn(observer::run(
        js.clone(),
        orbit_proto::kv::presence_subject(&config.subject_prefix, &config.node),
        observer::Facts::read(&config.node, started_at, &config.roles, seal.public()),
    ));
    let logs = {
        let (prefix, node) = (config.subject_prefix.clone(), config.node.clone());
        executor::logs::Hub::start(client.clone(), move |stream| {
            subject::log_stream(&prefix, &node, stream)
        })
    };
    // Reverb's boots and reports reach the node through its Caddy; the listener waits for the websocket role.
    {
        let (settings, client, subject, runtime) = (
            config.roles.clone(),
            client.clone(),
            subject::websocket_runtime(&config.subject_prefix, &config.node),
            tokio::runtime::Handle::current(),
        );
        std::thread::Builder::new()
            .name("websocket-runtime".into())
            .spawn(move || observer::websocket_runtime::serve(settings, client, subject, runtime))
            .context("start the websocket runtime listener")?;
    }
    // The vpn node's private DNS; it serves the saved zone again after a restart.
    let dns = executor::vpn::dns::Dns::start(
        tokio::runtime::Handle::current(),
        &config.roles.state,
        executor::vpn::dns::PORT,
    );
    // Ended Schedule runs in the Instance containers, for the Gateway's run records.
    tokio::spawn(observer::schedule_runs::run(
        client.clone(),
        config.subject_prefix.clone(),
        config.node.clone(),
        config.roles.clone(),
    ));
    let session_key = observer::state::SessionKey::new().context("read /dev/urandom")?;
    let changed = std::sync::Arc::new(tokio::sync::Notify::new());
    let state = tokio::spawn(observer::state::run(
        js,
        orbit_proto::kv::node_state_subject(&config.subject_prefix, &config.node),
        config.roles.clone(),
        config.node.clone(),
        session_key.clone(),
        changed.clone(),
    ));
    // The results journal: `ORBIT_AGENT_JOURNAL`, or `journal` in the agent's state folder.
    let journal_dir = std::path::PathBuf::from(
        std::env::var("ORBIT_AGENT_JOURNAL")
            .unwrap_or_else(|_| format!("{}/journal", config.roles.state)),
    );
    let ctx = executor::Context {
        started_at,
        node: config.node.clone(),
        session_key,
        agent_unit: config.agent_unit,
        nats_credentials: config.nats_credentials,
        journal_dir: journal_dir.clone(),
        roles: config.roles,
        nats: Some(executor::Nats {
            client: client.clone(),
            runtime: tokio::runtime::Handle::current(),
        }),
        subject_prefix: config.subject_prefix.clone(),
        logs,
        dns,
    };
    executor::firewall::restore(&ctx);
    let journal = executor::journal::Journal::open(&journal_dir)
        .with_context(|| format!("open the results journal {}", journal_dir.display()))?;
    match journal.prune() {
        Ok(0) => {}
        Ok(n) => tracing::info!(results = n, "pruned old journal results"),
        Err(err) => tracing::warn!(%err, "journal prune failed"),
    }
    let ctx = std::sync::Arc::new(ctx);
    // The Gateway's calls: fast reads over request/reply, answered beside the orders.
    let calls = {
        let (client, prefix, node, seal, ctx) = (
            client.clone(),
            config.subject_prefix.clone(),
            config.node.clone(),
            std::sync::Arc::clone(&seal),
            std::sync::Arc::clone(&ctx),
        );
        tokio::spawn(async move {
            let handler = std::sync::Arc::new(executor::calls::Calls(ctx));
            orbit_proto::rpc::serve(client, &prefix, &node, seal, handler).await?;
            Err::<(), _>(anyhow::anyhow!("the call subscription ended"))
        })
    };
    let executor = tokio::spawn(executor::bus::run(
        executor::bus::Bus {
            client: client.clone(),
            prefix: config.subject_prefix.clone(),
            node: config.node.clone(),
            journal,
            changed,
            running: executor::bus::Running::default(),
            seal,
        },
        ctx,
    ));

    tokio::select! {
        res = observer => res??,
        res = state => res??,
        res = executor => res??,
        res = calls => res??,
        _ = tokio::signal::ctrl_c() => tracing::info!("shutting down"),
    }
    Ok(())
}
