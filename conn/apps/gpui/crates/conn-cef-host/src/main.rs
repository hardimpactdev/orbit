//! `conn-cef-host`: the persistent CEF host daemon.
//!
//! ```text
//! conn-cef-host --backend stub|cef --cef-archive-sha256 <hex> --channel <name>
//!               [--socket-dir <dir>] [--frame-interval-ms <ms>]
//!               [--profile-dir <dir>] [--test-hooks]          (cef only)
//! ```
//!
//! It prints `READY <socket path>` once it accepts clients and exits after a client sends
//! `ShutdownHost`.
//!
//! - `stub` is the deterministic backend of the offline proof.
//! - `cef` runs real Chromium from the pinned CEF runtime (`CONN_GPUI_CEF_DIR` overrides where
//!   it is installed). `--profile-dir` is required: the host never falls back to a live user
//!   profile. `--test-hooks` enables the private `ConnHost` CDP domain the live suite uses.
//!
//! The same binary is its own CEF helper: development helpers re-execute it with `--type=...`,
//! so the early malloc zone is registered and helper processes are dispatched before anything
//! else runs (as `conn-web/examples/cef_smoke.rs` does).

#![forbid(unsafe_code)]

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    // While single-threaded, before any argument parsing, AppKit or CEF: register Chromium's
    // malloc zone at slot zero, then run as a CEF helper process if launched as one.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_helper = args.iter().any(|arg| arg.starts_with("--type="));
    let wants_cef = is_helper
        || args
            .windows(2)
            .any(|w| w[0] == "--backend" && w[1] == "cef");
    if wants_cef {
        let status = conn_web::register_early_malloc_zone();
        if !status.is_verified_at_slot_zero() {
            eprintln!("conn-cef-host: early malloc zone not verified at slot zero ({status:?})");
            return std::process::ExitCode::from(2);
        }
        if let Some(code) = conn_web::maybe_run_subprocess() {
            return std::process::ExitCode::from(u8::try_from(code).unwrap_or(1));
        }
    }
    match macos::run(args) {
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
    use conn_cef_host::chromium::{CefBackend, CefOptions};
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
        let mut profile_dir = None;
        let mut test_hooks = false;
        let mut frame_interval = Duration::from_millis(16);
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
            match flag.as_str() {
                "--backend" => backend = Some(value()?),
                "--cef-archive-sha256" => archive = Some(value()?),
                "--channel" => channel = Some(value()?),
                "--socket-dir" => socket_dir = Some(PathBuf::from(value()?)),
                "--profile-dir" => profile_dir = Some(PathBuf::from(value()?)),
                "--test-hooks" => test_hooks = true,
                "--frame-interval-ms" => {
                    let ms: u64 = value()?
                        .parse()
                        .map_err(|_| "--frame-interval-ms needs a number".to_owned())?;
                    frame_interval = Duration::from_millis(ms.max(1));
                }
                other => return Err(format!("unknown argument {other}")),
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
        let ready = || {
            println!("READY {}", socket.display());
            let _ = std::io::stdout().flush();
        };
        match backend.as_deref() {
            Some("stub") => {
                if profile_dir.is_some() || test_hooks {
                    return Err("--profile-dir and --test-hooks need --backend cef".into());
                }
                daemon::run(&config, StubBackend::new(), ready)
                    .map(drop)
                    .map_err(|err| err.to_string())
            }
            Some("cef") => {
                let profile_dir = profile_dir.ok_or(
                    "--backend cef needs --profile-dir; the host never uses a live user profile",
                )?;
                let profile_dir = std::path::absolute(&profile_dir)
                    .map_err(|err| format!("--profile-dir: {err}"))?;
                let backend = CefBackend::start(&CefOptions {
                    profile_dir,
                    test_hooks,
                })
                .map_err(|err| err.to_string())?;
                let backend =
                    daemon::run(&config, backend, ready).map_err(|err| err.to_string())?;
                backend.shutdown();
                Ok(())
            }
            Some(other) => Err(format!("unknown backend {other}")),
            None => Err("--backend is required: `stub` or `cef`".to_owned()),
        }
    }
}
