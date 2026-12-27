use crate::{
    access, api, app, asks, bootstrap, bus, bus_access, converge, db, firewall, hub_keys, locks,
    operations, presence, realtime, release_alerts, scaleset_macos,
};
use anyhow::Context;
use std::sync::Arc;

#[derive(Clone)]
pub struct Config {
    pub subject_prefix: String,
    pub db_path: String,
    pub listen: String,
    pub wireguard_network: access::WireGuardNetwork,
    pub trusted_proxies: access::TrustedProxies,
    /// The DNS names a request's `Host` may carry (`ORBIT_HUB_HOSTS` adds to the built-in ones).
    pub hub_hosts: access::HubHosts,
    /// Hub and transport ports parsed from the configured addresses.
    pub firewall_ports: firewall::HubPorts,
    pub bulk: crate::bulk::Settings,
    pub serving: Option<Serving>,
    pub node_add_timeout_secs: i64,
    pub domain_suffix: String,
    /// `ORBIT_CONN_PORTS`, `first-last`: the node ports the Instances' Conn Servers are published on.
    pub conn_ports: (u16, u16),
    pub bootstrap: bootstrap::Settings,
    /// `ORBIT_NATS_SEED`: the Hub's own keys come from it ([`hub_keys`]).
    pub seed: String,
    /// The idle sleep of development containers (`ORBIT_HIBERNATION_*`).
    /// `ORBIT_GITHUB_API_URL`: GitHub's REST API, `https://api.github.com` unless set.
    pub github_api: String,
    pub release_keep: usize,
    pub release_alert_webhook: Option<release_alerts::WebhookConfig>,
    /// Explicit opt-in policy and private repository allowlist for `ci:scaleset:macos-native`.
    pub macos_scaleset_policy: scaleset_macos::MacosNativePolicy,
}

/// The name and WireGuard address configured for the host that serves the Hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Serving {
    pub node: String,
    pub address: std::net::IpAddr,
}

