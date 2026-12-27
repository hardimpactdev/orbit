//! The Orbit node agent: one binary. `observer` reports node state and events; `executor` carries out actions.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::dbg_macro,
        clippy::todo,
        clippy::undocumented_unsafe_blocks,
        clippy::panic_in_result_fn
    )
)]

#[cfg(target_os = "linux")]
mod ai_forwarder;
mod cli;
#[cfg(unix)]
mod credentials;
#[cfg(unix)]
mod egress_policy;
#[cfg(target_os = "linux")]
mod executor;
#[cfg(target_os = "linux")]
mod github_credentials;
#[cfg(any(test, target_os = "linux"))]
mod host_maintenance;
#[cfg(target_os = "linux")]
mod hub_switch;
#[cfg(target_os = "linux")]
mod lan_peers;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(unix)]
mod model_access;
#[cfg(unix)]
mod proxy_checks;
// The macOS VMPal lifecycle is plain logic over a host trait: Linux builds it for its tests only.
#[cfg(target_os = "linux")]
mod observer;
#[cfg(unix)]
mod orders;
#[cfg(target_os = "linux")]
mod peer;
#[cfg(target_os = "linux")]
mod proxy_cli;
#[cfg(target_os = "linux")]
mod schedule_reports;
#[cfg(target_os = "linux")]
mod site_metrics;
#[cfg(all(test, unix))]
mod test_bus;
// Only the test fixture names it by this path.
#[cfg(unix)]
use orbit_agent::journal;
#[cfg(all(test, unix))]
use orbit_agent::{bus, lane};
// The macOS model forwarder's registry and wiring are plain logic too.
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/ai_forwarder.rs"]
mod mac_ai_forwarder;
#[cfg(all(test, not(target_os = "macos")))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[path = "macos/app_forwarder.rs"]
mod mac_app_forwarder;
#[cfg(all(test, not(target_os = "macos")))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[path = "macos/app_install.rs"]
mod mac_app_install;
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/app_sign.rs"]
mod mac_app_sign;
// Exercise the host setup and link on Linux with injected macOS boundaries.
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/host_remote_control/mod.rs"]
#[allow(dead_code)]
mod host_remote_control;
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/ios_delivery.rs"]
mod mac_ios_delivery;
// The macOS Cluster LAN peer planner, PF_ROUTE codec, and controller loop are platform-neutral:
// Linux builds them for tests only.
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/lan_peers.rs"]
mod mac_lan_peers;
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/policy_config.rs"]
mod mac_policy_config;
// The native macOS CI Scale Set runner uses an injected Unix host boundary: Linux builds it for its tests only.
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/scaleset/mod.rs"]
mod mac_scaleset;
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/vmpal/mod.rs"]
mod vmpal;
#[cfg(target_os = "linux")]
mod wake;

#[cfg(target_os = "linux")]
use anyhow::Context;
#[cfg(target_os = "linux")]
use chrono::{DateTime, Utc};
#[cfg(target_os = "linux")]
use orbit_agent::bus::Bus;
#[cfg(target_os = "linux")]
use orbit_proto::{DEFAULT_AGENT_UNIT, DEFAULT_SUBJECT_PREFIX, is_name_prefix, is_subject_token};
#[cfg(target_os = "linux")]
use std::{path::Path, sync::Arc, time::Duration};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long the agent looks for the message bus over the tunnel of an unconfirmed hub switch.
#[cfg(target_os = "linux")]
const HUB_SWITCH_REACH: Duration = Duration::from_secs(30);

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct Config {
    /// `ORBIT_HUB_URL`: the Hub's private HTTP address, which says where the message bus is.
    pub hub_url: String,
    /// The address is derived from the message broker this node was set up for, and nobody proved it yet.
    pub hub_url_derived: bool,
    /// `ORBIT_NATS_CREDENTIALS`: the file with the node's own key.
    pub node_key: std::path::PathBuf,
    pub node: String,
    pub subject_prefix: String,
    pub agent_unit: String,
    pub roles: executor::roles::Settings,
    pub hibernation: wake::idle::Settings,
    /// `ORBIT_HUB_PUBLIC_KEY`: the Hub's ed25519 public key, required.
    pub hub_public_key: Option<[u8; 32]>,
}

