//! WireGuard profile store and tunnel controller for macOS nodes (max 1 active Orbit network).

use std::fs;
use std::io::Write as _;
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
        validate_config(config_text)?;
        fs::create_dir_all(&self.dir).map_err(|e| format!("create wireguard dir: {e}"))?;
        let path = self.conf_path(id);
        let mut temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o600))
            .tempfile_in(&self.dir)
            .map_err(|e| format!("create temporary WireGuard config: {e}"))?;
        temp.write_all(config_text.as_bytes())
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        temp.persist(&path)
            .map_err(|e| format!("replace {}: {e}", path.display()))?;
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

    /// The stored config of network `id`, checked again: `wg-quick` runs as root, so it gets no path outside the
    /// store and no config that an earlier agent version stored with a directive [`validate_config`] refuses.
    fn checked_conf(&self, id: &str) -> Result<PathBuf, String> {
        if !valid_id(id) {
            return Err(format!("unknown network: {id}"));
        }
        let path = self.conf_path(id);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(format!("unknown network: {id}"));
            }
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        validate_config(&text).map_err(|e| format!("network {id}: {e}; import it again"))?;
        Ok(path)
    }

    pub fn connect(&self, id: &str) -> Result<(), String> {
        let path = self.checked_conf(id)?;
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
        match self.checked_conf(&id) {
            Ok(path) => {
                let mut cmd = Command::new("wg-quick");
                cmd.env("PATH", BREW_PATH)
                    .args(["down", &path.to_string_lossy()]);
                let _ = run_output(cmd);
            }
            // The config is gone, so there is nothing to bring down.
            Err(_) if !valid_id(&id) || !self.conf_path(&id).exists() => {}
            // `wg-quick down` would run the stored config's hooks as root. The tunnel stays up until the network
            // is imported again without them.
            Err(err) => return Err(err),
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

/// `wg-quick` directives the agent never accepts: the four hooks run shell commands as root, and `Table` steers
/// the host's routing.
const FORBIDDEN_DIRECTIVES: [&str; 5] = ["PreUp", "PostUp", "PreDown", "PostDown", "Table"];

/// Checks a WireGuard config before the agent stores it or hands it to root `wg-quick`.
///
/// Keys are read the way `wg-quick` reads them (comment removed, text before the first `=`, trimmed, any case), and
/// a forbidden key is refused in every section, so no difference in section parsing can let one through.
pub fn validate_config(config_text: &str) -> Result<(), String> {
    // bash drops NUL bytes when `wg-quick` reads a line, so `Post\0Up` would become `PostUp` there.
    if config_text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err("WireGuard config must not contain control characters".into());
    }
    let mut has_interface = false;
    for line in config_text.split('\n') {
        let uncommented = line.split('#').next().unwrap_or_default();
        let key = uncommented
            .split('=')
            .next()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        has_interface |= key == "[interface]";
        if let Some(directive) = FORBIDDEN_DIRECTIVES
            .iter()
            .find(|d| d.to_lowercase() == key)
        {
            return Err(format!("WireGuard config must not set {directive}"));
        }
    }
    if !has_interface {
        return Err("WireGuard config must contain an [Interface] section".into());
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    const SAFE: &str = "[Interface]\nPrivateKey = x\nAddress = 10.44.0.6/32\nDNS = 10.44.0.1\nMTU = 1380\n\
        # PostUp = a comment is not a directive\n[Peer]\nPublicKey = y\nAllowedIPs = 10.44.0.0/24\n";

    #[test]
    fn accepts_a_plain_config_and_refuses_root_hooks_and_table() {
        assert_eq!(validate_config(SAFE), Ok(()));
        assert!(
            validate_config("PrivateKey = x\n").is_err(),
            "no [Interface]"
        );

        for unsafe_line in [
            "PreUp = touch /tmp/pwned",
            "PostUp = touch /tmp/pwned",
            "PreDown = touch /tmp/pwned",
            "PostDown = touch /tmp/pwned",
            "Table = off",
            // The spellings `wg-quick` also takes: any case, padding, no spaces, a comment before the `=`.
            "  pOsTuP\t=touch /tmp/pwned",
            "PostUp#x = touch /tmp/pwned",
            "PostUp=touch /tmp/pwned\r",
            "Post\0Up = touch /tmp/pwned",
            // A hook is refused in every section.
            "[Peer]\nPostUp = touch /tmp/pwned",
        ] {
            let config = format!("{SAFE}{unsafe_line}\n");
            assert!(
                validate_config(&config).is_err(),
                "accepted {unsafe_line:?}"
            );
        }
    }

    #[test]
    fn imports_create_and_replace_private_config_files() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        let wg = WireGuardManager::new(dir.path());
        let path = wg.conf_path("home");
        wg.import("home", None, SAFE).unwrap();
        let first = fs::metadata(&path).unwrap();
        assert_eq!(first.mode() & 0o777, 0o600);

        // A re-import must never write new key material into an older, readable inode.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let replacement = SAFE.replace("PrivateKey = x", "PrivateKey = z");
        wg.import("home", None, &replacement).unwrap();
        let second = fs::metadata(&path).unwrap();
        assert_ne!(first.ino(), second.ino());
        assert_eq!(second.mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), replacement);
    }

    #[test]
    fn never_stores_or_runs_an_unsafe_config() {
        let dir = tempfile::tempdir().unwrap();
        let wg = WireGuardManager::new(dir.path());
        let unsafe_config = format!("{SAFE}PostUp = touch /tmp/pwned\n");

        assert!(wg.import("home", None, &unsafe_config).is_err());
        assert!(wg.list().is_empty());

        // A config an earlier agent version stored is refused before `wg-quick` runs, up and down.
        wg.import("home", None, SAFE).unwrap();
        fs::write(wg.conf_path("home"), &unsafe_config).unwrap();
        fs::write(wg.active_file(), "home").unwrap();
        let err = wg.connect("home").unwrap_err();
        assert!(err.contains("must not set PostUp"), "{err}");
        assert!(wg.disconnect().unwrap_err().contains("must not set PostUp"));
        assert_eq!(wg.active_id().as_deref(), Some("home"));

        // `wg-quick` gets no path outside the store.
        assert_eq!(
            wg.connect("../home").unwrap_err(),
            "unknown network: ../home"
        );
    }
}
