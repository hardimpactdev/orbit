//! Conn's side of the persistent CEF host, with no CEF in this process: [`HostRuntime`]
//! (the one host session of the process) and [`HostView`] (one page of it, with the surface the
//! desktop's web views use).
//!
//! - **Runtime.** [`HostRuntime::start`] launches the host off the UI thread
//!   ([`crate::host_client::HostSession::start_with_progress`]) and gives every session a
//!   `host_generation` that rises by one per session, so work begun against one host (an async
//!   Vault fill, say) is refused by the next even when its page and document ids start again at 1.
//!   Start and shutdown are serialized: a shutdown during a start cancels it, and the start kills
//!   and reaps the child it spawned. A host that dies (its connection ends) fails every open page
//!   ([`HostView::on_closed`] with [`CloseReason::Crashed`]), is reaped, and leaves the runtime
//!   ready for a clean restart.
//! - **Event pump.** One thread per session takes every pushed message from the proxy and routes
//!   it by [`PageId`] to its page. Messages for a page whose view is still being made wait in a
//!   bounded queue until it registers, and a view queues its own events until its owner wired its
//!   callbacks ([`HostView::resume_events`]).
//! - **Repaint.** One bounded poll tick per session reads each visible page's newest frame from
//!   its shared-memory ring and checks its snapshot revision; either wakes the view's
//!   [`HostView::on_frame`]. Hidden pages read no frames and have their revision checked rarely.
//! - **Lifetime.** Dropping a [`HostView`] closes its page in the host (`ClosePage`); only
//!   [`HostView::detach`] leaves it running.
//! - **Read-only observation.** [`HostRuntime::try_connect_existing_read_only`] connects to a
//!   compatible host that already runs, and only then: it never spawns, replaces or shuts one
//!   down and never touches its lock, and makes the connection read-only before anything else.
//!   [`HostRuntime::observe_view_for_incarnation`] then watches a page as an observer (frames,
//!   snapshots, cursor; no document blob). [`HostRuntime::end_read_only_for_commit`] lifts the
//!   mode and [`HostView::promote_to_controller`] takes a page's control under a new epoch,
//!   which revokes the outgoing controller (`ControlRevoked`). Dropping a read-only session only
//!   closes its socket.
//! - **Handover input.** A view's input, edit commands and CDP go through its page's input gate
//!   ([`crate::proxy`]): [`HostView::freeze_and_seal_input`] freezes and seals it,
//!   [`HostView::reclaim_controller_and_unfreeze`] takes control back, and
//!   [`HostView::replay_input`], [`HostView::replay_edit_command`] and
//!   [`HostView::finalize_handover_replay`] replay another controller's input at most once.
//!   Neither detaching nor promotion sends a synthetic focus change, and
//!   [`HostView::set_focus`] sends nothing when the page already has the focus state asked for
//!   ([`HostView::note_page_focus`]).
//! - **Dialogs and pickers.** The host shows no windows. A dialog or upload picker goes to the
//!   agent's interception ([`HostPageControl`]) while it is on; everything else, and every
//!   download's save picker, goes to the owner ([`HostView::on_dialog`], [`HostView::on_picker`]).
//!   One nobody answers is cancelled.
//! - **Diagnostics.** [`HostRuntime::set_host_log_file`] names the host's lifecycle log, which
//!   [`conn_mac_launch`] passes to the hosts it launches (`--log-file`), and
//!   [`HostRuntime::set_session_ended_hook`] receives a [`SessionEnded`] whenever a session ends,
//!   called after the runtime's lock is released.

use crate::cdp::{CdpEventSink, CdpHandle, CdpReply};
use crate::host_client::{
    DepartingHost, ExistingHost, HostCommand, HostOptions, HostSession, LaunchError,
};
use crate::ipc::{ProcessIncarnation, process_incarnation};
use crate::proxy::{PageClient, PageHandle, PageRequest, ProxyError};
use crate::{
    AppChannel, BrowserProfile, ContextMenuEvent, ContextMenuReply, ContextMenuRequest, CursorKind,
    EditCommand, FrameSnapshot, HiddenMode, JsDialogInfo, KeyEvent, KeyEventKind, LoadError,
    MenuAnswer, MenuEntry, Modifiers, MouseButton, NewTabRequest, ToolbarResponse, WebError,
    WebRuntimeState,
};
use conn_web_proto::{
    CdpOutcome, CloseReason, CredentialField, CredentialSecret, CredentialTarget, Cursor,
    DialogKind, DialogRequest, DocumentId, FillCredentialOutcome, HostToClient, InputEvent,
    JsOutcome, KeyPhase, LoadEvent, PageId, PagePolicy, PageSnapshot, PickerMode, PickerRequest,
    PointerPhase, ProfileSelector, ScriptTokenTemplate, ScriptWorld,
};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

/// The longest socket path macOS accepts (`sun_path` holds 104 bytes with its NUL).
pub const MAX_SOCKET_PATH_BYTES: usize = 103;
/// How often the repaint tick looks at visible pages (at most 120 times a second).
pub const FRAME_TICK: Duration = Duration::from_millis(8);
/// How often a hidden page's snapshot revision is checked.
const HIDDEN_TICK: Duration = Duration::from_millis(250);
/// How long the tick sleeps while no page is visible.
const IDLE_TICK: Duration = Duration::from_millis(50);
/// How long the event pump waits for a message before it looks at its stop flag.
const PUMP_WAIT: Duration = Duration::from_millis(100);
/// The most messages kept for a page whose view has not registered yet.
const MAX_ORPHAN_EVENTS: usize = 256;
/// The most events a paused view queues.
const MAX_PAUSED_EVENTS: usize = 1024;
/// How long a shutdown waits for a cancelled start to reap its child.
const START_CANCEL_WAIT: Duration = Duration::from_secs(5);
/// How long a page script may run for [`HostView::execute_javascript`].
const SCRIPT_TIMEOUT_MS: u32 = 10_000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The stable socket directory a Conn's host serves, shared by every Conn of the same
/// channel and profile so a host outlives the Conn that launched it and the next one
/// attaches to it.
///
/// - **Release:** [`AppChannel::socket_dir_in`] (`<tmp>/dev.hardimpact.conn.cef-host`), else
///   `/tmp/cch-<uid>` when that would make the socket path longer than
///   [`MAX_SOCKET_PATH_BYTES`]. Release has one profile.
/// - **Dev:** `<tmp>/dev.hardimpact.conn.cef-host.dev-<16 hex>`, else `/tmp/cch-dev-<uid>-<16 hex>`,
///   where the hex is the start of the SHA-256 of `profile_dir` normalized before anything is
///   created ([`normalize_unborn`]), so development profiles (`CONN_GPUI_CEF_DIR`,
///   `CONN_GPUI_CEF_PROFILE_DIR`) never share a host while every spelling of one profile does.
///
/// Computing it touches nothing on disk.
///
/// # Errors
///
/// [`WebError::InvalidArgument`] when even the `/tmp` path is too long, or `profile_dir` is not
/// absolute (Dev).
pub fn conn_mac_socket_dir(
    channel: AppChannel,
    temp_dir: &Path,
    profile_dir: &Path,
    uid: u32,
) -> Result<PathBuf, WebError> {
    let candidates = match channel {
        AppChannel::Release => [
            channel.socket_dir_in(temp_dir),
            PathBuf::from(format!("/tmp/cch-{uid}")),
        ],
        AppChannel::Dev => {
            let tag = profile_tag(profile_dir)?;
            [
                temp_dir.join(format!("dev.hardimpact.conn.cef-host.dev-{tag}")),
                PathBuf::from(format!("/tmp/cch-dev-{uid}-{tag}")),
            ]
        }
    };
    candidates
        .into_iter()
        .find(|dir| socket_path_fits(dir))
        .ok_or_else(|| {
            WebError::InvalidArgument(format!(
                "no CEF host socket path fits in {MAX_SOCKET_PATH_BYTES} bytes"
            ))
        })
}

