//! The Orbit Gateway: HTTP API, MCP, SQLite state and auth. Runs on the gateway node's host.

mod api;
mod app;
mod bootstrap;
mod bus;
mod converge;
mod db;
mod extensions;
mod firewall;
mod github;
mod heartbeats;
mod import;
mod logs;
mod mcp;
mod nats_auth;
mod operations;
mod realtime;
mod redact;
mod schedule_runs;
mod secret;
mod source;
mod ssh;

use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context;

#[derive(Clone)]
pub struct Config {
    pub nats_url: String,
    pub subject_prefix: String,
    pub db_path: String,
    pub listen: String,
    pub token: String,
    pub node_add_timeout_secs: i64,
    pub domain_suffix: String,
    /// `ORBIT_CONN_PORTS`, `first-last`: the node ports the Instances' Conn Servers are published on.
    pub conn_ports: (u16, u16),
    pub bootstrap: bootstrap::Settings,
    /// `ORBIT_NATS_SEED`: the Gateway's NATS keys come from it.
    pub nats_seed: String,
    /// `ORBIT_REALTIME_URL`: the NATS URL API clients subscribe to record events on, such as
    /// `wss://gateway.omega:4223`. None when unset.
    pub realtime_url: Option<String>,
    /// The origin nodes reach the Gateway's API on, such as `http://10.6.0.1:8080`: a Route's wake handler sends a
    /// sleeping Instance's visit there.
    pub gateway_url: String,
    /// `ORBIT_GITHUB_API_URL`: GitHub's REST API, `https://api.github.com` unless set.
    pub github_api: String,
    /// Idle sleep and schedule-wake configuration (`ORBIT_HIBERNATION_*`).
    pub hibernation: operations::hibernation::HibernationConfig,
}

/// `ORBIT_NATS_SEED`, required: the Gateway's NATS user and the auth callout's issuer.
fn nats_seed() -> anyhow::Result<String> {
    let seed = std::env::var("ORBIT_NATS_SEED").context("ORBIT_NATS_SEED is required")?;
    nats_auth::Keys::from_seed(&seed)?;
    Ok(seed)
}

/// `first-last`, two ports from 1024 up with `first <= last` (Orbit's T3 ports are 3800-3999).
fn conn_ports(value: &str) -> anyhow::Result<(u16, u16)> {
    let parsed = value
        .split_once('-')
        .and_then(|(a, b)| Some((a.trim().parse::<u16>().ok()?, b.trim().parse::<u16>().ok()?)));
    match parsed {
        Some((first, last)) if 1024 <= first && first <= last => Ok((first, last)),
        _ => anyhow::bail!(
            "ORBIT_CONN_PORTS must be first-last, ports from 1024 up, such as 3800-3999"
        ),
    }
}

