//! macOS `orbit-agent` runtime: LaunchDaemon lifecycle, WireGuard tunnel management,
//! local Unix-socket IPC for `Orbit.app`, and the agent's way to its Hub: the message bus, or NATS until that is reached
//! ([`ways`]). The process that holds the tunnel also moves from the one to the other, so no tunnel goes down for it.

mod ai_forwarder;
pub(crate) mod app_install;
pub(crate) mod app_permissions;
pub(crate) mod app_scan;
pub(crate) mod app_sign;
#[cfg(test)]
mod bus_tests;
mod calls;
mod clones;
pub mod config;
mod context;
pub(crate) mod devices;
pub mod host;
pub(crate) mod host_remote_control;
pub(crate) mod ios_delivery;
pub mod ipc;
pub mod lan_peers;
mod metrics;
mod orders;
pub(crate) mod policy_config;
mod providers;
pub(crate) use providers::template::provider_guest;
pub(super) mod proxy_job;
mod remote_control_terminal;
// Native macOS CI Scale Set runner (disabled by default; explicit opt-in via host config/env).
pub(crate) mod scaleset;
// The library's own tests of the relay, which the Terminal rests on, run with the agent's: CI's macOS job and the task
// check of a Mac run the `macos::` tests of this binary.
#[cfg(test)]
#[path = "../remote_control_terminal/mod.rs"]
#[allow(dead_code, unused_imports)]
mod shared_relay;
pub mod sync;
#[cfg(test)]
mod test_hub;
mod vmpal;
mod ways;
pub mod wireguard;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use orbit_agent::bus::HubOrigin;
use orbit_agent::lane::{HubKey, Lane, over};
use orbit_agent::transport::{Line, Start, Way};
use orbit_agent::{Notice, Uplink};
use orbit_agent_tools::agent_install::{self, Health, launchd, runtime};
use orbit_proto::state::{AgentState, NodeState, STATE_INTERVAL_SECS, Sequence};
use orbit_proto::{DEFAULT_SUBJECT_PREFIX, Heartbeat, InstallOutcome, InstallRecord, kv, managed};
use tokio::net::UnixListener;
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::credentials;

/// How often the agent publishes the private Conn routes its records trust and closes those whose clone is gone.
const CONN_ROUTE_INTERVAL_SECS: u64 = 30;
/// How long the running orders may take to end before the agent starts again as its node's identity.
const CLOSE_WAIT: Duration = Duration::from_secs(60);
/// How often active private Conn routes are rechecked against live tunnel evidence without waiting on VMPal.
const CONN_ROUTE_VALIDATE_INTERVAL_SECS: u64 = 10;

#[derive(Debug, Clone, Copy)]
enum RefreshRequest {
    /// Only asks the Hub. The host is not scanned.
    Policy,
    Observe(host::ScanMode),
    PolicyAndObserve(host::ScanMode),
}

/// Serves refresh requests one at a time, coalescing a burst into one policy sync and one scan.
///
/// A failed policy sync stays pending and runs again with backoff until one succeeds: the Hub sends one notice per
/// change, so nothing else would replace the stale record. The retry only fetches the policy, without a host scan.
async fn run_refresh<P, PF, O, OF>(
    mut requests: mpsc::UnboundedReceiver<RefreshRequest>,
    mut sync_policy: P,
    mut observe: O,
) where
    P: FnMut() -> PF,
    PF: Future<Output = Result<(), String>>,
    O: FnMut(host::ScanMode) -> OF,
    OF: Future<Output = ()>,
{
    let mut periodic = tokio::time::interval(sync::OUTDATED_CHECK_INTERVAL);
    periodic.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    periodic.tick().await;
    let mut retry_at: Option<tokio::time::Instant> = None;
    let mut retry_delay = sync::POLICY_RETRY_MIN;
    loop {
        let retry_due = async {
            match retry_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        let mut need_policy = false;
        let mut scan: Option<host::ScanMode> = None;
        let mut next = tokio::select! {
            Some(request) = requests.recv() => Some(request),
            // The policy too: a notice can be lost.
            _ = periodic.tick() => {
                Some(RefreshRequest::PolicyAndObserve(host::ScanMode::WithOutdated))
            }
            () = retry_due => {
                need_policy = true;
                requests.try_recv().ok()
            }
        };
        while let Some(request) = next {
            let mode = match request {
                RefreshRequest::Policy => None,
                RefreshRequest::Observe(mode) | RefreshRequest::PolicyAndObserve(mode) => {
                    Some(mode)
                }
            };
            need_policy |= !matches!(request, RefreshRequest::Observe(_));
            if scan != Some(host::ScanMode::WithOutdated) {
                scan = mode.or(scan);
            }
            next = requests.try_recv().ok();
        }
        if need_policy {
            match sync_policy().await {
                Ok(()) => {
                    retry_at = None;
                    retry_delay = sync::POLICY_RETRY_MIN;
                }
                Err(err) => {
                    tracing::debug!(%err, retry_in = ?retry_delay, "policy sync failed; keeping local policy cache");
                    retry_at = Some(tokio::time::Instant::now() + retry_delay);
                    retry_delay = (retry_delay * 2).min(sync::POLICY_RETRY_MAX);
                }
            }
        }
        if let Some(mode) = scan {
            observe(mode).await;
        }
    }
}

/// Asks for the Mac's managed policy whenever it may have changed, for as long as the agent runs. Over NATS the Hub's notice says
/// so; over the message bus also a connection that came back, since nobody keeps a notice.
async fn follow_policy(hub: Uplink, refresh: mpsc::UnboundedSender<RefreshRequest>) {
    loop {
        // One round goes one way. NATS may be away or stay open for a while when the agent leaves it, so the move ends the round.
        let over = hub.now();
        let hears = async {
            match over
                .changes(Notice::Managed, managed::changed_subject)
                .await
            {
                Ok(mut changes) => {
                    // Nobody told what changed before this.
                    let _ = refresh.send(RefreshRequest::Policy);
                    while changes.next().await.is_ok() {
                        let _ = refresh
                            .send(RefreshRequest::PolicyAndObserve(host::ScanMode::LocalOnly));
                    }
                }
                Err(err) => {
                    tracing::warn!(%err, "the managed policy's notices are not heard; retrying");
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        };
        tokio::select! {
            () = hears => {}
            () = hub.left_nats(), if !over.is_bus() => {}
        }
    }
}

/// Wants the whole state read: on every tick, when something here changed, and on each connection to the Hub.
async fn full_state_triggers(
    ctx: Arc<context::MacContext>,
    changed: Arc<Notify>,
    mut connection: watch::Receiver<(u64, bool)>,
    shutdown: CancellationToken,
    wanted: mpsc::Sender<()>,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(STATE_INTERVAL_SECS));
    // Mark the current connection state seen so an already-connected startup does not race the first tick.
    let _ = connection.borrow_and_update();
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => providers::on_state_tick(&ctx),
            _ = changed.notified() => {}
            () = orbit_agent::conn_relay::wait_for_connect(&mut connection) => {}
        }
        let _ = wanted.try_send(());
    }
}

/// Has the Hub take `report`, which proves the agent's health. Answers whether it did, the way that the agent goes by then: what NATS
/// stored for an agent that left it meanwhile proves nothing about the message bus, and the Hub has to hear it there.
async fn report_state(hub: &Uplink, state: &Path, agent: &AgentFacts, report: &NodeState) -> bool {
    let over = hub.now();
    match over.report_state(report).await {
        Ok(()) if over.is_bus() != hub.is_bus() => false,
        Ok(()) => {
            write_health(state, agent, report.observed_at);
            true
        }
        Err(err) => {
            tracing::warn!(%err, "the Hub did not confirm the node state");
            false
        }
    }
}

fn state_dir() -> String {
    std::env::var("ORBIT_STATE_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(default_state_dir)
}

pub fn default_state_dir() -> String {
    if host::is_root() {
        "/Library/Application Support/Orbit/agent".into()
    } else {
        std::env::var("HOME").map_or_else(
            |_| "/tmp/orbit-agent-state".into(),
            |h| format!("{h}/Library/Application Support/Orbit/agent"),
        )
    }
}

/// What every heartbeat carries about the agent Tool, read once at start: the version this agent
/// runs from (`/opt/orbit-agent/live/bin/orbit-agent`, or legacy
/// `/opt/orbit-agent/<version>/bin/orbit-agent`), its binary's SHA-256, canonical executable path,
/// and whether it is awaiting second-step fixed-path activation. An agent outside `/opt/orbit-agent`
/// reports none of these.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentFacts {
    pub runtime_version: Option<String>,
    pub sha256: Option<String>,
    pub exe: Option<PathBuf>,
    /// True only when running from a legacy `/opt/orbit-agent/<version>/bin/orbit-agent` folder
    /// during migration step 1 before the second same-SHA `tool.update` activates
    /// `/opt/orbit-agent/live/bin/orbit-agent`.
    pub awaiting_fixed_path: bool,
}

impl AgentFacts {
    /// The facts of the agent binary `exe` in the agent folder `root`.
    fn of(root: &Path, exe: &Path) -> Self {
        let Some(running) = runtime::inspect_running(root, exe) else {
            return Self::default();
        };
        let canonical_exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        let awaiting_fixed_path = !running.is_live();
        Self {
            runtime_version: Some(running.version().to_owned()),
            sha256: runtime::sha256_file(&canonical_exe).ok(),
            exe: Some(canonical_exe),
            awaiting_fixed_path,
        }
    }

    fn read() -> Self {
        match launchd::own_exe() {
            Ok(exe) => Self::of(Path::new(launchd::RUNTIME), &exe),
            Err(err) => {
                tracing::warn!(%err, "could not resolve the agent's own binary");
                Self::default()
            }
        }
    }

    fn agent_state(
        &self,
        state: &Path,
        started_at: DateTime<Utc>,
        seal_key: &str,
        hub_key: &HubKey,
        hub_origin: &HubOrigin,
    ) -> AgentState {
        let install = install_record(state);
        // Until the swap has settled, the services door can still be the previous version's, which reads other answers.
        let settled = install
            .as_ref()
            .is_none_or(|record| record.outcome != InstallOutcome::Swapping);
        AgentState {
            version: crate::VERSION.into(),
            started_at,
            runtime_version: self.runtime_version.clone(),
            sha256: self.sha256.clone(),
            install,
            seal_key: seal_key.to_owned(),
            ai_router_direct_ready: settled && ai_forwarder::direct_ready(),
            hub_public_key: hub_key.text(),
            hub_url: hub_origin.get(),
        }
    }