impl Serving {
    /// `ORBIT_SERVING_NODE` and `ORBIT_SERVING_ADDRESS`, both set or neither.
    ///
    /// # Errors
    /// When one is set alone, or the pair names no node and address inside `network`.
    pub fn from_env(network: access::WireGuardNetwork) -> anyhow::Result<Option<Self>> {
        Self::from_vars(
            std::env::var("ORBIT_SERVING_NODE").ok(),
            std::env::var("ORBIT_SERVING_ADDRESS").ok(),
            network,
        )
    }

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

/// `ORBIT_NATS_SEED`, required: the Hub's own keys come from it.
fn seed() -> anyhow::Result<String> {
    let seed = std::env::var("ORBIT_NATS_SEED").context("ORBIT_NATS_SEED is required")?;
    hub_keys::Keys::from_seed(&seed)?;
    Ok(seed)
}

/// Where the nodes reach the Hub over HTTP: its serving address, or where it listens.
fn hub_url(listen: &str, serving: Option<&Serving>) -> anyhow::Result<String> {
    let (host, port) = app::listen_address(listen)?;
    let host = serving.map_or(host.to_string(), |serving| match serving.address {
        std::net::IpAddr::V4(ip) => ip.to_string(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
    });
    Ok(format!("http://{host}:{port}"))
}

/// `first-last`, two ports from 1024 up with `first <= last` (Orbit's upstream ports are 3800-3999).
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

/// Reads the Hub setting `ORBIT_HUB_<name>`, else `ORBIT_GATEWAY_<name>`, which a Hub installed before the rename still sets.
///
/// # Errors
/// As [`std::env::var`]. A set `ORBIT_HUB_<name>` always wins, also when it is not UTF-8.
pub fn hub_var(name: &str) -> Result<String, std::env::VarError> {
    hub_var_from(name, |name| std::env::var(name))
}

pub(crate) fn hub_var_from(
    name: &str,
    read: impl Fn(&str) -> Result<String, std::env::VarError>,
) -> Result<String, std::env::VarError> {
    match read(name) {
        Err(std::env::VarError::NotPresent) => {
            read(&name.replacen("ORBIT_HUB_", "ORBIT_GATEWAY_", 1))
        }
        found => found,
    }
}

/// The names the Hub's database file may have: `hub.db`, and `gateway.db` on a host that has not moved to it.
pub const DATABASE_NAMES: [&str; 2] = ["gateway.db", "hub.db"];

/// Refuses `db_path` when its folder would then hold the Hub's database under both
/// [`DATABASE_NAMES`]. That covers a configured name that does not exist yet beside the other one:
/// opening it would silently start a blank Hub, as would opening a link whose target is gone. One
/// name that links to the other is one database.
///
/// # Errors
/// When two databases compete, or the folder cannot be read.
pub fn refuse_competing_database(db_path: &std::path::Path) -> anyhow::Result<()> {
    let folder = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    let [former, hub] = DATABASE_NAMES.map(|name| folder.join(name));
    anyhow::ensure!(
        !db_path.is_symlink() || db_path.try_exists()?,
        "refusing {}: it links to a file that does not exist. Point it at the Hub's database",
        db_path.display()
    );
    for path in [&former, &hub] {
        if path.file_name() == db_path.file_name() {
            continue;
        }
        match std::fs::symlink_metadata(path) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err).context(format!("check {}", path.display())),
        }
    }
    let one_file = matches!(
        (former.canonicalize(), hub.canonicalize()),
        (Ok(former), Ok(hub)) if former == hub
    );
    anyhow::ensure!(
        one_file,
        "refusing {}: {} and {} compete as the Hub's database. Keep the one that holds the Hub's data and move the other away",
        db_path.display(),
        former.display(),
        hub.display()
    );
    Ok(())
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let var =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.into());
        let wireguard_network = access::WireGuardNetwork::from_env()?;
        let trusted_proxies = access::TrustedProxies::from_env()?;
        let domain_suffix = var("ORBIT_DOMAIN_SUFFIX", "orbit");
        let hub_hosts = access::HubHosts::from_env(&domain_suffix)?;
        let serving = Serving::from_env(wireguard_network)?;
        let subject_prefix = var("ORBIT_SUBJECT_PREFIX", orbit_proto::DEFAULT_SUBJECT_PREFIX);
        let prefix = var("ORBIT_NAME_PREFIX", orbit_proto::DEFAULT_NAME_PREFIX);
        let wireguard_interface = std::env::var("ORBIT_WIREGUARD_INTERFACE")
            .ok()
            .filter(|v| !v.is_empty());
        let listen = var("ORBIT_LISTEN", "127.0.0.1:8080");
        let db_path = var("ORBIT_DB", "orbit.db");
        refuse_competing_database(std::path::Path::new(&db_path))?;
        let wireguard_port = match std::env::var("ORBIT_WIREGUARD_PORT") {
            Ok(port) => port
                .parse()
                .context("ORBIT_WIREGUARD_PORT must be a port from 1 to 65535")?,
            Err(std::env::VarError::NotPresent) => firewall::DEFAULT_WIREGUARD_PORT,
            Err(_) => anyhow::bail!("ORBIT_WIREGUARD_PORT must be a port from 1 to 65535"),
        };
        let firewall_ports = firewall::HubPorts::from_config(&listen, wireguard_port)?;
        let release_keep = hub_var("ORBIT_HUB_RELEASE_KEEP")
            .unwrap_or_else(|_| "3".into())
            .parse::<usize>()
            .ok()
            .filter(|&keep| keep >= 2)
            .context(
                "ORBIT_HUB_RELEASE_KEEP (or ORBIT_GATEWAY_RELEASE_KEEP) must be an integer of at least 2",
            )?;
        Ok(Self {
            bootstrap: bootstrap::Settings {
                hub_url: hub_url(&listen, serving.as_ref())?,
                firewall_ports: firewall_ports.transport(),
                subject_prefix: subject_prefix.clone(),
                key_dir: var("ORBIT_SSH_KEY_DIR", &format!("/etc/{prefix}/ssh")).into(),
                wireguard_interface,
                prefix,
            },
            subject_prefix,
            db_path,
            listen,
            wireguard_network,
            trusted_proxies,
            hub_hosts,
            firewall_ports,
            bulk: crate::bulk::Settings::from_env(serving.as_ref().map(|s| s.address))?,
            serving,
            node_add_timeout_secs: var("ORBIT_NODE_ADD_TIMEOUT_SECS", "600")
                .parse()
                .context("ORBIT_NODE_ADD_TIMEOUT_SECS must be a number of seconds")?,
            domain_suffix,
            conn_ports: conn_ports(&var("ORBIT_CONN_PORTS", "3800-3999"))?,
            seed: seed()?,
            github_api: var("ORBIT_GITHUB_API_URL", DEFAULT_GITHUB_API),
            release_keep,
            release_alert_webhook: release_alerts::WebhookConfig::from_env()?,
            macos_scaleset_policy: scaleset_macos::MacosNativePolicy::from_env()?,
        })
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            orbit_proto::is_subject_token(&self.subject_prefix),
            "ORBIT_SUBJECT_PREFIX must be letters, digits, '-' or '_'"
        );
        anyhow::ensure!(
            api::valid_domain_suffix(&self.domain_suffix),
            "ORBIT_DOMAIN_SUFFIX must be a domain such as orbit"
        );
        anyhow::ensure!(
            orbit_proto::is_name_prefix(&self.bootstrap.prefix),
            "ORBIT_NAME_PREFIX must be 1-26 lowercase letters, digits or hyphens, starting with a letter"
        );
        if let Some(iface) = &self.bootstrap.wireguard_interface {
            anyhow::ensure!(
                (1..=15).contains(&iface.len())
                    && iface
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "ORBIT_WIREGUARD_INTERFACE must be a valid Linux interface name (1-15 chars)"
            );
        }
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

