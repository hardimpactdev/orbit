//! macOS CEF host lifecycle: framework `dlopen`, AppKit hooks, and nested
//! Chromium message loop integration on the main thread.

use crate::archive::{self, Layout};
use crate::official::{
    self, MacCodesignVerifier, OfficialCacheLayout, OfficialHelperPaths, OfficialPolicy,
    OfficialRuntimeConfig, ReuseHashMode, RuntimeMode,
};
use crate::{StartOptions, WebError, WebRuntimeState};
use cef::{args::Args, *};
use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn conn_smoke_init_app();
    fn conn_cef_install_app_hooks();
    fn conn_cef_start_message_loop();
    fn conn_main_bundle_identifier() -> *const c_char;
}

static STATE: Mutex<WebRuntimeState> = Mutex::new(WebRuntimeState::NotInstalled);
static INITIALIZE_CALLED: AtomicBool = AtomicBool::new(false);
/// `cef_initialize` succeeded, so `cef::shutdown` is owed.
static INITIALIZED: AtomicBool = AtomicBool::new(false);
/// This process's hold on the browser profile ([`crate::profile_lock`]). Taken before CEF
/// starts and released by [`release_profile_lock`] right after `cef::shutdown()` (or once CEF
/// can no longer start), never later: the persistent host gives up its socket directory's
/// `host.lock` only after this, so a successor never finds the profile still held.
static PROFILE_LOCK: Mutex<Option<std::fs::File>> = Mutex::new(None);
/// The last start found another process holding the browser profile.
static PROFILE_BUSY: AtomicBool = AtomicBool::new(false);
/// [`shutdown`] asked Chromium to close for good once its message loop returns.
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Chromium closed for good: its profiles are on disk and it cannot start again here.
static SHUT_DOWN: AtomicBool = AtomicBool::new(false);

