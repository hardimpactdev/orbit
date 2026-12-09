//! The Orbit Gateway: HTTP API, MCP, SQLite state and auth. Runs on the gateway node's host.

mod access;
mod api;
mod app;
mod bootstrap;
mod bus;
mod conn_relay;
mod converge;
mod db;
mod extension_host;
mod extensions;
mod firewall;
mod gateway_release;
mod github;
mod import;
mod lan;
mod locks;
mod logs;
mod mcp;
mod model_forwarder;
mod nats_auth;
mod objects;
mod operations;
mod pki;
mod power_notices;
mod presence;
mod presets;
mod project_import;
mod realtime;
mod redact;
mod release_alerts;
mod schedule_runs;
mod secret;
mod source;
mod ssh;
mod vpn;
mod websocket_apps;

#[cfg(test)]
#[path = "../tests/support/vault.rs"]
mod vault_tests;

use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Context;

#[derive(Clone)]
pub struct Config {
    pub nats_url: String,
    pub subject_prefix: String,
    pub db_path: String,
    pub listen: String,
    wireguard_network: access::WireGuardNetwork,
    /// Gateway and transport ports parsed from the configured addresses.
    pub firewall_ports: firewall::GatewayPorts,
    pub serving: Option<Serving>,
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
    /// The idle sleep of development containers (`ORBIT_HIBERNATION_*`).
    /// `ORBIT_GITHUB_API_URL`: GitHub's REST API, `https://api.github.com` unless set.
    pub github_api: String,
    release_alert_webhook: Option<release_alerts::WebhookConfig>,
    release_keep: usize,
    release_source: github::release::Settings,
}

/// The name and WireGuard address configured for the host that serves the Gateway.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Serving {
    pub node: String,
    pub address: std::net::IpAddr,
}

