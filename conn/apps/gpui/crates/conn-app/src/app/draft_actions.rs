//! Drafts: starting, opening, discarding and restoring them, and launching a draft as a thread.

use std::collections::{HashMap, HashSet};

use gpui_kit::{App, Context, Window};

use crate::drafts::{DraftContent, DraftMachine, DraftThreadState, new_draft_id, now_ms};

use super::{ConnApp, DiscardedDraft, draft_workspace_strategy};

impl ConnApp {
    /// Sets the runtime mode (`approval-required`, `full-access`, ...) for the active draft.
    #[cfg(feature = "automation")]
    pub(crate) fn set_draft_runtime_mode(
        &mut self,
        mode: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if let (Some(draft), Some(mode)) = (&mut self.draft, mode) {
            draft.runtime_mode = mode;
            self.sync_chat(cx);
            cx.notify();
        }
    }

    /// Open a fresh draft immediately, before the agent has paired or provided scratch.
    pub(crate) fn start_general_draft(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::Task<Option<String>> {
        if let Some(agent) = self.general_environment() {
            let session = DraftThreadState {
                draft_id: new_draft_id(),
                environment_id: self.environment_id(),
                machine: Some(DraftMachine {
                    server_id: agent.server_id.clone(),
                    label: agent.label.clone(),
                    request: None,
                }),
                project_id: String::new(),
                created_at_ms: now_ms(),
                model_instance_id: None,
                model_slug: None,
                model_options: None,
                runtime_mode: "full-access".to_owned(),
                interaction_mode: "default".to_owned(),
                use_worktree: false,
                branch: None,
                worktree_path: None,
                start_from_origin: false,
                launching: false,
                launching_timeline: None,
            };
            self.user_selected_thread = true;
            self.pending_restore_thread_id = None;
            self.park_active_draft();
            return self.activate_draft(session, window, cx);
        }
        let connection = self.connection.clone();
        if let Some(project) = self.shell.projects.iter().find(|p| {
            p.archived_at.is_none()
                && self.linked_environment_of_project(&p.id).is_none()
                && self.is_scratch_project(&p.id, Some(&p.workspace_root))
        }) {
            return gpui_kit::Task::ready(Some(self.open_project_draft(
                project.id.clone(),
                window,
                cx,
            )));
        }
        let Some(connection) = connection else {
            self.chat.update(cx, |chat, cx| {
                chat.set_error(
                    Some("Connect to the agent node to start a thread.".to_owned()),
                    cx,
                )
            });
            return gpui_kit::Task::ready(None);
        };
        let generation = self.connection_gen;
        let previous_thread = self.layout.selected_thread_id.clone();
        let previous_draft = self.draft.as_ref().map(|d| d.draft_id.clone());
        let window = window.map(|w| w.window_handle());
        cx.spawn(async move |this, cx| {
            use conn_contract::rpc::projects::ensure_scratch;
            let result = connection
                .call::<ensure_scratch::Payload, ensure_scratch::Success>(
                    "projects.ensureScratch",
                    &conn_contract::ServerProbePayload {},
                )
                .await;
            this.update(cx, |app, cx| {
                if app.connection_gen != generation
                    || app.layout.selected_thread_id != previous_thread
                    || app.draft.as_ref().map(|d| &d.draft_id) != previous_draft.as_ref()
                {
                    return None;
                }
                match result {
                    Ok(project) => {
                        app.scratch_project_id = Some(project.project_id.clone());
                        let id = app.open_project_draft(project.project_id, None, cx);
                        if let Some(window) = window {
                            let chat = app.chat.clone();
                            let _ = window.update(cx, |_, window, cx| {
                                chat.update(cx, |chat, cx| chat.focus_composer(window, cx))
                            });
                        }
                        Some(id)
                    }
                    Err(_) => {
                        app.chat.update(cx, |chat, cx| {
                            chat.set_error(Some("Could not open a General thread.".to_owned()), cx)
                        });
                        None
                    }
                }
            })
            .ok()
            .flatten()
        })
    }

    /// "Implement in a new thread": the plan gets a new draft of its own, never a parked one,
    /// in `project` or, for a General plan (`None`), in General as New thread starts it (on the
    /// fleet agent, else the primary's scratch project). The prompt waits in that draft's
    /// composer and sends once the draft is ready, unless the user changed, stashed or swapped
    /// it meanwhile. A refused launch keeps it there for a retry.
    pub(crate) fn implement_plan_in_new_thread(
        &mut self,
        project: Option<String>,
        text: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let project = project.or_else(|| {
            self.general_environment()
                .is_none()
                .then(|| self.primary_scratch_project())
                .flatten()
        });
        if let Some(project) = project {
            let id = self.open_separate_project_draft(project, Some(&mut *window), cx);
            self.hold_plan_launch(id, text, window, cx);
            self.try_plan_launch(window, cx);
            return;
        }
        if self.general_environment().is_none() {
            self.implement_plan_on_new_primary_scratch(text, window, cx);
            return;
        }
        let task = self.start_general_draft(Some(&mut *window), cx);
        if let Some(id) = self.draft.as_ref().map(|d| d.draft_id.clone()) {
            self.hold_plan_launch(id, text, window, cx);
        }
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            task.await;
            let _ = handle.update(cx, |_, window, cx| {
                this.update(cx, |app, cx| app.try_plan_launch(window, cx))
            });
        })
        .detach();
    }

    /// The primary connection's scratch project, when the shell lists it.
    fn primary_scratch_project(&self) -> Option<String> {
        self.shell
            .projects
            .iter()
            .find(|p| {
                p.archived_at.is_none()
                    && self.linked_environment_of_project(&p.id).is_none()
                    && self.is_scratch_project(&p.id, Some(&p.workspace_root))
            })
            .map(|p| p.id.clone())
    }

    /// Without an agent and before the primary's scratch project is known: asks for it, then
    /// gives the plan its own draft there.
    fn implement_plan_on_new_primary_scratch(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(connection) = self.connection.clone() else {
            self.chat.update(cx, |chat, cx| {
                chat.set_error(
                    Some("Connect to the agent node to start a thread.".to_owned()),
                    cx,
                )
            });
            return;
        };
        let generation = self.connection_gen;
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            use conn_contract::rpc::projects::ensure_scratch;
            let result = connection
                .call::<ensure_scratch::Payload, ensure_scratch::Success>(
                    "projects.ensureScratch",
                    &conn_contract::ServerProbePayload {},
                )
                .await;
            let _ = handle.update(cx, |_, window, cx| {
                this.update(cx, |app, cx| {
                    if app.connection_gen != generation {
                        return;
                    }
                    match result {
                        Ok(project) => {
                            app.scratch_project_id = Some(project.project_id.clone());
                            let id = app.open_separate_project_draft(
                                project.project_id,
                                Some(&mut *window),
                                cx,
                            );
                            app.hold_plan_launch(id, text, window, cx);
                            app.try_plan_launch(window, cx);
                        }
                        Err(_) => app.chat.update(cx, |chat, cx| {
                            chat.set_error(Some("Could not open a General thread.".to_owned()), cx)
                        }),
                    }
                })
            });
        })
        .detach();
    }

    fn hold_plan_launch(
        &mut self,
        draft_id: String,
        text: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(draft) = self.draft.as_mut() {
            draft.interaction_mode = "default".to_owned();
        }
        self.sync_chat(cx);
        self.chat.update(cx, |chat, cx| {
            chat.hold_draft_prompt(&draft_id, text, window, cx);
        });
        self.pending_plan_launch = Some((draft_id, window.window_handle()));
    }

    /// Tries the waiting plan launch once a catalog or scratch project arrives.
    pub(super) fn schedule_plan_launch(&self, cx: &mut Context<'_, Self>) {
        let Some((_, handle)) = &self.pending_plan_launch else {
            return;
        };
        let handle = *handle;
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = handle.update(cx, move |_, window, cx| {
                let _ = weak.update(cx, |app, cx| app.try_plan_launch(window, cx));
            });
        });
    }

    /// Sends the waiting plan from its draft's composer when that draft is open and ready: its
    /// project resolved and, on a machine, a model. The wait ends when the user leaves the
    /// draft or changes, stashes or swaps the plan; what they have then sends only on Send.
    fn try_plan_launch(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some((id, _)) = &self.pending_plan_launch else {
            return;
        };
        let Some(draft) = self
            .draft
            .as_ref()
            .filter(|d| &d.draft_id == id && !d.launching)
        else {
            self.pending_plan_launch = None;
            return;
        };
        if !self.chat.read(cx).plan_still_waits(id, cx) {
            self.pending_plan_launch = None;
            return;
        }
        // A machine draft has no project model to fall back on.
        let model = draft.machine.is_none()
            || draft.model_slug.is_some()
            || self.chat.read(cx).current_model_selection(cx).is_some();
        if draft.project_id.is_empty() || !model {
            return;
        }
        let id = id.clone();
        self.pending_plan_launch = None;
        self.chat
            .update(cx, |chat, cx| chat.submit_waiting_plan(&id, window, cx));
    }

    pub(super) fn pick_draft_machine(&mut self, id: &str, cx: &mut Context<'_, Self>) {
        let Some(draft) = self.draft.as_ref().filter(|d| !d.launching) else {
            return;
        };
        let Some(node) = self
            .orbit
            .fleet
            .nodes
            .iter()
            .find(|node| node.server_id == id)
        else {
            return;
        };
        if !self.machine_available(id) {
            return;
        }
        if draft.machine.as_ref().is_some_and(|m| m.server_id == id) {
            self.prepare_machine_draft(cx).detach();
            return;
        }
        let label = node.label.clone();
        let draft_id = draft.draft_id.clone();
        let upload_server = if id == self.primary_environment_id() {
            self.environment_id()
        } else {
            id.to_owned()
        };
        // A disabled linked project may already be absent from the merged shell.
        // Only the files themselves still know which server issued their IDs.
        if !self.chat.update(cx, |chat, cx| {
            chat.move_draft_files(&draft_id, upload_server, cx)
        }) {
            let message = "Could not move these files. Remove the restored files, switch machines, then reattach them.";
            self.chat
                .update(cx, |chat, cx| chat.set_error(Some(message.to_owned()), cx));
            return;
        }
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        self.drafts.forget(&draft_id);
        draft.machine = Some(DraftMachine {
            server_id: id.to_owned(),
            label,
            request: None,
        });
        draft.project_id.clear();
        draft.model_instance_id = None;
        draft.model_slug = None;
        draft.model_options = None;
        draft.use_worktree = false;
        draft.branch = None;
        draft.worktree_path = None;
        draft.start_from_origin = false;
        self.layout.selected_project_id = None;
        self.chat.update(cx, |chat, cx| chat.set_error(None, cx));
        self.sync_chat(cx);
        self.prepare_machine_draft(cx).detach();
        self.settle_drafts(cx);
        cx.notify();
    }

    fn prepare_machine_draft(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::Task<Option<String>> {
        if self
            .draft_machine()
            .is_some_and(|m| m.server_id != self.primary_environment_id())
        {
            self.sync_linked_environments(cx);
        }
        self.resolve_machine_scratch(cx)
    }

    pub(super) fn resolve_machine_scratch(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::Task<Option<String>> {
        let Some(draft) = &self.draft else {
            return gpui_kit::Task::ready(None);
        };
        let draft_id = draft.draft_id.clone();
        let Some(machine) = &draft.machine else {
            return gpui_kit::Task::ready(Some(draft_id));
        };
        let id = machine.server_id.clone();
        if !draft.project_id.is_empty() || draft.launching {
            return gpui_kit::Task::ready(Some(draft_id));
        }
        let Some(connection) = self.machine_connection(&id) else {
            return gpui_kit::Task::ready(Some(draft_id));
        };
        let request = std::sync::Arc::new(());
        if let Some(machine) = self.draft.as_mut().and_then(|d| d.machine.as_mut()) {
            machine.request = Some(request.clone());
        }
        cx.spawn(async move |this, cx| {
            use conn_contract::rpc::projects::ensure_scratch;
            let result = connection
                .call::<ensure_scratch::Payload, ensure_scratch::Success>(
                    "projects.ensureScratch",
                    &conn_contract::ServerProbePayload {},
                )
                .await;
            this.update(cx, |app, cx| {
                let machine = app.draft_machine()?;
                if !machine
                    .request
                    .as_ref()
                    .is_some_and(|r| std::sync::Arc::ptr_eq(r, &request))
                    || !app
                        .machine_connection(&id)
                        .is_some_and(|c| c.same_connection(&connection))
                {
                    return None;
                }
                let label = machine.label.clone();
                let draft = app.draft.as_mut()?;
                draft.machine.as_mut()?.request = None;
                match result {
                    Ok(project) => {
                        draft.project_id.clone_from(&project.project_id);
                        app.layout.selected_project_id = Some(project.project_id.clone());
                        if id == app.primary_environment_id() {
                            app.scratch_project_id = Some(project.project_id);
                        } else {
                            app.record_linked_scratch(project.project_id, id);
                        }
                        app.chat.update(cx, |chat, cx| chat.set_error(None, cx));
                        app.schedule_plan_launch(cx);
                    }
                    Err(_) => {
                        let message = format!(
                            "Could not prepare General on {label}. Pick the machine again to retry."
                        );
                        app.chat
                            .update(cx, |chat, cx| chat.set_error(Some(message), cx));
                    }
                }
                app.sync_chat(cx);
                app.settle_drafts(cx);
                cx.notify();
                Some(draft_id)
            })
            .ok()
            .flatten()
        })
    }

    /// A fresh draft session in `project_id`, with its project's model and modes.
    fn new_project_session(&self, project_id: String, cx: &App) -> DraftThreadState {
        let template = self.shell.threads_for_project(&project_id).next();
        let project_model = self
            .shell
            .project(&project_id)
            .and_then(|p| p.default_model_selection.as_ref())
            .or_else(|| template.map(|t| &t.model_selection));
        let (model_instance_id, model_slug, model_options) = if let Some(sel) = project_model {
            let val = conn_contract::to_json(sel);
            let instance = val
                .get("instanceId")
                .or_else(|| val.get("provider"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .or_else(|| template.map(|t| t.provider_instance_id.clone()));
            let slug = val
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            let opts = val
                .get("options")
                .and_then(conn_state::providers::model_options_from_json);
            (instance, slug, opts)
        } else if let Some((inst, slug, opts)) = self.chat.read(cx).current_model_selection(cx) {
            (Some(inst), Some(slug), opts)
        } else {
            (None, None, None)
        };
        let runtime_mode = template
            .map(|t| conn_contract::to_json(&t.runtime_mode))
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "full-access".to_owned());
        let interaction_mode = template
            .filter(|_| {
                !self.is_scratch_project(
                    &project_id,
                    self.shell
                        .project(&project_id)
                        .map(|p| p.workspace_root.as_str()),
                )
            })
            .map(|t| conn_contract::to_json(&t.interaction_mode))
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "default".to_owned());

        DraftThreadState {
            machine: None,
            draft_id: new_draft_id(),
            environment_id: self.environment_id(),
            project_id,
            created_at_ms: now_ms(),
            model_instance_id,
            model_slug,
            model_options,
            runtime_mode,
            interaction_mode,
            use_worktree: false,
            branch: None,
            worktree_path: None,
            start_from_origin: false,
            launching: false,
            launching_timeline: None,
        }
    }

    pub(crate) fn open_project_draft(
        &mut self,
        project_id: String,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) -> String {
        self.user_selected_thread = true;
        self.pending_restore_thread_id = None;
        // Each project opens its own draft: coming back restores its model, modes and workspace
        // choice (the composer's draft store restores the text).
        let project_key = self.project_draft_key(&project_id);
        self.park_active_draft();
        let session = match self.drafts.take_for_project(&project_key) {
            Some(session) => session,
            None => {
                let session = self.new_project_session(project_id, cx);
                self.drafts.map(&project_key, &session.draft_id);
                session
            }
        };
        let id = session.draft_id.clone();
        self.activate_draft(session, window, cx).detach();
        id
    }

    /// Opens a new draft of its own in `project_id`, leaving the project's draft slot (and
    /// whatever it holds) alone.
    fn open_separate_project_draft(
        &mut self,
        project_id: String,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) -> String {
        self.user_selected_thread = true;
        self.pending_restore_thread_id = None;
        let session = self.new_project_session(project_id, cx);
        self.park_active_draft();
        let id = session.draft_id.clone();
        self.activate_draft(session, window, cx).detach();
        id
    }

    /// Shows `session` as the open draft: the chat card switches to it and the sidebar row of
    /// the draft it replaced comes back from the parked set.
    pub(super) fn activate_draft(
        &mut self,
        session: DraftThreadState,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::Task<Option<String>> {
        self.layout.selected_project_id =
            (!session.project_id.is_empty()).then(|| session.project_id.clone());
        self.leave_unlisted_thread(None);
        self.layout.selected_thread_id = None;
        let frozen = self.sidebar_row_of_opening_draft(&session, cx);
        self.drafts.set_frozen_active(frozen);
        self.draft = Some(session);
        self.chat.update(cx, |chat, cx| chat.set_error(None, cx));
        self.sync_chat(cx);
        if let Some(window) = window {
            self.chat
                .update(cx, |chat, cx| chat.focus_composer(window, cx));
        }
        self.settle_drafts(cx);
        cx.notify();
        self.prepare_machine_draft(cx)
    }

    /// Opens a draft from its sidebar row, after parking the open one. Opening an unmapped draft
    /// does not remap its project: `New thread` there still opens the project's own draft.
    pub(crate) fn open_draft(
        &mut self,
        draft_id: &str,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.draft.as_ref().is_some_and(|d| d.draft_id == draft_id) {
            if let Some(window) = window {
                self.chat
                    .update(cx, |chat, cx| chat.focus_composer(window, cx));
            }
            return;
        }
        if !self.drafts.get(draft_id).is_some_and(|d| !d.launching) {
            return;
        }
        self.park_active_draft();
        if let Some(session) = self.drafts.take(draft_id) {
            self.activate_draft(session, window, cx).detach();
        }
    }

    /// Discards a draft (`discardComposerDraft`): its text, attachments and project slot go, and
    /// `Undo` brings them back for a while. Discarding the open draft falls back to the most
    /// recent active thread.
    pub(crate) fn discard_draft_row(
        &mut self,
        draft_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        // The keyboard may be on the row or its `x`, both about to go; the sidebar hands it to
        // the row that takes the place.
        self.sidebar_tree
            .take_focus(&conn_state::draft_tree_key(draft_id), window, cx);
        let was_open = self.draft.as_ref().is_some_and(|d| d.draft_id == draft_id);
        let session = if was_open {
            self.draft.take()
        } else {
            self.drafts.take(draft_id)
        };
        let Some(session) = session else {
            return;
        };
        if session.launching {
            // The thread is being created from it; discarding now would strand the send.
            if was_open {
                self.draft = Some(session);
            } else {
                self.drafts.park(session);
            }
            return;
        }
        let project_key = self.drafts.project_key_of(draft_id);
        self.drafts.forget(draft_id);
        self.drafts.set_frozen_active(None);
        let content = self
            .chat
            .update(cx, |chat, cx| chat.discard_draft(draft_id, cx));
        self.offer_draft_undo(
            DiscardedDraft::New {
                session,
                content,
                project_key,
            },
            cx,
        );
        if was_open {
            self.chat.update(cx, |chat, cx| chat.set_error(None, cx));
            let initial = self
                .shell
                .top_level_active_threads()
                .next()
                .or_else(|| self.shell.threads.iter().find(|t| self.shell.is_listed(t)))
                .map(|first| (first.project_id.clone(), first.id.clone()));
            if let Some((project_id, thread_id)) = initial {
                self.layout.selected_project_id = Some(project_id);
                self.open_thread(thread_id);
            }
        }
        self.sync_chat(cx);
        self.settle_drafts(cx);
        cx.notify();
    }

    /// The `X` on a started thread's row: clears the unsent input in its composer and offers
    /// `Undo` (`discardComposerDraft` on a thread target).
    pub(crate) fn discard_thread_draft_row(
        &mut self,
        thread_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.layout.selected_thread_id.as_deref() == Some(thread_id) && self.draft.is_none() {
            return;
        }
        // The `x` leaves with the pen mark; the keyboard goes to the row.
        self.sidebar_tree.take_focus(thread_id, window, cx);
        let content = self
            .chat
            .update(cx, |chat, cx| chat.discard_thread_draft(thread_id, cx));
        if let Some(content) = content {
            self.offer_draft_undo(
                DiscardedDraft::Thread {
                    thread_id: thread_id.to_owned(),
                    content,
                },
                cx,
            );
        }
        self.settle_drafts(cx);
        cx.notify();
    }

    /// The draft `draft_id` names: the open one, or a parked one.
    pub(super) fn draft_session(&self, draft_id: &str) -> Option<&DraftThreadState> {
        self.draft
            .as_ref()
            .filter(|d| d.draft_id == draft_id)
            .or_else(|| self.drafts.get(draft_id))
    }

    /// The path `Copy > Path` gives for a draft: its worktree, else its project's folder.
    pub(super) fn draft_workspace_path(&self, draft: &DraftThreadState) -> Option<String> {
        draft.worktree_path.clone().or_else(|| {
            self.shell
                .project(&draft.project_id)
                .map(|p| p.workspace_root.clone())
        })
    }

    /// Parks the open draft, a launching one included so its launch can finish.
    pub(super) fn park_active_draft(&mut self) {
        if let Some(draft) = self.draft.take() {
            self.drafts.park(draft);
        }
        self.drafts.set_frozen_active(None);
    }

    /// The connected environment drafts belong to.
    pub(super) fn environment_id(&self) -> String {
        self.orbit
            .active_server_id
            .clone()
            .or_else(|| self.server_url.clone())
            .unwrap_or_default()
    }

    pub(super) fn project_draft_key(&self, project_id: &str) -> String {
        conn_state::project_draft_key(&self.environment_id(), project_id)
    }

    /// The sidebar row `session` gets while it is open: fixed when it opens, so the list does not
    /// move while the user types, and none when the draft was empty.
    pub(super) fn sidebar_row_of_opening_draft(
        &self,
        session: &DraftThreadState,
        cx: &App,
    ) -> Option<conn_state::SidebarDraftRow> {
        let mut row = None;
        self.chat.read(cx).visit_drafts(cx, |id, text, count| {
            if id == session.draft_id {
                row = conn_state::freeze_active_draft_row(&conn_state::SidebarDraft {
                    draft_id: id,
                    project_id: &session.project_id,
                    created_at_ms: session.created_at_ms,
                    launching: session.launching,
                    prompt: text,
                    attachment_count: count,
                });
            }
        });
        row
    }

    /// The draft rows of the thread sidebar: the parked drafts that hold content, and the open
    /// draft's frozen row, newest first, limited to the sidebar's project scope.
    pub(super) fn sidebar_draft_rows(&self, cx: &App) -> Vec<conn_state::SidebarDraftRow> {
        let environment = self.environment_id();
        let open_id = self.draft.as_ref().map(|d| d.draft_id.as_str());
        let mut rows: Vec<conn_state::SidebarDraftRow> =
            self.drafts.frozen_active().cloned().into_iter().collect();
        self.chat.read(cx).visit_drafts(cx, |id, text, count| {
            if Some(id) == open_id {
                return;
            }
            let Some(session) = self
                .drafts
                .get(id)
                .filter(|session| session.environment_id == environment)
            else {
                return;
            };
            rows.extend(conn_state::sidebar_draft_row(&conn_state::SidebarDraft {
                draft_id: id,
                project_id: &session.project_id,
                created_at_ms: session.created_at_ms,
                launching: session.launching,
                prompt: text,
                attachment_count: count,
            }));
        });
        // A machine draft can be parked before ensureScratch or the first shell snapshot.
        rows.retain(|row| {
            self.shell.project(&row.project_id).is_some()
                || self
                    .draft_session(&row.draft_id)
                    .is_some_and(|d| d.machine.is_some())
        });
        conn_state::sidebar_draft_rows(rows, |project_id| {
            crate::sidebar::thread_list::project_in_scope(
                &self.shell,
                &self.orbit.workspaces,
                self.active_workspace.as_deref(),
                project_id,
            )
        })
    }

    /// Started threads whose composer holds unsent input: their rows carry the pen mark. The
    /// open thread is left out, its composer is on screen.
    pub(super) fn sidebar_unsent_threads(&self, cx: &App) -> HashSet<String> {
        let open_thread = self
            .layout
            .selected_thread_id
            .as_deref()
            .filter(|_| self.draft.is_none());
        let mut unsent = HashSet::new();
        self.chat
            .read(cx)
            .visit_thread_drafts(cx, |thread_id, text, count| {
                unsent.extend(conn_state::threads_with_unsent_input(
                    [(thread_id, text, count)],
                    open_thread,
                ));
            });
        unsent
    }

    /// Parks the drafts saved by the last run, with their text and attachments.
    /// Returns every draft read, by composer key, so an update handover can replace the live one
    /// (the composer keeps the draft it shows).
    pub(super) fn restore_saved_drafts(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> Option<HashMap<String, DraftContent>> {
        let mut saved = self
            .drafts_path
            .as_deref()
            .and_then(crate::drafts::load_saved_drafts)?;
        let mut read = HashMap::new();
        for (thread_id, content) in saved.take_threads() {
            read.insert(crate::chat::thread_draft_key(&thread_id), content.clone());
            self.chat.update(cx, |chat, cx| {
                chat.restore_thread_draft(&thread_id, content, cx)
            });
        }
        for (draft_id, content) in self.drafts.restore(saved) {
            read.insert(
                crate::chat::new_thread_draft_key(&draft_id),
                content.clone(),
            );
            self.chat
                .update(cx, |chat, cx| chat.restore_draft(&draft_id, content, cx));
        }
        Some(read)
    }

    /// Makes the drafts held here exactly `read`, the saved file's (by composer key, as
    /// [`Self::restore_saved_drafts`] returns them): every started thread's and new-thread
    /// draft the file lacks goes (it was sent or discarded where the file was written), never
    /// merged back. The draft on screen follows `replace_live_draft`; an open new-thread draft
    /// the file lacks closes.
    pub(super) fn prune_drafts_to(
        &mut self,
        read: &HashMap<String, DraftContent>,
        cx: &mut Context<'_, Self>,
    ) {
        let mut stale_threads = Vec::new();
        let mut stale_drafts = Vec::new();
        {
            let chat = self.chat.read(cx);
            chat.visit_thread_drafts(cx, |thread_id, _, _| {
                if !read.contains_key(&crate::chat::thread_draft_key(thread_id)) {
                    stale_threads.push(thread_id.to_owned());
                }
            });
            chat.visit_drafts(cx, |draft_id, _, _| {
                if !read.contains_key(&crate::chat::new_thread_draft_key(draft_id)) {
                    stale_drafts.push(draft_id.to_owned());
                }
            });
        }
        for draft_id in self.drafts.parked_ids() {
            if !read.contains_key(&crate::chat::new_thread_draft_key(&draft_id))
                && !stale_drafts.contains(&draft_id)
            {
                stale_drafts.push(draft_id);
            }
        }
        self.chat.update(cx, |chat, cx| {
            for thread_id in &stale_threads {
                chat.forget_thread_draft(thread_id, cx);
            }
            for draft_id in &stale_drafts {
                let _ = chat.discard_draft(draft_id, cx);
            }
        });
        for draft_id in &stale_drafts {
            self.drafts.forget(draft_id);
        }
        if self
            .draft
            .as_ref()
            .is_some_and(|open| stale_drafts.contains(&open.draft_id))
        {
            self.draft = None;
            self.drafts.set_frozen_active(None);
        }
        crate::handover::note(format_args!(
            "drafts_replaced kept={} dropped_threads={} dropped_drafts={}",
            read.len(),
            stale_threads.len(),
            stale_drafts.len()
        ));
        self.sync_chat(cx);
    }

    /// Drops parked drafts nothing opens and that hold nothing, then saves the drafts file when
    /// it changed. Runs after every change to the drafts and once a second.
    pub(super) fn settle_drafts(&mut self, cx: &mut Context<'_, Self>) {
        self.settle_drafts_inner(false, cx);
    }

    /// Writes `drafts.json` synchronously on the calling thread when dirty (used right before
    /// relaunching for an update).
    pub(super) fn flush_drafts_sync(&mut self, cx: &mut Context<'_, Self>) {
        self.settle_drafts_inner(true, cx);
    }

    fn settle_drafts_inner(&mut self, sync_write: bool, cx: &mut Context<'_, Self>) {
        let contents: HashMap<String, DraftContent> =
            self.chat.read(cx).saved_drafts(cx).into_iter().collect();
        let mut with_content = HashSet::new();
        self.chat.read(cx).visit_drafts(cx, |id, text, count| {
            if conn_state::draft_has_content(text, count) {
                with_content.insert(id.to_owned());
            }
        });
        self.drafts.drop_unreachable(|id| with_content.contains(id));
        // A handover guest reads the outgoing app's drafts at takeover; after handing over,
        // the new copy owns the file.
        let Some(path) = self
            .drafts_path
            .as_ref()
            .filter(|_| crate::handover::saves_allowed())
        else {
            return;
        };
        let Some(json) = self
            .drafts
            .capture(
                self.draft.as_ref(),
                &contents,
                self.chat.read(cx).saved_thread_drafts(cx),
            )
            .to_json()
        else {
            return;
        };
        if self.saved_drafts_json.as_deref() == Some(json.as_str()) {
            return;
        }
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::{Mutex, OnceLock};

        static WRITE_GEN: AtomicU64 = AtomicU64::new(0);
        static WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

        let generation = WRITE_GEN.fetch_add(1, Ordering::AcqRel) + 1;
        if cfg!(test) || sync_write {
            let _guard = WRITE_LOCK
                .get_or_init(|| Mutex::new(()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            // Tests write in order on their own thread, each to its own file; another test's
            // newer generation says nothing about this one.
            if !cfg!(test) && WRITE_GEN.load(Ordering::Acquire) != generation {
                return;
            }
            match conn_ui::prefs::write_private_file(path, &json) {
                Ok(()) => self.saved_drafts_json = Some(json),
                Err(err) => eprintln!("drafts: could not save {}: {err}", path.display()),
            }
        } else {
            #[cfg(not(test))]
            {
                self.saved_drafts_json = Some(json.clone());
                let path = path.clone();
                cx.background_executor()
                    .spawn(async move {
                        let _guard = WRITE_LOCK
                            .get_or_init(|| Mutex::new(()))
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if WRITE_GEN.load(Ordering::Acquire) != generation {
                            return;
                        }
                        if let Err(err) = conn_ui::prefs::write_private_file(&path, &json) {
                            eprintln!("drafts: could not save {}: {err}", path.display());
                        }
                    })
                    .detach();
            }
        }
    }

    /// Whether `project_id` is the server's scratch project (`isScratchProject`).
    pub(super) fn is_scratch_project(
        &self,
        project_id: &str,
        workspace_root: Option<&str>,
    ) -> bool {
        if self.scratch_project_id.as_deref() == Some(project_id) {
            return true;
        }
        let trim = |path: &str| path.trim_end_matches('/').to_owned();
        match (self.scratch_root_for_project(project_id), workspace_root) {
            (Some(scratch), Some(root)) => trim(&scratch) == trim(root),
            _ => false,
        }
    }

    /// Classifies whether `project_id` is a General (scratch) project in `environment` (`None` for
    /// primary, `Some(env)` for a linked environment), using that environment's own project and
    /// canonical project root rather than merged IDs or a thread worktree path.
    pub(super) fn is_scratch_project_in_environment(
        &self,
        environment: Option<&str>,
        project_id: &str,
        fallback_root: Option<&str>,
    ) -> bool {
        match environment {
            Some(env) => self.is_linked_scratch_project(env, project_id, fallback_root),
            None => {
                if self.scratch_project_id.as_deref() == Some(project_id) {
                    return true;
                }
                let canonical_root = self
                    .shell
                    .project(project_id)
                    .map(|project| project.workspace_root.as_str())
                    .or(fallback_root);
                match (self.scratch_workspace_root.as_deref(), canonical_root) {
                    (Some(scratch), Some(root)) => {
                        scratch.trim_end_matches('/') == root.trim_end_matches('/')
                    }
                    _ => false,
                }
            }
        }
    }

    /// Toggles whether the active new-thread draft launches in a fresh git worktree or local root.
    pub(crate) fn set_draft_workspace_strategy(
        &mut self,
        use_worktree: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(draft) = &mut self.draft
            && !draft.launching
        {
            draft.use_worktree = use_worktree;
            self.sync_chat(cx);
            cx.notify();
        }
    }

    /// Launches the draft thread with `text` and `attachments` as its first message.
    pub(super) fn launch_draft(
        &mut self,
        text: String,
        attachments: Vec<conn_contract::ChatAttachment>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(draft) = self.draft.clone().filter(|d| !d.launching) else {
            return;
        };
        let environment = self.context_environment();
        let Some(connection) = self.context_connection() else {
            let error = draft.machine.as_ref().map_or_else(
                || {
                    "Not connected to a conn-server. Open Settings → Connections to connect."
                        .to_owned()
                },
                |machine| {
                    format!(
                        "{} is unavailable. Reconnect or choose another machine.",
                        machine.label
                    )
                },
            );
            self.chat
                .update(cx, |chat, cx| chat.set_error(Some(error), cx));
            return;
        };
        if let Some(machine) = &draft.machine
            && draft.project_id.is_empty()
        {
            self.chat.update(cx, |chat, cx| {
                chat.set_error(
                    Some(format!(
                        "General on {} is not ready. Pick the machine again to retry.",
                        machine.label
                    )),
                    cx,
                )
            });
            return;
        }
        if !self
            .chat
            .read(cx)
            .draft_files_ready(&draft.draft_id, &connection, &attachments, cx)
        {
            self.chat.update(cx, |chat, cx| {
                    chat.set_error(
                        Some(
                            "Wait for uploads to finish or remove and reattach files that are unavailable on this machine."
                                .to_owned(),
                        ),
                        cx,
                    )
                });
            return;
        }
        let project_id = draft.project_id.clone();
        let draft_id = draft.draft_id.clone();

        // Resolve model selection: explicit draft selection -> live composer catalog -> project
        // default -> latest thread in project -> any thread on server.
        let model_json = if let (Some(inst), Some(slug)) = (
            draft.model_instance_id.as_deref(),
            draft.model_slug.as_deref(),
        ) {
            let mut obj = serde_json::Map::new();
            obj.insert("instanceId".to_owned(), serde_json::json!(inst));
            obj.insert("model".to_owned(), serde_json::json!(slug));
            if let Some(opts) = &draft.model_options
                && !opts.is_empty()
            {
                obj.insert(
                    "options".to_owned(),
                    conn_state::providers::model_options_to_json(opts),
                );
            }
            Some(serde_json::Value::Object(obj))
        } else if let Some((inst, slug, opts)) = self.chat.read(cx).current_model_selection(cx) {
            let mut obj = serde_json::Map::new();
            obj.insert("instanceId".to_owned(), serde_json::json!(inst));
            obj.insert("model".to_owned(), serde_json::json!(slug));
            if let Some(opts) = opts
                && !opts.is_empty()
            {
                obj.insert(
                    "options".to_owned(),
                    conn_state::providers::model_options_to_json(&opts),
                );
            }
            Some(serde_json::Value::Object(obj))
        } else if draft.machine.is_some() {
            None
        } else {
            self.shell
                .project(&project_id)
                .and_then(|p| p.default_model_selection.clone())
                .or_else(|| {
                    self.shell
                        .threads_for_project(&project_id)
                        .next()
                        .map(|t| t.model_selection.clone())
                })
                .or_else(|| {
                    self.shell
                        .threads
                        .first()
                        .map(|t| t.model_selection.clone())
                })
                .map(|m| conn_contract::to_json(&m))
        };

        let Some(model_json) = model_json else {
            self.chat.update(cx, |chat, cx| {
                chat.set_error(
                    Some("Pick a model in the composer before creating a thread.".to_owned()),
                    cx,
                );
            });
            return;
        };

        let strategy = if draft.use_worktree {
            crate::commands::WorkspaceStrategyChoice::Worktree
        } else {
            crate::commands::WorkspaceStrategyChoice::Local
        };
        let thread_id = crate::commands::new_thread_id();
        let mut payload = crate::commands::launch_thread_payload(
            &thread_id,
            &project_id,
            &text,
            &attachments,
            model_json,
            &draft.runtime_mode,
            &draft.interaction_mode,
            strategy,
        );
        payload["workspaceStrategy"] = draft_workspace_strategy(&draft);
        // The draft's pins carry this same `sourceDraftId`: Station moves them onto the new
        // thread as it launches it.
        payload["sourceDraftId"] = serde_json::Value::String(draft_id.clone());
        let message_id = payload["initialMessage"]["messageId"]
            .as_str()
            .map(str::to_owned);
        if let Some(message_id) = &message_id {
            self.chat.update(cx, |chat, cx| {
                chat.note_sent_message(message_id, &attachments, cx);
            });
        }

        // Build an optimistic in-memory timeline so pressing Send in a new thread transitions out
        // of the empty draft hero and paints the user's first message + working state at 0 ms
        // while `orchestration.launchThread` completes in the background.
        let mut optimistic = conn_state::ThreadState::new(thread_id.clone());
        optimistic.synchronized = true;
        optimistic.working = true;
        if !text.trim().is_empty() {
            let item_id = match &message_id {
                Some(id) => format!("turn-item:{id}"),
                None => format!("optimistic-launch:{draft_id}"),
            };
            optimistic.entries.push(conn_state::TimelineEntry::User {
                id: item_id,
                text: text.clone(),
                created_by_agent: false,
                sender: None,
                created_at: None,
                attachments: Vec::new(),
                is_steer: false,
                review_comments: Vec::new(),
                run_id: None,
            });
        }
        let optimistic_sidebar = conn_state::freeze_active_draft_row(&conn_state::SidebarDraft {
            draft_id: &draft_id,
            project_id: &project_id,
            created_at_ms: draft.created_at_ms,
            launching: true,
            prompt: &text,
            attachment_count: attachments.len(),
        });
        if optimistic_sidebar.is_some() {
            self.drafts.set_frozen_active(optimistic_sidebar);
        }

        if let Some(active_draft) = &mut self.draft {
            active_draft.launching = true;
            active_draft.launching_timeline = Some(optimistic);
        }
        self.chat.update(cx, |chat, cx| chat.set_error(None, cx));
        self.sync_chat(cx);
        cx.notify();

        let generation = self.connection_gen;
        let owner = draft.machine.map(|m| m.label);
        let draft_owner = self.panel_owner_of_draft(&draft_id, &project_id);
        cx.spawn(async move |this, cx| {
            let result = connection
                .call_json("orchestration.launchThread", payload)
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.connection_gen != generation {
                    return;
                }
                match result {
                    Ok(value) => {
                        let parsed = conn_contract::from_json::<
                            conn_contract::OrchestrationV2ThreadLaunchResult,
                        >(value.clone());
                        let final_thread_id = match &parsed {
                            Ok(res) => res.thread_id.clone(),
                            Err(_) => value
                                .get("threadId")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or(&thread_id)
                                .to_owned(),
                        };
                        let was_open = app.draft.as_ref().is_some_and(|d| d.draft_id == draft_id);
                        if was_open {
                            app.record_launched_thread(&final_thread_id, environment);
                        }
                        if let Ok(res) = parsed {
                            app.remember_launch(
                                final_thread_id.clone(),
                                res.projection,
                                res.sequence,
                            );
                        }
                        // The thread replaces the draft (`finalizePromotedDraftThread`). Someone who
                        // moved on to another thread meanwhile stays there.
                        app.chat.update(cx, |chat, cx| {
                            chat.discard_draft(&draft_id, cx);
                        });
                        if was_open {
                            app.draft = None;
                            app.drafts.set_frozen_active(None);
                        }
                        app.drafts.forget(&draft_id);
                        app.thread_panels
                            .rename(&draft_owner, final_thread_id.clone());
                        app.save_thread_panels(cx);
                        if was_open {
                            app.layout.selected_project_id = Some(project_id.clone());
                            app.layout.selected_thread_id = Some(final_thread_id.clone());
                        }
                        app.ended_threads.remove(&final_thread_id);
                        if was_open {
                            app.chat.update(cx, |chat, cx| chat.set_error(None, cx));
                        }
                        app.sync_chat(cx);
                        app.settle_drafts(cx);
                        cx.notify();
                    }
                    Err(_) => {
                        // The composer holds the original contents (including upload sources)
                        // until promotion, even when the draft was parked during launch.
                        if let Some(active) = app.draft.as_mut().filter(|d| d.draft_id == draft_id) {
                            active.launching = false;
                            active.launching_timeline = None;
                            app.drafts.set_frozen_active(None);
                            let error = match owner {
                                Some(label) => format!("Could not create a thread on {label}. Check the connection and try again."),
                                None => "Could not create a thread. Check the connection and try again.".to_owned(),
                            };
                            app.chat.update(cx, |chat, cx| chat.set_error(Some(error), cx));
                        } else if let Some(parked) = app.drafts.get_mut(&draft_id) {
                            parked.launching = false;
                            parked.launching_timeline = None;
                        }
                        app.sync_chat(cx);
                        app.settle_drafts(cx);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}