/// The first 16 hex digits of the SHA-256 of `profile_dir` normalized ([`normalize_unborn`]).
fn profile_tag(profile_dir: &Path) -> Result<String, WebError> {
    use sha2::{Digest as _, Sha256};
    use std::os::unix::ffi::OsStrExt as _;
    let normalized = normalize_unborn(profile_dir)?;
    let digest = Sha256::digest(normalized.as_os_str().as_bytes());
    Ok(digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// `path` as it will be once it exists: the deepest ancestor that exists now, canonicalized
/// (symlinks resolved, `/var` as `/private/var`), followed by the rest, with `.` dropped and
/// `..` applied lexically. Nothing is created.
///
/// # Errors
///
/// [`WebError::InvalidArgument`] for a relative path; the I/O error when an existing ancestor
/// cannot be canonicalized.
pub fn normalize_unborn(path: &Path) -> Result<PathBuf, WebError> {
    use std::path::Component;
    if !path.is_absolute() {
        return Err(WebError::InvalidArgument(format!(
            "{} must be absolute",
            path.display()
        )));
    }
    let mut existing = path;
    let mut tail = Vec::new();
    let base = loop {
        match std::fs::canonicalize(existing) {
            Ok(base) => break base,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let (Some(parent), Some(name)) =
                    (existing.parent(), existing.components().next_back())
                else {
                    return Err(err.into());
                };
                tail.push(name);
                existing = parent;
            }
            Err(err) => return Err(err.into()),
        }
    };
    let mut normalized = base;
    for component in tail.into_iter().rev() {
        match component {
            Component::Normal(name) => normalized.push(name),
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    Ok(normalized)
}

/// Whether the host socket in `dir` fits in `sun_path`.
#[must_use]
pub fn socket_path_fits(dir: &Path) -> bool {
    dir.join(crate::ipc::SOCKET_FILE).as_os_str().len() <= MAX_SOCKET_PATH_BYTES
}

/// How [`HostRuntime::try_connect_existing_read_only`] reaches a running host. It must never
/// launch, replace or shut down a host.
pub type ReadOnlyConnector = dyn FnOnce() -> Result<ExistingHost<HostSession>, LaunchError> + Send;

/// The read-only connector for Conn's executable at `exe`: [`conn_mac_launch`], then
/// [`HostSession::connect_existing`].
pub fn conn_mac_read_only_connector(exe: PathBuf) -> Box<ReadOnlyConnector> {
    Box::new(move || {
        let (command, options) = conn_mac_launch(&exe)?;
        HostSession::connect_existing(&command, &options)
    })
}

/// Runtime state captured atomically when a launch starts.
#[derive(Debug)]
pub struct StartContext {
    cancel: Arc<AtomicBool>,
    departing: Option<DepartingHost>,
}

impl StartContext {
    /// Make the launch cancellable and exclude any host that already said goodbye.
    pub fn apply_to(self, options: &mut HostOptions) {
        options.cancel = Some(self.cancel);
        options.departing = self.departing;
    }
}

/// How [`HostRuntime::start`] launches a host: the command and options for Conn's executable
/// (see [`conn_mac_launch`]), or a test's own.
pub type Launcher = dyn FnOnce(&mut dyn FnMut(WebRuntimeState), StartContext) -> Result<HostSession, LaunchError>
    + Send;

/// Conn's host for its executable at `exe`: [`HostCommand::for_conn_mac`] (an official
/// bundle that does not verify fails closed with [`WebError::Integrity`]), the channel's profile
/// (`profile` for release, `profile-dev` for development), the channel's stable socket directory
/// for that profile ([`conn_mac_socket_dir`]) and its staging directory
/// ([`AppChannel::staged_host_dir`]), where a launch stages a bundled host before it runs it.
/// Keep Chromium warm even with no pages. The default disconnect grace still reaps an orphan.
///
/// # Errors
///
/// As [`HostCommand::for_conn_mac`], [`AppChannel::profile_dir`],
/// [`AppChannel::staged_host_dir`] and [`conn_mac_socket_dir`].
pub fn conn_mac_launch(exe: &Path) -> Result<(HostCommand, HostOptions), WebError> {
    let command =
        HostCommand::for_conn_mac(exe)?.with_log_file(HostRuntime::global().host_log_file());
    let channel = command.channel();
    let profile = channel.profile_dir()?;
    let socket_dir = conn_mac_socket_dir(
        channel,
        &std::env::temp_dir(),
        &profile,
        crate::ipc::own_euid(),
    )?;
    let mut options = HostOptions::new(socket_dir, profile);
    options.stage_dir = Some(channel.staged_host_dir()?);
    options.idle_exit_ms = Some(0);
    Ok((command, options))
}

/// The launcher Conn's [`HostRuntime::start`] uses for its executable at `exe`:
/// [`conn_mac_launch`], then [`HostSession::connect_or_start`] with the runtime's
/// cancellation flag and any departing host excluded.
pub fn conn_mac_launcher(exe: PathBuf) -> Box<Launcher> {
    Box::new(move |progress, start| {
        let (command, mut options) = conn_mac_launch(&exe)?;
        start.apply_to(&mut options);
        HostSession::connect_or_start(&command, &options, progress)
    })
}

/// How this process leaves its host when it quits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuitMode {
    /// Ask the host to exit and wait for it ([`HostRuntime::shutdown`]): an explicit quit.
    Shutdown,
    /// Leave it running for the next Conn ([`HostRuntime::detach`]): an update restart or
    /// a handover.
    Detach,
}

enum Phase {
    Idle,
    Observing,
    Starting { cancel: Arc<AtomicBool> },
    Running(Arc<Live>),
    Failed(String),
}

struct RuntimeState {
    phase: Phase,
    progress: WebRuntimeState,
    /// How this process quit its host, once it did.
    quitting: Option<QuitMode>,
    /// Installed once this process owns the profile. No Observer can be adopted after that.
    exclusive_on_idle: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Survives failed retries. A surface can race the idle wakeup to start first.
    departing: Option<DepartingHost>,
}

/// How a session ended, for [`HostRuntime::set_session_ended_hook`]. Nothing in it comes from a
/// page: `why` is the connection's error text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionEnded {
    /// The session's generation.
    pub generation: u64,
    /// Whether the host said goodbye (`SHUTDOWN`, `host_exiting`).
    pub clean: bool,
    /// Why the session ended.
    pub why: String,
    /// How many views the session still had.
    pub view_count: usize,
    /// Where the runtime went: `idle` (ready to start again), `failed` or `quitting`.
    pub phase: &'static str,
}

/// What [`HostRuntime::set_session_ended_hook`] calls.
pub type SessionEndedHook = dyn Fn(&SessionEnded) + Send + Sync;

/// The process's one host session.
pub struct HostRuntime {
    state: Mutex<RuntimeState>,
    changed: Condvar,
    generation: AtomicU64,
    /// The host's lifecycle log, passed to hosts this process launches.
    host_log_file: Mutex<Option<PathBuf>>,
    /// Told whenever a session ends.
    session_ended_hook: Mutex<Option<Arc<SessionEndedHook>>>,
}

impl std::fmt::Debug for HostRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostRuntime")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}

static GLOBAL: HostRuntime = HostRuntime::new();

impl Default for HostRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl HostRuntime {
    /// A runtime with no session. The process uses [`HostRuntime::global`]; tests make their own.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(RuntimeState {
                phase: Phase::Idle,
                progress: WebRuntimeState::NotInstalled,
                quitting: None,
                exclusive_on_idle: None,
                departing: None,
            }),
            changed: Condvar::new(),
            generation: AtomicU64::new(0),
            host_log_file: Mutex::new(None),
            session_ended_hook: Mutex::new(None),
        }
    }

    /// Names the lifecycle log of the hosts this runtime's launches start (`--log-file`;
    /// [`conn_mac_launch`]); `None` keeps none. A host already running keeps its own.
    pub fn set_host_log_file(&self, path: Option<PathBuf>) {
        *lock(&self.host_log_file) = path;
    }

    /// The hosts' lifecycle log, if one is set.
    #[must_use]
    pub fn host_log_file(&self) -> Option<PathBuf> {
        lock(&self.host_log_file).clone()
    }

    /// Calls `hook` whenever a session ends, after the runtime's lock is released, so it may
    /// call back into the runtime. `None` removes it.
    pub fn set_session_ended_hook(&self, hook: Option<Arc<SessionEndedHook>>) {
        *lock(&self.session_ended_hook) = hook;
    }

    /// The process-wide runtime.
    #[must_use]
    pub fn global() -> &'static Self {
        &GLOBAL
    }

    /// Where the runtime is: [`WebRuntimeState::NotInstalled`] before the first start,
    /// the start's progress, [`WebRuntimeState::Running`], or why it failed.
    #[must_use]
    pub fn state(&self) -> WebRuntimeState {
        let state = lock(&self.state);
        match &state.phase {
            Phase::Idle => WebRuntimeState::NotInstalled,
            Phase::Observing => WebRuntimeState::Starting,
            Phase::Starting { .. } => state.progress.clone(),
            // Surfaces need a writable connection. Only the handover can use an Observer.
            Phase::Running(live) if live.read_only.load(Ordering::Acquire) => {
                WebRuntimeState::Starting
            }
            Phase::Running(_) => WebRuntimeState::Running,
            Phase::Failed(why) => WebRuntimeState::Failed(why.clone()),
        }
    }

    /// Whether a session runs now.
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(lock(&self.state).phase, Phase::Running(_))
    }

    /// Whether the runtime is idle: no session runs, none starts, and none ended in failure (a
    /// failed session may leave a host process behind). A host-absence check needs exactly this;
    /// a running session counts as present even when its host's incarnation is unknown.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        matches!(lock(&self.state).phase, Phase::Idle)
    }

    /// Whether a start is under way.
    #[must_use]
    pub fn is_starting(&self) -> bool {
        matches!(
            lock(&self.state).phase,
            Phase::Starting { .. } | Phase::Observing
        )
    }

    /// The generation of the running session, `None` without one. Each session gets a higher one.
    #[must_use]
    pub fn generation(&self) -> Option<u64> {
        match &lock(&self.state).phase {
            Phase::Running(live) => Some(live.generation),
            _ => None,
        }
    }

    /// Whether this process quit its host for good ([`HostRuntime::shutdown`] or
    /// [`HostRuntime::detach`]).
    #[must_use]
    pub fn is_quitting(&self) -> bool {
        lock(&self.state).quitting.is_some()
    }

    /// How this process quit its host, once it did.
    #[must_use]
    pub fn quit_mode(&self) -> Option<QuitMode> {
        lock(&self.state).quitting
    }

    fn live(&self) -> Option<Arc<Live>> {
        match &lock(&self.state).phase {
            Phase::Running(live) => Some(Arc::clone(live)),
            _ => None,
        }
    }

    /// The running session's process id.
    #[must_use]
    pub fn host_pid(&self) -> Option<u32> {
        self.live()
            .and_then(|live| live.session.as_ref().map(HostSession::pid))
    }

    /// Starts a session with `launch` and returns its generation. Blocking: call it off the UI
    /// thread. Reuses a writable session and waits for a start already under way.
    /// When the runtime quits meanwhile the start fails, and the session it made is shut down
    /// at once ([`HostRuntime::shutdown`]) or left running for the next Conn
    /// ([`HostRuntime::detach`]).
    ///
    /// # Errors
    ///
    /// The launch's error, or [`WebError::NotRunning`] during observation or after quit.
    pub fn start(&'static self, launch: Box<Launcher>) -> Result<u64, WebError> {
        let (cancel, departing) = {
            let mut state = lock(&self.state);
            loop {
                if state.quitting.is_some() {
                    return Err(WebError::NotRunning);
                }
                match &state.phase {
                    Phase::Running(live) if live.read_only.load(Ordering::Acquire) => {
                        return Err(WebError::NotRunning);
                    }
                    Phase::Running(live) => return Ok(live.generation),
                    Phase::Starting { .. } | Phase::Observing => {
                        state = self
                            .changed
                            .wait(state)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    Phase::Idle | Phase::Failed(_) => break,
                }
            }
            let cancel = Arc::new(AtomicBool::new(false));
            state.phase = Phase::Starting {
                cancel: Arc::clone(&cancel),
            };
            state.progress = WebRuntimeState::Starting;
            (cancel, state.departing)
        };
        let mut progress = |update: WebRuntimeState| {
            lock(&self.state).progress = update;
        };
        let launched = launch(
            &mut progress,
            StartContext {
                cancel: Arc::clone(&cancel),
                departing,
            },
        );
        let mut state = lock(&self.state);
        let result = match launched {
            Ok(session) if state.quitting.is_some() || cancel.load(Ordering::Acquire) => {
                let mode = state.quitting.unwrap_or(QuitMode::Shutdown);
                state.phase = Phase::Failed("the CEF host was shut down".into());
                drop(state);
                match mode {
                    // An explicit quit: the host exits and is reaped.
                    QuitMode::Shutdown => {
                        session.shutdown();
                    }
                    // An update or handover: the host stays for the next Conn; dropping
                    // only detaches (and hands a launched child to a reaper).
                    QuitMode::Detach => session.detach(),
                }
                drop(session);
                state = lock(&self.state);
                Err(WebError::NotRunning)
            }
            Ok(session) => {
                let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                let live = Live::start(session, generation);
                state.departing = None;
                state.phase = Phase::Running(Arc::clone(&live));
                Ok(generation)
            }
            Err(err) => {
                let why = err.to_string();
                state.phase = Phase::Failed(why);
                Err(err.into_error())
            }
        };
        drop(state);
        self.changed.notify_all();
        if let Ok(generation) = result
            && let Some(live) = self.live().filter(|live| live.generation == generation)
        {
            // The pump reports the host's death to this runtime.
            live.watch(self, generation);
        }
        result
    }

    /// Records that the session of `generation` died: its pages fail and the runtime can start
    /// again. A later session is left alone.
    pub fn host_lost(&self, generation: u64, why: &str) {
        self.session_ended(generation, why, false);
    }

    /// An inherited host may still exit on its idle timer. Only a clean goodbye with no
    /// views returns to idle and asks the exclusive owner to warm a replacement.
    fn session_ended(&self, generation: u64, why: &str, clean_exit: bool) {
        let ended = {
            let mut state = lock(&self.state);
            match &state.phase {
                Phase::Running(live) if live.generation == generation => {
                    let live = Arc::clone(live);
                    let view_count = live.router.sinks().len();
                    let idle = clean_exit && view_count == 0;
                    let (phase, label) = if state.quitting.is_some() {
                        (
                            Phase::Failed("the CEF host was shut down".into()),
                            "quitting",
                        )
                    } else if idle {
                        state.departing = live.session.as_ref().map(|session| DepartingHost {
                            pid: session.pid(),
                            start_time_us: live.incarnation.map(|host| host.start_time_us),
                        });
                        (Phase::Idle, "idle")
                    } else {
                        (
                            Phase::Failed(format!("the CEF host stopped: {why}")),
                            "failed",
                        )
                    };
                    state.phase = phase;
                    let report = SessionEnded {
                        generation,
                        clean: clean_exit,
                        why: why.to_owned(),
                        view_count,
                        phase: label,
                    };
                    let on_idle = if matches!(state.phase, Phase::Idle) {
                        state.exclusive_on_idle.clone()
                    } else {
                        None
                    };
                    Some((live, report, on_idle))
                }
                _ => None,
            }
        };
        self.changed.notify_all();
        if let Some((live, report, on_idle)) = ended {
            // The host is gone either way: nothing is asked of it.
            live.stop(CloseReason::Crashed, QuitMode::Detach);
            if let Some(on_idle) = on_idle {
                on_idle();
            }
            // Outside every lock of this runtime: the hook may call back into it.
            let hook = lock(&self.session_ended_hook).clone();
            if let Some(hook) = hook {
                hook(&report);
            }
        }
    }

    /// Shuts the host down for good and reaps it: a start under way is cancelled (its child is
    /// killed and reaped) and waited for, a running session is asked to shut down and its pages
    /// close. Later starts fail. Idempotent; after [`HostRuntime::detach`] it does nothing.
    pub fn shutdown(&self) {
        self.quit(QuitMode::Shutdown);
    }

    /// Leaves the host running for the next Conn and lets go of it: a start under way is
    /// cancelled and waited for (a session it still makes is detached, not shut down), a running
    /// session's threads stop and its connection closes with nothing sent, and its pages close
    /// here (the host keeps them for its disconnect grace). The socket directory stays. Later
    /// starts fail. Idempotent; after [`HostRuntime::shutdown`] it does nothing.
    pub fn detach(&self) {
        self.quit(QuitMode::Detach);
    }

    fn quit(&self, mode: QuitMode) {
        let live = {
            let mut state = lock(&self.state);
            if state.quitting.is_some() {
                return;
            }
            state.quitting = Some(mode);
            if let Phase::Starting { cancel } = &state.phase {
                cancel.store(true, Ordering::Release);
                let deadline = Instant::now() + START_CANCEL_WAIT;
                while matches!(state.phase, Phase::Starting { .. }) {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    state = self
                        .changed
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
            }
            match std::mem::replace(
                &mut state.phase,
                Phase::Failed("the CEF host was shut down".into()),
            ) {
                Phase::Running(live) => Some(live),
                other @ Phase::Starting { .. } => {
                    state.phase = other;
                    None
                }
                _ => None,
            }
        };
        self.changed.notify_all();
        if let Some(live) = live {
            live.stop(CloseReason::HostShutdown, mode);
        }
    }

    /// Ends the guest phase without waiting for Observer I/O. Keep a promoted session, but
    /// detach any uncaptured Observer and reject pending and future read-only connections.
    /// The pump calls `on_idle` outside the lock if a host exits cleanly with no views.
    pub fn claim_exclusive(&self, on_idle: impl Fn() + Send + Sync + 'static) {
        let mut state = lock(&self.state);
        state.exclusive_on_idle = Some(Arc::new(on_idle));
        let discard = match &state.phase {
            Phase::Observing => true,
            Phase::Running(live) => live.read_only.load(Ordering::Acquire),
            _ => false,
        };
        if discard {
            let previous = std::mem::replace(&mut state.phase, Phase::Idle);
            drop(state);
            self.changed.notify_all();
            if let Phase::Running(live) = previous {
                live.stop(CloseReason::HostShutdown, QuitMode::Detach);
            }
        }
    }

    /// Connects read-only to a compatible host that already runs, through `connect`, and returns
    /// the new session's generation, or what is there instead (the runtime stays as it was). The connection is read-only before this returns: the host refuses its page
    /// creation, controller attaches, shutdown and every mutation. Nothing is spawned, replaced
    /// or shut down, and dropping or quitting the session only closes its socket until
    /// [`HostRuntime::end_read_only_for_commit`]. Blocking: call it off the UI thread.
    ///
    /// # Errors
    ///
    /// [`WebError::InvalidArgument`] while a session runs or starts, [`WebError::NotRunning`]
    /// after exclusive takeover or quit, or the connector's error or the host's refusal of
    /// read-only mode (the connection is then closed).
    pub fn try_connect_existing_read_only(
        &'static self,
        connect: Box<ReadOnlyConnector>,
    ) -> Result<ExistingHost<u64>, WebError> {
        let previous = {
            let mut state = lock(&self.state);
            if state.quitting.is_some() || state.exclusive_on_idle.is_some() {
                return Err(WebError::NotRunning);
            }
            if !matches!(state.phase, Phase::Idle | Phase::Failed(_)) {
                return Err(WebError::InvalidArgument(
                    "a CEF host session already runs or starts".into(),
                ));
            }
            std::mem::replace(&mut state.phase, Phase::Observing)
        };
        let connected = connect()
            .map_err(LaunchError::into_error)
            .and_then(|found| {
                let session = match found {
                    ExistingHost::Attached(session) => session,
                    ExistingHost::Absent => return Ok(ExistingHost::Absent),
                    ExistingHost::OtherBuild => return Ok(ExistingHost::OtherBuild),
                    ExistingHost::Busy(why) => return Ok(ExistingHost::Busy(why)),
                };
                match session.proxy().set_read_only(true) {
                    Ok(()) => Ok(ExistingHost::Attached(session)),
                    // Dropping the session only closes the socket.
                    Err(err) => Err(proxy_error(err)),
                }
            });
        let mut state = lock(&self.state);
        // Takeover or quit may already have replaced this probe with a writable start or
        // session. Dropping the probe only detaches its own socket.
        if !matches!(state.phase, Phase::Observing) {
            return Err(WebError::NotRunning);
        }
        let result = match connected {
            Ok(ExistingHost::Attached(session)) => {
                let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                let live = Live::start(session, generation);
                live.read_only.store(true, Ordering::Release);
                state.phase = Phase::Running(live);
                Ok(ExistingHost::Attached(generation))
            }
            Ok(ExistingHost::Absent) => {
                state.phase = previous;
                Ok(ExistingHost::Absent)
            }
            Ok(ExistingHost::OtherBuild) => {
                state.phase = previous;
                Ok(ExistingHost::OtherBuild)
            }
            Ok(ExistingHost::Busy(why)) => {
                state.phase = previous;
                Ok(ExistingHost::Busy(why))
            }
            Err(err) => {
                state.phase = previous;
                Err(err)
            }
        };
        drop(state);
        self.changed.notify_all();
        if let Ok(ExistingHost::Attached(generation)) = result
            && let Some(live) = self.live().filter(|live| live.generation == generation)
        {
            live.watch(self, generation);
        }
        result
    }

    /// Whether the running session is read-only.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.live()
            .is_some_and(|live| live.read_only.load(Ordering::Acquire))
    }

    /// Lifts the running session's read-only mode, once this Conn commits to taking over:
    /// from then on it may create pages and take control, and quitting may shut the host down.
    /// Blocking (one request to the host).
    ///
    /// # Errors
    ///
    /// [`WebError::NotRunning`] without a session, or the host's refusal.
    pub fn end_read_only_for_commit(&self) -> Result<(), WebError> {
        let live = self.live().ok_or(WebError::NotRunning)?;
        live.proxy.set_read_only(false).map_err(proxy_error)?;
        live.read_only.store(false, Ordering::Release);
        Ok(())
    }

    /// Watches the page `page` as an observer, only when the running session's host is the
    /// process `expected` (checked on the same captured session): the view gets the page's
    /// frames, snapshots and cursor, but no document blob, and dropping it only detaches. The
    /// view takes the page's current size. Blocking: call it off the UI thread.
    ///
    /// # Errors
    ///
    /// As [`HostRuntime::attach_view_for_incarnation`].
    pub fn observe_view_for_incarnation(
        &self,
        expected: ProcessIncarnation,
        page: PageId,
    ) -> Result<HostView, ReattachError> {
        let live = self.live().ok_or(ReattachError::NotRunning)?;
        HostView::observe(&live, expected, page)
    }

    /// Makes a page in the running session. Blocking (one request to the host): call it off the
    /// UI thread.
    ///
    /// # Errors
    ///
    /// [`WebError::NotRunning`] without a session, or the host's refusal.
    pub fn create_view(&self, request: ViewRequest) -> Result<HostView, WebError> {
        let live = self.live().ok_or(WebError::NotRunning)?;
        HostView::create(&live, request)
    }

    /// The host process of the running session: its pid and start time.
    #[must_use]
    pub fn incarnation(&self) -> Option<ProcessIncarnation> {
        self.live().and_then(|live| live.incarnation)
    }

    /// Takes control of the page `page` that a previous Conn left in the host and makes a
    /// view of it, only when the running session's host is the process `expected`. The check and
    /// the attach use one captured session, so a host restarted meanwhile (whose page ids start
    /// again at 1) is never attached to. Blocking: call it off the UI thread.
    ///
    /// # Errors
    ///
    /// [`ReattachError::NotRunning`] without a session, [`ReattachError::IncarnationChanged`]
    /// for another host process, [`ReattachError::UnknownPage`] when the host no longer holds the
    /// page, else [`ReattachError::Failed`].
    pub fn attach_view_for_incarnation(
        &self,
        expected: ProcessIncarnation,
        page: PageId,
        bounds: crate::Rect,
        scale: f32,
    ) -> Result<HostView, ReattachError> {
        let live = self.live().ok_or(ReattachError::NotRunning)?;
        HostView::attach(&live, expected, page, bounds, scale)
    }

    /// Closes the page `page` a previous Conn left in the host, only when the running
    /// session's host is the process `expected` (checked on the same captured session).
    /// Blocking: call it off the UI thread.
    ///
    /// # Errors
    ///
    /// As [`HostRuntime::attach_view_for_incarnation`].
    pub fn close_page_for_incarnation(
        &self,
        expected: ProcessIncarnation,
        page: PageId,
    ) -> Result<(), ReattachError> {
        let live = self.live().ok_or(ReattachError::NotRunning)?;
        live.close_page_for_incarnation(expected, page)
    }
}

