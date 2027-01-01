//! The node state digest ([`NodeState`]), put into the node state bucket (`$KV.<prefix>_node_state.<node>`): each installed role's
//! plan digests and drift, the installed apt packages, release Tools and agent version, and a
//! digest of the agent settings.
//!
//! The observer rechecks drift briefly and reads again when an action finished, when dpkg's status or the role
//! marks changed (checked every heartbeat), and on the last heartbeat before [`STATE_INTERVAL_SECS`]
//! pass since its last publish. It publishes when the state changed or on that last heartbeat, the
//! rule of `FactSender` in `apps/agent/src/facts.rs` (hardimpactdev/orbit `main`). So a publish
//! follows the one before it within the interval and one read, even when an action woke a read in
//! between that sent nothing, well within the bucket's 75 s max age.
//!
//! Role and settings digests are keyed with a random key made at agent start that never leaves
//! the process. They compare equal only within one message stream, which is all the Hub
//! needs, and reveal nothing about what they cover (the Instance proxy may carry a login).

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use orbit_agent::Uplink;
use orbit_agent_vpn::health::Tunnel;
use orbit_proto::{
    HEARTBEAT_INTERVAL_SECS,
    state::{
        BrokerConnectionState, BrokerObservation, DnsObservation, DnsResolutionObservation,
        KernelObservation, NodeState, RoleState, STATE_INTERVAL_SECS, Sequence, TimeObservation,
        WireGuardInterfaceState, WireGuardObservation, WireGuardPeerObservation,
    },
};
use sha2::{Digest, Sha256};

use orbit_proto::conn_server::{ConnServerInstall, ConnServerObservation};

use crate::executor::hub_switch;
use crate::executor::roles::runtime::ActiveConnServer;
use crate::executor::roles::{self, Settings, check};
use crate::executor::{
    firewall,
    node_setup::{Files, fleet_root_ca},
    role,
    terminal::Terminal,
};
use orbit_agent_tools::agent_install::runtime;

const STATE_INTERVAL: Duration = Duration::from_secs(STATE_INTERVAL_SECS);
const HEARTBEAT: Duration = Duration::from_secs(HEARTBEAT_INTERVAL_SECS);
const REBOOT_MARKER: &str = "/var/run/reboot-required";
pub(crate) const RUNTIME_PARTS_DRIFT: &str = "reclaim runtime downloads";
/// How long after a read whose state was published the same state is published again: the last heartbeat tick before
/// [`STATE_INTERVAL`] passes.
const KEEPALIVE: Duration = STATE_INTERVAL.saturating_sub(HEARTBEAT);

/// The per-process key for reported digests.
#[derive(Clone)]
pub struct SessionKey([u8; 32]);

impl SessionKey {
    /// 32 random bytes.
    pub fn new() -> std::io::Result<Self> {
        use std::io::Read;
        let mut key = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
        Ok(Self(key))
    }

    /// The keyed digest of `value`: 32 hex characters of HMAC-SHA256.
    pub fn mark(&self, value: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).expect("HMAC takes any key length");
        mac.update(value.as_bytes());
        check::hex(&mac.finalize().into_bytes()[..16])
    }
}

/// Reads local role facts and checks the host firewall against its persisted mode.
pub fn observe(s: &Settings, node: &str, key: &SessionKey) -> NodeState {
    let observed_at = chrono::Utc::now();
    let effective = s.effective();
    let s = &effective;
    let packages = super::packages::installed();
    let plans: Vec<(String, Vec<roles::Step>)> = role::installed_roles(&s.role_marks())
        .into_iter()
        .map(|r| {
            let steps = roles::install(&r, s);
            (r, steps)
        })
        .collect();
    let facts = check::Facts::read(
        packages.keys().cloned().collect(),
        &plans.iter().map(|(_, p)| p.as_slice()).collect::<Vec<_>>(),
    );
    let mut roles: BTreeMap<_, _> = plans
        .iter()
        .map(|(r, steps)| {
            let state = RoleState {
                planned: key.mark(&check::plan_digest(steps)),
                applied: role::applied(s, r).map(|d| key.mark(&d)),
                drift: check::drift(steps, &facts),
            };
            (r.clone(), state)
        })
        .collect();
    let (conn_server, mut conn_server_observation) =
        observe_conn_server_at(Path::new(&roles::runtime::root(s)), s.conn_server.as_ref());
    let host = crate::executor::providers::Host::live(s);
    conn_server_observation.provider_cli_pending = host.needs_work();
    conn_server_observation.host = host.observe_conn_server();
    conn_server_observation.problem = orbit_agent::conn_guest::register::problem();
    // A run can stop after writing the role mark but before reclaiming downloads.
    // Without a host Conn service only an app role can request that cleanup.
    let apps = ["app-dev", "app-prod"];
    if !conn_server_observation.provider_cli_pending
        && apps.iter().any(|name| roles.contains_key(*name))
        && host.has_disposable_parts()
    {
        for name in apps {
            if let Some(role) = roles.get_mut(name) {
                role.drift.push(RUNTIME_PARTS_DRIFT.into());
            }
        }
    }
    let provider_clis = host.report_clis(
        Path::new(&s.state),
        apps.iter().any(|name| roles.contains_key(*name)),
    );
    NodeState {
        provider_clis,
        apt_auto_upgrades_disabled: Some(crate::host_maintenance::apt_auto_upgrades_disabled()),
        fleet_root_ca_sha256: Some(fleet_root_ca::observed_sha256(&Files::system(), &s.prefix)),
        reboot_required: crate::host_maintenance::reboot_required(
            std::env::consts::OS,
            Path::new(REBOOT_MARKER),
        ),
        kernel: super::kernel::observe(),
        time: Some(super::time::observe()),
        dns: Some(super::dns::observe(Some(s.wireguard_interface()))),
        node: node.into(),
        observed_at,
        roles,
        tools: tools(s, packages),
        tool_names: BTreeMap::new(),
        tool_updates: BTreeMap::new(),
        tool_updates_checked_at: None,
        packages: Default::default(),
        settings: key.mark(&format!("{s:?}")),
        reserved: crate::executor::tools::reserved(s)
            .into_iter()
            .map(|(package, code)| (package, code.to_owned()))
            .collect(),
        role_settings: Some(s.role_settings_digest()),
        pki: s.pki.as_ref().map(orbit_proto::pki::NodePki::digest),
        runtimes: Some(s.runtimes().digest()),
        development_mail: roles::ai_forwarder::has_app_dev(s)
            .then(|| roles::mailpit::Files::of(s).settled())
            .flatten()
            .map(|target| target.to_string()),
        conn_server,
        conn_server_observation: Some(conn_server_observation),
        bridge_address: bridge_address(s),
        firewall: firewall::observe(s),
        wireguard_peer: orbit_agent_vpn::observe(s.wireguard_interface(), &s.prefix),
        wireguard: Some(wireguard(
            s.wireguard_interface(),
            orbit_agent_vpn::tunnel(s.wireguard_interface(), &s.prefix),
            observed_at,
        )),
        // The observer's loop adds the live client state ([`Broker::observe`]).
        broker: None,
        // The observer's loop adds its latest resolution probes ([`super::dns::Probes`]), which run on their own
        // cadence.
        dns_resolution: None,
        apt_repositories: super::packages::apt_repositories(&s.prefix),
        instance_power: match instance_power(s) {
            Ok(power) => power,
            Err(error) => {
                tracing::warn!(%error, "read development Instance power");
                BTreeMap::new()
            }
        },
        remote_control: None,
        vm_observations: BTreeMap::new(),
        devices: None,
        device_settings: None,
        // Only the running agent knows them ([`with_terminal`]).
        remote_control_terminal: None,
        remote_control_terminal_digest: None,
        vm_templates: Vec::new(),
        database_sizes: crate::database_metrics::sizes(&s.state),
        running_vm_templates: Vec::new(),
        vm_template_clis: None,
        lan_addresses: Vec::new(),
        // The observer's loop adds the agent's own facts, boot_id and sequence number.
        agent: None,
        boot_id: None,
        seq: 0,
        // Every Linux agent also carries out `remote_control.drop_peer`: no node serves a Terminal it cannot revoke.
        extra_capabilities: vec![
            orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY.to_owned(),
            orbit_proto::FIREWALL_UFW_RETIRE_CAPABILITY.to_owned(),
            // `node.converge` and `role.add` keep the origin. A Mac's agent cannot yet.
            orbit_proto::HUB_URL_CAPABILITY.to_owned(),
            orbit_proto::process_states::CAPABILITY.to_owned(),
        ],
        apple_signing_team_id: None,
        apple_signing_targets: Vec::new(),
        app_install_targets: Vec::new(),
        ios_delivery_targets: BTreeMap::new(),
    }
}

