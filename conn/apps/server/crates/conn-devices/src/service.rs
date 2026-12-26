//! The device service: what the `/mcp` device tools, the device command and the end of a thread
//! or an agent session share.

use std::{
    fs::FileType,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use conn_hub_api::contract::device_relay::Action;

use crate::{
    errors::DeviceError,
    macs::{CommandOwner, MacAccess, Macs},
};

/// The devices of the Macs that Orbit lets this Instance's agents use. A server that reaches no
/// Mac has none of these. Cheap to clone.
#[derive(Clone)]
pub struct Devices(pub(crate) Arc<Macs>);

impl std::fmt::Debug for Devices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Devices").finish_non_exhaustive()
    }
}

impl Devices {
    pub fn new(access: MacAccess) -> Self {
        Self(Arc::new(Macs::new(access)))
    }

    /// Closes the thread's sessions. An error means some are still open, so the caller tries
    /// again.
    pub async fn cleanup_thread(&self, thread_id: &str) -> Result<(), DeviceError> {
        self.0.cleanup_thread(thread_id).await
    }

    /// Ends the commands of an agent session that is over. Its credential may live on for the
    /// thread's next session, and the device sessions stay the thread's.
    pub fn end_commands(&self, provider_session_id: &str) {
        self.0.end_commands(provider_session_id);
    }

    /// Whom the command `id` answers to; `None` once it ended.
    pub fn command_owner(&self, id: &str) -> Option<CommandOwner> {
        self.0.command_owner(id)
    }

    /// Runs one action of the command `id` on its device. The caller has checked its owner.
    pub async fn run_command(&self, id: &str, action: Action) -> Result<(), DeviceError> {
        self.0.act(id, action).await
    }

    /// Closes every session as the server stops. The caller bounds it.
    pub async fn close_all(&self) {
        self.0.close_all().await;
    }
}

/// Removes the files earlier versions wrote into the server's own state folder to reach devices
/// without asking the Hub: agents' launchers (`device/targets/<session>`) and the addresses and
/// tokens of device daemons (`device/hosts/<24 hex digits>.json`).
///
/// Only those files go. With `~/.conn` as the state folder, `device/hosts` is also where a Mac
/// keeps the folders of other servers that used it over SSH. Blocking.
pub fn remove_retired_access(state_dir: &Path) {
    let device = state_dir.join("device");
    for (path, kind) in entries(&device.join("hosts")) {
        if kind.is_file() && is_daemon_config(&path) {
            removed(&path, std::fs::remove_file(&path));
        }
    }
    for (session, kind) in entries(&device.join("targets")) {
        if !kind.is_dir() {
            continue;
        }
        for name in ["agent-device-launcher.mjs", "agent-device"] {
            let launcher = session.join(name);
            removed(&launcher, std::fs::remove_file(&launcher));
        }
        // It stays when it holds anything else.
        let _ = std::fs::remove_dir(&session);
    }
}

/// What `dir` holds, links not followed; nothing when it cannot be read.
fn entries(dir: &Path) -> Vec<(PathBuf, FileType)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            Some((entry.path(), entry.file_type().ok()?))
        })
        .collect()
}

/// Whether the name is one the server gave a host's daemon file: 24 hex digits and `.json`.
fn is_daemon_config(path: &Path) -> bool {
    let name = path.file_name().and_then(|name| name.to_str());
    name.and_then(|name| name.strip_suffix(".json"))
        .is_some_and(|key| {
            key.len() == 24 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
}

fn removed(path: &Path, result: io::Result<()>) {
    if let Err(error) = result
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("conn-server: failed to remove {}: {error}", path.display());
    }
}