    fn heartbeat(
        &self,
        node: &str,
        state: &Path,
        started_at: DateTime<Utc>,
        seal_key: &str,
        hub_key: &HubKey,
    ) -> Heartbeat {
        // The Hub's origin is in the state report alone.
        let no_origin = HubOrigin::default();
        let agent = self.agent_state(state, started_at, seal_key, hub_key, &no_origin);
        Heartbeat {
            node: node.to_owned(),
            version: agent.version,
            started_at: agent.started_at,
            sent_at: Utc::now(),
            runtime_version: agent.runtime_version,
            sha256: agent.sha256,
            install: agent.install,
            seal_key: agent.seal_key,
            ai_router_direct_ready: agent.ai_router_direct_ready,
            hub_public_key: agent.hub_public_key,
        }
    }
}

/// The agent swap's last record in the state folder.
fn install_record(state: &Path) -> Option<InstallRecord> {
    serde_json::from_slice(&std::fs::read(agent_install::record_path(state)).ok()?).ok()
}

/// Writes the health file the agent swap waits for, after a state that the Hub took ([`report_state`]), and after nothing else.
fn write_health(state: &Path, agent: &AgentFacts, sent_at: DateTime<Utc>) {
    let health = Health {
        pid: std::process::id(),
        runtime_version: agent.runtime_version.clone(),
        sent_at,
        sha256: agent.sha256.clone(),
        exe: agent.exe.clone(),
    };
    if let Err(err) = agent_install::write_json(&agent_install::health_path(state), &health) {
        tracing::warn!(%err, "health file write failed");
    }
}

pub fn default_ipc_socket() -> PathBuf {
    if host::is_root() {
        PathBuf::from("/var/run/orbit-agent.sock")
    } else {
        PathBuf::from("/tmp/orbit-agent.sock")
    }
}

pub fn main() -> anyhow::Result<std::process::ExitCode> {
    crate::init_service_tracing();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run())?;
    Ok(std::process::ExitCode::SUCCESS)
}

async fn run() -> anyhow::Result<()> {
    // Install one process-wide SIGTERM/SIGINT watcher at the very start of startup so a signal
    // arriving during restore, enrollment, or NATS connect is never missed.
    let shutdown = install_shutdown_token();

    let state_dir = state_dir();
    let socket_path = std::env::var("ORBIT_IPC_SOCKET")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_ipc_socket);

    let mut saved = config::load(&state_dir)?;
    if let Ok(id) = std::env::var(orbit_proto::identity::NODE_ID_VAR)
        && !id.is_empty()
    {
        let held = saved.node_id.as_deref();
        orbit_agent::identity::resolve(
            "",
            &[
                (orbit_proto::identity::NODE_ID_VAR, Some(&id)),
                ("config.json", held),
            ],
        )?;
        saved.node_id = Some(id);
    }
    if let Ok(n) = std::env::var("ORBIT_NODE")
        && !n.is_empty()
    {
        saved.node = Some(n);
    }
    if let Ok(u) = std::env::var("ORBIT_NATS_URL")
        && !u.is_empty()
    {
        saved.nats_url = Some(u);
    }
    if let Ok(p) = std::env::var("ORBIT_SUBJECT_PREFIX")
        && !p.is_empty()
    {
        saved.subject_prefix = Some(p);
    }
    if let Ok(u) = std::env::var("ORBIT_PRIMARY_USER")
        && !u.is_empty()
    {
        saved.primary_user = Some(u);
    }

    let started_at: DateTime<Utc> = Utc::now();
    let wg = wireguard::WireGuardManager::new(&state_dir);
    run_daemon(
        state_dir,
        socket_path,
        saved,
        started_at,
        wg,
        host::is_root(),
        shutdown,
    )
    .await
}

async fn run_daemon(
    state_dir: String,
    socket_path: PathBuf,
    saved: config::SavedConfig,
    started_at: DateTime<Utc>,
    wg: wireguard::WireGuardManager,
    restore_tunnel: bool,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    // Bind and lock the single-instance IPC socket BEFORE restoring WireGuard so a second
    // accidental daemon never wipes the running daemon's DNS keys before failing on the lock.
    let (listener, _ipc_lock) = ipc::bind(&socket_path)?.into_parts();

    // Restore in the background so status and every other request answer while it resolves and sets up.
    // The restore is captured before serving, so a disconnect or connect it receives wins over it.
    let restore = (restore_tunnel && !shutdown.is_cancelled())
        .then(|| wg.begin_restore())
        .flatten()
        .map(|pending| tokio::task::spawn_blocking(move || pending.run()));

    let outcome = if shutdown.is_cancelled() {
        Ok(())
    } else {
        serve(state_dir, listener, saved, started_at, wg.clone(), shutdown).await
    };
    // Every way out takes the tunnel down while `_ipc_lock` is still held, so no route or DNS key
    // outlives the daemon and no second instance races teardown. A restore still pending is cancelled
    // and awaited first, so it cannot bring a tunnel up after teardown. The active network stays
    // recorded and comes back on the next start.
    wg.cancel_pending();
    if let Some(restore) = restore {
        let _ = restore.await;
    }
    let _ = tokio::task::spawn_blocking(move || wg.shutdown()).await;
    outcome
}

/// Registers SIGTERM (sent by launchd) and SIGINT synchronously and cancels the returned token
/// when either signal arrives.
fn install_shutdown_token() -> CancellationToken {
    let token = CancellationToken::new();
    let sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
    let sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt());
    let cancel = token.clone();
    tokio::spawn(async move {
        match (sigterm, sigint) {
            (Ok(mut term), Ok(mut int)) => {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                }
            }
            (Ok(mut term), Err(err)) => {
                tracing::warn!(%err, "could not watch SIGINT");
                let _ = term.recv().await;
            }
            (Err(err), Ok(mut int)) => {
                tracing::warn!(%err, "could not watch SIGTERM");
                let _ = int.recv().await;
            }
            (Err(term_err), Err(int_err)) => {
                tracing::warn!(%term_err, %int_err, "could not watch SIGTERM or SIGINT");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
        host::cancel_running_commands();
        cancel.cancel();
    });
    token
}

/// Who hears of the agent's connection to its Hub: the one that brings its orders, and no other.
struct BusEvents {
    terminal: Arc<remote_control_terminal::Terminal>,
    connected: Arc<AtomicBool>,
    connection: watch::Sender<(u64, bool)>,
    sync: Arc<sync::MacSync>,
    refresh: mpsc::UnboundedSender<RefreshRequest>,
    /// Whether the agent is on the message bus. What NATS says counts no more then. Held while an event of NATS is told, so that none
    /// that began before the move ends after it.
    on_bus: Mutex<bool>,
}

impl BusEvents {
    fn on(&self, event: &async_nats::Event) {
        let on_bus = self.bus_lock();
        if *on_bus {
            return;
        }
        match event {
            async_nats::Event::Connected => self.heard(true),
            async_nats::Event::Disconnected | async_nats::Event::Closed => self.heard(false),
            // The connection stands, and a message on it was dropped, which may have ended somebody's access. Whoever follows the
            // connection reads anew, as after a new one. Nobody else has lost anything.
            async_nats::Event::SlowConsumer(_) => {
                orbit_ai_forwarder::track_connection(&self.connection, event);
            }
            _ => {}
        }
    }

    fn bus_lock(&self) -> std::sync::MutexGuard<'_, bool> {
        self.on_bus
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn on_bus(&self) -> bool {
        *self.bus_lock()
    }

    /// The way over the message bus that `client` has for `node`. From now on that connection alone is heard of. As with any new one,
    /// the Terminal admits nobody new until its next order, and its open streams stay.
    fn bus(self: &Arc<Self>, client: &orbit_bus_client::Client, node: &str) -> Way {
        let mut on_bus = self.bus_lock();
        *on_bus = true;
        self.terminal.bus_disconnected();
        drop(on_bus);
        let events = Arc::clone(self);
        Way::bus(client, node, move |connected| events.heard(connected))
    }