pub const DEFAULT_GITHUB_API: &str = "https://api.github.com";

/// Orbit's wait for the other change of an Instance's Processes.
const PROCESS_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Shared state for HTTP handlers and background loops.
#[derive(Clone)]
pub struct AppState {
    pub hooks: Hooks,
    pub replica_cleanup: Arc<tokio::sync::Notify>,
    /// Accepted GitHub redeliveries awaiting a new attempt in GitHub's history.
    pub github_webhook_replays:
        Arc<tokio::sync::Mutex<std::collections::HashMap<u64, chrono::DateTime<chrono::Utc>>>>,
    /// The orders, calls and notices for the nodes.
    pub bus: Arc<bus::Bus>,
    /// What the nodes tell and ask the Hub.
    pub asks: asks::Asks,
    /// Who may use the bus.
    pub access: Arc<bus_access::Access>,
    /// Told when the `bus` role moved to another node.
    pub bus_moved: Arc<tokio::sync::watch::Sender<()>>,
    /// The prefix shared with every agent.
    pub subject_prefix: Arc<str>,
    /// The agent file and unit name prefix.
    pub name_prefix: Arc<str>,
    /// The serving host acts with control-plane authority.
    pub serving_node: Option<Arc<str>>,
    /// The private Hub HTTP listener for authenticated node routes.
    pub node_http_address: Option<std::net::SocketAddr>,
    #[cfg(any(test, feature = "test-fixtures"))]
    pub test_private_route_destination: std::sync::OnceLock<std::net::SocketAddr>,

