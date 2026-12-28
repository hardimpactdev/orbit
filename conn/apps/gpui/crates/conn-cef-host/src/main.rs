//! `conn-cef-host`: the persistent CEF host daemon.
//!
//! ```text
//! conn-cef-host --backend stub|cef --cef-archive-sha256 <hex> --channel <name>
//!               [--socket-dir <dir>] [--frame-interval-ms <ms>] [--staging-lock-fd <fd>]
//!               [--disconnect-grace-ms <ms>] [--idle-exit-ms <ms>] [--log-file <path>]
//!               [--profile-dir <dir>] [--test-hooks] [--install-if-missing]   (cef only)
//! ```
//!
//! It prints `READY <socket path>` once it accepts clients. When another host already holds the
//! socket directory's lock it exits with `EXIT_ALREADY_RUNNING` (75), before Chromium starts,
//! so its launcher attaches to that host instead; every other failure before `READY` exits 2.
//! It exits with status 0, every page
//! closed and Chromium shut down cleanly, when a client sends `ShutdownHost`, when a client
//! replaces it (a first-frame `SHUTDOWN`, `replaced`), on `SIGTERM`, when no client has been
//! connected for `--disconnect-grace-ms` (default 20000), and when clients are connected but no
//! page has existed for `--idle-exit-ms` (default 300000); `0` turns either timer off. While
//! clients are connected, a page nobody has attached for the disconnect grace is closed. See
//! [`conn_cef_host::daemon`].
//!
//! - **Order.** The host takes its socket directory's `host.lock` before anything else that could
//!   meet another host, Chromium's profile above all: a second host stops there, before Chromium
//!   starts. It binds `host.sock` once Chromium runs. On the way out it stops accepting and
//!   removes `host.sock`, shuts Chromium down (which writes the profile and releases its lock),
//!   and only then lets go of `host.lock`, then of the staging lock. A successor that takes
//!   `host.lock` finds the profile free.
//! - **Output.** Errors before `READY` stream to `stderr` for the launcher. Right after `READY`
//!   is flushed, a `stdout` or `stderr` that is a pipe moves to `/dev/null`, so the launcher may
//!   close its ends or exit; `SIGPIPE` is ignored.
//! - **Log.** `--log-file` names the host's own lifecycle log ([`conn_cef_host::lifelog`]): opened
//!   once the host holds `host.lock`, private to this user, never through a symlink, and only
//!   ever written with sanitized lines (no URLs, payloads or secrets). A file the host refuses,
//!   or cannot open, leaves the host running without a log. Its `stderr` is never redirected
//!   there. Once the log is open, a failure before `READY` adds one `startup_failed` line.
//!
//! - **Identity.** The host resolves its own runtime mode first (a bundle whose official markers
//!   do not verify exits with status 2). An official host needs `--channel release` and the
//!   archive digest its bundle pins, and accepts only Conn's Developer ID signature; a
//!   development host needs `--channel dev` and the pinned CEF archive digest. The `HELLO` comes
//!   from those verified values, never from the command line ([`conn_cef_host::launch`]).
//! - `stub` is the deterministic backend of the offline proof.
//! - `cef` runs real Chromium from the pinned CEF runtime (`CONN_GPUI_CEF_DIR` overrides where
//!   it is installed). `--profile-dir` is required: the host never falls back to a live user
//!   profile. `--test-hooks` enables the private `ConnHost` CDP domain the live suite uses.
//!   A missing or invalid runtime stops the host unless `--install-if-missing` is given; then it
//!   installs or replaces the runtime first, printing flushed `DOWNLOADING <0..=100>` lines
//!   before `READY`.
//!
//! - `--staging-lock-fd` names the shared `staging.lock` descriptor Conn handed over when it
//!   launched this host from its staged copy. The host adopts it before anything else
//!   (`conn_web::host_staging::AdoptedStagingLock`: it must be the lock beside this bundle and
//!   still held), marks it close-on-exec so Chromium's processes never inherit it, and keeps it
//!   until it exits, after the backend shut down, so no Conn replaces the staged copy it
//!   runs from.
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
        Err(failure) => {
            eprintln!("conn-cef-host: {}", failure.message);
            std::process::ExitCode::from(failure.code)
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
    use conn_cef_host::daemon::{self, DaemonConfig, Exit};
    use conn_cef_host::launch::{self, RuntimeInstaller};
    use conn_cef_host::lifelog::HostLog;
    use conn_cef_host::stub::StubBackend;
    use conn_web::WebRuntime;
    use conn_web::host_process;
    use conn_web::host_staging::AdoptedStagingLock;
    use conn_web::ipc::{self, HostLock, IpcError};
    use std::cell::{Cell, RefCell};
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::time::Duration;

    /// The pinned CEF runtime of this process.
    struct CefInstaller;

    impl RuntimeInstaller for CefInstaller {
        fn verify_installed(&self) -> Result<(), String> {
            WebRuntime::global()
                .verify_installed()
                .map_err(|err| err.to_string())
        }

        fn ensure_installed(&self, progress: &mut dyn FnMut(u8)) -> Result<(), String> {
            let progress = RefCell::new(progress);
            WebRuntime::global()
                .ensure_installed(|pct| (progress.borrow_mut())(pct))
                .map_err(|err| err.to_string())
        }
    }

    /// Why the host stops before it serves, and the exit status that says so.
    pub(crate) struct Failure {
        pub(crate) code: u8,
        pub(crate) message: String,
    }

    impl From<String> for Failure {
        fn from(message: String) -> Self {
            Self { code: 2, message }
        }
    }

    impl From<&str> for Failure {
        fn from(message: &str) -> Self {
            Self::from(message.to_owned())
        }
    }

    pub(crate) fn run(args: Vec<String>) -> Result<(), Failure> {
        // A write to a closed pipe or socket fails instead of ending the host.
        host_process::ignore_sigpipe().map_err(|err| format!("SIGPIPE: {err}"))?;
        let mut backend = None;
        let mut archive = None;
        let mut channel = None;
        let mut socket_dir = None;
        let mut profile_dir = None;
        let mut test_hooks = false;
        let mut install_if_missing = false;
        let mut frame_interval = Duration::from_millis(16);
        let mut disconnect_grace = Some(daemon::DEFAULT_DISCONNECT_GRACE);
        let mut idle_exit = Some(daemon::DEFAULT_IDLE_EXIT);
        let mut staging_lock = None;
        let mut log_file: Option<PathBuf> = None;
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
                "--install-if-missing" => install_if_missing = true,
                "--staging-lock-fd" => {
                    if staging_lock.is_some() {
                        return Err("--staging-lock-fd is given twice".into());
                    }
                    let fd: i32 = value()?
                        .parse()
                        .map_err(|_| "--staging-lock-fd needs a descriptor number".to_owned())?;
                    // Adopted at once, so even a later argument error keeps nothing open.
                    staging_lock = Some(
                        AdoptedStagingLock::adopt(fd)
                            .map_err(|err| format!("--staging-lock-fd: {err}"))?,
                    );
                }
                "--frame-interval-ms" => {
                    let ms: u64 = value()?
                        .parse()
                        .map_err(|_| "--frame-interval-ms needs a number".to_owned())?;
                    frame_interval = Duration::from_millis(ms.max(1));
                }
                "--disconnect-grace-ms" => disconnect_grace = timer(&flag, &value()?)?,
                "--idle-exit-ms" => idle_exit = timer(&flag, &value()?)?,
                "--log-file" => log_file = Some(PathBuf::from(value()?)),
                other => return Err(format!("unknown argument {other}").into()),
            }
        }
        let archive = archive.ok_or("--cef-archive-sha256 is required")?;
        let channel = channel.ok_or("--channel is required")?;
        // Who this host is decides the HELLO and the client it accepts; a bundle whose official
        // markers do not verify stops here.
        let identity =
            conn_web::current_runtime_identity().map_err(|err| format!("identity: {err}"))?;
        let identity = launch::host_identity(&identity, &archive, &channel)?;
        // Only the verified channel's name reaches the log.
        let identity_channel = if identity.hello.channel == "release" {
            "release"
        } else {
            "dev"
        };
        let mut config = DaemonConfig::new(identity.requirement, identity.hello);
        config.frame_interval = frame_interval;
        config.disconnect_grace = disconnect_grace;
        config.idle_exit = idle_exit;
        config.terminate_requested = host_process::sigterm_received;
        let socket_dir = socket_dir.unwrap_or_else(ipc::default_socket_dir);
        let socket = socket_dir.join(ipc::SOCKET_FILE);
        let is_ready = Cell::new(false);
        let ready = || {
            is_ready.set(true);
            println!("READY {}", socket.display());
            let _ = std::io::stdout().flush();
            // The launcher may close its ends now: later output must not fail.
            if let Err(err) = host_process::detach_stdio_pipes() {
                eprintln!("conn-cef-host: detach output: {err}");
            }
        };
        let backend_name = backend.ok_or("--backend is required: `stub` or `cef`")?;
        if backend_name != "stub" && backend_name != "cef" {
            return Err(format!("unknown backend {backend_name}").into());
        }
        if backend_name == "stub" && (profile_dir.is_some() || test_hooks || install_if_missing) {
            return Err(
                "--profile-dir, --test-hooks and --install-if-missing need --backend cef".into(),
            );
        }
        let profile_dir = if backend_name == "cef" {
            let profile_dir = profile_dir.ok_or(
                "--backend cef needs --profile-dir; the host never uses a live user profile",
            )?;
            Some(std::path::absolute(&profile_dir).map_err(|err| format!("--profile-dir: {err}"))?)
        } else {
            None
        };

        // First the directory's lock: a second host stops here, before Chromium touches the
        // profile.
        // A launcher tells this exit (`EXIT_ALREADY_RUNNING`) from a failure and attaches to
        // the host that won instead.
        let host_lock = HostLock::acquire(&socket_dir).map_err(|err| match err {
            IpcError::AlreadyRunning => Failure {
                code: host_process::EXIT_ALREADY_RUNNING,
                message: format!("another CEF host already holds {}", socket_dir.display()),
            },
            other => Failure::from(format!("{}: {other}", socket_dir.display())),
        })?;
        // Under the lock: no other host truncates or writes the file while this one starts.
        if let Some(path) = &log_file {
            match HostLog::open(path) {
                Ok(log) => config.log = log,
                Err(err) => eprintln!("conn-cef-host: --log-file refused: {err}"),
            }
        }
        let ms = |timer: Option<Duration>| {
            timer.map_or_else(|| "off".to_owned(), |d| d.as_millis().to_string())
        };
        config.log.line(format_args!(
            "starting pid={} channel={} backend={backend_name} grace_ms={} idle_ms={}",
            std::process::id(),
            identity_channel,
            ms(config.disconnect_grace),
            ms(config.idle_exit)
        ));
        let cef = profile_dir.map(|profile_dir| CefOptions {
            profile_dir,
            test_hooks,
        });
        let served = serve(&config, &host_lock, cef.as_ref(), install_if_missing, ready);
        if let Err(why) = &served
            && !is_ready.get()
        {
            config.log.startup_failed(why);
        }
        // Only now may another host take the directory, and find the profile free.
        drop(host_lock);
        // Only now may a Conn replace the staged copy this host ran from.
        drop(staging_lock);
        let exit = served?;
        eprintln!("conn-cef-host: exiting ({exit:?})");
        Ok(())
    }

    /// Runs the daemon on Chromium (`cef`) or the stub backend until it stops. When this returns,
    /// the backend is shut down and the browser profile released.
    fn serve(
        config: &DaemonConfig,
        host_lock: &HostLock,
        cef: Option<&CefOptions>,
        install_if_missing: bool,
        ready: impl FnOnce(),
    ) -> Result<Exit, String> {
        let result = match cef {
            None => {
                host_process::install_sigterm_flag().map_err(|err| format!("SIGTERM: {err}"))?;
                let stopped = daemon::run(config, host_lock, StubBackend::new(), ready);
                drop(stopped.backend);
                stopped.result
            }
            Some(options) => {
                launch::prepare_runtime(
                    &CefInstaller,
                    install_if_missing,
                    &mut std::io::stdout().lock(),
                )?;
                // A start that fails shuts Chromium down and releases the profile itself.
                let backend = CefBackend::start(options).map_err(|err| err.to_string())?;
                // After Chromium's start, so its own handler does not replace this one.
                if let Err(err) = host_process::install_sigterm_flag() {
                    backend.shutdown(&config.log);
                    return Err(format!("SIGTERM: {err}"));
                }
                let stopped = daemon::run(config, host_lock, backend, ready);
                // The socket is gone; now Chromium, which releases the profile when it is done.
                stopped.backend.shutdown(&config.log);
                stopped.result
            }
        };
        result.map_err(|err| err.to_string())
    }

    /// A timer flag's value in milliseconds; `0` turns the timer off.
    fn timer(flag: &str, value: &str) -> Result<Option<Duration>, String> {
        let ms: u64 = value
            .parse()
            .map_err(|_| format!("{flag} needs a number of milliseconds"))?;
        Ok((ms > 0).then(|| Duration::from_millis(ms)))
    }
}
