//! Right-panel surfaces for `conn-app`: Conn tab header, Files explorer + source preview,
//! Diff viewer, local PTY Terminal, and Browser surface.

pub(crate) use self::declarative_browser::is_enabled as declarative_browser_enabled;
#[cfg(test)]
pub(crate) use self::declarative_browser::set_test_enabled as set_test_declarative_browser_enabled;
pub(crate) use conn_annotations as annotations;
pub(crate) use conn_panel_browser::{
    addons, annotator_surfaces, browser, declarative_browser, web_bridge, web_host_bridge,
    web_panel,
};
#[cfg(feature = "panel-database")]
use conn_panel_database as database;
use conn_panel_device as device;
use conn_panel_diff as diff;
pub(crate) use conn_ui::chrome;
use conn_ui::color;
#[cfg(test)]
pub(crate) mod shots {
    use conn_theme::Tokens;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Context, Entity, HeadlessAppContext, Point,
        Render, Window, WindowBounds, WindowOptions, px, size,
    };

    pub(crate) fn tokens_for(theme: &str) -> Tokens {
        Tokens::derive(&conn_theme::theme_by_id(theme).expect("a built-in theme"))
    }

    /// A headless app that draws into a texture: no window on screen, no focus taken.
    #[cfg(target_os = "macos")]
    pub(crate) fn context() -> HeadlessAppContext {
        HeadlessAppContext::with_platform(
            // `current_platform(true)` needs the main thread, which libtest does not give a test.
            std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
            std::sync::Arc::new(crate::superhero::AppAssets),
            gpui_kit::platform::current_headless_renderer,
        )
    }

    /// Opens a hidden window `width` by `height` showing the view `build` makes.
    pub(crate) fn open<V: Render + 'static>(
        ctx: &mut HeadlessAppContext,
        tokens: &Tokens,
        (width, height): (f32, f32),
        build: impl FnOnce(&mut Window, &mut Context<'_, V>) -> V + 'static,
    ) -> (AnyWindowHandle, Entity<V>) {
        ctx.update(|cx| {
            gpui_kit::init(cx);
            crate::fonts::register(cx);
            crate::theme::apply_kit_theme(tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(width), px(height)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| build(window, cx)),
            )
            .expect("a window")
        })
    }
}
use conn_panel_files as files;
pub(crate) use conn_panel_files::file_path;
#[cfg(test)]
mod file_icon_shots;
mod handover_pages;
pub(crate) use self::handover_pages::observer_image;
pub(crate) mod header;
#[cfg(feature = "panel-web-toolbar")]
use conn_panel_web_toolbar as web_toolbar;
mod pull_request_review;
pub(crate) mod task_agent;
pub(crate) use conn_panel_terminal as terminal;
pub(crate) use conn_panel_terminal::target as terminal_target;
#[cfg(feature = "panel-mcp")]
pub(crate) use web_bridge::McpEditorScope;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use conn_client::Connection;
use conn_state::thread_tabs::{Destination, TabId};
use conn_state::{AnnotationRecord, BrowserTabId, PanelSurface, RightPanelTab, RightPanelTabs};
use conn_theme::Tokens;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div, px,
};

use self::browser::{BrowserPanel, BrowserTabEvent, Navigation};
use self::color::to_hsla;
#[cfg(feature = "panel-database")]
use self::database::DatabasePanel;
#[cfg(all(test, feature = "panel-database"))]
pub(crate) use self::database::NO_LINKED_CONNECTION;
#[cfg(all(test, feature = "panel-database"))]
pub(crate) use self::database::TOO_MANY_PENDING_QUERIES;
use self::device::DevicePanel;
use self::diff::DiffPanel;
use self::files::FilesPanel;
use self::header::{PanelHeaderCallbacks, PanelHeaderProps, TabBarScroll, render_panel_header};
use self::task_agent::TaskAgentCrumbs;
pub(crate) use self::task_agent::{TaskAgentPresentation, TaskAgentPresentationPhase};
use self::terminal::TerminalPanel;
#[cfg(feature = "panel-web-toolbar")]
use self::web_toolbar::WebToolbarEvent;
use crate::a11y::ConnA11yExt as _;
use conn_panel_browser::page_use::PageNote;

/// Whether a right-panel surface is compiled into this build.
#[must_use]
pub(crate) const fn is_tab_enabled(tab: &RightPanelTab) -> bool {
    #[cfg(not(feature = "panel-database"))]
    if matches!(tab, RightPanelTab::Database) {
        return false;
    }
    let _ = tab;
    true
}

/// The API add-on that stands in for the native API surface (menu row, `R` shortcut and
/// agents' `api` id).
#[must_use]
pub(crate) fn api_client_addon(addons: &[addons::PanelAddon]) -> Option<&addons::PanelAddon> {
    offered_addon(addons, addons::API_CLIENT_ADDON_ID)
}

/// Add-on `id` unless the profile hides it.
fn offered_addon<'a>(addons: &'a [addons::PanelAddon], id: &str) -> Option<&'a addons::PanelAddon> {
    addons
        .iter()
        .find(|addon| addon.manifest.id == id && !addon.is_hidden())
}

/// The web panel a native surface shows: Pull request and the Pull requests inbox show
/// `pull-request-addon`, and an add-on tab shows its own add-on.
#[must_use]
pub(crate) fn surface_addon_id(tab: &RightPanelTab) -> Option<&str> {
    Some(match tab {
        RightPanelTab::PullRequests => addons::PULL_REQUEST_ADDON_ID,
        RightPanelTab::Addon(id) => id.as_str(),
        _ => return None,
    })
}

/// Whether `tabs` holds a tab that shows web panel `id`.
fn addon_tab_open(tabs: &RightPanelTabs, id: &str) -> bool {
    tabs.tabs().iter().any(
        |surface| matches!(surface, PanelSurface::Kind(tab) if surface_addon_id(tab) == Some(id)),
    )
}

/// True when the profile hides the web panel `tab` shows: the tab leaves the menu, its shortcut
/// and the offered tabs.
#[must_use]
pub(crate) fn tab_hidden_by_profile(tab: &RightPanelTab, addons: &[addons::PanelAddon]) -> bool {
    surface_addon_id(tab).is_some_and(|id| {
        addons
            .iter()
            .any(|addon| addon.manifest.id == id && addon.is_hidden())
    })
}

/// The MCP add-on that stands in for the retired native MCP panel (menu row and `I` shortcut).
#[must_use]
pub(crate) fn mcp_client_addon(addons: &[addons::PanelAddon]) -> Option<&addons::PanelAddon> {
    offered_addon(addons, addons::MCP_ADDON_ID)
}

/// The Linked items add-on that stands in for the retired native Linked items panel (menu row and `L` shortcut).
#[must_use]
pub(crate) fn linked_items_addon(addons: &[addons::PanelAddon]) -> Option<&addons::PanelAddon> {
    offered_addon(addons, addons::LINKED_ITEMS_ADDON_ID)
}

/// What an Orbit task's place says when the profile has no Mission Control add-on.
pub(crate) const MISSION_CONTROL_MISSING: &str =
    "Mission Control is not installed. Add the Orbit panel to your profile to open tasks.";

/// The Mission Control add-on (`orbit`) that holds Orbit tasks (menu row and `K` shortcut).
#[must_use]
pub(crate) fn mission_control_addon(addons: &[addons::PanelAddon]) -> Option<&addons::PanelAddon> {
    offered_addon(addons, addons::MISSION_CONTROL_ADDON_ID)
}

/// Whether `tool`'s input schema lets string property `property` take `value`: an `enum` there
/// must list it, and a schema that closes its properties (`additionalProperties: false`) must
/// declare it. A schema that says nothing about the property accepts it.
fn tool_accepts(tool: &addons::PanelAddonTool, property: &str, value: &str) -> bool {
    let schema = &tool.input_schema;
    match schema.get("properties").and_then(|p| p.get(property)) {
        Some(declared) => declared
            .get("enum")
            .and_then(serde_json::Value::as_array)
            .is_none_or(|allowed| allowed.iter().any(|v| v.as_str() == Some(value))),
        None => schema.get("additionalProperties") != Some(&serde_json::Value::Bool(false)),
    }
}

/// The WebMCP call that shows Orbit task `task_id` in Mission Control, chosen from the tools its
/// page offers, each only when its input schema admits the call: `orbit_inspect` with
/// `kind: "task"`, else a Tasks-style `open_task`, else `orbit_navigate` to its `tasks` tab.
/// An older Mission Control whose `orbit_inspect` kinds or `orbit_navigate` tabs do not list
/// tasks gets none of those calls. `None` (the page has not said what it offers) gets
/// `orbit_inspect`.
#[must_use]
pub(crate) fn mission_control_task_call(
    tools: Option<&[addons::PanelAddonTool]>,
    task_id: i64,
) -> Option<(&'static str, serde_json::Value)> {
    let Some(tools) = tools else {
        return Some((
            "orbit_inspect",
            serde_json::json!({ "kind": "task", "id": task_id }),
        ));
    };
    let find = |name: &str| tools.iter().find(|tool| tool.name == name);
    if let Some(tool) = find("orbit_inspect").filter(|tool| tool_accepts(tool, "kind", "task")) {
        let takes_task_id = tool.input_schema.pointer("/properties/taskId").is_some();
        let args = if takes_task_id {
            serde_json::json!({ "kind": "task", "taskId": task_id })
        } else {
            serde_json::json!({ "kind": "task", "id": task_id })
        };
        return Some(("orbit_inspect", args));
    }
    if find("open_task").is_some() {
        return Some(("open_task", serde_json::json!({ "taskId": task_id })));
    }
    find("orbit_navigate")
        .filter(|tool| tool_accepts(tool, "tab", "tasks"))
        .map(|_| ("orbit_navigate", serde_json::json!({ "tab": "tasks" })))
}

/// Draws a Files Markdown preview with the chat's renderer. Its Mermaid blocks draw inline with
/// the chat's card and mount ([`crate::chat::diagram`]), each holding a page only near the
/// preview's view.
fn files_markdown(preview: files::MarkdownPreview<'_>) -> gpui_kit::AnyElement {
    let panel = preview.panel;
    let (toggle_panel, message_panel, open_panel) = (panel.clone(), panel.clone(), panel.clone());
    let host = crate::chat::diagram::DiagramHost {
        scope: format!("files-diagram-{}", preview.diagrams.generation()),
        tokens: preview.tokens.clone(),
        scroll: Some(preview.scroll.clone()),
        on_toggle_source: Rc::new(move |key, cx| {
            let _ = toggle_panel.update(cx, |files, cx| files.toggle_diagram_source(key, cx));
        }),
        on_page_message: Rc::new(move |key, message, cx| {
            let _ = message_panel.update(cx, |files, cx| {
                files.diagram_page_message(key, message, cx);
            });
        }),
        on_open: Rc::new(move |block, focus, cx| {
            let _ = open_panel.update(cx, |files, cx| {
                files.open_diagram(block.key, block.block_id, block.source, focus, cx);
            });
        }),
        on_moved: Rc::new(move |cx| {
            let _ = panel.update(cx, |_, cx| cx.notify());
        }),
    };
    crate::chat::markdown::render_markdown(
        preview.id,
        preview.source,
        preview.tokens,
        &crate::chat::markdown::MarkdownOptions {
            diagrams: Some(crate::chat::diagram::options(preview.diagrams, host)),
            ..crate::chat::markdown::MarkdownOptions::files_preview()
        },
    )
}

/// What the right panel asks of the shell.
#[derive(Clone, Debug)]
pub(crate) enum RightPanelEvent {
    DisplayedFileChanged,
    RefreshVirtualMachines,
    /// The Files tree asked to open a file as its own tab.
    OpenFile(String),
    /// An Orbit document's picture should open in the image viewer.
    OpenImage {
        name: String,
        mime: String,
        bytes: Arc<[u8]>,
    },
    /// A drawn Mermaid block of the Files Markdown preview should open in the diagram viewer.
    /// `return_focus` gets the keyboard back when the viewer closes.
    OpenDiagram {
        block: crate::chat::markdown::DiagramBlock,
        return_focus: Option<gpui_kit::FocusHandle>,
    },
    Definition(conn_contract::source::SourceLocation),
    /// A debug-bar source link asked for a file in Conn's Files panel.
    OpenSource(conn_contract::source::SourceLocation),
    AttachSource(conn_contract::source::SourceSelection),
    /// A surface asked to show another surface (e.g. Linked items opening a pull request).
    OpenTab(RightPanelTab),
    /// The Files panel asked to add a file mention to the composer's draft.
    InsertMention(String),
    /// A surface asked to send an agent prompt to the active thread (e.g. PR agent actions).
    SendPrompt(String),
    /// A panel asked for a new General thread on the orchestrator Node, `prompt` its first
    /// message (`startOrchestratorThread`).
    StartOrchestratorThread(String),
    /// Browser, Device or Files panel emitted a project annotation action. `browser` is the
    /// browser tab it came from (`None`: the Device panel, a drawn Mermaid chart in Files, or the
    /// declarative browser), so the shell can name the thread that owns that tab.
    Annotation {
        browser: Option<BrowserTabId>,
        action: annotations::AnnotationAction,
    },
    /// A surface or a page asked to show `url` in a new browser tab (`openUrlInPreview`).
    OpenPanelBrowserTab {
        owner: Option<conn_state::PanelOwner>,
        url: String,
        background: bool,
    },
    /// A WebMCP tool called `client.requestUserInteraction(...)` asking Conn to surface its tab.
    FocusAddonPanel {
        owner: Option<conn_state::PanelOwner>,
        addon_id: String,
    },
    OpenBrowserTab {
        url: String,
        background: bool,
        /// The browser tab whose page asked, so the new tab joins that tab's thread.
        from: Option<BrowserTabId>,
    },
    /// A panel page opened a task agent's conversation as its own page: the shell holds that
    /// thread open (connecting its machine when needed) and hands back the chat it draws in.
    OpenTaskAgent {
        environment_id: String,
        thread_id: String,
        /// The task the agent row belongs to, as the panel named it. The shell asks Hub about
        /// the link with it before anything is read, woken or contacted.
        task_id: Option<i64>,
    },
    /// The panel's task agent page closed.
    CloseTaskAgent,
    /// A panel's place waits for, or lacks, its profile registration and the user pressed Retry:
    /// the shell reads the Orbit profile again.
    RetryPanelRegistration,
    /// A browser tab's title changed, so the tab strip shows it.
    BrowserTitleChanged,
    /// A browser tab committed a new address, so its thread's saved layout follows.
    BrowserAddressChanged,
    /// What agents read of a browser tab's page changed: the preview host reports it.
    BrowserNavChanged,
    /// The Pull requests tab of thread `owner` went to this pull request, or to its inbox.
    /// The Pull requests page of thread `owner` may let its tab go now.
    PullRequestMayClose {
        owner: conn_state::PanelOwner,
    },
    PullRequestShown {
        owner: conn_state::PanelOwner,
        shown: Option<Destination>,
    },
}

impl gpui_kit::EventEmitter<RightPanelEvent> for RightPanel {}

/// The pull request `args` name, as the Pull requests page's tools take and answer it: the host is
/// its own field or its address's.
pub(crate) fn pull_request_of(args: &serde_json::Value) -> Option<Destination> {
    let text = |name: &str| args.get(name).and_then(serde_json::Value::as_str);
    let host = text("host").map(str::to_owned).or_else(|| {
        let url = url::Url::parse(text("url")?).ok()?;
        let host = url.host_str()?;
        Some(
            url.port()
                .map_or_else(|| host.to_owned(), |port| format!("{host}:{port}")),
        )
    })?;
    let number = args.get("number")?.as_u64()?;
    Destination::pull_request(&host, text("repository")?, number)
}

/// The desktop tab of add-on `id`'s page in thread `owner`. Each profile's page has its own, so an
/// agent that drives one never finds itself on another profile's ([`page_owner_key`]).
pub(crate) fn page_tab_id(
    owner: &conn_state::PanelOwner,
    scope: Option<i64>,
    id: &str,
) -> BrowserTabId {
    let Some(profile) = scope else {
        return crate::preview_host::panel_tab_id(owner, id);
    };
    let thread = format!("{}{PROFILE_MARK}{profile}", owner.thread);
    let owner = conn_state::PanelOwner::new(owner.environment.clone(), thread);
    crate::preview_host::panel_tab_id(&owner, id)
}

/// Separates a page's thread from its profile in [`page_owner_key`]. No id holds it.
const PROFILE_MARK: char = '\u{1e}';

/// What a page of thread `owner` is known by. The panel service hands a page back to whoever asks
/// for its key, so each profile has its own keys. The first profile a Mac bound has no `scope`: the
/// pages from before it was bound are its pages.
pub(crate) fn page_owner_key(owner: &conn_state::PanelOwner, scope: Option<i64>) -> String {
    profile_key(format!("{}:{}", owner.environment, owner.thread), scope)
}

/// What the panel service knows the Pull requests page of thread `owner` by.
pub(crate) fn pull_request_page_key(owner: &conn_state::PanelOwner, scope: Option<i64>) -> String {
    let id = addons::PULL_REQUEST_ADDON_ID;
    format!("{}\u{1f}{id}", page_owner_key(owner, scope))
}

/// `key` as the pages of the profile `scope` have it.
fn profile_key(key: String, scope: Option<i64>) -> String {
    match scope {
        Some(profile) => format!("{key}{PROFILE_MARK}{profile}"),
        None => key,
    }
}

/// The thread and scope of the page [`page_owner_key`] knows by `key`.
pub(crate) fn owner_of_page_key(key: &str) -> Option<(conn_state::PanelOwner, Option<i64>)> {
    let (owner, scope) = match key.split_once(PROFILE_MARK) {
        Some((owner, profile)) => (owner, Some(profile.parse().ok()?)),
        None => (key, None),
    };
    let (environment, thread) = owner.split_once(':')?;
    Some((conn_state::PanelOwner::new(environment, thread), scope))
}

/// Where the tab of a surface still has to go. The Pull requests tab goes to its inbox for `None`.
type Waiting = (conn_state::PanelOwner, PanelSurface, Option<Destination>);

/// The call that has the Pull requests page go where its tab is, or let it close, unless it holds text
/// that is not sent. It answers `{"followed": bool}`. A page that does not know it stays as it is.
const FOLLOW_TAB: &str = "follow_tab";

/// A Pull requests page that was asked to follow its tab and has not answered.
struct AskedToFollow {
    page: gpui_kit::EntityId,
    /// Something changed meanwhile, so its answer may be out of date.
    again: bool,
}

/// One profile's add-on pages while another profile is bound: hidden, and out of agents' reach.
struct ProfilePages {
    pages: HashMap<conn_state::PanelOwner, HashMap<RightPanelTab, Entity<web_panel::WebPanelHost>>>,
    /// The pages of an empty workspace. Its tabs stay when the profile changes, but a page has the
    /// address, the grants and the event scope of the profile it was made in.
    unowned: HashMap<String, Entity<web_panel::WebPanelHost>>,
    waiting: Vec<Waiting>,
    /// The add-ons the pages were made from, to tell which still fit.
    addons: Arc<[addons::PanelAddon]>,
    /// The task Mission Control shows, and one it still has to open.
    task: Option<i64>,
    pending_task: Option<i64>,
}

/// The Files panel location of a debug-bar source link, or `None` for a path that is not
/// workspace-relative (the bar sends only those; this keeps the panel safe if it ever does not).
#[cfg(any(test, feature = "panel-web-toolbar"))]
fn toolbar_source_location(
    file: &str,
    line: Option<usize>,
) -> Option<conn_contract::source::SourceLocation> {
    conn_contract::source::workspace_relative(file).then(|| conn_contract::source::SourceLocation {
        path: file.to_owned(),
        lines: line
            .filter(|&line| line > 0)
            .map(|line| conn_contract::source::SourceLines {
                start_line: line,
                end_line: line,
            }),
    })
}

/// Hands a debug-bar source link to the app, which opens it in the Files panel.
#[cfg(feature = "panel-web-toolbar")]
fn emit_open_source(file: &str, line: Option<usize>, cx: &mut Context<'_, RightPanel>) {
    if let Some(location) = toolbar_source_location(file, line) {
        cx.emit(RightPanelEvent::OpenSource(location));
    }
}

#[cfg(test)]
mod mission_control_task_call_tests {
    use super::addons::PanelAddonTool;
    use super::mission_control_task_call;
    use serde_json::{Value, json};

    /// The `orbit` panel's tools as an older Mission Control registers them: `orbit_inspect`
    /// kinds and `orbit_navigate` tabs without tasks.
    fn older_orbit_tools() -> Vec<PanelAddonTool> {
        let manifest: Value = serde_json::from_str(include_str!(
            "../../../conn-panel-browser/src/fixtures/orbit/conn-panel.json"
        ))
        .expect("orbit fixture manifest");
        serde_json::from_value(manifest["tools"].clone()).expect("orbit fixture tools")
    }

    /// The same tools once Mission Control holds tasks: `task` among the kinds and `tasks` among
    /// the tabs.
    fn updated_orbit_tools() -> Vec<PanelAddonTool> {
        let mut tools = older_orbit_tools();
        for tool in &mut tools {
            let (property, value) = match tool.name.as_str() {
                "orbit_inspect" => ("kind", "task"),
                "orbit_navigate" => ("tab", "tasks"),
                _ => continue,
            };
            tool.input_schema["properties"][property]["enum"]
                .as_array_mut()
                .expect("an enum")
                .push(json!(value));
        }
        tools
    }

    fn tool(name: &str, schema: Value) -> PanelAddonTool {
        PanelAddonTool {
            name: name.to_owned(),
            description: String::new(),
            input_schema: schema,
            annotations: None,
        }
    }

    #[test]
    fn the_older_orbit_fixture_gets_no_task_call_it_would_refuse() {
        let tools = older_orbit_tools();
        let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert!(names.contains(&"orbit_inspect") && names.contains(&"orbit_navigate"));
        // Neither lists tasks, and there is no `open_task`: no call at all.
        assert_eq!(mission_control_task_call(Some(&tools), 42), None);

        // A Tasks-style `open_task` next to them is the fallback, not the refused tools.
        let mut with_open_task = tools;
        with_open_task.push(tool("open_task", json!({"type": "object"})));
        assert_eq!(
            mission_control_task_call(Some(&with_open_task), 42),
            Some(("open_task", json!({"taskId": 42})))
        );
    }

    #[test]
    fn the_updated_orbit_schema_gets_orbit_inspect_then_orbit_navigate() {
        let tools = updated_orbit_tools();
        assert_eq!(
            mission_control_task_call(Some(&tools), 42),
            Some(("orbit_inspect", json!({"kind": "task", "id": 42})))
        );
        // Without `orbit_inspect`, the Tasks tab.
        let navigate_only: Vec<_> = tools
            .into_iter()
            .filter(|tool| tool.name != "orbit_inspect")
            .collect();
        assert_eq!(
            mission_control_task_call(Some(&navigate_only), 42),
            Some(("orbit_navigate", json!({"tab": "tasks"})))
        );
    }

    #[test]
    fn schemas_without_a_restriction_accept_the_call() {
        // No enum on `kind`: accepted, with `taskId` when the schema names it.
        let open = [tool(
            "orbit_inspect",
            json!({"type": "object", "properties": {"kind": {"type": "string"}, "taskId": {"type": "integer"}}}),
        )];
        assert_eq!(
            mission_control_task_call(Some(&open), 7),
            Some(("orbit_inspect", json!({"kind": "task", "taskId": 7})))
        );
        // A schema that does not mention `tab` and leaves properties open accepts it.
        let bare = [tool("orbit_navigate", json!({"type": "object"}))];
        assert_eq!(
            mission_control_task_call(Some(&bare), 7),
            Some(("orbit_navigate", json!({"tab": "tasks"})))
        );
        // One that closes its properties without `tab` does not.
        let closed = [tool(
            "orbit_navigate",
            json!({"type": "object", "properties": {"query": {"type": "string"}}, "additionalProperties": false}),
        )];
        assert_eq!(mission_control_task_call(Some(&closed), 7), None);
        // A page that has not said what it offers gets `orbit_inspect`.
        assert_eq!(
            mission_control_task_call(None, 7),
            Some(("orbit_inspect", json!({"kind": "task", "id": 7})))
        );
    }
}

#[cfg(test)]
mod toolbar_source_tests {
    use super::toolbar_source_location;
    use conn_contract::source::SourceLines;

    #[test]
    fn a_relative_link_opens_at_its_line() {
        let location = toolbar_source_location("app/Http/X.php", Some(42)).unwrap();
        assert_eq!(location.path, "app/Http/X.php");
        assert_eq!(
            location.lines,
            Some(SourceLines {
                start_line: 42,
                end_line: 42
            })
        );
        assert_eq!(
            toolbar_source_location("routes/web.php", None)
                .unwrap()
                .lines,
            None
        );
        assert_eq!(
            toolbar_source_location("a.php", Some(0)).unwrap().lines,
            None
        );
    }

    #[test]
    fn a_link_that_leaves_the_workspace_is_dropped() {
        for path in [
            "/etc/passwd",
            "../x.php",
            "a/../../x.php",
            "",
            "~/x.php",
            "a//b.php",
        ] {
            assert!(toolbar_source_location(path, Some(1)).is_none(), "{path:?}");
        }
    }
}

/// Hidden browsers kept live, across all threads. Each keeps a Chromium renderer (often a few
/// hundred MB) and its last frame in the sprite atlas. Six covers a few threads with a tab or
/// two each, the usual working set, and caps the worst case near a couple of GB.
const MAX_PARKED_BROWSERS: usize = 6;
/// Idle web pages kept for threads not on screen that have no tab open for them (pages an
/// agent mounted). An open panel's page never counts and is never released here.
const MAX_PARKED_WEB_PANELS: usize = 8;

#[cfg(test)]
pub(crate) type BrowserPanelHandle = BrowserPanel;

#[cfg(feature = "automation")]
const NO_BROWSER_TAB: &str = "No browser tab is open.";

/// The fixed one-way notice an MCP page gets when Conn could not prepare an agent's request.
#[cfg(feature = "panel-mcp")]
pub(crate) const MCP_PREPARATION_FAILURE: &str =
    "Conn could not prepare this MCP request, so nothing ran. The agent was told why.";

/// Uniform dispatch boundary for agent-initiated panel actions targeting optional
/// right-panel surfaces. Mounts the target panel on demand with `&mut Window`.
pub(crate) enum AgentPanelAction {
    DatabaseQuery {
        sql: String,
        connection: Option<String>,
    },
    DatabaseQueueSql {
        owner: conn_state::PanelOwner,
        sql: String,
    },
    /// Lazily mounts the opt-in declarative browser panel when an agent calls
    /// `panel_open(panel: "browser", ...)` while `CONN_DECLARATIVE_BROWSER` is active.
    OpenDeclarativeBrowser { tab_id: Option<BrowserTabId> },
    /// Shows the screen of the Mac named exactly `node` in Devices, for `owner`'s thread.
    OpenHostScreen {
        owner: conn_state::PanelOwner,
        node: String,
    },
}

