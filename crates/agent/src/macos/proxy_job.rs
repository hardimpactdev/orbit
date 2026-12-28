//! The Mac internet and services LaunchDaemon and the agent's side of its handover.

use std::{
    fs, io,
    net::{IpAddr, SocketAddr, SocketAddrV4},
    os::unix::fs::{
        DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, chown,
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, ensure};
use orbit_agent_tools::agent_install::{
    launchd::{PROXY_DRAIN_WAIT, ProxyInstall, ProxyJob},
    swap,
};
use orbit_ai_forwarder::{BridgeState, Forwarder, PORT, PeerIdentity};
use orbit_atomic_file::Publish;
use orbit_proxy::identity::{self, Identity};
use tokio::{
    net::{TcpListener, TcpSocket, UnixListener},
    signal::unix::{SignalKind, signal},
    sync::mpsc,
    time::Instant,
};

use super::{
    AbortOnDrop,
    ai_forwarder::{Clones, clone_peer, identity as instance},
    host, lan_peers,
    vmpal::{BRIDGE, INTERNET},
};
use crate::proxy_checks::{Agent, seal_state_folder};

const HANDOVER: Duration = Duration::from_secs(30);
// Darwin's unprivileged nobody uid and gid (both -2).
const NOBODY: u32 = u32::MAX - 1;
const CHECKS: &str = "checks.sock";
const PROOF: &str = "node.proof";

#[derive(Clone, Copy)]
struct Doors {
    services: SocketAddr,
    internet: SocketAddrV4,
}

const DOORS: Doors = Doors {
    services: SocketAddr::V4(SocketAddrV4::new(BRIDGE, PORT)),
    internet: INTERNET,
};

struct Listeners {
    services: TcpListener,
    internet: TcpListener,
}

impl Doors {
    // Bind both before the job can answer its PID-specific services probe.
    fn bind(self) -> io::Result<Listeners> {
        Ok(Listeners {
            internet: bind(self.internet.into())?,
            services: bind(self.services)?,
        })
    }

    async fn reachable(self) -> bool {
        reachable(self.services).await && reachable(self.internet.into()).await
    }
}

fn bridge_up() -> bool {
    lan_peers::current_lan_addresses().contains(&BRIDGE)
}

fn bind(addr: SocketAddr) -> io::Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    // The second listener must actually answer before we release the first.
    // Darwin restricts this overlap to the same binding uid.
    socket.set_reuseport(true)?;
    socket.bind(addr)?;
    socket.listen(512)
}

fn check_directory(dir: &Path) -> anyhow::Result<()> {
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == host::effective_uid() && meta.mode() & 0o022 == 0,
        "unsafe proxy state directory"
    );
    Ok(())
}

fn shared_directory(dir: &Path) -> anyhow::Result<Publish> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    check_directory(dir)?;
    let file = if host::is_root() {
        chown(dir, Some(0), Some(NOBODY))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o750))?;
        Publish::new(0o640).owner(0, NOBODY)
    } else {
        Publish::new(0o600)
    };
    Ok(file)
}

/// If the job directory or the state folder above it is unsafe, keep the agent's
/// snapshots private. Never follow its symlinks or pass that path to the policy writer.
enum ProxyState {
    Shared(PathBuf, Publish),
    Private(tempfile::TempDir),
}

impl ProxyState {
    fn prepare(state: &Path, clones: &Clones) -> anyhow::Result<Self> {
        let dir = state.join("proxy");
        let (storage, file) = match seal_state_folder(state).and_then(|()| shared_directory(&dir)) {
            Ok(file) => (Self::Shared(dir, file), file),
            Err(error) => {
                tracing::warn!(%error, "using private in-process proxy state");
                let private = tempfile::Builder::new()
                    .permissions(fs::Permissions::from_mode(0o700))
                    .tempdir()?;
                (Self::Private(private), Publish::new(0o600))
            }
        };
        // A failed publication releases the revision lock. Keep serving the
        // last policy with unavailable identity until the next clone update.
        if let Err(error) = clones.publish_to(storage.dir(), file) {
            tracing::error!(%error, "could not publish proxy owners");
        }
        Ok(storage)
    }

    fn dir(&self) -> &Path {
        match self {
            Self::Shared(dir, _) => dir,
            Self::Private(temp) => temp.path(),
        }
    }

    fn checks(&self, proof: &str) -> anyhow::Result<UnixListener> {
        let Self::Shared(dir, file) = self else {
            anyhow::bail!("no safe shared directory for Orbit Proxy");
        };
        prepare_checks(dir, *file, proof)
    }
}

