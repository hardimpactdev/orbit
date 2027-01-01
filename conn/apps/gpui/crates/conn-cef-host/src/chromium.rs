//! [`CefBackend`]: the Page Registry's engine on real Chromium (CEF), through `conn-web`'s safe
//! API. Every `unsafe` call lives in `conn-web`.
//!
//! - **Thread.** CEF runs on this process's main thread with an external message pump:
//!   [`PageBackend::poll_events`] pumps it, so the daemon loop drives Chromium between messages
//!   and paints. Nothing here blocks on a renderer.
//! - **Documents.** The registry's arm becomes the page's arm file (`conn_web::host_page`). The
//!   renderer claims it in the new document's main-world context before any page script runs
//!   and reports the binding: a random context nonce and the document's isolated-world seal.
//!   The registry names that commit ([`PageBackend::bind_document`]), and `ExecuteJs` is sent for
//!   exactly that nonce.
//! - **`ExecuteJs`, main world.** A renderer process message the renderer runs only if the
//!   frame's live main-world context is still the named one at the expected origin.
//! - **`ExecuteJs`, isolated world.** CDP `Page.createIsolatedWorld` and `Runtime.evaluate`,
//!   behind the document's seal (`conn_web::host_page::sealed_isolated_source`). The seal exists
//!   only in that document's non-main worlds, so the script runs there or nowhere: never in the
//!   main world, never in another document.
//! - **Timeouts.** A script whose answer does not arrive in `timeout_ms` is answered
//!   `Timeout`; a late answer is dropped. A renderer crash closes the page, which fails every
//!   pending request closed.
//! - **Document start.** Main-world templates run in the main frame. An isolated-world template
//!   cannot run at document start (CEF exposes no world creation), so it is not injected and
//!   receives no token.
//!
//! - **No native windows.** Every page's JavaScript dialogs (`alert`, `confirm`, `prompt`,
//!   `beforeunload`), file pickers and downloads are intercepted from the page's creation: they
//!   become [`BackendEvent::DialogOpened`] and [`BackendEvent::PickerOpened`] (a download is a
//!   [`conn_web_proto::PickerMode::Save`] picker), and CEF's callback waits in the view until
//!   [`PageBackend::answer_dialog`] or [`PageBackend::answer_picker`] answers it, once. A download
//!   continues to the chosen path with no Save panel; a cancelled one is released unexecuted and
//!   writes nothing. The process watches AppKit for windows from start to exit
//!   (`conn_web::native_windows`).
//!
//! - **DevTools, offscreen.** Pinned CEF refuses `show_dev_tools` for a windowless browser, and
//!   the host never opens a native window or a debugging port (`remote_debugging_port: None`,
//!   never `--remote-debugging-port`). A page's DevTools is a companion view on the bundled
//!   frontend ([`BrowserView::create_devtools_frontend`]) whose protocol traffic a
//!   [`DevToolsBridge`] multiplexes onto the page's own in-process DevTools session beside
//!   automation's CDP. Inspect converts the view point to document CSS coordinates
//!   (`Page.getLayoutMetrics`: scroll, page zoom, pinch), finds the node
//!   (`DOM.getNodeForLocation`), and once the frontend's DOM and Overlay agents are enabled hands
//!   it `Overlay.inspectNodeRequested` on the page's root session, which reveals the node in
//!   Elements. Automation's CDP events skip the frontend's child sessions.
//! - **Network policies.** A rule policy ([`RuleNetworkPolicy`]) is evaluated as an ordered rule
//!   list and its rules may be replaced for the view's life. A panel policy is
//!   [`PanelRules`]: the host's own derivation from the panel's two origins, including its
//!   Content-Security-Policy and its redirect rule; an unmounted panel may be mounted once
//!   ([`PanelRules::may_become`]). The view adds `worker-src blob:` and blanks scriptable XML
//!   documents for either, and a document without a response (`about:blank`) gets the policy
//!   from the renderer, which reads the page's current one from the arm's sidecar
//!   (`conn_web::host_page::write_inert_csp`).
//! - **Edit commands** run in the page's focused frame (`BrowserView::execute_edit_command`).
//! - **Favicons.** The view labels each icon with the generation and URL of the committed
//!   main-frame document that declared it, and reports it only if no other document committed
//!   before it arrived. The backend pairs commits with the renderer's bindings in order and names
//!   the bound document an icon belongs to only when that pairing is certain (`favicon`): it fails
//!   closed on overlapping commits, a mismatched or failed binding, and from a credential lock on,
//!   replaying nothing when the lock ends. The registry drops it unless that document is still
//!   committed and unlocked.
//! - **History.** The host runs Chromium without its back/forward cache, so going back or
//!   forward commits a new document with a new [`DocumentId`] instead of restoring one whose
//!   secrets were wiped and whose bindings the registry has retired.
//! - **Visibility.** `SetVisible` applies its [`HiddenMode`] before the visibility, so a hidden
//!   page switches mode in place; a page shown after hiding with `KeepRunning` paints at its own
//!   frame rate again (`SetFrameRate` while hidden takes effect then).
//! - **Page signals.** The cursor is polled each pump and reported on change, independently of
//!   the page-state generation; toolbar responses, main-frame load start and end, and every
//!   frame's load failure (`ERR_ABORTED` and subframes included) are reported as they happen.
//! - **Menus.** A right-click menu is held in the view and reported as
//!   [`BackendEvent::ContextMenuOpened`]; the registry's one answer runs or cancels it. Inspect is
//!   never run engine-side.
//!
//! - **Credential lock.** [`PageBackend::begin_credential_lock`] closes the page's CDP event gate
//!   (only `Page.domContentEventFired` and `Page.loadEventFired` pass, and every event is tagged
//!   with the gate's generation, so nothing from before a lock change is reported after it),
//!   drops the page's queued and in-flight `ExecuteJs` (held, pending and isolated-world steps)
//!   and its Inspect, and sends the seal ([`SEAL_COMMANDS`]) on the page's session without
//!   waiting. Each reply is collected from the pump; the page is sealed only when every command
//!   that must succeed did, within [`SEAL_TIMEOUT`]. A `FillCredential` then goes to the renderer
//!   bound to `(ticket, page, document nonce)`; an answer for anything else is dropped, and none
//!   in time is `TimedOut`.
//!
//! With test hooks on (`--test-hooks`), a private `ConnHost` CDP domain pauses and resumes
//! script dispatch after the registry accepted a request, so the live suite can land a
//! navigation in between, reports the backend's per-page state (visibility, hidden mode, audio
//! and Chromium's current frame rate included), and reports the native windows
//! the process created or showed (`ConnHost.nativeWindows`), and reports a page's DevTools bridge
//! and its last Inspect (`ConnHost.devtools`), and reports the page's CDP gate and its last seal
//! (`ConnHost.credentialLock`), and makes Chromium's own teardown outlast its emergency deadline
//! (`ConnHost.slowTeardown`, [`SLOW_TEARDOWN`]). A credential-locked page refuses every hook.
//!
//! - **Teardown.** Chromium's 10 second teardown watchdog, which ends the process with status 2,
//!   is off in the host (`conn-web`'s `browser_switches`): a busy machine alone can need longer,
//!   and the exit would cut the profile's last writes short. [`TEARDOWN_LIMIT`] bounds a teardown
//!   that hangs.

use crate::backend::{
    ArmedScript, BackendError, BackendEvent, FillReport, FillSpec, PageBackend, PageSpec, Ticket,
};
use crate::lifelog::HostLog;
use crate::panel::PanelRules;
use conn_web::devtools::{self as web_devtools, BridgeOutcome, DevToolsBridge, Teardown};
use conn_web::host_page::{
    self, ArmedDocument, BrowserMessage, ConsoleSeverity, FillField, FillOutcome, FillTarget,
    HostSignal, RendererMessage, RendererOutcome, RendererSecret,
};
use conn_web::{
    BrowserProfile, BrowserView, CursorKind, KeyEvent, KeyEventKind, ProfileStatus, Rect,
    RequestKind, RequestPolicy, StartOptions, WebRuntime, WebRuntimeState,
};
use conn_web_proto::{
    CdpOutcome, CloseReason, ConsoleLevel, CredentialField, CredentialTarget, DialogId, DocumentId,
    HiddenMode, INSPECT_COMMAND_ID, InputEvent, JsOutcome, KeyPhase, LoadEvent, LoadingState,
    MenuId, NetworkPolicy, OpaqueBlob, PageId, PagePolicy, PickerId, PointerPhase, PopupPolicy,
    ProfileSelector, RuleNetworkPolicy, ScriptWorld, Verdict,
};
use favicon::DocumentFavicons;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock, mpsc};
use std::time::{Duration, Instant};

mod favicon;

/// How long [`CefBackend::start`] waits for Chromium to come up.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How long creating a page waits for a persistent profile to open.
const PROFILE_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time [`CefBackend::shutdown`] pumps while views close.
const CLOSE_GRACE: Duration = Duration::from_millis(1500);
const CLOSE_PUMP_INTERVAL: Duration = Duration::from_millis(5);
/// The longest Chromium's teardown may take before the host counts it as hung and aborts, so an
/// unattended host never keeps its locks for good. Far past any slow teardown: the process ends
/// abnormally (`SIGABRT`), never as a clean exit.
pub const TEARDOWN_LIMIT: Duration = Duration::from_secs(60);
/// How long `ConnHost.slowTeardown` holds the teardown: past the 10 seconds after which
/// Chromium's own watchdog would end the process.
pub const SLOW_TEARDOWN: Duration = Duration::from_secs(12);
/// The private CDP domain of the test hooks.
const HOOK_DOMAIN: &str = "ConnHost.";
/// How long an Inspect waits for the frontend to become ready.
const INSPECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How many of the frontend's requests `ConnHost.devtools` reports.
const HOOK_RECORDS: usize = 400;
/// How long the credential-lock seal may take before it counts as failed.
const SEAL_TIMEOUT: Duration = Duration::from_secs(5);

/// The credential-lock seal, in order: `(method, params, must succeed)`. A command that may fail
/// fails harmlessly when its agent is off (`Debugger.resume` of a running debugger, the `Overlay`
/// commands of a page nobody inspected); each one that must succeed ends a debugging or capture
/// channel, and its success is the confirmation.
pub const SEAL_COMMANDS: &[(&str, &str, bool)] = &[
    (
        "Debugger.setBreakpointsActive",
        r#"{"active":false}"#,
        false,
    ),
    ("Debugger.resume", "{}", false),
    ("Debugger.disable", "{}", true),
    (
        "Overlay.setInspectMode",
        r#"{"mode":"none","highlightConfig":{}}"#,
        false,
    ),
    ("Overlay.hideHighlight", "{}", false),
    ("Overlay.disable", "{}", false),
    ("DOMDebugger.removeXHRBreakpoint", r#"{"url":""}"#, false),
    ("Runtime.disable", "{}", true),
    ("Log.disable", "{}", true),
    ("Network.disable", "{}", true),
    ("Fetch.disable", "{}", true),
    ("Page.stopScreencast", "{}", false),
    (
        "Target.setAutoAttach",
        r#"{"autoAttach":false,"waitForDebuggerOnStart":false,"flatten":true}"#,
        false,
    ),
];

/// CDP events a gated page still reports.
const GATED_EVENTS: &[&str] = &["Page.domContentEventFired", "Page.loadEventFired"];

/// A page's CDP event gate: closed while its document is credential-locked. Every event is tagged
/// with the generation it was seen in, and dropped if the gate changed before it is reported.
#[derive(Debug, Default)]
struct CdpGate {
    closed: AtomicBool,
    generation: AtomicU64,
}

impl CdpGate {
    fn set(&self, closed: bool) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.closed.store(closed, Ordering::Release);
    }
}

/// One credential-lock seal in progress.
struct SealRun {
    page: PageId,
    deadline: Instant,
    waiting: usize,
    failed: bool,
    log: Vec<Value>,
}

/// A credential fill waiting for its renderer.
struct PendingFill {
    page: PageId,
    nonce: String,
    deadline: Instant,
}

/// How the backend starts.
#[derive(Clone, Debug)]
pub struct CefOptions {
    /// Chromium's root profile directory. Persistent profiles live beneath it.
    pub profile_dir: PathBuf,
    /// Enables the `ConnHost` CDP test domain.
    pub test_hooks: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A page's network policy. A rule policy is replaceable for the view's life (`SetPolicy`); a
/// panel policy changes only by its first mount ([`PanelRules::may_become`]).
#[derive(Debug)]
enum HostNetworkPolicy {
    Rules(RwLock<RuleNetworkPolicy>),
    Panel {
        /// The page's own rules: its mounted origin and its own bridge.
        rules: RwLock<PanelRules>,
        /// The rules of its profile's service and shared workers, which every panel page of the
        /// profile shares ([`PanelRules::for_workers`]).
        workers: Arc<PanelWorkers>,
    },
}

impl HostNetworkPolicy {
    /// The view policy of `policy`, checked by the registry; `None` for a panel policy whose
    /// origins are not valid. A mounted panel holds its profile's `workers` to its mounted
    /// origin.
    fn new(policy: &NetworkPolicy, workers: Arc<PanelWorkers>) -> Option<Self> {
        Some(match policy {
            NetworkPolicy::Rules(rules) => Self::Rules(RwLock::new(rules.clone())),
            NetworkPolicy::Panel(panel) => {
                let rules = PanelRules::new(panel)?;
                if rules.mounted().is_some() {
                    workers.hold(&rules);
                }
                Self::Panel {
                    rules: RwLock::new(rules),
                    workers,
                }
            }
        })
    }
}

/// What the service and shared workers of one panel profile may reach: the profile's mounted
/// origin and no bridge ([`PanelRules::for_workers`]). Their requests carry no browser, so no
/// page's own rules (and own bridge) ever apply to them. Every panel page of a persistent
/// profile shares one; an ephemeral page has its own.
#[derive(Debug)]
struct PanelWorkers(RwLock<PanelRules>);

impl PanelWorkers {
    /// Workers of a profile with no mounted panel yet: `about:blank` and `data:` only.
    fn unmounted() -> Self {
        Self(RwLock::new(PanelRules::unmounted()))
    }