/// Outcome of [`RightPanel::dispatch_agent_action`].
pub(crate) enum AgentPanelDispatch {
    Immediate(Result<(), String>),
    Database(
        tokio::sync::oneshot::Receiver<Result<conn_contract::AgentPanelDatabaseResult, String>>,
    ),
    HostScreen(gpui_kit::Task<device::HostScreen>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrAddonMode {
    Detail,
    Inbox,
}

/// The caller of an `openPullRequestCode`: its panel owner and tab, and the pull request, file
/// and scroll position it showed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PullRequestCodeReturn {
    pub(crate) owner: Option<conn_state::PanelOwner>,
    pub(crate) tab: RightPanelTab,
    pub(crate) target: web_host_bridge::PullRequestCodeTarget,
}

/// Why the host refused an `openPullRequestCode`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PullRequestCodeRefusal {
    /// The payload failed the bridge's checks.
    Invalid(&'static str),
    /// The request came from a panel of a thread that is not on screen.
    NotShown,
    /// The request names a Conn Server environment other than the sending panel's own.
    EnvironmentMismatch,
    /// The sending panel's environment has no live connection to read from.
    NotConnected,
}

impl fmt::Display for PullRequestCodeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(msg) => f.write_str(msg),
            Self::NotShown => f.write_str("the sending panel's thread is not shown"),
            Self::EnvironmentMismatch => {
                f.write_str("the pull request's environment is not the sending panel's")
            }
            Self::NotConnected => f.write_str("the sending panel's environment is not connected"),
        }
    }
}

/// What [`RightPanel::busy_subsystems`] found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BusySubsystems {
    pub(crate) live_local_pty: bool,
    pub(crate) database_busy: bool,
    pub(crate) device_stream: bool,
}

/// Whether the right panel is on screen, and whether a GPUI overlay (the command palette,
/// settings, an image or diagram viewer) covers it while it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SurfaceVisibility {
    pub(crate) open: bool,
    pub(crate) covered: bool,
}

impl SurfaceVisibility {
    /// Open and uncovered: native views (browsers, web panels) show only then, as they would
    /// draw over an overlay.
    #[must_use]
    pub(crate) const fn uncovered(self) -> bool {
        self.open && !self.covered
    }
}

/// Right-panel GPUI entity mounted inside Conn's right-panel card.
#[expect(
    unreachable_pub,
    reason = "binary crate module; public API for orchestrator wiring"
)]
pub struct RightPanel {
    pub(crate) card_clip: crate::shell::CardClip,
    tokens: Tokens,
    tab: RightPanelTab,
    tabs: RightPanelTabs,
    /// The open file when `tab` is [`RightPanelTab::File`].
    file: Option<String>,
    /// The Orbit document the file tab shows instead of `file`.
    orbit_document: Option<conn_state::OrbitDocumentRef>,
    add_menu_open: bool,
    pub(crate) tab_bar: TabBarScroll,
    maximized: bool,
    project_id: Option<String>,
    workspace_root: Option<String>,
    thread_id: Option<String>,
    files: Entity<FilesPanel>,
    diff: Option<Entity<DiffPanel>>,
    terminal: Entity<TerminalPanel>,
    /// One browser per open browser tab, each with its own Chromium view.
    browsers: Vec<(BrowserTabId, Entity<BrowserPanel>)>,
    /// Opt-in out-of-process declarative browser panel (enabled via `CONN_DECLARATIVE_BROWSER`).
    declarative_browser: Option<Entity<declarative_browser::DeclarativeBrowserPanel>>,
    /// The browser tab that shows while `tab` is Browser.
    active_browser: Option<BrowserTabId>,
    /// Addresses asked for before a tab's browser exists; it loads them when made, as the
    /// navigation says (a restored address is not a visit).
    pending_browser_urls: Vec<(BrowserTabId, String, Navigation)>,
    /// Where another Mac, or a restart, left tabs whose surface shows them only once it is there:
    /// an add-on's route, a pull request, a file's line. Browser tabs wait in
    /// [`Self::pending_browser_urls`].
    waiting: Vec<Waiting>,
    /// The pages of profiles that are not bound now, as they were left.
    profile_pages: HashMap<i64, ProfilePages>,
    /// The profile whose pages these are, except for the first one this Mac bound
    /// ([`Self::show_profile`]).
    page_scope: Option<i64>,
    /// Live browsers by when they last showed, oldest first.
    browsers_by_use: Vec<BrowserTabId>,
    /// Titles of tabs whose browser was closed to stay under [`MAX_PARKED_BROWSERS`].
    parked_titles: Vec<(BrowserTabId, String)>,
    /// The handles the preview host reads each tab's page through.
    preview_handles: Option<Arc<crate::preview_host::Handles>>,
    /// What a new browser tab starts with.
    connection: Option<Connection>,
    /// Live server connection for the shown thread's owning environment (`None` while a linked
    /// thread's environment is disconnected), synced in [`Self::set_context`] after `set_owner`
    /// so cross-environment switches never clobber parked web panels.
    web_panel_connection: Option<Connection>,
    /// Shared app-level Orbit Tasks client and NATS follower.
    orbit_tasks: Arc<crate::orbit_tasks::OrbitTasksRuntime>,
    environment_id: Option<String>,
    owner: Option<conn_state::PanelOwner>,
    /// The repository identity of the shown thread's project, which binds that thread to a
    /// pull request's repository for Cmd-hover definitions in the pull request Diff.
    owner_repository: Option<conn_contract::RepositoryIdentity>,
    linked_environment: Option<String>,
    /// Whether any scope updated before [`Self::set_context`] (owner, linked environment,
    /// environment id, API requests scope, or MCP editor scope) changed since the last
    /// context sync.
    context_dirty: bool,
    /// The shown thread is bound to a folder (valid or not): see [`Self::set_thread_folder`].
    folder_bound: bool,
    /// The browser history's project key, and the host its environment runs on. Every browser tab
    /// reads and feeds the history under them.
    history_project: Option<String>,
    history_hostname: Option<String>,
    annotations: Option<(
        Vec<AnnotationRecord>,
        conn_state::ClaimerTitles,
        bool,
        conn_annotations::MoveTargets,
    )>,
    #[cfg(feature = "panel-api")]
    requests_scope: Option<conn_api_client::store::ApiProjectScope>,
    /// Discovered web-panel add-ons (`~/.conn/panels/*/conn-panel.json`).
    addons: Arc<[addons::PanelAddon]>,
    /// Lazily mounted [`WebPanelHost`] entities keyed by add-on id.
    addon_hosts: HashMap<String, Entity<web_panel::WebPanelHost>>,
    /// Live web pages belonging to threads other than the one on screen.
    parked_web_panels:
        HashMap<conn_state::PanelOwner, HashMap<RightPanelTab, Entity<web_panel::WebPanelHost>>>,
    /// Environment-disambiguated MCP storage key for the shown thread (raw `project_id` for
    /// primary or unambiguous linked projects, `{env}:{project_id}` on same-ID collision).
    #[cfg(feature = "panel-mcp")]
    mcp_project_key: Option<String>,
    #[cfg(feature = "panel-mcp")]
    mcp_editor_scope: web_bridge::McpEditorScope,
    /// Pending local human confirmation to assign an unassigned legacy raw MCP entry to
    /// `(owner, raw_project_id, scoped_key)`. Cleared on any owner or project change.
    #[cfg(feature = "panel-mcp")]
    mcp_legacy_confirm: Option<(conn_state::PanelOwner, String, String)>,
    #[cfg(feature = "panel-mcp")]
    mcp_legacy_error: Option<String>,
    /// The desktop tabs of each add-on's panel, one per thread that holds it, by add-on id.
    addon_preview_tabs: HashMap<String, Vec<BrowserTabId>>,
    #[cfg(feature = "panel-database")]
    database: Option<Entity<DatabasePanel>>,
    /// The task agent shown inline in place of the add-on page that opened it, which stays
    /// mounted and hidden underneath. The panel writes only `Resolving` and `None`; `ConnMacApp`
    /// writes the rest through [`Self::set_task_agent_presentation`].
    task_agent: Option<TaskAgentPresentation>,
    /// Last task id requested via [`Self::open_task`], dispatched to Mission Control via WebMCP.
    selected_task_id: Option<i64>,
    /// Pending task id not yet sent to a mounted Mission Control host.
    pending_open_task_id: Option<i64>,
    /// Keyboard focus of the Retry a panel's place offers while it awaits its registration.
    registration_retry_focus: gpui_kit::FocusHandle,
    /// Tracks whether the Pull Requests inbox tab has been rendered at least once.
    pull_requests_opened: bool,
    /// Last view mode synced to `pull-request-addon` (`detail` vs `inbox`), so switching
    /// `PullRequests -> Files -> PullRequest` always transitions back to detail mode.
    pr_addon_last_mode: Option<PrAddonMode>,
    /// Pending WebMCP command (`open_pull_request`, `open_inbox`, or `open_detail`) for `pull-request-addon`.
    pending_pr_command: Option<(&'static str, serde_json::Value)>,
    /// Completion signal for an in-flight `pull-request-addon` transition dispatched to the host,
    /// so an immediately following agent tool call awaits it before invoking on CDP.
    in_flight_pr_transition: Option<tokio::sync::watch::Receiver<bool>>,
    asked_to_follow: Option<AskedToFollow>,
    /// Where an `openPullRequestCode` came from while its pull request file shows in Diff, so
    /// Back returns there.
    pull_request_code_return: Option<PullRequestCodeReturn>,
    /// Tests read pull request contents through this instead of the owning environment's
    /// connection; `Some(None)` stands for a disconnected environment.
    #[cfg(test)]
    pull_request_loader_for_test: Option<Option<diff::PullRequestContentsLoader>>,
    /// Tests read and change review threads through this; without it they show none.
    #[cfg(test)]
    pull_request_threads_for_test: Option<diff::PullRequestThreadsLoader>,
    /// Tests resolve pull request definitions through this instead of the owning
    /// environment's connection.
    #[cfg(test)]
    pull_request_definitions_for_test: Option<diff::PullRequestDefinitionLookup>,
    /// Tests submit pull request reviews through this instead of the live Orbit Hub;
    /// without it they have no Hub client.
    #[cfg(test)]
    pull_request_review_for_test: Option<diff::PullRequestReviewClient>,
    device: Option<Entity<DevicePanel>>,
    /// The fleet's Macs and VMs, handed over when the panel mounts.
    device_fleet: device::DeviceFleet,
    /// True while the right panel is open and nothing covers it (see `set_surface_visible`).
    surface_visible: bool,
    /// True while the right panel is open, covered or not. Device keeps its screen under an
    /// overlay, which takes the keyboard from it while open.
    panel_open: bool,
    /// False when the shell draws the tab strip in its 44px glass header and the card fill.
    chrome: bool,
    /// An update handover's live Observer frame of the page on screen ([`handover_pages`]).
    observer_frame: Option<handover_pages::ObserverFrame>,
    /// Takes the keys typed into the Observer frame, so they are queued for its page.
    observer_focus: gpui_kit::FocusHandle,
}

impl fmt::Debug for RightPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RightPanel")
            .field("tab", &self.tab)
            .field("tabs", &self.tabs)
            .field("project_id", &self.project_id)
            .field("workspace_root", &self.workspace_root)
            .field("thread_id", &self.thread_id)
            .finish_non_exhaustive()
    }
}

#[expect(dead_code, reason = "wired into the shell by the orchestrator")]
#[expect(
    unreachable_pub,
    reason = "binary crate module; public API for orchestrator wiring"
)]
impl RightPanel {
    /// `ConnMacApp`'s one write to the inline task agent: `phase` for the request
    /// `(task_id, thread_id)`, or `None` to clear it (an editable Conn chat took the agent
    /// over, or the app let it go). A write for any other request, or after the panel closed the
    /// agent, is dropped, so a late reply never brings a closed agent back. Returns whether it
    /// applied.
    pub(crate) fn set_task_agent_presentation(
        &mut self,
        task_id: Option<i64>,
        thread_id: &str,
        phase: Option<TaskAgentPresentationPhase>,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let Some(agent) = self
            .task_agent
            .as_mut()
            .filter(|agent| agent.is_request(task_id, thread_id))
        else {
            return false;
        };
        match phase {
            Some(phase) => agent.phase = phase,
            None => self.task_agent = None,
        }
        self.sync_surface_visibility(cx);
        cx.notify();
        true
    }

    /// The inline task agent, for the automation hook and tests.
    #[cfg(any(test, feature = "automation"))]
    pub(crate) fn task_agent_presentation(&self) -> Option<&TaskAgentPresentation> {
        self.task_agent.as_ref()
    }

    /// Creates a new [`RightPanel`] entity with the active theme [`Tokens`] and optional
    /// [`Connection`] to `conn-server`.
    #[cfg(test)]
    pub fn new(
        tokens: Tokens,
        connection: Option<Connection>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::new_with_orbit_tasks(
            tokens,
            connection,
            Arc::new(crate::orbit_tasks::OrbitTasksRuntime::start()),
            window,
            cx,
        )
    }

    /// Creates a new [`RightPanel`] sharing the app-level [`crate::orbit_tasks::OrbitTasksRuntime`].
    pub(crate) fn new_with_orbit_tasks(
        tokens: Tokens,
        connection: Option<Connection>,
        orbit_tasks: Arc<crate::orbit_tasks::OrbitTasksRuntime>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let card_clip = crate::shell::CardClip::default();
        let files = cx.new(|cx| {
            let mut files = FilesPanel::new(
                tokens.clone(),
                connection.clone(),
                card_clip.clone(),
                window,
                cx,
            );
            files.set_markdown_renderer(Rc::new(files_markdown));
            files.set_orbit_document_source(Rc::new(crate::orbit_documents::LiveOrbitDocuments));
            files
        });
        cx.subscribe(
            &files,
            |this, _, event: &files::FilesEvent, cx| match event {
                files::FilesEvent::DisplayedFileChanged => {
                    cx.emit(RightPanelEvent::DisplayedFileChanged);
                    cx.notify();
                }
                files::FilesEvent::Definition(location) => {
                    cx.emit(RightPanelEvent::Definition(location.clone()))
                }
                files::FilesEvent::Attach(s) => cx.emit(RightPanelEvent::AttachSource(s.clone())),
                files::FilesEvent::OpenFile(path) => {
                    cx.emit(RightPanelEvent::OpenFile(path.clone()))
                }
                files::FilesEvent::RevealFolder => {
                    cx.emit(RightPanelEvent::OpenTab(RightPanelTab::Files))
                }
                files::FilesEvent::AddToChat(mention) => {
                    cx.emit(RightPanelEvent::InsertMention(mention.clone()));
                }
                files::FilesEvent::OpenImage { name, mime, bytes } => {
                    cx.emit(RightPanelEvent::OpenImage {
                        name: name.clone(),
                        mime: mime.clone(),
                        bytes: bytes.clone(),
                    });
                }
                files::FilesEvent::OpenDiagram {
                    key,
                    block_id,
                    source,
                    return_focus,
                } => {
                    cx.emit(RightPanelEvent::OpenDiagram {
                        block: crate::chat::markdown::DiagramBlock {
                            key: key.clone(),
                            block_id: block_id.clone(),
                            source: source.clone(),
                        },
                        return_focus: return_focus.clone(),
                    });
                }
                files::FilesEvent::OpenInBrowser(url) => {
                    let _ = this;
                    cx.emit(RightPanelEvent::OpenBrowserTab {
                        url: url.clone(),
                        background: false,
                        from: None,
                    });
                }
            },
        )
        .detach();
        // A pin on a drawn Mermaid chart belongs to the thread whose files the panel shows:
        // the shown thread, as for the Device panel.
        cx.subscribe(
            &files,
            |_, _, action: &annotations::AnnotationAction, cx| {
                cx.emit(RightPanelEvent::Annotation {
                    browser: None,
                    action: action.clone(),
                });
            },
        )
        .detach();
        let terminal = cx.new(|cx| TerminalPanel::new(tokens.clone(), cx));

        Self {
            card_clip,
            tokens,
            tab: RightPanelTab::Files,
            tabs: {
                let mut tabs = RightPanelTabs::default();
                tabs.activate(PanelSurface::Kind(RightPanelTab::Files));
                tabs
            },
            file: None,
            orbit_document: None,
            add_menu_open: false,
            tab_bar: TabBarScroll::default(),
            maximized: false,
            project_id: None,
            workspace_root: None,
            thread_id: None,
            files,
            diff: None,
            terminal,
            browsers: Vec::new(),
            declarative_browser: None,
            active_browser: None,
            pending_browser_urls: Vec::new(),
            waiting: Vec::new(),
            profile_pages: HashMap::new(),
            page_scope: None,
            browsers_by_use: Vec::new(),
            parked_titles: Vec::new(),
            preview_handles: None,
            connection: connection.clone(),
            web_panel_connection: connection,
            orbit_tasks,
            environment_id: None,
            owner: None,
            owner_repository: None,
            linked_environment: None,
            context_dirty: false,
            folder_bound: false,
            history_project: None,
            history_hostname: None,
            annotations: None,
            #[cfg(feature = "panel-api")]
            requests_scope: None,
            addons: Arc::from(addons::load_addons()),
            addon_hosts: HashMap::new(),
            parked_web_panels: HashMap::new(),
            #[cfg(feature = "panel-mcp")]
            mcp_project_key: None,
            #[cfg(feature = "panel-mcp")]
            mcp_editor_scope: web_bridge::McpEditorScope::Unresolved,
            #[cfg(feature = "panel-mcp")]
            mcp_legacy_confirm: None,
            #[cfg(feature = "panel-mcp")]
            mcp_legacy_error: None,
            addon_preview_tabs: HashMap::new(),
            #[cfg(feature = "panel-database")]
            database: None,
            task_agent: None,
            selected_task_id: None,
            pending_open_task_id: None,
            registration_retry_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            pull_requests_opened: false,
            pr_addon_last_mode: None,
            pending_pr_command: None,
            in_flight_pr_transition: None,
            asked_to_follow: None,
            pull_request_code_return: None,
            #[cfg(test)]
            pull_request_loader_for_test: None,
            #[cfg(test)]
            pull_request_threads_for_test: None,
            #[cfg(test)]
            pull_request_definitions_for_test: None,
            #[cfg(test)]
            pull_request_review_for_test: None,
            device: None,
            device_fleet: device::DeviceFleet::default(),
            chrome: true,
            surface_visible: false,
            panel_open: false,
            observer_frame: None,
            observer_focus: cx.focus_handle(),
        }
    }

    /// Renders only the active surface; the shell owns the tab strip and the card.
    pub fn set_embedded(&mut self, embedded: bool, cx: &mut Context<'_, Self>) {
        self.chrome = !embedded;
        cx.notify();
    }

    /// Loads `url` in browser tab `id`, retrying Chromium startup if needed. A tab whose
    /// browser is not made yet loads it when it is.
    pub fn navigate_browser(&mut self, id: BrowserTabId, url: String, cx: &mut Context<'_, Self>) {
        if declarative_browser::is_enabled() {
            if let Some(panel) = &self.declarative_browser {
                let owner_key = self.declarative_owner_key();
                self.pending_browser_urls.retain(|(tab, ..)| *tab != id);
                panel.update(cx, |p, cx| p.navigate_tab(id, &owner_key, url, None, cx));
                return;
            }
        } else if let Some(browser) = self.browser(id) {
            browser.update(cx, |b, cx| b.navigate(url, cx));
            return;
        }
        self.queue_browser_load(id, url, Navigation::User);
    }

    /// Gives new tab `id` of a thread that is not shown the address it loads once its page is
    /// made, for the agent or when the thread shows. Loading now would file it under the shown
    /// thread.
    pub fn queue_browser_url(&mut self, id: BrowserTabId, url: String) {
        self.queue_browser_load(id, url, Navigation::User);
    }

    /// Gives saved tab `id` the address it loads once its page is made. The tab can be any
    /// thread's, so nothing loads now. Nothing is recorded in the history: the address is where
    /// the page ended up, not something the user opened.
    pub fn restore_browser(&mut self, id: BrowserTabId, url: String) {
        self.queue_browser_load(id, url, Navigation::Restore);
    }