impl Config {
    fn from_env() -> anyhow::Result<Self> {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        let token = std::env::var("ORBIT_TOKEN").context("ORBIT_TOKEN is required")?;
        anyhow::ensure!(!token.is_empty(), "ORBIT_TOKEN must not be empty");
        let nats_url = var("ORBIT_NATS_URL", "nats://127.0.0.1:4222");
        let subject_prefix = var("ORBIT_SUBJECT_PREFIX", orbit_proto::DEFAULT_SUBJECT_PREFIX);
        let prefix = var("ORBIT_NAME_PREFIX", orbit_proto::DEFAULT_NAME_PREFIX);
        let listen = var("ORBIT_LISTEN", "127.0.0.1:8080");
        Ok(Self {
            bootstrap: bootstrap::Settings {
                agent_nats_url: var("ORBIT_AGENT_NATS_URL", &nats_url),
                subject_prefix: subject_prefix.clone(),
                key_dir: var("ORBIT_SSH_KEY_DIR", &format!("/etc/{prefix}/ssh")).into(),
                prefix,
            },
            nats_url,
            subject_prefix,
            db_path: var("ORBIT_DB", "orbit.db"),
            listen: listen.clone(),
            token,
            node_add_timeout_secs: var("ORBIT_NODE_ADD_TIMEOUT_SECS", "600")
                .parse()
                .context("ORBIT_NODE_ADD_TIMEOUT_SECS must be a number of seconds")?,
            domain_suffix: var("ORBIT_DOMAIN_SUFFIX", "orbit"),
            conn_ports: conn_ports(&var("ORBIT_CONN_PORTS", "3800-3999"))?,
            nats_seed: nats_seed()?,
            realtime_url: std::env::var("ORBIT_REALTIME_URL")
                .ok()
                .filter(|u| !u.is_empty()),
            gateway_url: var("ORBIT_GATEWAY_URL", &format!("http://{listen}")),
            github_api: var("ORBIT_GITHUB_API_URL", github::DEFAULT_API),
            hibernation: operations::hibernation::HibernationConfig {
                enabled: operations::hibernation::HibernationConfig::parse_enabled(&var(
                    "ORBIT_HIBERNATION_CONTAINER_SLEEP",
                    "true",
                ))
                .map_err(anyhow::Error::msg)?,
                idle_seconds: var(
                    "ORBIT_HIBERNATION_IDLE_SECONDS",
                    &operations::hibernation::DEFAULT_IDLE_SECONDS.to_string(),
                )
                .parse()
                .ok()
                .filter(|s: &i64| *s > 0)
                .context("ORBIT_HIBERNATION_IDLE_SECONDS must be a positive number of seconds")?,
                sweep_seconds: var(
                    "ORBIT_HIBERNATION_SWEEP_SECONDS",
                    &operations::hibernation::DEFAULT_SWEEP_SECONDS.to_string(),
                )
                .parse()
                .ok()
                .filter(|s: &u64| *s > 0)
                .context("ORBIT_HIBERNATION_SWEEP_SECONDS must be a positive number of seconds")?,
                schedule_tick_seconds: var(
                    "ORBIT_HIBERNATION_SCHEDULE_TICK_SECONDS",
                    &operations::hibernation::DEFAULT_SCHEDULE_TICK_SECONDS.to_string(),
                )
                .parse()
                .ok()
                .filter(|s: &u64| *s > 0)
                .context(
                    "ORBIT_HIBERNATION_SCHEDULE_TICK_SECONDS must be a positive number of seconds",
                )?,
            },
        })
    }

    fn validate(&self) -> anyhow::Result<()> {
        app::listen_address(&self.listen)?;
        anyhow::ensure!(
            orbit_proto::is_subject_token(&self.subject_prefix),
            "ORBIT_SUBJECT_PREFIX must be a single NATS subject token"
        );
        anyhow::ensure!(
            api::valid_domain_suffix(&self.domain_suffix),
            "ORBIT_DOMAIN_SUFFIX must be a domain such as orbit or omega"
        );
        anyhow::ensure!(
            orbit_proto::is_name_prefix(&self.bootstrap.prefix),
            "ORBIT_NAME_PREFIX must be 1-26 lowercase letters, digits or hyphens, starting with a letter"
        );
        if let Some(url) = &self.realtime_url {
            anyhow::ensure!(
                ["nats://", "tls://", "ws://", "wss://"]
                    .iter()
                    .any(|scheme| url.starts_with(scheme))
                    && !url.contains(|c: char| c.is_whitespace() || c.is_control()),
                "ORBIT_REALTIME_URL must be a nats, tls, ws or wss URL"
            );
        }
        let url = &self.bootstrap.agent_nats_url;
        anyhow::ensure!(
            ["nats://", "tls://", "ws://", "wss://"]
                .iter()
                .any(|scheme| url.starts_with(scheme))
                && !url.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\''),
            "ORBIT_AGENT_NATS_URL must be a nats, tls, ws or wss URL"
        );
        anyhow::ensure!(
            ["https://", "http://"]
                .iter()
                .any(|scheme| self.github_api.starts_with(scheme))
                && !self
                    .github_api
                    .contains(|c: char| c.is_whitespace() || c.is_control()),
            "ORBIT_GITHUB_API_URL must be an http or https URL"
        );
        anyhow::ensure!(
            self.bootstrap.key_dir.is_absolute(),
            "ORBIT_SSH_KEY_DIR must be an absolute path"
        );
        anyhow::ensure!(
            api::routes::normalize_upstream(&self.gateway_url).is_some(),
            "ORBIT_GATEWAY_URL must be an http:// or https:// origin such as http://10.6.0.1:8080"
        );
        Ok(())
    }
}

