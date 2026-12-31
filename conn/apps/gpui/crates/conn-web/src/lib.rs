//! Embedded Chromium (CEF-on-demand) browser runtime for `conn-gpui`.
//!
//! Reference implementation: `.refs/threadbear/desktop/web/` (`cef-rs` + `dlopen` loader +
//! CEF offscreen rendering).
//!
//! The embedded runtime is the `cef` feature, which only the persistent CEF host
//! (`conn-cef-host`) and its helper enable: [`WebRuntime`], [`BrowserView`], [`PageControl`], the CEF download and unpacking, and the
//! AppKit shims. CEF is downloaded on first use at runtime (see [`WebRuntime::ensure_installed`]),
//! never during the build. On non-macOS targets the runtime's public API remains available and
//! returns [`WebRuntimeState::NotInstalled`] / [`WebError::Unsupported`].
//!
//! Without `cef` the crate links no Chromium: it keeps the persistent CEF host's IPC ([`ipc`]),
//! its client proxy ([`proxy`]) and launcher (`host_client::HostSession`), Conn's runtime and
//! views over the host (`host_runtime::HostRuntime`, `host_runtime::HostView`), the shared wire and
//! policy helpers, the pinned archive digest ([`PINNED_CEF_ARCHIVE_SHA256`]), and the official
//! build's path, identity and signature checks (`verify_official_cef_host`, `AppChannel`).

#[cfg(feature = "cef")]
mod archive;
mod cdp;
mod clock;
#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
mod context_menu;
pub mod devtools;
pub mod diagnostics;
#[cfg(feature = "cef")]
mod download;
mod frame;
#[cfg(target_os = "macos")]
pub mod host_client;
pub mod host_page;
#[cfg(target_os = "macos")]
pub mod host_process;
#[cfg(target_os = "macos")]
pub mod host_runtime;
#[cfg(target_os = "macos")]
pub mod host_staging;
#[cfg(target_os = "macos")]
pub mod ipc;
mod load_error;
#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
mod load_trace;
#[cfg(all(target_os = "macos", feature = "cef"))]
mod mac;
mod menu;
#[cfg(feature = "cef")]
pub mod native_windows;
#[cfg(any(target_os = "macos", test))]
mod official;
#[cfg(target_os = "macos")]
pub use official::{
    AppChannel, OFFICIAL_CEF_HOST_APP_NAME, OFFICIAL_CEF_HOST_BUNDLE_ID, OFFICIAL_HOST_BIN_NAME,
    OFFICIAL_HOST_SIGNING_ID, OFFICIAL_PANEL_SERVICE_BIN_NAME, OFFICIAL_PANEL_SERVICE_SIGNING_ID,
    OfficialCefHost, OfficialPanelService, RuntimeIdentity, current_runtime_identity,
    verify_official_cef_host, verify_official_panel_service,
};
mod popup;
mod profile;
#[cfg(any(target_os = "macos", test))]
mod profile_lock;
#[cfg(target_os = "macos")]
pub mod proxy;
mod request_policy;
#[cfg(target_os = "macos")]
pub mod spawn;
mod trace;
mod wheel;
mod wire;

pub use cdp::{
    CdpEventListener, CdpEventSink, CdpHandle, CdpReply, CdpTransport, DialogChangeListener,
    FileChooserInfo, JsDialogInfo, RawCdpEventListener, RawCdpReply,
};
#[cfg(unix)]
pub use clock::monotonic_clock_ms;
pub use frame::{DEFAULT_FRAME_RATE, MAX_FRAME_RATE, frame_rate_for_refresh_interval};
pub use load_error::{
    LoadError, LoadOutcome, LoadReport, LoadSignal, LoadStamp, PageFailure, PageLoadState,
    is_http_error, net_error_name,
};
pub use popup::NewTabRequest;
pub use profile::{BrowserProfile, PANEL_PROFILE_PREFIX, ProfileStatus, panel_profile_dir};
pub use request_policy::{RequestKind, RequestPolicy};
#[cfg(any(test, feature = "test-support"))]
pub use trace::capture_for_test as capture_trace_for_test;
pub use trace::{LOG_PATH as TRACE_LOG_PATH, trace, trace_scheme};
pub use wheel::{WheelAccumulator, WheelPhase};

pub use menu::{
    Answer as MenuAnswer, ContextMenuEvent, ContextMenuReply, ContextMenuRequest, MenuEntry,
};

#[cfg(feature = "cef")]
use std::fmt;
use std::path::PathBuf;
use thiserror::Error;

/// Pinned CEF build version supported by this crate.
pub const CEF_VERSION: &str = "156.0.26+g8ea0c73+chromium-156.0.8078.88";

/// SHA-256 of the pinned minimal CEF archive for macOS arm64.
pub const CEF_ARCHIVE_SHA256_MACOSARM64: &str =
    "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";
/// SHA-256 of the pinned minimal CEF archive for macOS x86-64.
pub const CEF_ARCHIVE_SHA256_MACOSX64: &str =
    "28b343526664cacb8d855891ce112c62437684b4d9cbdc55fb5a6d7e5eac18fb";

/// SHA-256 of the pinned CEF archive this build runs (arm64 or x86-64), the digest development
/// Conn and hosts exchange in their `HELLO`. It needs no CEF: a host launcher built
/// without the `cef` feature uses it as is.
pub const PINNED_CEF_ARCHIVE_SHA256: &str = if cfg!(target_arch = "x86_64") {
    CEF_ARCHIVE_SHA256_MACOSX64
} else {
    CEF_ARCHIVE_SHA256_MACOSARM64
};

/// Lifecycle state of the on-demand CEF runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebRuntimeState {
    NotInstalled,
    Downloading { progress_percent: u8 },
    Starting,
    Running,
    Failed(String),
}

/// Errors returned by [`WebRuntime`] and [`BrowserView`].
#[derive(Debug, Error)]
pub enum WebError {
    #[error("embedded web runtime is unsupported: {0}")]
    Unsupported(&'static str),
    #[error("CEF runtime is not installed")]
    NotInstalled,
    #[error("CEF runtime is not running")]
    NotRunning,
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("failed to download CEF runtime: {0}")]
    Download(String),
    #[error("CEF archive verification failed: {0}")]
    Integrity(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("CEF runtime error: {0}")]
    Runtime(String),
    /// A web panel's own browser profile could not be opened. Nothing falls back to another one.
    #[error("couldn't open the panel's browser profile: {0}")]
    Profile(String),
}

/// Window-relative rectangle in logical points (origin at top-left).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Snapshot of the latest BGRA frame rendered by CEF offscreen rendering.
#[derive(Clone, Debug)]
pub struct FrameSnapshot {
    /// Monotonically increasing frame counter (0 before the first paint).
    pub generation: u64,
    /// Pixel width of `bgra` (scaled by the display's device scale factor).
    pub width: u32,
    /// Pixel height of `bgra` (scaled by the display's device scale factor).
    pub height: u32,
    /// Premultiplied 32-bit BGRA pixels in row-major top-to-bottom order (`width * height * 4` bytes).
    pub bgra: Vec<u8>,
}

/// Keyboard and mouse modifier flags forwarded to CEF.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub command: bool,
    pub left_button: bool,
    pub middle_button: bool,
    pub right_button: bool,
    pub is_repeat: bool,
}