    /// Starts over unmounted.
    fn reset(&self) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = PanelRules::unmounted();
    }

    /// Holds the workers to `rules`' mounted origin.
    fn hold(&self, rules: &PanelRules) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = rules.for_workers();
    }
}

impl RequestPolicy for PanelWorkers {
    fn allows(&self, kind: RequestKind, url: &str) -> bool {
        read(&self.0).allows(kind, url)
    }

    fn allows_redirect(&self, kind: RequestKind, to: &str) -> bool {
        read(&self.0).allows_redirect(kind, to)
    }

    fn content_security_policy(&self) -> Option<String> {
        Some(read(&self.0).content_security_policy())
    }
}

fn read<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn proto_kind(kind: RequestKind) -> conn_web_proto::RequestKind {
    match kind {
        RequestKind::Navigation => conn_web_proto::RequestKind::Navigation,
        RequestKind::Subframe => conn_web_proto::RequestKind::Subframe,
        RequestKind::Subresource => conn_web_proto::RequestKind::Subresource,
        RequestKind::Fetch => conn_web_proto::RequestKind::Fetch,
        RequestKind::WebSocket => conn_web_proto::RequestKind::WebSocket,
        RequestKind::Popup => conn_web_proto::RequestKind::Popup,
    }
}

/// The verdict of `policy` for a `kind` request to `url`: the first rule whose exact origin and
/// kind match decides, else the default.
#[must_use]
pub fn network_verdict(
    policy: &RuleNetworkPolicy,
    kind: conn_web_proto::RequestKind,
    url: &str,
) -> Verdict {
    let origin = host_page::origin_of(url);
    policy
        .rules
        .iter()
        .find(|rule| rule.origin == origin && (rule.kinds.is_empty() || rule.kinds.contains(&kind)))
        .map_or(policy.default, |rule| rule.verdict)
}

impl RequestPolicy for HostNetworkPolicy {
    fn allows(&self, kind: RequestKind, url: &str) -> bool {
        match self {
            Self::Rules(policy) => {
                let policy = policy.read().unwrap_or_else(PoisonError::into_inner);
                network_verdict(&policy, proto_kind(kind), url) == Verdict::Allow
            }
            Self::Panel { rules, .. } => read(rules).allows(kind, url),
        }
    }

    fn allows_redirect(&self, kind: RequestKind, to: &str) -> bool {
        match self {
            Self::Rules(_) => self.allows(kind, to),
            Self::Panel { rules, .. } => read(rules).allows_redirect(kind, to),
        }
    }

    fn content_security_policy(&self) -> Option<String> {
        match self {
            Self::Rules(policy) => policy
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .content_security_policy
                .clone(),
            Self::Panel { rules, .. } => Some(read(rules).content_security_policy()),
        }
    }

    fn worker_policy(&self) -> Option<Arc<dyn RequestPolicy>> {
        match self {
            Self::Rules(_) => None,
            Self::Panel { workers, .. } => Some(Arc::clone(workers) as Arc<dyn RequestPolicy>),
        }
    }
}

/// A bound main-frame document.
#[derive(Clone, Debug)]
struct Binding {
    nonce: String,
    seal: String,
    released: bool,
    /// The renderer process the document lives in.
    pid: u32,
}

/// A request waiting for its answer.
struct PendingJs {
    page: PageId,
    nonce: String,
    deadline: Instant,
}

/// A request accepted but not yet sent (test hooks pause dispatch).
enum Dispatch {
    Main {
        page: PageId,
        ticket: Ticket,
        message: BrowserMessage,
    },
    Isolated {
        page: PageId,
        ticket: Ticket,
        world: String,
        expression: String,
        timeout_ms: u32,
    },
}

impl Dispatch {
    fn page(&self) -> PageId {
        match self {
            Self::Main { page, .. } | Self::Isolated { page, .. } => *page,
        }
    }
}

/// Answers that arrive on CEF's UI thread (CDP replies, renderer messages, crashes).
enum Arrival {
    Signal(PageId, HostSignal),
    Cdp(Ticket, CdpOutcome),
    IsolatedFrame(Ticket, String),
    IsolatedContext(Ticket, i64),
    IsolatedValue(Ticket, String),
    IsolatedThrew(Ticket, String),
    /// The isolated script did not run: the seal refused it, or the world could not be made.
    IsolatedRefused(Ticket),
    /// A CDP event, with the gate generation it was seen in.
    CdpEvent(PageId, u64, String, Value),
    /// One seal command's answer.
    Seal(Ticket, &'static str, Result<(), String>),
    NewTab(PageId, String),
    /// A page event reported as it is.
    Event(BackendEvent),
    /// A new main-frame document committed: its generation `.1` and URL `.2`.
    Commit(PageId, u64, String),
    /// The view fetched the icon the document committed as generation `.1` at `.2` declared.
    Favicon(PageId, u64, String, Vec<u8>),
    /// The main frame showed `.2` while the document committed as generation `.1` was current.
    Address(PageId, u64, String),
    /// `Page.getLayoutMetrics` for the Inspect run `.1` of page `.0`.
    InspectMetrics(PageId, u64, Result<Value, String>),
    /// `DOM.getNodeForLocation` for the Inspect run `.1` of page `.0`.
    InspectNode(PageId, u64, Result<Value, String>),
    /// A sequenced CDP input command (`Input.dispatchKeyEvent`, `Input.insertText`) `.1` of
    /// page `.0` was answered: the renderer handled it.
    InputDelivered(PageId, u64),
}

/// An input barrier ([`PageBackend::seal_barrier`]) waiting for its page's renderers.
struct InputBarrier {
    page: PageId,
    deadline: Instant,
    /// Sequenced CDP input commands still unanswered.
    inputs: BTreeSet<u64>,
    /// Fences still unanswered, with the frame each was sent to.
    fences: BTreeMap<u64, String>,
    /// What the barrier fenced and waited for, for the test hooks.
    log: Value,
}

/// One Inspect of a page, from view point to revealed node.
struct InspectRun {
    generation: u64,
    x: f32,
    y: f32,
    deadline: Instant,
    /// The document point, once the metrics arrived.
    point: Option<(f64, f64)>,
    /// `(backendNodeId, frameId)`, once found: waiting for the frontend.
    node: Option<(i64, String)>,
}

type Arrivals = Arc<Mutex<Vec<Arrival>>>;

struct CefPage {
    view: BrowserView,
    profile: BrowserProfile,
    /// For a DevTools companion: its bridge to the page it inspects.
    bridge: Option<DevToolsBridge>,
    /// For a DevTools companion: the page it inspects.
    devtools_of: Option<PageId>,
    arm: PathBuf,
    network: Option<Arc<HostNetworkPolicy>>,
    popups_to_tabs: Arc<AtomicBool>,
    /// Commits the registry has not named yet.
    commits: HashMap<u64, Binding>,
    /// The registry's documents.
    documents: HashMap<DocumentId, Binding>,
    /// The newest binding the renderer reported.
    latest: Option<Binding>,
    state_generation: u64,
    title: String,
    loading: bool,
    painted: u64,
    blob_len: Option<usize>,
    visible: bool,
    /// The cursor last reported.
    cursor: CursorKind,
    /// The page's CDP event gate.
    gate: Arc<CdpGate>,
    /// Which bound document an icon belongs to.
    favicons: DocumentFavicons,
    /// Frames that pointer, keyboard (without CDP) or edit input reached since the last input
    /// barrier, by `Frame::identifier()`.
    input_frames: BTreeSet<String>,
    /// Sequenced CDP input commands sent and not answered yet.
    inflight_inputs: BTreeSet<u64>,
}

/// The Chromium backend. Not `Send`: it lives on the main thread with CEF.
pub struct CefBackend {
    pages: BTreeMap<PageId, CefPage>,
    arm_dir: PathBuf,
    arrivals: Arrivals,
    events: Vec<BackendEvent>,
    pending: HashMap<Ticket, PendingJs>,
    isolated: HashMap<Ticket, IsolatedRun>,
    next_commit: u64,
    test_hooks: bool,
    /// The test hooks asked for a teardown of at least [`SLOW_TEARDOWN`].
    slow_teardown: bool,
    /// Pages whose script dispatch the test hooks paused.
    paused: std::collections::BTreeSet<PageId>,
    held: Vec<Dispatch>,
    /// Open companions, by the page they inspect.
    devtools: BTreeMap<PageId, PageId>,
    /// Pages whose closed frontend left emulation overrides behind.
    frontend_emulation: BTreeSet<PageId>,
    inspects: BTreeMap<PageId, InspectRun>,
    next_inspect: u64,
    /// The last Inspect of each page, for the test hooks.
    last_inspect: BTreeMap<PageId, Value>,
    /// What the last closed bridge of each page left behind, for the test hooks.
    retired: BTreeMap<PageId, Value>,
    /// What automation's own CDP keeps on each page's session, which a closing frontend's
    /// teardown must leave in place.
    automation: BTreeMap<PageId, Teardown>,
    /// Credential-lock seals in progress.
    seals: HashMap<Ticket, SealRun>,
    /// Credential fills waiting for their renderer.
    fills: HashMap<Ticket, PendingFill>,
    /// Each page's last seal, for the test hooks.
    last_seal: BTreeMap<PageId, Value>,
    /// Input barriers in progress.
    barriers: HashMap<Ticket, InputBarrier>,
    /// Each page's last input barrier, for the test hooks.
    last_barrier: BTreeMap<PageId, Value>,
    /// The next sequenced CDP input's number.
    next_input: u64,
    /// The next input fence's number.
    next_fence: u64,
    /// Each panel profile's worker rules.
    workers: HashMap<BrowserProfile, Arc<PanelWorkers>>,
}

impl std::fmt::Debug for CefBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CefBackend")
            .field("pages", &self.pages.keys().collect::<Vec<_>>())
            .field("pending", &self.pending.len())
            .finish_non_exhaustive()
    }
}

fn pump() {
    WebRuntime::global().pump();
}

// The registry normally removed every page already, but their browsers can still be closing.
// Only CEF's final close callback ends the wait early.
fn shutdown_close_wait<T>(
    pages: impl Iterator<Item = T>,
    close: impl FnMut(T),
    live_browsers: impl Fn() -> usize,
    now: impl Fn() -> Instant,
    mut pump: impl FnMut(),
    sleep: impl Fn(Duration),
) {
    pages.for_each(close);
    let deadline = now() + CLOSE_GRACE;
    while live_browsers() != 0 && now() < deadline {
        pump();
        if live_browsers() == 0 {
            break;
        }
        sleep(CLOSE_PUMP_INTERVAL.min(deadline.saturating_duration_since(now())));
    }
}

/// Runs `work` here; if it takes longer than `limit`, runs `expired` on another thread meanwhile.
fn bounded<T>(
    limit: Duration,
    work: impl FnOnce() -> T,
    expired: impl FnOnce() + Send + 'static,
) -> T {
    let (done, finished) = mpsc::channel::<()>();
    let watch = std::thread::Builder::new()
        .name("conn-cef-host-teardown".into())
        .spawn(move || {
            if finished.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
                expired();
            }
        });
    if let Err(err) = watch {
        eprintln!("conn-cef-host: the teardown runs without a limit: {err}");
    }
    let out = work();
    drop(done);
    out
}

/// The profile `page` runs in: an ephemeral one is the page's own, keyed by its id.
fn browser_profile(page: PageId, profile: &ProfileSelector) -> BrowserProfile {
    match profile {
        ProfileSelector::Shared => BrowserProfile::Shared,
        ProfileSelector::Persistent { name } => BrowserProfile::panel(name.clone()),
        ProfileSelector::Ephemeral => BrowserProfile::Ephemeral(page.0),
    }
}

fn console_level(level: ConsoleSeverity) -> ConsoleLevel {
    match level {
        ConsoleSeverity::Debug => ConsoleLevel::Debug,
        ConsoleSeverity::Info => ConsoleLevel::Info,
        ConsoleSeverity::Warning => ConsoleLevel::Warning,
        ConsoleSeverity::Error => ConsoleLevel::Error,
    }
}

fn modifiers(m: conn_web_proto::Modifiers) -> conn_web::Modifiers {
    conn_web::Modifiers {
        shift: m.shift,
        control: m.control,
        alt: m.alt,
        command: m.command,
        ..conn_web::Modifiers::default()
    }
}

fn button(b: conn_web_proto::MouseButton) -> conn_web::MouseButton {
    match b {
        conn_web_proto::MouseButton::Left => conn_web::MouseButton::Left,
        conn_web_proto::MouseButton::Middle => conn_web::MouseButton::Middle,
        conn_web_proto::MouseButton::Right => conn_web::MouseButton::Right,
    }
}

/// CDP `Input.dispatchKeyEvent` modifier bits.
fn cdp_modifiers(m: conn_web_proto::Modifiers) -> u32 {
    u32::from(m.alt)
        | u32::from(m.control) << 1
        | u32::from(m.command) << 2
        | u32::from(m.shift) << 3
}