/// Shared state for HTTP handlers and background loops.
#[derive(Clone)]
pub struct AppState {
    pub nats: async_nats::Client,
    /// The orders and receipts streams.
    pub bus: Arc<bus::Bus>,
    /// The NATS subject prefix shared with every agent.
    pub subject_prefix: Arc<str>,
    pub token: Arc<str>,
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// How long node.add waits for the node's first heartbeat.
    pub node_add_timeout: chrono::TimeDelta,
    /// The domain every private Route ends in (`ORBIT_DOMAIN_SUFFIX`), such as `orbit`.
    pub domain_suffix: Arc<str>,
    /// The node ports the Instances' Conn Servers are published on (`ORBIT_CONN_PORTS`).
    pub conn_ports: (u16, u16),
    /// The newest state each node reported.
    pub node_states: converge::NodeStates,
    /// Nodes a converge, role change or Tool change holds.
    pub node_locks: converge::NodeLocks,
    /// node:add's SSH step.
    pub bootstrap: Arc<dyn bootstrap::Bootstrap>,
    /// The Gateway's NATS user and the auth callout's issuer.
    pub nats_keys: Arc<nats_auth::Keys>,
    /// The newest heartbeat each node sent.
    pub agents: heartbeats::Agents,
    /// Where API clients subscribe to record events (`ORBIT_REALTIME_URL`).
    pub realtime_url: Option<Arc<str>>,
    /// `ORBIT_GATEWAY_URL`: where a Route's wake handler sends a sleeping Instance's visit.
    pub gateway_url: Arc<str>,
    /// Every node's open live log streams.
    pub log_streams: logs::Streams,
    /// GitHub's REST API (`ORBIT_GITHUB_API_URL`).
    pub github_api: Arc<str>,
    /// Deduplicates concurrent wakes and enforces production's 10 s hold / 30 s failed-wake cooldown.
    pub wakes: operations::power::WakeTracker,
    /// Idle sleep configuration and per-Instance swap-full cooldowns.
    pub hibernation: operations::hibernation::HibernationState,
}

impl AppState {
    /// Connects to NATS as the Gateway's own nkey user.
    pub async fn connect(config: &Config) -> anyhow::Result<Self> {
        let nats_keys = nats_auth::Keys::from_seed(&config.nats_seed)?;
        let nats = async_nats::ConnectOptions::with_nkey(nats_keys.gateway_seed())
            .name("orbit-gateway")
            .connect(&config.nats_url)
            .await
            .with_context(|| format!("connect to NATS at {}", config.nats_url))?;
        let ssh = bootstrap::SshBootstrap::new(config.bootstrap.clone())
            .await
            .map_err(anyhow::Error::msg)
            .context("load the Gateway's SSH key (<ORBIT_SSH_KEY_DIR>/gateway)")?;
        Ok(Self {
            nats_keys: Arc::new(nats_keys),
            bus: Arc::new(bus::Bus::new(nats.clone(), &config.subject_prefix)),
            nats,
            subject_prefix: config.subject_prefix.as_str().into(),
            token: config.token.as_str().into(),
            started_at: chrono::Utc::now(),
            node_add_timeout: chrono::TimeDelta::seconds(config.node_add_timeout_secs),
            domain_suffix: config.domain_suffix.as_str().into(),
            conn_ports: config.conn_ports,
            node_states: converge::NodeStates::default(),
            node_locks: converge::NodeLocks::default(),
            bootstrap: Arc::new(ssh),
            agents: heartbeats::Agents::default(),
            realtime_url: config.realtime_url.as_deref().map(Into::into),
            gateway_url: config.gateway_url.trim_end_matches('/').into(),
            log_streams: logs::Streams::default(),
            github_api: config.github_api.as_str().into(),
            wakes: operations::power::WakeTracker::default(),
            hibernation: operations::hibernation::HibernationState::new(config.hibernation.clone()),
        })
    }
}