    /// Services that stop when a node access grant ends.
    pub access_hooks: access::AccessRemovalHooks,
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
    pub operation_runs: Arc<operations::cancel::Runs>,
    /// Where the nodes reach the Hub over HTTP.
    pub hub_url: Arc<str>,
    /// node:add's SSH step.
    pub bootstrap: Arc<dyn bootstrap::Bootstrap>,
    /// The Hub's own keys.
    pub keys: Arc<hub_keys::Keys>,
    /// Each node's live presence (from the bus) and admitted agent facts (from `NodeState.agent`).
    pub presence: presence::Presence,
    pub catalog_ready: crate::conn_relay::catalog::Readiness,
    /// Coalesced post-commit changes to the node egress inventory.
    pub egress_changed: Arc<tokio::sync::Notify>,
    /// GitHub's REST API (`ORBIT_GITHUB_API_URL`).
    pub github_api: Arc<str>,
    #[cfg(any(test, feature = "test-fixtures"))]
    pub task_git_remote: Option<std::path::PathBuf>,
    pub release_alert_webhook: Option<release_alerts::WebhookConfig>,
    /// Committed record events on their way to clients.
    pub events: realtime::Outbox,
    /// Configured ports used by the deny guard and managed list.
    pub firewall_ports: firewall::HubPorts,
    /// Explicit opt-in policy and private repository allowlist for `ci:scaleset:macos-native`.
    pub macos_scaleset_policy: scaleset_macos::MacosNativePolicy,
    /// Reactive wakeup channel bumped whenever a native macOS host slot is cleaned or quarantined.
    pub macos_scaleset_slot_wake: Arc<tokio::sync::watch::Sender<u64>>,
    /// Admission signals this Hub spawned that its enabled extensions have not handled yet.
    pub admission_signals: crate::extensions::AdmissionSignals,
    /// Hub annotation screenshots, under `<data_dir>/annotation-assets/` beside the database.
    pub screenshots: crate::objects::screenshots::Store,
    /// The artifacts on their way between the Hub and the nodes.
    pub artifacts: crate::objects::Store,
    pub bulk: Arc<crate::bulk::Settings>,
    /// Optional wake hook invoked when declarative `manager = "orbit"` macOS apps are enrolled or
    /// manually updated (`force = true` bypasses the 15-minute coalescing cooldown).
    pub orbit_app_delivery_wake: Option<Arc<dyn Fn(AppState, bool) + Send + Sync>>,
    /// Optional wake hook invoked when declarative `manager = "orbit"` iOS/iPadOS apps are
    /// enrolled, unpinned, or manually updated (`force_tool_id = Some(id)` bypasses pin, cooldown,
    /// burst debounce, and failure backoff for that specific Tool row only).
    pub orbit_ios_delivery_wake: Option<OrbitIosDeliveryWake>,
}

/// Wake hook for background iOS/iPadOS Orbit app delivery reconciliation.
pub type OrbitIosDeliveryWake = Arc<dyn Fn(AppState, Option<i64>) + Send + Sync>;

impl AppState {
    /// Whether `node` is the Hub's serving host (`ORBIT_SERVING_NODE`).
    #[must_use]
    pub fn is_serving_node(&self, node: &str) -> bool {
        self.serving_node.as_deref() == Some(node)
    }

    /// Wakes background macOS app delivery reconciliation when wired by the Hub binary.
    pub fn wake_orbit_app_delivery(&self, force: bool) {
        if let Some(wake) = &self.orbit_app_delivery_wake {
            wake(self.clone(), force);
        }
    }

    /// Wakes background iOS/iPadOS app delivery reconciliation when wired by the Hub binary.
    pub fn wake_orbit_ios_delivery(&self, force_tool_id: Option<i64>) {
        if let Some(wake) = &self.orbit_ios_delivery_wake {
            wake(self.clone(), force_tool_id);
        }
    }

