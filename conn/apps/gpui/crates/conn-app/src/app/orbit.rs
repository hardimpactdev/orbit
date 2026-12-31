//! Orbit: realtime events, the fleet, the profile and the settings it syncs.

use gpui_kit::Context;

use super::ConnMacApp;
use super::tab_sync::worth_retrying;
use crate::orbit_sync::{
    OrbitSyncStatus, ProfileFetchDone, ProfileRequest, ProfileTrigger, Refusal, device_refusal,
    fleet_retry_pause,
};
use conn_desktop::orbit::{ProfileError, ProfileResult, TasksErrorReason};

/// How often the Hub's `project-sync` snapshot is read again between other triggers.
const PROJECT_SYNC_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);

impl ConnMacApp {
    /// Listens to the app-wide Orbit Hub notices (`FleetChanged`, `ProfileChanged`) of the shared
    /// follower so Nodes, Instances, and profiles refresh live.
    pub(super) fn pump_orbit_realtime(
        mut events: tokio::sync::broadcast::Receiver<conn_desktop::orbit::OrbitRealtimeEvent>,
        cx: &mut Context<'_, Self>,
    ) {
        cx.spawn(async move |this, cx| {
            loop {
                let recv = crate::live::RT
                    .spawn(async move {
                        let item = events.recv().await;
                        (item, events)
                    })
                    .await;
                let Ok((item, next_rx)) = recv else {
                    break;
                };
                events = next_rx;
                let lagged = matches!(
                    item,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
                );
                let event = match item {
                    Ok(ev) => ev,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        conn_desktop::orbit::OrbitRealtimeEvent::FleetChanged
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let alive = this.update(cx, |app, cx| match event {
                    conn_desktop::orbit::OrbitRealtimeEvent::FleetChanged => {
                        app.refresh_orbit_fleet(cx);
                        // A lagged stream may have missed anything: read filings and the profile
                        // again too.
                        if lagged {
                            app.refresh_project_sync(cx);
                            app.sync_orbit_profile(false, ProfileTrigger::Realtime, cx);
                        }
                    }
                    conn_desktop::orbit::OrbitRealtimeEvent::ProfileChanged => {
                        app.sync_orbit_profile(true, ProfileTrigger::Realtime, cx);
                    }
                    conn_desktop::orbit::OrbitRealtimeEvent::PullRequestsInvalidated => {
                        // Bridged web panels receive `orbit.pull_requests.invalidation` directly over SSE.
                    }
                    conn_desktop::orbit::OrbitRealtimeEvent::AnnotationsInvalidated => {
                        // Conn annotation views subscribe in a later slice (8D-1b).
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Takes over what the shared follower learns of this device's access: each refusal, and each time the Hub admits it.
    pub(super) fn pump_orbit_access(
        tasks: &crate::orbit_tasks::OrbitTasksRuntime,
        cx: &mut Context<'_, Self>,
    ) {
        let mut refusal = tasks.refusal();
        cx.spawn(async move |this, cx| {
            loop {
                let reason = *refusal.borrow_and_update();
                if let Some(reason) = reason
                    && this
                        .update(cx, |app, cx| app.device_refused(reason, true, cx))
                        .is_err()
                {
                    break;
                }
                if refusal.changed().await.is_err() {
                    break;
                }
            }
        })
        .detach();
        let Some(mut admitted) = tasks.admitted() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            while admitted.changed().await.is_ok() {
                if this.update(cx, |app, cx| app.device_admitted(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// The Hub refused this device: Conn says so, keeps what it shows, and asks nothing by itself
    /// until the Hub admits this device again. `of_follower` says who was refused ([`Refusal`]).
    fn device_refused(
        &mut self,
        reason: TasksErrorReason,
        of_follower: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let before = self.orbit.refused.is_some_and(|before| before.of_follower);
        self.orbit.refused = Some(Refusal {
            reason,
            of_follower: of_follower || before,
            asked_again: false,
        });
        self.orbit.status = OrbitSyncStatus::Refused(reason);
        if reason == TasksErrorReason::NotANode {
            // Whose Projects these are is no longer known. A Mac without Hub authority may still
            // have access to its own.
            self.withdraw_project_identity(cx);
        }
        self.orbit.fleet_pending &= self.orbit.is_used_here();
        self.sync_device_fleet(cx);
        self.advance_draft_machine(cx);
        self.refresh_settings_orbit_info(cx);
        cx.notify();
    }

    /// The user has Conn ask the Hub again, so this device's access may have been refreshed. The
    /// follower that stopped goes on; no other one starts. The refusal stands until the Hub decided.
    /// Returns whether there is one.
    fn retry_orbit_access(&mut self) -> bool {
        let Some(refused) = &mut self.orbit.refused else {
            return false;
        };
        refused.asked_again = true;
        // What a read from before still answers says nothing of the access now.
        self.orbit.fleet_generation += 1;
        self.orbit_tasks.retry_after_access_refresh();
        true
    }

    /// The Hub admits this device, which ends a refusal the user had Conn ask about again.
    fn device_admitted(&mut self, cx: &mut Context<'_, Self>) {
        if !self
            .orbit
            .refused
            .is_some_and(|refused| refused.asked_again)
        {
            return;
        }
        self.orbit.refused = None;
        self.sync_device_fleet(cx);
        if self.orbit.fleet_away {
            self.refresh_orbit_fleet(cx);
        }
    }

    /// Checks the current profile binding periodically so the follower can pick up changes.
    pub(super) fn start_orbit_profile_channel_renewal(cx: &mut Context<'_, Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(5 * 60))
                    .await;
                let alive = this.update(cx, |app, cx| {
                    app.sync_orbit_profile(false, ProfileTrigger::Renewal, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Reads the Hub's `project-sync` snapshot again on a short timer: filings an agent or another
    /// client writes through the Hub reach no shell stream, and one bulk read covers them all.
    pub(super) fn start_project_sync_refresh(cx: &mut Context<'_, Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROJECT_SYNC_REFRESH).await;
                if this
                    .update(cx, |app, cx| app.refresh_project_sync(cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    /// Reads the Hub's projects, icons and filings once (`GET /api/v1/project-sync`) and applies
    /// the snapshot when it validated whole; a failure keeps the last one.
    pub(crate) fn refresh_project_sync(&mut self, cx: &mut Context<'_, Self>) {
        if self.orbit.refused.is_some() || !crate::orbit_sync::orbit_sync_enabled_by_env() {
            return;
        }
        let Some(reader) = self.orbit.project_sync.reader() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let generation = reader.generation();
            let task = crate::live::RT.spawn(reader.read());
            let read = match task.await {
                Ok(read) => read,
                Err(err) => crate::orbit_sync::ProjectSyncRead {
                    generation,
                    outcome: Err(conn_desktop::orbit::CachedSyncError::Sync(
                        conn_desktop::orbit::ProfileError::Unreachable(err.to_string()),
                    )),
                },
            };
            let _ = this.update(cx, |app, cx| app.apply_project_sync(read, cx));
        })
        .detach();
    }

    /// The Orbit Node a profile fetch reported. Another Node than before is another Hub identity:
    /// the old snapshot says nothing about it and goes at once. Returns whether it was replaced.
    pub(crate) fn adopt_hub_identity(&mut self, node_id: i64, cx: &mut Context<'_, Self>) -> bool {
        if !self.orbit.project_sync.set_identity(node_id) {
            return false;
        }
        self.shell.set_hub_filings(None);
        self.hub_filings_changed(cx);
        true
    }

    /// Applies a finished `project-sync` read to the sidebar and header.
    pub(crate) fn apply_project_sync(
        &mut self,
        read: crate::orbit_sync::ProjectSyncRead,
        cx: &mut Context<'_, Self>,
    ) {
        let read_ok = read.outcome.is_ok();
        let applied = self.orbit.project_sync.apply(read);
        self.show_project_identity(applied, cx);
        self.sync_project_icon_editor(read_ok);
    }

    /// The Hub confirmed `who` on a profile fetch: shows its cached Project identity on a cold
    /// start, and clears another account's at once.
    pub(crate) fn adopt_confirmed_account(
        &mut self,
        who: &crate::orbit_sync::ConfirmedHubAccount,
        cx: &mut Context<'_, Self>,
    ) {
        let applied = self.orbit.project_sync.confirm(who);
        self.show_project_identity(applied, cx);
    }

    /// The Hub refused this caller: its Project identity is no longer shown or cached.
    pub(crate) fn withdraw_project_identity(&mut self, cx: &mut Context<'_, Self>) {
        let applied = self.orbit.project_sync.sign_out();
        self.show_project_identity(applied, cx);
    }

    fn show_project_identity(
        &mut self,
        applied: crate::orbit_sync::ProjectSyncApplied,
        cx: &mut Context<'_, Self>,
    ) {
        use crate::orbit_sync::ProjectSyncApplied;
        let filings = match applied {
            ProjectSyncApplied::Kept => return,
            ProjectSyncApplied::Shown(filings) => Some(filings),
            ProjectSyncApplied::Cleared => None,
        };
        self.shell.set_hub_filings(filings);
        self.hub_filings_changed(cx);
    }

    /// The Hub's filings or the ids the primary environment goes by changed: the sidebar groups,
    /// the scope's older pages and the rows redraw.
    pub(crate) fn hub_filings_changed(&mut self, cx: &mut Context<'_, Self>) {
        self.sync_hub_environment_ids();
        self.invalidate_thread_directory();
        self.drive_older_pages(cx);
        cx.notify();
    }

    /// Gives a replaced shell the last applied Hub snapshot: the Hub's filings outlive any one
    /// environment's shell.
    pub(crate) fn reapply_hub_filings(&mut self) {
        self.shell
            .set_hub_filings(self.orbit.project_sync.filings().cloned());
        self.sync_hub_environment_ids();
    }

    /// Hands the shell the ids the Hub may name the primary environment by: the id its server
    /// reports for itself and the Orbit target id, besides the id merges name it by.
    pub(crate) fn sync_hub_environment_ids(&mut self) {
        let mut ids: Vec<String> = Vec::new();
        if let Some(configured) = self.server_config.environment_id() {
            ids.push(configured.to_owned());
        }
        let primary = self.primary_environment_id();
        if !ids.contains(&primary) {
            ids.push(primary);
        }
        self.shell.set_hub_environment_ids(ids);
    }

    /// Background refresh of the Orbit Nodes & Instances fleet. A notice comes once, so a read the
    /// Hub does not answer is tried again until it does, a newer refresh replaces this one, or the
    /// Hub refuses this device. The last fleet stays meanwhile.
    pub(super) fn refresh_orbit_fleet(&mut self, cx: &mut Context<'_, Self>) {
        if self.orbit.refused.is_some() {
            return;
        }
        // Tests count the request instead: the Hub is not there, and a Tokio task finishing
        // after a `#[gpui::test]` trips the next test's `TestScheduler`.
        #[cfg(test)]
        if conn_ui::in_test() && self.orbit.fleet_client.is_none() {
            self.orbit.fleet_refreshes_for_test += 1;
            return;
        }
        let Some(client) = self.orbit.fleet_client() else {
            return;
        };
        self.orbit.fleet_generation += 1;
        let generation = self.orbit.fleet_generation;
        cx.spawn(async move |this, cx| {
            let mut failures = 0;
            loop {
                let started = this.update(cx, |app, cx| {
                    if app.orbit.fleet_generation != generation || app.orbit.refused.is_some() {
                        return None;
                    }
                    let nodes = app.refresh_orbit_nodes(client.clone(), generation, cx);
                    let local_node = app.orbit.node.as_ref().map(|n| n.name.clone());
                    let client = client.clone();
                    let fleet = crate::live::RT
                        .spawn(async move { client.list_fleet(local_node.as_deref()).await });
                    Some((nodes, fleet))
                });
                let Ok(Some((nodes, fleet))) = started else {
                    break;
                };
                let outcome = fleet
                    .await
                    .unwrap_or_else(|err| Err(ProfileError::Unreachable(err.to_string())));
                let again =
                    this.update(cx, |app, cx| app.finish_fleet_read(generation, outcome, cx));
                nodes.await;
                if !matches!(again, Ok(true)) {
                    break;
                }
                cx.background_executor()
                    .timer(fleet_retry_pause(failures))
                    .await;
                failures += 1;
            }
        })
        .detach();
    }

    /// The user refreshed Devices: the fleet, or access first when the Hub refused this device.
    pub(super) fn refresh_devices(&mut self, cx: &mut Context<'_, Self>) {
        if self.orbit.refused.is_some() {
            self.sync_orbit_profile(false, ProfileTrigger::DevicesRefresh, cx);
        } else {
            self.refresh_orbit_fleet(cx);
        }
    }

    /// Applies the answer to the fleet read of `generation`. Returns whether to read again.
    fn finish_fleet_read(
        &mut self,
        generation: u64,
        outcome: ProfileResult<conn_desktop::orbit::OrbitFleet>,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        // A slower, older response must not restore a stopped VM.
        if self.orbit.fleet_generation != generation {
            return false;
        }
        match outcome {
            Ok(fleet) => {
                self.orbit.apply_fleet(fleet);
                self.sync_linked_environments(cx);
                self.refresh_settings_orbit_info(cx);
                if std::mem::take(&mut self.orbit.fleet_away) {
                    // The tasks and the profile were asked for with the fleet, and the Hub was
                    // away for them too.
                    self.orbit_tasks.refresh_tasks();
                    self.sync_orbit_profile(true, ProfileTrigger::Realtime, cx);
                }
                cx.notify();
                false
            }
            Err(err) => {
                if let Some(reason) = device_refusal(&err) {
                    self.device_refused(reason, false, cx);
                    return false;
                }
                let again = worth_retrying(&err);
                self.orbit.fleet_away |= again;
                again
            }
        }
    }

    /// Reads the node registry by itself, for the Macs Devices shows: an outage of the Instance or Project registries says
    /// nothing about a Mac and must not hold back what the nodes report.
    fn refresh_orbit_nodes(
        &self,
        client: conn_desktop::orbit::OrbitFleetClient,
        generation: u64,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::Task<()> {
        cx.spawn(async move |this, cx| {
            let task = crate::live::RT.spawn(async move { client.list_nodes(None).await });
            if let Ok(Ok(nodes)) = task.await {
                let _ = this.update(cx, |app, cx| {
                    if app.orbit.fleet_generation != generation {
                        return;
                    }
                    app.orbit.apply_nodes(nodes.registry_nodes);
                    app.sync_device_fleet(cx);
                });
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn follow_fleet_for_test(
        &mut self,
        hub: conn_desktop::orbit::OrbitFleetClient,
        events: tokio::sync::broadcast::Receiver<conn_desktop::orbit::OrbitRealtimeEvent>,
        cx: &mut Context<'_, Self>,
    ) {
        self.orbit.fleet_client = Some(hub);
        Self::pump_orbit_realtime(events, cx);
    }

    /// Reads the profile from `hub`, and takes over what `tasks` and its follower say from now on.
    #[cfg(test)]
    pub(crate) fn follow_orbit_for_test(
        &mut self,
        hub: std::sync::Arc<dyn conn_desktop::orbit::HubTransport>,
        tasks: crate::orbit_tasks::OrbitTasksRuntime,
        cx: &mut Context<'_, Self>,
    ) {
        self.orbit.install_profile_hub(hub);
        self.orbit_tasks = std::sync::Arc::new(tasks);
        let tasks = std::sync::Arc::clone(&self.orbit_tasks);
        Self::pump_orbit_access(&tasks, cx);
    }

    #[cfg(test)]
    pub(crate) fn orbit_status_for_test(&self) -> &OrbitSyncStatus {
        &self.orbit.status
    }

    /// How many fleet re-reads the app requested in this test.
    #[cfg(test)]
    pub(crate) fn fleet_refreshes_for_test(&self) -> usize {
        self.orbit.fleet_refreshes_for_test
    }

    /// Adopt the authoritative saved route only while the same profile is still bound.
    pub(super) fn push_orbit_panel_preview_url(
        &mut self,
        profile_id: i64,
        panel_id: String,
        preview_url: Option<String>,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::Task<Result<serde_json::Value, String>> {
        if !crate::orbit_sync::orbit_sync_enabled_by_env() {
            return gpui_kit::Task::ready(Err("Orbit profile sync is disabled.".to_owned()));
        }
        let generation = self.orbit.binding_generation;
        cx.spawn(async move |this, cx| {
            let saved = crate::live::RT
                .spawn(crate::orbit_sync::push_panel_preview_url(
                    profile_id,
                    panel_id.clone(),
                    preview_url,
                ))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?
                .ok_or("The panel is no longer in the Orbit profile.")?;
            this.update(cx, |app, cx| {
                app.orbit.apply_saved_panel_edit(generation, &saved)?;
                app.reload_panel_addons(cx);
                app.refresh_settings_orbit_info(cx);
                app.panel_route_result(&panel_id, true)
            })
            .map_err(|e| e.to_string())?
        })
    }

    /// Refreshes the cached list of active routed Orbit Instances for `project_slug`. After the
    /// Hub refused this device the list stays as it was.
    pub(super) fn refresh_orbit_project_instances(
        &mut self,
        project_slug: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if self.orbit.refused.is_some() || !self.orbit.reads_hub() {
            return;
        }
        let slug = project_slug.trim().to_owned();
        if slug.is_empty() {
            return;
        }
        let hub = self.orbit.profile_hub();
        cx.spawn(async move |this, cx| {
            let task = crate::live::RT.spawn(crate::orbit_sync::fetch_orbit_project_instances(
                hub,
                slug.clone(),
            ));
            if let Ok(Ok(instances)) = task.await {
                let _ = this.update(cx, |app, cx| {
                    app.orbit_project_instances.insert(slug, instances);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Retry on a panel's place that waits for, or lacks, its Hub panel registration: rebuild the
    /// catalogue from the cached profile, then read the profile again. A registration the read
    /// brings mounts its panel; until then the place keeps its unavailable state.
    pub(crate) fn retry_panel_registration(&mut self, cx: &mut Context<'_, Self>) {
        self.panel_registration_retries += 1;
        self.reload_panel_addons(cx);
        if crate::orbit_sync::orbit_sync_enabled_by_env() {
            self.sync_orbit_profile(false, ProfileTrigger::PanelRetry, cx);
        }
    }

    /// Syncs workspaces, appearance, and desktop settings from Orbit Hub on `live::RT`. One
    /// read runs at a time: a request while one runs is read once right after it
    /// ([`crate::orbit_sync::ProfileFetches`]). After the Hub refused this device only a read the
    /// user asked for starts, and it asks for access again.
    pub(crate) fn sync_orbit_profile(
        &mut self,
        allow_theme_adopt: bool,
        trigger: ProfileTrigger,
        cx: &mut Context<'_, Self>,
    ) {
        let request = ProfileRequest {
            allow_theme_adopt,
            trigger,
        };
        if trigger.is_background() {
            if self.orbit.refused.is_some() {
                return;
            }
        } else if self.retry_orbit_access() {
            // A read from before may still be refused. Its answer says nothing any more.
            let generation = self.orbit.profile_fetches.supersede();
            self.start_profile_read(generation, request, cx);
            return;
        }
        if let Some(generation) = self.orbit.profile_fetches.request(request) {
            self.start_profile_read(generation, request, cx);
        }
    }

    fn start_profile_read(
        &mut self,
        generation: u64,
        request: ProfileRequest,
        cx: &mut Context<'_, Self>,
    ) {
        let project_sync = self.begin_profile_fetch(cx);
        let read = crate::orbit_sync::fetch_orbit_profile(
            self.orbit.profile_hub(),
            project_sync,
            request.trigger,
        );
        self.await_profile_fetch(generation, request, read, false, cx);
    }

    /// Shows the sync as running and returns the `project-sync` reader its read goes with.
    fn begin_profile_fetch(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> Option<crate::orbit_sync::ProjectSyncReader> {
        self.orbit.status = crate::orbit_sync::OrbitSyncStatus::Syncing;
        self.refresh_settings_orbit_info(cx);
        self.orbit.project_sync.reader()
    }

    /// Runs `read` on `live::RT` and applies its answer unless a newer read replaced it. A read
    /// that came meanwhile starts after it. With `clears_notice`, its answer ends the notice.
    fn await_profile_fetch(
        &mut self,
        generation: u64,
        request: ProfileRequest,
        read: impl std::future::Future<
            Output = Result<crate::orbit_sync::OrbitFetchResult, conn_desktop::orbit::ProfileError>,
        > + Send
        + 'static,
        clears_notice: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let fleet_generation = self.orbit.fleet_generation;
        cx.spawn(async move |this, cx| {
            let mut outcome = match crate::live::RT.spawn(read).await {
                Ok(res) => res,
                Err(err) => Err(conn_desktop::orbit::ProfileError::Unreachable(
                    err.to_string(),
                )),
            };
            let _ = this.update(cx, |app, cx| {
                let mut fleet_unread = false;
                if let Ok(result) = &mut outcome {
                    if fleet_generation != app.orbit.fleet_generation {
                        result.fleet = None;
                    } else if result.fleet.is_none() {
                        fleet_unread = request.trigger.reads_fleet();
                    } else {
                        // This answer ends an older read that still tries.
                        app.orbit.fleet_generation += 1;
                        if std::mem::take(&mut app.orbit.fleet_away) {
                            app.orbit_tasks.refresh_tasks();
                        }
                    }
                }
                if clears_notice {
                    app.orbit.notice = None;
                }
                app.finish_profile_fetch(generation, request, outcome, cx);
                // Another Hub identity starts its own.
                if fleet_unread && fleet_generation == app.orbit.fleet_generation {
                    // Read once the Hub admits this device, if it has not decided yet.
                    app.orbit.fleet_away |= app.orbit.refused.is_some();
                    app.refresh_orbit_fleet(cx);
                }
            });
        })
        .detach();
    }

    fn finish_profile_fetch(
        &mut self,
        generation: u64,
        request: ProfileRequest,
        outcome: Result<crate::orbit_sync::OrbitFetchResult, conn_desktop::orbit::ProfileError>,
        cx: &mut Context<'_, Self>,
    ) {
        let ProfileFetchDone::Current { next } = self.orbit.profile_fetches.finish(generation)
        else {
            return;
        };
        // Binding and creating a profile may need more access than this device needs otherwise.
        if !matches!(
            request.trigger,
            ProfileTrigger::Bind | ProfileTrigger::Create
        ) && let Some(reason) = outcome.as_ref().err().and_then(device_refusal)
        {
            self.device_refused(reason, false, cx);
        }
        // Without a refused follower this answer is the Hub's decision.
        if outcome.is_ok()
            && self
                .orbit
                .refused
                .is_some_and(|refused| refused.asked_again && !refused.of_follower)
        {
            self.orbit.refused = None;
        }
        // Most notices are about another section, such as a tab opened elsewhere: they say nothing
        // about the theme shown here.
        let appearance = outcome.as_ref().ok().and_then(|result| {
            let settings = result.settings.as_ref()?;
            let sections = settings.sections.as_ref()?;
            let section = sections.get(conn_desktop::orbit::APPEARANCE_SECTION)?;
            Some((Some(settings.profile_id), section.version))
        });
        let snapshot = &self.orbit.snapshot;
        let same_theme = request.trigger == ProfileTrigger::Realtime
            && appearance == Some((snapshot.profile_id, snapshot.appearance_version));
        self.finish_orbit_fetch(outcome, request.allow_theme_adopt && !same_theme, cx);
        if let Some((generation, next)) = next {
            let asks = |refused: Refusal| refused.asked_again && !next.trigger.is_background();
            if self.orbit.refused.is_some_and(|refused| !asks(refused)) {
                let _ = self.orbit.profile_fetches.finish(generation);
            } else {
                self.start_profile_read(generation, next, cx);
            }
        }
    }

    /// Binds this device's Orbit Node to `profile_id` and adopts its synced workspaces & themes.
    pub(super) fn bind_orbit_profile(&mut self, profile_id: i64, cx: &mut Context<'_, Self>) {
        self.retry_orbit_access();
        let generation = self.orbit.profile_fetches.supersede();
        let project_sync = self.begin_profile_fetch(cx);
        let request = ProfileRequest {
            allow_theme_adopt: true,
            trigger: ProfileTrigger::Bind,
        };
        let read = crate::orbit_sync::bind_and_fetch_orbit_profile(
            profile_id,
            project_sync,
            request.trigger,
        );
        self.await_profile_fetch(generation, request, read, false, cx);
    }

    pub(super) fn finish_orbit_fetch(
        &mut self,
        outcome: Result<crate::orbit_sync::OrbitFetchResult, conn_desktop::orbit::ProfileError>,
        allow_theme_adopt: bool,
        cx: &mut Context<'_, Self>,
    ) {
        match outcome {
            Ok(mut result) => {
                // A different Orbit Node is another Hub identity: its snapshot replaces the old
                // one's, which says nothing about it.
                // Confirmed before its read lands: a cold start shows the cached identity of
                // the Hub and account this answer confirmed, and another account's goes.
                let replaced = self.adopt_hub_identity(result.node.id, cx);
                if let Some(who) = result.confirmed.take() {
                    self.adopt_confirmed_account(&who, cx);
                }
                if replaced {
                    self.orbit.fleet_generation += 1;
                    self.orbit.fleet_client = None;
                    if result.fleet.is_none() {
                        self.orbit.forget_fleet();
                        self.refresh_orbit_fleet(cx);
                    }
                    self.refresh_project_sync(cx);
                }
                if let Some(read) = result.project_sync.take() {
                    self.apply_project_sync(read, cx);
                }
                let profile_id = result.node.profile.as_ref().map(|profile| profile.id);
                let profile_was_known = self.orbit.panel_profile_known();
                let settings = result.settings.clone();
                let settings_profile = settings.as_ref().map(|settings| settings.profile_id);
                let effects =
                    self.orbit
                        .apply_fetch(result, self.tokens.appearance, allow_theme_adopt);
                self.orbit_tasks.set_orbit_profile_id(profile_id);
                self.sync_linked_environments(cx);
                // Before the add-ons change: each profile's pages belong to its own registrations.
                let switched = settings_profile.is_some_and(|id| self.show_profile(id, cx));
                if effects.panels_changed || !profile_was_known || switched {
                    self.reload_panel_addons(cx);
                }
                // After the add-ons, which decide what a tab may show here.
                if let Some(settings) = settings {
                    self.adopt_profile_tabs(settings, cx);
                }
                if let Some(reduce) = effects.reduce_transparency {
                    self.apply_reduce_transparency_choice(reduce, false, cx);
                }
                if let Some(theme_id) = effects.theme_id {
                    let _ = self.adopt_synced_theme(&theme_id, effects.follow_system, cx);
                }
                // Auto-connect to the local (or previously active) Orbit Node when launched
                // without an explicit server or demo mode flag.
                if self.connection.is_none()
                    && !crate::live::demo_mode_enabled()
                    && self.orbit.connecting_server_id.is_none()
                {
                    let preferred = self
                        .orbit
                        .sessions
                        .active_server_id
                        .as_deref()
                        .and_then(|sid| self.orbit.fleet.find_by_server_id(sid))
                        .filter(|t| t.is_awake())
                        .or_else(|| self.orbit.fleet.nodes.first())
                        .map(|t| t.server_id.clone())
                        .or_else(|| {
                            self.orbit
                                .sessions
                                .active_server_id
                                .as_ref()
                                .filter(|id| {
                                    !self.orbit.sessions.is_instance(id)
                                        && self.orbit.fleet.find_by_server_id(id).is_none()
                                })
                                .cloned()
                        });
                    if let Some(server_id) = preferred {
                        self.connect_orbit_target(server_id, cx);
                    }
                }
                // A start, a realtime reconnect and a profile change all read the profile here:
                // claims whose task finished meanwhile are restored.
                self.reconcile_panel_routes(None, cx);
            }
            Err(err) => {
                if crate::orbit_sync::authorization_withdrawn(&err) {
                    self.withdraw_project_identity(cx);
                }
                self.orbit.status = crate::orbit_sync::OrbitSyncStatus::Offline(err.to_string());
                // No answer does not say that there is no agent. Only a Mac that never used Orbit
                // has none to wait for.
                self.orbit.fleet_pending &= self.orbit.is_used_here();
                self.advance_draft_machine(cx);
            }
        }
        if let Some(refused) = self.orbit.refused.filter(|refused| !refused.asked_again) {
            // A read from before the refusal is shown, but the refusal still stands.
            self.orbit.status = OrbitSyncStatus::Refused(refused.reason);
        }
        // Another profile, Hub or account hides the brief submissions made under the old one.
        self.push_brief_submissions(cx);
        self.refresh_settings_orbit_info(cx);
        cx.notify();
    }

    pub(super) fn push_orbit_appearance(
        &mut self,
        theme: &conn_theme::ThemeDefinition,
        cx: &mut Context<'_, Self>,
    ) {
        if !crate::orbit_sync::orbit_sync_enabled_by_env()
            || !self.orbit.snapshot.prefs.sync_appearance
        {
            return;
        }
        let Some(profile_id) = self.orbit.active_profile_id() else {
            return;
        };
        let local = self.orbit.build_appearance_document(theme);
        let base = self.orbit.snapshot.appearance_base.clone();
        let version = self.orbit.snapshot.appearance_version;
        cx.spawn(async move |this, cx| {
            let task = crate::live::RT.spawn(crate::orbit_sync::push_appearance_section(
                profile_id, base, local, version,
            ));
            if let Ok(Ok(saved)) = task.await {
                let _ = this.update(cx, |app, cx| {
                    app.orbit.snapshot.profile_version = saved.version;
                    if let Some(meta) = saved
                        .sections
                        .as_ref()
                        .and_then(|s| s.get(conn_desktop::orbit::APPEARANCE_SECTION))
                        .cloned()
                    {
                        app.orbit.snapshot.appearance_version = meta.version;
                        app.orbit.snapshot.appearance_meta = Some(meta);
                    }
                    if let Some(raw) = conn_desktop::orbit::extract_section(
                        &saved,
                        conn_desktop::orbit::APPEARANCE_SECTION,
                    ) {
                        app.orbit.snapshot.appearance_base = Some(raw);
                    }
                    app.orbit.persist_snapshot();
                    app.refresh_settings_orbit_info(cx);
                });
            }
        })
        .detach();
    }

    pub(super) fn push_orbit_desktop_settings(
        &mut self,
        reduce_transparency: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if !crate::orbit_sync::orbit_sync_enabled_by_env()
            || !self.orbit.snapshot.prefs.sync_desktop_settings
        {
            return;
        }
        let Some(profile_id) = self.orbit.active_profile_id() else {
            return;
        };
        let local = self
            .orbit
            .build_desktop_settings_document(reduce_transparency);
        let base = self.orbit.snapshot.desktop_base.clone();
        let version = self.orbit.snapshot.desktop_version;
        cx.spawn(async move |this, cx| {
            let task = crate::live::RT.spawn(crate::orbit_sync::push_desktop_section(
                profile_id, base, local, version,
            ));
            if let Ok(Ok(saved)) = task.await {
                let _ = this.update(cx, |app, cx| {
                    app.orbit.snapshot.profile_version = saved.version;
                    if let Some(meta) = saved
                        .sections
                        .as_ref()
                        .and_then(|s| s.get(conn_desktop::orbit::DESKTOP_DEVICE_SECTION))
                        .cloned()
                    {
                        app.orbit.snapshot.desktop_version = meta.version;
                        app.orbit.snapshot.desktop_meta = Some(meta);
                    }
                    if let Some(raw) = conn_desktop::orbit::extract_section(
                        &saved,
                        conn_desktop::orbit::DESKTOP_DEVICE_SECTION,
                    ) {
                        app.orbit.snapshot.desktop_base = Some(raw);
                    }
                    app.orbit.persist_snapshot();
                    app.refresh_settings_orbit_info(cx);
                });
            }
        })
        .detach();
    }

    /// Wakes a stopped Orbit Instance via `POST /api/v1/instances/{id}/wake` and refreshes the
    /// Orbit fleet once accepted.
    pub(super) fn wake_orbit_instance(
        &mut self,
        instance_id: i64,
        server_id: String,
        cx: &mut Context<'_, Self>,
    ) {
        self.orbit.waking_instance_id = Some(instance_id);
        self.orbit.notice = Some(format!("Waking Orbit instance #{instance_id}…"));
        self.refresh_settings_orbit_info(cx);
        cx.notify();

        cx.spawn(async move |this, cx| {
            let task = crate::live::RT.spawn(crate::orbit_sync::wake_orbit_instance(instance_id));
            let outcome = match task.await {
                Ok(res) => res,
                Err(err) => Err(conn_desktop::orbit::ProfileError::Unreachable(
                    err.to_string(),
                )),
            };
            let _ = this.update(cx, |app, cx| {
                app.orbit.waking_instance_id = None;
                match outcome {
                    Ok(_) => {
                        app.orbit.notice = Some(format!(
                            "Orbit instance #{instance_id} is awake. Refreshing fleet…"
                        ));
                        app.sync_orbit_profile(false, ProfileTrigger::InstanceWoken, cx);
                        // Also kick a pairing attempt if the instance is already registered.
                        let _ = server_id;
                    }
                    Err(err) => {
                        app.orbit.notice =
                            Some(format!("Failed to wake instance #{instance_id}: {err}"));
                    }
                }
                app.refresh_settings_orbit_info(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Creates a new Orbit profile (`POST /profiles`), binds this Node to it, and syncs.
    pub(super) fn create_orbit_profile(&mut self, name: String, cx: &mut Context<'_, Self>) {
        self.retry_orbit_access();
        self.orbit.notice = Some(format!("Creating Orbit profile \"{name}\"…"));
        let generation = self.orbit.profile_fetches.supersede();
        let project_sync = self.begin_profile_fetch(cx);
        let request = ProfileRequest {
            allow_theme_adopt: false,
            trigger: ProfileTrigger::Create,
        };
        let read =
            crate::orbit_sync::create_and_bind_orbit_profile(name, project_sync, request.trigger);
        self.await_profile_fetch(generation, request, read, true, cx);
    }

    /// Replaces the bound Orbit profile's appearance and desktop settings with this Mac's values.
    pub(super) fn force_push_orbit_profile(&mut self, cx: &mut Context<'_, Self>) {
        let Some(profile_id) = self.orbit.active_profile_id() else {
            return;
        };
        let app_doc = if self.orbit.snapshot.prefs.sync_appearance {
            self.resolve_theme(&self.theme_id)
                .map(|(def, _)| self.orbit.build_appearance_document(&def))
        } else {
            None
        };
        let desk_doc = if self.orbit.snapshot.prefs.sync_desktop_settings {
            Some(
                self.orbit
                    .build_desktop_settings_document(self.reduce_transparency),
            )
        } else {
            None
        };
        self.orbit.notice = Some("Sending this device's settings to Orbit profile…".to_owned());
        self.refresh_settings_orbit_info(cx);
        cx.spawn(async move |this, cx| {
            let task = crate::live::RT.spawn(crate::orbit_sync::force_push_profile_sections(
                profile_id, app_doc, desk_doc,
            ));
            let outcome = task.await;
            let _ = this.update(cx, |app, cx| {
                match outcome {
                    Ok(Ok(saved)) => {
                        app.orbit.snapshot.profile_version = saved.version;
                        if let Some(meta) = saved
                            .sections
                            .as_ref()
                            .and_then(|s| s.get(conn_desktop::orbit::APPEARANCE_SECTION))
                            .cloned()
                        {
                            app.orbit.snapshot.appearance_version = meta.version;
                            app.orbit.snapshot.appearance_meta = Some(meta);
                        }
                        if let Some(meta) = saved
                            .sections
                            .as_ref()
                            .and_then(|s| s.get(conn_desktop::orbit::DESKTOP_DEVICE_SECTION))
                            .cloned()
                        {
                            app.orbit.snapshot.desktop_version = meta.version;
                            app.orbit.snapshot.desktop_meta = Some(meta);
                        }
                        app.orbit.persist_snapshot();
                        app.orbit.notice =
                            Some("Updated Orbit profile from this device.".to_owned());
                    }
                    Ok(Err(err)) => {
                        app.orbit.notice = Some(format!("Push failed: {err}"));
                    }
                    Err(err) => {
                        app.orbit.notice = Some(format!("Push failed: {err}"));
                    }
                }
                app.refresh_settings_orbit_info(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Saves a local backup of current settings, then pulls the Orbit profile onto this device.
    pub(super) fn force_pull_orbit_profile(&mut self, cx: &mut Context<'_, Self>) {
        let current_theme = self.resolve_theme(&self.theme_id).map(|(def, _)| def);
        self.orbit
            .backup_local_sections(current_theme.as_ref(), self.reduce_transparency);
        self.orbit.notice = Some("Pulled Orbit profile (previous settings backed up).".to_owned());
        self.sync_orbit_profile(true, ProfileTrigger::Pull, cx);
    }

    /// Restores the local backup saved before the last "Use the profile" pull and pushes it.
    pub(super) fn restore_orbit_backup(&mut self, cx: &mut Context<'_, Self>) {
        let Some((effects, app_doc, desk_doc)) =
            self.orbit.take_backup_restore(self.tokens.appearance)
        else {
            return;
        };
        if let Some(reduce) = effects.reduce_transparency {
            self.apply_reduce_transparency_choice(reduce, false, cx);
        }
        if let Some(theme_id) = effects.theme_id {
            let _ = self.adopt_synced_theme(&theme_id, effects.follow_system, cx);
        }
        self.orbit.notice = Some("Previous settings restored.".to_owned());
        self.refresh_settings_orbit_info(cx);
        if let Some(profile_id) = self.orbit.active_profile_id() {
            cx.spawn(async move |this, cx| {
                let _ = crate::live::RT
                    .spawn(crate::orbit_sync::force_push_profile_sections(
                        profile_id, app_doc, desk_doc,
                    ))
                    .await;
                let _ = this.update(cx, |app, cx| {
                    app.sync_orbit_profile(false, ProfileTrigger::Restore, cx);
                });
            })
            .detach();
        }
        cx.notify();
    }

    pub(super) fn refresh_settings_orbit_info(&self, cx: &mut Context<'_, Self>) {
        if let Some(modal) = &self.settings_modal {
            let connection = crate::settings::SettingsConnectionInfo {
                server_label: self.server_label.clone(),
                server_url: self.server_url.clone(),
                status: self.status.clone(),
            };
            let live_connection = self.connection.clone();
            let projects = self.scheduled_task_projects();
            let mut info = self.orbit.settings_info(self.server_url.as_deref());
            info.linked_environments = self.linked_settings_rows();
            info.linked_instance_ids = self.linked_instance_ids();
            let custom = self.orbit.custom_themes.clone();
            modal.update(cx, |m, cx| {
                m.set_orbit_state(connection, live_connection, projects, info, &custom, cx);
            });
        }
    }
}

/// Test seam: one scripted Hub `project-sync` read through the real [`conn_desktop::orbit::CachedProjectSync`]
/// reader and the app's apply path.
#[cfg(test)]
pub(crate) mod project_sync_tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex, PoisonError};

    use conn_desktop::orbit::{HubError, HubRequest, HubResponse, HubTransport};

    /// A Hub that answers each read with the next scripted response, and each Project icon
    /// write with the next scripted write answer, recording the writes it was sent.
    #[derive(Default)]
    pub(crate) struct ScriptedHub {
        responses: Mutex<VecDeque<Result<HubResponse, HubError>>>,
        write_responses: Mutex<VecDeque<HubResponse>>,
        writes: Mutex<Vec<(String, serde_json::Value)>>,
    }

    impl ScriptedHub {
        pub(crate) fn push_json(&self, body: &serde_json::Value) {
            self.push(Ok(HubResponse {
                status: 200,
                body: body.to_string(),
            }));
        }

        pub(crate) fn push(&self, response: Result<HubResponse, HubError>) {
            self.responses
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_back(response);
        }

        /// Answers the next icon write with `status` and `body`.
        pub(crate) fn push_write(&self, status: u16, body: &serde_json::Value) {
            self.write_responses
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push_back(HubResponse {
                    status,
                    body: body.to_string(),
                });
        }

        /// The icon writes sent so far, as `(path, body)`.
        pub(crate) fn writes(&self) -> Vec<(String, serde_json::Value)> {
            self.writes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    impl HubTransport for ScriptedHub {
        fn send(
            &self,
            request: HubRequest,
        ) -> conn_desktop::orbit::hub::BoxFuture<'_, Result<HubResponse, HubError>> {
            if request.method == conn_desktop::orbit::hub::HubMethod::Patch {
                assert!(request.root, "a Project write goes to the Hub root");
                assert!(request.path.starts_with("/projects/"), "{}", request.path);
                let body = request
                    .body
                    .as_deref()
                    .and_then(|body| serde_json::from_str(body).ok())
                    .unwrap_or(serde_json::Value::Null);
                self.writes
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((request.path, body));
                let next = self
                    .write_responses
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pop_front()
                    .ok_or_else(|| HubError::Network("no write script".to_owned()));
                return Box::pin(async move { next });
            }
            assert_eq!(
                request.path, "/project-sync",
                "one bulk read, never per thread"
            );
            let next = self
                .responses
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .unwrap_or_else(|| Err(HubError::Network("no script".to_owned())));
            Box::pin(async move { next })
        }
    }

    impl super::ConnMacApp {
        /// Reads through `hub` from now on, as a fresh Hub identity.
        pub(crate) fn install_project_sync_for_test(&mut self, hub: Arc<ScriptedHub>) {
            self.orbit.project_sync.install(hub);
        }

        /// Reads through `hub` with `cache` from now on, as a cold start with that cache would.
        pub(crate) fn install_project_sync_with_cache_for_test(
            &mut self,
            hub: Arc<ScriptedHub>,
            cache: conn_desktop::orbit::ProjectIdentityCache,
        ) {
            self.orbit.project_sync.install_with_cache(hub, cache);
        }

        /// Runs one `project-sync` read to completion and applies it, as a refresh does.
        pub(crate) fn run_project_sync_for_test(&mut self, cx: &mut gpui_kit::Context<'_, Self>) {
            let Some(reader) = self.orbit.project_sync.reader() else {
                panic!("no project-sync reader installed");
            };
            let read = futures::executor::block_on(reader.read());
            self.apply_project_sync(read, cx);
        }

        /// A profile fetch from `hub` confirmed node `account`, as `finish_orbit_fetch` adopts it.
        pub(crate) fn confirm_account_for_test(
            &mut self,
            hub: &str,
            account: &str,
            cx: &mut gpui_kit::Context<'_, Self>,
        ) {
            let node = conn_desktop::orbit::OrbitNode {
                id: 0,
                name: account.to_owned(),
                wireguard_ip: String::new(),
                profile: None,
                profile_channel: None,
            };
            let who = crate::orbit_sync::ConfirmedHubAccount::of(hub, &node).expect("confirmed");
            self.adopt_confirmed_account(&who, cx);
        }

        /// The profile fetch was refused (`401`/`403`), as `finish_orbit_fetch` handles it.
        pub(crate) fn refuse_profile_fetch_for_test(
            &mut self,
            cx: &mut gpui_kit::Context<'_, Self>,
        ) {
            self.finish_orbit_fetch(
                Err(conn_desktop::orbit::ProfileError::Hub {
                    code: "unauthorized".to_owned(),
                    message: "refused".to_owned(),
                    status: 401,
                }),
                false,
                cx,
            );
        }

        /// The profile fetch reported Orbit Node `node_id` with `read` attached.
        pub(crate) fn finish_identity_for_test(
            &mut self,
            node_id: i64,
            cx: &mut gpui_kit::Context<'_, Self>,
        ) {
            self.adopt_hub_identity(node_id, cx);
        }

        /// What the last applied `project-sync` read changed.
        pub(crate) fn project_sync_changes_for_test(
            &self,
        ) -> Option<conn_desktop::orbit::projects::ProjectSyncChanges> {
            self.orbit.project_sync.last_changes().cloned()
        }
    }
}
