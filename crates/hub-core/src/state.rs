use crate::{
    access, api, app, asks, bootstrap, bulk, bus, bus_access, bus_link, converge, db, firewall,
    locks, logs, nats_auth, nats_config, operations, presence, realtime, release_alerts,
    scaleset_macos,
};
use anyhow::Context;
use std::sync::Arc;

#[derive(Clone)]
pub struct Config {
    /// The NATS broker the Hub dials and agents are told to dial.
    pub broker: EffectiveBroker,
    pub subject_prefix: String,
    pub db_path: String,
    pub listen: String,
    pub wireguard_network: access::WireGuardNetwork,
    pub trusted_proxies: access::TrustedProxies,
    /// The DNS names a request's `Host` may carry (`ORBIT_HUB_HOSTS` adds to the built-in ones).
    pub hub_hosts: access::HubHosts,
    /// Hub and transport ports parsed from the configured addresses.
    pub firewall_ports: firewall::HubPorts,
    /// Where the Hub serves its artifact store (`ORBIT_BULK_LISTEN`, `ORBIT_BULK_ENDPOINT`).
    pub bulk: bulk::Settings,
    pub serving: Option<Serving>,
    pub node_add_timeout_secs: i64,
    pub domain_suffix: String,
    /// `ORBIT_CONN_PORTS`, `first-last`: the node ports the Instances' Conn Servers are published on.
    pub conn_ports: (u16, u16),
    pub bootstrap: bootstrap::Settings,
    /// `ORBIT_NATS_SEED`: the Hub's NATS keys come from it.
    pub nats_seed: String,
    /// `ORBIT_REALTIME_URL`: the NATS URL API clients subscribe to record events on, such as
    /// `wss://gateway.orbit:4223`. None when unset.
    pub realtime_url: Option<String>,
    /// `ORBIT_HUB_URL`: the HTTP origin nodes reach this Hub at, such as `https://hub.example.com:8443`. None when unset:
    /// nodes are then told none, and nothing else stands in for it.
    pub hub_url: Option<String>,
    /// `ORBIT_BUS_ENDPOINT`: the message bus of a fleet where no node holds the `bus` role.
    pub bus_endpoint: Option<orbit_bus_proto::Endpoint>,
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

/// `ORBIT_NATS_SEED`, required: the Hub's NATS user and the auth callout's issuer.
pub(crate) fn nats_seed() -> anyhow::Result<String> {
    let seed = std::env::var("ORBIT_NATS_SEED").context("ORBIT_NATS_SEED is required")?;
    nats_auth::Keys::from_seed(&seed)?;
    Ok(seed)
}

/// `ORBIT_HUB_URL` as [`orbit_proto::hub_url::parse`] writes it. Unset or empty is none. An error never repeats the value,
/// which may hold credentials.
fn hub_url() -> anyhow::Result<Option<String>> {
    use orbit_proto::hub_url::{VAR, parse};
    match std::env::var(VAR) {
        Ok(text) if text.is_empty() => Ok(None),
        Ok(text) => parse(&text)
            .map(Some)
            .map_err(|error| anyhow::anyhow!("{VAR} {error}")),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("{VAR} must be UTF-8"),
    }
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

/// The one name of the Hub's database. `ORBIT_DB` says in which folder it is.
pub const DATABASE: &str = "hub.db";

/// `ORBIT_DB` as it is set, else [`DATABASE`] in the working folder. For what lies beside the database of a Hub that
/// already serves; anything that opens the database takes [`database_path`].
pub fn database_setting() -> std::path::PathBuf {
    std::env::var_os("ORBIT_DB").map_or_else(|| DATABASE.into(), Into::into)
}

/// The path of the Hub's database, whether or not it exists.
///
/// # Errors
/// As [`check_database`].
pub fn database_path() -> anyhow::Result<std::path::PathBuf> {
    let path = database_setting();
    check_database(&path)?;
    Ok(path)
}

/// Refuses a path that does not end in [`DATABASE`], and a link, which would give another file that name.
///
/// # Errors
/// When it names another file or a link.
pub fn check_database(path: &std::path::Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        path.file_name() == Some(DATABASE.as_ref()),
        "the Hub's database must be named {DATABASE}, and ORBIT_DB must name it: {} is another file",
        path.display()
    );
    anyhow::ensure!(
        !path.is_symlink(),
        "the Hub's database must be a file: {} is a link",
        path.display()
    );
    Ok(())
}

/// Refuses `db_path` when the Hub's database is not there, also when the file is empty. Opening it would silently start a
/// blank Hub.
///
/// # Errors
/// When there is no database, and as [`check_database`].
pub fn require_database(db_path: &std::path::Path) -> anyhow::Result<()> {
    check_database(db_path)?;
    anyhow::ensure!(
        std::fs::metadata(db_path).is_ok_and(|file| file.is_file() && file.len() > 0),
        "no Hub database at {}: check ORBIT_DB. `orbit-hub hub-restore` restores one, and `orbit-hub fleet-ca generate` \
         makes the one of a new Hub",
        db_path.display()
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
        let db_path = database_path()?;
        require_database(&db_path)?;
        let db_path = db_path
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("ORBIT_DB must be UTF-8"))?;
        let broker = EffectiveBroker::resolve(
            std::path::Path::new(&db_path),
            std::env::var("ORBIT_NATS_URL").ok(),
            std::env::var("ORBIT_AGENT_NATS_URL").ok(),
        )?;
        let realtime_url = nats_config::realtime_url()?.map(String::from);
        let hub_url = hub_url()?;
        let bus_endpoint = bus_link::configured(wireguard_network)?;
        let wireguard_port = match std::env::var("ORBIT_WIREGUARD_PORT") {
            Ok(port) => port
                .parse()
                .context("ORBIT_WIREGUARD_PORT must be a port from 1 to 65535")?,
            Err(std::env::VarError::NotPresent) => firewall::DEFAULT_WIREGUARD_PORT,
            Err(_) => anyhow::bail!("ORBIT_WIREGUARD_PORT must be a port from 1 to 65535"),
        };
        let bulk = bulk::Settings::from_env(serving.as_ref().map(|serving| serving.address))?;
        let firewall_ports = firewall::HubPorts::for_broker(
            &listen,
            &broker,
            realtime_url.as_deref(),
            wireguard_port,
        )?
        .with_bulk(bulk.listen.port());
        let release_keep = std::env::var("ORBIT_HUB_RELEASE_KEEP")
            .unwrap_or_else(|_| "3".into())
            .parse::<usize>()
            .ok()
            .filter(|&keep| keep >= 2)
            .context("ORBIT_HUB_RELEASE_KEEP must be an integer of at least 2")?;
        Ok(Self {
            bootstrap: bootstrap::Settings {
                agent_nats_url: broker.agent_url().to_owned(),
                hub_url: hub_url.clone(),
                firewall_ports: firewall_ports.transport(),
                subject_prefix: subject_prefix.clone(),
                key_dir: var("ORBIT_SSH_KEY_DIR", &format!("/etc/{prefix}/ssh")).into(),
                wireguard_interface,
                prefix,
            },
            broker,
            subject_prefix,
            db_path,
            listen,
            wireguard_network,
            trusted_proxies,
            hub_hosts,
            firewall_ports,
            bulk,
            serving,
            node_add_timeout_secs: var("ORBIT_NODE_ADD_TIMEOUT_SECS", "600")
                .parse()
                .context("ORBIT_NODE_ADD_TIMEOUT_SECS must be a number of seconds")?,
            domain_suffix,
            conn_ports: conn_ports(&var("ORBIT_CONN_PORTS", "3800-3999"))?,
            nats_seed: nats_seed()?,
            realtime_url,
            hub_url,
            bus_endpoint,
            github_api: var("ORBIT_GITHUB_API_URL", DEFAULT_GITHUB_API),
            release_keep,
            release_alert_webhook: release_alerts::WebhookConfig::from_env()?,
            macos_scaleset_policy: scaleset_macos::MacosNativePolicy::from_env()?,
        })
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            orbit_proto::is_subject_token(&self.subject_prefix),
            "ORBIT_SUBJECT_PREFIX must be a single NATS subject token"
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

/// The Hub's NATS dial URL when neither a stored record nor `ORBIT_NATS_URL` names one.
pub const DEFAULT_NATS_URL: &str = "nats://127.0.0.1:4222";

/// Where the NATS broker settings came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerSource {
    /// The Hub's stored record (`db::broker`).
    Stored,
    /// `ORBIT_NATS_URL` and `ORBIT_AGENT_NATS_URL`, or their defaults.
    Env,
    /// The destination of a pending `nats` relocation handoff, whose old broker no longer accepts connections.
    Handoff,
}

/// Whether a TCP connection to `url`'s host and port opens within two seconds: a fenced broker's listener is gone.
fn accepts_connections(url: &str) -> bool {
    use std::net::ToSocketAddrs as _;
    let Ok(addr) = url.parse::<async_nats::ServerAddr>() else {
        return false;
    };
    let host = addr.host().trim_matches(['[', ']']).to_owned();
    (host.as_str(), addr.port())
        .to_socket_addrs()
        .into_iter()
        .flatten()
        .any(|a| {
            std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_secs(2)).is_ok()
        })
}