    /// The state of a Hub that starts. It connects to the message bus later ([`crate::bus_link`]), and serves without it.
    pub async fn new(config: &Config) -> anyhow::Result<Self> {
        let ssh = bootstrap::SshBootstrap::new(config.bootstrap.clone())
            .await
            .map_err(anyhow::Error::msg)
            .context(
                "load the Hub's SSH key (<ORBIT_SSH_KEY_DIR>/hub or <ORBIT_SSH_KEY_DIR>/gateway)",
            )?;
        Ok(Self {
            hooks: Hooks::default(),
            replica_cleanup: Arc::default(),
            github_webhook_replays: Arc::default(),
            keys: Arc::new(hub_keys::Keys::from_seed(&config.seed)?),
            bus: Arc::default(),
            asks: asks::Asks::default(),
            access: Arc::new(bus_access::Access::new(
                config.serving.as_ref().map(|serving| serving.node.clone()),
            )),
            bus_moved: Arc::default(),
            subject_prefix: config.subject_prefix.as_str().into(),
            name_prefix: config.bootstrap.prefix.as_str().into(),
            serving_node: config.serving.as_ref().map(|s| s.node.as_str().into()),
            node_http_address: config.serving.as_ref().map(|serving| {
                let (_, port) = app::listen_address(&config.listen).expect("validated listener");
                std::net::SocketAddr::new(serving.address, port)
            }),
            #[cfg(any(test, feature = "test-fixtures"))]
            test_private_route_destination: Default::default(),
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
            hub_url: config.bootstrap.hub_url.as_str().into(),
            bootstrap: Arc::new(ssh),
            presence: presence::Presence::default(),
            catalog_ready: Default::default(),
            egress_changed: Arc::default(),
            github_api: config.github_api.as_str().into(),
            #[cfg(any(test, feature = "test-fixtures"))]
            task_git_remote: None,
            release_alert_webhook: config.release_alert_webhook.clone(),
            events: realtime::Outbox::default(),
            firewall_ports: config.firewall_ports,
            macos_scaleset_policy: config.macos_scaleset_policy.clone(),
            macos_scaleset_slot_wake: Arc::new(tokio::sync::watch::Sender::new(0)),
            admission_signals: Default::default(),
            screenshots: crate::objects::screenshots::Store::beside(std::path::Path::new(
                &config.db_path,
            )),
            artifacts: crate::objects::Store::beside(std::path::Path::new(&config.db_path)),
            bulk: Arc::new(config.bulk.clone()),
            orbit_app_delivery_wake: None,
            orbit_ios_delivery_wake: None,
        })
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
impl AppState {
    /// Test settings and no message bus, so node contact fails as it does for an offline node.
    pub async fn offline() -> Self {
        Self {
            hooks: Hooks::default(),
            replica_cleanup: Arc::default(),
            github_webhook_replays: Arc::default(),
            bus: Arc::default(),
            asks: asks::Asks::default(),
            access: Arc::new(bus_access::Access::new(Some(
                crate::testing::SERVING_NODE.into(),
            ))),
            bus_moved: Arc::default(),
            subject_prefix: orbit_proto::DEFAULT_SUBJECT_PREFIX.into(),
            name_prefix: orbit_proto::DEFAULT_NAME_PREFIX.into(),
            serving_node: Some(crate::testing::SERVING_NODE.into()),
            node_http_address: None,
            test_private_route_destination: Default::default(),
            access_hooks: Arc::default(),
            started_at: chrono::Utc::now(),
            node_add_timeout: chrono::TimeDelta::seconds(600),
            process_admission_wait: PROCESS_ADMISSION_WAIT,
            domain_suffix: "orbit".into(),
            conn_ports: (3800, 3999),
            node_states: converge::NodeStates::with_transport_ports(
                firewall::HubPorts::default().transport(),
            ),
            locks: locks::Locks::default(),
            operation_runs: Arc::default(),
            hub_url: "http://10.8.0.1:8080".into(),
            bootstrap: Arc::new(bootstrap::testing::FakeBootstrap::default()),
            keys: Arc::new(
                hub_keys::Keys::from_seed("base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=")
                    .expect("a valid test seed"),
            ),
            presence: presence::Presence::default(),
            catalog_ready: Default::default(),
            egress_changed: Arc::default(),
            github_api: DEFAULT_GITHUB_API.into(),
            task_git_remote: None,
            release_alert_webhook: None,
            events: realtime::Outbox::default(),
            firewall_ports: firewall::HubPorts::default(),
            macos_scaleset_policy: scaleset_macos::MacosNativePolicy::disabled(),
            macos_scaleset_slot_wake: Arc::new(tokio::sync::watch::Sender::new(0)),
            admission_signals: Default::default(),
            // Each test Hub gets its own directory, so tests never see each other's files.
            screenshots: crate::objects::screenshots::Store::new(std::env::temp_dir().join(
                format!(
                    "orbit-test-annotation-assets-{}",
                    uuid::Uuid::new_v4().simple()
                ),
            )),
            artifacts: crate::objects::Store::new(std::env::temp_dir().join(format!(
                "orbit-test-artifacts-{}",
                uuid::Uuid::new_v4().simple()
            ))),
            bulk: Arc::default(),
            orbit_app_delivery_wake: None,
            orbit_ios_delivery_wake: None,
        }
    }
}

/// Services wired by the binary that combine resource crates.
#[derive(Clone, Copy, Default)]
pub struct Hooks {
    pub resolve_bootstrap_agent: Option<ResolveBootstrapAgent>,
    pub verify_darwin_agent_pin: Option<VerifyDarwinAgentPin>,
    pub verify_darwin_app_bundle_capable: Option<VerifyDarwinAppBundleCapable>,
    pub refresh_cluster_routes: Option<RefreshClusterRoutes>,
    pub refresh_vpn: Option<RefreshVpn>,
    pub refresh_vpn_peers: Option<RefreshVpn>,
    pub sync_cluster_lan: Option<SyncClusterLan>,
    /// Converges a managed Mac whose host settings or device Tools are not in place, after a settings change commits
    /// and when the Mac returns. Runs in the background.
    pub reconcile_mac: Option<fn(AppState, String)>,
    pub settle_release: Option<SettleRelease>,
    pub apply_websocket: Option<fn(AppState, String) -> operations::Job>,
    pub rebind_bridge: Option<RebindBridge>,
    pub publish_mailpit: Option<PublishMailpit>,
    pub withdraw_mailpit: Option<WithdrawMailpit>,
    pub create_github_webhook_route: Option<CreateGitHubWebhookRoute>,
    pub restore_github_webhook_route: Option<RestoreGitHubWebhookRoute>,
    pub destroy_github_webhook_routes: Option<DestroyGitHubWebhookRoutes>,
    pub catchup_github_webhooks: Option<fn(AppState)>,
    pub wake_conn_server_rollout: Option<fn(AppState) -> BoxFuture<'static, ()>>,
    pub wake_fleet_rollout: Option<fn() -> BoxFuture<'static, ()>>,
    pub github_webhook: Option<NotifyGitHubWebhook>,
    pub github_webhook_changed: Option<fn() -> BoxFuture<'static, ()>>,
    pub refresh_replicas: Option<fn(AppState, i64)>,
    /// Starts again the replica refreshes on a Node that failed because a Node was not ready, once it came online,
    /// newly reported its settings applied, or finished a blocking Node Operation.
    pub retry_replicas: Option<fn(AppState, String)>,
    /// Starts again enabled replica refreshes that missed a deployment or failed with a readiness error
    /// after a blocking Hub release settles (never bypassing the non-startup readiness allowlist).
    pub retry_deferred_replicas: Option<fn(AppState)>,
    /// Called once after a changed Hub or Project allow list commits.
    pub egress_changed: Option<fn(db::egress::Scope) -> BoxFuture<'static, ()>>,
    pub wake_auto_deploy: Option<fn(i64, AutoDeployWakeReason) -> BoxFuture<'static, ()>>,
    pub converge_runtimes: Option<ConvergeRuntimes>,
    /// The build of one of Orbit's servers for the node that runs it, which its role's install carries (`role.add`), or
    /// `None` when the Hub has no verified build: the node keeps the one it has.
    pub server_pin: Option<ServerPin>,
}

use futures::future::BoxFuture;
use operations::{JobError, JobResult};

pub type RefreshClusterRoutes = for<'a> fn(
    &'a AppState,
    &'a std::collections::BTreeMap<i64, Vec<&'a str>>,
) -> BoxFuture<'a, Result<(), JobError>>;
pub type RefreshVpn = for<'a> fn(&'a AppState) -> BoxFuture<'a, ()>;
pub type SyncClusterLan = for<'a> fn(&'a AppState, &'a str) -> BoxFuture<'a, ()>;
pub type ServerPin = for<'a> fn(
    &'a AppState,
    orbit_proto::server_binary::Server,
    &'a str,
) -> BoxFuture<'a, Option<orbit_proto::server_binary::BinaryPin>>;
pub type ResolveBootstrapAgent =
    fn(&AppState) -> BoxFuture<'_, Result<Option<bootstrap::ResolvedAgent>, String>>;
