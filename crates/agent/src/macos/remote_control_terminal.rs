//! Rex on macOS: one LaunchDaemon, [`LABEL`], that runs the server inside `Rex.app` as the node's login user, on a
//! private Unix socket. The shared relay ([`orbit_agent::remote_control_terminal`]) is the only way to it from another
//! node. The user's own `Rex.app` has its own server and stays as it is.
//!
//! The daemon outlives the agent: after an update or a restart the first order finds it and, when it is still the one
//! that order asks for, leaves its sessions alone. launchd also starts it at boot, behind a relay that admits nobody
//! until the Hub has said who may connect.
//!
//! launchd makes no folders, and gives up root before it opens the logs. So the agent makes them for the account. What
//! Rex keeps for an account is in a folder that nobody else may enter. It stays when the Terminal goes off, when another
//! account takes over and when the node is removed.

use std::{
    fs, io,
    net::Ipv4Addr,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _, lchown},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use futures::future::BoxFuture;
use orbit_agent::remote_control_terminal::{
    Relay, RexService, StartError, connect, converge as apply, dial, read, read_order, reason,
    wait_for_socket,
};
use orbit_atomic_file::Publish;
use orbit_command::BoundedCommand;
use orbit_proto::{
    ActionError,
    remote_control::{DropPeerScope, RemoteControlTerminalOrder},
    state::NodeRemoteControlTerminalStatus as Status,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{runtime::Handle, sync::Notify};

use super::{
    context::{self, MacContext},
    host, vmpal,
    wireguard::WireGuardManager,
};

/// The only launchd job this module touches.
const LABEL: &str = "dev.hardimpact.orbit.rex";
/// Rex's server. Never the `rex` of a `PATH`: Homebrew's formula of that name is another program.
const REX: &str = "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";
const RUNTIME: &str = "/var/run/orbit-rex";
const SOCKET: &str = "/var/run/orbit-rex/server.sock";
/// Holds one folder for each account.
const STATE: &str = "/var/db/orbit-rex";
/// Where every log of Orbit is. Rex's folder in it holds one for each account.
const LOGS: &str = "/Library/Logs/Orbit";

/// `launchctl print` exits with this when launchd does not hold the job.
const NO_SERVICE: i32 = 113;
const COMMAND_LIMIT: Duration = Duration::from_secs(30);
/// launchd kills a job 20 seconds after it asked it to stop.
const STOP_LIMIT: Duration = Duration::from_secs(24);
const STOP_POLL: Duration = Duration::from_millis(100);
const BOOTSTRAP_ATTEMPTS: usize = 5;
const BOOTSTRAP_RETRY: Duration = Duration::from_millis(200);

pub(super) type Terminal = Relay<MacRex>;

/// The Terminal of this Mac, closed until its first order. `report_wanted` wakes the state publisher.
pub(super) fn system(wireguard: WireGuardManager, report_wanted: Arc<Notify>) -> Arc<Terminal> {
    let rex = MacRex::new(Host::system(), move || context::wireguard_ip(&wireguard));
    Arc::new(Relay::new(rex, report_wanted))
}

/// `remote_control_terminal.converge`: brings the Terminal to the order in `params`. Answers
/// `{"status", "digest", "state"}`: a Terminal that cannot serve is a status, not a failed order.
///
/// Orders run on the agent's blocking threads. The relay goes on accepting on its runtime.
pub(super) fn converge(ctx: &MacContext, params: &Value) -> Result<Value, ActionError> {
    let order = read_order(params)?;
    let report = Handle::current().block_on(apply(&ctx.terminal, order));
    ctx.terminal.want_report();
    let state = ctx.fast_baseline_node_state();
    Ok(json!({"status": report.status, "digest": report.digest, "state": state}))
}

/// Turns the Terminal off for `node.remove`. While Rex runs on, the node must stay.
pub(super) fn retire(ctx: &MacContext) -> Result<(), ActionError> {
    let off = RemoteControlTerminalOrder::disabled();
    let report = Handle::current().block_on(apply(&ctx.terminal, off));
    ctx.terminal.want_report();
    if report.status == Some(Status::Off) {
        return Ok(());
    }
    Err(ActionError::coded(
        "remote_control.setup_failed",
        "could not stop the Remote Control Terminal",
    ))
}

/// Removes the daemon as the agent leaves the node: an order may have started it again since [`retire`].
pub(super) fn teardown() -> io::Result<()> {
    Host::system().remove()
}

#[derive(Deserialize)]
struct DropPeer {
    peer_ip: Ipv4Addr,
    #[serde(default)]
    instance_id: Option<u64>,
    #[serde(default)]
    scope: DropPeerScope,
}

/// `remote_control.drop_peer`: ends the peer's connections that `scope` names and refuses it there for a while. An
/// `instance_id` limits it to one VM, which has no Terminal. Answers `{"dropped"}`, the VM route connections closed.
pub(super) fn drop_peer(ctx: &MacContext, params: &Value) -> Result<Value, ActionError> {
    let wanted = "a drop takes the IPv4 address peer_ip, the scope all, host or terminal, and an instance_id except \
                  with the scope terminal";
    let invalid = || ActionError::coded("remote_control.params_invalid", wanted);
    // serde would read {"terminal": null} as the scope too.
    if params.get("scope").is_some_and(|scope| !scope.is_string()) {
        return Err(invalid());
    }
    let order: DropPeer = read(params, wanted)?;
    match (order.instance_id, order.scope) {
        (Some(_), DropPeerScope::Terminal) => Err(invalid()),
        (None, DropPeerScope::Terminal) => {
            ctx.terminal.drop_peer(order.peer_ip, order.scope);
            Ok(json!({"dropped": 0}))
        }
        // Calls back only without an instance_id.
        (_, scope) => vmpal::drop_peer_with_host(&ctx.routes, params, |peer| {
            // First: the Terminal must end also when the host cannot save its refusal.
            ctx.terminal.drop_peer(peer, scope);
            ctx.remote_control.drop_peer(peer)
        }),
    }
}

/// The LaunchDaemon that runs Rex as `login_user`, whose name [`orbit_proto::is_login_user`] accepts: nothing in it
/// means anything to XML or in a path.
fn definition(login_user: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>AssociatedBundleIdentifiers</key>
  <array>
    <string>dev.hardimpact.orbit.agent</string>
  </array>
  <key>UserName</key><string>{login_user}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{REX}</string>
    <string>server</string>
    <string>run</string>
    <string>--listen</string>
    <string>unix://{SOCKET}</string>
    <string>--state-dir</string>
    <string>{STATE}/{login_user}</string>
    <string>--socket-mode</string>
    <string>0600</string>
    <string>--log-format</string>
    <string>text</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{LOGS}/rex/{login_user}/rex.log</string>
  <key>StandardErrorPath</key><string>{LOGS}/rex/{login_user}/rex.err.log</string>
</dict>
</plist>
"#
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Account {
    uid: u32,
    gid: u32,
}

/// `root:wheel`.
const ROOT: Account = Account { uid: 0, gid: 0 };

/// What the service asks of macOS besides its files.
trait System: Send + Sync + 'static {
    /// Runs `launchctl` with these arguments. Answers its exit code and what it printed as the error.
    fn launchctl(&self, args: &[&str]) -> io::Result<(Option<i32>, String)>;

    /// The local account of that name, none when there is no such account or it is root.
    fn account(&self, login_user: &str) -> Option<Account>;

    /// Gives `path` itself, never what it links to, to `owner`.
    fn chown(&self, path: &Path, owner: Account) -> io::Result<()>;

    /// Opens a connection to Rex's socket and closes it.
    fn dial(&self, socket: PathBuf) -> BoxFuture<'static, io::Result<()>>;
}

struct ThisMac;

impl System for ThisMac {
    fn launchctl(&self, args: &[&str]) -> io::Result<(Option<i32>, String)> {
        let mut command = BoundedCommand::new("/bin/launchctl", COMMAND_LIMIT);
        command.args(args);
        let ended = command.run().map_err(io::Error::other)?;
        Ok((ended.code(), ended.stderr_lossy()))
    }

    fn account(&self, login_user: &str) -> Option<Account> {
        let user = host::resolve_unprivileged_user(login_user).ok()?;
        Some(Account {
            uid: user.uid,
            gid: user.gid,
        })
    }

    fn chown(&self, path: &Path, owner: Account) -> io::Result<()> {
        lchown(path, Some(owner.uid), Some(owner.gid))
    }

    fn dial(&self, socket: PathBuf) -> BoxFuture<'static, io::Result<()>> {
        Box::pin(dial(socket))
    }
}

