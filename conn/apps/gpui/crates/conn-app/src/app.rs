//! Root [`ConnMacApp`] GPUI view holding shell state, layout state, and theme tokens.

use std::collections::{HashMap, HashSet};

use conn_client::{Connection, ConnectionStatus};
use conn_state::{
    LayoutState, PanelSurface, RightPanelTab, RightPanelTabs, ShellState, ThreadPanels, ThreadState,
};
use conn_theme::{ShellGeometry, Tokens};
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, KeyBinding, Window, actions,
};

use crate::drafts::{DraftBook, DraftContent, DraftThreadState};
use crate::fixture::demo_shell_state;
use crate::header::details_card::{ThreadDetailsState, ThreadRecord};
use crate::sidebar::hover_card_state::ThreadHoverState;
use crate::sidebar::thread_menu::ThreadMenuAnchor;
use crate::sidebar::tree::SidebarTree;

mod agent_panels;
mod agent_sender;
mod agent_windows;
mod annotations;
mod appearance;
#[cfg(test)]
mod auth_rejection_tests;
mod auto_reload;
#[cfg(feature = "automation")]
mod automation_hooks;
mod branches;
mod brief_submit;
mod chat_file_links;
mod child_approvals;
mod connection;
mod details;
pub(crate) mod details_schedules;
pub(crate) mod details_tasks;
mod draft_actions;
mod draft_machine;
mod events;
mod handover_flow;
#[cfg(test)]
mod handover_tests;
#[cfg(test)]
mod held_session_tests;
mod hover_prefetch;
#[cfg(test)]
pub(crate) mod late_connect_cache_tests;
mod linked;
mod messages;
mod navigation;
mod offline;
mod orbit;
mod orchestrator_thread;
pub(crate) mod panel_route;
pub(crate) mod panel_windows;
mod popovers;
mod preview;
mod project_icon;
mod pull_requests;
mod question_recovery;
#[cfg(test)]
mod question_recovery_tests;
mod rail_workspaces;
#[cfg(test)]
mod reconnect_tests;
mod regions;
mod render;
mod right_panel;
#[cfg(test)]
mod two_copies_tests;
#[cfg(test)]
pub(crate) use self::orbit::project_sync_tests;
#[cfg(test)]
pub(crate) use right_panel::resolve_menu_shortcut_tab;
mod send_pending;
#[cfg(test)]
mod send_pending_tests;
mod session;
#[cfg(test)]
pub(crate) mod session_tests;
#[cfg(test)]
mod shell_event_tests;
mod sidebar_keys;
mod sidebar_more;
mod task_agent;
#[cfg(test)]
pub(crate) use task_agent::TaskAgentSnapshot;
mod tab_sync;
mod terminal_drawer;
#[cfg(test)]
mod test_hooks;
mod thread_actions;
mod thread_links;
#[cfg(test)]
mod thread_links_tests;
mod thread_panels;
mod threads;

pub(crate) use self::handover_flow::{DeferredControl, HandoverUiState};
#[cfg(test)]
pub(crate) use self::preview::PreviewQuit;
pub(crate) use self::render::input_activity_probe;
pub(crate) use self::sidebar_more::PressMode;

actions!(
    conn_app,
    [
        ToggleSidebar,
        ToggleRightPanel,
        NewThread,
        ToggleTerminal,
        NewRightPanelSurface,
        FocusBrowserAddress,
        PickerNextField,
        PickerPreviousField
    ]
);

/// Registers global shell keyboard shortcuts (`Cmd+B`, `Cmd+Alt+B` and `Cmd+J`).
pub(crate) fn register_keybindings(cx: &mut App) {
    crate::palette::register_keybindings(cx);
    crate::settings::register_keybindings(cx);
    cx.bind_keys([
        KeyBinding::new("tab", PickerNextField, Some("ComposerModelPicker")),
        KeyBinding::new(
            "shift-tab",
            PickerPreviousField,
            Some("ComposerModelPicker"),
        ),
        KeyBinding::new("cmd-b", ToggleSidebar, None),
        KeyBinding::new("cmd-alt-b", ToggleRightPanel, None),
        KeyBinding::new("cmd-n", NewThread, None),
        // `terminal.toggle` is `mod+j` in Conn's default keybindings.
        KeyBinding::new("cmd-j", ToggleTerminal, None),
        // `rightPanel.new` (`mod+t`, `rightPanelOpen && !terminalFocus`) opens the `+` menu, or a
        // new Browser tab while a Browser tab has the keyboard.
        KeyBinding::new("cmd-t", NewRightPanelSurface, None),
        // `preview.focusUrl` (`mod+l`, `previewFocus`).
        KeyBinding::new("cmd-l", FocusBrowserAddress, None),
    ]);
}

/// The terminal drawer's default height (`DEFAULT_THREAD_TERMINAL_HEIGHT`).
const TERMINAL_DRAWER_DEFAULT_PX: f32 = 280.0;
/// `MIN_DRAWER_HEIGHT` in `ThreadTerminalDrawer.tsx`.
const TERMINAL_DRAWER_MIN_PX: f32 = 180.0;
/// `MAX_DRAWER_HEIGHT_RATIO` in `ThreadTerminalDrawer.tsx`.
const TERMINAL_DRAWER_MAX_RATIO: f32 = 0.75;

/// The terminal drawer's height kept within Conn's bounds for a window `viewport_h` tall.
fn clamp_terminal_drawer_height(height: f32, viewport_h: f32) -> f32 {
    let max = (viewport_h * TERMINAL_DRAWER_MAX_RATIO).max(TERMINAL_DRAWER_MIN_PX);
    height.clamp(TERMINAL_DRAWER_MIN_PX, max)
}

/// A panel seam being dragged: which side, where the drag started, and the width then.
#[derive(Clone, Copy, Debug, PartialEq)]
enum SeamDrag {
    /// `start` is the width drawn as the drag began. `initial` is the width kept then, which may
    /// be wider than the window shows; whether it changed decides whether a width is saved.
    Sidebar {
        from_x: f32,
        start: f32,
        initial: f32,
    },
    /// As the sidebar's. `from_x` and `start` move to where the panel stopped, so the first move
    /// back moves it.
    RightPanel {
        from_x: f32,
        start: f32,
        initial: f32,
    },
    /// The terminal drawer's top edge: where the drag started, and the height then.
    TerminalDrawer { from_y: f32, start: f32 },
}

/// A discarded draft, kept for `Undo`.
enum DiscardedDraft {
    /// A new-thread draft.
    New {
        session: DraftThreadState,
        content: Option<DraftContent>,
        /// The project key that opened it, to take its slot back when that is still free.
        project_key: Option<String>,
    },
    /// A started thread's unsent input.
    Thread {
        thread_id: String,
        content: DraftContent,
    },
}

/// What a thread was before a settle, for the undo.
fn settle_facts(thread: &conn_state::ThreadShell) -> conn_state::SettledThreadFacts<'_> {
    fn text(value: &Option<Option<String>>) -> Option<&str> {
        value.as_ref().and_then(Option::as_deref)
    }
    conn_state::SettledThreadFacts {
        pinned: text(&thread.pinned_at).is_some(),
        pin_order_key: text(&thread.pin_order_key),
        active_order_key: text(&thread.active_order_key),
        unsettled_at: text(&thread.unsettled_at),
        snoozed_until: text(&thread.snoozed_until),
    }
}

/// What a thread's undo puts back, and what else ends it (`ThreadUndo` claim kinds): a newer
/// action of the same kind on the thread replaces its entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThreadUndoKind {
    Settle,
    /// An unpin.
    Pin,
}

impl ThreadUndoKind {
    /// What the notice says of it.
    fn action(self) -> conn_state::UndoAction {
        match self {
            Self::Settle => conn_state::UndoAction::Settled,
            Self::Pin => conn_state::UndoAction::Unpinned,
        }
    }
}

/// Where the open thread goes when it leaves the active list (`planForwardNavigation`).
enum ForwardNavigation {
    /// The next thread.
    Thread(String),
    /// A new thread when no thread is left: in this project of this linked environment (`None`:
    /// the primary one), else in General.
    NewThread(Option<(String, Option<String>)>),
}

