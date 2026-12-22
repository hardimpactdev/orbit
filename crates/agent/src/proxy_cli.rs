//! Linux listeners and process handover for `orbit-agent proxy --listen <addr:port> [--cidr <ipv4/prefix>] [--upstream-proxy <url>]`.

use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::process::Child;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use orbit_agent_tools::agent_install::swap;
use orbit_proxy::{Config, Ipv4Cidr, UpstreamProxy};
use tokio::net::{TcpListener, TcpSocket};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

fn bind(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    socket.bind(addr)?;
    socket.listen(1024)
}

// A single systemd socket unit passes its two ListenStream descriptors in
// order. On HUP the accepting process passes those same open file descriptions
// to the successor, including connections still waiting in the kernel queues.
fn inherited() -> anyhow::Result<Vec<RawFd>> {
    if let Ok(value) = std::env::var("ORBIT_PROXY_FDS") {
        let fds = value
            .split(',')
            .map(str::parse)
            .collect::<Result<Vec<_>, _>>()?;
        anyhow::ensure!((1..=2).contains(&fds.len()), "invalid proxy listener count");
        return Ok(fds);
    }
    if std::env::var("LISTEN_PID").ok().as_deref() == Some(&std::process::id().to_string()) {
        anyhow::ensure!(
            std::env::var("LISTEN_FDS").as_deref() == Ok("2"),
            "expected both proxy listeners"
        );
        return Ok(vec![3, 4]);
    }
    Ok(Vec::new())
}

fn listener(fd: Option<RawFd>, addr: SocketAddr) -> std::io::Result<TcpListener> {
    let Some(fd) = fd else {
        return bind(addr);
    };
    // SAFETY: F_GETFD only checks the descriptor number. Runtime-owned FDs
    // have CLOEXEC and cannot be mistaken for an inherited listener.
    if fd < 3 || unsafe { libc::fcntl(fd, libc::F_GETFD) } != 0 {
        return Err(std::io::Error::other("missing inherited proxy listener"));
    }
    // SAFETY: systemd or our parent transferred ownership through exec.
    // Marking it CLOEXEC immediately also prevents taking the same FD twice.
    let socket = unsafe { std::net::TcpListener::from_raw_fd(fd) };
    rustix::io::fcntl_setfd(&socket, rustix::io::FdFlags::CLOEXEC)?;
    if !rustix::net::sockopt::socket_acceptconn(&socket)? || socket.local_addr()? != addr {
        return Err(std::io::Error::other("unexpected proxy listener address"));
    }
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket)
}

pub(crate) async fn serve(args: &[OsString]) -> anyhow::Result<()> {
    let config = parse(args)?;
    let address = config.listen;
    let services = match std::env::var("ORBIT_PROXY_SERVICES") {
        Ok(value) => value.parse::<SocketAddr>()?,
        Err(_) => swap::services_addr(address),
    };
    anyhow::ensure!(
        address.ip() == services.ip(),
        "both listeners must use the bridge gateway"
    );
    let mut reload = signal(SignalKind::hangup())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut drain = signal(SignalKind::user_defined1())?;
    let mut resume = signal(SignalKind::user_defined2())?;
    let (retire, shutdown) = watch::channel(());
    let fds = inherited()?;
    let internet = listener(fds.first().copied(), address)?;
    let service = match listener(fds.get(1).copied(), services) {
        Ok(socket) => Some(socket),
        // A pre-merge updater may launch this release under the split unit.
        // On cutover the child inherits 3128 and acquires the vacated 8319.
        Err(error)
            if error.kind() == std::io::ErrorKind::AddrInUse && awaiting_cutover(&config) =>
        {
            None
        }
        Err(error) => return Err(error.into()),
    };
    let listeners: Arc<[OwnedFd]> = std::iter::once(&internet)
        .chain(service.as_ref())
        .map(|socket| socket.as_fd().try_clone_to_owned())
        .collect::<Result<_, _>>()?;
    let servers = async {
        match service {
            Some(socket) => serve_pair(config, internet, socket, shutdown).await,
            None => {
                tracing::info!(
                    "old forwarder still owns the services listener until role convergence"
                );
                let mut shutdown = shutdown;
                orbit_proxy::serve_listener(
                    internet,
                    config,
                    Arc::new(orbit_proxy::SystemDialer),
                    async {
                        let _ = shutdown.changed().await;
                    },
                )
                .await?;
                Ok(())
            }
        }
    };
    tokio::pin!(servers);
    let retired_at = loop {
        let replacement = async {
            reload.recv().await;
            let fds = Arc::clone(&listeners);
            tokio::task::spawn_blocking(move || replace(address, services, fds)).await
        };
        let child = tokio::select! {
            result = &mut servers => return result,
            _ = terminate.recv() => return Ok(()),
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = drain.recv() => break tokio::time::Instant::now(),
            result = replacement => match result {
                Ok(Ok(child)) => child,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "proxy replacement failed, keeping current listeners");
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%error, "proxy replacement task failed");
                    continue;
                }
            }
        };

        // MAINPID has changed, but the installer or converge still has to
        // verify the new process. Pause polling both accept loops, retaining
        // their exact state. Already spawned connections continue independently.
        // A manual reload or a lost installer must not leave a standby forever.
        let paused = tokio::time::Instant::now();
        tokio::select! {
            _ = terminate.recv() => return Ok(()),
            _ = tokio::signal::ctrl_c() => return Ok(()),
            _ = drain.recv() => break paused,
            _ = tokio::time::sleep(swap::PROXY_HEALTH_WAIT * 2) => break paused,
            _ = resume.recv() => {
                // Reclaim MAINPID before asking the rejected child to drain:
                // otherwise systemd could tear down the whole service on exit.
                if tokio::task::spawn_blocking(|| notify_main(std::process::id())).await? {
                    retire_child(child);
                    tracing::warn!("resuming previous proxy after failed external readiness");
                } else {
                    tracing::error!("failed to restore the previous proxy as main process");
                }
            }
        }
    };
    drop(listeners);
    retire.send_replace(());
    // Charge time spent waiting for the external decision to the drain limit.
    if tokio::time::timeout_at(retired_at + Duration::from_mins(15), servers)
        .await
        .is_err()
    {
        tracing::warn!("proxy drain limit reached");
    }
    Ok(())
}

