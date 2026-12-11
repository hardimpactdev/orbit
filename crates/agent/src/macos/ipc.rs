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
use orbit_proto::managed;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, watch};

use super::config::{self, SavedConfig};
use super::host;
use super::wireguard::WireGuardManager;

const MANAGED_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct NatsHandle {
    pub client: async_nats::Client,
    pub prefix: String,
    pub node: String,
}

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
    pub nats_connected: Arc<AtomicBool>,
    pub nats_handle: Arc<RwLock<Option<NatsHandle>>>,
    pub changed: Arc<Notify>,
    pub activity: Mutex<Vec<ActivityEntry>>,
    pub wireguard: WireGuardManager,
    pub enroll_tx: watch::Sender<Option<SavedConfig>>,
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
    }

    fn saved_clone(&self) -> SavedConfig {
        self.saved.lock().map(|g| g.clone()).unwrap_or_default()
    }

    fn nats_clone(&self) -> Option<NatsHandle> {
        self.nats_handle.read().ok().and_then(|g| g.clone())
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
        let resp = match serde_json::from_str::<IpcRequest>(&line) {
            Ok(req) => handle(state.clone(), req).await,
            Err(e) => json!({"ok": false, "error": format!("invalid json: {e}")}),
        };
        if let Ok(mut bytes) = serde_json::to_vec(&resp) {
            bytes.push(b'\n');
            if writer.write_all(&bytes).await.is_err() {
                break;
            }
        }
    }
}

async fn fetch_managed(state: &IpcState) -> Result<managed::Inventory, String> {
    let Some(handle) = state.nats_clone() else {
        return Err("not connected to Gateway".into());
    };
    let subj = managed::subject(&handle.prefix, &handle.node);
    let reply = tokio::time::timeout(
        MANAGED_TIMEOUT,
        handle.client.request(subj, Vec::new().into()),
    )
    .await
    .map_err(|_| "timed out querying Gateway for adopted tools".to_owned())?
    .map_err(|err| format!("failed to query Gateway for adopted tools: {err}"))?;
    serde_json::from_slice(&reply.payload)
        .map_err(|err| format!("invalid managed inventory from Gateway: {err}"))
}

async fn handle(state: Arc<IpcState>, req: IpcRequest) -> Value {
    match handle_inner(state, req).await {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(error) => json!({ "ok": false, "error": error }),
    }
}

