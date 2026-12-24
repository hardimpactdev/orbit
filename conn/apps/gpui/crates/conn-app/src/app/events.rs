//! Server events: the shell and thread streams, server config, and the chat view they feed.

use conn_client::{ClientEvent, ConnectionStatus};
use conn_state::thread_details::{ThreadFolder, thread_root};
use gpui_kit::{Context, Window};

use super::{ConnApp, PanelOrigin, PanelReply, thread_stream_item_kind};

/// The shortest gap between two batches of primary connection events on the main thread. An event
/// that arrives after a quiet spell applies at once; a streaming flood waits out the rest of the
/// gap, so all of it drains into one batch that syncs and redraws once (~60 Hz).
#[cfg(not(test))]
const PRIMARY_BATCH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(16);
/// Tests apply every batch at once: their executor's timers wait on a clock only a test moves,
/// while the gap is measured on the wall clock, so a wait could hold a batch for good.
#[cfg(test)]
const PRIMARY_BATCH_INTERVAL: std::time::Duration = std::time::Duration::ZERO;

impl ConnApp {
    /// The child thread of each subagent card of `thread` (open as `selected`), from the shell,
    /// with the catalog of the environment it runs on. A local child lives on the parent's
    /// environment; a remote child on its own.
    pub(crate) fn subagent_children(
        &self,
        thread: &conn_state::ThreadState,
        selected: Option<&str>,
    ) -> std::collections::HashMap<String, crate::chat::SubagentChild> {
        let parent_environment = selected.and_then(|id| self.linked_environment_of_thread(id));
        let primary = self.primary_environment_id();
        crate::chat::subagent_children(thread, |child, remote_environment| {
            let wanted = match remote_environment {
                Some(environment) => (environment != primary).then_some(environment),
                None => parent_environment,
            };
            if self.linked_environment_of_thread(child) != wanted {
                return None;
            }
            let shell = self.shell.find_thread(child)?;
            Some((shell, self.environment_catalog(wanted)))
        })
    }

