//! Where the WireGuard actions find their files and tools. Ported from the old agent's
//! `apps/agent/src/commands/wireguard.rs` (`Host`, `remove`, `present`, `write_private`, `captured`). Tests point it at
//! a sandbox folder and stub tools.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use crypto_box::SecretKey;
use orbit_firewall::netread::{DeviceRead, LinkRead};
use serde_json::json;
use zeroize::Zeroizing;

use super::net::Cidr;

/// The public state of a running WireGuard interface.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub public_key: Option<String>,
    pub listen_port: u16,
    /// Each peer's key and its allowed addresses, sorted and space-joined.
    pub peers: BTreeMap<String, String>,
}

/// `wg show <if> allowed-ips`: each peer's key and its allowed addresses, sorted and space-joined.
pub fn parse_allowed_ips(listing: &str) -> BTreeMap<String, String> {
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let key = fields.next()?;
            let mut ips: Vec<&str> = fields.filter(|ip| *ip != "(none)").collect();
            ips.sort_unstable();
            Some((key.to_string(), ips.join(" ")))
        })
        .collect()
}

/// The first line of `ip -4 -o address show dev <if>`: its address with the prefix.
pub fn parse_address(listing: &str) -> Option<Cidr> {
    let line = listing.lines().next()?;
    let mut fields = line.split_whitespace();
    fields.find(|f| *f == "inet")?;
    fields.next()?.parse().ok()
}

/// The node's WireGuard files and tools for one interface.
pub struct Host {
    /// `/etc/wireguard`.
    pub wireguard: PathBuf,
    /// `/etc/sysctl.d`, where the hub keeps IPv4 forwarding on.
    pub sysctl: PathBuf,
    /// The interface: the name prefix, so `orbit` or `orbit-omega` on a node shared with the running Orbit.
    pub interface: String,
    /// The lock every WireGuard and peer DNS change on the node shares.
    pub lock: PathBuf,
    /// The stub tool folder in tests, or `None` for the system tools.
    pub bin: Option<PathBuf>,
    pub lock_wait: Duration,
}