/// Only Char can insert text, even when an older controller replays a Down with text.
fn dispatch_key(
    phase: KeyPhase,
    key_code: u32,
    text: Option<&str>,
    held: conn_web_proto::Modifiers,
    send_cdp: impl FnOnce(&str, Value) -> bool,
    mut send_key_event: impl FnMut(KeyEvent),
) -> bool {
    let (kind, cdp_type, text) = match phase {
        KeyPhase::Down => (KeyEventKind::RawKeyDown, "rawKeyDown", None),
        KeyPhase::Up => (KeyEventKind::KeyUp, "keyUp", None),
        KeyPhase::Char => (KeyEventKind::Char, "char", text),
    };
    let mut params = json!({
        "type": cdp_type,
        "windowsVirtualKeyCode": key_code,
        "modifiers": cdp_modifiers(held),
    });
    if let Some(text) = text {
        params["text"] = Value::from(text);
        params["unmodifiedText"] = Value::from(text);
    }
    if send_cdp("Input.dispatchKeyEvent", params) {
        return true;
    }
    let event = KeyEvent {
        kind,
        windows_key_code: i32::try_from(key_code).unwrap_or(0),
        modifiers: modifiers(held),
        ..KeyEvent::default()
    };
    if kind == KeyEventKind::Char {
        for unit in text.unwrap_or_default().encode_utf16() {
            send_key_event(KeyEvent {
                windows_key_code: i32::from(unit),
                character: unit,
                unmodified_character: unit,
                ..event
            });
        }
    } else {
        send_key_event(event);
    }
    false
}

fn dispatch_ime_commit(
    text: &str,
    send_cdp: impl FnOnce(&str, Value) -> bool,
    mut send_key_event: impl FnMut(KeyEvent),
) -> bool {
    if send_cdp("Input.insertText", json!({ "text": text })) {
        return true;
    }
    for unit in text.encode_utf16() {
        send_key_event(KeyEvent {
            kind: KeyEventKind::Char,
            character: unit,
            unmodified_character: unit,
            ..KeyEvent::default()
        });
    }
    false
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "view coordinates fit in i32"
)]
fn px(v: f32) -> i32 {
    v.round() as i32
}

fn cdp_reply(arrivals: &Arrivals, ticket: Ticket) -> conn_web::CdpReply {
    let arrivals = Arc::clone(arrivals);
    Box::new(move |result| {
        let outcome = match result {
            Ok(result) => CdpOutcome::Ok { result },
            Err(message) => CdpOutcome::Error {
                code: -32000,
                message,
            },
        };
        lock(&arrivals).push(Arrival::Cdp(ticket, outcome));
    })
}

/// Sends one step of an isolated-world script. CDP replies arrive with the CDP lock held, so a
/// reply never sends the next step itself: it reports to `arrivals`, and the backend sends the
/// next step from [`PageBackend::poll_events`].
fn send_isolated_step(
    cdp: &conn_web::CdpHandle,
    arrivals: &Arrivals,
    ticket: Ticket,
    step: IsolatedStep,
) {
    let arrivals = Arc::clone(arrivals);
    let (method, params) = match &step {
        IsolatedStep::FrameTree => ("Page.getFrameTree", json!({})),
        IsolatedStep::CreateWorld { frame_id, world } => (
            "Page.createIsolatedWorld",
            json!({ "frameId": frame_id, "worldName": world, "grantUniveralAccess": false }),
        ),
        IsolatedStep::Evaluate {
            context,
            expression,
            timeout_ms,
        } => (
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "contextId": context,
                "returnByValue": true,
                "awaitPromise": false,
                "timeout": timeout_ms,
            }),
        ),
    };
    cdp.send(
        method,
        params,
        Box::new(move |reply| {
            let arrival = match (step, reply) {
                (_, Err(_)) => Arrival::IsolatedRefused(ticket),
                (IsolatedStep::FrameTree, Ok(tree)) => tree
                    .pointer("/frameTree/frame/id")
                    .and_then(Value::as_str)
                    .map_or(Arrival::IsolatedRefused(ticket), |id| {
                        Arrival::IsolatedFrame(ticket, id.to_owned())
                    }),
                (IsolatedStep::CreateWorld { .. }, Ok(created)) => created
                    .get("executionContextId")
                    .and_then(Value::as_i64)
                    .map_or(Arrival::IsolatedRefused(ticket), |context| {
                        Arrival::IsolatedContext(ticket, context)
                    }),
                (IsolatedStep::Evaluate { .. }, Ok(result)) => isolated_arrival(ticket, &result),
            };
            lock(&arrivals).push(arrival);
        }),
    );
}

/// The CDP steps of an isolated-world script.
enum IsolatedStep {
    FrameTree,
    CreateWorld {
        frame_id: String,
        world: String,
    },
    Evaluate {
        context: i64,
        expression: String,
        timeout_ms: u32,
    },
}

/// An isolated-world script between its CDP steps.
struct IsolatedRun {
    page: PageId,
    world: String,
    expression: String,
    timeout_ms: u32,
}

fn isolated_arrival(ticket: Ticket, result: &Value) -> Arrival {
    if let Some(details) = result.get("exceptionDetails") {
        let message = details
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| details.get("text").and_then(Value::as_str))
            .unwrap_or("script threw")
            .to_owned();
        return if message.contains(host_page::SEAL_ERROR) {
            Arrival::IsolatedRefused(ticket)
        } else {
            Arrival::IsolatedThrew(ticket, message)
        };
    }
    let value = result
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null);
    Arrival::IsolatedValue(ticket, value.to_string())
}

