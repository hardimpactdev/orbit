//! WireGuard profile store and tunnel controller for macOS nodes (max 1 active Orbit network).
//!
//! The agent runs the tunnel in process: `boringtun` does the WireGuard protocol, a kernel `utun` interface
//! carries the packets, and Apple's `ifconfig`, `route` and `scutil` set up addresses, routes and DNS. No
//! `wg-quick`, no Homebrew and no shell take part, so a config is data only.

mod config;
mod engine;
mod routes;
mod sysnet;
mod utun;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chrono::Utc;
use orbit_proto::ActionError;
use orbit_proto::lan_route::{EndpointRoute, WireGuardLanPeers};
use orbit_proto::state::WireGuardObservation;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc as tokio_mpsc};
use tokio_util::sync::CancellationToken;

pub use config::{parse_interface_address, validate_config};

use super::lan_peers::{
    self, LanPhase, MacLanPlan, PlanInput, ProbeOutcome, SettleOutcome,
    apply_order_to_running_tunnel, build_wireguard_observation, plan_lan_peers, validate_order,
};
use config::{Endpoint, WgConfig, parse_config};
use engine::{Engine, EngineCommand, EngineSnapshot, pick_address};
use sysnet::{HostSysNet, SysNet, Teardown};
use utun::{TunDevice, Utun, valid_utun_name};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkProfile {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    pub active: bool,
}

/// A freshly opened tunnel device, before the engine's runtime takes it.
#[derive(Debug)]
enum OpenedTun {
    Utun(Utun),
    #[cfg(test)]
    Channel(String, utun::ChannelTun),
}

impl OpenedTun {
    fn name(&self) -> &str {
        match self {
            Self::Utun(u) => u.name(),
            #[cfg(test)]
            Self::Channel(name, _) => name,
        }
    }

    /// Must run inside the engine's Tokio runtime.
    fn into_device(self) -> io::Result<TunDevice> {
        match self {
            Self::Utun(u) => TunDevice::from_utun(u),
            #[cfg(test)]
            Self::Channel(_, ch) => Ok(TunDevice::Channel(ch)),
        }
    }
}

type TunOpener = dyn Fn() -> io::Result<OpenedTun> + Send + Sync;
type Resolver = dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync;
type SocketBinder = dyn Fn(Option<u16>) -> Result<std::net::UdpSocket, String> + Send + Sync;
type RouteLookup = dyn Fn(IpAddr, Option<u32>) -> io::Result<Option<EndpointRoute>> + Send + Sync;
type IfIndexLookup = dyn Fn(&str) -> Option<u32> + Send + Sync;

/// Bounded wait for one synchronous control call into the running WireGuard engine thread.
const ENGINE_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Resolves an endpoint name with the system resolver. It blocks for as long as DNS does.
fn system_resolve(host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
    (host, port).to_socket_addrs().map(Iterator::collect)
}

/// How long a connect waits for its peers' endpoint names. A name that has not resolved by then is left to the
/// engine, which resolves it again, so a stalled resolver delays a connect by at most this long.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// What a tunnel touches on the host: the system commands, the tunnel device, the name resolver,
/// the UDP socket binder, and the `PF_ROUTE` endpoint route lookup.
#[derive(Clone)]
struct Backend {
    sys: Arc<dyn SysNet>,
    open_tun: Arc<TunOpener>,
    resolve: Arc<Resolver>,
    bind_socket: Arc<SocketBinder>,
    route_lookup: Arc<RouteLookup>,
    if_index: Arc<IfIndexLookup>,
}

impl Backend {
    fn host() -> Self {
        Self {
            sys: Arc::new(HostSysNet),
            open_tun: Arc::new(|| Utun::open().map(OpenedTun::Utun)),
            resolve: Arc::new(system_resolve),
            bind_socket: Arc::new(bind_udp),
            route_lookup: Arc::new(lan_peers::lookup_endpoint_route),
            if_index: Arc::new(lan_peers::ifname_to_index),
        }
    }
}

/// Shareable handle to a running tunnel's control channel and dynamically installed LAN `/32`
/// routes, so LAN peer operations never hold the tunnel slot mutex across `SysNet` or engine I/O.
struct TunnelHandle {
    ifname: String,
    cmd_tx: tokio_mpsc::UnboundedSender<EngineCommand>,
    sys: Arc<dyn SysNet>,
    installed_lan_routes: Mutex<BTreeSet<Ipv4Addr>>,
    /// Endpoint routes captured when each currently probing LAN peer started its probe.
    probing_routes: Mutex<BTreeMap<String, EndpointRoute>>,
}