/// The Mac that Rex runs on.
struct Host {
    /// `/`, except in tests.
    root: PathBuf,
    system: Box<dyn System>,
    stop_limit: Duration,
}

/// Rex as [`LABEL`].
pub(super) struct MacRex {
    host: Arc<Host>,
    /// The Mac's active WireGuard address.
    wireguard_ip: Box<dyn Fn() -> Option<Ipv4Addr> + Send + Sync>,
    /// The account of the last start: its name, and the uid that must own the socket.
    account: Mutex<Option<(String, u32)>>,
}

impl MacRex {
    fn new(
        host: Host,
        wireguard_ip: impl Fn() -> Option<Ipv4Addr> + Send + Sync + 'static,
    ) -> Self {
        Self {
            host: Arc::new(host),
            wireguard_ip: Box::new(wireguard_ip),
            account: Mutex::new(None),
        }
    }

    /// Runs `work` off the async runtime: launchd may take its time.
    async fn on_host<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Host) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let host = Arc::clone(&self.host);
        tokio::task::spawn_blocking(move || work(&host))
            .await
            .map_err(io::Error::other)?
    }

    /// Whether Rex answers now on a socket private to `uid`.
    async fn answers(&self, uid: u32) -> bool {
        let dial = |path| self.host.system.dial(path);
        connect(&self.host.at(SOCKET), uid, dial).await.is_ok()
    }

    fn account(&self) -> Option<(String, u32)> {
        let account = self.account.lock().unwrap_or_else(PoisonError::into_inner);
        account.clone()
    }
}