impl CefBackend {
    /// Starts Chromium on this (main) thread and waits until it runs.
    ///
    /// # Errors
    ///
    /// When CEF is not installed, the early malloc zone was not registered, or Chromium fails
    /// to start in time.
    pub fn start(options: &CefOptions) -> Result<Self, BackendError> {
        let runtime = WebRuntime::global();
        if !runtime.is_installed() {
            return Err(BackendError(
                "the pinned CEF runtime is not installed".into(),
            ));
        }
        // Before Chromium starts, and for the life of the process: no AppKit window, ever.
        conn_web::native_windows::install_observer();
        create_private_dir(&options.profile_dir)?;
        // CEF compares cache paths textually: resolve symlinks such as `/tmp`.
        let profile_dir = std::fs::canonicalize(&options.profile_dir)
            .map_err(|err| BackendError(format!("{}: {err}", options.profile_dir.display())))?;
        let arm_dir = profile_dir.join("host-arm");
        create_private_dir(&arm_dir)?;
        // From here on a failure shuts CEF down (when it initialized) and releases the profile
        // before it returns, so the host's exit hands the profile on cleanly.
        let failed = |why: String| {
            runtime.shutdown_pumped();
            BackendError(why)
        };
        runtime
            .start_pumped(StartOptions {
                // Never a DevTools port: CDP stays in-process.
                remote_debugging_port: None,
                profile_dir: Some(profile_dir),
            })
            .map_err(|err| failed(format!("start CEF: {err}")))?;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            pump();
            match runtime.state() {
                WebRuntimeState::Running => break,
                WebRuntimeState::Failed(why) => return Err(failed(why)),
                _ if Instant::now() > deadline => {
                    return Err(failed("CEF did not start in time".into()));
                }
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        Ok(Self {
            pages: BTreeMap::new(),
            arm_dir,
            arrivals: Arc::new(Mutex::new(Vec::new())),
            events: Vec::new(),
            pending: HashMap::new(),
            isolated: HashMap::new(),
            next_commit: 0,
            test_hooks: options.test_hooks,
            slow_teardown: false,
            paused: std::collections::BTreeSet::new(),
            held: Vec::new(),
            devtools: BTreeMap::new(),
            frontend_emulation: BTreeSet::new(),
            inspects: BTreeMap::new(),
            next_inspect: 0,
            last_inspect: BTreeMap::new(),
            retired: BTreeMap::new(),
            automation: BTreeMap::new(),
            seals: HashMap::new(),
            fills: HashMap::new(),
            last_seal: BTreeMap::new(),
            barriers: HashMap::new(),
            last_barrier: BTreeMap::new(),
            next_input: 1,
            next_fence: 1,
            workers: HashMap::new(),
        })
    }

    /// Closes every view, pumps while they go, and shuts Chromium down, which writes every
    /// profile to disk and then releases the browser profile's lock: when this returns another
    /// host may start on the same profile. A teardown past [`TEARDOWN_LIMIT`] aborts the process.
    pub fn shutdown(self, log: &HostLog) {
        let runtime = WebRuntime::global();
        log.line(format_args!(
            "closing_browsers live={}",
            runtime.live_browser_count()
        ));
        shutdown_close_wait(
            self.pages.into_values(),
            |page| {
                host_page::disarm(&page.arm);
                host_page::clear_inert_csp(&page.arm);
                page.view.close();
            },
            || runtime.live_browser_count(),
            Instant::now,
            pump,
            std::thread::sleep,
        );
        log.line(format_args!(
            "cef_shutdown_begin live={}",
            runtime.live_browser_count()
        ));
        if self.slow_teardown && !runtime.hold_shutdown(SLOW_TEARDOWN) {
            log.line(format_args!("slow_teardown_refused"));
        }
        let hung = log.clone();
        bounded(
            TEARDOWN_LIMIT,
            || runtime.shutdown_pumped(),
            move || {
                hung.line(format_args!(
                    "cef_shutdown_hung limit_s={}",
                    TEARDOWN_LIMIT.as_secs()
                ));
                std::process::abort();
            },
        );
        let locked = runtime.holds_profile_lock();
        log.line(format_args!("cef_shutdown_end profile_locked={locked}"));
        if locked {
            eprintln!("conn-cef-host: the browser profile is still locked after shutdown");
        }
    }

    fn page(&self, page: PageId) -> Result<&CefPage, BackendError> {
        self.pages
            .get(&page)
            .ok_or_else(|| BackendError(format!("no page {}", page.0)))
    }

    fn send_dispatch(&mut self, dispatch: Dispatch) {
        match dispatch {
            Dispatch::Main {
                page,
                ticket,
                message,
            } => {
                let sent = self
                    .pages
                    .get(&page)
                    .is_some_and(|p| p.view.send_host_message(&message));
                if !sent {
                    self.finish_js(ticket, JsOutcome::DocumentChanged { current: None });
                }
            }
            Dispatch::Isolated {
                page,
                ticket,
                world,
                expression,
                timeout_ms,
            } => {
                self.isolated.insert(
                    ticket,
                    IsolatedRun {
                        page,
                        world,
                        expression,
                        timeout_ms,
                    },
                );
                self.isolated_step(ticket, IsolatedStep::FrameTree);
            }
        }
    }

    fn isolated_step(&mut self, ticket: Ticket, step: IsolatedStep) {
        let cdp = self
            .isolated
            .get(&ticket)
            .and_then(|run| self.pages.get(&run.page))
            .and_then(|p| p.view.cdp());
        match cdp {
            Some(cdp) => send_isolated_step(&cdp, &self.arrivals, ticket, step),
            None => self.finish_js(ticket, JsOutcome::DocumentChanged { current: None }),
        }
    }

    fn finish_js(&mut self, ticket: Ticket, outcome: JsOutcome) {
        self.isolated.remove(&ticket);
        if self.pending.remove(&ticket).is_some() {
            self.events
                .push(BackendEvent::JsCompleted { ticket, outcome });
        }
    }

    fn hook(&mut self, page: PageId, method: &str) -> CdpOutcome {
        match method {
            "ConnHost.pauseScriptDispatch" => {
                self.paused.insert(page);
                CdpOutcome::Ok { result: json!({}) }
            }
            "ConnHost.resumeScriptDispatch" => {
                self.paused.remove(&page);
                let (held, kept) = std::mem::take(&mut self.held)
                    .into_iter()
                    .partition::<Vec<_>, _>(|dispatch| dispatch.page() == page);
                self.held = kept;
                let count = held.len();
                for dispatch in held {
                    self.send_dispatch(dispatch);
                }
                CdpOutcome::Ok {
                    result: json!({ "dispatched": count }),
                }
            }
            "ConnHost.slowTeardown" => {
                self.slow_teardown = true;
                CdpOutcome::Ok { result: json!({}) }
            }
            "ConnHost.nativeWindows" => {
                let seen = conn_web::native_windows::counts();
                CdpOutcome::Ok {
                    result: json!({
                        "created": seen.created,
                        "ordered": seen.ordered,
                        "modal": seen.modal,
                        "sheets": seen.sheets,
                        "notified": seen.notified,
                        "total": seen.total(),
                    }),
                }
            }
            "ConnHost.devtools" => self.devtools_hook(page),
            "ConnHost.credentialLock" => CdpOutcome::Ok {
                result: json!({
                    "gated": self
                        .pages
                        .get(&page)
                        .map(|p| p.gate.closed.load(Ordering::Acquire)),
                    "last_seal": self.last_seal.get(&page),
                    "fills": self.fills.values().filter(|f| f.page == page).count(),
                }),
            },
            "ConnHost.inputBarrier" => CdpOutcome::Ok {
                result: json!({
                    "last": self.last_barrier.get(&page),
                    "pending": self.barriers.values().filter(|b| b.page == page).count(),
                    "unfenced_frames": self.pages.get(&page).map(|p| p.input_frames.len()),
                    "inflight_inputs": self.pages.get(&page).map(|p| p.inflight_inputs.len()),
                }),
            },
            "ConnHost.state" => match self.pages.get(&page) {
                Some(p) => CdpOutcome::Ok {
                    result: json!({
                        "blob": p.blob_len,
                        "armed": p.arm.exists(),
                        "held": self.held.iter().filter(|d| d.page() == page).count(),
                        "pending": self.pending.len(),
                        "documents": p.documents.len(),
                        "renderer_pid": p.latest.as_ref().map(|b| b.pid),
                        "hidden": p.view.is_hidden(),
                        "keeps_running_hidden":
                            p.view.hidden_mode() == conn_web::HiddenMode::KeepRunning,
                        "audio_muted": p.view.is_audio_muted(),
                        "frame_rate": p.view.windowless_frame_rate(),
                    }),
                },
                None => CdpOutcome::Error {
                    code: -32000,
                    message: "no page".into(),
                },
            },
            _ => CdpOutcome::Error {
                code: -32601,
                message: format!("'{method}' wasn't found"),
            },
        }
    }

    fn arrival(&mut self, arrival: Arrival) {
        match arrival {
            Arrival::InputDelivered(page, input) => {
                if let Some(p) = self.pages.get_mut(&page) {
                    p.inflight_inputs.remove(&input);
                }
                for barrier in self.barriers.values_mut().filter(|b| b.page == page) {
                    barrier.inputs.remove(&input);
                }
            }
            Arrival::Signal(_, HostSignal::SealFenceAck { fence }) => {
                for barrier in self.barriers.values_mut() {
                    barrier.fences.remove(&fence);
                }
            }
            Arrival::Signal(page, signal) => self.signal(page, signal),
            Arrival::Cdp(ticket, outcome) => {
                self.events
                    .push(BackendEvent::CdpCompleted { ticket, outcome });
            }
            Arrival::IsolatedFrame(ticket, frame_id) => {
                if let Some(world) = self.isolated.get(&ticket).map(|run| run.world.clone()) {
                    self.isolated_step(ticket, IsolatedStep::CreateWorld { frame_id, world });
                }
            }
            Arrival::IsolatedContext(ticket, context) => {
                if let Some(run) = self.isolated.get(&ticket) {
                    let step = IsolatedStep::Evaluate {
                        context,
                        expression: run.expression.clone(),
                        timeout_ms: run.timeout_ms,
                    };
                    self.isolated_step(ticket, step);
                }
            }
            Arrival::IsolatedValue(ticket, json) => {
                self.finish_js(ticket, JsOutcome::Value { json });
            }
            Arrival::IsolatedThrew(ticket, message) => {
                self.finish_js(ticket, JsOutcome::Exception { message });
            }
            Arrival::IsolatedRefused(ticket) => {
                // Nothing ran. If the document moved on, say so; otherwise isolation itself
                // failed, and the script was not run in any other world instead.
                let moved = self.pending.get(&ticket).is_none_or(|pending| {
                    self.pages
                        .get(&pending.page)
                        .and_then(|p| p.latest.as_ref())
                        .is_none_or(|latest| latest.nonce != pending.nonce || latest.released)
                });
                let outcome = if moved {
                    JsOutcome::DocumentChanged { current: None }
                } else {
                    JsOutcome::Exception {
                        message: "conn-cef-host: the isolated world is unavailable; nothing ran"
                            .into(),
                    }
                };
                self.finish_js(ticket, outcome);
            }
            Arrival::CdpEvent(page, generation, method, params) => {
                // Seen before the gate last changed: never reported after.
                let current = self.pages.get(&page).is_some_and(|p| {
                    p.gate.generation.load(Ordering::Acquire) == generation
                        && (!p.gate.closed.load(Ordering::Acquire)
                            || GATED_EVENTS.contains(&method.as_str()))
                });
                if current {
                    self.events.push(BackendEvent::CdpEvent {
                        page,
                        method,
                        params,
                    });
                }
            }
            Arrival::Seal(ticket, method, outcome) => self.seal_step(ticket, method, outcome),
            Arrival::NewTab(page, url) => {
                self.events
                    .push(BackendEvent::NewTabRequested { page, url });
            }
            Arrival::Event(event) => self.events.push(event),
            Arrival::Commit(page, generation, url) => {
                if let Some(p) = self.pages.get_mut(&page) {
                    p.favicons.commit(generation, &url);
                }
            }
            Arrival::Favicon(page, generation, url, png) => {
                self.favicon(page, generation, url, png);
            }
            Arrival::Address(page, generation, url) => self.address(page, generation, url),
            Arrival::InspectMetrics(page, generation, metrics) => {
                self.inspect_metrics(page, generation, metrics);
            }
            Arrival::InspectNode(page, generation, found) => {
                self.inspect_node(page, generation, found);
            }
        }
    }

    /// Names the document an icon belongs to, once its commit and binding are certainly paired.
    /// One the registry has not named yet waits in the page until [`PageBackend::bind_document`]
    /// names it.
    fn favicon(&mut self, page: PageId, generation: u64, url: String, png: Vec<u8>) {
        let Some(png) = conn_web_proto::FaviconPng::new(png) else {
            return;
        };
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        if let Some(icon) = p.favicons.favicon(generation, url, png) {
            self.events.push(BackendEvent::Favicon {
                page,
                document: icon.document,
                url: icon.url,
                png: icon.png,
            });
        }
    }

    /// Reports a same-document address change for the document it was shown in, once its commit
    /// and binding are certainly paired. One of a document the registry has not named yet waits
    /// until [`PageBackend::bind_document`] names it.
    fn address(&mut self, page: PageId, generation: u64, url: String) {
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        if let Some(address) = p.favicons.address(generation, url) {
            self.events.push(BackendEvent::AddressChanged {
                page,
                document: address.document,
                url: address.url,
                can_go_back: p.view.can_go_back(),
                can_go_forward: p.view.can_go_forward(),
            });
        }
    }

    fn bridge_of(&self, parent: PageId) -> Option<&DevToolsBridge> {
        let companion = self.devtools.get(&parent)?;
        self.pages.get(companion)?.bridge.as_ref()
    }

    fn inspect_failed(&mut self, page: PageId, why: &str) {
        self.inspects.remove(&page);
        if let Some(last) = self.last_inspect.get_mut(&page) {
            last["error"] = Value::from(why);
        }
        eprintln!("conn-cef-host: inspect page {}: {why}", page.0);
    }

    fn inspect_metrics(&mut self, page: PageId, generation: u64, metrics: Result<Value, String>) {
        let Some(run) = self
            .inspects
            .get_mut(&page)
            .filter(|run| run.generation == generation)
        else {
            return;
        };
        let metrics = match metrics {
            Ok(metrics) => metrics,
            Err(why) => return self.inspect_failed(page, &why),
        };
        let (x, y) = web_devtools::document_point(&metrics, run.x, run.y);
        run.point = Some((x, y));
        if let Some(last) = self.last_inspect.get_mut(&page) {
            last["document_point"] = json!([x, y]);
        }
        let Some(cdp) = self.pages.get(&page).and_then(|p| p.view.cdp()) else {
            return self.inspect_failed(page, "the page is gone");
        };
        let arrivals = Arc::clone(&self.arrivals);
        cdp.send(
            "DOM.getNodeForLocation",
            json!({
                "x": x.floor(),
                "y": y.floor(),
                "includeUserAgentShadowDOM": false,
                "ignorePointerEventsNone": true,
            }),
            Box::new(move |found| {
                lock(&arrivals).push(Arrival::InspectNode(page, generation, found));
            }),
        );
    }

    fn inspect_node(&mut self, page: PageId, generation: u64, found: Result<Value, String>) {
        let Some(run) = self
            .inspects
            .get_mut(&page)
            .filter(|run| run.generation == generation)
        else {
            return;
        };
        let node = found.and_then(|found| {
            let backend = found
                .get("backendNodeId")
                .and_then(Value::as_i64)
                .ok_or("no backendNodeId")?;
            let frame = found
                .get("frameId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Ok((backend, frame))
        });
        match node {
            Ok((backend, frame)) => {
                if let Some(last) = self.last_inspect.get_mut(&page) {
                    last["backend_node_id"] = Value::from(backend);
                    last["frame_id"] = Value::from(frame.clone());
                }
                run.node = Some((backend, frame));
                self.drive_inspects();
            }
            Err(why) => self.inspect_failed(page, &why),
        }
    }

    /// Hands every found node to its frontend once that frontend is ready, and gives up on
    /// runs past their deadline.
    fn drive_inspects(&mut self) {
        let now = Instant::now();
        let pages: Vec<PageId> = self.inspects.keys().copied().collect();
        for page in pages {
            let Some(run) = self.inspects.get(&page) else {
                continue;
            };
            if run.deadline <= now {
                self.inspect_failed(page, "the DevTools frontend did not become ready in time");
                continue;
            }
            let Some((backend, _)) = run.node.clone() else {
                continue;
            };
            let Some(bridge) = self.bridge_of(page) else {
                self.inspect_failed(page, "DevTools closed");
                continue;
            };
            if !bridge.is_ready() {
                continue;
            }
            let delivered = bridge.deliver_event(&web_devtools::inspect_node_event(backend));
            self.inspects.remove(&page);
            if let Some(last) = self.last_inspect.get_mut(&page) {
                last["delivered"] = Value::from(delivered);
            }
        }
    }

    /// `ConnHost.devtools`: the page's DevTools bridge and its last Inspect.
    fn devtools_hook(&self, page: PageId) -> CdpOutcome {
        let bridge = self.bridge_of(page).map(|bridge| {
            let stats = bridge.stats();
            let records = bridge.records();
            let skip = records.len().saturating_sub(HOOK_RECORDS);
            json!({
                "requests": stats.requests,
                "replies": stats.replies,
                "events": stats.events,
                "delivered": stats.delivered,
                "undelivered": stats.undelivered,
                "pending": bridge.pending(),
                "ready": bridge.is_ready(),
                "emulation": bridge.emulation_overridden(),
                "records": records.iter().skip(skip).map(|r| json!({
                    "method": r.method,
                    "id": r.frontend_id,
                    "upstream": r.upstream_id,
                    "session": r.session,
                    "outcome": match &r.outcome {
                        None => Value::Null,
                        Some(BridgeOutcome::Ok) => json!("ok"),
                        Some(BridgeOutcome::Error { code, message }) =>
                            json!({"code": code, "message": message}),
                    },
                })).collect::<Vec<_>>(),
            })
        });
        CdpOutcome::Ok {
            result: json!({
                "open": self.devtools.contains_key(&page),
                "companion": self.devtools.get(&page).map(|c| c.0),
                "bridge": bridge,
                "inspect": self.last_inspect.get(&page),
                "inspecting": self.inspects.contains_key(&page),
                "retired": self.retired.get(&page),
                "frontend_emulation": self.devtools_emulation(page),
            }),
        }
    }

    fn signal(&mut self, page: PageId, signal: HostSignal) {
        match signal {
            HostSignal::Renderer(RendererMessage::Bound {
                nonce,
                document,
                url,
                origin,
                injected,
                seal,
                pid,
            }) => {
                let Some(p) = self.pages.get_mut(&page) else {
                    return;
                };
                self.next_commit += 1;
                p.favicons.bound(&nonce, &url);
                let binding = Binding {
                    nonce,
                    seal,
                    released: false,
                    pid,
                };
                p.commits.insert(self.next_commit, binding.clone());
                p.latest = Some(binding);
                self.events.push(BackendEvent::DocumentCommitted {
                    page,
                    commit: self.next_commit,
                    armed: document.map(DocumentId),
                    injected,
                    url,
                    origin,
                    can_go_back: p.view.can_go_back(),
                    can_go_forward: p.view.can_go_forward(),
                });
            }
            HostSignal::Renderer(RendererMessage::BindFailed { url }) => {
                if let Some(p) = self.pages.get_mut(&page) {
                    p.favicons.bind_failed(&url);
                }
            }
            HostSignal::Renderer(RendererMessage::Released { nonce }) => {
                if let Some(p) = self.pages.get_mut(&page) {
                    p.favicons.released(&nonce);
                    for binding in p
                        .documents
                        .values_mut()
                        .chain(p.commits.values_mut())
                        .chain(p.latest.iter_mut())
                    {
                        if binding.nonce == nonce {
                            binding.released = true;
                        }
                    }
                }
            }
            HostSignal::Renderer(RendererMessage::Result { ticket, outcome }) => {
                let outcome = match outcome {
                    RendererOutcome::Value { json } => JsOutcome::Value { json },
                    RendererOutcome::Exception { message } => JsOutcome::Exception { message },
                    RendererOutcome::DocumentChanged => {
                        JsOutcome::DocumentChanged { current: None }
                    }
                    RendererOutcome::OriginMismatch { actual } => {
                        JsOutcome::OriginMismatch { actual }
                    }
                };
                self.finish_js(Ticket(ticket), outcome);
            }
            HostSignal::Renderer(RendererMessage::FillResult {
                ticket,
                nonce,
                outcome,
            }) => {
                // Only the answer of the fill sent to this page's document.
                let ticket = Ticket(ticket);
                if self
                    .fills
                    .get(&ticket)
                    .is_some_and(|fill| fill.page == page && fill.nonce == nonce)
                {
                    self.fills.remove(&ticket);
                    self.events.push(BackendEvent::FillCompleted {
                        ticket,
                        report: fill_report(outcome),
                    });
                }
            }
            HostSignal::SealFenceAck { fence } => {
                for barrier in self.barriers.values_mut() {
                    barrier.fences.remove(&fence);
                }
            }
            HostSignal::RendererGone { status } => {
                if let Some(p) = self.pages.get_mut(&page) {
                    p.favicons.renderer_gone();
                    for binding in p.documents.values_mut().chain(p.latest.iter_mut()) {
                        binding.released = true;
                    }
                }
                self.events.push(BackendEvent::Crashed {
                    page,
                    status: Some(status),
                });
            }
            HostSignal::Console { level, message } => {
                self.events.push(BackendEvent::Console {
                    page,
                    level: console_level(level),
                    message,
                });
            }
            HostSignal::Dialog { id, kind } => {
                self.events.push(BackendEvent::DialogOpened {
                    page,
                    dialog: DialogId(id),
                    kind,
                });
            }
            HostSignal::DialogsReset { ids } => {
                for id in ids {
                    self.events.push(BackendEvent::DialogDismissed {
                        page,
                        dialog: DialogId(id),
                    });
                }
            }
            HostSignal::ContextMenu { id, x, y, entries } => {
                #[expect(clippy::cast_precision_loss, reason = "view coordinates are small")]
                let (x, y) = (x as f32, y as f32);
                self.events.push(BackendEvent::ContextMenuOpened {
                    page,
                    menu: MenuId(id),
                    x,
                    y,
                    entries,
                });
            }
            HostSignal::ContextMenuDismissed { id } => {
                self.events.push(BackendEvent::ContextMenuDismissed {
                    page,
                    menu: MenuId(id),
                });
            }
            HostSignal::Picker {
                id,
                mode,
                accept_types,
                default_name,
            } => {
                self.events.push(BackendEvent::PickerOpened {
                    page,
                    picker: PickerId(id),
                    mode,
                    accept_types,
                    default_name,
                });
            }
        }
    }

    /// Title, loading and cursor changes the view reports.
    fn page_state(&mut self) {
        for (&page, p) in &mut self.pages {
            // A cursor change bumps no page-state generation: compare it on every pump.
            let cursor = p.view.cursor();
            if cursor != p.cursor {
                p.cursor = cursor;
                self.events.push(BackendEvent::CursorChanged {
                    page,
                    cursor: cursor.into(),
                });
            }
            let generation = p.view.page_state_generation();
            if generation == p.state_generation {
                continue;
            }
            p.state_generation = generation;
            let title = p.view.title();
            if title != p.title {
                p.title.clone_from(&title);
                self.events.push(BackendEvent::TitleChanged { page, title });
            }
            let loading = p.view.is_loading();
            if loading != p.loading {
                p.loading = loading;
                self.events.push(BackendEvent::LoadingChanged {
                    page,
                    loading: if loading {
                        LoadingState::Loading { progress: 0.0 }
                    } else {
                        LoadingState::Idle
                    },
                });
            }
        }
    }

    fn expire(&mut self) {
        let now = Instant::now();
        let expired: Vec<Ticket> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(ticket, _)| *ticket)
            .collect();
        for ticket in expired {
            self.held.retain(|dispatch| match dispatch {
                Dispatch::Main { ticket: t, .. } | Dispatch::Isolated { ticket: t, .. } => {
                    *t != ticket
                }
            });
            self.finish_js(ticket, JsOutcome::Timeout);
        }
        let late: Vec<Ticket> = self
            .fills
            .iter()
            .filter(|(_, fill)| fill.deadline <= now)
            .map(|(ticket, _)| *ticket)
            .collect();
        for ticket in late {
            self.fills.remove(&ticket);
            self.events.push(BackendEvent::FillCompleted {
                ticket,
                report: FillReport::TimedOut,
            });
        }
        let overdue: Vec<Ticket> = self
            .seals
            .iter()
            .filter(|(_, run)| run.deadline <= now)
            .map(|(ticket, _)| *ticket)
            .collect();
        for ticket in overdue {
            if let Some(mut run) = self.seals.remove(&ticket) {
                run.failed = true;
                run.log.push(json!({ "timeout": true }));
                self.finish_seal(ticket, run);
            }
        }
    }

    fn finish_seal(&mut self, ticket: Ticket, run: SealRun) {
        let sealed = !run.failed;
        self.last_seal.insert(
            run.page,
            json!({ "ticket": ticket.0, "sealed": sealed, "steps": run.log }),
        );
        self.events.push(BackendEvent::CredentialLockReady {
            page: run.page,
            ticket,
            sealed,
        });
    }

    fn seal_step(&mut self, ticket: Ticket, method: &str, outcome: Result<(), String>) {
        let Some(run) = self.seals.get_mut(&ticket) else {
            return;
        };
        let must = SEAL_COMMANDS
            .iter()
            .any(|(m, _, must)| *m == method && *must);
        if outcome.is_err() && must {
            run.failed = true;
        }
        run.log.push(json!({
            "method": method,
            "ok": outcome.is_ok(),
            "required": must,
        }));
        run.waiting = run.waiting.saturating_sub(1);
        if run.waiting == 0
            && let Some(run) = self.seals.remove(&ticket)
        {
            self.finish_seal(ticket, run);
        }
    }
}

impl CefBackend {
    /// Reports `view`'s toolbar responses and load milestones as page `page`'s events.
    fn watch_page(&self, page: PageId, view: &BrowserView) {
        let push = {
            let arrivals = Arc::clone(&self.arrivals);
            move |event: BackendEvent| lock(&arrivals).push(Arrival::Event(event))
        };
        {
            let push = push.clone();
            view.on_toolbar_response(move |response| {
                push(BackendEvent::ToolbarResponse(response.into_wire(page)));
            });
        }
        {
            let push = push.clone();
            view.on_load_start(move |url| {
                push(BackendEvent::Load(LoadEvent::Start {
                    page,
                    url: url.to_owned(),
                }));
            });
        }
        {
            let push = push.clone();
            view.on_load_end(move |url, status| {
                push(BackendEvent::Load(LoadEvent::End {
                    page,
                    url: url.to_owned(),
                    status,
                }));
            });
        }
        view.on_load_error(move |error, main_frame| {
            push(BackendEvent::Load(error.to_wire(page, main_frame)));
        });
        // All on the arrival queue, in order with the renderer's bindings.
        let arrivals = Arc::clone(&self.arrivals);
        view.on_document_commit(move |generation, url| {
            lock(&arrivals).push(Arrival::Commit(page, generation, url.to_owned()));
        });
        let arrivals = Arc::clone(&self.arrivals);
        view.on_document_favicon(move |generation, url, png| {
            lock(&arrivals).push(Arrival::Favicon(page, generation, url.to_owned(), png));
        });
        let arrivals = Arc::clone(&self.arrivals);
        view.on_document_address_change(move |generation, url| {
            lock(&arrivals).push(Arrival::Address(page, generation, url.to_owned()));
        });
    }
}

impl CefBackend {
    /// Opens `profile` and makes `page`'s view in it ([`PageBackend::create_page`]).
    fn make_page(
        &mut self,
        page: PageId,
        spec: PageSpec<'_>,
        profile: BrowserProfile,
    ) -> Result<(), BackendError> {
        let deadline = Instant::now() + PROFILE_TIMEOUT;
        loop {
            match WebRuntime::global().open_profile(&profile) {
                Ok(ProfileStatus::Ready) => break,
                Ok(ProfileStatus::Opening) if Instant::now() < deadline => {
                    pump();
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(ProfileStatus::Opening) => {
                    return Err(BackendError("the profile did not open in time".into()));
                }
                Err(err) => return Err(BackendError(format!("open profile: {err}"))),
            }
        }
        let network = match &spec.policy.network {
            None => None,
            Some(policy) => {
                let workers = self.panel_workers(&profile);
                Some(Arc::new(
                    HostNetworkPolicy::new(policy, workers).ok_or_else(|| {
                        BackendError("the panel's network policy is not valid".into())
                    })?,
                ))
            }
        };
        let scale = spec.scale_milli as f32 / 1000.0;
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: spec.width as f32 / scale,
            height: spec.height as f32 / scale,
        };
        let arm = self.arm_dir.join(format!("page-{}.arm", page.0));
        host_page::disarm(&arm);
        host_page::clear_inert_csp(&arm);
        if let Some(network) = network.as_deref() {
            host_page::write_inert_csp(&arm, &host_page::document_csp(network))
                .map_err(|err| BackendError(format!("page policy: {err}")))?;
        }
        let arrivals = Arc::clone(&self.arrivals);
        let signals: host_page::HostSignalSink = Arc::new(move |signal| {
            lock(&arrivals).push(Arrival::Signal(page, signal));
        });
        let view = BrowserView::create_hosted(
            bounds,
            scale,
            spec.url,
            &profile,
            network.clone().map(|n| n as Arc<dyn RequestPolicy>),
            &arm,
            signals,
        )
        .map_err(|err| BackendError(format!("create view: {err}")))?;
        let popups_to_tabs = Arc::new(AtomicBool::new(
            spec.policy.popups == PopupPolicy::RequestTab,
        ));
        {
            let (arrivals, to_tabs) = (Arc::clone(&self.arrivals), Arc::clone(&popups_to_tabs));
            view.on_open_tab(move |request| {
                if to_tabs.load(Ordering::Acquire) {
                    lock(&arrivals).push(Arrival::NewTab(page, request.url));
                }
            });
        }
        self.watch_page(page, &view);
        let gate = Arc::new(CdpGate::default());
        if let Some(cdp) = view.cdp() {
            let arrivals = Arc::clone(&self.arrivals);
            let gate = Arc::clone(&gate);
            let _listener = cdp.add_raw_event_listener(Arc::new(move |envelope: &Value| {
                // Events of the DevTools frontend's child sessions are the frontend's alone.
                if envelope.get("sessionId").is_some() {
                    return;
                }
                let Some(method) = envelope.get("method").and_then(Value::as_str) else {
                    return;
                };
                // Read the generation first: a gate that changes after it drops the event.
                let generation = gate.generation.load(Ordering::Acquire);
                if gate.closed.load(Ordering::Acquire) && !GATED_EVENTS.contains(&method) {
                    return;
                }
                let params = envelope.get("params").cloned().unwrap_or(Value::Null);
                lock(&arrivals).push(Arrival::CdpEvent(
                    page,
                    generation,
                    method.to_owned(),
                    params,
                ));
            }));
        }
        self.pages.insert(
            page,
            CefPage {
                view,
                profile,
                bridge: None,
                devtools_of: None,
                arm,
                network,
                popups_to_tabs,
                commits: HashMap::new(),
                documents: HashMap::new(),
                latest: None,
                state_generation: 0,
                title: String::new(),
                loading: true,
                painted: 0,
                blob_len: None,
                visible: true,
                cursor: CursorKind::Default,
                gate,
                favicons: DocumentFavicons::default(),
                input_frames: BTreeSet::new(),
                inflight_inputs: BTreeSet::new(),
            },
        );
        Ok(())
    }