    /// Tab `id`'s browser, once its page was made.
    fn live_browser<'a>(&'a self, id: BrowserTabId, cx: &'a App) -> Option<Entity<BrowserPanel>> {
        match &self.declarative_browser {
            Some(panel) if declarative_browser::is_enabled() => {
                panel.read(cx).tab_browser(id).cloned()
            }
            _ => self.browser(id),
        }
    }

    /// Whether browser tab `id` has a page of its own here to take a title from.
    pub(crate) fn browser_is_live(&self, id: BrowserTabId, cx: &App) -> bool {
        self.live_browser(id, cx).is_some()
    }

    /// What browser tab `id`'s page shows ([`BrowserPanel::note`]), or will show once it is made
    /// for an address asked for here.
    pub(crate) fn page_note(&self, id: BrowserTabId, cx: &App) -> Option<PageNote> {
        if let Some(browser) = self.live_browser(id, cx) {
            return browser.read(cx).note();
        }
        let handed_over = self.declarative_browser.as_ref();
        let waiting = handed_over
            .and_then(|panel| panel.read(cx).waiting_url(id))
            .or_else(|| {
                let mut waiting = self.pending_browser_urls.iter();
                let (_, url, source) = waiting.find(|(tab, ..)| *tab == id)?;
                Some((url.as_str(), *source))
            });
        let (url, _) = waiting.filter(|(_, source)| *source == Navigation::User)?;
        Some(PageNote {
            url: url.to_owned(),
            title: conn_state::browser_tab_title("", url),
            asked: 1,
            used: true,
        })
    }

    /// The address browser tab `id` comes back with ([`BrowserPanel::saved_url`]).
    pub(crate) fn saved_address(&self, id: BrowserTabId, cx: &App) -> Option<String> {
        let Some(browser) = self.live_browser(id, cx) else {
            return self.browser_address(id, cx);
        };
        let url = browser.read(cx).saved_url();
        (!url.is_empty() && url != "about:blank").then_some(url)
    }

    /// Whether the user or an agent here used the page of `surface` in thread `owner`.
    pub(crate) fn page_is_used(
        &self,
        owner: &conn_state::PanelOwner,
        surface: &PanelSurface,
        cx: &App,
    ) -> bool {
        match surface {
            PanelSurface::Browser(id) => match self.live_browser(*id, cx) {
                Some(browser) => browser.read(cx).is_used(),
                None => self.page_note(*id, cx).is_some_and(|note| note.used),
            },
            PanelSurface::Kind(RightPanelTab::Addon(id)) => self
                .addon_host_of(owner, id)
                .is_some_and(|host| host.read(cx).is_used()),
            _ => false,
        }
    }

    /// An agent acted on add-on `id`'s page of thread `owner` through its desktop tab.
    pub(crate) fn addon_used_by_agent(
        &self,
        owner: &conn_state::PanelOwner,
        id: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(host) = self.addon_host_of(owner, id) {
            host.update(cx, |host, _| host.used_by_agent());
        }
    }

    /// The route add-on `id` of thread `owner` went to on this Mac
    /// ([`web_panel::WebPanelHost::own_route`]).
    pub(crate) fn own_route(
        &self,
        owner: &conn_state::PanelOwner,
        id: &str,
        cx: &App,
    ) -> Option<String> {
        self.addon_host_of(owner, id)?.read(cx).own_route()
    }

    fn addon_host_of(
        &self,
        owner: &conn_state::PanelOwner,
        id: &str,
    ) -> Option<&Entity<web_panel::WebPanelHost>> {
        if self.owner.as_ref() == Some(owner) {
            return self.addon_hosts.get(id);
        }
        let pages = self.parked_web_panels.get(owner)?;
        pages.get(&RightPanelTab::Addon(id.to_owned()))
    }

    /// Whether closing `surface` of thread `owner` could lose typed text or stop a running call.
    pub(crate) fn has_unsaved_work(
        &self,
        owner: &conn_state::PanelOwner,
        surface: &PanelSurface,
        cx: &App,
    ) -> bool {
        match surface {
            PanelSurface::Browser(id) => self
                .live_browser(*id, cx)
                .is_some_and(|browser| browser.read(cx).has_unsaved_text()),
            PanelSurface::Kind(tab) => surface_addon_id(tab).is_some_and(|id| {
                self.addon_host_of(owner, id).is_some_and(|host| {
                    let host = host.read(cx);
                    // Only the page can tell, and is asked: [`Self::ask_to_close`].
                    let asked = id == addons::PULL_REQUEST_ADDON_ID && host.may_have_document();
                    asked || host.has_unsaved_work()
                })
            }),
            // Closing these only closes a view.
            PanelSurface::File(_) | PanelSurface::OrbitDocument(_) => false,
        }
    }

    /// Asks the Pull requests page of thread `owner` whether its tab may close: not while it holds
    /// text that is not sent. With it, the page and how often it was used, for
    /// [`Self::is_untouched`].
    pub(crate) fn ask_to_close(
        &self,
        owner: &conn_state::PanelOwner,
        cx: &mut Context<'_, Self>,
    ) -> Option<(
        gpui_kit::EntityId,
        u64,
        tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>,
    )> {
        let page = self.addon_host_of(owner, addons::PULL_REQUEST_ADDON_ID)?;
        let id = page.entity_id();
        Some(page.clone().update(cx, |page, cx| {
            let answer = page.invoke_tool_with(
                FOLLOW_TAB,
                serde_json::json!({ "closed": true }),
                web_panel::TOOL_CALL_TIMEOUT,
                web_panel::ToolCallContextScope::Any,
                cx,
            );
            (id, page.inputs(), answer)
        }))
    }

    /// Whether `page` is still the Pull requests page of thread `owner` and nobody used it since.
    pub(crate) fn is_untouched(
        &self,
        owner: &conn_state::PanelOwner,
        page: gpui_kit::EntityId,
        inputs: u64,
        cx: &App,
    ) -> bool {
        self.addon_host_of(owner, addons::PULL_REQUEST_ADDON_ID)
            .is_some_and(|host| {
                let same = host.entity_id() == page;
                let host = host.read(cx);
                same && host.inputs() == inputs && !host.busy()
            })
    }

    /// Takes `surface` of thread `owner` to where another Mac moved its tab, or where a restart
    /// left it, now or when it first shows. It never shows the surface or takes focus.
    pub(crate) fn follow(
        &mut self,
        owner: &conn_state::PanelOwner,
        surface: &PanelSurface,
        destination: Option<&Destination>,
        cx: &mut Context<'_, Self>,
    ) {
        match (surface, destination) {
            (PanelSurface::Browser(id), Some(Destination::Url { url })) => {
                if let Some(browser) = self.live_browser(*id, cx) {
                    browser.update(cx, |browser, cx| browser.follow(url.as_str(), cx));
                } else if let Some(panel) = &self.declarative_browser {
                    let url = url.as_str().to_owned();
                    panel.update(cx, |panel, cx| {
                        panel.queue_tab_url(*id, url, Navigation::Restore, cx);
                    });
                } else {
                    self.restore_browser(*id, url.as_str().to_owned());
                }
            }
            (PanelSurface::Kind(RightPanelTab::Addon(id)), Some(Destination::Route { route }))
                if let Some(host) = self.addon_host_of(owner, id).cloned() =>
            {
                host.update(cx, |host, cx| host.follow_route(route.as_str(), cx));
            }
            _ => {
                self.forget_waiting(owner, surface);
                self.waiting
                    .push((owner.clone(), surface.clone(), destination.cloned()));
            }
        }
    }

    /// Another Mac closed `surface` of thread `owner`: its page goes, whether that thread shows or
    /// not. A terminal's shell and a database session are nobody's tab and stay.
    pub(crate) fn close_followed(
        &mut self,
        owner: &conn_state::PanelOwner,
        surface: &PanelSurface,
        cx: &mut Context<'_, Self>,
    ) {
        self.forget_waiting(owner, surface);
        if self.owner.as_ref() == Some(owner) || matches!(surface, PanelSurface::Browser(_)) {
            self.close_surface(surface, cx);
        } else if let PanelSurface::Kind(tab) = surface
            && let Some(id) = surface_addon_id(tab)
        {
            self.drop_parked_web_panel(owner, &RightPanelTab::Addon(id.to_owned()), cx);
        }
    }

    /// Where `surface` of the shown thread still has to go, once.
    fn take_waiting(&mut self, surface: &PanelSurface) -> Option<Option<Destination>> {
        let owner = self.owner.clone()?;
        self.take_waiting_of(&owner, surface)
    }

    fn take_waiting_of(
        &mut self,
        owner: &conn_state::PanelOwner,
        surface: &PanelSurface,
    ) -> Option<Option<Destination>> {
        let at = self
            .waiting
            .iter()
            .position(|(of, waiting, _)| of == owner && waiting == surface)?;
        Some(self.waiting.remove(at).2)
    }

    /// `surface` of thread `owner` closed or went elsewhere.
    pub(crate) fn forget_waiting(
        &mut self,
        owner: &conn_state::PanelOwner,
        surface: &PanelSurface,
    ) {
        self.waiting
            .retain(|(of, waiting, _)| of != owner || waiting != surface);
    }

    /// Puts the add-on pages of profile `to` in place of those of `from`, which stay as they are
    /// until it is bound again. `scope` keeps the pages of two profiles apart in the panel service
    /// ([`page_owner_key`]). Whether `to` had pages or places waiting here already.
    pub(crate) fn show_profile(
        &mut self,
        from: i64,
        to: i64,
        scope: Option<i64>,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        // Parks the shown thread's pages with the others, and leaves those that no thread owns.
        self.set_owner(None, cx);
        let unowned = std::mem::take(&mut self.addon_hosts);
        self.pending_pr_command = None;
        self.pr_addon_last_mode = None;
        self.in_flight_pr_transition = None;
        if self.task_agent.take().is_some() {
            cx.emit(RightPanelEvent::CloseTaskAgent);
        }
        let next = self.profile_pages.remove(&to);
        let known = next.is_some();
        let next = next.unwrap_or_else(|| ProfilePages {
            pages: HashMap::new(),
            unowned: HashMap::new(),
            waiting: Vec::new(),
            addons: Arc::clone(&self.addons),
            task: None,
            pending_task: None,
        });
        let left = ProfilePages {
            pages: std::mem::replace(&mut self.parked_web_panels, next.pages),
            unowned,
            waiting: std::mem::replace(&mut self.waiting, next.waiting),
            addons: std::mem::replace(&mut self.addons, next.addons),
            task: std::mem::replace(&mut self.selected_task_id, next.task),
            pending_task: std::mem::replace(&mut self.pending_open_task_id, next.pending_task),
        };
        let parked = left.pages.values().flat_map(HashMap::values);
        for host in parked.chain(left.unowned.values()) {
            host.update(cx, |host, cx| {
                host.set_visible(false, cx);
                host.set_preview_handles(Vec::new(), Default::default(), cx);
            });
        }
        self.profile_pages.insert(from, left);
        self.page_scope = scope;
        // The next sync hands the pages in place their tabs.
        self.addon_preview_tabs.clear();
        for (id, host) in next.unowned {
            if addon_tab_open(&self.tabs, &id) {
                self.resume_page(&host, cx);
                self.addon_hosts.insert(id, host);
            }
        }
        self.context_dirty = true;
        cx.notify();
        known
    }

    /// The profile whose pages these are, for a restart.
    pub(crate) fn set_page_scope(&mut self, scope: Option<i64>) {
        self.page_scope = scope;
    }

    /// The one place an address waits for its tab's page. Only tab `id` ever loads it.
    fn queue_browser_load(&mut self, id: BrowserTabId, url: String, source: Navigation) {
        self.pending_browser_urls.retain(|(tab, ..)| *tab != id);
        self.pending_browser_urls.push((id, url, source));
    }

    /// Hands the waiting addresses to the declarative browser, which loads each when its tab's
    /// page is made.
    fn hand_over_queued_urls(
        &mut self,
        panel: &Entity<declarative_browser::DeclarativeBrowserPanel>,
        cx: &mut Context<'_, Self>,
    ) {
        for (tab, url, source) in std::mem::take(&mut self.pending_browser_urls) {
            panel.update(cx, |p, cx| p.queue_tab_url(tab, url, source, cx));
        }
    }

    fn browser_owner_environment(&self) -> Option<&str> {
        self.owner
            .as_ref()
            .map(|owner| owner.environment.as_str())
            .or(self.linked_environment.as_deref())
            .or(self.environment_id.as_deref())
    }

    fn declarative_owner_key(&self) -> String {
        if let Some(thread_id) = &self.thread_id {
            return format!("thread:{thread_id}");
        }
        if let Some(project_id) = &self.project_id {
            return format!("project:{project_id}");
        }
        "default".to_owned()
    }

    fn ensure_declarative_browser(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<declarative_browser::DeclarativeBrowserPanel> {
        if let Some(panel) = self.declarative_browser.clone() {
            self.hand_over_queued_urls(&panel, cx);
            return panel;
        }
        let tokens = self.tokens.clone();
        let panel = cx.new(|cx| {
            declarative_browser::DeclarativeBrowserPanel::new(
                tokens,
                self.card_clip.clone(),
                window,
                cx,
            )
        });
        cx.subscribe_in(
            &panel,
            window,
            |this, _, event: &declarative_browser::DeclarativeBrowserEvent, window, cx| {
                #[cfg(not(feature = "panel-web-toolbar"))]
                let _ = (this, window);
                match event {
                    declarative_browser::DeclarativeBrowserEvent::TitleChanged => {
                        cx.emit(RightPanelEvent::BrowserTitleChanged);
                    }
                    declarative_browser::DeclarativeBrowserEvent::AddressChanged => {
                        cx.emit(RightPanelEvent::BrowserAddressChanged);
                    }
                    declarative_browser::DeclarativeBrowserEvent::NavChanged => {
                        cx.emit(RightPanelEvent::BrowserNavChanged);
                    }
                    declarative_browser::DeclarativeBrowserEvent::OpenTab(request, from) => {
                        cx.emit(RightPanelEvent::OpenBrowserTab {
                            url: request.url.clone(),
                            background: request.background,
                            from: *from,
                        });
                    }
                    declarative_browser::DeclarativeBrowserEvent::Annotation(action) => {
                        cx.emit(RightPanelEvent::Annotation {
                            browser: None,
                            action: action.clone(),
                        });
                    }
                    #[cfg(feature = "panel-web-toolbar")]
                    declarative_browser::DeclarativeBrowserEvent::OpenDatabaseQuery(sql) => {
                        this.open_database_query(sql.clone(), window, cx);
                    }
                    #[cfg(feature = "panel-web-toolbar")]
                    declarative_browser::DeclarativeBrowserEvent::OpenSource { file, line } => {
                        emit_open_source(file, *line, cx);
                    }
                }
            },
        )
        .detach();
        let owner_key = self.declarative_owner_key();
        let thread_id = self.thread_id.clone();
        let project_id = self.project_id.clone();
        let workspace_root = self.workspace_root.clone();
        let environment = self.environment_id.clone();
        let history = (self.history_project.clone(), self.history_hostname.clone());
        let annotations = self.annotations.clone();
        let visible = self.surface_visible && self.tab == RightPanelTab::Browser;
        let preview_handles = self.preview_handles.clone();
        let active_tab = (self.tab == RightPanelTab::Browser)
            .then_some(self.active_browser)
            .flatten();
        panel.update(cx, |p, cx| {
            if let Some(handles) = preview_handles {
                p.set_preview_handles(handles, cx);
            }
            if let Some(environment) = environment {
                p.set_environment(environment, cx);
            }
            p.set_history_context(history.0, history.1, cx);
            if let Some((records, claimers, ready, moves)) = annotations {
                p.sync_annotations(records, claimers, ready, moves, cx);
            }
            p.set_annotator_environment(self.browser_owner_environment(), cx);
            p.set_context(owner_key.clone(), thread_id, project_id, workspace_root, cx);
        });
        // Before the shown tab's page is made, which loads the address waiting for that tab.
        self.hand_over_queued_urls(&panel, cx);
        panel.update(cx, |p, cx| {
            if let Some(id) = active_tab {
                p.select_tab(id, &owner_key, Some(window), cx);
            }
            p.set_visible(visible, cx);
        });
        self.declarative_browser = Some(panel.clone());
        panel
    }

    fn browser(&self, id: BrowserTabId) -> Option<Entity<BrowserPanel>> {
        self.browsers
            .iter()
            .find(|(tab, _)| *tab == id)
            .map(|(_, browser)| browser.clone())
    }

    #[cfg(test)]
    pub(crate) fn browser_handle(
        &self,
        id: BrowserTabId,
        cx: &App,
    ) -> Option<gpui_kit::WeakEntity<BrowserPanel>> {
        if declarative_browser::is_enabled() {
            return self
                .declarative_browser
                .as_ref()
                .and_then(|panel| panel.read(cx).browser_handle_for_test(id));
        }
        self.browser(id).map(|b| b.downgrade())
    }

    #[cfg(test)]
    pub(crate) fn browser_target(&self, id: BrowserTabId, cx: &App) -> Option<String> {
        if declarative_browser::is_enabled() {
            return self
                .declarative_browser
                .as_ref()
                .and_then(|panel| panel.read(cx).browser_target_for_test(id, cx));
        }
        self.browser(id).map(|b| b.read(cx).target_url().to_owned())
    }

    /// The browser tab that shows, or showed last.
    fn active_browser_entity(&self) -> Option<Entity<BrowserPanel>> {
        self.active_browser.and_then(|id| self.browser(id))
    }

    /// Whether the shown Browser tab's page or address field has the keyboard.
    pub(crate) fn browser_has_keyboard(&self, window: &Window, cx: &App) -> bool {
        if self.shown_browser().is_none() {
            return false;
        }
        if declarative_browser::is_enabled() {
            return self
                .declarative_browser
                .as_ref()
                .is_some_and(|panel| panel.read(cx).has_keyboard(window, cx));
        }
        self.active_browser_entity()
            .is_some_and(|browser| browser.read(cx).has_keyboard(window, cx))
    }

    /// Gives the shown Browser tab's address field the keyboard.
    pub(crate) fn focus_browser_address(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled() {
            let panel = self.ensure_declarative_browser(window, cx);
            panel.update(cx, |panel, cx| panel.focus_address(window, cx));
        } else if let Some(id) = self.shown_browser() {
            let browser = self.ensure_browser(id, window, cx);
            browser.update(cx, |browser, cx| browser.focus_address(window, cx));
        }
    }

    /// Browser tab `id`'s title for the tab strip (`surfaceTitle`).
    pub fn browser_tab_title(&self, id: BrowserTabId, cx: &App) -> String {
        if declarative_browser::is_enabled() {
            if let Some(panel) = &self.declarative_browser
                && let Some(title) = panel.read(cx).tab_title(id, cx)
            {
                return title;
            }
            return self
                .pending_browser_urls
                .iter()
                .find(|(tab, ..)| *tab == id)
                .map_or_else(
                    || conn_state::browser_tab_title("", ""),
                    |(_, url, _)| conn_state::browser_tab_title("", url),
                );
        }
        if let Some((_, title)) = self.parked_titles.iter().find(|(tab, _)| *tab == id) {
            return title.clone();
        }
        match self.browser(id) {
            Some(browser) => browser.read(cx).tab_title(),
            None => self
                .pending_browser_urls
                .iter()
                .find(|(tab, ..)| *tab == id)
                .map_or_else(
                    || conn_state::browser_tab_title("", ""),
                    |(_, url, _)| conn_state::browser_tab_title("", url),
                ),
        }
    }

    /// Makes browser tab `id`'s browser with what every tab shares, and loads its pending
    /// address. Needs the window, so it runs while rendering.
    fn ensure_browser(
        &mut self,
        id: BrowserTabId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<BrowserPanel> {
        if let Some(browser) = self.browser(id) {
            return browser;
        }
        let tokens = self.tokens.clone();
        let browser = cx.new(|cx| BrowserPanel::new(tokens, self.card_clip.clone(), window, cx));
        cx.subscribe(
            &browser,
            move |_, _, action: &annotations::AnnotationAction, cx| {
                cx.emit(RightPanelEvent::Annotation {
                    browser: Some(id),
                    action: action.clone(),
                });
            },
        )
        .detach();
        cx.subscribe(
            &browser,
            move |_, _, event: &BrowserTabEvent, cx| match event {
                BrowserTabEvent::TitleChanged => cx.emit(RightPanelEvent::BrowserTitleChanged),
                BrowserTabEvent::AddressChanged => cx.emit(RightPanelEvent::BrowserAddressChanged),
                BrowserTabEvent::NavChanged => cx.emit(RightPanelEvent::BrowserNavChanged),
                BrowserTabEvent::OpenTab(request) => cx.emit(RightPanelEvent::OpenBrowserTab {
                    url: request.url.clone(),
                    background: request.background,
                    from: Some(id),
                }),
            },
        )
        .detach();
        // "Open in Database" on a query of the debug bar.
        #[cfg(feature = "panel-web-toolbar")]
        {
            let toolbar = browser.read(cx).laravel_toolbar();
            cx.subscribe_in(
                &toolbar,
                window,
                |this, _, event: &WebToolbarEvent, window, cx| match event {
                    WebToolbarEvent::OpenQuery(sql) => {
                        this.open_database_query(sql.clone(), window, cx);
                    }
                    WebToolbarEvent::OpenSource { file, line } => {
                        emit_open_source(file, *line, cx);
                    }
                },
            )
            .detach();
        }
        let (project, root) = (self.project_id.clone(), self.workspace_root.clone());
        let environment = self.environment_id.clone();
        let history = (self.history_project.clone(), self.history_hostname.clone());
        let annotations = self.annotations.clone();
        let host_handle = self
            .preview_handles
            .as_ref()
            .map(|handles| handles.get_or_create(id));
        let pending = self
            .pending_browser_urls
            .iter()
            .position(|(tab, ..)| *tab == id)
            .map(|index| self.pending_browser_urls.remove(index));
        browser.update(cx, |b, cx| {
            if let Some(handle) = host_handle {
                b.set_host_handle(handle);
            }
            b.set_project(project, cx);
            b.set_workspace_root(root, cx);
            if let Some(environment) = environment {
                b.set_environment(environment, cx);
            }
            // Before the pending address: opening it records the visit under the project.
            b.set_history_context(history.0, history.1, cx);
            if let Some((records, claimers, ready, moves)) = annotations {
                b.sync_annotations(records, claimers, ready, moves, cx);
            }
            match pending {
                Some((_, url, Navigation::User)) => b.navigate(url, cx),
                Some((_, url, Navigation::Restore)) => b.restore(url, cx),
                None => {}
            }
        });
        self.parked_titles.retain(|(tab, _)| *tab != id);
        self.browsers.push((id, browser.clone()));
        // The newest browser is the last the cap closes.
        self.browsers_by_use.retain(|tab| *tab != id);
        self.browsers_by_use.push(id);
        self.sync_surface_visibility(cx);
        browser
    }

    /// Closes the least recently shown hidden browsers beyond [`MAX_PARKED_BROWSERS`]. Their
    /// tabs stay with address and title, and load again when shown. This bounds the Chromium
    /// views of tabs left open in threads the user moved on from, or that went away.
    fn evict_parked_browsers(&mut self, cx: &App) {
        let shown = self.shown_browser();
        // A page with typed text stays: only its page holds the text.
        let typed: HashSet<BrowserTabId> = self
            .browsers
            .iter()
            .filter(|(_, browser)| browser.read(cx).has_unsaved_text())
            .map(|(id, _)| *id)
            .collect();
        let goes = |id: &BrowserTabId| Some(*id) != shown && !typed.contains(id);
        let parked = self.browsers_by_use.iter().filter(|id| goes(id)).count();
        let over = parked.saturating_sub(MAX_PARKED_BROWSERS);
        let evicted: Vec<BrowserTabId> = self
            .browsers_by_use
            .iter()
            .copied()
            .filter(goes)
            .take(over)
            .collect();
        for id in evicted {
            self.browsers_by_use.retain(|tab| *tab != id);
            let Some(index) = self.browsers.iter().position(|(tab, _)| *tab == id) else {
                continue;
            };
            let (_, browser) = self.browsers.remove(index);
            let page = browser.read(cx);
            let (url, title) = (page.saved_url(), page.tab_title());
            // Dropping the last handle releases its frame and closes its Chromium view.
            drop(browser);
            self.pending_browser_urls.retain(|(tab, ..)| *tab != id);
            // `url` is where the page ended up, so it comes back as a restore, never a visit.
            self.pending_browser_urls
                .push((id, url, Navigation::Restore));
            self.parked_titles.push((id, title));
        }
    }

    /// The browser tab on screen, if one is.
    fn shown_browser(&self) -> Option<BrowserTabId> {
        (self.surface_visible && self.tab == RightPanelTab::Browser)
            .then_some(self.active_browser)
            .flatten()
    }

    /// Drops a closed browser tab's browser and its pending address. Only that tab: the shell
    /// can hold tabs this panel has not shown yet (a background tab), and their addresses stay.
    /// Dropping the browser releases its last frame and closes its Chromium view.
    fn drop_browser(&mut self, surface: &PanelSurface, cx: &mut Context<'_, Self>) {
        let PanelSurface::Browser(closed) = *surface else {
            return;
        };
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| p.close_tab(closed, cx));
        }
        self.browsers.retain(|(id, _)| *id != closed);
        self.pending_browser_urls.retain(|(id, ..)| *id != closed);
        self.browsers_by_use.retain(|id| *id != closed);
        self.parked_titles.retain(|(id, _)| *id != closed);
        if self.active_browser == Some(closed) {
            self.active_browser = None;
        }
    }

    /// Materializes browser tab `id` for `preview_host` (routing to [`DeclarativeBrowserPanel`]
    /// when `CONN_DECLARATIVE_BROWSER` is enabled, otherwise to [`BrowserPanel`]).
    pub(crate) fn host_preview_tab(
        &mut self,
        id: BrowserTabId,
        owner_key: Option<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled() {
            let owner_key = owner_key.unwrap_or_else(|| self.declarative_owner_key());
            let panel = self.ensure_declarative_browser(window, cx);
            panel.update(cx, |p, cx| {
                let _ = p.materialize_tab(id, &owner_key, None, window, cx);
            });
            return;
        }
        let _ = self.host_browser(id, window, cx);
    }

    /// Navigates browser tab `id` for `preview_host` (e.g. an adopted desktop tab opened by
    /// `panel_open(panel: "browser", url: ...)`).
    pub(crate) fn navigate_preview_tab(
        &mut self,
        id: BrowserTabId,
        owner_key: Option<String>,
        url: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled() {
            let owner_key = owner_key.unwrap_or_else(|| self.declarative_owner_key());
            // `url` replaces an address that still waits for this tab.
            self.pending_browser_urls.retain(|(tab, ..)| *tab != id);
            let panel = self.ensure_declarative_browser(window, cx);
            panel.update(cx, |p, cx| {
                p.navigate_tab(id, &owner_key, url, Some(window), cx);
                let _ = p.materialize_tab(id, &owner_key, None, window, cx);
            });
            return;
        }
        self.navigate_browser(id, url, cx);
    }

    /// Refreshes the active declarative browser surface after an inbound `preview_host` operation.
    pub(crate) fn sync_preview_tab(
        &mut self,
        id: BrowserTabId,
        navigated_url: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled() {
            if let Some(panel) = &self.declarative_browser {
                panel.update(cx, |p, cx| p.handle_agent_sync_tab(id, navigated_url, cx));
            }
        } else if let Some(browser) = self.browser(id) {
            browser.update(cx, |b, cx| b.sync_from_agent(navigated_url, cx));
        }
    }

    /// Syncs an inbound `preview_host` `setColorScheme` command onto the declarative browser tab.
    pub(crate) fn set_preview_color_scheme(
        &mut self,
        id: BrowserTabId,
        scheme: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled()
            && let Some(panel) = &self.declarative_browser
        {
            panel.update(cx, |p, cx| p.handle_agent_color_scheme(id, scheme, cx));
        }
    }

    /// Browser tab `id`'s browser for an agent. A tab whose browser the cap closed gets a new one
    /// loading its saved address, as showing it does, and makes its page even while hidden so
    /// the command can reach it. The page's size is the other browsers' (they all fill the same
    /// panel area), else a default.
    pub(crate) fn host_browser(
        &mut self,
        id: BrowserTabId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<BrowserPanel> {
        if declarative_browser::is_enabled() {
            let owner_key = self.declarative_owner_key();
            let panel = self.ensure_declarative_browser(window, cx);
            if let Some(browser) = panel.update(cx, |p, cx| {
                p.materialize_tab(id, &owner_key, None, window, cx)
            }) {
                return browser;
            }
        }
        // Every browser fills the same panel area, so a live one's bounds fit the new page.
        let bounds = self
            .browsers
            .iter()
            .find_map(|(_, browser)| browser.read(cx).web_bounds())
            .or(Some(conn_web::Rect {
                x: 0.0,
                y: 0.0,
                width: 900.0,
                height: 700.0,
            }));
        let browser = self.ensure_browser(id, window, cx);
        browser.update(cx, |b, cx| b.make_view_while_hidden(bounds, cx));
        browser
    }

    /// Browser tab `id`'s browser for the automation hook. `id` is a tab of the shown thread, so
    /// another thread's page is never the one acted on; none means that thread has no browser
    /// tab.
    #[cfg(feature = "automation")]
    fn automation_browser(
        &mut self,
        id: Option<BrowserTabId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<Entity<BrowserPanel>, String> {
        let id = id.ok_or_else(|| NO_BROWSER_TAB.to_owned())?;
        if declarative_browser::is_enabled() {
            let owner_key = self.declarative_owner_key();
            let panel = self.ensure_declarative_browser(window, cx);
            return panel
                .update(cx, |p, cx| {
                    p.materialize_tab(id, &owner_key, None, window, cx)
                })
                .ok_or_else(|| NO_BROWSER_TAB.to_owned());
        }
        if let Some(browser) = self.browser(id) {
            return Ok(browser);
        }
        Ok(self.host_browser(id, window, cx))
    }

    /// Shares the handles the preview host reads each tab's page through. Browsers made from now
    /// on, and the ones that exist, use them.
    pub(crate) fn set_preview_handles(
        &mut self,
        handles: Arc<crate::preview_host::Handles>,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled() {
            if let Some(panel) = &self.declarative_browser {
                let handles_for_panel = Arc::clone(&handles);
                panel.update(cx, |p, cx| p.set_preview_handles(handles_for_panel, cx));
            }
        } else {
            for (id, browser) in &self.browsers {
                let handle = handles.get_or_create(*id);
                browser.update(cx, |b, _| b.set_host_handle(handle));
            }
        }
        self.preview_handles = Some(handles);
        let mounted: Vec<String> = self.addon_preview_tabs.keys().cloned().collect();
        for id in mounted {
            self.attach_addon_preview(&id, cx);
        }
    }

    /// The address and title browser tab `id` shows, or will show once its browser exists.
    pub(crate) fn browser_tab_facts(&self, id: BrowserTabId, cx: &App) -> (String, String) {
        if declarative_browser::is_enabled() {
            let url = self.browser_address(id, cx).unwrap_or_default();
            return (url, self.browser_tab_title(id, cx));
        }
        let url = match self.browser(id) {
            Some(browser) => browser.read(cx).page_url(),
            None => self
                .pending_browser_urls
                .iter()
                .find(|(tab, ..)| *tab == id)
                .map(|(_, url, _)| url.clone())
                .unwrap_or_default(),
        };
        (url, self.browser_tab_title(id, cx))
    }

    /// Diagnostic state of browser tab `id`.
    #[cfg(feature = "automation")]
    pub fn browser_state(
        &mut self,
        id: Option<BrowserTabId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<serde_json::Value, String> {
        let mut state = self
            .automation_browser(id, window, cx)?
            .read(cx)
            .automation_state();
        if let Some(object) = state.as_object_mut() {
            let tab_count = if declarative_browser::is_enabled() {
                self.declarative_browser
                    .as_ref()
                    .map_or(0, |panel| panel.read(cx).surface_count())
            } else {
                self.browsers.len()
            };
            object.insert("tabCount".into(), tab_count.into());
        }
        Ok(state)
    }

    /// Browser tab `id`'s page title (empty before a page loads).
    #[cfg(feature = "automation")]
    pub fn browser_title(
        &mut self,
        id: Option<BrowserTabId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        Ok(self.automation_browser(id, window, cx)?.read(cx).title())
    }

    #[cfg(feature = "automation")]
    pub fn browser_preview_eval(
        &mut self,
        id: Option<BrowserTabId>,
        expression: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        self.automation_browser(id, window, cx)?
            .update(cx, |b, _| b.start_preview_eval(expression))
    }

    #[cfg(feature = "automation")]
    pub fn browser_preview_call(
        &mut self,
        id: Option<BrowserTabId>,
        op: &str,
        params: &serde_json::Value,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        self.automation_browser(id, window, cx)?
            .update(cx, |b, _| b.start_preview_call(op, params))
    }

    #[cfg(feature = "automation")]
    pub fn browser_screenshot(
        &mut self,
        id: Option<BrowserTabId>,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<serde_json::Value, String> {
        self.automation_browser(id, window, cx)?
            .read(cx)
            .save_browser_screenshot(path)
    }

    /// Places an agent-provided SQL query in the Database editor without executing it.
    /// Shows `surface` with the panel visible or not, in that order: the surface it leaves and
    /// the one it picks see the new visibility, so a closed panel's browser runs no script.
    pub(crate) fn show_surface(
        &mut self,
        surface: &PanelSurface,
        visibility: SurfaceVisibility,
        cx: &mut Context<'_, Self>,
    ) {
        self.surface_visible = visibility.uncovered();
        self.panel_open = visibility.open;
        self.set_surface(surface, cx);
        self.sync_surface_visibility(cx);
    }

    /// Returns the shared list of discovered web-panel add-ons.
    pub(crate) fn addons_arc(&self) -> Arc<[addons::PanelAddon]> {
        Arc::clone(&self.addons)
    }

    /// Replaces the discovered add-on list live (for example, on Orbit panel sync or
    /// `panel_list_tools` re-scan).
    pub(crate) fn set_addons(
        &mut self,
        addons: Arc<[addons::PanelAddon]>,
        cx: &mut Context<'_, Self>,
    ) {
        let previous = std::mem::replace(&mut self.addons, addons);
        let unchanged = |id: &str| {
            previous
                .iter()
                .find(|addon| addon.manifest.id == id)
                .zip(self.addons.iter().find(|addon| addon.manifest.id == id))
                .is_some_and(|(prev, next)| prev.same_host(next))
        };
        self.addon_hosts.retain(|id, _| unchanged(id));
        self.parked_web_panels.retain(|_, pages| {
            pages.retain(|tab, _| !matches!(tab, RightPanelTab::Addon(id) if !unchanged(id)));
            !pages.is_empty()
        });
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_addons_for_test(&mut self, addons: Arc<[addons::PanelAddon]>) {
        self.addons = addons;
    }

    /// Stands in for add-on `id`'s mounted panel moving to `url`, by a load or a `pushState`.
    #[cfg(test)]
    pub(crate) fn addon_address_changed_for_test(&self, id: &str, url: &str, cx: &mut App) {
        if let Some(host) = self.addon_hosts.get(id) {
            host.update(cx, |host, cx| host.address_changed_for_test(url, cx));
        }
    }

    pub(crate) fn addon_mounted(&self, id: &str) -> bool {
        self.addon_hosts.contains_key(id)
    }

    /// Plans the right-panel tab, any in-flight PR transition to await, and any prerequisite
    /// WebMCP transition command for an agent tool call targeting `pull-request-addon` on the
    /// shown thread.
    ///
    /// Updates `pr_addon_last_mode` and consumes any queued `pending_pr_command` up front so the
    /// subsequent tab selection does not fire a competing mode transition, and returns:
    /// - the `RightPanelTab` to show,
    /// - any already-dispatched PR transition receiver still in flight, and
    /// - any prerequisite `(tool, args)` that the caller must await to completion before invoking
    ///   `tool_name`.
    pub(crate) fn plan_pr_agent_tool(
        &mut self,
        tool_name: &str,
        active_surface_is_inbox: bool,
    ) -> (
        RightPanelTab,
        Option<tokio::sync::watch::Receiver<bool>>,
        Option<(&'static str, serde_json::Value)>,
    ) {
        let in_flight = self
            .in_flight_pr_transition
            .clone()
            .filter(|rx| !*rx.borrow());
        match tool_name {
            "open_inbox" => {
                self.pr_addon_last_mode = Some(PrAddonMode::Inbox);
                self.pending_pr_command = None;
                (RightPanelTab::PullRequests, in_flight, None)
            }
            "get_pr_state" | "refresh_pr" => {
                if active_surface_is_inbox {
                    let prereq = match self.pending_pr_command.take() {
                        Some(("open_inbox", args)) => Some(("open_inbox", args)),
                        _ if self.pr_addon_last_mode != Some(PrAddonMode::Inbox) => {
                            Some(("open_inbox", serde_json::json!({})))
                        }
                        _ => None,
                    };
                    self.pr_addon_last_mode = Some(PrAddonMode::Inbox);
                    (RightPanelTab::PullRequests, in_flight, prereq)
                } else {
                    let pending = self.pending_pr_command.take();
                    let mounted = self.addon_mounted(addons::PULL_REQUEST_ADDON_ID);
                    let prereq = match pending {
                        Some(("open_pull_request", args)) => Some(("open_pull_request", args)),
                        Some(("open_detail", args)) if mounted => Some(("open_detail", args)),
                        _ if mounted && self.pr_addon_last_mode != Some(PrAddonMode::Detail) => {
                            Some(("open_detail", serde_json::json!({})))
                        }
                        _ => None,
                    };
                    self.pr_addon_last_mode = Some(PrAddonMode::Detail);
                    (RightPanelTab::PullRequests, in_flight, prereq)
                }
            }
            _ => {
                self.pr_addon_last_mode = Some(PrAddonMode::Detail);
                self.pending_pr_command = None;
                (RightPanelTab::PullRequests, in_flight, None)
            }
        }
    }

    pub(crate) fn track_pr_transition(&mut self, done_rx: tokio::sync::watch::Receiver<bool>) {
        self.in_flight_pr_transition = Some(done_rx);
    }

    pub(crate) fn clear_pr_addon_last_mode_if(
        &mut self,
        owner: &conn_state::PanelOwner,
        expected: PrAddonMode,
    ) {
        if self.owner.as_ref() == Some(owner) && self.pr_addon_last_mode == Some(expected) {
            self.pr_addon_last_mode = None;
        }
    }

    pub(crate) fn flush_pending_pr_command(
        &mut self,
        host: &Entity<web_panel::WebPanelHost>,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some((tool, args)) = self.pending_pr_command.take() {
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            self.in_flight_pr_transition = Some(done_rx);
            host.update(cx, |panel, cx| {
                let rx = panel.invoke_tool_with(
                    tool,
                    args,
                    web_panel::TOOL_CALL_TIMEOUT,
                    web_panel::ToolCallContextScope::Any,
                    cx,
                );
                cx.spawn(async move |_, _| {
                    let _ = rx.await;
                    let _ = done_tx.send(true);
                })
                .detach();
            });
        }
    }

    /// Syncs the shell's per-owner open tab list into this panel so surface cleanup (such as
    /// keeping `pull-request-addon` alive only while another PR tab remains open) inspects the
    /// active owner's tabs rather than tabs accumulated from previous threads.
    pub(crate) fn set_tabs(&mut self, tabs: RightPanelTabs) {
        self.tabs = tabs;
    }

    #[cfg(test)]
    pub(crate) fn addon_mounted_for_test(&self, id: &str) -> bool {
        self.addon_hosts.contains_key(id)
    }

    #[cfg(test)]
    pub(crate) fn addon_host_for_test(&self, id: &str) -> Option<Entity<web_panel::WebPanelHost>> {
        self.addon_hosts.get(id).cloned()
    }

    #[cfg(test)]
    pub(crate) fn owner_for_test(&self) -> Option<&conn_state::PanelOwner> {
        self.owner.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn parked_addon_host_for_test(
        &self,
        owner: &conn_state::PanelOwner,
        id: &str,
    ) -> Option<Entity<web_panel::WebPanelHost>> {
        self.parked_web_panels
            .get(owner)
            .and_then(|pages| pages.get(&RightPanelTab::Addon(id.to_owned())))
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn owner_addon_host_for_test(
        &self,
        owner: &conn_state::PanelOwner,
        id: &str,
    ) -> Option<Entity<web_panel::WebPanelHost>> {
        if self.owner.as_ref() == Some(owner) {
            self.addon_hosts.get(id).cloned()
        } else {
            self.parked_web_panels
                .get(owner)?
                .get(&RightPanelTab::Addon(id.to_owned()))
                .cloned()
        }
    }

    /// Reloads a mounted web-panel add-on in place if open.
    pub(crate) fn reload_addon(&mut self, id: &str, cx: &mut Context<'_, Self>) {
        if let Some(host) = self.addon_hosts.get(id) {
            host.update(cx, |panel, cx| panel.reload(cx));
        }
    }

    fn web_panel_context(&self) -> web_panel::WebPanelContext {
        let owner_key = match &self.owner {
            Some(owner) => page_owner_key(owner, self.page_scope),
            // A page that no thread owns is one profile's all the same.
            None => {
                let project = || self.project_id.as_ref().map(|id| format!("project:{id}"));
                let key = self.thread_id.clone().or_else(project);
                profile_key(
                    key.unwrap_or_else(|| "standalone".to_owned()),
                    self.page_scope,
                )
            }
        };
        web_panel::WebPanelContext {
            #[cfg(feature = "panel-api")]
            requests_scope: self.requests_scope.clone(),
            owner_key,
            // Exactly the environment `open_pull_request_code` checks a request against.
            environment_id: self.browser_owner_environment().map(str::to_owned),
            thread_id: self.thread_id.clone(),
            project_id: self.project_id.clone(),
            workspace_root: self.workspace_root.clone(),
            settings: None,
            mcp: self.web_panel_mcp_scope(),
        }
    }

    /// The shown owner's MCP scope, the same for every bridged panel.
    #[cfg(feature = "panel-mcp")]
    fn web_panel_mcp_scope(&self) -> web_panel::WebPanelMcpScope {
        let local_project = matches!(self.mcp_editor_scope, McpEditorScope::Project(_))
            && self.linked_environment.is_none();
        web_panel::WebPanelMcpScope {
            project_key: self.mcp_project_key.clone(),
            workspace_root: self
                .workspace_root
                .clone()
                .filter(|_| local_project && !self.folder_bound),
        }
    }

    #[cfg(not(feature = "panel-mcp"))]
    fn web_panel_mcp_scope(&self) -> web_panel::WebPanelMcpScope {
        web_panel::WebPanelMcpScope::default()
    }

    fn web_panel_context_for_addon(&self, id: &str) -> web_panel::WebPanelContext {
        let mut context = self.web_panel_context();
        context.settings =
            addons::find_addon(id, &self.addons).and_then(|a| a.manifest.settings.clone());
        context
    }

    fn sync_web_panel_contexts(&self, cx: &mut Context<'_, Self>) {
        for (id, host) in &self.addon_hosts {
            let ctx_copy = self.web_panel_context_for_addon(id);
            let serving = self.addon_serving_tab(id);
            host.update(cx, |host, cx| {
                host.set_context(ctx_copy, cx);
                host.set_serving_tab(serving, cx);
                #[cfg(feature = "panel-mcp")]
                host.bind_mcp_editor(
                    &self.mcp_editor_scope,
                    self.linked_environment.is_some(),
                    self.owner.as_ref().map(|o| o.environment.as_str()),
                    cx,
                );
            });
        }
    }

    /// The desktop tab of add-on `id`'s panel in the shown thread: used by its own agent.
    fn addon_serving_tab(&self, id: &str) -> Option<BrowserTabId> {
        self.owner
            .as_ref()
            .map(|owner| page_tab_id(owner, self.page_scope, id))
    }

    /// Sets the desktop tabs of each add-on's panel (one per thread that holds it) and hands
    /// their handles to the mounted panels.
    pub(crate) fn set_addon_preview_tabs(
        &mut self,
        tabs: HashMap<String, Vec<BrowserTabId>>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.addon_preview_tabs == tabs {
            return;
        }
        let ids: HashSet<String> = self
            .addon_preview_tabs
            .keys()
            .chain(tabs.keys())
            .cloned()
            .collect();
        self.addon_preview_tabs = tabs;
        for id in ids {
            self.attach_addon_preview(&id, cx);
        }
    }

    /// Gives add-on `id`'s mounted panel the handles of its desktop tabs.
    fn attach_addon_preview(&self, id: &str, cx: &mut Context<'_, Self>) {
        let Some(handles) = &self.preview_handles else {
            return;
        };
        let Some(addon) = self.addons.iter().find(|addon| addon.manifest.id == id) else {
            return;
        };
        let registered = self.addon_preview_tabs.get(id);
        let attach = |owner: &conn_state::PanelOwner,
                      host: &Entity<web_panel::WebPanelHost>,
                      cx: &mut Context<'_, Self>| {
            let tab = page_tab_id(owner, self.page_scope, id);
            let tabs = registered
                .filter(|tabs| tabs.contains(&tab))
                .map(|_| (tab, handles.get_or_create(tab)))
                .into_iter()
                .collect();
            host.update(cx, |page, cx| {
                page.set_preview_handles(tabs, addon.preview_policy(None), cx)
            });
        };
        if let (Some(owner), Some(host)) = (&self.owner, self.addon_hosts.get(id)) {
            attach(owner, host, cx);
        }
        let tab = RightPanelTab::Addon(id.to_owned());
        for (owner, pages) in &self.parked_web_panels {
            if let Some(host) = pages.get(&tab) {
                attach(owner, host, cx);
            }
        }
    }

    /// The resting URL, allowed origin and title of this owner's panel. A loopback panel
    /// gets its own origin when it mounts.
    pub(crate) fn addon_preview_facts(
        &self,
        owner: &conn_state::PanelOwner,
        id: &str,
        cx: &App,
    ) -> Option<(String, Option<String>, String)> {
        let host = if self.owner.as_ref() == Some(owner) {
            self.addon_hosts.get(id)
        } else {
            self.parked_web_panels
                .get(owner)
                .and_then(|pages| pages.get(&RightPanelTab::Addon(id.to_owned())))
        };
        if let Some(host) = host {
            let host = host.read(cx);
            return Some((
                host.resting_url(),
                host.origin(),
                host.preview_title().to_owned(),
            ));
        }
        let addon = self.addons.iter().find(|addon| addon.manifest.id == id)?;
        let url = addon.external_url().unwrap_or_default();
        let origin = addons::origin_of_url(&url);
        Some((url, origin, format!("{} (panel)", addon.manifest.name)))
    }

    /// Returns live WebMCP tools reported by mounted web-panel add-on hosts for `owner` (or the
    /// active owner when `None`).
    #[must_use]
    pub(crate) fn live_addon_tools(
        &self,
        owner: Option<&conn_state::PanelOwner>,
        cx: &App,
    ) -> HashMap<String, Vec<addons::PanelAddonTool>> {
        let mut out = HashMap::new();
        let use_active = owner.is_none() || owner == self.owner.as_ref();
        if use_active {
            for (id, host) in &self.addon_hosts {
                if let Some(tools) = host.read(cx).live_tools() {
                    out.insert(id.clone(), tools.to_vec());
                }
            }
        } else if let Some(owner) = owner
            && let Some(pages) = self.parked_web_panels.get(owner)
        {
            for (tab, host) in pages {
                if let RightPanelTab::Addon(id) = tab
                    && let Some(tools) = host.read(cx).live_tools()
                {
                    out.insert(id.clone(), tools.to_vec());
                }
            }
        }
        out
    }

    /// Lazily mounts a [`web_panel::WebPanelHost`] for discovered add-on `id` on first activation.
    fn ensure_addon_host(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Entity<web_panel::WebPanelHost>> {
        if let Some(host) = self.addon_hosts.get(id) {
            return Some(host.clone());
        }
        let addon = self
            .addons
            .iter()
            .find(|a| a.manifest.id == id && a.placeholder.is_none())?
            .clone();
        let tokens = self.tokens.clone();
        let context = self.web_panel_context_for_addon(id);
        let config = web_panel::WebPanelConfig::for_addon(&addon);
        let connection = self.web_panel_connection.clone();
        let orbit_tasks = Arc::clone(&self.orbit_tasks);
        let host = cx.new(|cx| {
            web_panel::WebPanelHost::new_with_host_runtime(
                config,
                tokens,
                context,
                connection,
                Some(orbit_tasks),
                self.card_clip.clone(),
                window,
                cx,
            )
        });
        let visible = self.surface_visible
            && !self.page_covered_by_task_agent(id)
            && (matches!(&self.tab, RightPanelTab::Addon(active_id) if active_id == id)
                || (id == addons::PULL_REQUEST_ADDON_ID
                    && self.tab == RightPanelTab::PullRequests));
        let serving = self.addon_serving_tab(id);
        let environment_id = self.environment_id.clone();
        host.update(cx, |panel, cx| {
            #[cfg(feature = "panel-mcp")]
            panel.bind_mcp_editor(
                &self.mcp_editor_scope,
                self.linked_environment.is_some(),
                self.owner.as_ref().map(|o| o.environment.as_str()),
                cx,
            );
            if let Some(environment_id) = environment_id {
                panel.set_environment(environment_id, cx);
            }
            panel.set_visible(visible, cx);
            panel.set_serving_tab(serving, cx);
        });
        self.subscribe_panel_events(&host, self.owner.clone(), id.to_owned(), window, cx);
        let surface = PanelSurface::Kind(RightPanelTab::Addon(id.to_owned()));
        if let Some(Some(Destination::Route { route })) = self.take_waiting(&surface) {
            host.update(cx, |host, cx| host.follow_route(route.as_str(), cx));
        }
        self.addon_hosts.insert(id.to_owned(), host.clone());
        self.attach_addon_preview(id, cx);
        Some(host)
    }

    fn subscribe_panel_events(
        &self,
        host: &Entity<web_panel::WebPanelHost>,
        owner: Option<conn_state::PanelOwner>,
        addon_id: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let scope = self.page_scope;
        cx.subscribe_in(
            host,
            window,
            move |this, host, event: &web_panel::WebPanelEvent, window, cx| match event {
                web_panel::WebPanelEvent::HostAction(
                    web_host_bridge::HostPanelAction::PullRequestDraft { unsent },
                ) => {
                    if !unsent && this.page_scope == scope {
                        this.ask_pull_request_again(owner.as_ref(), host, cx);
                    }
                }
                // Another profile is bound: what this page does is not for its tabs.
                _ if this.page_scope != scope => {}
                web_panel::WebPanelEvent::CallsFinished => this.trim_parked_web_panels(cx),
                web_panel::WebPanelEvent::PageChanged => {
                    // Another document, or one that an earlier Conn left.
                    this.ask_pull_request_again(owner.as_ref(), host, cx);
                    cx.emit(RightPanelEvent::BrowserNavChanged)
                }
                web_panel::WebPanelEvent::AddressChanged => {
                    cx.emit(RightPanelEvent::BrowserAddressChanged)
                }
                web_panel::WebPanelEvent::FocusRequested => {
                    cx.emit(RightPanelEvent::FocusAddonPanel {
                        owner: owner.clone(),
                        addon_id: addon_id.clone(),
                    });
                }
                #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
                web_panel::WebPanelEvent::OpenQuery(sql) => {
                    this.open_database_query(sql.clone(), window, cx);
                }
                #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
                web_panel::WebPanelEvent::OpenSource { file, line } => {
                    emit_open_source(file, *line, cx);
                }
                web_panel::WebPanelEvent::OpenTab { url, background } => {
                    let _ = window;
                    cx.emit(RightPanelEvent::OpenPanelBrowserTab {
                        owner: owner.clone(),
                        url: url.clone(),
                        background: *background,
                    });
                }
                web_panel::WebPanelEvent::HostAction(action) => {
                    let _ = window;
                    let moved = addon_id == addons::PULL_REQUEST_ADDON_ID
                        && this.pull_request_page_moved(owner.clone(), action, cx);
                    if !moved {
                        this.handle_web_panel_host_action(owner.clone(), action, cx);
                    }
                }
            },
        )
        .detach();
    }

    /// Runs one MCP add-on tool for a legacy MCP action: the legacy 90 s window, and a call that
    /// waits for a cold page runs only in the thread and project it was made in.
    #[cfg(feature = "panel-mcp")]
    pub(crate) fn invoke_mcp_addon_tool(
        &mut self,
        tool: &str,
        args: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>> {
        const LEGACY_MCP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
        let Some(host) = self.ensure_addon_host(addons::MCP_ADDON_ID, window, cx) else {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = tx.send(Err(format!(
                "Add-on panel '{}' is not installed.",
                addons::MCP_ADDON_ID
            )));
            return rx;
        };
        host.update(cx, |panel, cx| {
            panel.make_page_for_agent(cx);
            panel.invoke_tool_with(
                tool,
                args,
                LEGACY_MCP_TIMEOUT,
                web_panel::ToolCallContextScope::Bound,
                cx,
            )
        })
    }

    /// Tells the MCP add-on page, one way, that Conn could not prepare `tool` and called
    /// nothing. The text is fixed: no arguments, server details or error text reach the page.
    #[cfg(feature = "panel-mcp")]
    pub(crate) fn report_mcp_addon_preparation_failure(
        &mut self,
        tool: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(host) = self.ensure_addon_host(addons::MCP_ADDON_ID, window, cx) {
            host.update(cx, |panel, cx| {
                panel.make_page_for_agent(cx);
                panel.report_tool_error(tool, MCP_PREPARATION_FAILURE, cx);
            });
        }
    }

    /// Runs one MCP add-on tool for `owner`'s thread through that thread's own page: the shown
    /// page when `owner` is shown, else its page kept hidden in `context`. Nothing is selected,
    /// focused or shown, and the shown thread's page is never used for another thread.
    #[cfg(feature = "panel-mcp")]
    #[expect(
        clippy::too_many_arguments,
        reason = "the owner, its page context and the call travel together from one caller"
    )]
    pub(crate) fn invoke_owner_mcp_tool(
        &mut self,
        owner: &conn_state::PanelOwner,
        context: web_panel::WebPanelContext,
        tool: &str,
        args: serde_json::Value,
        timeout: std::time::Duration,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>> {
        match self.ensure_owner_web_panel(
            owner,
            &RightPanelTab::Addon(addons::MCP_ADDON_ID.into()),
            context,
            window,
            cx,
        ) {
            Ok(host) => host.update(cx, |panel, cx| {
                panel.make_page_for_agent(cx);
                panel.invoke_tool_with(
                    tool,
                    args,
                    timeout,
                    web_panel::ToolCallContextScope::Bound,
                    cx,
                )
            }),
            Err(error) => {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let _ = tx.send(Err(error));
                rx
            }
        }
    }

    /// As [`Self::report_mcp_addon_preparation_failure`], on `owner`'s own MCP page.
    #[cfg(feature = "panel-mcp")]
    pub(crate) fn report_owner_mcp_preparation_failure(
        &mut self,
        owner: &conn_state::PanelOwner,
        context: web_panel::WebPanelContext,
        tool: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Ok(host) = self.ensure_owner_web_panel(
            owner,
            &RightPanelTab::Addon(addons::MCP_ADDON_ID.into()),
            context,
            window,
            cx,
        ) {
            host.update(cx, |panel, cx| {
                panel.report_tool_error(tool, MCP_PREPARATION_FAILURE, cx);
            });
        }
    }

    /// Gets the same page that will be rendered when the user opens this owner's panel.
    pub(crate) fn ensure_owner_web_panel(
        &mut self,
        owner: &conn_state::PanelOwner,
        tab: &RightPanelTab,
        context: web_panel::WebPanelContext,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<Entity<web_panel::WebPanelHost>, String> {
        let shown = self.owner.as_ref() == Some(owner);
        let config = match tab {
            RightPanelTab::Addon(id) => {
                let unavailable = self
                    .addons
                    .iter()
                    .find(|a| a.manifest.id == *id)
                    .and_then(addons::PanelAddon::unavailable_reason);
                let missing = || {
                    unavailable
                        .clone()
                        .unwrap_or_else(|| format!("Add-on panel '{id}' is not installed."))
                };
                if shown {
                    return self.ensure_addon_host(id, window, cx).ok_or_else(missing);
                }
                let addon = self
                    .addons
                    .iter()
                    .find(|a| a.manifest.id == *id)
                    .ok_or_else(missing)?;
                if let Some(reason) = addon.unavailable_reason() {
                    return Err(reason);
                }
                web_panel::WebPanelConfig::for_addon(addon)
            }
            _ => return Err("Expected a web-based panel.".into()),
        };
        #[cfg(feature = "panel-mcp")]
        let scope = context
            .mcp
            .project_key
            .clone()
            .map_or(McpEditorScope::General, McpEditorScope::Project);
        let host = if let Some(host) = self
            .parked_web_panels
            .get(owner)
            .and_then(|pages| pages.get(tab))
        {
            host.update(cx, |host, cx| host.set_context(context, cx));
            host.clone()
        } else {
            // Parked hosts only receive their owning environment's connection when foregrounded
            // via `set_context`, preventing cross-environment connection leaks.
            let orbit_tasks = Arc::clone(&self.orbit_tasks);
            let host = cx.new(|cx| {
                web_panel::WebPanelHost::new_with_host_runtime(
                    config,
                    self.tokens.clone(),
                    context,
                    None,
                    Some(orbit_tasks),
                    self.card_clip.clone(),
                    window,
                    cx,
                )
            });
            host.update(cx, |page, cx| {
                page.set_environment(owner.environment.clone(), cx);
                page.set_visible(false, cx);
                if let RightPanelTab::Addon(id) = tab {
                    page.set_serving_tab(Some(page_tab_id(owner, self.page_scope, id)), cx);
                }
            });
            let addon_id = match tab {
                RightPanelTab::Addon(id) => id.clone(),
                _ => String::new(),
            };
            self.subscribe_panel_events(&host, Some(owner.clone()), addon_id, window, cx);
            let surface = PanelSurface::Kind(tab.clone());
            if let Some(Some(Destination::Route { route })) = self.take_waiting_of(owner, &surface)
            {
                host.update(cx, |host, cx| host.follow_route(route.as_str(), cx));
            }
            self.parked_web_panels
                .entry(owner.clone())
                .or_default()
                .insert(tab.clone(), host.clone());
            if let RightPanelTab::Addon(id) = tab {
                self.attach_addon_preview(id, cx);
            }
            host
        };
        // Every bridged host takes its MCP scope from its owner, whatever its panel id. The
        // owner's local folder is already filtered out of `context.mcp` for a linked owner.
        #[cfg(feature = "panel-mcp")]
        host.update(cx, |host, cx| {
            host.bind_mcp_editor(&scope, false, Some(&owner.environment), cx);
        });
        host.update(cx, |page, _| page.last_used = std::time::Instant::now());
        // The caller starts its tool or preview operation in this same update.
        let panel = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = panel.update(cx, |panel, cx| panel.trim_parked_web_panels(cx));
        });
        Ok(host)
    }

    /// Releases the least recently used idle pages mounted only for agents, above
    /// [`MAX_PARKED_WEB_PANELS`]. A page whose panel has a tab open in its thread stays: it is
    /// open, only hidden, and keeps running until its tab closes.
    pub(crate) fn trim_parked_web_panels(&mut self, cx: &mut App) {
        let disposable = || {
            self.parked_web_panels.iter().flat_map(|(owner, pages)| {
                pages
                    .iter()
                    .filter(|(_, host)| !host.read(cx).tab_open())
                    .map(move |(tab, host)| (owner, tab, host))
            })
        };
        let excess = disposable().count().saturating_sub(MAX_PARKED_WEB_PANELS);
        if excess == 0 {
            return;
        }
        let mut idle = Vec::new();
        for (owner, tab, host) in disposable() {
            let page = host.read(cx);
            if !page.busy() {
                idle.push((page.last_use(), owner.clone(), tab.clone()));
            }
        }
        idle.sort_unstable_by_key(|entry| entry.0);
        for (_, owner, tab) in idle.into_iter().take(excess) {
            self.drop_parked_web_panel(&owner, &tab, cx);
        }
    }

    pub(crate) fn drop_parked_web_panel(
        &mut self,
        owner: &conn_state::PanelOwner,
        tab: &RightPanelTab,
        cx: &mut App,
    ) {
        if let Some(pages) = self.parked_web_panels.get_mut(owner) {
            if let Some(host) = pages.remove(tab) {
                host.update(cx, |page, cx| page.tab_closed(cx));
            }
            if pages.is_empty() {
                self.parked_web_panels.remove(owner);
            }
        }
    }

    /// Gives a page that was put away what changed meanwhile.
    fn resume_page(&self, host: &Entity<web_panel::WebPanelHost>, cx: &mut Context<'_, Self>) {
        host.update(cx, |page, cx| {
            page.set_tokens(self.tokens.clone(), cx);
            if let Some(environment_id) = self.environment_id.clone() {
                page.set_environment(environment_id, cx);
            }
        });
    }

    fn switch_web_panels(
        &mut self,
        next: Option<&conn_state::PanelOwner>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.owner.as_ref() == next {
            return;
        }
        // Clear any unconsumed PR command/mode and per-owner tab list so thread A's state never
        // leaks into thread B when the right panel is closed or switches owners. Where the command
        // was going waits for thread A.
        self.requeue_pull_request();
        self.pr_addon_last_mode = None;
        self.in_flight_pr_transition = None;
        // Read the leaving thread's tabs as they go: its open panels park as open and keep
        // running hidden; pages mounted only for an agent park as disposable.
        let open_tabs = std::mem::take(&mut self.tabs);
        let mut pages = HashMap::new();
        pages.extend(
            self.addon_hosts
                .drain()
                .map(|(id, host)| (RightPanelTab::Addon(id), host)),
        );
        for (tab, host) in &pages {
            let open = surface_addon_id(tab).is_some_and(|id| addon_tab_open(&open_tabs, id));
            host.update(cx, |page, cx| {
                page.set_tab_open(open);
                page.set_visible(false, cx);
            });
        }
        if let Some(owner) = &self.owner
            && !pages.is_empty()
        {
            self.parked_web_panels.insert(owner.clone(), pages);
        }
        if let Some(pages) = next.and_then(|owner| self.parked_web_panels.remove(owner)) {
            for (tab, host) in pages {
                self.resume_page(&host, cx);
                if let RightPanelTab::Addon(id) = tab {
                    self.addon_hosts.insert(id, host);
                }
            }
        }
        self.trim_parked_web_panels(cx);
    }

    #[cfg(all(test, feature = "panel-mcp"))]
    pub(crate) fn mcp_scope_for_test(&self) -> &McpEditorScope {
        &self.mcp_editor_scope
    }

    #[cfg(all(test, feature = "panel-mcp"))]
    pub(crate) fn owner_mcp_host_for_test(&self, owner: &conn_state::PanelOwner) -> bool {
        self.parked_web_panels
            .get(owner)
            .is_some_and(|p| p.contains_key(&RightPanelTab::Addon(addons::MCP_ADDON_ID.into())))
    }

    /// Saves or selects the server a legacy MCP action names in the MCP store, without
    /// connecting, so the MCP add-on acts on it by id. A call wins over a server, as natively.
    /// A call that names no server leaves the panel's live choice alone.
    #[cfg(feature = "panel-mcp")]
    pub(crate) fn prepare_mcp_addon_action(
        &self,
        project_key: Option<&str>,
        selection: conn_mcp_client::disk::AgentSelectionPolicy,
        server: Option<conn_contract::AgentPanelMcpServer>,
        call: Option<conn_contract::AgentPanelMcpCall>,
    ) -> Result<addons::McpAddonAction, String> {
        let named = |name: Option<&String>| name.is_some_and(|name| !name.trim().is_empty());
        if let Some(call) = call.as_ref().filter(|call| !named(call.server.as_ref())) {
            conn_mcp_client::disk::verify_store_readable()?;
            return Ok(addons::McpAddonAction::Call {
                server_id: None,
                call: call.clone(),
            });
        }
        let resolved_key = project_key
            .map(str::to_owned)
            .or_else(|| self.mcp_project_key.clone())
            .ok_or_else(|| "MCP panel has no active environment owner.".to_owned())?;
        match (call, server) {
            (Some(call), _) => conn_mcp_client::disk::prepare_agent_call_server_on_disk(
                &resolved_key,
                selection,
                call.server.as_deref(),
            )
            .map(|server_id| addons::McpAddonAction::Call {
                server_id: Some(server_id),
                call,
            }),
            (None, Some(spec)) => {
                let spec = agent_mcp_server(spec);
                conn_mcp_client::disk::prepare_agent_server_on_disk(&resolved_key, selection, &spec)
                    .map(|server_id| addons::McpAddonAction::Connect { server_id })
            }
            (None, None) => Err("Missing MCP server or call.".to_owned()),
        }
    }

    /// Mounts the Database panel on first use with the latest theme tokens, owner, linked
    /// environment, and project context.
    #[cfg(feature = "panel-database")]
    fn ensure_database(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<DatabasePanel> {
        if let Some(database) = &self.database {
            return database.clone();
        }
        let tokens = self.tokens.clone();
        let database = cx.new(|cx| DatabasePanel::new(tokens, window, cx));
        let owner = self.owner.clone();
        let linked = self.linked_environment.clone();
        let project = self.project_id.clone();
        let root = self.workspace_root.clone();
        database.update(cx, |p, cx| {
            p.set_owner(owner);
            p.set_linked_environment(linked);
            p.set_project(project, root, cx);
            p.deliver_pending(cx);
        });
        self.database = Some(database.clone());
        database
    }

    /// Mounts the Diff panel on first use with the latest theme tokens, connection, workspace
    /// root, thread and visibility. It needs no window, so a turn-diff request can mount it.
    fn ensure_diff(&mut self, cx: &mut Context<'_, Self>) -> Entity<DiffPanel> {
        if let Some(diff) = &self.diff {
            return diff.clone();
        }
        let tokens = self.tokens.clone();
        let connection = self.connection.clone();
        let diff = cx.new(|_| DiffPanel::new(tokens, connection));
        cx.subscribe(
            &diff,
            |this, _, event: &diff::DiffPanelEvent, cx| match event {
                diff::DiffPanelEvent::Definition {
                    thread_id,
                    location,
                } => {
                    // Files opens the shown thread's checkout: a definition resolved in any other
                    // thread is never shown there.
                    if this
                        .owner
                        .as_ref()
                        .is_some_and(|owner| owner.thread == *thread_id)
                    {
                        cx.emit(RightPanelEvent::Definition(location.clone()));
                    }
                }
            },
        )
        .detach();
        let root = self.workspace_root.clone();
        let thread = self.thread_id.clone();
        let active = self.surface_visible && self.tab == RightPanelTab::Diff;
        diff.update(cx, |p, cx| {
            // Root before thread, as `set_context` hands them over.
            p.set_workspace_root(root, cx);
            p.set_thread(thread, cx);
            p.set_active(active, cx);
        });
        self.diff = Some(diff.clone());
        diff
    }

    /// Mounts the Device panel on first use with the latest theme tokens, connection, server
    /// config, thread, annotations and visibility.
    fn ensure_device(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<DevicePanel> {
        if let Some(device) = &self.device {
            return device.clone();
        }
        let tokens = self.tokens.clone();
        let device = cx.new(|cx| DevicePanel::new(tokens, self.card_clip.clone(), window, cx));
        cx.subscribe(&device, |_, _, _: &device::RefreshVirtualMachines, cx| {
            cx.emit(RightPanelEvent::RefreshVirtualMachines);
        })
        .detach();
        cx.subscribe(
            &device,
            |_, _, action: &annotations::AnnotationAction, cx| {
                cx.emit(RightPanelEvent::Annotation {
                    browser: None,
                    action: action.clone(),
                });
            },
        )
        .detach();
        let annotations = self.annotations.clone();
        let view = self.device_view();
        let fleet = self.device_fleet.clone();
        device.update(cx, |p, cx| {
            p.set_fleet(fleet, cx);
            if let Some((records, claimers, ready, moves)) = annotations {
                p.sync_annotations(records, claimers, ready, moves, cx);
            }
            p.set_view(view, cx);
        });
        self.device = Some(device.clone());
        device
    }

    /// Opens a SQL query handed over from another surface (e.g. the Laravel toolbar) in the
    /// Database panel when that feature is enabled.
    #[cfg(feature = "panel-web-toolbar")]
    fn open_database_query(
        &mut self,
        sql: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        #[cfg(feature = "panel-database")]
        {
            let database = self.ensure_database(window, cx);
            database.update(cx, |panel, cx| panel.set_agent_sql(sql, cx));
            cx.emit(RightPanelEvent::OpenTab(RightPanelTab::Database));
        }
        #[cfg(not(feature = "panel-database"))]
        let _ = (sql, window, cx);
    }

    /// Dispatches an agent-initiated action targeting an optional panel, mounting that panel
    /// on demand with `window`.
    pub(crate) fn dispatch_agent_action(
        &mut self,
        action: AgentPanelAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AgentPanelDispatch {
        match action {
            AgentPanelAction::DatabaseQuery { sql, connection } => {
                #[cfg(feature = "panel-database")]
                {
                    let database = self.ensure_database(window, cx);
                    AgentPanelDispatch::Database(
                        database.update(cx, |panel, cx| panel.run_agent_query(sql, connection, cx)),
                    )
                }
                #[cfg(not(feature = "panel-database"))]
                {
                    let _ = (sql, connection, window, cx);
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let _ = tx.send(Err(
                        "The Database panel is not enabled in this build.".to_owned()
                    ));
                    AgentPanelDispatch::Database(rx)
                }
            }
            AgentPanelAction::DatabaseQueueSql { owner, sql } => {
                #[cfg(feature = "panel-database")]
                {
                    let database = self.ensure_database(window, cx);
                    AgentPanelDispatch::Immediate(
                        database.update(cx, |panel, cx| panel.queue_sql(&owner, sql, cx)),
                    )
                }
                #[cfg(not(feature = "panel-database"))]
                {
                    let _ = (owner, sql, window, cx);
                    AgentPanelDispatch::Immediate(Err(
                        "The Database panel is not enabled in this build.".to_owned(),
                    ))
                }
            }
            AgentPanelAction::OpenDeclarativeBrowser { tab_id } => {
                if declarative_browser::is_enabled() {
                    let owner_key = self.declarative_owner_key();
                    let target_tab = tab_id.or(self.active_browser);
                    let panel = self.ensure_declarative_browser(window, cx);
                    if let Some(id) = target_tab {
                        panel.update(cx, |p, cx| p.select_tab(id, &owner_key, Some(window), cx));
                    }
                }
                AgentPanelDispatch::Immediate(Ok(()))
            }
            AgentPanelAction::OpenHostScreen { owner, node } => {
                let device = self.ensure_device(window, cx);
                AgentPanelDispatch::HostScreen(
                    device.update(cx, |panel, cx| panel.open_host_screen(&owner, &node, cx)),
                )
            }
        }
    }

    /// Points the Terminal at the shown thread: its machine, folder and the connection of its
    /// environment. The thread's own terminal session shows; other threads' sessions stay put.
    pub fn set_terminal_target(
        &mut self,
        target: terminal_target::TerminalTarget,
        connection: Option<Connection>,
        cx: &mut Context<'_, Self>,
    ) {
        self.terminal
            .update(cx, |p, cx| p.set_target(target, connection, cx));
    }

    /// The machine the shown thread's terminal runs on, for the tab title (`Terminal · agent`).
    pub fn terminal_machine(&self, cx: &App) -> Option<String> {
        self.terminal.read(cx).machine_label().map(str::to_owned)
    }

    /// The shown thread's panel owner, for what waits per thread (the Database query). Set it
    /// before [`Self::set_context`], so a waiting query never lands in another project.
    pub fn set_owner(&mut self, owner: Option<conn_state::PanelOwner>, cx: &mut Context<'_, Self>) {
        if self.owner != owner {
            self.context_dirty = true;
            // The pull request file was read for the caller's environment; another thread's
            // Diff shows its own scopes.
            if self.pull_request_code_return.take().is_some()
                && let Some(diff) = &self.diff
            {
                diff.update(cx, |p, cx| p.close_pull_request_diff(cx));
            }
        }
        self.switch_web_panels(owner.as_ref(), cx);
        self.owner = owner;
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |p, _| p.set_owner(self.owner.clone()));
        }
        // Web panel contexts are published by `set_context` immediately after `set_owner` +
        // `set_linked_environment`, so a restored MCP page never sees the previous thread's
        // project/workspace_root before its own tuple is in place.
    }

    /// The shown thread's linked environment (`None`: the primary), before its project is set,
    /// so a linked thread never gets this Mac's `.env` database.
    pub fn set_linked_environment(
        &mut self,
        environment: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.linked_environment != environment {
            self.context_dirty = true;
        }
        self.linked_environment = environment.clone();
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |p, _| p.set_linked_environment(environment));
        }
        #[cfg(not(feature = "panel-database"))]
        let _ = (environment, cx);
    }

    #[cfg(feature = "panel-mcp")]
    pub(crate) fn set_mcp_editor_scope(&mut self, scope: web_bridge::McpEditorScope) -> bool {
        let newly_bound_general =
            self.mcp_editor_scope == McpEditorScope::Unresolved && scope == McpEditorScope::General;
        let key = match &scope {
            McpEditorScope::Project(key) | McpEditorScope::Scratch(key) => Some(key.clone()),
            web_bridge::McpEditorScope::General | web_bridge::McpEditorScope::Unresolved => None,
        };
        if self.mcp_editor_scope != scope || self.mcp_project_key != key {
            self.context_dirty = true;
        }
        self.mcp_editor_scope = scope;
        if self.mcp_project_key != key {
            self.mcp_project_key = key;
            self.mcp_legacy_confirm = None;
            self.mcp_legacy_error = None;
        }
        newly_bound_general
    }

    #[cfg(feature = "panel-mcp")]
    pub(crate) fn refresh_shown_mcp_servers(&self, cx: &Context<'_, Self>) {
        if let Some(host) = self.addon_hosts.get(addons::MCP_ADDON_ID) {
            host.read(cx).refresh_mcp_servers(cx);
        }
    }

    /// A deleted thread's waiting Database query and remembered Remote Control screen go with it.
    pub fn forget_owner(&mut self, owner: &conn_state::PanelOwner, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |panel, _| panel.forget_owner(owner));
        }
        self.parked_web_panels.remove(owner);
        self.waiting.retain(|(of, ..)| of != owner);
        if self.owner.as_ref() == Some(owner) {
            self.addon_hosts.clear();
            self.pending_pr_command = None;
            self.pr_addon_last_mode = None;
            self.in_flight_pr_transition = None;
            self.tabs = RightPanelTabs::default();
        }
        if let Some(device) = &self.device {
            device.update(cx, |p, cx| p.forget_owner(owner, cx));
        }
    }

    /// The address browser tab `id` shows or will load, for saving the thread's layout.
    pub fn browser_address(&self, id: BrowserTabId, cx: &App) -> Option<String> {
        if declarative_browser::is_enabled() {
            let url = self
                .declarative_browser
                .as_ref()
                .and_then(|panel| panel.read(cx).tab_url(id, cx))
                .or_else(|| {
                    self.pending_browser_urls
                        .iter()
                        .find(|(tab, ..)| *tab == id)
                        .map(|(_, url, _)| url.clone())
                })?;
            return (!url.is_empty()).then_some(url);
        }
        let url = match self.browser(id) {
            Some(browser) => browser.read(cx).page_url(),
            None => self
                .pending_browser_urls
                .iter()
                .find(|(tab, ..)| *tab == id)
                .map(|(_, url, _)| url.clone())?,
        };
        (!url.is_empty()).then_some(url)
    }

    #[cfg(test)]
    pub(crate) fn declarative_browser_for_test(
        &self,
    ) -> Option<Entity<declarative_browser::DeclarativeBrowserPanel>> {
        self.declarative_browser.clone()
    }

    #[cfg(test)]
    pub(crate) fn browser_count_for_test(&self) -> usize {
        self.browsers.len()
    }

    #[cfg(test)]
    pub(crate) fn files_for_test(&self) -> Entity<FilesPanel> {
        self.files.clone()
    }

    #[cfg(all(test, feature = "panel-database"))]
    pub(crate) fn database_for_test(&self) -> Option<Entity<DatabasePanel>> {
        self.database.clone()
    }

    #[cfg(test)]
    pub(crate) fn pull_requests_mounted_for_test(&self) -> bool {
        self.pull_requests_opened
    }

    #[cfg(test)]
    pub(crate) fn diff_mounted_for_test(&self) -> bool {
        self.diff.is_some()
    }

    #[cfg(test)]
    pub(crate) fn device_mounted_for_test(&self) -> bool {
        self.device.is_some()
    }

    #[cfg(test)]
    pub(crate) fn device_for_test(&self) -> Option<&Entity<DevicePanel>> {
        self.device.as_ref()
    }

    /// The annotations the Browser and Device panels show.
    #[cfg(test)]
    pub(crate) fn annotations_for_test(&self) -> Vec<conn_state::AnnotationRecord> {
        self.annotations
            .as_ref()
            .map(|(records, _, _, _)| records.clone())
            .unwrap_or_default()
    }

    /// The claim holders' titles the Browser, Device and Files panels show.
    #[cfg(test)]
    pub(crate) fn annotation_claimers_for_test(&self) -> conn_state::ClaimerTitles {
        self.annotations
            .as_ref()
            .map(|(_, claimers, _, _)| claimers.clone())
            .unwrap_or_default()
    }

    /// Syncs the active project's live annotations into Browser, Device and Files (a drawn
    /// Mermaid chart's pins).
    pub fn set_annotations(
        &mut self,
        annotations: Vec<conn_state::AnnotationRecord>,
        claimers: conn_state::ClaimerTitles,
        project_ready: bool,
        moves: conn_annotations::MoveTargets,
        cx: &mut Context<'_, Self>,
    ) {
        self.annotations = Some((
            annotations.clone(),
            claimers.clone(),
            project_ready,
            moves.clone(),
        ));
        self.refresh_shown_browser(cx);
        self.files.update(cx, |files, cx| {
            files.sync_annotations(
                annotations.clone(),
                claimers.clone(),
                project_ready,
                moves.clone(),
                cx,
            );
        });
        if let Some(device) = &self.device {
            device.update(cx, |p, cx| {
                p.sync_annotations(annotations, claimers, project_ready, moves, cx);
            });
        }
    }

    /// Updates the live `conn-server` connection across every server-backed right-panel surface
    /// except Files and bundled web panels. Both take their owning-environment connection in
    /// [`Self::set_context`] (after `set_owner`), so cross-environment switches never clobber
    /// parked web panels or list the last thread's folder on a new server.
    pub fn set_connection(&mut self, connection: Option<Connection>, cx: &mut Context<'_, Self>) {
        if let Some(diff) = &self.diff {
            diff.update(cx, |p, cx| p.set_connection(connection.clone(), cx));
        }
        self.connection = connection;
        cx.notify();
    }

    /// Hands the fleet's Macs and VMs to Devices.
    pub fn set_device_fleet(&mut self, fleet: device::DeviceFleet, cx: &mut Context<'_, Self>) {
        if let Some(device) = &self.device {
            let fleet = fleet.clone();
            device.update(cx, |p, cx| p.set_fleet(fleet, cx));
        }
        self.device_fleet = fleet;
    }

    /// Whether the panel header's add menu is open.
    pub(crate) fn header_menu_open(&self) -> bool {
        self.add_menu_open
    }

    /// What the right panel's subsystems hold that an app reload would cut off: a live local
    /// shell, Database work (a running query, unsaved SQL, a failed save, a waiting query) and a
    /// live device or Mac screen stream. A panel that is not mounted holds nothing.
    pub(crate) fn busy_subsystems(&self, cx: &gpui_kit::App) -> BusySubsystems {
        #[cfg(feature = "panel-database")]
        let database_busy = self
            .database
            .as_ref()
            .is_some_and(|database| database.read(cx).has_active_or_unsaved_query());
        #[cfg(not(feature = "panel-database"))]
        let database_busy = false;
        BusySubsystems {
            live_local_pty: self.terminal.read(cx).has_live_local_pty(),
            database_busy,
            device_stream: self
                .device
                .as_ref()
                .is_some_and(|device| device.read(cx).has_active_stream()),
        }
    }

    /// The terminal view, which the shell also hosts as a bottom drawer under the chat.
    pub(crate) fn terminal_entity(&self) -> Entity<TerminalPanel> {
        self.terminal.clone()
    }

    /// Updates theme tokens across the tab strip and every right-panel surface.
    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens.clone();
        self.files
            .update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        if let Some(diff) = &self.diff {
            diff.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        self.terminal
            .update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        for host in self.addon_hosts.values() {
            host.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        if let Some(device) = &self.device {
            device.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        for (_, browser) in &self.browsers {
            browser.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        cx.notify();
    }

    /// The Conn server (Orbit environment) the thread runs on.
    pub fn set_environment(&mut self, environment_id: String, cx: &mut Context<'_, Self>) {
        if self.environment_id.as_deref() != Some(environment_id.as_str()) {
            self.context_dirty = true;
        }
        for host in self.addon_hosts.values() {
            host.update(cx, |host, cx| {
                host.set_environment(environment_id.clone(), cx);
            });
        }
        for (_, browser) in &self.browsers {
            browser.update(cx, |b, cx| b.set_environment(environment_id.clone(), cx));
        }
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| p.set_environment(environment_id.clone(), cx));
        }
        self.environment_id = Some(environment_id);
    }

    /// Names the project the browser history is kept under (the sidebar's project grouping: git
    /// clones share one key) and the host the environment runs on. Every browser tab, now and
    /// later, reads and feeds the history under them.
    pub fn set_browser_history_context(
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
        for (_, browser) in &self.browsers {
            browser.update(cx, |b, cx| {
                b.set_history_context(
                    self.history_project.clone(),
                    self.history_hostname.clone(),
                    cx,
                );
            });
        }
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| {
                p.set_history_context(
                    self.history_project.clone(),
                    self.history_hostname.clone(),
                    cx,
                );
            });
        }
    }

    #[cfg(feature = "panel-api")]
    pub(crate) fn set_api_scope(
        &mut self,
        scope: Option<conn_api_client::store::ApiProjectScope>,
        _cx: &mut Context<'_, Self>,
    ) {
        if self.requests_scope != scope {
            self.requests_scope = scope;
            self.context_dirty = true;
        }
    }

    /// The shown thread's folder binding, set before [`Self::set_context`]. `bound` (valid or
    /// not) keeps the bound folder out of the MCP scope, which only ever holds a project
    /// workspace. `refused` (an invalid binding) makes Files say so instead of waiting for a
    /// folder that never comes.
    pub fn set_thread_folder(&mut self, bound: bool, refused: bool, cx: &mut Context<'_, Self>) {
        if self.folder_bound != bound {
            self.folder_bound = bound;
            self.context_dirty = true;
        }
        self.files
            .update(cx, |files, cx| files.set_folder_refused(refused, cx));
    }

    /// Updates the active project, workspace root, and thread context.
    ///
    /// `files_connection` is the connection of the environment the shown thread lives on, so a
    /// linked thread reads its files from its own machine. Files gets it together with the
    /// folder, in one step.
    pub fn set_context(
        &mut self,
        project_id: Option<String>,
        workspace_root: Option<String>,
        files_connection: Option<Connection>,
        thread_id: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        let same_connection = match (&self.web_panel_connection, &files_connection) {
            (Some(a), Some(b)) => a.same_connection(b),
            (None, None) => true,
            _ => false,
        };
        if !self.context_dirty
            && self.project_id == project_id
            && self.workspace_root == workspace_root
            && self.thread_id == thread_id
            && same_connection
        {
            return;
        }
        self.context_dirty = false;
        if self.project_id != project_id || self.workspace_root != workspace_root {
            let key = project_id.clone();
            for_each_project_panel(self, key, workspace_root.clone(), cx);
        }
        self.project_id = project_id;
        self.web_panel_connection = files_connection.clone();
        for host in self.addon_hosts.values() {
            host.update(cx, |p, cx| p.set_connection(files_connection.clone(), cx));
        }
        self.files.update(cx, |files, cx| {
            files.set_source(files_connection, workspace_root.clone(), cx);
        });
        if self.workspace_root != workspace_root {
            self.workspace_root = workspace_root.clone();
            if let Some(diff) = &self.diff {
                diff.update(cx, |p, cx| p.set_workspace_root(workspace_root.clone(), cx));
            }
        }
        if self.thread_id != thread_id {
            self.files
                .update(cx, |files, cx| files.set_thread(thread_id.clone(), cx));
            self.thread_id = thread_id.clone();
            self.files
                .update(cx, |p, _| p.set_signing_thread(thread_id.clone()));
            if let Some(diff) = &self.diff {
                diff.update(cx, |p, cx| p.set_thread(thread_id.clone(), cx));
            }
        }
        if self.surface_visible
            && self.tab == RightPanelTab::Browser
            && let Some(browser) = self.active_browser_entity()
        {
            browser.update(cx, |b, cx| {
                b.set_annotator_owner(
                    self.browser_owner_environment(),
                    self.thread_id.as_deref(),
                    cx,
                )
            });
        }
        self.sync_web_panel_contexts(cx);
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |p, cx| p.deliver_pending(cx));
        }
        if let Some(panel) = &self.declarative_browser {
            let owner_key = self.declarative_owner_key();
            let thread = self.thread_id.clone();
            let project = self.project_id.clone();
            let workspace_root = self.workspace_root.clone();
            panel.update(cx, |p, cx| {
                p.set_annotator_environment(self.browser_owner_environment(), cx);
                p.set_context(owner_key, thread, project, workspace_root, cx);
            });
        }
        cx.notify();
    }

    /// The browser that shows gets the shown thread's project and annotations. Hidden ones,
    /// which may belong to other threads, get nothing: each script call reaches a live page.
    /// A hidden page catches up from its own thread's project when it shows again.
    fn refresh_shown_browser(&self, cx: &mut Context<'_, Self>) {
        if !self.surface_visible || self.tab != RightPanelTab::Browser {
            return;
        }
        if declarative_browser::is_enabled() {
            if let Some(panel) = &self.declarative_browser {
                let annotations = self.annotations.clone();
                panel.update(cx, |p, cx| {
                    if let Some((records, claimers, ready, moves)) = annotations {
                        p.sync_annotations(records, claimers, ready, moves, cx);
                    } else {
                        p.refresh_active_surface_context(cx);
                    }
                });
            }
            return;
        }
        let Some(browser) = self.active_browser_entity() else {
            return;
        };
        let (project, root) = (self.project_id.clone(), self.workspace_root.clone());
        let annotations = self.annotations.clone();
        browser.update(cx, |p, cx| {
            p.set_annotator_owner(
                self.browser_owner_environment(),
                self.thread_id.as_deref(),
                cx,
            );
            p.set_project(project, cx);
            p.set_workspace_root(root, cx);
            if let Some((annotations, claimers, ready, moves)) = annotations {
                p.sync_annotations(annotations, claimers, ready, moves, cx);
            }
        });
    }

    /// Points the Diff panel at one turn's checkpoint diff (`Turn n-1 → n`), or every turn when
    /// the run has no ordinal, and reveals `file_path` once it loads. The caller selects the Diff
    /// tab.
    pub fn open_turn_diff(
        &mut self,
        turn: Option<i64>,
        file_path: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        self.ensure_diff(cx)
            .update(cx, |p, cx| p.open_turn_diff(turn, file_path, cx));
    }

    /// Shows one revision-bound pull request file in the native Diff panel (`openPullRequestCode`
    /// from a bridged panel) and remembers the caller for [`Self::pull_request_code_back`].
    ///
    /// `sender` is the owner of the panel that sent it. The request must name that panel's own
    /// Conn Server environment and is read through that environment's connection; its project is
    /// the one the request names, never the shown thread's. Nothing is provisioned: no
    /// instance, checkout or worktree.
    ///
    /// # Errors
    ///
    /// Refuses an invalid payload, a request from a thread that is not shown, one naming
    /// another environment, or one whose environment is not connected. Nothing changes then.
    pub(crate) fn open_pull_request_code(
        &mut self,
        sender: Option<conn_state::PanelOwner>,
        target: &web_host_bridge::PullRequestCodeTarget,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), PullRequestCodeRefusal> {
        // Re-check what the bridge validated: test and in-process paths reach here too.
        target.validate().map_err(PullRequestCodeRefusal::Invalid)?;
        if sender.is_some() && sender != self.owner {
            return Err(PullRequestCodeRefusal::NotShown);
        }
        let sender_environment = sender
            .as_ref()
            .map(|owner| owner.environment.as_str())
            .or_else(|| self.browser_owner_environment());
        if sender_environment != Some(target.environment_id.as_str()) {
            return Err(PullRequestCodeRefusal::EnvironmentMismatch);
        }
        let (loader, threads) = self
            .pull_request_loaders()
            .ok_or(PullRequestCodeRefusal::NotConnected)?;
        let source = diff::PullRequestDiffSource {
            environment_id: target.environment_id.clone(),
            project_id: target.project_id.clone(),
            host: target.host.clone(),
            expected_account_id: target.expected_account_id.clone(),
            repository: target.repository.clone(),
            number: target.number,
            base_sha: target.base_sha.clone(),
            head_sha: target.head_sha.clone(),
            change_type: target.file.change_type,
            old_path: target.file.old_path.clone(),
            new_path: target.file.new_path.clone(),
            binary: target.file.binary,
        };
        let reviews = self.pull_request_review_client();
        self.ensure_diff(cx)
            .update(cx, |p, cx| {
                p.open_pull_request_review(source, loader, threads, cx)?;
                p.set_pull_request_review_client(reviews, cx);
                Ok(())
            })
            .map_err(|_: diff::InvalidPullRequestSource| {
                PullRequestCodeRefusal::Invalid("file paths do not match the change type")
            })?;
        // A second request while the first shows keeps the first caller to return to.
        let tab = match &self.pull_request_code_return {
            Some(previous) if self.tab == RightPanelTab::Diff => previous.tab.clone(),
            _ => self.tab.clone(),
        };
        self.pull_request_code_return = Some(PullRequestCodeReturn {
            owner: self.owner.clone(),
            tab,
            target: target.clone(),
        });
        self.refresh_pull_request_definitions(cx);
        self.set_tab_internal(RightPanelTab::Diff, false, cx);
        cx.emit(RightPanelEvent::OpenTab(RightPanelTab::Diff));
        cx.notify();
        Ok(())
    }

    /// The contents reader and review threads loader for the sending panel's environment, both
    /// on its live, authorized Conn Server connection.
    fn pull_request_loaders(
        &self,
    ) -> Option<(
        diff::PullRequestContentsLoader,
        Option<diff::PullRequestThreadsLoader>,
    )> {
        #[cfg(test)]
        if let Some(loader) = &self.pull_request_loader_for_test {
            return loader
                .clone()
                .map(|loader| (loader, self.pull_request_threads_for_test.clone()));
        }
        self.web_panel_connection.clone().map(|connection| {
            (
                diff::PullRequestContentsLoader::conn_server(connection.clone()),
                Some(diff::PullRequestThreadsLoader::conn_server(connection)),
            )
        })
    }

    /// Where the shown pull request file submits reviews: Orbit Hub's review route on the
    /// shared `conn-orbit` client. The Hub project is looked up from the pull request itself.
    fn pull_request_review_client(&self) -> Option<diff::PullRequestReviewClient> {
        #[cfg(test)]
        return self.pull_request_review_for_test.clone();
        #[cfg(not(test))]
        pull_request_review::HubReviews::live()
    }

    /// The threads a pull request file may resolve definitions in: the shown thread, when its
    /// project names a repository. Files opens only the shown thread's checkout and the pull
    /// request file closes when another thread shows, so no other thread is offered. The Diff
    /// panel uses it only when it is in the pull request's environment and bound to its
    /// repository, and Conn Server only answers for a checkout at the side's exact commit.
    fn pull_request_definition_candidates(&self) -> Vec<diff::DefinitionCandidate> {
        self.owner
            .iter()
            .filter(|_| self.owner_repository.is_some())
            .map(|owner| diff::DefinitionCandidate {
                environment_id: owner.environment.clone(),
                thread_id: owner.thread.clone(),
                repository: self.owner_repository.clone(),
            })
            .collect()
    }

    /// Hands the shown pull request file its definition lookup, on the sending panel's live,
    /// authorized Conn Server connection, and its candidate threads. Without a connection it gets
    /// none.
    fn refresh_pull_request_definitions(&mut self, cx: &mut Context<'_, Self>) {
        let Some(diff) = self.diff.clone() else {
            return;
        };
        if self.pull_request_code_return.is_none() {
            return;
        }
        #[cfg(test)]
        let lookup = self.pull_request_definitions_for_test.clone().or_else(|| {
            self.web_panel_connection
                .clone()
                .map(diff::PullRequestDefinitionLookup::conn_server)
        });
        #[cfg(not(test))]
        let lookup = self
            .web_panel_connection
            .clone()
            .map(diff::PullRequestDefinitionLookup::conn_server);
        let definitions = lookup.map(|lookup| diff::PullRequestDefinitions {
            lookup,
            candidates: self.pull_request_definition_candidates(),
        });
        diff.update(cx, |p, cx| p.set_pull_request_definitions(definitions, cx));
    }

    /// The shown thread's project repository identity. Set it after [`Self::set_owner`].
    pub fn set_owner_repository(
        &mut self,
        repository: Option<conn_contract::RepositoryIdentity>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.owner_repository == repository {
            return;
        }
        self.owner_repository = repository;
        self.refresh_pull_request_definitions(cx);
    }

    /// Leaves the pull request file and returns to the panel that opened it, on the same pull
    /// request, file and scroll position. A live caller page kept its own state and is only
    /// shown again; a page that was closed meanwhile is asked to reopen that pull request, file
    /// and scroll position.
    pub(crate) fn pull_request_code_back(&mut self, cx: &mut Context<'_, Self>) {
        let Some(back) = self.pull_request_code_return.take() else {
            return;
        };
        if let Some(diff) = &self.diff {
            diff.update(cx, |p, cx| p.close_pull_request_diff(cx));
        }
        if back.owner != self.owner {
            // Another thread is on screen now; its own panels stay as they are.
            cx.notify();
            return;
        }
        let tab = back.tab;
        if tab == RightPanelTab::PullRequests
            && !self.addon_hosts.contains_key(addons::PULL_REQUEST_ADDON_ID)
        {
            let target = &back.target;
            let args = serde_json::json!({
                "projectId": target.project_id,
                "host": target.host,
                "repository": target.repository,
                "number": target.number,
                "file": target.file.selected_path(),
                "line": target.line,
                "scrollTop": target.scroll_top,
            });
            self.dispatch_or_queue_pr_command(PrAddonMode::Detail, "open_pull_request", args, cx);
        }
        self.set_tab_internal(tab.clone(), false, cx);
        cx.emit(RightPanelEvent::OpenTab(tab));
        cx.notify();
    }

    /// Where Back from the pull request file goes, for tests.
    #[cfg(test)]
    pub(crate) fn pull_request_code_return_for_test(&self) -> Option<&PullRequestCodeReturn> {
        self.pull_request_code_return.as_ref()
    }

    /// Reads pull request contents through `loader` as the owning environment's connection, or
    /// (`None`) as if that environment were disconnected, for tests.
    #[cfg(test)]
    pub(crate) fn set_pull_request_loader_for_test(
        &mut self,
        loader: Option<diff::PullRequestContentsLoader>,
    ) {
        self.pull_request_loader_for_test = Some(loader);
    }

    /// Reads and changes review threads through `loader` as the owning environment's
    /// connection, for tests.
    #[cfg(test)]
    pub(crate) fn set_pull_request_threads_for_test(
        &mut self,
        loader: diff::PullRequestThreadsLoader,
    ) {
        self.pull_request_threads_for_test = Some(loader);
    }

    /// Submits pull request reviews through `client` instead of the live Orbit Hub, for tests.
    #[cfg(test)]
    pub(crate) fn set_pull_request_review_for_test(
        &mut self,
        client: diff::PullRequestReviewClient,
    ) {
        self.pull_request_review_for_test = Some(client);
    }

    /// A review client on `transport` through the app's real Hub adapter, for tests.
    #[cfg(test)]
    pub(crate) fn hub_reviews_over_for_test(
        transport: std::sync::Arc<dyn conn_desktop::orbit::HubTransport>,
    ) -> diff::PullRequestReviewClient {
        pull_request_review::HubReviews::over(transport)
    }

    /// Resolves pull request definitions through `lookup` as the owning environment's
    /// connection, for tests.
    #[cfg(test)]
    pub(crate) fn set_pull_request_definitions_for_test(
        &mut self,
        lookup: diff::PullRequestDefinitionLookup,
    ) {
        self.pull_request_definitions_for_test = Some(lookup);
    }

    /// Handles `action` as a bridged panel of `owner` sends it, for tests.
    #[cfg(test)]
    pub(crate) fn dispatch_host_action_from_for_test(
        &mut self,
        owner: Option<conn_state::PanelOwner>,
        action: &web_host_bridge::HostPanelAction,
        cx: &mut Context<'_, Self>,
    ) {
        self.handle_web_panel_host_action(owner, action, cx);
    }

    /// The Diff panel entity, for tests.
    #[cfg(test)]
    pub(crate) fn diff_for_test(&self) -> Option<Entity<DiffPanel>> {
        self.diff.clone()
    }

    /// The Diff panel's scope label and the file still waiting to be revealed, for tests.
    #[cfg(test)]
    pub(crate) fn diff_focus_state(&self, cx: &gpui_kit::App) -> Option<(String, Option<String>)> {
        self.diff.as_ref().map(|diff| diff.read(cx).focus_state())
    }

    /// Shows one Orbit task in Mission Control (the `orbit` add-on) via WebMCP. The caller
    /// selects its tab; a page not mounted yet gets the task when it mounts.
    pub fn open_task(&mut self, task_id: i64, cx: &mut Context<'_, Self>) {
        self.selected_task_id = Some(task_id);
        // The shown thread's task agent gives way to the task; another thread's stays with it.
        if self.page_covered_by_task_agent(addons::MISSION_CONTROL_ADDON_ID) {
            self.task_agent = None;
            cx.emit(RightPanelEvent::CloseTaskAgent);
        }
        if let Some(host) = self
            .addon_hosts
            .get(addons::MISSION_CONTROL_ADDON_ID)
            .cloned()
        {
            self.pending_open_task_id = None;
            show_task_in_mission_control(&host, task_id, self.mission_control_tools(), cx);
        } else {
            self.pending_open_task_id = Some(task_id);
        }
        self.sync_surface_visibility(cx);
        cx.notify();
    }

    /// The WebMCP tools Mission Control's registration lists.
    fn mission_control_tools(&self) -> Vec<addons::PanelAddonTool> {
        self.addons
            .iter()
            .find(|addon| addon.manifest.id == addons::MISSION_CONTROL_ADDON_ID)
            .map(|addon| addon.manifest.tools.clone())
            .unwrap_or_default()
    }

    /// Whether the inline task agent covers the shown thread's page of add-on `id`, which stays
    /// mounted underneath. An agent another thread opened covers nothing here.
    fn page_covered_by_task_agent(&self, id: &str) -> bool {
        self.task_agent
            .as_ref()
            .is_some_and(|agent| agent.covers(self.owner.as_ref(), id))
    }

    #[cfg(test)]
    pub(crate) fn selected_task_for_test(&self, _cx: &gpui_kit::App) -> Option<i64> {
        self.selected_task_id
    }

    #[cfg(test)]
    pub(crate) fn task_agent_open_for_test(&self) -> bool {
        self.task_agent.is_some()
    }

    #[cfg(test)]
    pub(crate) fn open_task_agent_for_test(&mut self, task_id: i64, cx: &mut Context<'_, Self>) {
        let action = web_host_bridge::HostPanelAction::OpenTaskAgent {
            environment_id: "env-a".to_owned(),
            thread_id: "t-agent".to_owned(),
            task_id: Some(task_id),
            agent_label: Some("Worker".to_owned()),
            agent_role: Some("coder".to_owned()),
        };
        let owner = self.owner.clone();
        self.handle_web_panel_host_action(owner, &action, cx);
    }

    /// Whether live surfaces may run: native CEF views only while the right panel is open and
    /// no GPUI overlay covers it; Device's screen whenever the panel is open, since an overlay
    /// only takes its keyboard focus.
    pub(crate) fn set_surface_visible(
        &mut self,
        visibility: SurfaceVisibility,
        cx: &mut Context<'_, Self>,
    ) {
        self.surface_visible = visibility.uncovered();
        self.panel_open = visibility.open;
        self.sync_surface_visibility(cx);
        self.show_waiting_line(cx);
        self.show_waiting_pull_request(cx);
    }

    /// Marks the line another Mac opened the shown file at. A panel that is closed or covered draws
    /// no file, so the line waits until it shows.
    fn show_waiting_line(&mut self, cx: &mut Context<'_, Self>) {
        if !self.surface_visible || self.tab != RightPanelTab::File {
            return;
        }
        let Some(path) = self.file.clone() else {
            return;
        };
        if let Some(Some(Destination::File {
            line: Some(line), ..
        })) = self.take_waiting(&PanelSurface::File(path))
        {
            let line = line.get().try_into().unwrap_or(usize::MAX);
            self.files
                .update(cx, |files, cx| files.reveal_line(line, cx));
        }
    }

    pub(crate) fn file_modifiers_changed(
        &self,
        modifiers: gpui_kit::Modifiers,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.surface_visible && self.tab == RightPanelTab::File {
            self.files.update(cx, |panel, cx| {
                panel.php_modifiers_changed(modifiers, window, cx)
            });
        }
    }

    /// How Device is shown, with the owner it is shown for: handed over in one step after
    /// [`Self::set_context`], so a thread switch never reconciles its Remote Control session
    /// against the next owner with the last thread's visibility.
    fn device_view(&self) -> device::DeviceView {
        let device_tab = self.tab == RightPanelTab::Device;
        device::DeviceView {
            owner: self.owner.clone(),
            shown: self.panel_open && device_tab,
            uncovered: self.surface_visible && device_tab,
        }
    }

    fn sync_surface_visibility(&mut self, cx: &mut Context<'_, Self>) {
        if !self.surface_visible || self.tab != RightPanelTab::File {
            self.files.update(cx, |files, cx| {
                files.cancel_reveal();
                files.cancel_hover(cx);
            });
        }
        let shows = |tab: RightPanelTab| self.surface_visible && self.tab == tab;
        let show_browser = shows(RightPanelTab::Browser);
        let show_diff = shows(RightPanelTab::Diff);
        for (id, browser) in &self.browsers {
            let show = show_browser && self.active_browser == Some(*id);
            browser.update(cx, |b, cx| b.set_visible(show, cx));
        }
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| p.set_visible(show_browser, cx));
        }
        if let Some(shown) = self.shown_browser()
            && self.browser(shown).is_some()
        {
            self.browsers_by_use.retain(|id| *id != shown);
            self.browsers_by_use.push(shown);
        }
        self.evict_parked_browsers(cx);
        self.refresh_shown_browser(cx);
        if let Some(device) = &self.device {
            let view = self.device_view();
            device.update(cx, |d, cx| d.set_view(view, cx));
        }
        for (id, host) in &self.addon_hosts {
            let is_pull_request = id == addons::PULL_REQUEST_ADDON_ID;
            let show = self.surface_visible
                && !self.page_covered_by_task_agent(id)
                && (matches!(&self.tab, RightPanelTab::Addon(active_id) if active_id == id)
                    || (is_pull_request && self.tab == RightPanelTab::PullRequests));
            host.update(cx, |p, cx| p.set_visible(show, cx));
        }
        // Diff loads only while shown, as in Conn.
        if let Some(diff) = &self.diff {
            diff.update(cx, |p, cx| p.set_active(show_diff, cx));
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_pr_command_for_test(&self) -> Option<&'static str> {
        self.pending_pr_command.as_ref().map(|(tool, _)| *tool)
    }

    /// Test helper: the queued pull-request command with its arguments.
    #[cfg(test)]
    pub(crate) fn pending_pr_command_args_for_test(
        &self,
    ) -> Option<(&'static str, serde_json::Value)> {
        self.pending_pr_command.clone()
    }

    /// Test helper: handles `action` as the shown thread's bridged panel sends it through
    /// `POST /conn/host-action`.
    #[cfg(test)]
    pub(crate) fn dispatch_host_action_for_test(
        &mut self,
        action: &web_host_bridge::HostPanelAction,
        cx: &mut Context<'_, Self>,
    ) {
        let owner = self.owner.clone();
        self.handle_web_panel_host_action(owner, action, cx);
    }

    #[cfg(test)]
    pub(crate) fn handle_pr_host_action_for_test(
        &mut self,
        inbox: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let action = if inbox {
            web_host_bridge::HostPanelAction::OpenPullRequestsInbox
        } else {
            web_host_bridge::HostPanelAction::OpenPullRequest {
                project_id: Some("proj-1".to_owned()),
                host: "github.com".to_owned(),
                repository: "nckrtl/conn".to_owned(),
                number: 709,
                url: "https://github.com/nckrtl/conn/pull/709".to_owned(),
            }
        };
        let owner = self.owner.clone();
        self.handle_web_panel_host_action(owner, &action, cx);
    }

    fn dispatch_or_queue_pr_command(
        &mut self,
        mode: PrAddonMode,
        tool: &'static str,
        args: serde_json::Value,
        cx: &mut Context<'_, Self>,
    ) {
        self.pr_addon_last_mode = Some(mode);
        self.pending_pr_command = None;
        if let Some(panel_host) = self.addon_hosts.get(addons::PULL_REQUEST_ADDON_ID).cloned() {
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            self.in_flight_pr_transition = Some(done_rx);
            panel_host.update(cx, |panel, cx| {
                let rx = panel.invoke_tool_with(
                    tool,
                    args,
                    web_panel::TOOL_CALL_TIMEOUT,
                    web_panel::ToolCallContextScope::Any,
                    cx,
                );
                cx.spawn(async move |_, _| {
                    let _ = rx.await;
                    let _ = done_tx.send(true);
                })
                .detach();
            });
        } else {
            self.pending_pr_command = Some((tool, args));
        }
    }

    /// Switches the active right-panel tab (opening it if not yet open), lazily spawning the
    /// terminal PTY on first visit. Browser shows the browser tab shown last, or a new one.
    pub fn set_tab(&mut self, tab: RightPanelTab, cx: &mut Context<'_, Self>) {
        self.set_tab_internal(tab, true, cx);
    }

    fn set_tab_internal(
        &mut self,
        tab: RightPanelTab,
        sync_pr_mode: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let tab = match tab {
            RightPanelTab::Addon(id) if id == addons::PULL_REQUEST_ADDON_ID => {
                RightPanelTab::PullRequests
            }
            other => other,
        };
        if tab == RightPanelTab::File {
            if let Some(document) = self.orbit_document.clone() {
                self.set_orbit_document(document, cx);
            } else if let Some(path) = self.file.clone() {
                self.set_file(path, cx);
            }
            return;
        }
        if tab == RightPanelTab::Browser {
            let surface = self.tabs.open(RightPanelTab::Browser);
            self.set_surface(&surface, cx);
            return;
        }
        self.tabs.activate(PanelSurface::Kind(tab.clone()));
        self.add_menu_open = false;
        if self.tab == RightPanelTab::File || tab == RightPanelTab::Files {
            self.files.update(cx, |p, cx| p.show_tree(cx));
        }
        let tab_changed = self.tab != tab;
        let is_terminal = tab == RightPanelTab::Terminal;
        self.tab = tab.clone();
        self.show_waiting_pull_request(cx);
        if sync_pr_mode
            && tab == RightPanelTab::PullRequests
            && self.pr_addon_last_mode.is_none()
            && !matches!(self.pending_pr_command, Some(("open_pull_request", _)))
        {
            self.pr_addon_last_mode = Some(PrAddonMode::Inbox);
        }
        if !tab_changed {
            cx.notify();
            return;
        }
        self.sync_surface_visibility(cx);
        if is_terminal {
            self.terminal.update(cx, |p, cx| p.ensure_started(cx));
        }
        cx.notify();
    }

    /// Asks the shown thread's Pull requests page to go where another Mac, or a restart, left its
    /// tab: a pull request or the inbox. The page refuses while it holds text that is not sent, which
    /// only it can tell, so the place waits here until the page went there. It is asked again when it
    /// says that its text is gone, and once it loaded or was taken over from an earlier Conn.
    fn show_waiting_pull_request(&mut self, cx: &mut Context<'_, Self>) {
        if !self.surface_visible || self.tab != RightPanelTab::PullRequests {
            return;
        }
        let (Some(owner), Some(page)) = (
            self.owner.clone(),
            self.addon_hosts.get(addons::PULL_REQUEST_ADDON_ID).cloned(),
        ) else {
            return;
        };
        let Some(place) = self.waiting_pull_request(&owner).cloned() else {
            return;
        };
        if let Some(asked) = &mut self.asked_to_follow
            && asked.page == page.entity_id()
        {
            asked.again = true;
            return;
        }
        let pull_request = match &place {
            Some(Destination::PullRequest {
                host,
                repository,
                number,
            }) => serde_json::json!({
                "projectId": self.project_id,
                "host": host,
                "repository": repository,
                "number": number,
            }),
            _ => serde_json::Value::Null,
        };
        self.asked_to_follow = Some(AskedToFollow {
            page: page.entity_id(),
            again: false,
        });
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        self.in_flight_pr_transition = Some(done_rx);
        let answer = page.update(cx, |page, cx| {
            page.invoke_tool_with(
                FOLLOW_TAB,
                serde_json::json!({ "pullRequest": pull_request }),
                web_panel::TOOL_CALL_TIMEOUT,
                web_panel::ToolCallContextScope::Any,
                cx,
            )
        });
        let scope = self.page_scope;
        cx.spawn(async move |this, cx| {
            let followed = answer
                .await
                .is_ok_and(|answer| answer.is_ok_and(|answer| answer["followed"] == true));
            let _ = done_tx.send(true);
            let _ = this.update(cx, |this, cx| {
                // Another profile's threads can have the same ids.
                if followed && this.page_scope == scope {
                    this.pull_request_followed(&owner, &place, page.entity_id());
                }
                let asked = this
                    .asked_to_follow
                    .take_if(|asked| asked.page == page.entity_id());
                if asked.is_some_and(|asked| asked.again) {
                    this.show_waiting_pull_request(cx);
                }
            });
        })
        .detach();
    }

    /// `page` of thread `owner` may do now what it refused, or could not be asked, when its tab went
    /// elsewhere or closed. An add-on without a pull request does nothing.
    fn ask_pull_request_again(
        &mut self,
        owner: Option<&conn_state::PanelOwner>,
        page: &Entity<web_panel::WebPanelHost>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(owner) = owner else {
            return;
        };
        if self.addon_host_of(owner, addons::PULL_REQUEST_ADDON_ID) != Some(page) {
            return;
        }
        if self.owner.as_ref() == Some(owner) {
            self.show_waiting_pull_request(cx);
        }
        cx.emit(RightPanelEvent::PullRequestMayClose {
            owner: owner.clone(),
        });
    }

    /// `page` of thread `owner` went to `place`, so that no longer waits. A later place still does.
    fn pull_request_followed(
        &mut self,
        owner: &conn_state::PanelOwner,
        place: &Option<Destination>,
        page: gpui_kit::EntityId,
    ) {
        if self.waiting_pull_request(owner) == Some(place) {
            self.forget_waiting(owner, &PanelSurface::Kind(RightPanelTab::PullRequests));
        }
        let shown = self.addon_hosts.get(addons::PULL_REQUEST_ADDON_ID);
        if shown.is_some_and(|shown| shown.entity_id() == page) {
            self.pr_addon_last_mode = Some(match place {
                Some(_) => PrAddonMode::Detail,
                None => PrAddonMode::Inbox,
            });
        }
    }

    /// Where the Pull requests tab of thread `owner` still has to go: `Some(None)` is the inbox.
    fn waiting_pull_request(&self, owner: &conn_state::PanelOwner) -> Option<&Option<Destination>> {
        let surface = PanelSurface::Kind(RightPanelTab::PullRequests);
        let mut waiting = self.waiting.iter();
        let (.., place) = waiting.find(|(of, waiting, _)| of == owner && *waiting == surface)?;
        Some(place)
    }

    /// Shows browser tab `id`, opening it if it is new.
    fn set_browser(&mut self, id: BrowserTabId, cx: &mut Context<'_, Self>) {
        self.tabs.activate(PanelSurface::Browser(id));
        self.add_menu_open = false;
        self.tab = RightPanelTab::Browser;
        self.active_browser = Some(id);
        if declarative_browser::is_enabled()
            && let Some(panel) = self.declarative_browser.clone()
        {
            let owner_key = self.declarative_owner_key();
            self.hand_over_queued_urls(&panel, cx);
            panel.update(cx, |p, cx| p.select_tab(id, &owner_key, None, cx));
        }
        self.sync_surface_visibility(cx);
        cx.notify();
    }

    /// Reveals `line` of the file tab now showing (or loading) and marks it in the source.
    pub fn reveal_line(&mut self, line: usize, cx: &mut Context<'_, Self>) {
        self.files.update(cx, |p, cx| p.reveal_line(line, cx));
    }

    #[cfg(feature = "automation")]
    pub(crate) fn spike_files_state(
        &self,
        window: &Window,
        cx: &gpui_kit::App,
    ) -> serde_json::Value {
        self.files.read(cx).spike_files_state(window, cx)
    }
    pub(crate) fn selected_source(
        &self,
        cx: &gpui_kit::App,
    ) -> Option<conn_contract::source::SourceSelection> {
        (self.tab == RightPanelTab::File)
            .then(|| self.files.read(cx).selected_source(cx))
            .flatten()
    }

    pub(crate) fn reveal_lines(
        &mut self,
        path: String,
        lines: conn_contract::source::SourceLines,
        excerpt: Option<String>,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        self.files
            .update(cx, |files, cx| files.reveal_lines(path, lines, excerpt, cx))
    }

    /// Shows the Files tree with the workspace folder `folder` expanded and selected (a link to
    /// a folder was clicked).
    pub fn reveal_folder(&mut self, folder: String, cx: &mut Context<'_, Self>) {
        self.files
            .update(cx, |files, cx| files.reveal_folder(folder, cx));
    }

    /// Shows the file at `path` (project-relative) as its own surface, as Conn's `file` tab.
    pub fn set_file(&mut self, path: String, cx: &mut Context<'_, Self>) {
        self.tabs.activate(PanelSurface::File(path.clone()));
        self.add_menu_open = false;
        self.tab = RightPanelTab::File;
        self.file = Some(path.clone());
        self.orbit_document = None;
        self.files.update(cx, |p, cx| p.show_preview_at(path, cx));
        self.sync_surface_visibility(cx);
        self.show_waiting_line(cx);
        cx.notify();
    }

    /// The diagram viewer that a Files Markdown block opened closed: the block draws inline
    /// again.
    pub(crate) fn diagram_viewer_closed(&mut self, cx: &mut Context<'_, Self>) {
        self.files
            .update(cx, |files, cx| files.diagram_viewer_closed(cx));
    }

    /// Shows the Orbit document `document` read-only in the file tab, reading it from Hub.
    pub fn set_orbit_document(
        &mut self,
        document: conn_state::OrbitDocumentRef,
        cx: &mut Context<'_, Self>,
    ) {
        self.tabs
            .activate(PanelSurface::OrbitDocument(document.clone()));
        self.add_menu_open = false;
        self.tab = RightPanelTab::File;
        self.orbit_document = Some(document.clone());
        self.files
            .update(cx, |files, cx| files.show_orbit_document(document, cx));
        self.sync_surface_visibility(cx);
        cx.notify();
    }

    /// Shows `surface`.
    pub fn set_surface(&mut self, surface: &PanelSurface, cx: &mut Context<'_, Self>) {
        match surface {
            // A file whose path could not be shared: never another tab's file in its place.
            PanelSurface::Kind(RightPanelTab::File) if self.tabs.tabs().contains(surface) => {
                self.tabs.activate(surface.clone());
                self.tab = RightPanelTab::File;
                self.file = None;
                self.orbit_document = None;
                self.sync_surface_visibility(cx);
                cx.notify();
            }
            PanelSurface::Kind(tab) => self.set_tab(tab.clone(), cx),
            PanelSurface::File(path) => self.set_file(path.clone(), cx),
            PanelSurface::Browser(id) => self.set_browser(*id, cx),
            PanelSurface::OrbitDocument(document) => self.set_orbit_document(document.clone(), cx),
        }
    }

    pub(crate) fn displayed_surface(
        &self,
        requested: PanelSurface,
        tabs: &[(TabId, PanelSurface)],
        cx: &gpui_kit::App,
    ) -> PanelSurface {
        if matches!(requested, PanelSurface::File(_))
            && let Some(held) = self.files.read(cx).held_file()
            && let Some((_, tab)) = tabs.iter().find(|(_, tab)| matches!(tab, PanelSurface::File(path) if file_path::split_line_suffix(path).0 == held))
        {
            return tab.clone();
        }
        requested
    }

    /// The active surface.
    #[must_use]
    pub fn surface(&self) -> PanelSurface {
        if self.tab == RightPanelTab::File
            && let Some(document) = &self.orbit_document
        {
            return PanelSurface::OrbitDocument(document.clone());
        }
        match (&self.tab, &self.file, self.active_browser) {
            (RightPanelTab::File, Some(path), _) => PanelSurface::File(path.clone()),
            (RightPanelTab::Browser, _, Some(id)) => PanelSurface::Browser(id),
            (tab, _, _) => PanelSurface::Kind(tab.clone()),
        }
    }

    /// Forgets what a tab the shell closed showed; a browser tab's Chromium view closes with it. The
    /// shell's own tabs ([`Self::set_tabs`]) are without it already.
    pub fn close_surface(&mut self, surface: &PanelSurface, cx: &mut Context<'_, Self>) {
        self.drop_closed_web_panel(surface, cx);
        self.drop_browser(surface, cx);
        self.release_closed_file(surface, cx);
        cx.notify();
    }

    fn drop_closed_web_panel(&mut self, surface: &PanelSurface, cx: &mut Context<'_, Self>) {
        if let PanelSurface::Kind(RightPanelTab::Addon(id)) = surface {
            if id == addons::MISSION_CONTROL_ADDON_ID {
                self.selected_task_id = None;
                self.pending_open_task_id = None;
            }
            if self.page_covered_by_task_agent(id) {
                self.task_agent = None;
                cx.emit(RightPanelEvent::CloseTaskAgent);
            }
        }
        let is_pr_surface = matches!(surface, PanelSurface::Kind(RightPanelTab::PullRequests))
            || matches!(
                surface,
                PanelSurface::Kind(RightPanelTab::Addon(id)) if id == addons::PULL_REQUEST_ADDON_ID
            );
        let host = if is_pr_surface {
            let other_pr_open = self.tabs.tabs().iter().any(|open| {
                matches!(open, PanelSurface::Kind(RightPanelTab::PullRequests))
                    || matches!(
                        open,
                        PanelSurface::Kind(RightPanelTab::Addon(id))
                            if id == addons::PULL_REQUEST_ADDON_ID
                    )
            });
            if other_pr_open {
                None
            } else {
                self.pending_pr_command = None;
                self.pr_addon_last_mode = None;
                self.in_flight_pr_transition = None;
                self.addon_hosts.remove(addons::PULL_REQUEST_ADDON_ID)
            }
        } else {
            match surface {
                PanelSurface::Kind(RightPanelTab::Addon(id)) => self.addon_hosts.remove(id),
                _ => None,
            }
        };
        if let Some(host) = host {
            host.update(cx, |page, cx| page.tab_closed(cx));
        }
    }

    pub(crate) fn release_closed_file(&mut self, tab: &PanelSurface, cx: &mut Context<'_, Self>) {
        if let PanelSurface::OrbitDocument(document) = tab {
            if self.orbit_document.as_ref() == Some(document) {
                self.orbit_document = None;
            }
            self.files.update(cx, |files, cx| {
                files.release_closed_orbit_document(document, cx)
            });
        }
        if let PanelSurface::File(path) = tab {
            self.files.update(cx, |files, cx| {
                files.release_closed_file(file_path::split_line_suffix(path).0, cx)
            });
        }
    }

    /// Closes an open tab if more than one tab is open, activating an adjacent tab if needed.
    pub fn close_tab(&mut self, id: &TabId, cx: &mut Context<'_, Self>) {
        if self.tabs.tabs().len() <= 1 {
            return;
        }
        let Some(surface) = self.tabs.surface(id).cloned() else {
            return;
        };
        if let Some(closed) = self.tabs.close_id(id) {
            self.drop_closed_web_panel(&surface, cx);
            self.drop_browser(&surface, cx);
            self.release_closed_file(&surface, cx);
            if let Some(next) = closed.activated {
                self.set_surface(&next, cx);
            }
            cx.notify();
        }
    }

    /// The add menu's choice: Browser adds a new tab, other kinds show their one tab.
    fn add_tab(&mut self, tab: RightPanelTab, cx: &mut Context<'_, Self>) {
        let surface = self.tabs.add(tab);
        self.set_surface(&surface, cx);
    }

    /// Returns the currently active right-panel tab.
    #[must_use]
    pub fn tab(&self) -> RightPanelTab {
        self.tab.clone()
    }

    /// Returns the list of currently open right-panel tabs.
    #[must_use]
    pub fn open_tabs(&self) -> &[PanelSurface] {
        self.tabs.tabs()
    }

    /// The titles of browser tabs `ids`, for the tab strip.
    #[must_use]
    pub fn browser_titles(
        &self,
        ids: impl IntoIterator<Item = BrowserTabId>,
        cx: &App,
    ) -> Vec<(BrowserTabId, String)> {
        ids.into_iter()
            .map(|id| (id, self.browser_tab_title(id, cx)))
            .collect()
    }

    /// Renders the 44px header tab strip (`RightPanelTabs`), suitable for mounting either
    /// inside [`RightPanel::render`] or directly in the shell's glass header row.
    pub fn render_tabs(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let entity = cx.entity();
        let callbacks = PanelHeaderCallbacks {
            on_select_tab: {
                let entity = entity.clone();
                Rc::new(move |id: TabId, _, cx| {
                    entity.update(cx, |this, cx| {
                        if this.tabs.select(&id)
                            && let Some(surface) = this.tabs.active().cloned()
                        {
                            this.set_surface(&surface, cx);
                        }
                    });
                })
            },
            on_close_tab: Some({
                let entity = entity.clone();
                Rc::new(move |id: TabId, _, cx| {
                    entity.update(cx, |this, cx| this.close_tab(&id, cx));
                })
            }),
            on_move_tab: Rc::new({
                let entity = entity.clone();
                move |id, onto, _, cx| {
                    entity.update(cx, |this, cx| {
                        let place = this.tabs.ids().position(|tab| *tab == onto);
                        if let Some(place) = place {
                            this.tabs.move_tab(&id, place);
                            cx.notify();
                        }
                    });
                }
            }),
            on_toggle_add_menu: {
                let entity = entity.clone();
                Rc::new(move |_, cx| {
                    entity.update(cx, |this, cx| {
                        this.add_menu_open = !this.add_menu_open;
                        cx.notify();
                    });
                })
            },
            on_add_tab: {
                let entity = entity.clone();
                Rc::new(move |tab, _, cx| {
                    entity.update(cx, |this, cx| this.add_tab(tab, cx));
                })
            },
            on_toggle_maximize: {
                let entity = entity.clone();
                Rc::new(move |_, cx| {
                    entity.update(cx, |this, cx| {
                        this.maximized = !this.maximized;
                        cx.notify();
                    });
                })
            },
            on_toggle_panel: Rc::new(move |_, cx| {
                entity.update(cx, |this, cx| {
                    this.add_menu_open = false;
                    cx.notify();
                });
            }),
            on_open_sidebar: Rc::new(|_, _| {}),
            on_open_settings: Rc::new(|_, _| {}),
        };

        let tabs = self.tabs.identified();
        let tabs: Vec<_> = tabs.map(|(id, tab)| (id.clone(), tab.clone())).collect();
        let active = self.displayed_surface(self.surface(), &tabs, cx);
        let browser_titles = self.browser_titles(self.tabs.browser_ids(), cx);
        let terminal_machine = self.terminal_machine(cx);
        let mut available_tabs: Vec<RightPanelTab> =
            RightPanelTab::MENU_ORDER.into_iter().collect();
        for addon in self.addons.iter() {
            available_tabs.push(RightPanelTab::Addon(addon.manifest.id.clone()));
        }
        render_panel_header(
            PanelHeaderProps {
                open_tabs: &tabs,
                browser_titles: &browser_titles,
                active_tab: self.tabs.id_of(&active),
                tab_bar: &self.tab_bar,
                room: None,
                maximized: self.maximized,
                owns_window_leading_edge: false,
                panel_open: true,
                add_menu_open: self.add_menu_open,
                available_tabs: &available_tabs,
                addons: &self.addons,
                has_project: true,
                terminal_machine: terminal_machine.as_deref(),
                route_switcher: None,
                tokens: &self.tokens,
            },
            callbacks,
        )
        .into_any_element()
    }
}