#[cfg(target_os = "linux")]
impl Config {
    fn from_env() -> anyhow::Result<Self> {
        Self::from_env_with(|name| std::env::var(name).ok())
    }

    pub(crate) fn from_env_with(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let var = |name: &str, default: &str| get(name).unwrap_or_else(|| default.into());
        let roles = executor::roles::Settings::from_env(&get)?;
        let stored = get("ORBIT_HUB_URL").filter(|url| !url.is_empty());
        let hub_url_derived = stored.is_none();
        let former = || orbit_agent::bus::former_hub_url(&get("ORBIT_NATS_URL")?);
        Ok(Self {
            roles,
            hub_url: stored.or_else(former).context(
                "ORBIT_HUB_URL is required: the Hub's private address, such as http://10.6.0.1:8080",
            )?,
            hub_url_derived,
            node_key: get("ORBIT_NATS_CREDENTIALS")
                .context("ORBIT_NATS_CREDENTIALS is required: the file with the node's own key")?
                .into(),
            node: get("ORBIT_NODE").context("ORBIT_NODE is required")?,
            subject_prefix: var("ORBIT_SUBJECT_PREFIX", DEFAULT_SUBJECT_PREFIX),
            agent_unit: var("ORBIT_AGENT_UNIT", DEFAULT_AGENT_UNIT),
            hibernation: wake::idle::Settings::from_env(&get)?,
            hub_public_key: get(orbit_proto::bulk::HUB_KEY_VAR)
                .filter(|text| !text.trim().is_empty())
                .map(|text| {
                    orbit_proto::bulk::parse_hub_key(&text)
                        .context("ORBIT_HUB_PUBLIC_KEY must be the Hub's base64url public key")
                })
                .transpose()?,
        })
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            is_subject_token(&self.node),
            "ORBIT_NODE must be a single subject token"
        );
        anyhow::ensure!(
            is_subject_token(&self.subject_prefix),
            "ORBIT_SUBJECT_PREFIX must be a single subject token"
        );
        anyhow::ensure!(
            self.hub_url.starts_with("http://") || self.hub_url.starts_with("https://"),
            "ORBIT_HUB_URL must be an http or https address"
        );
        // Before anything on the node changes, so that an update of a node that never got the key goes back to the agent
        // it had.
        anyhow::ensure!(
            self.hub_public_key.is_some(),
            "ORBIT_HUB_PUBLIC_KEY is required: the key of the Hub this node belongs to"
        );
        anyhow::ensure!(
            is_name_prefix(&self.roles.prefix),
            "ORBIT_NAME_PREFIX must be 1-26 lowercase letters, digits or hyphens, starting with a letter"
        );
        if let Some(iface) = &self.roles.wireguard_interface {
            anyhow::ensure!(
                orbit_firewall::policy::valid_interface(iface),
                "ORBIT_WIREGUARD_INTERFACE must be a valid Linux interface name (1-15 chars)"
            );
        }
        anyhow::ensure!(
            executor::node_remove::valid_unit_name(&self.agent_unit),
            "ORBIT_AGENT_UNIT must be a systemd unit name"
        );
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<std::process::ExitCode> {
    let args: Vec<_> = std::env::args_os().collect();
    let action = match cli::parse_linux(&args) {
        Ok(action) => action,
        Err(err) => {
            eprint!("{}", cli::format_usage_error(&err));
            return Ok(std::process::ExitCode::from(cli::USAGE_EXIT_CODE));
        }
    };
    match action {
        cli::LinuxAction::Common(cli::CommonAction::Version) => {
            print!("{}", cli::version_text());
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::LinuxAction::Common(cli::CommonAction::Help) => {
            print!("{}", cli::help_text());
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::LinuxAction::FirewallRender(args) => {
            use std::io::Write as _;
            let output = executor::firewall::render_command(args.mode, args.json)
                .map_err(anyhow::Error::msg)?;
            if let Err(err) = std::io::stdout().write_all(output.as_bytes())
                && err.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(err.into());
            }
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::LinuxAction::Egress(mode) => {
            executor::processes::egress::run(mode)?;
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::LinuxAction::PkgCachePrepare => Ok(executor::roles::instances::pkg_cache::run()),
        // Short host commands that systemd units run: WireGuard and the host zram swap.
        cli::LinuxAction::WireguardBootstrap(tail) => {
            init_host_command_tracing();
            executor::vpn::wireguard_bootstrap(&tail).map_err(anyhow::Error::msg)?;
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::LinuxAction::WireguardUp(tail) => {
            init_host_command_tracing();
            executor::vpn::wireguard_up_command(&tail).map_err(anyhow::Error::msg)?;
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::LinuxAction::WireguardDown(tail) => {
            init_host_command_tracing();
            executor::vpn::wireguard_down_command(&tail).map_err(anyhow::Error::msg)?;
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::LinuxAction::ZramSwap(tail) => {
            init_host_command_tracing();
            executor::roles::zram_swap::main(&tail).map_err(anyhow::Error::msg)?;
            Ok(std::process::ExitCode::SUCCESS)
        }
        // Standalone egress proxy mode (`orbit-agent proxy --listen <bridge-gw>:3128 ...`),
        // run in its own `<prefix>-proxy.service` unit for process isolation across agent upgrades.
        cli::LinuxAction::Proxy(tail) => {
            init_service_tracing();
            tokio::runtime::Runtime::new()?.block_on(proxy_cli::serve(&tail))?;
            Ok(std::process::ExitCode::SUCCESS)
        }
        // The agent Tool's swap and node.remove finish run this binary in their own transient units.
        cli::LinuxAction::AgentInstallSwap(plan) => {
            init_service_tracing();
            Ok(orbit_agent_tools::agent_install::swap::main(&plan))
        }
        cli::LinuxAction::NodeRemoveFinish(plan) => {
            init_service_tracing();
            Ok(executor::node_remove::finish_main(&plan))
        }
        cli::LinuxAction::Common(cli::CommonAction::Serve) => {
            init_service_tracing();
            tokio::runtime::Runtime::new()?.block_on(serve())?;
            Ok(std::process::ExitCode::SUCCESS)
        }
    }
}

#[cfg(target_os = "linux")]
fn init_host_command_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
}

/// Whether the crate behind a log `target` never writes secrets, whatever `RUST_LOG` asks for. At trace level Bollard
/// logs full container configuration and response bodies, and tungstenite logs handshakes with their bearer and every
/// frame.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn logs_no_secrets(target: &str) -> bool {
    !target.starts_with("bollard") && !target.starts_with("tungstenite")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn init_service_tracing() {
    use tracing_subscriber::prelude::*;
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    let safe = tracing_subscriber::filter::filter_fn(|meta| logs_no_secrets(meta.target()));
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_filter(filter)
                .with_filter(safe),
        )
        .init();
}

/// Restores the saved netlink firewall table BEFORE anything reaches the network, so host policy and saved deny rules are
/// enforced at boot even if the message bus is unreachable.
#[cfg(target_os = "linux")]
fn boot<T>(
    roles: &executor::roles::Settings,
    restore: impl FnOnce(&executor::roles::Settings) -> Result<(), String>,
    connect: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    restore(roles)
        .map_err(anyhow::Error::msg)
        .context("restore host firewall")?;
    connect()
}

#[cfg(target_os = "linux")]
fn start_bus(config: &Config, hub_key: orbit_agent::lane::HubKey) -> anyhow::Result<Bus> {
    Bus::start(orbit_agent::bus::Settings {
        hub_url: config.hub_url.clone(),
        node: config.node.clone(),
        key: Arc::new(credentials::node_key(&config.node_key)?),
        hub_key,
        file: orbit_agent::bus::state_file(Path::new(&config.roles.state)),
        fleet_root: Some(orbit_agent::conn_guest::register::linux_fleet_root_ca(
            &config.roles.prefix,
        )),
    })
    .map_err(anyhow::Error::msg)
}

/// Stores the Hub's address of a node from before the message bus, once the Hub this node pinned answered there.
#[cfg(target_os = "linux")]
async fn keep_hub_url(bus: Bus, agent_env: std::path::PathBuf, hub_url: String) {
    let _ = bus.connected().wait_for(|connected| *connected).await;
    match hub_switch::persist_bootstrap_var(&agent_env, "ORBIT_HUB_URL", &hub_url) {
        Ok(()) => tracing::info!(%hub_url, "stored the Hub's address"),
        Err(err) => tracing::warn!(
            err = format!("{err:#}"),
            "could not store the Hub's address"
        ),
    }
}

/// Rolls an unconfirmed hub switch back when the message bus cannot be reached over the destination tunnel.
#[cfg(target_os = "linux")]
async fn confirm_reach(bus: Bus, store: hub_switch::Store, roles: executor::roles::Settings) {
    let mut connected = bus.connected();
    let reached = connected.wait_for(|connected| *connected);
    if tokio::time::timeout(HUB_SWITCH_REACH, reached)
        .await
        .is_ok()
    {
        return;
    }
    let rolled_back = tokio::task::spawn_blocking(move || {
        hub_switch::Stager::new(store, hub_switch::HubTarget::system(&roles)).bus_unreachable()
    });
    match rolled_back.await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => tracing::error!(err = format!("{err:#}"), "roll back the hub switch"),
        Err(err) => tracing::error!(%err, "roll back the hub switch"),
    }
}

/// Why a part of the agent that never ends did.
#[cfg(target_os = "linux")]
fn ended(what: &str, result: Result<(), tokio::task::JoinError>) -> anyhow::Error {
    match result {
        Ok(()) => anyhow::anyhow!("{what} ended"),
        Err(err) => anyhow::Error::from(err).context(format!("{what} ended")),
    }
}

#[cfg(target_os = "linux")]
async fn serve() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    config.validate()?;
    // A staged hub switch is settled before the agent looks for the message bus over the tunnel it moves.
    let switch_store = hub_switch::Store::in_state_dir(&config.roles.state);
    let hub_switch_active = match hub_switch::startup(
        &switch_store,
        hub_switch::HubTarget::system(&config.roles),
        Utc::now(),
    ) {
        Ok(active) => active.is_some(),
        Err(err) => {
            tracing::error!(err = format!("{err:#}"), "settle the hub switch");
            // One nobody can read, such as from before the message bus, would refuse every later switch.
            if switch_store.load().is_err() {
                let aside = switch_store.path().with_extension("unreadable");
                let moved = std::fs::rename(switch_store.path(), &aside);
                tracing::warn!(?moved, aside = %aside.display(), "put the hub switch state aside");
            }
            false
        }
    };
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
    let seal = Arc::new(credentials::seal_key(&credentials::seal_key_path(
        &config.roles.state,
    ))?);
    observer::websocket_apps::withdraw(&config.roles).context("withdraw old Reverb credentials")?;
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = async {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => (),
            _ = terminate.recv() => (),
        }
    };
    tokio::pin!(shutdown);
    let hub_key = orbit_agent::lane::HubKey::new(config.hub_public_key);
    let bus = boot(&config.roles, executor::firewall::restore, || {
        start_bus(&config, hub_key.clone())
    })?;
    if config.hub_url_derived {
        tokio::spawn(keep_hub_url(bus.clone(), agent_env, config.hub_url.clone()));
    }
    if hub_switch_active {
        tokio::spawn(confirm_reach(
            bus.clone(),
            switch_store.clone(),
            config.roles.clone(),
        ));
    }
    let hub_switch_watch = tokio::spawn(hub_switch::watch(
        switch_store,
        hub_switch::HubTarget::system(&config.roles),
        Duration::from_secs(15),
    ));
    tracing::info!(
        node = %config.node,
        hub = %config.hub_url,
        prefix = %config.subject_prefix,
        unit = %config.agent_unit,
        names = %config.roles.prefix,
        "orbit-agent started"
    );

    // A swap a reboot cut off left its record at `Swapping`; settle it before the first heartbeat reports it.
    let install_node = executor::tools::install_node_for(&config.roles, &config.agent_unit);
    tokio::task::spawn_blocking(move || {
        orbit_agent_tools::agent_install::recover_interrupted(&install_node)
    })
    .await
    .context("settle an interrupted agent install")?;
    let changed = Arc::new(tokio::sync::Notify::new());
    let facts = observer::Facts::read(started_at, &config.roles, seal.public());
    tokio::spawn(observer::run(
        bus.clone(),
        facts.clone(),
        Arc::clone(&changed),
    ));
    let enabled = !executor::role::websocket_removal_started(&config.roles)
        && std::path::Path::new(&executor::roles::websocket::apps_dir(&config.roles)).is_dir();
    let (websocket_enabled, enable) = tokio::sync::watch::channel(enabled);
    let (registry_ready, websocket_ready) = tokio::sync::watch::channel(false);
    let websocket_apps = tokio::spawn(observer::websocket_apps::run(
        bus.clone(),
        config.roles.clone(),
        enable,
        registry_ready,
    ));
    // Ended Schedule runs, as each Instance container reports them, for the Hub's run records. The socket is made
    // anew at every start, which tells each container's reporter to send what it still holds.
    let runs_queued = Arc::new(tokio::sync::Notify::new());
    let reports_socket = schedule_reports::bind(&config.roles.prefix)
        .context("bind the Schedule run report socket")?;
    let reports = tokio::spawn(schedule_reports::serve(
        reports_socket,
        config.roles.clone(),
        Arc::clone(&runs_queued),
    ));
    let host_reports = tokio::spawn(executor::schedules::host::watch_runs(
        config.roles.clone(),
        Arc::clone(&runs_queued),
    ));
    tokio::spawn(schedule_reports::deliver(
        bus.clone(),
        config.roles.clone(),
        Arc::clone(&runs_queued),
    ));
    let session_key = observer::state::SessionKey::new().context("read /dev/urandom")?;
    let lan_peers_trigger = Arc::new(tokio::sync::Notify::new());
    // The orders running now; the agent's own restart also waits for the background host changes
    // that hold it.
    let running = executor::bus::Running::default();
    // Each running Instance's Conn Server reconciliation outcome, which the observer reports.
    let deferred_conn_servers = Arc::new(orbit_agent::conn_guest::DeferredConnServerSet::default());
    let lan_shutdown = tokio_util::sync::CancellationToken::new();
    let lan_peers = tokio::spawn(lan_peers::run(
        config.roles.clone(),
        Arc::clone(&lan_peers_trigger),
        Arc::clone(&changed),
        lan_shutdown.clone(),
    ));
    tokio::spawn(observer::state::run(
        bus.clone(),
        config.roles.clone(),
        config.node.clone(),
        session_key.clone(),
        changed.clone(),
        running.clone(),
        Arc::clone(&deferred_conn_servers),
        facts,
    ));
    // The bulk lane: the offers a former run stored go on, and peers with a ticket may dial in. No order runs yet.
    let lane = orbit_agent::lane::Lane::new(
        bus.clone(),
        hub_key.clone(),
        std::path::Path::new(&config.roles.state),
    );
    {
        let (lane, roles) = (Arc::clone(&lane), config.roles.clone());
        tokio::task::spawn_blocking(move || executor::bulk::resume(&lane, &roles))
            .await
            .context("resume the bulk offers")?;
    }
    lane.keep_swept();
    if let Some(listener) = executor::bulk::bind(&config.roles) {
        let lane = Arc::clone(&lane);
        orbit_bulk::runtime().spawn(async move {
            if let Err(error) = lane.listen(listener).await {
                tracing::error!(%error, "the bulk port closed");
            }
        });
    }
    // Reconcile any interrupted owned CI runner containers by durable exact identity only.
    executor::scaleset::reconcile_on_startup(&config.roles);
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
        node_key: config.node_key,
        journal_dir: journal_dir.clone(),
        model_access: Arc::default(),
        roles: config.roles,
        bus: Some(bus.clone()),
        lane: Some(lane),
        websocket_enabled,
        websocket_ready,
        schedule_runs_queued: runs_queued,
        logs: Default::default(),
        running: running.clone(),
        hibernation: config.hibernation.clone(),
        recent_use: Arc::new(wake::idle::RecentUse::default()),
        deferred_conn_servers,
        lan_peers_trigger,
    };
    let journal = executor::journal::Journal::open(&journal_dir)
        .with_context(|| format!("open the results journal {}", journal_dir.display()))?;
    match journal.prune() {
        Ok(0) => {}
        Ok(n) => tracing::info!(results = n, "pruned old journal results"),
        Err(err) => tracing::warn!(%err, "journal prune failed"),
    }
    let ctx = Arc::new(ctx);
    let conn_relay = Arc::new(orbit_agent::conn_relay::Relay::new(
        observer::conn::Guests(ctx.roles.clone()),
        executor::roles::instances::WORKSPACE,
    )?);
    let conn_events = tokio::spawn(Arc::clone(&conn_relay).follow(bus.clone()));
    let egress_policy = tokio::spawn(egress_policy::follow(
        bus.clone(),
        egress_policy::directory(&executor::roles::egress::user(&ctx.roles)),
    ));
    let model_forwarding = tokio::spawn(ai_forwarder::run(bus.clone(), Arc::clone(&ctx)));
    let orders = executor::bus::NodeOrders::new(
        config.node.clone(),
        hub_key,
        journal,
        executor::bus::LinuxOrders::new(Arc::clone(&ctx), changed),
    );
    let _calls = bus.serve_rpc(Arc::new(executor::calls::Calls(
        Arc::clone(&ctx),
        Arc::clone(&orders),
        conn_relay,
    )));
    let _logs = bus.serve_logs(orbit_bus_proto::fleet::LOG, {
        let ctx = Arc::clone(&ctx);
        move |request, log| executor::logs::follow(Arc::clone(&ctx), request, log)
    });
    let site_metrics = tokio::spawn(site_metrics::run(ctx.roles.clone()));
    // The host's own Conn Server, when installed, is registered with Hub at start and renewed before its session ends.
    let host_conn_server_registration = {
        use orbit_agent::conn_guest::register;
        let roles = ctx.roles.clone();
        tokio::spawn(register::run(register::Daemon {
            state_path: register::state_path(std::path::Path::new(&roles.state)),
            host: {
                let roles = roles.clone();
                move |ip| executor::providers::Host::live(&roles).registration_conn_server(ip)
            },
            fleet_root_ca: Some(register::linux_fleet_root_ca(&roles.prefix)),
            wireguard_ip: Box::new(move || {
                orbit_agent_vpn::Host::system(roles.wireguard_interface(), &roles.prefix)
                    .address()
                    .ok()
                    .flatten()
                    .map(|cidr| cidr.ip)
            }),
        }))
    };
    let (deferred_shutdown_tx, deferred_shutdown_rx) = tokio::sync::watch::channel(false);
    let deferred_conn_server_sweep =
        tokio::spawn(executor::instance::conn::run_deferred_conn_server_sweep(
            Arc::clone(&ctx),
            deferred_shutdown_rx,
        ));
    // A visit to a sleeping Instance reaches the agent through its Caddy; the agent wakes the Instance itself.
    let wake = tokio::spawn(wake::run(Arc::clone(&ctx), config.hibernation.clone()));
    let github_socket =
        github_credentials::bind(&ctx.roles.prefix).context("bind the GitHub credential socket")?;
    let github = tokio::spawn(github_credentials::run(
        github_socket,
        Arc::clone(&ctx),
        Arc::clone(&seal),
    ));
    let shutdown_roles = ctx.roles.clone();
    // Last: whatever an order needs of the agent runs by now.
    let _orders = orders.serve(&bus);

    let result = tokio::select! {
        res = conn_events => Err(ended("the Conn relay", res)),
        res = egress_policy => Err(ended("the internet policy", res)),
        res = model_forwarding => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = wake => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = github => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = reports => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = host_reports => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = hub_switch_watch => Err(ended("the hub switch watch", res)),
        _ = &mut shutdown => Ok(()),
    };
    bus.close().await;
    let _ = deferred_shutdown_tx.send(true);
    deferred_conn_server_sweep.abort();
    let _ = deferred_conn_server_sweep.await;
    lan_shutdown.cancel();
    let _ = lan_peers.await;
    host_conn_server_registration.abort();
    let _ = host_conn_server_registration.await;
    site_metrics.abort();
    let _ = site_metrics.await;
    site_metrics::withdraw(&shutdown_roles);
    websocket_apps.abort();
    let _ = websocket_apps.await;
    observer::websocket_apps::withdraw(&shutdown_roles).context("withdraw Reverb credentials")?;
    result
}

/// Gives the test process the `022` umask the agent's systemd unit (and macOS launchd) runs with. Tests that check the
/// modes of files they create, or code that refuses group-writable paths, would otherwise follow whatever umask launched
/// the tests: Orbit's task check runs them under `0002`. Every caller sets the same value, so parallel tests agree.
#[cfg(test)]
pub(crate) fn standard_test_umask() {
    // SAFETY: `umask` only replaces this process's file mode creation mask and cannot fail.
    unsafe {
        libc::umask(0o022);
    }
}

#[cfg(target_os = "linux")]
#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use orbit_proto::firewall::PolicyMode;
    use orbit_proto::node_key::NodeKey;

