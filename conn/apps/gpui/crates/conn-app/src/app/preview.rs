//! The app's side of hosting browser tabs for agents (see [`crate::preview_host`]): which tabs
//! and connections the host serves, and the pages it asks the window to make.

use std::collections::HashMap;

use conn_client::ConnectionStatus;
use conn_preview_driver::PagePolicy;
use conn_state::thread_tabs::TabId;
use conn_state::{BrowserTabId, PanelOwner, PanelSurface};
use gpui_kit::Context;
use tokio::sync::mpsc;

use conn_desktop::orbit::{OrbitTasksClient, TaskDetail};

use super::ConnMacApp;
use crate::preview_host::{DesiredTab, EnvConnection, UiRequest, is_panel_tab};

/// Opening an Orbit task's live preview in a Browser tab. Each request reads the task again from
/// Hub (`GET /tasks/{id}`) and opens only the preview that fresh read names; no earlier read and
/// no page or annotation address is ever opened.
#[derive(Default)]
pub(super) struct TaskPreviews {
    /// Bumped per request. Only the newest request opens anything.
    generation: u64,
    /// The Hub client tests give the app in place of the live one.
    #[cfg(test)]
    client: Option<OrbitTasksClient>,
    /// What the last request came to: the address it opened, or the refusal shown.
    last: Option<Result<String, String>>,
}

impl TaskPreviews {
    /// Starts a request, and makes every earlier one stale.
    pub(super) fn begin(&mut self) -> u64 {
        self.last = None;
        self.generation += 1;
        self.generation
    }

    pub(super) fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    pub(super) fn record(&mut self, outcome: Result<&str, &str>) {
        self.last = Some(outcome.map(str::to_owned).map_err(str::to_owned));
    }
}

/// What a quit did with the preview tabs ([`ConnMacApp::leave_preview_tabs_on_quit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewQuit {
    /// Let go of, records kept for the next Conn.
    Detached,
    /// Records closed.
    Closed,
    /// Already handed to the new copy of an update: left alone.
    HandedOver,
}

impl ConnMacApp {
    /// Reads task `task_id` from Hub on [`crate::live::RT`], for a preview about to open. The
    /// read always goes to the Hub: nothing cached answers it.
    pub(super) fn read_task_for_preview(
        &self,
        task_id: i64,
    ) -> impl std::future::Future<Output = Result<TaskDetail, String>> + use<> {
        let client = self.task_preview_client();
        let read = crate::live::RT.spawn(async move {
            client?
                .get_task(task_id)
                .await
                .map_err(|error| error.to_string())
        });
        async move { read.await.map_err(|error| error.to_string())? }
    }

    fn task_preview_client(&self) -> Result<OrbitTasksClient, String> {
        #[cfg(test)]
        if let Some(client) = &self.task_previews.client {
            return Ok(client.clone());
        }
        if conn_ui::in_test() {
            return Err("The Orbit Hub is not available in tests.".to_owned());
        }
        OrbitTasksClient::live().map_err(|error| format!("The Orbit Hub is unreachable: {error}"))
    }

    /// Reads tasks through `client` instead of the live Hub.
    #[cfg(test)]
    pub(crate) fn set_task_preview_client_for_test(&mut self, client: OrbitTasksClient) {
        self.task_previews.client = Some(client);
    }

    /// What the last task preview request came to: the address it opened, or the refusal.
    #[cfg(test)]
    pub(crate) fn last_task_preview_for_test(&self) -> Option<Result<String, String>> {
        self.task_previews.last.clone()
    }