impl Render for RightPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        #[cfg(test)]
        crate::render_stats::rendered(|c| &mut c.right_panel);
        if self.tab == RightPanelTab::Terminal {
            self.terminal.update(cx, |p, cx| p.ensure_started(cx));
        }

        let card_bg = to_hsla(chrome::card_solid_fill(&self.tokens));
        let divider = to_hsla(self.tokens.shell_divider);
        // During an update handover no Chromium surface mounts until the old process exits.
        let deferred = self.deferred_web_surface();
        let body: AnyElement = if let Some(placeholder) = deferred {
            placeholder
        } else {
            match &self.tab {
                RightPanelTab::File if self.file.is_none() && self.orbit_document.is_none() => {
                    chrome::empty_state(
                        &self.tokens,
                        "This file opens only on the Mac that opened it.",
                    )
                    .into_any_element()
                }
                RightPanelTab::Files | RightPanelTab::File => self.files.clone().into_any_element(),
                RightPanelTab::Diff => {
                    let diff = self.ensure_diff(cx).into_any_element();
                    match self.render_pull_request_code_back(cx) {
                        Some(bar) => v_flex()
                            .size_full()
                            .min_h_0()
                            .child(bar)
                            .child(div().flex_1().min_h_0().child(diff))
                            .into_any_element(),
                        None => diff,
                    }
                }
                RightPanelTab::Terminal => {
                    // Its insets count from the painted card, so it covers the card's edge too.
                    let edge = if self.chrome {
                        0.0
                    } else {
                        crate::shell::CARD_EDGE_PX
                    };
                    div()
                        .relative()
                        .size_full()
                        .child(
                            div()
                                .absolute()
                                .inset(px(-edge))
                                .child(self.terminal.clone()),
                        )
                        .into_any_element()
                }
                RightPanelTab::Browser => {
                    if declarative_browser::is_enabled() {
                        self.ensure_declarative_browser(window, cx)
                            .into_any_element()
                    } else {
                        match self.active_browser {
                            Some(id) => self.ensure_browser(id, window, cx).into_any_element(),
                            None => div().into_any_element(),
                        }
                    }
                }
                #[cfg(feature = "panel-database")]
                RightPanelTab::Database => self.ensure_database(window, cx).into_any_element(),
                #[cfg(not(feature = "panel-database"))]
                RightPanelTab::Database => chrome::empty_state(
                    &self.tokens,
                    "The Database panel is not enabled in this build.",
                )
                .into_any_element(),
                RightPanelTab::PullRequests => self.render_pull_request_surface(true, window, cx),
                RightPanelTab::Device => self.ensure_device(window, cx).into_any_element(),
                RightPanelTab::Addon(id) => {
                    let id = id.clone();
                    if id == addons::PULL_REQUEST_ADDON_ID {
                        self.render_pull_request_surface(true, window, cx)
                    } else {
                        self.render_addon_surface(&id, window, cx)
                    }
                }
            }
        };

        let surface_label = header::panel_tab_label(&self.tab, &self.addons).to_owned();
        let surface_ax_id = gpui_kit::SharedString::from(format!(
            "panel.surface.{}",
            match &self.tab {
                RightPanelTab::Addon(id) => format!("addon.{id}"),
                _ => surface_label.to_ascii_lowercase().replace(' ', "-"),
            }
        ));
        let wrapped_body = div()
            .id(gpui_kit::SharedString::from(format!(
                "right-panel-surface-{surface_label}"
            )))
            .a11y(gpui_kit::Role::TabPanel, surface_ax_id, surface_label)
            .flex_1()
            .min_h_0()
            .w_full()
            .child(body);

        if !self.chrome {
            return v_flex()
                .size_full()
                .children(self.render_mcp_legacy_recovery_banner(cx))
                .child(wrapped_body);
        }
        v_flex()
            .size_full()
            .bg(card_bg)
            .child(self.render_tabs(cx))
            .child(div().w_full().h(px(1.0)).bg(divider))
            .children(self.render_mcp_legacy_recovery_banner(cx))
            .child(wrapped_body)
    }
}