pub type VerifyDarwinAgentPin =
    for<'a> fn(
        &'a AppState,
        &'a str,
        &'a db::tools::Release,
    ) -> BoxFuture<'a, api::ApiResult<crate::release_assets::VerifiedDarwinPin>>;
pub type VerifyDarwinAppBundleCapable =
    for<'a> fn(&'a AppState, &'a str, &'a str) -> BoxFuture<'a, api::ApiResult<()>>;
pub type SettleRelease =
    for<'a> fn(&'a mut db::Operation, JobResult) -> BoxFuture<'a, db::Result<()>>;
pub type RebindBridge = for<'a> fn(&'a AppState, &'a str) -> BoxFuture<'a, JobResult>;
/// Converges a node's app roles when the PHP and Bun minors it serves differ from the ones its Instances run, and the
/// given Instance arriving on it (a transfer's destination) runs.
pub type ConvergeRuntimes = for<'a> fn(
    &'a AppState,
    &'a str,
    Option<&'a orbit_proto::runtimes::Selection>,
) -> BoxFuture<'a, JobResult>;
pub type PublishMailpit =
    for<'a> fn(&'a AppState, &'a db::Node) -> BoxFuture<'a, Result<(), JobError>>;
/// After a node lost a role: the node, the role, and what `role.remove` answered.
pub type WithdrawMailpit = for<'a> fn(
    &'a AppState,
    &'a str,
    &'a str,
    &'a serde_json::Value,
) -> BoxFuture<'a, Result<(), JobError>>;