/// The NATS broker every Hub subsystem uses: the Hub's own connection, Linux Orbit Agent bootstrap, node
/// enrollment and the transport firewall ports. It is resolved once, before the Hub connects, from the stored
/// record when there is one and from the environment otherwise. It holds addresses only; `ORBIT_REALTIME_URL` stays
/// apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveBroker {
    owner: db::broker::BrokerOwner,
    hub_url: String,
    agent_url: String,
    source: BrokerSource,
}

impl EffectiveBroker {
    /// Reads the stored record from the database at `db_path` read-only, before migrations, and falls back to the
    /// environment values when the file, its table or the row is missing.
    ///
    /// # Errors
    /// Fails when the database cannot be read or holds an invalid record.
    ///
    /// A pending `nats` relocation handoff ([`db::broker::read_stored_handoff`]) names the broker the Hub moves to while
    /// the stored record still names the old one. Exactly one of the two serves at any time: the destination starts only
    /// after the old broker is fenced and has sent its store, and the fenced broker never starts again once it has. So
    /// the Hub dials the old broker while it accepts connections, and the destination once it does not.
    pub fn resolve(
        db_path: &std::path::Path,
        env_hub_url: Option<String>,
        env_agent_url: Option<String>,
    ) -> anyhow::Result<Self> {
        Self::resolve_with(db_path, env_hub_url, env_agent_url, accepts_connections)
    }

