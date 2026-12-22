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
use crate::proxy_checks::Agent;

const HANDOVER: Duration = Duration::from_secs(30);
// Darwin's unprivileged nobody uid and gid (both -2).
const NOBODY: u32 = u32::MAX - 1;
const CHECKS: &str = "checks.sock";
const PROOF: &str = "node.proof";

fn address() -> SocketAddr {
    (BRIDGE, PORT).into()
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

fn prepare(state: &Path, clones: &Clones, proof: &str) -> anyhow::Result<UnixListener> {
    let dir = state.join("proxy");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    check_directory(&dir)?;
    let file = if host::is_root() {
        chown(&dir, Some(0), Some(NOBODY))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o750))?;
        Publish::new(0o640).owner(0, NOBODY)
    } else {
        Publish::new(0o600)
    };
    file.write_if_changed(&dir.join(PROOF), proof.as_bytes())?;
    clones.publish_to(&dir, file)?;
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
    // Only the initial handover can overlap a root-owned listener.
    let initial = {
        let _entered = rt.enter();
        bridge_up().then(|| bind(address())).transpose()?
    };
    drop_privileges()?;
    tracing_subscriber::fmt().with_ansi(false).init();
    rt.block_on(serve(initial))?;
    Ok(std::process::ExitCode::SUCCESS)
}

async fn serve(initial: Option<TcpListener>) -> anyhow::Result<()> {
    let mut terminate = signal(SignalKind::terminate())?;
    let (tx, network) = mpsc::channel(1);
    let _monitor = lan_peers::NetworkMonitor::start(tx).map_err(anyhow::Error::msg)?;
    bridge(
        Path::new("."),
        address(),
        INTERNET,
        initial,
        network,
        bridge_up,
        async {
            terminate.recv().await;
        },
    )
    .await
}

/// Dropping only the accept future on address loss leaves connections to
/// finish independently. On job replacement, allow the full HTTP drain.
async fn bridge(
    dir: &Path,
    addr: SocketAddr,
    internet_addr: SocketAddrV4,
    mut initial: Option<TcpListener>,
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
        let socket = match initial.take() {
            Some(socket) => socket,
            None => bind(addr)?,
        };
        let public = TcpListener::bind(internet_addr).await?;
        let config = internet(dir, internet_addr);
        let door = services(dir)?;
        let stop = tokio_util::sync::CancellationToken::new();
        let serving = async {
            tokio::try_join!(
                door.serve_until(socket, clone_peer, Some(addr.ip()), stop.cancelled()),
                orbit_proxy::serve_listener(
                    public,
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
                    if !up() || !reachable(addr).await || !reachable(internet_addr.into()).await { break; }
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
            .is_some_and(|pid| swap::services_ready(address(), pid))
    })
    .await
    .unwrap_or(false)
}

fn local(fallback: &impl Fn() -> anyhow::Result<Forwarder>) -> anyhow::Result<AbortOnDrop> {
    let listener = bind(address())?;
    let door = fallback()?;
    Ok(AbortOnDrop(tokio::spawn(async move {
        if let Err(error) = door.serve(listener, clone_peer).await {
            tracing::error!(%error, "in-process listener stopped");
        }
    })))
}

/// Dropping the accept task leaves already dispatched HTTP connections running.
/// No handover deadline runs while vmnet has no address.
async fn handover<F: Future<Output = bool>>(
    local: &mut Option<AbortOnDrop>,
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
        *local = None;
    })
    .await
    .context("Orbit Proxy did not answer on :8319 within 30 seconds")
}

fn cover(serving: &mut Option<AbortOnDrop>, fallback: &impl Fn() -> anyhow::Result<Forwarder>) {
    if !bridge_up() {
        *serving = None;
    } else if serving.as_ref().is_none_or(|task| task.0.is_finished()) {
        match local(fallback) {
            Ok(task) => *serving = Some(task),
            Err(error) => tracing::warn!(%error, "bind in-process listener"),
        }
    }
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
    serving: &mut Option<AbortOnDrop>,
    fallback: &impl Fn() -> anyhow::Result<Forwarder>,
) -> anyhow::Result<()> {
    let mut wakes = clones.wakes();
    let check = job.clone();
    if !tokio::task::spawn_blocking(move || check.current()).await?? {
        cover(serving, fallback);
        let install = job.clone();
        if tokio::task::spawn_blocking(move || install.install()).await?? == ProxyInstall::Draining
        {
            tracing::info!("waiting for the previous Orbit Proxy to finish transfers");
            wait_for_drain(
                || {
                    let job = job.clone();
                    async move { Ok(tokio::task::spawn_blocking(move || job.finish_install()).await??) }
                },
                || cover(serving, fallback),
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
            *serving = None;
            confirmed = false;
        } else {
            if confirmed && !reachable(address()).await {
                // Cover a KeepAlive respawn as well as an explicit bootout.
                cover(serving, fallback);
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

pub(super) async fn manage<F: Future<Output = anyhow::Result<()>>>(
    state: &Path,
    clones: &Clones,
    proof: &str,
    checks: impl FnOnce(UnixListener) -> F,
    fallback: impl Fn() -> anyhow::Result<Forwarder>,
) -> anyhow::Result<()> {
    let dir = state.to_owned();
    let mut serving = None;
    match tokio::task::spawn_blocking(move || ProxyJob::new(&dir)).await? {
        Ok(job) => {
            let job = Arc::new(job);
            let result = match prepare(state, clones, proof) {
                Ok(listener) => tokio::select! {
                    result = checks(listener) => result,
                    result = supervise(job.clone(), clones, &mut serving, &fallback) => result,
                },
                Err(error) => Err(error),
            };
            tracing::error!(?result, "restoring in-process listener");
            cover(&mut serving, &fallback);
            if let Err(error) = tokio::task::spawn_blocking(move || job.remove()).await? {
                tracing::error!(%error, "remove failed proxy job");
            }
        }
        Err(error) => tracing::warn!(%error, "Orbit Proxy unavailable, using in-process listener"),
    }
    let mut wakes = clones.wakes();
    loop {
        if serving.is_some() && !reachable(address()).await {
            serving = None;
        }
        cover(&mut serving, &fallback);
        wakes.changed().await?;
    }
}

#[cfg(test)]
mod tests;