impl RexService for MacRex {
    async fn start(&self, login_user: &str) -> Result<(), StartError> {
        let user = login_user.to_owned();
        let (account, installed) = self
            .on_host(move |host| Ok((host.account_of(&user)?, host.has_rex()?)))
            .await
            .map_err(StartError::Failed)?;
        if !installed {
            return Err(StartError::NotInstalled);
        }
        *self.account.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((login_user.to_owned(), account.uid));
        let user = login_user.to_owned();
        let current = self
            .on_host(move |host| host.runs(&user))
            .await
            .map_err(StartError::Failed)?;
        if current && self.answers(account.uid).await {
            tracing::debug!(label = LABEL, "Rex already runs as ordered");
            return Ok(());
        }
        let user = login_user.to_owned();
        self.on_host(move |host| host.replace(&user, account))
            .await
            .map_err(StartError::Failed)?;
        tracing::info!(label = LABEL, "started Rex");
        Ok(())
    }

    async fn probe(&self) -> io::Result<PathBuf> {
        let account = self.account();
        let (_, uid) = account.ok_or_else(|| io::Error::other("Rex was not started"))?;
        let socket = self.host.at(SOCKET);
        wait_for_socket(&socket, uid, |path| self.host.system.dial(path)).await?;
        Ok(socket)
    }

    async fn is_healthy(&self) -> bool {
        let Some((login_user, _)) = self.account() else {
            return false;
        };
        let runs = self
            .on_host(move |host| Ok(host.has_rex()? && host.runs(&login_user)?))
            .await;
        runs.unwrap_or(true) && self.probe().await.is_ok()
    }

    async fn stop(&self) -> io::Result<()> {
        self.on_host(Host::remove).await
    }

    fn check_listen_ip(&self, ip: Ipv4Addr) -> Result<(), &'static str> {
        if (self.wireguard_ip)() == Some(ip) {
            Ok(())
        } else {
            Err("the listen_ip is not this Mac's active WireGuard address")
        }
    }
}

impl Host {
    fn system() -> Self {
        Self {
            root: "/".into(),
            system: Box::new(ThisMac),
            stop_limit: STOP_LIMIT,
        }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }

    fn plist(&self) -> PathBuf {
        self.at("/Library/LaunchDaemons")
            .join(format!("{LABEL}.plist"))
    }