    /// [`Self::resolve`] with `live` deciding whether the old broker still accepts connections.
    ///
    /// # Errors
    /// As [`Self::resolve`].
    pub fn resolve_with(
        db_path: &std::path::Path,
        env_hub_url: Option<String>,
        env_agent_url: Option<String>,
        live: impl Fn(&str) -> bool,
    ) -> anyhow::Result<Self> {
        let prior = match db::broker::read_stored(db_path)? {
            Some(stored) => Self::from_stored(&stored),
            None => Self::from_env_values(env_hub_url, env_agent_url),
        };
        Ok(match db::broker::read_stored_handoff(db_path)? {
            Some(destination) if !live(prior.hub_url()) => {
                tracing::warn!(
                    from = prior.hub_url(),
                    to = destination.hub_url(),
                    "the old NATS broker is fenced; dialing the broker the relocation moves to"
                );
                Self {
                    source: BrokerSource::Handoff,
                    ..Self::from_stored(&destination)
                }
            }
            _ => prior,
        })
    }

    /// The broker `ORBIT_NATS_URL` and `ORBIT_AGENT_NATS_URL` describe: agents dial the Hub's URL unless told
    /// otherwise, and the Hub's host owns the broker.
    pub fn from_env_values(hub_url: Option<String>, agent_url: Option<String>) -> Self {
        let hub_url = hub_url.unwrap_or_else(|| DEFAULT_NATS_URL.to_owned());
        Self {
            owner: db::broker::BrokerOwner::Hub,
            agent_url: agent_url.unwrap_or_else(|| hub_url.clone()),
            hub_url,
            source: BrokerSource::Env,
        }
    }

    pub fn from_stored(stored: &db::broker::BrokerSettings) -> Self {
        Self {
            owner: stored.owner(),
            hub_url: stored.hub_url().to_owned(),
            agent_url: stored.agent_url().to_owned(),
            source: BrokerSource::Stored,
        }
    }

    pub fn owner(&self) -> db::broker::BrokerOwner {
        self.owner
    }

    /// The URL the Hub dials.
    pub fn hub_url(&self) -> &str {
        &self.hub_url
    }

    /// The URL agents dial: written into bootstrapped nodes' `agent.env` and returned by enrollment.
    pub fn agent_url(&self) -> &str {
        &self.agent_url
    }

    pub fn source(&self) -> BrokerSource {
        self.source
    }
}

pub const DEFAULT_GITHUB_API: &str = "https://api.github.com";