fn awaiting_cutover(config: &Config) -> bool {
    if std::env::var_os("ORBIT_PROXY_SERVICES").is_some()
        || std::env::var_os("INVOCATION_ID").is_none()
    {
        return false;
    }
    let Some(prefix) = config
        .owner_dir
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|user| user.strip_suffix("-proxy"))
    else {
        return false;
    };
    let unit = format!("{prefix}-ai-forwarder.service");
    std::path::Path::new("/etc/systemd/system")
        .join(&unit)
        .is_file()
        && crate::executor::roles::check::read_unit(&unit).is_some_and(|u| u.main_pid.is_some())
}

async fn serve_pair(
    config: Config,
    internet: TcpListener,
    listener: TcpListener,
    mut shutdown: watch::Receiver<()>,
) -> anyhow::Result<()> {
    let door = crate::ai_forwarder::services(&config)?;
    let address = config.listen;
    let subnet = config.client_cidr;
    let mut other = shutdown.clone();
    tokio::try_join!(
        orbit_proxy::serve_listener(
            internet,
            config,
            Arc::new(orbit_proxy::SystemDialer),
            async {
                let _ = shutdown.changed().await;
            }
        ),
        door.serve_until(
            listener,
            move |peer| subnet.contains(peer),
            Some(address.ip()),
            async {
                let _ = other.changed().await;
            }
        ),
    )?;
    Ok(())
}

fn notify_main(pid: u32) -> bool {
    let mut notify = orbit_command::BoundedCommand::new("systemd-notify", Duration::from_secs(3));
    // A pre-merge process acquired notification access at daemon-reload.
    if std::env::var_os("NOTIFY_SOCKET").is_none() {
        notify.env("NOTIFY_SOCKET", "/run/systemd/notify");
    }
    notify.args([format!("--pid={pid}")]);
    notify.run().is_ok_and(|out| out.success())
}

fn replace(
    internet: SocketAddr,
    services: SocketAddr,
    listeners: Arc<[OwnedFd]>,
) -> anyhow::Result<Child> {
    let mut args = std::env::args_os();
    let binary = args.next().context("missing stable agent path")?;
    let mut candidate = std::process::Command::new(binary);
    let descriptors = listeners
        .iter()
        .map(|fd| fd.as_raw_fd().to_string())
        .collect::<Vec<_>>()
        .join(",");
    candidate
        .args(args)
        .env_remove("LISTEN_PID")
        .env_remove("LISTEN_FDS")
        .env("ORBIT_PROXY_FDS", descriptors)
        .env("ORBIT_PROXY_SERVICES", services.to_string());
    // SAFETY: the command owns these duplicates. Only the child clears CLOEXEC,
    // using the async-signal-safe fcntl syscall without allocating after fork.
    unsafe {
        candidate.pre_exec(move || {
            for fd in listeners.iter() {
                rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())?;
            }
            Ok(())
        });
    }
    let mut child = candidate.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            bail!("proxy candidate exited with {status}");
        }
        if swap::services_ready(services, child.id())
            && std::net::TcpStream::connect_timeout(&internet, Duration::from_millis(500)).is_ok()
        {
            if notify_main(child.id()) {
                return Ok(child);
            }
            // The manager may have received MAINPID before its barrier timed out.
            if !notify_main(std::process::id()) {
                tracing::warn!("could not confirm original proxy PID");
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    retire_child(child);
    bail!("candidate did not take over both listeners")
}

// A rejected candidate can already own open streams. Request a bounded
// drain even if it is stopped, then reap it outside the accepting process's
// event loop. Neither restoring MAINPID nor resuming accepts needs its help.
fn retire_child(mut child: Child) {
    if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::USR1);
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::CONT);
    }
    std::thread::spawn(move || child.wait());
}