impl std::fmt::Debug for TunnelHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelHandle")
            .field("ifname", &self.ifname)
            .finish_non_exhaustive()
    }
}

impl TunnelHandle {
    fn snapshot(&self) -> Option<EngineSnapshot> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(EngineCommand::Snapshot { reply: tx })
            .ok()?;
        rx.recv_timeout(ENGINE_CMD_TIMEOUT).ok()
    }

    fn rebind_port(&self, port: Option<u16>) -> Result<u16, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(EngineCommand::RebindPort { port, reply: tx })
            .map_err(|_| "WireGuard engine stopped".to_owned())?;
        rx.recv_timeout(ENGINE_CMD_TIMEOUT)
            .map_err(|_| "timed out rebinding WireGuard UDP port".to_owned())?
    }

    fn apply_lan_peers(
        &self,
        desired: Vec<lan_peers::DesiredDynamicPeer>,
        reset_keys: BTreeSet<[u8; 32]>,
    ) -> Result<bool, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.cmd_tx
            .send(EngineCommand::ApplyLanPeers {
                desired,
                reset_keys,
                reply: tx,
            })
            .map_err(|_| "WireGuard engine stopped".to_owned())?;
        rx.recv_timeout(ENGINE_CMD_TIMEOUT)
            .map_err(|_| "timed out applying WireGuard LAN peers".to_owned())
    }

    fn clear_installed_lan_routes(&self) {
        let routes: Vec<Ipv4Addr> = {
            let mut guard = self
                .installed_lan_routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard).into_iter().collect()
        };
        for ip in routes {
            if let Err(err) = sysnet::remove_host_route(self.sys.as_ref(), ip, &self.ifname) {
                tracing::warn!(%err, %ip, ifname = %self.ifname, "WireGuard LAN route teardown failed");
            }
        }
    }
}

/// The running tunnel of a profile store. Stopping it removes its routes and DNS, then ends the engine, which
/// closes the `utun` socket and so destroys the interface.
#[derive(Debug)]
struct ActiveTunnel {
    id: String,
    handle: Arc<TunnelHandle>,
    cancel: CancellationToken,
    thread: Option<JoinHandle<()>>,
    teardown: Arc<Teardown>,
}

impl ActiveTunnel {
    fn stop(&mut self) {
        self.handle.clear_installed_lan_routes();
        self.teardown.run_once();
        self.cancel.cancel();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!(id = %self.id, "WireGuard engine thread panicked");
        }
    }
}

impl Drop for ActiveTunnel {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The running tunnel of a store, and the generation of the latest request for it. Every connect, disconnect and
/// shutdown starts a new generation, so work begun for an older one (a startup restore still resolving its
/// endpoint) cannot bring a tunnel up over a later decision.
struct Store {
    tunnel: Mutex<Option<ActiveTunnel>>,
    generation: AtomicU64,
    /// Serializes LAN peer order apply, probe, and settle passes. Always acquired before `tunnel`.
    lan_op_lock: Mutex<()>,
    /// Wakes the LAN controller on tunnel connect, order changes and LAN session expiry.
    tunnel_up: Arc<Notify>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            tunnel: Mutex::new(None),
            generation: AtomicU64::new(0),
            lan_op_lock: Mutex::new(()),
            tunnel_up: Arc::new(Notify::new()),
        }
    }
}

type Slot = Arc<Store>;
type WeakSlot = Weak<Store>;

/// One tunnel slot per profile store, so every manager of the same state directory sees the same running tunnel.
/// The registry holds no tunnel itself: once the last manager of a store drops, its tunnel drops and goes down.
fn slot_for(dir: &Path) -> Slot {
    static SLOTS: OnceLock<Mutex<HashMap<PathBuf, WeakSlot>>> = OnceLock::new();
    let mut slots = SLOTS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    slots.retain(|_, weak| weak.strong_count() > 0);
    if let Some(slot) = slots.get(dir).and_then(Weak::upgrade) {
        return slot;
    }
    let slot = Slot::default();
    slots.insert(dir.to_path_buf(), Arc::downgrade(&slot));
    slot
}

#[derive(Clone)]
pub struct WireGuardManager {
    dir: PathBuf,
    active: Slot,
    backend: Backend,
}

