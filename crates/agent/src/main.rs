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
#[cfg(target_os = "linux")]
mod database_metrics;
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
mod proxy_checks;
// The macOS VMPal lifecycle is plain logic over a host trait: Linux builds it for its tests only.
#[cfg(target_os = "linux")]
mod observer;
#[cfg(target_os = "linux")]
mod peer;
#[cfg(target_os = "linux")]
mod process_states;
#[cfg(target_os = "linux")]
mod proxy_cli;
#[cfg(target_os = "linux")]
mod route_requests;
#[cfg(target_os = "linux")]
mod schedule_reports;
#[cfg(target_os = "linux")]
mod site_metrics;
#[cfg(all(test, unix))]
#[allow(dead_code)]
mod test_bus;
#[cfg(all(test, unix))]
mod test_nats;
// The macOS model forwarder's registry and wiring are plain logic too.
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/ai_forwarder.rs"]
mod mac_ai_forwarder;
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
// The Hub's end of the bulk lane, for the tests of what a Mac downloads.
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/test_hub.rs"]
#[allow(dead_code)]
mod mac_test_hub;
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/vmpal/mod.rs"]
mod vmpal;
#[cfg(target_os = "linux")]
mod wake;
#[cfg(target_os = "linux")]
mod ways;

#[cfg(unix)]
use orbit_agent::{credentials, journal, orders};

#[cfg(target_os = "linux")]
use anyhow::Context;
#[cfg(target_os = "linux")]
use chrono::{DateTime, Utc};
#[cfg(target_os = "linux")]
use orbit_agent::transport::{self, Line, Start, Way};
#[cfg(target_os = "linux")]
use orbit_proto::{
    DEFAULT_AGENT_UNIT, DEFAULT_SUBJECT_PREFIX, is_name_prefix, is_subject_token, subject,
};
#[cfg(target_os = "linux")]
use std::time::Duration;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How long the background host changes may take to end before the agent starts again as its node's identity.
#[cfg(target_os = "linux")]
const CLOSE_WAIT: Duration = Duration::from_secs(60);

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct Config {
    pub nats_url: String,
    /// `ORBIT_NATS_CREDENTIALS`: the file with the node's NATS nkey seed.
    pub nats_credentials: std::path::PathBuf,
    /// `ORBIT_NODE`: what the node was called when the agent was set up. For people, once the agent has an identity.
    pub name: String,
    /// Who the agent is on NATS and to the other nodes: the node's identity, `ORBIT_NODE_ID` or what the agent stored
    /// ([`node_id_path`]), or its name while it has none ([`orbit_agent::identity`]).
    pub node: String,
    /// [`Self::node`] is the name: the agent has yet to move to its identity.
    pub named: bool,
    pub subject_prefix: String,
    pub agent_unit: String,
    pub roles: executor::roles::Settings,
    pub hibernation: wake::idle::Settings,
    /// `ORBIT_HUB_PUBLIC_KEY`: the Hub's ed25519 public key this node pinned. A node from before it has none until its
    /// next converge.
    pub hub_public_key: Option<[u8; 32]>,
    /// `ORBIT_HUB_URL`: where the Hub's HTTP is. Without it the agent stays on NATS, until a converge brings it.
    pub hub_origin: orbit_agent::bus::HubOrigin,
}

#[cfg(target_os = "linux")]
impl Config {
    fn from_env() -> anyhow::Result<Self> {
        Self::from_env_with(|name| std::env::var(name).ok())
    }

    pub(crate) fn from_env_with(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let var = |name: &str, default: &str| get(name).unwrap_or_else(|| default.into());
        let roles = executor::roles::Settings::from_env(&get)?;
        let name = get("ORBIT_NODE").context("ORBIT_NODE is required")?;
        let given = get(orbit_proto::identity::NODE_ID_VAR).filter(|id| !id.is_empty());
        let wire = identify(&name, given.as_deref(), &node_id_path(&roles))?;
        Ok(Self {
            roles,
            nats_url: var("ORBIT_NATS_URL", executor::roles::DEFAULT_NATS_URL),
            nats_credentials: get("ORBIT_NATS_CREDENTIALS")
                .context(
                    "ORBIT_NATS_CREDENTIALS is required: the file with the node's NATS nkey seed",
                )?
                .into(),
            name,
            node: wire.token,
            named: wire.named,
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
            hub_origin: orbit_agent::bus::HubOrigin::read(
                get(orbit_proto::hub_url::VAR).as_deref(),
            ),
        })
    }

