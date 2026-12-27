//! Persistent macOS agent configuration stored in `<state>/config.json` and private
//! key of the node stored in `<state>/nats.nkey` (mode `0600`).

use std::fs;
use std::path::{Path, PathBuf};

use orbit_proto::managed;
use orbit_proto::node_key::NodeKey;
use serde::{Deserialize, Serialize};

/// Explicit opt-in configuration for native macOS CI Scale Set execution (`nick` only, default off).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NativeScalesetConfig {
    /// Explicit opt-in switch (`false` by default).
    #[serde(default)]
    pub enabled: bool,
    /// Explicit host trust classification (`false` by default).
    #[serde(default)]
    pub trusted_host: bool,
    /// Optional override for the root-owned bootstrap entrypoint path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_entrypoint: Option<String>,
    /// Optional override for the pinned pristine runner bundle directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_source_dir: Option<String>,
    /// Optional override for the root-owned jobs root directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs_root: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedConfig {
    #[serde(default)]
    pub node: Option<String>,
    /// The Hub's private HTTP address, such as `http://10.6.0.1:8080`.
    #[serde(default)]
    pub hub_url: Option<String>,
    /// Where the message broker was, on a Mac that was set up before the message bus and did not reach the Hub since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nats_url: Option<String>,
    #[serde(default)]
    pub subject_prefix: Option<String>,
    #[serde(default)]
    pub primary_user: Option<String>,
    /// The Hub's ed25519 public key this Mac pinned, unpadded base64url.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_public_key: Option<String>,
    #[serde(default = "default_true")]
    pub auto_maintain: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_scaleset: Option<NativeScalesetConfig>,
}

impl Default for SavedConfig {
    fn default() -> Self {
        Self {
            node: None,
            hub_url: None,
            nats_url: None,
            subject_prefix: None,
            primary_user: None,
            hub_public_key: None,
            auto_maintain: true,
            ci_scaleset: None,
        }
    }
}

impl SavedConfig {
    /// Whether the agent can reach its Hub with it. A Mac whose settings are from before the message bus, and that lacks a
    /// part, keeps its tunnel and takes an enrollment instead of failing.
    pub fn is_enrolled(&self) -> bool {
        self.node.is_some() && self.hub_url.is_some() && self.hub_public_key.is_some()
    }
}

fn default_true() -> bool {
    true
}

pub fn config_path(state_dir: &str) -> PathBuf {
    Path::new(state_dir).join("config.json")
}

pub fn node_key_path(state_dir: &str) -> PathBuf {
    Path::new(state_dir).join("nats.nkey")
}

pub fn managed_cache_path(state_dir: &str) -> PathBuf {
    Path::new(state_dir).join("managed-cache.json")
}

