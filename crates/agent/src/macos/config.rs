//! Persistent macOS agent configuration stored in `<state>/config.json` and private
//! NATS nkey seed stored in `<state>/nats.nkey` (mode `0600`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use orbit_agent::lane::{HubKey, mismatch};
use orbit_proto::bulk::parse_hub_key;
use orbit_proto::{ActionError, managed};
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
    /// What the node was called when the Mac enrolled.
    #[serde(default)]
    pub node: Option<String>,
    /// The node's identity, which the agent is on NATS and to the other nodes ([`orbit_agent::identity`]). A Mac enrolled
    /// before identities has none until its agent moved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    #[serde(default)]
    pub nats_url: Option<String>,
    #[serde(default)]
    pub subject_prefix: Option<String>,
    #[serde(default)]
    pub primary_user: Option<String>,
    /// The Hub's ed25519 public key this Mac pinned, unpadded base64url. A Mac enrolled before it has none until its
    /// next converge.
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
            node_id: None,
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
    /// The Hub key this Mac pinned. A stored key that is malformed counts as none, which keeps the agent and its tunnel
    /// up, and [`save_hub_key`] never replaces it.
    pub fn pinned_hub_key(&self) -> HubKey {
        let stored = self.hub_public_key.as_deref();
        let key = stored.and_then(parse_hub_key);
        if stored.is_some() && key.is_none() {
            tracing::error!("the pinned Hub public key in config.json is malformed");
        }
        HubKey::new(key)
    }
}

fn default_true() -> bool {
    true
}

pub fn config_path(state_dir: &str) -> PathBuf {
    Path::new(state_dir).join("config.json")
}