    use super::*;
    use crate::executor::firewall::tests::TestKernel;

    #[cfg(target_os = "linux")]
    #[test]
    fn devices_wiring_service_logs_never_carry_a_relay_handshake() {
        for target in [
            "tungstenite::handshake::client",
            "tungstenite::protocol",
            "bollard::docker",
        ] {
            assert!(!super::logs_no_secrets(target), "{target}");
        }
        assert!(super::logs_no_secrets("orbit_ai_forwarder::devices"));
    }

    #[test]
    fn missing_transport_environment_leaves_ports_unconfigured() {
        assert_eq!(
            executor::roles::Settings::from_env(|_| None)
                .unwrap()
                .firewall_ports,
            None
        );
    }

    #[test]
    fn a_failed_firewall_restore_prevents_the_connection() {
        let roles = executor::roles::tests::settings("orbit");
        let err = boot(
            &roles,
            |_| Err("firewall.apply_failed".into()),
            || -> anyhow::Result<()> { panic!("the bus must wait for the firewall table") },
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "restore host firewall");
    }

    #[test]
    fn the_hubs_address_is_required_and_checked() {
        let env = |url: Option<&'static str>| {
            move |name: &str| match name {
                "ORBIT_HUB_URL" => url.map(str::to_owned),
                "ORBIT_HUB_PUBLIC_KEY" => Some(HUB_KEY.into()),
                "ORBIT_NATS_CREDENTIALS" => Some("/etc/orbit/nats.nkey".into()),
                "ORBIT_NODE" => Some("n1".into()),
                _ => None,
            }
        };
        let missing = Config::from_env_with(env(None)).err().unwrap().to_string();
        assert!(
            missing.starts_with("ORBIT_HUB_URL is required"),
            "{missing}"
        );
        let config = |url| Config::from_env_with(env(Some(url))).unwrap();
        assert!(config("http://10.6.0.1:8080").validate().is_ok());
        assert!(config("quic://10.6.0.1:4470").validate().is_err());
        assert!(!config("http://10.6.0.1:8080").hub_url_derived);
    }

    const HUB_KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    /// The settings of a node that was set up for the message broker are enough to start, once it pinned the Hub's key. One
    /// that did not fails before it changes anything, so its update goes back.
    #[test]
    fn a_node_from_before_the_bus_starts_with_the_settings_it_has() {
        let env = |key: Option<&'static str>| {
            move |name: &str| match name {
                "ORBIT_NATS_URL" => Some("nats://10.6.0.1:4222".into()),
                "ORBIT_NATS_CREDENTIALS" => Some("/etc/orbit/nats.nkey".into()),
                "ORBIT_HUB_PUBLIC_KEY" => key.map(str::to_owned),
                "ORBIT_NODE" => Some("n1".into()),
                _ => None,
            }
        };
        let config = Config::from_env_with(env(Some(HUB_KEY))).unwrap();
        config.validate().unwrap();
        assert_eq!(config.hub_url, "http://10.6.0.1:8080");
        assert!(config.hub_url_derived);
        let unpinned = Config::from_env_with(env(None)).unwrap().validate();
        let unpinned = unpinned.unwrap_err().to_string();
        assert!(
            unpinned.starts_with("ORBIT_HUB_PUBLIC_KEY is required"),
            "{unpinned}"
        );
    }

    #[tokio::test]
    async fn firewall_restore_runs_first_and_enforces_deny_while_the_bus_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let nkey_path = dir.path().join("nats.nkey");
        let seed = NodeKey::generate().unwrap().seed();
        fs::write(&nkey_path, format!("{}\n", *seed)).unwrap();
        fs::set_permissions(&nkey_path, fs::Permissions::from_mode(0o600)).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let config = Config {
            hibernation: wake::idle::Settings::default(),
            hub_public_key: None,
            hub_url: format!("http://127.0.0.1:{closed_port}"),
            hub_url_derived: false,
            node_key: nkey_path,
            node: "n1".into(),
            subject_prefix: DEFAULT_SUBJECT_PREFIX.into(),
            agent_unit: DEFAULT_AGENT_UNIT.into(),
            roles: executor::roles::Settings {
                firewall_ports: None,
                http_port: 80,
                https_port: 443,
                websocket_port: 8790,
                postgres_port: 5432,
                varnish_port: orbit_proto::role_settings::DEFAULT_VARNISH_PORT,
                varnish_admin_port: orbit_proto::role_settings::DEFAULT_VARNISH_ADMIN_PORT,
                varnish_origin_port: orbit_proto::role_settings::DEFAULT_VARNISH_ORIGIN_PORT,
                varnish_memory_mb: orbit_proto::role_settings::DEFAULT_VARNISH_MEMORY_MB,
                varnish_ignore_cookies: orbit_proto::role_settings::default_varnish_ignore_cookies(
                ),
                state: state.to_string_lossy().into_owned(),
                instance_proxy: None,
                instance_project: None,
                instance_pool: None,
                zfs_parent_dataset: None,
                zfs_arc_max: None,
                release_pool_size: None,
                role_settings: None,
                runtimes: None,
                conn_server: None,
                conn_server_url: executor::roles::EphemeralUrl::none(),
                provider_clis: None,
                pki: None,
                agent: executor::roles::AgentBinary::current().unwrap(),
                wireguard_interface: None,
                prefix: "orbit".into(),
            },
        };

        let kernel = TestKernel::default();
        kernel
            .restore(&config.roles, || Ok(PolicyMode::Enforce))
            .unwrap();
        kernel.save_deny(&config.roles);
        kernel.reboot();

        let bus = boot(
            &config.roles,
            |roles| kernel.restore(roles, || Err(std::io::Error::other("ufw status failed"))),
            || {
                kernel.assert_deny();
                start_bus(&config, Default::default())
            },
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!*bus.connected().borrow());
        kernel.assert_deny();
    }
}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<std::process::ExitCode> {
    let args: Vec<_> = std::env::args_os().collect();
    let action = match cli::parse_macos(&args) {
        Ok(action) => action,
        Err(err) => {
            eprint!("{}", cli::format_usage_error(&err));
            return Ok(std::process::ExitCode::from(cli::USAGE_EXIT_CODE));
        }
    };
    match action {
        cli::MacosAction::Common(cli::CommonAction::Version) => {
            print!("{}", cli::version_text());
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::MacosAction::Common(cli::CommonAction::Help) => {
            print!("{}", cli::help_text());
            Ok(std::process::ExitCode::SUCCESS)
        }
        // The agent Tool's swap runs this binary as its own one-shot LaunchDaemon.
        cli::MacosAction::AgentInstallSwap(plan) => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "info".into()),
                )
                .init();
            Ok(orbit_agent_tools::agent_install::swap::main(&plan))
        }
        cli::MacosAction::RemoteControlUser => macos::host_remote_control::user_main(),
        cli::MacosAction::DevicesUser => macos::devices::user_main(),
        cli::MacosAction::ProviderGuest(phase) => Ok(macos::provider_guest(phase)),
        cli::MacosAction::Proxy(state) => macos::proxy_job::main(state),
        cli::MacosAction::Common(cli::CommonAction::Serve) => macos::main(),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> std::process::ExitCode {
    let args: Vec<_> = std::env::args_os().collect();
    match cli::parse_other(&args) {
        Ok(cli::CommonAction::Version) => {
            print!("{}", cli::version_text());
            std::process::ExitCode::SUCCESS
        }
        Ok(cli::CommonAction::Help) => {
            print!("{}", cli::help_text());
            std::process::ExitCode::SUCCESS
        }
        Ok(cli::CommonAction::Serve) => {
            eprintln!("orbit-agent requires Linux or macOS");
            std::process::ExitCode::FAILURE
        }
        Err(err) => {
            eprint!("{}", cli::format_usage_error(&err));
            std::process::ExitCode::from(cli::USAGE_EXIT_CODE)
        }
    }
}
