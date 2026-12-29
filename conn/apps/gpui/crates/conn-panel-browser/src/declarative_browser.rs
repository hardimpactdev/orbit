//! Out-of-process declarative native Browser panel host (default).
//!
//! Enabled by default; set `CONN_DECLARATIVE_BROWSER=0` (or `false`) to fall back to the legacy
//! in-process [`BrowserPanel`] toolbar. Set `CONN_DECLARATIVE_BROWSER_BIN` to point at a custom
//! `conn-browser-panel` binary. When no `conn-browser-panel` binary is found, the app logs once
//! and uses the in-process [`BrowserPanel`] instead.
//! Spawns the standalone GPUI-free `conn-browser-panel` binary via [`conn_process::OwnedChild`],
//! reconciles its declarative [`UiNode`] tree directly into native GPUI elements (`conn-ui`
//! tokens, `a11y_button`, superheroicons, native `InputState`), and mounts a real host-owned
//! [`BrowserPanel`] (with its built-in toolbar hidden) inside [`UiNode::BrowserSlot`].
//!
//! Because every live [`BrowserPanel`] surface is owned by this host and keyed by `surface_id`,
//! restarting or rebuilding `conn-browser-panel` hot-swaps the native toolbar in place without
//! restarting `ConnMacApp` or losing open web pages, while preserving full feature parity with
//! [`BrowserPanel`] (Annotations, Vault logins & passkeys, Laravel toolbar, context menus,
//! history/new-tab page, `preview_host`, and macOS Annotator hit-testing).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use conn_panel_proto::{
    BrowserCmd, ColorScheme, HostSlotKind, IconName, PanelInbound, PanelOutbound, UiEventKind,
    UiNode, decode_line, encode_line,
};
use conn_process::OwnedChild;
use conn_state::{AnnotationRecord, BrowserTabId};
use conn_theme::Tokens;
use conn_ui::RT;
use conn_ui::text::sanitize_single_line;
use conn_ui::theme::MONO_FONT;
use conn_web::{NewTabRequest, Rect as WebRect};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{
    Escape, InputEditsEvent, InputEvent, InputState, MoveDown, MoveUp,
};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, EventEmitter, Focusable as _, IntoElement, ParentElement,
    Render, SharedString, Styled, Subscription, Task, Window, div, px,
};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::task::JoinHandle;

use super::address_completion::{AddressCompletion, render_completions};
use super::browser::{
    BrowserChromeSnapshot, BrowserPanel, BrowserTabEvent, Navigation, bar_input, bar_spinning_icon,
};
use crate::preview_host::{BrowserHandle, Handles, PageFacts};
use crate::toolbar_region::ToolbarRegion;
use conn_annotations::AnnotationAction;
#[cfg(feature = "panel-web-toolbar")]
use conn_panel_web_toolbar::WebToolbarEvent;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{self, BarButtonState, ConnTooltipExt as _};
use conn_ui::color::to_hsla;

const ENV_ENABLE: &str = "CONN_DECLARATIVE_BROWSER";
const ENV_BIN: &str = "CONN_DECLARATIVE_BROWSER_BIN";
#[cfg(any(test, not(feature = "test-support")))]
const BINARY_NAME: &str = "conn-browser-panel";
const DEFAULT_OWNER_KEY: &str = "default";
/// The toolbar's address field in the child's tree.
const ADDRESS_INPUT_ID: &str = "url.input";
/// The most typed texts remembered until the child's tree shows one of them.
const MAX_SENT_DRAFTS: usize = 64;
/// Hidden browser surfaces kept alive alongside the shown one, matching `RightPanel`'s cap.
const MAX_PARKED_SURFACES: usize = 6;
const DEFAULT_HIDDEN_BOUNDS: WebRect = WebRect {
    x: 0.0,
    y: 0.0,
    width: 900.0,
    height: 700.0,
};

/// Events emitted by [`DeclarativeBrowserPanel`] so `RightPanel` and `ConnMacApp` keep the tab strip,
/// saved thread layout, annotations queue, Laravel SQL handoff, and `preview_host` in sync.
#[derive(Clone, Debug)]
pub enum DeclarativeBrowserEvent {
    TitleChanged,
    AddressChanged,
    NavChanged,
    /// A page asked for a new tab; the second field is the asking page's tab.
    OpenTab(NewTabRequest, Option<BrowserTabId>),
    Annotation(AnnotationAction),
    #[cfg(feature = "panel-web-toolbar")]
    OpenDatabaseQuery(String),
    /// A debug-bar source link: `file` is relative to the project root (Files panel).
    #[cfg(feature = "panel-web-toolbar")]
    OpenSource {
        file: String,
        line: Option<usize>,
    },
}

impl EventEmitter<DeclarativeBrowserEvent> for DeclarativeBrowserPanel {}

#[cfg(any(test, feature = "test-support"))]
std::thread_local! {
    static TEST_ENABLED_OVERRIDE: RefCell<Option<bool>> = const { RefCell::new(None) };
    static TEST_BINARY_OVERRIDE: RefCell<Option<Option<PathBuf>>> = const { RefCell::new(None) };
}

/// Thread-local override for [`is_enabled`] in tests so parallel tests never race on process env.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct TestDeclarativeBrowserGuard {
    previous_enabled: Option<bool>,
    previous_binary: Option<Option<PathBuf>>,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestDeclarativeBrowserGuard {
    fn drop(&mut self) {
        let previous_enabled = self.previous_enabled.take();
        let previous_binary = self.previous_binary.take();
        TEST_ENABLED_OVERRIDE.with(|slot| *slot.borrow_mut() = previous_enabled);
        TEST_BINARY_OVERRIDE.with(|slot| *slot.borrow_mut() = previous_binary);
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_test_enabled(enabled: Option<bool>) -> TestDeclarativeBrowserGuard {
    let previous_enabled = TEST_ENABLED_OVERRIDE.with(|slot| {
        let prev = *slot.borrow();
        *slot.borrow_mut() = enabled;
        prev
    });
    // No binary is pinned, so the panel draws its built-in toolbar and page: `resolve_binary_path`
    // finds none in tests, and deterministic GPUI tests forbid a child's off-thread wakes.
    let previous_binary = TEST_BINARY_OVERRIDE.with(|slot| slot.replace(None));
    TestDeclarativeBrowserGuard {
        previous_enabled,
        previous_binary,
    }
}

/// Returns `true` when the declarative browser panel is enabled (default `true`).
///
/// Set `CONN_DECLARATIVE_BROWSER=0` or `CONN_DECLARATIVE_BROWSER=false` to opt out back to the
/// legacy in-process [`BrowserPanel`] toolbar. Setting `CONN_DECLARATIVE_BROWSER_BIN` always
/// enables the declarative browser.
///
/// When the `conn-browser-panel` binary cannot be found ([`resolve_binary_path`] returns `None`),
/// this returns `false` so every browser tab uses the legacy in-process [`BrowserPanel`] instead of
/// an error page. The lookup runs once per process and logs one line when it falls back.
#[must_use]
pub fn is_enabled() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(overridden) = TEST_ENABLED_OVERRIDE.with(|slot| *slot.borrow()) {
        return overridden;
    }
    let requested = is_enabled_from_values(
        std::env::var_os(ENV_ENABLE).as_deref(),
        std::env::var_os(ENV_BIN).as_deref(),
    );
    requested && declarative_binary_available()
}

/// Whether the declarative browser runs, given the env request and the resolved child binary.
/// A missing binary selects the in-process [`BrowserPanel`].
fn uses_declarative_browser(requested: bool, binary: Option<&Path>) -> bool {
    requested && binary.is_some()
}

fn declarative_binary_available() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    {
        // Tests that pin the binary (`Some(None)` = missing) exercise the fallback; others keep
        // the built-in declarative tree that `spawn_child` renders without a child process.
        TEST_BINARY_OVERRIDE.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_none_or(|binary| uses_declarative_browser(true, binary.as_deref()))
        })
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *AVAILABLE.get_or_init(|| {
            let binary = resolve_binary_path();
            let available = uses_declarative_browser(true, binary.as_deref());
            if !available {
                log::warn!(
                    "declarative browser binary `{BINARY_NAME}` not found; falling back to the in-process browser panel"
                );
            }
            available
        })
    }
}

#[cfg(test)]
fn set_test_binary(binary: Option<Option<PathBuf>>) -> TestDeclarativeBrowserGuard {
    let previous_enabled = TEST_ENABLED_OVERRIDE.with(|slot| slot.borrow_mut().take());
    let previous_binary = TEST_BINARY_OVERRIDE.with(|slot| slot.replace(binary));
    TestDeclarativeBrowserGuard {
        previous_enabled,
        previous_binary,
    }
}

fn is_enabled_from_values(flag: Option<&std::ffi::OsStr>, bin: Option<&std::ffi::OsStr>) -> bool {
    if bin.is_some_and(|value| !value.is_empty()) {
        return true;
    }
    let Some(raw) = flag else {
        return true;
    };
    let text = raw.to_string_lossy();
    let trimmed = text.trim();
    trimmed.is_empty() || (trimmed != "0" && !trimmed.eq_ignore_ascii_case("false"))
}

/// Resolves the `conn-browser-panel` binary path:
/// 1. `CONN_DECLARATIVE_BROWSER_BIN` if set and non-empty
/// 2. Sibling binary next to `std::env::current_exe()`
/// 3. Most recently modified `target/{debug,release}/conn-browser-panel` found walking up from
///    `current_exe()`, `current_dir()`, or the compile-time workspace root.
#[must_use]
pub fn resolve_binary_path() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    {
        if let Some(overridden) = TEST_BINARY_OVERRIDE.with(|slot| slot.borrow().clone()) {
            return overridden;
        }
        // Deterministic GPUI `TestAppContext` tests forbid off-thread Tokio wakes, so never
        // auto-discover and spawn an external `conn-browser-panel` binary under `cfg(test)`.
        None
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        if let Some(explicit) = std::env::var_os(ENV_BIN).filter(|v| !v.is_empty()) {
            return Some(PathBuf::from(explicit));
        }

        let mut search_roots = Vec::new();
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            let sibling = dir.join(BINARY_NAME);
            if sibling.is_file() {
                return Some(sibling);
            }
            search_roots.push(dir.to_path_buf());
        }
        if let Ok(cwd) = std::env::current_dir() {
            search_roots.push(cwd);
        }
        if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR") {
            search_roots.push(PathBuf::from(manifest_dir));
        }

        resolve_binary_in_roots(&search_roots)
    }
}

#[cfg(any(test, not(feature = "test-support")))]
fn resolve_binary_in_roots(roots: &[PathBuf]) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for root in roots {
        for ancestor in root.ancestors() {
            for profile in ["debug", "release"] {
                let candidate = ancestor.join("target").join(profile).join(BINARY_NAME);
                if !candidate.is_file() {
                    continue;
                }
                let mtime = file_mtime(&candidate).unwrap_or(SystemTime::UNIX_EPOCH);
                let replace = match &best {
                    None => true,
                    Some((best_mtime, _)) => mtime > *best_mtime,
                };
                if replace {
                    best = Some((mtime, candidate));
                }
            }
        }
    }
    best.map(|(_, path)| path)
}

fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Maps a protocol [`IconName`] onto Conn's embedded superheroicons 16/solid asset path.
#[must_use]
pub(super) const fn icon_asset(icon: IconName) -> &'static str {
    match icon {
        IconName::ArrowLeft => "superhero/arrow-left.svg",
        IconName::ArrowRight => "superhero/arrow-right.svg",
        IconName::Refresh => "superhero/refresh.svg",
        IconName::Plus => "superhero/add.svg",
        IconName::X => "superhero/close.svg",
        IconName::Code => "superhero/code.svg",
        IconName::ComputerDesktop => "superhero/desktop.svg",
        IconName::ExternalLink => "superhero/external-link.svg",
        IconName::Globe => "superhero/globe.svg",
        IconName::DeviceMobile => "superhero/phone.svg",
        IconName::Sun => "superhero/theme-light.svg",
        IconName::Moon => "superhero/theme-dark.svg",
        IconName::RotateCw => "superhero/rotate-forward.svg",
        IconName::Key => "superhero/key.svg",
    }
}

struct ManagedInput {
    state: Entity<InputState>,
    /// The surface whose value the field holds. Every tab has its own draft in the child.
    surface_id: Option<String>,
    last_child_value: String,
    /// Typed texts the child was told of since `last_child_value`, oldest first. A tree made
    /// before it read the newest one shows an older one, which must not undo the typing.
    sent_drafts: VecDeque<String>,
    /// The page's new address, which the field shows from the next draw on. The child's tree
    /// cannot tell it from typed text that happens to be the same.
    page_address: Option<String>,
    completion: AddressCompletion,
    submit_id: Rc<RefCell<Option<String>>>,
    syncing_from_child: Rc<Cell<bool>>,
    _subscriptions: [Subscription; 3],
}

impl ManagedInput {
    /// Whether `value` is typed text coming back from the child.
    fn takes_echo(&mut self, value: &str, cx: &App) -> bool {
        match self.sent_drafts.iter().position(|sent| sent == value) {
            Some(index) => {
                self.sent_drafts.drain(..=index);
                true
            }
            None => self.completion.draft(&self.state, cx) == value,
        }
    }

    /// Shows `value`, which nobody typed.
    fn show(&mut self, value: &str, window: &mut Window, cx: &mut App) {
        self.completion.reset(value.to_owned());
        if self.state.read(cx).value().as_ref() != value {
            self.syncing_from_child.set(true);
            self.state.update(cx, |state, cx| {
                state.set_value(value.to_owned(), window, cx);
            });
            self.syncing_from_child.set(false);
        }
    }

    /// Remembers a value the child will hold for the tab, in order.
    fn note_sent(&mut self, value: String) {
        self.sent_drafts.push_back(value);
        if self.sent_drafts.len() > MAX_SENT_DRAFTS {
            self.sent_drafts.pop_front();
        }
    }
}

/// What the user typed in a tab's address field and did not submit. The child holds it too, but
/// a restarted child starts from the page's address.
struct AddressDraft {
    text: String,
    /// The page's address then. A new one takes the draft's place.
    page: String,
}

/// A restarted child on its way back to the shown tab. It first shows its owner's first tab, and
/// addresses before drafts: none of that may reach the field.
struct Restoring {
    surface_id: String,
    /// What the field shows once the child is back.
    address: String,
}

/// Live host-owned [`BrowserPanel`] surface surviving `conn-browser-panel` child restarts.
struct SurfaceEntry {
    browser: Entity<BrowserPanel>,
    host_handle: Option<Arc<BrowserHandle>>,
    last_nav_state: Option<PanelInbound>,
    last_chrome: BrowserChromeSnapshot,
    _subscriptions: Vec<Subscription>,
}

enum ChildEvent {
    Outbound(PanelOutbound),
    Exited(Option<String>),
}

struct ChildSession {
    generation: u64,
    binary_path: PathBuf,
    binary_mtime: Option<SystemTime>,
    _child: OwnedChild,
    stdin_tx: UnboundedSender<PanelInbound>,
    writer_handle: JoinHandle<()>,
    reader_handle: JoinHandle<()>,
    _event_task: Task<()>,
}

impl ChildSession {
    fn send(&self, msg: PanelInbound) {
        let _ = self.stdin_tx.send(msg);
    }
}

impl Drop for ChildSession {
    fn drop(&mut self) {
        self.writer_handle.abort();
        self.reader_handle.abort();
    }
}

/// Native GPUI host for the out-of-process declarative browser panel.
pub struct DeclarativeBrowserPanel {
    card_clip: conn_ui::chrome::CardClip,
    tokens: Tokens,
    environment_id: Option<String>,
    annotator_environment: Option<String>,
    history_project: Option<String>,
    history_hostname: Option<String>,
    annotations: Option<(
        Vec<AnnotationRecord>,
        conn_state::ClaimerTitles,
        bool,
        conn_annotations::MoveTargets,
    )>,
    owner_key: String,
    thread_id: Option<String>,
    project_id: Option<String>,
    workspace_root: Option<String>,
    visible: bool,
    binary_override: Option<PathBuf>,
    child: Option<ChildSession>,
    child_generation: u64,
    child_error: Option<String>,
    restart_count: u64,
    tree: Option<UiNode>,
    /// The toolbar row of the tree shown now, which [`Self::toolbar`] draws.
    toolbar_row: Option<UiNode>,
    toolbar: Entity<ToolbarRegion<Self>>,
    inputs: HashMap<String, ManagedInput>,
    /// By surface, also of a page that was evicted.
    drafts: HashMap<String, AddressDraft>,
    restoring: Option<Restoring>,
    surfaces: HashMap<String, SurfaceEntry>,
    /// Live surfaces ordered least-recently-shown to most-recently-shown for bounded eviction.
    surfaces_by_use: Vec<String>,
    /// Saved titles of parked surfaces evicted by [`MAX_PARKED_SURFACES`].
    parked_titles: HashMap<String, String>,
    active_surface_id: Option<String>,
    preview_handles: Option<Arc<Handles>>,
    direct_host_handle: Option<Arc<BrowserHandle>>,
    tab_surfaces: HashMap<BrowserTabId, String>,
    tab_owners: HashMap<BrowserTabId, String>,
    active_tab_id: Option<BrowserTabId>,
    /// Addresses waiting for their tab's page to be made.
    pending_tab_urls: HashMap<BrowserTabId, (String, Navigation)>,
    /// Addresses waiting for a surface no tab is bound to.
    pending_surface_urls: HashMap<String, (String, Navigation)>,
    #[cfg(any(test, feature = "test-support"))]
    inbound_observer: Option<UnboundedSender<PanelInbound>>,
    _mtime_watcher: Option<Task<()>>,
}