/// Why a page could not be reattached or closed by incarnation.
#[derive(Debug, thiserror::Error)]
pub enum ReattachError {
    /// No session runs.
    #[error("the CEF host is not running")]
    NotRunning,
    /// The running host is another process than the one the page was recorded in.
    #[error("the CEF host was replaced")]
    IncarnationChanged,
    /// The host holds no such page.
    #[error("the CEF host no longer holds the page")]
    UnknownPage,
    /// Anything else.
    #[error(transparent)]
    Failed(WebError),
}

impl From<ProxyError> for ReattachError {
    fn from(err: ProxyError) -> Self {
        match err {
            ProxyError::Rejected(conn_web_proto::RejectReason::UnknownPage) => Self::UnknownPage,
            other => Self::Failed(proxy_error(other)),
        }
    }
}

/// What [`HostRuntime::create_view`] makes.
#[derive(Clone, Debug)]
pub struct ViewRequest {
    /// The view's size in logical points.
    pub bounds: crate::Rect,
    /// The device scale factor.
    pub scale: f32,
    /// The first URL.
    pub url: String,
    /// The page's profile.
    pub profile: ProfileSelector,
    /// What the host enforces for the page.
    pub policy: PagePolicy,
}

impl ViewRequest {
    /// A view of `url` at `bounds`, in `profile`, with the default policy (no network rules,
    /// new windows become tab requests, downloads ask the controller, the menu shows).
    #[must_use]
    pub fn new(bounds: crate::Rect, scale: f32, url: &str, profile: &BrowserProfile) -> Self {
        Self {
            bounds,
            scale,
            url: url.to_owned(),
            profile: profile_selector(profile),
            policy: PagePolicy {
                popups: conn_web_proto::PopupPolicy::RequestTab,
                downloads: conn_web_proto::DownloadPolicy::AskController,
                context_menu: true,
                ..PagePolicy::default()
            },
        }
    }
}

/// The host profile of a [`BrowserProfile`]: the shared one, a web panel's persistent one by
/// name, or a fresh memory-only one.
#[must_use]
pub fn profile_selector(profile: &BrowserProfile) -> ProfileSelector {
    match profile {
        BrowserProfile::Shared => ProfileSelector::Shared,
        BrowserProfile::Panel(id) => ProfileSelector::Persistent {
            name: persistent_profile_name(id),
        },
        BrowserProfile::Ephemeral(_) => ProfileSelector::Ephemeral,
    }
}

/// A host profile name for a panel id: the id itself when it is 1 to 64 ASCII letters, digits,
/// `-`, `_` or `.`, else `p-` and a hash of it.
#[must_use]
pub fn persistent_profile_name(id: &str) -> String {
    let plain = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && id != "."
        && id != "..";
    if plain {
        return id.to_owned();
    }
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(id.as_bytes());
    let mut name = String::from("p-");
    for byte in digest.iter().take(16) {
        name.push_str(&format!("{byte:02x}"));
    }
    name
}

/// A running session: the host, its router and its threads.
struct Live {
    generation: u64,
    /// The host process this session talks to, read once when the session started.
    incarnation: Option<ProcessIncarnation>,
    proxy: crate::proxy::HostProxy,
    /// The launched host; tests drive a proxy on an in-process host instead.
    session: Option<HostSession>,
    router: Arc<Router>,
    stopped: AtomicBool,
    /// The connection is read-only: quitting never asks the host to shut down.
    read_only: AtomicBool,
}

impl Live {
    /// Refuses a session whose host is not the process `expected`.
    fn check_incarnation(&self, expected: ProcessIncarnation) -> Result<(), ReattachError> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(ReattachError::NotRunning);
        }
        if self.incarnation != Some(expected) {
            return Err(ReattachError::IncarnationChanged);
        }
        Ok(())
    }

    fn close_page_for_incarnation(
        &self,
        expected: ProcessIncarnation,
        page: PageId,
    ) -> Result<(), ReattachError> {
        self.check_incarnation(expected)?;
        let handle = self.proxy.attach(page, conn_web_proto::Role::Controller)?;
        handle.close().map_err(ReattachError::from)
    }

    fn start(session: HostSession, generation: u64) -> Arc<Self> {
        Arc::new(Self {
            generation,
            incarnation: process_incarnation(session.pid()),
            proxy: session.proxy().clone(),
            session: Some(session),
            router: Arc::new(Router::default()),
            stopped: AtomicBool::new(false),
            read_only: AtomicBool::new(false),
        })
    }

    /// Starts the pump and the repaint tick; the pump reports the host's death to `runtime`.
    fn watch(self: &Arc<Self>, runtime: &'static HostRuntime, generation: u64) {
        let pump = Arc::downgrade(self);
        let proxy = self.proxy.clone();
        let router = Arc::clone(&self.router);
        let _ = std::thread::Builder::new()
            .name("conn-cef-host-pump".into())
            .spawn(move || {
                let ended = loop {
                    if router.stop.load(Ordering::Acquire) {
                        return;
                    }
                    match proxy.next_event(PUMP_WAIT) {
                        Ok(event) => router.route(event),
                        Err(ProxyError::Timeout) => {}
                        Err(err) => break err,
                    }
                };
                if pump.upgrade().is_some() {
                    let clean = matches!(
                        ended,
                        ProxyError::HostShutdown(conn_web_proto::ShutdownReason::HostExiting)
                    );
                    runtime.session_ended(generation, &ended.to_string(), clean);
                }
            });
        let router = Arc::clone(&self.router);
        let _ = std::thread::Builder::new()
            .name("conn-cef-host-frames".into())
            .spawn(move || {
                while !router.stop.load(Ordering::Acquire) {
                    let any_visible = router.tick();
                    std::thread::sleep(if any_visible { FRAME_TICK } else { IDLE_TICK });
                }
            });
    }

    /// Ends the session: its pages close with `reason` and the threads stop. With
    /// [`QuitMode::Shutdown`] the host is asked to exit and is reaped; with [`QuitMode::Detach`]
    /// the connection only closes (nothing is sent) and a launched child goes to a reaper. The
    /// socket directory stays either way: it is the host's, and stable.
    fn stop(&self, reason: CloseReason, mode: QuitMode) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        self.router.stop.store(true, Ordering::Release);
        for sink in self.router.sinks() {
            sink.host_closed(reason);
        }
        // A read-only session never asks the host for anything: it only lets go.
        let mode = if self.read_only.load(Ordering::Acquire) {
            QuitMode::Detach
        } else {
            mode
        };
        match (&self.session, mode) {
            (Some(session), QuitMode::Shutdown) => {
                session.shutdown();
            }
            (Some(session), QuitMode::Detach) => session.detach(),
            (None, QuitMode::Shutdown) => {}
            (None, QuitMode::Detach) => self.proxy.disconnect(),
        }
    }
}

