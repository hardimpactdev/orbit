//! Rex on Linux: one systemd unit, [`UNIT`], that runs as the node's login user and listens on a private Unix socket.
//!
//! Only an order starts it. The unit has no `[Install]` section, so a boot leaves Rex off until the Hub has said who may
//! connect. It outlives the agent: after an update or a restart the first order finds it and, when it is still the one
//! that order asks for, leaves its sessions alone.
//!
//! systemd makes the folders. Each account has a state folder of its own, which nobody else may enter and which stays
//! when the Terminal goes off or another account takes over.

use std::{
    fs, io,
    net::Ipv4Addr,
    os::unix::fs::{FileTypeExt as _, MetadataExt as _},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use orbit_atomic_file::Publish;
use orbit_command::BoundedCommand;
use orbit_proto::{ActionError, remote_control::DropPeerScope};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::UnixStream,
    time::{Instant, sleep, timeout_at},
};

use super::{Relay, RexService, StartError};

/// The only unit this module touches. The Rex package brings units of its own, which are its user's.
pub const UNIT: &str = "orbit-rex.service";

/// How long one `systemctl` command may take. A stop waits up to systemd's 90 seconds for the unit's processes.
const COMMAND_LIMIT: Duration = Duration::from_secs(120);

/// How long Rex may take from its start until it answers on its socket.
const PROBE_LIMIT: Duration = Duration::from_secs(10);
const PROBE_RETRY: Duration = Duration::from_millis(100);

/// The longest reason of a failed command that an error keeps, in characters.
const REASON: usize = 300;

/// Where the unit's file is on this host.
#[must_use]
pub fn unit_file() -> PathBuf {
    Host::unit_file(Path::new("/"))
}

/// The unit that runs Rex as `login_user`, whose name [`orbit_proto::is_login_user`] accepts: nothing in it means
/// anything to systemd.
fn render(login_user: &str) -> String {
    format!(
        "# Managed by Orbit. Remote Control Terminal: Orbit Agent relays the peers it allows to this socket.
[Unit]
Description=Orbit Remote Control Terminal

[Service]
User={login_user}
RuntimeDirectory=orbit-rex
RuntimeDirectoryMode=0700
StateDirectory=orbit-rex/{login_user}
StateDirectoryMode=0700
ExecStart=/usr/bin/rex server run --listen unix:///run/orbit-rex/server.sock --state-dir /var/lib/orbit-rex/{login_user} --socket-mode 0600 --log-format text
"
    )
}

/// Runs `systemctl` with these arguments, and answers what it printed or why it failed.
pub type Systemctl = dyn Fn(&[&str]) -> Result<String, String> + Send + Sync;
/// The uid of a local account, none when the node has no such account.
pub type Uid = dyn Fn(&str) -> io::Result<Option<u32>> + Send + Sync;

/// The machine Rex runs on.
pub struct Host {
    /// `/`, except in tests.
    pub root: PathBuf,
    pub systemctl: Box<Systemctl>,
    pub uid: Box<Uid>,
}

/// Rex as [`UNIT`].
pub struct LinuxRex {
    host: Arc<Host>,
    /// The account of the last start, which must own the socket.
    owner: Mutex<Option<u32>>,
}

impl LinuxRex {
    #[must_use]
    pub fn new(host: Host) -> Self {
        Self {
            host: Arc::new(host),
            owner: Mutex::new(None),
        }
    }

    /// Rex on this machine. `uid` reads its accounts.
    pub fn system(uid: impl Fn(&str) -> io::Result<Option<u32>> + Send + Sync + 'static) -> Self {
        Self::new(Host {
            root: "/".into(),
            systemctl: Box::new(systemctl),
            uid: Box::new(uid),
        })
    }

    /// Runs `work` off the async runtime: systemd may take its time.
    async fn on_host<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Host) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let host = Arc::clone(&self.host);
        tokio::task::spawn_blocking(move || work(&host))
            .await
            .map_err(io::Error::other)?
    }
}