    /// Connects to `url` instead of `ORBIT_NATS_URL`: the broker of an active staged hub switch.
    fn use_nats_url(&mut self, url: String) -> anyhow::Result<()> {
        self.roles.agent_nats_port =
            nats_port(&url).context("the hub switch must name a valid NATS server address")?;
        self.nats_url = url;
        Ok(())
    }

    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            is_subject_token(&self.name),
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

/// Who the agent of the node called `name` is, given `ORBIT_NODE_ID` and the file that may hold its identity.
#[cfg(target_os = "linux")]
fn identify(
    name: &str,
    given: Option<&str>,
    path: &std::path::Path,
) -> anyhow::Result<orbit_agent::identity::Wire> {
    let stored = orbit_agent::identity::load(path)?;
    orbit_agent::identity::resolve(
        name,
        &[
            (orbit_proto::identity::NODE_ID_VAR, given),
            (&path.display().to_string(), stored.as_deref()),
        ],
    )
}

/// The file that holds the identity the agent moved to.
#[cfg(target_os = "linux")]
fn node_id_path(roles: &executor::roles::Settings) -> std::path::PathBuf {
    std::path::Path::new(&roles.state).join(orbit_proto::identity::NODE_ID_FILE)
}

#[cfg(target_os = "linux")]
fn nats_port(url: &str) -> Option<std::num::NonZeroU16> {
    url.parse::<async_nats::ServerAddr>()
        .ok()
        .and_then(|addr| std::num::NonZeroU16::new(addr.port()))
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
        cli::LinuxAction::FirewallRestore => {
            init_host_command_tracing();
            executor::firewall::boot::command().map_err(anyhow::Error::msg)?;
            Ok(std::process::ExitCode::SUCCESS)
        }
        cli::LinuxAction::FirewallEmergency(minutes) => {
            init_host_command_tracing();
            print!(
                "{}",
                executor::firewall::emergency::command(minutes).map_err(anyhow::Error::msg)?
            );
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

#[cfg(target_os = "linux")]
fn retryable_nats_error(err: &async_nats::ConnectError) -> bool {
    use async_nats::ConnectErrorKind;
    use std::{
        error::Error,
        io,
        io::ErrorKind::{ConnectionRefused, TimedOut},
    };

    match err.kind() {
        ConnectErrorKind::TimedOut => true,
        // async-nats also reports some TLS handshake failures as Io.
        ConnectErrorKind::Io => std::iter::successors(err.source(), |&e| e.source()).any(|e| {
            e.downcast_ref::<io::Error>()
                .is_some_and(|e| matches!(e.kind(), ConnectionRefused | TimedOut))
        }),
        _ => false,
    }
}

#[cfg(target_os = "linux")]
async fn initial_nats_connect<T, F: Future<Output = Result<T, async_nats::ConnectError>>>(
    mut connect: impl FnMut() -> F,
    budget: Duration,
    mut delay: Duration,
) -> Result<T, async_nats::ConnectError> {
    use tokio::time::{Instant, sleep_until, timeout_at};

    let deadline = Instant::now() + budget;
    let mut last = async_nats::ConnectError::new(async_nats::ConnectErrorKind::TimedOut);
    while Instant::now() < deadline {
        match timeout_at(deadline, connect()).await {
            Ok(Err(err)) if retryable_nats_error(&err) => last = err,
            Ok(result) => return result,
            Err(_) => break,
        }
        sleep_until(deadline.min(Instant::now() + delay)).await;
        delay = (delay * 2).min(Duration::from_secs(1));
    }
    Err(last)
}

/// Connects as `node` with its own nkey under `name`. Its NATS user may receive replies only under its own inbox prefix.
#[cfg(target_os = "linux")]
fn nats_options(
    credentials: &std::path::Path,
    node: &str,
    name: &str,
) -> anyhow::Result<async_nats::ConnectOptions> {
    let seed = credentials::nats_seed(credentials)?;
    Ok(async_nats::ConnectOptions::with_nkey(seed)
        .custom_inbox_prefix(subject::inbox(node))
        .name(name))
}

#[cfg(target_os = "linux")]
async fn connect_nats(
    config: &Config,
    url: &str,
    connection: tokio::sync::watch::Sender<(u64, bool)>,
    terminal: ways::TerminalLink,
    budget: Duration,
) -> anyhow::Result<async_nats::Client> {
    let refresh = std::sync::Arc::new(orbit_ai_forwarder::PermissionRefresh::default());
    let name = orbit_proto::identity::client(&config.node);
    let options = nats_options(&config.nats_credentials, &config.node, &name)?.event_callback({
        let refresh = std::sync::Arc::clone(&refresh);
        move |event| {
            // First: whoever hears of the new connection finds the Terminal closed and without a digest.
            terminal.on_nats_event(&event);
            let (connection, refresh) = (connection.clone(), std::sync::Arc::clone(&refresh));
            async move {
                orbit_ai_forwarder::track_connection(&connection, &event);
                refresh.on_event(&event);
            }
        }
    });
    let client = initial_nats_connect(
        || options.clone().connect(url),
        budget,
        Duration::from_millis(100),
    )
    .await
    .with_context(|| format!("connect to NATS at {url}"))?;
    refresh.attach(&client);
    Ok(client)
}

/// Restores the last confirmed netlink firewall table BEFORE the agent looks for its Hub so host policy and saved deny rules are
/// enforced immediately at boot even if the Hub is unreachable.
#[cfg(target_os = "linux")]
async fn boot_connect<T, R, C, F>(
    roles: &executor::roles::Settings,
    restore: R,
    connect: C,
) -> anyhow::Result<T>
where
    R: FnOnce(&executor::roles::Settings) -> Result<(), String>,
    C: FnOnce() -> F,
    F: std::future::Future<Output = anyhow::Result<T>>,
{
    restore(roles)
        .map_err(anyhow::Error::msg)
        .context("restore host firewall")?;
    connect().await
}

/// Restores the firewall with `restore`, and only then looks for the Hub: over the message bus, or else over what `nats` connects
/// to. Before that the node asks for no certificate and connects to nothing.
#[cfg(target_os = "linux")]
async fn reach_hub(
    config: &Config,
    hub_key: &orbit_agent::lane::HubKey,
    restore: impl FnOnce(&executor::roles::Settings) -> Result<(), String>,
    nats: impl Future<Output = anyhow::Result<async_nats::Client>>,
) -> anyhow::Result<(Option<orbit_agent::bus::Bus>, Start<async_nats::Client>)> {
    boot_connect(&config.roles, restore, || async {
        let bus = ways::start_bus(config, hub_key);
        if let Some(bus) = &bus {
            executor::firewall::confirm::bus_is(bus.dial());
        }
        let began = transport::start(bus.as_ref(), nats).await?;
        Ok((bus, began))
    })
    .await
}

#[cfg(target_os = "linux")]
async fn serve() -> anyhow::Result<()> {
    let mut config = Config::from_env()?;
    config.validate()?;
    // What the agent dials and reports as its broker from here on, whoever asks and whatever a hub switch does.
    let broker = executor::hub_switch::Broker::new(&config.nats_url);
    // The switch that settles next may change the firewall and then has to ask the Hub, and NATS may be away.
    let hub_key = orbit_agent::lane::HubKey::new(config.hub_public_key);
    let kept = ways::dial_kept(&config, &hub_key);
    executor::firewall::confirm::through(&config, &broker, kept);
    // An active staged hub switch decides the broker over ORBIT_NATS_URL until it is confirmed or rolled back.
    let switch_store = hub_switch::Store::in_state_dir(&config.roles.state);
    // A staged broker handoff keeps serving or pulling across restarts, with or without a broker to dial.
    executor::hub_switch::resume_broker_handoff(&config.roles);
    let hub_switch_active = match executor::hub_switch::start(
        &switch_store,
        hub_switch::HubTarget::system(&config.roles),
        &broker,
        Utc::now(),
    ) {
        Ok(start) => {
            let active = start.active.is_some();
            if active {
                tracing::info!(nats = %start.nats_url, "an active hub switch decides the NATS broker");
            }
            active
        }
        Err(err) => {
            tracing::error!(
                err = format!("{err:#}"),
                nats = %broker.url(),
                "could not settle the hub switch; the broker that is in effect decides"
            );
            false
        }
    };
    config.use_nats_url(broker.url())?;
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
    observer::websocket_apps::withdraw(&config.roles).context("withdraw old Reverb credentials")?;
    let (connection, connected) = tokio::sync::watch::channel((0, false));
    let changed = std::sync::Arc::new(tokio::sync::Notify::new());
    // Admits nobody before the Hub's first order. A Rex that an earlier run left keeps running until then.
    let terminal = executor::terminal::system(std::sync::Arc::clone(&changed));
    let terminal_link = ways::TerminalLink::new(std::sync::Arc::clone(&terminal));
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = async {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => (),
            _ = terminate.recv() => (),
        }
    };
    tokio::pin!(shutdown);
    let (bus, began) = tokio::select! {
        _ = &mut shutdown => return Ok(()),
        result = reach_hub(
            &config,
            &hub_key,
            executor::firewall::restore,
            connect_nats(
                &config,
                &config.nats_url,
                connection,
                terminal_link.clone(),
                Duration::from_secs(10),
            ),
        ) => match result {
            Ok(reached) => reached,
            Err(err) => {
                // Neither the bus nor the switched broker can be reached: roll back locally (broker and WireGuard
                // tunnel), so the restart uses the prior one.
                if hub_switch_active {
                    hub_switch::Stager::new(
                        switch_store.clone(),
                        hub_switch::HubTarget::system(&config.roles).with_broker(&broker),
                    )
                    .broker_unreachable()
                    .context("roll back the hub switch")?;
                }
                return Err(err);
            }
        },
    };
    let (line, client) = match began {
        Start::Bus(client) => (Line::new(terminal_link.bus(&client, &config.node)), None),
        Start::Nats(client) => {
            let uplink = orbit_agent::Uplink::over_nats(
                client.clone(),
                &config.subject_prefix,
                &config.node,
            );
            broker.connected(client.clone(), &config.nats_url);
            (
                // From here on everything follows the line: this says nothing any more once the agent is on the bus.
                Line::new(Way::nats(uplink, connected)),
                Some(client),
            )
        }
    };
    executor::firewall::confirm::goes(line.on_bus());
    let uplink = line.uplink();
    // An agent from before identities moves once nothing is under way here. It is on NATS alone.
    let mover = match client.clone().filter(|_| config.named) {
        None => None,
        Some(client) => {
            let seed = zeroize::Zeroizing::new(credentials::nats_seed(&config.nats_credentials)?);
            Some(orbit_agent::identity::Mover {
                client,
                prefix: config.subject_prefix.clone(),
                node: config.node.clone(),
                nats_key: nkeys::KeyPair::from_seed(&seed)?.public_key(),
                hub_key: hub_key.clone(),
            })
        }
    };
    let id_path = node_id_path(&config.roles);
    let moving_switch = switch_store.clone();
    let hub_switch_watch = {
        let (broker, uplink, roles) = (broker.clone(), uplink.clone(), config.roles.clone());
        tokio::spawn(async move {
            let watch = || {
                let target = hub_switch::HubTarget::system(&roles).with_broker(&broker);
                hub_switch::watch(switch_store.clone(), target, Duration::from_secs(15))
            };
            ways::watch_switch(watch, &broker, &uplink).await
        })
    };
    tracing::info!(
        node = %config.name,
        identity = %config.node,
        ?uplink,
        nats = %config.nats_url,
        subjects = %config.subject_prefix,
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
    let direct = ai_forwarder::DirectReady::new(std::sync::Arc::clone(&changed));
    let facts = observer::Facts::read(
        &config.node,
        started_at,
        &config.roles,
        seal.public(),
        direct.clone(),
        hub_key.clone(),
        config.hub_origin.clone(),
    );
    // Over the message bus the state reports alone say that the agent lives.
    if let Some(client) = client.clone() {
        // Presence and state are raw puts on the node's own KV keys; the node holds no JetStream API.
        tokio::spawn(observer::run(
            async_nats::jetstream::new(client),
            orbit_proto::kv::presence_subject(&config.subject_prefix, &config.node),
            facts.clone(),
            uplink.clone(),
        ));
    }
    let logs = executor::logs::Hub::start();
    let enabled = !executor::role::websocket_removal_started(&config.roles)
        && std::path::Path::new(&executor::roles::websocket::apps_dir(&config.roles)).is_dir();
    let (websocket_enabled, enable) = tokio::sync::watch::channel(enabled);
    let (registry_ready, websocket_ready) = tokio::sync::watch::channel(false);
    let websocket_apps = tokio::spawn(observer::websocket_apps::run(
        config.clone(),
        broker.clone(),
        uplink.clone(),
        line.connection(),
        std::sync::Arc::clone(&seal),
        enable,
        registry_ready,
    ));
    // Ended Schedule runs, as each Instance container reports them, for the Hub's run records. The socket is made
    // anew at every start, which tells each container's reporter to send what it still holds.
    let runs_queued = std::sync::Arc::new(tokio::sync::Notify::new());
    let reports_socket = schedule_reports::bind(&config.roles.prefix)
        .context("bind the Schedule run report socket")?;
    let reports = tokio::spawn(schedule_reports::serve(
        reports_socket,
        config.roles.clone(),
        std::sync::Arc::clone(&runs_queued),
    ));
    let host_reports = tokio::spawn(executor::schedules::host::watch_runs(
        config.roles.clone(),
        std::sync::Arc::clone(&runs_queued),
    ));
    tokio::spawn(schedule_reports::deliver(
        uplink.clone(),
        config.roles.clone(),
        std::sync::Arc::clone(&runs_queued),
    ));
    let process_states = tokio::spawn(process_states::run(
        uplink.clone(),
        config.roles.clone(),
        line.reach(),
    ));
    let session_key = observer::state::SessionKey::new().context("read /dev/urandom")?;
    let lan_peers_trigger = std::sync::Arc::new(tokio::sync::Notify::new());
    // The orders running now; the agent's own restart also waits for the background host changes
    // that hold it.
    let running = executor::bus::Running::default();
    // Each running Instance's Conn Server reconciliation outcome, which the observer reports.
    let deferred_conn_servers =
        std::sync::Arc::new(orbit_agent::conn_guest::DeferredConnServerSet::default());
    let lan_shutdown = tokio_util::sync::CancellationToken::new();
    let lan_peers = tokio::spawn(lan_peers::run(
        config.roles.clone(),
        std::sync::Arc::clone(&lan_peers_trigger),
        std::sync::Arc::clone(&changed),
        lan_shutdown.clone(),
    ));
    tokio::spawn(observer::state::run(
        uplink.clone(),
        orbit_proto::state::Sequence::default(),
        config.roles.clone(),
        config.node.clone(),
        session_key.clone(),
        changed.clone(),
        running.clone(),
        std::sync::Arc::clone(&deferred_conn_servers),
        std::sync::Arc::clone(&terminal),
        observer::state::Broker::new(
            broker.clone(),
            hub_switch::Store::in_state_dir(&config.roles.state),
        ),
        facts,
        line.reach(),
    ));
    // The bulk lane: the offers a former run stored go on, and peers with a ticket may dial in. No order runs yet.
    let lane = orbit_agent::lane::Lane::new(
        &config.node,
        orbit_agent::lane::over(uplink.clone()),
        hub_key.clone(),
        std::path::Path::new(&config.roles.state),
    );
    {
        let (lane, roles) = (std::sync::Arc::clone(&lane), config.roles.clone());
        tokio::task::spawn_blocking(move || executor::bulk::resume(&lane, &roles))
            .await
            .context("resume the bulk offers")?;
    }
    lane.keep_swept();
    orbit_bulk::runtime().spawn(executor::bulk::serve(
        std::sync::Arc::clone(&lane),
        config.roles.clone(),
    ));
    // A seed download the last run cut off left its archive behind; no order runs yet.
    executor::instance::sweep_seed_archives(&config.roles.state);
    // Reconcile any interrupted owned CI runner containers by durable exact identity only.
    executor::scaleset::reconcile_on_startup(&config.roles);
    // The results journal: `ORBIT_AGENT_JOURNAL`, or `journal` in the agent's state folder.
    let journal_dir = std::path::PathBuf::from(
        std::env::var("ORBIT_AGENT_JOURNAL")
            .unwrap_or_else(|_| format!("{}/journal", config.roles.state)),
    );
    let route_requests = route_requests::RouteRequests::new(&config.roles);
    let route_requests = std::sync::Arc::new(route_requests);
    let ctx = executor::Context {
        started_at,
        node: config.node.clone(),
        session_key,
        agent_unit: config.agent_unit.clone(),
        nats_credentials: config.nats_credentials.clone(),
        broker: broker.clone(),
        journal_dir: journal_dir.clone(),
        model_forwarding: tokio::sync::watch::Sender::new(
            executor::roles::ai_forwarder::initially_enabled(&config.roles),
        ),
        model_access: std::sync::Arc::default(),
        task_insights: executor::task_insights(&config.roles.state),
        advisories: executor::advisories(&config.roles.state),
        roles: config.roles.clone(),
        link: Some(executor::Link::new(uplink.clone())),
        subject_prefix: config.subject_prefix.clone(),
        websocket_enabled,
        websocket_ready,
        schedule_runs_queued: runs_queued,
        logs,
        running: running.clone(),
        hibernation: config.hibernation.clone(),
        recent_use: std::sync::Arc::new(wake::idle::RecentUse::default()),
        route_requests: std::sync::Arc::clone(&route_requests),
        deferred_conn_servers,
        lan_peers_trigger,
        hub_key,
        hub_origin: config.hub_origin.clone(),
        lane: Some(lane),
        terminal,
    };
    let moving_running = running.clone();
    let moving_state = std::path::PathBuf::from(&ctx.roles.state);
    let journal = executor::journal::Journal::open(&journal_dir)
        .with_context(|| format!("open the results journal {}", journal_dir.display()))?;
    match journal.prune() {
        Ok(0) => {}
        Ok(n) => tracing::info!(results = n, "pruned old journal results"),
        Err(err) => tracing::warn!(%err, "journal prune failed"),
    }
    let ctx = std::sync::Arc::new(ctx);
    let conn_relay = std::sync::Arc::new(orbit_agent::conn_relay::Relay::new(
        observer::conn::Guests(ctx.roles.clone()),
        executor::roles::instances::WORKSPACE,
    )?);
    // On the message bus the relay follows the Hub another way, and begins anew there.
    let conn_events = {
        let (relay, client, uplink) = (conn_relay.clone(), client.clone(), uplink.clone());
        let (prefix, node) = (config.subject_prefix.clone(), config.node.clone());
        let connected = line.connection();
        tokio::spawn(async move {
            if let Some(client) = client {
                tokio::select! {
                    ended = relay.follow(client, &prefix, &node, connected) => return ended,
                    () = uplink.left_nats() => {}
                }
            }
            std::future::pending().await
        })
    };
    let egress_policy = tokio::spawn(egress_policy::follow(
        uplink.clone(),
        line.connection(),
        egress_policy::directory(&executor::roles::egress::user(&ctx.roles)),
    ));
    let model_forwarding = tokio::spawn(ai_forwarder::run(
        uplink.clone(),
        std::sync::Arc::clone(&ctx),
        line.connection(),
        std::sync::Arc::clone(&seal),
        direct,
    ));
    let calls = std::sync::Arc::new(executor::calls::Calls(
        std::sync::Arc::clone(&ctx),
        running.clone(),
        journal.clone(),
        std::sync::Arc::clone(&conn_relay),
    ));
    let site_metrics = tokio::spawn(site_metrics::run(ctx.roles.clone()));
    let database_metrics = tokio::spawn(database_metrics::run(
        uplink.clone(),
        ctx.roles.clone(),
        std::sync::Arc::clone(&seal),
    ));
    let route_looks = tokio::spawn(std::sync::Arc::clone(&route_requests).run(ctx.roles.clone()));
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
            std::sync::Arc::clone(&ctx),
            deferred_shutdown_rx,
        ));
    // A visit to a sleeping Instance reaches the agent through its Caddy; the agent wakes the Instance itself.
    let wake = tokio::spawn(wake::run(
        std::sync::Arc::clone(&ctx),
        config.hibernation.clone(),
    ));
    let github_socket =
        github_credentials::bind(&ctx.roles.prefix).context("bind the GitHub credential socket")?;
    let github = tokio::spawn(github_credentials::run(
        github_socket,
        std::sync::Arc::clone(&ctx),
        std::sync::Arc::clone(&seal),
    ));
    let shutdown_roles = ctx.roles.clone();
    let dialed = config.nats_url.clone();
    let ways = std::sync::Arc::new(ways::Ways {
        broker: broker.clone(),
        leaving: tokio::sync::watch::Sender::new(line.on_bus()),
        line,
        terminal: terminal_link,
        bus: executor::bus::Bus {
            uplink,
            prefix: config.subject_prefix.clone(),
            node: config.node.clone(),
            journal,
            changed,
            running,
            seal,
        },
        config,
        ctx,
        calls,
    });
    let nats_orders = {
        let ways = std::sync::Arc::clone(&ways);
        tokio::spawn(async move {
            ways.serve_nats(client.map(|client| (client, dialed)))
                .await?;
            // The agent is done with NATS, and goes on.
            std::future::pending::<anyhow::Result<()>>().await
        })
    };
    // Dropped with the agent's end, it serves nothing on the bus any more.
    let on_bus = async {
        let Some(bus) = &bus else {
            return std::future::pending().await;
        };
        let (client, _served) = ways.move_to_bus(bus).await;
        conn_relay.follow_bus(client, &ways.bus.node).await?;
        Err(anyhow::anyhow!("the Conn relay over the message bus ended"))
    };

    let moved = async {
        let Some(mover) = mover else {
            return std::future::pending().await;
        };
        let settled = || {
            let switching = moving_switch.load().map(|held| {
                held.as_ref()
                    .is_some_and(orbit_proto::hub_switch::HubSwitchState::is_active)
            });
            observer::install_settled(&moving_state) && matches!(switching, Ok(false))
        };
        let idle = || async {
            while !settled() || !moving_running.is_idle() {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        let store = |id: &str| orbit_agent::identity::store(&id_path, id);
        orbit_agent::identity::move_to_identity(&mover, idle, store).await?;
        // The Hub sends nothing new. What the agent does by itself ends first.
        moving_running.close(CLOSE_WAIT).await;
        Ok(())
    };
    let result = tokio::select! {
        // It starts again as its identity (systemd restarts it), with every connection, proof and certificate anew.
        res = moved => res,
        res = nats_orders => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = on_bus => res,
        res = conn_events => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = egress_policy => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = model_forwarding => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = wake => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = github => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = reports => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = host_reports => res.map_err(anyhow::Error::from).and_then(|res| res),
        res = hub_switch_watch => res.map_err(anyhow::Error::from).and_then(|res| res),
        _ = &mut shutdown => Ok(()),
    };
    let _ = deferred_shutdown_tx.send(true);
    deferred_conn_server_sweep.abort();
    let _ = deferred_conn_server_sweep.await;
    lan_shutdown.cancel();
    let _ = lan_peers.await;
    host_conn_server_registration.abort();
    let _ = host_conn_server_registration.await;
    process_states.abort();
    let _ = process_states.await;
    process_states::withdraw(&shutdown_roles);
    site_metrics.abort();
    let _ = site_metrics.await;
    site_metrics::withdraw(&shutdown_roles);
    route_looks.abort();
    let _ = route_looks.await;
    route_requests.withdraw();
    database_metrics.abort();
    let _ = database_metrics.await;
    database_metrics::withdraw(&shutdown_roles);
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
    use std::os::unix::fs::PermissionsExt;
    use std::{fs, future::ready, io};

    use async_nats::{ConnectError, ConnectErrorKind};
    use orbit_proto::firewall::PolicyMode;
    use tokio::time::Instant;

    use super::*;
    use crate::executor::firewall::tests::TestKernel;

    #[tokio::test(start_paused = true)]
    async fn initial_nats_retries_transient_errors_until_connected() {
        let mut results = [
            Err(io::Error::from(io::ErrorKind::ConnectionRefused).into()),
            Err(io::Error::from(io::ErrorKind::TimedOut).into()),
            Err(ConnectErrorKind::TimedOut.into()),
            Ok(()),
        ]
        .into_iter();
        let start = Instant::now();
        initial_nats_connect(
            || ready(results.next().unwrap()),
            Duration::from_millis(20),
            Duration::from_millis(1),
        )
        .await
        .unwrap();
        assert_eq!(start.elapsed(), Duration::from_millis(7));
    }

    #[tokio::test(start_paused = true)]
    async fn initial_nats_rejects_permanent_errors_immediately() {
        for error in [
            ConnectError::from(io::Error::other("TLS handshake failed")),
            ConnectErrorKind::Authentication.into(),
            ConnectErrorKind::AuthorizationViolation.into(),
        ] {
            let kind = error.kind();
            let mut once = Some(error);
            let err = initial_nats_connect(
                || ready(Err::<(), _>(once.take().unwrap())),
                Duration::from_millis(20),
                Duration::from_millis(1),
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), kind);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn initial_nats_returns_last_error_at_deadline() {
        let start = Instant::now();
        let mut attempts = 0;
        let err = initial_nats_connect(
            || {
                attempts += 1;
                let err = io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("attempt {attempts}"),
                );
                ready(Err::<(), _>(err.into()))
            },
            Duration::from_millis(5),
            Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        assert_eq!(attempts, 3);
        assert!(err.to_string().contains("attempt 3"));
        assert_eq!(start.elapsed(), Duration::from_millis(5));
    }

    #[tokio::test(start_paused = true)]
    async fn initial_nats_deadline_bounds_a_stalled_attempt() {
        let start = Instant::now();
        let budget = Duration::from_millis(5);
        let err =
            initial_nats_connect::<(), _>(std::future::pending, budget, Duration::from_millis(1))
                .await
                .unwrap_err();
        assert_eq!(err.kind(), ConnectErrorKind::TimedOut);
        assert_eq!(start.elapsed(), budget);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_nats_can_be_cancelled_during_backoff() {
        let mut attempts = 0;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(1)) => (),
            _ = initial_nats_connect(|| {
                attempts += 1;
                ready(Err::<(), _>(ConnectErrorKind::TimedOut.into()))
            }, Duration::from_millis(20), Duration::from_millis(5)) => panic!("unexpected completion"),
        }
        assert_eq!(attempts, 1);
    }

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

    /// The identity can be in `agent.env`, where an enrollment puts it, or in the state folder, where the agent does. The agent
    /// is its node's name only with neither, and nobody with two that differ.
    #[test]
    fn the_agent_is_its_identity_wherever_that_is_and_starts_with_no_two() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("node_id");
        let (one, two) = (
            "7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11",
            "0a4c1b5e-93f0-4a07-8d43-5c4f7a1b2c3d",
        );
        let is = |given: Option<&str>| {
            let wire = identify("n1", given, &path);
            wire.map(|wire| (wire.token, wire.named))
        };
        assert_eq!(is(None).unwrap(), ("n1".into(), true));
        assert_eq!(is(Some(one)).unwrap(), (one.into(), false));
        assert!(is(Some("n1")).is_err());

        orbit_agent::identity::store(&path, one).unwrap();
        assert_eq!(is(None).unwrap(), (one.into(), false));
        assert_eq!(is(Some(one)).unwrap(), (one.into(), false));
        let error = is(Some(two)).unwrap_err().to_string();
        assert!(error.contains("different node identities"), "{error}");
        fs::write(&path, "n1").unwrap();
        assert!(is(None).is_err());

        // From the variables of `agent.env`.
        let config = |id: &'static str| {
            Config::from_env_with(move |name| match name {
                "ORBIT_NODE" => Some("n1".into()),
                "ORBIT_NATS_CREDENTIALS" => Some("/etc/orbit/nats.nkey".into()),
                "ORBIT_NAME_PREFIX" => Some("orbit-identity-test".into()),
                "ORBIT_NODE_ID" => Some(id.into()),
                _ => None,
            })
            .unwrap()
        };
        let enrolled = config(one);
        assert_eq!((&*enrolled.node, enrolled.named), (one, false));
        assert_eq!(enrolled.name, "n1");
        let named = config("");
        assert_eq!((&*named.node, named.named), ("n1", true));
    }

    #[test]
    fn a_node_starts_without_a_pinned_hub_key_but_not_with_a_malformed_one() {
        let config = |key: Option<&'static str>| {
            Config::from_env_with(move |name| match name {
                "ORBIT_NODE" => Some("n1".into()),
                "ORBIT_NATS_CREDENTIALS" => Some("/etc/orbit/nats.nkey".into()),
                "ORBIT_HUB_PUBLIC_KEY" => key.map(str::to_owned),
                _ => None,
            })
            .map(|config| config.hub_public_key)
        };
        for unpinned in [None, Some(""), Some(" ")] {
            assert_eq!(config(unpinned).unwrap(), None);
        }
        let key = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert_eq!(config(Some(key)).unwrap(), Some([0; 32]));
        let error = config(Some("short")).unwrap_err().to_string();
        assert!(error.starts_with("ORBIT_HUB_PUBLIC_KEY must be"), "{error}");
    }