fn prepare_checks(dir: &Path, file: Publish, proof: &str) -> anyhow::Result<UnixListener> {
    file.write_if_changed(&dir.join(PROOF), proof.as_bytes())?;
    let staging = dir.join("checks.new");
    if let Err(e) = fs::remove_file(&staging)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e.into());
    }
    let listener = UnixListener::bind(&staging)?;
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o660))?;
    if host::is_root() {
        chown(&staging, Some(0), Some(NOBODY))?;
    }
    fs::rename(staging, dir.join(CHECKS))?;
    Ok(listener)
}

// Enter the read-only subdirectory before dropping privileges. The agent's
// private state directory can stay 0700. No NATS seed ever enters this process.
fn drop_privileges() -> io::Result<()> {
    if host::is_root() {
        // SAFETY: single-threaded startup, before any work is served. The group
        // array contains exactly one gid. Never continue on a partial drop.
        if unsafe {
            libc::setgroups(1, &NOBODY) != 0
                || libc::setgid(NOBODY) != 0
                || libc::setuid(NOBODY) != 0
        } {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn read_proof(dir: &Path) -> anyhow::Result<String> {
    use std::io::Read as _;
    let file = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join(PROOF))?;
    let meta = file.metadata()?;
    ensure!(private(&meta), "unsafe proxy proof");
    let mut proof = String::new();
    file.take(4096).read_to_string(&mut proof)?;
    ensure!(
        !proof.is_empty() && proof.len() < 4096 && proof.bytes().all(|b| b.is_ascii_graphic()),
        "invalid proxy proof"
    );
    Ok(proof)
}

fn private(meta: &fs::Metadata) -> bool {
    meta.is_file()
        && matches!(meta.mode() & 0o7777, 0o600 | 0o640)
        && (meta.uid() == 0 || meta.uid() == host::effective_uid())
}

async fn owner(dir: &Path, peer: IpAddr) -> PeerIdentity {
    // Only the agent can replace files inside the read-only directory.
    for name in ["owners.json", "owners.revision"] {
        if !dir
            .join(name)
            .symlink_metadata()
            .is_ok_and(|meta| private(&meta))
        {
            return PeerIdentity::Unavailable;
        }
    }
    match identity::resolve(dir, peer).await {
        Identity::Instance(id) => PeerIdentity::Container(instance(id)),
        Identity::Unknown => PeerIdentity::Unknown,
        _ => PeerIdentity::Unavailable,
    }
}

fn internet(dir: &Path, listen: SocketAddrV4) -> orbit_proxy::Config {
    let mut config =
        orbit_proxy::Config::new(listen.into(), orbit_proxy::Ipv4Cidr::slash_24(*listen.ip()));
    dir.clone_into(&mut config.owner_dir);
    dir.clone_into(&mut config.policy_dir);
    config.domain_mode = orbit_proxy::DomainMode::LogOnly;
    config
}

fn services(dir: &Path) -> anyhow::Result<Forwarder> {
    read_proof(dir)?;
    let agent = Agent(dir.join(CHECKS));
    let upstreams = agent.clone();
    let owners = dir.to_owned();
    let dir = dir.to_owned();
    Ok(Forwarder::bridge(agent.clone(), agent.clone(), move || {
        let (agent, dir) = (agent.clone(), dir.clone());
        Box::pin(async move {
            let (models, guards) = agent.state().await?;
            let proof = tokio::task::spawn_blocking(move || read_proof(&dir))
                .await
                .ok()?
                .ok()?;
            Some(BridgeState {
                models,
                guards,
                origin: None,
                proof,
            })
        })
    })?
    .with_direct(upstreams)?
    .with_peer_identity(move |peer| {
        let dir = owners.clone();
        Box::pin(async move { owner(&dir, peer).await })
    }))
}

pub(crate) fn main(state: Option<PathBuf>) -> anyhow::Result<std::process::ExitCode> {
    let state = state.unwrap_or_else(|| PathBuf::from(super::state_dir()));
    let dir = state.join("proxy");
    check_directory(&dir)?;
    std::env::set_current_dir(dir)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // Both sockets may overlap the root agent during handover.
    let initial = {
        let _entered = rt.enter();
        bridge_up().then(|| DOORS.bind()).transpose()?
    };
    drop_privileges()?;
    tracing_subscriber::fmt().with_ansi(false).init();
    rt.block_on(serve(initial))?;
    Ok(std::process::ExitCode::SUCCESS)
}

async fn serve(initial: Option<Listeners>) -> anyhow::Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    let (tx, network) = mpsc::channel(1);
    let _monitor = lan_peers::NetworkMonitor::start(tx).map_err(anyhow::Error::msg)?;
    bridge(Path::new("."), DOORS, initial, network, bridge_up, async {
        terminate.recv().await;
    })
    .await
}

/// Dropping only the accept future on address loss leaves connections to
/// finish independently. On job replacement, allow the full HTTP drain.
async fn bridge(
    dir: &Path,
    doors: Doors,
    mut initial: Option<Listeners>,
    mut network: mpsc::Receiver<()>,
    up: impl Fn() -> bool,
    shutdown: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    tokio::pin!(shutdown);
    loop {
        if !up() {
            initial = None;
            tokio::select! {
                () = &mut shutdown => return Ok(()),
                event = network.recv() => { event.context("bridge monitor stopped")?; }
            }
            continue;
        }
        let listeners = match initial.take() {
            Some(listeners) => listeners,
            None => doors.bind()?,
        };
        let config = internet(dir, doors.internet);
        let door = services(dir)?;
        let stop = tokio_util::sync::CancellationToken::new();
        let serving = async {
            tokio::try_join!(
                door.serve_until(
                    listeners.services,
                    clone_peer,
                    Some(doors.services.ip()),
                    stop.cancelled()
                ),
                orbit_proxy::serve_listener(
                    listeners.internet,
                    config,
                    Arc::new(orbit_proxy::SystemDialer),
                    stop.cancelled()
                ),
            )?;
            Ok::<_, io::Error>(())
        };
        tokio::pin!(serving);
        loop {
            tokio::select! {
                result = &mut serving => return Ok(result?),
                () = &mut shutdown => {
                    stop.cancel();
                    return Ok(serving.await?);
                }
                event = network.recv() => {
                    event.context("bridge monitor stopped")?;
                    // A wake can coalesce the removal and addition into one event.
                    if !up() || !doors.reachable().await { break; }
                }
            }
        }
    }
}

async fn reachable(addr: SocketAddr) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(addr)).await,
        Ok(Ok(_))
    )
}