    /// The worker rules of `profile`, for a panel page about to open in it. A profile with no
    /// other open page starts over unmounted, so nothing of an earlier mount carries over.
    fn panel_workers(&mut self, profile: &BrowserProfile) -> Arc<PanelWorkers> {
        let alone = !self
            .pages
            .values()
            .any(|p| p.devtools_of.is_none() && &p.profile == profile);
        let workers = Arc::clone(
            self.workers
                .entry(profile.clone())
                .or_insert_with(|| Arc::new(PanelWorkers::unmounted())),
        );
        if alone {
            workers.reset();
        }
        workers
    }
}

fn create_private_dir(dir: &Path) -> Result<(), BackendError> {
    std::fs::create_dir_all(dir)
        .and_then(|()| {
            std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        })
        .map_err(|err| BackendError(format!("{}: {err}", dir.display())))
}

impl PageBackend for CefBackend {
    fn create_page(&mut self, page: PageId, spec: PageSpec<'_>) -> Result<(), BackendError> {
        let profile = browser_profile(page, spec.profile);
        let made = self.make_page(page, spec, profile.clone());
        // An ephemeral profile whose page was never made ends at once.
        if made.is_err() && matches!(profile, BrowserProfile::Ephemeral(_)) {
            self.workers.remove(&profile);
            WebRuntime::global().close_profile(&profile);
        }
        made
    }

    fn close_page(&mut self, page: PageId, _reason: CloseReason) {
        self.inspects.remove(&page);
        self.automation.remove(&page);
        if let Some(p) = self.pages.remove(&page) {
            if let (Some(parent), Some(bridge)) = (p.devtools_of, p.bridge.as_ref()) {
                // Nothing in flight may reach a later companion: end the link first, and undo
                // the pause, breakpoints, inspect mode and child sessions the frontend left on
                // the page's session (CloseDevTools, the parent's close, the end of its term).
                let keep = self.automation.get(&parent).copied().unwrap_or_default();
                let teardown = bridge.close(keep);
                if bridge.emulation_overridden() {
                    self.frontend_emulation.insert(parent);
                }
                let stats = bridge.stats();
                self.retired.insert(
                    parent,
                    json!({
                        "companion": page.0,
                        "requests": stats.requests,
                        "replies": stats.replies,
                        "pending": bridge.pending(),
                        "open": bridge.is_open(),
                        "teardown": teardown,
                    }),
                );
                if self.devtools.get(&parent) == Some(&page) {
                    self.devtools.remove(&parent);
                }
                self.inspects.remove(&parent);
            }
            host_page::disarm(&p.arm);
            host_page::clear_inert_csp(&p.arm);
            p.view.close();
            // An ephemeral profile ends with its page (its companion only borrowed it).
            if p.devtools_of.is_none() && matches!(p.profile, BrowserProfile::Ephemeral(_)) {
                self.workers.remove(&p.profile);
                WebRuntime::global().close_profile(&p.profile);
            }
        }
        let orphaned: Vec<Ticket> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.page == page)
            .map(|(ticket, _)| *ticket)
            .collect();
        for ticket in orphaned {
            self.pending.remove(&ticket);
            self.isolated.remove(&ticket);
        }
        self.held.retain(|dispatch| dispatch.page() != page);
        self.paused.remove(&page);
        self.fills.retain(|_, fill| fill.page != page);
        self.seals.retain(|_, run| run.page != page);
        self.last_seal.remove(&page);
    }

    fn navigate(&mut self, page: PageId, url: &str) -> Result<(), BackendError> {
        self.page(page)?.view.load_url(url);
        Ok(())
    }

    fn history(&mut self, page: PageId, delta: i32) -> Result<(), BackendError> {
        let view = &self.page(page)?.view;
        match delta {
            0 => view.reload(),
            d if d < 0 => (0..d.unsigned_abs()).for_each(|_| view.go_back()),
            d => (0..d).for_each(|_| view.go_forward()),
        }
        Ok(())
    }