impl fmt::Debug for DeclarativeBrowserPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeclarativeBrowserPanel")
            .field("owner_key", &self.owner_key)
            .field("active_surface_id", &self.active_surface_id)
            .field("active_tab_id", &self.active_tab_id)
            .field("restart_count", &self.restart_count)
            .field("surfaces", &self.surfaces.len())
            .finish_non_exhaustive()
    }
}

impl DeclarativeBrowserPanel {
    pub fn new(
        tokens: Tokens,
        card_clip: conn_ui::chrome::CardClip,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::new_with_binary(tokens, card_clip, None, cx)
    }

    fn new_with_binary(
        tokens: Tokens,
        card_clip: conn_ui::chrome::CardClip,
        binary_override: Option<PathBuf>,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        cx.on_release(|this: &mut Self, _cx| this.release())
            .detach();

        let watcher = start_mtime_watcher(cx);
        let entity = cx.entity();

        let mut panel = Self {
            card_clip,
            tokens,
            environment_id: None,
            annotator_environment: None,
            history_project: None,
            history_hostname: None,
            annotations: None,
            owner_key: DEFAULT_OWNER_KEY.to_owned(),
            thread_id: None,
            project_id: None,
            workspace_root: None,
            visible: false,
            binary_override,
            child: None,
            child_generation: 0,
            child_error: None,
            restart_count: 0,
            tree: None,
            toolbar_row: None,
            toolbar: cx.new(|cx| ToolbarRegion::new(&entity, Self::render_toolbar, cx)),
            inputs: HashMap::new(),
            drafts: HashMap::new(),
            restoring: None,
            surfaces: HashMap::new(),
            surfaces_by_use: Vec::new(),
            parked_titles: HashMap::new(),
            active_surface_id: None,
            preview_handles: None,
            direct_host_handle: None,
            tab_surfaces: HashMap::new(),
            tab_owners: HashMap::new(),
            active_tab_id: None,
            pending_tab_urls: HashMap::new(),
            pending_surface_urls: HashMap::new(),
            #[cfg(any(test, feature = "test-support"))]
            inbound_observer: None,
            _mtime_watcher: watcher,
        };
        panel.spawn_child(cx);
        panel
    }

    fn release(&mut self) {
        self._mtime_watcher = None;
        self.child = None;
        self.tab_surfaces.clear();
        self.tab_owners.clear();
        self.active_tab_id = None;
        // Dropping each SurfaceEntry releases its Entity<BrowserPanel>, whose own on_release
        // closes CEF, cancels active passkeys, and frees frame atlas textures.
        self.surfaces.clear();
    }

    fn send_to_child(&self, msg: PanelInbound) {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(observer) = &self.inbound_observer {
            let _ = observer.send(msg.clone());
        }
        if let Some(child) = &self.child {
            child.send(msg);
        }
    }

    /// Linked threads can own a browser on a different environment from the toolbar.
    pub fn set_annotator_environment(
        &mut self,
        environment: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.annotator_environment.as_deref() != environment {
            self.annotator_environment = environment.map(str::to_owned);
            self.refresh_active_surface_context(cx);
        }
    }

    pub fn set_environment(&mut self, environment_id: String, cx: &mut Context<'_, Self>) {
        self.environment_id = Some(environment_id.clone());
        for entry in self.surfaces.values() {
            entry
                .browser
                .update(cx, |b, cx| b.set_environment(environment_id.clone(), cx));
        }
    }

    pub fn set_history_context(
        &mut self,
        project: Option<String>,
        hostname: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.history_project == project && self.history_hostname == hostname {
            return;
        }
        self.history_project = project;
        self.history_hostname = hostname;
        for entry in self.surfaces.values() {
            entry.browser.update(cx, |b, cx| {
                b.set_history_context(
                    self.history_project.clone(),
                    self.history_hostname.clone(),
                    cx,
                );
            });
        }
    }

    pub fn sync_annotations(
        &mut self,
        annotations: Vec<AnnotationRecord>,
        claimers: conn_state::ClaimerTitles,
        project_ready: bool,
        moves: conn_annotations::MoveTargets,
        cx: &mut Context<'_, Self>,
    ) {
        self.annotations = Some((annotations, claimers, project_ready, moves));
        self.refresh_active_surface_context(cx);
        cx.notify();
    }

    pub fn refresh_active_surface_context(&self, cx: &mut Context<'_, Self>) {
        if !self.visible {
            return;
        }
        let Some(surface_id) = self.active_surface_id.as_deref() else {
            return;
        };
        if !surface_belongs_to_owner(surface_id, &self.owner_key) {
            return;
        }
        let Some(browser) = self.surfaces.get(surface_id).map(|entry| &entry.browser) else {
            return;
        };
        let (project, root) = (self.project_id.clone(), self.workspace_root.clone());
        let annotations = self.annotations.clone();
        browser.update(cx, |b, cx| {
            b.set_annotator_owner(
                self.annotator_environment.as_deref(),
                self.thread_id.as_deref(),
                cx,
            );
            b.set_project(project, cx);
            b.set_workspace_root(root, cx);
            if let Some((records, claimers, ready, moves)) = annotations {
                b.sync_annotations(records, claimers, ready, moves, cx);
            }
        });
    }

    pub fn set_preview_handles(&mut self, handles: Arc<Handles>, cx: &mut Context<'_, Self>) {
        self.preview_handles = Some(Arc::clone(&handles));
        let bindings: Vec<(BrowserTabId, String)> = self
            .tab_surfaces
            .iter()
            .map(|(&tab_id, sid)| (tab_id, sid.clone()))
            .collect();
        for (tab_id, surface_id) in bindings {
            let handle = handles.get_or_create(tab_id);
            self.attach_surface_handle(&surface_id, Some(handle), cx);
        }
        if let Some(active_tab) = self.active_tab_id
            && !self.tab_surfaces.contains_key(&active_tab)
            && let Some(surface_id) = self.active_surface_id.clone()
        {
            self.reconcile_surface_handle(&surface_id, cx);
        }
    }

    /// Shares a direct [`BrowserHandle`] with the active declarative surface (matching
    /// `BrowserPanel::set_host_handle`).
    pub fn set_host_handle(&mut self, handle: Arc<BrowserHandle>, cx: &mut Context<'_, Self>) {
        self.direct_host_handle = Some(Arc::clone(&handle));
        if let Some(surface_id) = self.active_surface_id.clone() {
            self.attach_surface_handle(&surface_id, Some(handle), cx);
        }
    }