impl RightPanel {
    /// Renders a trusted local-only recovery banner above the packaged `mcp-addon` surface when
    /// unassigned legacy raw-key servers exist for the shown project. Shows only a neutral count
    /// and destination; never reachable by agents.
    fn render_mcp_legacy_recovery_banner(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        #[cfg(not(feature = "panel-mcp"))]
        {
            let _ = cx;
            None
        }
        #[cfg(feature = "panel-mcp")]
        {
            let is_mcp_surface = matches!(&self.tab, RightPanelTab::Addon(id) if id == addons::MCP_ADDON_ID)
                && matches!(
                    addons::current_mcp_addon_route(&self.addons),
                    addons::McpAddonRoute::Ready(_)
                );
            if !is_mcp_surface {
                return None;
            }
            let owner = self.owner.clone()?;
            let raw_pid = self.project_id.clone()?;
            let scoped_key = self.mcp_project_key.clone()?;
            let count = conn_mcp_client::disk::unclaimed_legacy_server_count(
                &owner.environment,
                &raw_pid,
                &scoped_key,
            )?;
            let target = (owner.clone(), raw_pid.clone(), scoped_key);
            let confirming = self.mcp_legacy_confirm.as_ref() == Some(&target);
            let label = format!(
                "{count} legacy saved MCP server{} found for {raw_pid} — assign to {}?",
                if count == 1 { "" } else { "s" },
                owner.environment
            );
            let border = to_hsla(self.tokens.shell_divider);
            let fg = to_hsla(self.tokens.foreground);
            let muted = to_hsla(self.tokens.muted_foreground);

            let mut actions = h_flex().items_center().gap_2();
            if confirming {
                actions = actions
                    .child(
                        div()
                            .id("mcp-legacy-confirm")
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(fg)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let (expected_owner, expected_raw, expected_scoped) =
                                    target.clone();
                                if this.owner.as_ref() != Some(&expected_owner)
                                    || this.project_id.as_deref() != Some(expected_raw.as_str())
                                    || this.mcp_project_key.as_deref()
                                        != Some(expected_scoped.as_str())
                                {
                                    this.mcp_legacy_confirm = None;
                                    cx.notify();
                                    return;
                                }
                                match conn_mcp_client::disk::assign_legacy_project_on_disk(
                                    &expected_owner.environment,
                                    &expected_raw,
                                    &expected_scoped,
                                ) {
                                    Ok(true) => {
                                        this.mcp_legacy_confirm = None;
                                        this.mcp_legacy_error = None;
                                        if let Some(host) =
                                            this.addon_hosts.get(addons::MCP_ADDON_ID).cloned()
                                        {
                                            host.update(cx, |panel, cx| {
                                                panel.refresh_mcp_servers(cx);
                                            });
                                        }
                                        this.sync_web_panel_contexts(cx);
                                    }
                                    Ok(false) => {
                                        this.mcp_legacy_confirm = None;
                                    }
                                    Err(err) => {
                                        this.mcp_legacy_confirm = None;
                                        this.mcp_legacy_error = Some(err);
                                    }
                                }
                                cx.notify();
                            }))
                            .child("Confirm assign"),
                    )
                    .child(
                        div()
                            .id("mcp-legacy-cancel")
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(muted)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.mcp_legacy_confirm = None;
                                this.mcp_legacy_error = None;
                                cx.notify();
                            }))
                            .child("Cancel"),
                    );
            } else {
                let target_start = target;
                actions = actions.child(
                    div()
                        .id("mcp-legacy-assign")
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(fg)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.mcp_legacy_confirm = Some(target_start.clone());
                            this.mcp_legacy_error = None;
                            cx.notify();
                        }))
                        .child("Assign to this environment"),
                );
            }

            let mut banner = v_flex()
                .w_full()
                .px_3()
                .py_2()
                .gap_1()
                .border_b_1()
                .border_color(border)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().text_xs().text_color(fg).child(label))
                        .child(actions),
                );
            if let Some(err) = &self.mcp_legacy_error {
                banner = banner.child(div().text_xs().text_color(muted).child(err.clone()));
            }
            Some(banner.into_any_element())
        }
    }
}