/// The Route and the Operation that must settle before saving a webhook binding.
#[derive(Debug)]
pub struct GitHubWebhookRoute {
    pub id: i64,
    pub operation: Option<db::Operation>,
    /// The original projection when the existing hostname is republished in place.
    pub previous: Option<db::routes::Route>,
}

/// Publishes or reuses the public Route for the App webhook.
pub type CreateGitHubWebhookRoute = fn(
    &AppState,
    String,
    String,
    std::net::IpAddr,
) -> BoxFuture<'_, api::ApiResult<GitHubWebhookRoute>>;

/// Restores the previous projection of a republished webhook Route.
pub type RestoreGitHubWebhookRoute =
    fn(&AppState, db::routes::Route) -> BoxFuture<'_, api::ApiResult<()>>;

/// Selects managed webhook Routes to withdraw after a rollback, configuration change or deletion.
#[derive(Clone, Copy, Debug)]
pub enum GitHubWebhookCleanup {
    Only(i64),
    Except(i64),
    All,
}

/// Withdraws the selected managed webhook Routes.
pub type DestroyGitHubWebhookRoutes =
    fn(&AppState, GitHubWebhookCleanup) -> BoxFuture<'_, api::ApiResult<()>>;

pub type NotifyGitHubWebhook = fn(GitHubWebhookSignal) -> BoxFuture<'static, api::ApiResult<bool>>;

/// A verified GitHub delivery that can change deployment or release eligibility.
pub struct GitHubWebhookSignal {
    pub repository: String,
    pub event: GitHubWebhookEvent,
}

pub enum GitHubWebhookEvent {
    Push {
        branch: String,
        sha: String,
    },
    CheckSuite {
        branch: Option<String>,
        sha: String,
        conclusion: String,
    },
    CheckRun {
        name: String,
        branch: Option<String>,
        sha: String,
        conclusion: String,
    },
    Status {
        sha: String,
        state: String,
        context: String,
        branches: Vec<String>,
    },
    Release {
        tag: String,
    },
}

#[derive(Clone, Copy)]
pub enum AutoDeployWakeReason {
    PolicyChanged,
    DeploymentFinished,
    OperationFinished,
}

pub async fn wake_auto_deploy_after_commit(
    id: i64,
    reason: AutoDeployWakeReason,
) -> db::Result<()> {
    laravel::db::after_commit(move || async move {
        if let Ok(state) = laravel::container::resolve::<AppState>().await
            && let Some(wake) = state.hooks.wake_auto_deploy
        {
            wake(id, reason).await;
        }
        Ok(())
    })
    .await
}

