//! Local Unix-socket IPC (`Orbit.app` ↔ `orbit-agent` LaunchDaemon on macOS).

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use orbit_agent::Uplink;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, watch};

use super::app_permissions::{Permission, WriteError};
use super::config::{self, SavedConfig};
use super::devices;
use super::host;
use super::host_remote_control::Supervisor;
use super::sync::MacSync;
use super::wireguard::WireGuardManager;

/// How often an active `Orbit.app` push subscription refreshes live local CPU/Mem/Disk rings.
const SUBSCRIPTION_METRICS_INTERVAL: Duration = Duration::from_secs(3);
/// Keep command stderr small in the Activity history included in every status snapshot.
const ACTIVITY_DETAIL_BYTES: usize = 1024;

#[derive(Debug, Clone, Serialize)]
pub struct ActivityEntry {
    pub id: String,
    pub kind: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub at: DateTime<Utc>,
    pub status: String,
}

pub struct IpcState {
    pub state_dir: String,
    pub started_at: DateTime<Utc>,
    pub saved: Mutex<SavedConfig>,
    /// Whether the agent's connection to its Hub stands, whichever way that goes.
    pub connected: Arc<AtomicBool>,
    /// The agent's way to the Hub, once it has one. It goes along when the agent moves to the message bus.
    pub hub: Arc<RwLock<Option<Uplink>>>,
    pub changed: Arc<Notify>,
    pub sync: Arc<MacSync>,
    // IPC starts before enrollment supplies the supervisor's node identity.
    pub remote_control: std::sync::OnceLock<Arc<Supervisor>>,
    pub(crate) devices: std::sync::OnceLock<Arc<devices::Supervisor>>,
    pub activity: Mutex<Vec<ActivityEntry>>,
    pub wireguard: WireGuardManager,
    pub enroll_tx: watch::Sender<Option<SavedConfig>>,
    /// True while running from a transient legacy version path awaiting fixed-path activation.
    pub awaiting_fixed_path: bool,
}

impl IpcState {
    pub fn record_activity(
        &self,
        kind: &str,
        title: impl Into<String>,
        detail: Option<String>,
        status: &str,
    ) {
        if let Ok(mut list) = self.activity.lock() {
            list.insert(
                0,
                ActivityEntry {
                    id: uuid::Uuid::new_v4().to_string(),
                    kind: kind.into(),
                    title: title.into(),
                    detail,
                    at: Utc::now(),
                    status: status.into(),
                },
            );
            list.truncate(40);
        }
        self.sync.notify_ui();
    }

    fn saved_clone(&self) -> SavedConfig {
        self.saved.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// The agent stored the node's identity `id`.
    pub(super) fn moved(&self, id: &str) {
        let mut saved = self.saved.lock().unwrap_or_else(|e| e.into_inner());
        saved.node_id = Some(id.to_owned());
    }

    fn uplink(&self) -> Option<Uplink> {
        self.hub.read().ok().and_then(|g| g.clone())
    }
}

#[derive(Deserialize)]
struct IpcRequest {
    method: String,
    #[serde(default)]
    params: Value,
}

/// The macOS `admin` group. Its members may administer the Mac.
const ADMIN_GID: u32 = 80;

/// The local accounts that may drive the daemon over the socket.
///
/// Every method changes or reads privileged state (the node's enrollment, the WireGuard tunnel, Homebrew
/// upgrades), so the daemon serves a connection only when its peer is root, the daemon's own account, the user at
/// the console or the enrolled primary user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerPolicy {
    daemon: u32,
    console: Option<u32>,
    owner: Option<u32>,
}

impl PeerPolicy {
    fn current(state: &IpcState) -> Self {
        Self {
            daemon: host::effective_uid(),
            console: host::console_uid(),
            owner: state
                .saved_clone()
                .primary_user
                .as_deref()
                .and_then(|name| host::resolve_unprivileged_user(name).ok())
                .map(|user| user.uid),
        }
    }

    fn allows(self, peer: u32) -> bool {
        peer == 0 || peer == self.daemon || self.console == Some(peer) || self.owner == Some(peer)
    }
}

/// Exclusive single-instance advisory lock for the local IPC socket.
#[derive(Debug)]
pub struct IpcLock {
    file: File,
}

impl Drop for IpcLock {
    fn drop(&mut self) {
        // Explicitly unlock before closing so a concurrent `fork()`+`exec()` in another thread
        // cannot transiently extend the `flock` past this guard's drop.
        let _ = self.file.unlock();
    }
}

/// Bound local IPC socket paired with its exclusive advisory lock file.
///
/// Keeping `lock` open for the life of the listener prevents a second `orbit-agent` from unlinking
/// or taking over a live socket; the kernel releases the lock automatically if the daemon exits.
#[derive(Debug)]
pub struct IpcListener {
    listener: UnixListener,
    lock: IpcLock,
}

impl IpcListener {
    /// Splits the bound socket from its exclusive lock file so the daemon can keep the lock held
    /// while tearing down its WireGuard tunnel after stopping IPC acceptance.
    pub fn into_parts(self) -> (UnixListener, IpcLock) {
        (self.listener, self.lock)
    }
}

fn lock_path(socket_path: &Path) -> PathBuf {
    let mut path = socket_path.as_os_str().to_os_string();
    path.push(".lock");
    PathBuf::from(path)
}

/// Binds the IPC socket exclusively and limits who may open it. Refuses to start when another
/// `orbit-agent` already holds the socket (either via its lock file or by actively listening), and
/// stops the daemon if socket permissions cannot be restricted.
///
/// # Errors
///
/// Returns an error if another daemon already owns `socket_path`, if the socket cannot be bound, or
/// if restricting socket permissions fails.
pub fn bind(socket_path: &Path) -> anyhow::Result<IpcListener> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let lock_file_path = lock_path(socket_path);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_file_path)
        .with_context(|| format!("open {}", lock_file_path.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            anyhow::bail!(
                "another orbit-agent is already running on {}",
                socket_path.display()
            );
        }
        Err(TryLockError::Error(err)) => {
            return Err(err).with_context(|| format!("lock {}", lock_file_path.display()));
        }
    }
    // Also detect an older daemon that bound the socket without a companion lock file.
    match StdUnixStream::connect(socket_path) {
        Ok(_) => {
            anyhow::bail!(
                "another orbit-agent is already listening on {}",
                socket_path.display()
            );
        }
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) => {}
        Err(err) => {
            return Err(err).with_context(|| format!("probe existing {}", socket_path.display()));
        }
    }
    match std::fs::remove_file(socket_path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("remove stale {}", socket_path.display()));
        }
    }
    let listener = UnixListener::bind(socket_path)
        .with_context(|| format!("bind {}", socket_path.display()))?;
    if let Err(err) = restrict_socket(socket_path, host::is_root()) {
        drop(listener);
        let _ = std::fs::remove_file(socket_path);
        return Err(err);
    }
    tracing::info!(path = %socket_path.display(), "local IPC listening");
    Ok(IpcListener {
        listener,
        lock: IpcLock { file: lock },
    })
}

/// The root LaunchDaemon's socket is `root:admin` mode `0660`, so `Orbit.app` of an administrator can connect. A
/// daemon started by a developer keeps the socket to that account (`0600`).
fn restrict_socket(socket_path: &Path, root_daemon: bool) -> anyhow::Result<()> {
    let mode = if root_daemon {
        std::os::unix::fs::chown(socket_path, Some(0), Some(ADMIN_GID))
            .with_context(|| format!("set owner of {}", socket_path.display()))?;
        0o660
    } else {
        0o600
    };
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("set permissions of {}", socket_path.display()))
}

