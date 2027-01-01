//! What agents do with open panels by id (`PanelGroupAction`): the tabs of the calling thread, and
//! the panels in windows, which belong to no thread.
//!
//! - The calling thread is the caller, never the owner. It decides which tabs an id can name and
//!   whether a window may take the keyboard. A panel in a window is told nothing of it.
//! - An id names one panel. One that is neither the caller's tab nor in a window is unknown, also
//!   when it is another thread's tab.
//! - Each step looks the id up again, in the same turn in which it acts: what closed meanwhile is
//!   an error, and nothing else is used in its place.

use std::time::{Duration, Instant};

use conn_contract::source::{
    OpenPanel, OpenPanelGroup, PanelGroupAction, PanelGroupAnswer, PanelTool, PanelTools,
    PanelWindow as WindowChoice, WindowPanelKind,
};
use conn_contract::{AgentPanelKind, AgentPanelRequest};
use conn_panel_browser::address::web_address;
use conn_panel_browser::agent_calls::DRAINING_MESSAGE;
use conn_panel_browser::panel_session::PanelSessions;
use conn_state::thread_tabs::TabId;
use conn_state::{
    PanelOwner, PanelSurface, PublicTabId, RightPanelTab, WindowGroupId, WindowPanelId,
};
use gpui_kit::{AnyWindowHandle, App, AsyncApp, Context, Entity, WeakEntity, Window};
use serde_json::Value;
use tokio::sync::oneshot;

use super::panel_windows::{bring_to_front, open_panel};
use super::{ConnMacApp, agent_panel_tab};
use crate::panels::addons::{MCP_ADDON_ID, MISSION_CONTROL_ADDON_ID, PanelAddon, PanelAddonTool};
use crate::panels::header::{WindowTarget, surface_label};
use crate::panels::pages::window_panel_name;
use crate::panels::pull_request_open::{Opened, PullRequestCall};
use crate::panels::web_panel::{
    PAGE_LOAD_WAIT_TIMEOUT, TOOL_CALL_TIMEOUT, ToolCallContextScope, WEBMCP_LIST_WAIT_TIMEOUT,
    WebPanelHost,
};
use crate::panels::window::{TYPED_TEXT, web_work};

const APP_CLOSED: &str = "Conn window closed.";
const PANEL_CLOSED: &str = "This panel closed, so Conn ran nothing in it.";

/// What an id names for one caller.
#[derive(Clone, Debug, PartialEq)]
enum Named {
    Tab(PanelOwner, TabId, PanelSurface),
    Panel(WindowGroupId, WindowPanelId),
    Group(WindowGroupId),
}

/// The page of a web panel, for one agent's request.
struct AgentPage {
    host: Entity<WebPanelHost>,
    addon: PanelAddon,
    scope: ToolCallContextScope,
}

type ToolsWait = oneshot::Receiver<Option<Vec<PanelAddonTool>>>;

impl AgentPage {
    /// Makes the page, hidden while its panel is, and says when it knows its tools, if it still has
    /// to report them.
    fn start(&self, limit: Duration, cx: &mut App) -> Option<ToolsWait> {
        self.host.update(cx, |host, cx| {
            host.make_page_for_agent(cx);
            let waits = self.addon.manifest.webmcp && host.live_tools().is_none();
            waits.then(|| host.wait_for_tools(limit, cx))
        })
    }
}

/// A tool call by id that was accepted.
enum Started {
    /// Mission Control opens a pull request, and proves it.
    PullRequest(oneshot::Receiver<Opened>),
    Page {
        host: WeakEntity<WebPanelHost>,
        addon: PanelAddon,
        scope: ToolCallContextScope,
        tools: Option<ToolsWait>,
    },
}