impl RexService for LinuxRex {
    async fn start(&self, login_user: &str) -> Result<(), StartError> {
        let user = login_user.to_owned();
        let (owner, installed) = self
            .on_host(move |host| Ok((host.owner(&user)?, host.has_rex()?)))
            .await
            .map_err(StartError::Failed)?;
        if !installed {
            return Err(StartError::NotInstalled);
        }
        *self.owner.lock().unwrap_or_else(PoisonError::into_inner) = Some(owner);
        let unit = render(login_user);
        let wanted = unit.clone();
        let current = self
            .on_host(move |host| host.runs(&wanted))
            .await
            .map_err(StartError::Failed)?;
        if current && self.host.connect(owner).await.is_ok() {
            tracing::debug!(unit = UNIT, "Rex already runs as ordered");
            return Ok(());
        }
        self.on_host(move |host| host.replace(&unit))
            .await
            .map_err(StartError::Failed)?;
        tracing::info!(unit = UNIT, "started Rex");
        Ok(())
    }

    async fn probe(&self) -> io::Result<PathBuf> {
        let owner = *self.owner.lock().unwrap_or_else(PoisonError::into_inner);
        let owner = owner.ok_or_else(|| io::Error::other("Rex was not started"))?;
        let deadline = Instant::now() + PROBE_LIMIT;
        loop {
            // systemd counts Rex as started before it listens.
            let refused = match timeout_at(deadline, self.host.connect(owner)).await {
                Ok(Ok(())) => return Ok(self.host.socket()),
                Ok(Err(refused)) => refused,
                Err(late) => late.into(),
            };
            if Instant::now() + PROBE_RETRY >= deadline {
                return Err(refused);
            }
            sleep(PROBE_RETRY).await;
        }
    }

    async fn stop(&self) -> io::Result<()> {
        self.on_host(Host::remove).await
    }
}

impl Host {
    fn unit_file(root: &Path) -> PathBuf {
        root.join("etc/systemd/system").join(UNIT)
    }

    fn socket(&self) -> PathBuf {
        self.root.join("run/orbit-rex/server.sock")
    }

    /// The uid of the account Rex may run as.
    fn owner(&self, login_user: &str) -> io::Result<u32> {
        let refused = |why| Err(io::Error::new(io::ErrorKind::InvalidInput, why));
        if !orbit_proto::is_login_user(login_user) {
            return refused("the login_user is no account name, or root");
        }
        match (self.uid)(login_user)? {
            None => refused("the login_user has no account on this node"),
            Some(0) => refused("the login_user is root under another name"),
            Some(uid) => Ok(uid),
        }
    }

