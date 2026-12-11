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

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::thread::JoinHandle;

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub use config::{parse_interface_address, validate_config};

use config::{Endpoint, WgConfig, parse_config};
use engine::{Engine, pick_address};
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

/// What a tunnel touches on the host: the system commands and the tunnel device.
#[derive(Clone)]
struct Backend {
    sys: Arc<dyn SysNet>,
    open_tun: Arc<TunOpener>,
}

impl Backend {
    fn host() -> Self {
        Self {
            sys: Arc::new(HostSysNet),
            open_tun: Arc::new(|| Utun::open().map(OpenedTun::Utun)),
        }
    }
}

/// The running tunnel of a profile store. Stopping it removes its routes and DNS, then ends the engine, which
/// closes the `utun` socket and so destroys the interface.
#[derive(Debug)]
struct ActiveTunnel {
    id: String,
    ifname: String,
    cancel: CancellationToken,
    thread: Option<JoinHandle<()>>,
    teardown: Arc<Teardown>,
}

impl ActiveTunnel {
    fn stop(&mut self) {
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

type Slot = Arc<Mutex<Option<ActiveTunnel>>>;
type WeakSlot = Weak<Mutex<Option<ActiveTunnel>>>;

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

    fn active_file(&self) -> PathBuf {
        self.dir.join("active")
    }

    fn conf_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.conf"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.name"))
    }

    fn lock(&self) -> MutexGuard<'_, Option<ActiveTunnel>> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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

    /// The `utunN` interface of the running tunnel, if one runs.
    pub fn interface(&self) -> Option<String> {
        self.lock().as_ref().map(|t| t.ifname.clone())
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

    /// Brings network `id` up, replacing any running tunnel. Connecting the running network again restarts it.
    pub fn connect(&self, id: &str) -> Result<(), String> {
        let cfg = self.checked_conf(id)?;
        let mut slot = self.lock();
        let switching = self.active_id().as_deref().is_some_and(|prev| prev != id);
        if let Some(mut old) = slot.take() {
            old.stop();
        }
        if switching {
            let _ = fs::remove_file(self.active_file());
        }
        let tunnel = self.start(id, &cfg)?;
        if let Err(e) = orbit_atomic_file::publish_file(&self.active_file(), id.as_bytes(), 0o600) {
            drop(tunnel);
            return Err(format!("record active network: {e}"));
        }
        tracing::info!(%id, interface = %tunnel.ifname, "WireGuard tunnel up");
        *slot = Some(tunnel);
        Ok(())
    }

    fn start(&self, id: &str, cfg: &WgConfig) -> Result<ActiveTunnel, String> {
        let sys = Arc::clone(&self.backend.sys);
        // Only one Orbit tunnel runs, so any Orbit DNS key now is left from a crash.
        sysnet::remove_stale_dns(sys.as_ref());

        let udp = bind_udp(cfg.interface.listen_port)?;
        let ipv6 = udp.local_addr().is_ok_and(|a| a.is_ipv6());
        let endpoints: Vec<Option<SocketAddr>> = cfg
            .peers
            .iter()
            .map(|p| match &p.endpoint {
                Some(Endpoint::Addr(addr)) => Some(*addr),
                // A name that does not resolve now is resolved again by the engine.
                Some(Endpoint::Host(host, port)) => (host.as_str(), *port)
                    .to_socket_addrs()
                    .ok()
                    .and_then(|addrs| pick_address(addrs, ipv6)),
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
        let teardown = Arc::new(Teardown::new(sys, undo));

        let cancel = CancellationToken::new();
        let thread = std::thread::Builder::new()
            .name(format!("orbit-wg-{ifname}"))
            .spawn({
                let cfg = cfg.clone();
                let cancel = cancel.clone();
                let teardown = Arc::clone(&teardown);
                let id = id.to_owned();
                move || run_engine(&id, &cfg, &endpoints, opened, udp, cancel, &teardown)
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
            ifname,
            cancel,
            thread: Some(thread),
            teardown,
        })
    }

    /// Takes the tunnel down and forgets the active network.
    pub fn disconnect(&self) -> Result<(), String> {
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
        let mut slot = self.lock();
        if let Some(mut tunnel) = slot.take() {
            tracing::info!(id = %tunnel.id, interface = %tunnel.ifname, "stopping WireGuard tunnel");
            tunnel.stop();
        }
    }

    pub fn restore_active(&self) {
        if let Some(id) = self.active_id()
            && let Err(err) = self.connect(&id)
        {
            tracing::warn!(%id, %err, "could not restore active WireGuard tunnel on boot");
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

/// The engine thread: its own runtime, so the tunnel runs whatever the caller's context. A fatal device error
/// tears the host setup down at once.
fn run_engine(
    id: &str,
    cfg: &WgConfig,
    endpoints: &[Option<SocketAddr>],
    opened: OpenedTun,
    udp: std::net::UdpSocket,
    cancel: CancellationToken,
    teardown: &Teardown,
) {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|rt| {
            rt.block_on(async {
                let tun = opened.into_device()?;
                let udp = tokio::net::UdpSocket::from_std(udp)?;
                Engine::new(cfg, endpoints, tun, udp).run(cancel).await
            })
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
mod tests;