/// What `Undo` and `⌘Z` bring back.
enum UndoEntry {
    /// A discarded draft or thread input.
    Draft(DiscardedDraft),
    /// A settled or unpinned thread, and the commands that put it back as it was.
    Thread {
        thread_id: String,
        kind: ThreadUndoKind,
        plan: Vec<conn_state::SettleUndoStep>,
    },
}

/// `orchestration.launchThread` `workspaceStrategy` for a draft.
fn draft_workspace_strategy(draft: &DraftThreadState) -> serde_json::Value {
    if let Some(path) = &draft.worktree_path {
        serde_json::json!({ "type": "existing_worktree", "worktreePath": path, "branch": draft.branch })
    } else if draft.use_worktree {
        serde_json::json!({
            "type": "worktree",
            "baseRef": draft.branch.as_deref().unwrap_or("HEAD"),
            "startFromOrigin": draft.start_from_origin,
        })
    } else {
        match &draft.branch {
            Some(branch) => serde_json::json!({ "type": "root", "branch": branch }),
            None => serde_json::json!({ "type": "root" }),
        }
    }
}

/// Why an agent's panel request reached Conn before the primary server said who it is.
pub(crate) const PRIMARY_NOT_READY: &str =
    "Conn is still connecting to this server, so it did not open the panel. Try again in a moment.";

/// The connection an agent's panel request came from.
pub(super) enum PanelOrigin {
    Primary,
    Linked(String),
}

/// Where an agent's panel request is answered.
pub(super) enum PanelReply {
    /// `panels.respond` on the connection it came from.
    Server(Connection),
    #[cfg(test)]
    Test(tokio::sync::oneshot::Sender<conn_contract::source::DesktopPanelResponse>),
    #[cfg(test)]
    TestFrame(tokio::sync::oneshot::Sender<conn_contract::source::PanelResponseFrame>),
}

impl PanelReply {
    async fn send(self, response: conn_contract::source::PanelResponseFrame) {
        match self {
            Self::Server(connection) => {
                let _ = crate::live::RT
                    .spawn(async move {
                        let _ = connection
                            .call::<conn_contract::source::PanelResponseFrame, ()>(
                                "panels.respond",
                                &response,
                            )
                            .await;
                    })
                    .await;
            }
            #[cfg(test)]
            Self::Test(tx) => {
                let _ = tx.send(response.response);
            }
            #[cfg(test)]
            Self::TestFrame(tx) => {
                let _ = tx.send(response);
            }
        }
    }
}

struct FilesSubscription {
    thread: String,
    connection: Connection,
}

