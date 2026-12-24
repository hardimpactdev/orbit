//! `conn-panel-service`: the persistent web-panel service.
//!
//! ```text
//! conn-panel-service --channel release|dev [--socket-dir <dir>]
//!                    [--disconnect-grace-ms <ms>] [--idle-exit-ms <ms>]
//!                    [--rpc-grace-ms <ms>] [--rpc-grace-capacity <n>]
//!                    [--rpc-reply-timeout-ms <ms>] [--max-in-flight <n>]
//!                    [--log-file <path>]
//! ```
//!
//! - `--channel` must be this build's channel: a release build refuses `dev` and a development
//!   build refuses `release` (exit 2).
//! - `--socket-dir` defaults to the channel's directory (`conn_panel_service::channel`).
//! - The service takes the directory's `host.lock` before it binds; when another service holds
//!   it, it exits with `EXIT_ALREADY_RUNNING` (75) so its launcher attaches to that one. Every
//!   other failure before `READY` exits 2.
//! - It prints `READY` once shells can connect, then points a piped `stdout` and `stderr` at
//!   `/dev/null` so its launcher may close them; `SIGPIPE` is ignored and `SIGTERM` stops it
//!   cleanly. It exits 0 after `ShutdownService`, a replacing client, `SIGTERM`, or
//!   `--idle-exit-ms` (default 60000) with no session; `0` turns either timer off. A session no
//!   shell attached for `--disconnect-grace-ms` (default 20000) is closed.
//!
//! - `--log-file` names the service's lifecycle log (`conn_panel_service::lifelog`), opened once
//!   the lock is held: never through a symlink, never creating its folder, `0600`, started over
//!   past 256 KiB. A log that cannot be opened is skipped; the service runs on without it.
//!
//! - A forwarded `/conn/*` request waits up to `--rpc-grace-ms` (default 1500) for a shell to
//!   attach its session, at most `--rpc-grace-capacity` (default 32) per session; the active
//!   shell holds at most `--max-in-flight` (default 64) unanswered and must answer each within
//!   `--rpc-reply-timeout-ms` (default 30000).
//!
//! Development builds also take test hooks: `--test-protocol-version <n>` speaks another
//! protocol version, `--test-exit-already-running-once <marker>` exits 75 at once, consuming
//! the marker file, when it exists, and `--test-hub-url <url>` with `--test-hub-address <ip>`
//! (repeatable) replace the Orbit Hub `/api/send` screens with a fixed one that never resolves,
//! and `--test-nodes-url <url>` reads the Nodes relay's list from another gateway (`https`, or
//! `http` on loopback), and `--test-outbound-queue <n>` holds `n` messages for a shell's writer.
//! A release build refuses each at run time (`overrides`).

#![forbid(unsafe_code)]

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    match macos::run(std::env::args().skip(1).collect()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("conn-panel-service: {}", failure.message);
            std::process::ExitCode::from(failure.code)
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("conn-panel-service: only macOS is supported");
    std::process::ExitCode::from(conn_panel_service::EXIT_FAILURE)
}

#[cfg(target_os = "macos")]
mod macos {
    use conn_orbit::panels::bridge_guard::HubIdentity;
    use conn_panel_service::channel::{self, check_build_channel, parse_channel};
    use conn_panel_service::daemon::{self, DaemonConfig};
    use conn_panel_service::lifelog::ServiceLog;
    use conn_panel_service::overrides::NodesOverrides;
    use conn_panel_service::relay::RelayLimits;
    use conn_panel_service::{EXIT_ALREADY_RUNNING, EXIT_FAILURE, READY_LINE};
    use conn_web::AppChannel;
    use conn_web::host_process;
    use conn_web::ipc::{HostLock, IpcError, PeerRequirement, PeerRole};
    use std::io::Write as _;
    use std::net::IpAddr;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    /// Why the service stops before it serves, and the exit status that says so.
    pub(crate) struct Failure {
        pub(crate) code: u8,
        pub(crate) message: String,
    }

    impl From<String> for Failure {
        fn from(message: String) -> Self {
            Self {
                code: EXIT_FAILURE,
                message,
            }
        }
    }

    impl From<&str> for Failure {
        fn from(message: &str) -> Self {
            Self::from(message.to_owned())
        }
    }

    fn already_running(message: String) -> Failure {
        Failure {
            code: EXIT_ALREADY_RUNNING,
            message,
        }
    }

