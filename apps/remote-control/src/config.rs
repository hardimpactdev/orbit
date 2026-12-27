//! The files the service reads, and how it reads them.
//!
//! - `~/.orbit/remote-control/hub.pub`: the Hub's ed25519 public key. Orbit Agent writes it.
//! - `~/.orbit/remote-control/instance.json`: `{"instance_id": n}`, the Instance this VM is.
//!   Orbit Agent writes it.
//! - On a host, Orbit Agent writes `node.json` beside `hub.pub`.
//! - `~/.orbit/remote-control/config.json`: the screen view's switch, `{"enabled": true}`. Off when missing.
//!   In a VM, `socket_path` names another helper socket. [`CONFIG_PATH_ENV`] names another file.
//!   [`migrate`] moves the switch here from the `screen.json` earlier versions used.
//! - The helper's sockets live in the same folder.
//!
//! Each loader is blocking: call it off the runtime thread. A file that is missing, too large or
//! malformed is an error that says why; the service then refuses connections, never crashes.

use std::{
    io,
    path::{Path, PathBuf},
};

use base64::Engine as _;
use orbit_atomic_file::Publish;
use orbit_proto::host_link::Node;
use serde::{Deserialize, Serialize};

/// The largest file any loader reads; anything bigger is not ours.
const MAX_FILE_BYTES: u64 = 64 * 1024;

/// Names a `config.json` in place of `~/.orbit/remote-control/config.json`. An absolute path.
pub const CONFIG_PATH_ENV: &str = "ORBIT_REMOTE_CONTROL_CONFIG_PATH";

/// Where the service finds its files and the helper's socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// `~/.orbit/remote-control/hub.pub`.
    pub hub_key: PathBuf,
    /// `~/.orbit/remote-control/instance.json`.
    pub instance: PathBuf,
    pub node: Option<PathBuf>,
    /// The switch: `~/.orbit/remote-control/config.json`, or the file [`CONFIG_PATH_ENV`] names.
    pub screen: PathBuf,
    /// Where earlier versions kept this mode's switch, the one in use first. See [`migrate`].
    pub legacy_screen: Vec<PathBuf>,
    /// Only VM mode accepts a socket override.
    pub default_socket: PathBuf,
}

impl Paths {
    /// The standard places under `home`.
    #[must_use]
    pub fn under(home: &Path) -> Self {
        let orbit = home.join(".orbit").join("remote-control");
        Self {
            hub_key: orbit.join("hub.pub"),
            node: None,
            instance: orbit.join("instance.json"),
            screen: orbit.join("config.json"),
            legacy_screen: vec![home.join(".conn/screen.json"), orbit.join("screen.json")],
            default_socket: orbit.join("screen.sock"),
        }
    }

    /// The same places on a host, which also has `node.json`. `~/.conn/screen.json` never was a host's switch.
    #[must_use]
    pub fn host(home: &Path) -> Self {
        let dir = home.join(".orbit/remote-control");
        Self {
            node: Some(dir.join("node.json")),
            legacy_screen: vec![dir.join("screen.json")],
            ..Self::under(home)
        }
    }

