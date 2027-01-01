//! Test-only hooks into the app's state.

use conn_client::ClientEvent;
use conn_state::{PanelOwner, PanelSurface, RightPanelTab, RightPanelTabs, ThreadState};
use conn_theme::Tokens;
use gpui_kit::{App, Context, Entity, Window};

use super::{ConnMacApp, PanelOrigin, PanelReply};

impl ConnMacApp {
    pub(crate) fn open_draft_id_for_test(&self) -> Option<String> {
        self.draft.as_ref().map(|d| d.draft_id.clone())
    }

    pub(crate) fn right_panel_add_menu_open_for_test(&self) -> bool {
        self.right_panel_add_menu_open
    }

    pub(crate) fn right_panel_shows_launcher_for_test(&self) -> bool {
        self.right_panel_shows_launcher()
    }

    pub(crate) fn right_panel_for_test(&self) -> &Entity<crate::panels::RightPanel> {
        &self.right_panel
    }

    pub(crate) fn set_panel_addons_for_test(
        &mut self,
        addons: Vec<crate::panels::addons::PanelAddon>,
        cx: &mut Context<'_, Self>,
    ) {
        let shared: std::sync::Arc<[crate::panels::addons::PanelAddon]> =
            std::sync::Arc::from(addons);
        self.panel_addons = std::sync::Arc::clone(&shared);
        self.right_panel
            .update(cx, |panel, _| panel.set_addons_for_test(shared.clone()));
        self.update_panel_windows(cx, |view, cx| view.set_addons(shared.clone(), cx));
        self.schedule_recovered_panel_retry(cx);
        cx.notify();
    }

    /// The primary threads run on the machine whose Orbit server is `server` now.
    pub(crate) fn show_threads_of_for_test(&mut self, server: &str) {
        self.orbit.active_server_id = Some(server.to_owned());
    }

    pub(crate) fn right_panel_menu_for_test(&mut self, open: bool, cx: &mut Context<'_, Self>) {
        self.right_panel_add_menu_open = open;
        cx.notify();
    }

    /// The quit hook's saves, as `cx.quit()` runs them.
    pub(crate) fn quit_saves_for_test(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> impl std::future::Future<Output = ()> + use<> {
        self.quit_saves(cx)
    }

    pub(crate) fn pending_recovered_panel_owners_for_test(
        &self,
    ) -> std::collections::BTreeSet<String> {
        self.pending_recovered_panel_owners.clone()
    }

    /// The route controls the header shows: panel id, active address, default address and
    /// whether a preview route is active.
    pub(crate) fn route_switcher_for_test(
        &self,
        cx: &App,
    ) -> Option<(String, String, Option<String>, bool)> {
        let open_tabs = self.visible_right_panel_tabs();
        let surface =
            self.right_panel
                .read(cx)
                .displayed_surface(self.right_panel_surface(), &open_tabs, cx);
        self.route_addon_for_surface(&surface)
            .map(|(addon, active)| {
                (
                    addon.manifest.id.clone(),
                    active,
                    addon.default_url(),
                    addon.preview_url().is_some(),
                )
            })
    }

    /// Shows what a launch with a saved Orbit session (`Launch::AwaitOrbit`) shows: no demo
    /// fixture, no server and nothing selected until the Hub confirms one.
    pub(crate) fn await_orbit_launch_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.reset_environment_state();
        cx.notify();
    }

    /// What quitting now saves of this session.
    pub(crate) fn session_state_for_test(&self, cx: &App) -> crate::session_state::SessionState {
        self.current_session_state(cx)
    }

    /// Runs terminals on the thread's server, as every app but the offline demo does. Until one
    /// connects they wait, so no test starts a shell on this Mac.
    pub(crate) fn run_terminals_on_servers_for_test(&mut self) {
        self.offline_demo = false;
    }