impl Serving {
    fn from_vars(
        node: Option<String>,
        address: Option<String>,
        network: access::WireGuardNetwork,
    ) -> anyhow::Result<Option<Self>> {
        match (node, address) {
            (None, None) => Ok(None),
            (Some(node), Some(address)) => {
                anyhow::ensure!(
                    api::valid_node_name(&node),
                    "ORBIT_SERVING_NODE must be 1 to 63 letters, digits, - or _"
                );
                let address = network.address(&address).context(
                    "ORBIT_SERVING_ADDRESS must be a host address inside ORBIT_WIREGUARD_CIDR",
                )?;
                Ok(Some(Self { node, address }))
            }
            _ => anyhow::bail!("set both ORBIT_SERVING_NODE and ORBIT_SERVING_ADDRESS, or neither"),
        }
    }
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

fn parse_realtime_url(value: Option<String>) -> anyhow::Result<Option<String>> {
    let value = value.filter(|url| !url.is_empty());
    if let Some(url) = &value {
        anyhow::ensure!(
            (url.starts_with("ws://") || url.starts_with("wss://"))
                && !url.contains(|c: char| c.is_whitespace() || c.is_control()),
            "ORBIT_REALTIME_URL must be a ws:// or wss:// WebSocket URL"
        );
    }
    Ok(value)
}

#[test]
fn realtime_url_requires_websocket_transport() {
    for url in ["ws://nats.example:4223", "wss://nats.example/live"] {
        assert_eq!(
            parse_realtime_url(Some(url.into())).unwrap().as_deref(),
            Some(url)
        );
    }
    for url in ["nats://nats.example:4222", "tls://nats.example:4222"] {
        let err = parse_realtime_url(Some(url.into())).unwrap_err();
        assert_eq!(
            err.to_string(),
            "ORBIT_REALTIME_URL must be a ws:// or wss:// WebSocket URL"
        );
    }
    assert_eq!(parse_realtime_url(None).unwrap(), None);
}

impl Config {
    fn from_env() -> anyhow::Result<Self> {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        let wireguard_network = access::WireGuardNetwork::from_env()?;
        let serving = Serving::from_vars(
            std::env::var("ORBIT_SERVING_NODE").ok(),
            std::env::var("ORBIT_SERVING_ADDRESS").ok(),
            wireguard_network,
        )?;
        let nats_url = var("ORBIT_NATS_URL", "nats://127.0.0.1:4222");
        let subject_prefix = var("ORBIT_SUBJECT_PREFIX", orbit_proto::DEFAULT_SUBJECT_PREFIX);
        let prefix = var("ORBIT_NAME_PREFIX", orbit_proto::DEFAULT_NAME_PREFIX);
        let listen = var("ORBIT_LISTEN", "127.0.0.1:8080");
        let agent_nats_url = var("ORBIT_AGENT_NATS_URL", &nats_url);
        let realtime_url = parse_realtime_url(std::env::var("ORBIT_REALTIME_URL").ok())?;
        let wireguard_port = match std::env::var("ORBIT_WIREGUARD_PORT") {
            Ok(port) => port
                .parse()
                .context("ORBIT_WIREGUARD_PORT must be a port from 1 to 65535")?,
            Err(std::env::VarError::NotPresent) => firewall::DEFAULT_WIREGUARD_PORT,
            Err(_) => anyhow::bail!("ORBIT_WIREGUARD_PORT must be a port from 1 to 65535"),
        };
        let firewall_ports = firewall::GatewayPorts::from_config(
            &listen,
            &nats_url,
            &agent_nats_url,
            realtime_url.as_deref(),
            wireguard_port,
        )?;
        let release_keep = var("ORBIT_GATEWAY_RELEASE_KEEP", "3")
            .parse::<usize>()
            .ok()
            .filter(|&keep| keep >= 2)
            .context("ORBIT_GATEWAY_RELEASE_KEEP must be an integer of at least 2")?;
        Ok(Self {
            bootstrap: bootstrap::Settings {
                agent_nats_url,
                firewall_ports: firewall_ports.transport(),
                subject_prefix: subject_prefix.clone(),
                key_dir: var("ORBIT_SSH_KEY_DIR", &format!("/etc/{prefix}/ssh")).into(),
                prefix,
            },
            nats_url,
            subject_prefix,
            db_path: var("ORBIT_DB", "orbit.db"),
            listen,
            wireguard_network,
            firewall_ports,
            serving,
            node_add_timeout_secs: var("ORBIT_NODE_ADD_TIMEOUT_SECS", "600")
                .parse()
                .context("ORBIT_NODE_ADD_TIMEOUT_SECS must be a number of seconds")?,
            domain_suffix: var("ORBIT_DOMAIN_SUFFIX", "orbit"),
            conn_ports: conn_ports(&var("ORBIT_CONN_PORTS", "3800-3999"))?,
            nats_seed: nats_seed()?,
            realtime_url,
            github_api: var("ORBIT_GITHUB_API_URL", github::DEFAULT_API),
            release_alert_webhook: release_alerts::WebhookConfig::from_env()?,
            release_keep,
            release_source: github::release::Settings::new(
                &var(
                    "ORBIT_GATEWAY_RELEASE_REPOSITORY",
                    github::release::DEFAULT_REPOSITORY,
                ),
                var(
                    "ORBIT_GATEWAY_RELEASE_CHECK",
                    github::release::DEFAULT_CHECK,
                ),
            )
            .context("invalid ORBIT_GATEWAY_RELEASE_REPOSITORY or ORBIT_GATEWAY_RELEASE_CHECK")?,
        })
    }