impl RightPanel {
    /// The Back strip over a pull request file opened by `openPullRequestCode`.
    fn render_pull_request_code_back(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        let back = self.pull_request_code_return.as_ref()?;
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let border = to_hsla(self.tokens.shell_divider);
        let label = format!("Back to PR #{}", back.target.number);
        let file = back.target.file.selected_path().to_owned();
        Some(
            h_flex()
                .id("diff-pull-request-back-bar")
                .a11y_group(
                    "diff.pull-request",
                    format!("Pull request #{}", back.target.number),
                )
                .w_full()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(border)
                .child(
                    div()
                        .id("diff-pull-request-back")
                        .test_support()
                        .a11y_button("diff.pull-request.back", label.clone())
                        .cursor_pointer()
                        .text_color(fg)
                        .child(format!("\u{2190} {label}"))
                        .on_click(cx.listener(|this, _, _, cx| this.pull_request_code_back(cx))),
                )
                .child(div().min_w_0().truncate().text_color(muted).child(file))
                .into_any_element(),
        )
    }
}

/// Handles host actions from bridged web panels, whatever their panel id.
impl RightPanel {
    /// Opens a specific pull request detail page inside the unified `Pull requests` panel,
    /// dispatching or queuing `open_pull_request` and activating `RightPanelTab::PullRequests`.
    pub(crate) fn open_pull_request(
        &mut self,
        project_id: Option<String>,
        host: Option<String>,
        repository: String,
        number: i64,
        url: String,
        cx: &mut Context<'_, Self>,
    ) {
        let args = serde_json::json!({
            "projectId": project_id,
            "host": host,
            "repository": repository,
            "number": number,
            "url": url,
        });
        let host = host.or_else(|| Some(url::Url::parse(&url).ok()?.host_str()?.to_owned()));
        let shown = host.zip(u64::try_from(number).ok());
        let shown =
            shown.and_then(|(host, number)| Destination::pull_request(&host, &repository, number));
        self.leave_waiting_pull_request();
        self.dispatch_or_queue_pr_command(PrAddonMode::Detail, "open_pull_request", args, cx);
        self.set_tab_internal(RightPanelTab::PullRequests, false, cx);
        cx.emit(RightPanelEvent::OpenTab(RightPanelTab::PullRequests));
        self.report_pull_request(shown, cx);
    }