    #[tokio::test]
    async fn a_failed_firewall_restore_prevents_nats_connection() {
        let roles = executor::roles::tests::settings("orbit");
        let err = boot_connect(
            &roles,
            |_| Err("firewall.apply_failed".into()),
            || async { panic!("NATS must wait for the firewall table") as anyhow::Result<()> },
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), "restore host firewall");
    }

    #[tokio::test]
    async fn firewall_restore_runs_before_nats_and_enforces_deny_when_nats_connect_fails() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let nkey_path = dir.path().join("nats.nkey");
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        fs::write(&nkey_path, format!("{seed}\n")).unwrap();
        fs::set_permissions(&nkey_path, fs::Permissions::from_mode(0o600)).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = listener.local_addr().unwrap().port();
        drop(listener);

        let config = Config {
            hibernation: wake::idle::Settings::default(),
            hub_public_key: None,
            hub_origin: Default::default(),
            nats_url: format!("nats://127.0.0.1:{closed_port}"),
            nats_credentials: nkey_path,
            name: "n1".into(),
            node: "n1".into(),
            named: true,
            subject_prefix: DEFAULT_SUBJECT_PREFIX.into(),
            agent_unit: DEFAULT_AGENT_UNIT.into(),
            roles: executor::roles::Settings {
                firewall_ports: None,
                agent_nats_port: std::num::NonZeroU16::new(closed_port).unwrap(),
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
                broker: None,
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

        let (connection, _connected) = tokio::sync::watch::channel((0, false));
        let result = boot_connect(
            &config.roles,
            |roles| kernel.restore(roles, || Err(std::io::Error::other("ufw status failed"))),
            || {
                kernel.assert_deny();
                let terminal = executor::terminal::tests::Machine::new().terminal();
                let terminal = ways::TerminalLink::new(terminal);
                let limit = Duration::from_millis(20);
                connect_nats(&config, &config.nats_url, connection, terminal, limit)
            },
        )
        .await;

        assert!(result.is_err(), "NATS connect should fail on closed port");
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