    fn has_rex(&self) -> io::Result<bool> {
        match fs::metadata(self.root.join("usr/bin/rex")) {
            Ok(meta) => Ok(meta.is_file() && meta.mode() & 0o111 != 0),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Whether systemd runs exactly `unit`.
    fn runs(&self, unit: &str) -> io::Result<bool> {
        match fs::read(Self::unit_file(&self.root)) {
            Ok(held) if held == unit.as_bytes() => {}
            Ok(_) => return Ok(false),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        }
        let shown = self.show()?;
        Ok(shown.active == "active" && !shown.outdated)
    }

    /// Starts `unit` in place of whatever runs. The old one ends before its file goes: cut off at any point, this leaves
    /// a unit that is stopped or that [`Self::runs`] tells apart, never an old Rex under the new file.
    fn replace(&self, unit: &str) -> io::Result<()> {
        self.halt()?;
        Publish::new(0o644).write_if_changed(&Self::unit_file(&self.root), unit.as_bytes())?;
        self.systemctl(&["daemon-reload"])?;
        self.systemctl(&["start", "--", UNIT])?;
        Ok(())
    }

    /// Stops Rex and takes the unit away. State folders stay.
    fn remove(&self) -> io::Result<()> {
        let shown = self.halt()?;
        let file = Self::unit_file(&self.root);
        let exists = match fs::symlink_metadata(&file) {
            Ok(_) => true,
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(err),
        };
        if exists {
            // The unit asks for no boot, but someone may have linked it to one.
            self.systemctl(&["disable", "--", UNIT])?;
            fs::remove_file(&file)?;
        }
        // systemd may still hold a unit whose file an earlier removal deleted before it was cut off.
        if exists || shown.loaded {
            self.systemctl(&["daemon-reload"])?;
            tracing::info!(unit = UNIT, "removed Rex's unit");
        }
        Ok(())
    }

    /// Stops the unit unless it is stopped, and answers what systemd said of it before.
    fn halt(&self) -> io::Result<Shown> {
        let shown = self.show()?;
        if !matches!(shown.active.as_str(), "inactive" | "failed") {
            self.systemctl(&["stop", "--", UNIT])?;
        }
        if shown.active != "inactive" {
            // Only a unit that failed has something to forget.
            let _ = self.systemctl(&["reset-failed", "--", UNIT]);
        }
        Ok(shown)
    }

    fn show(&self) -> io::Result<Shown> {
        let asked = "--property=LoadState,ActiveState,NeedDaemonReload";
        let shown = self.systemctl(&["show", asked, "--", UNIT])?;
        let value = |name: &str| {
            let mut lines = shown.lines();
            lines.find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        };
        let active = value("ActiveState").filter(|state| !state.is_empty());
        Ok(Shown {
            active: active
                .ok_or_else(|| io::Error::other("systemctl show: systemd gave no state"))?
                .to_owned(),
            loaded: value("LoadState").is_some_and(|state| state != "not-found"),
            outdated: value("NeedDaemonReload") == Some("yes"),
        })
    }

    fn systemctl(&self, args: &[&str]) -> io::Result<String> {
        (self.systemctl)(args).map_err(|why| {
            let why = orbit_redact::redact_credentials(&why);
            let words: Vec<_> = why.split_whitespace().collect();
            let why: String = words.join(" ").chars().take(REASON).collect();
            io::Error::other(format!("systemctl {}: {why}", args[0]))
        })
    }

    /// Connects to Rex once. Only a socket that `owner` alone may open counts.
    async fn connect(&self, owner: u32) -> io::Result<()> {
        let socket = self.socket();
        let meta = fs::symlink_metadata(&socket)?;
        if !meta.file_type().is_socket() || meta.uid() != owner || meta.mode() & 0o777 != 0o600 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Rex's socket is not private to its account",
            ));
        }
        UnixStream::connect(&socket).await.map(drop)
    }
}

/// The params of [`orbit_proto::action::REMOTE_CONTROL_DROP_PEER`] on Linux. A node without VMs has no `instance_id` to
/// limit a drop to: one that names it was meant for another host, and dropping less than asked must not pass for done.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DropPeer {
    peer_ip: Ipv4Addr,
    #[serde(default)]
    scope: DropPeerScope,
}

/// `remote_control.drop_peer`: ends the peer's Terminal streams at once and refuses it for a while, unless the scope is
/// the host's screen, which Linux does not serve. Answers `{"dropped"}`, the VM route connections closed: none here.
///
/// # Errors
/// `remote_control.params_invalid`, and nobody was dropped.
pub fn drop_peer<S: RexService>(relay: &Relay<S>, params: &Value) -> Result<Value, ActionError> {
    let DropPeer { peer_ip, scope } = DropPeer::deserialize(params).map_err(|_| {
        ActionError::coded(
            "remote_control.params_invalid",
            "a drop on Linux takes the IPv4 address peer_ip and the scope all, host or terminal",
        )
    })?;
    relay.drop_peer(peer_ip, scope);
    Ok(json!({"dropped": 0}))
}

/// Tells the relay when the agent's bus connection comes and goes.
pub fn on_bus_event<S: RexService>(relay: &Relay<S>, event: &async_nats::Event) {
    match event {
        async_nats::Event::Connected => relay.bus_connected(),
        async_nats::Event::Disconnected | async_nats::Event::Closed => relay.bus_disconnected(),
        _ => {}
    }
}

/// What systemd says about the unit.
struct Shown {
    /// `ActiveState`.
    active: String,
    /// Whether systemd holds the unit, with or without its file.
    loaded: bool,
    /// Whether systemd holds another file than the one on disk.
    outdated: bool,
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    let mut command = BoundedCommand::new("systemctl", COMMAND_LIMIT);
    command.args(args).output_limit(16 * 1024);
    let ended = command.run().map_err(|error| error.to_string())?;
    if ended.success() {
        Ok(ended.stdout_lossy())
    } else {
        Err(ended.stderr_lossy())
    }
}

#[cfg(test)]
#[path = "linux_tests.rs"]
mod tests;
