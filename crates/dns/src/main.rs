//! `orbit-dns`: the hub's private DNS server as its own process. It answers from a zone file in the agent's
//! `vpn/dns.json` envelope ([`orbit_vpn_zone::Published`]) and forwards every other name to the hub's upstream
//! resolvers, with the rules of the agent's in-process server (`orbit-agent-vpn`'s `dns`):
//!
//! - Zone names: A records with TTL [`orbit_vpn_zone::DNS_TTL`] and the AA flag, NODATA for other types.
//! - Other names: the raw query to the upstreams, UDP then TCP, SERVFAIL when none answers ([`server`]).
//! - It answers on every address of the file: the `WireGuard` `listen` (or `--listen` in its place) and the optional
//!   `lan` address, UDP and TCP on `--port` each. None of those addresses is ever an upstream.
//! - The zone file is watched by polling its `(dev, ino, mtime, len)`; a changed file is read and validated before it
//!   replaces the zone being served, and an unreadable or invalid one leaves that zone in place ([`reload`]).
//!
//! ```text
//! orbit-dns --zone <file> [--listen <ip>] [--port <port>] [--poll-interval-ms <ms>]
//!           [--resolv-conf <file> | --upstream <ip[:port]>...] [--upstream-timeout-ms <ms>]
//! orbit-dns --version
//! ```

mod reload;
mod server;

use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

/// The build commit CI embeds (`ORBIT_DNS_BUILD_COMMIT`), else the package version.
const VERSION: &str = match option_env!("ORBIT_DNS_BUILD_COMMIT") {
    Some(commit) => commit,
    None => env!("CARGO_PKG_VERSION"),
};

const USAGE: &str = "usage: orbit-dns --zone <file> [--listen <ip>] [--port <port>] [--poll-interval-ms <ms>] \
                     [--resolv-conf <file> | --upstream <ip[:port]>...] [--upstream-timeout-ms <ms>]\n       \
                     orbit-dns --version";

/// What the server was started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Options {
    /// The zone file, in the `vpn/dns.json` envelope.
    pub(crate) zone: PathBuf,
    /// The address to listen on instead of the file's `listen`; the file's `lan` is served as it is.
    pub(crate) listen: Option<IpAddr>,
    /// The UDP and TCP port of every address; 0 takes one the kernel picks for each.
    pub(crate) port: u16,
    /// How often the zone file's metadata is checked.
    pub(crate) poll: Duration,
    /// Where the hub's upstream resolvers are read from, for each forwarded question.
    pub(crate) resolv_conf: PathBuf,
    /// Upstreams to use instead of `resolv_conf` and its fallback.
    pub(crate) upstreams: Vec<SocketAddr>,
    /// How long each upstream gets, per transport.
    pub(crate) upstream_timeout: Duration,
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Version,
    Serve(Options),
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut zone = None;
    let mut options = Options {
        zone: PathBuf::new(),
        listen: None,
        port: server::PORT,
        poll: reload::POLL,
        resolv_conf: PathBuf::from(server::RESOLV_CONF),
        upstreams: Vec::new(),
        upstream_timeout: server::UPSTREAM_TIMEOUT,
    };
    let mut resolv_conf = false;
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        if flag == "--version" {
            return Ok(Command::Version);
        }
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        let bad = |value: &str| format!("{flag}: invalid value {value:?}");
        match flag.as_str() {
            "--zone" => zone = Some(PathBuf::from(value()?)),
            "--listen" => {
                let v = value()?;
                options.listen = Some(v.parse().map_err(|_| bad(&v))?);
            }
            "--port" => {
                let v = value()?;
                options.port = v.parse().map_err(|_| bad(&v))?;
            }
            "--poll-interval-ms" => {
                let v = value()?;
                let ms: u64 = v.parse().ok().filter(|ms| *ms > 0).ok_or_else(|| bad(&v))?;
                options.poll = Duration::from_millis(ms);
            }
            "--upstream-timeout-ms" => {
                let v = value()?;
                let ms: u64 = v.parse().ok().filter(|ms| *ms > 0).ok_or_else(|| bad(&v))?;
                options.upstream_timeout = Duration::from_millis(ms);
            }
            "--resolv-conf" => {
                options.resolv_conf = PathBuf::from(value()?);
                resolv_conf = true;
            }
            "--upstream" => {
                let v = value()?;
                let address = v
                    .parse::<SocketAddr>()
                    .or_else(|_| v.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, 53)))
                    .map_err(|_| bad(&v))?;
                options.upstreams.push(address);
            }
            _ => return Err(format!("unknown argument {flag:?}")),
        }
    }
    if resolv_conf && !options.upstreams.is_empty() {
        return Err("--resolv-conf and --upstream are exclusive".into());
    }
    options.zone = zone.ok_or("--zone is required")?;
    Ok(Command::Serve(options))
}

fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(Command::Version) => {
            #[expect(clippy::print_stdout, reason = "--version answers on standard output")]
            {
                println!("orbit-dns {VERSION}");
            }
            return ExitCode::SUCCESS;
        }
        Ok(Command::Serve(options)) => options,
        Err(err) => {
            #[expect(clippy::print_stderr, reason = "a usage error, before logging starts")]
            {
                eprintln!("orbit-dns: {err}\n{USAGE}");
            }
            return ExitCode::from(2);
        }
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(%err, "orbit-dns: no runtime");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(version = VERSION, zone = %options.zone.display(), "orbit-dns starting");
    runtime.block_on(reload::run(options));
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Command, String> {
        parse(list.iter().map(ToString::to_string))
    }

    #[test]
    fn defaults_are_the_hubs_port_and_resolv_conf() {
        let Command::Serve(o) = args(&["--zone", "/z.json"]).unwrap() else {
            panic!("serve");
        };
        assert_eq!(o.zone, PathBuf::from("/z.json"));
        assert_eq!(o.port, 53);
        assert_eq!(o.listen, None);
        assert_eq!(
            o.resolv_conf,
            PathBuf::from("/run/systemd/resolve/resolv.conf")
        );
        assert_eq!(o.upstreams, Vec::<SocketAddr>::new());
    }

    #[test]
    fn flags_override_and_bad_values_are_refused() {
        let Command::Serve(o) = args(&[
            "--zone",
            "z",
            "--listen",
            "127.0.0.1",
            "--port",
            "0",
            "--poll-interval-ms",
            "25",
            "--upstream",
            "127.0.0.1:5353",
            "--upstream",
            "192.0.2.1",
        ])
        .unwrap() else {
            panic!("serve");
        };
        assert_eq!(o.port, 0);
        assert_eq!(o.poll, Duration::from_millis(25));
        assert_eq!(
            o.upstreams,
            vec![
                "127.0.0.1:5353".parse().unwrap(),
                "192.0.2.1:53".parse().unwrap()
            ]
        );
        assert_eq!(args(&["--version"]).unwrap(), Command::Version);
        assert!(args(&[]).is_err());
        assert!(args(&["--zone", "z", "--port", "x"]).is_err());
        assert!(args(&["--zone", "z", "--poll-interval-ms", "0"]).is_err());
        assert!(args(&["--zone", "z", "--resolv-conf", "r", "--upstream", "1.2.3.4"]).is_err());
        assert!(args(&["--zone", "z", "--bogus"]).is_err());
    }
}