impl std::fmt::Debug for WireGuardManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WireGuardManager")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl WireGuardManager {
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        let dir = state_dir.as_ref().join("wireguard");
        Self {
            active: slot_for(&dir),
            dir,
            backend: Backend::host(),
        }
    }

    #[cfg(test)]
    fn with_backend(state_dir: impl AsRef<Path>, backend: Backend) -> Self {
        Self {
            backend,
            ..Self::new(state_dir)
        }
    }

    #[cfg(test)]
    pub(crate) fn mock_for_test(
        state_dir: impl AsRef<Path>,
    ) -> (Self, Arc<sysnet::tests::MockSysNet>, tests::Ends) {
        let sys = Arc::new(sysnet::tests::MockSysNet::default());
        let (wg, ends) = tests::mock_manager(state_dir.as_ref(), Arc::clone(&sys));
        (wg, sys, ends)
    }

    /// A mock manager whose endpoint names resolve through `resolve`.
    #[cfg(test)]
    pub(crate) fn mock_with_resolver_for_test(
        state_dir: impl AsRef<Path>,
        resolve: impl Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static,
    ) -> (Self, Arc<sysnet::tests::MockSysNet>, tests::Ends) {
        let (wg, sys, ends) = Self::mock_for_test(state_dir);
        let backend = Backend {
            resolve: Arc::new(resolve),
            ..wg.backend.clone()
        };
        (Self { backend, ..wg }, sys, ends)
    }

    /// Holds the tunnel slot, as a connect does while it sets a tunnel up, until the returned guard drops.
    #[cfg(test)]
    pub(crate) fn hold_slot_for_test(&self) -> impl Drop + '_ {
        struct Held<'a>(#[allow(dead_code)] MutexGuard<'a, Option<ActiveTunnel>>);
        impl Drop for Held<'_> {
            fn drop(&mut self) {}
        }
        Held(self.lock())
    }

    fn active_file(&self) -> PathBuf {
        self.dir.join("active")
    }

    fn lan_peers_file(&self) -> PathBuf {
        self.dir.join("lan-peers.json")
    }

    fn lan_routes_file(&self) -> PathBuf {
        self.dir.join("lan-routes.json")
    }

    fn conf_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.conf"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.name"))
    }

    fn lock(&self) -> MutexGuard<'_, Option<ActiveTunnel>> {
        self.active
            .tunnel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_lan_op(&self) -> MutexGuard<'_, ()> {
        self.active
            .lan_op_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn current_handle(&self) -> Option<Arc<TunnelHandle>> {
        self.lock().as_ref().map(|t| Arc::clone(&t.handle))
    }

    /// Shared trigger for the LAN peer controller, including tunnel connect and session expiry.
    pub fn tunnel_up_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.active.tunnel_up)
    }

    /// Reads the persisted `node.wireguard_lan_peers` policy, or default empty policy if absent.
    pub fn load_lan_peers(&self) -> WireGuardLanPeers {
        fs::read(self.lan_peers_file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save_lan_peers(&self, order: &WireGuardLanPeers) -> Result<(), String> {
        let path = self.lan_peers_file();
        if order.listen_port.is_none() && order.lan_peers.is_empty() {
            match fs::remove_file(&path) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(err) => return Err(format!("remove {}: {err}", path.display())),
            }
        }
        let bytes = serde_json::to_vec(order)
            .map_err(|err| format!("encode WireGuard LAN peers: {err}"))?;
        orbit_atomic_file::publish_file(&path, &bytes, 0o600)
            .map_err(|err| format!("save {}: {err}", path.display()))
    }

    fn read_lan_routes(&self) -> BTreeMap<String, EndpointRoute> {
        fs::read(self.lan_routes_file())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save_lan_routes(&self, routes: &BTreeMap<String, EndpointRoute>) {
        let path = self.lan_routes_file();
        if routes.is_empty() {
            let _ = fs::remove_file(&path);
            return;
        }
        let saved = serde_json::to_vec(routes)
            .map_err(io::Error::other)
            .and_then(|bytes| orbit_atomic_file::publish_file(&path, &bytes, 0o600));
        if let Err(err) = saved {
            tracing::warn!(%err, "could not save recorded macOS WireGuard LAN endpoint routes");
        }
    }

    /// Removes persisted LAN peer and recorded route state (used on `node.remove`).
    pub fn clear_lan_peers_files(&self) {
        let _ = fs::remove_file(self.lan_peers_file());
        let _ = fs::remove_file(self.lan_routes_file());
    }

    /// Handles `node.wireguard_lan_peers`: validates the order, applies dynamic peer changes
    /// (including withdrawals and empty lists) FIRST, persists the applied peer list without
    /// recording an unapplied port transition, and then rebinds `listen_port` in place on the
    /// running tunnel (keeping the hub session intact).
    pub fn apply_lan_peers_order(&self, order: &WireGuardLanPeers) -> Result<Value, ActionError> {
        let desired = validate_order(order)?;
        let _op = self.lock_lan_op();
        let previous = self.load_lan_peers();
        let Some(handle) = self.current_handle() else {
            self.save_lan_peers(order)
                .map_err(|err| ActionError::coded("wireguard.lan_peers_save_failed", err))?;
            return Ok(json!({
                "listen_port": order.listen_port,
                "lan_peers": desired.len(),
                "applied": false,
            }));
        };
        apply_order_to_running_tunnel(
            &previous,
            order,
            desired.len(),
            || self.run_lan_phase_locked(&handle, &desired, LanPhase::Probe),
            |to_save| self.save_lan_peers(to_save),
            |port| handle.rebind_port(port),
        )
    }

    /// Phase 1 of event-driven LAN peer selection on the running tunnel.
    pub fn probe_lan_peers(&self) -> Result<ProbeOutcome, String> {
        let _op = self.lock_lan_op();
        let Some(handle) = self.current_handle() else {
            return Ok(ProbeOutcome::Idle);
        };
        let order = self.load_lan_peers();
        let desired = match validate_order(&order) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(%err, "ignoring invalid persisted WireGuard LAN peers");
                return Ok(ProbeOutcome::Idle);
            }
        };
        self.run_lan_phase_locked(&handle, &desired, LanPhase::Probe)
    }

    /// Phase 2 of event-driven LAN peer selection (run once after the 10 s probe deadline).
    pub fn settle_lan_peers(&self) -> Result<SettleOutcome, String> {
        let _op = self.lock_lan_op();
        let Some(handle) = self.current_handle() else {
            return Ok(SettleOutcome::Unchanged);
        };
        let order = self.load_lan_peers();
        let desired = match validate_order(&order) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(%err, "ignoring invalid persisted WireGuard LAN peers during settle");
                return Ok(SettleOutcome::Unchanged);
            }
        };
        if desired.is_empty() {
            return Ok(SettleOutcome::Unchanged);
        }
        let Some(snapshot) = handle.snapshot() else {
            return Ok(SettleOutcome::Unchanged);
        };
        let current_routes = self.lookup_routes(&handle.ifname, &desired);
        let installed = handle
            .installed_lan_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let probing = handle
            .probing_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let recorded = self.read_lan_routes();
        let plan = plan_lan_peers(
            &PlanInput {
                desired: &desired,
                static_keys: &snapshot.static_keys,
                own_public_key: Some(snapshot.own_public_key),
                live: &snapshot.live_lan_peers,
                installed_lan_routes: &installed,
                recorded_routes: &recorded,
                probing_routes: &probing,
                current_routes: &current_routes,
            },
            LanPhase::Settle,
        );
        let reprobing = plan.outcome == ProbeOutcome::NeedsSettle;
        let changed = self.apply_lan_plan(&handle, plan, &recorded)?;
        Ok(if reprobing {
            SettleOutcome::Reprobing
        } else if changed {
            SettleOutcome::Changed
        } else {
            SettleOutcome::Unchanged
        })
    }

    fn run_lan_phase_locked(
        &self,
        handle: &TunnelHandle,
        desired: &[lan_peers::ValidatedLanPeer],
        phase: LanPhase,
    ) -> Result<ProbeOutcome, String> {
        let Some(snapshot) = handle.snapshot() else {
            return Ok(ProbeOutcome::Idle);
        };
        let installed = handle
            .installed_lan_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let probing = handle
            .probing_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let recorded = self.read_lan_routes();
        if desired.is_empty()
            && snapshot.live_lan_peers.is_empty()
            && installed.is_empty()
            && recorded.is_empty()
            && probing.is_empty()
        {
            return Ok(ProbeOutcome::Idle);
        }
        let current_routes = self.lookup_routes(&handle.ifname, desired);
        let plan = plan_lan_peers(
            &PlanInput {
                desired,
                static_keys: &snapshot.static_keys,
                own_public_key: Some(snapshot.own_public_key),
                live: &snapshot.live_lan_peers,
                installed_lan_routes: &installed,
                recorded_routes: &recorded,
                probing_routes: &probing,
                current_routes: &current_routes,
            },
            phase,
        );
        let outcome = plan.outcome;
        let _ = self.apply_lan_plan(handle, plan, &recorded)?;
        Ok(outcome)
    }

    fn lookup_routes(
        &self,
        ifname: &str,
        desired: &[lan_peers::ValidatedLanPeer],
    ) -> BTreeMap<[u8; 32], Option<EndpointRoute>> {
        let ignore_ifindex = (self.backend.if_index)(ifname);
        desired
            .iter()
            .map(|lan| {
                let route = match (self.backend.route_lookup)(lan.endpoint.ip(), ignore_ifindex) {
                    Ok(found) => found,
                    Err(err) => {
                        tracing::warn!(
                            peer = %lan.name,
                            endpoint = %lan.endpoint,
                            %err,
                            "could not look up macOS PF_ROUTE endpoint route"
                        );
                        None
                    }
                };
                (lan.public_key, route)
            })
            .collect()
    }

    fn apply_lan_plan(
        &self,
        handle: &TunnelHandle,
        mut plan: MacLanPlan,
        recorded: &BTreeMap<String, EndpointRoute>,
    ) -> Result<bool, String> {
        let mut routes_changed = false;

        // 1. Add newly promoted `/32` utun routes BEFORE promoting in boringtun.
        let mut failed_route_ips = BTreeSet::new();
        for ip in &plan.add_routes {
            match sysnet::add_host_route(handle.sys.as_ref(), *ip, &handle.ifname) {
                Ok(()) => {
                    handle
                        .installed_lan_routes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(*ip);
                    routes_changed = true;
                }
                Err(err) => {
                    tracing::warn!(%err, %ip, ifname = %handle.ifname, "could not install LAN peer /32 route; keeping peer on hub");
                    failed_route_ips.insert(*ip);
                }
            }
        }
        if !failed_route_ips.is_empty() {
            for peer in &mut plan.peers {
                if peer
                    .allowed_ip
                    .is_some_and(|ip| failed_route_ips.contains(&ip))
                {
                    peer.allowed_ip = None;
                    let key_b64 = base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        peer.public_key,
                    );
                    plan.routes.remove(&key_b64);
                }
            }
        }

        // 2. Atomically apply dynamic peers & RouteTable in boringtun (hub peer untouched).
        let engine_changed = handle
            .apply_lan_peers(plan.peers, plan.reset_keys)
            .map_err(|err| format!("wireguard.lan_peers_apply_failed: {err}"))?;

        // 3. Remove demoted/obsolete `/32` utun routes AFTER boringtun has switched back to hub.
        for ip in &plan.remove_routes {
            if let Err(err) = sysnet::remove_host_route(handle.sys.as_ref(), *ip, &handle.ifname) {
                tracing::warn!(%err, %ip, ifname = %handle.ifname, "could not remove LAN peer /32 route");
            }
            handle
                .installed_lan_routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(ip);
            routes_changed = true;
        }

        if plan.routes != *recorded {
            self.save_lan_routes(&plan.routes);
        }
        *handle
            .probing_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = plan.probing_routes;
        Ok(engine_changed || routes_changed)
    }

    /// Observes the running tunnel's peers and LAN peer paths (`path: "lan" | "hub"`) for
    /// `NodeState.wireguard`. Returns `None` when no managed tunnel is running.
    pub fn observe(&self) -> Option<WireGuardObservation> {
        let handle = self.current_handle()?;
        let snapshot = handle.snapshot()?;
        let configured = self.load_lan_peers();
        Some(build_wireguard_observation(
            &handle.ifname,
            &snapshot.all_peers,
            &configured.lan_peers,
            Utc::now(),
        ))
    }

    pub fn import(&self, id: &str, name: Option<&str>, config_text: &str) -> Result<(), String> {
        if !valid_id(id) {
            return Err("network id must be 1-32 lowercase letters, digits or hyphens".into());
        }
        validate_config(config_text)?;
        let path = self.conf_path(id);
        orbit_atomic_file::publish_file(&path, config_text.as_bytes(), 0o600)
            .map_err(|e| format!("replace {}: {e}", path.display()))?;
        if let Some(display) = name.map(str::trim).filter(|s| !s.is_empty()) {
            let meta = self.meta_path(id);
            orbit_atomic_file::publish_file(&meta, display.as_bytes(), 0o600)
                .map_err(|e| format!("replace {}: {e}", meta.display()))?;
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<NetworkProfile> {
        let active = self.active_id();
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut profiles: Vec<NetworkProfile> = entries
            .filter_map(Result::ok)
            .filter_map(|e| {
                let file = e.file_name().into_string().ok()?;
                let id = file.strip_suffix(".conf")?.to_owned();
                if !valid_id(&id) {
                    return None;
                }
                let display = fs::read_to_string(self.meta_path(&id))
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| id.clone());
                let ip = fs::read_to_string(self.conf_path(&id))
                    .ok()
                    .and_then(|s| parse_interface_address(&s));
                let is_active = active.as_deref() == Some(id.as_str());
                Some(NetworkProfile {
                    id,
                    name: display,
                    ip,
                    active: is_active,
                })
            })
            .collect();
        profiles.sort_by(|a, b| a.id.cmp(&b.id));
        profiles
    }

    /// The network the node should be on: the one last connected and not disconnected since.
    pub fn active_id(&self) -> Option<String> {
        fs::read_to_string(self.active_file())
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    /// The `utunN` interface of the running tunnel, if one runs. Waits while a connect sets a tunnel up, so the
    /// status path never calls it.
    pub fn interface(&self) -> Option<String> {
        self.lock().as_ref().map(|t| t.handle.ifname.clone())
    }

    /// The stored config of network `id`, parsed and checked again: the store gives no path outside itself, and a
    /// config an earlier agent version stored with a directive [`validate_config`] refuses never runs.
    fn checked_conf(&self, id: &str) -> Result<WgConfig, String> {
        if !valid_id(id) {
            return Err(format!("unknown network: {id}"));
        }
        let path = self.conf_path(id);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(format!("unknown network: {id}"));
            }
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        parse_config(&text).map_err(|e| format!("network {id}: {e}; import it again"))
    }

    /// Starts a new request generation and returns it.
    fn supersede(&self) -> u64 {
        self.active.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Ends any pending restore or connect: work begun before this call will not bring a tunnel up.
    pub fn cancel_pending(&self) {
        self.supersede();
    }

    /// Brings network `id` up, replacing any running tunnel, and returns its interface. Connecting the running
    /// network again restarts it. A later connect, disconnect or shutdown wins over this one.
    pub fn connect(&self, id: &str) -> Result<String, String> {
        let generation = self.supersede();
        self.connect_at(id, generation)?
            .ok_or_else(|| format!("connecting {id} was superseded by a newer network request"))
    }

    /// Connects network `id` unless a newer request has arrived since `generation`; `Ok(None)` when one has.
    /// Endpoint names resolve before the tunnel slot is taken, so a slow resolver blocks no other request.
    fn connect_at(&self, id: &str, generation: u64) -> Result<Option<String>, String> {
        let cfg = self.checked_conf(id)?;
        let resolved = self.resolve_endpoints(&cfg);
        let mut slot = self.lock();
        if self.active.generation.load(Ordering::SeqCst) != generation {
            return Ok(None);
        }
        let switching = self.active_id().as_deref().is_some_and(|prev| prev != id);
        if let Some(mut old) = slot.take() {
            old.stop();
        }
        if switching {
            let _ = fs::remove_file(self.active_file());
        }
        let tunnel = self.start(id, &cfg, &resolved)?;
        if let Err(e) = orbit_atomic_file::publish_file(&self.active_file(), id.as_bytes(), 0o600) {
            drop(tunnel);
            return Err(format!("record active network: {e}"));
        }
        tracing::info!(%id, interface = %tunnel.handle.ifname, "WireGuard tunnel up");
        let ifname = tunnel.handle.ifname.clone();
        *slot = Some(tunnel);
        drop(slot);
        self.active.tunnel_up.notify_one();
        Ok(Some(ifname))
    }

    /// The addresses of each peer's endpoint name, in config order; empty for an address endpoint, a peer
    /// without one, or a name that did not resolve within [`RESOLVE_TIMEOUT`].
    fn resolve_endpoints(&self, cfg: &WgConfig) -> Vec<Vec<SocketAddr>> {
        let deadline = Instant::now() + RESOLVE_TIMEOUT;
        let pending: Vec<Option<mpsc::Receiver<io::Result<Vec<SocketAddr>>>>> = cfg
            .peers
            .iter()
            .map(|p| {
                let Some(Endpoint::Host(host, port)) = &p.endpoint else {
                    return None;
                };
                let (tx, rx) = mpsc::channel();
                let resolve = Arc::clone(&self.backend.resolve);
                let (host, port) = (host.clone(), *port);
                std::thread::Builder::new()
                    .name("orbit-wg-resolve".into())
                    .spawn(move || {
                        let _ = tx.send(resolve(&host, port));
                    })
                    .ok()
                    .map(|_| rx)
            })
            .collect();
        pending
            .into_iter()
            .map(|rx| {
                let Some(rx) = rx else { return Vec::new() };
                match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(Ok(addrs)) => addrs,
                    Ok(Err(err)) => {
                        tracing::debug!(%err, "WireGuard endpoint did not resolve; the engine retries");
                        Vec::new()
                    }
                    Err(_) => {
                        tracing::warn!("WireGuard endpoint lookup timed out; the engine retries");
                        Vec::new()
                    }
                }
            })
            .collect()
    }

    fn start(
        &self,
        id: &str,
        cfg: &WgConfig,
        resolved: &[Vec<SocketAddr>],
    ) -> Result<ActiveTunnel, String> {
        let sys = Arc::clone(&self.backend.sys);
        // Only one Orbit tunnel runs, so any Orbit DNS key now is left from a crash.
        sysnet::remove_stale_dns(sys.as_ref());

        // If a Cluster LAN `listen_port` was saved, bind it at startup so LAN peers can address
        // this Mac immediately; if busy, fall back to the `.conf`'s port so the hub tunnel still
        // comes up cleanly.
        let saved_lan = self.load_lan_peers();
        let (udp, bound_fixed_port) = if let Some(port) = saved_lan.listen_port {
            match (self.backend.bind_socket)(Some(port)) {
                Ok(sock) => (sock, Some(port)),
                Err(err) => {
                    tracing::warn!(%err, port, "could not bind saved Cluster LAN WireGuard listen port; falling back to profile port");
                    (
                        (self.backend.bind_socket)(cfg.interface.listen_port)?,
                        cfg.interface.listen_port,
                    )
                }
            }
        } else {
            (
                (self.backend.bind_socket)(cfg.interface.listen_port)?,
                cfg.interface.listen_port,
            )
        };
        let ipv6 = udp.local_addr().is_ok_and(|a| a.is_ipv6());
        let endpoints: Vec<Option<SocketAddr>> = cfg
            .peers
            .iter()
            .zip(resolved)
            .map(|(p, addrs)| match &p.endpoint {
                Some(Endpoint::Addr(addr)) => Some(*addr),
                // A name that does not resolve now is resolved again by the engine.
                Some(Endpoint::Host(..)) => pick_address(addrs.iter().copied(), ipv6),
                None => None,
            })
            .collect();

        let opened = (self.backend.open_tun)().map_err(|e| format!("open utun: {e}"))?;
        let ifname = opened.name().to_owned();
        if !valid_utun_name(&ifname) {
            return Err(format!("unexpected tunnel interface name {ifname:?}"));
        }

        let endpoint_ips: Vec<Option<IpAddr>> =
            endpoints.iter().map(|e| e.map(|a| a.ip())).collect();
        let bypass: Vec<(IpAddr, String)> = sysnet::captured_endpoints(cfg, &endpoint_ips)
            .into_iter()
            .filter_map(|ip| sysnet::default_gateway(sys.as_ref(), ip).map(|gw| (ip, gw)))
            .collect();
        // On failure `opened` drops here, which destroys the interface.
        let undo = sysnet::apply(sys.as_ref(), sysnet::up_plan(cfg, &ifname, &bypass))?;
        let teardown = Arc::new(Teardown::new(Arc::clone(&sys), undo));

        let (cmd_tx, cmd_rx) = tokio_mpsc::unbounded_channel();
        let handle = Arc::new(TunnelHandle {
            ifname: ifname.clone(),
            cmd_tx,
            sys,
            installed_lan_routes: Mutex::new(BTreeSet::new()),
            probing_routes: Mutex::new(BTreeMap::new()),
        });

        let cancel = CancellationToken::new();
        let thread = std::thread::Builder::new()
            .name(format!("orbit-wg-{ifname}"))
            .spawn({
                let cfg = cfg.clone();
                let cancel = cancel.clone();
                let teardown = Arc::clone(&teardown);
                let id = id.to_owned();
                let resolve = Arc::clone(&self.backend.resolve);
                let bind_socket = Arc::clone(&self.backend.bind_socket);
                let lan_trigger = self.tunnel_up_notify();
                move || {
                    let engine = EngineParts {
                        endpoints,
                        opened,
                        udp,
                        resolve,
                        bind_socket,
                        control: cmd_rx,
                        lan_trigger,
                        bound_fixed_port,
                    };
                    run_engine(&id, &cfg, engine, cancel, &teardown);
                }
            });
        let thread = match thread {
            Ok(thread) => thread,
            Err(e) => {
                teardown.run_once();
                return Err(format!("start WireGuard engine: {e}"));
            }
        };
        Ok(ActiveTunnel {
            id: id.to_owned(),
            handle,
            cancel,
            thread: Some(thread),
            teardown,
        })
    }

    /// Takes the tunnel down and forgets the active network.
    pub fn disconnect(&self) -> Result<(), String> {
        self.supersede();
        let mut slot = self.lock();
        if let Some(mut running) = slot.take() {
            running.stop();
        }
        match fs::remove_file(self.active_file()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("forget active network: {e}")),
        }
    }

    /// Takes the tunnel down when the daemon stops, and keeps the active network so the next start restores it.
    pub fn shutdown(&self) {
        self.supersede();
        let mut slot = self.lock();
        if let Some(mut tunnel) = slot.take() {
            tracing::info!(id = %tunnel.id, interface = %tunnel.handle.ifname, "stopping WireGuard tunnel");
            tunnel.stop();
        }
    }

    /// Captures the network to restore at startup and the current request generation. Call it before the
    /// daemon takes requests, so any connect, disconnect or shutdown after it wins over the restore.
    pub fn begin_restore(&self) -> Option<PendingRestore> {
        let id = self.active_id()?;
        Some(PendingRestore {
            generation: self.active.generation.load(Ordering::SeqCst),
            manager: self.clone(),
            id,
        })
    }
}