/// Mouse button forwarded to CEF.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MouseButton {
    #[default]
    Left,
    Middle,
    Right,
}

/// Kind of keyboard event forwarded to CEF.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum KeyEventKind {
    #[default]
    RawKeyDown,
    KeyDown,
    KeyUp,
    Char,
}

/// Keyboard event forwarded to CEF.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyEvent {
    pub kind: KeyEventKind,
    pub windows_key_code: i32,
    pub native_key_code: i32,
    pub character: u16,
    pub unmodified_character: u16,
    pub modifiers: Modifiers,
    pub is_system_key: bool,
}

/// Standard edit command dispatched directly to the focused frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EditCommand {
    Copy,
    Cut,
    Paste,
    SelectAll,
    Undo,
    Redo,
}

/// Why [`BrowserView::execute_edit_command`] could not run its command.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EditCommandError {
    /// The view is closed.
    #[error("the view is closed")]
    Closed,
    /// The view has neither a focused nor a main frame.
    #[error("the view has no frame to run the command in")]
    NoFrame,
}

/// Cursor kind requested by the rendered web page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorKind {
    #[default]
    Default,
    Pointer,
    Text,
    Crosshair,
    Move,
    Wait,
    NotAllowed,
    Grab,
    Grabbing,
    ResizeEW,
    ResizeNS,
    ResizeNESW,
    ResizeNWSE,
    ResizeCol,
    ResizeRow,
    VerticalText,
    ContextMenu,
    Alias,
    Copy,
}

/// Optional configuration passed to [`WebRuntime::start_with_options`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartOptions {
    /// Optional TCP port for Chromium's remote debugging (CDP) endpoint.
    pub remote_debugging_port: Option<u16>,
    /// Optional override for the Chromium user profile directory.
    pub profile_dir: Option<PathBuf>,
}

#[cfg(feature = "cef")]
/// Verified outcome of [`register_early_malloc_zone`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EarlyZoneStatus {
    /// Installed `DelegatingDefaultZoneForPartitionAlloc` and confirmed it at `malloc_zones[0]`.
    Registered,
    /// `DelegatingDefaultZoneForPartitionAlloc` was already present at `malloc_zones[0]`.
    AlreadyRegisteredAtSlotZero,
    /// Refused to mutate `malloc_zones[]` because the process already had multiple live threads.
    NotSingleThreaded,
    /// `malloc_zones[0]` was not `DelegatingDefaultZoneForPartitionAlloc` after registration, or
    /// a conflicting zone (`PartitionAlloc` or a non-slot-0 delegating zone) prevented safe
    /// slot-0 registration.
    SlotZeroMismatch,
    /// macOS `libmalloc` / Mach zone or thread inspection failed, or `DefaultMallocZone` was
    /// unusable.
    Failed,
    /// Early macOS malloc-zone registration does not apply on this platform.
    NotApplicable,
}

#[cfg(feature = "cef")]
impl EarlyZoneStatus {
    /// Returns `true` when `DelegatingDefaultZoneForPartitionAlloc` was verified specifically at
    /// `malloc_zones[0]`, making background `dlopen` of CEF safe.
    #[must_use]
    pub const fn is_verified_at_slot_zero(self) -> bool {
        matches!(self, Self::Registered | Self::AlreadyRegisteredAtSlotZero)
    }
}

#[cfg(feature = "cef")]
impl fmt::Display for EarlyZoneStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Registered => f.write_str("registered at malloc_zones[0]"),
            Self::AlreadyRegisteredAtSlotZero => {
                f.write_str("already registered at malloc_zones[0]")
            }
            Self::NotSingleThreaded => {
                f.write_str("refused: process was already multi-threaded at registration")
            }
            Self::SlotZeroMismatch => {
                f.write_str("malloc_zones[0] was not DelegatingDefaultZoneForPartitionAlloc")
            }
            Self::Failed => f.write_str("failed to inspect or register macOS malloc zones"),
            Self::NotApplicable => f.write_str("not applicable on this platform"),
        }
    }
}

#[cfg(feature = "cef")]
/// Registers Chromium's early delegating malloc zone (`DelegatingDefaultZoneForPartitionAlloc`)
/// at `malloc_zones[0]` on macOS (returns [`EarlyZoneStatus::NotApplicable`] on other platforms).
///
/// Call at the **very top of `main()`**, before spawning any threads (and before
/// [`maybe_run_subprocess`]), so that when CEF is later `dlopen`ed on a background thread while
/// Tokio/GPUI workers are actively allocating and freeing, CEF unregisters only the delegating
/// wrapper and never temporarily removes `DefaultMallocZone` from `malloc_zones[]`.
///
/// Verifies single-threaded entry (`task_threads == 1`) before mutating `malloc_zones[]` and
/// confirms `malloc_zones[0]->zone_name` after registration. Stores the verified outcome
/// atomically so [`WebRuntime::preload_framework`] can refuse racy background `dlopen` calls when
/// slot-0 registration was not verified.
///
/// Idempotent: guarded by `dispatch_once` (safe across repeated calls and `dx --hot-patch`).
pub fn register_early_malloc_zone() -> EarlyZoneStatus {
    #[cfg(target_os = "macos")]
    {
        mac::early_zone::register_early_malloc_zone()
    }
    #[cfg(not(target_os = "macos"))]
    {
        EarlyZoneStatus::NotApplicable
    }
}

#[cfg(feature = "cef")]
/// Returns the atomically recorded outcome of [`register_early_malloc_zone`], or `None` if it has
/// not been called yet in this process.
#[must_use]
pub fn early_malloc_zone_status() -> Option<EarlyZoneStatus> {
    #[cfg(target_os = "macos")]
    {
        mac::early_zone::status()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(EarlyZoneStatus::NotApplicable)
    }
}