    fn set_policy(&mut self, page: PageId, policy: &PagePolicy) -> Result<(), BackendError> {
        let p = self.page(page)?;
        match (p.network.as_deref(), &policy.network) {
            (Some(HostNetworkPolicy::Rules(current)), Some(NetworkPolicy::Rules(next))) => {
                *current.write().unwrap_or_else(PoisonError::into_inner) = next.clone();
            }
            (
                Some(HostNetworkPolicy::Panel {
                    rules: current,
                    workers,
                }),
                Some(NetworkPolicy::Panel(next)),
            ) if PanelRules::new(next).is_some_and(|next| read(current).may_become(&next)) => {
                let next = PanelRules::new(next).ok_or_else(|| {
                    BackendError("the panel's network policy is not valid".into())
                })?;
                if *read(current) != next {
                    // Documents without a response read the page's policy from the sidecar;
                    // write it before the hooks admit the mounted origin.
                    host_page::write_inert_csp(
                        &p.arm,
                        &host_page::csp_with_worker_src(&next.content_security_policy()),
                    )
                    .map_err(|err| BackendError(format!("page policy: {err}")))?;
                    // The first mount: the profile's workers may reach the mounted origin now.
                    workers.hold(&next);
                    *current.write().unwrap_or_else(PoisonError::into_inner) = next;
                }
            }
            (None, None) => {}
            // Chromium fixes a view's request hooks when it is made (the registry refuses these
            // first).
            _ => {
                return Err(BackendError(
                    "a page keeps the network policy mode and panel origins it was made with"
                        .into(),
                ));
            }
        }
        p.popups_to_tabs
            .store(policy.popups == PopupPolicy::RequestTab, Ordering::Release);
        Ok(())
    }

    fn edit_command(
        &mut self,
        page: PageId,
        command: conn_web_proto::EditCommand,
    ) -> Result<(), BackendError> {
        use conn_web_proto::EditCommand as Wire;
        let command = match command {
            Wire::Copy => conn_web::EditCommand::Copy,
            Wire::Cut => conn_web::EditCommand::Cut,
            Wire::Paste => conn_web::EditCommand::Paste,
            Wire::SelectAll => conn_web::EditCommand::SelectAll,
            Wire::Undo => conn_web::EditCommand::Undo,
            Wire::Redo => conn_web::EditCommand::Redo,
        };
        let p = self
            .pages
            .get_mut(&page)
            .ok_or_else(|| BackendError(format!("no page {}", page.0)))?;
        let frame = p
            .view
            .execute_edit_command(command)
            .map_err(|err| BackendError(format!("edit command: {err}")))?;
        p.input_frames.insert(frame);
        Ok(())
    }

    fn input(&mut self, page: PageId, event: &InputEvent) -> Result<(), BackendError> {
        let input = self.next_input;
        let arrivals = Arc::clone(&self.arrivals);
        let p = self
            .pages
            .get_mut(&page)
            .ok_or_else(|| BackendError(format!("no page {}", page.0)))?;
        // A sequenced CDP input reports its answer to `arrivals`; the input barrier waits for it.
        let sent = |method: &str, params: Value| -> bool {
            let Some(cdp) = p.view.cdp() else {
                return false;
            };
            p.inflight_inputs.insert(input);
            let arrivals = Arc::clone(&arrivals);
            cdp.send(
                method,
                params,
                Box::new(move |_reply| {
                    lock(&arrivals).push(Arrival::InputDelivered(page, input));
                }),
            );
            true
        };
        let mut via_cdp = false;
        let view = &p.view;
        match event {
            InputEvent::Pointer {
                phase,
                x,
                y,
                modifiers: m,
            } => view.send_mouse_move(px(*x), px(*y), modifiers(*m), *phase == PointerPhase::Leave),
            InputEvent::Button {
                button: b,
                down,
                clicks,
                x,
                y,
                modifiers: m,
            } => {
                let clicks = i32::from(*clicks).max(1);
                if *down {
                    view.send_mouse_down(px(*x), px(*y), button(*b), clicks, modifiers(*m));
                } else {
                    view.send_mouse_up(px(*x), px(*y), button(*b), clicks, modifiers(*m));
                }
            }
            InputEvent::Wheel {
                x,
                y,
                delta_x,
                delta_y,
                modifiers: m,
            } => view.send_precise_mouse_wheel(
                px(*x),
                px(*y),
                px(*delta_x),
                px(*delta_y),
                modifiers(*m),
            ),
            InputEvent::Key {
                phase,
                key_code,
                text,
                modifiers: m,
            } => {
                via_cdp = dispatch_key(*phase, *key_code, text.as_deref(), *m, sent, |event| {
                    view.send_key_event(event)
                });
            }
            InputEvent::ImeCommit { text } => {
                via_cdp = dispatch_ime_commit(text, sent, |event| view.send_key_event(event));
            }
            InputEvent::Focus { focused } => view.set_focus(*focused),
        }
        if via_cdp {
            self.next_input += 1;
        } else {
            // Input that reached the view directly: the barrier fences every frame it may have
            // reached, a focused cross-process iframe included.
            let frames = p.view.input_target_frames();
            p.input_frames.extend(frames);
        }
        Ok(())
    }

    fn resize(
        &mut self,
        page: PageId,
        width: u32,
        height: u32,
        scale_milli: u32,
    ) -> Result<(), BackendError> {
        let scale = scale_milli as f32 / 1000.0;
        self.page(page)?
            .view
            .set_size(width as f32 / scale, height as f32 / scale, scale);
        Ok(())
    }

    fn set_visible(
        &mut self,
        page: PageId,
        visible: bool,
        mode: HiddenMode,
    ) -> Result<(), BackendError> {
        let p = self
            .pages
            .get_mut(&page)
            .ok_or_else(|| BackendError(format!("no page {}", page.0)))?;
        // The mode first: a hidden view shows under its old mode and hides again under the new.
        p.view.set_hidden_mode(mode.into());
        p.view.set_hidden(!visible);
        p.visible = visible;
        Ok(())
    }

    fn set_frame_rate(&mut self, page: PageId, frames_per_second: u32) -> Result<(), BackendError> {
        let rate = i32::try_from(frames_per_second).unwrap_or(conn_web::MAX_FRAME_RATE);
        // A view hidden with `KeepRunning` keeps the rate for when it is shown.
        self.page(page)?.view.set_frame_rate(rate);
        Ok(())
    }

    fn set_navigation_origin(
        &mut self,
        page: PageId,
        origin: Option<&str>,
    ) -> Result<(), BackendError> {
        self.page(page)?
            .view
            .set_navigation_origin(origin.map(str::to_owned));
        Ok(())
    }