    /// Keeps where the queued command of the shown thread's Pull requests page was going, for when
    /// the thread shows again.
    fn requeue_pull_request(&mut self) {
        let Some((tool, args)) = self.pending_pr_command.take() else {
            return;
        };
        let place = match tool {
            "open_inbox" => None,
            "open_pull_request" => match pull_request_of(&args) {
                Some(shown) => Some(shown),
                None => return,
            },
            _ => return,
        };
        let surface = PanelSurface::Kind(RightPanelTab::PullRequests);
        if let Some(owner) = self.owner.clone()
            && !self
                .waiting
                .iter()
                .any(|(of, waiting, _)| *of == owner && *waiting == surface)
        {
            self.waiting.push((owner, surface, place));
        }
    }

    /// The shown thread's Pull requests tab went to `shown`, or to its inbox.
    fn report_pull_request(&self, shown: Option<Destination>, cx: &mut Context<'_, Self>) {
        if let Some(owner) = self.owner.clone() {
            cx.emit(RightPanelEvent::PullRequestShown { owner, shown });
        }
    }

    /// The user moved within the Pull requests page of thread `owner`: it is there already, so
    /// nothing is sent back to it. Whether `action` was such a move.
    fn pull_request_page_moved(
        &mut self,
        owner: Option<conn_state::PanelOwner>,
        action: &web_host_bridge::HostPanelAction,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let (mode, shown) = match action {
            web_host_bridge::HostPanelAction::OpenPullRequest {
                host,
                repository,
                number,
                ..
            } => {
                let number = u64::try_from(*number).ok();
                let shown = number.and_then(|n| Destination::pull_request(host, repository, n));
                (PrAddonMode::Detail, shown)
            }
            web_host_bridge::HostPanelAction::OpenPullRequestsInbox => (PrAddonMode::Inbox, None),
            _ => return false,
        };
        let Some(owner) = owner.or_else(|| self.owner.clone()) else {
            return true;
        };
        self.forget_waiting(&owner, &PanelSurface::Kind(RightPanelTab::PullRequests));
        if self.owner.as_ref() == Some(&owner) {
            self.pending_pr_command = None;
            self.pr_addon_last_mode = Some(mode);
        }
        cx.emit(RightPanelEvent::PullRequestShown { owner, shown });
        true
    }

    /// The Pull requests tab goes somewhere here, so where another Mac left it no longer counts.
    fn leave_waiting_pull_request(&mut self) {
        if let Some(owner) = self.owner.clone() {
            self.forget_waiting(&owner, &PanelSurface::Kind(RightPanelTab::PullRequests));
        }
    }

    fn handle_web_panel_host_action(
        &mut self,
        owner: Option<conn_state::PanelOwner>,
        action: &web_host_bridge::HostPanelAction,
        cx: &mut Context<'_, Self>,
    ) {
        if let web_host_bridge::HostPanelAction::OpenTab { url, background } = action {
            cx.emit(RightPanelEvent::OpenPanelBrowserTab {
                owner,
                url: url.clone(),
                background: *background,
            });
            return;
        }
        // Ignore foreground shell actions coming from a background parked panel of another thread.
        if owner.is_some() && self.owner != owner {
            return;
        }
        match action {
            web_host_bridge::HostPanelAction::OpenPullRequest {
                project_id,
                host,
                repository,
                number,
                url,
            } => {
                let project_id = project_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| self.project_id.clone());
                self.open_pull_request(
                    project_id,
                    Some(host.clone()),
                    repository.clone(),
                    *number,
                    url.clone(),
                    cx,
                );
            }
            web_host_bridge::HostPanelAction::OpenPullRequestsInbox => {
                self.leave_waiting_pull_request();
                self.dispatch_or_queue_pr_command(
                    PrAddonMode::Inbox,
                    "open_inbox",
                    serde_json::json!({}),
                    cx,
                );
                self.set_tab_internal(RightPanelTab::PullRequests, false, cx);
                cx.emit(RightPanelEvent::OpenTab(RightPanelTab::PullRequests));
                self.report_pull_request(None, cx);
            }
            web_host_bridge::HostPanelAction::OpenIssue { url, .. }
            | web_host_bridge::HostPanelAction::OpenExternal { url } => open_external(url),
            web_host_bridge::HostPanelAction::ConnectGitHub => {
                if !conn_ui::in_test() {
                    conn_ui::RT.spawn(async move {
                        if let Ok(client) = conn_desktop::orbit::OrbitPullRequestsClient::live()
                            && let Ok(started) = client.start_github_oauth().await
                        {
                            open_external(&started.authorize_url);
                        }
                    });
                }
            }
            web_host_bridge::HostPanelAction::SendPrompt { prompt } => {
                cx.emit(RightPanelEvent::SendPrompt(prompt.clone()));
            }
            web_host_bridge::HostPanelAction::StartOrchestratorThread { prompt } => {
                cx.emit(RightPanelEvent::StartOrchestratorThread(prompt.clone()));
            }
            web_host_bridge::HostPanelAction::OpenTaskAgent {
                environment_id,
                thread_id,
                task_id,
                agent_label,
                agent_role,
            } => {
                if let Some(id) = task_id {
                    self.selected_task_id = Some(*id);
                }
                // The agent covers the page the user opened it from (the shown add-on tab,
                // Mission Control otherwise) and resolves while Hub is asked; the app writes what
                // follows. When Hub reports an active agent (asking, awaiting approval, failed),
                // the app clears it and opens the thread in the editable Conn chat instead
                // (`ConnMacApp::open_task_agent`).
                let addon_id = match &self.tab {
                    RightPanelTab::Addon(id) => id.clone(),
                    _ => addons::MISSION_CONTROL_ADDON_ID.to_owned(),
                };
                self.task_agent = Some(TaskAgentPresentation {
                    owner: self.owner.clone(),
                    addon_id,
                    task_id: *task_id,
                    thread_id: thread_id.clone(),
                    title: agent_label
                        .clone()
                        .unwrap_or_else(|| "Task agent".to_owned()),
                    detail: agent_role.clone().unwrap_or_default(),
                    phase: TaskAgentPresentationPhase::Resolving,
                });
                self.sync_surface_visibility(cx);
                cx.emit(RightPanelEvent::OpenTaskAgent {
                    environment_id: environment_id.clone(),
                    thread_id: thread_id.clone(),
                    task_id: *task_id,
                });
                cx.notify();
            }
            web_host_bridge::HostPanelAction::CloseTaskAgent => self.close_task_agent(cx),
            // Its page's own subscription took it, and no other page has one.
            web_host_bridge::HostPanelAction::PullRequestDraft { .. } => {}
            web_host_bridge::HostPanelAction::OpenPullRequestCode(target) => {
                if let Err(refusal) = self.open_pull_request_code(owner, target, cx) {
                    log::warn!(
                        "refused openPullRequestCode for {}#{}: {refusal}",
                        target.repository,
                        target.number
                    );
                }
            }
            web_host_bridge::HostPanelAction::OpenTab { .. } => {}
        }
    }
    /// Closes the inline task agent, back to the page underneath. One `CloseTaskAgent` tells
    /// the app to let it go.
    fn close_task_agent(&mut self, cx: &mut Context<'_, Self>) {
        self.task_agent = None;
        self.sync_surface_visibility(cx);
        cx.emit(RightPanelEvent::CloseTaskAgent);
        cx.notify();
    }

    /// The agent's `Tasks` crumb: closes the agent and the selected task, back to the board of
    /// the page underneath.
    fn task_agent_back_to_board(&mut self, cx: &mut Context<'_, Self>) {
        self.selected_task_id = None;
        let covered = self.task_agent.as_ref().map(|agent| agent.addon_id.clone());
        if let Some(host) = covered.and_then(|id| self.addon_hosts.get(&id).cloned()) {
            host.update(cx, |panel, cx| {
                let rx = panel.invoke_tool_with(
                    "close_task",
                    serde_json::json!({}),
                    web_panel::TOOL_CALL_TIMEOUT,
                    web_panel::ToolCallContextScope::Any,
                    cx,
                );
                cx.spawn(async move |_, _| {
                    let _ = rx.await;
                })
                .detach();
            });
        }
        self.close_task_agent(cx);
    }

    /// An add-on tab: its page, or the task agent shown inline in its place. Mission Control
    /// gets the task [`Self::open_task`] asked for once its page mounts.
    fn render_addon_surface(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        if let Some(agent) = self
            .task_agent
            .as_ref()
            .filter(|agent| agent.covers(self.owner.as_ref(), id))
        {
            let board = cx.entity();
            let task = cx.entity();
            return task_agent::render_task_agent(
                &self.tokens,
                agent,
                TaskAgentCrumbs {
                    on_board: Rc::new(move |_, cx| {
                        board.update(cx, |this, cx| this.task_agent_back_to_board(cx));
                    }),
                    // The task's detail page is still open underneath.
                    on_task: Rc::new(move |_, cx| {
                        task.update(cx, |this, cx| this.close_task_agent(cx));
                    }),
                },
            );
        }
        match self.ensure_addon_host(id, window, cx) {
            Some(host) => {
                if id == addons::MISSION_CONTROL_ADDON_ID
                    && let Some(task_id) = self.pending_open_task_id.take()
                {
                    show_task_in_mission_control(&host, task_id, self.mission_control_tools(), cx);
                }
                host.into_any_element()
            }
            None if id == addons::MISSION_CONTROL_ADDON_ID => {
                self.missing_addon_state(id, MISSION_CONTROL_MISSING, cx)
            }
            None => {
                self.missing_addon_state(id, format!("Add-on panel \"{id}\" is not installed."), cx)
            }
        }
    }

    fn render_pull_request_surface(
        &mut self,
        inbox: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        if inbox {
            self.pull_requests_opened = true;
        }
        match self.ensure_addon_host(addons::PULL_REQUEST_ADDON_ID, window, cx) {
            Some(host) => {
                self.flush_pending_pr_command(&host, cx);
                host.into_any_element()
            }
            None => self.missing_addon_state(
                addons::PULL_REQUEST_ADDON_ID,
                if inbox {
                    "The Pull requests panel add-on is not installed."
                } else {
                    "The Pull request panel add-on is not installed."
                },
                cx,
            ),
        }
    }

    /// What a web panel's place shows without a page: why the profile left it without one
    /// (not loaded yet, not registered, a configuration error, turned off), else `missing`. A
    /// place that awaits its registration offers a Retry that reads the profile again.
    fn missing_addon_state(
        &self,
        id: &str,
        missing: impl Into<gpui_kit::SharedString>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let addon = self.addons.iter().find(|addon| addon.manifest.id == id);
        let reason = addon.and_then(addons::PanelAddon::unavailable_reason);
        let message: gpui_kit::SharedString = match reason {
            Some(reason) => reason.into(),
            None => missing.into(),
        };
        if addon.is_some_and(addons::PanelAddon::awaits_registration) {
            let name = addon.map_or(id, |addon| addon.manifest.name.as_str());
            return div()
                .relative()
                .size_full()
                .child(conn_panel_browser::load_error_view::render_load_error(
                    conn_panel_browser::load_error_view::LoadErrorIds {
                        view: format!("panel.unavailable.{id}").into(),
                        view_ax: format!("panel.unavailable.{id}").into(),
                        view_label: format!("{name} is unavailable").into(),
                        retry: format!("panel-unavailable-retry-{id}").into(),
                        retry_ax: format!("panel.unavailable.{id}.retry").into(),
                    },
                    conn_panel_browser::load_error_view::LoadErrorText {
                        message: message.to_string(),
                        detail: "Waiting for the Hub panel registry".to_owned(),
                        address: None,
                    },
                    &self.registration_retry_focus,
                    &self.card_clip,
                    &self.tokens,
                    cx.listener(|_, _, _, cx| cx.emit(RightPanelEvent::RetryPanelRegistration)),
                ))
                .into_any_element();
        }
        div()
            .id(gpui_kit::SharedString::from(format!(
                "panel.unavailable.{id}"
            )))
            .a11y_group(format!("panel.unavailable.{id}"), message.clone())
            .size_full()
            .child(chrome::empty_state(&self.tokens, message))
            .into_any_element()
    }

    /// The message a web panel's place shows instead of a page, if any.
    #[cfg(test)]
    pub(crate) fn addon_unavailable_for_test(&self, id: &str) -> Option<String> {
        self.addons
            .iter()
            .find(|addon| addon.manifest.id == id)
            .and_then(addons::PanelAddon::unavailable_reason)
    }
}