impl Drop for Live {
    /// Detaches: dropping never asks the host for anything.
    fn drop(&mut self) {
        self.stop(CloseReason::HostShutdown, QuitMode::Detach);
    }
}

#[derive(Default)]
struct Router {
    pages: Mutex<HashMap<PageId, Weak<PageSink>>>,
    orphans: Mutex<HashMap<PageId, VecDeque<HostToClient>>>,
    /// DevTools companions, by the page they inspect.
    companions: Mutex<HashMap<PageId, PageId>>,
    stop: AtomicBool,
}

impl Router {
    fn register(&self, sink: &Arc<PageSink>) {
        lock(&self.pages).insert(sink.page, Arc::downgrade(sink));
        let queued = lock(&self.orphans).remove(&sink.page);
        for event in queued.into_iter().flatten() {
            sink.deliver(event);
        }
    }

    fn sinks(&self) -> Vec<Arc<PageSink>> {
        let mut pages = lock(&self.pages);
        pages.retain(|_, sink| sink.strong_count() > 0);
        pages.values().filter_map(Weak::upgrade).collect()
    }

    fn route(&self, event: HostToClient) {
        let Some(mut page) = event_page(&event) else {
            return;
        };
        if let HostToClient::DevToolsAttached {
            parent, snapshot, ..
        } = &event
        {
            lock(&self.companions).insert(snapshot.page, *parent);
        }
        if let Some(parent) = lock(&self.companions).get(&page) {
            page = *parent;
        }
        let sink = lock(&self.pages).get(&page).and_then(Weak::upgrade);
        match sink {
            Some(sink) => sink.deliver(event),
            None => {
                let mut orphans = lock(&self.orphans);
                // Old orphans of pages nobody claims are dropped first.
                if orphans.len() > MAX_ORPHAN_EVENTS {
                    orphans.clear();
                }
                let queue = orphans.entry(page).or_default();
                if queue.len() < MAX_ORPHAN_EVENTS {
                    queue.push_back(event);
                }
            }
        }
    }

    /// One repaint tick; returns whether any page is visible.
    fn tick(&self) -> bool {
        let now = Instant::now();
        let mut any_visible = false;
        for sink in self.sinks() {
            any_visible |= sink.tick(now);
        }
        any_visible
    }
}

/// The page a pushed message is about.
fn event_page(event: &HostToClient) -> Option<PageId> {
    Some(match event {
        HostToClient::Attached { snapshot, .. } | HostToClient::Snapshot(snapshot) => snapshot.page,
        HostToClient::ControlRevoked { page, .. }
        | HostToClient::InputAck { page, .. }
        | HostToClient::InputRejected { page, .. }
        | HostToClient::InputSealed { page, .. }
        | HostToClient::HandoverReplayFinalized { page, .. }
        | HostToClient::Console { page, .. }
        | HostToClient::NewTabRequested { page, .. }
        | HostToClient::ContextMenuClosed { page, .. }
        | HostToClient::PageClosed { page, .. }
        | HostToClient::CdpEvent { page, .. }
        | HostToClient::CursorChanged { page, .. }
        | HostToClient::DocumentToken { page, .. }
        | HostToClient::Favicon { page, .. } => *page,
        HostToClient::Rejected { page, .. } => (*page)?,
        HostToClient::DocumentCommitted(commit) => commit.page,
        HostToClient::FrameRing(ring) => ring.page,
        HostToClient::Dialog(dialog) => dialog.page,
        HostToClient::Picker(picker) => picker.page,
        HostToClient::ContextMenu(menu) => menu.page,
        HostToClient::DevToolsAttached { parent, .. } => *parent,
        HostToClient::ToolbarResponse(response) => response.page,
        HostToClient::Load(load) => match load {
            LoadEvent::Start { page, .. }
            | LoadEvent::End { page, .. }
            | LoadEvent::Error { page, .. } => *page,
        },
        HostToClient::JsResult { .. }
        | HostToClient::CdpResult { .. }
        | HostToClient::FillCredentialResult { .. }
        | HostToClient::ConnectionReadOnlySet { .. } => return None,
    })
}

type Callback<T> = Option<Arc<T>>;

/// A token a [`ScriptTokenTemplate`] received in one document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentToken {
    /// The document.
    pub document: DocumentId,
    /// The template's id.
    pub template: String,
    /// The token, as substituted.
    pub token: String,
}

/// What happened to a page's DevTools companion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevToolsEvent {
    /// The companion exists (or was refreshed); its frames follow.
    Attached,
    /// A new companion frame is ready ([`HostView::devtools_frame_if_newer`]).
    Frame,
    /// The companion closed.
    Closed,
}

#[derive(Default)]
struct Callbacks {
    frame: Callback<dyn Fn() + Send + Sync>,
    load_start: Callback<dyn Fn(&str) + Send + Sync>,
    address_change: Callback<dyn Fn(&str) + Send + Sync>,
    toolbar_response: Callback<dyn Fn(ToolbarResponse) + Send + Sync>,
    load_end: Callback<dyn Fn(&str, i32) + Send + Sync>,
    load_error: Callback<dyn Fn(&LoadError, bool) + Send + Sync>,
    context_menu: Callback<dyn Fn(ContextMenuEvent) + Send + Sync>,
    open_tab: Callback<dyn Fn(NewTabRequest) + Send + Sync>,
    favicon: Callback<dyn Fn(&str, Vec<u8>) + Send + Sync>,
    document_commit: Callback<dyn Fn(DocumentId, &str) + Send + Sync>,
    console_message: Callback<dyn Fn(&str) -> bool + Send + Sync>,
    dialog: Callback<dyn Fn(DialogRequest) + Send + Sync>,
    picker: Callback<dyn Fn(PickerRequest) + Send + Sync>,
    document_token: Callback<dyn Fn(DocumentToken) + Send + Sync>,
    devtools: Callback<dyn Fn(DevToolsEvent) + Send + Sync>,
    closed: Callback<dyn Fn(CloseReason) + Send + Sync>,
    dialog_change: Callback<dyn Fn() + Send + Sync>,
}

/// The committed document as the view last heard of it.
#[derive(Clone, Debug, Default)]
struct Document {
    id: Option<DocumentId>,
    url: String,
    origin: Option<String>,
}

/// A script for a document that has not committed yet ([`HostView::execute_in_origin`]).
struct HeldScript {
    origin: String,
    code: String,
    completed: Box<dyn FnOnce() + Send>,
}

#[derive(Default)]
struct Interception {
    dialogs: bool,
    files: bool,
    dialog: Option<DialogRequest>,
    picker: Option<PickerRequest>,
}

/// One page's share of the session: its handle, what it last heard, and its owner's callbacks.
struct PageSink {
    page: PageId,
    generation: u64,
    client: PageClient,
    handle: Mutex<Option<PageHandle>>,
    devtools: Mutex<Option<PageHandle>>,
    devtools_frame: Mutex<Option<FrameSnapshot>>,
    callbacks: Mutex<Callbacks>,
    /// `Some` while the owner has not wired its callbacks yet.
    paused: Mutex<Option<VecDeque<HostToClient>>>,
    latest_frame: Mutex<Option<FrameSnapshot>>,
    frame_generation: AtomicU64,
    page_state_generation: AtomicU64,
    last_revision: AtomicU64,
    last_url: Mutex<String>,
    last_hidden_check: Mutex<Option<Instant>>,
    hidden: AtomicBool,
    hidden_mode: Mutex<HiddenMode>,
    load_error: Mutex<Option<LoadError>>,
    load_count: AtomicU32,
    document: Mutex<Document>,
    held_script: Mutex<Option<HeldScript>>,
    cdp: CdpHandle,
    cdp_events: CdpEventSink,
    interception: Mutex<Interception>,
    /// The newest token of each script template, with the document it lives in.
    tokens: Mutex<HashMap<String, (DocumentId, String)>>,
    closed: Mutex<Option<CloseReason>>,
    /// The page's keyboard focus as this view last set or learned it.
    focus: Mutex<Option<bool>>,
    size: Mutex<(i32, i32, f32)>,
}