    fn open_devtools(
        &mut self,
        parent: PageId,
        devtools: PageId,
        width: u32,
        height: u32,
        scale_milli: u32,
    ) -> Result<(), BackendError> {
        if self.devtools.contains_key(&parent) {
            return Err(BackendError("DevTools is already open".into()));
        }
        let inspected = self.page(parent)?;
        let profile = inspected.profile.clone();
        let scale = scale_milli as f32 / 1000.0;
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: width as f32 / scale,
            height: height as f32 / scale,
        };
        let arrivals = Arc::clone(&self.arrivals);
        let signals: host_page::HostSignalSink = Arc::new(move |signal| {
            lock(&arrivals).push(Arrival::Signal(devtools, signal));
        });
        let (view, bridge) = BrowserView::create_devtools_frontend(
            bounds,
            scale,
            &profile,
            &inspected.view,
            signals,
        )
        .map_err(|err| BackendError(format!("create DevTools: {err}")))?;
        self.devtools.insert(parent, devtools);
        self.pages.insert(
            devtools,
            CefPage {
                view,
                profile,
                bridge: Some(bridge),
                devtools_of: Some(parent),
                // Never written: a companion binds no documents.
                arm: self.arm_dir.join(format!("devtools-{}.arm", devtools.0)),
                network: None,
                popups_to_tabs: Arc::new(AtomicBool::new(false)),
                commits: HashMap::new(),
                documents: HashMap::new(),
                latest: None,
                state_generation: 0,
                title: String::new(),
                loading: true,
                painted: 0,
                blob_len: None,
                visible: true,
                cursor: CursorKind::Default,
                gate: Arc::new(CdpGate::default()),
                favicons: DocumentFavicons::default(),
                input_frames: BTreeSet::new(),
                inflight_inputs: BTreeSet::new(),
            },
        );
        Ok(())
    }

    fn inspect(&mut self, parent: PageId, x: f32, y: f32) {
        let Some(cdp) = self
            .devtools
            .contains_key(&parent)
            .then(|| self.pages.get(&parent).and_then(|p| p.view.cdp()))
            .flatten()
        else {
            return;
        };
        self.next_inspect += 1;
        let generation = self.next_inspect;
        // A newer Inspect replaces a pending one.
        self.inspects.insert(
            parent,
            InspectRun {
                generation,
                x,
                y,
                deadline: Instant::now() + INSPECT_TIMEOUT,
                point: None,
                node: None,
            },
        );
        self.last_inspect.insert(
            parent,
            json!({ "generation": generation, "view_point": [x, y], "delivered": false }),
        );
        let arrivals = Arc::clone(&self.arrivals);
        cdp.send(
            "Page.getLayoutMetrics",
            json!({}),
            Box::new(move |metrics| {
                lock(&arrivals).push(Arrival::InspectMetrics(parent, generation, metrics));
            }),
        );
    }

    fn devtools_emulation(&self, page: PageId) -> bool {
        self.frontend_emulation.contains(&page)
            || self
                .bridge_of(page)
                .is_some_and(DevToolsBridge::emulation_overridden)
    }

    fn answer_context_menu(&mut self, page: PageId, menu: MenuId, command: Option<i32>) {
        // Inspect never runs engine-side, whoever asks.
        let command = command.filter(|&c| c != INSPECT_COMMAND_ID);
        if let Some(p) = self.pages.get(&page) {
            p.view.answer_host_menu(menu.0, command);
        }
    }

    fn execute_js(
        &mut self,
        ticket: Ticket,
        page: PageId,
        document: DocumentId,
        origin: &str,
        world: &ScriptWorld,
        source: &str,
        timeout_ms: u32,
    ) -> Option<JsOutcome> {
        let binding = self
            .pages
            .get(&page)
            .and_then(|p| p.documents.get(&document))
            .filter(|binding| !binding.released)
            .cloned();
        let Some(binding) = binding else {
            return Some(JsOutcome::DocumentChanged { current: None });
        };
        let dispatch = match world {
            ScriptWorld::Main => Dispatch::Main {
                page,
                ticket,
                message: BrowserMessage::Execute {
                    ticket: ticket.0,
                    nonce: binding.nonce.clone(),
                    origin: origin.to_owned(),
                    source: source.to_owned(),
                },
            },
            ScriptWorld::Isolated { name } if !name.is_empty() => Dispatch::Isolated {
                page,
                ticket,
                world: name.clone(),
                expression: host_page::sealed_isolated_source(&binding.seal, source),
                timeout_ms,
            },
            ScriptWorld::Isolated { .. } => {
                return Some(JsOutcome::Exception {
                    message: "conn-cef-host: an isolated world needs a name; nothing ran".into(),
                });
            }
        };
        self.pending.insert(
            ticket,
            PendingJs {
                page,
                nonce: binding.nonce,
                deadline: Instant::now() + Duration::from_millis(u64::from(timeout_ms.max(1))),
            },
        );
        if self.paused.contains(&page) {
            self.held.push(dispatch);
        } else {
            self.send_dispatch(dispatch);
        }
        None
    }

    fn cdp(
        &mut self,
        ticket: Ticket,
        page: PageId,
        method: &str,
        params: &Value,
    ) -> Option<CdpOutcome> {
        if method.starts_with(HOOK_DOMAIN) {
            return Some(if self.test_hooks {
                self.hook(page, method)
            } else {
                CdpOutcome::Error {
                    code: -32601,
                    message: format!("'{method}' wasn't found"),
                }
            });
        }
        let Some(cdp) = self.pages.get(&page).and_then(|p| p.view.cdp()) else {
            return Some(CdpOutcome::Error {
                code: -32000,
                message: "no page".into(),
            });
        };
        let keep = self.automation.entry(page).or_default();
        match method {
            "Debugger.enable" => keep.keep_debugger = true,
            "Debugger.disable" => keep.keep_debugger = false,
            "Target.setAutoAttach" => {
                keep.keep_auto_attach = params
                    .get("autoAttach")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
            _ => {}
        }
        cdp.send(method, params.clone(), cdp_reply(&self.arrivals, ticket));
        None
    }

    fn reset_emulation(&mut self, page: PageId) {
        self.frontend_emulation.remove(&page);
        if let Some(bridge) = self.bridge_of(page) {
            bridge.clear_emulation();
        }
        let Some(cdp) = self.pages.get(&page).and_then(|p| p.view.cdp()) else {
            return;
        };
        for (method, params) in [
            ("Emulation.clearDeviceMetricsOverride", json!({})),
            ("Emulation.clearGeolocationOverride", json!({})),
            ("Emulation.clearIdleOverride", json!({})),
            (
                "Emulation.setEmulatedMedia",
                json!({ "media": "", "features": [] }),
            ),
            (
                "Emulation.setTouchEmulationEnabled",
                json!({ "enabled": false }),
            ),
            ("Emulation.setCPUThrottlingRate", json!({ "rate": 1 })),
            ("Emulation.setTimezoneOverride", json!({ "timezoneId": "" })),
            ("Emulation.setLocaleOverride", json!({})),
            (
                "Emulation.setScriptExecutionDisabled",
                json!({ "value": false }),
            ),
            (
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": false }),
            ),
            ("Emulation.setDefaultBackgroundColorOverride", json!({})),
            ("Emulation.setUserAgentOverride", json!({ "userAgent": "" })),
        ] {
            cdp.send(method, params, Box::new(|_| {}));
        }
    }

    fn set_document_blob(
        &mut self,
        page: PageId,
        _document: DocumentId,
        blob: Option<&OpaqueBlob>,
    ) {
        // The host keeps only the fact of a blob; its bytes never reach the engine or a log.
        if let Some(p) = self.pages.get_mut(&page) {
            p.blob_len = blob.map(|b| b.0.len());
        }
    }

    fn arm_document(
        &mut self,
        page: PageId,
        document: DocumentId,
        scripts: &[ArmedScript],
    ) -> Result<(), BackendError> {
        let arm = self.page(page)?.arm.clone();
        let armed = ArmedDocument {
            document: document.0,
            // Isolated-world scripts cannot run at document start; they are left out (no token).
            scripts: scripts
                .iter()
                .filter(|script| script.world == ScriptWorld::Main)
                .map(|script| host_page::ArmedScript {
                    id: script.id.clone(),
                    source: script.source.clone(),
                    origins: script.origins.clone(),
                })
                .collect(),
        };
        host_page::write_arm(&arm, &armed).map_err(|err| BackendError(format!("arm: {err}")))
    }

    fn bind_document(&mut self, page: PageId, commit: u64, document: DocumentId) {
        if let Some(p) = self.pages.get_mut(&page)
            && let Some(binding) = p.commits.remove(&commit)
        {
            // Earlier documents can never run a script again.
            p.documents.clear();
            let waiting = p.favicons.named(&binding.nonce, document);
            let address = p.favicons.named_address(&binding.nonce);
            p.documents.insert(document, binding);
            if let Some(icon) = waiting {
                self.events.push(BackendEvent::Favicon {
                    page,
                    document,
                    url: icon.url,
                    png: icon.png,
                });
            }
            // After the registry's `DocumentCommitted` handling, which runs this call.
            if let Some(address) = address {
                self.events.push(BackendEvent::AddressChanged {
                    page,
                    document: address.document,
                    url: address.url,
                    can_go_back: p.view.can_go_back(),
                    can_go_forward: p.view.can_go_forward(),
                });
            }
        }
    }

    fn answer_dialog(&mut self, page: PageId, dialog: DialogId, accept: bool, text: Option<&str>) {
        // The view answers each held dialog once and ignores one CEF already dismissed.
        if let Some(p) = self.pages.get(&page) {
            p.view.answer_host_dialog(dialog.0, accept, text);
        }
    }

    fn answer_picker(&mut self, page: PageId, picker: PickerId, paths: &[String]) {
        // A download continues to `paths[0]` with no Save panel, or is released unexecuted.
        if let Some(p) = self.pages.get(&page) {
            p.view.answer_host_picker(picker.0, paths);
        }
    }

    fn has_new_frame(&mut self, page: PageId) -> bool {
        self.pages
            .get(&page)
            .is_some_and(|p| p.visible && p.view.frame_generation() > p.painted)
    }

    fn paint(&mut self, page: PageId, _frame_no: u64, width: u32, height: u32, bgra: &mut [u8]) {
        let Some(p) = self.pages.get_mut(&page) else {
            return;
        };
        let Some(frame) = p.view.frame_if_newer(p.painted) else {
            return;
        };
        p.painted = frame.generation;
        copy_frame(&frame.bgra, frame.width, frame.height, bgra, width, height);
    }

    fn poll_events(&mut self) -> Vec<BackendEvent> {
        pump();
        let arrivals = std::mem::take(&mut *lock(&self.arrivals));
        for arrival in arrivals {
            self.arrival(arrival);
        }
        self.page_state();
        self.expire();
        self.settle_barriers();
        self.drive_inspects();
        std::mem::take(&mut self.events)
    }

    fn begin_credential_lock(&mut self, page: PageId, _document: DocumentId, ticket: Ticket) {
        let Some(p) = self.pages.get_mut(&page) else {
            self.events.push(BackendEvent::CredentialLockReady {
                page,
                ticket,
                sealed: false,
            });
            return;
        };
        p.gate.set(true);
        // No icon from now on, and none waiting is ever reported.
        p.favicons.lock();
        let cdp = p.view.cdp();
        // Nothing queued for the page may run after this: the registry already refused it.
        let dropped: Vec<Ticket> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.page == page)
            .map(|(ticket, _)| *ticket)
            .collect();
        for dropped in dropped {
            self.pending.remove(&dropped);
            self.isolated.remove(&dropped);
        }
        self.isolated.retain(|_, run| run.page != page);
        self.held.retain(|dispatch| dispatch.page() != page);
        self.inspects.remove(&page);
        self.automation.remove(&page);
        let Some(cdp) = cdp else {
            self.last_seal.insert(
                page,
                json!({ "ticket": ticket.0, "sealed": false, "steps": [] }),
            );
            self.events.push(BackendEvent::CredentialLockReady {
                page,
                ticket,
                sealed: false,
            });
            return;
        };
        self.seals.insert(
            ticket,
            SealRun {
                page,
                deadline: Instant::now() + SEAL_TIMEOUT,
                waiting: SEAL_COMMANDS.len(),
                failed: false,
                log: Vec::new(),
            },
        );
        for &(method, params, _) in SEAL_COMMANDS {
            let params = serde_json::from_str(params).unwrap_or_else(|_| json!({}));
            let arrivals = Arc::clone(&self.arrivals);
            cdp.send(
                method,
                params,
                Box::new(move |reply| {
                    lock(&arrivals).push(Arrival::Seal(ticket, method, reply.map(|_| ())));
                }),
            );
        }
    }

    fn end_credential_lock(&mut self, page: PageId) {
        if let Some(p) = self.pages.get_mut(&page) {
            p.gate.set(false);
            // Icons from before or during the lock stay dropped; fresh ones are reported again.
            p.favicons.unlock();
        }
    }

    fn fill_credential(
        &mut self,
        ticket: Ticket,
        spec: FillSpec<'_>,
        timeout: Duration,
    ) -> Option<FillReport> {
        let binding = self
            .pages
            .get(&spec.page)
            .and_then(|p| p.documents.get(&spec.document))
            .filter(|binding| !binding.released)
            .cloned();
        let Some(binding) = binding else {
            return Some(FillReport::DocumentChanged);
        };
        let message = BrowserMessage::FillCredential {
            ticket: ticket.0,
            nonce: binding.nonce.clone(),
            origin: spec.origin.to_owned(),
            field: match spec.field {
                CredentialField::Username => FillField::Username,
                CredentialField::Password => FillField::Password,
                CredentialField::Otp => FillField::Otp,
            },
            target: match spec.target {
                CredentialTarget::Selector(css) => FillTarget::Selector { css: css.clone() },
                CredentialTarget::Auto { prefer_focused } => FillTarget::Auto {
                    prefer_focused: *prefer_focused,
                },
            },
            value: RendererSecret::new(spec.value.expose()),
            lock: spec.lock,
        };
        // Never held for the test hooks' pause: a fill goes now or not at all.
        let sent = self
            .pages
            .get(&spec.page)
            .is_some_and(|p| p.view.send_host_message(&message));
        if !sent {
            // Nothing reached the renderer, but the host cannot prove why: fail closed.
            return Some(FillReport::InsertFailed);
        }
        self.fills.insert(
            ticket,
            PendingFill {
                page: spec.page,
                nonce: binding.nonce,
                deadline: Instant::now() + timeout,
            },
        );
        None
    }

    fn seal_barrier(
        &mut self,
        ticket: Ticket,
        page: PageId,
        timeout: Duration,
    ) -> Option<Result<(), BackendError>> {
        let Some(p) = self.pages.get_mut(&page) else {
            return Some(Err(BackendError(format!("no page {}", page.0))));
        };
        let inputs = p.inflight_inputs.clone();
        let mut fences = BTreeMap::new();
        let mut fenced = Vec::new();
        let mut gone = Vec::new();
        for frame in std::mem::take(&mut p.input_frames) {
            let fence = self.next_fence;
            self.next_fence += 1;
            // A frame that is gone has nothing left to handle.
            if p.view.send_seal_fence(&frame, fence) {
                fences.insert(fence, frame.clone());
                fenced.push(frame);
            } else {
                gone.push(frame);
            }
        }
        let log = json!({
            "ticket": ticket.0,
            "fenced_frames": fenced,
            "gone_frames": gone,
            "cdp_inputs": inputs.len(),
        });
        if inputs.is_empty() && fences.is_empty() {
            let mut log = log;
            log["outcome"] = json!("ok");
            self.last_barrier.insert(page, log);
            return Some(Ok(()));
        }
        self.barriers.insert(
            ticket,
            InputBarrier {
                page,
                deadline: Instant::now() + timeout,
                inputs,
                fences,
                log,
            },
        );
        None
    }
}

impl CefBackend {
    /// Answers every input barrier that drained, failed or timed out. A fence sent to a frame
    /// that detached since resolves: nothing is left there to handle.
    fn settle_barriers(&mut self) {
        let now = Instant::now();
        let tickets: Vec<Ticket> = self.barriers.keys().copied().collect();
        for ticket in tickets {
            let Some(barrier) = self.barriers.get_mut(&ticket) else {
                continue;
            };
            let outcome = match self.pages.get(&barrier.page) {
                None => Some(Err("the page closed".to_owned())),
                Some(p) => {
                    barrier
                        .fences
                        .retain(|_, frame| p.view.frame_attached(frame));
                    if barrier.inputs.is_empty() && barrier.fences.is_empty() {
                        Some(Ok(()))
                    } else if barrier.deadline <= now {
                        Some(Err(format!(
                            "the input barrier timed out with {} CDP inputs and {} fences unanswered",
                            barrier.inputs.len(),
                            barrier.fences.len()
                        )))
                    } else {
                        None
                    }
                }
            };
            let Some(outcome) = outcome else {
                continue;
            };
            if let Some(mut barrier) = self.barriers.remove(&ticket) {
                barrier.log["outcome"] = match &outcome {
                    Ok(()) => json!("ok"),
                    Err(err) => json!(err),
                };
                self.last_barrier.insert(barrier.page, barrier.log);
            }
            self.events
                .push(BackendEvent::SealBarrierDone { ticket, outcome });
        }
    }
}

fn fill_report(outcome: FillOutcome) -> FillReport {
    match outcome {
        FillOutcome::Filled => FillReport::Filled,
        FillOutcome::DocumentChanged => FillReport::DocumentChanged,
        FillOutcome::OriginMismatch => FillReport::OriginMismatch,
        FillOutcome::FieldNotFound => FillReport::FieldNotFound,
        FillOutcome::IncompatibleField => FillReport::IncompatibleField,
        FillOutcome::InsertFailed => FillReport::InsertFailed,
    }
}