/// Opens `url` in the default browser.
/// Shows Orbit task `task_id` in Mission Control's page ([`mission_control_task_call`]), from the
/// WebMCP tools the page reports, or the tools its registration lists (`registered`) when the
/// page reports none in time. A page that offers none of the calls is left as it is.
fn show_task_in_mission_control(
    host: &Entity<web_panel::WebPanelHost>,
    task_id: i64,
    registered: Vec<addons::PanelAddonTool>,
    cx: &mut App,
) {
    host.update(cx, |panel, cx| {
        let tools = panel.wait_for_tools(web_panel::TOOL_CALL_TIMEOUT, cx);
        cx.spawn(async move |page, cx| {
            let tools = tools
                .await
                .ok()
                .flatten()
                .or_else(|| (!registered.is_empty()).then_some(registered));
            let Some((tool, args)) = mission_control_task_call(tools.as_deref(), task_id) else {
                log::info!("Mission Control offers no tool to open task #{task_id}");
                return;
            };
            let Ok(result) = page.update(cx, |panel, cx| {
                panel.invoke_tool_with(
                    tool,
                    args,
                    web_panel::TOOL_CALL_TIMEOUT,
                    web_panel::ToolCallContextScope::Any,
                    cx,
                )
            }) else {
                return;
            };
            if let Ok(Err(error)) = result.await {
                log::warn!("Mission Control could not open task #{task_id} with {tool}: {error}");
            }
        })
        .detach();
    });
}

fn open_external(url: &str) {
    // Tests record the hand-off instead of opening the system browser.
    #[cfg(test)]
    external_opens::record(url);
    #[cfg(not(test))]
    if let Err(err) = std::process::Command::new("open").arg(url).spawn() {
        log::warn!("could not open {url}: {err}");
    }
}

/// Test seam: the URLs this test thread handed to the system browser.
#[cfg(test)]
pub(crate) mod external_opens {
    use std::cell::RefCell;

    thread_local! {
        static OPENED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn record(url: &str) {
        OPENED.with(|opened| opened.borrow_mut().push(url.to_owned()));
    }

    /// The URLs handed to the system browser since the last call.
    pub(crate) fn take() -> Vec<String> {
        OPENED.with(|opened| std::mem::take(&mut *opened.borrow_mut()))
    }
}

fn for_each_project_panel(
    panel: &RightPanel,
    project_key: Option<String>,
    workspace_root: Option<String>,
    cx: &mut Context<'_, RightPanel>,
) {
    #[cfg(feature = "panel-database")]
    if let Some(database) = &panel.database {
        database.update(cx, |p, cx| {
            p.set_project(project_key.clone(), workspace_root.clone(), cx);
        });
    }
    #[cfg(not(feature = "panel-database"))]
    let _ = (panel, project_key, workspace_root, cx);
}

#[cfg(feature = "panel-mcp")]
fn agent_mcp_server(
    spec: conn_contract::AgentPanelMcpServer,
) -> conn_mcp_client::servers::AgentMcpServer {
    use conn_mcp_client::servers::{McpPairs, McpTransport};
    conn_mcp_client::servers::AgentMcpServer {
        name: spec.name,
        url: spec.url,
        transport: spec.transport.map(|t| match t {
            conn_contract::AgentPanelMcpServerTransport::Http => McpTransport::Http,
            conn_contract::AgentPanelMcpServerTransport::Sse => McpTransport::Sse,
        }),
        command: spec.command,
        headers: spec.headers.map(|m| McpPairs(m.into_iter().collect())),
        env: spec.env.map(|m| McpPairs(m.into_iter().collect())),
    }
}

#[cfg(test)]
mod right_panel_bridge_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use conn_state::{PanelOwner, RightPanelTab};
    use conn_theme::Tokens;
    use gpui_kit::AppContext as _;
    use serde_json::json;

    use super::{RightPanel, RightPanelEvent, addons, web_host_bridge, web_panel};
    use web_panel::{WebPanelContext, WebPanelEvent};

    #[gpui_kit::test]
    fn cross_environment_panel_switch_preserves_owner_connections_and_filters_parked_actions(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("theme"));
        cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
        });

        let temp = tempfile::TempDir::new().expect("tempdir");
        let _user = addons::set_test_panels_dir(temp.path().join("user"));

        let (conn_a, _ev_a) = conn_client::Connection::start(
            conn_client::ServerConfig {
                http_base_url: url::Url::parse("http://127.0.0.1:1").expect("url"),
                credential: conn_client::Credential::Bearer("tok-a".to_owned()),
            },
            conn_ui::RT.handle(),
        );
        let (conn_b, _ev_b) = conn_client::Connection::start(
            conn_client::ServerConfig {
                http_base_url: url::Url::parse("http://127.0.0.1:2").expect("url"),
                credential: conn_client::Credential::Bearer("tok-b".to_owned()),
            },
            conn_ui::RT.handle(),
        );

        let owner_a = PanelOwner::new("env-a", "thread-a");
        let owner_b = PanelOwner::new("env-b", "thread-b");
        let addon_id = addons::PULL_REQUEST_ADDON_ID;
        let prompts_received = Arc::new(AtomicUsize::new(0));
        let prompts_clone = Arc::clone(&prompts_received);
        let starts_received = Arc::new(Mutex::new(Vec::<String>::new()));
        let starts_clone = Arc::clone(&starts_received);

        let window = cx.update(|cx| {
            cx.open_window(gpui_kit::WindowOptions::default(), |window, cx| {
                let panel = cx.new(|cx| {
                    let mut panel = RightPanel::new(tokens.clone(), None, window, cx);
                    // The Pull request panel as the Hub panel registry serves it.
                    panel.set_addons_for_test(Arc::from(addons::load_hosted_panels_for_test(&[
                        addons::PULL_REQUEST_ADDON_ID,
                    ])));
                    panel
                });
                cx.subscribe(&panel, move |_, event: &RightPanelEvent, _| {
                    if matches!(event, RightPanelEvent::SendPrompt(_)) {
                        prompts_clone.fetch_add(1, Ordering::SeqCst);
                    }
                    if let RightPanelEvent::StartOrchestratorThread(prompt) = event {
                        starts_clone.lock().expect("starts").push(prompt.clone());
                    }
                })
                .detach();
                panel
            })
            .expect("open window")
        });

        let host_a = window
            .update(cx, |panel, window, cx| {
                panel.set_owner(Some(owner_a.clone()), cx);
                panel.set_context(
                    Some("proj-a".to_owned()),
                    None,
                    Some(conn_a.clone()),
                    Some("thread-a".to_owned()),
                    cx,
                );
                panel.set_tab(RightPanelTab::Addon(addon_id.to_owned()), cx);
                panel
                    .ensure_owner_web_panel(
                        &owner_a,
                        &RightPanelTab::Addon(addon_id.to_owned()),
                        WebPanelContext::default(),
                        window,
                        cx,
                    )
                    .expect("mount host A")
            })
            .expect("window update");

        let watch_a = cx.read(|cx| {
            let h = host_a.read(cx);
            assert!(
                h.connection_for_test()
                    .as_ref()
                    .is_some_and(|c| c.same_connection(&conn_a)),
                "host A must start with conn_a"
            );
            let mut rx = h.subscribe_connection_for_test();
            let _ = rx.borrow_and_update();
            rx
        });

        let host_b = window
            .update(cx, |panel, window, cx| {
                panel.set_connection(Some(conn_b.clone()), cx);
                assert!(
                    panel
                        .addon_host_for_test(addon_id)
                        .expect("host A still mounted")
                        .read(cx)
                        .connection_for_test()
                        .as_ref()
                        .is_some_and(|c| c.same_connection(&conn_a)),
                    "set_connection must not clobber departing owner's web panel"
                );
                panel.set_owner(Some(owner_b.clone()), cx);
                panel.set_context(
                    Some("proj-b".to_owned()),
                    None,
                    None,
                    Some("thread-b".to_owned()),
                    cx,
                );
                let parked_a = panel
                    .parked_addon_host_for_test(&owner_a, addon_id)
                    .expect("host A parked");
                assert!(
                    parked_a
                        .read(cx)
                        .connection_for_test()
                        .as_ref()
                        .is_some_and(|c| c.same_connection(&conn_a)),
                    "parked host A must keep conn_a"
                );
                panel
                    .ensure_owner_web_panel(
                        &owner_b,
                        &RightPanelTab::Addon(addon_id.to_owned()),
                        WebPanelContext::default(),
                        window,
                        cx,
                    )
                    .expect("mount host B")
            })
            .expect("window update");

        cx.read(|cx| {
            assert!(
                host_b.read(cx).connection_for_test().is_none(),
                "disconnected linked thread must not inherit previous environment connection"
            );
        });

        window
            .update(cx, |panel, _, cx| {
                panel.set_owner(Some(owner_a.clone()), cx);
                panel.set_context(
                    Some("proj-a".to_owned()),
                    None,
                    Some(conn_a.clone()),
                    Some("thread-a".to_owned()),
                    cx,
                );
            })
            .expect("window update");
        assert!(
            !watch_a.has_changed().unwrap_or(true),
            "re-applying same conn_a must not notify connection_tx"
        );

        cx.update(|cx| {
            host_b.update(cx, |_, cx| {
                cx.emit(WebPanelEvent::HostAction(
                    web_host_bridge::HostPanelAction::SendPrompt {
                        prompt: "from parked B".to_owned(),
                    },
                ));
            });
        });
        cx.run_until_parked();
        assert_eq!(
            prompts_received.load(Ordering::SeqCst),
            0,
            "foreground action from parked owner B must be ignored"
        );

        cx.update(|cx| {
            host_a.update(cx, |_, cx| {
                cx.emit(WebPanelEvent::HostAction(
                    web_host_bridge::HostPanelAction::SendPrompt {
                        prompt: "from active A".to_owned(),
                    },
                ));
            });
        });
        cx.run_until_parked();
        assert_eq!(
            prompts_received.load(Ordering::SeqCst),
            1,
            "foreground action from active owner A must be delivered"
        );

        // Starting an orchestrator thread has the same owner check as sending a prompt.
        let start = |prompt: &str| {
            WebPanelEvent::HostAction(web_host_bridge::HostPanelAction::StartOrchestratorThread {
                prompt: prompt.to_owned(),
            })
        };
        cx.update(|cx| host_b.update(cx, |_, cx| cx.emit(start("from parked B"))));
        cx.run_until_parked();
        assert!(
            starts_received.lock().expect("starts").is_empty(),
            "a start from parked owner B must be ignored"
        );
        cx.update(|cx| host_a.update(cx, |_, cx| cx.emit(start("from active A"))));
        cx.run_until_parked();
        assert_eq!(
            *starts_received.lock().expect("starts"),
            vec!["from active A".to_owned()],
            "a start from active owner A is delivered with exactly its prompt"
        );
        assert_eq!(
            prompts_received.load(Ordering::SeqCst),
            1,
            "a start never sends into the open thread"
        );
    }

    #[cfg(feature = "panel-api")]
    #[gpui_kit::test]
    fn closing_api_keeps_page_until_save_acknowledgement_or_timeout(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::time::Duration;

        use conn_preview_driver::Cdp;
        use conn_state::PanelSurface;
        use serde_json::Value;

        struct Page(tokio::sync::watch::Receiver<bool>);
        impl Cdp for Page {
            fn send(&self, method: &str, params: Value) -> conn_preview_driver::CdpFuture {
                assert_eq!(method, "Runtime.evaluate");
                assert!(
                    params["expression"]
                        .as_str()
                        .unwrap()
                        .contains("flushSavedRequests")
                );
                assert_eq!(params["awaitPromise"], true);
                let mut acknowledged = self.0.clone();
                Box::pin(async move {
                    acknowledged
                        .wait_for(|done| *done)
                        .await
                        .map_err(|e| e.to_string())?;
                    Ok(json!({"result": {"value": true}}))
                })
            }
            fn on_event(
                &self,
                _: conn_preview_driver::EventListener,
            ) -> conn_preview_driver::Subscription {
                unreachable!("no preview attached")
            }
        }

        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
        cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
        });
        let store = tempfile::tempdir().unwrap();
        for responds in [true, false] {
            let (ack, waiting) = tokio::sync::watch::channel(false);
            let (panel, _) = cx.add_window_view(|window, cx| {
                let mut panel = RightPanel::new(tokens.clone(), None, window, cx);
                panel.set_addons_for_test(Arc::from(addons::load_hosted_panels_for_test(&[
                    addons::API_CLIENT_ADDON_ID,
                ])));
                let context = panel.web_panel_context_for_addon(addons::API_CLIENT_ADDON_ID);
                let addon = addons::find_addon(addons::API_CLIENT_ADDON_ID, &panel.addons).unwrap();
                let mut config = web_panel::WebPanelConfig::for_addon(addon);
                assert!(config.requests_store.is_some());
                config.requests_store = Some(store.path().join("requests.json"));
                let host = cx.new(|cx| {
                    let mut host = web_panel::WebPanelHost::new(
                        config,
                        tokens.clone(),
                        context,
                        panel.card_clip.clone(),
                        window,
                        cx,
                    );
                    host.set_test_page(Arc::new(Page(waiting)));
                    host
                });
                panel
                    .addon_hosts
                    .insert(addons::API_CLIENT_ADDON_ID.into(), host);
                panel
            });
            // The panel holds a saved-requests store, so the service reports its page used it
            // (`RequestsCloseBegun { used: true }`): its close waits for its last write.
            cx.run_until_parked();
            let surface = panel.update(cx, |panel, cx| {
                let surface = panel.addon_hosts[addons::API_CLIENT_ADDON_ID]
                    .read(cx)
                    .surface_weak();
                panel.close_surface(
                    &PanelSurface::Kind(RightPanelTab::Addon(addons::API_CLIENT_ADDON_ID.into())),
                    cx,
                );
                assert!(!panel.addon_hosts.contains_key(addons::API_CLIENT_ADDON_ID));
                surface
            });
            cx.run_until_parked();
            assert!(
                surface.upgrade().is_some(),
                "keep the closing page alive for its write"
            );
            if responds {
                ack.send(true).unwrap();
            } else {
                cx.executor().advance_clock(Duration::from_secs(2));
            }
            cx.run_until_parked();
            assert!(
                surface.upgrade().is_none(),
                "release the page on acknowledgement or timeout"
            );
        }
    }

    #[cfg(feature = "panel-api")]
    #[gpui_kit::test]
    fn closing_orbit_revokes_nodes_but_switching_tabs_preserves_selection(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use conn_panel_browser::panel_service::ShellToService;
        use conn_state::PanelSurface;

        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
        cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
        });
        for shell_close in [false, true] {
            let service = conn_panel_browser::panel_session::AutoService::new();
            cx.update(|cx| {
                conn_panel_browser::panel_session::PanelSessions::install(
                    service.clone(),
                    None,
                    cx,
                );
            });
            let (panel, _) = cx.add_window_view(|window, cx| {
                let mut panel = RightPanel::new(tokens.clone(), None, window, cx);
                let context = panel.web_panel_context();
                let host = cx.new(|cx| {
                    web_panel::WebPanelHost::new(
                        web_panel::WebPanelConfig {
                            id: "fleet-tools".into(),
                            label: "Fleet Tools".into(),
                            external_url: Some("https://fleet-tools.example.test:8443/app".into()),
                            is_preview_route: false,
                            static_root: None,
                            capabilities: vec![super::web_bridge::CAPABILITY_API_SEND.into()],
                            registered_origins: std::collections::HashSet::new(),
                            requests_store: None,
                            orbit_route: Some(addons::OrbitRoute {
                                project_id: 31,
                                instance_id: 502,
                            }),
                            identity: Default::default(),
                        },
                        tokens.clone(),
                        context,
                        panel.card_clip.clone(),
                        window,
                        cx,
                    )
                });
                panel.addon_hosts.insert("fleet-tools".into(), host);
                panel
            });
            cx.run_until_parked();
            let session_id = panel.read_with(cx, |panel, cx| {
                panel.addon_hosts["fleet-tools"]
                    .read(cx)
                    .session_id()
                    .expect("the bridged panel holds a service session")
            });
            let orbit = PanelSurface::Kind(RightPanelTab::Addon("fleet-tools".into()));
            panel.update(cx, |panel, cx| panel.set_surface(&orbit, cx));
            let before = service.sent().len();
            panel.update(cx, |panel, cx| panel.set_tab(RightPanelTab::Files, cx));
            cx.run_until_parked();
            let revoked = |sent: &[ShellToService]| {
                sent.iter().any(|command| {
                    matches!(command, ShellToService::RevokeNodes { session_id: id, .. } if *id == session_id)
                })
            };
            assert!(
                !revoked(&service.sent()[before..]),
                "switching tabs keeps the Nodes selection"
            );
            assert!(service.session(session_id).is_some(), "and the session");
            panel.update(cx, |panel, cx| {
                if shell_close {
                    panel.close_surface(&orbit, cx);
                } else {
                    let id = panel.tabs.id_of(&orbit).cloned().expect("open");
                    panel.close_tab(&id, cx);
                }
                assert!(!panel.addon_hosts.contains_key("fleet-tools"));
            });
            cx.run_until_parked();
            let sent = service.sent()[before..].to_vec();
            assert!(
                sent.iter().any(|command| matches!(
                    command,
                    ShellToService::RevokeNodes { session_id: id, reason } if *id == session_id && reason == "Panel closed"
                )),
                "closing the tab revokes Nodes: {sent:?}"
            );
            assert!(
                service.session(session_id).is_none(),
                "and closes the session"
            );
        }
    }

    fn sync_same_thread(panel: &mut RightPanel, cx: &mut gpui_kit::Context<'_, RightPanel>) {
        panel.set_context(
            Some("proj-a".to_owned()),
            Some("/work/a".to_owned()),
            None,
            Some("thread-a".to_owned()),
            cx,
        );
    }

    #[gpui_kit::test]
    fn same_thread_late_owner_and_linked_env_propagate_while_identical_stays_fast(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use conn_state::{BrowserTabId, PanelSurface};

        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("theme"));
        cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
        });

        let tab_id: BrowserTabId = 1;
        let (panel, _) = cx.add_window_view(|window, cx| {
            let mut panel = RightPanel::new(tokens.clone(), None, window, cx);
            let browser = panel.ensure_browser(tab_id, window, cx);
            browser.update(cx, |b, cx| {
                b.commit_url_for_test("https://example.test", cx);
            });
            panel.show_surface(
                &PanelSurface::Browser(tab_id),
                super::SurfaceVisibility {
                    open: true,
                    covered: false,
                },
                cx,
            );
            sync_same_thread(&mut panel, cx);
            panel
        });
        let browser = panel.read_with(cx, |panel, _| panel.browser(tab_id).expect("browser"));

        let panel_notifications = Arc::new(AtomicUsize::new(0));
        let browser_notifications = Arc::new(AtomicUsize::new(0));
        let panel_notifs = Arc::clone(&panel_notifications);
        let browser_notifs = Arc::clone(&browser_notifications);
        let _observer = cx.update(|cx| {
            cx.new(|cx| {
                cx.observe(&panel, move |_, _, _| {
                    panel_notifs.fetch_add(1, Ordering::SeqCst);
                })
                .detach();
                cx.observe(&browser, move |_, _, _| {
                    browser_notifs.fetch_add(1, Ordering::SeqCst);
                })
                .detach();
            })
        });
        cx.run_until_parked();
        panel_notifications.store(0, Ordering::SeqCst);
        browser_notifications.store(0, Ordering::SeqCst);

        // Identical context with unchanged scopes stays on the fast path.
        panel.update(cx, sync_same_thread);
        cx.run_until_parked();
        assert_eq!(
            panel_notifications.load(Ordering::SeqCst),
            0,
            "identical set_context must keep the fast path"
        );
        assert_eq!(
            browser_notifications.load(Ordering::SeqCst),
            0,
            "identical set_context must not notify mounted browser"
        );

        // Late owner arrival on the same thread propagates to the visible browser's annotator.
        panel.update(cx, |panel, cx| {
            panel.set_owner(Some(PanelOwner::new("env-a", "thread-a")), cx);
            sync_same_thread(panel, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            panel_notifications.load(Ordering::SeqCst),
            1,
            "late owner change on the same thread must bypass the set_context fast path"
        );
        assert_eq!(
            browser_notifications.load(Ordering::SeqCst),
            1,
            "visible browser annotator owner must update when owner arrives late"
        );

        // A repeat call with the same owner and context returns to the fast path.
        panel.update(cx, |panel, cx| {
            panel.set_owner(Some(PanelOwner::new("env-a", "thread-a")), cx);
            sync_same_thread(panel, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            panel_notifications.load(Ordering::SeqCst),
            1,
            "repeat identical update after owner sync must return to the fast path"
        );

        // A linked environment change on the same thread also propagates.
        panel.update(cx, |panel, cx| {
            panel.set_linked_environment(Some("mini".to_owned()), cx);
            sync_same_thread(panel, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            panel_notifications.load(Ordering::SeqCst),
            2,
            "linked environment change on the same thread must propagate through set_context"
        );
    }

    #[cfg(feature = "panel-api")]
    #[gpui_kit::test]
    fn same_thread_late_requests_scope_propagates_to_mounted_api_panel(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("theme"));
        let service = conn_panel_browser::panel_session::AutoService::new();
        cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            conn_panel_browser::panel_session::PanelSessions::install(service.clone(), None, cx);
        });
        let store = tempfile::tempdir().expect("tempdir");
        let (panel, _) = cx.add_window_view(|window, cx| {
            let mut panel = RightPanel::new(tokens.clone(), None, window, cx);
            panel.set_addons_for_test(Arc::from(addons::load_hosted_panels_for_test(&[
                addons::API_CLIENT_ADDON_ID,
            ])));
            panel.set_owner(Some(PanelOwner::new("env-a", "thread-a")), cx);
            sync_same_thread(&mut panel, cx);
            let context = panel.web_panel_context_for_addon(addons::API_CLIENT_ADDON_ID);
            let addon = addons::find_addon(addons::API_CLIENT_ADDON_ID, &panel.addons)
                .expect("api client addon");
            let mut config = web_panel::WebPanelConfig::for_addon(addon);
            config.requests_store = Some(store.path().join("requests.json"));
            let host = cx.new(|cx| {
                web_panel::WebPanelHost::new(
                    config,
                    tokens.clone(),
                    context,
                    panel.card_clip.clone(),
                    window,
                    cx,
                )
            });
            panel
                .addon_hosts
                .insert(addons::API_CLIENT_ADDON_ID.into(), host);
            panel
        });
        cx.run_until_parked();
        let session = panel.read_with(cx, |panel, cx| {
            panel.addon_hosts[addons::API_CLIENT_ADDON_ID]
                .read(cx)
                .session_id()
                .expect("api session")
        });
        let fetch_scope = || {
            service
                .session(session)
                .expect("the session")
                .config
                .requests_scope
        };
        assert!(
            fetch_scope().is_none(),
            "mounted API bridge should start without a requests scope"
        );

        let scope = conn_api_client::store::ApiProjectScope::new("env-a", "proj-a", true);
        panel.update(cx, |panel, cx| {
            panel.set_api_scope(scope, cx);
            sync_same_thread(panel, cx);
        });
        cx.run_until_parked();
        let scope = fetch_scope().expect("a scope");
        assert_eq!(
            (
                scope.environment.as_str(),
                scope.project.as_str(),
                scope.primary
            ),
            ("env-a", "proj-a", true),
            "late requests scope must propagate to the mounted API panel on the same thread"
        );
    }
}