thread_local! {
    static PENDING: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(crate) fn set_state(next: WebRuntimeState) {
    if let Ok(mut state) = STATE.lock() {
        *state = next;
    }
}

/// Why this process cannot show pages: CEF failed to initialize (it cannot start twice in one
/// process), or another process held the browser profile at the last start. `None` otherwise.
pub(crate) fn unusable() -> Option<String> {
    match state() {
        WebRuntimeState::Failed(why)
            if INITIALIZE_CALLED.load(Ordering::Acquire)
                || PROFILE_BUSY.load(Ordering::Acquire) =>
        {
            Some(why)
        }
        _ => None,
    }
}

pub(crate) fn state() -> WebRuntimeState {
    STATE
        .lock()
        .map(|s| s.clone())
        .unwrap_or_else(|_| WebRuntimeState::Failed("web runtime state lock poisoned".into()))
}

fn bundle_identifier() -> Option<String> {
    // SAFETY: `conn_main_bundle_identifier` reads `NSBundle.mainBundle.bundleIdentifier`
    // and returns null or a NUL-terminated UTF-8 string owned by the main bundle.
    let ptr = unsafe { conn_main_bundle_identifier() };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Non-null return value is a valid NUL-terminated UTF-8 string
    // backed by `NSBundle.mainBundle` for the duration of this copy.
    Some(
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned(),
    )
}

fn path_to_cef_string(path: &std::path::Path) -> CefString {
    CefString::from(path.to_string_lossy().as_ref())
}

/// Short TTL avoiding redundant `codesign` verification across immediate back-to-back
/// host warmup steps (`ensure_installed` -> `prepare` -> `preload_framework`) while still
/// requiring fresh verification before a later `dlopen`.
const HOST_VERIFY_COALESCE_TTL: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct RecentSlotVerification {
    slot_dir: PathBuf,
    archive_sha256: String,
    verified_at: Instant,
}

#[derive(Clone)]
struct RecentHelpersVerification {
    macos_dir: PathBuf,
    helpers: OfficialHelperPaths,
    verified_at: Instant,
}

static RECENT_SLOT_VERIFICATION: Mutex<Option<RecentSlotVerification>> = Mutex::new(None);
static RECENT_HELPERS_VERIFICATION: Mutex<Option<RecentHelpersVerification>> = Mutex::new(None);
/// Verified official launch targets bound to the framework already mapped by `preload_framework`.
static PRELOADED_OFFICIAL_TARGETS: Mutex<Option<LaunchTargets>> = Mutex::new(None);

/// Records that `ensure_installed` just verified `config` in `layout` so an immediate
/// back-to-back `prepare()` / `preload_framework()` call in the same warmup sequence does
/// not re-run the same `codesign` checks milliseconds later.
pub(crate) fn record_official_slot_verified(
    layout: &OfficialCacheLayout,
    config: &OfficialRuntimeConfig,
) {
    if let Ok(mut slot) = RECENT_SLOT_VERIFICATION.lock() {
        *slot = Some(RecentSlotVerification {
            slot_dir: layout.slot_dir(config),
            archive_sha256: config.archive_sha256.clone(),
            verified_at: Instant::now(),
        });
    }
}

fn ensure_official_slot_verified(
    layout: &OfficialCacheLayout,
    config: &OfficialRuntimeConfig,
    verifier: &MacCodesignVerifier,
) -> Result<(), WebError> {
    let slot_dir = layout.slot_dir(config);
    let recently_verified = RECENT_SLOT_VERIFICATION
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .is_some_and(|rec| {
            rec.slot_dir == slot_dir
                && rec.archive_sha256 == config.archive_sha256
                && rec.verified_at.elapsed() < HOST_VERIFY_COALESCE_TTL
        });
    if recently_verified {
        return Ok(());
    }
    official::verify_cached_official_slot(
        layout,
        config,
        OfficialPolicy::PRODUCTION,
        verifier,
        ReuseHashMode::SignatureBound,
    )?;
    record_official_slot_verified(layout, config);
    Ok(())
}

/// Checks the installed runtime as [`prepare_targets`] and [`preload_framework`] do (see
/// [`crate::WebRuntime::verify_installed`]).
pub(crate) fn verify_installed() -> Result<(), WebError> {
    match official::resolve_current_runtime_mode()? {
        RuntimeMode::Official(config) => ensure_official_slot_verified(
            &OfficialCacheLayout::default_system()?,
            &config,
            &MacCodesignVerifier,
        ),
        RuntimeMode::Dev => {
            let archive = archive::current_archive().ok_or(WebError::Unsupported(
                "CEF is not supported on this platform",
            ))?;
            let layout = Layout::new(Layout::default_root()?);
            if archive::is_installed(&layout, &archive.pin()) {
                Ok(())
            } else {
                Err(WebError::NotInstalled)
            }
        }
    }
}

fn ensure_official_helpers_verified(
    config: &OfficialRuntimeConfig,
    verifier: &MacCodesignVerifier,
) -> Result<OfficialHelperPaths, WebError> {
    if let Some(rec) = RECENT_HELPERS_VERIFICATION
        .lock()
        .ok()
        .and_then(|g| g.clone())
        && rec.macos_dir == config.macos_dir
        && rec.verified_at.elapsed() < HOST_VERIFY_COALESCE_TTL
    {
        return Ok(rec.helpers);
    }
    let helpers = official::verify_official_helpers(config, verifier)?;
    if let Ok(mut guard) = RECENT_HELPERS_VERIFICATION.lock() {
        *guard = Some(RecentHelpersVerification {
            macos_dir: config.macos_dir.clone(),
            helpers: helpers.clone(),
            verified_at: Instant::now(),
        });
    }
    Ok(helpers)
}

#[derive(Clone)]
struct LaunchTargets {
    runtime_bundle: PathBuf,
    framework_dir: PathBuf,
    framework_binary: PathBuf,
    browser_subprocess: PathBuf,
    renderer_subprocess: Option<PathBuf>,
    profile_dir: PathBuf,
    log_file: PathBuf,
}

/// Prepares helper paths and verifies the installed runtime ahead of [`start`].
///
/// - In official release mode: verifies the cached signed framework slot (native
///   inventory, notices, nested Developer ID signatures) and the two staged
///   helpers (`conn-cef-helper`, `conn-cef-renderer`) with zero ad-hoc mutation
///   and without calling `dlopen` (lazy mapping preserved).
/// - In dev mode: stages ad-hoc helper `.app` bundles when missing or stale.
pub(crate) fn prepare() -> Result<(), WebError> {
    prepare_targets().map(|_| ())
}

fn prepare_targets() -> Result<LaunchTargets, WebError> {
    match official::resolve_current_runtime_mode()? {
        RuntimeMode::Official(config) => {
            if super::loader_support::is_loaded()
                && let Some(preloaded) = PRELOADED_OFFICIAL_TARGETS
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
            {
                return Ok(preloaded);
            }
            let layout = OfficialCacheLayout::default_system()?;
            let verifier = MacCodesignVerifier;
            ensure_official_slot_verified(&layout, &config, &verifier)?;
            let helpers = ensure_official_helpers_verified(&config, &verifier)?;
            Ok(LaunchTargets {
                runtime_bundle: layout.conn_web_bundle(&config),
                framework_dir: layout.framework_dir(&config),
                framework_binary: layout.framework_binary(&config),
                browser_subprocess: helpers.helper_exe,
                renderer_subprocess: Some(helpers.renderer_exe),
                profile_dir: layout.profile_dir(),
                log_file: layout.log_file(),
            })
        }
        RuntimeMode::Dev => {
            let archive = archive::current_archive().ok_or(WebError::Unsupported(
                "CEF is not supported on this platform",
            ))?;
            let layout = Layout::new(Layout::default_root()?);
            if !archive::is_installed(&layout, &archive.pin()) {
                return Err(WebError::NotInstalled);
            }
            let current_exe = std::env::current_exe()?;
            let bundle_id =
                bundle_identifier().unwrap_or_else(|| "dev.hardimpact.conn.dev".to_owned());
            let (runtime_bundle, helper_exe) =
                archive::make_helpers(&layout, &current_exe, &bundle_id)?;
            Ok(LaunchTargets {
                runtime_bundle,
                framework_dir: layout.framework(),
                framework_binary: layout.framework_binary(),
                browser_subprocess: helper_exe,
                renderer_subprocess: None,
                profile_dir: layout.profile(),
                log_file: layout.log_file(),
            })
        }
    }
}

/// Refuses the first `dlopen("Chromium Embedded Framework")` unless
/// [`crate::register_early_malloc_zone`] verified `DelegatingDefaultZoneForPartitionAlloc`
/// at `malloc_zones[0]`.
fn ensure_early_zone_verified_for_dlopen() -> Result<(), WebError> {
    if super::loader_support::is_loaded() || super::early_zone::is_verified_at_slot_zero() {
        return Ok(());
    }
    let status = super::early_zone::status();
    let why = format!(
        "refusing CEF dlopen: early malloc-zone registration was not verified at malloc_zones[0] (status={status:?})"
    );
    tracing::warn!(status = ?status, "{why}");
    eprintln!("[conn-web] {why}");
    super::view::trace(&why);
    Err(WebError::Runtime(why))
}

/// Maps the CEF framework into the process (`dlopen`). Idempotent and thread-safe, so it can run
/// on a background thread ahead of [`start`], whose own load then finds the library mapped.
///
/// Refuses to perform `dlopen` unless [`crate::register_early_malloc_zone`] verified
/// `DelegatingDefaultZoneForPartitionAlloc` at `malloc_zones[0]`. In official release mode,
/// verifies cached framework signatures, native inventory, notices, and staged helpers before
/// mapping, and saves the verified launch targets so main-thread [`start`] avoids redundant
/// `codesign` spawns after `dlopen` has already succeeded.
pub(crate) fn preload_framework() -> Result<(), WebError> {
    ensure_early_zone_verified_for_dlopen()?;
    match official::resolve_current_runtime_mode()? {
        RuntimeMode::Official(config) => {
            let layout = OfficialCacheLayout::default_system()?;
            let verifier = MacCodesignVerifier;
            ensure_official_slot_verified(&layout, &config, &verifier)?;
            let helpers = ensure_official_helpers_verified(&config, &verifier)?;
            let targets = LaunchTargets {
                runtime_bundle: layout.conn_web_bundle(&config),
                framework_dir: layout.framework_dir(&config),
                framework_binary: layout.framework_binary(&config),
                browser_subprocess: helpers.helper_exe,
                renderer_subprocess: Some(helpers.renderer_exe),
                profile_dir: layout.profile_dir(),
                log_file: layout.log_file(),
            };
            load_framework_binary(&targets.framework_binary)?;
            if let Ok(mut guard) = PRELOADED_OFFICIAL_TARGETS.lock() {
                *guard = Some(targets);
            }
            Ok(())
        }
        RuntimeMode::Dev => {
            let archive = archive::current_archive().ok_or(WebError::Unsupported(
                "CEF is not supported on this platform",
            ))?;
            let layout = Layout::new(Layout::default_root()?);
            if !archive::is_installed(&layout, &archive.pin()) {
                return Err(WebError::NotInstalled);
            }
            load_framework_binary(&layout.framework_binary())
        }
    }
}

fn load_framework_binary(framework_binary: &Path) -> Result<(), WebError> {
    ensure_early_zone_verified_for_dlopen()?;
    let binary_cstr =
        CString::new(framework_binary.to_string_lossy().into_owned()).map_err(|_| {
            WebError::Runtime("CEF framework path contains an interior NUL byte".into())
        })?;

    // SAFETY: `binary_cstr` is a valid NUL-terminated CString alive through the call.
    if unsafe { super::loader_support::cef_load_library(binary_cstr.as_ptr()) } != 1 {
        let detail = super::loader_support::last_load_error()
            .unwrap_or_else(|| "unknown dlopen error".to_owned());
        return Err(WebError::Runtime(format!(
            "failed to load CEF framework from {}: {detail}",
            framework_binary.display()
        )));
    }
    Ok(())
}

/// Logs how long `step` took, with `CONN_WEB_TRACE=1`.
fn timed<T>(label: &str, step: impl FnOnce() -> T) -> T {
    let began = std::time::Instant::now();
    let out = step();
    super::view::trace(&format!("{label}: {:?}", began.elapsed()));
    out
}

/// The current SIGCHLD action: `SIG_DFL`, `SIG_IGN` or a handler address. `None` if unreadable.
fn sigchld_action() -> Option<libc::sighandler_t> {
    // SAFETY: `sigaction` with a null new action only reads the current one into `old`, a
    // plain C struct for which all-zero bytes are valid.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        (libc::sigaction(libc::SIGCHLD, std::ptr::null(), &raw mut old) == 0)
            .then_some(old.sa_sigaction)
    }
}

