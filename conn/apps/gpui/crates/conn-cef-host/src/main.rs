//! `conn-cef-host`: the persistent CEF host daemon.
//!
//! ```text
//! conn-cef-host --backend stub --cef-archive-sha256 <hex> --channel <name> [--socket-dir <dir>]
//!               [--frame-interval-ms <ms>]
//! ```
//!
//! It prints `READY <socket path>` once it accepts clients and exits after a client sends
//! `ShutdownHost`. Only the deterministic `stub` backend exists so far; the Chromium backend
//! comes with the pinned-CEF proof.

#![forbid(unsafe_code)]

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    match macos::run(std::env::args().skip(1).collect()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("conn-cef-host: {message}");
            std::process::ExitCode::from(2)
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("conn-cef-host: only macOS is supported");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "macos")]
mod macos {
    use conn_cef_host::daemon::{self, DaemonConfig};
    use conn_cef_host::stub::StubBackend;
    use conn_web::ipc::{self, PeerRequirement, PeerRole};
    use conn_web_proto::Hello;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::time::Duration;

    pub(crate) fn run(args: Vec<String>) -> Result<(), String> {
        let mut backend = None;
        let mut archive = None;
        let mut channel = None;
        let mut socket_dir = None;
        let mut frame_interval = Duration::from_millis(16);
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
            match flag.as_str() {
                "--backend" => backend = Some(value()?),
                "--cef-archive-sha256" => archive = Some(value()?),
                "--channel" => channel = Some(value()?),
                "--socket-dir" => socket_dir = Some(PathBuf::from(value()?)),
                "--frame-interval-ms" => {
                    let ms: u64 = value()?
                        .parse()
                        .map_err(|_| "--frame-interval-ms needs a number".to_owned())?;
                    frame_interval = Duration::from_millis(ms.max(1));
                }
                other => return Err(format!("unknown argument {other}")),
            }
        }
        match backend.as_deref() {
            Some("stub") => {}
            Some(other) => return Err(format!("unknown backend {other}")),
            None => {
                return Err(
                    "--backend is required; only `stub` exists until the Chromium \
                            backend lands"
                        .to_owned(),
                );
            }
        }
        let archive = archive.ok_or("--cef-archive-sha256 is required")?;
        let channel = channel.ok_or("--channel is required")?;
        let config = DaemonConfig {
            socket_dir: socket_dir.unwrap_or_else(ipc::default_socket_dir),
            requirement: PeerRequirement::for_role(PeerRole::Commander),
            hello: Hello::new(archive, channel),
            frame_interval,
            handshake_timeout: Duration::from_secs(10),
        };
        let socket = config.socket_dir.join(ipc::SOCKET_FILE);
        daemon::run(&config, StubBackend::new(), || {
            println!("READY {}", socket.display());
            let _ = std::io::stdout().flush();
        })
        .map_err(|err| err.to_string())
    }
}