    fn attach_surface_handle(
        &mut self,
        surface_id: &str,
        handle: Option<Arc<BrowserHandle>>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(entry) = self.surfaces.get_mut(surface_id) else {
            return;
        };
        let same = match (&entry.host_handle, &handle) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            if let Some(h) = &handle {
                entry
                    .browser
                    .update(cx, |b, _| b.set_host_handle(Arc::clone(h)));
            }
            return;
        }
        entry.host_handle = handle.clone();
        entry.browser.update(cx, |b, _| match handle {
            Some(h) => b.set_host_handle(h),
            None => b.clear_host_handle(),
        });
    }

    fn allocate_surface_id_for_owner(&self, owner_key: &str) -> String {
        let normalized = normalize_owner_key(owner_key);
        let mut seq = 1_u64;
        loop {
            let candidate = format!("{normalized}:tab-{seq}");
            let taken = self.tab_surfaces.values().any(|sid| sid == &candidate);
            if !taken {
                return candidate;
            }
            seq = seq.saturating_add(1);
        }
    }

    fn handle_for_tab(&self, tab_id: BrowserTabId) -> Option<Arc<BrowserHandle>> {
        self.preview_handles
            .as_ref()
            .map(|handles| handles.get_or_create(tab_id))
            .or_else(|| self.direct_host_handle.clone())
    }

    fn create_surface(
        &mut self,
        surface_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<BrowserPanel> {
        let tokens = self.tokens.clone();
        let browser = cx.new(|cx| BrowserPanel::new(tokens, self.card_clip.clone(), window, cx));

        let mut subscriptions = Vec::new();
        subscriptions.push(
            cx.subscribe(&browser, |_, _, action: &AnnotationAction, cx| {
                cx.emit(DeclarativeBrowserEvent::Annotation(action.clone()));
            }),
        );
        let sid_tab = surface_id.to_owned();
        subscriptions.push(
            cx.subscribe(&browser, move |this, _, event: &BrowserTabEvent, cx| {
                match event {
                    BrowserTabEvent::TitleChanged => {
                        cx.emit(DeclarativeBrowserEvent::TitleChanged);
                    }
                    BrowserTabEvent::AddressChanged => {
                        cx.emit(DeclarativeBrowserEvent::AddressChanged);
                    }
                    BrowserTabEvent::NavChanged => {
                        cx.emit(DeclarativeBrowserEvent::NavChanged);
                    }
                    BrowserTabEvent::OpenTab(request) => {
                        let from = this
                            .tab_surfaces
                            .iter()
                            .find_map(|(tab, sid)| (sid == &sid_tab).then_some(*tab));
                        cx.emit(DeclarativeBrowserEvent::OpenTab(request.clone(), from));
                    }
                }
                this.sync_surface_state_if_changed(&sid_tab, cx);
            }),
        );
        #[cfg(feature = "panel-web-toolbar")]
        {
            let toolbar = browser.read(cx).laravel_toolbar();
            subscriptions.push(cx.subscribe(&toolbar, |_, _, event: &WebToolbarEvent, cx| {
                match event {
                    WebToolbarEvent::OpenQuery(sql) => {
                        cx.emit(DeclarativeBrowserEvent::OpenDatabaseQuery(sql.clone()));
                    }
                    WebToolbarEvent::OpenSource { file, line } => {
                        cx.emit(DeclarativeBrowserEvent::OpenSource {
                            file: file.clone(),
                            line: *line,
                        });
                    }
                }
            }));
        }
        let sid_obs = surface_id.to_owned();
        subscriptions.push(cx.observe(&browser, move |this, browser, cx| {
            let (nav_state, chrome) = {
                let page = browser.read(cx);
                (
                    page.nav_state_for_declarative(&sid_obs),
                    page.chrome_snapshot(),
                )
            };
            let mut should_notify = false;
            let mut nav_to_send = None;
            if let Some(entry) = this.surfaces.get_mut(&sid_obs) {
                if entry.last_nav_state.as_ref() != Some(&nav_state) {
                    nav_to_send = Some(nav_state);
                }
                if entry.last_chrome != chrome {
                    entry.last_chrome = chrome;
                    should_notify = true;
                }
            }
            if let Some(msg) = nav_to_send {
                this.publish_nav_state(&sid_obs, msg, cx);
            }
            if should_notify {
                cx.notify();
            }
        }));

        let (project, root) = (self.project_id.clone(), self.workspace_root.clone());
        let environment = self.environment_id.clone();
        let history = (self.history_project.clone(), self.history_hostname.clone());
        let annotations = self.annotations.clone();
        browser.update(cx, |b, cx| {
            b.set_hide_toolbar(true, cx);
            b.set_project(project, cx);
            b.set_workspace_root(root, cx);
            if let Some(environment) = environment {
                b.set_environment(environment, cx);
            }
            b.set_history_context(history.0, history.1, cx);
            if let Some((records, claimers, ready, moves)) = annotations {
                b.sync_annotations(records, claimers, ready, moves, cx);
            }
        });

        let initial_chrome = browser.read(cx).chrome_snapshot();
        self.parked_titles.remove(surface_id);
        self.surfaces.insert(
            surface_id.to_owned(),
            SurfaceEntry {
                browser: browser.clone(),
                host_handle: None,
                last_nav_state: None,
                last_chrome: initial_chrome,
                _subscriptions: subscriptions,
            },
        );
        self.touch_surface_use(surface_id);
        browser
    }

    fn touch_surface_use(&mut self, surface_id: &str) {
        self.surfaces_by_use.retain(|sid| sid != surface_id);
        self.surfaces_by_use.push(surface_id.to_owned());
    }

    /// Evicts the least recently shown hidden surfaces beyond [`MAX_PARKED_SURFACES`], saving
    /// each tab's address and title so it reloads cleanly if selected again.
    fn evict_parked_surfaces(&mut self, cx: &App) {
        let shown = self
            .visible
            .then_some(self.active_surface_id.as_deref())
            .flatten();
        // A page with typed text stays: only its page holds the text.
        let typed: HashSet<&str> = self
            .surfaces
            .iter()
            .filter(|(_, entry)| entry.browser.read(cx).has_unsaved_text())
            .map(|(sid, _)| sid.as_str())
            .collect();
        let goes = |sid: &str| Some(sid) != shown && !typed.contains(sid);
        let parked = self.surfaces_by_use.iter().filter(|sid| goes(sid)).count();
        let over = parked.saturating_sub(MAX_PARKED_SURFACES);
        if over == 0 {
            return;
        }
        let evicted: Vec<String> = self
            .surfaces_by_use
            .iter()
            .filter(|sid| goes(sid))
            .take(over)
            .cloned()
            .collect();
        for sid in evicted {
            self.surfaces_by_use.retain(|s| s != &sid);
            let Some(entry) = self.surfaces.remove(&sid) else {
                continue;
            };
            let page = entry.browser.read(cx);
            let (url, title) = (page.saved_url(), page.tab_title());
            drop(entry);
            self.queue_surface_url(&sid, url, Navigation::Restore);
            self.parked_titles.insert(sid, title);
        }
    }

    /// Keeps `url` until `surface_id`'s page is made: with the tab bound to it, so no later tab
    /// that reuses the surface id can load it.
    fn queue_surface_url(&mut self, surface_id: &str, url: String, source: Navigation) {
        let tab = self
            .tab_surfaces
            .iter()
            .find_map(|(tab, sid)| (sid == surface_id).then_some(*tab));
        match tab {
            Some(tab) => {
                self.pending_tab_urls.insert(tab, (url, source));
            }
            None => {
                self.pending_surface_urls
                    .insert(surface_id.to_owned(), (url, source));
            }
        }
    }

    fn apply_navigation(
        browser: &Entity<BrowserPanel>,
        url: String,
        source: Navigation,
        cx: &mut Context<'_, Self>,
    ) {
        browser.update(cx, |b, cx| match source {
            Navigation::User => b.navigate(url, cx),
            Navigation::Restore => b.restore(url, cx),
        });
    }

    /// Binds a `RightPanel` [`BrowserTabId`] to a declarative `surface_id`, ensuring its backing
    /// [`BrowserPanel`] (when `window` is provided) and `preview_host` [`BrowserHandle`] are wired.
    pub fn bind_tab(
        &mut self,
        tab_id: BrowserTabId,
        owner_key: &str,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) -> String {
        let normalized_owner = normalize_owner_key(owner_key);
        let surface_id = if let Some(existing) = self.tab_surfaces.get(&tab_id) {
            existing.clone()
        } else if normalized_owner == self.owner_key
            && let Some(active_sid) = self.active_surface_id.as_ref()
            && surface_belongs_to_owner(active_sid, &normalized_owner)
            && !self.tab_surfaces.values().any(|sid| sid == active_sid)
        {
            active_sid.clone()
        } else {
            self.allocate_surface_id_for_owner(&normalized_owner)
        };
        self.tab_surfaces.insert(tab_id, surface_id.clone());
        self.tab_owners.insert(tab_id, normalized_owner);

        let created = if let Some(window) = window
            && !self.surfaces.contains_key(&surface_id)
        {
            self.create_surface(&surface_id, window, cx);
            true
        } else {
            false
        };

        if let Some(handle) = self.handle_for_tab(tab_id) {
            self.attach_surface_handle(&surface_id, Some(handle), cx);
        }

        if created
            && let Some((url, source)) = self
                .pending_tab_urls
                .remove(&tab_id)
                .or_else(|| self.pending_surface_urls.remove(&surface_id))
            && let Some(browser) = self.surfaces.get(&surface_id).map(|e| e.browser.clone())
        {
            Self::apply_navigation(&browser, url, source, cx);
            self.sync_surface_state_if_changed(&surface_id, cx);
        }

        if created {
            self.evict_parked_surfaces(cx);
        }

        surface_id
    }

    /// Gives `tab_id` an address to load as `source` says, once its page is made.
    pub fn queue_tab_url(
        &mut self,
        tab_id: BrowserTabId,
        url: String,
        source: Navigation,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(surface_id) = self.tab_surfaces.get(&tab_id).cloned()
            && let Some(browser) = self.surfaces.get(&surface_id).map(|e| e.browser.clone())
        {
            Self::apply_navigation(&browser, url, source, cx);
            return;
        }
        self.pending_tab_urls.insert(tab_id, (url, source));
    }

    pub fn select_tab(
        &mut self,
        tab_id: BrowserTabId,
        owner_key: &str,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        self.active_tab_id = Some(tab_id);
        let surface_id = self.bind_tab(tab_id, owner_key, window, cx);
        let normalized_owner = normalize_owner_key(owner_key);
        if normalized_owner == self.owner_key
            && self.active_surface_id.as_deref() != Some(surface_id.as_str())
        {
            self.active_surface_id = Some(surface_id.clone());
            // The child shows another tab from here on.
            self.restoring = None;
            if self.surfaces.contains_key(&surface_id) {
                self.touch_surface_use(&surface_id);
            }
            self.sync_surface_visibility(cx);
            if self.surfaces.contains_key(&surface_id) {
                self.send_surface_state(&surface_id, cx);
                self.evict_parked_surfaces(cx);
            }
            self.send_to_child(select_message(&surface_id));
        }
        cx.notify();
    }

    /// Materializes the CEF `BrowserView` for `tab_id` (even while hidden) so `preview_host`
    /// agents or automation hooks can drive it live.
    pub fn materialize_tab(
        &mut self,
        tab_id: BrowserTabId,
        owner_key: &str,
        bounds: Option<WebRect>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Entity<BrowserPanel>> {
        let surface_id = self.bind_tab(tab_id, owner_key, Some(window), cx);
        let handle = self.handle_for_tab(tab_id);
        let pending = self.pending_tab_urls.remove(&tab_id);
        if let Some(handle) = handle {
            self.attach_surface_handle(&surface_id, Some(handle), cx);
        }
        let browser = self.surfaces.get(&surface_id).map(|e| e.browser.clone())?;
        let target_bounds = bounds
            .or_else(|| {
                self.surfaces
                    .values()
                    .find_map(|entry| entry.browser.read(cx).web_bounds())
            })
            .or(Some(DEFAULT_HIDDEN_BOUNDS));
        if let Some((url, source)) = pending {
            Self::apply_navigation(&browser, url, source, cx);
        }
        browser.update(cx, |b, cx| b.make_view_while_hidden(target_bounds, cx));
        self.sync_surface_state_if_changed(&surface_id, cx);
        cx.notify();
        Some(browser)
    }

    /// Navigates `tab_id` and syncs `PageFacts`, `RightPanel` title/URL, and
    /// `PanelInbound::BrowserState` to `conn-browser-panel`. A tab without a page keeps the
    /// address until its page is made.
    pub fn navigate_tab(
        &mut self,
        tab_id: BrowserTabId,
        owner_key: &str,
        url: String,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        // `url` replaces an address that still waits for this tab.
        self.pending_tab_urls.remove(&tab_id);
        let surface_id = self.bind_tab(tab_id, owner_key, window, cx);
        if let Some(browser) = self.surfaces.get(&surface_id).map(|e| e.browser.clone()) {
            Self::apply_navigation(&browser, url, Navigation::User, cx);
            self.send_surface_state(&surface_id, cx);
        } else {
            self.pending_tab_urls
                .insert(tab_id, (url.clone(), Navigation::User));
            if let Some(handle) = self.handle_for_tab(tab_id) {
                let blank = is_blank_page(&url);
                if handle.set_facts(PageFacts {
                    url: if blank { String::new() } else { url.clone() },
                    loading: !blank,
                    ..PageFacts::default()
                }) {
                    cx.emit(DeclarativeBrowserEvent::NavChanged);
                }
            }
            cx.emit(DeclarativeBrowserEvent::TitleChanged);
            cx.emit(DeclarativeBrowserEvent::AddressChanged);
            self.page_told(&surface_id, shown_address(&url));
            self.send_to_child(PanelInbound::BrowserState {
                surface_id,
                url,
                title: String::new(),
                loading: true,
                can_go_back: false,
                can_go_forward: false,
                appearance: None,
            });
        }
        cx.notify();
    }

    /// Syncs the surface bound to `tab_id` after an inbound `preview_host` agent operation
    /// (`navigate`, `open`, `click`, `press`, `resize`), updating `PageFacts`, `RightPanel`, and
    /// `conn-browser-panel`.
    pub fn handle_agent_sync_tab(
        &mut self,
        tab_id: BrowserTabId,
        navigated_url: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        // A report can outlive its tab. It never touches the page of another one.
        let Some(surface_id) = self.tab_surfaces.get(&tab_id).cloned() else {
            return;
        };
        if let Some(browser) = self.surfaces.get(&surface_id).map(|e| e.browser.clone()) {
            browser.update(cx, |b, cx| b.sync_from_agent(navigated_url, cx));
            self.sync_surface_state_if_changed(&surface_id, cx);
        }
        cx.notify();
    }

    /// Syncs an inbound `preview_host` `setColorScheme` command onto `tab_id`'s surface and
    /// updates `conn-browser-panel` via `PanelInbound::BrowserState`.
    pub fn handle_agent_color_scheme(
        &mut self,
        tab_id: BrowserTabId,
        scheme_str: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let scheme = parse_color_scheme(scheme_str);
        let Some(surface_id) = self
            .tab_surfaces
            .get(&tab_id)
            .cloned()
            .or_else(|| self.active_surface_id.clone())
        else {
            return;
        };
        if let Some(browser) = self.surfaces.get(&surface_id).map(|e| e.browser.clone()) {
            browser.update(cx, |b, cx| b.set_color_scheme(scheme, cx));
            self.send_surface_state(&surface_id, cx);
            cx.notify();
        }
    }

    /// Releases the declarative surface bound to a closed `RightPanel` browser tab.
    pub fn close_tab(&mut self, tab_id: BrowserTabId, cx: &mut Context<'_, Self>) {
        self.pending_tab_urls.remove(&tab_id);
        self.tab_owners.remove(&tab_id);
        if self.active_tab_id == Some(tab_id) {
            self.active_tab_id = None;
        }
        let Some(surface_id) = self.tab_surfaces.remove(&tab_id) else {
            return;
        };
        let still_bound = self.tab_surfaces.values().any(|sid| sid == &surface_id);
        if !still_bound {
            self.forget_draft(&surface_id);
            self.surfaces.remove(&surface_id);
            self.surfaces_by_use.retain(|sid| sid != &surface_id);
            self.parked_titles.remove(&surface_id);
            self.pending_surface_urls.remove(&surface_id);
            if self.active_surface_id.as_deref() == Some(surface_id.as_str()) {
                self.active_surface_id = None;
            }
            self.send_to_child(PanelInbound::UiEvent {
                id: format!("tab.close:{surface_id}"),
                kind: UiEventKind::Click,
            });
        }
        cx.notify();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn browser_handle_for_test(
        &self,
        tab_id: BrowserTabId,
    ) -> Option<gpui_kit::WeakEntity<BrowserPanel>> {
        self.browser_for_tab(tab_id).map(|b| b.downgrade())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn browser_target_for_test(&self, tab_id: BrowserTabId, cx: &App) -> Option<String> {
        self.browser_for_tab(tab_id)
            .map(|b| b.read(cx).target_url().to_owned())
    }

    fn browser_for_tab(&self, tab_id: BrowserTabId) -> Option<&Entity<BrowserPanel>> {
        self.tab_surfaces
            .get(&tab_id)
            .and_then(|sid| self.surfaces.get(sid))
            .or_else(|| {
                (self.active_tab_id == Some(tab_id))
                    .then(|| {
                        self.active_surface_id
                            .as_deref()
                            .and_then(|sid| self.surfaces.get(sid))
                    })
                    .flatten()
            })
            .map(|entry| &entry.browser)
    }

    /// Tab `tab_id`'s browser, once its page was made.
    #[must_use]
    pub fn tab_browser(&self, tab_id: BrowserTabId) -> Option<&Entity<BrowserPanel>> {
        let surface = self.tab_surfaces.get(&tab_id)?;
        self.surfaces.get(surface).map(|entry| &entry.browser)
    }

    /// The address that waits for tab `tab_id`'s page.
    #[must_use]
    pub fn waiting_url(&self, tab_id: BrowserTabId) -> Option<(&str, Navigation)> {
        let (url, source) = self.pending_tab_urls.get(&tab_id)?;
        Some((url, *source))
    }

    /// Every Browser tab with a live browser, and that browser (an update handover's pages).
    #[must_use]
    pub fn tab_browsers(&self) -> Vec<(BrowserTabId, Entity<BrowserPanel>)> {
        self.tab_surfaces
            .iter()
            .filter_map(|(tab, sid)| Some((*tab, self.surfaces.get(sid)?.browser.clone())))
            .collect()
    }

    /// The browser of the surface on screen.
    #[must_use]
    pub fn active_browser(&self) -> Option<Entity<BrowserPanel>> {
        self.active_surface_id
            .as_deref()
            .and_then(|sid| self.surfaces.get(sid))
            .map(|entry| entry.browser.clone())
    }

    /// The tab strip title for `tab_id`, if this panel holds state for it.
    pub fn tab_title(&self, tab_id: BrowserTabId, cx: &App) -> Option<String> {
        if let Some(browser) = self.browser_for_tab(tab_id) {
            return Some(browser.read(cx).tab_title());
        }
        if let Some(sid) = self.tab_surfaces.get(&tab_id)
            && let Some(title) = self.parked_titles.get(sid)
        {
            return Some(title.clone());
        }
        self.pending_tab_urls
            .get(&tab_id)
            .map(|(url, _)| conn_state::browser_tab_title("", url))
    }

    /// The current URL for `tab_id`, if this panel holds state for it.
    pub fn tab_url(&self, tab_id: BrowserTabId, cx: &App) -> Option<String> {
        if let Some(browser) = self.browser_for_tab(tab_id) {
            let url = browser.read(cx).page_url();
            return Some(if is_blank_page(&url) {
                String::new()
            } else {
                url
            });
        }
        self.pending_tab_urls
            .get(&tab_id)
            .map(|(url, _)| url.clone())
    }

    #[cfg(feature = "automation")]
    pub fn surface_count(&self) -> usize {
        self.surfaces.len()
    }

    fn reconcile_surface_handle(&mut self, surface_id: &str, cx: &mut Context<'_, Self>) {
        if let Some((&tab_id, _)) = self
            .tab_surfaces
            .iter()
            .find(|(_, sid)| sid.as_str() == surface_id)
        {
            if let Some(handle) = self.handle_for_tab(tab_id) {
                self.attach_surface_handle(surface_id, Some(handle), cx);
            }
            return;
        }

        if let Some(active_tab) = self.active_tab_id
            && surface_belongs_to_owner(surface_id, &self.owner_key)
        {
            let owner_tab_count = self
                .tab_owners
                .values()
                .filter(|owner| owner.as_str() == self.owner_key.as_str())
                .count();
            let active_unbound = !self.tab_surfaces.contains_key(&active_tab);
            let can_follow = active_unbound
                || (self.tab_owners.get(&active_tab).map(String::as_str)
                    == Some(self.owner_key.as_str())
                    && owner_tab_count <= 1);
            if can_follow {
                if let Some(old_surface_id) =
                    self.tab_surfaces.insert(active_tab, surface_id.to_owned())
                    && old_surface_id != surface_id
                {
                    self.attach_surface_handle(&old_surface_id, None, cx);
                }
                self.tab_owners.insert(active_tab, self.owner_key.clone());
                if let Some(handle) = self.handle_for_tab(active_tab) {
                    self.attach_surface_handle(surface_id, Some(handle), cx);
                }
                return;
            }
        }

        if let Some(direct) = self.direct_host_handle.clone()
            && self
                .surfaces
                .get(surface_id)
                .is_some_and(|entry| entry.host_handle.is_none())
        {
            self.attach_surface_handle(surface_id, Some(direct), cx);
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_inbound_observer_for_test(&mut self, tx: UnboundedSender<PanelInbound>) {
        self.inbound_observer = Some(tx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn bound_surface_for_test(&self, tab_id: BrowserTabId) -> Option<String> {
        self.tab_surfaces.get(&tab_id).cloned()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn surface_host_handle_for_test(&self, surface_id: &str) -> Option<Arc<BrowserHandle>> {
        self.surfaces
            .get(surface_id)
            .and_then(|entry| entry.host_handle.clone())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn surface_scheme_for_test(&self, surface_id: &str, cx: &App) -> Option<ColorScheme> {
        self.surfaces
            .get(surface_id)
            .map(|entry| entry.browser.read(cx).color_scheme())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn has_preview_handles_for_test(&self) -> bool {
        self.preview_handles.is_some()
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens.clone();
        for entry in self.surfaces.values() {
            entry
                .browser
                .update(cx, |b, cx| b.set_tokens(tokens.clone(), cx));
        }
        cx.notify();
    }

    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        self.visible = visible;
        self.sync_surface_visibility(cx);
        if visible {
            self.refresh_active_surface_context(cx);
        }
        cx.notify();
    }

    pub fn set_context(
        &mut self,
        owner_key: String,
        thread_id: Option<String>,
        project_id: Option<String>,
        workspace_root: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        let normalized = if owner_key.trim().is_empty() {
            DEFAULT_OWNER_KEY.to_owned()
        } else {
            owner_key
        };
        let changed = self.owner_key != normalized
            || self.thread_id != thread_id
            || self.project_id != project_id
            || self.workspace_root != workspace_root;
        if !changed {
            return;
        }
        self.owner_key = normalized;
        self.thread_id = thread_id;
        self.project_id = project_id;
        self.workspace_root = workspace_root;
        self.restoring = None;
        self.refresh_active_surface_context(cx);
        self.send_to_child(PanelInbound::ContextChanged {
            owner_key: self.owner_key.clone(),
            thread_id: self.thread_id.clone(),
            project_id: self.project_id.clone(),
            workspace_root: self.workspace_root.clone(),
        });
        cx.notify();
    }

    /// Restarts the `conn-browser-panel` child in place without dropping any live [`BrowserPanel`]
    /// in `self.surfaces`.
    pub fn restart_child(&mut self, cx: &mut Context<'_, Self>) {
        self.restart_count = self.restart_count.saturating_add(1);
        self.child = None;
        self.spawn_child(cx);
        cx.notify();
    }

    fn spawn_child(&mut self, cx: &mut Context<'_, Self>) {
        let Some(binary_path) = self.binary_override.clone().or_else(resolve_binary_path) else {
            // Under `cfg(test)` with no explicit binary override, deterministic GPUI tests skip
            // spawning an external Tokio child and render the built-in default declarative tree.
            #[cfg(any(test, feature = "test-support"))]
            if self.binary_override.is_none()
                && TEST_BINARY_OVERRIDE.with(|slot| slot.borrow().is_none())
            {
                // A test that watches what the child is told plays the child.
                if let Some(observer) = self.inbound_observer.clone() {
                    for msg in self.handshake(cx) {
                        let _ = observer.send(msg);
                    }
                }
                return;
            }
            self.child_error = Some(
                "Could not find `conn-browser-panel`. Build it with `cargo build -p conn-browser-panel` or set `CONN_DECLARATIVE_BROWSER_BIN`.".to_owned(),
            );
            return;
        };

        let binary_mtime = file_mtime(&binary_path);
        self.child_generation = self.child_generation.saturating_add(1);
        let generation = self.child_generation;

        let spawned = {
            let _enter = RT.enter();
            let mut cmd = Command::new(&binary_path);
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            cmd.spawn()
        };

        let mut child = match spawned {
            Ok(child) => child,
            Err(err) => {
                self.child_error = Some(format!(
                    "Failed to launch `{}`: {err}",
                    binary_path.display()
                ));
                return;
            }
        };

        let Some(mut stdin) = child.stdin.take() else {
            self.child_error = Some("Child process stdin was not piped.".to_owned());
            return;
        };
        let Some(stdout) = child.stdout.take() else {
            self.child_error = Some("Child process stdout was not piped.".to_owned());
            return;
        };

        let owned = OwnedChild::new(child);
        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<PanelInbound>();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<ChildEvent>();

        let writer_handle = RT.spawn(async move {
            while let Some(msg) = stdin_rx.recv().await {
                let Ok(line) = encode_line(&msg) else {
                    continue;
                };
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let reader_handle = RT.spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) => {
                        let _ = event_tx.send(ChildEvent::Exited(None));
                        break;
                    }
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match decode_line::<PanelOutbound>(trimmed) {
                            Ok(msg) => {
                                if event_tx.send(ChildEvent::Outbound(msg)).is_err() {
                                    break;
                                }
                            }
                            Err(err) => {
                                log::warn!(
                                    "declarative browser panel: ignoring malformed child line: {err}"
                                );
                            }
                        }
                    }
                    Err(err) => {
                        let _ = event_tx.send(ChildEvent::Exited(Some(err.to_string())));
                        break;
                    }
                }
            }
        });

        let event_task = cx.spawn(async move |this, cx| {
            while let Some(event) = event_rx.recv().await {
                let alive = this.update(cx, |panel, cx| {
                    if panel
                        .child
                        .as_ref()
                        .is_none_or(|session| session.generation != generation)
                    {
                        return;
                    }
                    match event {
                        ChildEvent::Outbound(msg) => panel.handle_child_outbound(msg, cx),
                        ChildEvent::Exited(reason) => {
                            panel.child = None;
                            panel.restoring = None;
                            panel.child_error = Some(match reason {
                                Some(err) => format!("Panel child exited: {err}"),
                                None => {
                                    "Panel child exited unexpectedly. Click Restart to respawn."
                                        .to_owned()
                                }
                            });
                            cx.notify();
                        }
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let session = ChildSession {
            generation,
            binary_path,
            binary_mtime,
            _child: owned,
            stdin_tx,
            writer_handle,
            reader_handle,
            _event_task: event_task,
        };

        for msg in self.handshake(cx) {
            #[cfg(any(test, feature = "test-support"))]
            if let Some(observer) = &self.inbound_observer {
                let _ = observer.send(msg.clone());
            }
            session.send(msg);
        }

        self.child_error = None;
        self.child = Some(session);
    }

    /// What brings a new child to where the one before it was: the owner, the page of every
    /// surviving surface, what was typed in each tab and not submitted, and the shown tab. From
    /// here on only that tab's restored tree is shown.
    fn handshake(&mut self, cx: &mut Context<'_, Self>) -> Vec<PanelInbound> {
        let mut messages = vec![PanelInbound::Init {
            owner_key: self.owner_key.clone(),
            thread_id: self.thread_id.clone(),
            project_id: self.project_id.clone(),
            workspace_root: self.workspace_root.clone(),
        }];

        let mut surface_ids: Vec<String> = self.surfaces.keys().cloned().collect();
        surface_ids.sort();
        for surface_id in surface_ids {
            let Some(entry) = self.surfaces.get_mut(&surface_id) else {
                continue;
            };
            let state = entry
                .browser
                .read(cx)
                .nav_state_for_declarative(&surface_id);
            entry.last_nav_state = Some(state.clone());
            self.page_told(&surface_id, &page_address(Some(&state)));
            messages.push(state);
        }

        // The child takes a draft for the shown tab of the owner it is at: its own last.
        let mut drafts: Vec<(bool, String, String)> = self
            .drafts
            .iter()
            .filter_map(|(surface_id, draft)| {
                let (owner, _) = surface_id.rsplit_once(":tab-")?;
                if !self.surfaces.contains_key(surface_id) {
                    // Its page was evicted: the child would take the page's return for a move.
                    messages.push(PanelInbound::BrowserState {
                        surface_id: surface_id.clone(),
                        url: draft.page.clone(),
                        title: String::new(),
                        loading: false,
                        can_go_back: false,
                        can_go_forward: false,
                        appearance: None,
                    });
                }
                Some((
                    owner == self.owner_key,
                    owner.to_owned(),
                    surface_id.clone(),
                ))
            })
            .collect();
        drafts.sort();
        let mut at = self.owner_key.clone();
        for (_, owner, surface_id) in drafts {
            if owner != at {
                messages.push(self.context_message(&owner));
                at = owner;
            }
            let Some(draft) = self.drafts.get(&surface_id) else {
                continue;
            };
            messages.push(select_message(&surface_id));
            messages.push(PanelInbound::UiEvent {
                id: ADDRESS_INPUT_ID.to_owned(),
                kind: UiEventKind::Change {
                    value: draft.text.clone(),
                },
            });
        }
        if at != self.owner_key {
            messages.push(self.context_message(&self.owner_key));
        }

        self.restoring = None;
        if let Some(active) = self
            .active_surface_id
            .clone()
            .filter(|active| surface_belongs_to_owner(active, &self.owner_key))
        {
            messages.push(select_message(&active));
            let page = self
                .surfaces
                .get(&active)
                .and_then(|entry| entry.last_nav_state.as_ref());
            let address = self
                .drafts
                .get(&active)
                .map_or_else(|| page_address(page), |draft| draft.text.clone());
            if let Some(field) = self.inputs.get_mut(ADDRESS_INPUT_ID)
                && field.surface_id.as_deref() == Some(active.as_str())
            {
                // What is typed until the child is back follows on this in its trees.
                field.sent_drafts.clear();
                field.note_sent(address.clone());
            }
            self.restoring = Some(Restoring {
                surface_id: active,
                address,
            });
        }
        messages
    }

    /// The child's context for `owner`: of another owner than the shown one it needs only the key.
    fn context_message(&self, owner: &str) -> PanelInbound {
        let shown = owner == self.owner_key;
        PanelInbound::ContextChanged {
            owner_key: owner.to_owned(),
            thread_id: self.thread_id.clone().filter(|_| shown),
            project_id: self.project_id.clone().filter(|_| shown),
            workspace_root: self.workspace_root.clone().filter(|_| shown),
        }
    }

    /// Whether `tree` is one a restarted child shows on its way back to the shown tab.
    fn is_restoring(&mut self, tree: &UiNode) -> bool {
        let Some(restoring) = &self.restoring else {
            return false;
        };
        let back = find_browser_slot(tree) == Some(restoring.surface_id.as_str())
            && find_address(tree) == Some(restoring.address.as_str());
        if back {
            self.restoring = None;
        }
        !back
    }

    /// `surface_id`'s page is at `address` now. Another address than before takes the place of
    /// what was typed over it, here as in the child.
    fn page_told(&mut self, surface_id: &str, address: &str) {
        if self
            .drafts
            .get(surface_id)
            .is_some_and(|draft| shown_address(&draft.page) != address)
        {
            self.forget_draft(surface_id);
        }
    }

    /// The tab's field no longer holds typed text.
    fn forget_draft(&mut self, surface_id: &str) {
        self.drafts.remove(surface_id);
        self.restoring
            .take_if(|restoring| restoring.surface_id == surface_id);
    }

    fn handle_child_outbound(&mut self, msg: PanelOutbound, cx: &mut Context<'_, Self>) {
        match msg {
            PanelOutbound::Render { tree } => {
                if self.is_restoring(&tree) {
                    return;
                }
                self.tree = Some(tree);
                cx.notify();
            }
            PanelOutbound::BrowserCommand {
                surface_id,
                command,
            } => {
                self.handle_browser_command(&surface_id, command, cx);
            }
        }
    }

    fn handle_browser_command(
        &mut self,
        surface_id: &str,
        command: BrowserCmd,
        cx: &mut Context<'_, Self>,
    ) {
        match command {
            BrowserCmd::OpenExternal { url } => {
                // Recheck the URL at the host boundary before handing it to the system.
                #[cfg(not(any(test, feature = "test-support")))]
                if conn_panel_proto::opens_in_system_browser(&url) {
                    cx.open_url(&url);
                }
                #[cfg(any(test, feature = "test-support"))]
                let _ = url;
                return;
            }
            BrowserCmd::Navigate { url } => {
                if let Some(browser) = self.surfaces.get(surface_id).map(|e| e.browser.clone()) {
                    browser.update(cx, |b, cx| b.navigate(url, cx));
                    self.send_surface_state(surface_id, cx);
                } else {
                    // Surface will be created when BrowserSlot renders; remember the target URL.
                    self.queue_surface_url(surface_id, url, Navigation::User);
                    self.active_surface_id = Some(surface_id.to_owned());
                }
            }
            BrowserCmd::Back => {
                if let Some(browser) = self.surfaces.get(surface_id).map(|e| e.browser.clone()) {
                    browser.update(cx, |b, cx| b.go_back(cx));
                }
            }
            BrowserCmd::Forward => {
                if let Some(browser) = self.surfaces.get(surface_id).map(|e| e.browser.clone()) {
                    browser.update(cx, |b, cx| b.go_forward(cx));
                }
            }
            BrowserCmd::Reload => {
                if let Some(browser) = self.surfaces.get(surface_id).map(|e| e.browser.clone()) {
                    browser.update(cx, |b, cx| b.reload(cx));
                }
            }
            BrowserCmd::Stop => {
                if let Some(browser) = self.surfaces.get(surface_id).map(|e| e.browser.clone()) {
                    browser.update(cx, |b, cx| b.stop_loading(cx));
                }
            }
            BrowserCmd::SetAppearance { scheme } => {
                if let Some(browser) = self.surfaces.get(surface_id).map(|e| e.browser.clone()) {
                    browser.update(cx, |b, cx| b.set_color_scheme(scheme, cx));
                }
            }
            BrowserCmd::OpenDevTools => {
                if let Some(browser) = self.surfaces.get(surface_id).map(|e| e.browser.clone()) {
                    browser.read(cx).open_dev_tools();
                }
            }
        }
        cx.notify();
    }

    fn send_ui_event(&self, id: String, kind: UiEventKind) {
        self.send_to_child(PanelInbound::UiEvent { id, kind });
    }

    fn send_surface_state(&mut self, surface_id: &str, cx: &mut Context<'_, Self>) {
        let Some(entry) = self.surfaces.get_mut(surface_id) else {
            return;
        };
        let msg = entry.browser.read(cx).nav_state_for_declarative(surface_id);
        self.publish_nav_state(surface_id, msg, cx);
    }

    /// Tells the child what `surface_id`'s page shows now. A new address takes the place of what
    /// the tab's field holds, as it does in the child.
    fn publish_nav_state(
        &mut self,
        surface_id: &str,
        msg: PanelInbound,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(entry) = self.surfaces.get_mut(surface_id) else {
            return;
        };
        let before = entry.last_nav_state.replace(msg.clone());
        let address = page_address(Some(&msg));
        let moved = page_address(before.as_ref()) != address;
        self.page_told(surface_id, &address);
        if moved {
            self.restoring
                .take_if(|restoring| restoring.surface_id == surface_id);
        }
        self.send_to_child(msg);
        if moved
            && let Some(field) = self.inputs.get_mut(ADDRESS_INPUT_ID)
            && field.surface_id.as_deref() == Some(surface_id)
        {
            field.page_address = Some(address);
            cx.notify();
        }
    }

    fn sync_surface_state_if_changed(&mut self, surface_id: &str, cx: &mut Context<'_, Self>) {
        let Some(entry) = self.surfaces.get_mut(surface_id) else {
            return;
        };
        let msg = entry.browser.read(cx).nav_state_for_declarative(surface_id);
        if entry.last_nav_state.as_ref() != Some(&msg) {
            self.publish_nav_state(surface_id, msg, cx);
        }
    }

    fn sync_surface_visibility(&self, cx: &mut Context<'_, Self>) {
        let panel_visible = self.visible;
        for (id, entry) in &self.surfaces {
            let show = panel_visible && self.active_surface_id.as_deref() == Some(id.as_str());
            entry.browser.update(cx, |b, cx| {
                if show && surface_belongs_to_owner(id, &self.owner_key) {
                    b.set_annotator_owner(
                        self.annotator_environment.as_deref(),
                        self.thread_id.as_deref(),
                        cx,
                    );
                }
                b.set_visible(show, cx);
            });
        }
    }

    fn ensure_input(
        &mut self,
        id: &str,
        value: &str,
        placeholder: &str,
        submit_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<InputState> {
        if let Some(entry) = self.inputs.get_mut(id) {
            *entry.submit_id.borrow_mut() = submit_id;
            let other_tab = entry.surface_id != self.active_surface_id;
            if let Some(address) = entry.page_address.take_if(|_| !other_tab) {
                // The trees of what was typed before it are still to come, and then its own.
                entry.show(&address, window, cx);
                entry.note_sent(address);
            }
            if other_tab || entry.last_child_value != value {
                entry.surface_id.clone_from(&self.active_surface_id);
                entry.last_child_value = value.to_owned();
                if other_tab || !entry.takes_echo(value, cx) {
                    entry.page_address = None;
                    entry.sent_drafts.clear();
                    entry.show(value, window, cx);
                }
            }
            return entry.state.clone();
        }

        let placeholder = sanitize_single_line(placeholder);
        let initial_value = value.to_owned();
        let state = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(placeholder);
            if !initial_value.is_empty() {
                input.set_value(initial_value, window, cx);
            }
            input
        });

        let submit_slot = Rc::new(RefCell::new(submit_id));
        let syncing = Rc::new(Cell::new(false));
        let input_id = id.to_owned();
        let (edits_id, selection_id) = (id.to_owned(), id.to_owned());
        let syncing_for_cb = syncing.clone();

        let subscription = cx.subscribe_in(
            &state,
            window,
            move |this, _, event: &InputEvent, window, cx| {
                if syncing_for_cb.get() {
                    return;
                }
                match event {
                    InputEvent::Change => this.input_edited(&input_id, window, cx),
                    InputEvent::PressEnter { .. } => {
                        this.submit_input(&input_id, None, window, cx);
                    }
                    InputEvent::Blur => {
                        this.dismiss_completion(&input_id, window, cx);
                    }
                    InputEvent::Focus => {}
                }
            },
        );
        let edits = cx.subscribe(&state, move |this, _, event: &InputEditsEvent, _| {
            if let Some(entry) = this.inputs.get_mut(&edits_id) {
                entry.completion.note_edits(event);
            }
        });
        let selection = cx.observe(&state, move |this, state, cx| {
            if let Some(entry) = this.inputs.get_mut(&selection_id) {
                entry.completion.note_selection(&state, cx);
            }
        });

        self.inputs.insert(
            id.to_owned(),
            ManagedInput {
                state: state.clone(),
                surface_id: self.active_surface_id.clone(),
                last_child_value: value.to_owned(),
                sent_drafts: VecDeque::new(),
                page_address: None,
                completion: AddressCompletion::default(),
                submit_id: submit_slot,
                syncing_from_child: syncing,
                _subscriptions: [subscription, edits, selection],
            },
        );
        state
    }

    /// The user edited field `id`. The child hears of the typed text only, never of a preview.
    fn input_edited(&mut self, id: &str, window: &mut Window, cx: &mut Context<'_, Self>) {
        let page = (id == ADDRESS_INPUT_ID)
            .then(|| self.active_browser())
            .flatten();
        let Some(entry) = self.inputs.get_mut(id) else {
            return;
        };
        let state = entry.state.clone();
        let completer = page.map(|page| page.read(cx).completer());
        let find = |typed: &str| completer.map_or_else(Vec::new, |find| find(typed));
        let Some(draft) = entry.completion.edited(find, &state, window, cx) else {
            return;
        };
        entry.note_sent(draft.clone());
        if id == ADDRESS_INPUT_ID
            && let Some(surface_id) = &self.active_surface_id
        {
            let page = match self
                .surfaces
                .get(surface_id)
                .and_then(|entry| entry.last_nav_state.as_ref())
            {
                Some(PanelInbound::BrowserState { url, .. }) => url.clone(),
                _ => String::new(),
            };
            let text = draft.clone();
            self.drafts
                .insert(surface_id.clone(), AddressDraft { text, page });
        }
        self.send_ui_event(id.to_owned(), UiEventKind::Change { value: draft });
        cx.notify();
    }

    /// Submits field `id`: the match in row `choice`, else the highlighted one, else its text.
    fn submit_input(
        &mut self,
        id: &str,
        choice: Option<usize>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(entry) = self.inputs.get_mut(id) else {
            return;
        };
        let state = entry.state.clone();
        let value = entry
            .completion
            .accept(choice, &state, window, cx)
            .unwrap_or_else(|| state.read(cx).value().to_string());
        let target_id = entry.submit_id.borrow().clone();
        if id == ADDRESS_INPUT_ID
            && let Some(surface_id) = self.active_surface_id.clone()
        {
            self.forget_draft(&surface_id);
        }
        self.send_ui_event(
            target_id.unwrap_or_else(|| id.to_owned()),
            UiEventKind::Submit { value },
        );
        cx.notify();
    }

    /// Takes field `id`'s list and preview away. `false` when it showed none.
    fn dismiss_completion(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(entry) = self.inputs.get_mut(id) else {
            return false;
        };
        let state = entry.state.clone();
        let dismissed = entry.completion.dismiss(&state, window, cx);
        if dismissed {
            cx.notify();
        }
        dismissed
    }

    fn step_completion(&mut self, down: bool, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(entry) = self.inputs.get_mut(ADDRESS_INPUT_ID) else {
            return;
        };
        let state = entry.state.clone();
        if entry.completion.step(down, &state, window, cx) {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn choose_completion(&mut self, index: usize, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.submit_input(ADDRESS_INPUT_ID, Some(index), window, cx);
    }

    fn address_state(&self) -> Option<&Entity<InputState>> {
        self.inputs.get(ADDRESS_INPUT_ID).map(|entry| &entry.state)
    }

    /// Whether the shown page or the toolbar's address field has the keyboard.
    #[must_use]
    pub fn has_keyboard(&self, window: &Window, cx: &App) -> bool {
        self.active_browser()
            .is_some_and(|page| page.read(cx).has_keyboard(window, cx))
            || self
                .address_state()
                .is_some_and(|state| state.focus_handle(cx).is_focused(window))
    }

    /// Gives the toolbar's address field the keyboard, its address selected. The tab selected
    /// before this call owns what is typed next.
    pub fn focus_address(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(state) = self.address_state() {
            state.update(cx, |state, cx| {
                state.focus(window, cx);
                state.select_all(window, cx);
            });
        }
    }

    /// The toolbar's address field.
    #[cfg(any(test, feature = "test-support"))]
    pub fn address_input_for_test(&self) -> Option<Entity<InputState>> {
        self.address_state().cloned()
    }

    /// Whether the child has not caught up with the selected tab: its tree still shows another
    /// surface, whose address field and page must not come back.
    fn tree_is_behind(&self, tree: &UiNode) -> bool {
        self.active_surface_id.as_deref().is_some_and(|active| {
            surface_belongs_to_owner(active, &self.owner_key)
                && find_browser_slot(tree).is_some_and(|shown| shown != active)
        })
    }

    fn ensure_surface(
        &mut self,
        surface_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let created = if !self.surfaces.contains_key(surface_id) {
            self.create_surface(surface_id, window, cx);
            true
        } else {
            false
        };
        self.reconcile_surface_handle(surface_id, cx);
        if created {
            let bound_tab = self
                .tab_surfaces
                .iter()
                .find(|(_, sid)| sid.as_str() == surface_id)
                .map(|(&tab_id, _)| tab_id);
            let pending = bound_tab
                .and_then(|tab_id| self.pending_tab_urls.remove(&tab_id))
                .or_else(|| self.pending_surface_urls.remove(surface_id));
            if let Some((url, source)) = pending
                && let Some(browser) = self.surfaces.get(surface_id).map(|e| e.browser.clone())
            {
                Self::apply_navigation(&browser, url, source, cx);
            }
        }
        self.touch_surface_use(surface_id);
        if self.active_surface_id.as_deref() != Some(surface_id) {
            self.active_surface_id = Some(surface_id.to_owned());
            self.sync_surface_visibility(cx);
            self.refresh_active_surface_context(cx);
        } else if created {
            self.sync_surface_visibility(cx);
        }
        if created {
            self.evict_parked_surfaces(cx);
        }
    }

    fn render_node(
        &mut self,
        node: &UiNode,
        is_root: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        match node {
            UiNode::Column { gap, children } => {
                let mut col = v_flex().w_full().min_h_0().gap(px(*gap));
                if is_root {
                    col = col.size_full();
                } else {
                    col = col.flex_1();
                }
                for child in children {
                    col = col.child(self.render_node(child, false, window, cx));
                }
                col.into_any_element()
            }
            UiNode::Row {
                padding_y,
                border_bottom: true,
                ..
            } => {
                if self.toolbar_row.as_ref() != Some(node) {
                    self.toolbar_row = Some(node.clone());
                    // The row can come from the page's state alone, which notifies nobody.
                    let toolbar = self.toolbar.downgrade();
                    cx.defer(move |cx| {
                        let _ = toolbar.update(cx, |_, cx| cx.notify());
                    });
                }
                let inset = 2.0 * (*padding_y - chrome::BAR_INSET_PX);
                ToolbarRegion::element(&self.toolbar, chrome::BAR_HEIGHT_PX + inset, cx)
            }
            UiNode::Row {
                gap,
                padding_x,
                padding_y,
                border_bottom: false,
                children,
            } => {
                let mut row = h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(*gap))
                    .px(px(*padding_x))
                    .py(px(*padding_y));
                for child in children {
                    row = row.child(self.render_node(child, false, window, cx));
                }
                row.into_any_element()
            }
            UiNode::PillGroup { children } => self.render_pill_group(children, window, cx),
            UiNode::Spacer => div().flex_1().into_any_element(),
            UiNode::Divider => chrome::bar_divider(&self.tokens).into_any_element(),
            UiNode::IconButton {
                id,
                icon,
                tooltip,
                active,
                disabled,
                spinning,
            } => self.render_icon_button(
                id,
                *icon,
                tooltip.as_deref(),
                *active,
                *disabled,
                *spinning,
                cx,
            ),
            UiNode::Button {
                id,
                label,
                active,
                disabled,
            } => self.render_button(id, label, *active, *disabled, cx),
            UiNode::TextInput {
                id,
                value,
                placeholder,
                submit_id,
                trailing_slot,
            } => self.render_text_input(
                id,
                value,
                placeholder,
                submit_id.clone(),
                *trailing_slot,
                window,
                cx,
            ),
            UiNode::Text { text, muted, mono } => {
                let color = if *muted {
                    to_hsla(self.tokens.muted_foreground)
                } else {
                    to_hsla(self.tokens.foreground)
                };
                let mut el = div()
                    .text_size(px(chrome::UI_TEXT_PX))
                    .line_height(px(chrome::UI_LINE_HEIGHT_PX))
                    .text_color(color)
                    .child(text.clone());
                if *mono {
                    el = el.font_family(SharedString::from(MONO_FONT));
                }
                el.into_any_element()
            }
            UiNode::Badge { text } => chrome::bar_badge(&self.tokens, None)
                .child(text.clone())
                .into_any_element(),
            UiNode::BrowserSlot { surface_id } => self.render_browser_slot(surface_id, window, cx),
        }
    }

    /// The tree's toolbar row. [`Self::toolbar`] draws it.
    fn render_toolbar(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> AnyElement {
        let Some(UiNode::Row {
            gap,
            padding_x,
            padding_y,
            children,
            ..
        }) = self.toolbar_row.clone()
        else {
            return div().into_any_element();
        };
        let mut bar = chrome::bar(&self.tokens, chrome::BarEdge::Top)
            .gap(px(gap))
            .px(px(padding_x))
            .py(px(padding_y));
        for child in &children {
            bar = bar.child(self.render_node(child, false, window, cx));
        }
        bar.id("decl-toolbar")
            .test_support()
            .a11y(
                gpui_kit::Role::Toolbar,
                "declarative-browser.toolbar",
                "Browser toolbar",
            )
            .into_any_element()
    }

    fn render_pill_group(
        &mut self,
        children: &[UiNode],
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let mut group = chrome::bar_group(&self.tokens);
        for child in children {
            group = group.child(self.render_node(child, false, window, cx));
        }
        group.into_any_element()
    }

    fn render_host_slot(
        &self,
        kind: HostSlotKind,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let browser = self.active_browser()?;
        match kind {
            HostSlotKind::VaultButton => browser.update(cx, |b, cx| b.render_vault_slot(cx)),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors UiNode::IconButton fields directly"
    )]
    fn render_icon_button(
        &self,
        id: &str,
        icon: IconName,
        tooltip: Option<&str>,
        active: bool,
        disabled: bool,
        spinning: bool,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let state = if disabled {
            BarButtonState::Disabled
        } else if active {
            BarButtonState::On
        } else {
            BarButtonState::Idle
        };
        let ax_label = tooltip.unwrap_or(id).to_owned();
        let el_id = SharedString::from(format!("decl-icon-{id}"));
        let ax_id = SharedString::from(format!("declarative-browser.{id}"));
        let icon = chrome::bar_icon(el_id.clone(), icon_asset(icon), &self.tokens, state);
        let mut btn = chrome::bar_button(el_id, &self.tokens, state)
            .test_support()
            .a11y_button(ax_id, ax_label)
            .child(bar_spinning_icon(
                SharedString::from(format!("decl-icon-spin-{id}")),
                icon,
                spinning,
            ));

        if let Some(tip) = tooltip {
            btn = btn.conn_tooltip(tip.to_owned(), &self.tokens);
        }

        if disabled {
            btn.a11y_synthetic_children(|tree| tree.parent_node().set_disabled())
                .into_any_element()
        } else {
            let click_id = id.to_owned();
            btn.on_click(cx.listener(move |this, _, _, _cx| {
                this.send_ui_event(click_id.clone(), UiEventKind::Click);
            }))
            .into_any_element()
        }
    }

    fn render_button(
        &self,
        id: &str,
        label: &str,
        active: bool,
        disabled: bool,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let state = if disabled {
            BarButtonState::Disabled
        } else if active {
            BarButtonState::Open
        } else {
            BarButtonState::Idle
        };
        let button = chrome::bar_button(
            SharedString::from(format!("decl-btn-{id}")),
            &self.tokens,
            state,
        )
        .a11y_button(
            SharedString::from(format!("declarative-browser.{id}")),
            label.to_owned(),
        )
        .px(px(8.0))
        .child(label.to_owned());
        if disabled {
            return button.into_any_element();
        }
        let click_id = id.to_owned();
        button
            .on_click(cx.listener(move |this, _, _, _cx| {
                this.send_ui_event(click_id.clone(), UiEventKind::Click);
            }))
            .into_any_element()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors UiNode::TextInput fields directly"
    )]
    fn render_text_input(
        &mut self,
        id: &str,
        value: &str,
        placeholder: &str,
        submit_id: Option<String>,
        trailing_slot: Option<HostSlotKind>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let state = self.ensure_input(id, value, placeholder, submit_id, window, cx);
        let focused = state.focus_handle(cx).is_focused(window);
        let trailing = trailing_slot.and_then(|kind| self.render_host_slot(kind, cx));
        let completions = self.inputs.get(id).and_then(|entry| {
            render_completions(
                &entry.completion,
                chrome::BAR_CONTROL_PX,
                &self.tokens,
                Self::choose_completion,
                cx,
            )
        });

        chrome::bar_field(
            &self.tokens,
            focused,
            "superhero/globe.svg",
            bar_input(&state),
            trailing,
        )
        .id(SharedString::from(format!("decl-input-{id}")))
        .test_support()
        .a11y_group(
            SharedString::from(format!("declarative-browser.{id}")),
            if placeholder.is_empty() {
                id.to_owned()
            } else {
                placeholder.to_owned()
            },
        )
        .when(id == ADDRESS_INPUT_ID, |field| {
            field
                .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                    this.step_completion(false, window, cx);
                }))
                .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                    this.step_completion(true, window, cx);
                }))
                .capture_action(cx.listener(|this, _: &Escape, window, cx| {
                    if this.dismiss_completion(ADDRESS_INPUT_ID, window, cx) {
                        cx.stop_propagation();
                    }
                }))
        })
        .children(completions)
        .into_any_element()
    }

    fn render_browser_slot(
        &mut self,
        surface_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        self.ensure_surface(surface_id, window, cx);
        let Some(browser) = self.surfaces.get(surface_id).map(|e| e.browser.clone()) else {
            return div().flex_1().min_h_0().w_full().into_any_element();
        };

        div()
            .id(SharedString::from(format!(
                "decl-browser-slot-{surface_id}"
            )))
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(browser)
            .into_any_element()
    }
    /// Builds the default 3-pill declarative toolbar tree for `surface_id` while the child is
    /// starting up (or in deterministic `cfg(test)` runs without an external child process).
    fn default_toolbar_tree(&self, surface_id: &str, cx: &App) -> UiNode {
        let (url_draft, loading, can_go_back, can_go_forward, scheme) = self
            .surfaces
            .get(surface_id)
            .and_then(
                |entry| match entry.browser.read(cx).nav_state_for_declarative(surface_id) {
                    PanelInbound::BrowserState {
                        url,
                        loading,
                        can_go_back,
                        can_go_forward,
                        appearance,
                        ..
                    } => {
                        let blank = is_blank_page(&url);
                        Some((
                            if blank { String::new() } else { url },
                            loading,
                            can_go_back,
                            can_go_forward,
                            appearance.unwrap_or(ColorScheme::System),
                        ))
                    }
                    _ => None,
                },
            )
            .unwrap_or_default();

        let (appearance_icon, appearance_tooltip) = scheme.toggle_presentation();
        let has_openable_url = conn_panel_proto::opens_in_system_browser(&url_draft);

        UiNode::Column {
            gap: 0.0,
            children: vec![
                UiNode::Row {
                    gap: chrome::BAR_INSET_PX,
                    padding_x: chrome::BAR_INSET_PX,
                    padding_y: chrome::BAR_INSET_PX,
                    border_bottom: true,
                    children: vec![
                        UiNode::PillGroup {
                            children: vec![
                                UiNode::IconButton {
                                    id: "nav.back".to_owned(),
                                    icon: IconName::ArrowLeft,
                                    tooltip: Some("Back".to_owned()),
                                    active: false,
                                    disabled: !can_go_back,
                                    spinning: false,
                                },
                                UiNode::IconButton {
                                    id: "nav.forward".to_owned(),
                                    icon: IconName::ArrowRight,
                                    tooltip: Some("Forward".to_owned()),
                                    active: false,
                                    disabled: !can_go_forward,
                                    spinning: false,
                                },
                                UiNode::IconButton {
                                    id: "nav.reload".to_owned(),
                                    icon: IconName::Refresh,
                                    tooltip: Some(
                                        if loading { "Stop loading" } else { "Reload" }.to_owned(),
                                    ),
                                    active: false,
                                    disabled: false,
                                    spinning: loading,
                                },
                            ],
                        },
                        UiNode::TextInput {
                            id: ADDRESS_INPUT_ID.to_owned(),
                            value: url_draft,
                            placeholder: "Search or enter URL".to_owned(),
                            submit_id: Some("url.submit".to_owned()),
                            trailing_slot: Some(HostSlotKind::VaultButton),
                        },
                        UiNode::PillGroup {
                            children: vec![
                                UiNode::IconButton {
                                    id: "appearance.toggle".to_owned(),
                                    icon: appearance_icon,
                                    tooltip: Some(appearance_tooltip.to_owned()),
                                    active: scheme != ColorScheme::System,
                                    disabled: false,
                                    spinning: false,
                                },
                                UiNode::IconButton {
                                    id: "nav.devtools".into(),
                                    icon: IconName::Code,
                                    tooltip: Some("Open DevTools".into()),
                                    active: false,
                                    disabled: false,
                                    spinning: false,
                                },
                                UiNode::IconButton {
                                    id: "nav.external".into(),
                                    icon: IconName::ExternalLink,
                                    tooltip: Some("Open in system browser".into()),
                                    active: false,
                                    disabled: !has_openable_url,
                                    spinning: false,
                                },
                            ],
                        },
                    ],
                },
                UiNode::BrowserSlot {
                    surface_id: surface_id.to_owned(),
                },
            ],
        }
    }
}

impl Render for DeclarativeBrowserPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        if let Some(surface_id) = self.active_surface_id.clone()
            && !self.surfaces.contains_key(&surface_id)
        {
            self.ensure_surface(&surface_id, window, cx);
        }
        let current = self.tree.clone().filter(|tree| !self.tree_is_behind(tree));
        let body = if let Some(tree) = current {
            // Ensure the active BrowserPanel surface exists before rendering the toolbar row so
            // the Vault slot can bind to it on the first frame.
            if let Some(surface_id) = find_browser_slot(&tree) {
                self.ensure_surface(surface_id, window, cx);
            }
            self.render_node(&tree, true, window, cx)
        } else if let Some(err) = self.child_error.clone() {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .px(px(16.0))
                .child(chrome::warning_notice(&self.tokens, err))
                .child(chrome::text_button(
                    "decl-browser-retry-spawn",
                    Some(icon_asset(IconName::RotateCw)),
                    "Restart panel",
                    &self.tokens,
                    cx.listener(|this, _, _, cx| this.restart_child(cx)),
                ))
                .into_any_element()
        } else if let Some(surface_id) = self.active_surface_id.clone() {
            let tree = self.default_toolbar_tree(&surface_id, cx);
            self.render_node(&tree, true, window, cx)
        } else {
            chrome::empty_state(&self.tokens, "Starting declarative browser panel…")
                .into_any_element()
        };

        v_flex()
            .id("declarative-browser-panel")
            .a11y_region("declarative-browser.panel", "Declarative browser panel")
            .relative()
            .size_full()
            .child(body)
    }
}

/// Polls the running child binary's mtime every 1s in debug builds and auto-restarts it on rebuild.
fn start_mtime_watcher(cx: &mut Context<'_, DeclarativeBrowserPanel>) -> Option<Task<()>> {
    if !cfg!(debug_assertions) || conn_ui::in_test() {
        return None;
    }
    Some(cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let info = this
                .read_with(cx, |panel, _| {
                    panel
                        .child
                        .as_ref()
                        .map(|session| (session.binary_path.clone(), session.binary_mtime))
                })
                .ok();
            let Some(watched) = info else {
                break;
            };
            let Some((path, previous_mtime)) = watched else {
                continue;
            };
            let current_mtime = cx
                .background_executor()
                .spawn(async move { file_mtime(&path) })
                .await;
            let changed = match (previous_mtime, current_mtime) {
                (Some(prev), Some(curr)) => curr > prev,
                (None, Some(_)) => true,
                _ => false,
            };
            if changed {
                let alive = this.update(cx, |panel, cx| {
                    log::info!(
                        "declarative browser panel binary changed on disk; hot-reloading child"
                    );
                    panel.restart_child(cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        }
    }))
}

fn find_browser_slot(node: &UiNode) -> Option<&str> {
    match node {
        UiNode::BrowserSlot { surface_id } => Some(surface_id.as_str()),
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::PillGroup { children } => children.iter().find_map(find_browser_slot),
        _ => None,
    }
}

/// The value of a tree's address field.
fn find_address(node: &UiNode) -> Option<&str> {
    match node {
        UiNode::TextInput { id, value, .. } if id == ADDRESS_INPUT_ID => Some(value.as_str()),
        UiNode::Column { children, .. }
        | UiNode::Row { children, .. }
        | UiNode::PillGroup { children } => children.iter().find_map(find_address),
        _ => None,
    }
}

/// The child shows tab `surface_id` from this message on.
fn select_message(surface_id: &str) -> PanelInbound {
    PanelInbound::UiEvent {
        id: format!("tab.select:{surface_id}"),
        kind: UiEventKind::Click,
    }
}

/// What a field shows for `url`: nothing for a blank page.
fn shown_address(url: &str) -> &str {
    if is_blank_page(url) { "" } else { url }
}

/// The address a field shows for a page in this state; none for a blank or unknown one.
fn page_address(state: Option<&PanelInbound>) -> String {
    match state {
        Some(PanelInbound::BrowserState { url, .. }) => shown_address(url).to_owned(),
        _ => String::new(),
    }
}

fn is_blank_page(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("about:blank")
}

fn normalize_owner_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        DEFAULT_OWNER_KEY.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn surface_belongs_to_owner(surface_id: &str, owner_key: &str) -> bool {
    surface_id
        .rsplit_once(":tab-")
        .is_some_and(|(owner, _)| owner == owner_key)
}

fn parse_color_scheme(scheme: &str) -> ColorScheme {
    match scheme.trim().to_ascii_lowercase().as_str() {
        "light" => ColorScheme::Light,
        "dark" => ColorScheme::Dark,
        _ => ColorScheme::System,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{Bounds, Point, TestAppContext, WindowBounds, WindowOptions};

    use super::*;

    #[test]
    fn binary_resolver_finds_target_debug_and_prefers_newer_mtime() {
        let dir = tempfile::tempdir().unwrap_or_else(|err| panic!("tempdir failed: {err}"));
        let debug_bin = dir.path().join("target/debug").join(BINARY_NAME);
        let release_bin = dir.path().join("target/release").join(BINARY_NAME);
        std::fs::create_dir_all(debug_bin.parent().unwrap_or_else(|| panic!("debug parent")))
            .unwrap_or_else(|err| panic!("mkdir debug failed: {err}"));
        std::fs::write(&debug_bin, b"debug")
            .unwrap_or_else(|err| panic!("write debug bin failed: {err}"));

        let nested = dir.path().join("apps/gpui/crates/conn-app");
        std::fs::create_dir_all(&nested).unwrap_or_else(|err| panic!("mkdir nested failed: {err}"));

        let found = resolve_binary_in_roots(std::slice::from_ref(&nested));
        assert_eq!(
            found.as_deref(),
            Some(debug_bin.as_path()),
            "resolver walks ancestors to find target/debug/conn-browser-panel"
        );

        std::fs::create_dir_all(
            release_bin
                .parent()
                .unwrap_or_else(|| panic!("release parent")),
        )
        .unwrap_or_else(|err| panic!("mkdir release failed: {err}"));
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&release_bin, b"release")
            .unwrap_or_else(|err| panic!("write release bin failed: {err}"));
        let found_after = resolve_binary_in_roots(&[nested]);
        assert!(
            found_after.as_deref() == Some(release_bin.as_path())
                || found_after.as_deref() == Some(debug_bin.as_path()),
            "resolver picks a valid target binary when both debug and release exist"
        );
    }

    #[test]
    fn missing_binary_selects_in_process_browser() {
        assert!(
            !uses_declarative_browser(true, None),
            "a missing conn-browser-panel binary falls back to the in-process BrowserPanel"
        );
        assert!(
            uses_declarative_browser(true, Some(Path::new("/tmp/conn-browser-panel"))),
            "a resolved binary keeps the declarative browser"
        );
        assert!(
            !uses_declarative_browser(false, Some(Path::new("/tmp/conn-browser-panel"))),
            "CONN_DECLARATIVE_BROWSER=0 still opts out with a binary present"
        );

        let _guard = set_test_binary(Some(None));
        assert!(
            !is_enabled(),
            "is_enabled routes to the in-process BrowserPanel when the binary is missing"
        );
    }

    #[test]
    fn env_gate_defaults_on_and_honors_opt_out_or_bin() {
        assert!(
            is_enabled_from_values(None, None),
            "unset env defaults to DeclarativeBrowserPanel"
        );
        assert!(
            is_enabled_from_values(Some(OsStr::new("")), None),
            "empty env defaults to DeclarativeBrowserPanel"
        );
        assert!(
            !is_enabled_from_values(Some(OsStr::new("0")), None),
            "0 opts out to legacy BrowserPanel"
        );
        assert!(
            !is_enabled_from_values(Some(OsStr::new("false")), None),
            "false opts out to legacy BrowserPanel"
        );
        assert!(
            !is_enabled_from_values(Some(OsStr::new("FALSE")), None),
            "case-insensitive false opts out to legacy BrowserPanel"
        );
        assert!(
            is_enabled_from_values(Some(OsStr::new("1")), None),
            "CONN_DECLARATIVE_BROWSER=1 enables declarative browser"
        );
        assert!(
            is_enabled_from_values(None, Some(OsStr::new("/tmp/conn-browser-panel"))),
            "CONN_DECLARATIVE_BROWSER_BIN enables declarative browser"
        );
    }

    #[test]
    fn every_protocol_icon_maps_to_a_superhero_asset() {
        use gpui_kit::AssetSource as _;
        let icons = [
            IconName::ArrowLeft,
            IconName::ArrowRight,
            IconName::Refresh,
            IconName::Plus,
            IconName::X,
            IconName::Code,
            IconName::ComputerDesktop,
            IconName::ExternalLink,
            IconName::Globe,
            IconName::DeviceMobile,
            IconName::Sun,
            IconName::Moon,
            IconName::RotateCw,
            IconName::Key,
        ];
        for icon in icons {
            let path = icon_asset(icon);
            let loaded = conn_assets::superhero::AppAssets
                .load(path)
                .unwrap_or_else(|err| panic!("asset load failed for {path}: {err}"));
            assert!(
                loaded.is_some(),
                "superhero asset missing for {icon:?} ({path})"
            );
        }
    }

    #[gpui_kit::test]
    fn renders_three_pill_toolbar_with_host_slots_and_preserves_surfaces_across_restart(
        cx: &mut TestAppContext,
    ) {
        let tokens = conn_theme::Tokens::derive(
            &conn_theme::theme_by_id("dark-ocean")
                .unwrap_or_else(|| panic!("dark-ocean built-in theme missing")),
        );
        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        gpui_kit::size(px(800.0), px(600.0)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |_window, cx| {
                    cx.new(|cx| {
                        DeclarativeBrowserPanel::new_with_binary(
                            tokens.clone(),
                            Default::default(),
                            Some(PathBuf::from("/nonexistent/conn-browser-panel-test")),
                            cx,
                        )
                    })
                },
            )
            .unwrap_or_else(|err| panic!("failed opening test window: {err}"))
        });

        let mut sample_tree =
            cx.read(|cx| panel.read(cx).default_toolbar_tree("default:tab-1", cx));
        let UiNode::Column { children, .. } = &mut sample_tree else {
            panic!("root column")
        };
        let UiNode::Row { children, .. } = &mut children[0] else {
            panic!("toolbar row")
        };
        let [
            UiNode::PillGroup { .. },
            UiNode::TextInput {
                placeholder,
                trailing_slot: Some(HostSlotKind::VaultButton),
                ..
            },
            UiNode::PillGroup { children: actions },
        ] = children.as_mut_slice()
        else {
            panic!("expected navigation, address with Vault, and actions");
        };
        // The child can send a multiline hint for this single-line field.
        *placeholder = "Search\r\nor enter URL".into();
        assert!(matches!(actions.as_slice(), [
            UiNode::IconButton { id: appearance, .. },
            UiNode::IconButton { id: devtools, icon: IconName::Code, disabled: false, .. },
            UiNode::IconButton { id: external, icon: IconName::ExternalLink, disabled: true, .. },
        ] if appearance == "appearance.toggle" && devtools == "nav.devtools" && external == "nav.external"));

        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.sync_annotations(Vec::new(), Default::default(), true, Default::default(), cx);
                p.handle_child_outbound(
                    PanelOutbound::Render {
                        tree: sample_tree.clone(),
                    },
                    cx,
                );
            });
        });
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .unwrap_or_else(|err| panic!("render frame 1 failed: {err}"));

        let docked = |window: &Window| {
            crate::browser::assert_docked_toolbar(
                window,
                "decl-toolbar",
                [
                    "decl-icon-nav.back",
                    "decl-icon-nav.forward",
                    "decl-icon-nav.reload",
                ],
                "decl-input-url.input",
                [
                    "decl-icon-appearance.toggle",
                    "decl-icon-nav.devtools",
                    "decl-icon-nav.external",
                ],
            );
        };
        let (tx, mut clicks) = mpsc::unbounded_channel();
        cx.update_window(window, |_, w, cx| {
            docked(w);
            assert_eq!(w.find("decl-icon-nav.back").label(), Some("Back"));
            assert_eq!(w.find("decl-icon-nav.reload").label(), Some("Reload"));
            panel.update(cx, |p, _| p.set_inbound_observer_for_test(tx));
            assert_eq!(
                w.find("decl-icon-nav.devtools").label(),
                Some("Open DevTools")
            );
            assert_eq!(
                w.find("decl-icon-nav.external").label(),
                Some("Open in system browser")
            );
            w.click("decl-icon-nav.external", cx);
            assert!(
                clicks.try_recv().is_err(),
                "a disabled button sends nothing"
            );
            w.click("decl-icon-nav.devtools", cx);
            assert_eq!(
                clicks.try_recv().expect("DevTools click"),
                PanelInbound::UiEvent {
                    id: "nav.devtools".into(),
                    kind: UiEventKind::Click,
                }
            );
            panel.update(cx, |p, cx| {
                p.handle_browser_command("default:tab-1", BrowserCmd::OpenDevTools, cx)
            });
        })
        .expect("rendered toolbar");

        // Simulate user typing into the host InputState while child re-renders with the same value.
        let input_entity = cx.read(|cx| {
            panel
                .read(cx)
                .inputs
                .get("url.input")
                .map(|m| m.state.clone())
                .unwrap_or_else(|| panic!("url.input InputState should exist after render"))
        });
        cx.update_window(window, |_, w, cx| {
            input_entity.update(cx, |state, cx| {
                assert_eq!(
                    state.presentation().placeholder().as_ref(),
                    "Search or enter URL",
                    "the host must shape child placeholders as a single line"
                );
                state.set_value("https://example.com/typing", w, cx);
            });
        })
        .unwrap_or_else(|err| panic!("typing update failed: {err}"));

        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.handle_child_outbound(
                    PanelOutbound::Render {
                        tree: sample_tree.clone(),
                    },
                    cx,
                );
            });
        });
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .unwrap_or_else(|err| panic!("render frame 2 failed: {err}"));

        let typed_after_rerender = cx.read(|cx| input_entity.read(cx).value().to_string());
        assert_eq!(
            typed_after_rerender, "https://example.com/typing",
            "re-rendering with unchanged child value must not clobber user typing"
        );

        // Verify annotations state was forwarded into the backing BrowserPanel.
        let browser_entity = cx.read(|cx| {
            panel
                .read(cx)
                .surfaces
                .get("default:tab-1")
                .map(|s| s.browser.clone())
                .unwrap_or_else(|| panic!("backing BrowserPanel must exist for default:tab-1"))
        });
        cx.read(|cx| {
            assert!(
                browser_entity.read(cx).annotations_for_test().project_ready,
                "sync_annotations must reach the backing BrowserPanel"
            );
        });

        // Restarting the child must preserve the exact live BrowserPanel entity and bump restart_count.
        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.restart_child(cx);
            });
        });
        cx.read(|cx| {
            let p = panel.read(cx);
            assert_eq!(p.restart_count, 1, "restart_child increments restart_count");
            let surviving = p
                .surfaces
                .get("default:tab-1")
                .map(|s| s.browser.clone())
                .unwrap_or_else(|| panic!("live browser surface must survive child restart"));
            assert_eq!(
                surviving.entity_id(),
                browser_entity.entity_id(),
                "exact live BrowserPanel entity must survive child restart"
            );
        });

        // The restarted child's tree has the same bar, and what was typed is still in its field.
        cx.update_window(window, |_, w, cx| {
            panel.update(cx, |p, cx| {
                p.handle_child_outbound(PanelOutbound::Render { tree: sample_tree }, cx);
            });
            w.render_frame(cx);
            docked(w);
            panel.update(cx, |p, cx| p.focus_address(w, cx));
            w.render_frame(cx);
            assert!(panel.read(cx).has_keyboard(w, cx));
            let field = panel.read(cx).address_input_for_test().expect("a field");
            assert_eq!(
                field.read(cx).value().as_ref(),
                "https://example.com/typing"
            );
        })
        .expect("the restarted toolbar");
    }

    #[gpui_kit::test]
    fn preview_handles_agent_navigate_color_scheme_and_restart_stay_in_sync(
        cx: &mut TestAppContext,
    ) {
        let tokens = conn_theme::Tokens::derive(
            &conn_theme::theme_by_id("dark-ocean")
                .unwrap_or_else(|| panic!("dark-ocean built-in theme missing")),
        );
        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        gpui_kit::size(px(800.0), px(600.0)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |_window, cx| {
                    cx.new(|cx| {
                        DeclarativeBrowserPanel::new_with_binary(
                            tokens.clone(),
                            Default::default(),
                            Some(PathBuf::from("/nonexistent/conn-browser-panel-test")),
                            cx,
                        )
                    })
                },
            )
            .unwrap_or_else(|err| panic!("failed opening test window: {err}"))
        });

        let events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let events_sub = events.clone();
        let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<PanelInbound>();
        let handles = Arc::new(Handles::default());
        let tab_id: BrowserTabId = 42;
        let expected_handle = handles.get_or_create(tab_id);

        cx.update_window(window, |_, window, cx| {
            cx.subscribe(&panel, move |_, event: &DeclarativeBrowserEvent, _| {
                let tag = match event {
                    DeclarativeBrowserEvent::TitleChanged => "title",
                    DeclarativeBrowserEvent::AddressChanged => "address",
                    DeclarativeBrowserEvent::NavChanged => "nav",
                    DeclarativeBrowserEvent::OpenTab(..) => "open_tab",
                    DeclarativeBrowserEvent::Annotation(_) => "annotation",
                    #[cfg(feature = "panel-web-toolbar")]
                    DeclarativeBrowserEvent::OpenDatabaseQuery(_) => "open_db_query",
                    #[cfg(feature = "panel-web-toolbar")]
                    DeclarativeBrowserEvent::OpenSource { .. } => "open_source",
                };
                events_sub.borrow_mut().push(tag);
            })
            .detach();
            panel.update(cx, |p, cx| {
                p.set_inbound_observer_for_test(inbound_tx);
                p.set_preview_handles(Arc::clone(&handles), cx);
                p.set_context(
                    "thread:t1".to_owned(),
                    Some("t1".to_owned()),
                    None,
                    None,
                    cx,
                );
                p.select_tab(tab_id, "thread:t1", Some(window), cx);
            });
        })
        .unwrap_or_else(|err| panic!("setup update_window failed: {err}"));

        // Surface should be bound to tab_id with the exact preview_host BrowserHandle.
        cx.read(|cx| {
            let p = panel.read(cx);
            assert_eq!(
                p.bound_surface_for_test(tab_id).as_deref(),
                Some("thread:t1:tab-1"),
                "tab_id must bind to owner's first declarative surface"
            );
            let attached = p
                .surface_host_handle_for_test("thread:t1:tab-1")
                .unwrap_or_else(|| panic!("surface must have a host_handle"));
            assert!(
                Arc::ptr_eq(&attached, &expected_handle),
                "surface must hold the exact preview_host BrowserHandle for tab_id"
            );
            let browser_handle = p
                .surfaces
                .get("thread:t1:tab-1")
                .map(|e| e.browser.read(cx).host_handle())
                .unwrap_or_else(|| panic!("backing BrowserPanel missing"));
            assert!(
                Arc::ptr_eq(&browser_handle, &expected_handle),
                "backing BrowserPanel must hold the exact preview_host BrowserHandle"
            );
        });

        // Drain setup messages before testing agent navigate + appearance updates.
        while inbound_rx.try_recv().is_ok() {}
        events.borrow_mut().clear();

        // Simulate inbound agent navigate (e.g. panel_open(url) / preview_navigate).
        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |p, cx| {
                p.navigate_tab(
                    tab_id,
                    "thread:t1",
                    "https://www.bol.com/".to_owned(),
                    Some(window),
                    cx,
                );
            });
        })
        .unwrap_or_else(|err| panic!("navigate_tab failed: {err}"));

        // Verify PageFacts, RightPanel tab title/URL, events, and PanelInbound::BrowserState.
        let facts = expected_handle.facts();
        assert_eq!(
            facts.url, "https://www.bol.com/",
            "BrowserHandle PageFacts must reflect agent navigation URL"
        );
        assert!(
            facts.loading,
            "PageFacts must reflect loading after navigate"
        );
        cx.read(|cx| {
            let p = panel.read(cx);
            assert_eq!(
                p.tab_url(tab_id, cx).as_deref(),
                Some("https://www.bol.com/"),
                "tab_url must reflect active navigated URL"
            );
            assert_eq!(
                p.tab_title(tab_id, cx).as_deref(),
                Some("www.bol.com"),
                "tab_title must derive host label for top RightPanel tab strip"
            );
        });
        assert!(
            events.borrow().contains(&"title")
                && events.borrow().contains(&"address")
                && events.borrow().contains(&"nav"),
            "agent navigation must emit TitleChanged, AddressChanged, and NavChanged: {:?}",
            *events.borrow()
        );
        let mut saw_nav_state = false;
        while let Ok(msg) = inbound_rx.try_recv() {
            if let PanelInbound::BrowserState {
                surface_id,
                url,
                loading,
                ..
            } = msg
                && surface_id == "thread:t1:tab-1"
                && url == "https://www.bol.com/"
                && loading
            {
                saw_nav_state = true;
            }
        }
        assert!(
            saw_nav_state,
            "agent navigation must emit PanelInbound::BrowserState to keep declarative URL bar in sync"
        );

        // Simulate inbound agent set_appearance("dark") -> updates scheme + emits BrowserState.
        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.handle_agent_color_scheme(tab_id, "dark", cx);
            });
        });
        let mut saw_dark_state = false;
        while let Ok(msg) = inbound_rx.try_recv() {
            if let PanelInbound::BrowserState {
                surface_id,
                appearance,
                ..
            } = msg
                && surface_id == "thread:t1:tab-1"
                && appearance == Some(ColorScheme::Dark)
            {
                saw_dark_state = true;
            }
        }
        assert!(
            saw_dark_state,
            "agent setColorScheme must emit PanelInbound::BrowserState with appearance=Dark"
        );

        // Restarting the child process must preserve the surface, host_handle, binding, and scheme.
        cx.update(|cx| {
            panel.update(cx, |p, cx| p.restart_child(cx));
        });
        cx.read(|cx| {
            let p = panel.read(cx);
            assert_eq!(p.restart_count, 1, "restart_count bumped");
            assert_eq!(
                p.bound_surface_for_test(tab_id).as_deref(),
                Some("thread:t1:tab-1"),
                "tab_id binding must survive child restart"
            );
            let surviving_handle = p
                .surface_host_handle_for_test("thread:t1:tab-1")
                .unwrap_or_else(|| panic!("host_handle must survive child restart"));
            assert!(
                Arc::ptr_eq(&surviving_handle, &expected_handle),
                "the exact preview_host BrowserHandle must survive child restart"
            );
            assert_eq!(
                p.surface_scheme_for_test("thread:t1:tab-1", cx),
                Some(ColorScheme::Dark),
                "color scheme must survive child restart"
            );
        });
    }

    #[gpui_kit::test]
    fn direct_set_host_handle_wires_active_surface_and_updates_facts(cx: &mut TestAppContext) {
        let tokens = conn_theme::Tokens::derive(
            &conn_theme::theme_by_id("dark-ocean")
                .unwrap_or_else(|| panic!("dark-ocean built-in theme missing")),
        );
        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        gpui_kit::size(px(800.0), px(600.0)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |_window, cx| {
                    cx.new(|cx| {
                        DeclarativeBrowserPanel::new_with_binary(
                            tokens.clone(),
                            Default::default(),
                            Some(PathBuf::from("/nonexistent/conn-browser-panel-test")),
                            cx,
                        )
                    })
                },
            )
            .unwrap_or_else(|err| panic!("failed opening test window: {err}"))
        });

        let handle = Arc::new(BrowserHandle::default());
        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.set_host_handle(Arc::clone(&handle), cx);
                p.handle_child_outbound(
                    PanelOutbound::Render {
                        tree: UiNode::BrowserSlot {
                            surface_id: "default:tab-1".into(),
                        },
                    },
                    cx,
                );
            });
        });
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .unwrap_or_else(|err| panic!("render frame failed: {err}"));

        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.handle_browser_command(
                    "default:tab-1",
                    BrowserCmd::Navigate {
                        url: "https://conn.dev/docs".into(),
                    },
                    cx,
                );
            });
        });
        assert_eq!(
            handle.facts().url,
            "https://conn.dev/docs",
            "direct host_handle must receive PageFacts on BrowserCmd::Navigate"
        );
    }

    /// The panel in a window of its own, with no child process.
    fn open_panel(
        cx: &mut TestAppContext,
    ) -> (gpui_kit::AnyWindowHandle, Entity<DeclarativeBrowserPanel>) {
        let tokens = conn_theme::Tokens::derive(
            &conn_theme::theme_by_id("dark-ocean").expect("a built-in theme"),
        );
        cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        gpui_kit::size(px(800.0), px(600.0)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |_, cx| {
                    cx.new(|cx| {
                        DeclarativeBrowserPanel::new_with_binary(
                            tokens.clone(),
                            Default::default(),
                            None,
                            cx,
                        )
                    })
                },
            )
            .expect("a window")
        })
    }

    /// The tree the child sends for `surface` while it holds `draft` for that tab.
    fn child_tree(panel: &DeclarativeBrowserPanel, surface: &str, draft: &str, cx: &App) -> UiNode {
        let mut tree = panel.default_toolbar_tree(surface, cx);
        let UiNode::Column { children, .. } = &mut tree else {
            panic!("root column")
        };
        let UiNode::Row { children, .. } = &mut children[0] else {
            panic!("toolbar row")
        };
        let UiNode::TextInput { value, .. } = &mut children[1] else {
            panic!("address field")
        };
        *value = draft.to_owned();
        tree
    }

    /// The real child's reducer in the child's place. Every tree it answers with is drawn.
    struct Child {
        app: conn_browser_panel::BrowserPanelApp,
        told: mpsc::UnboundedReceiver<PanelInbound>,
    }

    impl Child {
        fn attach(cx: &mut TestAppContext, panel: &Entity<DeclarativeBrowserPanel>) -> Self {
            let (tx, told) = mpsc::unbounded_channel();
            cx.update(|cx| {
                panel.update(cx, |p, cx| {
                    p.set_inbound_observer_for_test(tx);
                    p.restart_child(cx);
                });
            });
            let app = conn_browser_panel::BrowserPanelApp::new();
            Self { app, told }
        }

        /// Answers what it was told so far, and checks each draw with `drawn`.
        fn answer(
            &mut self,
            cx: &mut TestAppContext,
            window: gpui_kit::AnyWindowHandle,
            panel: &Entity<DeclarativeBrowserPanel>,
            mut drawn: impl FnMut(&mut TestAppContext),
        ) {
            while let Ok(message) = self.told.try_recv() {
                for answer in self.app.handle(message) {
                    cx.update_window(window, |_, w, cx| {
                        panel.update(cx, |p, cx| p.handle_child_outbound(answer, cx));
                        w.render_frame(cx);
                    })
                    .expect("window");
                    drawn(cx);
                }
            }
        }
    }

    /// A restarted child knows no draft. The host brings back what was typed in every tab, also
    /// in another thread's and in one whose page was evicted, and nothing else reaches the field
    /// on the way.
    #[gpui_kit::test]
    fn a_restarted_child_gets_every_tabs_draft_back(cx: &mut TestAppContext) {
        const ONE: &str = "https://site.test/one";
        const TWO: &str = "https://site.test/two";
        let (window, panel) = open_panel(cx);
        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.set_history_context(Some("restarts".into()), None, cx);
                p.set_visible(true, cx);
            });
        });
        cx.update_window(window, |_, w, _| w.activate_window())
            .expect("window");
        cx.run_until_parked();
        let mut child = Child::attach(cx, &panel);
        let select = |cx: &mut TestAppContext, child: &mut Child, tab, owner: &str| {
            cx.update_window(window, |_, w, cx| {
                panel.update(cx, |p, cx| {
                    p.set_context(owner.to_owned(), None, None, None, cx);
                    p.select_tab(tab, owner, Some(&mut *w), cx);
                });
                w.render_frame(cx);
            })
            .expect("window");
            child.answer(cx, window, &panel, |_| {});
        };
        let open = |cx: &mut TestAppContext, child: &mut Child, tab, url: &str| {
            let page = cx.read(|cx| panel.read(cx).tab_browser(tab).cloned());
            let page = page.expect("the tab's page");
            cx.update(|cx| {
                page.update(cx, |page, cx| {
                    page.navigate(url, cx);
                    page.load_for_test(url, 200);
                });
            });
            child.answer(cx, window, &panel, |_| {});
        };
        let enter = |cx: &mut TestAppContext, child: &mut Child, text: &str| {
            cx.update_window(window, |_, w, cx| {
                panel.update(cx, |p, cx| p.focus_address(w, cx));
                w.input(text, cx);
                w.render_frame(cx);
            })
            .expect("window");
            child.answer(cx, window, &panel, |_| {});
        };
        // The field's text without the preview, and whether the list shows.
        let field = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, w, cx| {
                let p = panel.read(cx);
                let field = &p.inputs[ADDRESS_INPUT_ID];
                let list = w.try_find("browser-completions").is_some();
                (field.completion.draft(&field.state, cx), list)
            })
            .expect("window")
        };
        let shows = |text: &str| (text.to_owned(), false);

        select(cx, &mut child, 1, DEFAULT_OWNER_KEY);
        open(cx, &mut child, 1, TWO);
        open(cx, &mut child, 1, ONE);
        assert_eq!(field(cx), shows(ONE));
        // A prefix with a preview over it, a plain draft, an evicted page's, and one elsewhere.
        enter(cx, &mut child, "s");
        assert_eq!(field(cx), ("s".to_owned(), true));
        select(cx, &mut child, 3, DEFAULT_OWNER_KEY);
        open(cx, &mut child, 3, "https://site.test/three");
        enter(cx, &mut child, "third");
        select(cx, &mut child, 4, "thread:other");
        enter(cx, &mut child, "elsewhere");
        select(cx, &mut child, 2, DEFAULT_OWNER_KEY);
        open(cx, &mut child, 2, TWO);
        enter(cx, &mut child, "second draft");
        let state = |cx: &mut TestAppContext| {
            cx.read(|cx| {
                let p = panel.read(cx);
                let pages = [1, 2, 4].map(|tab| {
                    let page = p.tab_browser(tab).expect("a page");
                    (page.entity_id(), page.read(cx).page_url())
                });
                (p.active_surface_id.clone(), p.active_tab_id, pages)
            })
        };
        cx.update(|cx| {
            panel.update(cx, |p, _| {
                let surface = p.bound_surface_for_test(3).expect("a surface");
                p.surfaces.remove(&surface);
                p.surfaces_by_use.retain(|sid| *sid != surface);
                let url = "https://site.test/three".to_owned();
                p.queue_surface_url(&surface, url, Navigation::Restore);
            });
        });
        let before = state(cx);

        let mut child = Child::attach(cx, &panel);
        // Typed before the new child is back.
        cx.update_window(window, |_, w, cx| w.input("!", cx))
            .expect("window");
        child.answer(cx, window, &panel, |cx| {
            assert_eq!(field(cx), shows("second draft!"), "on the way back");
        });
        assert_eq!(field(cx), shows("second draft!"));
        assert!(cx.read(|cx| panel.read(cx).restoring.is_none()), "back");
        assert_eq!(state(cx), before, "the pages and the selected tab");
        for (tab, owner, draft) in [
            (1, DEFAULT_OWNER_KEY, "s"),
            (2, DEFAULT_OWNER_KEY, "second draft!"),
            (3, DEFAULT_OWNER_KEY, "third"),
            (4, "thread:other", "elsewhere"),
            (1, DEFAULT_OWNER_KEY, "s"),
        ] {
            select(cx, &mut child, tab, owner);
            assert_eq!(field(cx), shows(draft), "tab {tab}");
            // The child's own tree says so, not only the host's memory.
            let tree = cx.read(|cx| panel.read(cx).tree.clone()).expect("a tree");
            assert_eq!(find_address(&tree), Some(draft), "tab {tab}");
        }

        // A submitted address and a page that moved are no drafts: a restart shows the page's.
        cx.update_window(window, |_, w, cx| {
            panel.update(cx, |p, cx| p.focus_address(w, cx));
            w.input(ONE, cx);
            w.press("enter", cx);
        })
        .expect("window");
        child.answer(cx, window, &panel, |_| {});
        select(cx, &mut child, 2, DEFAULT_OWNER_KEY);
        open(cx, &mut child, 2, "https://site.test/moved");
        let mut child = Child::attach(cx, &panel);
        child.answer(cx, window, &panel, |cx| {
            assert_eq!(field(cx), shows("https://site.test/moved"));
        });
        select(cx, &mut child, 1, DEFAULT_OWNER_KEY);
        assert_eq!(field(cx), shows(ONE));
    }

    /// The page's frames reach neither toolbar, as in the in-process Browser.
    #[gpui_kit::test]
    fn page_frames_do_not_build_the_declarative_toolbar_again(cx: &mut TestAppContext) {
        let (window, panel) = open_panel(cx);
        cx.update_window(window, |_, w, cx| {
            panel.update(cx, |p, cx| {
                p.set_visible(true, cx);
                p.select_tab(1, DEFAULT_OWNER_KEY, Some(&mut *w), cx);
            });
        })
        .expect("window");
        cx.run_until_parked();
        let page = cx.read(|cx| panel.read(cx).tab_browser(1).cloned());
        let page = page.expect("the tab's page");
        let renders =
            |cx: &mut TestAppContext| cx.read(|cx| panel.read(cx).toolbar.read(cx).renders);
        let before = renders(cx);
        let frames = cx.read(|cx| page.read(cx).frames_drawn_for_test(cx));
        for _ in 0..5 {
            cx.update(|cx| page.update(cx, |page, cx| page.page_woke(&mut None, cx)));
            cx.run_until_parked();
        }
        assert_eq!(renders(cx), before);
        assert_eq!(
            cx.read(|cx| page.read(cx).frames_drawn_for_test(cx)),
            frames + 5
        );
        cx.update(|cx| page.update(cx, |page, cx| page.navigate("https://frames.test/", cx)));
        cx.run_until_parked();
        assert!(renders(cx) > before, "the new address");
        let shown = cx.read(|cx| {
            let field = panel.read(cx).address_input_for_test().expect("a field");
            field.read(cx).value().to_string()
        });
        assert_eq!(shown, "https://frames.test/");
    }

    /// Each tab's draft is what was typed in it. A preview never reaches the child, a tree the
    /// child sends never undoes typing, and another tab or a blur takes the preview away.
    #[gpui_kit::test]
    fn completion_keeps_tab_drafts(cx: &mut TestAppContext) {
        const ONE: &str = "https://site.test/one";
        const TWO: &str = "https://site.test/two";
        let (first, second) = (1, 2);
        let (window, panel) = open_panel(cx);
        let select = |cx: &mut TestAppContext, tab: BrowserTabId| {
            cx.update_window(window, |_, w, cx| {
                panel.update(cx, |p, cx| {
                    p.select_tab(tab, DEFAULT_OWNER_KEY, Some(&mut *w), cx);
                });
                w.render_frame(cx);
            })
            .expect("window");
            cx.read(|cx| panel.read(cx).bound_surface_for_test(tab))
                .expect("a bound tab")
        };
        let answer = |cx: &mut TestAppContext, surface: &str, draft: &str| {
            cx.update_window(window, |_, w, cx| {
                panel.update(cx, |p, cx| {
                    let tree = child_tree(p, surface, draft, cx);
                    p.handle_child_outbound(PanelOutbound::Render { tree }, cx);
                });
                w.render_frame(cx);
            })
            .expect("window");
        };
        let keys = |cx: &mut TestAppContext, text: &str| {
            cx.update_window(window, |_, w, cx| {
                w.input(text, cx);
                w.render_frame(cx);
            })
            .expect("window");
        };
        let press = |cx: &mut TestAppContext, key: &str| {
            cx.update_window(window, |_, w, cx| {
                w.press(key, cx);
                w.render_frame(cx);
            })
            .expect("window");
        };
        // The field's text, what of it is selected, and whether the list shows.
        let field = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, w, cx| {
                let input = panel.read(cx).address_input_for_test().expect("a field");
                let input = input.read(cx);
                (
                    input.value().to_string(),
                    input.selected_value().to_string(),
                    w.try_find("browser-completions").is_some(),
                )
            })
            .expect("window")
        };
        let shows = |text: &str, rest: &str, open: bool| (text.to_owned(), rest.to_owned(), open);

        cx.update(|cx| {
            panel.update(cx, |p, cx| {
                p.set_history_context(Some("drafts".into()), None, cx);
                p.set_visible(true, cx);
            });
        });
        let one = select(cx, first);
        let page = cx
            .read(|cx| panel.read(cx).tab_browser(first).cloned())
            .expect("the tab's page");
        cx.update(|cx| {
            page.update(cx, |page, cx| {
                for url in [ONE, TWO] {
                    page.navigate(url, cx);
                    page.load_for_test(url, 200);
                }
                page.navigate("about:blank", cx);
            });
        });
        answer(cx, &one, "");
        // Only an active window reports focus changes.
        cx.update_window(window, |_, w, _| w.activate_window())
            .expect("window");
        cx.run_until_parked();
        let (tx, mut told) = mpsc::unbounded_channel();
        cx.update_window(window, |_, w, cx| {
            panel.update(cx, |p, cx| {
                p.set_inbound_observer_for_test(tx);
                p.focus_address(w, cx);
            });
        })
        .expect("window");

        keys(cx, "S");
        assert_eq!(field(cx), shows("Site.test/two", "ite.test/two", true));
        cx.update_window(window, |_, w, _| {
            crate::browser::assert_completions_under(w, "decl-input-url.input");
        })
        .expect("window");
        keys(cx, "i");
        assert_eq!(field(cx), shows("Site.test/two", "te.test/two", true));
        // The child's trees: made before it read the last key, then after it.
        for draft in ["", "S", "Si"] {
            answer(cx, &one, draft);
            assert_eq!(field(cx), shows("Site.test/two", "te.test/two", true));
        }
        press(cx, "backspace");
        assert_eq!(field(cx), shows("Si", "", true), "a deletion stays one");
        press(cx, "backspace");
        assert_eq!(field(cx), shows("S", "", true));
        keys(cx, "x");
        assert_eq!(field(cx), shows("Sx", "", false), "nothing starts with it");
        press(cx, "backspace");
        keys(cx, "i");
        assert_eq!(field(cx), shows("Site.test/two", "te.test/two", true));

        // Another tab, at once and before the child answers, with its own empty draft.
        let two = select(cx, second);
        assert_ne!(one, two);
        assert_eq!(field(cx), shows("", "", false));
        keys(cx, "q");
        for (surface, draft) in [(&one, "Si"), (&two, ""), (&two, "q")] {
            answer(cx, surface, draft);
            assert_eq!(field(cx), shows("q", "", false), "{surface} {draft}");
        }

        // Back in the first tab: what was typed there, and nothing offered for it.
        assert_eq!(select(cx, first), one);
        answer(cx, &one, "Si");
        assert_eq!(field(cx), shows("Si", "", false));
        keys(cx, "t");
        assert_eq!(field(cx), shows("Site.test/two", "e.test/two", true));
        press(cx, "down");
        assert_eq!(field(cx), shows("Site.test/one", "e.test/one", true));
        cx.update_window(window, |_, w, cx| w.blur(cx))
            .expect("window");
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .expect("window");
        cx.run_until_parked();
        assert_eq!(
            field(cx),
            shows("Sit", "", false),
            "a blur drops the preview"
        );

        // The page's own address replaces what the field shows.
        answer(cx, &one, ONE);
        assert_eq!(field(cx), shows(ONE, "", false));

        let mut drafts = Vec::new();
        while let Ok(message) = told.try_recv() {
            if let PanelInbound::UiEvent { id, kind } = message {
                match kind {
                    UiEventKind::Change { value } => drafts.push(value),
                    UiEventKind::Submit { .. } => panic!("typing submitted {id}"),
                    UiEventKind::Click => assert!(id.starts_with("tab.select:"), "{id}"),
                }
            }
        }
        assert_eq!(
            drafts,
            ["S", "Si", "Si", "S", "Sx", "S", "Si", "q", "Sit"],
            "the child hears of typed text only"
        );
    }

    /// The panel with one tab, whose project loaded `ONE` and `TWO`, its address field focused and
    /// everything the child is told observed.
    struct OneTab {
        window: gpui_kit::AnyWindowHandle,
        panel: Entity<DeclarativeBrowserPanel>,
        surface: String,
        told: mpsc::UnboundedReceiver<PanelInbound>,
    }

    const ONE: &str = "https://docs.test/Guide";
    const TWO: &str = "https://docs.test/Other";

    impl OneTab {
        fn open(cx: &mut TestAppContext, project: &str) -> Self {
            let (window, panel) = open_panel(cx);
            let surface = cx
                .update_window(window, |_, w, cx| {
                    w.activate_window();
                    let surface = panel.update(cx, |p, cx| {
                        p.set_history_context(Some(project.to_owned()), None, cx);
                        p.set_visible(true, cx);
                        p.select_tab(1, DEFAULT_OWNER_KEY, Some(&mut *w), cx);
                        let page = p.tab_browser(1).cloned().expect("the tab's page");
                        page.update(cx, |page, cx| {
                            for url in [TWO, ONE] {
                                page.navigate(url, cx);
                                page.load_for_test(url, 200);
                            }
                            page.navigate("about:blank", cx);
                        });
                        p.bound_surface_for_test(1).expect("a bound tab")
                    });
                    w.render_frame(cx);
                    surface
                })
                .expect("window");
            let (tx, told) = mpsc::unbounded_channel();
            let tab = Self {
                window,
                panel,
                surface,
                told,
            };
            tab.answer(cx, "");
            tab.with(cx, |p, w, cx| {
                p.set_inbound_observer_for_test(tx);
                p.focus_address(w, cx);
            });
            tab
        }

        fn with<R>(
            &self,
            cx: &mut TestAppContext,
            f: impl FnOnce(
                &mut DeclarativeBrowserPanel,
                &mut Window,
                &mut Context<'_, DeclarativeBrowserPanel>,
            ) -> R,
        ) -> R {
            let result = cx
                .update_window(self.window, |_, w, cx| {
                    self.panel.update(cx, |p, cx| f(p, w, cx))
                })
                .expect("window");
            cx.run_until_parked();
            cx.update_window(self.window, |_, w, cx| w.render_frame(cx))
                .expect("window");
            result
        }

        /// The child's tree while it holds `draft` for the tab.
        fn answer(&self, cx: &mut TestAppContext, draft: &str) {
            self.with(cx, |p, _, cx| {
                let tree = child_tree(p, &self.surface, draft, cx);
                p.handle_child_outbound(PanelOutbound::Render { tree }, cx);
            });
        }

        fn input(&self, cx: &mut TestAppContext) -> Entity<InputState> {
            cx.read(|cx| self.panel.read(cx).address_input_for_test())
                .expect("a field")
        }

        fn select(&self, cx: &mut TestAppContext, range: std::ops::Range<usize>) {
            let input = self.input(cx);
            self.with(cx, |_, _, cx| {
                input.update(cx, |input, cx| input.set_selected_range(range, cx));
            });
        }

        /// Replaces the whole field in one edit, as a paste does.
        fn paste(&self, cx: &mut TestAppContext, text: &str) {
            let input = self.input(cx);
            self.with(cx, |_, w, cx| {
                input.update(cx, |input, cx| {
                    input.select_all(w, cx);
                    input.replace(text.to_owned(), w, cx);
                });
            });
        }

        fn keys(&self, cx: &mut TestAppContext, text: &str) {
            cx.update_window(self.window, |_, w, cx| w.input(text, cx))
                .expect("window");
            self.with(cx, |_, _, _| ());
        }

        fn press(&self, cx: &mut TestAppContext, key: &str) {
            cx.update_window(self.window, |_, w, cx| w.press(key, cx))
                .expect("window");
            self.with(cx, |_, _, _| ());
        }

        /// The field's text and what of it is selected.
        fn field(&self, cx: &mut TestAppContext) -> (String, String) {
            let input = self.input(cx);
            cx.read(|cx| {
                let input = input.read(cx);
                (
                    input.value().to_string(),
                    input.selected_value().to_string(),
                )
            })
        }

        /// The drafts the child was told of since the last call.
        fn drafts(&mut self) -> Vec<String> {
            let mut drafts = Vec::new();
            while let Ok(message) = self.told.try_recv() {
                if let PanelInbound::UiEvent {
                    kind: UiEventKind::Change { value },
                    ..
                } = message
                {
                    drafts.push(value);
                }
            }
            drafts
        }
    }

    fn typed(text: &str) -> (String, String) {
        (text.to_owned(), String::new())
    }

    /// An edit of the typed text in front of a preview keeps the preview out of the draft, whether
    /// it is typed, deleted or composed. The selected rest is still replaced by what is typed.
    #[gpui_kit::test]
    fn an_edit_before_the_preview_leaves_it_out_of_the_draft(cx: &mut TestAppContext) {
        let mut tab = OneTab::open(cx, "edit-in-prefix");
        let previewed = |text: &str, rest: &str| (text.to_owned(), rest.to_owned());
        let start = |tab: &OneTab, cx: &mut TestAppContext| {
            tab.paste(cx, "docs");
            assert_eq!(tab.field(cx), previewed("docs.test/Guide", ".test/Guide"));
        };

        start(&tab, cx);
        tab.select(cx, 2..2);
        tab.keys(cx, "x");
        assert_eq!(tab.field(cx), typed("doxcs"), "inserted");
        for key in ["escape", "end"] {
            tab.press(cx, key);
            assert_eq!(tab.field(cx), typed("doxcs"), "{key}");
        }
        assert_eq!(tab.drafts(), ["docs", "doxcs"]);

        start(&tab, cx);
        tab.select(cx, 2..2);
        tab.press(cx, "backspace");
        assert_eq!(tab.field(cx), typed("dcs"), "deleted");
        // A selection over the end of the typed text, and one that starts at it.
        start(&tab, cx);
        tab.select(cx, 3..7);
        tab.keys(cx, "x");
        assert_eq!(tab.field(cx), typed("docx"), "replaced across the end");
        start(&tab, cx);
        tab.select(cx, 4..4);
        tab.keys(cx, "x");
        assert_eq!(tab.field(cx), typed("docsx"), "typed after the draft");
        assert_eq!(
            tab.drafts(),
            ["docs", "dcs", "docs", "docx", "docs", "docsx"]
        );

        // The deletion still matches, so the list is open: a blur keeps only the typed text.
        start(&tab, cx);
        tab.select(cx, 1..4);
        tab.press(cx, "backspace");
        assert_eq!(tab.field(cx), typed("d"));
        tab.press(cx, "down");
        assert_eq!(
            tab.field(cx),
            previewed("docs.test/Guide", "ocs.test/Guide")
        );
        tab.with(cx, |_, w, cx| w.blur(cx));
        assert_eq!(tab.field(cx), typed("d"));
        tab.with(cx, |p, w, cx| p.focus_address(w, cx));

        // Composed text is reported once it is committed, as one edit of the whole field.
        for (at, composed, draft) in [(2..2, "é", "doécs"), (4..15, "ü", "docsü")] {
            start(&tab, cx);
            tab.select(cx, at.clone());
            let input = tab.input(cx);
            cx.update_window(tab.window, |_, w, cx| {
                let handler = gpui_kit::ElementInputHandler::new(Bounds::default(), input.clone());
                let mut keyboard = gpui_kit::test::TestInput::new(handler, w);
                keyboard.compose_text(None, "´", None, cx);
                keyboard.compose_text(None, composed, None, cx);
            })
            .expect("window");
            let live = cx.read(|cx| {
                let entry = &tab.panel.read(cx).inputs[ADDRESS_INPUT_ID];
                entry.completion.draft(&entry.state, cx)
            });
            assert_eq!(live, draft, "while it is composed");
            cx.update_window(tab.window, |_, w, cx| {
                let handler = gpui_kit::ElementInputHandler::new(Bounds::default(), input);
                gpui_kit::test::TestInput::new(handler, w).commit_text(composed, cx);
            })
            .expect("window");
            tab.with(cx, |_, _, _| ());
            assert_eq!(tab.field(cx), typed(draft));
        }
        let drafts = tab.drafts();
        assert_eq!(drafts[drafts.len() - 1], "docsü");
        assert!(
            drafts.iter().all(|draft| !draft.contains('/')),
            "{drafts:?}"
        );

        // Another tab and back: the child holds what was typed.
        start(&tab, cx);
        tab.select(cx, 2..2);
        tab.keys(cx, "x");
        tab.with(cx, |p, w, cx| {
            p.select_tab(2, DEFAULT_OWNER_KEY, Some(w), cx)
        });
        tab.with(cx, |p, w, cx| {
            p.select_tab(1, DEFAULT_OWNER_KEY, Some(w), cx)
        });
        let kept = tab.drafts().pop().expect("a draft");
        tab.answer(cx, &kept);
        assert_eq!(tab.field(cx), typed("doxcs"));
    }

    /// A page the tab goes to shows its address, also when the same text was typed before and
    /// edited since. A tree that only repeats earlier typing changes nothing.
    #[gpui_kit::test]
    fn a_page_change_replaces_an_abandoned_draft_it_equals(cx: &mut TestAppContext) {
        const EDITED: &str = "https://docs.test/Guide/abandoned";
        for from_recents in [true, false] {
            let mut tab = OneTab::open(cx, &format!("abandoned-{from_recents}"));
            // The child sends no tree for typing, so none of this is answered yet.
            tab.paste(cx, ONE);
            tab.paste(cx, EDITED);
            tab.press(cx, "escape");
            assert_eq!(tab.field(cx), typed(EDITED));
            assert_eq!(tab.drafts(), [ONE, EDITED]);

            if from_recents {
                cx.update_window(tab.window, |_, w, cx| {
                    w.click(format!("browser-recent-open:{ONE}"), cx);
                })
                .expect("window");
                tab.with(cx, |_, _, _| ());
            } else {
                tab.with(cx, |p, w, cx| {
                    p.navigate_tab(1, DEFAULT_OWNER_KEY, ONE.to_owned(), Some(w), cx);
                });
            }
            assert_eq!(tab.field(cx), typed(ONE), "from recents {from_recents}");
            // The trees made before the child knew of the page, then those after it.
            for draft in ["", ONE, EDITED, ONE, ONE] {
                tab.answer(cx, draft);
                assert_eq!(tab.field(cx), typed(ONE), "{draft}");
            }

            // Newer typing outlives a late tree of the older.
            tab.with(cx, |p, w, cx| p.focus_address(w, cx));
            for text in ["zeta", "zeta/1", "zeta/12"] {
                tab.paste(cx, text);
            }
            for draft in [ONE, "zeta", "zeta/1", "zeta/12"] {
                tab.answer(cx, draft);
                assert_eq!(tab.field(cx), typed("zeta/12"), "{draft}");
            }
            // A preview goes too when the page moves on.
            tab.paste(cx, "docs");
            assert_ne!(tab.field(cx).1, "");
            tab.with(cx, |p, w, cx| {
                p.navigate_tab(1, DEFAULT_OWNER_KEY, TWO.to_owned(), Some(w), cx);
            });
            assert_eq!(tab.field(cx), typed(TWO));
        }
    }
}