/// Logs once at start-up whether SIGCHLD's handler survived `cef_initialize`. Tokio installs the
/// handler when the app starts its first child process, so "none before" means no child had
/// started yet: Tokio installs it later, after CEF, and it then stays.
fn log_sigchld(before: Option<libc::sighandler_t>, after: Option<libc::sighandler_t>) {
    let name = |action: Option<libc::sighandler_t>| match action {
        None => "unknown",
        Some(libc::SIG_DFL) => "default",
        Some(libc::SIG_IGN) => "ignored",
        Some(_) => "handler",
    };
    let verdict = match (name(before), name(after)) {
        ("handler", "handler") if after == before => "handler kept",
        (_, "handler") => "handler present (installed while CEF started)",
        ("handler", _) => "handler LOST: child process exits will be missed",
        _ => "no handler yet: Tokio installs it with its first child",
    };
    let line = format!(
        "SIGCHLD across cef_initialize: before={} after={} ({verdict})",
        name(before),
        name(after)
    );
    eprintln!("[conn-web] {line}");
    super::view::trace(&line);
}

fn is_main_thread() -> bool {
    // SAFETY: `pthread_main_np` is a thread-safe macOS POSIX query returning 1 on the main thread,
    // 0 on any worker thread, and -1 before thread initialization completes.
    unsafe { libc::pthread_main_np() == 1 }
}