impl ConnMacApp {
    /// Carries out `action` for the thread `owner`, or says why not. `owner` is an error while this
    /// server has not said who it is, which leaves its threads' tabs unknown. `draining`: an update
    /// takes over, so only what this Mac does not have is answered.
    pub(super) async fn answer_group_action(
        this: WeakEntity<Self>,
        request: &AgentPanelRequest,
        action: PanelGroupAction,
        owner: Result<PanelOwner, String>,
        draining: bool,
        cx: &mut AsyncApp,
    ) -> Result<PanelGroupAnswer, String> {
        let named = this
            .update(cx, |app, cx| {
                app.load_panel_windows(cx);
                let target = action.target();
                target.map(|id| app.named(id, &owner, &request.thread_id, cx))
            })
            .map_err(|_| APP_CLOSED.to_owned())?;
        let named = match named {
            Some(Ok(None)) => return Ok(PanelGroupAnswer::UnknownId),
            _ if draining || !crate::handover::exclusive() => {
                return Err(DRAINING_MESSAGE.to_owned());
            }
            Some(named) => named?,
            None => None,
        };
        // The rule of the thread's own panels: only the thread on screen may ask for the keyboard.
        let looks = |app: &Self| {
            request.focus_window
                && owner.is_ok()
                && app.thread_panels.owner() == owner.as_ref().ok()
        };
        let keyboard = this.read_with(cx, |app, _| looks(app)).unwrap_or_default();
        match (action, named) {
            (PanelGroupAction::List, _) => {
                let owner = owner?;
                cx.update(|cx| list(&this, &owner, cx))
            }
            (PanelGroupAction::Open { window, panel }, named) => {
                let target = match (window, named) {
                    (WindowChoice::New, _) => WindowTarget::New,
                    (WindowChoice::Group { .. }, Some(Named::Group(id))) => WindowTarget::Group(id),
                    _ => return Ok(PanelGroupAnswer::UnknownId),
                };
                let (kind, address) = this
                    .update(cx, |app, cx| app.wanted_panel(panel, cx))
                    .map_err(|_| APP_CLOSED.to_owned())??;
                let address = address.as_deref();
                let opened =
                    cx.update(|cx| open_panel(&this, &kind, address, &target, keyboard, cx))?;
                Ok(PanelGroupAnswer::Opened {
                    panel_id: opened.panel.into(),
                    group_id: opened.group.into(),
                })
            }
            (PanelGroupAction::Show { .. }, Some(Named::Tab(owner, tab, _))) => {
                let shows_in = this
                    .update(cx, |app, cx| app.show_tab(&owner, &tab, cx))
                    .map_err(|_| APP_CLOSED.to_owned())?;
                if let Some(window) = shows_in {
                    cx.update(|cx| bring_to_front(window, keyboard, cx));
                }
                Ok(PanelGroupAnswer::Shown)
            }
            (PanelGroupAction::Show { .. }, Some(Named::Panel(group, panel))) => cx.update(|cx| {
                let (handle, view) = window_of(&this, &group, cx)?;
                handle
                    .update(cx, |_, window, cx| {
                        view.update(cx, |view, cx| view.select(&panel, window, cx));
                    })
                    .map_err(|_| PANEL_CLOSED.to_owned())?;
                bring_to_front(handle, keyboard, cx);
                Ok(PanelGroupAnswer::Shown)
            }),
            (PanelGroupAction::ListTools { .. }, Some(named))
                if !matches!(named, Named::Group(_)) =>
            {
                let panel = Self::tools_of(&this, &named, cx).await?;
                Ok(PanelGroupAnswer::Tools { panel })
            }
            (
                PanelGroupAction::CallTool {
                    tool, arguments, ..
                },
                Some(named),
            ) if !matches!(named, Named::Group(_)) => {
                let arguments = Value::Object(arguments);
                let result = Self::call_named_tool(&this, &named, &tool, arguments, cx).await?;
                Ok(PanelGroupAnswer::Called { result })
            }
            (PanelGroupAction::Close { .. }, Some(named)) => {
                let window_closed = cx.update(|cx| close(&this, &named, cx))?;
                Ok(PanelGroupAnswer::Closed { window_closed })
            }
            _ => Ok(PanelGroupAnswer::UnknownId),
        }
    }