/// Root view of the Conn native desktop shell.
pub(crate) struct ConnMacApp {
    tokens: Tokens,
    geometry: ShellGeometry,
    shell: ShellState,
    /// What the primary shell items applied since the app last caught up with them changed
    /// ([`ConnMacApp::settle_shell`]): a burst of items is settled once.
    pending_shell: Option<conn_state::ShellChange>,
    layout: LayoutState,
    active_workspace: Option<String>,
    /// What the thread sidebar remembers and does besides its lists: the Settled shelf, the message
    /// search, dragging rows and sweeping runs of them.
    sidebar: sidebar_more::SidebarState,
    focus_handle: FocusHandle,
    theme_id: String,
    connection: Option<Connection>,
    status: Option<ConnectionStatus>,
    /// When each connection went down, for the sidebar's Disconnected badge.
    connection_watch: offline::ConnectionWatch,
    /// Messages sent but not yet taken by the server, and the ids of messages that came back
    /// to the composer, for a resend that must not post them twice.
    sends: send_pending::PendingSends,
    /// Thread state: each environment's engine, and what is open in it (`app/threads.rs`).
    threads: threads::Threads,
    chat: Entity<crate::chat::ChatView>,
    right_panel: Entity<crate::panels::RightPanel>,
    /// Thread streams the server ended (for example a thread launched a moment before the
    /// server knew it). Resubscribed once the shell lists the thread.
    ended_threads: HashSet<String>,
    /// Active new-thread draft; sent with `orchestration.launchThread` on first message.
    draft: Option<DraftThreadState>,
    /// Scratch workspace reported by the primary server.
    scratch_workspace_root: Option<String>,
    /// Project id returned by `projects.ensureScratch`, before the shell lists it.
    scratch_project_id: Option<String>,
    /// The new-thread drafts behind the open one, and which draft each project opens. Their text
    /// and attachments wait in the composer's draft store, under the draft's id.
    drafts: DraftBook,
    /// Who waits for an open draft's General project, by draft id; dropped when the lookup ends.
    scratch_waiters: Vec<(String, futures::channel::oneshot::Sender<()>)>,
    /// The error shown about the open draft's machine: it goes once that machine is connected.
    machine_problem: Option<String>,
    /// The discards and settles `Undo` and `⌘Z` bring back, until their notice expires.
    discards: conn_state::DiscardUndo<UndoEntry>,
    /// The search result the arrow keys highlighted, by thread id (`searchHighlightKey`); the
    /// first result while none, or when its thread left the results.
    sidebar_search_highlight: Option<String>,
    /// `⌘` has been held long enough for the rows to show their jump numbers
    /// (`useThreadJumpHintsVisible`).
    jump_hints: bool,
    /// Counts the `⌘` presses, so a timer that outlived its press does nothing.
    jump_hint_generation: u64,
    /// The threads picked with `⌘`-click and `Shift`-click for a bulk action.
    thread_selection: conn_state::ThreadSelection,
    /// A thread opened, so its row scrolls into view once the list has drawn it.
    reveal_open_row: bool,
    /// Why the last undo could not put the input back, until its notice expires.
    discard_failure: Option<&'static str>,
    discard_failure_generation: u64,
    /// The notice's `Undo` button.
    undo_focus: FocusHandle,
    /// The resize handles of the gaps beside the sidebar and the right panel, in that order.
    seam_focus: [FocusHandle; 2],
    /// The thread sidebar's rows the keyboard can reach.
    sidebar_tree: SidebarTree,
    /// The open thread or draft menu takes the keyboard while it is open.
    thread_menu_focus: FocusHandle,
    thread_menu_focus_pending: bool,
    /// What had the keyboard when the menu opened; it gets it back when the menu closes.
    thread_menu_return_focus: Option<FocusHandle>,
    /// The closed menu has handed the keyboard back, and it has not landed yet.
    thread_menu_returning: bool,
    /// Sees keystrokes before key bindings do (`intercept_keystroke`).
    _keystroke_interceptor: gpui_kit::Subscription,
    /// Probes connection liveness when returning to the window after an extended idle gap.
    _window_activation_sub: gpui_kit::Subscription,
    /// Tracks window move/resize/fullscreen bounds for debounced `session_state.json` persistence.
    _window_bounds_sub: gpui_kit::Subscription,
    last_deactivated_at: Option<std::time::Instant>,
    /// Debounced persistence of `session_state.json`.
    session_saves: session::SessionSaves,
    /// How quitting leaves the browser host: shut down on an explicit quit (the default), left
    /// running for the next Conn on an update restart or a completed handover.
    host_quit_mode: crate::runtime_warmup::HostQuitMode,
    /// The outgoing app of an update handover detached its preview tabs (from GO until it quits,
    /// or until the handover is called off): no sync hosts them again meanwhile.
    preview_detached_for_handover: bool,
    /// Saved `selected_thread_id` waiting to be restored once the live shell synchronizes.
    pending_restore_thread_id: Option<String>,
    /// Saved right-panel open/tab state waiting to be applied if `thread-panels.json` has no entry
    /// for the restored thread.
    pending_restore_right_panel: Option<crate::session_state::SavedRightPanelState>,
    /// Set once the user explicitly selects a thread (or launches a thread) in this session.
    user_selected_thread: bool,
    /// Running macOS `.app` bundle identity captured once at launch (for update checks).
    running_bundle: Option<crate::update_check::RunningBundle>,
    /// Verified on-disk bundle update waiting for the user to restart.
    available_update: Option<crate::update_check::AvailableUpdate>,
    /// Background 30 s polling task checking `<install_path>/Contents/Info.plist`.
    _update_check_task: Option<gpui_kit::Task<()>>,
    /// An update handover: the "Update ready" click here, or this copy's quiet guest.
    handover: handover_flow::HandoverSlot,
    /// This device's reload preferences (`reload_prefs.json`): idle auto-reload, off by default.
    reload_prefs: crate::reload_prefs::ReloadPrefs,
    /// Checks the idle auto-reload gate every [`auto_reload::AUTO_RELOAD_POLL`].
    _auto_reload_task: Option<gpui_kit::Task<()>>,
    /// Why the gate last held a reload back (logged only when it changes).
    last_auto_reload_blocker: Option<auto_reload::AutoReloadBlocker>,
    /// The interceptor used the keystroke being dispatched; the root's key handler skips it.
    keystroke_consumed: bool,
    /// Where drafts are kept across restarts; `None` keeps them in memory only.
    drafts_path: Option<std::path::PathBuf>,
    /// The drafts file as last written, so an unchanged state is not written again.
    saved_drafts_json: Option<String>,
    /// Approval requests with a `runtime-request.respond` in flight (`respondingRequestIds`).
    responding_approvals: HashSet<String>,
    /// Scoped authoritative question reconciliations and bounded stream-error retries.
    question_recovery: question_recovery::QuestionRecovery,
    /// Right panel tabs the user has open, in order, and the active one (Conn's
    /// `rightPanelStore`). Any number of browser tabs; one of every other kind.
    right_panel_tabs: RightPanelTabs,
    /// Discovered web-panel add-ons shared with `right_panel`.
    panel_addons: std::sync::Arc<[crate::panels::addons::PanelAddon]>,
    /// Runtime per-panel route overrides (`Some(url)` for a preview/feature-instance route,
    /// `None` to reset a profile panel back to its canonical default `url` immediately).
    panel_route_overrides: HashMap<String, Option<String>>,
    /// Cached active routed Orbit Instances keyed by Orbit Project slug (for the panel route switcher).
    orbit_project_instances: HashMap<String, Vec<conn_desktop::orbit::OrbitInstanceRoute>>,
    panel_route_menu_open: bool,
    /// The other threads' right panels; `right_panel_tabs` and `layout.right_panel_open` hold
    /// the shown thread's (`rightPanelStore.byThreadKey`).
    thread_panels: ThreadPanels,
    /// Recovered panel-service session keys (`"<environment>:<thread>\u{1f}<panel id>"`) whose
    /// owner thread or add-on catalog was not loaded yet when recovery fired; retried as shells
    /// and add-ons sync while the sessions remain recorded.
    pending_recovered_panel_owners: std::collections::BTreeSet<String>,
    /// Where every thread's panel is saved, and its pending and last writes.
    panel_saves: thread_panels::PanelSaves,
    /// Panel groups in windows of their own.
    panel_windows: panel_windows::PanelWindows,
    /// What the panels' tabs last shared with the user's other Macs.
    tab_sync: tab_sync::TabSync,
    /// Hosts the browser tabs for agents, as upstream's desktop does (`hostDesktopTab`).
    preview_host: crate::preview_host::PreviewHost,
    /// The window that makes the pages agents ask for.
    preview_window: Option<gpui_kit::AnyWindowHandle>,
    /// This process's browser cannot run (`runtime_warmup::hosts_agent_tabs`), so it hosts no
    /// agent tabs and tells its servers so.
    browser_unusable: bool,
    /// Environment links tests give the preview host instead of the app's own connections.
    #[cfg(test)]
    preview_test_envs: Option<Vec<crate::preview_host::EnvConnection>>,
    /// The primary server's environment id: the one saved with the layout at launch, then the
    /// one its config snapshot names. Panel owners on the primary use it.
    primary_environment: Option<String>,
    /// The connected primary confirmed `primary_environment` since it (re)connected. Until
    /// then an agent's panel request is refused: its thread could be another server's.
    primary_confirmed: bool,
    /// The window opened on the offline demo fixture (`Launch::Demo`), with no server and no Orbit
    /// sync that could connect one. Only then, and only while no server is chosen, does the
    /// terminal run a local shell; any launch Orbit may still connect waits for the Hub-confirmed
    /// server's `terminal.attach` instead.
    offline_demo: bool,
    /// App-owned Orbit Tasks client & shared realtime follower, independent of whether the Tasks panel is mounted.
    orbit_tasks: std::sync::Arc<crate::orbit_tasks::OrbitTasksRuntime>,
    /// Orbit task previews being opened in a Browser tab.
    task_previews: preview::TaskPreviews,
    /// Brief proposal submissions (Save draft, Save and start), in memory only.
    brief_submissions: brief_submit::BriefSubmissions,
    /// Task previews offered to hosted web panels, and the panel routes tasks claimed.
    panel_routes: panel_route::HostedPanelRoutes,
    right_panel_add_menu_open: bool,
    /// Where that menu and its "+" are.
    right_panel_add_menu_place: crate::panels::tab_menu::MenuPlace,
    right_panel_maximized: bool,
    /// The terminal drawer under the chat is open, and its height.
    terminal_drawer_open: bool,
    terminal_drawer_height: f32,
    seam_drag: Option<SeamDrag>,
    command_palette: Option<Entity<crate::palette::CommandPalette>>,
    settings_modal: Option<Entity<crate::settings::SettingsModal>>,
    /// The live `subscribeServerConfig` projection: the provider catalog the composer, the model
    /// picker, the status banner and the Providers settings page read.
    server_config: std::sync::Arc<conn_state::providers::ServerConfigState>,
    overlay_subscriptions: Vec<gpui_kit::Subscription>,
    /// What had the keyboard before the palette or Settings opened; it gets it back on close.
    focus_before_overlay: Option<FocusHandle>,
    /// Live search box at the top of the thread sidebar.
    sidebar_search_input: Entity<gpui_kit::component::input::InputState>,
    _sidebar_search_sub: gpui_kit::Subscription,
    /// Inline thread-title rename state (`thread_id` being edited + focused input).
    renaming_thread_id: Option<String>,
    rename_input: Entity<gpui_kit::component::input::InputState>,
    _rename_sub: gpui_kit::Subscription,
    /// The inline rename edits the chat header title (else the sidebar row).
    rename_in_header: bool,
    /// Open Thread Actions menu (sidebar right-click or header title).
    thread_menu: Option<ThreadMenuAnchor>,
    /// The full-image viewer, open from a sent message's thumbnail.
    image_viewer: Option<Entity<crate::chat::image_viewer::ImageViewer>>,
    image_viewer_subscription: Option<gpui_kit::Subscription>,
    /// The diagram viewer, open from a drawn Mermaid block in a message.
    diagram_viewer: Option<Entity<crate::chat::diagram_viewer::DiagramViewer>>,
    diagram_viewer_subscription: Option<gpui_kit::Subscription>,
    /// Bumped to cancel a pending `Copy` submenu hover-intent close.
    thread_menu_copy_close_gen: u64,
    /// Bumped to cancel a pending header-title menu open (double-click renames instead).
    header_menu_generation: u64,
    /// Top-right Thread Details card.
    thread_details: ThreadDetailsState,
    /// Sidebar thread hover flyout (`ThreadHoverCard`).
    pub(crate) thread_hover: ThreadHoverState,
    /// Retries pressed on a panel place awaiting its Hub panel registration.
    panel_registration_retries: usize,
    /// Ticks relative times and live elapsed labels (`useNowSecond` / `useNowMinute`).
    _sidebar_clock: Option<gpui_kit::Task<()>>,
    /// The sidebar and the header as cached views (`app/regions.rs`).
    regions: regions::ShellRegions,
    /// Whether the jump numbers showed when the sidebar last drew.
    sidebar_jump_hints_shown: bool,
    /// Whether the sidebar project-scope filter popover is open.
    sidebar_filter_menu_open: bool,
    /// The open Hub Project icon editor (`app/project_icon.rs`).
    project_icon_editor: Option<crate::sidebar::project_icon_editor::ProjectIconEditor>,
    /// Icon writes started, across editors: each answer names the write it belongs to.
    project_icon_writes: u64,
    /// When true, replaces translucent shell fills with opaque ones (`theme::reduce_transparency`).
    reduce_transparency: bool,
    /// The theme choice saved for the next launch's first frame (`theme_boot.rs`).
    boot_theme: crate::theme_boot::BootTheme,
    /// Theme changes applied since launch (tests check that an identical sync changes nothing).
    theme_changes: u64,
    persist_composer_context_strip: bool,
    server_url: Option<String>,
    server_label: Option<String>,
    /// Monotonic counter incremented on every live server switch so stale event pumps stop cleanly.
    connection_gen: u64,
    /// Orbit Hub Nodes/Instances, profile, workspace, theme, and desktop settings sync state.
    orbit: crate::orbit_sync::OrbitSyncState,
    /// Thread id requested via `conn://thread/...` or control socket while switching servers.
    pending_open_thread: Option<String>,
    /// The task agent conversation the Tasks panel shows as a page.
    task_agent: Option<task_agent::TaskAgentView>,
    /// Bumped by each `Open thread` click on an agent card; only the latest click's server check
    /// may open a thread (`app/agent_sender.rs`).
    sender_open_generation: u64,
    /// Orbit environments listed beside the primary one (`app/linked.rs`).
    linked: linked::LinkedEnvironments,
    /// Child threads subscribed for their approvals (`app/child_approvals.rs`).
    child_approvals: child_approvals::ChildApprovals,
    /// Thread stream started by sidebar hover (`app/hover_prefetch.rs`).
    speculative: hover_prefetch::SpeculativeThreads,
    /// Live control socket server handle (dropped on app exit).
    _control_server: Option<conn_desktop::control::ControlServerHandle>,
    /// Background task draining `conn://` URLs and Unix control socket requests.
    _activation_task: Option<gpui_kit::Task<()>>,
    /// Thread opened at this instant, for `CONN_GPUI_PERF_LOG` stage timings.
    perf_open: Option<(String, std::time::Instant)>,
    /// `perf_open` not yet handed to the chat view (which logs the first paint).
    perf_open_pending_chat: bool,
    /// `sync.shell_current` not yet logged for this connection.
    perf_shell_pending: bool,
    /// The project queue followed over `annotations.subscribe`, on the open thread's environment.
    annotation_subscription: Option<annotations::AnnotationSubscription>,
    /// Move to… requests out to the Orbit Hub (`annotation:reassign`).
    annotation_moves: annotations::AnnotationMoves,
    files_subscription: Option<FilesSubscription>,
    /// Live annotations queue for `annotation_subscription`.
    annotations: Vec<conn_state::AnnotationRecord>,
}