impl PageSink {
    fn callbacks(&self) -> MutexGuard<'_, Callbacks> {
        lock(&self.callbacks)
    }

    fn deliver(&self, event: HostToClient) {
        {
            let mut paused = lock(&self.paused);
            if let Some(queue) = paused.as_mut() {
                if queue.len() < MAX_PAUSED_EVENTS {
                    queue.push_back(event);
                }
                return;
            }
        }
        self.handle_event(event);
    }

    fn resume(&self) {
        let queued = lock(&self.paused).take();
        for event in queued.into_iter().flatten() {
            self.handle_event(event);
        }
    }

    fn wake(&self) {
        let frame = self.callbacks().frame.clone();
        if let Some(frame) = frame {
            frame();
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per pushed message; splitting it hides the routing"
    )]
    fn handle_event(&self, event: HostToClient) {
        match event {
            HostToClient::DocumentCommitted(commit) => {
                {
                    let mut document = lock(&self.document);
                    *document = Document {
                        id: Some(commit.document),
                        url: commit.url.clone(),
                        origin: Some(commit.origin.clone()),
                    };
                }
                let held = lock(&self.held_script).take_if(|script| script.origin == commit.origin);
                if let Some(script) = held {
                    self.run_script(
                        commit.document,
                        script.origin,
                        script.code,
                        script.completed,
                    );
                }
                *lock(&self.load_error) = None;
                // A new document holds no dialogs or pickers of the old one.
                {
                    let mut interception = lock(&self.interception);
                    interception.dialog = None;
                    interception.picker = None;
                }
                self.page_state_generation.fetch_add(1, Ordering::AcqRel);
                let callback = self.callbacks().document_commit.clone();
                if let Some(callback) = callback {
                    callback(commit.document, &commit.url);
                }
                self.wake();
            }
            HostToClient::Load(LoadEvent::Start { url, .. }) => {
                *lock(&self.load_error) = None;
                let callback = self.callbacks().load_start.clone();
                if let Some(callback) = callback {
                    callback(&url);
                }
            }
            HostToClient::Load(LoadEvent::End { url, status, .. }) => {
                self.load_count.fetch_add(1, Ordering::AcqRel);
                self.page_state_generation.fetch_add(1, Ordering::AcqRel);
                let callback = self.callbacks().load_end.clone();
                if let Some(callback) = callback {
                    callback(&url, status);
                }
                self.wake();
            }
            HostToClient::Load(LoadEvent::Error {
                url,
                code,
                text,
                main_frame,
                ..
            }) => {
                let error = LoadError { url, code, text };
                if main_frame && code != ERR_ABORTED {
                    *lock(&self.load_error) = Some(error.clone());
                    self.page_state_generation.fetch_add(1, Ordering::AcqRel);
                }
                let callback = self.callbacks().load_error.clone();
                if let Some(callback) = callback {
                    callback(&error, main_frame);
                }
                self.wake();
            }
            HostToClient::Console {
                message: Some(message),
                ..
            } => {
                let callback = self.callbacks().console_message.clone();
                if let Some(callback) = callback {
                    let _ = callback(&message);
                }
            }
            HostToClient::ContextMenu(menu) => {
                let client = self.client.clone();
                let id = menu.id;
                let request = ContextMenuRequest {
                    x: menu.x.round() as i32,
                    y: menu.y.round() as i32,
                    entries: menu.entries.iter().map(menu_entry).collect(),
                    reply: ContextMenuReply::new(move |answer| {
                        let command = match answer {
                            MenuAnswer::Choose(command) => Some(command),
                            MenuAnswer::Cancel => None,
                        };
                        let _ = client.reply_menu(id, command);
                    }),
                };
                let callback = self.callbacks().context_menu.clone();
                // Without a callback the request drops here, which cancels the menu.
                if let Some(callback) = callback {
                    callback(ContextMenuEvent::Open(request));
                }
            }
            HostToClient::ContextMenuClosed { .. } => {
                let callback = self.callbacks().context_menu.clone();
                if let Some(callback) = callback {
                    callback(ContextMenuEvent::Dismissed);
                }
            }
            HostToClient::NewTabRequested { url, .. } => {
                let callback = self.callbacks().open_tab.clone();
                if let Some(callback) = callback {
                    callback(NewTabRequest {
                        url,
                        background: false,
                    });
                }
            }
            HostToClient::ToolbarResponse(response) => {
                let callback = self.callbacks().toolbar_response.clone();
                if let Some(callback) = callback {
                    callback(ToolbarResponse {
                        document: response.document,
                        method: response.method,
                        url: response.url,
                        full: response.full,
                        summary: response.summary,
                    });
                }
            }
            HostToClient::Favicon { url, png, .. } => {
                let callback = self.callbacks().favicon.clone();
                if let Some(callback) = callback {
                    callback(&url, png.into_bytes());
                }
            }
            HostToClient::Dialog(dialog) => self.dialog(dialog),
            HostToClient::Picker(picker) => self.picker(picker),
            HostToClient::CdpEvent { method, params, .. } => {
                self.cdp_events.deliver(&method, &params);
            }
            HostToClient::DocumentToken {
                document,
                template,
                token,
                ..
            } => {
                let Ok(token) = String::from_utf8(token.0) else {
                    return;
                };
                lock(&self.tokens).insert(template.clone(), (document, token.clone()));
                let callback = self.callbacks().document_token.clone();
                if let Some(callback) = callback {
                    callback(DocumentToken {
                        document,
                        template,
                        token,
                    });
                }
            }
            HostToClient::DevToolsAttached { .. } => {
                *lock(&self.devtools) = self.client.devtools();
                let callback = self.callbacks().devtools.clone();
                if let Some(callback) = callback {
                    callback(DevToolsEvent::Attached);
                }
            }
            HostToClient::PageClosed { page, reason } if page == self.page => {
                self.mark_closed(reason);
            }
            HostToClient::PageClosed { .. } => {
                // The DevTools companion closed.
                lock(&self.devtools).take();
                lock(&self.devtools_frame).take();
                let callback = self.callbacks().devtools.clone();
                if let Some(callback) = callback {
                    callback(DevToolsEvent::Closed);
                }
            }
            HostToClient::CursorChanged { .. } => self.wake(),
            HostToClient::Rejected { reason, .. } => {
                tracing::debug!("the CEF host refused a command for a page: {reason:?}");
            }
            _ => {}
        }
    }

    /// Runs `code` in `document` on a thread of its own, and calls `completed` once it ran to
    /// its end. Otherwise `completed` is dropped, and the log names only the kind of failure: an
    /// exception's text is the page's, and the script may hold a signed URL.
    fn run_script(
        &self,
        document: DocumentId,
        origin: String,
        code: String,
        completed: Box<dyn FnOnce() + Send>,
    ) {
        let client = self.client.clone();
        let spawned = std::thread::Builder::new()
            .name("conn-cef-host-js".into())
            .spawn(move || {
                let why = match client.execute_js(
                    document,
                    &origin,
                    ScriptWorld::Main,
                    &code,
                    SCRIPT_TIMEOUT_MS,
                ) {
                    Ok(JsOutcome::Value { .. }) => return completed(),
                    Ok(JsOutcome::Exception { .. }) => "it threw",
                    Ok(JsOutcome::DocumentChanged { .. }) => "the document changed",
                    Ok(JsOutcome::OriginMismatch { .. }) => "the origin differs",
                    Ok(JsOutcome::Timeout) => "it timed out",
                    Err(err) => return tracing::debug!("a page script failed: {err}"),
                };
                tracing::debug!("a page script did not complete: {why}");
            });
        if spawned.is_err() {
            tracing::warn!("could not start a page script thread");
        }
    }

    fn dialog(&self, dialog: DialogRequest) {
        let held = {
            let mut interception = lock(&self.interception);
            if interception.dialogs {
                interception.dialog = Some(dialog.clone());
                true
            } else {
                false
            }
        };
        if held {
            self.dialog_changed();
            return;
        }
        let callback = self.callbacks().dialog.clone();
        match callback {
            Some(callback) => callback(dialog),
            None => {
                let _ = self.client.reply_dialog(dialog.id, false, None);
            }
        }
    }

    fn picker(&self, picker: PickerRequest) {
        // A download's save picker is never an agent's upload: it always goes to the owner.
        let held = picker.mode != PickerMode::Save && {
            let mut interception = lock(&self.interception);
            if interception.files {
                interception.picker = Some(picker.clone());
                true
            } else {
                false
            }
        };
        if held {
            self.dialog_changed();
            return;
        }
        let callback = self.callbacks().picker.clone();
        match callback {
            Some(callback) => callback(picker),
            None => {
                let _ = self.client.reply_picker(picker.id, Vec::new());
            }
        }
    }

    fn dialog_changed(&self) {
        let callback = self.callbacks().dialog_change.clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    fn mark_closed(&self, reason: CloseReason) {
        {
            let mut closed = lock(&self.closed);
            if closed.is_some() {
                return;
            }
            *closed = Some(reason);
        }
        self.cdp_events.close();
        let held = lock(&self.held_script).take();
        drop(held);
        {
            let mut interception = lock(&self.interception);
            interception.dialog = None;
            interception.picker = None;
        }
        lock(&self.devtools).take();
        self.page_state_generation.fetch_add(1, Ordering::AcqRel);
        let callback = self.callbacks().closed.clone();
        if let Some(callback) = callback {
            callback(reason);
        }
        self.wake();
    }

    /// The session ended under the page.
    fn host_closed(&self, reason: CloseReason) {
        self.resume();
        self.mark_closed(reason);
    }

    fn tick(&self, now: Instant) -> bool {
        if lock(&self.closed).is_some() {
            return false;
        }
        let hidden = self.hidden.load(Ordering::Acquire);
        if hidden {
            let mut last = lock(&self.last_hidden_check);
            if last.is_some_and(|last| now.duration_since(last) < HIDDEN_TICK) {
                return false;
            }
            *last = Some(now);
        }
        let mut woke = false;
        if let Some(snapshot) = self.client.snapshot()
            && self.last_revision.swap(snapshot.revision, Ordering::AcqRel) != snapshot.revision
        {
            self.page_state_generation.fetch_add(1, Ordering::AcqRel);
            // Only a registered callback consumes a change: one registered later still hears the
            // address the page shows now ([`HostView::on_address_change`]).
            let callback = self.callbacks().address_change.clone();
            let changed = callback.and_then(|callback| {
                let mut url = lock(&self.last_url);
                (*url != snapshot.url).then(|| {
                    url.clone_from(&snapshot.url);
                    (callback, snapshot.url.clone())
                })
            });
            if let Some((callback, url)) = changed {
                callback(&url);
            }
            woke = true;
        }
        if !hidden {
            let frame = lock(&self.handle)
                .as_mut()
                .and_then(PageHandle::take_frame_snapshot);
            if let Some(frame) = frame {
                self.frame_generation
                    .store(frame.generation, Ordering::Release);
                *lock(&self.latest_frame) = Some(frame);
                woke = true;
            }
            let devtools = lock(&self.devtools)
                .as_mut()
                .and_then(PageHandle::take_frame_snapshot);
            if let Some(frame) = devtools {
                *lock(&self.devtools_frame) = Some(frame);
                let callback = self.callbacks().devtools.clone();
                if let Some(callback) = callback {
                    callback(DevToolsEvent::Frame);
                }
            }
        }
        if woke {
            self.wake();
        }
        !hidden
    }
}

/// Chromium's `ERR_ABORTED`: a navigation that was only cancelled or replaced.
const ERR_ABORTED: i32 = -3;

fn menu_entry(entry: &conn_web_proto::ContextMenuEntry) -> MenuEntry {
    match entry {
        conn_web_proto::ContextMenuEntry::Item {
            command_id,
            label,
            enabled,
            checked,
            depth,
        } => MenuEntry::Item {
            command_id: *command_id,
            label: label.clone(),
            enabled: *enabled,
            checked: *checked,
            depth: *depth,
        },
        conn_web_proto::ContextMenuEntry::Heading { label, depth } => MenuEntry::Heading {
            label: label.clone(),
            depth: *depth,
        },
        conn_web_proto::ContextMenuEntry::Separator => MenuEntry::Separator,
    }
}

fn cursor_kind(cursor: Cursor) -> CursorKind {
    match cursor {
        Cursor::Default => CursorKind::Default,
        Cursor::Pointer => CursorKind::Pointer,
        Cursor::Text => CursorKind::Text,
        Cursor::Crosshair => CursorKind::Crosshair,
        Cursor::Move => CursorKind::Move,
        Cursor::Wait => CursorKind::Wait,
        Cursor::NotAllowed => CursorKind::NotAllowed,
        Cursor::Grab => CursorKind::Grab,
        Cursor::Grabbing => CursorKind::Grabbing,
        Cursor::ResizeEw => CursorKind::ResizeEW,
        Cursor::ResizeNs => CursorKind::ResizeNS,
        Cursor::ResizeNesw => CursorKind::ResizeNESW,
        Cursor::ResizeNwse => CursorKind::ResizeNWSE,
        Cursor::ResizeCol => CursorKind::ResizeCol,
        Cursor::ResizeRow => CursorKind::ResizeRow,
        Cursor::VerticalText => CursorKind::VerticalText,
        Cursor::ContextMenu => CursorKind::ContextMenu,
        Cursor::Alias => CursorKind::Alias,
        Cursor::Copy => CursorKind::Copy,
    }
}

fn proto_modifiers(modifiers: Modifiers) -> conn_web_proto::Modifiers {
    conn_web_proto::Modifiers {
        shift: modifiers.shift,
        control: modifiers.control,
        alt: modifiers.alt,
        command: modifiers.command,
    }
}

fn proto_button(button: MouseButton) -> conn_web_proto::MouseButton {
    match button {
        MouseButton::Left => conn_web_proto::MouseButton::Left,
        MouseButton::Middle => conn_web_proto::MouseButton::Middle,
        MouseButton::Right => conn_web_proto::MouseButton::Right,
    }
}

/// The host input event for a [`KeyEvent`].
#[must_use]
pub fn key_input(event: &KeyEvent) -> InputEvent {
    let phase = match event.kind {
        KeyEventKind::RawKeyDown | KeyEventKind::KeyDown => KeyPhase::Down,
        KeyEventKind::KeyUp => KeyPhase::Up,
        KeyEventKind::Char => KeyPhase::Char,
    };
    // Raw CEF events may carry Cocoa key identifiers (including private-use arrow
    // codes). Only Char represents text, and Enter's carriage return is intentional.
    let text = if phase == KeyPhase::Char {
        char::from_u32(u32::from(event.character))
            .filter(|ch| *ch == '\r' || !ch.is_control())
            .map(|ch| ch.to_string())
    } else {
        None
    };
    InputEvent::Key {
        phase,
        key_code: u32::try_from(event.windows_key_code).unwrap_or(0),
        text,
        modifiers: proto_modifiers(event.modifiers),
    }
}

/// A press and its optional layout-translated text on the sequenced input stream.
/// Keep the entire string together until Chromium needs native UTF-16 units.
pub fn key_down_inputs(
    down: &KeyEvent,
    text: Option<&str>,
) -> impl Iterator<Item = InputEvent> + use<> {
    let character = text.map(|text| InputEvent::Key {
        phase: KeyPhase::Char,
        key_code: u32::try_from(down.windows_key_code).unwrap_or(0),
        text: Some(text.to_owned()),
        modifiers: proto_modifiers(down.modifiers),
    });
    let press = key_input(&KeyEvent {
        kind: KeyEventKind::RawKeyDown,
        ..*down
    });
    std::iter::once(press).chain(character)
}

fn scale_milli(scale: f32) -> u32 {
    (scale.max(0.5) * 1000.0).round() as u32
}

fn device_px(points: f32, scale: f32) -> u32 {
    (points.max(1.0) * scale.max(0.5)).round().max(1.0) as u32
}