/// Orbit's wait for the other change of an Instance's Processes.
const PROCESS_ADMISSION_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Shared state for HTTP handlers and background loops.
#[derive(Clone)]
pub struct AppState {
    pub nats: async_nats::Client,
    /// Boxed: each future that holds the state carries it by value, and would grow with every hook.
    pub hooks: Box<Hooks>,
    pub replica_cleanup: Arc<tokio::sync::Notify>,
    /// Accepted GitHub redeliveries awaiting a new attempt in GitHub's history.
    pub github_webhook_replays:
        Arc<tokio::sync::Mutex<std::collections::HashMap<u64, chrono::DateTime<chrono::Utc>>>>,
    /// The orders and receipts streams.
    pub bus: Arc<bus::Bus>,
    /// The connection to the message bus that comes after NATS.
    pub bus_link: Arc<bus_link::Link>,
    /// Who may use the message bus, and what of it the bus holds.
    pub bus_access: Arc<bus_access::Access>,
    /// What the Hub answers the nodes over the message bus.
    pub asks: asks::Asks,
    /// The Conn observations of late, to know one that comes again.
    pub chats: Arc<crate::conn_relay::Chats>,
    /// The NATS broker this Hub resolved at startup; agents are told its agent URL.
    pub broker: Arc<EffectiveBroker>,
    /// The NATS subject prefix shared with every agent.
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
    /// node:add's SSH step.
    pub bootstrap: Arc<dyn bootstrap::Bootstrap>,
    /// The Hub's NATS user and the auth callout's issuer.
    pub nats_keys: Arc<nats_auth::Keys>,
    /// Each node's live presence (from NATS connection advisories and the message bus) and admitted agent facts (from `NodeState.agent`).
    pub presence: presence::Presence,
    /// What each node saw of its Processes.
    pub process_states: crate::process_states::ProcessStates,
    /// Who each node is on NATS, as far as the Hub holds it in memory.
    pub wires: Arc<crate::node_wire::Wires>,
    pub catalog_ready: crate::conn_relay::catalog::Readiness,
    /// Hub's NATS connection transitions (`(generation, connected)`), bumped on every connect, disconnect, and slow consumer.
    pub nats_connection: Arc<tokio::sync::watch::Sender<(u64, bool)>>,
    /// Coalesced post-commit changes to the node egress inventory.
    pub egress_changed: Arc<tokio::sync::Notify>,
    /// Where API clients subscribe to record events (`ORBIT_REALTIME_URL`).
    pub realtime_url: Option<Arc<str>>,
    /// The HTTP origin nodes are told to reach this Hub at (`ORBIT_HUB_URL`).
    pub hub_url: Option<Arc<str>>,
    /// The idle sleep of development containers.
    /// Every node's open live log streams.
    pub log_streams: logs::Streams,
    /// GitHub's REST API (`ORBIT_GITHUB_API_URL`).
    pub github_api: Arc<str>,
    /// Where the Hub orders public certificates for private Routes.
    pub acme: Arc<crate::acme::Endpoints>,
    #[cfg(any(test, feature = "test-fixtures"))]
    pub task_git_remote: Option<std::path::PathBuf>,
    pub release_alert_webhook: Option<release_alerts::WebhookConfig>,
    /// Committed record events on their way to clients.
    pub events: realtime::Outbox,
    /// Configured ports used by the deny guard and managed list.
    pub firewall_ports: firewall::HubPorts,
    /// Which firewall snapshots the catch-up already tried.
    pub firewall_attempts: firewall::snapshot::Attempts,
    /// When the Hub last tried to settle the grants a worker node reports, by node and Instance.
    pub grants_tried:
        Arc<std::sync::Mutex<std::collections::BTreeMap<(String, u64), std::time::Instant>>>,
    /// Explicit opt-in policy and private repository allowlist for `ci:scaleset:macos-native`.
    pub macos_scaleset_policy: scaleset_macos::MacosNativePolicy,
    /// Reactive wakeup channel bumped whenever a native macOS host slot is cleaned or quarantined.
    pub macos_scaleset_slot_wake: Arc<tokio::sync::watch::Sender<u64>>,
    /// Admission signals this Hub spawned that its enabled extensions have not handled yet.
    pub admission_signals: crate::extensions::AdmissionSignals,
    /// Hub annotation screenshots, under `<data_dir>/annotation-assets/` beside the database.
    pub screenshots: crate::objects::screenshots::Store,
    /// The bulk lane's artifacts, under `<data_dir>/artifacts/` beside the database.
    pub artifacts: crate::objects::artifacts::Store,
    /// Where the Hub serves [`Self::artifacts`].
    pub bulk: bulk::Settings,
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