/// Only the launchd PID may complete a handover. The agent's temporary
/// listener and an old, draining job both answer on the same address.
async fn probe(job: Arc<ProxyJob>) -> bool {
    tokio::task::spawn_blocking(move || {
        job.pid()
            .is_some_and(|pid| swap::services_ready(DOORS.services, pid))
    })
    .await
    .unwrap_or(false)
}

/// Keep the two accept tasks independent. A failed services bind or a missing
/// checks socket must not interrupt guest internet traffic.
#[derive(Default)]
struct Local {
    services: Option<AbortOnDrop>,
    internet: Option<AbortOnDrop>,
}

impl Local {
    fn cover(&mut self, dir: &Path, fallback: &impl Fn() -> anyhow::Result<Forwarder>) {
        if bridge_up() {
            self.start(DOORS, dir, fallback, Arc::new(orbit_proxy::SystemDialer));
        } else {
            *self = Self::default();
        }
    }

    fn start(
        &mut self,
        doors: Doors,
        dir: &Path,
        fallback: &impl Fn() -> anyhow::Result<Forwarder>,
        dialer: Arc<dyn orbit_proxy::Dialer>,
    ) {
        maintain(&mut self.internet, doors.internet.into(), |listener| {
            let config = internet(dir, doors.internet);
            Ok(orbit_proxy::serve_listener(
                listener,
                config,
                dialer,
                std::future::pending(),
            ))
        });
        maintain(&mut self.services, doors.services, |listener| {
            Ok(fallback()?.serve(listener, clone_peer))
        });
    }
}

fn maintain<F: Future<Output = io::Result<()>> + Send + 'static>(
    task: &mut Option<AbortOnDrop>,
    addr: SocketAddr,
    serve: impl FnOnce(TcpListener) -> anyhow::Result<F>,
) {
    if task.as_ref().is_some_and(|task| !task.0.is_finished()) {
        return;
    }
    match bind(addr).map_err(anyhow::Error::from).and_then(serve) {
        Ok(serving) => {
            *task = Some(AbortOnDrop(tokio::spawn(async move {
                if let Err(error) = serving.await {
                    tracing::error!(%addr, %error, "in-process listener stopped");
                }
            })))
        }
        Err(error) => tracing::warn!(%addr, %error, "bind in-process listener"),
    }
}

/// Dropping the accept task leaves already dispatched HTTP connections running.
/// No handover deadline runs while vmnet has no address.
async fn handover<F: Future<Output = bool>>(
    local: &mut Local,
    up: impl Fn() -> bool,
    mut ready: impl FnMut() -> F,
) -> anyhow::Result<()> {
    tokio::time::timeout(HANDOVER, async {
        let mut probes = tokio::time::interval(Duration::from_millis(250));
        loop {
            probes.tick().await;
            if !up() || ready().await {
                break;
            }
        }
        *local = Local::default();
    })
    .await
    .context("Orbit Proxy did not answer on :8319 within 30 seconds")
}