impl Host {
    pub fn system(prefix: &str) -> Self {
        Self {
            wireguard: PathBuf::from("/etc/wireguard"),
            sysctl: PathBuf::from("/etc/sysctl.d"),
            interface: prefix.into(),
            lock: PathBuf::from(format!("/run/lock/{prefix}-wireguard.lock")),
            bin: None,
            lock_wait: Duration::from_secs(30),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.wireguard.join(name)
    }

    /// `<interface>.conf`, the file `wg-quick@<interface>` reads.
    pub fn config(&self) -> PathBuf {
        self.path(&format!("{}.conf", self.interface))
    }

    /// `<interface>.key`: the node's private key, root only. It never leaves the node.
    pub fn key(&self) -> PathBuf {
        self.path(&format!("{}.key", self.interface))
    }

    /// `<interface>.dns-link`: the peer DNS marker (link, server, routing domains).
    pub fn dns_link(&self) -> PathBuf {
        self.path(&format!("{}.dns-link", self.interface))
    }

    pub fn service(&self) -> String {
        format!("wg-quick@{}.service", self.interface)
    }

    /// Whether the tools are the system's: only then may a step install packages.
    pub fn is_system(&self) -> bool {
        self.bin.is_none()
    }

    fn program(&self, name: &str) -> PathBuf {
        match &self.bin {
            Some(bin) => bin.join(name),
            None => PathBuf::from(if name == "sysctl" {
                "/usr/sbin"
            } else {
                "/usr/bin"
            })
            .join(name),
        }
    }

    pub fn tool(&self, name: &str) -> Process {
        let mut command = Process::new(self.program(name));
        command.stdin(Stdio::null());
        command
    }

    /// Whether a tool exits 0. Its output is discarded.
    pub fn succeeds(&self, name: &str, arguments: &[&str]) -> bool {
        self.tool(name)
            .args(arguments)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// A tool's standard output without trailing newlines, when it exits 0.
    pub fn read(&self, name: &str, arguments: &[&str]) -> Option<String> {
        captured(self.tool(name).args(arguments))
    }

    /// Like [`Host::read`], under `timeout --kill-after=<kill>s <seconds>s`.
    pub fn read_bounded(
        &self,
        seconds: u32,
        kill: u32,
        name: &str,
        arguments: &[&str],
    ) -> Option<String> {
        captured(
            Process::new("/usr/bin/timeout")
                .arg(format!("--kill-after={kill}s"))
                .arg(format!("{seconds}s"))
                .arg(self.program(name))
                .args(arguments)
                .stdin(Stdio::null()),
        )
    }

    /// A tool fed `input` on standard input: how a key reaches `wg pubkey`, never as an argument.
    pub fn read_with_input(&self, name: &str, arguments: &[&str], input: &[u8]) -> Option<String> {
        let mut child = self
            .tool(name)
            .args(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let wrote = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(input).is_ok());
        let output = child.wait_with_output().ok()?;
        if !wrote || !output.status.success() {
            return None;
        }
        Some(String::from_utf8(output.stdout).ok()?.trim().to_string())
    }

    /// A new private key, base64: 32 random bytes clamped as `wg genkey` clamps them. Tests take the stub `wg genkey`'s.
    fn new_private(&self) -> Option<Zeroizing<String>> {
        if self.bin.is_some() {
            return self.read("wg", &["genkey"]).map(Zeroizing::new);
        }
        let mut key = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *key).ok()?;
        key[0] &= 248;
        key[31] &= 127;
        key[31] |= 64;
        Some(Zeroizing::new(STANDARD.encode(*key)))
    }

    /// The running interface's public state, read over netlink (the old agent's `netread::device_read`); no private key
    /// is copied. None when no device has the name. Tests read the stub `wg show`.
    pub fn device(&self) -> Option<Device> {
        if self.bin.is_none() {
            let read = orbit_firewall::netread::device_read(&json!({"interface": self.interface}));
            return match read {
                Ok(DeviceRead::Present {
                    public_key,
                    listen_port,
                    peers,
                    ..
                }) => Some(Device {
                    public_key,
                    listen_port,
                    peers: peers
                        .into_iter()
                        .map(|(key, peer)| (key, peer.allowed_ips.join(" ")))
                        .collect(),
                }),
                _ => None,
            };
        }
        let show = |field: &str| self.read("wg", &["show", &self.interface, field]);
        let listing = show("allowed-ips")?;
        Some(Device {
            public_key: show("public-key").filter(|k| is_key(k)),
            listen_port: show("listen-port")
                .and_then(|p| p.trim().parse().ok())
                .unwrap_or(0),
            peers: parse_allowed_ips(&listing),
        })
    }

    /// The interface's first IPv4 address with its prefix, read over netlink (`netread::link_read`). Tests read the stub
    /// `ip`.
    pub fn address(&self) -> Option<Cidr> {
        if self.bin.is_none() {
            let read = orbit_firewall::netread::link_read(&json!({"interface": self.interface}));
            return match read {
                Ok(LinkRead::Present { addresses, .. }) => addresses
                    .iter()
                    .find(|a| a.family == "inet")
                    .and_then(|a| format!("{}/{}", a.address, a.prefix).parse().ok()),
                _ => None,
            };
        }
        let listing = self.read("ip", &["-4", "-o", "address", "show", "dev", &self.interface])?;
        parse_address(&listing)
    }

    /// Makes `/etc/wireguard` exist, owned by its creator, mode 0700.
    pub fn ensure_directory(&self) -> io::Result<()> {
        fs::create_dir_all(&self.wireguard)?;
        fs::set_permissions(&self.wireguard, fs::Permissions::from_mode(0o700))
    }

    /// Writes a 0600 file through a candidate and a rename, created 0600 so the bytes are never readable to others.
    /// Answers whether the content changed.
    pub fn publish_private(&self, path: &Path, content: &[u8]) -> io::Result<bool> {
        self.publish(path, content, 0o600)
    }

    /// Writes a file through a candidate and a rename. Answers whether the content changed.
    pub fn publish(&self, path: &Path, content: &[u8], mode: u32) -> io::Result<bool> {
        if fs::read(path).is_ok_and(|old| old == content) {
            fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            return Ok(false);
        }
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("no file name"))?;
        let candidate = path.with_file_name(format!(".{}.candidate", name.to_string_lossy()));
        remove(&candidate)?;
        let written = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&candidate)?;
            file.write_all(content)?;
            file.sync_all()?;
            fs::set_permissions(&candidate, fs::Permissions::from_mode(mode))?;
            fs::rename(&candidate, path)
        })();
        if written.is_err() {
            let _ = remove(&candidate);
        }
        written.map(|()| true)
    }
}