pub async fn refresh_vpn_after_commit() -> db::Result<()> {
    laravel::db::after_commit(|| async {
        if let Ok(state) = laravel::container::resolve::<AppState>().await
            && let Some(refresh) = state.hooks.refresh_vpn
        {
            refresh(&state).await;
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod hub_rename_tests {
    use super::*;
    use std::env::VarError;

    #[test]
    fn a_hub_setting_wins_over_its_hub_name() {
        let read = |set: &[(&str, &str)]| {
            hub_var_from("ORBIT_HUB_RELEASE_KEEP", |name| {
                set.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
                    .ok_or(VarError::NotPresent)
            })
        };
        let former = ("ORBIT_GATEWAY_RELEASE_KEEP", "4");
        let hub = ("ORBIT_HUB_RELEASE_KEEP", "5");
        assert_eq!(read(&[]), Err(VarError::NotPresent));
        assert_eq!(read(&[former]).as_deref(), Ok("4"));
        assert_eq!(read(&[former, hub]).as_deref(), Ok("5"));
        let unreadable = hub_var_from("ORBIT_HUB_HOSTS", |name| match name {
            "ORBIT_HUB_HOSTS" => Err(VarError::NotUnicode("x".into())),
            _ => Ok("gw.example.com".into()),
        });
        assert!(matches!(unreadable, Err(VarError::NotUnicode(_))));
    }

    #[test]
    fn competing_hub_databases_are_refused_before_one_is_created() {
        for [configured, other] in [["gateway.db", "hub.db"], ["hub.db", "gateway.db"]] {
            let dir = tempfile::tempdir().unwrap();
            let [db, other] = [configured, other].map(|name| dir.path().join(name));
            refuse_competing_database(&db).unwrap();
            std::fs::write(&db, "live").unwrap();
            refuse_competing_database(&db).unwrap();
            std::fs::write(&other, "live").unwrap();
            let both = refuse_competing_database(&db).unwrap_err().to_string();
            assert!(both.contains("compete"), "{both}");
            assert!(refuse_competing_database(&dir.path().join("orbit.db")).is_err());

            // The configured name does not exist: a start would create a blank database.
            std::fs::remove_file(&db).unwrap();
            refuse_competing_database(&db).unwrap_err();
            assert!(!db.exists());
            refuse_competing_database(&dir.path().join("orbit.db")).unwrap();

            std::os::unix::fs::symlink(&other, &db).unwrap();
            refuse_competing_database(&db).unwrap();
            // `scripts/migrate-hub-host.py` leaves `gateway.db` as a link to `hub.db`, and either name may be configured.
            refuse_competing_database(&other).unwrap();
            std::fs::remove_file(&other).unwrap();
            refuse_competing_database(&db).unwrap_err();
        }
    }
}

#[cfg(test)]
mod serving_tests {
    #[test]
    fn the_serving_settings_come_in_pairs_and_use_the_configured_subnet() {
        let network = crate::access::WireGuardNetwork::testing();
        let serving = |node: Option<&str>, address: Option<&str>| {
            crate::Serving::from_vars(node.map(str::to_owned), address.map(str::to_owned), network)
        };
        assert_eq!(serving(None, None).unwrap(), None);
        let s = serving(Some("beast"), Some("::ffff:10.44.0.7"))
            .unwrap()
            .unwrap();
        assert_eq!(
            s.address,
            std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 44, 0, 7))
        );
        assert!(serving(Some("beast"), None).is_err());
        assert!(serving(None, Some("10.44.0.7")).is_err());
        assert!(serving(Some("bad name"), Some("10.44.0.7")).is_err());
        for address in ["0.0.0.0", "127.0.0.1", "10.44.0.255", "192.168.6.40"] {
            let err = serving(Some("beast"), Some(address)).unwrap_err();
            assert!(
                err.to_string().contains("ORBIT_WIREGUARD_CIDR"),
                "{address}: {err}"
            );
        }
    }
}
