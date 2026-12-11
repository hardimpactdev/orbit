//! Persistent macOS agent configuration stored in `<state>/config.json` and private
//! NATS nkey seed stored in `<state>/nats.nkey` (mode `0600`).

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedConfig {
    #[serde(default)]
    pub node: Option<String>,
    #[serde(default)]
    pub nats_url: Option<String>,
    #[serde(default)]
    pub subject_prefix: Option<String>,
    #[serde(default)]
    pub primary_user: Option<String>,
    #[serde(default = "default_true")]
    pub auto_maintain: bool,
}

impl Default for SavedConfig {
    fn default() -> Self {
        Self {
            node: None,
            nats_url: None,
            subject_prefix: None,
            primary_user: None,
            auto_maintain: true,
        }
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

pub fn save(state_dir: &str, cfg: &SavedConfig) -> Result<(), String> {
    let p = config_path(state_dir);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let body = serde_json::to_vec_pretty(cfg).map_err(|e| format!("encode config: {e}"))?;
    let mut temp = tempfile::NamedTempFile::new_in(state_dir)
        .map_err(|e| format!("create temporary config: {e}"))?;
    temp.write_all(&body)
        .map_err(|e| format!("write {}: {e}", p.display()))?;
    temp.persist(&p)
        .map_err(|e| format!("replace {}: {e}", p.display()))?;
    Ok(())
}

/// Writes the node's NATS nkey seed privately (mode `0600`, `O_NOFOLLOW`), validating it first.
pub fn write_nats_seed(state_dir: &str, seed: &str) -> Result<PathBuf, String> {
    let trimmed = seed.trim();
    match nkeys::KeyPair::from_seed(trimmed) {
        Ok(k) if k.key_pair_type() == nkeys::KeyPairType::User => {}
        _ => return Err("invalid NATS user nkey seed".into()),
    }
    let p = nats_key_path(state_dir);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    if p.exists() || p.is_symlink() {
        fs::remove_file(&p).map_err(|e| format!("replace {}: {e}", p.display()))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&p)
        .map_err(|e| format!("create {}: {e}", p.display()))?;
    file.write_all(format!("{trimmed}\n").as_bytes())
        .map_err(|e| format!("write {}: {e}", p.display()))?;
    file.sync_all()
        .map_err(|e| format!("sync {}: {e}", p.display()))?;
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
}