pub fn load_managed_cache(state_dir: &str) -> managed::Inventory {
    let Ok(bytes) = fs::read(managed_cache_path(state_dir)) else {
        return managed::Inventory::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// Persists the node's last Hub-managed policy list atomically for offline fallback.
pub fn save_managed_cache(state_dir: &str, inventory: &managed::Inventory) -> Result<(), String> {
    let dest = managed_cache_path(state_dir);
    let body =
        serde_json::to_vec_pretty(inventory).map_err(|e| format!("encode managed cache: {e}"))?;
    orbit_atomic_file::publish_file(&dest, &body, 0o600)
        .map_err(|e| format!("replace {}: {e}", dest.display()))
}

pub fn load(state_dir: &str) -> anyhow::Result<SavedConfig> {
    use anyhow::Context as _;
    let path = config_path(state_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(SavedConfig::default()),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    serde_json::from_slice(&bytes).with_context(|| format!("decode {}", path.display()))
}

/// Where the Hub is: the address this Mac stored, else the one in the daemon's environment, which is stored then. launchd
/// keeps the environment of the day the daemon was installed, so it never replaces what was learned later. A Mac from before
/// the message bus looks at its broker's host, and stores that only once the Hub answered there ([`keep_hub_url`]).
pub fn hub_url(
    state_dir: &str,
    saved: &SavedConfig,
    env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if saved.hub_url.is_some() {
        return saved.hub_url.clone();
    }
    let Some(url) = env("ORBIT_HUB_URL").filter(|url| !url.is_empty()) else {
        let broker = saved.nats_url.clone().or_else(|| env("ORBIT_NATS_URL"))?;
        return orbit_agent::bus::former_hub_url(&broker);
    };
    if saved.node.is_some() {
        let cfg = SavedConfig {
            hub_url: Some(url.clone()),
            ..saved.clone()
        };
        if let Err(err) = save(state_dir, &cfg) {
            tracing::warn!(%err, "could not store the Hub's address");
        }
    }
    Some(url)
}

/// Stores the Hub's address after the Hub this Mac pinned answered there, unless one is stored.
pub fn keep_hub_url(state_dir: &str, url: &str) -> Result<(), String> {
    let mut cfg = load(state_dir).map_err(|e| format!("{e:#}"))?;
    if cfg.hub_url.is_some() {
        return Ok(());
    }
    cfg.hub_url = Some(url.to_owned());
    cfg.nats_url = None;
    save(state_dir, &cfg)
}

pub fn save(state_dir: &str, cfg: &SavedConfig) -> Result<(), String> {
    let p = config_path(state_dir);
    let body = serde_json::to_vec_pretty(cfg).map_err(|e| format!("encode config: {e}"))?;
    orbit_atomic_file::publish_file(&p, &body, 0o600)
        .map_err(|e| format!("replace {}: {e}", p.display()))
}

/// Stores the Hub's public key in the config file, and nothing else of the running daemon's settings.
pub fn save_hub_key(state_dir: &str, key: &str) -> Result<(), String> {
    let mut cfg = load(state_dir).map_err(|e| format!("{e:#}"))?;
    cfg.hub_public_key = Some(key.to_owned());
    save(state_dir, &cfg)
}

/// Writes the node's own key privately (mode `0600`), validating it first. The old key stays in place until the new one
/// replaces it whole.
pub fn write_node_seed(state_dir: &str, seed: &str) -> Result<PathBuf, String> {
    let key = NodeKey::from_seed(seed.trim()).ok_or("invalid node key")?;
    let text = zeroize::Zeroizing::new(format!("{}\n", *key.seed()));
    let p = node_key_path(state_dir);
    orbit_atomic_file::publish_file(&p, text.as_bytes(), 0o600)
        .map_err(|e| format!("replace {}: {e}", p.display()))?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_config_starts_unenrolled() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_str().unwrap();
        assert_eq!(load(state_dir).unwrap(), SavedConfig::default());
        fs::write(config_path(state_dir), b"{").unwrap();
        assert!(load(state_dir).is_err());
    }

    #[test]
    fn config_and_seed_replace_old_files_privately() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let state_dir = state_dir.to_str().unwrap();
        let cfg = SavedConfig {
            node: Some("mac".into()),
            ..SavedConfig::default()
        };
        save(state_dir, &cfg).unwrap();
        assert_eq!(load(state_dir).unwrap(), cfg);
        let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(config_path(state_dir)), 0o600);

        let new_seed = || NodeKey::generate().unwrap().seed();
        let (first, second) = (new_seed(), new_seed());
        write_node_seed(state_dir, &first).unwrap();
        // A rejected seed keeps the node's identity.
        assert!(write_node_seed(state_dir, "not a seed").is_err());
        let path = write_node_seed(state_dir, &second).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{}\n", *second));
        assert_eq!(mode(path), 0o600);
        assert_eq!(fs::read_dir(state_dir).unwrap().count(), 2);
    }

    #[test]
    fn the_stored_hub_address_wins_over_a_stale_launchd_environment() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_str().unwrap();
        let stale = |name: &str| (name == "ORBIT_HUB_URL").then(|| "http://10.6.0.9:8080".into());
        let mut cfg = SavedConfig {
            node: Some("mac".into()),
            ..SavedConfig::default()
        };
        // A Mac that knows none takes and keeps the environment's.
        let first = hub_url(state_dir, &cfg, stale);
        assert_eq!(first.as_deref(), Some("http://10.6.0.9:8080"));
        assert_eq!(load(state_dir).unwrap().hub_url, first);
        cfg.hub_url = Some("http://10.6.0.1:8080".into());
        assert_eq!(hub_url(state_dir, &cfg, stale), cfg.hub_url);
        assert_eq!(hub_url(state_dir, &SavedConfig::default(), |_| None), None);
    }

    /// The config an agent from before the message bus wrote is enough to start with. The address is stored only once the
    /// Hub answered there, and nothing else is lost on the way.
    #[test]
    fn a_mac_from_before_the_bus_starts_with_the_config_it_has() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_str().unwrap();
        let former = br#"{"node":"mac","nats_url":"nats://10.6.0.1:4222","subject_prefix":"orbit","hub_public_key":"KEY"}"#;
        fs::write(config_path(state_dir), former).unwrap();
        let mut cfg = load(state_dir).unwrap();
        assert!(!cfg.is_enrolled());
        cfg.hub_url = hub_url(state_dir, &cfg, |_| None);
        assert_eq!(cfg.hub_url.as_deref(), Some("http://10.6.0.1:8080"));
        assert!(cfg.is_enrolled());
        save_hub_key(state_dir, "KEY").unwrap();
        assert_eq!(
            load(state_dir).unwrap().hub_url,
            None,
            "nobody proved it yet"
        );
        keep_hub_url(state_dir, "http://10.6.0.1:8080").unwrap();
        let kept = load(state_dir).unwrap();
        assert_eq!((kept.hub_url, kept.nats_url), (cfg.hub_url.clone(), None));
        keep_hub_url(state_dir, "http://10.6.0.9:8080").unwrap();
        assert_eq!(load(state_dir).unwrap().hub_url, cfg.hub_url);
        cfg.hub_public_key = None;
        assert!(!cfg.is_enrolled());
    }

    #[test]
    fn a_pinned_hub_key_joins_the_stored_config() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_str().unwrap();
        let cfg = SavedConfig {
            node: Some("mac".into()),
            ..SavedConfig::default()
        };
        save(state_dir, &cfg).unwrap();
        save_hub_key(state_dir, "KEY").unwrap();
        let pinned = SavedConfig {
            hub_public_key: Some("KEY".into()),
            ..cfg
        };
        assert_eq!(load(state_dir).unwrap(), pinned);
    }

    #[test]
    fn ci_scaleset_defaults_off_and_round_trips_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_str().unwrap();
        fs::write(
            config_path(state_dir),
            br#"{"node":"nick","primary_user":"nick","auto_maintain":true}"#,
        )
        .unwrap();
        let loaded = load(state_dir).unwrap();
        assert_eq!(loaded.ci_scaleset, None);

        let opted_in = SavedConfig {
            ci_scaleset: Some(NativeScalesetConfig {
                enabled: true,
                trusted_host: true,
                runner_entrypoint: None,
                runner_source_dir: None,
                jobs_root: None,
            }),
            ..loaded
        };
        save(state_dir, &opted_in).unwrap();
        assert_eq!(load(state_dir).unwrap(), opted_in);
    }
}