    pub(super) fn sidebar_agents(&self) -> crate::sidebar::thread_list::SidebarAgents<'_> {
        crate::sidebar::thread_list::SidebarAgents::from_subagents(
            &self.shell,
            |id| self.thread_subagents(id),
            self.offline_environments(),
        )
    }

    /// The shell can change a badge without changing the transcript (a request, a goal, or
    /// the connection grace expiring). Build the sidebar index only for chats with agents.
    pub(crate) fn agent_badges(
        &self,
        parent: &str,
    ) -> std::collections::HashMap<String, crate::sidebar::row_status::RowStatus> {
        use conn_state::{TimelineEntry, thread_details::ThreadAgentState};
        let Some(thread) = self.thread(parent) else {
            return Default::default();
        };
        let mut seen = std::collections::HashSet::new();
        let mut agents = None;
        let mut badges = std::collections::HashMap::new();
        for entry in thread.entries.iter().rev() {
            let TimelineEntry::Subagent {
                id,
                child_thread_id,
                remote_child,
                status,
                ..
            } = entry
            else {
                continue;
            };
            let (child, environment) = match remote_child {
                Some(remote) => (
                    remote.thread_id.as_str(),
                    Some(remote.environment_id.as_str()),
                ),
                None => (
                    child_thread_id.as_deref().unwrap_or_default(),
                    self.linked_environment_of_thread(parent),
                ),
            };
            // A follow-up reuses the thread. Earlier cards keep their own outcome.
            if !child.is_empty() && !seen.insert((environment, child)) {
                continue;
            }
            if let Some(badge) = agents
                .get_or_insert_with(|| self.sidebar_agents())
                .agent_status(
                    &self.shell,
                    parent,
                    child,
                    environment,
                    ThreadAgentState::from_item(*status),
                )
            {
                badges.insert(id.clone(), badge);
            }
        }
        badges
    }

    /// Pushes the selected thread's timeline (or active draft state) into the chat view and right panel.
    pub(super) fn sync_chat(&mut self, cx: &mut Context<'_, Self>) {
        self.prepare_history(cx);
        if self.sync_panel_owner() {
            self.save_thread_panels(cx);
            self.sync_screen_candidates(cx);
        }
        self.schedule_session_state_save(cx);
        self.sync_preview_host(cx);
        self.sync_chat_environment(cx);
        self.sync_thread_directory(cx);
        let child_approvals = self.sync_child_approvals(cx);
        self.sync_files_subscription();
        let selected = self.layout.selected_thread_id.as_deref();
        let shell_thread = selected.and_then(|id| self.shell.find_thread(id));
        let draft_view = self.draft.as_ref().map(|draft| crate::chat::DraftViewInfo {
            draft_id: draft.draft_id.clone(),
            launching: draft.launching,
            has_optimistic_timeline: draft.launching_timeline.is_some(),
        });
        let title = if let Some(draft) = &self.draft {
            let optimistic_title = draft.launching_timeline.as_ref().and_then(|tl| {
                tl.entries.iter().find_map(|entry| match entry {
                    conn_state::TimelineEntry::User { text, .. } => {
                        let line = text.lines().find(|l| !l.trim().is_empty())?.trim();
                        Some(match line.char_indices().nth(60) {
                            Some((cut, _)) => format!("{}…", &line[..cut]),
                            None => line.to_owned(),
                        })
                    }
                    _ => None,
                })
            });
            Some(optimistic_title.unwrap_or_else(|| "New thread".to_owned()))
        } else {
            shell_thread.map(|t| t.title.clone())
        };
        let linked_environment = self.context_environment();
        let open_thread = self.open_thread_projection();
        let goal = self.goal_input(open_thread.as_ref(), linked_environment.as_deref());
        let owner_shell = linked_environment
            .as_deref()
            .and_then(|env| self.linked.shell_for_cache(env))
            .unwrap_or(&self.shell);
        let perf_open = if self.perf_open_pending_chat {
            self.perf_open_pending_chat = false;
            self.perf_open.clone()
        } else {
            None
        };
        // The thread's folder binding decides the root Files, chat links and the terminal read.
        // A bound thread reads only its folder and an invalid binding (`Some("")`, a non-string
        // or a folder beside a worktree) reads none. Only an unbound thread, or a draft, takes
        // the worktree -> project -> draft -> scratch chain.
        let legacy_root = || {
            shell_thread
                .and_then(|t| {
                    t.worktree_path.clone().or_else(|| {
                        owner_shell
                            .project_for_thread(&t.id, &t.project_id)
                            .map(|p| p.workspace_root.clone())
                    })
                })
                .or_else(|| {
                    self.draft
                        .as_ref()
                        .and_then(|d| owner_shell.project(&d.project_id))
                        .map(|p| p.workspace_root.clone())
                })
                .or_else(|| self.scratch_root_of_shown(linked_environment.as_deref()))
        };
        let (thread_folder, root) = match selected {
            Some(id) => thread_root(&self.shell, self.thread(id), id, legacy_root),
            None => (ThreadFolder::Unbound, legacy_root()),
        };
        let perf_source = selected
            .filter(|_| conn_client::perf::enabled())
            .and_then(|id| self.thread_source(id));
        let outline = selected.and_then(|id| self.cached_outline(id));
        let timeline = selected.and_then(|id| self.thread(id));
        let draft_launching = self
            .draft
            .as_ref()
            .and_then(|draft| draft.launching_timeline.as_ref());
        let fallback = selected.map(conn_state::ThreadState::new);
        let thread = timeline.or(draft_launching).or(fallback.as_ref());
        let subagent_children = thread
            .map(|thread| self.subagent_children(thread, selected))
            .unwrap_or_default();
        let project_id = shell_thread
            .map(|t| t.project_id.clone())
            .or_else(|| self.draft.as_ref().map(|d| d.project_id.clone()))
            .filter(|id| !id.is_empty());
        let thread_id = selected.map(str::to_owned);
        let open_tabs = self.right_panel_tabs.clone();
        let surface = self.right_panel_surface();
        let surface_visible = self.right_panel_surface_visible();
        let panel_root = root.clone();
        let environment_id = self.environment_id();
        let panel_owner = self.thread_panels.owner().cloned();
        // The shown thread's project repository binds it to a pull request's repository for
        // definitions in the pull request Diff.
        let owner_repository = shell_thread
            .and_then(|t| owner_shell.project_for_thread(&t.id, &t.project_id))
            .and_then(|project| project.repository_identity.clone().flatten());
        #[cfg(feature = "panel-api")]
        let requests_scope = panel_owner.as_ref().and_then(|owner| {
            let primary = linked_environment.is_none();
            if primary && !self.primary_confirmed {
                return None;
            }
            conn_api_client::store::ApiProjectScope::new(
                &owner.environment,
                project_id.as_deref()?,
                primary,
            )
        });
        #[cfg(feature = "panel-mcp")]
        let mcp_editor_scope = {
            let owner_env = linked_environment.as_deref().or_else(|| {
                self.primary_confirmed
                    .then(|| panel_owner.as_ref().map(|owner| owner.environment.as_str()))
                    .flatten()
            });
            Self::mcp_scope(owner_env, project_id.as_deref(), |pid| {
                self.is_scratch_project_in_environment(
                    linked_environment.as_deref(),
                    pid,
                    panel_root.as_deref(),
                )
            })
        };
        let terminal_thread = thread_id
            .clone()
            .or_else(|| self.draft.as_ref().map(|draft| draft.draft_id.clone()));
        // The terminal follows the same binding: a bound thread's shell starts only in its
        // folder and an invalid binding starts none.
        let terminal_target =
            self.terminal_target(terminal_thread.as_deref(), thread_folder, root.clone());
        let terminal_connection = self.context_connection();
        // Files reads a linked thread's files on its own machine, like its terminal, and never
        // falls back to this Mac's server. Other threads read over the primary connection. With
        // no connection yet it reads nothing and says it is connecting. It reaches Files with the
        // folder, in one step, so neither server is ever asked for the other's path.
        let files_connection = match &linked_environment {
            Some(_) => terminal_connection.clone(),
            None => self.connection.clone(),
        };
        let (history_key, history_hostname) = self.browser_history_context(project_id.as_deref());
        self.right_panel.update(cx, |panel, cx| {
            panel.set_terminal_target(terminal_target, terminal_connection, cx);
            panel.set_environment(environment_id, cx);
            panel.set_browser_history_context(history_key, history_hostname, cx);
            panel.set_owner(panel_owner, cx);
            panel.set_owner_repository(owner_repository, cx);
            panel.set_tabs(open_tabs);
            panel.set_linked_environment(linked_environment, cx);
            panel.set_thread_folder(
                thread_folder.is_bound(),
                matches!(thread_folder, ThreadFolder::InvalidBinding),
                cx,
            );
            #[cfg(feature = "panel-mcp")]
            let newly_bound_general = panel.set_mcp_editor_scope(mcp_editor_scope);
            #[cfg(feature = "panel-api")]
            panel.set_api_scope(requests_scope, cx);
            panel.set_context(
                project_id.clone(),
                panel_root,
                files_connection,
                thread_id,
                shell_thread,
                cx,
            );
            panel.show_surface(&surface, surface_visible, cx);
            #[cfg(feature = "panel-mcp")]
            if newly_bound_general {
                panel.refresh_shown_mcp_servers(cx);
            }
        });
        let (
            model_instance,
            model,
            model_options,
            branch,
            worktree_active,
            runtime_mode,
            interaction_mode,
        ) = if let Some(draft) = &self.draft {
            (
                draft.model_instance_id.clone(),
                draft.model_slug.clone(),
                draft.model_options.clone(),
                draft.branch.clone(),
                draft.use_worktree || draft.worktree_path.is_some(),
                draft.runtime_mode.clone(),
                draft.interaction_mode.clone(),
            )
        } else {
            let model =
                shell_thread.and_then(|t| t.model_selection.model.as_str().map(str::to_owned));
            let model_instance = shell_thread.map(|t| t.provider_instance_id.clone());
            let model_options = shell_thread
                .map(|t| conn_contract::to_json(&t.model_selection))
                // `options` is `[{ id, value }]` on the wire; reading it as an object found nothing
                // and the picker showed the catalog default effort (Nick, #333).
                .and_then(|v| {
                    v.get("options")
                        .and_then(conn_state::providers::model_options_from_json)
                });
            let branch = shell_thread.and_then(|t| t.branch.clone());
            let worktree_active = shell_thread.is_some_and(|t| t.worktree_path.is_some());
            let runtime_mode = shell_thread
                .map(|t| conn_contract::to_json(&t.runtime_mode))
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "full-access".to_owned());
            let interaction_mode = shell_thread
                .map(|t| conn_contract::to_json(&t.interaction_mode))
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "default".to_owned());
            (
                model_instance,
                model,
                model_options,
                branch,
                worktree_active,
                runtime_mode,
                interaction_mode,
            )
        };
        let linked_pull_requests: Vec<crate::chat::LinkedPullRequest> = shell_thread
            .and_then(|t| t.pull_requests.as_deref())
            .map(|links| {
                crate::pr_link::visible_thread_pull_requests(links)
                    .iter()
                    .map(|link| {
                        crate::chat::LinkedPullRequest::new(
                            &link.host,
                            &link.repository,
                            link.number,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let branch_context = self.branch_context(shell_thread, &branch);
        let has_projects = self.shell.projects.iter().any(|p| p.archived_at.is_none());
        let connected = self.context_connection().is_some();
        let machines = self.draft_machine_picker();
        let machine_default = self.draft_machine().is_some() && model.is_none();
        self.chat.update(cx, |chat, cx| {
            if let Some((perf_thread, opened_at)) = perf_open {
                chat.set_perf_open(perf_thread, opened_at);
            }
            if let Some(source) = perf_source {
                chat.set_perf_source(source);
            }
            chat.set_shell_availability(has_projects, connected, cx);
            chat.set_draft(draft_view, cx);
            chat.set_machine_picker(machines, machine_default, cx);
            chat.set_project_id(project_id.clone(), cx);
            chat.set_workspace_root(root, cx);
            chat.set_open_thread(open_thread.map(|open| (open.state, open.stale)), cx);
            chat.set_thread(
                thread,
                title,
                |sender| self.agent_sender_view(sender, selected),
                cx,
            );
            chat.set_linked_pull_requests(linked_pull_requests, cx);
            chat.set_goal(goal, cx);
            chat.set_outline(outline, cx);
            chat.set_child_approvals(child_approvals, cx);
            chat.set_subagent_children(subagent_children, cx);
            chat.set_branch_context(branch_context, cx);
            chat.set_thread_context(branch, worktree_active, runtime_mode, interaction_mode, cx);
            if let Some(model) = model {
                chat.set_model_selection(model_instance, model, model_options, cx);
            }
        });
        self.restore_history(cx);
        self.sync_pending_sends(cx);
        self.sync_annotations_state(project_id.as_deref(), cx);
        self.settle_question_reconciles(cx);
    }

    /// Moves connection events onto the GPUI thread, coalescing rapid bursts to ~60 Hz so
    /// token-by-token streaming does not trigger back-to-back layout passes while keeping the
    /// first event of an idle burst instant.
    pub(super) fn pump_events(
        generation: u64,
        orbit_server_id: Option<String>,
        mut events: tokio::sync::mpsc::Receiver<ClientEvent>,
        cx: &mut Context<'_, Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let mut last_apply: Option<std::time::Instant> = None;
            while let Some(first) = events.recv().await {
                if let Some(wait) = last_apply
                    .map(|at| PRIMARY_BATCH_INTERVAL.saturating_sub(at.elapsed()))
                    .filter(|wait| !wait.is_zero())
                {
                    cx.background_executor().timer(wait).await;
                }
                let mut batch = vec![first];
                while let Ok(more) = events.try_recv() {
                    batch.push(more);
                }
                let keep_going = this
                    .update(cx, |app, cx| {
                        if app.connection_gen != generation {
                            return false;
                        }
                        app.apply_batch(batch, orbit_server_id.as_deref(), cx);
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
                last_apply = Some(std::time::Instant::now());
            }
        })
        .detach();
    }

    /// Snapshot of the selected thread's fields that [`ConnApp`] itself renders in window chrome
    /// (sidebar badges, header status). When these are unchanged by a batch of selected-thread
    /// streaming events, only the `ChatView` entity needs to redraw — not the whole shell.
    fn selected_chrome_fingerprint(&self) -> Option<(bool, bool, bool, usize, usize)> {
        let selected = self.layout.selected_thread_id.as_deref()?;
        let thread = self.thread(selected)?;
        Some((
            thread.working,
            thread.synchronized,
            thread.deleted,
            thread.pending_requests.len(),
            thread.subagents.len(),
        ))
    }

    /// Applies one batch of the primary connection's events. A run of shell items is applied
    /// item by item but settled once ([`Self::settle_shell`]), before the next event of another
    /// kind and at the end, so a burst re-merges the linked shells and brings the kept threads in
    /// line once, not once per item.
    pub(super) fn apply_batch(
        &mut self,
        batch: Vec<ClientEvent>,
        orbit_server_id: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        let shows = batch.iter().any(|event| self.event_shows(event));
        let selected_id = self.layout.selected_thread_id.as_deref();
        let selected_unlisted = selected_id.is_some_and(|id| self.shell.find_thread(id).is_none());
        let mut needs_chrome_notify = self.thread_details.open
            || selected_unlisted
            || batch.iter().any(|event| match event {
                ClientEvent::Thread { thread_id, .. } => selected_id != Some(thread_id.as_str()),
                _ => true,
            });
        let chrome_before = (!needs_chrome_notify).then(|| self.selected_chrome_fingerprint());
        let mut status_changed = false;
        let mut shell_changed = false;
        for event in batch {
            match event {
                ClientEvent::Shell(item) => {
                    shell_changed = true;
                    self.apply_shell_item(item);
                }
                event => {
                    status_changed |=
                        matches!(event, ClientEvent::Status(_) | ClientEvent::BearerIssued(_));
                    self.settle_shell(cx);
                    self.apply_event(event, orbit_server_id, cx);
                }
            }
        }
        self.settle_shell(cx);
        if shell_changed {
            self.schedule_kept(cx);
        }
        if status_changed {
            self.refresh_settings_orbit_info(cx);
        }
        if let Some(before) = chrome_before
            && self.selected_chrome_fingerprint() != before
        {
            needs_chrome_notify = true;
        }
        self.finish_event_batch_with_chrome(shows, needs_chrome_notify, cx);
    }

    #[cfg(test)]
    pub(super) fn finish_event_batch(&mut self, shows: bool, cx: &mut Context<'_, Self>) {
        self.finish_event_batch_with_chrome(shows, true, cx);
    }

    fn finish_event_batch_with_chrome(
        &mut self,
        shows: bool,
        needs_chrome_notify: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let subagents_changed = std::mem::take(&mut self.threads.subagents_changed);
        let probe_settled = std::mem::take(&mut self.threads.probe_settled);
        if subagents_changed || probe_settled {
            self.sync_open_threads(cx);
        }
        if subagents_changed {
            self.schedule_work_demand(cx);
        }
        if shows {
            self.sync_chat(cx);
            if needs_chrome_notify || subagents_changed {
                cx.notify();
            }
        } else if subagents_changed && self.layout.sidebar_open {
            cx.notify();
        }
    }

    /// Applies one primary shell item to the merged shell. [`Self::settle_shell`] catches up.
    pub(super) fn apply_shell_item(&mut self, item: conn_state::ShellStreamItem) {
        if matches!(item, conn_state::ShellStreamItem::Snapshot(_))
            && let Some(env) = self.server_url.clone()
        {
            self.clear_checked_agent_parents_for(&env);
        }
        self.reconcile_opened_thread(None, &item);
        self.note_primary_shell_item(&item);
        self.trace_primary_shell_item();
        let touches_projects_or_colliding_thread = match &item {
            conn_state::ShellStreamItem::Snapshot(_)
            | conn_state::ShellStreamItem::ProjectUpdated(_)
            | conn_state::ShellStreamItem::ProjectRemoved(_) => true,
            conn_state::ShellStreamItem::ThreadUpdated(updated) => {
                self.linked.is_linked_thread(&updated.thread.id)
            }
            _ => false,
        };
        let stripped = touches_projects_or_colliding_thread && !self.linked.is_empty();
        if stripped {
            self.linked.strip_from_shell(&mut self.shell);
        }
        let mut change = self.shell.apply(item);
        if stripped {
            change.projects_changed = true;
        }
        match &mut self.pending_shell {
            Some(pending) => {
                pending.projects_changed |= change.projects_changed;
                pending.snapshot_required |= change.snapshot_required;
                pending.threads_changed.extend(change.threads_changed);
            }
            None => self.pending_shell = Some(change),
        }
    }

    /// Catches up with the primary shell items applied since the last call: merges the linked
    /// shells again only when the items need it, then does once what every item used to do.
    pub(super) fn settle_shell(&mut self, cx: &mut Context<'_, Self>) {
        let Some(change) = self.pending_shell.take() else {
            return;
        };
        self.merge_after_primary_change(&change);
        // A parent settled or came back, or a thread arrived: the machines work needs may move.
        self.schedule_work_demand(cx);
        if self.shell.synchronized && std::mem::take(&mut self.perf_shell_pending) {
            conn_client::perf::shell_current();
        }
        if self.shell.synchronized {
            self.note_guest_shell_synced();
            self.release_background_linked(cx);
        }
        self.save_primary_shell(false);
        if self.shell.synchronized
            && self.layout.selected_thread_id.as_deref().is_some_and(|id| {
                !self.opened_before_shell(id) && self.shell.find_thread(id).is_none()
            })
        {
            self.layout.selected_thread_id = None;
        }
        self.release_settled_drop();
        if change.snapshot_required || !change.threads_changed.is_empty() {
            self.drive_older_pages(cx);
        }
        if !change.threads_changed.is_empty() {
            self.resubscribe_ended_threads();
        }
        if change.snapshot_required
            && let Some(connection) = &self.connection
        {
            connection.subscribe_shell_with_idle_subagents();
        }
        if let Some(pending_id) = self.pending_open_thread.clone()
            && self.can_open_pending_thread(&pending_id)
        {
            self.pending_open_thread = None;
            self.select_thread(pending_id, cx);
        } else {
            self.select_initial_thread();
        }
        self.schedule_recovered_panel_retry(cx);
    }

    pub(super) fn select_initial_thread(&mut self) {
        if !self.shell.synchronized {
            return;
        }
        // Once the server's shell is synchronized, any pending launch-time restore is resolved
        // once (never overriding an explicit thread or draft the user already opened before sync).
        let saved_thread_id = self.pending_restore_thread_id.take();
        if self.layout.selected_thread_id.is_none() && self.draft.is_none() {
            let restored = saved_thread_id
                .as_deref()
                .and_then(|id| self.shell.find_thread(id));
            let initial = restored
                .or_else(|| self.shell.top_level_active_threads().next())
                .or_else(|| self.shell.threads.iter().find(|t| self.shell.is_listed(t)))
                .map(|thread| (thread.project_id.clone(), thread.id.clone()));
            if let Some((project_id, thread_id)) = initial {
                self.layout.selected_project_id = Some(project_id);
                self.open_thread(thread_id);
            }
        }
    }

    /// Only the open chat and its child approvals need a full chat sync; background subagent
    /// changes trigger sidebar redraws and stream reconciliation through `subagents_changed`
    /// once reduced in [`Self::apply_thread_item`].
    pub(super) fn event_shows(&self, event: &ClientEvent) -> bool {
        match event {
            ClientEvent::Thread { thread_id, .. } => self.thread_on_screen(thread_id),
            _ => true,
        }
    }

    /// Whether `thread_id`'s timeline feeds the window: it is selected, or a child whose approval
    /// its parent shows.
    pub(super) fn thread_on_screen(&self, thread_id: &str) -> bool {
        self.layout.selected_thread_id.as_deref() == Some(thread_id)
            || self.child_approvals.holds(thread_id)
    }

    pub(super) fn apply_event(
        &mut self,
        event: ClientEvent,
        orbit_server_id: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        match event {
            ClientEvent::Status(status) => {
                if let ConnectionStatus::Failed(ref msg) = status
                    && let Some(sid) = orbit_server_id
                    && super::connection::is_auth_failure(self.connection.as_ref(), msg)
                {
                    self.orbit.sessions.remove_bearer(sid);
                    self.orbit.persist_sessions();
                    if self.orbit.primary_can_repair_auth
                        && self.orbit.active_server_id.as_deref() == Some(sid)
                        && self.can_repair_orbit_target(sid)
                    {
                        self.orbit.primary_can_repair_auth = false;
                        let title = self
                            .orbit
                            .fleet
                            .find_by_server_id(sid)
                            .map(conn_desktop::orbit::OrbitServerTarget::display_title)
                            .or_else(|| self.server_label.clone())
                            .unwrap_or_else(|| sid.to_owned());
                        self.fetch_and_connect_orbit_target(sid.to_owned(), title, cx);
                    }
                }
                if matches!(status, ConnectionStatus::Connected) {
                    self.orbit.connecting_server_id = None;
                    self.orbit.primary_can_repair_auth = true;
                    // A reconnect may be to another environment, or after filings moved.
                    self.sync_hub_environment_ids();
                    self.refresh_project_sync(cx);
                    let env = self.server_url.clone();
                    if let Some(env) = env.as_deref() {
                        self.clear_checked_agent_parents_for(env);
                    }
                    self.clear_stream_retries_for_env(env.as_deref());
                } else {
                    // A reconnect may reach another server: its next snapshot confirms who.
                    self.primary_confirmed = false;
                    if matches!(
                        status,
                        ConnectionStatus::Reconnecting { .. } | ConnectionStatus::Failed(_)
                    ) {
                        // The primary shell will not sync soon: the other machines go ahead.
                        self.release_background_linked(cx);
                        let env = self.server_url.clone();
                        self.fail_question_reconciles_for_env(
                            env.as_deref(),
                            "Connection lost. Try again.",
                            cx,
                        );
                    }
                }
                self.perf_shell_pending = true;
                self.watch_primary_status(&status, cx);
                self.status = Some(status);
                if matches!(self.status, Some(ConnectionStatus::Connected))
                    && self
                        .draft_machine()
                        .is_some_and(|m| m.server_id == self.primary_environment_id())
                {
                    self.resolve_machine_scratch(cx).detach();
                }
            }
            ClientEvent::BearerIssued(token) => {
                if let Some(sid) = orbit_server_id {
                    let url = self.server_url.clone().unwrap_or_default();
                    let label = self.server_label.clone().unwrap_or_else(|| sid.to_owned());
                    self.orbit.sessions.record_bearer(sid, url, label, token);
                    self.orbit.persist_sessions();
                }
            }
            ClientEvent::Shell(item) => {
                self.apply_shell_item(item);
                self.settle_shell(cx);
            }
            ClientEvent::Thread {
                thread_id,
                item,
                generation,
            } => {
                let perf_kind = self
                    .perf_open
                    .as_ref()
                    .filter(|(id, _)| *id == thread_id)
                    .map(|(_, opened_at)| (thread_stream_item_kind(&item), *opened_at));
                let apply_start = std::time::Instant::now();
                let env = self.server_url.clone();
                let synchronized = matches!(
                    item,
                    conn_contract::OrchestrationV2ThreadStreamItem::Synchronized(_)
                );
                self.apply_thread_item(env.as_deref(), &thread_id, generation, item);
                if synchronized {
                    self.note_thread_stream_synchronized(
                        env.as_deref(),
                        &thread_id,
                        generation,
                        cx,
                    );
                }
                if self.task_agent_thread() == Some(thread_id.as_str()) {
                    self.sync_task_agent_chat(cx);
                }
                if let Some((kind, opened_at)) = perf_kind
                    && kind != "event"
                {
                    conn_client::perf_log!(
                        "app.applied thread={thread_id} kind={kind} entries={} apply_ms={:.1} +{:.1}ms",
                        self.thread(&thread_id).map_or(0, |t| t.entries.len()),
                        conn_client::perf::ms_since(apply_start),
                        conn_client::perf::ms_since(opened_at),
                    );
                }
            }
            ClientEvent::ThreadStale {
                thread_id,
                generation,
            } => {
                let env = self.server_url.clone();
                self.thread_stale(env.as_deref(), &thread_id, generation, cx);
            }
            ClientEvent::ServerConfig(event) => self.apply_server_config_event(*event, cx),
            ClientEvent::PanelRequest(request) => {
                if let Some(connection) = self.connection.clone() {
                    self.dispatch_agent_panel_request(
                        request,
                        PanelOrigin::Primary,
                        PanelReply::Server(connection),
                        cx,
                    );
                }
            }
            ClientEvent::Annotations {
                project_id,
                annotations,
            } => {
                self.apply_annotation_snapshot(None, &project_id, annotations);
            }
            ClientEvent::StreamEnded {
                tag,
                key,
                error,
                generation,
            } => {
                if tag == "subscribeServerConfig" {
                    // A stream that ends cleanly is asked for again. One that fails stays down:
                    // a server without the method would fail again at once.
                    match (&error, &self.connection) {
                        (None, Some(connection)) => connection.subscribe_server_config(),
                        (Some(error), _) => eprintln!("server config stream ended: {error}"),
                        (None, None) => {}
                    }
                }
                if tag == "orchestration.subscribeThread" {
                    let env = self.server_url.clone();
                    if !self.is_current_thread_generation(env.as_deref(), &key, generation) {
                        return;
                    }
                    if error
                        .as_deref()
                        .is_some_and(conn_cache::is_thread_not_found_error)
                    {
                        self.clear_thread_recovery(env.as_deref(), &key, cx);
                        self.forget_missing_thread(env.as_deref(), &key, generation);
                        return;
                    }
                    if self.keeps_stream(&key) {
                        // A refused stream stays down unless it is an actively open thread, which
                        // gets a narrow, bounded backoff retry so plain fallback recovers without
                        // looping against a permanently refusing server.
                        if let Some(error) = error {
                            eprintln!("thread stream {key} ended: {error}");
                            self.handle_thread_stream_error(env.as_deref(), &key, generation, cx);
                        } else {
                            self.ended_threads.insert(key);
                            self.resubscribe_ended_threads();
                        }
                    }
                }
            }
        }
    }

    /// Applies one `subscribeServerConfig` event and hands the new catalog to every reader.
    pub(super) fn apply_server_config_event(
        &mut self,
        event: conn_contract::ServerConfigStreamEvent,
        cx: &mut Context<'_, Self>,
    ) {
        self.record_primary_machine(&event);
        if let conn_contract::ServerConfigStreamEvent::Snapshot(snapshot) = &event {
            self.learn_primary_environment(snapshot.config.environment.environment_id.clone(), cx);
        }
        let change = std::sync::Arc::make_mut(&mut self.server_config).apply(event);
        if change.config_changed {
            self.sync_environment_aliases();
            let root = self
                .server_config
                .scratch_workspace_root()
                .map(str::to_owned);
            if self.scratch_workspace_root != root {
                self.scratch_workspace_root = root;
                self.sync_chat(cx);
            }
        }
        if change.any() {
            self.push_server_config(cx);
        }
    }

    /// Gives the chat and an open Settings window the current server config.
    pub(super) fn push_server_config(&mut self, cx: &mut Context<'_, Self>) {
        // The composer and the right panel offer the catalog of the open thread's environment;
        // Settings stays on the connected one.
        let config = self.active_server_config();
        self.chat.update(cx, |chat, cx| {
            chat.set_server_config(std::sync::Arc::clone(&config), cx)
        });
        // The catalog a waiting plan launch needs may be this one.
        self.schedule_plan_launch(cx);
        self.right_panel.update(cx, |panel, cx| {
            panel.set_server_config(std::sync::Arc::clone(&config), cx)
        });
        // A plain folder's history key needs the server's environment id, which arrives here.
        let (history_key, history_hostname) =
            self.browser_history_context(self.context_project_id().as_deref());
        self.right_panel.update(cx, |panel, cx| {
            panel.set_browser_history_context(history_key, history_hostname, cx)
        });
        let primary_config = std::sync::Arc::clone(&self.server_config);
        if let Some(modal) = &self.settings_modal {
            modal.update(cx, |modal, cx| modal.set_server_config(primary_config, cx));
        }
        cx.notify();
    }

    /// `Open provider setup`: Settings on the Providers page, on `instance_id`.
    pub(crate) fn open_provider_setup(
        &mut self,
        instance_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.open_settings_page(Some(crate::settings::SettingsPage::Providers), window, cx);
        if let Some(modal) = &self.settings_modal {
            let instance_id = instance_id.to_owned();
            modal.update(cx, |modal, cx| modal.focus_provider(instance_id, cx));
        }
    }

    /// Resubscribes ended thread streams whose thread the shell now lists.
    pub(super) fn resubscribe_ended_threads(&mut self) {
        let ready: Vec<String> = self
            .ended_threads
            .iter()
            .filter(|id| self.shell.find_thread(id).is_some())
            .cloned()
            .collect();
        for id in ready {
            self.ended_threads.remove(&id);
            self.resubscribe_thread(&id);
        }
    }

    /// Selects `thread_id`; the next chat sync opens it in its environment's engine.
    pub(super) fn open_thread(&mut self, thread_id: String) {
        self.park_active_draft();
        if conn_client::perf::enabled()
            && self.layout.selected_thread_id.as_deref() != Some(thread_id.as_str())
        {
            let cached = self.thread(&thread_id).map(|t| t.entries.len());
            conn_client::perf_log!("app.open_thread thread={thread_id} cached_entries={cached:?}");
            self.perf_open = Some((thread_id.clone(), std::time::Instant::now()));
            self.perf_open_pending_chat = true;
        }
        // A hover prefetch of this thread is the open thread now.
        self.speculative.promote(&thread_id);
        self.leave_unlisted_thread(Some(&thread_id));
        self.layout.selected_thread_id = Some(thread_id);
    }
}