    /// Checks the Terminal order of `node`, or of every node, against what it reported ([`Hooks::reconcile_terminals`]).
    pub fn reconcile_terminals(&self, node: Option<&str>) {
        if let Some(reconcile) = self.hooks.reconcile_terminals {
            reconcile(self.clone(), node.map(str::to_owned));
        }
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

    /// Connects to NATS as the Hub's own nkey user, the one its stored rotation phase names ([`db::nats_user`]).
    pub async fn connect(config: &Config) -> anyhow::Result<Self> {
        // The broker admits the user of this phase already: `orbit-hub hub-rename` proves it before it stores the phase.
        let phase = db::nats_user::read_stored(std::path::Path::new(&config.db_path))?;
        let nats_keys = nats_auth::Keys::from_seed(&config.nats_seed)?.in_phase(phase);
        let nats_connection = Arc::new(tokio::sync::watch::Sender::new((0_u64, false)));
        let mut options = async_nats::ConnectOptions::with_nkey(nats_keys.connect_seed())
            .name("orbit-hub")
            .event_callback({
                let nats_connection = Arc::clone(&nats_connection);
                move |event| {
                    let nats_connection = Arc::clone(&nats_connection);
                    async move {
                        nats_connection.send_if_modified(|(generation, connected)| {
                            match event {
                                async_nats::Event::Connected => *connected = true,
                                async_nats::Event::Disconnected | async_nats::Event::Closed => {
                                    *connected = false;
                                }
                                async_nats::Event::SlowConsumer(_) if *connected => {}
                                _ => return false,
                            }
                            *generation = generation.wrapping_add(1);
                            true
                        });
                    }
                }
            });
        if config.broker.source() == BrokerSource::Handoff {
            // The old broker is fenced and the destination may still be importing its store: wait for it to start.
            options = options.retry_on_initial_connect();
        }
        let nats = options
            .connect(config.broker.hub_url())
            .await
            .with_context(|| format!("connect to NATS at {}", config.broker.hub_url()))?;
        let ssh = bootstrap::SshBootstrap::new(config.bootstrap.clone())
            .await
            .map_err(anyhow::Error::msg)
            .context("load the Hub's SSH key (<ORBIT_SSH_KEY_DIR>/hub)")?;
        Ok(Self {
            hooks: Box::default(),
            replica_cleanup: Arc::default(),
            github_webhook_replays: Arc::default(),
            nats_keys: Arc::new(nats_keys),
            bus: Arc::new(bus::Bus::new(nats.clone(), &config.subject_prefix)),
            bus_link: Arc::new(bus_link::Link::new(config.bus_endpoint.clone())),
            bus_access: Arc::new(bus_access::Access::new(
                config.serving.as_ref().map(|serving| serving.node.clone()),
            )),
            asks: asks::Asks::default(),
            chats: Arc::default(),
            nats,
            broker: Arc::new(config.broker.clone()),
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
            bootstrap: Arc::new(ssh),
            presence: presence::Presence::default(),
            process_states: Default::default(),
            catalog_ready: Default::default(),
            wires: Default::default(),
            nats_connection,
            egress_changed: Arc::default(),
            realtime_url: config.realtime_url.as_deref().map(Into::into),
            hub_url: config.hub_url.as_deref().map(Into::into),
            log_streams: logs::Streams::default(),
            github_api: config.github_api.as_str().into(),
            acme: Arc::default(),
            #[cfg(any(test, feature = "test-fixtures"))]
            task_git_remote: None,
            release_alert_webhook: config.release_alert_webhook.clone(),
            events: realtime::Outbox::default(),
            firewall_ports: config.firewall_ports,
            firewall_attempts: Default::default(),
            grants_tried: Default::default(),
            macos_scaleset_policy: config.macos_scaleset_policy.clone(),
            macos_scaleset_slot_wake: Arc::new(tokio::sync::watch::Sender::new(0)),
            admission_signals: Default::default(),
            screenshots: crate::objects::screenshots::Store::beside(std::path::Path::new(
                &config.db_path,
            )),
            artifacts: crate::objects::artifacts::Store::beside(std::path::Path::new(
                &config.db_path,
            )),
            bulk: config.bulk.clone(),
            orbit_app_delivery_wake: None,
            orbit_ios_delivery_wake: None,
        })
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
impl AppState {
    /// Test settings and a NATS client that never reaches a server; it keeps retrying in the
    /// background, so node contact fails as it does for an offline node.
    pub async fn offline() -> Self {
        let nats = async_nats::ConnectOptions::new()
            .request_timeout(Some(std::time::Duration::from_millis(50)))
            .retry_on_initial_connect()
            .connect("nats://127.0.0.1:1")
            .await
            .expect("a retrying client connects lazily");
        Self {
            hooks: Box::default(),
            replica_cleanup: Arc::default(),
            github_webhook_replays: Arc::default(),
            bus: Arc::new(bus::Bus::new(
                nats.clone(),
                orbit_proto::DEFAULT_SUBJECT_PREFIX,
            )),
            bus_link: Arc::default(),
            bus_access: Arc::new(bus_access::Access::new(Some(
                crate::testing::SERVING_NODE.into(),
            ))),
            asks: asks::Asks::default(),
            chats: Arc::default(),
            nats,
            broker: Arc::new(EffectiveBroker::from_env_values(None, None)),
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
            bootstrap: Arc::new(bootstrap::testing::FakeBootstrap::default()),
            nats_keys: Arc::new(
                nats_auth::Keys::from_seed("base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=")
                    .expect("a valid test seed"),
            ),
            presence: presence::Presence::default(),
            process_states: Default::default(),
            catalog_ready: Default::default(),
            wires: Default::default(),
            nats_connection: Arc::new(tokio::sync::watch::Sender::new((0_u64, false))),
            egress_changed: Arc::default(),
            realtime_url: None,
            hub_url: None,
            log_streams: logs::Streams::default(),
            github_api: DEFAULT_GITHUB_API.into(),
            acme: Arc::new(crate::acme::Endpoints {
                directory: "http://127.0.0.1:1/directory".into(),
                cloudflare: "http://127.0.0.1:1".into(),
                propagation: std::time::Duration::ZERO,
                poll: std::time::Duration::from_millis(20),
            }),
            task_git_remote: None,
            release_alert_webhook: None,
            events: realtime::Outbox::default(),
            firewall_ports: firewall::HubPorts::default(),
            firewall_attempts: Default::default(),
            grants_tried: Default::default(),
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
            artifacts: crate::objects::artifacts::Store::new(std::env::temp_dir().join(format!(
                "orbit-test-artifacts-{}",
                uuid::Uuid::new_v4().simple()
            ))),
            bulk: bulk::Settings::default(),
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
    /// Has the Cluster Routers, the private DNS and the changed members follow a change of private Routes.
    pub cluster_routes: Option<ClusterRoutes>,
    /// Has a node drop or take the Cluster configuration it missed, unless a change of that Cluster still runs. The caller
    /// holds the node's Route sends. A former Router whose sites or names need what it holds keeps it.
    pub clear_departed_clusters: Option<ClearDepartedClusters>,
    /// Whether the `dns` holder has yet to apply the private DNS zone as the records give it now.
    pub dns_outstanding: Option<DnsOutstanding>,
    pub refresh_vpn: Option<RefreshVpn>,
    pub refresh_vpn_peers: Option<RefreshVpn>,
    pub sync_cluster_lan: Option<SyncClusterLan>,
    /// Converges a managed Mac whose host settings or device Tools are not in place, after a settings change commits
    /// and when the Mac returns. Runs in the background.
    pub reconcile_mac: Option<fn(AppState, String)>,
    /// Sends the named node, or every node, its Remote Control Terminal order when the node has not applied it. Runs in
    /// the background, after a change that the order depends on commits.
    pub reconcile_terminals: Option<fn(AppState, Option<String>)>,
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
    /// Settles the grants of the split worker releases of these Instances, which the worker node reports as unsettled.
    pub settle_split_grants: Option<fn(AppState, String, std::collections::BTreeSet<u64>)>,
    /// Called once after a changed Hub or Project allow list commits.
    pub egress_changed: Option<fn(db::egress::Scope) -> BoxFuture<'static, ()>>,
    pub wake_auto_deploy: Option<fn(i64, AutoDeployWakeReason) -> BoxFuture<'static, ()>>,
    pub converge_runtimes: Option<ConvergeRuntimes>,
    /// The build of one of Orbit's own servers for the node that runs it, which its role's install carries (`role.add`), or
    /// `None` when the Hub has no verified build: the node keeps the one it has.
    pub server_pin: Option<ServerPin>,
    /// Refuses a native Operation that a Project may not schedule.
    pub check_scheduled_operation: Option<CheckScheduledOperation>,
    /// Starts the native Operation of a queued Project schedule run.
    pub start_scheduled_operation: Option<StartScheduledOperation>,
    /// Publishes the branch of a `workflow` run as its one pull request.
    pub publish_run: Option<PublishRun>,
}

use futures::future::BoxFuture;
use operations::{JobError, JobResult};

/// What a change of private Routes asks of the Clusters it holds ([`operations::cluster_routes::RouteChanges`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClusterRoutesStep {
    /// Before it publishes or commits anything: the Routers and the changed members take the configuration or rule they missed.
    /// Fails while that would cut a site or a name off.
    Settle,
    /// After it: they take what the committed Routes give them.
    Refresh,
}

/// One hook for both steps: every clone of the state carries the hooks, and so does each future that holds one.
pub type ClusterRoutes = for<'a> fn(
    &'a AppState,
    ClusterRoutesStep,
    &'a std::collections::BTreeMap<i64, Vec<&'a str>>,
) -> BoxFuture<'a, Result<(), JobError>>;
pub type ClearDepartedClusters =
    for<'a> fn(&'a AppState, &'a str) -> BoxFuture<'a, Result<(), JobError>>;
/// Takes the Operation kind and the Project's id.
pub type CheckScheduledOperation = for<'a> fn(&'a str, i64) -> BoxFuture<'a, api::ApiResult<()>>;
/// Takes the Operation kind, the Project's id and the run. Links the run to the Operation in the transaction that records
/// it ([`db::schedules::link_operation_run`]). A refusal whose details name an `operation_id` means that Operation is
/// still running, so the run is skipped.
pub type StartScheduledOperation = for<'a> fn(
    &'a AppState,
    &'a str,
    i64,
    &'a db::schedules::ProjectScheduleRun,
) -> BoxFuture<'a, api::ApiResult<db::Operation>>;
/// Tries once to bring the commit of a run onto its branch and pull request, or finds that an earlier try did.
pub type PublishRun =
    for<'a> fn(
        &'a AppState,
        &'a db::schedules::workflow::Publication,
    )
        -> BoxFuture<'a, orbit_extension::HostResult<orbit_extension::PublishedPullRequest>>;
