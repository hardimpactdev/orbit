//! Linux listeners and process handover for `orbit-agent proxy --listen <addr:port> [--cidr <ipv4/prefix>] [--upstream-proxy <url>]`.

use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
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
    socket.set_reuseport(true)?;
    socket.bind(addr)?;
    socket.listen(1024)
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
    let (retire, shutdown) = watch::channel(());
    let internet = bind(address)?;
    let servers = async {
        match bind(services) {
            Ok(listener) => serve_pair(config, internet, listener, shutdown).await,
            // The *previous* updater runs from the previous release. It may
            // launch this binary under the split unit before role convergence.
            // Only the old forwarder can own 8319 during that interval.
            Err(error)
                if error.kind() == std::io::ErrorKind::AddrInUse && awaiting_cutover(&config) =>
            {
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
            Err(error) => Err(error.into()),
        }
    };
    tokio::pin!(servers);
    let replacement = async {
        while reload.recv().await.is_some() {
            match tokio::task::spawn_blocking(move || replace(address, services)).await {
                Ok(Ok(())) => break,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "proxy replacement failed, keeping current listeners")
                }
                Err(error) => tracing::warn!(%error, "proxy replacement task failed"),
            }
        }
    };
    tokio::select! {
        result = &mut servers => { result?; return Ok(()); }
        // An explicit stop (including a failed cutover) must release both
        // addresses promptly. Only a successful HUP retires into a drain.
        _ = terminate.recv() => return Ok(()),
        _ = tokio::signal::ctrl_c() => return Ok(()),
        () = replacement => {}
    }
    retire.send_replace(());
    servers.await?;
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

// The supervisor tracks only the accepting process. systemd-notify waits for
// the manager's barrier before we close either listener or leave the unit.
fn replace(internet: SocketAddr, services: SocketAddr) -> anyhow::Result<()> {
    let mut args = std::env::args_os();
    let binary = args.next().context("missing stable agent path")?;
    let mut candidate = std::process::Command::new(binary);
    candidate
        .args(args)
        .env("ORBIT_PROXY_SERVICES", services.to_string());
    let mut child = candidate.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait()? {
            bail!("proxy candidate exited with {status}");
        }
        if swap::services_ready(services, child.id())
            && std::net::TcpStream::connect_timeout(&internet, Duration::from_millis(500)).is_ok()
        {
            let mut notify =
                orbit_command::BoundedCommand::new("systemd-notify", Duration::from_secs(3));
            // The pre-merge unit did not request notification access. After
            // daemon-reload it has access but its environment predates the unit.
            if std::env::var_os("NOTIFY_SOCKET").is_none() {
                notify.env("NOTIFY_SOCKET", "/run/systemd/notify");
            }
            notify.args([format!("--pid={}", child.id())]);
            if notify.run().is_ok_and(|out| out.success()) {
                return Ok(());
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    bail!("candidate did not take over both listeners")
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