    fn validate(&self) -> anyhow::Result<()> {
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
        Ok(())
    }
}

/// Orbit's wait for the other change of an Instance's Processes.
const PROCESS_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Shared state for HTTP handlers and background loops.
#[derive(Clone)]
pub struct AppState {
    pub nats: async_nats::Client,
    /// The orders and receipts streams.
    pub bus: Arc<bus::Bus>,
    /// The NATS subject prefix shared with every agent.
    pub subject_prefix: Arc<str>,
    /// The agent file and unit name prefix.
    pub name_prefix: Arc<str>,
    /// The serving host acts with control-plane authority.
    pub serving_node: Option<Arc<str>>,
    /// The private Gateway HTTP listener for authenticated node routes.
    pub node_http_address: Option<std::net::SocketAddr>,
    /// Services that stop when a node access grant ends.
    pub(crate) access_hooks: access::AccessRemovalHooks,
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// How long node.add waits for the node's first presence put.
    pub node_add_timeout: chrono::TimeDelta,
    /// How long a change of an Instance's Processes, or of the Instance while its Processes change, waits for the
    /// other change to end before it answers `process.operation_busy` (Orbit's Process admission lock: 30 s). A visit to a
    /// sleeping Instance waits as long for other lifecycle work before its wake is admitted.
    pub process_admission_wait: std::time::Duration,
    /// The domain every private Route ends in (`ORBIT_DOMAIN_SUFFIX`), such as `orbit`.
    pub domain_suffix: Arc<str>,
    /// The node ports the Instances' Conn Servers are published on (`ORBIT_CONN_PORTS`).
    pub conn_ports: (u16, u16),
    /// The newest state each node reported.
    pub node_states: converge::NodeStates,
    /// Every lock an admission or a running job holds: nodes, Route publication, database servers, imports, Instances
    /// running Operations hold, the capacity check and idempotency keys.
    pub locks: locks::Locks,
    pub(crate) operation_runs: Arc<operations::cancel::Runs>,
    /// node:add's SSH step.
    pub bootstrap: Arc<dyn bootstrap::Bootstrap>,
    /// The Gateway's NATS user and the auth callout's issuer.
    pub nats_keys: Arc<nats_auth::Keys>,
    /// Each node's presence, from the presence KV bucket.
    pub presence: presence::Presence,
    /// Where API clients subscribe to record events (`ORBIT_REALTIME_URL`).
    pub realtime_url: Option<Arc<str>>,
    /// The idle sleep of development containers.
    /// Every node's open live log streams.
    pub log_streams: logs::Streams,
    /// GitHub's REST API (`ORBIT_GITHUB_API_URL`).
    pub github_api: Arc<str>,
    release_alert_webhook: Option<release_alerts::WebhookConfig>,
    pub(crate) github_reads: github::read_cache::ReadCache,
    /// Committed record events on their way to clients.
    pub events: realtime::Outbox,
    /// Configured ports used by the deny guard and managed list.
    pub firewall_ports: firewall::GatewayPorts,
    pub(crate) release: gateway_release::Settings,
    pub(crate) release_source: github::release::Settings,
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
            name_prefix: config.bootstrap.prefix.as_str().into(),
            serving_node: config.serving.as_ref().map(|s| s.node.as_str().into()),
            node_http_address: config.serving.as_ref().map(|serving| {
                let (_, port) = app::listen_address(&config.listen).expect("validated listener");
                std::net::SocketAddr::new(serving.address, port)
            }),
            access_hooks: Arc::default(),
            started_at: chrono::Utc::now(),
            node_add_timeout: chrono::TimeDelta::seconds(config.node_add_timeout_secs),
            process_admission_wait: PROCESS_ADMISSION_WAIT,
            domain_suffix: config.domain_suffix.as_str().into(),
            conn_ports: config.conn_ports,
            node_states: converge::NodeStates::with_transport_ports(
                config.firewall_ports.transport(),
            ),
            locks: locks::Locks::default(),
            operation_runs: Arc::default(),
            bootstrap: Arc::new(ssh),
            presence: presence::Presence::default(),
            realtime_url: config.realtime_url.as_deref().map(Into::into),
            log_streams: logs::Streams::default(),
            github_api: config.github_api.as_str().into(),
            release_alert_webhook: config.release_alert_webhook.clone(),
            github_reads: Default::default(),
            events: realtime::Outbox::default(),
            firewall_ports: config.firewall_ports,
            release: gateway_release::Settings::from_config(
                &config.db_path,
                &config.listen,
                config.release_keep,
            )?,
            release_source: config.release_source.clone(),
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
            name_prefix: orbit_proto::DEFAULT_NAME_PREFIX.into(),
            serving_node: Some(api::tests::SERVING_NODE.into()),
            node_http_address: None,
            access_hooks: Arc::default(),
            started_at: chrono::Utc::now(),
            node_add_timeout: chrono::TimeDelta::seconds(600),
            process_admission_wait: PROCESS_ADMISSION_WAIT,
            domain_suffix: "orbit".into(),
            conn_ports: (3800, 3999),
            node_states: converge::NodeStates::with_transport_ports(
                firewall::GatewayPorts::default().transport(),
            ),
            locks: locks::Locks::default(),
            operation_runs: Arc::default(),
            bootstrap: Arc::new(bootstrap::testing::FakeBootstrap::default()),
            nats_keys: Arc::new(
                nats_auth::Keys::from_seed("base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=")
                    .expect("a valid test seed"),
            ),
            presence: presence::Presence::default(),
            realtime_url: None,
            log_streams: logs::Streams::default(),
            github_api: github::DEFAULT_API.into(),
            release_alert_webhook: None,
            github_reads: Default::default(),
            events: realtime::Outbox::default(),
            firewall_ports: firewall::GatewayPorts::default(),
            release: gateway_release::Settings::from_config("unused.db", "127.0.0.1:8080", 3)
                .unwrap(),
            release_source: github::release::Settings::new(
                github::release::DEFAULT_REPOSITORY,
                github::release::DEFAULT_CHECK.into(),
            )
            .unwrap(),
        }
    }
}

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(gateway_release::SWAP_ARG))
    {
        return match std::env::args_os().nth(2) {
            Some(plan) => gateway_release::run_helper(std::path::Path::new(&plan)),
            None => ExitCode::FAILURE,
        };
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("import")) {
        return project_import::run();
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("vpn:import")) {
        return vpn::cli::run();
    }
    if let Some(name) = std::env::args_os().nth(1)
        && let Some(command) = offline_command(&name)
    {
        let db_path = std::env::var_os("ORBIT_DB").unwrap_or_else(|| "orbit.db".into());
        return match run_offline_command(
            command,
            db_path.as_ref(),
            std::env::args_os().skip(2).collect(),
        ) {
            Ok(output) => {
                print!("{output}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("orbit-gateway: {error:#}");
                ExitCode::FAILURE
            }
        };
    }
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
    // `orbit-gateway fleet-ca <generate|import|show>` manages the Fleet Root CA in ORBIT_DB.
    if std::env::args().nth(1).as_deref() == Some("fleet-ca") {
        return match fleet_ca(std::env::args().skip(2).collect()) {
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
    match app::serve(config) {
        Ok(app) => app.run(),
        Err(err) => {
            eprintln!("orbit-gateway: {err}");
            ExitCode::FAILURE
        }
    }
}

fn offline_command(name: &std::ffi::OsStr) -> Option<orbit_extension::OfflineCommand> {
    extensions::registry()
        .iter()
        .filter_map(orbit_extension::Extension::offline_command)
        .find(|command| name == command.name)
}

fn run_offline_command(
    command: orbit_extension::OfflineCommand,
    db_path: &std::path::Path,
    args: Vec<std::ffi::OsString>,
) -> anyhow::Result<String> {
    let app = app::offline_tool(db_path, args.iter().any(|arg| arg == "--dry-run"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(
            app.scope(async move || (command.run)(laravel::db::default_connection()?, args).await),
        )
        .map_err(|error| anyhow::anyhow!("{error}"))
}

#[test]
fn import_documents_dispatches_offline_through_the_extension_registry() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("missing.sqlite");
    let command = || offline_command(std::ffi::OsStr::new("import-documents")).unwrap();
    let help = run_offline_command(command(), &db_path, vec!["--help".into()]).unwrap();
    for arg in ["--source-db", "--manifest", "--dry-run"] {
        assert!(help.contains(arg));
    }
    let error = run_offline_command(command(), &db_path, vec!["--dry-run".into()]).unwrap_err();
    assert!(error.to_string().contains("--source-db"));
    assert!(!db_path.exists());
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
    let app = app::tool(&db_path, None);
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

const FLEET_CA_USAGE: &str = "usage: orbit-gateway fleet-ca generate [--replace]
       orbit-gateway fleet-ca import <root.crt> <root.key> [--replace]
       orbit-gateway fleet-ca show";

/// `fleet-ca generate`, `fleet-ca import <certificate file> <key file>` (each with `--replace` to replace a stored root)
/// and `fleet-ca show`. Each prints the root's public facts as one JSON line ([`pki::Summary`]); nothing prints the key.
fn fleet_ca(args: Vec<String>) -> anyhow::Result<()> {
    let replace = args.iter().any(|a| a == "--replace");
    let rest: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| *a != "--replace")
        .collect();
    let db_path = std::env::var("ORBIT_DB").unwrap_or_else(|_| "orbit.db".into());
    let app = app::tool(&db_path, Some(access::WireGuardNetwork::from_env()?));
    let run = |work: std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<pki::Summary>, pki::Error>>>,
    >| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(app.scope(async move || {
                app::check_key()?;
                app::migrate().await?;
                work.await.map_err(|e| laravel::Error::msg(e.to_string()))
            }))
            .map_err(|err| anyhow::anyhow!("{err}"))
    };
    let summary = match rest.as_slice() {
        ["generate"] => run(Box::pin(
            async move { pki::generate(replace).await.map(Some) },
        ))?,
        ["import", certificate, key] => {
            let certificate = std::fs::read_to_string(certificate)
                .with_context(|| format!("read {certificate}"))?;
            let key = zeroize::Zeroizing::new(
                std::fs::read_to_string(key).with_context(|| format!("read {key}"))?,
            );
            run(Box::pin(async move {
                pki::import(&certificate, &key, replace).await.map(Some)
            }))?
        }
        ["show"] if !replace => run(Box::pin(pki::summary()))?,
        _ => anyhow::bail!(FLEET_CA_USAGE),
    };
    match summary {
        Some(summary) => println!("{}", serde_json::to_string(&summary)?),
        None => anyhow::bail!("no Fleet Root CA yet: `orbit-gateway fleet-ca generate` makes one"),
    }
    Ok(())
}