fn timestamp(at: chrono::DateTime<chrono::Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The tunnel observation from the kernel's answer for `interface`. A kernel that could not be read leaves the state
/// unknown (null), never a failure.
fn wireguard(
    interface: &str,
    tunnel: std::io::Result<Tunnel>,
    observed_at: chrono::DateTime<chrono::Utc>,
) -> WireGuardObservation {
    let (interface_state, peers) = match tunnel {
        Ok(Tunnel::Up { peers, .. }) => (
            Some(WireGuardInterfaceState::Up),
            Some(
                peers
                    .into_iter()
                    .map(|peer| WireGuardPeerObservation {
                        public_key: peer.public_key,
                        last_handshake_at: peer
                            .last_handshake
                            .filter(|at| !at.is_zero())
                            .and_then(|at| {
                                chrono::DateTime::from_timestamp(
                                    i64::try_from(at.as_secs()).ok()?,
                                    at.subsec_nanos(),
                                )
                            })
                            .map(timestamp),
                        rx_bytes: peer.rx_bytes,
                        tx_bytes: peer.tx_bytes,
                        path: peer.path,
                    })
                    .collect(),
            ),
        ),
        Ok(Tunnel::Down) => (Some(WireGuardInterfaceState::Down), None),
        Ok(Tunnel::Missing) => (Some(WireGuardInterfaceState::Missing), None),
        Err(error) => {
            tracing::debug!(%error, "read the WireGuard tunnel");
            (None, None)
        }
    };
    WireGuardObservation {
        interface: Some(interface.to_owned()),
        interface_state,
        peers,
        observed_at: Some(timestamp(observed_at)),
    }
}

/// The broker the agent uses, without credentials, and its client's live connection state.
///
/// The target is asked for on each read: a hub switch moves the running client to another broker
/// ([`hub_switch::Broker`]) without a restart, so the URL the agent started with is not enough.
#[derive(Clone)]
pub struct Broker {
    active: hub_switch::Broker,
    switch: crate::hub_switch::Store,
    /// None while the agent has no such connection.
    state: Arc<dyn Fn() -> Option<BrokerConnectionState> + Send + Sync>,
}

impl Broker {
    /// The broker that `active` has in effect, and the agent's connection there. `switch` is the saved hub switch.
    pub fn new(active: hub_switch::Broker, switch: crate::hub_switch::Store) -> Self {
        let connection = active.clone();
        Self::with_state(active, switch, move || {
            Some(match connection.state()? {
                async_nats::connection::State::Connected => BrokerConnectionState::Connected,
                async_nats::connection::State::Disconnected => BrokerConnectionState::Disconnected,
                async_nats::connection::State::Pending => BrokerConnectionState::Pending,
            })
        })
    }

    pub(crate) fn with_state(
        active: hub_switch::Broker,
        switch: crate::hub_switch::Store,
        state: impl Fn() -> Option<BrokerConnectionState> + Send + Sync + 'static,
    ) -> Self {
        Self {
            active,
            switch,
            state: Arc::new(state),
        }
    }

    /// The broker in effect now. An unreadable switch state leaves the target unknown: the agent cannot tell then
    /// whether its broker is about to change, or was retired.
    fn target(&self) -> Option<String> {
        match self.switch.load() {
            Ok(_) => broker_target(&self.active.url()),
            Err(error) => {
                tracing::debug!(
                    error = format!("{error:#}"),
                    "read the hub switch for the broker target"
                );
                None
            }
        }
    }

    /// The connection as it is now; none for an agent that left NATS, which has nothing to say about a broker. Reads the hub switch
    /// file, so it runs off the async runtime.
    pub(crate) fn observe(&self, at: chrono::DateTime<chrono::Utc>) -> Option<BrokerObservation> {
        Some(BrokerObservation {
            state: Some((self.state)()?),
            target: self.target(),
            observed_at: Some(timestamp(at)),
        })
    }
}

/// The NATS server list `url` (comma separated) as `scheme://host:port` entries: no userinfo, token, path, query or
/// fragment survives. An entry that does not parse is left out rather than echoed; `None` when none parses.
fn broker_target(url: &str) -> Option<String> {
    let servers: Vec<String> = url
        .split(',')
        .map(str::trim)
        .filter(|server| !server.is_empty())
        .filter_map(|server| server.parse::<async_nats::ServerAddr>().ok())
        .filter(|server| !server.host().is_empty())
        .map(|server| {
            let host = server.host();
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host.to_owned()
            };
            format!("{}://{host}:{}", server.scheme(), server.port())
        })
        .collect();
    (!servers.is_empty()).then(|| servers.join(","))
}

/// Truthfully reports the active Conn Server identity digest only when `<state>/conn-server.json` holds
/// a valid identity AND `<runtime_root>/conn-server/current` resolves to that identity's archive digest
/// folder on disk with all required Conn Server files present.
#[cfg(test)]
fn observed_conn_server_at(
    runtime_root: &Path,
    conn_server: Option<&orbit_proto::conn_server::ConnServerIdentity>,
) -> Option<String> {
    observe_conn_server_at(runtime_root, conn_server).0
}

/// The host Conn Server as [`NodeState::conn_server`] and [`NodeState::conn_server_observation`] report it: the verified
/// identity's digest only when it is the complete active install, and the install state with the release ID
/// `current` actually names. The observation's `instances` are left for [`with_instance_conn_servers`].
fn observe_conn_server_at(
    runtime_root: &Path,
    conn_server: Option<&orbit_proto::conn_server::ConnServerIdentity>,
) -> (Option<String>, ConnServerObservation) {
    let verified = conn_server.filter(|identity| identity.validate().is_ok());
    let (install, active) = match roles::runtime::inspect_active_conn_server(runtime_root) {
        ActiveConnServer::Missing => (ConnServerInstall::Missing, None),
        ActiveConnServer::Corrupt => (ConnServerInstall::Corrupt, None),
        ActiveConnServer::Unavailable => (ConnServerInstall::Unavailable, None),
        ActiveConnServer::Active { id, .. } => {
            let install = if verified.is_some_and(|identity| identity.sha256 == id) {
                ConnServerInstall::Current
            } else {
                ConnServerInstall::Mismatched
            };
            (install, Some(id))
        }
    };
    let digest = verified
        .filter(|_| install == ConnServerInstall::Current)
        .map(orbit_proto::conn_server::ConnServerIdentity::digest);
    (
        digest,
        ConnServerObservation {
            host: None,
            problem: None,
            provider_cli_pending: false,
            install,
            active,
            instances: BTreeMap::new(),
        },
    )
}

/// Adds the reconciliation outcome of each running Instance's Conn Server, which only the running Orbit Agent knows,
/// to `state`'s Conn Server observation. Only outcomes from a container run that is still current are reported.
pub(crate) fn with_instance_conn_servers(
    state: NodeState,
    conn_servers: &orbit_agent::conn_guest::DeferredConnServerSet,
) -> NodeState {
    with_instance_conn_servers_using(
        state,
        conn_servers,
        crate::executor::instance::running_since,
    )
}

pub(crate) fn with_instance_conn_servers_using(
    mut state: NodeState,
    conn_servers: &orbit_agent::conn_guest::DeferredConnServerSet,
    running_since: impl FnMut(&str, &str) -> Result<Option<String>, String>,
) -> NodeState {
    if let Some(observation) = state.conn_server_observation.as_mut() {
        observation.instances = conn_servers.observations(running_since);
    }
    state
}

/// Adds how the Remote Control Terminal stands now, and the order in force, to `state`.
pub(crate) fn with_terminal(mut state: NodeState, terminal: &Terminal) -> NodeState {
    let report = terminal.report();
    state.remote_control_terminal = report.status;
    state.remote_control_terminal_digest = report.digest;
    state
}

fn instance_power(s: &Settings) -> Result<BTreeMap<u64, orbit_proto::PowerState>, String> {
    use orbit_proto::PowerState::{Asleep, Awake};
    orbit_caddy::block_on(async {
        let held = crate::executor::roles::caddy::node(s).hold().await?;
        let state = held.state();
        Ok(state
            .sites
            .values()
            .filter_map(|site| site.instance())
            .map(|id| (id, Awake))
            .chain(state.sleeping.keys().map(|&id| (id, Asleep)))
            .collect())
    })?
}

/// The Instance bridge's address, when the node has the bridge. A failed read reports none and is logged; the next
/// report reads it again.
fn bridge_address(s: &Settings) -> Option<String> {
    match roles::access::bridge_gateway(s) {
        Ok(address) => address.map(|a| a.to_string()),
        Err(error) => {
            tracing::warn!(%error, "read the Instance bridge address");
            None
        }
    }
}

/// Installed packages per Tool Manager: dpkg's `apt` packages, the `release` Tools in place, and
/// the `orbit` Tool (`orbit-agent`) at the version of the agent folder it runs from.
fn tools(
    s: &Settings,
    apt: BTreeMap<String, String>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    tools_with_root(
        &Path::new(&s.opt()).join("tools"),
        Path::new(&s.agent_folder()),
        Path::new(&s.agent.path),
        apt,
    )
}

fn tools_with_root(
    release_tools_dir: &Path,
    agent_root: &Path,
    agent_exe: &Path,
    apt: BTreeMap<String, String>,
) -> BTreeMap<String, BTreeMap<String, String>> {
    let release = super::packages::release_versions(release_tools_dir);
    let agent: BTreeMap<String, String> = runtime::version_of(agent_root, agent_exe)
        .map(|v| (orbit_agent_tools::agent_install::PACKAGE.to_owned(), v))
        .into_iter()
        .collect();
    BTreeMap::from([
        ("apt".to_owned(), apt),
        ("release".to_owned(), release),
        (
            orbit_agent_tools::agent_install::ORBIT_MANAGER.to_owned(),
            agent,
        ),
    ])
}

/// Decides when to read and publish: a state whose content changed, a new connection generation, or any state
/// when [`KEEPALIVE`] passed since the read of the last one published. Only a publish moves that time and records the
/// digest and generation: a read that sends nothing, or a publish that fails, never puts the next one off.
#[derive(Default)]
struct Sender {
    /// The content of the last state published, when its read started, and the connected generation it went out on.
    last: Option<(String, Instant, Option<u64>)>,
}