    /// What `id` names for the thread `owner`, or `None` when it is unknown to it. The error says why
    /// this cannot be told yet: it is a tab here, of a thread `thread` whose server has not said
    /// who it is.
    fn named(
        &self,
        id: &str,
        owner: &Result<PanelOwner, String>,
        thread: &str,
        cx: &App,
    ) -> Result<Option<Named>, String> {
        let groups = self.panel_windows.groups.read(cx).get();
        if let Some(id) = WindowPanelId::parse(id) {
            let group = groups.group_of(&id);
            return Ok(group.map(|group| Named::Panel(group.id().clone(), id)));
        }
        if let Some(id) = WindowGroupId::parse(id) {
            return Ok(groups.group(&id).map(|_| Named::Group(id)));
        }
        let Some(id) = PublicTabId::parse(id) else {
            return Ok(None);
        };
        let seed = groups.seed();
        match owner {
            Ok(owner) => Ok(self
                .tabs_of_caller(owner)
                .into_iter()
                .find(|(tab, _)| seed.public_tab_id(owner, tab) == id)
                .map(|(tab, surface)| Named::Tab(owner.clone(), tab, surface))),
            Err(error) => {
                let here = seed.find_tab(&id, &self.thread_panels, &self.right_panel_tabs);
                match here {
                    Some((owner, _)) if owner.thread == thread => Err(error.clone()),
                    _ => Ok(None),
                }
            }
        }
    }

    /// The tabs thread `owner`'s strip has, whether the thread shows or not: not those of a panel
    /// that needs a project the thread does not have.
    fn tabs_of_caller(&self, owner: &PanelOwner) -> Vec<(TabId, PanelSurface)> {
        let Some(tabs) = self.thread_panels.tabs(owner, &self.right_panel_tabs) else {
            return Vec::new();
        };
        let has_project = self
            .owner_panel_target(owner, "")
            .map_or(true, |target| target.has_project);
        tabs.identified()
            .filter(|(_, surface)| has_project || !self.surface_needs_project(surface))
            .map(|(id, surface)| (id.clone(), surface.clone()))
            .collect()
    }

    fn list_tabs(&self, owner: &PanelOwner, cx: &App) -> Vec<OpenPanel> {
        let Some(tabs) = self.thread_panels.tabs(owner, &self.right_panel_tabs) else {
            return Vec::new();
        };
        let titles = self.browser_tab_titles_of(Some(owner), tabs, cx);
        let groups = self.panel_windows.groups.read(cx).get();
        self.tabs_of_caller(owner)
            .into_iter()
            .map(|(id, surface)| {
                let page = titles.iter().find(
                    |(browser, _)| matches!(&surface, PanelSurface::Browser(tab) if tab == browser),
                );
                let title = page.map(|(_, title)| title.clone());
                let (kind, addon_id) = kind_of_surface(&surface);
                OpenPanel {
                    id: groups.seed().public_tab_id(owner, &id).into(),
                    kind,
                    addon_id,
                    title: title.unwrap_or_else(|| surface_label(&surface, &self.panel_addons)),
                    active: tabs.active_id() == Some(&id),
                }
            })
            .collect()
    }

    /// The panel an agent asks for, with a Browser's address.
    fn wanted_panel(
        &mut self,
        panel: WindowPanelKind,
        cx: &mut Context<'_, Self>,
    ) -> Result<(RightPanelTab, Option<String>), String> {
        let mut address = None;
        let mut addon = None;
        let kind = match panel {
            WindowPanelKind::Browser { url } => {
                if let Some(url) = url {
                    address = Some(web_address(&url).ok_or(
                        "url must be an http or https address, or a host such as localhost:5173.",
                    )?);
                }
                AgentPanelKind::Browser
            }
            WindowPanelKind::Database => AgentPanelKind::Database,
            WindowPanelKind::Mcp => AgentPanelKind::Mcp,
            WindowPanelKind::Devices => AgentPanelKind::Devices,
            WindowPanelKind::Addon { addon_id } => {
                addon = Some(addon_id);
                AgentPanelKind::Addon
            }
        };
        let id = match kind {
            AgentPanelKind::Mcp => Some(MCP_ADDON_ID),
            _ => addon.as_deref(),
        };
        if let Some(id) = id {
            // Rescans when it is not known yet.
            self.resolve_panel_addon(id, None, cx);
        }
        let tab = agent_panel_tab(kind, addon.as_deref(), &self.panel_addons);
        Ok((tab, address))
    }