#[cfg(feature = "cef")]
/// Intercepts CEF helper subprocess invocations (`--type=...`).
///
/// Must be called at the top of `main()` of any binary that hosts `conn-web`, right after
/// [`register_early_malloc_zone`]:
///
/// ```no_run
/// conn_web::register_early_malloc_zone();
/// if let Some(code) = conn_web::maybe_run_subprocess() {
///     std::process::exit(code);
/// }
/// // Normal application startup...
/// ```
#[must_use]
pub fn maybe_run_subprocess() -> Option<i32> {
    #[cfg(target_os = "macos")]
    {
        mac::helper::maybe_run_subprocess()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(feature = "cef")]
/// Entry point for the standalone `conn-cef-helper` / `conn-cef-renderer` helper binary.
///
/// Must be called from `main()` right after [`register_early_malloc_zone`]. Verifies the
/// executable role against `--type=<kind>`, validates official `Contents/Info.plist`
/// metadata and cached signed framework integrity/signatures, loads the external framework
/// directly, and runs `cef_execute_process`.
#[must_use]
pub fn run_standalone_helper() -> i32 {
    #[cfg(target_os = "macos")]
    {
        mac::helper::run_standalone_helper()
    }
    #[cfg(not(target_os = "macos"))]
    {
        1
    }
}

#[cfg(feature = "cef")]
/// Process-wide handle to the on-demand CEF runtime.
#[derive(Clone, Copy, Debug, Default)]
pub struct WebRuntime;

#[cfg(feature = "cef")]
static GLOBAL_RUNTIME: WebRuntime = WebRuntime;

#[cfg(feature = "cef")]
impl WebRuntime {
    /// Returns the process-wide [`WebRuntime`] singleton.
    #[must_use]
    pub fn global() -> &'static Self {
        &GLOBAL_RUNTIME
    }

    /// Creates a handle referencing the process-wide [`WebRuntime`] singleton.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Returns the current lifecycle state of the runtime.
    #[must_use]
    pub fn state(&self) -> WebRuntimeState {
        #[cfg(target_os = "macos")]
        {
            mac::host::state()
        }
        #[cfg(not(target_os = "macos"))]
        {
            WebRuntimeState::NotInstalled
        }
    }

    /// Why this process cannot show pages until it restarts, or until the other process that
    /// holds the browser profile quits: CEF failed to initialize (it cannot start twice in one
    /// process), or another Conn held the profile at the last start. `None` while pages can
    /// still work.
    #[must_use]
    pub fn unusable(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            mac::host::unusable()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Returns `true` if the pinned CEF framework is already installed on disk: a fast, offline
    /// check. [`WebRuntime::verify_installed`] decides whether it will start.
    #[must_use]
    pub fn is_installed(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            match official::resolve_current_runtime_mode() {
                Ok(official::RuntimeMode::Official(config)) => {
                    let Ok(layout) = official::OfficialCacheLayout::default_system() else {
                        return false;
                    };
                    official::is_official_slot_present(
                        &layout,
                        &config,
                        official::OfficialPolicy::PRODUCTION,
                    )
                }
                Ok(official::RuntimeMode::Dev) => {
                    let Some(archive) = archive::current_archive() else {
                        return false;
                    };
                    let Ok(root) = archive::Layout::default_root() else {
                        return false;
                    };
                    archive::is_installed(&archive::Layout::new(root), &archive.pin())
                }
                Err(_) => false,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Checks the installed CEF runtime exactly as [`WebRuntime::start`] does before it loads
    /// the framework: in an official build the cached slot's full integrity and signatures, in
    /// a development build the pinned install. Never downloads.
    ///
    /// A start right after this one succeeded reuses its result. Blocking.
    ///
    /// # Errors
    ///
    /// Returns [`WebError::NotInstalled`] when nothing is installed, [`WebError::Integrity`]
    /// when what is installed does not verify, or [`WebError::Unsupported`] on non-macOS
    /// targets.
    pub fn verify_installed(&self) -> Result<(), WebError> {
        #[cfg(target_os = "macos")]
        {
            mac::host::verify_installed()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(WebError::Unsupported(
                "enable the `cef` feature on macOS to use conn-web",
            ))
        }
    }

    /// Resolves the versioned CEF install directory.
    ///
    /// - Official signed builds use the user-private signed cache slot under
    ///   `~/Library/Application Support/conn-gpui/cef/official/<version>-macosarm64/<sha256>/`
    ///   with no environment variable overrides.
    /// - Development builds default to `~/Library/Application Support/conn-gpui/cef/<version>/`
    ///   and honor `CONN_GPUI_CEF_DIR`.
    ///
    /// # Errors
    ///
    /// Returns [`WebError::Unsupported`] on non-macOS targets, [`WebError::Integrity`] if
    /// official bundle metadata is missing or malformed, or [`WebError::Runtime`] if the
    /// user home directory cannot be resolved.
    pub fn install_dir(&self) -> Result<PathBuf, WebError> {
        #[cfg(target_os = "macos")]
        {
            match official::resolve_current_runtime_mode()? {
                official::RuntimeMode::Official(config) => {
                    let layout = official::OfficialCacheLayout::default_system()?;
                    Ok(layout.slot_dir(&config))
                }
                official::RuntimeMode::Dev => {
                    let root = archive::Layout::default_root()?;
                    Ok(archive::Layout::new(root).version_dir())
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(WebError::Unsupported(
                "enable the `cef` feature on macOS to use conn-web",
            ))
        }
    }

    /// Resolves the directory containing the extracted CEF/Chromium redistribution
    /// notices (`LICENSE.txt`, `CREDITS.html`, `README.txt`).
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`WebRuntime::install_dir`].
    pub fn notices_dir(&self) -> Result<PathBuf, WebError> {
        #[cfg(target_os = "macos")]
        {
            match official::resolve_current_runtime_mode()? {
                official::RuntimeMode::Official(config) => {
                    let layout = official::OfficialCacheLayout::default_system()?;
                    Ok(layout.notices_dir(&config))
                }
                official::RuntimeMode::Dev => {
                    let root = archive::Layout::default_root()?;
                    Ok(archive::Layout::new(root).version_dir().join("notices"))
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(WebError::Unsupported(
                "enable the `cef` feature on macOS to use conn-web",
            ))
        }
    }

    /// Ensures the pinned CEF runtime is downloaded, verified, and unpacked into
    /// [`WebRuntime::install_dir`].
    ///
    /// Blocking; invoke on a background thread when calling from a UI thread.
    ///
    /// # Errors
    ///
    /// Returns [`WebError::Unsupported`] on non-macOS targets, or download,
    /// integrity, signature, or I/O errors if fetching or verifying fails.
    pub fn ensure_installed(&self, progress: impl Fn(u8)) -> Result<(), WebError> {
        #[cfg(target_os = "macos")]
        {
            let mode = match official::resolve_current_runtime_mode() {
                Ok(mode) => mode,
                Err(err) => {
                    mac::host::set_state(WebRuntimeState::Failed(err.to_string()));
                    return Err(err);
                }
            };

            let result = match mode {
                official::RuntimeMode::Official(config) => {
                    let layout = official::OfficialCacheLayout::default_system()?;
                    let installed = download::install_official(
                        &config,
                        &layout,
                        &official::MacCodesignVerifier,
                        &mut |pct| {
                            mac::host::set_state(WebRuntimeState::Downloading {
                                progress_percent: pct,
                            });
                            progress(pct);
                        },
                    );
                    if installed.is_ok() {
                        mac::host::record_official_slot_verified(&layout, &config);
                    }
                    installed
                }
                official::RuntimeMode::Dev => {
                    let archive = archive::current_archive().ok_or(WebError::Unsupported(
                        "no pinned CEF archive for this architecture",
                    ))?;
                    let layout = archive::Layout::new(archive::Layout::default_root()?);
                    if archive::is_installed(&layout, &archive.pin()) {
                        progress(100);
                        return Ok(());
                    }
                    download::install(archive, &layout, &mut |pct| {
                        mac::host::set_state(WebRuntimeState::Downloading {
                            progress_percent: pct,
                        });
                        progress(pct);
                    })
                }
            };
            match result {
                Ok(()) => {
                    if matches!(mac::host::state(), WebRuntimeState::Downloading { .. }) {
                        mac::host::set_state(WebRuntimeState::NotInstalled);
                    }
                    Ok(())
                }
                Err(err) => {
                    mac::host::set_state(WebRuntimeState::Failed(err.to_string()));
                    Err(err)
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = progress;
            Err(WebError::Unsupported(
                "enable the `cef` feature on macOS to install CEF",
            ))
        }
    }

    /// Loads the CEF framework via `dlopen` and initializes CEF on the main thread
    /// with default [`StartOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`WebError::NotInstalled`] if CEF is not installed yet,
    /// [`WebError::Unsupported`] without the `cef` feature on macOS, or
    /// [`WebError::Runtime`] if called off the macOS main thread, if early
    /// malloc-zone registration was not verified at `malloc_zones[0]`, or if
    /// framework loading or initialization fails.
    pub fn start(&self) -> Result<(), WebError> {
        self.start_with_options(StartOptions::default())
    }

    /// Loads the CEF framework via `dlopen` and initializes CEF with explicit
    /// [`StartOptions`] (including optional CDP `remote_debugging_port`).
    ///
    /// # Errors
    ///
    /// Returns [`WebError::NotInstalled`] if CEF is not installed yet,
    /// [`WebError::Unsupported`] without the `cef` feature on macOS, or
    /// [`WebError::Runtime`] if called off the macOS main thread, if early
    /// malloc-zone registration was not verified at `malloc_zones[0]`, or if
    /// framework loading or initialization fails.
    pub fn start_with_options(&self, options: StartOptions) -> Result<(), WebError> {
        #[cfg(target_os = "macos")]
        {
            mac::host::start(options)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = options;
            Err(WebError::Unsupported(
                "enable the `cef` feature on macOS to start CEF",
            ))
        }
    }

    /// Gets everything ready that [`WebRuntime::start`] needs and that can happen off the main
    /// thread: the helper apps are built and signed, which takes seconds after a new build. Does
    /// nothing, and returns [`WebError::NotInstalled`], until CEF has been downloaded.
    ///
    /// # Errors
    /// Returns [`WebError::NotInstalled`] before the download, or [`WebError::Runtime`] when the
    /// helpers cannot be built.
    pub fn prepare(&self) -> Result<(), WebError> {
        #[cfg(target_os = "macos")]
        {
            mac::host::prepare()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(WebError::Unsupported(
                "CEF is not supported on this platform",
            ))
        }
    }

    /// Maps the CEF framework into the process ahead of [`WebRuntime::start`], so the main
    /// thread does not wait for the load. Safe on any thread, and repeatable, **only after**
    /// [`register_early_malloc_zone`] has verified `DelegatingDefaultZoneForPartitionAlloc` at
    /// `malloc_zones[0]`.
    ///
    /// # Errors
    /// Returns [`WebError::NotInstalled`] before the download, or [`WebError::Runtime`] when
    /// early malloc-zone registration was not verified at slot 0 or the framework cannot be
    /// loaded.
    pub fn preload_framework(&self) -> Result<(), WebError> {
        #[cfg(target_os = "macos")]
        {
            mac::host::preload_framework()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(WebError::Unsupported(
                "CEF is not supported on this platform",
            ))
        }
    }

    /// Starts opening `profile` if needed and says whether views can be made in it yet. The
    /// shared profile is always ready; Chromium loads a web panel's profile from disk
    /// asynchronously, so ask again shortly while it answers [`ProfileStatus::Opening`]. Call on
    /// the main thread while the runtime is running.
    ///
    /// # Errors
    ///
    /// Returns [`WebError::Profile`] when the panel's profile cannot be opened, and
    /// [`WebError::NotRunning`] before Chromium runs.
    pub fn open_profile(&self, profile: &BrowserProfile) -> Result<ProfileStatus, WebError> {
        #[cfg(target_os = "macos")]
        {
            if mac::host::state() != WebRuntimeState::Running {
                return Err(WebError::NotRunning);
            }
            mac::profile::open(profile)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = profile;
            Err(WebError::Unsupported(
                "CEF is not supported on this platform",
            ))
        }
    }

    /// Forgets an [`BrowserProfile::Ephemeral`] profile once its views are closed: Chromium
    /// frees its memory-only cookies, storage and cache with the last view, and a later profile
    /// of the same id starts empty. Other profiles are left alone. Call on the main thread.
    pub fn close_profile(&self, profile: &BrowserProfile) {
        #[cfg(target_os = "macos")]
        {
            mac::profile::close(profile);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = profile;
        }
    }

    /// Closes Chromium for good: exits its message loop, then shuts CEF down, which writes every
    /// profile's cookies and storage to disk. Close every view first. CEF cannot start again in
    /// this process. Returns `false` when Chromium is not running.
    pub fn shutdown(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            mac::host::shutdown()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Whether [`WebRuntime::shutdown`] has finished.
    #[must_use]
    pub fn is_shut_down(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            mac::host::is_shut_down()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Starts CEF for the persistent CEF host: like [`WebRuntime::start_with_options`], but
    /// `cef_initialize` runs before this returns, in a process that runs no AppKit run loop, with
    /// an external message pump the caller drives with [`WebRuntime::pump`] on the main thread.
    /// The runtime reaches [`WebRuntimeState::Running`] during a later pump.
    ///
    /// # Errors
    ///
    /// As [`WebRuntime::start_with_options`].
    pub fn start_pumped(&self, options: StartOptions) -> Result<(), WebError> {
        #[cfg(target_os = "macos")]
        {
            mac::host::start_pumped(options)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = options;
            Err(WebError::Unsupported(
                "CEF is not supported on this platform",
            ))
        }
    }

    /// Runs one pass of Chromium's message loop after [`WebRuntime::start_pumped`]. Main thread
    /// only; does nothing before the start or after [`WebRuntime::shutdown_pumped`].
    pub fn pump(&self) {
        #[cfg(target_os = "macos")]
        mac::host::pump();
    }

    /// Offscreen browsers in this process awaiting CEF's `on_before_close`, including those
    /// whose views have already been dropped. Check between pumps on the main thread.
    #[must_use]
    pub fn live_browser_count(&self) -> usize {
        #[cfg(target_os = "macos")]
        {
            mac::view::live_browser_count()
        }
        #[cfg(not(target_os = "macos"))]
        {
            0
        }
    }

    /// Shuts down CEF started with [`WebRuntime::start_pumped`]. Close every view and pump until
    /// they are gone first. CEF cannot start again in this process. Right after `cef::shutdown()`
    /// (and also when a start failed once it had taken the profile) this releases the browser
    /// profile's lock, so the profile is free for another process when this returns. Idempotent.
    pub fn shutdown_pumped(&self) {
        #[cfg(target_os = "macos")]
        mac::host::shutdown_pumped();
    }

    /// Makes the next [`WebRuntime::shutdown_pumped`] take at least `duration`, by keeping one of
    /// Chromium's shutdown-blocking threads busy that long: a test's stand-in for a busy machine.
    /// `false` when Chromium does not run.
    #[must_use]
    pub fn hold_shutdown(&self, duration: std::time::Duration) -> bool {
        #[cfg(target_os = "macos")]
        {
            mac::host::hold_shutdown(duration)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = duration;
            false
        }
    }

    /// Whether this process holds its browser profile's lock (from a start until
    /// [`WebRuntime::shutdown_pumped`] or the end of an in-process shutdown).
    #[must_use]
    pub fn holds_profile_lock(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            mac::host::holds_profile_lock()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Releases the panel profiles' request contexts and asks Chromium's nested message loop to
    /// exit, if running.
    pub fn quit(&self) {
        #[cfg(target_os = "macos")]
        {
            mac::host::quit();
        }
    }
}

/// A response that may carry the Laravel Toolbar's data (`x-toolbar`, `x-toolbar-summary`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolbarResponse {
    /// The main frame's document; otherwise a fetch or XHR.
    pub document: bool,
    pub method: String,
    pub url: String,
    pub full: Option<String>,
    pub summary: Option<String>,
}

#[cfg(feature = "cef")]
/// A cloneable, thread-safe handle on one view's automation channel: its in-process DevTools
/// Protocol connection, and the JavaScript dialogs and file pickers held for an agent.
///
/// Every method is safe to call from any thread; answers reach CEF on its UI thread.
#[derive(Clone)]
pub struct PageControl {
    #[cfg(target_os = "macos")]
    inner: mac::view::MacPageControl,
}

#[cfg(feature = "cef")]
impl fmt::Debug for PageControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageControl").finish_non_exhaustive()
    }
}

#[cfg(feature = "cef")]
impl PageControl {
    /// The view's CDP channel.
    #[must_use]
    pub fn cdp(&self) -> CdpHandle {
        #[cfg(target_os = "macos")]
        {
            self.inner.cdp()
        }
        #[cfg(not(target_os = "macos"))]
        {
            unreachable!("a PageControl exists only on macOS")
        }
    }

    /// Controls whether JavaScript dialogs (`alert`, `confirm`, `prompt`, `beforeunload`) are
    /// held for an agent instead of shown.
    pub fn set_intercept_dialogs(&self, intercept: bool) {
        #[cfg(target_os = "macos")]
        self.inner.set_intercept_dialogs(intercept);
        #[cfg(not(target_os = "macos"))]
        let _ = intercept;
    }

    /// The held JavaScript dialog, if any.
    #[must_use]
    pub fn pending_js_dialog(&self) -> Option<JsDialogInfo> {
        #[cfg(target_os = "macos")]
        {
            self.inner.pending_js_dialog()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Answers the held JavaScript dialog. Returns `true` if one was pending.
    pub fn handle_js_dialog(&self, accept: bool, prompt_text: Option<&str>) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.handle_js_dialog(accept, prompt_text)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (accept, prompt_text);
            false
        }
    }

    /// Controls whether file pickers (`<input type="file">`) are held for an agent.
    pub fn set_intercept_file_dialogs(&self, intercept: bool) {
        #[cfg(target_os = "macos")]
        self.inner.set_intercept_file_dialogs(intercept);
        #[cfg(not(target_os = "macos"))]
        let _ = intercept;
    }

    /// The held file picker, if any.
    #[must_use]
    pub fn pending_file_chooser(&self) -> Option<FileChooserInfo> {
        #[cfg(target_os = "macos")]
        {
            self.inner.pending_file_chooser()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Answers the held file picker (`paths` empty cancels it). Returns `true` if one was
    /// pending.
    pub fn resolve_file_chooser(&self, paths: &[String]) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.resolve_file_chooser(paths)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = paths;
            false
        }
    }

    /// Calls `callback` when a JavaScript dialog or file picker opens or closes. Replaces the
    /// previous callback.
    pub fn on_dialog_change(&self, callback: impl Fn() + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_dialog_change(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }
}

/// What hiding a [`BrowserView`] does to its page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HiddenMode {
    /// An ordinary background tab: Chromium is told the page is hidden, so it stops painting
    /// and throttles the page's timers to about once a second. Audio is muted.
    #[default]
    Suspend,
    /// An open web panel that is out of sight: the page stays visible to Chromium, so its
    /// timers, event streams and script calls run as when shown. Paints are dropped and drawn
    /// at the lowest rate, audio is muted and the page loses keyboard focus.
    KeepRunning,
}

#[cfg(feature = "cef")]
/// Handle to an offscreen-rendered embedded Chromium view.
#[derive(Debug)]
pub struct BrowserView {
    #[cfg(target_os = "macos")]
    inner: mac::view::MacBrowserView,
    #[cfg(not(target_os = "macos"))]
    _private: (),
}

#[cfg(feature = "cef")]
impl BrowserView {
    /// Creates a new offscreen-rendered Chromium view sized to `bounds` at `scale`, with its page
    /// in `profile`.
    ///
    /// Must be called on the main thread after [`WebRuntime::state`] reaches
    /// [`WebRuntimeState::Running`].
    ///
    /// # Errors
    ///
    /// Returns [`WebError::Unsupported`] without the `cef` feature on macOS,
    /// [`WebError::NotRunning`] if the runtime is not running, [`WebError::Profile`] if a
    /// panel's profile cannot be opened or is not open yet (see [`WebRuntime::open_profile`]; no
    /// view is made, in any profile), or
    /// [`WebError::Runtime`] if CEF fails to create the browser.
    pub fn create(
        bounds: Rect,
        scale: f32,
        url: &str,
        profile: &BrowserProfile,
    ) -> Result<Self, WebError> {
        Self::create_with_policy(bounds, scale, url, profile, None)
    }

    /// [`Self::create`], with the page held to `policy` from its first request: Chromium asks it
    /// about every navigation, redirect, subresource, fetch/XHR and WebSocket handshake of the
    /// page (and of its service and shared workers, in a panel profile) and cancels each one it
    /// refuses before it leaves. Only web panels pass a policy; `None` is an ordinary view.
    ///
    /// # Errors
    ///
    /// As [`Self::create`].
    pub fn create_with_policy(
        bounds: Rect,
        scale: f32,
        url: &str,
        profile: &BrowserProfile,
        policy: Option<std::sync::Arc<dyn RequestPolicy>>,
    ) -> Result<Self, WebError> {
        #[cfg(target_os = "macos")]
        {
            let inner = mac::view::MacBrowserView::create(bounds, scale, url, profile, policy)?;
            Ok(Self { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (bounds, scale, url, profile, policy);
            Err(WebError::Unsupported(
                "enable the `cef` feature on macOS to create a BrowserView",
            ))
        }
    }

    /// A page of the persistent CEF host ([`host_page`]): [`Self::create_with_policy`], plus the
    /// renderer binding of `host_page`. Its renderer claims document-start scripts from the arm
    /// file at `arm` (absolute), and its renderer messages, renderer crash and console messages
    /// reach `signals` on CEF's UI thread.
    ///
    /// # Errors
    ///
    /// As [`Self::create`].
    pub fn create_hosted(
        bounds: Rect,
        scale: f32,
        url: &str,
        profile: &BrowserProfile,
        policy: Option<std::sync::Arc<dyn RequestPolicy>>,
        arm: &std::path::Path,
        signals: host_page::HostSignalSink,
    ) -> Result<Self, WebError> {
        #[cfg(target_os = "macos")]
        {
            let inner = mac::view::MacBrowserView::create_hosted(
                bounds, scale, url, profile, policy, arm, signals,
            )?;
            Ok(Self { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (bounds, scale, url, profile, policy, arm, signals);
            Err(WebError::Unsupported(
                "CEF is not supported on this platform",
            ))
        }
    }

    /// A host page's DevTools companion ([`devtools`]): an offscreen view on the bundled DevTools
    /// frontend, linked to `inspected`'s in-process DevTools session by the returned bridge. It
    /// never opens a native window or a debugging port. Its dialogs, pickers, menus and console
    /// reach `signals` like a host page's. Call on the main (CEF UI) thread.
    ///
    /// # Errors
    ///
    /// As [`Self::create`], or [`WebError::NotRunning`] when `inspected` is closed.
    pub fn create_devtools_frontend(
        bounds: Rect,
        scale: f32,
        profile: &BrowserProfile,
        inspected: &Self,
        signals: host_page::HostSignalSink,
    ) -> Result<(Self, devtools::DevToolsBridge), WebError> {
        #[cfg(target_os = "macos")]
        {
            let (inner, bridge) = mac::view::MacBrowserView::create_devtools_frontend(
                bounds,
                scale,
                profile,
                &inspected.inner,
                signals,
            )?;
            Ok((Self { inner }, bridge))
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (bounds, scale, profile, inspected, signals);
            Err(WebError::Unsupported(
                "CEF is not supported on this platform",
            ))
        }
    }

    /// Answers a host page's right-click menu ([`host_page::HostSignal::ContextMenu`]) exactly
    /// once: `Some(command)` runs it, `None` cancels. Returns `false`, doing nothing, when `id`
    /// is unknown, already answered, or dismissed by CEF.
    pub fn answer_host_menu(&self, id: u64, command: Option<i32>) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.answer_host_menu(id, command)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (id, command);
            false
        }
    }

    /// Sends a host page's renderer one [`host_page::BrowserMessage`] through the current main
    /// frame. Call on the main (CEF UI) thread. Returns `false` when it could not be sent.
    #[must_use]
    pub fn send_host_message(&self, message: &host_page::BrowserMessage) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.send_host_message(message)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = message;
            false
        }
    }

    /// Answers a host page's dialog ([`host_page::HostSignal::Dialog`]) exactly once. Returns
    /// `false`, doing nothing, when `id` is unknown, already answered, or dismissed by CEF
    /// ([`host_page::HostSignal::DialogsReset`]).
    pub fn answer_host_dialog(&self, id: u64, accept: bool, text: Option<&str>) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.answer_host_dialog(id, accept, text)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (id, accept, text);
            false
        }
    }

    /// Answers a host page's picker or download ([`host_page::HostSignal::Picker`]) exactly
    /// once; empty `paths` cancels it. A download continues to `paths[0]` with no Save panel; a
    /// cancelled one is dropped without writing anything. Returns `false`, doing nothing, when
    /// `id` is unknown or already answered.
    pub fn answer_host_picker(&self, id: u64, paths: &[String]) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.answer_host_picker(id, paths)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (id, paths);
            false
        }
    }

    /// The network policy the view was made with, if any ([`Self::create_with_policy`]).
    #[must_use]
    pub fn request_policy(&self) -> Option<std::sync::Arc<dyn RequestPolicy>> {
        #[cfg(target_os = "macos")]
        {
            self.inner.request_policy()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Updates the offscreen viewport size in logical points and device scale factor.
    pub fn set_size(&self, width: f32, height: f32, scale: f32) {
        #[cfg(target_os = "macos")]
        self.inner.set_size(width, height, scale);
        #[cfg(not(target_os = "macos"))]
        let _ = (width, height, scale);
    }

    /// Navigates the main frame to `url`.
    pub fn load_url(&self, url: &str) {
        #[cfg(target_os = "macos")]
        self.inner.load_url(url);
        #[cfg(not(target_os = "macos"))]
        let _ = url;
    }

    /// Navigates back in session history, if possible.
    pub fn go_back(&self) {
        #[cfg(target_os = "macos")]
        self.inner.go_back();
    }

    /// Navigates forward in session history, if possible.
    pub fn go_forward(&self) {
        #[cfg(target_os = "macos")]
        self.inner.go_forward();
    }

    /// Reloads the current page.
    pub fn reload(&self) {
        #[cfg(target_os = "macos")]
        self.inner.reload();
    }

    /// Returns the current main-frame URL.
    #[must_use]
    pub fn url(&self) -> String {
        #[cfg(target_os = "macos")]
        {
            self.inner.url()
        }
        #[cfg(not(target_os = "macos"))]
        {
            String::new()
        }
    }

    /// Returns the current document title.
    #[must_use]
    pub fn title(&self) -> String {
        #[cfg(target_os = "macos")]
        {
            self.inner.title()
        }
        #[cfg(not(target_os = "macos"))]
        {
            String::new()
        }
    }

    /// Returns `true` if the browser can navigate back.
    #[must_use]
    pub fn can_go_back(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.can_go_back()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Returns `true` if the browser can navigate forward.
    #[must_use]
    pub fn can_go_forward(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.can_go_forward()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Returns `true` while the browser is loading.
    #[must_use]
    pub fn is_loading(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.is_loading()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Returns the number of completed main-frame loads.
    #[must_use]
    pub fn load_count(&self) -> u32 {
        #[cfg(target_os = "macos")]
        {
            self.inner.load_count()
        }
        #[cfg(not(target_os = "macos"))]
        {
            0
        }
    }

    /// Returns the monotonically increasing frame generation (0 before the first paint).
    #[must_use]
    pub fn frame_generation(&self) -> u64 {
        #[cfg(target_os = "macos")]
        {
            self.inner.frame_generation()
        }
        #[cfg(not(target_os = "macos"))]
        {
            0
        }
    }

    /// Returns a copy of the latest BGRA frame if its generation is strictly greater than `last_generation`.
    #[must_use]
    pub fn frame_if_newer(&self, last_generation: u64) -> Option<FrameSnapshot> {
        #[cfg(target_os = "macos")]
        {
            self.inner.frame_if_newer(last_generation)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = last_generation;
            None
        }
    }

    /// Moves the latest BGRA frame out, without a copy, if its generation is strictly greater
    /// than `last_generation`. Use it for the frame a host is about to draw.
    ///
    /// The view keeps no copy: until CEF paints again, [`Self::frame_if_newer`] and
    /// [`Self::latest_frame`] return `None`, so a host that takes frames serves captures from
    /// the frame it drew.
    #[must_use]
    pub fn take_frame_if_newer(&self, last_generation: u64) -> Option<FrameSnapshot> {
        #[cfg(target_os = "macos")]
        {
            self.inner.take_frame_if_newer(last_generation)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = last_generation;
            None
        }
    }

    /// Counts changes to the page's title, address, loading and history state and load error.
    /// The frame callback ([`Self::on_frame`]) also fires for these; a host compares this
    /// number to tell them from a new frame.
    #[must_use]
    pub fn page_state_generation(&self) -> u64 {
        #[cfg(target_os = "macos")]
        {
            self.inner.page_state_generation()
        }
        #[cfg(not(target_os = "macos"))]
        {
            0
        }
    }

    /// Sets the most frames per second CEF paints; see [`frame_rate_for_refresh_interval`].
    pub fn set_frame_rate(&self, frames_per_second: i32) {
        #[cfg(target_os = "macos")]
        self.inner.set_frame_rate(frames_per_second);
        #[cfg(not(target_os = "macos"))]
        let _ = frames_per_second;
    }

    /// Returns the cursor style currently requested by the page.
    #[must_use]
    pub fn cursor(&self) -> CursorKind {
        #[cfg(target_os = "macos")]
        {
            self.inner.cursor()
        }
        #[cfg(not(target_os = "macos"))]
        {
            CursorKind::Default
        }
    }

    /// Registers a callback invoked when a new frame paints or browser UI state changes.
    pub fn on_frame(&self, callback: impl Fn() + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_frame(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Registers a callback invoked when the main frame starts a new document, before the page's
    /// own scripts run, receiving its URL.
    pub fn on_load_start(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_load_start(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Registers a callback invoked whenever the main frame's address changes, with the new URL:
    /// on a load, and on a same-document change such as `history.pushState` or a hash change,
    /// which [`Self::on_load_end`] never sees.
    pub fn on_address_change(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_address_change(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Registers a callback invoked when the main frame starts a new document, with its URL. A
    /// script it returns runs in that document's main world at once, in the same callback, so it
    /// is ahead of the page's own scripts as far as the browser process can make it. Runs on a
    /// CEF thread.
    pub fn on_document_start(
        &self,
        callback: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) {
        #[cfg(target_os = "macos")]
        self.inner.on_document_start(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Registers a callback for each document and fetch/XHR response (any thread), with the
    /// Laravel Toolbar headers it carries. Pages with a Content-Security-Policy get no inline
    /// toolbar data, so the host reads the headers instead.
    pub fn on_toolbar_response(&self, callback: impl Fn(ToolbarResponse) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_toolbar_response(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Registers a callback invoked whenever the main frame finishes loading,
    /// receiving `(url, http_status_code)`.
    pub fn on_load_end(&self, callback: impl Fn(&str, i32) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_load_end(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Registers a callback invoked when any frame's navigation fails, before or after it
    /// commits, with Chromium's error and whether it was the main frame. Cancelled or replaced
    /// navigations (`ERR_ABORTED`) are reported too; [`PageLoadState`] ignores them and
    /// sub-frames. Runs on a CEF thread.
    pub fn on_load_error(&self, callback: impl Fn(&LoadError, bool) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_load_error(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Why the last main-frame load failed, until the next load starts. A navigation that was
    /// only replaced (`ERR_ABORTED`) is not reported.
    #[must_use]
    pub fn load_error(&self) -> Option<LoadError> {
        #[cfg(target_os = "macos")]
        {
            self.inner.load_error()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Registers the host's right-click menu. The view is windowless, so Chromium draws no menu
    /// of its own: it sends [`ContextMenuEvent::Open`] with the finished rows and waits for the
    /// request's reply. Without a callback, right-clicking shows nothing. The callback runs on
    /// the main thread.
    pub fn on_context_menu(&self, callback: impl Fn(ContextMenuEvent) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_context_menu(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Holds the main frame to `origin` (`scheme://host[:port]`): every main-frame navigation
    /// and redirect off it is cancelled before it commits, and a user's click on such a link
    /// goes to [`Self::on_open_tab`] instead. Subframes and subresources are not affected (a
    /// view's [`RequestPolicy`] holds those). `None` lifts the hold.
    pub fn set_navigation_origin(&self, origin: Option<String>) {
        #[cfg(target_os = "macos")]
        self.inner.set_navigation_origin(origin);
        #[cfg(not(target_os = "macos"))]
        let _ = origin;
    }

    /// Registers the host's handler for links the page opens in a new tab (`target=_blank`,
    /// Cmd-click, middle click). Without one they do nothing. The callback runs on the main
    /// thread.
    pub fn on_open_tab(&self, callback: impl Fn(NewTabRequest) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_open_tab(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Opens Chrome DevTools in a separate top-level window (a window that is already open is
    /// brought forward). With `inspect_at` (view coordinates in logical points), DevTools
    /// opens with the element at that point selected.
    pub fn show_dev_tools(&self, inspect_at: Option<(i32, i32)>) {
        #[cfg(target_os = "macos")]
        self.inner.show_dev_tools(inspect_at);
        #[cfg(not(target_os = "macos"))]
        let _ = inspect_at;
    }

    /// Closes the DevTools window, if open.
    pub fn close_dev_tools(&self) {
        #[cfg(target_os = "macos")]
        self.inner.close_dev_tools();
    }

    /// Returns `true` while a DevTools window is open for this view.
    #[must_use]
    pub fn has_dev_tools(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.has_dev_tools()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Registers a callback for the page's own icon: the committed address of the document that
    /// declared it, then the icon as PNG bytes (at most 64 KiB). It runs after each navigation that declares an icon, and never for a page
    /// without one. The browser fetched and decoded the icon, so the bytes are a plain PNG.
    pub fn on_favicon(&self, callback: impl Fn(&str, Vec<u8>) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_favicon(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Registers a callback invoked when a new main-frame document commits, with its generation
    /// and URL. The generation rises by one per commit, a reload of the same URL included, and
    /// never for a request that has not committed (or never does) or a same-document change
    /// (`history.pushState`, a hash change). It runs in the same callback as
    /// [`Self::on_load_start`], before that document's scripts run.
    pub fn on_document_commit(&self, callback: impl Fn(u64, &str) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_document_commit(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// [`Self::on_address_change`] naming the document committed when the address was shown: the
    /// generation [`Self::on_document_commit`] reported last. A same-document change
    /// (`history.pushState`, a hash change) carries its own document's generation; a cross-document
    /// load shows its URL before it commits, so it carries the previous document's generation.
    pub fn on_document_address_change(&self, callback: impl Fn(u64, &str) + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_document_address_change(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// [`Self::on_favicon`] naming the document that declared the icon: the generation and URL
    /// [`Self::on_document_commit`] reported for it. The icon is reported only while that document
    /// is still the committed one.
    pub fn on_document_favicon(
        &self,
        callback: impl Fn(u64, &str, Vec<u8>) + Send + Sync + 'static,
    ) {
        #[cfg(target_os = "macos")]
        self.inner.on_document_favicon(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Registers a callback invoked for the detector bridge's console messages. Returning `true`
    /// consumes a message so it stays out of Chromium's log; any message it does not consume
    /// (returns `false`) is left alone, and DevTools' Console shows every message either way.
    pub fn on_console_message(&self, callback: impl Fn(&str) -> bool + Send + Sync + 'static) {
        #[cfg(target_os = "macos")]
        self.inner.on_console_message(callback);
        #[cfg(not(target_os = "macos"))]
        let _ = callback;
    }

    /// Evaluates JavaScript in the main frame's V8 context.
    pub fn execute_javascript(&self, code: &str) {
        #[cfg(target_os = "macos")]
        self.inner.execute_javascript(code);
        #[cfg(not(target_os = "macos"))]
        let _ = code;
    }

    /// Returns a copy of the latest rendered BGRA frame, if at least one frame has painted.
    #[must_use]
    pub fn latest_frame(&self) -> Option<FrameSnapshot> {
        self.frame_if_newer(0)
    }

    /// Hides or shows the view. A hidden view paints nothing and is muted; what else stops
    /// follows its [`HiddenMode`].
    pub fn set_hidden(&self, hidden: bool) {
        #[cfg(target_os = "macos")]
        self.inner.set_hidden(hidden);
        #[cfg(not(target_os = "macos"))]
        let _ = hidden;
    }

    /// Sets what hiding does to the page; [`HiddenMode::Suspend`] until set. A hidden view
    /// takes the new mode at once.
    pub fn set_hidden_mode(&self, mode: HiddenMode) {
        #[cfg(target_os = "macos")]
        self.inner.set_hidden_mode(mode);
        #[cfg(not(target_os = "macos"))]
        let _ = mode;
    }

    /// What hiding does to the page.
    #[must_use]
    pub fn hidden_mode(&self) -> HiddenMode {
        #[cfg(target_os = "macos")]
        {
            self.inner.hidden_mode()
        }
        #[cfg(not(target_os = "macos"))]
        {
            HiddenMode::Suspend
        }
    }

    /// The most frames per second Chromium paints the view at right now: the view's own rate,
    /// or the lowest while it is hidden with [`HiddenMode::KeepRunning`]. 0 once closed.
    #[must_use]
    pub fn windowless_frame_rate(&self) -> i32 {
        #[cfg(target_os = "macos")]
        {
            self.inner.windowless_frame_rate()
        }
        #[cfg(not(target_os = "macos"))]
        {
            0
        }
    }

    /// Whether Chromium has the page's audio muted.
    #[must_use]
    pub fn is_audio_muted(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.is_audio_muted()
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }

    /// Returns `true` if the view is currently hidden.
    #[must_use]
    pub fn is_hidden(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.is_hidden()
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }

    /// Updates CEF's logical focus state.
    pub fn set_focus(&self, focused: bool) {
        #[cfg(target_os = "macos")]
        self.inner.set_focus(focused);
        #[cfg(not(target_os = "macos"))]
        let _ = focused;
    }

    /// Forwards a pointer move (or leave) event in logical viewport points.
    pub fn send_mouse_move(&self, x: i32, y: i32, modifiers: Modifiers, mouse_leave: bool) {
        #[cfg(target_os = "macos")]
        self.inner.send_mouse_move(x, y, modifiers, mouse_leave);
        #[cfg(not(target_os = "macos"))]
        let _ = (x, y, modifiers, mouse_leave);
    }

    /// Forwards a mouse button press in logical viewport points.
    pub fn send_mouse_down(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        click_count: i32,
        modifiers: Modifiers,
    ) {
        #[cfg(target_os = "macos")]
        self.inner
            .send_mouse_down(x, y, button, click_count, modifiers);
        #[cfg(not(target_os = "macos"))]
        let _ = (x, y, button, click_count, modifiers);
    }

    /// Forwards a mouse button release in logical viewport points.
    pub fn send_mouse_up(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        click_count: i32,
        modifiers: Modifiers,
    ) {
        #[cfg(target_os = "macos")]
        self.inner
            .send_mouse_up(x, y, button, click_count, modifiers);
        #[cfg(not(target_os = "macos"))]
        let _ = (x, y, button, click_count, modifiers);
    }

    /// Forwards a mouse wheel / trackpad scroll event in logical viewport points.
    pub fn send_mouse_wheel(
        &self,
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
        modifiers: Modifiers,
    ) {
        #[cfg(target_os = "macos")]
        self.inner
            .send_mouse_wheel(x, y, delta_x, delta_y, modifiers);
        #[cfg(not(target_os = "macos"))]
        let _ = (x, y, delta_x, delta_y, modifiers);
    }

    /// Forwards precise pixel deltas from a trackpad or Magic Mouse, in logical viewport points.
    /// Chromium applies them as they come instead of animating each one as a wheel tick.
    pub fn send_precise_mouse_wheel(
        &self,
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
        modifiers: Modifiers,
    ) {
        #[cfg(target_os = "macos")]
        self.inner
            .send_precise_mouse_wheel(x, y, delta_x, delta_y, modifiers);
        #[cfg(not(target_os = "macos"))]
        let _ = (x, y, delta_x, delta_y, modifiers);
    }

    /// Forwards a keyboard event to CEF.
    pub fn send_key_event(&self, event: KeyEvent) {
        #[cfg(target_os = "macos")]
        self.inner.send_key_event(event);
        #[cfg(not(target_os = "macos"))]
        let _ = event;
    }

    /// Dispatches one CDP command directly on CEF's UI thread without tracking a reply.
    ///
    /// Returns `true` when CEF accepted the message (for example, `Input.dispatchKeyEvent`
    /// carrying macOS Blink editing commands). Callers can fall back to [`Self::send_key_event`]
    /// when this returns `false`.
    #[must_use]
    pub fn send_cdp_fire_and_forget(&self, method: &str, params: serde_json::Value) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.send_cdp_fire_and_forget(method, params)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (method, params);
            false
        }
    }

    /// Executes a standard edit command on the focused frame (or the main frame) and returns
    /// that frame's identifier.
    ///
    /// # Errors
    ///
    /// [`EditCommandError`] when the view is closed or has no frame to run it in.
    pub fn execute_edit_command(&self, command: EditCommand) -> Result<String, EditCommandError> {
        #[cfg(target_os = "macos")]
        {
            self.inner.execute_edit_command(command)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = command;
            Err(EditCommandError::Closed)
        }
    }

    /// The identifiers of the frames input to the view reaches: the focused frame (a focused
    /// cross-process iframe included) and the main frame. Call on the main (CEF UI) thread.
    #[must_use]
    pub fn input_target_frames(&self) -> Vec<String> {
        #[cfg(target_os = "macos")]
        {
            self.inner.input_target_frames()
        }
        #[cfg(not(target_os = "macos"))]
        {
            Vec::new()
        }
    }

    /// Whether the frame `identifier` is still attached. Call on the main (CEF UI) thread.
    #[must_use]
    pub fn frame_attached(&self, identifier: &str) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.frame_attached(identifier)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = identifier;
            false
        }
    }

    /// Sends frame `identifier`'s renderer an input fence, answered in that renderer's order
    /// with [`host_page::HostSignal::SealFenceAck`]. Call on the main (CEF UI) thread. Returns
    /// `false` when the view is closed or the frame is gone.
    #[must_use]
    pub fn send_seal_fence(&self, identifier: &str, fence: u64) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.send_seal_fence(identifier, fence)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (identifier, fence);
            false
        }
    }

    /// Returns a cloneable, thread-safe handle to this view's in-process CDP channel.
    #[must_use]
    pub fn cdp(&self) -> Option<CdpHandle> {
        #[cfg(target_os = "macos")]
        {
            self.inner.cdp()
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Returns the current logical viewport `(width, height)` in CSS points.
    #[must_use]
    pub fn size(&self) -> (i32, i32) {
        #[cfg(target_os = "macos")]
        {
            self.inner.size()
        }
        #[cfg(not(target_os = "macos"))]
        {
            (0, 0)
        }
    }

    /// Returns the current device scale factor.
    #[must_use]
    pub fn scale(&self) -> f32 {
        #[cfg(target_os = "macos")]
        {
            self.inner.scale()
        }
        #[cfg(not(target_os = "macos"))]
        {
            1.0
        }
    }

    /// A cloneable, thread-safe handle on this view's automation channel, or `None` once the
    /// view is closed (or off macOS).
    #[must_use]
    pub fn control(&self) -> Option<PageControl> {
        #[cfg(target_os = "macos")]
        {
            self.inner.control().map(|inner| PageControl { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    /// Closes the offscreen browser.
    pub fn close(self) {
        #[cfg(target_os = "macos")]
        self.inner.close_inner();
    }
}

#[cfg(all(test, feature = "cef"))]
mod tests {
    use super::*;

    #[test]
    fn default_runtime_state_is_not_installed() {
        let runtime = WebRuntime::global();
        assert_eq!(
            runtime.state(),
            WebRuntimeState::NotInstalled,
            "fresh runtime should start in NotInstalled state"
        );
        assert_eq!(
            maybe_run_subprocess(),
            None,
            "test runner without --type= should not trigger subprocess path"
        );
    }
}