/// Starts CEF on the main thread (at most once per process).
///
/// Call [`prepare`] and [`preload_framework`] on a background thread first: this then spends its
/// main-thread time only on `execute_process`, the settings, and the timer that runs
/// `cef_initialize`.
pub(crate) fn start(options: StartOptions) -> Result<(), WebError> {
    start_inner(options, false)
}

/// Starts CEF on the main thread of a process that runs no AppKit run loop of its own (the
/// persistent CEF host): `cef_initialize` runs before this returns, with an external message
/// pump that the caller drives through [`pump`]. The runtime reaches
/// [`WebRuntimeState::Running`] during a later [`pump`].
pub(crate) fn start_pumped(options: StartOptions) -> Result<(), WebError> {
    start_inner(options, true)
}

/// Runs one pass of Chromium's message loop. Main thread only, after [`start_pumped`].
pub(crate) fn pump() {
    if INITIALIZE_CALLED.load(Ordering::Acquire) && !SHUT_DOWN.load(Ordering::Acquire) {
        do_message_loop_work();
    }
}

wrap_task! {
    struct SleepTask {
        duration: Duration,
    }

    impl Task {
        fn execute(&self) {
            std::thread::sleep(self.duration);
        }
    }
}

/// Keeps one of Chromium's file threads busy for `duration`. CEF posts such work as
/// shutdown-blocking, so a [`shutdown_pumped`] right after waits for it. `false` when Chromium
/// does not run.
pub(crate) fn hold_shutdown(duration: Duration) -> bool {
    INITIALIZED.load(Ordering::Acquire)
        && !SHUT_DOWN.load(Ordering::Acquire)
        && post_task(
            ThreadId::FILE_USER_BLOCKING,
            Some(&mut SleepTask::new(duration)),
        ) != 0
}