pub type RefreshVpn = for<'a> fn(&'a AppState) -> BoxFuture<'a, ()>;
pub type DnsOutstanding = for<'a> fn(&'a AppState) -> BoxFuture<'a, laravel::Result<bool>>;
pub type SyncClusterLan = for<'a> fn(&'a AppState, &'a str) -> BoxFuture<'a, ()>;
pub type ServerPin = for<'a> fn(
    &'a AppState,
    orbit_proto::server_binary::Server,
    &'a str,
) -> BoxFuture<'a, Option<orbit_proto::server_binary::BinaryPin>>;
pub type ResolveBootstrapAgent =
    fn(
        &AppState,
        orbit_proto::role_settings::LinuxArchitecture,
    ) -> BoxFuture<'_, Result<Option<bootstrap::ResolvedAgent>, String>>;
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
mod settings_tests {
    use super::*;

    /// `Config::from_env` reads the process's own environment, so each case runs this test again as a child with exactly
    /// the settings it names.
    #[test]
    fn a_hub_reads_only_its_current_settings() {
        const CHILD: &str = "ORBIT_TEST_SETTINGS_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let config = Config::from_env().unwrap();
            println!(
                "read: keep={} hosts={} label={:?} prefix={} keys={} url={:?}",
                config.release_keep,
                config.hub_hosts.allows("fleet.example.com"),
                crate::operations::conn::hub_label(),
                config.bootstrap.prefix,
                config.bootstrap.key_dir.display(),
                config.hub_url,
            );
            assert_eq!(config.bootstrap.hub_url, config.hub_url);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.db");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE sample (n INTEGER)")
            .unwrap();
        let start = |settings: &[(&str, &str)]| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "--nocapture",
                    "state::settings_tests::a_hub_reads_only_its_current_settings",
                ])
                .env_clear()
                .env(CHILD, "1")
                .env("ORBIT_DB", &db)
                .env("ORBIT_WIREGUARD_CIDR", "10.44.0.0/24")
                .env("ORBIT_NATS_SEED", format!("base64:{}=", "A".repeat(43)))
                .envs(settings.iter().copied())
                .output()
                .unwrap()
        };
        let read = |settings: &[(&str, &str)]| {
            let child = start(settings);
            let output = String::from_utf8(child.stdout).unwrap();
            assert!(child.status.success(), "{output}");
            let (_, line) = output.split_once("read: ").unwrap();
            line.lines().next().unwrap().to_owned()
        };
        let unset = "keep=3 hosts=false label=None prefix=orbit keys=/etc/orbit/ssh url=None";
        assert_eq!(read(&[]), unset);
        // Settings the Hub does not know change nothing, whatever they hold.
        assert_eq!(
            read(&[
                ("ORBIT_UNKNOWN_RELEASE_KEEP", "not a number"),
                ("ORBIT_UNKNOWN_HOSTS", "fleet.example.com"),
                ("ORBIT_UNKNOWN_LABEL", "Fleet Hub"),
            ]),
            unset
        );
        assert_eq!(
            read(&[
                ("ORBIT_HUB_RELEASE_KEEP", "5"),
                ("ORBIT_HUB_HOSTS", "fleet.example.com"),
                ("ORBIT_HUB_LABEL", "Fleet Hub"),
                ("ORBIT_NAME_PREFIX", "orbit-alt"),
                ("ORBIT_HUB_URL", "https://fleet.example.com:8443/"),
            ]),
            r#"keep=5 hosts=true label=Some("Fleet Hub") prefix=orbit-alt keys=/etc/orbit-alt/ssh url=Some("https://fleet.example.com:8443")"#
        );
        assert_eq!(read(&[("ORBIT_HUB_URL", "")]), unset);

        // A damaged origin stops the Hub, and what it says holds no part of the value.
        for url in [
            "fleet.example.com:8443",
            "https://synthetic-user:synthetic-secret@fleet.example.com",
            "https://fleet.example.com/?token=synthetic-secret",
        ] {
            let refused = start(&[("ORBIT_HUB_URL", url)]);
            assert!(!refused.status.success(), "{url}");
            let said = [refused.stdout, refused.stderr].concat();
            let said = String::from_utf8(said).unwrap();
            assert!(
                said.contains("ORBIT_HUB_URL must be an http or https origin"),
                "{said}"
            );
            assert!(!said.contains("synthetic-"), "{said}");
            assert!(!said.contains("fleet.example.com"), "{said}");
        }
    }

    #[test]
    fn only_an_existing_hub_db_is_the_hubs_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hub.db");
        let other = dir.path().join("other.db");
        let refused = |path: &std::path::Path, reason: &str| {
            let error = require_database(path).unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
        };
        // A database under another name is neither served nor taken for the missing one.
        std::fs::write(&other, "live").unwrap();
        refused(&other, "must be named hub.db");
        refused(&db, "no Hub database at");
        assert!(!db.exists());

        // Nor does a link give it the name.
        std::os::unix::fs::symlink(&other, &db).unwrap();
        refused(&db, "is a link");
        std::fs::remove_file(&other).unwrap();
        refused(&db, "is a link");
        assert!(!other.exists());

        std::fs::remove_file(&db).unwrap();
        std::fs::write(&db, "").unwrap();
        refused(&db, "no Hub database at");
        std::fs::write(&db, "live").unwrap();
        require_database(&db).unwrap();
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