#[cfg(test)]
pub async fn serve(ipc: IpcListener, state: Arc<IpcState>) -> anyhow::Result<()> {
    serve_with(ipc, state, PeerPolicy::current).await
}

pub async fn serve_listener(listener: UnixListener, state: Arc<IpcState>) -> anyhow::Result<()> {
    serve_listener_with(listener, state, PeerPolicy::current).await
}

#[cfg(test)]
async fn serve_with(
    ipc: IpcListener,
    state: Arc<IpcState>,
    policy: fn(&IpcState) -> PeerPolicy,
) -> anyhow::Result<()> {
    let (listener, _lock) = ipc.into_parts();
    serve_listener_with(listener, state, policy).await
}

async fn serve_listener_with(
    listener: UnixListener,
    state: Arc<IpcState>,
    policy: fn(&IpcState) -> PeerPolicy,
) -> anyhow::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            let policy = {
                let s = state.clone();
                tokio::task::spawn_blocking(move || policy(&s)).await
            };
            let allowed = match (&policy, stream.peer_cred()) {
                (Ok(policy), Ok(cred)) => {
                    let allowed = policy.allows(cred.uid());
                    if !allowed {
                        tracing::warn!(uid = cred.uid(), "refused local IPC peer");
                    }
                    allowed
                }
                (_, Err(err)) => {
                    tracing::warn!(%err, "could not read local IPC peer credentials");
                    false
                }
                (Err(err), _) => {
                    tracing::warn!(%err, "could not read the local IPC peer policy");
                    false
                }
            };
            if allowed {
                serve_peer(stream, state).await;
            } else {
                refuse_peer(stream).await;
            }
        });
    }
}

async fn refuse_peer(mut stream: UnixStream) {
    let resp =
        json!({"ok": false, "error": "unauthorized: this account may not control orbit-agent"});
    if let Ok(mut bytes) = serde_json::to_vec(&resp) {
        bytes.push(b'\n');
        let _ = stream.write_all(&bytes).await;
    }
}

async fn serve_peer(stream: UnixStream, state: Arc<IpcState>) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let req = match serde_json::from_str::<IpcRequest>(&line) {
            Ok(req) => req,
            Err(e) => {
                let resp = json!({"ok": false, "error": format!("invalid json: {e}")});
                if write_json_line(&mut writer, &resp).await.is_err() {
                    break;
                }
                continue;
            }
        };
        if req.method == "subscribe" {
            serve_subscription(&mut writer, state).await;
            break;
        }
        let resp = handle(state.clone(), req).await;
        if write_json_line(&mut writer, &resp).await.is_err() {
            break;
        }
    }
}

async fn write_json_line(writer: &mut OwnedWriteHalf, value: &Value) -> io::Result<()> {
    let mut bytes =
        serde_json::to_vec(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await
}

/// Streams live snapshot updates over a persistent local IPC connection whenever tools, processes,
/// activity, enrollment, or connectivity change, plus a periodic local CPU/Mem/Disk refresh while
/// subscribed.
async fn serve_subscription(writer: &mut OwnedWriteHalf, state: Arc<IpcState>) {
    let mut rx = state.sync.subscribe();
    let mut metrics_tick = tokio::time::interval(SUBSCRIPTION_METRICS_INTERVAL);
    metrics_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // First tick fires immediately; consume it after sending the initial snapshot.
    metrics_tick.tick().await;

    loop {
        let state_for_snap = Arc::clone(&state);
        let Ok(payload) =
            tokio::task::spawn_blocking(move || snapshot_event_json(&state_for_snap)).await
        else {
            break;
        };
        if write_json_line(writer, &payload).await.is_err() {
            break;
        }
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            _ = metrics_tick.tick() => {}
        }
    }
}

fn status_json(state: &IpcState) -> Value {
    let saved = state.saved_clone();
    // Local files only: status answers whether or not the tunnel, its DNS or a startup restore is ready. The
    // address is the selected profile's; with none selected there is no reliable Orbit address to report.
    let networks = state.wireguard.list();
    let ip = networks
        .iter()
        .find(|n| n.active)
        .and_then(|n| n.ip.clone());
    let activity = state.activity.lock().map(|g| g.clone()).unwrap_or_default();
    json!({
        "enrolled": saved.node.is_some() && config::nats_key_path(&state.state_dir).exists(),
        "online": state.connected.load(Ordering::Relaxed),
        "node": saved.node.unwrap_or_else(host::local_hostname),
        "ip": ip,
        "version": env!("CARGO_PKG_VERSION"),
        "started_at": state.started_at,
        "os": "macos",
        "arch": std::env::consts::ARCH,
        "os_version": host::os_version(),
        "metrics": host::host_metrics_summary(),
        "auto_maintain": saved.auto_maintain,
        "networks": networks,
        "remote_control": state.remote_control.get().map(|s| s.snapshot()).unwrap_or_default(),
        "devices": state.devices.get().map(|s| s.snapshot()).unwrap_or_default(),
        "app_permissions": state.sync.permissions.snapshot(),
        "activity": activity,
    })
}

fn snapshot_event_json(state: &IpcState) -> Value {
    let snapshot = state.sync.snapshot();
    json!({
        "ok": true,
        "event": "snapshot",
        "data": {
            "status": status_json(state),
            "tools": snapshot.tools,
            "processes": snapshot.processes,
            "updates_checked_at": snapshot.updates_checked_at,
        }
    })
}

/// A refused request: the text `Orbit.app` shows, and a code where the cause has one.
#[derive(Debug, PartialEq, Eq)]
struct IpcError {
    message: String,
    code: Option<&'static str>,
}

impl From<String> for IpcError {
    fn from(message: String) -> Self {
        Self {
            message,
            code: None,
        }
    }
}

impl From<&str> for IpcError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl From<WriteError> for IpcError {
    fn from(error: WriteError) -> Self {
        Self {
            message: error.to_string(),
            code: matches!(error, WriteError::AppManagement(_)).then(|| error.code()),
        }
    }
}

async fn handle(state: Arc<IpcState>, req: IpcRequest) -> Value {
    let is_upgrade = req.method == "tools.upgrade";
    match handle_inner(Arc::clone(&state), req).await {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(error) => {
            if is_upgrade {
                let detail = orbit_redact::redact_tail_bytes(&error.message, ACTIVITY_DETAIL_BYTES);
                state.record_activity("update", "Tool upgrade failed", Some(detail), "error");
            }
            let mut answer = json!({ "ok": false, "error": error.message });
            if let Some(code) = error.code {
                answer["error_code"] = json!(code);
            }
            answer
        }
    }
}

