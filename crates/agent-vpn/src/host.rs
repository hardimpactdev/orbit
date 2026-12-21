//! Where the WireGuard actions find their files, the kernel and the few system tools they still run (`systemctl`,
//! `sysctl`, `resolvectl`, `apparmor_parser`). Tests point it at a sandbox folder, stub tools and an in-memory kernel.

use std::{
    fs, io,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use orbit_command::{BoundedCommand, Overflow};
use zeroize::Zeroizing;

/// Default time limit for system tools (`systemctl`, `sysctl`, `resolvectl`, `apparmor_parser`).
const TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// Cap on captured stdout per tool invocation; overflow kills the process group.
const TOOL_OUTPUT_LIMIT: usize = 1024 * 1024;
/// Fixed PATH passed after `env_clear` so system tools and test stubs resolve standard utilities
/// cleanly without inheriting caller environment variables.
const CLEAN_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

use super::kernel::{IpNet, KernelWg, Key};
use super::keys;
use super::net::Cidr;

/// Resolves a `host:port` endpoint.
pub type Resolver = dyn Fn(&str) -> io::Result<Vec<SocketAddr>> + Send + Sync;

/// Makes a new private key.
pub type KeyMaker = dyn Fn() -> io::Result<Zeroizing<Key>> + Send + Sync;

/// The node's WireGuard files, kernel and tools for one interface.
#[derive(Clone)]
pub struct Host {
    /// `/etc/wireguard`.
    pub wireguard: PathBuf,
    /// `/etc/sysctl.d`, where the hub keeps IPv4 forwarding on.
    pub sysctl: PathBuf,
    /// `/etc/apparmor.d`, where older agents extended the packaged wg-quick profile.
    pub apparmor: PathBuf,
    /// `/etc/systemd/system`, where the boot unit lives.
    pub systemd: PathBuf,
    /// The WireGuard interface name. It defaults to the name prefix.
    pub interface: String,
    /// The agent binary the boot unit runs: `/opt/<prefix>-agent/current/bin/orbit-agent`.
    pub agent: PathBuf,
    /// The lock every WireGuard and peer DNS change on the node shares.
    pub lock: PathBuf,
    /// The stub tool folder in tests, or `None` for the system tools.
    pub bin: Option<PathBuf>,
    pub lock_wait: Duration,
    pub kernel: Arc<dyn KernelWg>,
    pub resolver: Arc<Resolver>,
    pub keygen: Arc<KeyMaker>,
    /// How often the boot unit tries to resolve a peer endpoint, a second apart, while the network comes up.
    pub resolve_attempts: u32,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("wireguard", &self.wireguard)
            .field("interface", &self.interface)
            .field("agent", &self.agent)
            .finish_non_exhaustive()
    }
}

fn system_resolve(endpoint: &str) -> io::Result<Vec<SocketAddr>> {
    endpoint.to_socket_addrs().map(Iterator::collect)
}