/// One page of the host, as a desktop web view drives it.
pub struct HostView {
    sink: Arc<PageSink>,
    /// The session the page lives in, kept alive while the view is.
    live: Weak<Live>,
    /// Dropping the view leaves the page running (an observer, or [`HostView::detach`]).
    detach: AtomicBool,
}

impl std::fmt::Debug for HostView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostView")
            .field("page", &self.sink.page)
            .field("generation", &self.sink.generation)
            .finish_non_exhaustive()
    }
}

impl Drop for HostView {
    fn drop(&mut self) {
        if lock(&self.sink.closed).is_none() {
            let handle = lock(&self.sink.handle).take();
            if let Some(handle) = handle {
                if self.detach.load(Ordering::Acquire) {
                    drop(handle);
                } else {
                    // Explicit: dropping a handle only detaches, and the page would live on.
                    let _ = handle.close();
                }
            }
        }
        if let Some(live) = self.live.upgrade() {
            lock(&live.router.pages).remove(&self.sink.page);
        }
    }
}

impl HostView {
    fn create(live: &Arc<Live>, request: ViewRequest) -> Result<Self, WebError> {
        let scale = request.scale.max(1.0);
        let handle = live
            .proxy
            .create_page(PageRequest {
                url: request.url,
                profile: request.profile,
                policy: request.policy,
                width: device_px(request.bounds.width, scale),
                height: device_px(request.bounds.height, scale),
                scale_milli: scale_milli(scale),
            })
            .map_err(proxy_error)?;
        Ok(Self::from_handle(live, handle, request.bounds, scale))
    }

    /// A view of the existing page `page`, controlled by this client, when `live`'s host is the
    /// process `expected`. The view takes the page's current size.
    fn attach(
        live: &Arc<Live>,
        expected: ProcessIncarnation,
        page: PageId,
        bounds: crate::Rect,
        scale: f32,
    ) -> Result<Self, ReattachError> {
        live.check_incarnation(expected)?;
        let scale = scale.max(1.0);
        let handle = live.proxy.attach(page, conn_web_proto::Role::Controller)?;
        let view = Self::from_handle(live, handle, bounds, scale);
        view.set_size(bounds.width, bounds.height, scale);
        Ok(view)
    }

    /// A view watching the existing page `page` as an observer, when `live`'s host is the process
    /// `expected`. Its size is the page's.
    fn observe(
        live: &Arc<Live>,
        expected: ProcessIncarnation,
        page: PageId,
    ) -> Result<Self, ReattachError> {
        live.check_incarnation(expected)?;
        let handle = live.proxy.attach(page, conn_web_proto::Role::Observer)?;
        let frame = handle.snapshot().and_then(|snapshot| snapshot.frame);
        let scale = frame.map_or(1.0, |f| (f.scale_milli as f32 / 1000.0).max(1.0));
        let (width, height) = frame.map_or((1.0, 1.0), |f| {
            (f.width as f32 / scale, f.height as f32 / scale)
        });
        let bounds = crate::Rect {
            x: 0.0,
            y: 0.0,
            width,
            height,
        };
        let view = Self::from_handle(live, handle, bounds, scale);
        // Dropping an observer leaves the page to its controller.
        view.detach.store(true, Ordering::Release);
        Ok(view)
    }

    fn from_handle(live: &Arc<Live>, handle: PageHandle, bounds: crate::Rect, scale: f32) -> Self {
        let request = (bounds, scale);
        let client = handle.client();
        let transport_client = client.clone();
        let (cdp, cdp_events) = CdpHandle::with_transport(Arc::new(
            move |method: String, params: Value, reply: CdpReply| {
                let client = transport_client.clone();
                // A CDP request waits for the host; it never runs on the caller's thread.
                let spawned = std::thread::Builder::new()
                    .name("conn-cef-host-cdp".into())
                    .spawn(move || reply(cdp_result(client.cdp(&method, params))));
                if spawned.is_err() {
                    tracing::warn!("could not start a CDP request thread");
                }
            },
        ));
        let sink = Arc::new(PageSink {
            page: handle.id(),
            generation: live.generation,
            client,
            handle: Mutex::new(Some(handle)),
            devtools: Mutex::new(None),
            devtools_frame: Mutex::new(None),
            callbacks: Mutex::new(Callbacks::default()),
            paused: Mutex::new(Some(VecDeque::new())),
            latest_frame: Mutex::new(None),
            frame_generation: AtomicU64::new(0),
            page_state_generation: AtomicU64::new(1),
            last_revision: AtomicU64::new(0),
            last_url: Mutex::new(String::new()),
            last_hidden_check: Mutex::new(None),
            hidden: AtomicBool::new(false),
            hidden_mode: Mutex::new(HiddenMode::Suspend),
            load_error: Mutex::new(None),
            load_count: AtomicU32::new(0),
            document: Mutex::new(Document::default()),
            held_script: Mutex::new(None),
            cdp,
            cdp_events,
            interception: Mutex::new(Interception::default()),
            tokens: Mutex::new(HashMap::new()),
            closed: Mutex::new(None),
            focus: Mutex::new(None),
            size: Mutex::new((
                request.0.width.round() as i32,
                request.0.height.round() as i32,
                request.1,
            )),
        });
        if let Some(snapshot) = sink.client.snapshot() {
            *lock(&sink.document) = Document {
                id: snapshot.document,
                url: snapshot.url.clone(),
                origin: snapshot.origin.clone(),
            };
        }
        live.router.register(&sink);
        Self {
            sink,
            live: Arc::downgrade(live),
            detach: AtomicBool::new(false),
        }
    }

    /// The page.
    #[must_use]
    pub fn page_id(&self) -> PageId {
        self.sink.page
    }

    /// The generation of the session the page lives in.
    #[must_use]
    pub fn host_generation(&self) -> u64 {
        self.sink.generation
    }

    /// The host process the page lives in, while its session runs.
    #[must_use]
    pub fn host_incarnation(&self) -> Option<ProcessIncarnation> {
        self.live.upgrade().and_then(|live| live.incarnation)
    }

    /// The page's committed document and navigation sequence as last reported: the pair a later
    /// Conn compares to tell whether the page still shows the document it knew.
    #[must_use]
    pub fn navigation(&self) -> Option<(Option<DocumentId>, u64)> {
        self.snapshot()
            .map(|snapshot| (snapshot.document, snapshot.nav_seq))
    }

    /// A cloneable handle on the page's commands.
    #[must_use]
    pub fn client(&self) -> PageClient {
        self.sink.client.clone()
    }

    /// Delivers the events that arrived before the owner wired its callbacks, then every later
    /// one as it comes. Call once, after the `on_*` registrations.
    pub fn resume_events(&self) {
        self.sink.resume();
    }

    /// Why the page closed, once it has (the host closed it, it crashed, or the host died).
    #[must_use]
    pub fn closed(&self) -> Option<CloseReason> {
        *lock(&self.sink.closed)
    }

    /// Closes the page in the host now.
    pub fn close(self) {
        drop(self);
    }

    /// Discards the page at once to reclaim memory.
    pub fn evict(self) {
        let handle = lock(&self.sink.handle).take();
        if let Some(handle) = handle {
            let _ = handle.evict();
        }
    }

    /// Lets the page outlive the view: the host keeps it, detached.
    pub fn detach(self) {
        self.detach.store(true, Ordering::Release);
    }

    fn snapshot(&self) -> Option<Arc<PageSnapshot>> {
        self.sink.client.snapshot()
    }

    fn send(&self, result: Result<(), ProxyError>) {
        if let Err(err) = result {
            tracing::debug!("a command for a CEF host page failed: {err}");
        }
    }

    /// Updates the viewport in logical points and the device scale factor.
    pub fn set_size(&self, width: f32, height: f32, scale: f32) {
        let scale = scale.max(1.0);
        *lock(&self.sink.size) = (width.round() as i32, height.round() as i32, scale);
        self.send(self.sink.client.resize(
            device_px(width, scale),
            device_px(height, scale),
            scale_milli(scale),
        ));
    }

    /// The viewport `(width, height)` in logical points.
    #[must_use]
    pub fn size(&self) -> (i32, i32) {
        let (width, height, _) = *lock(&self.sink.size);
        (width, height)
    }

    /// The device scale factor.
    #[must_use]
    pub fn scale(&self) -> f32 {
        lock(&self.sink.size).2
    }

    /// Navigates the main frame to `url`.
    pub fn load_url(&self, url: &str) {
        self.send(self.sink.client.navigate(url));
    }

    /// Goes back in history.
    pub fn go_back(&self) {
        self.send(self.sink.client.go_back());
    }

    /// Goes forward in history.
    pub fn go_forward(&self) {
        self.send(self.sink.client.go_forward());
    }

    /// Reloads the page.
    pub fn reload(&self) {
        self.send(self.sink.client.reload());
    }

    /// The committed URL.
    #[must_use]
    pub fn url(&self) -> String {
        self.snapshot().map_or_else(
            || lock(&self.sink.document).url.clone(),
            |snapshot| snapshot.url.clone(),
        )
    }

    /// The document title. Page-controlled: never trust it.
    #[must_use]
    pub fn title(&self) -> String {
        self.snapshot()
            .map(|snapshot| snapshot.title.clone())
            .unwrap_or_default()
    }

    /// The committed document's origin.
    #[must_use]
    pub fn origin(&self) -> Option<String> {
        self.snapshot()
            .and_then(|snapshot| snapshot.origin.clone())
            .or_else(|| lock(&self.sink.document).origin.clone())
    }

    /// The committed document and its origin.
    #[must_use]
    pub fn document(&self) -> Option<(DocumentId, String)> {
        let committed = lock(&self.sink.document).clone();
        let (id, origin) = match self.snapshot() {
            // A commit is pushed before the snapshot that shows it.
            Some(snapshot) if snapshot.document >= committed.id => {
                (snapshot.document, snapshot.origin.clone())
            }
            _ => (committed.id, committed.origin),
        };
        Some((id?, origin?))
    }

    /// Whether history can go back.
    #[must_use]
    pub fn can_go_back(&self) -> bool {
        self.snapshot().is_some_and(|s| s.can_go_back)
    }

    /// Whether history can go forward.
    #[must_use]
    pub fn can_go_forward(&self) -> bool {
        self.snapshot().is_some_and(|s| s.can_go_forward)
    }