    /// Reads the switch from `config`, the value of [`CONFIG_PATH_ENV`], when it is set. Nothing is migrated
    /// into a file the caller chose. Naming the standard file changes nothing.
    ///
    /// # Errors
    /// `config` is not an absolute path.
    pub fn with_config(self, config: Option<PathBuf>) -> Result<Self, String> {
        let Some(config) = config.filter(|path| !path.as_os_str().is_empty()) else {
            return Ok(self);
        };
        if !config.is_absolute() {
            return Err(format!(
                "{CONFIG_PATH_ENV} {}: not an absolute path",
                config.display()
            ));
        }
        if crate::watch::same_file(&self.screen, &config) {
            return Ok(self);
        }
        Ok(Self {
            screen: config,
            legacy_screen: Vec::new(),
            ..self
        })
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

/// What `config.json` holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenConfig {
    #[serde(default)]
    pub enabled: bool,
    /// The helper's socket; [`Paths::default_socket`] when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<PathBuf>,
}

/// Reads `config.json`. A missing file is the default: off.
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

/// Moves the switch from the first `screen.json` an earlier version left into a missing `config.json`, and
/// answers which file it moved. A `config.json` that exists always wins, also one that Orbit.app writes
/// meanwhile. A `socket_path` naming the old default socket is dropped, since the helper has moved with it.
/// Blocking.
///
/// # Errors
/// The old file is unreadable or malformed, or `config.json` cannot be written. The old file then stays.
pub fn migrate(paths: &Paths) -> Result<Option<PathBuf>, String> {
    let failed = |path: &Path, error: io::Error| format!("{}: {error}", path.display());
    let exists = paths.screen.try_exists();
    if exists.map_err(|e| failed(&paths.screen, e))? {
        return Ok(None);
    }
    for old in &paths.legacy_screen {
        if !old.try_exists().map_err(|e| failed(old, e))? {
            continue;
        }
        let mut config = load_screen(old)?;
        let old_socket = old.with_file_name("run").join("screen.sock");
        config.socket_path = config.socket_path.filter(|socket| *socket != old_socket);
        let bytes = serde_json::to_vec(&config).map_err(|e| failed(old, e.into()))?;
        match Publish::new(0o600)
            .create_parent(0o700)
            .no_replace()
            .write(&paths.screen, &bytes)
        {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(None),
            Err(e) => return Err(failed(&paths.screen, e)),
        }
        // The switch is saved. An old file that cannot be removed is never read again.
        let _ = std::fs::remove_file(old);
        return Ok(Some(old.clone()));
    }
    Ok(None)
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
        let path = dir.path().join("config.json");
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

    #[test]
    fn migration_keeps_the_switch_and_the_trust_files() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().unwrap();
        let (vm, host) = (Paths::under(home.path()), Paths::host(home.path()));
        let [conn_server, orbit] = vm.legacy_screen.as_slice() else {
            panic!("two old files")
        };
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        std::fs::create_dir(home.path().join(".conn")).unwrap();

        // Nothing to move: the switch stays missing, which is off.
        assert_eq!(migrate(&vm), Ok(None));
        assert!(!vm.screen.exists());

        // A host never takes Conn Server's switch. A VM does, without the old default socket.
        let old_socket = home.path().join(".conn/run/screen.sock");
        let text = serde_json::json!({"enabled": true, "socket_path": old_socket}).to_string();
        std::fs::write(conn_server, text).unwrap();
        assert_eq!(migrate(&host), Ok(None));
        assert_eq!(migrate(&vm), Ok(Some(conn_server.clone())));
        let on = ScreenConfig {
            enabled: true,
            socket_path: None,
        };
        assert_eq!(load_screen(&vm.screen), Ok(on));
        assert!(!conn_server.exists());
        let dir = vm.screen.parent().unwrap();
        assert_eq!((mode(dir), mode(&vm.screen)), (0o700, 0o600));

        // config.json wins over a file an old version writes later.
        std::fs::write(orbit, r#"{"enabled": false}"#).unwrap();
        assert_eq!(migrate(&host), Ok(None));
        assert!(load_screen(&host.screen).unwrap().enabled);

        // A host's off switch and a custom socket survive, and the trust files stay as they are.
        std::fs::remove_file(&host.screen).unwrap();
        let trust = [&host.hub_key, &host.instance, host.node.as_ref().unwrap()];
        for path in trust {
            std::fs::write(path, "trust").unwrap();
        }
        std::fs::write(orbit, r#"{"enabled": false, "socket_path": "/tmp/s.sock"}"#).unwrap();
        assert_eq!(migrate(&host), Ok(Some(orbit.clone())));
        let off = ScreenConfig {
            enabled: false,
            socket_path: Some("/tmp/s.sock".into()),
        };
        assert_eq!(load_screen(&host.screen), Ok(off));
        for path in trust {
            assert_eq!(std::fs::read(path).unwrap(), b"trust");
        }

        // A malformed old file is an error and stays for its owner to repair.
        std::fs::remove_file(&host.screen).unwrap();
        std::fs::write(orbit, "{").unwrap();
        assert!(migrate(&host).is_err());
        assert!(orbit.exists() && !host.screen.exists());
    }

    #[test]
    fn config_path_override_must_be_absolute_and_migrates_nothing() {
        let home = Path::new("/h");
        let paths = |config: &str| Paths::under(home).with_config(Some(config.into()));
        assert_eq!(paths(""), Ok(Paths::under(home)));
        assert_eq!(Paths::under(home).with_config(None), Ok(Paths::under(home)));
        assert!(paths("config.json").is_err());
        let standard = Paths::under(home);
        assert_eq!(paths("/h/.orbit/remote-control/config.json"), Ok(standard));
        let custom = paths("/c/remote.json").unwrap();
        assert_eq!(custom.screen, Path::new("/c/remote.json"));
        assert!(custom.legacy_screen.is_empty());
        assert_eq!(custom.default_socket, Paths::under(home).default_socket);
    }
}