impl Sender {
    /// Whether a read at `now` is due without a change or a wake: nothing was published yet, the connection moved
    /// to a new connected generation, or [`KEEPALIVE`] passed.
    fn stale(&self, now: Instant, connected_generation: Option<u64>) -> bool {
        self.last.as_ref().is_none_or(|(_, at, generation)| {
            (connected_generation.is_some() && *generation != connected_generation)
                || now.duration_since(*at) >= KEEPALIVE
        })
    }

    /// Whether `state`, read at `read_at` on `connected_generation`, is published.
    fn due(&self, state: &NodeState, read_at: Instant, connected_generation: Option<u64>) -> bool {
        match &self.last {
            Some((digest, _, _)) => {
                *digest != content(state) || self.stale(read_at, connected_generation)
            }
            None => true,
        }
    }

    fn sent(&mut self, state: &NodeState, read_at: Instant, connected_generation: Option<u64>) {
        self.last = Some((content(state), read_at, connected_generation));
    }
}

/// A digest of the state that can trigger publication. Metrics are sampled when a publish is due.
fn content(state: &NodeState) -> String {
    let body = serde_json::to_vec(&(
        state.reboot_required,
        state.kernel.as_ref().map(KernelObservation::facts),
        state.time.as_ref().map(TimeObservation::facts),
        state.dns.as_ref().map(DnsObservation::facts),
        &state.roles,
        &state.tools,
        &state.settings,
        &state.reserved,
        &state.apt_repositories,
        &state.role_settings,
        (&state.runtimes, &state.development_mail),
        (&state.conn_server, &state.conn_server_observation),
        &state.firewall,
        &state.wireguard_peer,
        // Handshake times, byte counters and sampling times advance on every read: only the facts count.
        (
            state.wireguard.as_ref().map(WireGuardObservation::facts),
            state.broker.as_ref().map(BrokerObservation::facts),
            state
                .dns_resolution
                .as_ref()
                .map(DnsResolutionObservation::facts),
        ),
        (
            &state.instance_power,
            &state.agent,
            &state.remote_control_terminal,
            &state.remote_control_terminal_digest,
        ),
    ))
    .expect("state serializes");
    check::hex(&Sha256::digest(body))
}

/// What changes when dpkg installs or removes a package, a role mark changes, or a file, folder
/// or link an installed role writes is edited, moved or gets another owner or mode: the status
/// change time (`ctime`) of each, read without opening the file.
fn stamp(s: &Settings) -> Vec<(String, Option<(i64, i64)>)> {
    let effective = s.effective();
    let s = &effective;
    let changed = |p: &str| {
        std::fs::symlink_metadata(p)
            .ok()
            .map(|m| (m.ctime(), m.ctime_nsec()))
    };
    let mut paths = vec![
        super::packages::DPKG_STATUS.to_string(),
        REBOOT_MARKER.to_owned(),
        s.role_settings_path(),
        s.runtimes_path(),
        s.conn_server_path(),
        orbit_agent_tools::agent_install::record_path(Path::new(&s.state))
            .to_string_lossy()
            .into_owned(),
        format!(
            "{}/{}/current",
            roles::runtime::root(s),
            roles::runtime::conn_server::DIR_NAME
        ),
        "/etc/chrony/chrony.conf".to_owned(),
        "/etc/chrony/conf.d".to_owned(),
        "/etc/chrony/sources.d".to_owned(),
        "/etc/resolv.conf".to_owned(),
        "/etc/apt/sources.list.d".to_owned(),
        "/etc/apt/keyrings".to_owned(),
    ];
    paths.extend(firewall::watched(s));
    for r in role::installed_roles(&s.role_marks()) {
        paths.push(format!("{}/{r}", s.role_marks()));
        paths.extend(check::watched_paths(&roles::install(&r, s)));
    }
    paths
        .into_iter()
        .map(|p| {
            let c = changed(&p);
            (p, c)
        })
        .chain([(
            "firewall emergency opening".to_owned(),
            firewall::emergency_open(s).then_some((0, 0)),
        )])
        .collect()
}

/// The firewall repair that runs beside the reports. A changed table waits for the Hub, which reads these reports.
#[derive(Default)]
struct Repair(tokio::task::JoinSet<()>);

impl Repair {
    /// Starts `repair` unless the last one still runs.
    fn start(&mut self, repair: impl FnOnce() -> Result<(), String> + Send + 'static) {
        while let Some(ended) = self.0.try_join_next() {
            if let Err(error) = ended {
                tracing::warn!(%error, "firewall reconciliation task failed");
            }
        }
        if self.0.is_empty() {
            self.0.spawn_blocking(move || {
                if let Err(error) = repair() {
                    tracing::warn!(%error, "firewall reconciliation failed");
                }
            });
        }
    }
}

