//! `orbit-remote-control`: the Remote Control service and its installer. See README.md.

use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use remote_control::{
    auth::Gate,
    config::{self, CONFIG_PATH_ENV, Paths},
    gateway::PeerFilter,
    hub::Hub,
    install,
    server::{self, PORT, Service},
    watch,
};

const USAGE: &str = "usage:
  orbit-remote-control [serve] [--host] [--listen <addr:port>] [--gateway <ip>] [--home <dir>]
      Serve the host WireGuard address on port 3780 with --host or node.json.
      In a VM, allow the default gateway or --gateway on the guest listener.
  orbit-remote-control install [--host] [--app <Orbit Remote Control.app>]
      Install and load the service's and the helper's LaunchAgents for this user.
  orbit-remote-control --version
  ORBIT_REMOTE_CONTROL_CONFIG_PATH names another config.json for serve and install.";

fn main() {
    // Tokens issued at or before this moment are refused.
    let started_ms = server::now_ms();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("--version") => {
            println!(
                "orbit-remote-control {} ({})",
                env!("CARGO_PKG_VERSION"),
                remote_control::log::SOURCE_COMMIT
            );
            0
        }
        Some("--help" | "-h") => {
            println!("{USAGE}");
            0
        }
        Some("install") => run_install(args.get(1..).unwrap_or_default()),
        Some("serve") => run_serve(args.get(1..).unwrap_or_default(), started_ms),
        _ => run_serve(&args, started_ms),
    };
    std::process::exit(code);
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

/// The `config.json` to use in place of the standard one.
fn config_path() -> Option<PathBuf> {
    std::env::var_os(CONFIG_PATH_ENV).map(PathBuf::from)
}

/// `--flag value` pairs; `None` on anything else.
fn flags<'a>(args: &'a [String], known: &[&str]) -> Option<Vec<(&'a str, &'a str)>> {
    let mut out = Vec::new();
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        if !known.contains(&flag.as_str()) {
            return None;
        }
        out.push((flag.as_str(), rest.next()?.as_str()));
    }
    Some(out)
}

fn run_serve(args: &[String], started_ms: i64) -> i32 {
    let host = args.first().is_some_and(|s| s == "--host");
    let args = if host { &args[1..] } else { args };
    let Some(flags) = flags(args, &["--listen", "--gateway", "--home"]) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let mut listen = SocketAddr::from(([0, 0, 0, 0], PORT));
    let mut gateway = None;
    let mut home = home();
    for (flag, value) in flags {
        match flag {
            "--listen" => match value.parse() {
                Ok(addr) => listen = addr,
                Err(_) => {
                    return usage_error(&format!("--listen {value}: not an address and port"));
                }
            },
            "--gateway" => match value.parse() {
                Ok(ip) => gateway = Some(ip),
                Err(_) => return usage_error(&format!("--gateway {value}: not an IP address")),
            },
            _ => home = Some(PathBuf::from(value)),
        }
    }
    let Some(home) = home else {
        return usage_error("HOME is not set; pass --home");
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            remote_control::log!("orbit-remote-control: cannot start the runtime: {error}");
            return 1;
        }
    };
    remote_control::log::started();
    let result = runtime.block_on(async move {
        let paths = Paths::host(&home);
        let host = host || paths.node.as_ref().is_some_and(
            |p| !matches!(p.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
        );
        let paths = if host { paths } else { Paths::under(&home) }
            .with_config(config_path())
            .map_err(std::io::Error::other)?;
        match config::migrate(&paths) {
            Ok(None) => {}
            Ok(Some(old)) => remote_control::log!(
                "orbit-remote-control: moved {} to {}",
                old.display(),
                paths.screen.display()
            ),
            // The switch then reads as off. The service still answers with its descriptor.
            Err(error) => {
                remote_control::log!("orbit-remote-control: cannot migrate the switch: {error}");
            }
        }
        let (snapshot, _watching) = watch::spawn(paths)?;
        let service = Arc::new(Service {
            hub: Hub::new(snapshot.clone()),
            gate: Gate::new(started_ms),
            host: host.then(Default::default),
            snapshot,
        });
        if host {
            return tokio::select! {
                result = remote_control::host::serve(service) => result,
                () = terminated() => Ok(()),
            };
        }
        let filter = match gateway {
            Some(ip) => PeerFilter::Only(ip),
            None => tokio::task::spawn_blocking(PeerFilter::default_gateway)
                .await
                .map_err(std::io::Error::other)?,
        };
        let listener = tokio::net::TcpListener::bind(listen).await?;
        remote_control::log!(
            "orbit-remote-control: listening on {}",
            listener.local_addr()?
        );
        #[cfg(target_os = "macos")]
        tokio::spawn(remote_control::link::start(service.clone()));
        tokio::select! {
            served = server::serve(listener, filter, service) => served,
            () = terminated() => {
                remote_control::log!("orbit-remote-control: stopping");
                Ok(())
            }
        }
    });
    match result {
        Ok(()) => 0,
        Err(error) => {
            remote_control::log!("orbit-remote-control: {error}");
            1
        }
    }
}

/// SIGTERM (launchd's stop) or SIGINT.
async fn terminated() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut term), Ok(mut int)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) else {
        return std::future::pending().await;
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
}

fn usage_error(message: &str) -> i32 {
    eprintln!("orbit-remote-control: {message}\n{USAGE}");
    2
}

fn run_install(args: &[String]) -> i32 {
    let (mode, args) = match args.split_first() {
        Some((arg, rest)) if arg == "--host" => (install::Mode::Host, rest),
        _ => (install::Mode::Vm, args),
    };
    let Some(flags) = flags(args, &["--app"]) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let app = flags
        .first()
        .map(|(_, app)| PathBuf::from(app))
        .or_else(install::bundled_app);
    let Some(app) = app else {
        return usage_error("run the Orbit Remote Control.app copy, or name it with --app");
    };
    let Some(home) = home() else {
        return usage_error("HOME is not set");
    };
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let launchctl = |args: &[&str]| {
        let status = std::process::Command::new("/bin/launchctl")
            .args(args)
            .status()?;
        if args[0] == "bootout" && !status.success() && status.code() != Some(libc::ESRCH) {
            return Err(std::io::Error::other(format!(
                "launchctl exited with {status}"
            )));
        }
        Ok(status.success())
    };
    match install::install_mode(&app, &home, uid, launchctl, mode, config_path()) {
        Ok(message) => {
            println!("{message}");
            0
        }
        Err(message) => {
            eprintln!("orbit-remote-control install: {message}");
            1
        }
    }
}