    /// Whether the page is loading.
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.snapshot()
            .is_some_and(|s| matches!(s.loading, conn_web_proto::LoadingState::Loading { .. }))
    }

    /// How many main-frame loads finished.
    #[must_use]
    pub fn load_count(&self) -> u32 {
        self.sink.load_count.load(Ordering::Acquire)
    }

    /// The newest frame's generation (0 before the first).
    #[must_use]
    pub fn frame_generation(&self) -> u64 {
        self.sink.frame_generation.load(Ordering::Acquire)
    }

    /// A copy of the newest frame if it is newer than `last_generation`.
    #[must_use]
    pub fn frame_if_newer(&self, last_generation: u64) -> Option<FrameSnapshot> {
        lock(&self.sink.latest_frame)
            .as_ref()
            .filter(|frame| frame.generation > last_generation)
            .cloned()
    }

    /// The newest frame, moved out, if it is newer than `last_generation`.
    #[must_use]
    pub fn take_frame_if_newer(&self, last_generation: u64) -> Option<FrameSnapshot> {
        let mut latest = lock(&self.sink.latest_frame);
        if latest
            .as_ref()
            .is_some_and(|frame| frame.generation > last_generation)
        {
            latest.take()
        } else {
            None
        }
    }

    /// A copy of the newest frame.
    #[must_use]
    pub fn latest_frame(&self) -> Option<FrameSnapshot> {
        self.frame_if_newer(0)
    }

    /// Counts changes of the page's title, address, loading and history state.
    #[must_use]
    pub fn page_state_generation(&self) -> u64 {
        self.sink.page_state_generation.load(Ordering::Acquire)
    }

    /// Sets the most frames per second the page paints.
    pub fn set_frame_rate(&self, frames_per_second: i32) {
        let fps = u32::try_from(frames_per_second.clamp(1, crate::MAX_FRAME_RATE)).unwrap_or(1);
        self.send(self.sink.client.set_frame_rate(fps));
    }

    /// The cursor the page asks for.
    #[must_use]
    pub fn cursor(&self) -> CursorKind {
        cursor_kind(self.sink.client.cursor())
    }

    /// Why the last main-frame load failed, until the next one starts.
    #[must_use]
    pub fn load_error(&self) -> Option<LoadError> {
        lock(&self.sink.load_error).clone()
    }

    /// Holds the main frame to `origin`, or lifts the hold.
    pub fn set_navigation_origin(&self, origin: Option<String>) {
        self.send(self.sink.client.set_navigation_origin(origin.as_deref()));
    }

    /// Opens (or refreshes) the page's DevTools companion, inspecting the element at
    /// `inspect_at` (view points). [`DevToolsEvent::Attached`] follows.
    pub fn show_dev_tools(&self, inspect_at: Option<(i32, i32)>) {
        let at = inspect_at.map(|(x, y)| (x as f32, y as f32));
        self.send(self.sink.client.open_devtools(at));
    }

    /// Closes the DevTools companion.
    pub fn close_dev_tools(&self) {
        self.send(self.sink.client.close_devtools());
    }

    /// Whether DevTools are open.
    #[must_use]
    pub fn has_dev_tools(&self) -> bool {
        self.snapshot().is_some_and(|s| s.devtools_open) || lock(&self.sink.devtools).is_some()
    }

    /// The companion's newest frame, moved out.
    #[must_use]
    pub fn take_devtools_frame(&self) -> Option<FrameSnapshot> {
        lock(&self.sink.devtools_frame).take()
    }

    /// Commands of the DevTools companion, while it exists.
    #[must_use]
    pub fn devtools_client(&self) -> Option<PageClient> {
        lock(&self.sink.devtools).as_ref().map(PageHandle::client)
    }

    /// Resizes the DevTools companion.
    pub fn set_devtools_size(&self, width: f32, height: f32, scale: f32) {
        if let Some(client) = self.devtools_client() {
            let scale = scale.max(1.0);
            self.send(client.resize(
                device_px(width, scale),
                device_px(height, scale),
                scale_milli(scale),
            ));
        }
    }

    /// Runs `code` in the committed document's main world, without waiting for it.
    pub fn execute_javascript(&self, code: &str) {
        self.execute_in_document(|_| code.to_owned());
    }

    /// Runs the code `make` gives for the committed document in that document's main world,
    /// without waiting for it.
    pub fn execute_in_document(&self, make: impl FnOnce(DocumentId) -> String) {
        let Some((document, origin)) = self.document() else {
            return;
        };
        self.sink
            .run_script(document, origin, make(document), Box::new(|| {}));
    }

    /// Runs `code` once in the main world of the page's document at `origin`, and calls
    /// `completed` when it ran to its end. The host reports a document's load and its commit on
    /// separate paths, so the load can arrive first: until a document of `origin` commits, the
    /// view holds the script (one; a later one replaces it). When the script cannot run or does
    /// not complete, `completed` is dropped without a call.
    pub fn execute_in_origin(
        &self,
        origin: &str,
        code: &str,
        completed: impl FnOnce() + Send + 'static,
    ) {
        let script = HeldScript {
            origin: origin.to_owned(),
            code: code.to_owned(),
            completed: Box::new(completed),
        };
        // Under the slot's lock: a commit stores its document before it looks here, and a close
        // its reason, so neither can slip between the check and the hold.
        let mut held = lock(&self.sink.held_script);
        if self.closed().is_some() {
            return;
        }
        let document = lock(&self.sink.document).clone();
        match document.id {
            Some(id) if document.origin.as_deref() == Some(origin) => {
                drop(held);
                self.sink
                    .run_script(id, script.origin, script.code, script.completed);
            }
            _ => {
                let replaced = held.replace(script);
                drop(held);
                drop(replaced);
            }
        }
    }

    /// Hides or shows the page.
    pub fn set_hidden(&self, hidden: bool) {
        self.sink.hidden.store(hidden, Ordering::Release);
        let mode = *lock(&self.sink.hidden_mode);
        self.send(self.sink.client.set_visible(!hidden, to_proto_hidden(mode)));
    }

    /// Sets what hiding does to the page.
    pub fn set_hidden_mode(&self, mode: HiddenMode) {
        *lock(&self.sink.hidden_mode) = mode;
        if self.is_hidden() {
            self.send(self.sink.client.set_visible(false, to_proto_hidden(mode)));
        }
    }

    /// What hiding does to the page.
    #[must_use]
    pub fn hidden_mode(&self) -> HiddenMode {
        *lock(&self.sink.hidden_mode)
    }

    /// Whether the page is hidden.
    #[must_use]
    pub fn is_hidden(&self) -> bool {
        self.sink.hidden.load(Ordering::Acquire)
    }

    /// Sends one event on the page's sequenced input stream.
    pub fn input(&self, event: InputEvent) {
        if let Err(err) = self.sink.client.input(event) {
            tracing::debug!("input for a CEF host page failed: {err}");
        }
    }

    /// Gives the page keyboard focus, or takes it. Nothing is sent when the page already has
    /// that focus state as far as this view knows ([`Self::note_page_focus`]), so a handover
    /// never sends a synthetic blur or focus.
    pub fn set_focus(&self, focused: bool) {
        let mut focus = lock(&self.sink.focus);
        if *focus == Some(focused) {
            return;
        }
        if self
            .sink
            .client
            .input(InputEvent::Focus { focused })
            .is_ok()
        {
            *focus = Some(focused);
        }
    }

    /// Records the page's keyboard focus state without sending anything, as when this view
    /// takes over a page another Conn left focused.
    pub fn note_page_focus(&self, focused: bool) {
        *lock(&self.sink.focus) = Some(focused);
    }

    /// Takes control of the page under a new epoch, revoking the current controller (it gets
    /// `ControlRevoked` and stays an observer). No focus change is sent. Blocking (one request).
    ///
    /// # Errors
    ///
    /// [`ReattachError::UnknownPage`] when the host no longer holds the page, else the host's
    /// refusal (a read-only session: `NotController`) or a transport error.
    pub fn promote_to_controller(&self) -> Result<conn_web_proto::ControllerEpoch, ReattachError> {
        if self.closed().is_some() {
            return Err(ReattachError::UnknownPage);
        }
        let epoch = self.sink.client.promote_to_controller()?;
        // The view is the page's controller now: dropping it closes the page, as for any
        // controller's view, unless it is detached.
        self.detach.store(false, Ordering::Release);
        Ok(epoch)
    }

    /// Freezes the page's outbound input, edit commands and CDP, waits until every input
    /// already sent is acknowledged or refused, and seals the host's input at the last
    /// acknowledged one, which it returns. Blocking, at most `timeout`.
    ///
    /// # Errors
    ///
    /// As [`PageClient::freeze_and_seal_input`]; the input stays frozen.
    pub fn freeze_and_seal_input(
        &self,
        timeout: Duration,
    ) -> Result<conn_web_proto::InputSeq, WebError> {
        self.sink
            .client
            .freeze_and_seal_input(timeout)
            .map_err(proxy_error)
    }

    /// Takes the page's control back under a new epoch after a handover that did not happen,
    /// and reopens its input. Blocking (one request).
    ///
    /// # Errors
    ///
    /// As [`PageClient::reclaim_controller_and_unfreeze`]; the input stays frozen.
    pub fn reclaim_controller_and_unfreeze(
        &self,
    ) -> Result<conn_web_proto::ControllerEpoch, WebError> {
        self.sink
            .client
            .reclaim_controller_and_unfreeze()
            .map_err(proxy_error)
    }

    /// Replays one input event the outgoing controller sent, at most once per `replay`.
    ///
    /// # Errors
    ///
    /// As [`PageClient::replay_input`].
    pub fn replay_input(
        &self,
        event: InputEvent,
        replay: conn_web_proto::ReplayId,
    ) -> Result<conn_web_proto::InputSeq, WebError> {
        self.sink
            .client
            .replay_input(event, replay)
            .map_err(proxy_error)
    }

    /// Replays one edit command the outgoing controller sent, at most once per `replay`.
    ///
    /// # Errors
    ///
    /// As [`PageClient::replay_edit_command`].
    pub fn replay_edit_command(
        &self,
        command: conn_web_proto::EditCommand,
        replay: conn_web_proto::ReplayId,
    ) -> Result<conn_web_proto::InputSeq, WebError> {
        self.sink
            .client
            .replay_edit_command(command, replay)
            .map_err(proxy_error)
    }

    /// Lets the host forget a finished handover's replay ids for this page. Blocking.
    ///
    /// # Errors
    ///
    /// As [`PageClient::finalize_handover_replay`].
    pub fn finalize_handover_replay(&self, handover_nonce: u64) -> Result<(), WebError> {
        self.sink
            .client
            .finalize_handover_replay(handover_nonce)
            .map_err(proxy_error)
    }

    /// A pointer move (or leave) in view points.
    pub fn send_mouse_move(&self, x: i32, y: i32, modifiers: Modifiers, mouse_leave: bool) {
        self.input(InputEvent::Pointer {
            phase: if mouse_leave {
                PointerPhase::Leave
            } else {
                PointerPhase::Move
            },
            x: x as f32,
            y: y as f32,
            modifiers: proto_modifiers(modifiers),
        });
    }

    fn button(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        clicks: i32,
        modifiers: Modifiers,
        down: bool,
    ) {
        self.input(InputEvent::Button {
            button: proto_button(button),
            down,
            clicks: u8::try_from(clicks.clamp(1, 255)).unwrap_or(1),
            x: x as f32,
            y: y as f32,
            modifiers: proto_modifiers(modifiers),
        });
    }

    /// A button press in view points.
    pub fn send_mouse_down(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        click_count: i32,
        modifiers: Modifiers,
    ) {
        self.button(x, y, button, click_count, modifiers, true);
    }

    /// A button release in view points.
    pub fn send_mouse_up(
        &self,
        x: i32,
        y: i32,
        button: MouseButton,
        click_count: i32,
        modifiers: Modifiers,
    ) {
        self.button(x, y, button, click_count, modifiers, false);
    }

    /// A wheel scroll in view points.
    pub fn send_mouse_wheel(&self, x: i32, y: i32, dx: i32, dy: i32, modifiers: Modifiers) {
        self.send_precise_mouse_wheel(x, y, dx, dy, modifiers);
    }

    /// A precise trackpad scroll in view points.
    pub fn send_precise_mouse_wheel(&self, x: i32, y: i32, dx: i32, dy: i32, modifiers: Modifiers) {
        self.input(InputEvent::Wheel {
            x: x as f32,
            y: y as f32,
            delta_x: dx as f32,
            delta_y: dy as f32,
            modifiers: proto_modifiers(modifiers),
        });
    }

    /// A keyboard event.
    pub fn send_key_event(&self, event: KeyEvent) {
        self.input(key_input(&event));
    }

    /// Committed IME text.
    pub fn insert_text(&self, text: &str) {
        self.input(InputEvent::ImeCommit {
            text: text.to_owned(),
        });
    }

    /// Host pages take keys as sequenced input, never as a side-channel CDP command: always
    /// `false`, so callers send [`Self::send_key_event`].
    #[must_use]
    pub fn send_cdp_fire_and_forget(&self, _method: &str, _params: Value) -> bool {
        false
    }

    /// Runs an edit command in the focused frame.
    pub fn execute_edit_command(&self, command: EditCommand) {
        let command = match command {
            EditCommand::Copy => conn_web_proto::EditCommand::Copy,
            EditCommand::Cut => conn_web_proto::EditCommand::Cut,
            EditCommand::Paste => conn_web_proto::EditCommand::Paste,
            EditCommand::SelectAll => conn_web_proto::EditCommand::SelectAll,
            EditCommand::Undo => conn_web_proto::EditCommand::Undo,
            EditCommand::Redo => conn_web_proto::EditCommand::Redo,
        };
        self.send(self.sink.client.execute_edit_command(command).map(drop));
    }

    /// The page's CDP channel, while it is open. Subscribe to event domains with
    /// [`Self::cdp_subscribe`].
    #[must_use]
    pub fn cdp(&self) -> Option<CdpHandle> {
        self.closed().is_none().then(|| self.sink.cdp.clone())
    }

    /// Chooses which CDP event domains reach [`Self::cdp`]'s listeners.
    pub fn cdp_subscribe(&self, domains: &[&str]) {
        self.send(self.sink.client.cdp_subscribe(domains.iter().copied()));
    }

    /// Registers a token-carrying document-start script; its tokens reach
    /// [`Self::on_document_token`].
    pub fn register_script_template(&self, template: ScriptTokenTemplate) {
        self.send(self.sink.client.register_script_template(template));
    }

    /// The agent's handle on the page.
    #[must_use]
    pub fn control(&self) -> Option<HostPageControl> {
        self.closed().is_none().then(|| HostPageControl {
            sink: Arc::clone(&self.sink),
        })
    }

    /// The token `template` received in the committed document, if it received one there. A
    /// document the template does not match (not HTTPS, say) has none, so an older token never
    /// counts for it.
    #[must_use]
    pub fn document_token(&self, template: &str) -> Option<String> {
        let (document, _) = self.document()?;
        lock(&self.sink.tokens)
            .get(template)
            .filter(|(held, _)| *held == document)
            .map(|(_, token)| token.clone())
    }

    /// Whether the committed document is credential-locked.
    #[must_use]
    pub fn credential_locked(&self) -> bool {
        self.sink.client.credential_locked()
    }

    /// Answers a dialog from [`Self::on_dialog`].
    pub fn reply_dialog(
        &self,
        dialog: conn_web_proto::DialogId,
        accept: bool,
        text: Option<String>,
    ) {
        self.send(self.sink.client.reply_dialog(dialog, accept, text));
    }

    /// Answers a picker from [`Self::on_picker`]; empty `paths` cancels it.
    pub fn reply_picker(&self, picker: conn_web_proto::PickerId, paths: Vec<String>) {
        self.send(self.sink.client.reply_picker(picker, paths));
    }

    /// Called (on the session's threads) when a new frame is ready or the page's state changed.
    pub fn on_frame(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.sink.callbacks().frame = Some(Arc::new(callback));
    }

    /// Called when the main frame starts a new document, with its URL.
    pub fn on_load_start(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        self.sink.callbacks().load_start = Some(Arc::new(callback));
    }

    /// Called when the main frame's address changes, same-document changes included. An address
    /// that changed before the callback was registered (a reattached page's live `#/...` route,
    /// say) is delivered on the next tick.
    pub fn on_address_change(&self, callback: impl Fn(&str) + Send + Sync + 'static) {
        self.sink.callbacks().address_change = Some(Arc::new(callback));
        // The next tick looks at the newest snapshot again, whatever its revision.
        self.sink.last_revision.store(u64::MAX, Ordering::Release);
    }

    /// Called for each response that may carry Laravel Toolbar data.
    pub fn on_toolbar_response(&self, callback: impl Fn(ToolbarResponse) + Send + Sync + 'static) {
        self.sink.callbacks().toolbar_response = Some(Arc::new(callback));
    }

    /// Called when the main frame finishes loading, with its URL and HTTP status.
    pub fn on_load_end(&self, callback: impl Fn(&str, i32) + Send + Sync + 'static) {
        self.sink.callbacks().load_end = Some(Arc::new(callback));
    }

    /// Called when a frame's navigation fails.
    pub fn on_load_error(&self, callback: impl Fn(&LoadError, bool) + Send + Sync + 'static) {
        self.sink.callbacks().load_error = Some(Arc::new(callback));
    }

    /// Called when the page opens or dismisses its right-click menu.
    pub fn on_context_menu(&self, callback: impl Fn(ContextMenuEvent) + Send + Sync + 'static) {
        self.sink.callbacks().context_menu = Some(Arc::new(callback));
    }

    /// Called when the page asks for a new tab.
    pub fn on_open_tab(&self, callback: impl Fn(NewTabRequest) + Send + Sync + 'static) {
        self.sink.callbacks().open_tab = Some(Arc::new(callback));
    }

    /// Called with the committed document's favicon: its URL and the PNG.
    pub fn on_favicon(&self, callback: impl Fn(&str, Vec<u8>) + Send + Sync + 'static) {
        self.sink.callbacks().favicon = Some(Arc::new(callback));
    }

    /// Called when a new document commits, with its id (they rise in a session) and its URL. The
    /// host reports a document's load on another path, so its load can start and end before this.
    pub fn on_document_commit(&self, callback: impl Fn(DocumentId, &str) + Send + Sync + 'static) {
        self.sink.callbacks().document_commit = Some(Arc::new(callback));
    }

    /// Called with console messages the page's console rules forward.
    pub fn on_console_message(&self, callback: impl Fn(&str) -> bool + Send + Sync + 'static) {
        self.sink.callbacks().console_message = Some(Arc::new(callback));
    }

    /// Called with a JavaScript dialog the owner must answer ([`Self::reply_dialog`]). Without a
    /// callback, dialogs are cancelled.
    pub fn on_dialog(&self, callback: impl Fn(DialogRequest) + Send + Sync + 'static) {
        self.sink.callbacks().dialog = Some(Arc::new(callback));
    }

    /// Called with a picker the owner must answer ([`Self::reply_picker`]): uploads the agent
    /// does not hold, and every download's save picker. Without a callback, pickers are
    /// cancelled.
    pub fn on_picker(&self, callback: impl Fn(PickerRequest) + Send + Sync + 'static) {
        self.sink.callbacks().picker = Some(Arc::new(callback));
    }

    /// Called with each token a registered script template received.
    pub fn on_document_token(&self, callback: impl Fn(DocumentToken) + Send + Sync + 'static) {
        self.sink.callbacks().document_token = Some(Arc::new(callback));
    }

    /// Called when the DevTools companion attaches, paints or closes.
    pub fn on_devtools(&self, callback: impl Fn(DevToolsEvent) + Send + Sync + 'static) {
        self.sink.callbacks().devtools = Some(Arc::new(callback));
    }

    /// Called once when the page closes: the host closed it, it crashed, or the host died.
    pub fn on_closed(&self, callback: impl Fn(CloseReason) + Send + Sync + 'static) {
        self.sink.callbacks().closed = Some(Arc::new(callback));
    }
}