    /// Connects to `url` as the primary server, as a Hub-confirmed target does.
    pub(crate) fn connect_primary_for_test(
        &mut self,
        url: url::Url,
        label: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.connect_to_server_config(
            conn_client::ServerConfig {
                http_base_url: url,
                credential: conn_client::Credential::Bearer("test-token".to_owned()),
            },
            None,
            Some(label.to_owned()),
            false,
            cx,
        );
    }

    /// Starts as a Mac with Orbit sync on that has neither read nor cached a profile.
    pub(crate) fn await_orbit_profile_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.orbit.awaits_profile = true;
        self.reload_panel_addons(cx);
    }

    /// How many times a panel place's Retry asked for the Hub panel registration again.
    pub(crate) fn panel_registration_retries_for_test(&self) -> usize {
        self.panel_registration_retries
    }

    /// The tab a launcher letter opens.
    pub(crate) fn menu_shortcut_tab_for_test(&self, key: &str) -> Option<RightPanelTab> {
        super::right_panel::resolve_menu_shortcut_tab(key, &self.panel_addons)
    }

    pub(crate) fn apply_orbit_profile_fetch_for_test(
        &mut self,
        result: crate::orbit_sync::OrbitFetchResult,
        cx: &mut Context<'_, Self>,
    ) {
        self.finish_orbit_fetch(Ok(result), false, cx);
    }

    /// One batch of server events, applied as the connection's batch loop applies it.
    pub(crate) fn apply_batch_for_test(
        &mut self,
        batch: Vec<ClientEvent>,
        cx: &mut Context<'_, Self>,
    ) {
        self.apply_batch(batch, None, cx);
    }

    /// One server event, applied as the connection's batch loop applies it.
    pub(crate) fn apply_event_for_test(&mut self, event: ClientEvent, cx: &mut Context<'_, Self>) {
        self.apply_batch(vec![event], None, cx);
    }

    /// What a server switch does to the app's state, without opening a connection.
    pub(crate) fn switch_server_state_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.reset_environment_state();
        self.sync_chat(cx);
        cx.notify();
    }

    /// An agent's panel request from `environment` (`None`: the primary connection), through
    /// the same dispatch as a connection's; the answer comes back on the receiver.
    pub(crate) fn dispatch_agent_panel_request_for_test(
        &self,
        request: conn_contract::AgentPanelRequest,
        environment: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<conn_contract::source::DesktopPanelResponse> {
        self.dispatch_files_action_for_test(request, None, environment, cx)
    }

    /// As `dispatch_agent_panel_request_for_test`, for an agent's Files tool (`files_action`).
    pub(crate) fn dispatch_files_action_for_test(
        &self,
        request: conn_contract::AgentPanelRequest,
        files_action: Option<conn_contract::source::FilesAction>,
        environment: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<conn_contract::source::DesktopPanelResponse> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let origin =
            environment.map_or(PanelOrigin::Primary, |e| PanelOrigin::Linked(e.to_owned()));
        let request = conn_contract::source::DesktopPanelRequest {
            panel: request,
            files_action,
        };
        self.dispatch_agent_panel_request(request.into(), origin, PanelReply::Test(tx), cx);
        rx
    }

    /// As `dispatch_agent_panel_request_for_test`, for an action on open panels by id.
    pub(crate) fn dispatch_group_action_for_test(
        &self,
        frame: conn_contract::source::PanelRequestFrame,
        environment: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<conn_contract::source::PanelResponseFrame> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let origin =
            environment.map_or(PanelOrigin::Primary, |e| PanelOrigin::Linked(e.to_owned()));
        self.dispatch_agent_panel_request(frame, origin, PanelReply::TestFrame(tx), cx);
        rx
    }

    pub(crate) fn prepare_background_panel_for_test(
        &mut self,
        request: &conn_contract::AgentPanelRequest,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<String> {
        let owner = self.panel_owner_of_thread(&request.thread_id);
        self.prepare_background_panel(&owner, request, "not on thread", window, cx)
    }

    /// The panel owner of thread `thread`, as requests and the Database panel key it.
    pub(crate) fn panel_owner_for_test(&self, thread: &str) -> PanelOwner {
        self.panel_owner_of_thread(thread)
    }

    pub(crate) fn right_panel_tabs(&self) -> &RightPanelTabs {
        &self.right_panel_tabs
    }

    /// Test helper: marks `project_id` as the server's scratch (General) project, or none.
    pub(crate) fn set_scratch_project_for_test(&mut self, project_id: Option<&str>) {
        self.scratch_project_id = project_id.map(str::to_owned);
    }

    /// Test helper: the folder the primary server says its No project threads run in
    /// (`ServerConfig.scratchWorkspaceRoot`).
    pub(crate) fn set_scratch_root_for_test(&mut self, root: &str) {
        self.scratch_workspace_root = Some(root.to_owned());
    }

    /// Test helper: opens the right panel's `+` menu.
    pub(crate) fn open_right_panel_add_menu_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.right_panel_add_menu_open = true;
        cx.notify();
    }

    /// Test helper: the surfaces the `+` menu offers, and the tabs the strip shows.
    pub(crate) fn offered_and_visible_tabs_for_test(
        &self,
    ) -> (Vec<RightPanelTab>, Vec<PanelSurface>) {
        (
            self.available_right_panel_tabs(),
            self.visible_right_panel_tabs()
                .into_iter()
                .map(|(_, surface)| surface)
                .collect(),
        )
    }

    /// Maximized, terminal drawer open, and the panel's width.
    pub(crate) fn right_panel_state_for_test(&self) -> (bool, bool, f32) {
        (
            self.right_panel_maximized,
            self.terminal_drawer_open,
            self.layout.right_panel_width,
        )
    }

    /// The drawer flag and width as a toggle and a seam drag leave them, without a shell.
    pub(crate) fn set_drawer_and_width_for_test(&mut self, drawer: bool, width: f32) {
        self.terminal_drawer_open = drawer;
        self.layout.set_right_panel_width(width);
    }

    pub(crate) fn set_sidebar_width_for_test(&mut self, width: f32, cx: &mut Context<'_, Self>) {
        self.layout.drag_sidebar_width(width, 1440.0, 0.0);
        cx.notify();
    }

    /// Whose gap is dragged now: the sidebar's (`false`) or the right panel's (`true`).
    pub(crate) fn dragged_gap_for_test(&self) -> Option<bool> {
        match self.seam_drag? {
            super::SeamDrag::Sidebar { .. } => Some(false),
            super::SeamDrag::RightPanel { .. } => Some(true),
            super::SeamDrag::TerminalDrawer { .. } => None,
        }
    }

    /// The focus of the resize handle beside the sidebar or the right panel.
    pub(crate) fn seam_focus_for_test(&self, right_panel: bool) -> gpui_kit::FocusHandle {
        self.seam_focus[usize::from(right_panel)].clone()
    }

    pub(crate) fn browser_weak_for_test(
        &self,
        id: conn_state::BrowserTabId,
        cx: &App,
    ) -> Option<gpui_kit::WeakEntity<crate::panels::BrowserPanelHandle>> {
        self.right_panel.read(cx).browser_handle(id, cx)
    }

    /// The browser tabs of `owner`'s thread, shown or parked.
    pub(crate) fn browser_tabs_of_for_test(
        &self,
        owner: &conn_state::PanelOwner,
    ) -> Vec<conn_state::BrowserTabId> {
        self.thread_panels
            .all_browser_tabs(&self.right_panel_tabs)
            .into_iter()
            .filter_map(|(tab_owner, id)| (tab_owner == *owner).then_some(id))
            .collect()
    }

    /// The address browser tab `id` loads, once its browser exists.
    pub(crate) fn browser_target_for_test(
        &self,
        id: conn_state::BrowserTabId,
        cx: &App,
    ) -> Option<String> {
        self.right_panel.read(cx).browser_target(id, cx)
    }

    /// Test helper: makes `records` the queue of `project_id` on the open thread's environment
    /// (as an `annotations.subscribe` snapshot would) and syncs the chat.
    pub(crate) fn set_annotations_for_test(
        &mut self,
        project_id: &str,
        records: Vec<conn_state::AnnotationRecord>,
        cx: &mut Context<'_, Self>,
    ) {
        // Follow the open thread's queue, then take the snapshot as its connection would.
        self.sync_chat(cx);
        let environment = self.context_environment();
        self.apply_annotation_snapshot(environment.as_deref(), project_id, records);
        self.sync_chat(cx);
        cx.notify();
    }

    /// Test helper: how many message sends still wait for the server's answer.
    #[must_use]
    pub(crate) fn sends_in_flight_for_test(&self) -> usize {
        self.sends.in_flight_for_test()
    }

    /// Test helper: runs an annotation action from the shown panel (the Device panel, or the
    /// browser tab `browser`), as the panel's event does.
    pub(crate) fn annotation_action_for_test(
        &mut self,
        browser: Option<conn_state::BrowserTabId>,
        action: crate::panels::annotations::AnnotationAction,
        cx: &mut Context<'_, Self>,
    ) {
        let owner = self.annotation_owner(browser);
        self.handle_annotation_action(action, owner, cx);
    }

    /// Test helper: shows no thread at all, as the app does before one is picked.
    pub(crate) fn clear_thread_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.layout.selected_thread_id = None;
        self.sync_chat(cx);
        cx.notify();
    }

    /// Test helper: injects a synthetic [`ThreadState`], selects it, and syncs the chat timeline.
    pub(crate) fn set_thread_for_test(
        &mut self,
        thread_id: String,
        thread: ThreadState,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(current) = self.thread_mut(&thread_id) {
            *current = thread;
        } else {
            self.insert_local_thread(thread_id.clone(), thread);
        }
        self.layout.selected_thread_id = Some(thread_id.clone());
        if let Some(shell_thread) = self.shell.find_thread(&thread_id) {
            self.layout.selected_project_id = Some(shell_thread.project_id.clone());
        }
        self.sync_chat(cx);
        cx.notify();
    }

    #[must_use]
    pub(crate) fn image_viewer_for_test(
        &self,
    ) -> Option<Entity<crate::chat::image_viewer::ImageViewer>> {
        self.image_viewer.clone()
    }

    /// Test helper: opens the viewer on `items[index]` without a thumbnail click.
    pub(crate) fn open_image_viewer_for_test(
        &mut self,
        items: Vec<crate::chat::image_viewer::ViewerItem>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.open_image_viewer(items, index, window, cx);
    }

    #[must_use]
    pub(crate) fn diagram_viewer_for_test(
        &self,
    ) -> Option<Entity<crate::chat::diagram_viewer::DiagramViewer>> {
        self.diagram_viewer.clone()
    }

    pub(crate) fn chat_for_test(&self) -> Entity<crate::chat::ChatView> {
        self.chat.clone()
    }

    /// Closes the Thread Actions menu, as Escape would.
    pub(crate) fn close_thread_menu_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.thread_menu = None;
        cx.notify();
    }

    /// The window's turning glyphs.
    #[must_use]
    pub(crate) fn turning_for_test(&self) -> Entity<crate::turning::TurningHost> {
        self.regions.turning.clone()
    }

    /// Keeps drafts in `path` for this test, as a run with a config directory does.
    pub(crate) fn set_drafts_path_for_test(&mut self, path: std::path::PathBuf) {
        self.drafts_path = Some(path);
    }

    pub(crate) fn settle_drafts_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.settle_drafts(cx);
    }

    /// Reads the drafts file back in, as a start does.
    pub(crate) fn restore_saved_drafts_for_test(&mut self, cx: &mut Context<'_, Self>) {
        let _ = self.restore_saved_drafts(cx);
        cx.notify();
    }

    /// The widths kept for the next launch: the thread sidebar's and the right panel's.
    pub(crate) fn saved_panel_widths_for_test(&self) -> (Option<f32>, Option<f32>) {
        self.sidebar.saved_widths()
    }

    /// The right panel's width as drawn in a window `viewport_w` wide.
    pub(crate) fn right_panel_effective_width_for_test(&self, viewport_w: f32) -> f32 {
        self.right_panel_effective_width(viewport_w)
    }

    /// What the thread rename editor holds.
    pub(crate) fn rename_input_value_for_test(&self, cx: &gpui_kit::App) -> String {
        self.rename_input.read(cx).value().to_string()
    }

    /// Keeps `width` for the right panel as a launch restores a saved one.
    pub(crate) fn set_right_panel_width_for_test(
        &mut self,
        width: f32,
        cx: &mut Context<'_, Self>,
    ) {
        self.layout.set_right_panel_width(width);
        cx.notify();
    }

    pub(crate) fn dismiss_shell_popovers_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.dismiss_shell_popovers(cx);
    }

    /// The open new-thread draft's id and project.
    #[must_use]
    pub(crate) fn open_draft_for_test(&self) -> Option<(String, String)> {
        self.draft
            .as_ref()
            .map(|d| (d.draft_id.clone(), d.project_id.clone()))
    }

    /// Deletes `thread_id`, as the confirmed `Delete thread` does.
    pub(crate) fn delete_thread_for_test(&mut self, thread_id: &str, cx: &mut Context<'_, Self>) {
        self.delete_thread_now(thread_id, &std::collections::HashSet::new(), cx);
    }

    /// Ends a profile read as `outcome`, a failed one included.
    pub(crate) fn finish_profile_read_for_test(
        &mut self,
        outcome: Result<crate::orbit_sync::OrbitFetchResult, conn_desktop::orbit::ProfileError>,
        cx: &mut Context<'_, Self>,
    ) {
        self.finish_orbit_fetch(outcome, false, cx);
    }

    /// Starts as a Mac with Orbit on that has not listed the fleet yet, or ends that wait with
    /// `fleet`, as a fleet read does.
    pub(crate) fn await_fleet_for_test(
        &mut self,
        fleet: Option<conn_desktop::orbit::OrbitFleet>,
        cx: &mut Context<'_, Self>,
    ) {
        match fleet {
            None => {
                self.orbit.forget_fleet();
                self.orbit.fleet_pending = true;
            }
            Some(fleet) => {
                self.orbit.apply_fleet(fleet);
                self.sync_linked_environments(cx);
            }
        }
    }

    #[must_use]
    pub(crate) fn thread_menu_copy_open_for_test(&self) -> bool {
        self.thread_menu.as_ref().is_some_and(|m| m.copy_open)
    }

    #[must_use]
    pub(crate) fn thread_menu_open_for_test(&self) -> bool {
        self.thread_menu.is_some()
    }

    #[must_use]
    pub(crate) fn theme_id_for_test(&self) -> &str {
        &self.theme_id
    }

    pub(crate) fn tokens_for_test(&self) -> &Tokens {
        &self.tokens
    }

    /// Turns Reduce Transparency on or off, as its switch in Settings does.
    pub(crate) fn set_reduce_transparency_for_test(
        &mut self,
        enabled: bool,
        cx: &mut Context<'_, Self>,
    ) {
        self.set_reduce_transparency(enabled, cx);
    }

    pub(crate) fn theme_changes_for_test(&self) -> u64 {
        self.theme_changes
    }

    /// Test helper: the provider catalog this machine reports.
    pub(crate) fn set_server_config_for_test(
        &mut self,
        config: std::sync::Arc<conn_state::providers::ServerConfigState>,
        cx: &mut Context<'_, Self>,
    ) {
        self.server_config = config;
        self.push_server_config(cx);
    }

    pub(crate) fn open_thread_hover_for_test(
        &mut self,
        thread_id: &str,
        cx: &mut Context<'_, Self>,
    ) {
        let now = std::time::Instant::now();
        if let crate::sidebar::hover_card_state::Entered::Wait(generation) =
            self.thread_hover.enter(thread_id, now)
        {
            self.thread_hover.elapse(generation);
        }
        cx.notify();
    }
}