async fn handle_inner(state: Arc<IpcState>, req: IpcRequest) -> Result<Value, IpcError> {
    match req.method.as_str() {
        "tools.scan" | "tools.check_updates" => {
            let manual = req.method == "tools.check_updates"
                || req.params["manual"].as_bool().unwrap_or(false);
            if !manual || state.awaiting_fixed_path {
                let snap = state.sync.snapshot();
                return Ok(json!({
                    "tools": snap.tools,
                    "processes": snap.processes,
                    "updates_checked_at": snap.updates_checked_at,
                }));
            }
            if let Some(hub) = state.uplink()
                && let Err(err) = state.sync.sync_policy_from_hub(&hub).await
            {
                tracing::debug!(%err, "policy refresh skipped; using cached policy");
            }
            let sync = Arc::clone(&state.sync);
            let primary_user = state.saved_clone().primary_user;
            let snap = tokio::task::spawn_blocking(move || {
                sync.refresh_observed_blocking(
                    primary_user.as_deref(),
                    host::ScanMode::WithOutdated,
                )
            })
            .await
            .map_err(|e| format!("panic: {e}"))??;
            let outdated = snap.tools.iter().filter(|t| t.outdated).count();
            state.changed.notify_one();
            state.record_activity(
                "scan",
                "Checked for updates",
                Some(format!("{} tools · {outdated} outdated", snap.tools.len())),
                "ok",
            );
            Ok(json!({
                "tools": snap.tools,
                "processes": snap.processes,
                "updates_checked_at": snap.updates_checked_at,
            }))
        }
        "tools.upgrade" => {
            if state.awaiting_fixed_path {
                return Err(
                    "orbit-agent fixed-path activation is pending; finish agent update before running tool upgrades"
                        .into(),
                );
            }
            let names: Vec<String> = req.params["names"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mutation_lock = state.sync.mutation_lock();
            let _guard = mutation_lock.lock().await;
            let managed = state.sync.managed_inventory();
            let current_snapshot = state.sync.snapshot();
            let primary_user = state.saved_clone().primary_user;
            let sync = Arc::clone(&state.sync);
            let (upgraded, out) = tokio::task::spawn_blocking(move || {
                let resolved = host::resolve_managed_upgrades(
                    &names,
                    &current_snapshot.tools,
                    &managed.tools,
                )?;
                let user = primary_user.as_deref();
                let mut outputs = Vec::with_capacity(resolved.len());
                for (manager, package) in &resolved {
                    outputs.push(sync.permissions.observe_write(user, manager, package, || {
                        host::upgrade_tool(user, manager, package)
                    })?);
                }
                let out = outputs.join("\n");
                let labels: Vec<String> = resolved
                    .into_iter()
                    .map(|(m, p)| format!("{m}:{p}"))
                    .collect();
                Ok::<_, IpcError>((labels, out))
            })
            .await
            .map_err(|e| format!("panic: {e}"))??;
            if !upgraded.is_empty() {
                let sync = Arc::clone(&state.sync);
                let primary_user = state.saved_clone().primary_user;
                let _ = tokio::task::spawn_blocking(move || {
                    sync.refresh_observed_blocking(
                        primary_user.as_deref(),
                        host::ScanMode::WithOutdated,
                    )
                })
                .await;
                state.changed.notify_one();
                state.record_activity("update", "Updated tools", None, "ok");
            }
            Ok(json!({ "upgraded": upgraded, "output": out.trim() }))
        }
        "process.start" | "process.stop" | "process.restart" => {
            if state.awaiting_fixed_path {
                return Err(
                    "orbit-agent fixed-path activation is pending; finish agent update before controlling Homebrew services"
                        .into(),
                );
            }
            let verb = req
                .method
                .strip_prefix("process.")
                .unwrap_or("restart")
                .to_owned();
            let label = req.params["label"]
                .as_str()
                .ok_or("params.label is required")?
                .to_owned();
            let mutation_lock = state.sync.mutation_lock();
            let _guard = mutation_lock.lock().await;
            let managed = state.sync.managed_inventory();
            host::resolve_managed_process(&label, &managed.processes)?;
            let primary_user = state.saved_clone().primary_user;
            let label_for_cmd = label.clone();
            let verb_for_cmd = verb.clone();
            let out = tokio::task::spawn_blocking(move || {
                host::control_process(primary_user.as_deref(), &label_for_cmd, &verb_for_cmd)
            })
            .await
            .map_err(|e| format!("panic: {e}"))??;
            let sync = Arc::clone(&state.sync);
            let primary_user = state.saved_clone().primary_user;
            let _ = tokio::task::spawn_blocking(move || {
                sync.refresh_observed_blocking(primary_user.as_deref(), host::ScanMode::LocalOnly)
            })
            .await;
            let past = match verb.as_str() {
                "start" => "Started",
                "stop" => "Stopped",
                _ => "Restarted",
            };
            state.changed.notify_one();
            state.record_activity("restart", format!("{past} {label}"), None, "ok");
            Ok(json!({ "label": label, "output": out.trim() }))
        }
        // "Allow" in `Orbit.app` Settings: the only thing that tests App Management or lets macOS ask for Automation.
        "permissions.request" | "permissions.read_automation" => {
            if state.awaiting_fixed_path {
                return Err(
                    "orbit-agent fixed-path activation is pending; finish agent update before granting permissions"
                        .into(),
                );
            }
            tokio::task::spawn_blocking(move || {
                let primary_user = state.saved_clone().primary_user;
                let permissions = &state.sync.permissions;
                let snapshot = if req.method == "permissions.request" {
                    let permission = Permission::deserialize(&req.params["permission"])
                        .map_err(|_| "params.permission must be app_management or automation")?;
                    permissions.request(permission, primary_user.as_deref())?
                } else {
                    permissions.refresh_automation(primary_user.as_deref())
                };
                Ok(json!({ "app_permissions": snapshot }))
            })
            .await
            .map_err(|e| format!("panic: {e}"))?
        }
        "enroll" => {
            let mut req = req;
            name_identity(&state, &mut req).await?;
            tokio::task::spawn_blocking(move || handle_sync(&state, &req))
                .await
                .map_err(|e| format!("panic: {e}"))?
                .map_err(IpcError::from)
        }
        _ => tokio::task::spawn_blocking(move || handle_sync(&state, &req))
            .await
            .map_err(|e| format!("panic: {e}"))?
            .map_err(IpcError::from),
    }
}

/// Adds the node's identity to an enrollment that names none, as an earlier Orbit.app asks for it: the Hub says it to the
/// node's own address. A Hub from before identities knows none, and the agent then is its name.
async fn name_identity(state: &IpcState, req: &mut IpcRequest) -> Result<(), String> {
    let asks = req.params["node_id"].is_null() && state.saved_clone().node.is_none();
    let Some(node) = req.params["node"].as_str().filter(|_| asks) else {
        return Ok(());
    };
    let address = super::context::wireguard_ip(&state.wireguard).map(std::net::IpAddr::V4);
    let hub = orbit_agent::conn_guest::register::HUB_URL;
    if let Some(id) = orbit_agent::identity::whoami(hub, address, node).await? {
        req.params["node_id"] = json!(id);
    }
    Ok(())
}

/// What an enrollment says about how the Mac reaches its Hub, and the node's one private key. It has no `Debug`.
struct HubAccess<'a> {
    nats_url: Option<&'a str>,
    hub_url: Option<&'a str>,
    hub_public_key: Option<String>,
    seed: &'a str,
}

impl<'a> HubAccess<'a> {
    /// Reads what the Hub answered. An answer with a NATS address and `nats_seed` needs nothing more, which is all that a
    /// Hub from before `hub_url` and `node_seed` says. Any other needs `hub_url`, `hub_public_key` and `node_seed`. No
    /// error repeats a value.
    fn read(params: &'a Value) -> Result<Self, String> {
        let text = |name: &str| match &params[name] {
            Value::Null => Ok(None),
            value => value
                .as_str()
                .filter(|s| !s.is_empty())
                .map(Some)
                .ok_or_else(|| format!("params.{name} must be a nonempty string")),
        };
        let (nats_url, nats_seed) = (text("nats_url")?, text("nats_seed")?);
        let (hub_url, node_seed) = (text("hub_url")?, text("node_seed")?);
        let hub_public_key = text("hub_public_key")?
            .map(|key| {
                orbit_proto::bulk::parse_hub_key(key)
                    .map(|key| orbit_proto::bulk::encode_hub_key(&key))
                    .ok_or("params.hub_public_key must be the Hub's public key")
            })
            .transpose()?;
        if nats_seed.is_some() && node_seed.is_some() && nats_seed != node_seed {
            return Err("params.node_seed and params.nats_seed must be the same key".into());
        }
        if nats_url.is_none() || nats_seed.is_none() {
            for (name, named) in [
                ("hub_url", hub_url.is_some()),
                ("hub_public_key", hub_public_key.is_some()),
                ("node_seed", node_seed.is_some()),
            ] {
                if !named {
                    return Err(format!(
                        "params.{name} is required without params.nats_url and params.nats_seed"
                    ));
                }
            }
        }
        Ok(Self {
            nats_url,
            hub_url,
            hub_public_key,
            seed: node_seed
                .or(nats_seed)
                .ok_or("params.node_seed is required")?,
        })
    }
}