    /// The account Rex may run as.
    fn account_of(&self, login_user: &str) -> io::Result<Account> {
        let account = orbit_proto::is_login_user(login_user)
            .then(|| self.system.account(login_user))
            .flatten();
        account.filter(|account| account.uid != 0).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the login_user is no account of this Mac, or root",
            )
        })
    }

    fn has_rex(&self) -> io::Result<bool> {
        match fs::metadata(self.at(REX)) {
            Ok(meta) => Ok(meta.is_file() && meta.mode() & 0o111 != 0),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Whether launchd holds exactly the daemon of `login_user`. [`Self::replace`] never changes the file of a daemon
    /// that is loaded.
    fn runs(&self, login_user: &str) -> io::Result<bool> {
        match fs::read(self.plist()) {
            Ok(held) if held == definition(login_user).as_bytes() => self.is_loaded(),
            Ok(_) => Ok(false),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Starts the daemon of `login_user` in place of whatever runs. The old one ends before its file goes: cut off at any
    /// point, this leaves a daemon that is stopped or that [`Self::runs`] tells apart.
    fn replace(&self, login_user: &str, account: Account) -> io::Result<()> {
        self.halt()?;
        // It was the former account's, with whatever that account put there.
        unless_absent(fs::remove_dir_all(self.at(RUNTIME)))?;
        for (folder, mode, owner) in [
            (RUNTIME.to_owned(), 0o700, account),
            (STATE.to_owned(), 0o755, ROOT),
            (format!("{STATE}/{login_user}"), 0o700, account),
            (LOGS.to_owned(), 0o755, ROOT),
            (format!("{LOGS}/rex"), 0o755, ROOT),
            (format!("{LOGS}/rex/{login_user}"), 0o755, account),
        ] {
            self.make_folder(&self.at(&folder), mode, owner)?;
        }
        let plist = self.plist();
        Publish::new(0o644).write_if_changed(&plist, definition(login_user).as_bytes())?;
        self.system.chown(&plist, ROOT)?;
        self.bootstrap(&plist)
    }

    /// Makes `folder`, or corrects it. Only root may write to the folder it is in, so nobody can swap it meanwhile.
    fn make_folder(&self, folder: &Path, mode: u32, owner: Account) -> io::Result<()> {
        match fs::DirBuilder::new().mode(mode).create(folder) {
            Err(err) if err.kind() != io::ErrorKind::AlreadyExists => return Err(err),
            _ => {}
        }
        if !fs::symlink_metadata(folder)?.is_dir() {
            return Err(io::Error::other("one of Rex's folders is something else"));
        }
        fs::set_permissions(folder, fs::Permissions::from_mode(mode))?;
        self.system.chown(folder, owner)
    }

    /// launchd refuses a job for a moment after the one before it ended.
    fn bootstrap(&self, plist: &Path) -> io::Result<()> {
        let plist = plist.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let mut attempt = 1;
        loop {
            let (code, printed) = self.system.launchctl(&["bootstrap", "system", plist])?;
            if code == Some(0) {
                return Ok(());
            }
            if attempt == BOOTSTRAP_ATTEMPTS {
                return Err(refused("bootstrap", &printed));
            }
            attempt += 1;
            thread::sleep(BOOTSTRAP_RETRY);
        }
    }

    /// Stops Rex and takes its daemon and socket away. What Rex keeps for each account stays.
    fn remove(&self) -> io::Result<()> {
        let halted = self.halt();
        // Also when launchd did not stop it: then nobody reaches it, and the next boot does not start it.
        let plist = unless_absent(fs::remove_file(self.plist()));
        let runtime = unless_absent(fs::remove_dir_all(self.at(RUNTIME)));
        halted.and(plist).and(runtime)
    }

    /// Stops the daemon if launchd holds it, and waits until it is gone.
    fn halt(&self) -> io::Result<()> {
        if !self.is_loaded()? {
            return Ok(());
        }
        // The exit code does not tell a stopped job from one still stopping.
        let (_, printed) = self.system.launchctl(&["bootout", &target()])?;
        let deadline = Instant::now() + self.stop_limit;
        while self.is_loaded()? {
            if Instant::now() >= deadline {
                return Err(refused("bootout", &printed));
            }
            thread::sleep(STOP_POLL);
        }
        tracing::info!(label = LABEL, "stopped Rex");
        Ok(())
    }

    fn is_loaded(&self) -> io::Result<bool> {
        match self.system.launchctl(&["print", &target()])? {
            (Some(0), _) => Ok(true),
            (Some(NO_SERVICE), _) => Ok(false),
            (_, printed) => Err(refused("print", &printed)),
        }
    }
}

fn target() -> String {
    format!("system/{LABEL}")
}

fn refused(verb: &str, printed: &str) -> io::Error {
    io::Error::other(format!("launchctl {verb}: {}", reason(printed)))
}

fn unless_absent(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

#[cfg(test)]
pub(super) mod tests;