impl std::fmt::Debug for ConnMacApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnMacApp")
            .field("layout", &self.layout)
            .field("active_workspace", &self.active_workspace)
            .field("projects", &self.shell.projects.len())
            .field("threads", &self.shell.threads.len())
            .finish()
    }
}

impl ConnMacApp {
    /// [`Self::new_with_boot_theme`] with the saved theme record (none under `cfg(test)`).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(
        theme_id: String,
        tokens: Tokens,
        server: Option<crate::live::StartupServer>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let boot_theme = crate::theme_boot::BootTheme::load();
        Self::new_with_boot_theme(theme_id, tokens, boot_theme, server, window, cx)
    }

    /// [`Self::new_with_boot_state`] using an explicit temporary device database path (or `None`
    /// for no disk cache) so isolated tests exercise the real startup and late-connect paths
    /// without mutating environment variables or touching the live database.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_with_device_db(
        theme_id: String,
        tokens: Tokens,
        server: Option<crate::live::StartupServer>,
        device_db: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let boot_theme = crate::theme_boot::BootTheme::load();
        Self::new_with_boot_state_and_db(
            theme_id,
            tokens,
            boot_theme,
            crate::session_state::SessionState::default(),
            None,
            None,
            server,
            device_db,
            window,
            cx,
        )
    }

    /// Test constructor injecting an explicit restored [`crate::session_state::SessionState`] and
    /// persistence path without touching environment variables or the user's Application Support.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new_with_session_state_for_test(
        theme_id: String,
        tokens: Tokens,
        session_state: crate::session_state::SessionState,
        session_path: Option<std::path::PathBuf>,
        server: Option<crate::live::StartupServer>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let boot_theme = crate::theme_boot::BootTheme::load();
        Self::new_with_boot_state_and_db(
            theme_id,
            tokens,
            boot_theme,
            session_state,
            session_path,
            None,
            server,
            None,
            window,
            cx,
        )
    }

    /// Creates the root shell with default loaded session state.
    #[cfg_attr(
        not(any(test, feature = "badge-bench")),
        expect(dead_code, reason = "used by UI tests and badge-bench")
    )]
    #[must_use]
    pub(crate) fn new_with_boot_theme(
        theme_id: String,
        tokens: Tokens,
        boot_theme: crate::theme_boot::BootTheme,
        server: Option<crate::live::StartupServer>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::new_with_boot_state(
            theme_id,
            tokens,
            boot_theme,
            crate::session_state::SessionState::load(),
            None,
            server,
            window,
            cx,
        )
    }

    /// Creates the root shell. With a server config it connects and streams the live shell;
    /// without one it shows the built-in demo fixture (or awaits Orbit auto-connect).
    ///
    /// `boot_theme`, `session_state`, and `running_bundle` are read in `main` before the window
    /// opens so the first frame already matches the saved theme and window bounds.
    #[expect(
        clippy::too_many_arguments,
        reason = "startup boot inputs read once in main before opening the main window"
    )]
    #[must_use]
    pub(crate) fn new_with_boot_state(
        theme_id: String,
        tokens: Tokens,
        boot_theme: crate::theme_boot::BootTheme,
        session_state: crate::session_state::SessionState,
        running_bundle: Option<crate::update_check::RunningBundle>,
        server: Option<crate::live::StartupServer>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::new_with_boot_state_and_db(
            theme_id,
            tokens,
            boot_theme,
            session_state,
            crate::session_state::SessionState::default_path(),
            running_bundle,
            server,
            threads::Threads::device_db(),
            window,
            cx,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal constructor receiving boot state and explicit test overrides"
    )]
    #[must_use]
    fn new_with_boot_state_and_db(
        theme_id: String,
        tokens: Tokens,
        boot_theme: crate::theme_boot::BootTheme,
        session_state: crate::session_state::SessionState,
        session_path: Option<std::path::PathBuf>,
        running_bundle: Option<crate::update_check::RunningBundle>,
        server: Option<crate::live::StartupServer>,
        device_db: Option<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let mut layout = LayoutState::default();
        if let Some(sidebar_open) = session_state.sidebar_open {
            layout.sidebar_open = sidebar_open;
        }
        let pending_restore_thread_id = session_state
            .selected_thread_id
            .clone()
            .filter(|id| !id.trim().is_empty());
        let pending_restore_right_panel = session_state.right_panel_state();
        let mut initial_right_panel_tabs = RightPanelTabs::default();
        if let Some(saved_panel) = &pending_restore_right_panel {
            let mut restored_panel = conn_state::ThreadPanel::default();
            crate::session_state::apply_restored_right_panel(&mut restored_panel, saved_panel);
            layout.right_panel_open = restored_panel.open;
            if let Some(active) = restored_panel.tabs.active() {
                layout.right_panel_tab = active.kind();
            } else if let Some(tab) = &saved_panel.tab {
                layout.right_panel_tab = tab.clone();
            }
            initial_right_panel_tabs = restored_panel.tabs;
        }
        let panel_windows = panel_windows::PanelWindows::new(session_path.as_ref(), cx);
        let session_saves =
            session::SessionSaves::new(session_path, &session_state, Some(window.window_handle()));
        // The widths the user dragged the panels to last time (`useResizableWidth`).
        let sidebar_state = sidebar_more::SidebarState::load();
        let (saved_sidebar_width, saved_panel_width) = sidebar_state.saved_widths();
        if let Some(width) = saved_sidebar_width {
            layout.set_sidebar_width(width);
        }
        if let Some(width) = saved_panel_width {
            layout.set_right_panel_width(width);
        }
        let server_url = server.as_ref().map(|s| s.config.http_base_url.to_string());
        let server_label = server.as_ref().and_then(|s| s.label.clone());
        let initial_orbit_server_id = server.as_ref().and_then(|s| s.orbit_server_id.clone());

        let (shell, connection, offline_demo) = match server {
            Some(startup) => {
                let (connection, events) = Self::start_connection(
                    startup.config,
                    default_device_name(),
                    startup.orbit_server_id.is_some(),
                );
                Self::pump_events(1, startup.orbit_server_id, events, cx);
                (ShellState::default(), Some(connection), false)
            }
            None => match crate::live::launch() {
                // A saved Orbit session waits for the Hub: no fixture, and no connection yet.
                crate::live::Launch::AwaitOrbit => (ShellState::default(), None, false),
                // The fixture is offline only in demo mode; otherwise Orbit may still connect.
                launch => {
                    let shell = demo_shell_state();
                    let restored_demo = pending_restore_thread_id
                        .as_deref()
                        .and_then(|id| shell.find_thread(id))
                        .or_else(|| shell.threads.first());
                    if let Some(thread) = restored_demo {
                        layout.selected_project_id = Some(thread.project_id.clone());
                        layout.selected_thread_id = Some(thread.id.clone());
                    }
                    (shell, None, launch == crate::live::Launch::Demo)
                }
            },
        };

        let chat = cx.new(|cx| {
            let mut chat =
                crate::chat::ChatView::new(tokens.clone(), connection.clone(), window, cx);
            // The startup server is the primary environment: its key scopes banner dismissals,
            // drafts' uploads and kept attachment bytes, as a later connect sets it.
            chat.set_environment_key(server_url.clone());
            // The composer learns the key with the connection.
            chat.set_connection(connection.clone(), cx);
            chat
        });
        cx.subscribe_in(
            &chat,
            window,
            |app, _chat, event: &crate::chat::ChatEvent, window, cx| match event {
                crate::chat::ChatEvent::Send {
                    text,
                    attachments,
                    dispatch,
                    held_draft: None,
                } => {
                    app.send_prompt_with_attachments(
                        text.clone(),
                        attachments.clone(),
                        *dispatch,
                        Some(window),
                        cx,
                    );
                }
                crate::chat::ChatEvent::Send {
                    text,
                    attachments,
                    dispatch,
                    held_draft: Some(held),
                } => {
                    app.send_over_approvals(
                        text.clone(),
                        attachments.clone(),
                        *dispatch,
                        held.clone(),
                        window,
                        cx,
                    );
                }
                crate::chat::ChatEvent::Resume => {
                    // `useComposerResume`: continue the interrupted run.
                    app.send_prompt("Continue where you left off.".to_owned(), cx);
                }
                crate::chat::ChatEvent::ImplementPlanInNewThread { text } => {
                    let Some(project) = app
                        .layout
                        .selected_thread_id
                        .as_deref()
                        .and_then(|id| app.shell.find_thread(id))
                        .map(|t| t.project_id.clone())
                    else {
                        return;
                    };
                    app.open_project_draft(project, Some(window), cx);
                    if let Some(draft) = app.draft.as_mut() {
                        draft.interaction_mode = "default".to_owned();
                    }
                    app.send_prompt_with_attachments(
                        text.clone(),
                        Vec::new(),
                        crate::chat::SendDispatch::Auto,
                        Some(window),
                        cx,
                    );
                }
                crate::chat::ChatEvent::Stop => app.stop_selected(cx),
                crate::chat::ChatEvent::Approval { entry_id, decision } => {
                    app.respond_approval(entry_id, decision, cx);
                }
                crate::chat::ChatEvent::ChildApproval {
                    thread_id,
                    request_id,
                    decision,
                } => {
                    app.respond_child_approval(thread_id, request_id, decision, cx);
                }
                crate::chat::ChatEvent::ReconcileUserInput {
                    environment_key,
                    thread_id,
                    entry_id,
                    request_id,
                    attempt,
                } => {
                    app.reconcile_user_input(
                        environment_key.clone(),
                        thread_id.clone(),
                        entry_id.clone(),
                        request_id.clone(),
                        *attempt,
                        cx,
                    );
                }
                crate::chat::ChatEvent::ModelSelected {
                    instance_id,
                    model,
                    options,
                } => {
                    app.select_model(instance_id, model, options.as_ref(), cx);
                }
                crate::chat::ChatEvent::OpenTurnDiff {
                    app_run_ordinal,
                    file_path,
                    ..
                } => {
                    let (turn, file) = (*app_run_ordinal, file_path.clone());
                    app.right_panel
                        .update(cx, |panel, cx| panel.open_turn_diff(turn, file, cx));
                    app.select_right_panel_tab(RightPanelTab::Diff, cx);
                }
                crate::chat::ChatEvent::OpenTask { task_id } => {
                    app.open_task_in_panel(*task_id, cx);
                }
                crate::chat::ChatEvent::SubmitBrief {
                    thread_id,
                    item,
                    start,
                } => app.submit_brief(thread_id, item, *start, cx),
                crate::chat::ChatEvent::DiscardBriefSubmission { thread_id, item } => {
                    app.discard_brief_submission(thread_id, item, cx);
                }
                crate::chat::ChatEvent::OpenBriefSource { thread_id, item } => {
                    app.open_brief_source(thread_id, item, cx);
                }
                crate::chat::ChatEvent::OpenThread {
                    thread_id,
                    environment_id,
                } => {
                    if let Some(environment) = environment_id {
                        app.open_remote_child(environment, thread_id, cx);
                    } else {
                        app.select_thread(thread_id.clone(), cx);
                    }
                }
                crate::chat::ChatEvent::ForkFromRun { run_id } => {
                    app.fork_selected_from_run(run_id, cx);
                }
                crate::chat::ChatEvent::OpenAgentSender(sender) => {
                    app.open_agent_sender(sender, cx);
                }
                crate::chat::ChatEvent::OpenThreadLink(link) => {
                    app.open_thread_link(link, cx);
                }
                crate::chat::ChatEvent::OpenDeepLink(url) => {
                    app.open_chat_deep_link(url, cx);
                }
                crate::chat::ChatEvent::OpenPullRequestLink(pr) => {
                    app.open_pull_request_link(
                        Some(&pr.host),
                        &pr.repository,
                        pr.number,
                        &pr.url,
                        window,
                        cx,
                    );
                }
                crate::chat::ChatEvent::OpenImageViewer { images, index } => {
                    app.open_image_viewer(images.clone(), *index, window, cx);
                }
                crate::chat::ChatEvent::OpenDiagram {
                    block,
                    return_focus,
                } => {
                    app.open_diagram_viewer(
                        block.clone(),
                        crate::chat::diagram_viewer::DiagramOrigin::Chat,
                        return_focus.clone(),
                        window,
                        cx,
                    );
                }
                crate::chat::ChatEvent::OpenFile(link) => app.open_chat_file(link.clone(), cx),
                crate::chat::ChatEvent::OpenInBrowser(url) => {
                    app.open_browser_tab(url.clone(), false, cx);
                }
                crate::chat::ChatEvent::MachineSelected(server_id) => {
                    app.select_draft_machine(server_id, cx);
                }
                crate::chat::ChatEvent::RuntimeModeSelected(mode) => {
                    app.set_runtime_mode(mode, cx);
                }
                crate::chat::ChatEvent::InteractionModeSelected(mode) => {
                    app.set_interaction_mode(mode, cx);
                }
                crate::chat::ChatEvent::Branch(action) => {
                    app.handle_branch_action(action.clone(), cx)
                }
                crate::chat::ChatEvent::OpenProviderSetup(instance_id) => {
                    app.open_provider_setup(instance_id, window, cx);
                }
                crate::chat::ChatEvent::StartNewThread => {
                    app.start_general_draft(Some(window), cx).detach();
                }
                crate::chat::ChatEvent::OpenConnections => {
                    app.open_settings_page(
                        Some(crate::settings::SettingsPage::Connections),
                        window,
                        cx,
                    );
                }
                crate::chat::ChatEvent::SlashCommand(command) => {
                    app.handle_slash_command(command, cx);
                }
                crate::chat::ChatEvent::CompactContext => app.compact_selected_thread(cx),
                crate::chat::ChatEvent::GoalCommand { thread_id, command } => {
                    app.send_goal_command(thread_id.clone(), command.clone(), cx);
                }
                crate::chat::ChatEvent::History { thread, action } => {
                    app.navigate_history(thread, action, cx);
                }
                crate::chat::ChatEvent::PromoteQueuedMessage { run_id } => {
                    app.promote_queued_message(run_id, cx);
                }
                crate::chat::ChatEvent::CancelQueuedMessage { run_id } => {
                    app.cancel_queued_message(run_id, cx);
                }
                crate::chat::ChatEvent::EditQueuedMessage {
                    run_id,
                    text,
                    attachments,
                } => {
                    app.edit_queued_message(run_id, text, attachments.as_deref(), cx);
                }
                crate::chat::ChatEvent::ReorderQueuedMessage {
                    run_id,
                    before_run_id,
                } => {
                    app.reorder_queued_message(run_id, before_run_id.as_deref(), cx);
                }
            },
        )
        .detach();
        if let Some(path) = crate::live::theme_file_from_env() {
            Self::watch_theme_file(path, cx);
        }
        let orbit_tasks = std::sync::Arc::new(crate::orbit_tasks::OrbitTasksRuntime::start());
        let right_panel = cx.new(|cx| {
            let mut panel = crate::panels::RightPanel::new_with_orbit_tasks(
                tokens.clone(),
                connection.clone(),
                std::sync::Arc::clone(&orbit_tasks),
                window,
                cx,
            );
            panel.set_embedded(true, cx);
            panel
        });
        let panel_addons = right_panel.read(cx).addons_arc();
        cx.subscribe_in(
            &right_panel,
            window,
            |app, _, event: &crate::panels::RightPanelEvent, window, cx| match event {
                crate::panels::RightPanelEvent::DisplayedFileChanged => cx.notify(),
                crate::panels::RightPanelEvent::Definition(location) => {
                    app.show_source_location(location, cx)
                }
                crate::panels::RightPanelEvent::OpenSource(location) => {
                    app.open_toolbar_source(location.clone(), cx);
                }
                crate::panels::RightPanelEvent::AttachSource(source) => {
                    app.chat
                        .update(cx, |chat, cx| chat.attach_source(source, window, cx));
                }
                crate::panels::RightPanelEvent::OpenImage { name, mime, bytes } => {
                    let item =
                        crate::chat::image_viewer::ViewerItem::preloaded(name, mime, bytes.clone());
                    app.open_image_viewer(vec![item], 0, window, cx);
                }
                crate::panels::RightPanelEvent::OpenDiagram {
                    block,
                    return_focus,
                } => {
                    app.open_diagram_viewer(
                        block.clone(),
                        crate::chat::diagram_viewer::DiagramOrigin::Files,
                        return_focus.clone(),
                        window,
                        cx,
                    );
                }
                crate::panels::RightPanelEvent::OpenFile(path) => {
                    app.select_right_panel_surface(PanelSurface::File(path.clone()), cx);
                }
                crate::panels::RightPanelEvent::OpenTab(tab) => {
                    app.select_right_panel_tab(tab.clone(), cx);
                }
                crate::panels::RightPanelEvent::RetryPanelRegistration => {
                    app.retry_panel_registration(cx);
                }
                crate::panels::RightPanelEvent::InsertMention(mention) => {
                    app.chat
                        .update(cx, |chat, cx| chat.insert_mention(mention, window, cx));
                }
                crate::panels::RightPanelEvent::SendPrompt(prompt) => {
                    app.send_prompt(prompt.clone(), cx);
                }
                crate::panels::RightPanelEvent::StartOrchestratorThread(prompt) => {
                    app.start_orchestrator_thread(prompt.clone(), Some(window), cx);
                }
                crate::panels::RightPanelEvent::RefreshVirtualMachines => {
                    app.refresh_devices(cx);
                }
                crate::panels::RightPanelEvent::Annotation { browser, action } => {
                    // The pin belongs to the thread that owns the tab it was made in, named now:
                    // a thread switch while it saves never moves it.
                    let owner = app.annotation_owner(*browser);
                    app.handle_annotation_action(action.clone(), owner, cx);
                }
                crate::panels::RightPanelEvent::OpenPanelBrowserTab {
                    owner,
                    url,
                    background,
                } => {
                    app.open_browser_tab_for_owner(owner.as_ref(), url.clone(), *background, cx);
                }
                crate::panels::RightPanelEvent::FocusAddonPanel { owner, addon_id } => {
                    if !addon_id.is_empty()
                        && (owner.is_none() || app.thread_panels.owner() == owner.as_ref())
                    {
                        app.select_right_panel_tab(RightPanelTab::Addon(addon_id.clone()), cx);
                    }
                }
                crate::panels::RightPanelEvent::OpenBrowserTab {
                    url,
                    background,
                    from,
                } => {
                    app.open_browser_tab_from(url.clone(), *background, *from, cx);
                }
                crate::panels::RightPanelEvent::OpenTaskAgent {
                    environment_id,
                    thread_id,
                    task_id,
                } => {
                    let (environment, thread) = (environment_id.clone(), thread_id.clone());
                    app.open_task_agent(&environment, &thread, *task_id, window, cx);
                }
                crate::panels::RightPanelEvent::CloseTaskAgent => app.close_task_agent(cx),
                crate::panels::RightPanelEvent::BrowserTitleChanged => {
                    app.note_pages(cx);
                    app.share_title_soon(cx);
                    cx.notify();
                }
                crate::panels::RightPanelEvent::OpenPullRequest {
                    owner,
                    call,
                    answer,
                } => {
                    app.answer_pull_request(
                        owner.clone(),
                        call.clone(),
                        answer.clone(),
                        window,
                        cx,
                    );
                }
                crate::panels::RightPanelEvent::OpenPullRequestsOverview => {
                    app.open_pull_requests_overview(window, cx);
                }
                // A page navigates rarely; the save writes only when the layout changed.
                crate::panels::RightPanelEvent::BrowserAddressChanged => {
                    app.save_thread_panels(cx);
                }
                crate::panels::RightPanelEvent::BrowserNavChanged => {
                    app.preview_host.report_status();
                }
            },
        )
        .detach();

        let window_activation_sub = cx.observe_window_activation(window, |app, window, cx| {
            if window.is_window_active() {
                if let Some(away_since) = app.last_deactivated_at.take()
                    && away_since.elapsed() >= std::time::Duration::from_secs(15)
                {
                    app.probe_all_connections();
                }
            } else {
                app.last_deactivated_at = Some(std::time::Instant::now());
                // What had the keyboard as the user left, for a quit from elsewhere.
                app.capture_live_focus(window, cx);
            }
        });
        let window_bounds_sub = cx.observe_window_bounds(window, |app, window, cx| {
            app.record_window_bounds(window, cx);
        });
        let sidebar_search_input = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx).placeholder("Search")
        });
        let sidebar_search_sub = cx.subscribe(
            &sidebar_search_input,
            |app, _, event: &gpui_kit::component::input::InputEvent, cx| {
                if matches!(event, gpui_kit::component::input::InputEvent::Change) {
                    // A new query starts at the top (`onSearchQueryChange`).
                    app.sidebar_search_highlight = None;
                    app.sidebar_search_changed(cx);
                    cx.notify();
                }
            },
        );
        let rename_input = cx.new(|cx| {
            gpui_kit::component::input::InputState::new(window, cx).placeholder("Thread title")
        });
        let rename_sub = cx.subscribe(
            &rename_input,
            |app, _, event: &gpui_kit::component::input::InputEvent, cx| match event {
                gpui_kit::component::input::InputEvent::PressEnter { .. } => {
                    app.commit_thread_rename(cx);
                }
                gpui_kit::component::input::InputEvent::Blur => {
                    app.commit_thread_rename(cx);
                }
                _ => {}
            },
        );

        let orbit = crate::orbit_sync::OrbitSyncState {
            active_server_id: initial_orbit_server_id,
            ..Default::default()
        };
        let this = cx.entity().downgrade();
        let main_window = window.window_handle();
        let keystroke_interceptor = cx.intercept_keystrokes(move |event, window, cx| {
            // Before anything takes the key: a page, an editor or a binding, in any window.
            conn_ui::activity::note_user_input();
            // Another window's keys are not for the thread that shows here.
            if window.window_handle() != main_window {
                return;
            }
            let _ = this.update(cx, |app, cx| app.intercept_keystroke(event, window, cx));
        });
        let threads = threads::Threads::new(device_db.clone());
        let (preview_ui_tx, preview_ui_rx) = tokio::sync::mpsc::unbounded_channel();
        let regions = regions::ShellRegions::new(window, cx);
        let owner = cx.entity();
        chat.update(cx, |chat, cx| {
            chat.set_goal_turning(regions.goal_glyph.clone());
            chat.bind_badges(&owner, regions.chat_badges.clone(), cx);
        });
        let mut app = Self {
            tokens,
            geometry: ShellGeometry::default(),
            shell,
            pending_shell: None,
            layout,
            active_workspace: rail_workspaces::saved_active_workspace(&orbit.workspaces),
            sidebar: sidebar_state,
            focus_handle: cx.focus_handle(),
            theme_id,
            connection,
            status: None,
            connection_watch: offline::ConnectionWatch::default(),
            sends: send_pending::PendingSends::with_path(device_db),
            threads,
            chat,
            right_panel,
            ended_threads: HashSet::new(),
            draft: None,
            scratch_workspace_root: None,
            scratch_project_id: None,
            drafts: DraftBook::default(),
            scratch_waiters: Vec::new(),
            machine_problem: None,
            discards: conn_state::DiscardUndo::default(),
            sidebar_search_highlight: None,
            jump_hints: false,
            jump_hint_generation: 0,
            thread_selection: conn_state::ThreadSelection::default(),
            reveal_open_row: false,
            discard_failure: None,
            discard_failure_generation: 0,
            undo_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            seam_focus: std::array::from_fn(|_| cx.focus_handle().tab_index(0).tab_stop(true)),
            sidebar_tree: SidebarTree::new(),
            thread_menu_focus: cx.focus_handle(),
            thread_menu_focus_pending: false,
            thread_menu_return_focus: None,
            thread_menu_returning: false,
            _keystroke_interceptor: keystroke_interceptor,
            _window_activation_sub: window_activation_sub,
            _window_bounds_sub: window_bounds_sub,
            last_deactivated_at: None,
            session_saves,
            host_quit_mode: crate::runtime_warmup::HostQuitMode::Shutdown,
            preview_detached_for_handover: false,
            pending_restore_thread_id,
            pending_restore_right_panel,
            user_selected_thread: false,
            running_bundle,
            available_update: None,
            _update_check_task: None,
            handover: handover_flow::HandoverSlot::default(),
            reload_prefs: {
                // Launch counts as activity: the idle clock starts now, not "never".
                conn_ui::activity::note_user_input();
                crate::reload_prefs::ReloadPrefs::load()
            },
            _auto_reload_task: None,
            last_auto_reload_blocker: None,
            keystroke_consumed: false,
            drafts_path: crate::drafts::drafts_file_path(),
            saved_drafts_json: None,
            responding_approvals: HashSet::new(),
            question_recovery: question_recovery::QuestionRecovery::default(),
            // Restored from `session_state.json` when saved; empty opens the surface launcher.
            right_panel_tabs: initial_right_panel_tabs,
            panel_addons,
            panel_route_overrides: HashMap::new(),
            orbit_project_instances: HashMap::new(),
            panel_route_menu_open: false,
            thread_panels: ThreadPanels::default(),
            pending_recovered_panel_owners: std::collections::BTreeSet::new(),
            panel_saves: thread_panels::PanelSaves::new(thread_panels::thread_panels_file_path()),
            panel_windows,
            tab_sync: tab_sync::TabSync::default(),
            preview_host: crate::preview_host::PreviewHost::new(
                crate::live::RT.handle().clone(),
                default_device_name(),
                preview_ui_tx,
            ),
            preview_window: Some(window.window_handle()),
            #[cfg(test)]
            preview_test_envs: None,
            browser_unusable: false,
            primary_environment: None,
            primary_confirmed: false,
            offline_demo,
            orbit_tasks,
            task_previews: preview::TaskPreviews::default(),
            brief_submissions: brief_submit::BriefSubmissions::default(),
            panel_routes: panel_route::HostedPanelRoutes::default(),
            right_panel_add_menu_open: false,
            right_panel_add_menu_place: crate::panels::tab_menu::MenuPlace::default(),
            right_panel_maximized: false,
            terminal_drawer_open: false,
            terminal_drawer_height: TERMINAL_DRAWER_DEFAULT_PX,
            seam_drag: None,
            command_palette: None,
            settings_modal: None,
            server_config: std::sync::Arc::default(),
            overlay_subscriptions: Vec::new(),
            focus_before_overlay: None,
            sidebar_search_input,
            _sidebar_search_sub: sidebar_search_sub,
            renaming_thread_id: None,
            rename_input,
            _rename_sub: rename_sub,
            rename_in_header: false,
            thread_menu: None,
            image_viewer: None,
            image_viewer_subscription: None,
            diagram_viewer: None,
            diagram_viewer_subscription: None,
            thread_menu_copy_close_gen: 0,
            header_menu_generation: 0,
            thread_details: ThreadDetailsState::default(),
            _sidebar_clock: None,
            regions,
            sidebar_jump_hints_shown: false,
            sidebar_filter_menu_open: false,
            project_icon_editor: None,
            project_icon_writes: 0,
            reduce_transparency: boot_theme.reduce_transparency,
            boot_theme,
            theme_changes: 0,
            persist_composer_context_strip: false,
            server_url,
            server_label,
            connection_gen: 1,
            orbit,
            pending_open_thread: None,
            task_agent: None,
            sender_open_generation: 0,
            linked: linked::LinkedEnvironments::load(),
            child_approvals: child_approvals::ChildApprovals::default(),
            speculative: hover_prefetch::SpeculativeThreads::default(),
            _control_server: None,
            _activation_task: None,
            thread_hover: ThreadHoverState::default(),
            panel_registration_retries: 0,
            perf_open: None,
            perf_open_pending_chat: false,
            perf_shell_pending: true,
            annotation_subscription: None,
            annotation_moves: annotations::AnnotationMoves::default(),
            files_subscription: None,
            annotations: Vec::new(),
        };
        // Before the first `sync_chat`, so the restored thread opens where the reader left it.
        app.seed_reading_positions(&session_state.reading_positions);
        if let (Some(env), Some(connection)) = (app.server_url.clone(), app.connection.clone()) {
            app.start_engine(&env, connection, cx);
        }
        let _ = app.restore_saved_drafts(cx);
        app.restore_thread_panels(cx);
        let preview_handles = app.preview_host.handles();
        app.right_panel.update(cx, |panel, cx| {
            panel.set_preview_handles(preview_handles, cx)
        });
        Self::pump_preview_requests(preview_ui_rx, cx);
        let weak = cx.weak_entity();
        let window_handle = window.window_handle();
        crate::runtime_warmup::on_settled(move |cx| {
            let _ = window_handle.update(cx, |_, window, cx| {
                let _ = weak.update(cx, |app, cx| {
                    app.browser_runtime_settled(cx);
                    // An update poll may have deferred its guest while Chromium was starting.
                    if app.available_update.is_some() {
                        app.reconcile_prewarm(window, cx);
                    }
                });
            });
        });
        // A recovery pass that found the panel service an earlier Conn left: mount the
        // panels its sessions belong to, open and parked, so they reattach before their grace
        // ends.
        let weak = cx.weak_entity();
        let window_handle = window.window_handle();
        conn_panel_browser::panel_session::PanelSessions::on_recovered(cx, move |owners, cx| {
            let owners = owners.clone();
            let weak = weak.clone();
            let _ = window_handle.update(cx, move |_, window, cx| {
                let _ = weak.update(cx, |app, cx| {
                    app.mount_recovered_panels(&owners, window, cx)
                });
            });
        });
        cx.on_app_quit(|app, cx| {
            app.cancel_handover_on_quit();
            app.retire_prewarm_on_quit();
            let mode = app.host_quit_mode;
            app.leave_preview_tabs_on_quit(mode);
            crate::panels::annotator_surfaces::shutdown();
            // After the pages. An explicit quit cancels a start under way (its child reaped) and
            // asks a running host to exit, so no host outlives Conn; an update restart or a
            // completed handover detaches instead, so the next Conn reattaches to it.
            app.host_quit_mode.apply();
            app.quit_saves(cx)
        })
        .detach();
        app.sync_chat(cx);
        app.start_sidebar_clock(cx);
        app.start_update_check_poll(window, cx);
        // The catalogue depends on the cached profile, or its absence.
        app.reload_panel_addons(cx);
        app.restore_panel_windows(cx);
        if crate::orbit_sync::orbit_sync_enabled_by_env() {
            // The realtime follower starts bound to the profile this device was bound to last
            // time, so the launch read's bind changes nothing and opens no second connection.
            app.orbit_tasks
                .set_orbit_profile_id(app.orbit.snapshot.profile_id);
            app.sync_orbit_profile(
                crate::orbit_sync::allow_startup_theme_adopt(),
                crate::orbit_sync::ProfileTrigger::Startup,
                cx,
            );
            if let Some(rx) = app.orbit_tasks.subscribe_orbit_events() {
                Self::pump_orbit_realtime(rx, cx);
            }
            if let Some(rx) = app.orbit_tasks.subscribe_task_invalidations() {
                Self::pump_panel_route_invalidations(rx, cx);
            }
            Self::pump_orbit_access(&app.orbit_tasks, cx);
            Self::start_orbit_profile_channel_renewal(cx);
            Self::start_project_sync_refresh(cx);
        }
        app
    }

    /// Replaces the shell snapshot (projects and threads).
    #[cfg_attr(
        not(any(test, feature = "badge-bench")),
        expect(
            dead_code,
            reason = "programmatic state hook for conn-client snapshots and future automation"
        )
    )]
    pub(crate) fn set_shell(&mut self, shell: ShellState, cx: &mut Context<'_, Self>) {
        self.shell = shell;
        self.reapply_hub_filings();
        cx.notify();
    }

    /// Stages local file paths into the active thread composer (used by automation and tests).
    #[cfg(any(test, feature = "automation"))]
    pub(crate) fn attach_paths_to_composer(
        &mut self,
        paths: Vec<std::path::PathBuf>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.chat
            .update(cx, |chat, cx| chat.attach_paths(paths, window, cx));
    }

    /// Runs a bounded liveness probe across the primary connection and all linked environments
    /// without tearing down healthy sockets.
    pub(super) fn probe_all_connections(&self) {
        if let Some(conn) = &self.connection {
            conn.probe(false);
        }
        for conn in self.linked_connections() {
            conn.probe(false);
        }
    }

    /// Updates open thread details each second and relative ages each minute.
    fn start_sidebar_clock(&mut self, cx: &mut Context<'_, Self>) {
        let task = cx.spawn(async move |this, cx| {
            let mut last_minute = 0_i64;
            let mut last_wall_secs = crate::sidebar::thread_list::current_unix_secs();
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                let alive = this.update(cx, |app, cx| {
                    let now = crate::sidebar::thread_list::current_unix_secs();
                    // A wall-clock jump >= 10 s across a 1 s timer tick indicates system sleep
                    // or suspension: probe live connections so dead sockets recover in ~1.5 s
                    // instead of stalling for 10-15 s.
                    if now.saturating_sub(last_wall_secs) >= 10 {
                        app.probe_all_connections();
                    }
                    last_wall_secs = now;
                    if app.drafts_path.is_some() {
                        // The open draft's text changes without telling the app.
                        app.settle_drafts(cx);
                    }
                    let minute = now / 60;
                    let new_minute = minute != last_minute;
                    if app.thread_details.open || new_minute {
                        last_minute = minute;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        self._sidebar_clock = Some(task);
    }

    /// Current layout state.
    #[cfg_attr(
        all(not(feature = "automation"), not(test)),
        expect(dead_code, reason = "read by the automation hook and UI tests")
    )]
    #[must_use]
    pub(crate) fn layout(&self) -> &LayoutState {
        &self.layout
    }

    /// Current shell state.
    #[cfg_attr(
        not(any(feature = "automation", test)),
        expect(dead_code, reason = "read by the automation hook")
    )]
    #[must_use]
    pub(crate) fn shell(&self) -> &ShellState {
        &self.shell
    }

    /// Active theme tokens.
    #[cfg_attr(
        not(feature = "automation"),
        expect(dead_code, reason = "read by the automation hook")
    )]
    #[must_use]
    pub(crate) fn tokens(&self) -> &Tokens {
        &self.tokens
    }
}