async fn handle_inner(state: Arc<IpcState>, req: IpcRequest) -> Result<Value, String> {
    match req.method.as_str() {
        "tools.scan" => {
            let manual = req.params["manual"].as_bool().unwrap_or(false);
            let managed = match fetch_managed(&state).await {
                Ok(inv) => inv,
                Err(err) => {
                    tracing::debug!(%err, "managed inventory unavailable; hiding unadopted items");
                    return Ok(json!({ "tools": [], "processes": [] }));
                }
            };
            if managed.tools.is_empty() && managed.processes.is_empty() {
                if manual {
                    state.record_activity(
                        "scan",
                        "Checked for updates",
                        Some("0 adopted tools".into()),
                        "ok",
                    );
                }
                return Ok(json!({ "tools": [], "processes": [] }));
            }
            let primary_user = state.saved_clone().primary_user;
            let (tools, processes) = tokio::task::spawn_blocking(move || {
                let tools = if managed.tools.is_empty() {
                    Vec::new()
                } else {
                    let scanned = host::scan_tools(primary_user.as_deref())?;
                    host::filter_managed_tools(scanned, &managed.tools)
                };
                let processes = if managed.processes.is_empty() {
                    Vec::new()
                } else {
                    let scanned = host::scan_processes(primary_user.as_deref())?;
                    host::filter_managed_processes(scanned, &managed.processes)
                };
                Ok::<_, String>((tools, processes))
            })
            .await
            .map_err(|e| format!("panic: {e}"))??;
            if manual {
                let outdated = tools.iter().filter(|t| t.outdated).count();
                state.record_activity(
                    "scan",
                    "Checked for updates",
                    Some(format!("{} tools · {outdated} outdated", tools.len())),
                    "ok",
                );
            }
            Ok(json!({ "tools": tools, "processes": processes }))
        }
        "tools.upgrade" => {
            let names: Vec<String> = req.params["names"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let managed = fetch_managed(&state).await?;
            let primary_user = state.saved_clone().primary_user;
            let (upgraded, out) = tokio::task::spawn_blocking(move || {
                let scanned_managed = if names.is_empty() {
                    let scanned = host::scan_tools(primary_user.as_deref())?;
                    host::filter_managed_tools(scanned, &managed.tools)
                } else {
                    Vec::new()
                };
                let resolved =
                    host::resolve_managed_upgrades(&names, &scanned_managed, &managed.tools)?;
                let out = host::upgrade_managed_tools(primary_user.as_deref(), &resolved)?;
                let labels: Vec<String> = resolved
                    .into_iter()
                    .map(|(m, p)| format!("{m}:{p}"))
                    .collect();
                Ok::<_, String>((labels, out))
            })
            .await
            .map_err(|e| format!("panic: {e}"))??;
            if !upgraded.is_empty() {
                state.changed.notify_one();
                state.record_activity("update", "Updated tools", None, "ok");
            }
            Ok(json!({ "upgraded": upgraded, "output": out.trim() }))
        }
        "process.start" | "process.stop" | "process.restart" => {
            let verb = req
                .method
                .strip_prefix("process.")
                .unwrap_or("restart")
                .to_owned();
            let label = req.params["label"]
                .as_str()
                .ok_or("params.label is required")?
                .to_owned();
            let managed = fetch_managed(&state).await?;
            host::resolve_managed_process(&label, &managed.processes)?;
            let primary_user = state.saved_clone().primary_user;
            let label_for_cmd = label.clone();
            let verb_for_cmd = verb.clone();
            let out = tokio::task::spawn_blocking(move || {
                host::control_process(primary_user.as_deref(), &label_for_cmd, &verb_for_cmd)
            })
            .await
            .map_err(|e| format!("panic: {e}"))??;
            let past = match verb.as_str() {
                "start" => "Started",
                "stop" => "Stopped",
                _ => "Restarted",
            };
            state.record_activity("restart", format!("{past} {label}"), None, "ok");
            Ok(json!({ "label": label, "output": out.trim() }))
        }
        _ => tokio::task::spawn_blocking(move || handle_sync(&state, &req))
            .await
            .map_err(|e| format!("panic: {e}"))?,
    }
}

fn handle_sync(state: &IpcState, req: &IpcRequest) -> Result<Value, String> {
    match req.method.as_str() {
        "status" => {
            let saved = state.saved_clone();
            let networks = state.wireguard.list();
            let ip = networks
                .iter()
                .find(|n| n.active)
                .and_then(|n| n.ip.clone())
                .or_else(host::orbit_ip);
            let activity = state.activity.lock().map(|g| g.clone()).unwrap_or_default();
            Ok(json!({
                "enrolled": saved.node.is_some() && config::nats_key_path(&state.state_dir).exists(),
                "online": state.nats_connected.load(Ordering::Relaxed),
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
                "activity": activity,
            }))
        }
        "enroll" => {
            let node = req.params["node"]
                .as_str()
                .filter(|s| orbit_proto::is_subject_token(s))
                .ok_or("params.node must be a valid node name")?
                .to_owned();
            let nats_url = req.params["nats_url"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("params.nats_url is required")?
                .to_owned();
            let subject_prefix = req.params["subject_prefix"]
                .as_str()
                .filter(|s| orbit_proto::is_subject_token(s))
                .unwrap_or(orbit_proto::DEFAULT_SUBJECT_PREFIX)
                .to_owned();
            let nats_seed = req.params["nats_seed"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("params.nats_seed is required")?;
            let user = req.params["primary_user"]
                .as_str()
                .ok_or("params.primary_user is required")?;
            let account = host::resolve_unprivileged_user(user)?;
            let updated = {
                let mut saved = state.saved.lock().map_err(|_| "config lock poisoned")?;
                if saved.node.is_some() {
                    return Err("daemon is already enrolled".into());
                }
                let updated = SavedConfig {
                    node: Some(node.clone()),
                    nats_url: Some(nats_url),
                    subject_prefix: Some(subject_prefix),
                    primary_user: Some(account.name),
                    auto_maintain: saved.auto_maintain,
                };
                config::write_nats_seed(&state.state_dir, nats_seed)?;
                config::save(&state.state_dir, &updated)?;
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
                ..saved.clone()
            };
            config::save(&state.state_dir, &updated)?;
            *saved = updated;
            Ok(json!({ "auto_maintain": enabled }))
        }
        "networks.list" => Ok(json!({ "networks": state.wireguard.list() })),
        "networks.import" => {
            let id = req.params["id"].as_str().unwrap_or("");
            let name = req.params["name"].as_str();
            let cfg = req.params["config"].as_str().unwrap_or("");
            state.wireguard.import(id, name, cfg)?;
            Ok(json!({ "imported": id }))
        }
        "networks.connect" => {
            let id = req.params["id"].as_str().unwrap_or("");
            state.wireguard.connect(id)?;
            let message = match state.wireguard.interface() {
                Some(ifname) => format!("Connected to {id} on {ifname}"),
                None => format!("Connected to {id}"),
            };
            state.record_activity("reconnect", message, None, "ok");
            Ok(json!({ "active": id }))
        }
        "networks.disconnect" => {
            state.wireguard.disconnect()?;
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
        let (enroll_tx, _) = watch::channel(None);
        Arc::new(IpcState {
            state_dir: dir.to_string_lossy().into_owned(),
            started_at: Utc::now(),
            saved: Mutex::new(SavedConfig::default()),
            nats_connected: Arc::new(AtomicBool::new(false)),
            nats_handle: Arc::new(RwLock::new(None)),
            changed: Arc::new(Notify::new()),
            activity: Mutex::new(Vec::new()),
            wireguard: WireGuardManager::new(dir),
            enroll_tx,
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

    #[test]
    fn only_the_first_valid_enrollment_can_store_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let enrolled = state.enroll_tx.subscribe();
        let seed = nkeys::KeyPair::new_user().seed().unwrap();
        let mut req = IpcRequest {
            method: "enroll".into(),
            params: json!({"node": "mac", "nats_url": "nats://gateway.orbit", "nats_seed": seed}),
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
        // subprocess (`scutil`/`sysctl`/`sh`) can transiently inherit the listening fd until it exits.
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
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
}
