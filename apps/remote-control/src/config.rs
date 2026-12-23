//! The files the service reads, and how it reads them.
//!
//! - `~/.orbit/remote-control/hub.pub`: the Hub's ed25519 public key. Technician writes it.
//! - `~/.orbit/remote-control/instance.json`: `{"instance_id": n}`, the Instance this VM is.
//!   Technician writes it.
//! - On a host, Technician writes `node.json` beside `hub.pub`. The switch and helper sockets live there too.
//! - In a VM, `~/.conn/screen.json`: the screen view's switch, `{"enabled": true}`, shared with Factory's
//!   copy. Off when missing. `socket_path` names another helper socket.
//!
//! Each loader is blocking: call it off the runtime thread. A file that is missing, too large or
//! malformed is an error that says why; the service then refuses connections, never crashes.

use std::{
    io,
    path::{Path, PathBuf},
};

use base64::Engine as _;
use orbit_proto::host_link::Node;
use serde::Deserialize;

/// The largest file any loader reads; anything bigger is not ours.
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// Where the service finds its files and the helper's socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// `~/.orbit/remote-control/hub.pub`.
    pub hub_key: PathBuf,
    /// `~/.orbit/remote-control/instance.json`.
    pub instance: PathBuf,
    pub node: Option<PathBuf>,
    /// The switch for this mode.
    pub screen: PathBuf,
    /// Only VM mode accepts a socket override.
    pub default_socket: PathBuf,
}

impl Paths {
    /// The standard places under `home`.
    #[must_use]
    pub fn under(home: &Path) -> Self {
        let orbit = home.join(".orbit").join("remote-control");
        let conn = home.join(".conn");
        Self {
            hub_key: orbit.join("hub.pub"),
            node: None,
            instance: orbit.join("instance.json"),
            screen: conn.join("screen.json"),
            default_socket: conn.join("run").join("screen.sock"),
        }
    }

    /// All host files, including the switch and both helper sockets, are private to Orbit.
    pub fn host(home: &Path) -> Self {
        let dir = home.join(".orbit/remote-control");
        Self {
            node: Some(dir.join("node.json")),
            screen: dir.join("screen.json"),
            default_socket: dir.join("screen.sock"),
            ..Self::under(home)
        }
    }

    /// The folders the watcher watches: each file's own folder, once.
    #[must_use]
    pub fn watched_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        for file in [&self.hub_key, &self.instance, &self.screen] {
            if let Some(dir) = file.parent()
                && !dirs.iter().any(|d| d == dir)
            {
                dirs.push(dir.to_path_buf());
            }
        }
        dirs
    }
}

/// Reads a small file whole. Missing, oversized and unreadable files are errors.
fn read_small(path: &Path) -> io::Result<Vec<u8>> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "file is too large",
        ));
    }
    std::fs::read(path)
}

/// Reject ambiguous, malformed or wildcard node identities before attempting a bind.
pub fn load_node(path: &Path) -> Result<Node, String> {
    let bytes = read_small(path).map_err(|e| e.to_string())?;
    let node: Node = serde_json::from_slice(&bytes).map_err(|_| "invalid node.json")?;
    let net: ipnet::Ipv4Net = node
        .wireguard_network
        .parse()
        .map_err(|_| "invalid WireGuard network")?;
    if node.node.is_empty()
        || node.node.len() > 63
        || !node
            .node
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        || net.prefix_len() == 0
        || net != net.trunc()
        || !crate::gateway::host_address(net, node.wireguard_ip)
    {
        return Err("invalid host identity".into());
    }
    Ok(node)
}

/// Reads the Hub's public key: 32 bytes as base64 (standard or URL-safe, padded or not) or as 64
/// hex digits, with surrounding whitespace ignored.
///
/// # Errors
/// The file is missing or unreadable, or does not hold exactly one 32-byte key.
pub fn load_hub_key(path: &Path) -> Result<[u8; 32], String> {
    let bytes = read_small(path).map_err(|error| format!("{}: {error}", path.display()))?;
    parse_hub_key(&bytes)
        .ok_or_else(|| format!("{}: not a 32-byte ed25519 public key", path.display()))
}

fn parse_hub_key(bytes: &[u8]) -> Option<[u8; 32]> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut key = [0u8; 32];
        for (slot, pair) in key.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
            let pair = std::str::from_utf8(pair).ok()?;
            *slot = u8::from_str_radix(pair, 16).ok()?;
        }
        return Some(key);
    }
    let unpadded = text.trim_end_matches('=');
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(unpadded)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(unpadded))
        .ok()?;
    decoded.try_into().ok()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstanceFile {
    instance_id: u64,
}

/// Reads `instance.json`: `{"instance_id": n}`, `n` a positive integer that fits the token's
/// signed 64-bit claim.
///
/// # Errors
/// The file is missing, unreadable or malformed.
pub fn load_instance(path: &Path) -> Result<u64, String> {
    let bytes = read_small(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let file: InstanceFile =
        serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))?;
    if file.instance_id == 0 || i64::try_from(file.instance_id).is_err() {
        return Err(format!("{}: instance_id is out of range", path.display()));
    }
    Ok(file.instance_id)
}

/// What `screen.json` holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The helper's socket; [`Paths::default_socket`] when unset.
    #[serde(default)]
    pub socket_path: Option<PathBuf>,
}

/// Reads `screen.json`. A missing file is the default: off.
///
/// # Errors
/// An unreadable, oversized or malformed file. The caller treats it as off.
pub fn load_screen(path: &Path) -> Result<ScreenConfig, String> {
    match read_small(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ScreenConfig::default()),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// Creates `dir` and its parents, new folders with mode 0700.
///
/// # Errors
/// The folder cannot be created.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    #[test]
    fn hub_key_reads_base64_in_every_spelling_and_hex() {
        let url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(KEY);
        let std = base64::engine::general_purpose::STANDARD.encode(KEY);
        let hex: String = KEY.iter().map(|b| format!("{b:02x}")).collect();
        for text in [url.clone(), format!("{url}\n"), std, format!("  {hex}\n")] {
            assert_eq!(parse_hub_key(text.as_bytes()), Some(KEY), "{text:?}");
        }
        for bad in ["", "abc", &url[..40], &format!("{url}AAAA"), &hex[..62]] {
            assert_eq!(parse_hub_key(bad.as_bytes()), None, "{bad:?}");
        }
    }

    #[test]
    fn instance_file_needs_one_positive_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance.json");
        assert!(load_instance(&path).is_err(), "missing");
        for (text, want) in [
            (r#"{"instance_id": 263}"#, Ok(263)),
            (r#"{"instance_id": 0}"#, Err(())),
            (r#"{"instance_id": -1}"#, Err(())),
            (r#"{"instance_id": 18446744073709551615}"#, Err(())),
            (r#"{"instance_id": "263"}"#, Err(())),
            (r#"{"instance_id": 263, "extra": 1}"#, Err(())),
            ("not json", Err(())),
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(load_instance(&path).map_err(|_| ()), want, "{text}");
        }
    }

    #[test]
    fn screen_config_is_off_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("screen.json");
        assert_eq!(load_screen(&path), Ok(ScreenConfig::default()));
        std::fs::write(&path, r#"{"enabled": true, "socket_path": "/tmp/s.sock"}"#).unwrap();
        assert_eq!(
            load_screen(&path),
            Ok(ScreenConfig {
                enabled: true,
                socket_path: Some("/tmp/s.sock".into())
            })
        );
        std::fs::write(&path, "{").unwrap();
        assert!(load_screen(&path).is_err());
    }
}