/// Parses the arguments after `orbit-agent proxy` into an [`orbit_proxy::Config`].
///
/// Falls back to `UPSTREAM_PROXY` from the environment when `--upstream-proxy` is omitted.
pub fn parse(args: &[OsString]) -> anyhow::Result<Config> {
    let env_upstream = std::env::var("UPSTREAM_PROXY")
        .ok()
        .filter(|v| !v.is_empty());
    let mut config = parse_with_env(args, env_upstream.as_deref())?;
    if let Some(dir) = std::env::var_os("ORBIT_PROXY_OWNER_DIR") {
        config.owner_dir = dir.into();
        let user = config
            .owner_dir
            .file_name()
            .and_then(|v| v.to_str())
            .context("missing proxy directory name")?;
        config.policy_dir = crate::egress_policy::directory(user);
    }
    Ok(config)
}

fn parse_with_env(args: &[OsString], env_upstream: Option<&str>) -> anyhow::Result<Config> {
    let mut listen: Option<SocketAddr> = None;
    let mut cidr: Option<Ipv4Cidr> = None;
    let mut upstream_raw: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i]
            .to_str()
            .with_context(|| format!("non-UTF-8 proxy argument at position {}", i + 1))?;
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (arg, None),
        };
        let mut next_value = |flag_name: &str| -> anyhow::Result<String> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            i += 1;
            let raw = args
                .get(i)
                .with_context(|| format!("{flag_name} requires a value"))?;
            raw.to_str()
                .map(str::to_owned)
                .with_context(|| format!("{flag_name} value is not valid UTF-8"))
        };
        match flag {
            "--listen" => {
                let raw = next_value("--listen")?;
                listen = Some(
                    raw.parse::<SocketAddr>()
                        .with_context(|| format!("invalid --listen address: {raw}"))?,
                );
            }
            "--cidr" => {
                let raw = next_value("--cidr")?;
                cidr = Some(
                    raw.parse::<Ipv4Cidr>()
                        .with_context(|| format!("invalid --cidr subnet: {raw}"))?,
                );
            }
            "--upstream-proxy" => {
                let raw = next_value("--upstream-proxy")?;
                if !raw.is_empty() {
                    upstream_raw = Some(raw);
                }
            }
            other => bail!("unknown proxy argument: {other}"),
        }
        i += 1;
    }

    let listen = listen.context("--listen <addr:port> is required")?;
    let client_cidr = match cidr {
        Some(c) => c,
        None => match listen.ip() {
            IpAddr::V4(v4) => Ipv4Cidr::slash_24(v4),
            IpAddr::V6(_) => {
                bail!("--cidr <ipv4/prefix> is required when --listen is not an IPv4 address")
            }
        },
    };
    let mut config = Config::new(listen, client_cidr);
    if let Some(raw) = upstream_raw.as_deref().or(env_upstream) {
        let parsed =
            UpstreamProxy::parse(raw).with_context(|| format!("invalid upstream proxy: {raw}"))?;
        config.upstream_proxy = Some(parsed);
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_listen_with_default_slash_24_cidr() {
        let cfg = parse_with_env(&os(&["--listen", "10.253.2.1:3128"]), None).unwrap();
        assert_eq!(cfg.listen, "10.253.2.1:3128".parse::<SocketAddr>().unwrap());
        assert_eq!(cfg.client_cidr.to_string(), "10.253.2.0/24");
        assert!(cfg.upstream_proxy.is_none());
    }

    #[test]
    fn parses_explicit_cidr_and_upstream_proxy_in_both_flag_forms() {
        let cfg = parse_with_env(
            &os(&[
                "--listen=10.253.4.1:3128",
                "--cidr=10.253.4.0/25",
                "--upstream-proxy",
                "http://10.253.0.1:3128",
            ]),
            Some("http://10.99.0.1:3128"),
        )
        .unwrap();
        assert_eq!(cfg.listen, "10.253.4.1:3128".parse::<SocketAddr>().unwrap());
        assert_eq!(cfg.client_cidr.to_string(), "10.253.4.0/25");
        assert_eq!(
            cfg.upstream_proxy.as_ref().map(ToString::to_string),
            Some("http://10.253.0.1:3128".to_owned())
        );
    }

    #[test]
    fn falls_back_to_upstream_proxy_env() {
        let cfg = parse_with_env(
            &os(&["--listen", "10.253.2.1:3128"]),
            Some("http://10.232.2.1:3128"),
        )
        .unwrap();
        assert_eq!(
            cfg.upstream_proxy.as_ref().map(ToString::to_string),
            Some("http://10.232.2.1:3128".to_owned())
        );
    }

    #[test]
    fn rejects_missing_listen_unknown_flags_and_invalid_values() {
        assert!(parse_with_env(&os(&[]), None).is_err());
        assert!(parse_with_env(&os(&["--listen"]), None).is_err());
        assert!(parse_with_env(&os(&["--listen", "not-an-addr"]), None).is_err());
        assert!(parse_with_env(&os(&["--listen", "10.253.2.1:3128", "--bogus"]), None).is_err());
        assert!(
            parse_with_env(
                &os(&[
                    "--listen",
                    "10.253.2.1:3128",
                    "--upstream-proxy",
                    "https://10.253.0.1:3128"
                ]),
                None,
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod merge_tests;