fn handle_sync(state: &IpcState, req: &IpcRequest) -> Result<Value, String> {
    match req.method.as_str() {
        "status" => Ok(status_json(state)),
        "enroll" => {
            let node = req.params["node"]
                .as_str()
                .filter(|s| orbit_proto::is_subject_token(s))
                .ok_or("params.node must be a valid node name")?
                .to_owned();
            let access = HubAccess::read(&req.params)?;
            let subject_prefix = req.params["subject_prefix"]
                .as_str()
                .filter(|s| orbit_proto::is_subject_token(s))
                .unwrap_or(orbit_proto::DEFAULT_SUBJECT_PREFIX)
                .to_owned();
            let user = req.params["primary_user"]
                .as_str()
                .ok_or("params.primary_user is required")?;
            let node_id = match &req.params["node_id"] {
                Value::Null => None,
                id => Some(
                    id.as_str()
                        .filter(|id| orbit_proto::identity::is_node_id(id))
                        .ok_or("params.node_id must be the node's UUID")?
                        .to_owned(),
                ),
            };
            let account = host::resolve_unprivileged_user(user)?;
            let updated = {
                let mut saved = state.saved.lock().map_err(|_| "config lock poisoned")?;
                if saved.node.is_some() {
                    return Err("daemon is already enrolled".into());
                }
                let updated = SavedConfig {
                    node: Some(node.clone()),
                    node_id,
                    nats_url: access.nats_url.map(str::to_owned),
                    hub_url: access.hub_url.map(str::to_owned),
                    subject_prefix: Some(subject_prefix),
                    primary_user: Some(account.name),
                    // Without one, the next converge pins it.
                    hub_public_key: access.hub_public_key,
                    auto_maintain: saved.auto_maintain,
                    ci_scaleset: saved.ci_scaleset.clone(),
                };
                let updated = config::save_settings(&state.state_dir, updated, || {
                    config::write_nats_seed(&state.state_dir, access.seed).map(drop)
                })?;
                *saved = updated.clone();
                updated
            };
            let _ = state.enroll_tx.send(Some(updated));
            state.record_activity("enroll", format!("Enrolled as {node}"), None, "ok");
            Ok(json!({ "enrolled": true, "node": node }))
        }
        "settings.set_auto_maintain" => {
            let enabled = req.params["enabled"]
                .as_bool()
                .ok_or("params.enabled must be a boolean")?;
            let mut saved = state.saved.lock().map_err(|_| "config lock poisoned")?;
            let updated = SavedConfig {
                auto_maintain: enabled,
                // The config file has the last word on them.
                hub_public_key: None,
                node_id: None,
                hub_url: None,
                ..saved.clone()
            };
            *saved = config::save_settings(&state.state_dir, updated, || Ok(()))?;
            drop(saved);
            state.sync.notify_ui();
            Ok(json!({ "auto_maintain": enabled }))
        }
        "networks.list" => Ok(json!({ "networks": state.wireguard.list() })),
        "networks.import" => {
            let id = req.params["id"].as_str().unwrap_or("");
            let name = req.params["name"].as_str();
            let cfg = req.params["config"].as_str().unwrap_or("");
            state.wireguard.import(id, name, cfg)?;
            state.sync.notify_ui();
            Ok(json!({ "imported": id }))
        }
        "networks.connect" => {
            let id = req.params["id"].as_str().unwrap_or("");
            let ifname = state.wireguard.connect(id)?;
            state.record_activity(
                "reconnect",
                format!("Connected to {id} on {ifname}"),
                None,
                "ok",
            );
            Ok(json!({ "active": id }))
        }
        "networks.disconnect" => {
            state.wireguard.disconnect()?;
            state.sync.notify_ui();
            Ok(json!({ "active": null }))
        }
        other => Err(format!("unknown ipc method: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt as _;

    use super::*;

    fn state(dir: &Path) -> Arc<IpcState> {
        state_with(dir, WireGuardManager::new(dir))
    }

    fn state_with(dir: &Path, wireguard: WireGuardManager) -> Arc<IpcState> {
        let sync = Arc::new(MacSync::new(dir.to_string_lossy()));
        state_with_sync(dir, wireguard, sync)
    }

    fn state_with_sync(
        dir: &Path,
        wireguard: WireGuardManager,
        sync: Arc<MacSync>,
    ) -> Arc<IpcState> {
        let (enroll_tx, _) = watch::channel(None);
        let state_dir = dir.to_string_lossy().into_owned();
        Arc::new(IpcState {
            state_dir,
            started_at: Utc::now(),
            saved: Mutex::new(SavedConfig::default()),
            connected: Arc::new(AtomicBool::new(false)),
            hub: Arc::new(RwLock::new(None)),
            changed: Arc::new(Notify::new()),
            sync,
            remote_control: Default::default(),
            devices: Default::default(),
            activity: Mutex::new(Vec::new()),
            wireguard,
            enroll_tx,
            awaiting_fixed_path: false,
        })
    }

    /// Sends one unknown method and returns the daemon's whole answer, read to the end of the connection.
    async fn call(socket: &Path) -> Vec<Value> {
        let mut stream = UnixStream::connect(socket).await.unwrap();
        stream.write_all(b"{\"method\":\"nope\"}\n").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut lines = BufReader::new(stream).lines();
        let mut answers = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            answers.push(serde_json::from_str(&line).unwrap());
        }
        answers
    }

    /// Generous IPC deadline for loaded CI runners; blocking on a stalled lookup still deadlocks.
    const TEST_IPC_DEADLINE: Duration = Duration::from_secs(15);

    /// Sends one request over the socket, as `AgentClient` does, and returns the answer and how long it took.
    async fn request(socket: &Path, method: &str, params: Value) -> (Value, Duration) {
        let started = std::time::Instant::now();
        let mut stream = UnixStream::connect(socket).await.unwrap();
        let mut line = serde_json::to_vec(&json!({"method": method, "params": params})).unwrap();
        line.push(b'\n');
        stream.write_all(&line).await.unwrap();
        let mut lines = BufReader::new(stream).lines();
        let answer = tokio::time::timeout(TEST_IPC_DEADLINE, lines.next_line())
            .await
            .unwrap_or_else(|_| panic!("{method} missed the IPC deadline"))
            .unwrap()
            .unwrap();
        (serde_json::from_str(&answer).unwrap(), started.elapsed())
    }

    /// Status reads local state only: neither a stalled endpoint lookup nor a held tunnel slot delays it, and
    /// with no network selected it reports no address rather than probing for one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn status_answers_within_the_swift_deadline_while_a_lookup_stalls() {
        use super::super::wireguard::tests::{StalledResolver, named_network};

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("agent.sock");
        let stall = Arc::new(StalledResolver::default());
        let (wg, _sys, _ends) = WireGuardManager::mock_with_resolver_for_test(
            dir.path(),
            stall.resolver("192.0.2.10:51820".parse().unwrap()),
        );
        wg.import("home", Some("Home"), &named_network("10.44.0.6"))
            .unwrap();
        let st = state_with(dir.path(), wg.clone());
        tokio::spawn(serve(bind(&socket).unwrap(), Arc::clone(&st)));

        // Disconnected, with a lookup stalled: status answers at once, every time, and claims no address.
        let connect = tokio::spawn({
            let socket = socket.clone();
            async move { request(&socket, "networks.connect", json!({"id": "home"})).await }
        });
        tokio::task::spawn_blocking({
            let stall = Arc::clone(&stall);
            move || stall.wait_for_call()
        })
        .await
        .unwrap();
        for _ in 0..5 {
            let (status, took) = request(&socket, "status", json!({})).await;
            assert_eq!(status["ok"], true, "{status}");
            assert_eq!(status["data"]["ip"], Value::Null, "no network is active");
            assert_eq!(status["data"]["networks"][0]["active"], false);
            assert!(took < Duration::from_secs(5), "status took {took:?}");
        }

        // A connect that holds the tunnel slot does not delay status either.
        {
            let _held = wg.hold_slot_for_test();
            let (status, took) = request(&socket, "status", json!({})).await;
            assert_eq!(status["ok"], true, "{status}");
            assert!(took < Duration::from_secs(5), "status took {took:?}");
        }

        // Once the endpoint resolves, the connect finishes and status reports the active network.
        stall.release();
        let (connected, _) = connect.await.unwrap();
        assert_eq!(connected["data"]["active"], "home", "{connected}");
        let (status, _) = request(&socket, "status", json!({})).await;
        assert_eq!(status["data"]["ip"], "10.44.0.6");
        assert_eq!(status["data"]["networks"][0]["active"], true);
        assert!(
            st.activity.lock().unwrap()[0]
                .title
                .starts_with("Connected to home on utun"),
            "connect records its interface"
        );
    }

    /// Status names the node as it was enrolled, and a Mac with no saved name by its own host name.
    #[tokio::test]
    async fn status_names_the_saved_node_or_else_this_host() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("agent.sock");
        let st = state(dir.path());
        tokio::spawn(serve(bind(&socket).unwrap(), Arc::clone(&st)));

        let (status, _) = request(&socket, "status", json!({})).await;
        assert_eq!(status["data"]["node"], host::local_hostname(), "{status}");

        st.saved.lock().unwrap().node = Some("saved-node".into());
        let (status, _) = request(&socket, "status", json!({})).await;
        assert_eq!(status["data"]["node"], "saved-node", "{status}");
    }

    /// `Orbit.app` sees what the agent observed. Only its "Allow" tests App Management or lets macOS prompt.
    #[tokio::test]
    async fn permissions_reach_the_app_and_only_allow_tests_them() {
        use super::super::app_permissions::{Access, tests::FakeProbe};

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let app = dir.path().join("Rex.app");
        std::fs::create_dir(&app).unwrap();
        let probe = FakeProbe {
            guarded: vec![app],
            write_error: Some(libc::EPERM),
            automation: Some(Access::Allowed),
            ..FakeProbe::default()
        };
        let sync = probe.sync(&dir.path().to_string_lossy());
        let st = state_with_sync(dir.path(), WireGuardManager::new(dir.path()), sync);
        let socket = dir.path().join("agent.sock");
        tokio::spawn(serve(bind(&socket).unwrap(), Arc::clone(&st)));
        let permissions = |answer: Value| answer["data"]["app_permissions"].clone();
        let shown = |app_management: &str, automation: &str| json!({"app_management": app_management, "automation": automation});

        let (status, _) = request(&socket, "status", json!({})).await;
        assert_eq!(permissions(status), shown("unknown", "unknown"));
        let (scan, _) = request(&socket, "tools.scan", json!({})).await;
        assert_eq!(scan["ok"], true, "{scan}");
        assert_eq!(
            snapshot_event_json(&st)["data"]["status"]["app_permissions"],
            shown("unknown", "unknown")
        );
        assert!(probe.calls().is_empty(), "reads ask macOS nothing");

        let (read, _) = request(&socket, "permissions.read_automation", json!({})).await;
        assert_eq!(permissions(read), shown("unknown", "allowed"));
        assert_eq!(probe.calls(), ["read"]);

        let allow = json!({"permission": "app_management"});
        let (denied, _) = request(&socket, "permissions.request", allow).await;
        assert_eq!(permissions(denied), shown("denied", "allowed"));
        assert_eq!(probe.calls(), ["write"]);
        let (status, _) = request(&socket, "status", json!({})).await;
        assert_eq!(permissions(status), shown("denied", "allowed"));

        let (refused, _) = request(&socket, "permissions.request", json!({})).await;
        assert_eq!(refused["ok"], false);
        assert!(probe.calls().is_empty());
    }

    #[test]
    fn only_the_first_valid_enrollment_can_store_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let enrolled = state.enroll_tx.subscribe();
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        let mut req = IpcRequest {
            method: "enroll".into(),
            params: json!({"node": "mac", "nats_url": "nats://hub.orbit", "nats_seed": seed}),
        };
        let key = config::nats_key_path(&state.state_dir);
        for user in [
            Value::Null,
            json!("root"),
            json!("#0"),
            json!("orbit-no-such-account"),
        ] {
            req.params["primary_user"] = user;
            assert!(handle_sync(&state, &req).is_err());
            assert!(!key.exists());
            assert!(!config::config_path(&state.state_dir).exists());
            assert!(enrolled.borrow().is_none());
        }

        req.params["primary_user"] = json!("daemon");
        handle_sync(&state, &req).unwrap();
        let original = config::load(&state.state_dir).unwrap();
        assert_eq!(original.primary_user.as_deref(), Some("daemon"));
        assert_eq!(original.node.as_deref(), Some("mac"));
        assert_eq!(*enrolled.borrow(), Some(original.clone()));

        req.params["node"] = json!("another-mac");
        req.params["primary_user"] = json!("nobody");
        req.params["nats_seed"] = json!(nkeys::KeyPair::new_user().seed().unwrap());
        assert_eq!(
            handle_sync(&state, &req).unwrap_err(),
            "daemon is already enrolled"
        );
        assert_eq!(state.saved_clone(), original);
        assert_eq!(config::load(&state.state_dir).unwrap(), original);
        assert_eq!(std::fs::read_to_string(key).unwrap().trim(), seed);
        assert_eq!(*enrolled.borrow(), Some(original));
    }

    /// An enrollment stores the Hub key it names, and works without one. A key that is malformed, or another than the one
    /// this Mac pinned, stores nothing.
    #[test]
    fn an_enrollment_pins_the_hub_key_it_names_and_never_replaces_one() {
        let (one, two) = ("A".repeat(43), format!("B{}", "A".repeat(42)));
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        let enroll = |state: &IpcState, key: Option<Value>| {
            let mut params = json!({"node": "mac", "nats_url": "nats://hub.orbit", "nats_seed": seed,
                "primary_user": "daemon"});
            if let Some(key) = key {
                params["hub_public_key"] = key;
            }
            let method = "enroll".into();
            handle_sync(state, &IpcRequest { method, params })
        };
        for (held, named, stored) in [
            (None, None, Some(None)),
            (None, Some(Value::Null), Some(None)),
            (None, Some(json!(one)), Some(Some(&one))),
            (Some(&one), None, Some(Some(&one))),
            (Some(&one), Some(json!(one)), Some(Some(&one))),
            (Some(&one), Some(json!(two)), None),
            (None, Some(json!("short")), None),
            (None, Some(json!(7)), None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let state = state(dir.path());
            if let Some(held) = held {
                config::save_hub_key(&state.state_dir, held).unwrap();
            }
            let before = config::load(&state.state_dir).unwrap();
            let enrolled = state.enroll_tx.subscribe();
            let answer = enroll(&state, named.clone());
            let after = config::load(&state.state_dir).unwrap();
            let seeded = config::nats_key_path(&state.state_dir).exists();
            let Some(key) = stored else {
                answer.unwrap_err();
                assert_eq!((after, seeded), (before, false), "{named:?}");
                assert_eq!(state.saved_clone(), SavedConfig::default());
                assert!(enrolled.borrow().is_none());
                continue;
            };
            answer.unwrap();
            assert!(seeded);
            assert_eq!(after.nats_url.as_deref(), Some("nats://hub.orbit"));
            assert_eq!(after.hub_public_key.as_ref(), key, "{held:?} {named:?}");
            assert_eq!(*enrolled.borrow(), Some(after));
        }
    }

    /// An enrollment stores the identity it names, and nothing for one that is none.
    #[test]
    fn an_enrollment_stores_the_nodes_identity() {
        let id = "7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11";
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        for (named, stored) in [
            (Value::Null, Some(None)),
            (json!(id), Some(Some(id))),
            (json!("mac"), None),
            (json!(7), None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let state = state(dir.path());
            let params = json!({"node": "mac", "node_id": named, "nats_url": "nats://hub.orbit",
                "nats_seed": seed, "primary_user": "daemon"});
            let method = "enroll".into();
            let answer = handle_sync(&state, &IpcRequest { method, params });
            let after = config::load(&state.state_dir).unwrap();
            let Some(expected) = stored else {
                assert!(!answer.unwrap_err().contains(&seed));
                assert_eq!(after, SavedConfig::default());
                assert!(!config::nats_key_path(&state.state_dir).exists());
                continue;
            };
            answer.unwrap();
            assert_eq!(after.node_id.as_deref(), expected);
            assert_eq!(after.node.as_deref(), Some("mac"));
        }
    }

    const NODE_ID: &str = "7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11";

    /// `base` with each member of `changes` set, or taken out where it is null.
    fn with(base: &Value, changes: Value) -> Value {
        let mut params = base.clone();
        for (name, value) in changes.as_object().unwrap() {
            if value.is_null() {
                params.as_object_mut().unwrap().remove(name);
            } else {
                params[name] = value.clone();
            }
        }
        params
    }

    /// An enrollment with a NATS address and a bus address, as the Hub answers it today.
    fn mixed_enrollment(seed: &str) -> Value {
        json!({"node": "mac", "node_id": NODE_ID, "subject_prefix": "orbit", "primary_user": "daemon",
            "nats_url": "nats://10.6.0.1:4222", "nats_seed": seed,
            "hub_url": "https://hub.example.com:8443", "hub_public_key": "A".repeat(43), "node_seed": seed})
    }

    fn enroll(state: &IpcState, params: Value) -> Result<Value, String> {
        let method = "enroll".into();
        handle_sync(state, &IpcRequest { method, params })
    }

    /// Every file directly in the state folder, with its mode and content.
    fn files(state: &IpcState) -> Vec<(PathBuf, u32, Vec<u8>)> {
        let mut files: Vec<_> = std::fs::read_dir(&state.state_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .map(|path| {
                let mode = std::fs::metadata(&path).unwrap().mode() & 0o777;
                let content = std::fs::read(&path).unwrap();
                (path, mode, content)
            })
            .collect();
        files.sort();
        files
    }

    /// The NATS pair is enough, and so are the Hub's address, its key and the node's seed. Either way the Mac has one private
    /// key file, and no answer, event or setting holds the key.
    #[test]
    fn an_enrollment_works_with_and_without_nats_fields() {
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        let mixed = mixed_enrollment(&seed);
        let (nats, hub) = (
            Some("nats://10.6.0.1:4222"),
            Some("https://hub.example.com:8443"),
        );
        for (changes, nats_url, hub_url) in [
            (json!({}), nats, hub),
            // A Hub without an origin of its own.
            (json!({"hub_url": null}), nats, None),
            // A Hub from before `hub_url` and `node_seed`.
            (json!({"hub_url": null, "node_seed": null}), nats, None),
            (json!({"nats_url": null, "nats_seed": null}), None, hub),
            (json!({"nats_url": null}), None, hub),
            (json!({"nats_seed": null}), nats, hub),
            (
                json!({"nats_url": null, "nats_seed": null, "hub_url": "https://Hub.Example.com:443/"}),
                None,
                Some("https://hub.example.com"),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let state = state(dir.path());
            let enrolled = state.enroll_tx.subscribe();
            let answer = enroll(&state, with(&mixed, changes.clone())).unwrap();

            let stored = config::load(&state.state_dir).unwrap();
            assert_eq!(stored.nats_url.as_deref(), nats_url, "{changes}");
            assert_eq!(stored.hub_url.as_deref(), hub_url, "{changes}");
            assert_eq!(stored.node_id.as_deref(), Some(NODE_ID));
            assert_eq!(stored.hub_public_key, Some("A".repeat(43)));
            assert_eq!(state.saved_clone(), stored);
            assert_eq!(*enrolled.borrow(), Some(stored));

            let files = files(&state);
            let [
                (config_file, config_mode, config),
                (key_file, key_mode, key),
            ] = &files[..]
            else {
                panic!("the state folder holds {} files", files.len());
            };
            assert_eq!(*config_file, config::config_path(&state.state_dir));
            assert_eq!(*key_file, config::nats_key_path(&state.state_dir));
            assert_eq!((*config_mode, *key_mode), (0o600, 0o600));
            assert!(*key == format!("{seed}\n").into_bytes());
            let event = snapshot_event_json(&state);
            assert_eq!(event["data"]["status"]["enrolled"], true);
            for shown in [
                answer.to_string(),
                event.to_string(),
                String::from_utf8(config.clone()).unwrap(),
            ] {
                assert!(!shown.contains(&seed), "{changes}");
            }
        }
    }

    /// A refused enrollment writes nothing, whether the Mac is new, has a pin and an identity, or is enrolled. No refusal
    /// repeats a value.
    #[test]
    fn a_refused_enrollment_changes_nothing_and_repeats_no_value() {
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        let other = nkeys::KeyPair::new_user().seed().unwrap();
        let mixed = mixed_enrollment(&seed);
        let bus = with(&mixed, json!({"nats_url": null, "nats_seed": null}));
        let refusals = [
            (&bus, json!({"hub_url": null}), "params.hub_url is required"),
            (
                &bus,
                json!({"hub_public_key": null}),
                "params.hub_public_key is required",
            ),
            (
                &bus,
                json!({"node_seed": null}),
                "params.node_seed is required",
            ),
            (&bus, json!({"node_seed": ""}), "params.node_seed must be"),
            (&bus, json!({"node_seed": 7}), "params.node_seed must be"),
            (
                &bus,
                json!({"node_seed": "synthetic-secret"}),
                "not a user nkey seed",
            ),
            (
                &bus,
                json!({"hub_public_key": "synthetic-secret"}),
                "params.hub_public_key must be",
            ),
            (
                &bus,
                json!({"node_id": "synthetic-secret"}),
                "params.node_id must be",
            ),
            // Half of the NATS pair is none.
            (
                &mixed,
                json!({"nats_url": null, "hub_url": null}),
                "params.hub_url is required",
            ),
            (
                &mixed,
                json!({"nats_url": null, "node_seed": null}),
                "params.node_seed is required",
            ),
            (
                &mixed,
                json!({"nats_seed": null, "hub_url": null}),
                "params.hub_url is required",
            ),
            (
                &mixed,
                json!({"nats_seed": null, "node_seed": null}),
                "params.node_seed is required",
            ),
            (&mixed, json!({"node_seed": other}), "must be the same key"),
            (
                &mixed,
                json!({"nats_url": null, "nats_seed": other}),
                "must be the same key",
            ),
            // The Hub's address counts beside the NATS pair too.
            (
                &mixed,
                json!({"hub_url": "https://user:synthetic-secret@hub.orbit"}),
                "hub_url must be",
            ),
            (
                &bus,
                json!({"hub_url": "https://user:synthetic-secret@hub.orbit"}),
                "hub_url must be",
            ),
            (
                &bus,
                json!({"hub_url": "https://hub.orbit/?token=synthetic-secret"}),
                "hub_url must be",
            ),
            (
                &bus,
                json!({"hub_url": "nats://hub.orbit:4222"}),
                "hub_url must be",
            ),
        ];

        let new = tempfile::tempdir().unwrap();
        let pinned = tempfile::tempdir().unwrap();
        let known = tempfile::tempdir().unwrap();
        let (new, pinned, known) = (state(new.path()), state(pinned.path()), state(known.path()));
        config::save_hub_key(&pinned.state_dir, &"A".repeat(43)).unwrap();
        config::save_node_id(&pinned.state_dir, NODE_ID).unwrap();
        enroll(&known, bus.clone()).unwrap();
        for (state, enrolled) in [(&new, false), (&pinned, false), (&known, true)] {
            let (before, saved) = (files(state), state.saved_clone());
            let told = state.enroll_tx.borrow().clone();
            for (base, changes, reason) in &refusals {
                let refused = enroll(state, with(base, changes.clone())).unwrap_err();
                // An enrolled Mac may refuse for that alone.
                assert!(
                    refused.contains(reason) || (enrolled && refused.contains("already enrolled")),
                    "{refused}, not {reason}"
                );
                for secret in [&seed, &other, "synthetic-secret"] {
                    assert!(
                        !refused.contains(secret),
                        "a refusal for {reason} repeats a value"
                    );
                }
                assert!(
                    files(state) == before,
                    "a refusal for {reason} wrote something"
                );
                assert_eq!(state.saved_clone(), saved);
                assert_eq!(*state.enroll_tx.borrow(), told);
            }
        }
        // Another Hub or node than the pinned one, and an enrolled Mac that is asked again with a valid key.
        let before = files(&pinned);
        let hub = json!({"hub_public_key": format!("B{}", "A".repeat(42))});
        let node = json!({"node_id": "0a4c1b5e-93f0-4a07-8d43-5c4f7a1b2c3d"});
        for changes in [hub, node] {
            enroll(&pinned, with(&bus, changes)).unwrap_err();
            assert!(files(&pinned) == before);
        }
        let before = files(&known);
        assert_eq!(
            enroll(&known, with(&bus, json!({"node_seed": other}))).unwrap_err(),
            "daemon is already enrolled"
        );
        assert!(files(&known) == before);

        // None of it stands in the way of a valid enrollment.
        for state in [&new, &pinned] {
            enroll(state, bus.clone()).unwrap();
        }
    }

    /// The daemon read its settings before a converge pinned the key: a switch in Orbit.app keeps the pin.
    #[test]
    fn a_changed_setting_keeps_the_hub_key_a_converge_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let key = "A".repeat(43);
        config::save_hub_key(&state.state_dir, &key).unwrap();
        let req = IpcRequest {
            method: "settings.set_auto_maintain".into(),
            params: json!({"enabled": false}),
        };
        handle_sync(&state, &req).unwrap();
        let stored = config::load(&state.state_dir).unwrap();
        assert_eq!(
            (stored.auto_maintain, &stored.hub_public_key),
            (false, &Some(key))
        );
        assert_eq!(state.saved_clone(), stored);
    }

    #[test]
    fn only_root_the_daemon_the_console_user_and_the_owner_may_connect() {
        let policy = PeerPolicy {
            daemon: 0,
            console: Some(501),
            owner: Some(502),
        };
        assert!(policy.allows(0));
        assert!(policy.allows(501));
        assert!(policy.allows(502));
        assert!(!policy.allows(503));

        let dev = PeerPolicy {
            daemon: 501,
            console: None,
            owner: None,
        };
        assert!(dev.allows(501));
        assert!(!dev.allows(502));
    }

    #[tokio::test]
    async fn the_socket_is_private_and_refuses_an_unauthorized_peer() {
        let dir = tempfile::tempdir().unwrap();
        let me = host::effective_uid();

        // A developer's daemon: the socket belongs to that account alone, and its own connections are served.
        let socket = dir.path().join("own.sock");
        let listener = bind(&socket).unwrap();
        if me != 0 {
            assert_eq!(std::fs::metadata(&socket).unwrap().mode() & 0o777, 0o600);
        }
        tokio::spawn(serve(listener, state(dir.path())));
        let answers = call(&socket).await;
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0]["error"], "unknown ipc method: nope");

        // Root passes every policy, so only another account can show the refusal.
        if me == 0 {
            return;
        }
        let socket = dir.path().join("other.sock");
        let listener = bind(&socket).unwrap();
        tokio::spawn(serve_with(listener, state(dir.path()), |_| PeerPolicy {
            daemon: 0,
            console: None,
            owner: None,
        }));
        let answers = call(&socket).await;
        assert_eq!(
            answers.len(),
            1,
            "a refused peer gets one answer and no dispatch"
        );
        assert_eq!(answers[0]["ok"], false);
        assert!(
            answers[0]["error"]
                .as_str()
                .unwrap()
                .starts_with("unauthorized:")
        );
    }

    #[test]
    fn a_socket_whose_permissions_cannot_be_set_fails_startup() {
        let dir = tempfile::tempdir().unwrap();
        assert!(restrict_socket(&dir.path().join("missing.sock"), false).is_err());
    }

    #[tokio::test]
    async fn bind_refuses_a_second_instance_and_recovers_after_drop() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("single.sock");

        let first = bind(&socket).expect("first daemon binds socket");
        let second = bind(&socket).expect_err("second daemon must be refused while first holds it");
        assert!(
            second.to_string().contains("already running"),
            "unexpected error: {second}"
        );

        let task = tokio::spawn(serve(first, state(dir.path())));
        let answers = call(&socket).await;
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0]["error"], "unknown ipc method: nope");

        // Abort the server task to release the lock and close the socket, leaving a stale socket path.
        task.abort();
        let _ = task.await;
        assert!(socket.exists(), "stale socket path remains on disk");

        // On macOS, `socket()` and `FIOCLEX` are separate syscalls, so a sibling test's short-lived
        // subprocess (`sysctl`/`sh`) can transiently inherit the listening fd until it exits.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let rebound = loop {
            match bind(&socket) {
                Ok(rebound) => break rebound,
                Err(err)
                    if err.to_string().contains("already listening")
                        && std::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => panic!("daemon rebinds after prior instance exits: {err}"),
            }
        };
        drop(rebound);
    }

    #[tokio::test]
    async fn bind_refuses_a_live_socket_without_a_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("legacy.sock");
        let _legacy = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        let err = bind(&socket).expect_err("live socket without lock file must not be unlinked");
        assert!(
            err.to_string().contains("already listening"),
            "unexpected error: {err}"
        );
        assert!(
            StdUnixStream::connect(&socket).is_ok(),
            "existing listener socket must remain intact"
        );
    }

    #[tokio::test]
    async fn ipc_remote_control_pushes_switch_permissions_and_viewer_on_change() {
        use orbit_proto::{
            host_link::{Permissions, Report, StatusFrame},
            state::NodeRemoteControlStatus,
        };
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let supervisor = state.remote_control.get_or_init(|| {
            Arc::new(
                Supervisor::new(dir.path(), "host", Arc::default()).with_sync(state.sync.clone()),
            )
        });
        let off = json!({
            "opted_in": false, "enabled": false, "status": "not_running",
            "viewer": null, "permissions": null
        });
        assert_eq!(status_json(&state)["remote_control"], off);
        let (client, server) = UnixStream::pair().unwrap();
        let (_, mut writer) = server.into_split();
        let mut lines = BufReader::new(client).lines();
        let driver = async {
            let mut revisions = state.sync.subscribe();
            let mut next = async || {
                let line = lines.next_line().await.unwrap().unwrap();
                let event: Value = serde_json::from_str(&line).unwrap();
                event["data"]["status"]["remote_control"].clone()
            };
            assert_eq!(next().await, off);
            supervisor.set_opted_in(true);
            assert!(revisions.has_changed().unwrap());
            revisions.borrow_and_update();
            assert_eq!(next().await["opted_in"], true);

            let grants = Some(Permissions::default());
            for (enabled, permissions, viewer) in [
                (false, grants, None),
                (true, grants, None),
                (true, grants, Some("viewer")),
                (true, grants, None),
            ] {
                let report = Report {
                    status: NodeRemoteControlStatus::NotRunning,
                    enabled,
                    permissions,
                    viewer: viewer.map(str::to_owned),
                };
                supervisor.report(StatusFrame::Report(report.clone()));
                // Prove the push independently of how long host metric collection takes.
                assert!(revisions.has_changed().unwrap());
                revisions.borrow_and_update();
                let remote = next().await;
                assert_eq!(remote["enabled"], enabled);
                assert_eq!(remote["permissions"], json!(permissions));
                assert_eq!(remote["viewer"], json!(viewer));
                supervisor.report(StatusFrame::Report(report));
                assert!(!revisions.has_changed().unwrap());
            }
            supervisor.set_opted_in(false);
            assert!(revisions.has_changed().unwrap());
            assert_eq!(next().await, off);
        };
        tokio::select! {
            () = serve_subscription(&mut writer, state.clone()) => panic!("subscription ended"),
            () = driver => {}
        }
    }

    #[tokio::test]
    async fn subscribe_pushes_initial_and_updated_snapshots_without_polling() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sub.sock");
        let st = state(dir.path());
        let listener = bind(&socket).unwrap();
        tokio::spawn(serve(listener, Arc::clone(&st)));

        let mut stream = UnixStream::connect(&socket).await.unwrap();
        stream
            .write_all(b"{\"method\":\"subscribe\",\"params\":{}}\n")
            .await
            .unwrap();
        let (reader, _writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();

        let first: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(10), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(first["ok"], true);
        assert_eq!(first["event"], "snapshot");
        assert_eq!(first["data"]["tools"].as_array().unwrap().len(), 0);

        // Mutating synced state triggers an immediate push without waiting on the metrics tick.
        st.sync.set_managed(orbit_proto::managed::Inventory {
            tools: vec![orbit_proto::managed::Tool {
                id: 1,
                manager: "brew".into(),
                package: "ripgrep".into(),
                display_name: None,
                pinned: false,
                ..Default::default()
            }],
            processes: vec![],
        });
        st.sync.apply_scan(
            host::FullToolScan {
                items: vec![host::ToolItem {
                    name: "ripgrep".into(),
                    kind: "formula".into(),
                    package: None,
                    current: "14.1.0".into(),
                    latest: "14.1.1".into(),
                    outdated: true,
                    needs_quit: false,
                    ..Default::default()
                }],
                observed_managers: vec!["brew".into()],
                tool_updates: std::collections::BTreeMap::from([(
                    "brew".into(),
                    std::collections::BTreeMap::from([(
                        "ripgrep".into(),
                        orbit_proto::state::ToolUpdateState {
                            available_version: Some("14.1.1".into()),
                            needs_quit: false,
                            ..Default::default()
                        },
                    )]),
                )]),
                ..Default::default()
            },
            vec![],
            host::ScanMode::WithOutdated,
            Utc::now(),
        );

        // Still strictly below `SUBSCRIPTION_METRICS_INTERVAL` (3 s) to prove push, not polling.
        let second: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_millis(2500), lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(second["event"], "snapshot");
        assert_eq!(second["data"]["tools"][0]["name"], "ripgrep");
        assert_eq!(second["data"]["tools"][0]["outdated"], true);
    }

    #[tokio::test]
    async fn tools_upgrade_failure_activity_rejection_and_upgrade_error() {
        let dir = tempfile::tempdir().unwrap();
        let secret = "a".repeat(64);
        // An adopted but invalid ID reaches upgrade_tool and fails before spawning mas.
        let package = format!("{} {secret}", "x".repeat(4096));
        for pending in [true, false] {
            let mut st = state(dir.path());
            Arc::get_mut(&mut st).unwrap().awaiting_fixed_path = pending;
            st.sync.set_managed(orbit_proto::managed::Inventory {
                tools: vec![orbit_proto::managed::Tool {
                    id: 1,
                    manager: "mas".into(),
                    package: package.clone(),
                    display_name: None,
                    pinned: false,
                    ..Default::default()
                }],
                processes: vec![],
            });
            let resp = handle(
                Arc::clone(&st),
                IpcRequest {
                    method: "tools.upgrade".into(),
                    params: json!({"names": [format!("mas:{package}")]}),
                },
            )
            .await;
            let error = if pending {
                "orbit-agent fixed-path activation is pending; finish agent update before running tool upgrades".to_owned()
            } else {
                format!("invalid mas app id: {package}")
            };
            assert_eq!(resp, json!({"ok": false, "error": error}));
            let entries = st.activity.lock().unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].status, "error");
            let detail = entries[0].detail.as_deref().unwrap();
            assert!(!detail.contains(&secret));
            assert!(detail.len() <= ACTIVITY_DETAIL_BYTES);
            if pending {
                assert_eq!(detail, error);
            } else {
                assert!(detail.contains(orbit_redact::REDACTED));
            }
        }
    }

    #[test]
    fn tools_upgrade_failure_activity_cancelled_worker() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        // A stopped runtime cancels spawn_blocking, exercising the real JoinError path.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let executor = runtime.handle().clone();
        drop(runtime);
        let resp = executor.block_on(handle(
            Arc::clone(&st),
            IpcRequest {
                method: "tools.upgrade".into(),
                params: json!({}),
            },
        ));
        let error = resp["error"].as_str().unwrap();
        assert!(error.starts_with("panic: ") && error.ends_with("was cancelled"));
        assert_eq!(resp, json!({"ok": false, "error": error}));
        let entries = st.activity.lock().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, "error");
        assert_eq!(entries[0].detail.as_deref(), Some(error));
    }

    #[tokio::test]
    async fn offline_upgrade_refuses_unadopted_packages() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let resp = handle(
            st,
            IpcRequest {
                method: "tools.upgrade".into(),
                params: json!({"names": ["brew:unadopted-pkg"]}),
            },
        )
        .await;
        assert_eq!(resp["ok"], false);
        assert!(
            resp["error"].as_str().unwrap().contains("is not adopted"),
            "unexpected error: {resp}"
        );
    }
}