#[cfg(test)]
mod broker_tests {
    use super::*;
    use crate::db::broker::{BrokerOwner, CREATE_TABLE};

    #[tokio::test(start_paused = true)]
    async fn offline_nats_requests_time_out_promptly() {
        let state = AppState::offline().await;
        let request = state.nats.request("test.offline", Default::default());
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), request)
            .await
            .expect("offline NATS requests should fail within one second")
            .expect_err("the offline client cannot receive a reply");
        assert_eq!(error.kind(), async_nats::RequestErrorKind::TimedOut);
    }

    fn database(dir: &tempfile::TempDir, statements: &[&str]) -> std::path::PathBuf {
        let path = dir.path().join("orbit.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        for statement in statements {
            conn.execute_batch(statement).unwrap();
        }
        path
    }

    fn env(hub: Option<&str>, agent: Option<&str>) -> (Option<String>, Option<String>) {
        (hub.map(Into::into), agent.map(Into::into))
    }

    #[test]
    fn env_only_deployments_resolve_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let unmigrated = database(&dir, &["CREATE TABLE nodes (name TEXT)"]);
        let migrated_dir = tempfile::tempdir().unwrap();
        let migrated = database(&migrated_dir, &[CREATE_TABLE]);
        for path in [dir.path().join("fresh.db"), unmigrated, migrated] {
            for ((hub, agent), want_hub, want_agent) in [
                (env(None, None), DEFAULT_NATS_URL, DEFAULT_NATS_URL),
                (
                    env(Some("nats://127.0.0.1:4252"), None),
                    "nats://127.0.0.1:4252",
                    "nats://127.0.0.1:4252",
                ),
                (
                    env(Some("nats://127.0.0.1:4252"), Some("nats://10.8.0.1:4252")),
                    "nats://127.0.0.1:4252",
                    "nats://10.8.0.1:4252",
                ),
            ] {
                let broker = EffectiveBroker::resolve(&path, hub, agent).unwrap();
                assert_eq!(broker.source(), BrokerSource::Env, "{}", path.display());
                assert_eq!(broker.owner(), BrokerOwner::Hub);
                assert_eq!(broker.hub_url(), want_hub);
                assert_eq!(broker.agent_url(), want_agent);
            }
        }
        assert!(
            !dir.path().join("fresh.db").exists(),
            "resolving creates no database"
        );
    }

    #[test]
    fn a_stored_record_overrides_the_env_for_every_subsystem() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(
            &dir,
            &[
                CREATE_TABLE,
                "INSERT INTO hub_broker_settings VALUES
                 (1, 'external', 'nats://127.0.0.1:4322', 'nats://10.8.0.1:4323', '2026-12-18 12:00:00+00:00')",
            ],
        );
        let (hub, agent) = env(Some("nats://127.0.0.1:4222"), Some("nats://10.8.0.1:4222"));
        let broker = EffectiveBroker::resolve(&path, hub, agent).unwrap();
        assert_eq!(broker.source(), BrokerSource::Stored);
        assert_eq!(broker.owner(), BrokerOwner::External);
        assert_eq!(broker.hub_url(), "nats://127.0.0.1:4322");
        assert_eq!(broker.agent_url(), "nats://10.8.0.1:4323");

        let ports = firewall::HubPorts::for_broker("127.0.0.1:8080", &broker, None, 51820)
            .unwrap()
            .transport();
        assert_eq!(ports.nats.get(), 4322);
        assert_eq!(ports.agent_nats.get(), 4323);
    }

    /// A pending relocation handoff decides by liveness: the old broker while it accepts connections, the destination
    /// once it is fenced. The handoff never applies on its own.
    #[test]
    fn a_pending_handoff_dials_the_old_broker_until_it_is_fenced() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(
            &dir,
            &[
                CREATE_TABLE,
                db::broker::CREATE_HANDOFF_TABLE,
                "INSERT INTO hub_broker_handoff VALUES
                 (1, '00000000-0000-0000-0000-000000000001', 'nats://10.6.0.11:4222', 'nats://10.6.0.11:4222', '')",
            ],
        );
        let (hub, agent) = env(Some("nats://127.0.0.1:4222"), None);
        let alive = EffectiveBroker::resolve_with(&path, hub.clone(), agent.clone(), |url| {
            assert_eq!(url, "nats://127.0.0.1:4222");
            true
        })
        .unwrap();
        assert_eq!(alive.source(), BrokerSource::Env);
        assert_eq!(alive.hub_url(), "nats://127.0.0.1:4222");
        let fenced = EffectiveBroker::resolve_with(&path, hub, agent, |_| false).unwrap();
        assert_eq!(fenced.source(), BrokerSource::Handoff);
        assert_eq!(fenced.owner(), BrokerOwner::External);
        assert_eq!(fenced.hub_url(), "nats://10.6.0.11:4222");
        assert_eq!(fenced.agent_url(), "nats://10.6.0.11:4222");
        // Without a handoff the liveness of the stored broker is never asked.
        let plain_dir = tempfile::tempdir().unwrap();
        let plain = database(
            &plain_dir,
            &[CREATE_TABLE, db::broker::CREATE_HANDOFF_TABLE],
        );
        let broker = EffectiveBroker::resolve_with(&plain, None, None, |_| {
            panic!("no probe without a handoff")
        })
        .unwrap();
        assert_eq!(broker.source(), BrokerSource::Env);
    }

    #[test]
    fn an_invalid_stored_record_refuses_startup() {
        let dir = tempfile::tempdir().unwrap();
        let path = database(
            &dir,
            &[
                CREATE_TABLE,
                "INSERT INTO hub_broker_settings VALUES (1, 'hub', 'nats://127.0.0.1:4222', 'udp://x:1', '')",
            ],
        );
        let err = EffectiveBroker::resolve(&path, None, None).unwrap_err();
        assert!(
            format!("{err:#}").contains("agent_url must be a nats"),
            "{err:#}"
        );
    }
}