/// Copies a `src_w`×`src_h` BGRA frame into a `dst_w`×`dst_h` buffer, top-left aligned; what the
/// source does not cover is cleared.
pub fn copy_frame(src: &[u8], src_w: u32, src_h: u32, dst: &mut [u8], dst_w: u32, dst_h: u32) {
    let (src_stride, dst_stride) = (src_w as usize * 4, dst_w as usize * 4);
    let row = src_stride.min(dst_stride);
    for y in 0..dst_h as usize {
        let Some(out) = dst.get_mut(y * dst_stride..(y + 1) * dst_stride) else {
            return;
        };
        match src.get(y * src_stride..y * src_stride + row) {
            Some(line) if y < src_h as usize => {
                out[..row].copy_from_slice(line);
                out[row..].fill(0);
            }
            _ => out.fill(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_web_proto::{NetworkRule, PanelNetworkPolicy};
    use std::cell::Cell;

    #[test]
    fn bounded_work_expires_only_past_its_limit() {
        let (tx, expired) = mpsc::channel();
        let late = tx.clone();
        let out = bounded(
            Duration::from_millis(1),
            // Returns only once the limit passed.
            || expired.recv_timeout(Duration::from_secs(30)),
            move || late.send("expired").expect("send"),
        );
        assert_eq!(out, Ok("expired"), "work past its limit is reported");

        let out = bounded(
            Duration::from_secs(3600),
            || 7,
            move || tx.send("expired").expect("send"),
        );
        assert_eq!(out, 7);
        assert_eq!(
            expired.recv_timeout(Duration::from_secs(30)),
            Err(mpsc::RecvTimeoutError::Disconnected),
            "finished work ends its watch at once, unreported"
        );
    }

    #[test]
    fn shutdown_close_wait_skips_pumping_when_already_closed() {
        let start = Instant::now();
        shutdown_close_wait(
            std::iter::empty::<()>(),
            |_| unreachable!(),
            || 0,
            || start,
            || panic!("no browser needs a pump"),
            |_| panic!("no browser needs a wait"),
        );
    }

    #[test]
    fn shutdown_close_wait_drains_browsers_after_pages_were_removed() {
        let live = Cell::new(2);
        let start = Instant::now();
        let elapsed = Cell::new(Duration::ZERO);
        shutdown_close_wait(
            std::iter::empty::<()>(),
            |_| unreachable!(),
            || live.get(),
            || start + elapsed.get(),
            || live.set(live.get() - 1),
            |delay| elapsed.set(elapsed.get() + delay),
        );
        assert_eq!(live.get(), 0, "wait for both callbacks");
        assert_eq!(
            elapsed.get(),
            CLOSE_PUMP_INTERVAL,
            "only sleep between pumps"
        );
    }

    #[test]
    fn shutdown_close_wait_bounds_a_missing_close_callback() {
        let start = Instant::now();
        let elapsed = Cell::new(Duration::ZERO);
        let pumps = Cell::new(0);
        shutdown_close_wait(
            std::iter::empty::<()>(),
            |_| unreachable!(),
            || 1,
            || start + elapsed.get(),
            || {
                pumps.set(pumps.get() + 1);
                elapsed.set(elapsed.get() + Duration::from_millis(3));
            },
            |delay| elapsed.set(elapsed.get() + delay),
        );
        assert!(pumps.get() > 0, "keep pumping until the deadline");
        assert_eq!(elapsed.get(), CLOSE_GRACE, "cap the final sleep");
    }

    #[test]
    fn shutdown_close_wait_closes_open_pages_before_pumping() {
        let start = Instant::now();
        let mut closed = Vec::new();
        let live = Cell::new(2);
        shutdown_close_wait(
            [1, 2].into_iter(),
            |id| {
                assert_eq!(live.get(), 2, "request both closes before pumping");
                closed.push(id);
            },
            || live.get(),
            || start,
            || live.set(0),
            |_| panic!("both closes completed on the first pump"),
        );
        assert_eq!(closed, [1, 2], "close every open page once");
        assert_eq!(live.get(), 0, "wait until both browsers close");
    }

    #[test]
    fn key_contract_cdp_and_cef_insert_only_char_once() {
        for text in ["a", "!", "€", "😀", "\r"] {
            let down = KeyEvent {
                kind: KeyEventKind::RawKeyDown,
                windows_key_code: 65,
                character: u16::from(b'a'),
                modifiers: conn_web::Modifiers {
                    alt: text == "€",
                    shift: text == "!",
                    ..Default::default()
                },
                ..Default::default()
            };
            for use_cdp in [true, false] {
                let mut calls = Vec::new();
                let mut native = Vec::new();
                let up = conn_web::host_runtime::key_input(&KeyEvent {
                    kind: KeyEventKind::KeyUp,
                    ..down
                });
                for input in conn_web::host_runtime::key_down_inputs(&down, Some(text)).chain([up])
                {
                    let InputEvent::Key {
                        phase,
                        key_code,
                        text,
                        modifiers,
                    } = input
                    else {
                        panic!("expected a key event");
                    };
                    let sent = dispatch_key(
                        phase,
                        key_code,
                        text.as_deref(),
                        modifiers,
                        |method, params| {
                            assert_eq!(method, "Input.dispatchKeyEvent");
                            calls.push(params);
                            use_cdp
                        },
                        |event| native.push(event),
                    );
                    assert_eq!(sent, use_cdp);
                }
                assert_eq!(calls.len(), 3);
                assert_eq!(calls[0]["type"], "rawKeyDown");
                assert_eq!(calls[1]["type"], "char");
                assert_eq!(calls[1]["text"], text);
                assert_eq!(calls[1]["unmodifiedText"], text);
                assert_eq!(
                    calls[1]["modifiers"],
                    if text == "€" {
                        1
                    } else if text == "!" {
                        8
                    } else {
                        0
                    }
                );
                assert_eq!(calls[2]["type"], "keyUp");
                for key in [&calls[0], &calls[2]] {
                    assert!(key.get("text").is_none() && key.get("unmodifiedText").is_none());
                }
                if use_cdp {
                    assert!(native.is_empty(), "CDP already dispatched the event");
                } else {
                    let expected = std::iter::once((KeyEventKind::RawKeyDown, 0))
                        .chain(text.encode_utf16().map(|unit| (KeyEventKind::Char, unit)))
                        .chain([(KeyEventKind::KeyUp, 0)])
                        .collect::<Vec<_>>();
                    assert_eq!(
                        native
                            .iter()
                            .map(|e| (e.kind, e.character))
                            .collect::<Vec<_>>(),
                        expected
                    );
                    assert!(
                        native.iter().all(|e| e.modifiers == down.modifiers
                            && e.unmodified_character == e.character)
                    );
                }
            }
        }
    }

    #[test]
    fn key_contract_legacy_down_text_is_ignored_on_both_paths() {
        for phase in [KeyPhase::Down, KeyPhase::Up] {
            let mut native = Vec::new();
            dispatch_key(
                phase,
                65,
                Some("a"),
                conn_web_proto::Modifiers::default(),
                |_, params| {
                    assert!(params.get("text").is_none() && params.get("unmodifiedText").is_none());
                    assert_eq!(
                        params["type"],
                        if phase == KeyPhase::Down {
                            "rawKeyDown"
                        } else {
                            "keyUp"
                        }
                    );
                    false
                },
                |event| native.push(event),
            );
            assert_eq!(native.len(), 1);
            assert_eq!(native[0].character, 0);
        }
    }

    #[test]
    fn key_contract_ime_has_its_own_insert_text_or_utf16_path() {
        let text = "日🌙";
        for use_cdp in [true, false] {
            let mut native = Vec::new();
            let sent = dispatch_ime_commit(
                text,
                |method, params| {
                    assert_eq!(method, "Input.insertText");
                    assert_eq!(params, json!({ "text": text }));
                    use_cdp
                },
                |event| {
                    assert_eq!(event.kind, KeyEventKind::Char);
                    native.push(event.character);
                },
            );
            assert_eq!(sent, use_cdp);
            assert_eq!(
                String::from_utf16(&native).expect("valid UTF-16"),
                if use_cdp { "" } else { text }
            );
        }
    }

    #[test]
    fn network_rules_match_exact_origins_and_kinds_in_order() {
        let policy = RuleNetworkPolicy {
            rules: vec![
                NetworkRule {
                    origin: "https://a.test".into(),
                    kinds: vec![conn_web_proto::RequestKind::Fetch],
                    verdict: Verdict::Block,
                },
                NetworkRule {
                    origin: "https://a.test".into(),
                    kinds: Vec::new(),
                    verdict: Verdict::Allow,
                },
            ],
            default: Verdict::Block,
            content_security_policy: None,
        };
        let fetch = conn_web_proto::RequestKind::Fetch;
        let nav = conn_web_proto::RequestKind::Navigation;
        assert_eq!(
            network_verdict(&policy, fetch, "https://a.test/x"),
            Verdict::Block
        );
        assert_eq!(
            network_verdict(&policy, nav, "https://a.test/x"),
            Verdict::Allow
        );
        assert_eq!(
            network_verdict(&policy, nav, "https://a.test.evil/"),
            Verdict::Block
        );
        assert_eq!(
            network_verdict(&policy, nav, "https://b.test/"),
            Verdict::Block
        );
    }

    #[test]
    fn panel_policies_are_the_hosts_derivation() {
        let panel = HostNetworkPolicy::new(
            &NetworkPolicy::Panel(PanelNetworkPolicy {
                mounted_origin: Some("http://127.0.0.1:5173/".into()),
                bridge_origin: None,
            }),
            Arc::new(PanelWorkers::unmounted()),
        )
        .expect("valid panel");
        assert!(panel.allows(RequestKind::Navigation, "http://127.0.0.1:5173/x"));
        assert!(!panel.allows(RequestKind::Popup, "http://127.0.0.1:5173/x"));
        assert!(!panel.allows_redirect(RequestKind::Navigation, "about:blank"));
        assert!(panel.allows(RequestKind::Navigation, "about:blank"));
        assert_eq!(
            panel.content_security_policy().as_deref(),
            Some("connect-src http://127.0.0.1:5173 ws://127.0.0.1:5173 data: blob:")
        );
        assert!(
            HostNetworkPolicy::new(
                &NetworkPolicy::Panel(PanelNetworkPolicy {
                    mounted_origin: Some("http://panel.test".into()),
                    bridge_origin: None,
                }),
                Arc::new(PanelWorkers::unmounted()),
            )
            .is_none(),
            "plain http off loopback"
        );
        let unmounted = HostNetworkPolicy::new(
            &NetworkPolicy::Panel(PanelNetworkPolicy {
                mounted_origin: None,
                bridge_origin: None,
            }),
            Arc::new(PanelWorkers::unmounted()),
        )
        .expect("an unmounted panel");
        assert!(unmounted.allows(RequestKind::Navigation, "about:blank"));
        assert!(unmounted.allows(RequestKind::Subresource, "data:image/png;base64,AA=="));
        assert!(!unmounted.allows(RequestKind::Navigation, "https://a.test/"));
        assert_eq!(
            unmounted.content_security_policy().as_deref(),
            Some("connect-src 'none'")
        );
    }

    fn panel(
        mounted: Option<&str>,
        bridge: Option<&str>,
        workers: &Arc<PanelWorkers>,
    ) -> HostNetworkPolicy {
        HostNetworkPolicy::new(
            &NetworkPolicy::Panel(PanelNetworkPolicy {
                mounted_origin: mounted.map(str::to_owned),
                bridge_origin: bridge.map(str::to_owned),
            }),
            Arc::clone(workers),
        )
        .expect("valid panel")
    }

    #[test]
    fn workers_reach_the_mount_and_never_a_pages_own_bridge() {
        const MOUNT: &str = "http://127.0.0.1:5173";
        const BRIDGE_A: &str = "http://127.0.0.1:41001";
        const BRIDGE_B: &str = "http://127.0.0.1:41002";
        // Two pages of one persistent profile: one mount, a bridge each.
        let workers = Arc::new(PanelWorkers::unmounted());
        let a = panel(Some(MOUNT), Some(BRIDGE_A), &workers);
        let b = panel(Some(MOUNT), Some(BRIDGE_B), &workers);
        for (page, own, other) in [(&a, BRIDGE_A, BRIDGE_B), (&b, BRIDGE_B, BRIDGE_A)] {
            assert!(page.allows(RequestKind::Fetch, &format!("{own}/api")));
            assert!(!page.allows(RequestKind::Fetch, &format!("{other}/api")));
            let csp = page.content_security_policy().unwrap_or_default();
            assert!(csp.contains(own) && !csp.contains(other), "{csp}");
            let held = page
                .worker_policy()
                .expect("a panel names its worker policy");
            assert!(held.allows(RequestKind::Fetch, &format!("{MOUNT}/data")));
            assert!(held.allows(RequestKind::Subresource, &format!("{MOUNT}/x.js")));
            for bridge in [BRIDGE_A, BRIDGE_B] {
                assert!(!held.allows(RequestKind::Fetch, &format!("{bridge}/api")));
                assert!(!held.allows(RequestKind::Subresource, &format!("{bridge}/x.js")));
                assert!(!held.allows_redirect(RequestKind::Fetch, &format!("{bridge}/api")));
            }
        }

        // A panel served by its bridge: its workers reach that one origin, nothing else.
        let alone = Arc::new(PanelWorkers::unmounted());
        let served = panel(Some(BRIDGE_A), Some(BRIDGE_A), &alone);
        let held = served.worker_policy().expect("worker policy");
        assert!(held.allows(RequestKind::Fetch, &format!("{BRIDGE_A}/assets/app.js")));
        assert!(!held.allows(RequestKind::Fetch, &format!("{BRIDGE_B}/api")));

        // Rule pages keep holding their workers to their own policy.
        let rules = HostNetworkPolicy::new(
            &NetworkPolicy::Rules(RuleNetworkPolicy {
                rules: vec![],
                default: Verdict::Allow,
                content_security_policy: None,
            }),
            Arc::new(PanelWorkers::unmounted()),
        )
        .expect("rules");
        assert!(rules.worker_policy().is_none());
    }

    #[test]
    fn a_first_mount_moves_the_profiles_workers_to_the_mount() {
        const MOUNT: &str = "http://127.0.0.1:5173";
        const BRIDGE: &str = "http://127.0.0.1:41001";
        let workers = Arc::new(PanelWorkers::unmounted());
        let page = panel(None, Some(BRIDGE), &workers);
        let held = page.worker_policy().expect("worker policy");
        assert!(!held.allows(RequestKind::Fetch, &format!("{MOUNT}/data")));
        assert!(!held.allows(RequestKind::Fetch, &format!("{BRIDGE}/api")));
        // What `set_policy` does on the page's first mount.
        let HostNetworkPolicy::Panel {
            rules,
            workers: own,
        } = &page
        else {
            unreachable!("a panel");
        };
        let next = PanelRules::new(&PanelNetworkPolicy {
            mounted_origin: Some(MOUNT.into()),
            bridge_origin: Some(BRIDGE.into()),
        })
        .expect("valid");
        assert!(read(rules).may_become(&next));
        own.hold(&next);
        assert!(held.allows(RequestKind::Fetch, &format!("{MOUNT}/data")));
        assert!(!held.allows(RequestKind::Fetch, &format!("{BRIDGE}/api")));
        // A profile whose pages all closed starts over unmounted.
        workers.reset();
        assert!(!held.allows(RequestKind::Fetch, &format!("{MOUNT}/data")));
    }

    #[test]
    fn frames_copy_top_left_and_clear_the_rest() {
        let src = vec![7u8; 2 * 2 * 4];
        let mut dst = vec![1u8; 3 * 3 * 4];
        copy_frame(&src, 2, 2, &mut dst, 3, 3);
        let row = |y: usize| &dst[y * 12..(y + 1) * 12];
        assert!(row(0)[..8].iter().all(|&b| b == 7) && row(0)[8..].iter().all(|&b| b == 0));
        assert!(row(1)[..8].iter().all(|&b| b == 7));
        assert!(row(2).iter().all(|&b| b == 0));
    }

    #[test]
    fn isolated_answers_distinguish_seal_refusals_from_exceptions() {
        let refused = json!({ "exceptionDetails": { "exception": {
            "description": format!("Error: {}", host_page::SEAL_ERROR) } } });
        assert!(matches!(
            isolated_arrival(Ticket(1), &refused),
            Arrival::IsolatedRefused(_)
        ));
        let threw =
            json!({ "exceptionDetails": { "exception": { "description": "Error: boom" } } });
        assert!(
            matches!(isolated_arrival(Ticket(1), &threw), Arrival::IsolatedThrew(_, m) if m.contains("boom"))
        );
        let value = json!({ "result": { "type": "number", "value": 3 } });
        assert!(
            matches!(isolated_arrival(Ticket(1), &value), Arrival::IsolatedValue(_, v) if v == "3")
        );
    }
}