/// A startup restore of the active network. It brings the tunnel up only if no request came after it began; a
/// failure keeps the network selected for the next start.
pub struct PendingRestore {
    manager: WireGuardManager,
    id: String,
    generation: u64,
}

impl PendingRestore {
    pub fn run(self) {
        let Self {
            manager,
            id,
            generation,
        } = self;
        match manager.connect_at(&id, generation) {
            Ok(Some(_)) => {}
            Ok(None) => {
                tracing::info!(%id, "startup restore superseded by a newer network request")
            }
            Err(err) => {
                tracing::warn!(%id, %err, "could not restore active WireGuard tunnel on boot");
            }
        }
    }
}

/// The tunnel's UDP socket: dual-stack when the Mac has IPv6, IPv4 only otherwise.
fn bind_udp(port: Option<u16>) -> Result<std::net::UdpSocket, String> {
    let port = port.unwrap_or(0);
    let socket = std::net::UdpSocket::bind((std::net::Ipv6Addr::UNSPECIFIED, port))
        .or_else(|_| std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, port)))
        .map_err(|e| format!("bind WireGuard UDP port {port}: {e}"))?;
    socket
        .set_nonblocking(true)
        .map_err(|e| format!("WireGuard UDP socket: {e}"))?;
    Ok(socket)
}