/// Shuts down CEF started with [`start_pumped`]; every view must be closed and pumped out
/// first. Then releases the browser profile, also when the start failed after taking it, so the
/// caller may hand the profile on as soon as this returns. Idempotent.
pub(crate) fn shutdown_pumped() {
    if INITIALIZED.load(Ordering::Acquire) && !SHUT_DOWN.swap(true, Ordering::AcqRel) {
        super::profile::forget_panel_contexts();
        // Writes every profile's cookies and storage to disk.
        cef::shutdown();
        set_state(WebRuntimeState::Failed("Chromium was shut down".into()));
    }
    if INITIALIZED.load(Ordering::Acquire) || INITIALIZE_CALLED.load(Ordering::Acquire) {
        // CEF is done with the profile (or never got to use it) and cannot start again here.
        release_profile_lock();
    }
}

/// Lets go of the browser profile ([`PROFILE_LOCK`]). Idempotent.
fn release_profile_lock() {
    let file = PROFILE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    // Closing the file releases its lock.
    drop(file);
}

/// Whether this process holds the browser profile's lock.
pub(crate) fn holds_profile_lock() -> bool {
    PROFILE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_some()
}

fn start_inner(options: StartOptions, pumped: bool) -> Result<(), WebError> {
    if !is_main_thread() {
        return Err(WebError::Runtime(
            "WebRuntime::start() must be called on the macOS main thread".into(),
        ));
    }

    match state() {
        WebRuntimeState::Starting | WebRuntimeState::Running => return Ok(()),
        WebRuntimeState::Failed(why) if INITIALIZE_CALLED.load(Ordering::Acquire) => {
            return Err(WebError::Runtime(why));
        }
        WebRuntimeState::NotInstalled
        | WebRuntimeState::Downloading { .. }
        | WebRuntimeState::Failed(_) => {}
    }

    ensure_early_zone_verified_for_dlopen()?;

    let began = std::time::Instant::now();
    let targets = timed("start: targets verified?", prepare_targets)?;

    let profile_dir = options
        .profile_dir
        .unwrap_or_else(|| targets.profile_dir.clone());
    std::fs::create_dir_all(&profile_dir)?;
    // Before anything else of CEF runs: a second Conn on this profile would fail to initialize
    // for good, while this refusal lets a later start try again.
    let mut held = PROFILE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if held.is_none() {
        match crate::profile_lock::acquire(&profile_dir) {
            Ok(file) => *held = Some(file),
            Err(why) => {
                tracing::error!(profile = %profile_dir.display(), "{why}");
                PROFILE_BUSY.store(true, Ordering::Release);
                set_state(WebRuntimeState::Failed(why.clone()));
                return Err(WebError::Runtime(why));
            }
        }
    }
    drop(held);
    PROFILE_BUSY.store(false, Ordering::Release);
    // Panel profiles live beneath this root, as CEF requires of a request context's cache folder.
    super::profile::set_root(profile_dir.clone());

    if let Err(err) = timed("start: framework mapped?", || {
        load_framework_binary(&targets.framework_binary)
    }) {
        set_state(WebRuntimeState::Failed(err.to_string()));
        return Err(err);
    }

    let _ = timed("start: api_hash", || api_hash(sys::CEF_API_VERSION_LAST, 0));

    if pumped {
        // SAFETY: Called on the main thread (checked above) to create the shared
        // `NSApplication` with no Dock presence, which CEF's message pump requires.
        unsafe { conn_smoke_init_app() };
    }
    // SAFETY: `conn_cef_install_app_hooks` swizzles `NSApplication -sendEvent:`
    // once via `dispatch_once` and attaches `CefAppProtocol` on the main thread.
    unsafe { conn_cef_install_app_hooks() };

    let args = Args::new();
    let mut app = BrowserApp::new(targets.renderer_subprocess.clone(), pumped);
    if timed("start: execute_process", || {
        execute_process(
            Some(args.as_main_args()),
            Some(&mut app),
            std::ptr::null_mut(),
        )
    }) >= 0
    {
        let why = "CEF treated the host process as a subprocess; call conn_web::maybe_run_subprocess() at the top of main()".to_owned();
        set_state(WebRuntimeState::Failed(why.clone()));
        return Err(WebError::Runtime(why));
    }

    let log_file = targets.log_file;
    let settings = Settings {
        // Unsandboxed because CEF is installed on-demand in Application Support
        // rather than bundled inside the signed .app container.
        no_sandbox: 1,
        main_bundle_path: path_to_cef_string(&targets.runtime_bundle),
        browser_subprocess_path: path_to_cef_string(&targets.browser_subprocess),
        framework_dir_path: path_to_cef_string(&targets.framework_dir),
        multi_threaded_message_loop: 0,
        windowless_rendering_enabled: 1,
        root_cache_path: path_to_cef_string(&profile_dir),
        cache_path: path_to_cef_string(&profile_dir.join("browser")),
        persist_session_cookies: 1,
        remote_debugging_port: options.remote_debugging_port.map_or(0, i32::from),
        log_file: path_to_cef_string(&log_file),
        log_severity: LogSeverity::WARNING,
        // Keep this process's signal handlers. Without this, Chromium's `SetupSignalHandlers`
        // (content_main.cc) clears the signal mask and resets SIGHUP, SIGINT, SIGQUIT, SIGILL,
        // SIGABRT, SIGFPE, SIGSEGV, SIGALRM, SIGTERM, SIGCHLD, SIGBUS and SIGTRAP to SIG_DFL in
        // this, the browser, process. Losing SIGCHLD breaks Tokio: it learns of a child's exit
        // only from that signal, so every `Child::wait()`/`kill()` after CEF starts hangs, and a
        // Vault relay or `bw` call that started before CEF hangs forever.
        //
        // The trade-off is small in this host:
        // - Only that reset is skipped (CEF patch content_main_654986). Helper processes still
        //   run it, because they start through `execute_process`, not `cef_initialize`.
        // - Crash reports on macOS use Mach exception ports (Crashpad), not POSIX handlers. CEF's
        //   release build has no in-process stack dumping (official builds disable it).
        // - SIGTERM, SIGINT and SIGHUP keep the dispositions the app inherited (normally
        //   SIG_DFL, so they still end the app). Chrome's graceful-shutdown handlers for them
        //   are installed later by the browser main parts and do not depend on this flag.
        // - SIGPIPE stays ignored: Rust's runtime ignores it before `main`.
        disable_signal_handlers: 1,
        external_message_pump: i32::from(pumped),
        ..Default::default()
    };

    set_state(WebRuntimeState::Starting);
    if pumped {
        let mut app = app;
        INITIALIZE_CALLED.store(true, Ordering::Release);
        let initialized = initialize(
            Some(args.as_main_args()),
            Some(&settings),
            Some(&mut app),
            std::ptr::null_mut(),
        );
        if initialized != 1 {
            let why = format!("cef_initialize failed with exit code {}", get_exit_code());
            set_state(WebRuntimeState::Failed(why.clone()));
            // CEF cannot start again in this process: the profile is free for another.
            release_profile_lock();
            return Err(WebError::Runtime(why));
        }
        INITIALIZED.store(true, Ordering::Release);
        return Ok(());
    }
    PENDING.with(|pending| {
        *pending.borrow_mut() = Some(Box::new(move || {
            let mut app = app;
            INITIALIZE_CALLED.store(true, Ordering::Release);
            let sigchld_before = sigchld_action();
            let initialized = timed("cef_initialize (main thread blocked)", || {
                initialize(
                    Some(args.as_main_args()),
                    Some(&settings),
                    Some(&mut app),
                    std::ptr::null_mut(),
                )
            });
            log_sigchld(sigchld_before, sigchld_action());
            if initialized != 1 {
                let code = get_exit_code();
                let why = format!("cef_initialize failed with exit code {code}");
                tracing::error!(exit_code = code, "CEF failed to initialize");
                set_state(WebRuntimeState::Failed(why));
                return;
            }
            INITIALIZED.store(true, Ordering::Release);
            run_message_loop();
            if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                // Writes every profile's cookies and storage to disk.
                cef::shutdown();
                release_profile_lock();
                set_state(WebRuntimeState::Failed("Chromium was shut down".into()));
                SHUT_DOWN.store(true, Ordering::Release);
            }
        }));
    });

    // SAFETY: Schedules a `CFRunLoopTimer` on the main run loop to start CEF.
    unsafe { conn_cef_start_message_loop() };
    super::view::trace(&format!(
        "start: main thread released after {:?}; cef_initialize is next",
        began.elapsed()
    ));
    Ok(())
}