/// Keep launchd calls short and cancellable between checks. The old process
/// can hold its label for the whole HTTP drain, including across agent restarts.
async fn wait_for_drain<F: Future<Output = anyhow::Result<ProxyInstall>>>(
    mut finish: impl FnMut() -> F,
    mut maintain_listener: impl FnMut(),
) -> anyhow::Result<()> {
    let deadline = Instant::now() + PROXY_DRAIN_WAIT;
    let mut checks = tokio::time::interval(Duration::from_secs(1));
    checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        checks.tick().await;
        maintain_listener();
        if finish().await? == ProxyInstall::Installed {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "launchd did not release the draining Orbit Proxy"
        );
    }
}

async fn supervise(
    job: Arc<ProxyJob>,
    clones: &Clones,
    dir: &Path,
    serving: &mut Local,
    fallback: &impl Fn() -> anyhow::Result<Forwarder>,
) -> anyhow::Result<()> {
    let mut wakes = clones.wakes();
    let check = job.clone();
    if !tokio::task::spawn_blocking(move || check.current()).await?? {
        serving.cover(dir, fallback);
        let install = job.clone();
        if tokio::task::spawn_blocking(move || install.install()).await?? == ProxyInstall::Draining
        {
            tracing::info!("waiting for the previous Orbit Proxy to finish transfers");
            wait_for_drain(
                || {
                    let job = job.clone();
                    async move { Ok(tokio::task::spawn_blocking(move || job.finish_install()).await??) }
                },
                || serving.cover(dir, fallback),
            ).await?;
        }
    }

    // launchd removal need not coincide with a clone event. Only ask launchd
    // for the PID at handover or when the listener disappears.
    let mut health = tokio::time::interval(Duration::from_secs(5));
    let mut confirmed = false;
    loop {
        ensure!(job.installed(), "Orbit Proxy plist removed");
        if !bridge_up() {
            *serving = Local::default();
            confirmed = false;
        } else {
            if !DOORS.reachable().await {
                // Cover a KeepAlive respawn as well as an explicit bootout.
                serving.cover(dir, fallback);
                let check = job.clone();
                ensure!(
                    tokio::task::spawn_blocking(move || check.current()).await??,
                    "Orbit Proxy booted out"
                );
                confirmed = false;
            }
            if !confirmed {
                handover(serving, bridge_up, || probe(job.clone())).await?;
                confirmed = bridge_up();
            }
        }
        tokio::select! {
            result = wakes.changed() => result?,
            _ = health.tick() => {}
        }
    }
}

pub(super) async fn manage<F, P>(
    state: &Path,
    clones: &Clones,
    proof: &str,
    checks: impl FnOnce(UnixListener) -> F,
    policy: impl FnOnce(PathBuf) -> P,
    fallback: impl Fn() -> anyhow::Result<Forwarder>,
) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<()>>,
    P: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let mut serving = Local::default();
    let mut wakes = clones.wakes();
    let storage = ProxyState::prepare(state, clones)?;
    let dir = storage.dir();
    let policy = policy(dir.to_owned());
    let _policy = AbortOnDrop(tokio::spawn(async move {
        let result = policy.await;
        tracing::error!(?result, "egress follower stopped, retaining last policy");
    }));
    let state = state.to_owned();
    match tokio::task::spawn_blocking(move || ProxyJob::new(&state)).await? {
        Ok(job) => {
            let job = Arc::new(job);
            let result = match storage.checks(proof) {
                Ok(listener) => tokio::select! {
                    result = checks(listener) => result,
                    result = supervise(job.clone(), clones, dir, &mut serving, &fallback) => result,
                },
                Err(error) => Err(error),
            };
            tracing::error!(?result, "restoring in-process listeners");
            serving.cover(dir, &fallback);
            if let Err(error) = tokio::task::spawn_blocking(move || job.remove()).await? {
                tracing::error!(%error, "remove failed proxy job");
            }
        }
        Err(error) => tracing::warn!(%error, "Orbit Proxy unavailable, using in-process listeners"),
    }
    let mut health = tokio::time::interval(Duration::from_secs(5));
    loop {
        if serving.services.is_some() && !reachable(DOORS.services).await {
            serving.services = None;
        }
        if serving.internet.is_some() && !reachable(DOORS.internet.into()).await {
            serving.internet = None;
        }
        serving.cover(dir, &fallback);
        tokio::select! {
            result = wakes.changed() => result?,
            _ = health.tick() => {}
        }
    }
}

#[cfg(test)]
mod tests;