    /// Brings the preview host in line with the tabs of every thread and the connections of
    /// every environment. Cheap when nothing changed.
    pub(super) fn sync_preview_host(&mut self, cx: &mut Context<'_, Self>) {
        // A handover guest hosts no agent tab until the old process exits (`start_exclusive`),
        // and an outgoing app that detached its tabs for GO hosts none again until the handover
        // is called off (`fail_handover`).
        if crate::handover::outgoing_alive() || self.preview_detached_for_handover {
            return;
        }
        let envs = self.preview_envs();
        let panel = self.right_panel.read(cx);
        let mut tabs: Vec<DesiredTab> = self
            .thread_panels
            .all_browser_tabs(&self.right_panel_tabs)
            .into_iter()
            // A draft has no thread on the server yet.
            .filter(|(owner, _)| self.shell.find_thread(&owner.thread).is_some())
            .filter(|(owner, id)| self.hosts_tab(owner, &PanelSurface::Browser(*id)))
            .map(|(owner, id)| {
                let (url, title) = panel.browser_tab_facts(id, cx);
                DesiredTab {
                    owner,
                    id,
                    url,
                    title,
                    policy: PagePolicy::default(),
                }
            })
            .collect();
        // Each thread's open web panel is a desktop tab of its own, so agents drive it as they
        // drive Browser tabs.
        let addons = panel.addons_arc();
        let mut panel_tabs: HashMap<String, Vec<BrowserTabId>> = HashMap::new();
        for (owner, addon_id) in self.preview_panel_tabs() {
            let Some(addon) = addons.iter().find(|addon| addon.manifest.id == addon_id) else {
                continue;
            };
            let Some((url, origin, title)) = panel.addon_preview_facts(&owner, &addon_id, cx)
            else {
                continue;
            };
            let id = self.addon_tab_id(&owner, &addon_id);
            panel_tabs.entry(addon_id).or_default().push(id);
            tabs.push(DesiredTab {
                owner,
                id,
                url,
                title,
                policy: addon.preview_policy(origin),
            });
        }
        let device = self.device_name();
        self.preview_host.set_device_name(device);
        let envs = if self.browser_unusable {
            // A browser that cannot run would hold registrations it can never serve, in place of
            // another app's. Offline links end each registration and keep its record.
            envs.into_iter()
                .map(|env| EnvConnection {
                    connected: false,
                    ..env
                })
                .collect()
        } else {
            envs
        };
        let elsewhere = self
            .thread_panels
            .all_browser_tabs(&self.right_panel_tabs)
            .into_iter()
            .filter(|(owner, id)| !self.hosts_tab(owner, &PanelSurface::Browser(*id)))
            .map(|(_, id)| id)
            .collect();
        self.preview_host.set_elsewhere(elsewhere);
        self.preview_host.sync(envs, tabs);
        self.right_panel
            .update(cx, |panel, cx| panel.set_addon_preview_tabs(panel_tabs, cx));
    }

    /// Leaves the preview tabs as the quit leaves the browser host. A detaching quit (a completed
    /// handover, an update restart, or a cancelled or refused new copy of a handover) only lets
    /// go of them, so the next Conn registers each again under its record: it never closes
    /// one. An explicit quit closes their records, unless they were already handed over.
    pub(crate) fn leave_preview_tabs_on_quit(
        &mut self,
        mode: crate::runtime_warmup::HostQuitMode,
    ) -> PreviewQuit {
        match mode {
            crate::runtime_warmup::HostQuitMode::Detach => {
                self.detach_preview_for_handover();
                PreviewQuit::Detached
            }
            crate::runtime_warmup::HostQuitMode::Shutdown if self.preview_detached_for_handover => {
                PreviewQuit::HandedOver
            }
            crate::runtime_warmup::HostQuitMode::Shutdown => {
                self.preview_host.close_all();
                PreviewQuit::Closed
            }
        }
    }

    /// A Chromium start settled. When the browser turned unusable (or usable again), tells every
    /// server whether this app hosts agent tabs, and hosts its tabs again or stops.
    pub(crate) fn browser_runtime_settled(&mut self, cx: &mut Context<'_, Self>) {
        let unusable = !crate::runtime_warmup::hosts_agent_tabs();
        if unusable == self.browser_unusable {
            return;
        }
        self.browser_unusable = unusable;
        if unusable {
            log::warn!("the browser cannot run here, so this app stops hosting agent browser tabs");
        }
        let connections = self.connection.iter().cloned().chain(
            self.linked_links()
                .into_iter()
                .map(|(_, connection, _)| connection),
        );
        for connection in connections {
            connection.set_hosts_agent_tabs(!unusable);
        }
        self.sync_preview_host(cx);
    }

