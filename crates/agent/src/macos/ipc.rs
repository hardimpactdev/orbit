//! Local Unix-socket IPC (`Orbit.app` ↔ `orbit-agent` LaunchDaemon on macOS).

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixListener;
use tokio::sync::watch;

use super::config::{self, SavedConfig};
use super::host;
use super::wireguard::WireGuardManager;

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
}

#[derive(Deserialize)]
struct IpcRequest {
    method: String,
    #[serde(default)]
    params: Value,
}

pub async fn run(socket_path: PathBuf, state: Arc<IpcState>) -> anyhow::Result<()> {
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }
    if let Some(parent) = socket_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let listener = UnixListener::bind(&socket_path)?;
    // Allow the logged-in user's Orbit.app to connect to the root LaunchDaemon socket.
    let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o666));
    tracing::info!(path = %socket_path.display(), "local IPC listening");

    loop {
        let (stream, _) = listener.accept().await?;
        let state = state.clone();
        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                let resp = match serde_json::from_str::<IpcRequest>(&line) {
                    Ok(req) => {
                        let s = state.clone();
                        tokio::task::spawn_blocking(move || handle(&s, &req))
                            .await
                            .unwrap_or_else(
                                |e| json!({"ok": false, "error": format!("panic: {e}")}),
                            )
                    }
                    Err(e) => json!({"ok": false, "error": format!("invalid json: {e}")}),
                };
                if let Ok(mut bytes) = serde_json::to_vec(&resp) {
                    bytes.push(b'\n');
                    if writer.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            }
        });
    }
}

fn handle(state: &IpcState, req: &IpcRequest) -> Value {
    match handle_inner(state, req) {
        Ok(data) => json!({ "ok": true, "data": data }),
        Err(error) => json!({ "ok": false, "error": error }),
    }
}

fn handle_inner(state: &IpcState, req: &IpcRequest) -> Result<Value, String> {
    let primary_user = state.saved_clone().primary_user;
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
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            config::write_nats_seed(&state.state_dir, nats_seed)?;
            let updated = {
                let mut saved = state
                    .saved
                    .lock()
                    .map_err(|_| "config lock poisoned".to_owned())?;
                saved.node = Some(node.clone());
                saved.nats_url = Some(nats_url);
                saved.subject_prefix = Some(subject_prefix);
                if user.is_some() {
                    saved.primary_user = user;
                }
                saved.clone()
            };
            config::save(&state.state_dir, &updated)?;
            let _ = state.enroll_tx.send(Some(updated));
            state.record_activity("enroll", format!("Enrolled as {node}"), None, "ok");
            Ok(json!({ "enrolled": true, "node": node }))
        }
        "settings.set_auto_maintain" => {
            let enabled = req.params["enabled"]
                .as_bool()
                .ok_or("params.enabled must be a boolean")?;
            let updated = {
                let mut saved = state
                    .saved
                    .lock()
                    .map_err(|_| "config lock poisoned".to_owned())?;
                saved.auto_maintain = enabled;
                saved.clone()
            };
            config::save(&state.state_dir, &updated)?;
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
            state.record_activity("reconnect", format!("Connected to {id}"), None, "ok");
            Ok(json!({ "active": id }))
        }
        "networks.disconnect" => {
            state.wireguard.disconnect()?;
            Ok(json!({ "active": null }))
        }
        "tools.scan" => {
            let tools = host::scan_tools(primary_user.as_deref())?;
            let processes = host::scan_processes(primary_user.as_deref())?;
            let outdated = tools.iter().filter(|t| t.outdated).count();
            state.record_activity(
                "scan",
                "Checked for updates",
                Some(format!("{} tools · {outdated} outdated", tools.len())),
                "ok",
            );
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
            let out = host::upgrade_tools(primary_user.as_deref(), &names)?;
            state.record_activity("update", "Updated Homebrew tools", None, "ok");
            Ok(json!({ "upgraded": names, "output": out.trim() }))
        }
        "process.start" => {
            let label = req.params["label"]
                .as_str()
                .ok_or("params.label is required")?;
            let out = host::control_process(primary_user.as_deref(), label, "start")?;
            state.record_activity("restart", format!("Started {label}"), None, "ok");
            Ok(json!({ "label": label, "output": out.trim() }))
        }
        "process.stop" => {
            let label = req.params["label"]
                .as_str()
                .ok_or("params.label is required")?;
            let out = host::control_process(primary_user.as_deref(), label, "stop")?;
            state.record_activity("restart", format!("Stopped {label}"), None, "ok");
            Ok(json!({ "label": label, "output": out.trim() }))
        }
        "process.restart" => {
            let label = req.params["label"]
                .as_str()
                .ok_or("params.label is required")?;
            let out = host::control_process(primary_user.as_deref(), label, "restart")?;
            state.record_activity("restart", format!("Restarted {label}"), None, "ok");
            Ok(json!({ "label": label, "output": out.trim() }))
        }
        other => Err(format!("unknown ipc method: {other}")),
    }
}