/// Hooks the chat view, Settings, and the command palette call (wired in the next phases).
#[cfg_attr(
    not(feature = "automation"),
    expect(dead_code, reason = "called by views wired in later phases")
)]
impl ConnMacApp {
    /// The selected thread for its details: the shell row, else the open thread's record.
    pub(crate) fn selected_thread_record(&self) -> Option<ThreadRecord<'_>> {
        let id = self.layout.selected_thread_id.as_deref()?;
        ThreadRecord::resolve(&self.shell, self.thread(id), id)
    }

    /// The selected thread's timeline, when subscribed.
    pub(crate) fn selected_timeline(&self) -> Option<&ThreadState> {
        self.layout
            .selected_thread_id
            .as_deref()
            .and_then(|id| self.thread(id))
    }

    pub(crate) fn connection(&self) -> Option<&Connection> {
        self.connection.as_ref()
    }

    pub(crate) fn theme_id(&self) -> &str {
        &self.theme_id
    }

    pub(crate) fn connection_status(&self) -> Option<&ConnectionStatus> {
        self.status.as_ref()
    }

    #[expect(
        dead_code,
        reason = "exposed for GPUI diagnostics and transport verification"
    )]
    pub(crate) fn active_transport(&self) -> Option<conn_proto::TransportKind> {
        self.connection.as_ref().map(Connection::active_transport)
    }
}