    /// The desktop tab of add-on `addon`'s page in thread `owner`, for the bound profile.
    pub(crate) fn addon_tab_id(&self, owner: &PanelOwner, addon: &str) -> BrowserTabId {
        crate::panels::page_tab_id(owner, self.tab_sync.page_scope(), addon)
    }

    /// Every thread's open web-panel tab, as `(owner, add-on id)`. Drafts have no server thread.
    fn preview_panel_tabs(&self) -> Vec<(PanelOwner, String)> {
        self.thread_panels
            .all_addon_tabs(&self.right_panel_tabs)
            .into_iter()
            .filter(|(owner, _)| self.shell.find_thread(&owner.thread).is_some())
            .filter(|(owner, id)| {
                let surface = PanelSurface::Kind(conn_state::RightPanelTab::Addon(id.clone()));
                self.hosts_tab(owner, &surface)
            })
            .collect()
    }

    /// An agent closed `record`, the server's record of a Browser or add-on tab of thread `owner`:
    /// the tab closes here and on the user's other Macs, whether the thread shows or not. A tab with
    /// unsaved work stays on this Mac alone.
    pub(crate) fn close_panel_record(
        &mut self,
        owner: &PanelOwner,
        record: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let browser = self
            .preview_host
            .browser_tab_of(&owner.environment, record)
            .filter(|id| self.preview_host.panel_record_matches(*id, owner, record));
        let surface = browser.map(PanelSurface::Browser).or_else(|| {
            let tabs = self.preview_panel_tabs().into_iter();
            let mut tabs = tabs.filter(|(candidate, _)| candidate == owner);
            tabs.find(|(_, addon)| {
                let tab = self.addon_tab_id(owner, addon);
                self.preview_host.panel_record_matches(tab, owner, record)
            })
            .map(|(_, addon)| PanelSurface::Kind(conn_state::RightPanelTab::Addon(addon)))
        });
        let Some(surface) = surface else {
            return;
        };
        let unsaved = self
            .right_panel
            .read(cx)
            .has_unsaved_work(owner, &surface, cx);
        let tabs = self
            .thread_panels
            .tabs_mut(owner, &mut self.right_panel_tabs);
        let Some((tabs, id)) = tabs.and_then(|tabs| {
            // A browser or an add-on has one tab in a thread.
            let id = tabs.id_of(&surface).cloned()?;
            Some((tabs, id))
        }) else {
            return;
        };
        if !unsaved {
            self.close_tab_of(owner, &id, cx);
            return;
        }
        tabs.keep(&id);
        self.save_thread_panels(cx);
        self.sync_preview_host(cx);
        cx.notify();
    }

    /// Closes tab `id` of thread `owner`, whether the thread shows or not.
    pub(super) fn close_tab_of(
        &mut self,
        owner: &PanelOwner,
        id: &TabId,
        cx: &mut Context<'_, Self>,
    ) {
        let tabs = self.thread_panels.tabs(owner, &self.right_panel_tabs);
        let Some(surface) = tabs.and_then(|tabs| tabs.surface(id)).cloned() else {
            return;
        };
        if self.thread_panels.owner() == Some(owner) {
            self.close_open_tab(id, cx);
            return;
        }
        self.thread_panels.close_parked_tab(owner, id);
        self.right_panel
            .update(cx, |panel, cx| panel.close_followed(owner, &surface, cx));
        self.save_thread_panels(cx);
        self.sync_preview_host(cx);
        cx.notify();
    }