/// Exits Chromium's nested message loop if running.
pub(crate) fn quit() {
    super::profile::forget_panel_contexts();
    if state() == WebRuntimeState::Running {
        quit_message_loop();
    }
}

/// Exits Chromium's message loop and then shuts CEF down for good. Every view must be closed
/// first. Returns `false` when Chromium is not running.
pub(crate) fn shutdown() -> bool {
    if state() != WebRuntimeState::Running {
        return false;
    }
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    super::profile::forget_panel_contexts();
    quit_message_loop();
    true
}

/// Whether [`shutdown`] finished.
pub(crate) fn is_shut_down() -> bool {
    SHUT_DOWN.load(Ordering::Acquire)
}

/// Callback invoked by `native/appkit_hooks.m` from its main `CFRunLoopTimer`.
#[unsafe(no_mangle)]
#[expect(
    unreachable_pub,
    reason = "C callback invoked by native/appkit_hooks.m"
)]
pub extern "C" fn conn_cef_run_message_loop() {
    if let Some(start_fn) = PENDING.with(|pending| pending.borrow_mut().take()) {
        start_fn();
    }
}

/// The browser process's switches. The persistent CEF host (`host`, the pumped runtime) also
/// turns off the back/forward cache: each history step must commit a new document, so the host's
/// document identity, its per-document secrets and its script bindings never come back with a
/// restored one.
///
/// The host also turns off Chromium's teardown watchdog (`chrome/browser/shutdown_watchdog_mac.cc`),
/// which calls `_exit(RESULT_CODE_HUNG)`, status 2, when `cef::shutdown()` is not done 10 seconds
/// after it began. On a busy machine a healthy teardown takes longer, and the exit would cut the
/// profile's last writes short. `test-type` is the one switch that turns it off. Without a value
/// its other effects in the pinned Chromium concern extensions, web-app shortcuts, infobars and
/// Finder, none of which the host has; check them again (`switches::kTestType`) when the pin
/// moves. The host bounds a hung teardown itself (`conn_cef_host::chromium::TEARDOWN_LIMIT`).
fn browser_switches(command_line: &mut CommandLine, host: bool) {
    for switch in [
        "use-mock-keychain",
        "disable-background-networking",
        "disable-component-update",
        "no-pings",
    ] {
        command_line.append_switch(Some(&CefString::from(switch)));
    }
    if host {
        command_line.append_switch(Some(&CefString::from("disable-back-forward-cache")));
        command_line.append_switch(Some(&CefString::from("test-type")));
    }
}