/// Where a theme switch came from: it decides whether it is saved and pushed to Orbit.
#[derive(Clone, Copy, Debug)]
enum ThemeSource {
    /// Picked in Settings or the command palette: saved locally and pushed to Orbit.
    User,
    /// Adopted from the Orbit profile: saved locally, not pushed back.
    Synced { follow_system: bool },
    /// An automation capture: neither saved nor pushed.
    #[cfg_attr(
        not(feature = "automation"),
        expect(dead_code, reason = "only automation captures switch themes this way")
    )]
    Automation,
}

impl Focusable for ConnMacApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Renders of the root view, for `CONN_GPUI_FRAME_LOG=1` (frames actually drawn).
static RENDERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Logs root renders per second to stderr when `CONN_GPUI_FRAME_LOG` is set.
pub(crate) fn start_frame_log(cx: &mut App) {
    if std::env::var_os("CONN_GPUI_FRAME_LOG").is_none() {
        return;
    }
    cx.spawn(async move |cx| {
        let mut last = 0;
        loop {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(1))
                .await;
            let now = RENDERS.load(std::sync::atomic::Ordering::Relaxed);
            if now != last {
                eprintln!("frames: {} renders in the last second", now - last);
                last = now;
            }
        }
    })
    .detach();
}

/// The right-panel tab an agent's `panel_open` request shows.
fn agent_panel_tab(
    panel: conn_contract::AgentPanelKind,
    addon_id: Option<&str>,
    addons: &[crate::panels::addons::PanelAddon],
) -> RightPanelTab {
    use conn_contract::AgentPanelKind;
    match panel {
        AgentPanelKind::Browser => RightPanelTab::Browser,
        AgentPanelKind::Database => RightPanelTab::Database,
        AgentPanelKind::Mcp => RightPanelTab::Addon(crate::panels::addons::MCP_ADDON_ID.to_owned()),
        AgentPanelKind::Diff => RightPanelTab::Diff,
        AgentPanelKind::Files => RightPanelTab::Files,
        AgentPanelKind::Terminal => RightPanelTab::Terminal,
        AgentPanelKind::Devices => RightPanelTab::Device,
        AgentPanelKind::Addon => match addon_id {
            Some(id) if !id.is_empty() => {
                let resolved = crate::panels::addons::resolve_addon_id(id, addons);
                if [
                    conn_state::RETIRED_TASKS_ADDON_ID,
                    conn_state::RETIRED_PULL_REQUEST_ADDON_ID,
                ]
                .contains(&resolved)
                {
                    // Tasks and pull requests moved into Mission Control.
                    RightPanelTab::Addon(crate::panels::addons::MISSION_CONTROL_ADDON_ID.to_owned())
                } else {
                    RightPanelTab::Addon(resolved.to_owned())
                }
            }
            _ => RightPanelTab::Files,
        },
    }
}

fn default_device_name() -> String {
    std::env::var("USER").unwrap_or_else(|_| "Mac".to_owned())
}

/// Short label of a thread stream item for `CONN_GPUI_PERF_LOG` lines.
fn thread_stream_item_kind(item: &conn_state::ThreadStreamItem) -> &'static str {
    match item {
        conn_state::ThreadStreamItem::Snapshot(_) => "snapshot",
        conn_state::ThreadStreamItem::Synchronized(_) => "synchronized",
        conn_state::ThreadStreamItem::LivePreview(_) => "livePreview",
        conn_state::ThreadStreamItem::Event(_) | conn_state::ThreadStreamItem::Event2(_) => "event",
    }
}