const DRIFT_RECHECK: &[Duration] = &[
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

type DriftSig = Vec<(String, Vec<String>)>;

// The map already orders roles by name. A plan mismatch alone needs a converge.
fn drift_signature(roles: &BTreeMap<String, RoleState>) -> DriftSig {
    roles
        .iter()
        .filter(|(_, role)| !role.drift.is_empty())
        .map(|(name, role)| (name.clone(), role.drift.clone()))
        .collect()
}

// Local systemd units and containers can start without changing watched ctimes
// or sending a NATS event. Only recheck drift, remembering exhausted signatures
// so neither healthy nodes nor persistent failures need extra steady-state reads.
#[derive(Default)]
struct DriftBackoff {
    active: Option<(DriftSig, usize)>,
}

impl DriftBackoff {
    fn record(&mut self, sig: DriftSig, now: Instant, reset: bool) -> Option<Instant> {
        if sig.is_empty() {
            self.active = None;
            return None;
        }
        let step = match &mut self.active {
            Some((previous, step)) if !reset && *previous == sig => {
                *step = (*step + 1).min(DRIFT_RECHECK.len());
                *step
            }
            _ => {
                self.active = Some((sig, 0));
                0
            }
        };
        DRIFT_RECHECK.get(step).map(|&delay| now + delay)
    }
}

/// Reports the node's state to the Hub over `uplink` on change and every [`STATE_INTERVAL`], and at once whenever `connection` is
/// back. `sequence` numbers the reports of the whole process, over every transport. `changed`
/// wakes it after an action; `broker` adds the agent's live NATS connection to each read. `conn_servers` holds the Conn Server
/// reconciliation outcome of each running Instance, and `terminal` how the Terminal stands. The DNS resolution probes run every
/// [`super::dns::PROBE_INTERVAL`] on a heartbeat tick, and a probe whose facts changed wakes a read.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    uplink: Uplink,
    sequence: Sequence,
    settings: Settings,
    node: String,
    key: SessionKey,
    changed: Arc<tokio::sync::Notify>,
    running: crate::executor::bus::Running,
    conn_servers: Arc<orbit_agent::conn_guest::DeferredConnServerSet>,
    terminal: Arc<Terminal>,
    broker: Broker,
    facts: super::Facts,
    mut connection: orbit_ai_forwarder::Connection,
) {
    let settings = Arc::new(settings);
    let mut sender = Sender::default();
    let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    // Mark the current connection state seen so an already-connected startup does not race the first tick.
    let _ = connection.borrow_and_update();
    let mut owners = tokio::task::JoinSet::new();
    let mut last_stamp = None;
    let mut drift_backoff = DriftBackoff::default();
    let mut drift_next: Option<Instant> = None;
    let mut repair = Repair::default();
    let mut probes = super::dns::Probes::new(super::dns::ProbeTargets::system(
        &settings.state,
        settings.wireguard_interface(),
    ));
    loop {
        let (by_action, by_recheck, by_connect) = tokio::select! {
            _ = tick.tick() => (false, false, false),
            () = changed.notified() => (true, false, false),
            () = orbit_agent::conn_relay::wait_for_connect(&mut connection) => (false, false, true),
            () = async {
                match drift_next {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            } => (false, true, false),
        };
        roles::egress::owners::track(&mut owners, &settings);
        if by_recheck {
            drift_next = None;
        }
        let connected_generation = {
            let (generation, connected) = *connection.borrow_and_update();
            connected.then_some(generation)
        };
        let probed_at = Instant::now();
        let mut by_probe = false;
        if probes.due(probed_at) {
            let targets = probes.targets().clone();
            match tokio::task::spawn_blocking(move || super::dns::probe(&targets)).await {
                Ok(observed) => by_probe = probes.record(probed_at, observed),
                Err(err) => tracing::warn!(%err, "probe DNS resolution"),
            }
        }
        let woken = by_action || by_recheck || by_probe || by_connect;
        let read_at = Instant::now();
        let s = settings.clone();
        let now_stamp = match tokio::task::spawn_blocking(move || stamp(&s)).await {
            Ok(stamp) => stamp,
            Err(err) => {
                tracing::warn!(%err, "read node state stamp");
                continue;
            }
        };
        if !woken
            && !sender.stale(read_at, connected_generation)
            && last_stamp.as_ref() == Some(&now_stamp)
        {
            continue;
        }
        let (s, n, k, b, f) = (
            settings.clone(),
            node.clone(),
            key.clone(),
            broker.clone(),
            facts.clone(),
        );
        let probed = probes.latest();
        let st = conn_servers.clone();
        let terminal = Arc::clone(&terminal);
        let mut state = match tokio::task::spawn_blocking(move || {
            let mut state = with_instance_conn_servers(observe(&s, &n, &k), &st);
            state.broker = b.observe(chrono::Utc::now());
            if let Some(probed) = probed {
                probed.report(&mut state);
            }
            state.agent = Some(f.agent_state());
            // Last: a change from here on asks for another read.
            with_terminal(state, &terminal)
        })
        .await
        {
            Ok(state) => state,
            Err(err) => {
                tracing::warn!(%err, "read node state");
                drift_next = None;
                continue;
            }
        };
        // While the agent's restart is next, the repair is left for the restarted agent.
        if (state
            .firewall
            .as_ref()
            .is_none_or(|state| state.repairs_itself())
            || firewall::outdated(&settings))
            && let Some(hold) = running.hold()
        {
            let settings = settings.clone();
            repair.start(move || {
                let _hold = hold;
                firewall::repair(&settings)
            });
        }
        last_stamp = Some(now_stamp);
        drift_next = drift_backoff.record(drift_signature(&state.roles), Instant::now(), by_action);
        if !sender.due(&state, read_at, connected_generation) {
            continue;
        }
        sequence.stamp(&mut state);
        let over = uplink.now();
        match over.report_state(&state).await {
            // The Hub has to hear it the way that the agent goes now, and only that proves the agent's health.
            Ok(()) if over.is_bus() != uplink.is_bus() => {}
            Ok(()) => {
                sender.sent(&state, read_at, connected_generation);
                facts.write_health(state.observed_at);
            }
            Err(err) => tracing::warn!(%err, "the Hub did not confirm the node state"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A firewall change that waits for the Hub holds up no report, and starts no second one.
    #[tokio::test]
    async fn a_waiting_firewall_repair_leaves_the_reports_running() {
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = || {
            let runs = Arc::clone(&runs);
            move || runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        };
        let mut repair = Repair::default();
        let first = count();
        repair.start(move || {
            first();
            ended.recv().map_err(|error| error.to_string())
        });
        let second = count();
        repair.start(move || {
            second();
            Ok(())
        });
        end.send(()).unwrap();
        repair.0.join_next().await.unwrap().unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
        let third = count();
        repair.start(move || {
            third();
            Ok(())
        });
        repair.0.join_next().await.unwrap().unwrap();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn drift_rechecks_stop_even_across_keepalives() {
        let mut backoff = DriftBackoff::default();
        let sig = || vec![("app-dev".into(), vec!["proxy".into()])];
        let mut now = Instant::now();
        for ms in [250, 500, 1000, 2000, 4000, 8000] {
            let next = now + Duration::from_millis(ms);
            assert_eq!(backoff.record(sig(), now, false), Some(next));
            now = next;
        }
        for n in 0..=2 {
            assert_eq!(backoff.record(sig(), now + KEEPALIVE * n, false), None);
        }
    }

    #[test]
    fn drift_rechecks_restart_on_changes_actions_and_recurrence() {
        let mut backoff = DriftBackoff::default();
        let now = Instant::now();
        let first = Some(now + Duration::from_millis(250));
        let sig = |step: &str| vec![("app-dev".into(), vec![step.into()])];
        assert_eq!(backoff.record(sig("proxy"), now, false), first);
        assert_eq!(backoff.record(sig("caddy"), now, false), first);
        assert_eq!(backoff.record(sig("caddy"), now, true), first);
        assert_eq!(backoff.record(vec![], now, false), None);
        assert_eq!(backoff.record(sig("caddy"), now, false), first);
    }

    #[test]
    fn plan_mismatches_alone_do_not_trigger_drift_rechecks() {
        let mut roles = BTreeMap::from([(
            "app-dev".into(),
            RoleState {
                planned: "new".into(),
                applied: Some("old".into()),
                drift: vec![],
            },
        )]);
        assert!(drift_signature(&roles).is_empty());
        roles.get_mut("app-dev").unwrap().drift.push("proxy".into());
        assert_eq!(
            drift_signature(&roles),
            vec![("app-dev".into(), vec!["proxy".into()])]
        );
    }

    fn settings(name: &str) -> Settings {
        let mut s = roles::tests::settings("orbit");
        s.state = std::env::temp_dir()
            .join(format!("orbit-state-{name}-{}", std::process::id()))
            .to_str()
            .unwrap()
            .into();
        let _ = fs::remove_dir_all(&s.state);
        fs::create_dir_all(s.role_marks()).unwrap();
        s
    }

    #[test]
    fn a_role_is_in_sync_only_after_its_current_steps_were_applied() {
        let s = settings("sync");
        let key = SessionKey::new().unwrap();
        // Hub installs nothing, so applying it touches nothing on the host.
        role::apply(
            &s,
            "hub",
            &roles::install("hub", &s),
            &mut roles::Run::default(),
        )
        .unwrap();
        // A mark without a digest: installed before digests were recorded, or its apply failed.
        fs::write(format!("{}/websocket", s.role_marks()), b"").unwrap();

        let state = observe(&s, "n1", &key);
        assert_eq!(state.node, "n1");
        assert!(state.roles["hub"].in_sync());
        assert!(!state.roles["websocket"].in_sync());
        assert_eq!(state.roles["websocket"].applied, None);
        assert!(state.tools.contains_key("apt"));
        // The packages no Tool writes go to the Hub with their refusal codes.
        assert_eq!(state.reserved["caddy"], "tool.package_role_owned");
        assert_eq!(state.reserved["openssh-server"], "tool.package_protected");

        // A digest recorded for other steps (older code or settings) is not in sync.
        fs::write(format!("{}/hub", s.role_marks()), b"0000").unwrap();
        assert!(!observe(&s, "n1", &key).roles["hub"].in_sync());
        fs::remove_dir_all(&s.state).unwrap();
    }

    /// This agent carries out the order and the call that the capability stands for.
    #[test]
    fn a_linux_report_announces_that_the_agent_retires_ufw() {
        let s = settings("ufw");
        let report = serde_json::to_value(observe(&s, "n1", &SessionKey::new().unwrap())).unwrap();
        let known: orbit_proto::state::KnownRoles = serde_json::from_value(report).unwrap();
        assert!(known.supports(orbit_proto::FIREWALL_UFW_RETIRE_CAPABILITY));
        assert!(known.supports(orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY));
    }

    #[test]
    fn reported_digests_are_keyed_and_leak_no_setting() {
        let mut s = settings("keyed");
        s.instance_proxy = Some("http://user:sekret-proxy-login@proxy:3128".into());
        role::apply(&s, "hub", &[], &mut roles::Run::default()).unwrap();
        let (a, b) = (SessionKey::new().unwrap(), SessionKey::new().unwrap());
        let (sa, sb) = (observe(&s, "n1", &a), observe(&s, "n1", &b));
        let body = serde_json::to_string(&sa).unwrap();
        assert!(!body.contains("sekret"), "{body}");
        assert!(!body.contains(&check::plan_digest(&[])));
        // Another key gives other digests for the same node.
        assert_ne!(sa.settings, sb.settings);
        assert_ne!(sa.roles["hub"].planned, sb.roles["hub"].planned);
        fs::remove_dir_all(&s.state).unwrap();
    }

    #[test]
    fn the_stamp_changes_when_a_role_file_changes() {
        let s = settings("stamp");
        role::apply(&s, "hub", &[], &mut roles::Run::default()).unwrap();
        let before = stamp(&s);
        assert_eq!(before, stamp(&s));
        // The stamp covers the role marks (and through them, each role's files).
        std::thread::sleep(Duration::from_millis(10));
        fs::write(format!("{}/hub", s.role_marks()), b"edited").unwrap();
        assert_ne!(before, stamp(&s));
        fs::remove_dir_all(&s.state).unwrap();
    }

    #[test]
    fn kernel_and_reboot_changes_publish_without_timestamp_churn() {
        let mut sender = Sender::default();
        let now = Instant::now();
        let mut state: NodeState = serde_json::from_value(serde_json::json!({
            "node": "n1", "observed_at": "2026-12-14T01:00:00Z",
            "roles": {}, "tools": {}, "settings": "",
            "kernel": {"running_release": "6.8.0-85-generic", "security_update_available": false}
        }))
        .unwrap();
        sender.sent(&state, now, Some(1));
        let kernel = state.kernel.as_mut().unwrap();
        kernel.observed_at = Some("2026-12-14T01:00:05Z".into());
        kernel.security_checked_at = kernel.observed_at.clone();
        assert!(!sender.due(&state, now, Some(1)));

        state.reboot_required = true;
        assert!(sender.due(&state, now, Some(1)));
        sender.sent(&state, now, Some(1));
        state.kernel.as_mut().unwrap().security_update_available = None;
        assert!(sender.due(&state, now, Some(1)));
        sender.sent(&state, now, Some(1));
        let kernel = state.kernel.take();
        assert!(sender.due(&state, now, Some(1)));
        sender.sent(&state, now, Some(1));
        state.kernel = kernel;
        assert!(sender.due(&state, now, Some(1)));
    }

    #[test]
    fn state_is_sent_on_change_and_again_after_the_interval() {
        let mut sender = Sender::default();
        let start = Instant::now();
        let s = settings("sender");
        let state = observe(&s, "n1", &SessionKey::new().unwrap());
        assert!(sender.due(&state, start, Some(1)));
        sender.sent(&state, start, Some(1));

        let mut later = state.clone();
        later.observed_at += chrono::TimeDelta::seconds(10);
        assert!(!sender.due(&later, start + Duration::from_secs(10), Some(1)));

        let mut changed = later.clone();
        changed
            .tools
            .get_mut("apt")
            .unwrap()
            .insert("new-package".into(), "1".into());
        assert!(sender.due(&changed, start + Duration::from_secs(10), Some(1)));
        assert!(sender.due(&later, start + STATE_INTERVAL, Some(1)));
        fs::remove_dir_all(&s.state).unwrap();
    }

    /// The Hub waits [`STATE_INTERVAL`] and a little more for a report. A read an action woke that sends nothing
    /// must not put the next publish off, so on heartbeat ticks the same state goes out again within the interval.
    #[test]
    fn a_woken_read_that_sends_nothing_does_not_put_off_the_next_publish() {
        let mut sender = Sender::default();
        let s = settings("keepalive");
        let state = observe(&s, "n1", &SessionKey::new().unwrap());
        // Reads start just after each heartbeat tick.
        let start = Instant::now();
        let tick =
            |n: u64| start + HEARTBEAT * u32::try_from(n).unwrap() + Duration::from_millis(5);
        sender.sent(&state, tick(0), Some(1));

        // An order wakes a read before the keepalive; the state is the same, so nothing is sent.
        let woken = start + KEEPALIVE - Duration::from_secs(1);
        assert!(!sender.due(&state, woken, Some(1)));
        // A read woken after it sends the same state again.
        assert!(sender.due(
            &state,
            start + STATE_INTERVAL - Duration::from_secs(1),
            Some(1)
        ));

        // The first tick on which the publish is due comes before the interval passed.
        let next = (1..)
            .map(tick)
            .find(|at| sender.stale(*at, Some(1)) && sender.due(&state, *at, Some(1)))
            .unwrap();
        assert!(
            next.duration_since(tick(0)) <= STATE_INTERVAL,
            "{:?}",
            next.duration_since(tick(0))
        );
        assert!(!sender.stale(tick(0) + KEEPALIVE - Duration::from_millis(1), Some(1)));
        fs::remove_dir_all(&s.state).unwrap();
    }

    #[test]
    fn observed_conn_server_reports_digest_only_when_disk_matches_persisted_identity() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");
        let digest = "b".repeat(64);
        let identity = orbit_proto::conn_server::ConnServerIdentity {
            commit: "a".repeat(40),
            sha256: digest.clone(),
            bytes: 2048,
        };

        let install = |conn_server: Option<&orbit_proto::conn_server::ConnServerIdentity>| {
            let observation = observe_conn_server_at(&root, conn_server).1;
            (observation.install, observation.active)
        };

        // Nothing installed on disk -> None even if conn-server.json has an identity.
        assert_eq!(observed_conn_server_at(&root, Some(&identity)), None);
        assert_eq!(install(Some(&identity)), (ConnServerInstall::Missing, None));
        assert_eq!(install(None), (ConnServerInstall::Missing, None));

        // Install complete Conn Server tree under `<root>/conn-server/<sha256>`.
        let dir = root.join("conn-server").join(&digest);
        for (rel, exec) in [
            ("conn-server", true),
            ("chrome.json", false),
            ("sdk-host/index.mjs", false),
            ("sdk-host/drivers/claude.mjs", false),
            (
                "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
                false,
            ),
        ] {
            let p = dir.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"ok").unwrap();
            if exec {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }

        // Still None until `current` symlink points to the digest folder.
        assert_eq!(observed_conn_server_at(&root, Some(&identity)), None);
        assert_eq!(install(Some(&identity)), (ConnServerInstall::Missing, None));

        // A `current` that is not a link, or links outside the release folders, is corrupt, not missing.
        let current = root.join("conn-server/current");
        fs::create_dir(&current).unwrap();
        assert_eq!(install(Some(&identity)), (ConnServerInstall::Corrupt, None));
        fs::remove_dir(&current).unwrap();
        symlink(format!("../{digest}"), &current).unwrap();
        assert_eq!(install(Some(&identity)), (ConnServerInstall::Corrupt, None));
        fs::remove_file(&current).unwrap();

        symlink(&digest, &current).unwrap();
        assert_eq!(
            observed_conn_server_at(&root, Some(&identity)),
            Some(identity.digest())
        );
        assert_eq!(
            install(Some(&identity)),
            (ConnServerInstall::Current, Some(digest.clone()))
        );

        // If `conn-server.json` names a different archive than `current`, report None (drift!), and the release that
        // is actually active.
        let other = orbit_proto::conn_server::ConnServerIdentity {
            sha256: "c".repeat(64),
            ..identity.clone()
        };
        assert_eq!(observed_conn_server_at(&root, Some(&other)), None);
        assert_eq!(
            install(Some(&other)),
            (ConnServerInstall::Mismatched, Some(digest.clone()))
        );
        // No (or an invalid) persisted identity: the active release is not a verified one.
        assert_eq!(
            install(None),
            (ConnServerInstall::Mismatched, Some(digest.clone()))
        );
        let invalid = orbit_proto::conn_server::ConnServerIdentity {
            bytes: 0,
            ..identity.clone()
        };
        assert_eq!(observed_conn_server_at(&root, Some(&invalid)), None);
        assert_eq!(
            install(Some(&invalid)),
            (ConnServerInstall::Mismatched, Some(digest.clone()))
        );

        // If a required file is removed from disk, report None (truthful drift!): the install is corrupt.
        fs::remove_file(dir.join("sdk-host/index.mjs")).unwrap();
        assert_eq!(observed_conn_server_at(&root, Some(&identity)), None);
        assert_eq!(install(Some(&identity)), (ConnServerInstall::Corrupt, None));
    }

    #[test]
    fn instance_conn_server_outcomes_join_the_observed_conn_server_only_for_their_container_run() {
        use orbit_proto::conn_server::{InstanceConnServer, InstanceConnServerState};

        let conn_servers = orbit_agent::conn_guest::DeferredConnServerSet::default();
        let outcome = |state| {
            Some(InstanceConnServer {
                state,
                target: Some("0.7.7".into()),
            })
        };
        let run = |r: &str| Some(r.to_owned());
        // 1: deferred in the run still current. 2: failed, then the container stopped (or hibernated).
        // 3: failed, then the container restarted. 4: recorded when its run could not be read.
        // 5: deferred, but the container cannot be read now.
        conn_servers.observe(
            "p",
            "instance-1",
            outcome(InstanceConnServerState::DeferredBusy),
            run("a"),
        );
        conn_servers.observe(
            "p",
            "instance-2",
            outcome(InstanceConnServerState::Failed),
            run("a"),
        );
        conn_servers.observe(
            "p",
            "instance-3",
            outcome(InstanceConnServerState::Failed),
            run("a"),
        );
        conn_servers.observe(
            "p",
            "instance-4",
            outcome(InstanceConnServerState::DeferredProbeFailed),
            None,
        );
        conn_servers.observe(
            "p",
            "instance-5",
            outcome(InstanceConnServerState::DeferredBusy),
            run("a"),
        );
        let containers = |_: &str, name: &str| match name {
            "instance-1" | "instance-4" => Ok(run("a")),
            "instance-2" => Ok(None),
            "instance-3" => Ok(run("b")),
            _ => Err("incus unreachable".to_owned()),
        };

        let s = settings("conn-servers");
        let state = observe(&s, "n1", &SessionKey::new().unwrap());
        // `observe` reads the host install only; the running Orbit Agent adds each Instance's outcome.
        assert!(
            state
                .conn_server_observation
                .as_ref()
                .unwrap()
                .instances
                .is_empty()
        );
        let before = content(&state);
        let state = with_instance_conn_servers_using(state, &conn_servers, containers);
        let instances = &state.conn_server_observation.as_ref().unwrap().instances;
        let states: Vec<_> = instances.iter().map(|(id, o)| (*id, o.state)).collect();
        assert_eq!(
            states,
            [
                (1, InstanceConnServerState::DeferredBusy),
                (4, InstanceConnServerState::DeferredProbeFailed),
                // An unreadable container keeps its outcome: a failed read never hides a deferred Conn Server.
                (5, InstanceConnServerState::DeferredBusy),
            ]
        );
        // A changed outcome is a changed state, so the observer publishes it.
        assert_ne!(content(&state), before);

        // The stale outcomes are gone for good, even once the container answers the old run again.
        let again = conn_servers.observations(|_, _| Ok(run("a")));
        assert_eq!(again.keys().copied().collect::<Vec<_>>(), [1, 4, 5]);
        fs::remove_dir_all(&s.state).unwrap();
    }

    fn at(rfc3339: &str) -> chrono::DateTime<chrono::Utc> {
        rfc3339.parse().unwrap()
    }

    fn peer(
        key: &str,
        handshake: Option<u64>,
        rx: u64,
        tx: u64,
    ) -> orbit_agent_vpn::health::PeerTraffic {
        orbit_agent_vpn::health::PeerTraffic {
            public_key: key.into(),
            last_handshake: handshake.map(Duration::from_secs),
            rx_bytes: Some(rx),
            tx_bytes: Some(tx),
            path: None,
        }
    }

    #[test]
    fn wireguard_reports_every_hub_peer_and_unknown_when_unreadable() {
        let now = at("2026-12-18T00:00:30Z");
        let up = wireguard(
            "orbit",
            Ok(Tunnel::Up {
                listen_port: 51820,
                peers: vec![
                    peer("E", Some(1_797_552_000), 10, 20),
                    peer("F", None, 0, 0),
                ],
            }),
            now,
        );
        assert_eq!(up.interface.as_deref(), Some("orbit"));
        assert_eq!(up.interface_state, Some(WireGuardInterfaceState::Up));
        assert_eq!(up.observed_at.as_deref(), Some("2026-12-18T00:00:30Z"));
        let peers = up.peers.unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].public_key, "E");
        assert_eq!(
            peers[0].last_handshake_at.as_deref(),
            Some("2026-12-18T00:00:00Z")
        );
        assert_eq!((peers[0].rx_bytes, peers[0].tx_bytes), (Some(10), Some(20)));
        assert_eq!(peers[0].path, None);
        // No handshake yet is reported as missing, not as a failure.
        assert_eq!(peers[1].last_handshake_at, None);

        // Cluster LAN peer paths pass through into WireGuardPeerObservation.
        let lan = wireguard(
            "orbit",
            Ok(Tunnel::Up {
                listen_port: 51820,
                peers: vec![
                    orbit_agent_vpn::health::PeerTraffic {
                        public_key: "LAN".into(),
                        last_handshake: Some(Duration::from_secs(1_797_552_000)),
                        rx_bytes: Some(5),
                        tx_bytes: Some(6),
                        path: Some(orbit_proto::state::WireGuardPeerPath::Lan),
                    },
                    orbit_agent_vpn::health::PeerTraffic {
                        public_key: "HUB_FALLBACK".into(),
                        last_handshake: None,
                        rx_bytes: None,
                        tx_bytes: None,
                        path: Some(orbit_proto::state::WireGuardPeerPath::Hub),
                    },
                ],
            }),
            now,
        );
        let lan_peers = lan.peers.unwrap();
        assert_eq!(
            lan_peers[0].path,
            Some(orbit_proto::state::WireGuardPeerPath::Lan)
        );
        assert_eq!(
            lan_peers[1].path,
            Some(orbit_proto::state::WireGuardPeerPath::Hub)
        );
        assert_eq!((lan_peers[1].rx_bytes, lan_peers[1].tx_bytes), (None, None));

        let down = wireguard("orbit", Ok(Tunnel::Down), now);
        assert_eq!(down.interface_state, Some(WireGuardInterfaceState::Down));
        assert_eq!(down.peers, None);
        let missing = wireguard("orbit", Ok(Tunnel::Missing), now);
        assert_eq!(
            missing.interface_state,
            Some(WireGuardInterfaceState::Missing)
        );
        let unreadable = wireguard("orbit", Err(std::io::Error::other("netlink")), now);
        assert_eq!(unreadable.interface_state, None);
        assert_eq!(unreadable.peers, None);
    }

    #[test]
    fn broker_target_strips_credentials_tokens_and_paths() {
        assert_eq!(
            broker_target("nats://10.6.0.1:4222").as_deref(),
            Some("nats://10.6.0.1:4222")
        );
        for url in [
            "nats://user:sekret-pass@10.6.0.1:4222",
            "nats://sekret-token@10.6.0.1:4222/sekret-path?token=sekret-query#sekret",
        ] {
            let target = broker_target(url).unwrap();
            assert_eq!(target, "nats://10.6.0.1:4222");
            assert!(!target.contains("sekret"), "{target}");
        }
        assert_eq!(
            broker_target("tls://a:b@hub.orbit:4443, nats://[fd00::1]:4222,::not a url::")
                .as_deref(),
            Some("tls://hub.orbit:4443,nats://[fd00::1]:4222")
        );
        // A bare host takes the default scheme and port, and garbage is never echoed.
        assert_eq!(
            broker_target("10.6.0.1").as_deref(),
            Some("nats://10.6.0.1:4222")
        );
        assert_eq!(broker_target("http://sekret@x:1"), None);
        assert_eq!(broker_target(""), None);
    }

    #[test]
    fn broker_reports_the_injected_live_state_without_secrets() {
        let state = Arc::new(std::sync::Mutex::new(BrokerConnectionState::Connected));
        let shared = Arc::clone(&state);
        let switch = tempfile::tempdir().unwrap();
        let store = crate::hub_switch::Store::in_state_dir(switch.path());
        let broker = Broker::with_state(
            hub_switch::Broker::new("nats://node:SUAsekretseed@10.6.0.1:4222"),
            store,
            move || Some(*shared.lock().unwrap()),
        );
        let now = at("2026-12-18T00:00:30Z");
        let observed = broker.observe(now).unwrap();
        assert_eq!(observed.state, Some(BrokerConnectionState::Connected));
        assert_eq!(observed.target.as_deref(), Some("nats://10.6.0.1:4222"));
        assert_eq!(
            observed.observed_at.as_deref(),
            Some("2026-12-18T00:00:30Z")
        );
        let body = serde_json::to_string(&observed).unwrap();
        assert!(
            !body.contains("sekret") && !body.contains("node:"),
            "{body}"
        );
        *state.lock().unwrap() = BrokerConnectionState::Disconnected;
        assert_eq!(
            broker.observe(now).unwrap().state,
            Some(BrokerConnectionState::Disconnected)
        );
    }

    #[test]
    fn counter_and_timestamp_changes_alone_do_not_publish() {
        let switch = tempfile::tempdir().unwrap();
        let mut sender = Sender::default();
        let now = Instant::now();
        let mut state: NodeState = serde_json::from_value(serde_json::json!({
            "node": "n1", "observed_at": "2026-12-18T00:00:00Z",
            "roles": {}, "tools": {}, "settings": "",
        }))
        .unwrap();
        let read = |handshake, rx, at_secs: i64| {
            wireguard(
                "orbit",
                Ok(Tunnel::Up {
                    listen_port: 51820,
                    peers: vec![
                        peer("E", handshake, rx, rx * 3),
                        peer("F", Some(1_797_552_000), rx, rx),
                    ],
                }),
                at("2026-12-18T00:00:00Z") + chrono::TimeDelta::seconds(at_secs),
            )
        };
        let broker = Broker::with_state(
            hub_switch::Broker::new("nats://10.6.0.1:4222"),
            crate::hub_switch::Store::new(switch.path().join("none")),
            || Some(BrokerConnectionState::Connected),
        );
        state.wireguard = Some(read(Some(1_797_552_000), 100, 0));
        state.broker = broker.observe(at("2026-12-18T00:00:00Z"));
        sender.sent(&state, now, Some(1));

        // Newer handshakes, more traffic, later samples: the same facts.
        state.observed_at += chrono::TimeDelta::seconds(10);
        state.wireguard = Some(read(Some(1_797_552_120), 9_000_000, 10));
        state.broker = broker.observe(at("2026-12-18T00:00:10Z"));
        assert!(!sender.due(&state, now, Some(1)));

        // A changed broker state, a peer's first handshake or a downed interface is published.
        let mut changed = state.clone();
        changed.broker.as_mut().unwrap().state = Some(BrokerConnectionState::Disconnected);
        assert!(sender.due(&changed, now, Some(1)));
        let mut changed = state.clone();
        changed.wireguard = Some(read(None, 0, 10));
        assert!(sender.due(&changed, now, Some(1)));
        let mut changed = state.clone();
        changed.wireguard = Some(wireguard(
            "orbit",
            Ok(Tunnel::Down),
            at("2026-12-18T00:00:10Z"),
        ));
        assert!(sender.due(&changed, now, Some(1)));
        let mut changed = state;
        changed.wireguard = None;
        assert!(sender.due(&changed, now, Some(1)));
    }

    fn resolution(
        private: orbit_proto::state::DnsProbeOutcome,
        public: orbit_proto::state::DnsProbeOutcome,
        at: &str,
    ) -> DnsResolutionObservation {
        use orbit_proto::state::{DnsProbeObservation, DnsProbeOutcome, DnsResolverSource};
        let probe =
            |source, resolver: &str, name: &str, outcome, address: &str| DnsProbeObservation {
                source: Some(source),
                resolver: Some(resolver.into()),
                name: Some(name.into()),
                outcome: Some(outcome),
                addresses: (outcome == DnsProbeOutcome::Resolved).then(|| vec![address.into()]),
                observed_at: Some(at.into()),
            };
        DnsResolutionObservation {
            private: Some(probe(
                DnsResolverSource::PeerLink,
                "10.6.0.1:53",
                "hub.orbit",
                private,
                "10.6.0.2",
            )),
            public: Some(probe(
                DnsResolverSource::HostResolver,
                "127.0.0.53:53",
                "example.com",
                public,
                "93.184.215.14",
            )),
        }
    }

    /// Advancing probe times alone never publishes; a changed outcome, resolver or private destination does, and so
    /// does losing the observation.
    #[test]
    fn dns_resolution_timestamps_alone_do_not_publish() {
        use orbit_proto::state::DnsProbeOutcome::{Resolved, Timeout};
        let mut sender = Sender::default();
        let now = Instant::now();
        let mut state: NodeState = serde_json::from_value(serde_json::json!({
            "node": "n1", "observed_at": "2026-12-18T00:00:00Z",
            "roles": {}, "tools": {}, "settings": "",
        }))
        .unwrap();
        state.dns_resolution = Some(resolution(Resolved, Resolved, "2026-12-18T00:00:00Z"));
        sender.sent(&state, now, Some(1));

        state.observed_at += chrono::TimeDelta::seconds(30);
        state.dns_resolution = Some(resolution(Resolved, Resolved, "2026-12-18T00:00:30Z"));
        assert!(!sender.due(&state, now, Some(1)));

        let mut changed = state.clone();
        changed.dns_resolution = Some(resolution(Timeout, Resolved, "2026-12-18T00:00:30Z"));
        assert!(sender.due(&changed, now, Some(1)));
        let mut changed = state.clone();
        changed.dns_resolution = Some(resolution(Resolved, Timeout, "2026-12-18T00:00:30Z"));
        assert!(sender.due(&changed, now, Some(1)));
        let mut changed = state.clone();
        changed
            .dns_resolution
            .as_mut()
            .unwrap()
            .private
            .as_mut()
            .unwrap()
            .addresses = Some(vec!["10.6.0.4".into()]);
        assert!(sender.due(&changed, now, Some(1)));
        let mut changed = state;
        changed.dns_resolution = None;
        assert!(sender.due(&changed, now, Some(1)));
    }

    /// A hub switch moves the running client to another broker without a restart: the target follows the broker in effect
    /// on each read, and a rollback or an unreadable file never leaves the retired broker reported.
    #[test]
    fn broker_target_follows_a_live_hub_switch() {
        use crate::hub_switch::Side;
        use orbit_proto::hub_switch::{
            HubEndpoints, HubSwitchPhase, HubSwitchPrepare, HubSwitchState, RollbackReason,
        };

        let dir = tempfile::tempdir().unwrap();
        let store = crate::hub_switch::Store::in_state_dir(dir.path());
        const PRIOR: &str = "nats://10.9.0.1:4222";
        let active = hub_switch::Broker::new(PRIOR);
        let broker = Broker::with_state(active.clone(), store.clone(), || {
            Some(BrokerConnectionState::Connected)
        });
        let now = chrono::Utc::now();
        assert_eq!(broker.observe(now).unwrap().target.as_deref(), Some(PRIOR));

        let mut switch = HubSwitchState::new(
            HubSwitchPrepare {
                operation_id: uuid::Uuid::from_u128(42),
                step_id: "relocate-nats".into(),
                destination: HubEndpoints::nats("nats://node:sekret@10.9.0.2:4222"),
                deadline: now + chrono::TimeDelta::seconds(300),
                wireguard_hub: None,
            },
            HubEndpoints::nats(PRIOR),
            now,
        );
        let write = |state: &HubSwitchState| {
            std::fs::write(store.path(), serde_json::to_vec(state).unwrap()).unwrap();
        };
        // Prepared moves nothing yet.
        write(&switch);
        assert_eq!(broker.observe(now).unwrap().target.as_deref(), Some(PRIOR));
        for phase in [HubSwitchPhase::Switched, HubSwitchPhase::Confirmed] {
            switch.phase = phase;
            write(&switch);
            active.put(Side::Destination, &switch.effective().nats_url);
            let observed = broker.observe(now).unwrap();
            assert_eq!(
                observed.target.as_deref(),
                Some("nats://10.9.0.2:4222"),
                "{phase:?}"
            );
            assert!(!serde_json::to_string(&observed).unwrap().contains("sekret"));
        }
        // The next switch starts there, and goes back there. The broker before that is not named again.
        let mut next = HubSwitchState::new(
            switch.prepare.clone(),
            switch.prepare.destination.clone(),
            now,
        );
        next.phase = HubSwitchPhase::RolledBack;
        next.rollback_reason = Some(RollbackReason::Requested);
        write(&next);
        active.put(Side::Prior, &next.effective().nats_url);
        let observed = broker.observe(now).unwrap();
        assert_eq!(observed.target.as_deref(), Some("nats://10.9.0.2:4222"));
        // A state file that cannot be read leaves the target unknown.
        std::fs::write(store.path(), b"not json").unwrap();
        assert_eq!(broker.observe(now).unwrap().target, None);
        assert_eq!(
            broker.observe(now).unwrap().state,
            Some(BrokerConnectionState::Connected)
        );
    }

    fn empty_state() -> NodeState {
        serde_json::from_value(serde_json::json!({
            "node": "n1",
            "observed_at": "2026-12-20T00:00:00Z",
            "roles": {},
            "tools": {},
            "settings": "",
        }))
        .unwrap()
    }

    #[test]
    fn connection_generation_bump_forces_put_even_when_digest_is_unchanged() {
        let mut sender = Sender::default();
        let now = Instant::now();
        let state = empty_state();

        // First connect always publishes.
        assert!(sender.due(&state, now, Some(1)));
        sender.sent(&state, now, Some(1));

        // Same generation and unchanged state do not republish before keepalive.
        assert!(!sender.stale(now, Some(1)));
        assert!(!sender.due(&state, now, Some(1)));

        // Disconnected alone does not force a publish before keepalive.
        assert!(!sender.stale(now, None));
        assert!(!sender.due(&state, now, None));

        // Reconnect bumps the generation and forces a full put immediately.
        assert!(sender.stale(now, Some(3)));
        assert!(sender.due(&state, now, Some(3)));
        sender.sent(&state, now, Some(3));
        assert!(!sender.due(&state, now, Some(3)));
    }

    fn terminal_off() -> orbit_proto::remote_control::RemoteControlTerminalOrder {
        orbit_proto::remote_control::RemoteControlTerminalOrder::disabled()
    }

    #[tokio::test]
    async fn terminal_status_and_digest_publish_and_a_reconnect_asks_for_the_order_again() {
        use crate::executor::terminal::tests::Machine;
        use async_nats::Event;
        use futures::FutureExt as _;
        use orbit_agent::remote_control_terminal::on_bus_event;
        use orbit_proto::state::NodeRemoteControlTerminalStatus as Status;

        let changed = Arc::new(tokio::sync::Notify::new());
        let woken = || changed.notified().now_or_never().is_some();
        let terminal = Machine::new().terminal_reporting(Arc::clone(&changed));
        let read = || with_terminal(empty_state(), &terminal);
        let (order, digest) = (terminal_off(), terminal_off().digest());
        let mut sender = Sender::default();
        let now = Instant::now();
        let first = read();
        assert_eq!(first.remote_control_terminal, None);
        assert_eq!(first.remote_control_terminal_digest, None);
        sender.sent(&first, now, Some(1));
        assert!(!sender.due(&read(), now, Some(1)));

        // An applied order alone publishes.
        terminal.apply(order.clone()).await;
        let applied = read();
        assert_eq!(applied.remote_control_terminal, Some(Status::Off));
        assert_eq!(applied.remote_control_terminal_digest, Some(digest.clone()));
        assert!(sender.due(&applied, now, Some(1)));
        sender.sent(&applied, now, Some(1));
        assert!(!sender.due(&read(), now, Some(1)));

        on_bus_event(&terminal, &Event::Disconnected);
        assert_eq!(read().remote_control_terminal, Some(Status::Off));
        assert_eq!(read().remote_control_terminal_digest, None);
        assert!(!woken(), "nobody hears a report now");

        on_bus_event(&terminal, &Event::Connected);
        assert!(woken());
        let back = read();
        assert_eq!(back.remote_control_terminal_digest, None);
        assert!(sender.due(&back, now, Some(3)));
        sender.sent(&back, now, Some(3));

        terminal.apply(order).await;
        assert!(sender.due(&read(), now, Some(3)));
        assert_eq!(read().remote_control_terminal_digest, Some(digest));
    }

    /// The agent's own connection and report loop on a real broker: what the Hub reads before the first order, after it,
    /// and when the connection comes back.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn terminal_reports_follow_a_real_bus_connection() {
        use futures::StreamExt as _;

        let nats = crate::test_nats::Nats::start().await;
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("nats.nkey");
        fs::write(&seed, nkeys::KeyPair::new_user().seed().unwrap()).unwrap();
        fs::set_permissions(&seed, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        let mut roles = settings("terminal-bus");
        roles.state = dir.path().join("state").display().to_string();
        fs::create_dir_all(roles.role_marks()).unwrap();
        let (url, seed_path) = (nats.url.clone(), seed.display().to_string());
        let mut config = crate::Config::from_env_with(move |name| match name {
            "ORBIT_NODE" => Some("n1".into()),
            "ORBIT_NATS_URL" => Some(url.clone()),
            "ORBIT_NATS_CREDENTIALS" => Some(seed_path.clone()),
            _ => None,
        })
        .unwrap();
        config.roles = roles.clone();

        let changed = Arc::new(tokio::sync::Notify::new());
        let terminal = crate::executor::terminal::tests::Machine::new()
            .terminal_reporting(Arc::clone(&changed));
        let (connection, connected) = tokio::sync::watch::channel((0, false));
        let budget = Duration::from_secs(10);
        let client = crate::connect_nats(
            &config,
            &config.nats_url,
            connection,
            crate::ways::TerminalLink::new(Arc::clone(&terminal)),
            budget,
        )
        .await
        .unwrap();
        let hub = async_nats::connect(&nats.url).await.unwrap();
        let subject = orbit_proto::kv::node_state_subject("orbit", "n1");
        let js = async_nats::jetstream::new(hub.clone());
        js.create_key_value(async_nats::jetstream::kv::Config {
            bucket: "orbit_node_state".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let mut reports = hub.subscribe(subject.clone()).await.unwrap();
        hub.flush().await.unwrap();
        let facts = super::super::Facts::read(
            "n1",
            chrono::Utc::now(),
            &roles,
            String::new(),
            crate::ai_forwarder::DirectReady::new(Arc::default()),
            Default::default(),
            Default::default(),
        );
        let running = tokio::spawn(run(
            Uplink::over_nats(client.clone(), "orbit", "n1"),
            Sequence::default(),
            roles.clone(),
            "n1".into(),
            SessionKey::new().unwrap(),
            Arc::clone(&changed),
            Default::default(),
            Arc::default(),
            Arc::clone(&terminal),
            Broker::new(
                hub_switch::Broker::new(&nats.url),
                crate::hub_switch::Store::in_state_dir(&roles.state),
            ),
            facts,
            connected,
        ));
        let mut until = async |what: &str, wanted: Option<String>| {
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let report = reports.next().await.unwrap();
                    let known: orbit_proto::state::KnownRoles =
                        serde_json::from_slice(&report.payload).unwrap();
                    assert!(
                        known.supports(orbit_proto::REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY)
                    );
                    let state: NodeState = serde_json::from_slice(&report.payload).unwrap();
                    if state.remote_control_terminal_digest == wanted {
                        return state;
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no report {what}"))
        };
        let first = until("before the first order", None).await;
        assert_eq!(first.remote_control_terminal, None);
        terminal.apply(terminal_off()).await;
        changed.notify_one();
        until("of the order", Some(terminal_off().digest())).await;

        client.force_reconnect().await.unwrap();
        let back = until("after the reconnect", None).await;
        assert!(back.remote_control_terminal.is_some());
        assert!(back.seq > first.seq);
        terminal.apply(terminal_off()).await;
        changed.notify_one();
        until("of the order sent again", Some(terminal_off().digest())).await;
        running.abort();
    }

    /// Over the message bus: the whole state goes out at each connect and at each other Hub, over the connection that the node has
    /// then. It is newer than everything the Hub had of this run, so the Hub takes what it says, and not only the message.
    #[tokio::test(flavor = "multi_thread")]
    async fn state_goes_over_the_bus_whole_at_each_connect_above_all_that_came_before() {
        use crate::executor::terminal::tests::Machine;
        use crate::test_bus::{Line, eventually};
        use std::sync::Mutex;

        #[derive(Default)]
        struct Hub {
            /// The newest report it took, by the Hub's own rule, and over which connection that came.
            newest: Option<(NodeState, String)>,
            stale: usize,
        }
        let mut line = Line::start().await;
        let hub = Arc::new(Mutex::new(Hub::default()));
        let taking = Arc::clone(&hub);
        let take = move |report: &[u8]| {
            let state: NodeState = serde_json::from_slice(report).unwrap();
            let over = orbit_proto::ask::state_connection(report).unwrap();
            let mut hub = taking.lock().unwrap();
            let newer = hub
                .newest
                .as_ref()
                .is_none_or(|(held, _)| state.boot_id != held.boot_id || state.seq > held.seq);
            if newer {
                hub.newest = Some((state, over));
            } else {
                hub.stale += 1;
            }
            // It answers either way: that it does says nothing of what it took.
            Ok(b"null".to_vec())
        };
        line.answer(orbit_proto::ask::STATE, take).await;

        let dir = tempfile::tempdir().unwrap();
        let mut roles = settings("state-bus");
        roles.state = dir.path().join("state").display().to_string();
        fs::create_dir_all(roles.role_marks()).unwrap();
        let mark = |digest: &str| {
            fs::write(format!("{}/websocket", roles.role_marks()), digest).unwrap();
        };
        mark("");
        let changed = Arc::new(tokio::sync::Notify::new());
        let facts = super::super::Facts::read(
            "n1",
            chrono::Utc::now(),
            &roles,
            "seal-pub".into(),
            crate::ai_forwarder::DirectReady::new(Arc::default()),
            Default::default(),
            Default::default(),
        );
        let sequence = Sequence::default();
        // The reports that this run sent over the other transport before.
        let mut before = empty_state();
        for _ in 0..40 {
            sequence.stamp(&mut before);
        }
        let running = tokio::spawn(run(
            line.uplink(),
            sequence,
            roles.clone(),
            "n1".into(),
            SessionKey::new().unwrap(),
            Arc::clone(&changed),
            Default::default(),
            Arc::default(),
            Machine::new().terminal_reporting(Arc::clone(&changed)),
            Broker::with_state(
                hub_switch::Broker::new("nats://127.0.0.1:1"),
                crate::hub_switch::Store::in_state_dir(&roles.state),
                || None,
            ),
            facts,
            line.reach(),
        ));
        let newest = || hub.lock().unwrap().newest.clone();
        let over = |line: &Line| {
            let status = line.node.status();
            let connected = status.borrow().connected.clone().unwrap();
            connected.connection_id.to_string()
        };
        let own = over(&line);
        eventually("the first report", || {
            newest().is_some_and(|(_, id)| id == own)
        })
        .await;
        let (first, _) = newest().unwrap();
        assert_eq!(first.boot_id, before.boot_id);
        assert!(first.seq > 40);
        assert_eq!(first.agent.as_ref().unwrap().seal_key, "seal-pub");
        assert_eq!(first.roles["websocket"].applied, None);

        // The first report over the next connection has a number above the highest before, and what changed meanwhile.
        line.cut().await;
        let high = newest().unwrap().0.seq;
        mark("0000");
        line.mend().await;
        let next = over(&line);
        assert_ne!(next, own);
        eventually("the report over the next connection", || {
            newest().is_some_and(|(_, id)| id == next)
        })
        .await;
        let (second, _) = newest().unwrap();
        assert_eq!(second.boot_id, first.boot_id);
        assert!(second.seq > high, "{} after {high}", second.seq);
        assert!(second.roles["websocket"].applied.is_some(), "what changed");
        assert_eq!(second.agent, first.agent);
        assert_eq!(second.tools, first.tools);

        // Another Hub on the same connection knows nothing yet, and hears it all.
        hub.lock().unwrap().newest = None;
        line.replace_hub().await;
        let taking = Arc::clone(&hub);
        let take = move |report: &[u8]| {
            let state: NodeState = serde_json::from_slice(report).unwrap();
            let over = orbit_proto::ask::state_connection(report).unwrap();
            taking.lock().unwrap().newest = Some((state, over));
            Ok(b"null".to_vec())
        };
        line.answer(orbit_proto::ask::STATE, take).await;
        eventually("the report to the next Hub", || newest().is_some()).await;
        let (third, id) = newest().unwrap();
        assert_eq!((id, third.boot_id), (next, first.boot_id));
        assert!(third.seq > second.seq);
        assert_eq!(hub.lock().unwrap().stale, 0);
        assert!(
            fs::read(orbit_agent_tools::agent_install::health_path(Path::new(
                &roles.state
            )))
            .is_ok(),
            "a report that the Hub took proves the agent's health"
        );
        running.abort();
    }

    #[test]
    fn seq_is_monotonic_within_one_boot() {
        let sequence = Sequence::default();
        let mut state = empty_state();
        sequence.stamp(&mut state);
        let boot_id = state.boot_id.unwrap();
        // The reports of another transport take their numbers from the same row.
        let other = sequence.clone();
        for expected in (2..=8).step_by(2) {
            for (sequence, expected) in [(&sequence, expected), (&other, expected + 1)] {
                sequence.stamp(&mut state);
                assert_eq!(state.boot_id, Some(boot_id));
                assert_eq!(state.seq, expected);
            }
        }
    }

    #[test]
    fn digest_ignores_seq_and_boot_id_but_tracks_agent_fact_changes() {
        let mut state = empty_state();
        let started_at = at("2026-12-20T00:00:00Z");
        state.agent = Some(orbit_proto::state::AgentState {
            version: "0.1.0".into(),
            started_at,
            runtime_version: Some("v10".into()),
            sha256: Some("a".repeat(64)),
            install: None,
            seal_key: "seal-pub".into(),
            ai_router_direct_ready: false,
            hub_public_key: None,
            hub_url: None,
        });
        let baseline = content(&state);

        // Changing seq, boot_id, or observed_at leaves the digest identical.
        state.seq = 1;
        state.boot_id = Some(uuid::Uuid::new_v4());
        state.observed_at += chrono::TimeDelta::seconds(10);
        assert_eq!(content(&state), baseline);

        state.seq = 99;
        state.boot_id = Some(uuid::Uuid::new_v4());
        assert_eq!(content(&state), baseline);

        // A real agent fact change (such as an install record after a swap) changes the digest.
        state.agent.as_mut().unwrap().install = Some(orbit_proto::InstallRecord {
            id: uuid::Uuid::new_v4(),
            version: "v11".into(),
            previous: "v10".into(),
            outcome: orbit_proto::InstallOutcome::Installed,
            error: None,
            error_code: None,
            busy_reason: None,
            at: at("2026-12-20T00:05:00Z"),
        });
        assert_ne!(content(&state), baseline);

        // So does the Hub key an order pinned: the Hub hears of it at once.
        let unpinned = content(&state);
        state.agent.as_mut().unwrap().hub_public_key = Some("A".repeat(43));
        assert_ne!(content(&state), unpinned);
    }

    #[test]
    fn tools_reports_orbit_agent_solely_under_orbit_manager() {
        let dir = tempfile::tempdir().unwrap();
        let agent_root = dir.path().join("orbit-agent");
        let exe = agent_root.join("v42").join("bin").join("orbit-agent");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"bin").unwrap();

        let observed = tools_with_root(
            &dir.path().join("tools"),
            &agent_root,
            &exe,
            BTreeMap::from([("jq".to_owned(), "1.7".to_owned())]),
        );
        assert!(!observed.contains_key("agent"));
        assert_eq!(
            observed["orbit"].get("orbit-agent").map(String::as_str),
            Some("v42")
        );
        assert_eq!(observed["apt"].get("jq").map(String::as_str), Some("1.7"));
    }
}