    /// Selects `tab` of thread `owner`: now when the thread shows, else for when it does. The window
    /// the tab shows in now, if it does.
    fn show_tab(
        &mut self,
        owner: &PanelOwner,
        tab: &TabId,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyWindowHandle> {
        if self.thread_panels.owner() == Some(owner) {
            self.select_open_tab(tab, cx);
            return self.preview_window;
        }
        if self.thread_panels.select_parked(owner, tab) {
            self.save_thread_panels(cx);
            self.sync_preview_host(cx);
        }
        None
    }

    /// The page of tab `surface` of thread `owner`, in the thread's own context.
    fn tab_page(
        &mut self,
        owner: &PanelOwner,
        surface: &PanelSurface,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<AgentPage, String> {
        let PanelSurface::Kind(tab @ RightPanelTab::Addon(id)) = surface else {
            let name = surface_label(surface, &self.panel_addons);
            return Err(format!("{name} has no tools that agents can call."));
        };
        let addon = self
            .resolve_panel_addon(id, None, cx)
            .ok_or_else(|| format!("Add-on panel '{id}' is not installed."))?;
        let target = self.owner_panel_target(owner, id)?;
        let host = self.right_panel.update(cx, |panel, cx| {
            panel.ensure_owner_web_panel(owner, tab, target.context, window, cx)
        })?;
        // It has a tab: it is no page that goes when others need its place.
        host.update(cx, |host, _| host.set_tab_open(true));
        let scope = if self.thread_panels.owner() == Some(owner) {
            ToolCallContextScope::Any
        } else {
            ToolCallContextScope::Bound
        };
        Ok(AgentPage { host, addon, scope })
    }

    /// Runs `act` with the page of `named`, which is made when there is none.
    fn with_page<R>(
        this: &WeakEntity<Self>,
        named: &Named,
        cx: &mut App,
        act: impl FnOnce(&AgentPage, &mut App) -> R,
    ) -> Result<R, String> {
        let page = match named {
            Named::Tab(owner, _, surface) => {
                let main = this
                    .read_with(cx, |app, _| app.preview_window)
                    .ok()
                    .flatten();
                main.ok_or_else(|| APP_CLOSED.to_owned())?
                    .update(cx, |_, window, cx| {
                        this.update(cx, |app, cx| app.tab_page(owner, surface, window, cx))
                    })
                    .and_then(|page| page)
                    .map_err(|_| APP_CLOSED.to_owned())??
            }
            Named::Panel(group, panel) => {
                let (handle, view) = window_of(this, group, cx)?;
                let (host, addon) = handle
                    .update(cx, |_, window, cx| {
                        view.update(cx, |view, cx| view.web_page(panel, window, cx))
                    })
                    .map_err(|_| PANEL_CLOSED.to_owned())??;
                let scope = ToolCallContextScope::Bound;
                AgentPage { host, addon, scope }
            }
            Named::Group(_) => return Err(PANEL_CLOSED.to_owned()),
        };
        Ok(act(&page, cx))
    }

    /// The tools of the panel `named`. Its page starts hidden for it, when it has none.
    async fn tools_of(
        this: &WeakEntity<Self>,
        named: &Named,
        cx: &mut AsyncApp,
    ) -> Result<PanelTools, String> {
        let (tab, title) = this
            .read_with(cx, |app, cx| app.kind_and_title(named, cx))
            .map_err(|_| APP_CLOSED.to_owned())?
            .ok_or(PANEL_CLOSED)?;
        let mut answer = PanelTools {
            kind: kind_of(&tab).0,
            title,
            needs_project: false,
            tools: Vec::new(),
        };
        if tab.addon_id().is_none() {
            return Ok(answer);
        }
        let (page, addon, wait) = cx.update(|cx| {
            Self::with_page(this, named, cx, |page, cx| {
                let wait = page.start(WEBMCP_LIST_WAIT_TIMEOUT, cx);
                (page.host.downgrade(), page.addon.clone(), wait)
            })
        })?;
        if let Some(wait) = wait {
            let _ = wait.await;
        }
        let live = page
            .read_with(cx, |page, _| page.live_tools().map(<[_]>::to_vec))
            .map_err(|_| PANEL_CLOSED.to_owned())?;
        answer.needs_project = addon.manifest.needs_project;
        answer.tools = live
            .unwrap_or(addon.manifest.tools)
            .into_iter()
            .map(|tool| PanelTool {
                name: tool.name,
                description: tool.description,
                input_schema: match tool.input_schema {
                    Value::Object(schema) => schema,
                    _ => serde_json::Map::new(),
                },
            })
            .collect();
        Ok(answer)
    }

    fn kind_and_title(&self, named: &Named, cx: &App) -> Option<(RightPanelTab, String)> {
        match named {
            Named::Tab(_, _, surface) => {
                Some((surface.kind(), surface_label(surface, &self.panel_addons)))
            }
            Named::Panel(_, id) => {
                let group = self.panel_windows.groups.read(cx).get().group_of(id)?;
                let panel = group.panels().iter().find(|panel| panel.id() == id)?;
                let kind = panel.kind().clone();
                let title = window_panel_name(&kind, &self.panel_addons);
                Some((kind, title))
            }
            Named::Group(_) => None,
        }
    }

    /// Runs `tool` in the page of `named` and in no other. It selects nothing and shows no window.
    async fn call_named_tool(
        this: &WeakEntity<Self>,
        named: &Named,
        tool: &str,
        arguments: Value,
        cx: &mut AsyncApp,
    ) -> Result<Value, String> {
        let began = Instant::now();
        let started = cx.update(|cx| Self::start_named_call(this, named, tool, &arguments, cx))?;
        let (page, addon, scope, wait) = match started {
            Started::PullRequest(opened) => {
                let opened = opened.await.map_err(|_| PANEL_CLOSED.to_owned())?;
                return opened.map_err(|failure| failure.to_string());
            }
            Started::Page {
                host,
                addon,
                scope,
                tools,
            } => (host, addon, scope, tools),
        };
        if let Some(wait) = wait {
            let _ = wait.await;
        }
        let left = TOOL_CALL_TIMEOUT.saturating_sub(began.elapsed());
        let running = page
            .update(cx, |page, cx| {
                // The panel closed for good, but something still holds its page.
                if !page.tab_open() {
                    return Err(PANEL_CLOSED.to_owned());
                }
                if page.live_tools().is_none() && page.is_loading(cx) && addon.manifest.webmcp {
                    let limit = PAGE_LOAD_WAIT_TIMEOUT.as_secs();
                    return Err(format!("Web panel did not finish loading within {limit}s."));
                }
                super::agent_panels::check_declares(&addon, page.live_tools(), tool)?;
                Ok(page.invoke_tool_with(tool, arguments, left, scope, cx))
            })
            .map_err(|_| PANEL_CLOSED.to_owned())??;
        running
            .await
            .unwrap_or_else(|_| Err("Panel tool call cancelled.".to_owned()))
    }

    fn start_named_call(
        this: &WeakEntity<Self>,
        named: &Named,
        tool: &str,
        arguments: &Value,
        cx: &mut App,
    ) -> Result<Started, String> {
        let kind = this.read_with(cx, |app, cx| app.kind_and_title(named, cx));
        let (kind, _) = kind.ok().flatten().ok_or(PANEL_CLOSED)?;
        // The one route to a pull request, which also checks what the page then shows.
        if kind.addon_id() == Some(MISSION_CONTROL_ADDON_ID)
            && let Some(call) = PullRequestCall::of_agent(tool, arguments)
        {
            let call = call.map_err(|failure| failure.to_string())?;
            return Self::open_pull_request_in(this, named, call, cx).map(Started::PullRequest);
        }
        Self::with_page(this, named, cx, |page, cx| {
            #[cfg(feature = "panel-mcp")]
            super::agent_panels::check_mcp_store(&page.host, &page.addon.manifest.id, tool, cx)?;
            Ok(Started::Page {
                tools: page.start(PAGE_LOAD_WAIT_TIMEOUT, cx),
                host: page.host.downgrade(),
                addon: page.addon.clone(),
                scope: page.scope,
            })
        })?
    }

    fn open_pull_request_in(
        this: &WeakEntity<Self>,
        named: &Named,
        call: PullRequestCall,
        cx: &mut App,
    ) -> Result<oneshot::Receiver<Opened>, String> {
        match named {
            Named::Tab(owner, ..) => {
                let main = this
                    .read_with(cx, |app, _| app.preview_window)
                    .ok()
                    .flatten();
                main.ok_or_else(|| APP_CLOSED.to_owned())?
                    .update(cx, |_, window, cx| {
                        this.update(cx, |app, cx| {
                            app.open_pull_request_quietly(owner.clone(), call, window, cx)
                        })
                    })
                    .and_then(|opening| opening)
                    .map_err(|_| APP_CLOSED.to_owned())
            }
            Named::Panel(group, panel) => {
                let (handle, view) = window_of(this, group, cx)?;
                handle
                    .update(cx, |_, window, cx| {
                        view.update(cx, |view, cx| {
                            view.web_page(panel, window, cx)?;
                            Ok(view.open_pull_request(panel, call, cx))
                        })
                    })
                    .map_err(|_| PANEL_CLOSED.to_owned())?
            }
            Named::Group(_) => Err(PANEL_CLOSED.to_owned()),
        }
    }

    /// Closes tab `id` of thread `owner`, unless it holds work.
    fn close_named_tab(
        &mut self,
        owner: &PanelOwner,
        id: &TabId,
        surface: &PanelSurface,
        cx: &mut Context<'_, Self>,
    ) -> Result<(), String> {
        let title = self
            .list_tabs(owner, cx)
            .into_iter()
            .find(|tab| {
                let seed = self.panel_windows.groups.read(cx).get().seed();
                tab.id == seed.public_tab_id(owner, id).as_str()
            })
            .map_or_else(
                || surface_label(surface, &self.panel_addons),
                |tab| tab.title,
            );
        if let Some(work) = self.work_in_tab(owner, surface, cx) {
            return Err(format!("Conn closed nothing. {title}: {work}."));
        }
        self.close_tab_of(owner, id, cx);
        Ok(())
    }

    fn work_in_tab(
        &self,
        owner: &PanelOwner,
        surface: &PanelSurface,
        cx: &mut Context<'_, Self>,
    ) -> Option<&'static str> {
        let panel = self.right_panel.read(cx);
        match surface {
            PanelSurface::Kind(RightPanelTab::Addon(id)) => panel
                .web_page_of(owner, id)
                .and_then(|host| web_work(host.read(cx)))
                .or_else(|| {
                    // What it had before a restart, and did not show since.
                    let scope = self.tab_sync.page_scope();
                    let key = crate::panels::addon_page_key(owner, scope, id);
                    PanelSessions::holds_text(&key, cx).then_some(TYPED_TEXT)
                }),
            #[cfg(feature = "panel-database")]
            PanelSurface::Kind(RightPanelTab::Database) => panel
                .database_work_of(owner, cx)
                .map(crate::panels::window::database_work),
            _ => panel
                .has_unsaved_work(owner, surface, cx)
                .then_some(TYPED_TEXT),
        }
    }
}

/// The window of group `id`.
fn window_of(
    app: &WeakEntity<ConnMacApp>,
    id: &WindowGroupId,
    cx: &App,
) -> Result<(AnyWindowHandle, Entity<crate::panels::window::PanelWindow>), String> {
    app.read_with(cx, |app, _| app.panel_window(id))
        .ok()
        .flatten()
        .ok_or_else(|| "The window of this group is not open.".to_owned())
}

/// Every tab of thread `owner` and every panel in a window, all as they are at one moment.
fn list(
    app: &WeakEntity<ConnMacApp>,
    owner: &PanelOwner,
    cx: &mut App,
) -> Result<PanelGroupAnswer, String> {
    let closed = |_| APP_CLOSED.to_owned();
    let groups = app
        .read_with(cx, |app, cx| {
            let groups = app.panel_windows.groups.read(cx).get().groups().to_vec();
            let window = |group: &conn_state::WindowGroup| app.panel_window(group.id());
            groups
                .into_iter()
                .map(|group| (window(&group), group))
                .collect::<Vec<_>>()
        })
        .map_err(closed)?;
    // The first is the main display, as in the system's own settings.
    let displays: Vec<_> = cx.displays().iter().map(|display| display.id()).collect();
    let groups = groups
        .into_iter()
        .map(|(window, group)| {
            let display = window.as_ref().and_then(|(handle, _)| {
                let on = handle.update(cx, |_, window, cx| window.display(cx));
                let on = on.ok().flatten()?.id();
                let place = displays.iter().position(|display| *display == on)?;
                Some((place + 1).to_string())
            });
            let panels = group.panels().iter().map(|panel| {
                let (kind, addon_id) = kind_of(panel.kind());
                let title = window.as_ref().map_or_else(
                    || window_panel_name(panel.kind(), &[]),
                    |(_, view)| view.read(cx).title(panel, cx),
                );
                OpenPanel {
                    id: panel.id().as_str().to_owned(),
                    kind,
                    addon_id,
                    title,
                    active: group.active().id() == panel.id(),
                }
            });
            OpenPanelGroup {
                id: group.id().as_str().to_owned(),
                panels: panels.collect(),
                display,
            }
        })
        .collect();
    let tabs = app
        .update(cx, |app, cx| {
            let tabs = app.list_tabs(owner, cx);
            if !tabs.is_empty() {
                app.keep_panel_seed(cx);
            }
            tabs
        })
        .map_err(closed)?;
    Ok(PanelGroupAnswer::Listed { tabs, groups })
}

/// Closes what `named` is, or nothing. Whether a window closed.
fn close(app: &WeakEntity<ConnMacApp>, named: &Named, cx: &mut App) -> Result<bool, String> {
    let (group, panels) = match named {
        Named::Tab(owner, id, surface) => {
            return app
                .update(cx, |app, cx| app.close_named_tab(owner, id, surface, cx))
                .map_err(|_| APP_CLOSED.to_owned())?
                .map(|()| false);
        }
        Named::Panel(group, panel) => (group, vec![panel.clone()]),
        Named::Group(group) => {
            let panels = app.read_with(cx, |app, cx| {
                let groups = app.panel_windows.groups.read(cx).get();
                let group = groups.group(group);
                let panels = group.map(|group| group.panels().iter().map(|p| p.id().clone()));
                panels.map(Iterator::collect::<Vec<_>>)
            });
            let panels = panels.ok().flatten();
            (group, panels.ok_or("This window is closed already.")?)
        }
    };
    let (handle, view) = window_of(app, group, cx)?;
    handle
        .update(cx, |_, window, cx| {
            view.update(cx, |view, cx| view.close_idle(&panels, window, cx))
        })
        .map_err(|_| "This window is closed already.".to_owned())?
}

/// `tab`'s kind as `panel_open` names it where it can open one, with a web panel's id.
fn kind_of(tab: &RightPanelTab) -> (String, Option<String>) {
    let (kind, addon) = match tab {
        RightPanelTab::Files => ("files", None),
        RightPanelTab::File => ("file", None),
        RightPanelTab::Diff => ("diff", None),
        RightPanelTab::Terminal => ("terminal", None),
        RightPanelTab::Browser => ("browser", None),
        RightPanelTab::Database => ("database", None),
        RightPanelTab::Device => ("devices", None),
        RightPanelTab::Addon(id) if id == MCP_ADDON_ID => ("mcp", None),
        RightPanelTab::Addon(id) => ("addon", Some(id.clone())),
    };
    (kind.to_owned(), addon)
}

fn kind_of_surface(surface: &PanelSurface) -> (String, Option<String>) {
    match surface {
        PanelSurface::OrbitDocument(_) => ("document".to_owned(), None),
        _ => kind_of(&surface.kind()),
    }
}