fn captured(command: &mut Process) -> Option<String> {
    let output = command.stderr(Stdio::null()).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    while text.ends_with('\n') {
        text.pop();
    }
    Some(text)
}

/// `rm -f`: a missing file is fine.
pub fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Holds the node's WireGuard lock for up to `wait`. Port of `peer_dns::hold`.
pub fn hold(host: &Host) -> io::Result<Option<fs::File>> {
    if let Some(parent) = host.lock.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&host.lock)?;
    let deadline = std::time::Instant::now() + host.lock_wait;
    loop {
        match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(Some(file)),
            Err(rustix::io::Errno::WOULDBLOCK) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(rustix::io::Errno::WOULDBLOCK) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
    }
}

/// A WireGuard key as `wg` prints it: 43 base64 characters and `=`.
pub fn is_key(value: &str) -> bool {
    value.len() == 44
        && value.ends_with('=')
        && value.as_bytes()[..43]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
}

/// The node's key pair. A missing or empty key file gets a new key, written 0600 before anything reads it; an existing
/// key is never replaced. Answers the public key and whether the key is new. Port of `wireguard_peer::prepare_key`; the
/// key is made and its public key derived in-process (the old agent's `host::wireguard_key_read`), so no tool sees it.
pub fn ensure_key(host: &Host) -> Result<(String, bool), &'static str> {
    const FAILED: &str = "wireguard.key_failed";
    host.ensure_directory().map_err(|_| FAILED)?;
    let path = host.key();
    let existing = fs::read(&path).ok().filter(|bytes| !bytes.is_empty());
    let (private, created) = match existing {
        Some(bytes) => (Zeroizing::new(bytes), false),
        None => {
            let key = host.new_private().ok_or(FAILED)?;
            let bytes = Zeroizing::new(format!("{}\n", key.trim()).into_bytes());
            host.publish_private(&path, &bytes).map_err(|_| FAILED)?;
            (bytes, true)
        }
    };
    let public = public_key(&private).ok_or(FAILED)?;
    Ok((public, created))
}

/// The public key of a private key file's content (base64 of 32 bytes, an optional newline). None for anything else.
pub fn public_key(private: &[u8]) -> Option<String> {
    let wire = private.strip_suffix(b"\n").unwrap_or(private);
    let bytes = Zeroizing::new(STANDARD.decode(wire).ok()?);
    let key: Zeroizing<[u8; 32]> = Zeroizing::new(bytes.as_slice().try_into().ok()?);
    if key.iter().all(|&b| b == 0) {
        return None;
    }
    Some(STANDARD.encode(SecretKey::from(*key).public_key().as_bytes()))
}

/// The `PostUp` line that loads the private key from its file, so no configuration holds the key. Port of the old
/// hub's `PostUp = wg set %i private-key …` (`NodeWireGuardHubInput::render`).
pub fn key_hook(host: &Host) -> String {
    format!("PostUp = wg set %i private-key {}", host.key().display())
}

/// Whether `systemctl is-active` says the interface's unit runs.
pub fn active(host: &Host) -> bool {
    host.succeeds("systemctl", &["is-active", "--quiet", &host.service()])
}