wrap_app! {
    struct BrowserApp {
        renderer_subprocess: Option<PathBuf>,
        host: bool,
    }

    impl App {
        fn on_before_command_line_processing(
            &self,
            process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            let is_browser = process_type.is_none_or(|t| t.to_string().is_empty());
            if let (true, Some(command_line)) = (is_browser, command_line) {
                browser_switches(command_line, self.host);
            }
        }

        fn browser_process_handler(&self) -> Option<BrowserProcessHandler> {
            Some(BrowserProcess::new(self.renderer_subprocess.clone()))
        }
    }
}

wrap_browser_process_handler! {
    struct BrowserProcess {
        renderer_subprocess: Option<PathBuf>,
    }

    impl BrowserProcessHandler {
        fn on_context_initialized(&self) {
            super::view::trace("on_context_initialized: runtime Running");
            set_state(WebRuntimeState::Running);
        }

        fn on_before_child_process_launch(&self, command_line: Option<&mut CommandLine>) {
            let (Some(renderer_exe), Some(command_line)) =
                (&self.renderer_subprocess, command_line)
            else {
                return;
            };
            let type_switch = CefString::from("type");
            let process_type =
                CefString::from(&command_line.switch_value(Some(&type_switch))).to_string();
            if official::should_use_renderer_binary(&process_type) {
                command_line.set_program(Some(&path_to_cef_string(renderer_exe)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_off_main_thread_returns_error_without_stranding_state() {
        let before = state();
        let handle = std::thread::Builder::new()
            .name("conn-web-off-main-start-test".into())
            .spawn(|| start(StartOptions::default()));
        let Ok(handle) = handle else {
            panic!("failed to spawn worker thread for main-thread guard test");
        };
        let result = handle.join();
        match result {
            Ok(Err(WebError::Runtime(message))) => {
                assert!(
                    message.contains("main thread"),
                    "error message should explain the main-thread requirement: {message}"
                );
            }
            other => {
                panic!(
                    "expected WebError::Runtime when calling start() off main thread, got {other:?}"
                );
            }
        }
        assert_eq!(
            state(),
            before,
            "calling start() off the main thread must not mutate runtime state"
        );
    }
}