    pub(crate) fn run(args: Vec<String>) -> Result<(), Failure> {
        host_process::ignore_sigpipe().map_err(|err| format!("SIGPIPE: {err}"))?;
        let mut channel = None;
        let mut socket_dir = None;
        let mut disconnect_grace = Some(daemon::DEFAULT_DISCONNECT_GRACE);
        let mut idle_exit = Some(daemon::DEFAULT_IDLE_EXIT);
        let mut protocol_version = None;
        let mut exit_once = None;
        let mut relay = RelayLimits::default();
        let mut hub_urls: Vec<String> = Vec::new();
        let mut hub_addresses: Vec<IpAddr> = Vec::new();
        let mut nodes_url = None;
        let mut outbound_queue = None;
        let mut log_file = None;
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
            match flag.as_str() {
                "--channel" => {
                    let name = value()?;
                    channel = Some(
                        parse_channel(&name).ok_or_else(|| format!("unknown channel {name:?}"))?,
                    );
                }
                "--socket-dir" => socket_dir = Some(PathBuf::from(value()?)),
                "--log-file" => log_file = Some(PathBuf::from(value()?)),
                "--disconnect-grace-ms" => disconnect_grace = timer(&flag, &value()?)?,
                "--idle-exit-ms" => idle_exit = timer(&flag, &value()?)?,
                "--test-protocol-version" => {
                    protocol_version = Some(
                        value()?
                            .parse::<u32>()
                            .map_err(|_| "--test-protocol-version needs a number".to_owned())?,
                    );
                }
                "--test-exit-already-running-once" => {
                    exit_once = Some(PathBuf::from(value()?));
                }
                "--rpc-grace-ms" => relay.grace = Duration::from_millis(number(&flag, &value()?)?),
                "--rpc-grace-capacity" => {
                    relay.grace_capacity = usize::try_from(number(&flag, &value()?)?)
                        .map_err(|_| format!("{flag} is too large"))?;
                }
                "--rpc-reply-timeout-ms" => {
                    relay.reply_timeout = Duration::from_millis(number(&flag, &value()?)?);
                }
                "--max-in-flight" => {
                    relay.max_in_flight = usize::try_from(number(&flag, &value()?)?)
                        .map_err(|_| format!("{flag} is too large"))?;
                }
                "--test-hub-url" => hub_urls.push(value()?),
                "--test-nodes-url" => nodes_url = Some(value()?),
                "--test-outbound-queue" => {
                    outbound_queue = Some(
                        value()?
                            .parse::<usize>()
                            .map_err(|_| "--test-outbound-queue needs a number".to_owned())?,
                    );
                }
                "--test-hub-address" => hub_addresses.push(
                    value()?
                        .parse()
                        .map_err(|_| "--test-hub-address needs an IP address".to_owned())?,
                ),
                other => return Err(format!("unknown argument {other}").into()),
            }
        }
        let channel = channel.ok_or("--channel is required: `release` or `dev`")?;
        check_build_channel(channel).map_err(|err| err.to_string())?;
        let test_hooks = protocol_version.is_some()
            || exit_once.is_some()
            || !hub_urls.is_empty()
            || !hub_addresses.is_empty()
            || nodes_url.is_some()
            || outbound_queue.is_some();
        if test_hooks && channel != AppChannel::Dev {
            return Err("test hooks exist only in development builds".into());
        }
        let socket_dir = match socket_dir {
            Some(dir) => dir,
            None => {
                let exe = std::env::current_exe().map_err(|err| format!("executable: {err}"))?;
                channel::default_socket_dir(channel, &exe)
                    .map_err(|err| format!("socket directory: {err}"))?
            }
        };
        channel::check_socket_path(&socket_dir).map_err(|err| err.to_string())?;
        if let Some(marker) = exit_once
            && std::fs::remove_file(&marker).is_ok()
        {
            return Err(already_running(format!(
                "test hook: exiting as if {} were held",
                socket_dir.display()
            )));
        }

        // The lock first: a second service stops here, before it binds anything.
        let lock = HostLock::acquire(&socket_dir).map_err(|err| match err {
            IpcError::AlreadyRunning => already_running(format!(
                "another panel service already holds {}",
                socket_dir.display()
            )),
            other => Failure::from(format!("{}: {other}", socket_dir.display())),
        })?;
        // Under the lock, so two starting services never truncate each other's log.
        let log = match log_file.as_deref().map(ServiceLog::open) {
            Some(Ok(log)) => log,
            Some(Err(err)) => {
                // Only the failure's kind: never the path.
                eprintln!("conn-panel-service: no lifecycle log ({:?})", err.kind());
                ServiceLog::disabled()
            }
            None => ServiceLog::disabled(),
        };
        log.starting(channel::channel_name(channel));
        host_process::install_sigterm_flag().map_err(|err| format!("SIGTERM: {err}"))?;
        let mut config = DaemonConfig::new(channel, PeerRequirement::for_role(PeerRole::Commander));
        config.log = log.clone();
        config.disconnect_grace = disconnect_grace;
        config.idle_exit = idle_exit;
        config.relay_limits = relay;
        if !hub_urls.is_empty() || !hub_addresses.is_empty() {
            let urls: Vec<&str> = hub_urls.iter().map(String::as_str).collect();
            config.hub = Arc::new(HubIdentity::fixed(&urls, &hub_addresses));
        }
        if let Some(url) = nodes_url {
            config.nodes = NodesOverrides::for_build(&url).map_err(|err| err.to_string())?;
        }
        config.terminate_requested = host_process::sigterm_received;
        if let Some(version) = protocol_version {
            config.protocol_version = version;
        }
        if let Some(size) = outbound_queue {
            config.outbound_queue = size;
        }
        let ready = || {
            println!("{READY_LINE}");
            let _ = std::io::stdout().flush();
            // The launcher may close its ends now: later output must not fail.
            if let Err(err) = host_process::detach_stdio_pipes() {
                eprintln!("conn-panel-service: detach output: {err}");
            }
        };
        let result = daemon::run(&config, &lock, ready);
        log.exiting(result.as_ref().map_or("failed", |reason| reason.label()));
        // The socket is gone; only now may another service take the directory.
        drop(lock);
        let reason = result.map_err(|err| err.to_string())?;
        eprintln!("conn-panel-service: exiting ({reason:?})");
        Ok(())
    }

    /// A flag's whole-number value.
    fn number(flag: &str, value: &str) -> Result<u64, String> {
        value
            .parse()
            .map_err(|_| format!("{flag} needs a whole number"))
    }

    /// A timer flag's value in milliseconds; `0` turns the timer off.
    fn timer(flag: &str, value: &str) -> Result<Option<Duration>, String> {
        let ms: u64 = value
            .parse()
            .map_err(|_| format!("{flag} needs a number of milliseconds"))?;
        Ok((ms > 0).then(|| Duration::from_millis(ms)))
    }
}