fn to_proto_hidden(mode: HiddenMode) -> conn_web_proto::HiddenMode {
    match mode {
        HiddenMode::Suspend => conn_web_proto::HiddenMode::Suspend,
        HiddenMode::KeepRunning => conn_web_proto::HiddenMode::KeepRunning,
    }
}

fn proxy_error(err: ProxyError) -> WebError {
    match err {
        ProxyError::Disconnected | ProxyError::HostShutdown(_) => WebError::NotRunning,
        ProxyError::Rejected(reason) => {
            WebError::Runtime(format!("the CEF host refused: {reason:?}"))
        }
        other => WebError::Runtime(other.to_string()),
    }
}

fn cdp_result(result: Result<CdpOutcome, ProxyError>) -> Result<Value, String> {
    match result {
        Ok(CdpOutcome::Ok { result }) => Ok(result),
        Ok(CdpOutcome::Error { message, .. }) => Err(message),
        Err(ProxyError::Rejected(conn_web_proto::RejectReason::CredentialLocked)) => {
            Err("The page is credential-locked.".to_owned())
        }
        Err(err) => Err(err.to_string()),
    }
}

/// An agent's handle on a host page: its CDP channel, the dialogs and upload pickers held for it,
/// its credential lock and the atomic credential fill. Cloneable and usable from any thread.
#[derive(Clone)]
pub struct HostPageControl {
    sink: Arc<PageSink>,
}

impl std::fmt::Debug for HostPageControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostPageControl")
            .field("page", &self.sink.page)
            .finish_non_exhaustive()
    }
}

/// The JavaScript dialog type names agents see.
fn dialog_info(dialog: &DialogRequest) -> JsDialogInfo {
    let (dialog_type, message, default_value) = match &dialog.kind {
        DialogKind::Alert { message } => ("alert", message.clone(), String::new()),
        DialogKind::Confirm { message } => ("confirm", message.clone(), String::new()),
        DialogKind::Prompt {
            message,
            default_text,
        } => ("prompt", message.clone(), default_text.clone()),
        DialogKind::BeforeUnload { .. } => ("beforeunload", String::new(), String::new()),
    };
    JsDialogInfo {
        dialog_type: dialog_type.to_owned(),
        message,
        default_value,
    }
}

impl HostPageControl {
    /// The page.
    #[must_use]
    pub fn page_id(&self) -> PageId {
        self.sink.page
    }

    /// The generation of the session the page lives in.
    #[must_use]
    pub fn host_generation(&self) -> u64 {
        self.sink.generation
    }

    /// Whether the page closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        lock(&self.sink.closed).is_some()
    }

    /// The page's CDP channel.
    #[must_use]
    pub fn cdp(&self) -> CdpHandle {
        self.sink.cdp.clone()
    }

    /// The newest snapshot the host pushed: the lock, the URL and origin, never asking the page.
    #[must_use]
    pub fn snapshot(&self) -> Option<Arc<PageSnapshot>> {
        self.sink.client.snapshot()
    }

    /// Whether the committed document is credential-locked; `None` when the page is closed or
    /// the host sent no state yet, so callers fail closed.
    #[must_use]
    pub fn credential_locked(&self) -> Option<bool> {
        if self.is_closed() {
            return None;
        }
        self.snapshot().map(|snapshot| snapshot.credential_locked)
    }

    /// Writes `value` into the committed document through the host's atomic fill: the host
    /// checks that the document is still committed at `expected_origin` where the value is
    /// inserted, never a script.
    ///
    /// # Errors
    ///
    /// A message when the page has no committed document or the host refused.
    pub fn fill_credential(
        &self,
        expected_origin: &str,
        field: CredentialField,
        target: CredentialTarget,
        value: CredentialSecret,
        lock_document: bool,
    ) -> Result<FillCredentialOutcome, String> {
        let snapshot = self.snapshot().ok_or("The page is not open.")?;
        let document = snapshot.document.ok_or("The page has no document yet.")?;
        if snapshot.origin.as_deref() != Some(expected_origin) {
            return Ok(FillCredentialOutcome::OriginMismatch);
        }
        self.fill_document(
            document,
            expected_origin,
            field,
            target,
            value,
            lock_document,
        )
    }

    /// [`Self::fill_credential`] into `document` exactly, which must still be committed at
    /// `expected_origin`.
    ///
    /// # Errors
    ///
    /// A message when the host refused.
    pub fn fill_document(
        &self,
        document: DocumentId,
        expected_origin: &str,
        field: CredentialField,
        target: CredentialTarget,
        value: CredentialSecret,
        lock_document: bool,
    ) -> Result<FillCredentialOutcome, String> {
        if self.is_closed() {
            return Err("The page is closed.".into());
        }
        self.sink
            .client
            .fill_credential(
                document,
                expected_origin,
                field,
                target,
                value,
                lock_document,
            )
            .map_err(|err| err.to_string())
    }

    /// Holds JavaScript dialogs for the agent, or lets them reach the user.
    pub fn set_intercept_dialogs(&self, intercept: bool) {
        let released = {
            let mut interception = lock(&self.sink.interception);
            interception.dialogs = intercept;
            if intercept {
                None
            } else {
                interception.dialog.take()
            }
        };
        // One held when interception ends goes to the user.
        if let Some(dialog) = released {
            self.sink.dialog(dialog);
        }
    }

    /// The held dialog.
    #[must_use]
    pub fn pending_js_dialog(&self) -> Option<JsDialogInfo> {
        lock(&self.sink.interception)
            .dialog
            .as_ref()
            .map(dialog_info)
    }

    /// Answers the held dialog. `false` when none is held.
    pub fn handle_js_dialog(&self, accept: bool, prompt_text: Option<&str>) -> bool {
        let dialog = lock(&self.sink.interception).dialog.take();
        let Some(dialog) = dialog else {
            return false;
        };
        let answered = self
            .sink
            .client
            .reply_dialog(dialog.id, accept, prompt_text.map(str::to_owned))
            .is_ok();
        self.sink.dialog_changed();
        answered
    }

    /// Holds upload pickers (never a download's save picker) for the agent.
    pub fn set_intercept_file_dialogs(&self, intercept: bool) {
        let released = {
            let mut interception = lock(&self.sink.interception);
            interception.files = intercept;
            if intercept {
                None
            } else {
                interception.picker.take()
            }
        };
        if let Some(picker) = released {
            self.sink.picker(picker);
        }
    }

    /// The held upload picker.
    #[must_use]
    pub fn pending_file_chooser(&self) -> Option<crate::FileChooserInfo> {
        lock(&self.sink.interception)
            .picker
            .as_ref()
            .map(|picker| crate::FileChooserInfo {
                multiple: picker.mode == PickerMode::OpenMultiple,
                accept: picker.accept_types.join(","),
            })
    }

    /// Answers the held upload picker (`paths` empty cancels it). `false` when none is held.
    pub fn resolve_file_chooser(&self, paths: &[String]) -> bool {
        let picker = lock(&self.sink.interception).picker.take();
        let Some(picker) = picker else {
            return false;
        };
        let answered = self
            .sink
            .client
            .reply_picker(picker.id, paths.to_vec())
            .is_ok();
        self.sink.dialog_changed();
        answered
    }

    /// Calls `callback` when a held dialog or picker comes or goes.
    pub fn on_dialog_change(&self, callback: impl Fn() + Send + Sync + 'static) {
        self.sink.callbacks().dialog_change = Some(Arc::new(callback));
    }
}

#[cfg(any(test, feature = "test-support"))]
#[path = "host_runtime_testing.rs"]
pub mod testing;

#[cfg(any(test, feature = "test-support"))]
#[path = "host_runtime_shared.rs"]
pub mod shared_host;

#[cfg(test)]
#[path = "host_runtime_tests.rs"]
mod tests;
