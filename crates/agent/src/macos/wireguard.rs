//! WireGuard profile store and tunnel controller for macOS nodes (max 1 active Orbit network).

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use super::host::{BREW_PATH, run_output};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkProfile {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct WireGuardManager {
    dir: PathBuf,
}

impl WireGuardManager {
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            dir: state_dir.as_ref().join("wireguard"),
        }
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

    pub fn import(&self, id: &str, name: Option<&str>, config_text: &str) -> Result<(), String> {
        if !valid_id(id) {
            return Err("network id must be 1-32 lowercase letters, digits or hyphens".into());
        }
        if !config_text.contains("[Interface]") {
            return Err("WireGuard config must contain an [Interface] section".into());
        }
        fs::create_dir_all(&self.dir).map_err(|e| format!("create wireguard dir: {e}"))?;
        let path = self.conf_path(id);
        fs::write(&path, config_text).map_err(|e| format!("write {}: {e}", path.display()))?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        if let Some(display) = name.map(str::trim).filter(|s| !s.is_empty()) {
            let _ = fs::write(self.meta_path(id), display);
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

    pub fn active_id(&self) -> Option<String> {
        fs::read_to_string(self.active_file())
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    pub fn connect(&self, id: &str) -> Result<(), String> {
        let path = self.conf_path(id);
        if !path.exists() {
            return Err(format!("unknown network: {id}"));
        }
        if let Some(prev) = self.active_id()
            && prev != id
        {
            let _ = self.disconnect();
        }
        let mut cmd = Command::new("wg-quick");
        cmd.env("PATH", BREW_PATH)
            .args(["up", &path.to_string_lossy()]);
        run_output(cmd)?;
        fs::write(self.active_file(), id).map_err(|e| format!("record active network: {e}"))?;
        Ok(())
    }

    pub fn disconnect(&self) -> Result<(), String> {
        let Some(id) = self.active_id() else {
            return Ok(());
        };
        let path = self.conf_path(&id);
        if path.exists() {
            let mut cmd = Command::new("wg-quick");
            cmd.env("PATH", BREW_PATH)
                .args(["down", &path.to_string_lossy()]);
            let _ = run_output(cmd);
        }
        let _ = fs::remove_file(self.active_file());
        Ok(())
    }

    pub fn restore_active(&self) {
        if let Some(id) = self.active_id()
            && let Err(err) = self.connect(&id)
        {
            tracing::warn!(%id, %err, "could not restore active WireGuard tunnel on boot");
        }
    }
}

pub fn parse_interface_address(config_text: &str) -> Option<String> {
    let mut in_interface = false;
    for raw in config_text.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            in_interface = line.eq_ignore_ascii_case("[Interface]");
            continue;
        }
        if !in_interface {
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("Address")
        {
            let first = v.split(',').next()?.trim();
            return Some(first.split('/').next()?.trim().to_owned());
        }
    }
    None
}

pub fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}