    /// The connection came or went, whichever way to the Hub it is ([`orbit_ai_forwarder::bus_connection`]).
    fn heard(&self, connected: bool) {
        // First: whoever hears of the new connection finds the Terminal closed and without a digest.
        if connected {
            self.terminal.bus_connected();
        } else {
            self.terminal.bus_disconnected();
        }
        self.connected.store(connected, Ordering::Relaxed);
        orbit_agent::conn_relay::set_connected(&self.connection, connected);
        self.sync.notify_ui();
        if connected {
            // The model bridge may have come up while the Hub was away.
            ai_forwarder::wake();
            let _ = self.refresh.send(RefreshRequest::PolicyAndObserve(
                host::ScanMode::WithOutdated,
            ));
        }
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn serve(
    state_dir: String,
    listener: UnixListener,
    saved: config::SavedConfig,
    started_at: DateTime<Utc>,
    wg: wireguard::WireGuardManager,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    // Cached peers can restore connectivity before enrollment, runner recovery or the Hub.
    let network_changed = Arc::new(Notify::new());
    // Event-driven Cluster LAN WireGuard peer selection and immediate IPv4 presence reporting via
    // `SCDynamicStore` (no periodic loops).
    let (net_tx, net_rx) = mpsc::channel::<()>(1);
    let _lan_peers_loop = AbortOnDrop(tokio::spawn(wg.clone().run_lan_controller(
        net_rx,
        Arc::clone(&network_changed),
        shutdown.clone(),
    )));

    let _net_monitor = match lan_peers::NetworkMonitor::start(net_tx) {
        Ok(monitor) => Some(monitor),
        Err(err) => {
            tracing::warn!(%err, "could not subscribe to SCDynamicStore IPv4 events for WireGuard LAN peers");
            None
        }
    };

    // A swap a reboot cut off left its record at `Swapping`; settle it before the first heartbeat reports it.
    let install_state = PathBuf::from(&state_dir);
    tokio::task::spawn_blocking(move || {
        agent_install::recover_interrupted(&launchd::node(&install_state));
    })
    .await
    .context("settle an interrupted agent install")?;
    let agent = AgentFacts::read();
    if agent.awaiting_fixed_path {
        tracing::info!(
            version = ?agent.runtime_version,
            exe = ?agent.exe,
            "running from legacy version path; deferring brew/host tool observation until fixed-path activation"
        );
    }
    let connected = Arc::new(AtomicBool::new(false));
    let hub = Arc::new(RwLock::new(None::<Uplink>));
    let changed = Arc::new(Notify::new());
    let sync = Arc::new(sync::MacSync::new(&state_dir));
    let initial =
        (saved.node.is_some() && config::nats_key_path(&state_dir).exists()).then(|| saved.clone());
    let (enroll_tx, mut enroll_rx) = watch::channel(initial);

    let ipc_state = Arc::new(ipc::IpcState {
        state_dir: state_dir.clone(),
        started_at,
        saved: Mutex::new(saved),
        connected: connected.clone(),
        hub: Arc::clone(&hub),
        changed: changed.clone(),
        sync: Arc::clone(&sync),
        remote_control: Default::default(),
        devices: Default::default(),
        activity: Mutex::new(Vec::new()),
        wireguard: wg.clone(),
        enroll_tx,
        awaiting_fixed_path: agent.awaiting_fixed_path,
    });
    let _ipc_task = AbortOnDrop(tokio::spawn({
        let s = ipc_state.clone();
        async move {
            if let Err(err) = ipc::serve_listener(listener, s).await {
                tracing::error!(%err, "local IPC stopped");
            }
        }
    }));

    // Start the local observer/policy refresher before connecting to the Hub so Orbit.app stays
    // populated from managed-cache.json even when the Mac boots offline. Skip host brew/tool
    // observation while running from a transient legacy version path awaiting fixed-path swap.
    let (refresh_tx, refresh_rx) = mpsc::unbounded_channel::<RefreshRequest>();
    if !agent.awaiting_fixed_path {
        let _ = refresh_tx.send(RefreshRequest::Observe(host::ScanMode::WithOutdated));
    }
    let _refresh_task = AbortOnDrop(tokio::spawn({
        let policy_sync = Arc::clone(&sync);
        let observe_sync = Arc::clone(&sync);
        let ipc_state = Arc::clone(&ipc_state);
        let hub = Arc::clone(&hub);
        let changed = Arc::clone(&changed);
        run_refresh(
            refresh_rx,
            move || {
                let sync = Arc::clone(&policy_sync);
                let hub = hub.read().ok().and_then(|g| g.clone());
                async move {
                    // Before the first connection there is nothing to ask; connecting requests a policy sync.
                    if let Some(hub) = hub {
                        sync.sync_policy_from_hub(&hub).await?;
                    }
                    Ok(())
                }
            },
            move |mode| {
                let sync = Arc::clone(&observe_sync);
                let ipc_state = Arc::clone(&ipc_state);
                let changed = Arc::clone(&changed);
                async move {
                    if ipc_state.awaiting_fixed_path {
                        return;
                    }
                    let primary_user = ipc_state
                        .saved
                        .lock()
                        .ok()
                        .and_then(|g| g.primary_user.clone());
                    if host::is_root() && primary_user.is_none() {
                        return;
                    }
                    if let Err(err) = tokio::task::spawn_blocking(move || {
                        sync.refresh_observed_blocking(primary_user.as_deref(), mode)
                    })
                    .await
                    .unwrap_or_else(|e| Err(format!("panic: {e}")))
                    {
                        tracing::warn!(%err, "macOS observed snapshot refresh failed");
                    }
                    changed.notify_one();
                }
            },
        )
    }));

    // Wait for enrollment over local IPC (or immediate if already enrolled on disk).
    let enrolled = loop {
        if let Some(cfg) = enroll_rx.borrow().clone()
            && cfg.node.is_some()
            && config::nats_key_path(&state_dir).exists()
        {
            break cfg;
        }
        tracing::info!("waiting for macOS enrollment over local IPC");
        tokio::select! {
            res = enroll_rx.changed() => {
                if res.is_err() {
                    return Ok(());
                }
            }
            () = shutdown.cancelled() => {
                tracing::info!("shutting down");
                return Ok(());
            }
        }
    };

    let hub_key = enrolled.pinned_hub_key();
    let hub_origin = enrolled.hub_origin();
    let name = enrolled.node.context("enrolled config missing node name")?;
    let wire =
        orbit_agent::identity::resolve(&name, &[("config.json", enrolled.node_id.as_deref())]);
    let wire = match wire {
        Ok(wire) => wire,
        Err(err) => {
            // The tunnel and Orbit.app go on. The agent is nobody to the Hub until the file is right.
            tracing::error!(%err, "the agent does not know which node it is; it stays away from the Hub");
            shutdown.cancelled().await;
            return Ok(());
        }
    };
    // Who the agent is to its Hub and to the other nodes. The Hub's orders for host services name the node by its name.
    let node = wire.token.clone();
    // None on a Mac that was given no NATS server. Nobody guesses one.
    let nats_url = enrolled.nats_url;
    let subject_prefix = enrolled
        .subject_prefix
        .unwrap_or_else(|| DEFAULT_SUBJECT_PREFIX.into());
    let primary_user = enrolled.primary_user;
    let remote_control = ipc_state
        .remote_control
        .get_or_init(|| {
            Arc::new(
                host_remote_control::Supervisor::new(
                    Path::new(&state_dir),
                    &name,
                    network_changed.clone(),
                )
                .with_sync(sync.clone()),
            )
        })
        .clone();
    let _host_link = AbortOnDrop(tokio::spawn({
        let supervisor = remote_control.clone();
        let dir = state_dir.clone();
        let user = primary_user.clone();
        async move {
            let env = orders::install_env(&dir, user.as_deref());
            let monitor = async {
                let mut tick = tokio::time::interval(Duration::from_secs(5));
                loop {
                    tick.tick().await;
                    let supervisor = supervisor.clone();
                    let env = env.clone();
                    if let Ok(Err(err)) =
                        tokio::task::spawn_blocking(move || supervisor.reconcile(&env, None)).await
                    {
                        tracing::warn!(%err, "could not supervise host Remote Control");
                    }
                }
            };
            tokio::select! {
                () = monitor => {}
                () = supervisor.serve(&env) => {}
            }
        }
    }));
    let devices = ipc_state
        .devices
        .get_or_init(|| {
            Arc::new(devices::Supervisor::new(
                Path::new(&state_dir),
                &name,
                Arc::clone(&sync),
                Arc::clone(&network_changed),
                // The full state lists the Tools an install changed.
                devices::LiveHost::new(
                    primary_user.clone(),
                    Arc::clone(&sync),
                    Arc::clone(&changed),
                    Arc::clone(&connected),
                    Arc::clone(&hub),
                ),
            ))
        })
        .clone();
    // The agent's fixed path comes first: a legacy path installs no Tools, and its swap would cut an install.
    let _devices =
        (!agent.awaiting_fixed_path).then(|| AbortOnDrop(tokio::spawn(devices.clone().run())));
    let scaleset_cfg =
        build_scaleset_config(&name, primary_user.clone(), enrolled.ci_scaleset.as_ref());
    let scaleset = Arc::new(scaleset::NativeRunner::new(
        Path::new(&state_dir),
        scaleset_cfg,
    ));
    if scaleset.should_recover_on_startup() {
        let recover_runner = Arc::clone(&scaleset);
        match tokio::task::spawn_blocking(move || recover_runner.recover_on_startup()).await {
            Ok(Ok(report)) => {
                let snapshot = scaleset.status();
                let quarantined = snapshot.quarantine_diagnostics();
                if quarantined.is_empty() {
                    tracing::info!(
                        ?report,
                        free_slots = snapshot.free_count(),
                        "completed native macOS CI Scale Set startup recovery"
                    );
                } else {
                    tracing::warn!(
                        ?report,
                        free_slots = snapshot.free_count(),
                        quarantined_slots = snapshot.quarantined_count(),
                        diagnostics = ?quarantined,
                        "native macOS CI Scale Set startup recovery left slot(s) quarantined; inspect remaining ci-runner processes or reboot and retry"
                    );
                }
            }
            Ok(Err(err)) => {
                tracing::error!(
                    %err,
                    "native macOS CI Scale Set startup recovery failed; slots remain fail-closed"
                );
            }
            Err(err) => {
                tracing::error!(
                    %err,
                    "native macOS CI Scale Set startup recovery task panicked"
                );
            }
        }
    }

    let seed_path = config::nats_key_path(&state_dir);
    let seed = zeroize::Zeroizing::new(credentials::nats_seed(&seed_path)?);
    let nats_key = nkeys::KeyPair::from_seed(&seed)
        .context("read the node's NATS key")?
        .public_key();
    let seal = Arc::new(credentials::seal_key(&credentials::seal_key_path(
        &state_dir,
    ))?);
    let seal_public = seal.public();

    let (connection_tx, connection) = watch::channel((0_u64, false));
    let terminal = remote_control_terminal::system(wg.clone(), Arc::clone(&network_changed));
    let events = Arc::new(BusEvents {
        terminal: Arc::clone(&terminal),
        connected: Arc::clone(&connected),
        connection: connection_tx.clone(),
        sync: Arc::clone(&sync),
        refresh: refresh_tx.clone(),
        on_bus: Mutex::new(false),
    });
    let nats = nats_url.map(|url| ways::Nats {
        url,
        node: node.clone(),
        seed: seed_path,
        events: Arc::clone(&events),
    });
    let bus = ways::start_bus(&wire, &seed, Path::new(&state_dir), &hub_origin, &hub_key);
    let control = ways::ControlTargets {
        nats: nats.as_ref().map(|nats| nats.url.clone()),
        hub: hub_origin.clone(),
        bus: bus.clone(),
        events: Arc::clone(&events),
    };
    let tunnel_admit = || {
        let (wg, control) = (wg.clone(), control.clone());
        vmpal::tunnel_admit(move || wg.interface(), move || control.now())
    };
    let _device_relay = (!agent.awaiting_fixed_path).then(|| {
        let tunnel = tunnel_admit();
        let relay = devices::Relay::new(devices.clone(), remote_control.clone());
        AbortOnDrop(tokio::spawn(relay.run(move |ip| tunnel.check(ip))))
    });
    let began = tokio::select! {
        began = ways::begin(nats.as_ref(), bus.as_deref()) => began?,
        () = shutdown.cancelled() => {
            tracing::info!("shutting down");
            return Ok(());
        }
    };
    let (line, client) = match began {
        Start::Bus(client) => (Line::new(events.bus(&client, &node)), None),
        Start::Nats(client) => {
            let connected_now =
                client.connection_state() == async_nats::connection::State::Connected;
            connected.store(connected_now, Ordering::Relaxed);
            orbit_agent::conn_relay::set_connected(&connection_tx, connected_now);
            let over = Uplink::over_nats(client.clone(), &subject_prefix, &node);
            (Line::new(Way::nats(over, connection)), Some(client))
        }
    };
    // The agent's one way to its Hub. Whatever asks, tells or hears something there takes this one, and goes along when the agent
    // moves to the message bus.
    let uplink = line.uplink();
    if let Ok(mut slot) = hub.write() {
        *slot = Some(uplink.clone());
    }
    sync.notify_ui();
    let _ = refresh_tx.send(RefreshRequest::PolicyAndObserve(
        host::ScanMode::WithOutdated,
    ));
    tracing::info!(node = %name, identity = %node, ?uplink, subjects = %subject_prefix, "macOS orbit-agent started");

    let _managed_watch = AbortOnDrop(tokio::spawn(follow_policy(
        uplink.clone(),
        refresh_tx.clone(),
    )));

    let node_removed = Arc::new(Notify::new());
    let links = Arc::new(vmpal::Links::new(
        vmpal::link_dir(Path::new(&state_dir), host::is_root()),
        tokio::runtime::Handle::current(),
        Arc::clone(&changed),
    ));
    let user = primary_user.clone();
    let routes = vmpal::Routes::with_admitter(tunnel_admit())
        .with_udp(Arc::clone(&links), move |id| {
            clones::clone_ownership(user.as_deref(), id)
        });
    let ctx = Arc::new(context::MacContext {
        node: name.clone(),
        wire: node.clone(),
        state_dir: state_dir.clone(),
        hub_key: hub_key.clone(),
        hub_origin,
        primary_user,
        started_at,
        sync: Arc::clone(&sync),
        runtime_version: agent.runtime_version.clone(),
        awaiting_fixed_path: agent.awaiting_fixed_path,
        links,
        routes: Arc::new(routes),
        remote_control,
        terminal,
        devices,
        scaleset: Arc::clone(&scaleset),
        wireguard: wg.clone(),
        lan_peers_trigger: wg.tunnel_up_notify(),
        lan_addresses: Box::new(lan_peers::current_lan_addresses),
        scans: context::HostScans::live(),
    });

    // Only NATS keeps the presence apart: the message bus knows who is connected.
    let _presence = client.clone().map(|client| {
        let heartbeat = {
            let (agent, node) = (agent.clone(), node.clone());
            let (seal_public, hub_key) = (seal_public.clone(), hub_key.clone());
            let state = PathBuf::from(&state_dir);
            move || agent.heartbeat(&node, &state, started_at, &seal_public, &hub_key)
        };
        AbortOnDrop(tokio::spawn(ways::keep_presence(
            client,
            kv::presence_subject(&subject_prefix, &node),
            heartbeat,
            uplink.clone(),
        )))
    });

    let (full_state_tx, full_state_rx) = mpsc::channel::<()>(1);
    let _full_state_triggers = AbortOnDrop(tokio::spawn(full_state_triggers(
        Arc::clone(&ctx),
        Arc::clone(&changed),
        line.reach(),
        shutdown.clone(),
        full_state_tx,
    )));
    let mut state_loop = tokio::spawn({
        let uplink = uplink.clone();
        let ctx_full = Arc::clone(&ctx);
        let ctx_net = Arc::clone(&ctx);
        let ctx_base = Arc::clone(&ctx);
        let network_changed = Arc::clone(&network_changed);
        let state_full = PathBuf::from(&state_dir);
        let state_base = PathBuf::from(&state_dir);
        let state_pub = PathBuf::from(&state_dir);
        let agent_full = agent.clone();
        let agent_base = agent.clone();
        let agent_pub = agent.clone();
        let seal_full = seal_public.clone();
        let seal_base = seal_public.clone();
        let shutdown = shutdown.clone();
        async move {
            lan_peers::StatePublisher {
                sequence: Sequence::default(),
                full_observe: move || {
                    let ctx_run = Arc::clone(&ctx_full);
                    let agent_run = agent_full.clone();
                    let state_run = state_full.clone();
                    let seal_run = seal_full.clone();
                    async move {
                        // A state sync follows a boot, a wake or a clone change; the bridge may be up by now.
                        ai_forwarder::wake();
                        tokio::task::spawn_blocking(move || {
                            let mut report = ctx_run.build_node_state();
                            report.agent = Some(agent_run.agent_state(
                                &state_run,
                                started_at,
                                &seal_run,
                                &ctx_run.hub_key,
                                &ctx_run.hub_origin,
                            ));
                            report
                        })
                        .await
                        .ok()
                    }
                },
                refresh_network: move |mut report: NodeState| {
                    ai_forwarder::wake();
                    let ctx_run = Arc::clone(&ctx_net);
                    async move {
                        let fallback = report.clone();
                        tokio::task::spawn_blocking(move || {
                            ctx_run.refresh_network_state(&mut report);
                            report
                        })
                        .await
                        .unwrap_or(fallback)
                    }
                },
                fast_baseline: move || {
                    let mut report = ctx_base.fast_baseline_node_state();
                    report.agent = Some(agent_base.agent_state(
                        &state_base,
                        started_at,
                        &seal_base,
                        &ctx_base.hub_key,
                        &ctx_base.hub_origin,
                    ));
                    report
                },
                publish: move |report: NodeState| {
                    let uplink = uplink.clone();
                    let state_pub = state_pub.clone();
                    let agent_pub = agent_pub.clone();
                    async move { report_state(&uplink, &state_pub, &agent_pub, &report).await }
                },
            }
            .run(full_state_rx, network_changed, shutdown)
            .await;
        }
    });

    // Conn sessions, turns and observations of the task clones, all through this host: the Hub never connects to a guest.
    let relay = Arc::new(calls::conn_relay(&ctx).context("build the Conn relay")?);
    // On the message bus the relay follows the Hub another way, and begins anew there.
    let _conn_events = client.clone().map(|client| {
        let (relay, uplink, connection) = (Arc::clone(&relay), uplink.clone(), line.connection());
        let (prefix, node) = (subject_prefix.clone(), node.clone());
        AbortOnDrop(tokio::spawn(async move {
            let follows = async {
                loop {
                    let (relay, client) = (Arc::clone(&relay), client.clone());
                    if let Err(err) = relay
                        .follow(client, &prefix, &node, connection.clone())
                        .await
                    {
                        tracing::warn!(%err, "Conn relay stopped; retrying");
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            };
            tokio::select! {
                () = follows => {}
                () = uplink.left_nats() => {}
            }
        }))
    });

    let journal = crate::journal::Journal::open(&context::journal_dir(&state_dir))
        .with_context(|| format!("open macOS order journal in {state_dir}"))?;
    match journal.prune() {
        Ok(0) => {}
        Ok(n) => tracing::info!(results = n, "pruned old journal results"),
        Err(err) => tracing::warn!(%err, "journal prune failed"),
    }
    let in_flight = orders::InFlight::default();
    // A Mac from before identities moves once nothing is under way here. It is on NATS alone.
    let moved = {
        let in_flight = in_flight.clone();
        let mover =
            client
                .clone()
                .filter(|_| wire.named)
                .map(|client| orbit_agent::identity::Mover {
                    client,
                    prefix: subject_prefix.clone(),
                    node: name,
                    nats_key,
                    hub_key: hub_key.clone(),
                });
        let (dir, saved) = (state_dir.clone(), Arc::clone(&ipc_state));
        async move {
            let Some(mover) = mover else {
                return std::future::pending().await;
            };
            let settled = || {
                let record = install_record(Path::new(&dir));
                record.is_none_or(|record| record.outcome != InstallOutcome::Swapping)
            };
            let idle = || async {
                while !settled() || !in_flight.is_idle() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            };
            let store = |id: &str| {
                config::save_node_id(&dir, id)?;
                saved.moved(id);
                Ok(())
            };
            orbit_agent::identity::move_to_identity(&mover, idle, store).await?;
            in_flight.close(CLOSE_WAIT).await;
            anyhow::Ok(())
        }
    };
    tokio::pin!(moved);

    // This Mac's end of the bulk lane. It only dials the Hub's artifact store, so it opens no port.
    let lane = Lane::new(&node, over(uplink.clone()), hub_key, Path::new(&state_dir));
    lane.keep_swept();
    let calls = Arc::new(calls::MacRpcHandler::new(
        Arc::clone(&ctx),
        Arc::clone(&relay),
        journal.clone(),
        in_flight.clone(),
    ));
    let ways = Arc::new(ways::Ways {
        nats,
        leaving: watch::Sender::new(line.on_bus()),
        events,
        handler: orders::MacOrderHandler {
            uplink: uplink.clone(),
            prefix: subject_prefix.clone(),
            lane,
            ctx: Arc::clone(&ctx),
            changed: Arc::clone(&changed),
            shutdown: Arc::clone(&node_removed),
            in_flight,
        },
        calls,
        journal,
        seal: Arc::clone(&seal),
        line: line.clone(),
    });
    let on_nats = client.map(|client| {
        let answers = ways.answer_nats(&client);
        (client, answers)
    });
    let (recovered, recovering) = watch::channel(false);
    // Dropped with the agent's end, it serves nothing on the bus any more.
    let _on_bus = bus.map(|bus| {
        let ways = Arc::clone(&ways);
        AbortOnDrop(tokio::spawn(async move {
            let (client, _served) = ways.move_to_bus(&bus, recovering).await;
            let node = &ways.handler.ctx.wire;
            loop {
                if let Err(err) = Arc::clone(&relay).follow_bus(client.clone(), node).await {
                    tracing::warn!(%err, "Conn relay over the message bus stopped; retrying");
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }))
    });

    if !shutdown.is_cancelled() {
        clones::reconcile_task_orphans(&ctx, &uplink, &shutdown).await;
    }
    // Recover clone identities and addresses before opening the bridge or taking new orders.
    let credentials = orbit_ai_forwarder::CredentialClient::over(uplink.clone());
    if !shutdown.is_cancelled() {
        clones::restore_ai_clones(&ctx, &shutdown, credentials).await;
    }
    // A converge never outlives its process: its work and verify clones go before any order runs.
    if !shutdown.is_cancelled() {
        clones::sweep_converge_orphans(&ctx, &shutdown).await;
    }
    if shutdown.is_cancelled() {
        state_loop.abort();
        return Ok(());
    }
    let user = ctx.primary_user.clone();
    let _ai_forwarder = AbortOnDrop(tokio::spawn(ai_forwarder::run(ai_forwarder::Settings {
        state: PathBuf::from(&state_dir),
        address: Arc::new(move |id| clones::clone_address(user.as_deref(), id)),
        seed,
        seal,
        changed: Arc::clone(&changed),
        hub: uplink,
        connection: line.connection(),
        node,
        subject_prefix,
    })));

    // The private Conn routes and state link listeners of the clones that outlive this process; each route opens once
    // its guest and tunnel are up.
    let _conn_routes = AbortOnDrop(tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move {
            let mut tick = tokio::time::interval(Duration::from_secs(CONN_ROUTE_INTERVAL_SECS));
            loop {
                tick.tick().await;
                clones::reconcile_conn_routes(&ctx).await;
            }
        }
    }));

    // Independent of VMPal operations and inventory: closes active private routes if tunnel evidence is lost.
    let _conn_route_validate = AbortOnDrop(tokio::spawn({
        let ctx = Arc::clone(&ctx);
        async move {
            let mut tick =
                tokio::time::interval(Duration::from_secs(CONN_ROUTE_VALIDATE_INTERVAL_SECS));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                clones::revalidate_conn_routes(&ctx).await;
            }
        }
    }));

    // The Mac's own Conn Server (the primary user's launchd job), when installed, is registered with Hub at start and
    // renewed before its session ends. Hub's certificate chains to the Fleet Root CA in the system trust store.
    let _host_conn_server_registration = AbortOnDrop(tokio::spawn({
        use orbit_agent::conn_guest::register;
        let wg = wg.clone();
        register::run(register::Daemon {
            state_path: register::state_path(Path::new(&state_dir)),
            host: register::MacConnServers {
                host: orbit_agent::conn_guest::host::LiveHost {
                    user: ctx.primary_user.clone(),
                },
                holds_address: host::holds_address,
            },
            fleet_root_ca: None,
            wireguard_ip: Box::new(move || context::wireguard_ip(&wg)),
        })
    }));

    // Every clone of a former run is settled: orders may come, over either way.
    recovered.send_replace(true);
    let _nats_orders = AbortOnDrop(tokio::spawn(async move { ways.serve_nats(on_nats).await }));

    let ended = tokio::select! {
        // It starts again as its identity (launchd restarts it), with every connection, proof and certificate anew.
        moved = &mut moved => moved,
        _ = &mut state_loop => Ok(()),
        _ = node_removed.notified() => {
            tracing::info!("node removed; shutting down");
            Ok(())
        }
        () = shutdown.cancelled() => {
            tracing::info!("shutting down");
            Ok(())
        }
    };
    state_loop.abort();
    ended
}

/// Builds the disabled-by-default [`scaleset::NativeRunnerConfig`] from persisted `config.json`
/// and optional `ORBIT_MACOS_NATIVE_SCALESET=1` opt-in environment variable.
fn build_scaleset_config(
    node: &str,
    primary_user: Option<String>,
    saved: Option<&config::NativeScalesetConfig>,
) -> scaleset::NativeRunnerConfig {
    let mut cfg = scaleset::NativeRunnerConfig {
        node: Some(node.to_owned()),
        primary_user,
        ..scaleset::NativeRunnerConfig::default()
    };
    if std::env::var(scaleset::ENV_MACOS_NATIVE_SCALESET)
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
    {
        cfg.execution = scaleset::NativeExecution::Enabled;
        cfg.trust = scaleset::HostTrust::Trusted;
    }
    if let Some(opt_in) = saved {
        if opt_in.enabled {
            cfg.execution = scaleset::NativeExecution::Enabled;
        }
        if opt_in.trusted_host {
            cfg.trust = scaleset::HostTrust::Trusted;
        }
        if let Some(path) = opt_in
            .runner_entrypoint
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            cfg.runner_entrypoint = PathBuf::from(path);
        }
        if let Some(path) = opt_in
            .runner_source_dir
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            cfg.runner_source_dir = PathBuf::from(path);
        }
        if let Some(path) = opt_in.jobs_root.as_deref().filter(|s| !s.is_empty()) {
            cfg.jobs_root = PathBuf::from(path);
        }
    }
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Who hears of the connection of an agent that works over NATS. Nobody reads what they are told.
    pub(super) fn events() -> Arc<BusEvents> {
        Arc::new(BusEvents {
            terminal: remote_control_terminal::tests::unused(),
            connected: Arc::default(),
            connection: watch::channel((0, false)).0,
            sync: Arc::clone(&context::tests::ctx().sync),
            refresh: mpsc::unbounded_channel().0,
            on_bus: Mutex::new(false),
        })
    }

    #[test]
    fn parses_brew_tools_and_services() {
        let installed = r#"{
            "formulae": [
                {"name": "git", "installed": [{"version": "2.48.1", "installed_on_request": true}], "versions": {"stable": "2.49.0"}},
                {"name": "libdep", "installed": [{"version": "1.0.0", "installed_on_request": false}], "versions": {"stable": "1.0.0"}}
            ],
            "casks": [{"token": "ghostty", "installed": "1.1.2", "version": "1.1.3"}]
        }"#;
        let outdated = r#"{
            "formulae": [{"name": "git", "current_version": "2.49.0"}],
            "casks": [{"name": "ghostty", "current_version": "1.1.3"}]
        }"#;
        let items = host::parse_brew_tools(installed, outdated).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "ghostty");
        assert!(items[0].needs_quit);
        let map = host::tools_for_node_state(&items);
        assert_eq!(map["brew"]["git"], "2.48.1");
        assert!(!map["brew"].contains_key("libdep"));
        assert_eq!(map["brew-cask"]["ghostty"], "1.1.2");

        let services = host::parse_brew_services(
            "Name Status User File\npostgresql@17 started nckrtl /tmp/p\ncaddy none\n",
        );
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].status, "running");
        assert_eq!(services[1].status, "stopped");
    }

    #[test]
    fn parses_mas_tools_and_skips_zero_ids() {
        let list = "\
1091189122  Bear                  (3.0.6)
 803453959  Slack                 (4.53.292)
         0  Treadmill             (1.0)
1663047912  Screens 5             (5.10.5)
 497799835  Xcode                 (27.2)
";
        let outdated = "\
1091189122  Bear       (3.0.6    -> 3.0.7)
1663047912  Screens 5  (5.10.5   -> 5.10.8)
";
        let items = host::parse_mas_tools(list, outdated);
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].name, "Bear");
        assert_eq!(items[0].package.as_deref(), Some("1091189122"));
        assert_eq!(items[0].current, "3.0.6");
        assert_eq!(items[0].latest, "3.0.7");
        assert!(items[0].outdated);
        assert!(items[0].needs_quit);

        assert_eq!(items[1].name, "Screens 5");
        assert_eq!(items[1].package.as_deref(), Some("1663047912"));
        assert!(items[1].outdated);

        assert_eq!(items[2].name, "Slack");
        assert!(!items[2].outdated);
        assert!(!items[2].needs_quit);

        let map = host::tools_for_node_state(&items);
        assert_eq!(map["mas"]["1091189122"], "3.0.6");
        assert_eq!(map["mas"]["1663047912"], "5.10.5");
        assert!(!map["mas"].contains_key("0"));
        assert!(!host::valid_mas_id("0"));
        assert!(!host::valid_mas_id("abc"));
        assert!(host::valid_mas_id("1663047912"));
    }

    #[test]
    fn dispatches_macos_orders_and_validates_power_actions() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        let wg = wireguard::WireGuardManager::new("/tmp/orbit-mac-unused");
        let lan_peers_trigger = wg.tunnel_up_notify();
        let ctx = context::MacContext {
            node: "nick".into(),
            wire: "nick".into(),
            state_dir: "/tmp/orbit-mac-unused".into(),
            hub_key: HubKey::default(),
            hub_origin: HubOrigin::default(),
            primary_user: None,
            started_at: Utc::now(),
            sync: Arc::new(sync::MacSync::new("/tmp/orbit-mac-unused")),
            runtime_version: None,
            awaiting_fixed_path: false,
            remote_control: Default::default(),
            terminal: remote_control_terminal::tests::unused(),
            devices: devices::Supervisor::unused(),
            routes: Arc::new(vmpal::Routes::new(Box::new(|_| Err("no routes".into())))),
            links: Arc::new(vmpal::Links::unused()),
            scaleset: Arc::new(scaleset::NativeRunner::new(
                Path::new("/tmp/orbit-mac-unused"),
                scaleset::NativeRunnerConfig::default(),
            )),
            wireguard: wg,
            lan_peers_trigger,
            lan_addresses: Box::new(lan_peers::current_lan_addresses),
            scans: context::HostScans::live(),
        };
        let ping = orders::dispatch_order(&ctx, orbit_proto::action::PING, &serde_json::json!({}));
        assert!(ping.ok);
        assert_eq!(ping.output["platform"], "macos");
        let hostname = ping.output["hostname"].as_str().unwrap();
        assert!(!hostname.is_empty());
        assert_eq!(hostname, hostname.trim());
        assert!(ping.output["uptime_secs"].is_u64(), "{}", ping.output);
        assert!(ping.output["agent_uptime_secs"].is_u64(), "{}", ping.output);

        let managers = orders::dispatch_order(
            &ctx,
            orbit_proto::action::TOOL_MANAGER_LIST,
            &serde_json::json!({}),
        );
        assert!(managers.ok);
        let names: Vec<&str> = managers.output["managers"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["manager"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "brew",
                "brew-cask",
                "mas",
                "composer",
                "bun",
                "vp",
                "uv",
                "cargo",
                "pnpm",
                "npm",
                "orbit",
            ]
        );

        let remove = orders::dispatch_order(
            &ctx,
            orbit_proto::action::NODE_REMOVE,
            &serde_json::json!({}),
        );
        assert!(remove.ok);
        assert_eq!(remove.output["stopping"], true);

        for kind in [
            orbit_proto::action::INSTANCE_SLEEP,
            orbit_proto::action::INSTANCE_SLEEP_FROZEN,
            orbit_proto::action::INSTANCE_WAKE,
            orbit_proto::action::INSTANCE_WAKE_TASK,
        ] {
            let result = orders::dispatch_order(&ctx, kind, &serde_json::json!({}));
            assert_eq!(
                result.error_code.as_deref(),
                Some("validation.failed"),
                "{kind}"
            );
        }
    }

    /// The bus's own events, as the NATS client hands them over, up to the state that is published next.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bus_events_close_the_terminal_to_new_peers_until_a_fresh_order() {
        use async_nats::Event;
        use orbit_proto::remote_control::RemoteControlTerminalOrder as Order;
        use orbit_proto::state::NodeRemoteControlTerminalStatus as Status;
        use remote_control_terminal::tests::{Agent, Mac, NODE};

        let mac = Mac::new();
        let agent = Agent::on(&mac);
        let mut ctx = context::tests::ctx();
        ctx.terminal = Arc::clone(&agent.terminal);
        let (refresh, mut refreshes) = mpsc::unbounded_channel();
        let (connection, _) = watch::channel((0, true));
        let bus = BusEvents {
            terminal: Arc::clone(&agent.terminal),
            connected: Arc::new(AtomicBool::new(true)),
            connection,
            sync: Arc::clone(&ctx.sync),
            refresh,
            on_bus: Mutex::new(false),
        };
        let [ann, bob] = [8, 9].map(|last| std::net::Ipv4Addr::new(10, 44, 0, last));
        let apply =
            |order: Order| orbit_agent::remote_control_terminal::converge(&agent.terminal, order);
        let both = Order::enabled("orbit", NODE, [ann, bob]);
        apply(both.clone()).await;
        let (gone, mut kept) = (agent.session(ann), agent.session(bob));
        // The last full report, which every network event starts from.
        let mut cached = ctx.fast_baseline_node_state();
        assert_eq!(cached.remote_control_terminal, Some(Status::Ready));
        assert_eq!(cached.remote_control_terminal_digest, Some(both.digest()));

        for lost in [Event::Disconnected, Event::Closed] {
            bus.on(&lost);
            assert!(!bus.connected.load(Ordering::Relaxed));
            assert!(!agent.report_was_wanted());
            ctx.refresh_network_state(&mut cached);
            assert_eq!(cached.remote_control_terminal, Some(Status::Ready));
            assert_eq!(cached.remote_control_terminal_digest, None);
            agent.assert_refused(bob);
            kept.assert_open();
        }
        bus.on(&Event::Connected);
        assert!(bus.connected.load(Ordering::Relaxed));
        assert!(agent.report_was_wanted(), "the Hub must hear of it");
        assert!(refreshes.try_recv().is_ok());
        ctx.refresh_network_state(&mut cached);
        assert_eq!(cached.remote_control_terminal_digest, None);
        agent.assert_refused(bob);
        kept.assert_open();

        // Ann's grant went while the Mac was away.
        let fresh = Order::enabled("orbit", NODE, [bob]);
        apply(fresh.clone()).await;
        gone.assert_ended();
        agent.assert_refused(ann);
        kept.assert_open();
        agent.session(bob);
        assert_eq!(mac.starts(), 1, "Rex kept running");
        ctx.refresh_network_state(&mut cached);
        assert_eq!(cached.remote_control_terminal_digest, Some(fresh.digest()));
    }

    #[test]
    fn saves_config_and_wireguard_profiles() {
        let dir = std::env::temp_dir().join(format!("orbit-mac-test-{}", uuid::Uuid::new_v4()));
        let dir_str = dir.to_string_lossy().into_owned();
        let cfg = config::SavedConfig {
            node: Some("nick".into()),
            node_id: None,
            nats_url: Some("nats://10.44.0.2:4222".into()),
            hub_url: None,
            subject_prefix: Some("orbit".into()),
            primary_user: Some("nckrtl".into()),
            hub_public_key: Some("A".repeat(43)),
            auto_maintain: true,
            ci_scaleset: None,
        };
        config::save(&dir_str, &cfg).unwrap();
        assert_eq!(config::load(&dir_str).unwrap(), cfg);

        let wg = wireguard::WireGuardManager::new(&dir);
        wg.import(
            "home",
            Some("Home Orbit"),
            "[Interface]\nPrivateKey = +NPQcuzZ3QCwQS9EmrPeLMNElFiWqoMU/kOXySjukKw=\nAddress = 10.44.0.6/32\n\
             [Peer]\nPublicKey = DII9OX2SIjj1FA1UTRN2OpoLMojiAwyTZDbbM5K6FGQ=\nAllowedIPs = 10.44.0.0/16\n",
        )
        .unwrap();
        let list = wg.list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Home Orbit");
        assert_eq!(list[0].ip.as_deref(), Some("10.44.0.6"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_policy_sync_is_retried_without_another_notice() {
        let dir = tempfile::tempdir().unwrap();
        let sync = Arc::new(sync::MacSync::new(dir.path().to_string_lossy()));
        let inventory = |version: &str, status: &str| managed::Inventory {
            tools: vec![managed::Tool {
                manager: "orbit".into(),
                package: "sample-app".into(),
                installed_version: Some(version.into()),
                status: Some(status.into()),
                ..Default::default()
            }],
            processes: vec![],
        };
        sync.set_managed(inventory("1", "updating"));
        let mut snapshots = sync.subscribe();
        snapshots.borrow_and_update();

        // The one notice of the finished update meets a Hub that answers only the third fetch.
        let (requests, rx) = mpsc::unbounded_channel();
        requests
            .send(RefreshRequest::PolicyAndObserve(host::ScanMode::LocalOnly))
            .unwrap();
        let fetches = Arc::new(Mutex::new(0));
        let scans = Arc::new(Mutex::new(0));
        let started = tokio::time::Instant::now();
        let _task = AbortOnDrop(tokio::spawn(run_refresh(
            rx,
            {
                let (sync, fetches) = (Arc::clone(&sync), Arc::clone(&fetches));
                let finished = inventory("2", "installed");
                move || {
                    let mut fetches = fetches.lock().unwrap();
                    *fetches += 1;
                    let answer = if *fetches < 3 {
                        Err("timed out".to_owned())
                    } else {
                        sync.set_managed(finished.clone());
                        Ok(())
                    };
                    std::future::ready(answer)
                }
            },
            {
                let scans = Arc::clone(&scans);
                move |_| {
                    *scans.lock().unwrap() += 1;
                    std::future::ready(())
                }
            },
        )));

        snapshots.changed().await.unwrap();
        assert_eq!(
            started.elapsed().as_secs(),
            (sync::POLICY_RETRY_MIN * 3).as_secs(),
            "one delay, then twice that"
        );
        let rows = sync.snapshot().tools;
        assert_eq!(rows[0].current, "2");
        assert_eq!(rows[0].status.as_deref(), Some("installed"));
        assert_eq!(*scans.lock().unwrap(), 1, "a retry does not scan the host");

        // Success ends the retries: the next fetch is the periodic one.
        tokio::time::sleep(sync::OUTDATED_CHECK_INTERVAL - Duration::from_secs(60)).await;
        assert_eq!(*fetches.lock().unwrap(), 3);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(*fetches.lock().unwrap(), 4);
    }

    #[test]
    fn filters_only_adopted_tools_and_processes_and_guards_actions() {
        use orbit_proto::managed;

        let scanned_tools = vec![
            host::ToolItem {
                name: "git".into(),
                kind: "formula".into(),
                package: None,
                current: "2.48.0".into(),
                latest: "2.49.0".into(),
                outdated: true,
                needs_quit: false,
                ..Default::default()
            },
            host::ToolItem {
                name: "ghostty".into(),
                kind: "cask".into(),
                package: None,
                current: "1.3.0".into(),
                latest: "1.4.0".into(),
                outdated: true,
                needs_quit: true,
                ..Default::default()
            },
            host::ToolItem {
                name: "Bear".into(),
                kind: "mas".into(),
                package: Some("1091189122".into()),
                current: "3.0.6".into(),
                latest: "3.0.7".into(),
                outdated: true,
                needs_quit: true,
                ..Default::default()
            },
        ];
        let adopted_tools = vec![
            managed::Tool {
                id: 1,
                manager: "brew-cask".into(),
                package: "ghostty".into(),
                display_name: None,
                pinned: false,
                ..Default::default()
            },
            managed::Tool {
                id: 2,
                manager: "mas".into(),
                package: "1091189122".into(),
                display_name: Some("Bear".into()),
                pinned: false,
                ..Default::default()
            },
        ];

        // Unadopted `git` is hidden from the Mac app and excluded from "Update All".
        let visible = host::filter_managed_tools(scanned_tools, &adopted_tools);
        assert_eq!(visible.len(), 2);
        assert!(visible.iter().all(|t| t.name != "git"));

        let all = host::resolve_managed_upgrades(&[], &visible, &adopted_tools).unwrap();
        assert_eq!(
            all,
            vec![
                ("brew-cask".to_owned(), "ghostty".to_owned()),
                ("mas".to_owned(), "1091189122".to_owned()),
            ]
        );

        // Explicit upgrade of adopted tool succeeds; unadopted tool is refused.
        let one = host::resolve_managed_upgrades(&["mas:1091189122".into()], &[], &adopted_tools)
            .unwrap();
        assert_eq!(one, vec![("mas".to_owned(), "1091189122".to_owned())]);
        let refused =
            host::resolve_managed_upgrades(&["git".into()], &[], &adopted_tools).unwrap_err();
        assert!(refused.contains("not adopted"));

        // Unadopted brew services are hidden and refused for start/stop/restart.
        let scanned_procs = host::parse_brew_services(
            "Name Status User File\ncaddy started nckrtl /tmp/c\ndnsmasq started nckrtl /tmp/d\n",
        );
        let adopted_procs = vec![managed::Process {
            id: 9,
            name: "caddy".into(),
            runtime: "launchd".into(),
        }];
        let visible_procs = host::filter_managed_processes(scanned_procs, &adopted_procs);
        assert_eq!(visible_procs.len(), 1);
        assert_eq!(visible_procs[0].name, "caddy");
        assert!(host::resolve_managed_process("homebrew.mxcl.caddy", &adopted_procs).is_ok());
        assert!(host::resolve_managed_process("homebrew.mxcl.dnsmasq", &adopted_procs).is_err());
    }

    #[test]
    fn parses_composer_and_bun_tools() {
        let comp_show = r#"{"installed":[{"name":"humbug/box","version":"4.6.10"},{"name":"laravel/pint","version":"1.27.0"}]}"#;
        let comp_out =
            r#"{"installed":[{"name":"humbug/box","version":"4.6.10","latest":"4.7.1"}]}"#;
        let comp = host::parse_composer_tools(comp_show, comp_out).unwrap();
        assert_eq!(comp.len(), 2);
        assert_eq!(comp[0].name, "humbug/box");
        assert_eq!(comp[0].kind, "composer");
        assert!(comp[0].outdated);
        assert_eq!(comp[0].latest, "4.7.1");
        assert!(!comp[1].outdated);

        let bun_ls = "\
/Users/nckrtl/.bun/install/global node_modules (205)
├── @google/gemini-cli@0.40.1
└── ralph-tui@0.8.0
";
        let bun_out = "\
bun outdated v1.4.0 (34cbb9a40)
|--------------------------------------------------|
| Package            | Current | Update  | Latest  |
|--------------------|---------|---------|---------|
| @google/gemini-cli | 0.40.1  | 0.40.1  | 0.73.0  |
|--------------------------------------------------|
";
        let bun = host::parse_bun_tools(bun_ls, bun_out);
        assert_eq!(bun.len(), 2);
        assert_eq!(bun[0].name, "@google/gemini-cli");
        assert_eq!(bun[0].kind, "bun");
        assert!(bun[0].outdated);
        assert_eq!(bun[0].latest, "0.73.0");
        assert_eq!(bun[1].name, "ralph-tui");
        assert!(!bun[1].outdated);

        assert!(host::valid_composer_package("laravel/pint"));
        assert!(!host::valid_composer_package("pint"));
        assert!(!host::valid_composer_package("../bad/pkg"));
        assert!(host::valid_bun_package("@google/gemini-cli"));
        assert!(host::valid_bun_package("ralph-tui"));
        assert!(!host::valid_bun_package("-bad"));
        assert!(!host::valid_bun_package("@bad"));
    }

    #[test]
    fn parses_vp_uv_cargo_pnpm_and_npm_tools() {
        let vp_ls = "\
Package                             Node version   Binaries
---                                 ---            ---
\x1b[94m@anthropic-ai/claude-code@2.1.322\x1b[39m   26.12.1        claude
\x1b[94mcorepack@0.36.0                  \x1b[39m   26.13.1        corepack
note: Run `vp env clean`
";
        let vp_out = "\
Package                     Current   Latest
---                         ---       ---
\x1b[94m@anthropic-ai/claude-code\x1b[39m   2.1.322   2.1.341
";
        let vp = host::parse_vp_tools(vp_ls, vp_out);
        assert_eq!(vp.len(), 2);
        assert_eq!(vp[0].name, "@anthropic-ai/claude-code");
        assert_eq!(vp[0].kind, "vp");
        assert_eq!(vp[0].manager(), "vp");
        assert!(vp[0].outdated);
        assert_eq!(vp[0].latest, "2.1.341");
        assert_eq!(vp[1].name, "corepack");
        assert!(!vp[1].outdated);

        let uv_ls = "\
ansible-core v2.22.0 (/Users/nckrtl/.local/share/uv/tools/ansible-core)
- ansible (/Users/nckrtl/.local/bin/ansible)
ruff v0.17.0 (/Users/nckrtl/.local/share/uv/tools/ruff)
- ruff (/Users/nckrtl/.local/bin/ruff)
";
        let uv_entries = host::parse_uv_tool_entries(uv_ls);
        assert_eq!(uv_entries.len(), 2);
        assert_eq!(
            uv_entries[0].venv_path.as_deref(),
            Some("/Users/nckrtl/.local/share/uv/tools/ansible-core")
        );
        let ruff_latest = host::parse_uv_outdated_latest(
            "ruff",
            r#"[{"name":"ruff","version":"0.17.0","latest_version":"0.17.7"}]"#,
        );
        assert_eq!(ruff_latest.as_deref(), Some("0.17.7"));
        let mut uv_map = std::collections::BTreeMap::new();
        uv_map.insert("ruff".into(), "0.17.7".into());
        let uv = host::build_uv_tools(uv_entries, &uv_map);
        assert_eq!(uv[0].name, "ansible-core");
        assert!(!uv[0].outdated);
        assert_eq!(uv[1].name, "ruff");
        assert_eq!(uv[1].manager(), "uv");
        assert!(uv[1].outdated);
        assert_eq!(uv[1].latest, "0.17.7");

        let cargo_ls = "\
cargo-deny v0.20.2:
    cargo-deny
local-bin v0.1.0 (/Users/nckrtl/src/local-bin):
    local-bin
";
        let cargo_entries = host::parse_cargo_entries(cargo_ls);
        assert_eq!(cargo_entries.len(), 2);
        assert!(cargo_entries[0].from_registry);
        assert!(!cargo_entries[1].from_registry);
        assert_eq!(
            host::parse_cargo_search_version(
                "cargo-deny",
                "cargo-deny = \"0.22.3\"    # Cargo plugin\n"
            )
            .as_deref(),
            Some("0.22.3")
        );
        let mut cargo_map = std::collections::BTreeMap::new();
        cargo_map.insert("cargo-deny".into(), "0.22.3".into());
        cargo_map.insert("local-bin".into(), "9.9.9".into());
        let cargo = host::build_cargo_tools(cargo_entries, &cargo_map);
        assert!(cargo[0].outdated);
        assert_eq!(cargo[0].latest, "0.22.3");
        assert!(!cargo[1].outdated);

        let pnpm_ls = r#"[{"dependencies":{"@hardimpactdev/liftoff-vue":{"version":"link:../vue"},"eslint":{"version":"9.0.0"}}}]"#;
        let pnpm_out = r#"{"eslint":{"current":"9.0.0","latest":"9.2.0"}}"#;
        let pnpm = host::parse_pnpm_tools(pnpm_ls, pnpm_out).unwrap();
        assert_eq!(pnpm.len(), 2);
        assert_eq!(pnpm[0].name, "@hardimpactdev/liftoff-vue");
        assert!(!pnpm[0].outdated);
        assert_eq!(pnpm[1].name, "eslint");
        assert!(pnpm[1].outdated);
        assert_eq!(pnpm[1].latest, "9.2.0");

        let npm_ls = r#"{"name":"lib","dependencies":{"corepack":{"version":"0.36.0"},"npm":{"version":"11.19.1"}}}"#;
        let npm_out = r#"{"corepack":{"current":"0.36.0","latest":"0.37.0"}}"#;
        let npm = host::parse_npm_tools(npm_ls, npm_out).unwrap();
        assert_eq!(npm.len(), 2);
        assert_eq!(npm[0].name, "corepack");
        assert_eq!(npm[0].manager(), "npm");
        assert!(npm[0].outdated);
        assert_eq!(npm[0].latest, "0.37.0");
        assert_eq!(npm[1].name, "npm");
        assert!(!npm[1].outdated);

        assert!(host::valid_uv_package("ansible-core"));
        assert!(host::valid_uv_package("PyYAML"));
        assert!(!host::valid_uv_package("../bad"));
        assert!(host::valid_cargo_package("cargo-deny"));
        assert!(!host::valid_cargo_package("1bad"));
        assert!(!host::valid_cargo_package("bad/crate"));
    }

    #[tokio::test]
    async fn second_daemon_fails_ipc_bind_before_restoring_wireguard_or_wiping_dns() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("agent.sock");
        let _first = ipc::bind(&socket).unwrap();

        let (wg, sys, _ends) = wireguard::WireGuardManager::mock_for_test(dir.path());
        wg.import(
            "home",
            Some("Home"),
            "[Interface]\nPrivateKey = +NPQcuzZ3QCwQS9EmrPeLMNElFiWqoMU/kOXySjukKw=\nAddress = 10.44.0.6/32\nDNS = 10.44.0.1\n\
             [Peer]\nPublicKey = DII9OX2SIjj1FA1UTRN2OpoLMojiAwyTZDbbM5K6FGQ=\nAllowedIPs = 10.44.0.0/16\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("wireguard/active"), "home").unwrap();

        let err = run_daemon(
            dir.path().to_string_lossy().into_owned(),
            socket,
            config::SavedConfig::default(),
            Utc::now(),
            wg.clone(),
            true,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");
        assert!(
            sys.commands().is_empty(),
            "second daemon must not run restore_active or touch DNS before failing ipc::bind: {:?}",
            sys.commands()
        );
        assert_eq!(wg.interface(), None);
    }

    #[tokio::test]
    async fn shutdown_token_cancels_nats_connect_and_tears_down_wireguard_cleanly() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let state_dir = dir.path().to_string_lossy().into_owned();
        let socket = dir.path().join("agent.sock");

        // Grab an unused local TCP port so `retry_on_initial_connect()` blocks waiting for NATS.
        let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = unused.local_addr().unwrap().port();
        drop(unused);

        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        config::write_nats_seed(&state_dir, &seed).unwrap();
        let saved = config::SavedConfig {
            node: Some("mac-test".into()),
            node_id: None,
            nats_url: Some(format!("nats://127.0.0.1:{port}")),
            hub_url: None,
            subject_prefix: Some("orbit".into()),
            primary_user: Some("daemon".into()),
            hub_public_key: None,
            auto_maintain: false,
            ci_scaleset: None,
        };
        config::save(&state_dir, &saved).unwrap();

        let (wg, sys, _ends) = wireguard::WireGuardManager::mock_for_test(dir.path());
        wg.import(
            "home",
            Some("Home"),
            "[Interface]\nPrivateKey = +NPQcuzZ3QCwQS9EmrPeLMNElFiWqoMU/kOXySjukKw=\nAddress = 10.44.0.6/32\nDNS = 10.44.0.1\n\
             [Peer]\nPublicKey = DII9OX2SIjj1FA1UTRN2OpoLMojiAwyTZDbbM5K6FGQ=\nAllowedIPs = 10.44.0.0/16\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("wireguard/active"), "home").unwrap();

        let shutdown = CancellationToken::new();
        let task = tokio::spawn(run_daemon(
            state_dir,
            socket,
            saved,
            Utc::now(),
            wg.clone(),
            true,
            shutdown.clone(),
        ));

        // Wait until restore_active has brought the tunnel up and serve() is retrying NATS connect.
        tokio::time::timeout(Duration::from_secs(20), async {
            while wg.interface().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("tunnel restored");

        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(20), task)
            .await
            .expect("daemon exits promptly on shutdown during NATS connect")
            .unwrap()
            .unwrap();

        assert_eq!(wg.interface(), None, "tunnel torn down on shutdown");
        assert_eq!(
            wg.active_id().as_deref(),
            Some("home"),
            "active network stays recorded for next boot"
        );
        assert!(
            sys.commands()
                .iter()
                .any(|c| c.contains("remove State:/Network/Service/orbit-wg-utun40/DNS")),
            "DNS key removed during shutdown: {:?}",
            sys.commands()
        );
    }

    /// A startup restore stalled on its endpoint lookup leaves the socket answering, and an explicit disconnect
    /// sent meanwhile wins: the restore brings nothing up once the lookup returns, and the next start stays down.
    ///
    /// `serve` starts the host tool scan on a blocking thread; the runtime is left without waiting for it.
    #[test]
    fn a_stalled_startup_restore_keeps_status_responsive_and_yields_to_disconnect() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(stalled_startup_restore_yields_to_disconnect());
        rt.shutdown_background();
    }

    async fn stalled_startup_restore_yields_to_disconnect() {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
        use wireguard::tests::{StalledResolver, named_network};

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("agent.sock");
        let stall = Arc::new(StalledResolver::default());
        let (wg, sys, _ends) = wireguard::WireGuardManager::mock_with_resolver_for_test(
            dir.path(),
            stall.resolver("192.0.2.10:51820".parse().unwrap()),
        );
        wg.import("home", Some("Home"), &named_network("10.44.0.6"))
            .unwrap();
        std::fs::write(dir.path().join("wireguard/active"), "home").unwrap();

        let shutdown = CancellationToken::new();
        let daemon = tokio::spawn(run_daemon(
            dir.path().to_string_lossy().into_owned(),
            socket.clone(),
            config::SavedConfig::default(),
            Utc::now(),
            wg.clone(),
            true,
            shutdown.clone(),
        ));
        tokio::task::spawn_blocking({
            let stall = Arc::clone(&stall);
            move || stall.wait_for_call()
        })
        .await
        .unwrap();

        let ask = |method: &'static str| {
            let socket = socket.clone();
            async move {
                let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
                stream
                    .write_all(format!("{{\"method\":\"{method}\"}}\n").as_bytes())
                    .await
                    .unwrap();
                let line = tokio::time::timeout(
                    Duration::from_secs(15),
                    tokio::io::BufReader::new(stream).lines().next_line(),
                )
                .await
                .unwrap_or_else(|_| panic!("{method} missed the Swift deadline"))
                .unwrap()
                .unwrap();
                serde_json::from_str::<serde_json::Value>(&line).unwrap()
            }
        };
        for _ in 0..3 {
            let status = ask("status").await;
            assert_eq!(status["ok"], true, "{status}");
            assert_eq!(
                status["data"]["networks"][0]["active"], true,
                "still selected"
            );
        }
        assert_eq!(ask("networks.disconnect").await["ok"], true);

        stall.release();
        let status = ask("status").await;
        assert_eq!(status["data"]["ip"], serde_json::Value::Null);
        assert_eq!(status["data"]["networks"][0]["active"], false);
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(20), daemon)
            .await
            .expect("daemon exits")
            .unwrap()
            .unwrap();

        assert_eq!(
            wg.interface(),
            None,
            "the superseded restore brought nothing up"
        );
        assert_eq!(
            wg.active_id(),
            None,
            "the disconnect is kept for the next start"
        );
        assert!(
            wg.begin_restore().is_none(),
            "the next start restores nothing"
        );
        assert!(
            !sys.commands().iter().any(|c| c.contains("ifconfig")),
            "no interface was configured: {:?}",
            sys.commands()
        );
    }

    /// launchd starts the agent through `current`: legacy version links mark
    /// `awaiting_fixed_path`, while `current -> live` reports the active fixed-path version without
    /// deferring host tool observation.
    #[test]
    fn agent_facts_follow_current_to_the_version() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("orbit-agent");
        std::fs::create_dir_all(root.join("v7/bin")).unwrap();
        let v7_bin = root.join("v7/bin/orbit-agent");
        std::fs::write(&v7_bin, "agent").unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&v7_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("v7", root.join("current")).unwrap();

        let legacy = AgentFacts::of(&root, &root.join("current/bin/orbit-agent"));
        assert_eq!(legacy.runtime_version.as_deref(), Some("v7"));
        assert_eq!(legacy.sha256, runtime::sha256_file(&v7_bin).ok());
        assert!(legacy.awaiting_fixed_path);

        runtime::activate_live(&root, "v7", None, |_| Ok(())).unwrap();
        let fixed = AgentFacts::of(&root, &root.join("current/bin/orbit-agent"));
        assert_eq!(fixed.runtime_version.as_deref(), Some("v7"));
        assert_eq!(fixed.sha256, runtime::sha256_file(&v7_bin).ok());
        assert!(!fixed.awaiting_fixed_path);
        assert!(
            fixed
                .exe
                .as_deref()
                .is_some_and(|exe| runtime::is_live_exe_path(&root, exe))
        );

        // A legacy app bundle install is outside the agent folder and reports no agent Tool.
        assert_eq!(
            AgentFacts::of(
                &root,
                Path::new("/Applications/Orbit.app/Contents/MacOS/orbit-agent")
            ),
            AgentFacts::default()
        );
    }

    #[test]
    fn the_health_file_names_this_process() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let facts = AgentFacts {
            runtime_version: Some("v7".into()),
            sha256: Some("a".repeat(64)),
            exe: Some(PathBuf::from("/opt/orbit-agent/live/bin/orbit-agent")),
            awaiting_fixed_path: false,
        };
        write_health(dir.path(), &facts, now);
        let health: Health =
            serde_json::from_slice(&std::fs::read(agent_install::health_path(dir.path())).unwrap())
                .unwrap();
        assert_eq!(health.pid, std::process::id());
        assert_eq!(health.runtime_version.as_deref(), Some("v7"));
        assert_eq!(health.sha256.as_deref(), Some("a".repeat(64).as_str()));
        assert_eq!(
            health.exe.as_deref(),
            Some(Path::new("/opt/orbit-agent/live/bin/orbit-agent"))
        );
        assert_eq!(health.sent_at, now);
    }

    #[test]
    fn agent_state_and_heartbeat_carry_the_same_facts() {
        let dir = tempfile::tempdir().unwrap();
        let started_at = Utc::now();
        let facts = AgentFacts {
            runtime_version: Some("v7".into()),
            sha256: Some("a".repeat(64)),
            exe: Some(PathBuf::from("/opt/orbit-agent/live/bin/orbit-agent")),
            awaiting_fixed_path: false,
        };
        let (hub_key, hub_origin) = (HubKey::default(), HubOrigin::default());
        let report =
            || facts.agent_state(dir.path(), started_at, "seal-pub", &hub_key, &hub_origin);
        let state = report();
        let hb = facts.heartbeat("nick", dir.path(), started_at, "seal-pub", &hub_key);
        assert_eq!((state.hub_public_key, hb.hub_public_key), (None, None));
        assert_eq!(state.version, hb.version);
        assert_eq!(state.started_at, hb.started_at);
        assert_eq!(state.runtime_version, hb.runtime_version);
        assert_eq!(state.sha256, hb.sha256);
        assert_eq!(state.install, hb.install);
        assert_eq!(state.seal_key, hb.seal_key);
        // An order pins the key while the agent runs: both carry it from then on.
        let key = "A".repeat(43);
        hub_key.pin(&key, |_| Ok(())).unwrap();
        let state = report();
        let hb = facts.heartbeat("nick", dir.path(), started_at, "seal-pub", &hub_key);
        assert_eq!(state.hub_public_key.as_ref(), Some(&key));
        assert_eq!(hb.hub_public_key, Some(key));

        // The origin is in the state report alone, once it is stored.
        assert_eq!(state.hub_url, None);
        let order = serde_json::json!({"hub_url": "https://Hub.example.com:8443/"});
        hub_origin.keep_ordered(&order, |_| Ok(())).unwrap();
        let kept = report().hub_url;
        assert_eq!(kept.as_deref(), Some("https://hub.example.com:8443"));
    }

    #[test]
    fn cli_handles_version_help_service_args_and_unknown_flags() {
        use std::ffi::OsString;

        use crate::cli::{CommonAction, MacosAction, parse_macos};

        let argv = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            parse_macos(&argv(&["/opt/orbit-agent/current/bin/orbit-agent"])),
            Ok(MacosAction::Common(CommonAction::Serve))
        );
        assert_eq!(
            parse_macos(&argv(&["orbit-agent", "--version"])),
            Ok(MacosAction::Common(CommonAction::Version))
        );
        assert_eq!(
            parse_macos(&argv(&["orbit-agent", "-V"])),
            Ok(MacosAction::Common(CommonAction::Version))
        );
        assert_eq!(
            parse_macos(&argv(&["orbit-agent", "--help"])),
            Ok(MacosAction::Common(CommonAction::Help))
        );
        assert_eq!(
            parse_macos(&argv(&["orbit-agent", "-h"])),
            Ok(MacosAction::Common(CommonAction::Help))
        );
        assert_eq!(
            parse_macos(&argv(&[
                "/opt/orbit-agent/v1/bin/orbit-agent",
                agent_install::SWAP_ARG,
                "/Library/Application Support/Orbit/agent/plan.json",
            ])),
            Ok(MacosAction::AgentInstallSwap(PathBuf::from(
                "/Library/Application Support/Orbit/agent/plan.json"
            )))
        );
        assert!(parse_macos(&argv(&["orbit-agent", "--bogus"])).is_err());
    }
}