#[cfg(test)]
impl AppState {
    /// Test settings and a NATS client that never reaches a server; it keeps retrying in the
    /// background, so node contact fails as it does for an offline node.
    pub async fn offline() -> Self {
        let nats = async_nats::ConnectOptions::new()
            .retry_on_initial_connect()
            .connect("nats://127.0.0.1:1")
            .await
            .expect("a retrying client connects lazily");
        Self {
            bus: Arc::new(bus::Bus::new(
                nats.clone(),
                orbit_proto::DEFAULT_SUBJECT_PREFIX,
            )),
            nats,
            subject_prefix: orbit_proto::DEFAULT_SUBJECT_PREFIX.into(),
            token: "t".into(),
            started_at: chrono::Utc::now(),
            node_add_timeout: chrono::TimeDelta::seconds(600),
            domain_suffix: "orbit".into(),
            conn_ports: (3800, 3999),
            node_states: converge::NodeStates::default(),
            node_locks: converge::NodeLocks::default(),
            bootstrap: Arc::new(bootstrap::testing::FakeBootstrap::default()),
            nats_keys: Arc::new(
                nats_auth::Keys::from_seed("base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=")
                    .expect("a valid test seed"),
            ),
            // A Gateway that has taken heartbeats for a while; a restart test sets a fresh intake.
            agents: heartbeats::Agents::listening_since(
                chrono::Utc::now() - chrono::TimeDelta::seconds(orbit_proto::ONLINE_WINDOW_SECS),
            ),
            realtime_url: None,
            gateway_url: "http://10.0.0.1:8080".into(),
            log_streams: logs::Streams::default(),
            github_api: github::DEFAULT_API.into(),
            wakes: operations::power::WakeTracker::default(),
            hibernation: operations::hibernation::HibernationState::new(
                operations::hibernation::HibernationConfig::default(),
            ),
        }
    }
}

/// Whether nodes can reach `url`: its host is not `0.0.0.0` or `[::]`, which only name every local address.
fn reachable_origin(url: &str) -> bool {
    let host = url.split_once("://").map_or(url, |(_, rest)| rest);
    !(host.starts_with("0.0.0.0") || host.starts_with("[::]"))
}

fn main() -> ExitCode {
    // `orbit-gateway nats-config` prints the authorization part of `nats.conf` (public keys only).
    if std::env::args().nth(1).as_deref() == Some("nats-config") {
        return match nats_seed().and_then(|seed| nats_auth::Keys::from_seed(&seed)) {
            Ok(keys) => {
                print!("{}", keys.server_config());
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    // `orbit-gateway import-project-instructions <url>` copies each Project's agent instructions
    // from the Orbit Gateway at <url> (read calls only) into ORBIT_DB, and prints one JSON line
    // per source Project.
    if std::env::args().nth(1).as_deref() == Some("import-project-instructions") {
        return match import_project_instructions() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("orbit-gateway: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    let config = match Config::from_env().and_then(|c| c.validate().map(|()| c)) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("orbit-gateway: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    if !reachable_origin(&config.gateway_url) {
        eprintln!(
            "orbit-gateway: ORBIT_GATEWAY_URL is {}, which nodes cannot reach; a sleeping Instance's visits cannot wake it until it is set",
            config.gateway_url
        );
    }
    app::serve(config).run()
}

fn import_project_instructions() -> anyhow::Result<()> {
    let source = std::env::args()
        .nth(2)
        .context("usage: orbit-gateway import-project-instructions <source Gateway URL>")?;
    anyhow::ensure!(
        source.starts_with("https://") || source.starts_with("http://"),
        "the source Gateway URL must be an http or https URL"
    );
    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    let app = app::tool(&db_path);
    let reports = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(app.scope(async || {
            app::check_key()?;
            import::project_instructions(&source).await
        }))
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    for report in reports {
        println!("{}", serde_json::to_string(&report)?);
    }
    Ok(())
}

#[cfg(test)]
mod origin_tests {
    #[test]
    fn an_unspecified_listen_address_is_no_wake_origin() {
        assert!(!super::reachable_origin("http://0.0.0.0:8080"));
        assert!(!super::reachable_origin("http://[::]:8080"));
        assert!(super::reachable_origin("http://10.6.0.1:8080"));
    }
}