impl Host {
    /// The system host of `interface` for the agent installed under `prefix`.
    pub fn system(interface: &str, prefix: &str) -> Self {
        Self {
            wireguard: PathBuf::from("/etc/wireguard"),
            sysctl: PathBuf::from("/etc/sysctl.d"),
            apparmor: PathBuf::from("/etc/apparmor.d"),
            systemd: PathBuf::from("/etc/systemd/system"),
            interface: interface.into(),
            agent: PathBuf::from(format!("/opt/{prefix}-agent/current/bin/orbit-agent")),
            lock: PathBuf::from(format!("/run/lock/{interface}-wireguard.lock")),
            bin: None,
            lock_wait: Duration::from_secs(30),
            kernel: Arc::new(super::netlink::Netlink),
            resolver: Arc::new(system_resolve),
            keygen: Arc::new(keys::generate),
            resolve_attempts: 30,
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.wireguard.join(name)
    }

    /// `<interface>.conf`: the interface, its peers and no key. The boot unit applies it.
    pub fn config(&self) -> PathBuf {
        self.path(&format!("{}.conf", self.interface))
    }

    /// `<interface>.key`: the node's private key, root only. It never leaves the node.
    pub fn key(&self) -> PathBuf {
        self.path(&format!("{}.key", self.interface))
    }

    /// `<interface>.dns-link`: the peer DNS marker (link, server, routing domains). The boot unit applies it.
    pub fn dns_link(&self) -> PathBuf {
        self.path(&format!("{}.dns-link", self.interface))
    }

    /// `<interface>.fenced`: present once a relocation fenced this node's hub. While it is there no hub file is
    /// applied to the interface, by `wireguard-up`, `vpn.converge` or a switch rollback.
    pub fn fence(&self) -> PathBuf {
        self.path(&format!("{}.fenced", self.interface))
    }

    /// Evidence of the peer input last applied to this interface.
    pub fn peer_input(&self) -> PathBuf {
        self.path(&format!("{}.peer-input.json", self.interface))
    }

    /// Recorded host endpoint routes (`out_interface`, `source_ip`) for promoted Cluster LAN peers.
    pub fn lan_routes(&self) -> PathBuf {
        self.path(&format!("{}.lan-routes.json", self.interface))
    }

    /// `orbit-vpn@<interface>.service`: the boot unit. It is keyed by the interface, so two installations that share
    /// one interface share one unit.
    pub fn service(&self) -> String {
        format!("orbit-vpn@{}.service", self.interface)
    }

    /// `wg-quick@<interface>.service`: the unit older agents used.
    pub fn legacy_service(&self) -> String {
        format!("wg-quick@{}.service", self.interface)
    }

    fn program(&self, name: &str) -> PathBuf {
        match &self.bin {
            Some(bin) => bin.join(name),
            None => PathBuf::from(match name {
                "sysctl" | "apparmor_parser" => "/usr/sbin",
                _ => "/usr/bin",
            })
            .join(name),
        }
    }

    fn command(&self, name: &str, timeout: Duration) -> BoundedCommand {
        let mut command = BoundedCommand::new(self.program(name), timeout);
        command
            .env_clear()
            .env("PATH", CLEAN_PATH)
            .output_limit(TOOL_OUTPUT_LIMIT)
            .on_overflow(Overflow::Kill);
        command
    }

    /// Whether a tool exists, so a missing optional tool is not an error.
    pub fn has_tool(&self, name: &str) -> bool {
        self.program(name).is_file()
    }

    /// Whether a tool exits 0. Its output is discarded.
    pub fn succeeds(&self, name: &str, arguments: &[&str]) -> bool {
        let mut command = self.command(name, TOOL_TIMEOUT);
        command.args(arguments).discard_stdout().discard_stderr();
        command.run().is_ok_and(|output| output.success())
    }

    /// A tool's standard output without trailing newlines, when it exits 0.
    pub fn read(&self, name: &str, arguments: &[&str]) -> Option<String> {
        self.read_bounded(TOOL_TIMEOUT, name, arguments)
    }

    /// Like [`Host::read`], with an explicit time limit.
    pub fn read_bounded(
        &self,
        timeout: Duration,
        name: &str,
        arguments: &[&str],
    ) -> Option<String> {
        let mut command = self.command(name, timeout);
        command.args(arguments).discard_stderr();
        let output = command.run().ok()?;
        if !output.success() {
            return None;
        }
        let mut text = output.stdout_lossy();
        while text.ends_with('\n') {
            text.pop();
        }
        Some(text)
    }

    /// The interface's first IPv4 address with its prefix, read over netlink.
    pub fn address(&self) -> io::Result<Option<Cidr>> {
        let Some(link) = self.kernel.link(&self.interface)? else {
            return Ok(None);
        };
        Ok(self
            .kernel
            .addresses(link.index)?
            .into_iter()
            .find_map(|net| match net.addr {
                IpAddr::V4(ip) => Some(Cidr {
                    ip,
                    prefix: net.prefix,
                }),
                IpAddr::V6(_) => None,
            }))
    }

    /// Finds another interface that owns the address before a peer tunnel can claim it.
    pub fn address_owner(&self, ip: std::net::Ipv4Addr) -> Result<Option<String>, String> {
        self.kernel
            .address_owner(IpAddr::V4(ip), &self.interface)
            .map_err(|error| format!("wireguard.address_read_failed: {error}"))
    }

    /// Resolves an endpoint, trying `attempts` times a second apart.
    pub fn resolve(&self, endpoint: &str, attempts: u32) -> Result<Vec<SocketAddr>, String> {
        let mut last = String::new();
        for attempt in 0..attempts.max(1) {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            match (self.resolver)(endpoint) {
                Ok(found) if !found.is_empty() => return Ok(found),
                Ok(_) => last = "no address".into(),
                Err(error) => last = error.to_string(),
            }
        }
        Err(format!("{endpoint}: {last}"))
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

    /// Writes a file through a candidate and a rename ([`orbit_atomic_file`]); an unchanged file only has its mode
    /// corrected. Answers whether the content changed.
    pub fn publish(&self, path: &Path, content: &[u8], mode: u32) -> io::Result<bool> {
        orbit_atomic_file::Publish::new(mode).write_if_changed(path, content)
    }
}

/// `rm -f`: a missing file is fine.
pub fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Holds the node's WireGuard lock for up to `wait`.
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

/// The node's private key, read from its file.
pub fn private_key(host: &Host) -> Result<Zeroizing<Key>, &'static str> {
    let text = Zeroizing::new(fs::read_to_string(host.key()).map_err(|_| "wireguard.key_failed")?);
    keys::decode(&text).ok_or("wireguard.key_failed")
}

/// The node's key pair. A missing or empty key file gets a new key, written 0600 before anything reads it; an existing
/// key is never replaced. Answers the private key, the public key and whether the key is new.
pub fn ensure_key(host: &Host) -> Result<(Zeroizing<Key>, String, bool), &'static str> {
    const FAILED: &str = "wireguard.key_failed";
    host.ensure_directory().map_err(|_| FAILED)?;
    let path = host.key();
    let existing = fs::read(&path)
        .ok()
        .map(Zeroizing::new)
        .filter(|bytes| !bytes.is_empty());
    let (private, created) = match existing {
        Some(bytes) => {
            let text = std::str::from_utf8(&bytes).map_err(|_| FAILED)?;
            (keys::decode(text).ok_or(FAILED)?, false)
        }
        None => {
            let key = (host.keygen)().map_err(|_| FAILED)?;
            let text = Zeroizing::new(format!("{}\n", keys::encode(&key)));
            host.publish_private(&path, text.as_bytes())
                .map_err(|_| FAILED)?;
            (key, true)
        }
    };
    let public = keys::encode(&keys::public(&private));
    Ok((private, public, created))
}

/// The interface's addresses for the kernel, from the input's IPv4 address.
pub fn addresses(address: Cidr) -> Vec<IpNet> {
    vec![IpNet::from(address)]
}