    /// The connections the host registers tabs through: the primary server's and each linked
    /// environment's. An environment stays listed while it reconnects; it is not `connected`
    /// until it is (and, for the primary, until its config snapshot confirmed who it is).
    fn preview_envs(&self) -> Vec<EnvConnection> {
        #[cfg(test)]
        if let Some(envs) = &self.preview_test_envs {
            return envs.clone();
        }
        let mut envs = Vec::new();
        if let (Some(connection), Some(_)) = (&self.connection, &self.primary_environment) {
            let connected =
                self.primary_confirmed && matches!(self.status, Some(ConnectionStatus::Connected));
            envs.push(EnvConnection::of(
                self.primary_panel_environment(),
                connection,
                connected,
            ));
        }
        for (id, connection, connected) in self.linked_links() {
            envs.push(EnvConnection::of(id, &connection, connected));
        }
        envs
    }

    /// Answers the host's requests for pages, which only the window can make.
    pub(super) fn pump_preview_requests(
        mut requests: mpsc::UnboundedReceiver<UiRequest>,
        cx: &mut Context<'_, Self>,
    ) {
        cx.spawn(async move |this, cx| {
            while let Some(request) = requests.recv().await {
                match request {
                    UiRequest::TrimParkedPanels => {
                        let _ = this.update(cx, |app, cx| {
                            app.right_panel
                                .update(cx, |panel, cx| panel.trim_parked_web_panels(cx));
                        });
                    }
                    UiRequest::PanelRecordClosed { owner, record } => {
                        let _ = this.update(cx, |app, cx| {
                            app.close_panel_record(&owner, &record, cx);
                        });
                    }
                    UiRequest::Materialize(id) => {
                        let Ok(window) = this.read_with(cx, |app, _| app.preview_window) else {
                            break;
                        };
                        let Some(window) = window else {
                            continue;
                        };
                        let _ = window.update(cx, |_, window, cx| {
                            this.update(cx, |app, cx| app.materialize_preview_tab(id, window, cx))
                        });
                    }
                    UiRequest::Navigate { tab, url } => {
                        let Ok(window) = this.read_with(cx, |app, _| app.preview_window) else {
                            break;
                        };
                        let Some(window) = window else {
                            continue;
                        };
                        let _ = window.update(cx, |_, window, cx| {
                            this.update(cx, |app, cx| {
                                app.navigate_preview_tab(tab, url, window, cx)
                            })
                        });
                    }
                    UiRequest::SyncTab { tab, navigated_url } => {
                        if this
                            .update(cx, |app, cx| app.sync_preview_tab(tab, navigated_url, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                    UiRequest::NewBrowserTab { from, reply } => {
                        let Ok(made) =
                            this.update(cx, |app, cx| app.new_agent_browser_tab(from, cx))
                        else {
                            break;
                        };
                        let _ = reply.send(made);
                    }
                    UiRequest::SetColorScheme { tab, scheme } => {
                        if this
                            .update(cx, |app, cx| app.set_preview_color_scheme(tab, &scheme, cx))
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        })
        .detach();
    }

    fn preview_tab_owner_key(&self, id: BrowserTabId) -> Option<String> {
        self.thread_panels
            .all_browser_tabs(&self.right_panel_tabs)
            .into_iter()
            .find_map(|(owner, tab)| (tab == id).then(|| format!("thread:{}", owner.thread)))
    }

    /// Makes browser tab `id`'s page while it is hidden, if a thread still holds the tab. A
    /// web-panel tab mounts its panel and makes the panel's page.
    fn materialize_preview_tab(
        &mut self,
        id: BrowserTabId,
        window: &mut gpui_kit::Window,
        cx: &mut Context<'_, Self>,
    ) {
        if is_panel_tab(id) {
            let target = self
                .preview_panel_tabs()
                .into_iter()
                .find(|(owner, addon)| self.addon_tab_id(owner, addon) == id);
            if let Some((owner, addon)) = target
                && let Ok(target) = self.owner_panel_target(&owner, &addon)
            {
                self.right_panel.update(cx, |panel, cx| {
                    if let Ok(host) = panel.ensure_owner_web_panel(
                        &owner,
                        &conn_state::RightPanelTab::Addon(addon),
                        target.context,
                        window,
                        cx,
                    ) {
                        host.update(cx, |page, cx| page.make_page_for_agent(cx));
                    }
                });
                self.sync_preview_host(cx);
            }
            return;
        }
        if let Some(owner_key) = self.preview_tab_owner_key(id) {
            self.right_panel.update(cx, |panel, cx| {
                panel.host_preview_tab(id, Some(owner_key), window, cx);
            });
        }
    }

    /// Navigates browser tab `id` to `url` when an adopted desktop tab opened with an initial URL.
    fn navigate_preview_tab(
        &mut self,
        id: BrowserTabId,
        url: String,
        window: &mut gpui_kit::Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(owner_key) = self.preview_tab_owner_key(id) {
            self.right_panel.update(cx, |panel, cx| {
                panel.navigate_preview_tab(id, Some(owner_key), url, window, cx);
            });
            // A page that is not made yet reports no address of its own.
            self.save_thread_panels(cx);
        }
    }

    /// Refreshes the panel's UI state and `PageFacts` after an agent operated on tab `id`.
    fn sync_preview_tab(
        &mut self,
        id: BrowserTabId,
        navigated_url: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if is_panel_tab(id) {
            // The page reports its own loads. That an agent moved it, only this tells.
            let tab = self
                .preview_panel_tabs()
                .into_iter()
                .find(|(owner, addon)| self.addon_tab_id(owner, addon) == id);
            if let Some((owner, addon)) = tab {
                self.right_panel.update(cx, |panel, cx| {
                    panel.addon_used_by_agent(&owner, &addon, cx);
                });
                self.save_thread_panels(cx);
            }
            return;
        }
        self.right_panel.update(cx, |panel, cx| {
            panel.sync_preview_tab(id, navigated_url, cx);
        });
        self.save_thread_panels(cx);
    }

    /// Syncs an agent-requested color scheme change onto tab `id`.
    fn set_preview_color_scheme(
        &mut self,
        id: BrowserTabId,
        scheme: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if is_panel_tab(id) {
            return;
        }
        self.right_panel.update(cx, |panel, cx| {
            panel.set_preview_color_scheme(id, scheme, cx);
        });
    }

    /// An agent sent tab `id` to `url`, as the preview host asks the window for it.
    #[cfg(test)]
    pub(crate) fn agent_navigates_for_test(
        &mut self,
        id: BrowserTabId,
        url: &str,
        window: &mut gpui_kit::Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.navigate_preview_tab(id, url.to_owned(), window, cx);
    }

    /// The handles agents drive this app's pages through.
    #[cfg(test)]
    pub(crate) fn preview_handles_for_test(&self) -> std::sync::Arc<crate::preview_host::Handles> {
        self.preview_host.handles()
    }

    /// Gives the preview host these environments instead of the app's own connections.
    #[cfg(test)]
    pub(crate) fn set_preview_envs_for_test(
        &mut self,
        envs: Vec<EnvConnection>,
        cx: &mut Context<'_, Self>,
    ) {
        self.preview_test_envs = Some(envs);
        self.sync_preview_host(cx);
    }

    /// Marks this process's browser as unusable (or usable again), as a settled start would.
    #[cfg(test)]
    pub(crate) fn set_browser_unusable_for_test(
        &mut self,
        unusable: bool,
        cx: &mut Context<'_, Self>,
    ) {
        self.browser_unusable = unusable;
        self.sync_preview_host(cx);
    }

    /// The tabs the preview host serves, and the server tab of each that has a record.
    #[cfg(test)]
    pub(crate) fn preview_hosted_for_test(&self) -> Vec<(BrowserTabId, Option<String>)> {
        self.preview_host.hosted_for_test()
    }

    /// The address desktop tab `id` reports to its thread's agent.
    #[cfg(test)]
    pub(crate) fn preview_url_for_test(&self, id: BrowserTabId) -> String {
        self.preview_host.handles().get_or_create(id).facts().url
    }
}