/// What the engine thread takes over from a connect.
struct EngineParts {
    endpoints: Vec<Option<SocketAddr>>,
    opened: OpenedTun,
    udp: std::net::UdpSocket,
    resolve: Arc<Resolver>,
    bind_socket: Arc<SocketBinder>,
    control: tokio_mpsc::UnboundedReceiver<EngineCommand>,
    lan_trigger: Arc<Notify>,
    bound_fixed_port: Option<u16>,
}

/// The engine thread: its own runtime, so the tunnel runs whatever the caller's context. A fatal device error
/// tears the host setup down at once. The runtime shuts down without waiting for an endpoint lookup still in
/// flight, so stopping a tunnel never waits on DNS.
fn run_engine(
    id: &str,
    cfg: &WgConfig,
    parts: EngineParts,
    cancel: CancellationToken,
    teardown: &Teardown,
) {
    let EngineParts {
        endpoints,
        opened,
        udp,
        resolve,
        bind_socket,
        control,
        lan_trigger,
        bound_fixed_port,
    } = parts;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|rt| {
            let result = rt.block_on(async {
                let tun = opened.into_device()?;
                let udp = tokio::net::UdpSocket::from_std(udp)?;
                Engine::new(cfg, &endpoints, tun, udp)
                    .resolving_with(resolve)
                    .with_control(control, bound_fixed_port, bind_socket, lan_trigger)
                    .run(cancel)
                    .await
            });
            rt.shutdown_background();
            result
        });
    if let Err(err) = result {
        tracing::error!(%id, %err, "WireGuard tunnel stopped");
        teardown.run_once();
    }
}

pub fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
pub(crate) mod tests;