pub fn nats_key_path(state_dir: &str) -> PathBuf {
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

/// One writer of the config file at a time: an order pins the Hub's key while Orbit.app changes a setting.
static WRITES: Mutex<()> = Mutex::new(());

fn writes() -> MutexGuard<'static, ()> {
    WRITES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Refuses `key` when `stored` pins anything else.
fn refuse_another(stored: &SavedConfig, key: &str) -> Result<(), ActionError> {
    match stored.hub_public_key.as_deref() {
        Some(held) if parse_hub_key(held) != parse_hub_key(key) => Err(mismatch()),
        _ => Ok(()),
    }
}

/// Stores the Hub's public key `key` in the config file and leaves its other settings as they are.
///
/// # Errors
/// `hub_key.mismatch` when the file pins another key, which stays, or `hub_key.save_failed`.
pub fn save_hub_key(state_dir: &str, key: &str) -> Result<(), ActionError> {
    let failed = |error: String| ActionError::coded("hub_key.save_failed", error);
    let _guard = writes();
    let mut cfg = load(state_dir).map_err(|e| failed(format!("{e:#}")))?;
    refuse_another(&cfg, key)?;
    cfg.hub_public_key = Some(key.to_owned());
    save(state_dir, &cfg).map_err(failed)
}

/// Stores the node's identity `id` in the config file for good, and leaves its other settings as they are.
///
/// # Errors
/// The file holds another identity, which stays, or nothing could be written.
pub fn save_node_id(state_dir: &str, id: &str) -> anyhow::Result<()> {
    let _guard = writes();
    let mut cfg = load(state_dir)?;
    refuse_another_identity(&cfg, id).map_err(anyhow::Error::msg)?;
    cfg.node_id = Some(id.to_owned());
    save(state_dir, &cfg).map_err(anyhow::Error::msg)
}

fn refuse_another_identity(stored: &SavedConfig, id: &str) -> Result<(), String> {
    match stored.node_id.as_deref() {
        Some(held) if held != id => Err("config.json holds another node identity".into()),
        _ => Ok(()),
    }
}

/// Stores `cfg`, a setting the daemon changed or its enrollment, and answers it with the Hub key and the node's identity that
/// the file holds: the agent may have got them after the daemon read the file. `before` runs once nothing stands in the way.
///
/// # Errors
/// `cfg` names another key or identity than the file, which stays as it is, or nothing could be written.
pub fn save_settings(
    state_dir: &str,
    mut cfg: SavedConfig,
    before: impl FnOnce() -> Result<(), String>,
) -> Result<SavedConfig, String> {
    let _guard = writes();
    let stored = load(state_dir).map_err(|e| format!("{e:#}"))?;
    if let Some(key) = &cfg.hub_public_key {
        refuse_another(&stored, key).map_err(|e| e.to_string())?;
    } else {
        cfg.hub_public_key.clone_from(&stored.hub_public_key);
    }
    if let Some(id) = &cfg.node_id {
        refuse_another_identity(&stored, id)?;
    } else {
        cfg.node_id = stored.node_id;
    }
    before()?;
    save(state_dir, &cfg)?;
    Ok(cfg)
}

pub fn save(state_dir: &str, cfg: &SavedConfig) -> Result<(), String> {
    let p = config_path(state_dir);
    let body = serde_json::to_vec_pretty(cfg).map_err(|e| format!("encode config: {e}"))?;
    orbit_atomic_file::publish_file(&p, &body, 0o600)
        .map_err(|e| format!("replace {}: {e}", p.display()))
}

/// Writes the node's NATS nkey seed privately (mode `0600`), validating it first. The old seed stays in place until
/// the new one replaces it whole.
pub fn write_nats_seed(state_dir: &str, seed: &str) -> Result<PathBuf, String> {
    let trimmed = seed.trim();
    match nkeys::KeyPair::from_seed(trimmed) {
        Ok(k) if k.key_pair_type() == nkeys::KeyPairType::User => {}
        _ => return Err("invalid NATS user nkey seed".into()),
    }
    let p = nats_key_path(state_dir);
    orbit_atomic_file::publish_file(&p, format!("{trimmed}\n").as_bytes(), 0o600)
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

        let first = nkeys::KeyPair::new_user().seed().unwrap();
        let second = nkeys::KeyPair::new_user().seed().unwrap();
        write_nats_seed(state_dir, &first).unwrap();
        // A rejected seed keeps the node's identity.
        assert!(write_nats_seed(state_dir, "not a seed").is_err());
        let path = write_nats_seed(state_dir, &second).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{second}\n"));
        assert_eq!(mode(path), 0o600);
        assert_eq!(fs::read_dir(state_dir).unwrap().count(), 2);
    }

    /// A Mac enrolled before the key keeps every setting when a converge pins it, and the pin is there after a restart.
    #[test]
    fn a_former_config_takes_the_first_hub_key_and_never_another() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_str().unwrap();
        let former = br#"{"node":"mini","nats_url":"nats://10.6.0.1:4222","subject_prefix":"orbit","primary_user":"nick","auto_maintain":false,"ci_scaleset":{"enabled":true}}"#;
        fs::write(config_path(state_dir), former).unwrap();
        let before = load(state_dir).unwrap();
        assert_eq!(before.hub_public_key, None);
        assert_eq!(before.pinned_hub_key().get(), None);

        let (one, two) = ("A".repeat(43), format!("B{}", "A".repeat(42)));
        let pinned = SavedConfig {
            hub_public_key: Some(one.clone()),
            ..before.clone()
        };
        for _ in 0..2 {
            save_hub_key(state_dir, &one).unwrap();
            assert_eq!(load(state_dir).unwrap(), pinned);
        }
        assert_eq!(load(state_dir).unwrap().pinned_hub_key().text(), Some(one));
        let error = save_hub_key(state_dir, &two).unwrap_err();
        assert_eq!(error.code(), "hub_key.mismatch");
        assert_eq!(load(state_dir).unwrap(), pinned);

        // The daemon read its settings before the pin: storing one of them keeps the key.
        let changed = SavedConfig {
            auto_maintain: true,
            ..before.clone()
        };
        let stored = save_settings(state_dir, changed, || Ok(())).unwrap();
        assert_eq!(
            (stored.auto_maintain, &stored.hub_public_key),
            (true, &pinned.hub_public_key)
        );
        assert_eq!(load(state_dir).unwrap(), stored);

        // A damaged pin is no key, and nothing takes its place.
        let damaged = SavedConfig {
            hub_public_key: Some("damaged".into()),
            ..before
        };
        save(state_dir, &damaged).unwrap();
        assert_eq!(damaged.pinned_hub_key().get(), None);
        assert_eq!(
            save_hub_key(state_dir, &two).unwrap_err().code(),
            "hub_key.mismatch"
        );
        assert_eq!(load(state_dir).unwrap(), damaged);
    }

    /// A Mac from before identities keeps every setting when its agent stores the identity, and never takes another one. A
    /// setting that Orbit.app changes later keeps it too.
    #[test]
    fn a_former_config_takes_its_identity_once_and_keeps_it() {
        let (one, two) = (
            "7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11",
            "0a4c1b5e-93f0-4a07-8d43-5c4f7a1b2c3d",
        );
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_str().unwrap();
        let former = br#"{"node":"mini","nats_url":"nats://10.6.0.1:4222","subject_prefix":"orbit","primary_user":"nick","auto_maintain":false}"#;
        fs::write(config_path(state_dir), former).unwrap();
        let before = load(state_dir).unwrap();
        assert_eq!(before.node_id, None);
        for _ in 0..2 {
            save_node_id(state_dir, one).unwrap();
        }
        let moved = SavedConfig {
            node_id: Some(one.into()),
            ..before.clone()
        };
        assert_eq!(load(state_dir).unwrap(), moved);
        assert!(save_node_id(state_dir, two).is_err());

        // The daemon read its settings before.
        let changed = SavedConfig {
            auto_maintain: true,
            ..before.clone()
        };
        let stored = save_settings(state_dir, changed, || Ok(())).unwrap();
        assert_eq!(stored.node_id.as_deref(), Some(one));
        let other = SavedConfig {
            node_id: Some(two.into()),
            ..before
        };
        let refused = save_settings(state_dir, other, || panic!("nothing is written"));
        assert!(refused.is_err());
        assert_eq!(load(state_dir).unwrap(), stored);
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
