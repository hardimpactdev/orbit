//! Drafts: starting, opening, discarding and restoring them, and launching a draft as a thread.

use std::collections::{HashMap, HashSet};

use gpui_kit::{App, Context, Window};

use crate::drafts::{DraftContent, DraftThreadState, new_draft_id, now_ms};

use super::draft_machine::LaunchTarget;
use super::{ConnMacApp, DiscardedDraft, draft_workspace_strategy};

/// What Conn Server gives the General project it makes (`projects.ensureScratch`): its title, its
/// icon, and the name of its folder unless another one is configured.
const GENERAL_TITLE: &str = "No project";
const GENERAL_ICON: &str = "message-square-dashed";
const GENERAL_FOLDER: &str = "scratch";

/// Whether `project` carries what Conn Server gives General. The user can rename General, so any
/// one of the marks counts; a repository is a project of its own.
fn looks_like_general(project: &conn_state::ProjectShell) -> bool {
    if project
        .repository_identity
        .as_ref()
        .is_some_and(Option::is_some)
    {
        return false;
    }
    let icon = project
        .project_icon
        .as_ref()
        .and_then(Option::as_ref)
        .map(conn_contract::to_json);
    let folder = std::path::Path::new(&project.workspace_root).file_name();
    project.title == GENERAL_TITLE
        || icon.is_some_and(|icon| icon["name"] == GENERAL_ICON)
        || folder.is_some_and(|folder| folder == GENERAL_FOLDER)
}

impl ConnMacApp {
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

    /// Opens General on the fleet's primary agent Node, whatever thread is selected and whether
    /// that Node is connected or not: the draft says what is wrong with it and offers the other
    /// machines, and nothing starts anywhere else. Only with Orbit off, or without a primary
    /// agent, General opens on the primary connection. The task ends with the draft's id once
    /// its General project is known or can't be asked for now.
    pub(crate) fn start_general_draft(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) -> gpui_kit::Task<Option<String>> {
        if let Some(agent) = self.agent_machine() {
            let id = self.open_general_draft_on(agent, window, cx);
            if !self.draft.as_ref().is_some_and(|d| d.scratch_requested) {
                return gpui_kit::Task::ready(Some(id));
            }
            let (asked, answered) = futures::channel::oneshot::channel::<()>();
            self.scratch_waiters.push((id.clone(), asked));
            return cx.spawn(async move |_, _| {
                // The lookup drops its end when it finished, found or not.
                let _ = answered.await;
                Some(id)
            });
        }
        if let Some(project_id) = self.general_project_on(None) {
            let id = self.open_project_draft(project_id, window, cx);
            self.await_fleet_agent(cx);
            return gpui_kit::Task::ready(Some(id));
        }
        let Some(connection) = self.connection.clone() else {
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
            let result = super::draft_machine::ensure_scratch(&connection).await;
            this.update(cx, |app, cx| {
                if app.connection_gen != generation
                    || app.layout.selected_thread_id != previous_thread
                    || app.draft.as_ref().map(|d| &d.draft_id) != previous_draft.as_ref()
                {
                    return None;
                }
                match result {
                    Ok(project_id) => {
                        app.record_scratch(project_id.clone(), None);
                        let id = app.open_project_draft(project_id, None, cx);
                        app.await_fleet_agent(cx);
                        if let Some(window) = window {
                            let chat = app.chat.clone();
                            let _ = window.update(cx, |_, window, cx| {
                                chat.update(cx, |chat, cx| chat.focus_composer(window, cx))
                            });
                        }
                        Some(id)
                    }
                    Err(err) => {
                        app.chat.update(cx, |chat, cx| {
                            chat.set_error(
                                Some(format!("Could not open a General thread. {err}")),
                                cx,
                            )
                        });
                        None
                    }
                }
            })
            .ok()
            .flatten()
        })
    }

    /// New thread from an open thread's header, which names Conn project `project_id`: a draft
    /// there, or for a General thread a fresh General draft on the fleet's agent, whichever
    /// machine the thread is on.
    pub(crate) fn start_draft_beside_thread(
        &mut self,
        project_id: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let environment = match self.layout.selected_thread_id.as_deref() {
            Some(thread_id) => self.linked_environment_of_thread(thread_id),
            None => self.linked_environment_of_project(&project_id),
        }
        .map(str::to_owned);
        if self.is_general_project(environment.as_deref(), &project_id) {
            self.start_general_draft(Some(window), cx).detach();
        } else {
            self.open_draft_beside(project_id, environment.as_deref(), Some(window), cx);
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
        let environment = self
            .linked_environment_of_project(&project_id)
            .map(str::to_owned);
        let fresh = self.new_draft_session(project_id, environment, cx);
        self.park_active_draft();
        let session = self
            .drafts
            .take_for_project(&project_key)
            .unwrap_or_else(|| {
                self.drafts.map(&project_key, &fresh.draft_id);
                fresh
            });
        let id = session.draft_id.clone();
        self.activate_draft(session, window, cx);
        id
    }

    /// A new draft in `project_id` on `environment` (`None`: the primary one) with the project's
    /// model and modes (its default model, else its latest thread's, else the composer's when it
    /// shows that same environment), unmapped and not yet shown.
    pub(super) fn new_draft_session(
        &self,
        project_id: String,
        environment: Option<String>,
        cx: &App,
    ) -> DraftThreadState {
        let environment = environment.as_deref();
        let template = self
            .shell
            .threads_for_project(&project_id)
            .find(|t| self.linked_environment_of_thread(&t.id) == environment);
        // Another server's model is no choice here: its instances have the same names.
        let shown = || {
            (self.context_environment().as_deref() == environment
                && self.chat_shows_environment(environment))
            .then(|| self.chat.read(cx).current_model_selection(cx))
            .flatten()
            .map(|(instance, slug, options)| (Some(instance), Some(slug), options))
        };
        let (model_instance_id, model_slug, model_options) = self
            .project_model(&project_id, environment)
            .or_else(shown)
            .unwrap_or_default();
        let runtime_mode = template
            .map(|t| conn_contract::to_json(&t.runtime_mode))
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "full-access".to_owned());
        let interaction_mode = template
            .filter(|_| {
                !self.is_scratch_project_in_environment(
                    environment,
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
            draft_id: new_draft_id(),
            environment_id: self.environment_id(),
            project_id,
            machine: None,
            home: None,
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
            machine_pick: 0,
            scratch_requested: false,
            awaits_fleet: false,
            unproven_project: false,
            launching: false,
            launching_timeline: None,
        }
    }

    /// Shows `session` as the open draft: the chat card switches to it and the sidebar row of
    /// the draft it replaced comes back from the parked set.
    pub(super) fn activate_draft(
        &mut self,
        mut session: DraftThreadState,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        self.layout.selected_project_id =
            Some(session.project_id.clone()).filter(|id| !id.is_empty());
        self.leave_unlisted_thread(None);
        self.layout.selected_thread_id = None;
        let frozen = self.sidebar_row_of_opening_draft(&session, cx);
        self.drafts.set_frozen_active(frozen);
        if session.machine.is_none() && session.home.is_none() {
            session.home = self.project_home(&session.project_id);
        }
        let machine = session.machine.as_ref().map(|m| m.server_id.clone());
        self.draft = Some(session);
        self.machine_problem = None;
        self.chat.update(cx, |chat, cx| chat.set_error(None, cx));
        if let Some(machine) = machine {
            self.connect_for_draft(&machine, cx);
        }
        self.sync_chat(cx);
        self.advance_draft_machine(cx);
        if let Some(window) = window {
            self.chat
                .update(cx, |chat, cx| chat.focus_composer(window, cx));
        }
        self.settle_drafts(cx);
        cx.notify();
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
            self.activate_draft(session, window, cx);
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
        // A General draft shows before its machine lists (or named) the General project.
        let general: HashSet<&str> = self
            .drafts
            .iter()
            .chain(self.draft.as_ref())
            .filter(|draft| draft.machine.is_some())
            .map(|draft| draft.project_id.as_str())
            .collect();
        conn_state::sidebar_draft_rows(rows, |project_id| {
            (self.shell.project(project_id).is_some() || general.contains(project_id))
                && crate::sidebar::thread_list::project_in_scope(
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
    pub(super) fn flush_drafts_sync(&mut self, cx: &mut Context<'_, Self>) -> bool {
        self.settle_drafts_inner(true, cx)
    }

    /// Whether the drafts are on disk, for a `sync_write`.
    fn settle_drafts_inner(&mut self, sync_write: bool, cx: &mut Context<'_, Self>) -> bool {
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
            return true;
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
            return false;
        };
        // A background write can have failed after it was noted here, so a flush writes anyway.
        if !sync_write && self.saved_drafts_json.as_deref() == Some(json.as_str()) {
            return true;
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
                return true;
            }
            match conn_ui::prefs::write_private_file(path, &json) {
                Ok(()) => {
                    self.saved_drafts_json = Some(json);
                    true
                }
                Err(err) => {
                    eprintln!("drafts: could not save {}: {err}", path.display());
                    false
                }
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
            true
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

    /// Whether `environment`'s server has said which folder is General's, now or when its shell
    /// was saved.
    pub(super) fn general_is_known(&self, environment: Option<&str>) -> bool {
        match environment {
            Some(environment) => {
                self.linked_scratch_known(environment)
                    || self
                        .linked_server_config(environment)
                        .is_some_and(conn_state::providers::ServerConfigState::is_loaded)
            }
            None => self.scratch_workspace_root.is_some() || self.server_config.is_loaded(),
        }
    }

    /// `project_id` as `environment` itself lists it; another machine can hold the same id.
    pub(super) fn project_on(
        &self,
        environment: Option<&str>,
        project_id: &str,
    ) -> Option<&conn_state::ProjectShell> {
        match environment {
            Some(environment) => self
                .linked
                .shell_for_cache(environment)?
                .project(project_id),
            None => self.shell.project(project_id),
        }
    }

    /// Whether `project_id` is General in `environment`, to tell where New thread goes. Before that
    /// environment's server named General or its folder (its config can be slower than its shell, and
    /// a shell saved by an older version lacks it), what the server gave the project decides
    /// ([`looks_like_general`]). Nothing launches into a project on those looks.
    pub(super) fn is_general_project(&self, environment: Option<&str>, project_id: &str) -> bool {
        if self.is_scratch_project_in_environment(environment, project_id, None) {
            return true;
        }
        let named = match environment {
            Some(environment) => self.linked_scratch_known(environment),
            None => self.scratch_workspace_root.is_some() || self.scratch_project_id.is_some(),
        };
        !named
            && self
                .project_on(environment, project_id)
                .is_some_and(looks_like_general)
    }

    /// Opens `project_id`'s draft for New thread beside a thread of `environment`. While that
    /// environment has not said which project is General, this one is unproven: the draft waits
    /// with its launch, and goes to the fleet's agent if it turns out to be General
    /// ([`Self::advance_draft_machine`]).
    pub(super) fn open_draft_beside(
        &mut self,
        project_id: String,
        environment: Option<&str>,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        let unproven = !self.general_is_known(environment);
        self.open_project_draft(project_id, window, cx);
        if let Some(draft) = self.draft.as_mut().filter(|d| d.machine.is_none()) {
            draft.unproven_project = unproven;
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

    /// Gives a refused launch back to its draft, text and files, and says why.
    fn refuse_launch(
        &mut self,
        draft: &DraftThreadState,
        message: String,
        text: String,
        attachments: Vec<conn_contract::ChatAttachment>,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        let server = self
            .context_server_url(self.linked_environment_of_draft(draft).as_deref())
            .map(str::to_owned);
        self.chat.update(cx, |chat, cx| {
            chat.set_error(Some(message), cx);
            chat.return_unsent_to_draft(&draft.draft_id, text, attachments, server, window, cx);
        });
        self.sync_machine_picker(cx);
    }

    /// The model `draft` launches with: its own choice, else what the composer shows from the
    /// same environment, else the project's. Never a model of another server.
    fn launch_model(
        &self,
        draft: &DraftThreadState,
        environment: Option<&str>,
        cx: &App,
    ) -> Option<serde_json::Value> {
        let shown = || {
            self.chat_shows_environment(environment)
                .then(|| self.chat.read(cx).current_model_selection(cx))
                .flatten()
        };
        let chosen = draft
            .model_instance_id
            .clone()
            .zip(draft.model_slug.clone())
            .map(|(instance, slug)| (instance, slug, draft.model_options.clone()));
        let project = || {
            let (instance, slug, options) = self.project_model(&draft.project_id, environment)?;
            Some((instance?, slug?, options))
        };
        if let Some((instance, slug, options)) = chosen.or_else(shown).or_else(project) {
            let mut model = serde_json::Map::new();
            model.insert("instanceId".to_owned(), serde_json::json!(instance));
            model.insert("model".to_owned(), serde_json::json!(slug));
            if let Some(options) = options.filter(|options| !options.is_empty()) {
                model.insert(
                    "options".to_owned(),
                    conn_state::providers::model_options_to_json(&options),
                );
            }
            return Some(serde_json::Value::Object(model));
        }
        self.shell
            .threads
            .iter()
            .find(|thread| self.linked_environment_of_thread(&thread.id) == environment)
            .map(|thread| conn_contract::to_json(&thread.model_selection))
    }

    /// Launches the draft thread with `text` and `attachments` as its first message, on the
    /// machine the draft is on or not at all ([`Self::draft_launch_target`]).
    pub(super) fn launch_draft(
        &mut self,
        text: String,
        attachments: Vec<conn_contract::ChatAttachment>,
        window: Option<&mut Window>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(draft) = self.draft.clone() else {
            return;
        };
        if draft.launching {
            return;
        }
        let LaunchTarget {
            environment,
            connection,
        } = match self.draft_launch_target(&draft) {
            Ok(target) => target,
            Err(message) => {
                self.refuse_launch(&draft, message.clone(), text, attachments, window, cx);
                if let Some(machine) = &draft.machine {
                    // Goes once the machine is there again; a machine that was only not
                    // connected yet is asked now.
                    self.machine_problem = Some(message);
                    self.connect_for_draft(&machine.server_id, cx);
                    self.sync_machine_picker(cx);
                } else if draft.awaits_fleet && self.orbit.fleet_pending {
                    self.refresh_orbit_fleet(cx);
                }
                return;
            }
        };
        let Some(model_json) = self.launch_model(&draft, environment.as_deref(), cx) else {
            let message = match &draft.machine {
                Some(machine) => format!(
                    "Pick a model for {} before creating a thread. Its models may still be loading.",
                    machine.label
                ),
                None => "Pick a model in the composer before creating a thread.".to_owned(),
            };
            self.refuse_launch(&draft, message, text, attachments, window, cx);
            return;
        };
        let project_id = draft.project_id.clone();
        let draft_id = draft.draft_id.clone();
        let draft_owner = self.panel_owner_of_draft(&draft);
        let server = self
            .context_server_url(environment.as_deref())
            .map(str::to_owned);
        let machine = draft.machine.clone();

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
        // The draft's pins carry this same `sourceDraftId`: Conn Server moves them onto the new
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
        let fallback_text = text;
        let fallback_attachments = attachments;
        let launch_window = window.map(|w| w.window_handle());
        cx.spawn(async move |this, cx| {
            let mut project_id = project_id;
            let general = if project_id.is_empty() {
                // Sent before the machine named its General project: ask it now, on the same
                // connection.
                super::draft_machine::ensure_scratch(&connection)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            };
            let result = match general {
                Ok(found) => {
                    if let Some(found) = found {
                        payload["projectId"] = serde_json::Value::String(found.clone());
                        project_id = found;
                        let _ = this.update(cx, |app, _| {
                            if app.connection_gen == generation {
                                app.record_scratch(project_id.clone(), environment.clone());
                                app.name_launching_general(&draft_id, &project_id);
                            }
                        });
                    }
                    connection
                        .call_json("orchestration.launchThread", payload)
                        .await
                }
                Err(err) => Err(err),
            };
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
                            app.record_launched_thread(&final_thread_id, environment.as_deref());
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
                        app.chat.update(cx, |chat, cx| chat.set_error(None, cx));
                        app.sync_chat(cx);
                        app.settle_drafts(cx);
                        cx.notify();
                    }
                    Err(err) => {
                        let msg = super::draft_machine::redact_credentials(
                            &crate::commands::format_client_error(&err),
                        );
                        eprintln!("new thread: launchThread failed: {msg}");
                        let message = match &machine {
                            Some(machine) => {
                                format!("Could not create thread on {}: {msg}", machine.label)
                            }
                            None => format!("Could not create thread: {msg}"),
                        };
                        let was_open = app.draft.as_ref().is_some_and(|d| d.draft_id == draft_id);
                        if let Some(active_draft) = app.draft.as_mut().filter(|_| was_open) {
                            active_draft.launching = false;
                            active_draft.launching_timeline = None;
                            app.drafts.set_frozen_active(None);
                        } else if let Some(parked) = app.drafts.get_mut(&draft_id) {
                            parked.launching = false;
                            parked.launching_timeline = None;
                        }
                        app.chat.update(cx, |chat, cx| {
                            chat.set_error(Some(message), cx);
                        });
                        // The message goes back to the draft it was sent from, shown or not.
                        let chat = app.chat.clone();
                        let restore = fallback_text.clone();
                        let files = fallback_attachments.clone();
                        match launch_window.filter(|_| was_open) {
                            Some(win) => {
                                let _ = win.update(cx, |_, window, cx| {
                                    chat.update(cx, |c, cx| {
                                        c.return_unsent_to_draft(
                                            &draft_id,
                                            restore,
                                            files,
                                            server,
                                            Some(window),
                                            cx,
                                        );
                                    });
                                });
                            }
                            None => chat.update(cx, |c, cx| {
                                c.return_unsent_to_draft(
                                    &draft_id, restore, files, server, None, cx,
                                );
                            }),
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

    /// A launching draft learned its machine's General project.
    fn name_launching_general(&mut self, draft_id: &str, project_id: &str) {
        let draft = match self.draft.as_mut().filter(|d| d.draft_id == draft_id) {
            Some(open) => Some(open),
            None => self.drafts.get_mut(draft_id),
        };
        if let Some(draft) = draft {
            draft.project_id = project_id.to_owned();
        }
    }

    /// The General draft just opened on the primary connection follows the fleet's agent once
    /// Orbit names it: at once when it did meanwhile, not at all when it named none.
    /// While Orbit has not listed the fleet, this asks it again.
    fn await_fleet_agent(&mut self, cx: &mut Context<'_, Self>) {
        if self.orbit.fleet_pending {
            self.refresh_orbit_fleet(cx);
        }
        if let Some(draft) = self.draft.as_mut().filter(|d| d.machine.is_none()) {
            draft.awaits_fleet = true;
        }
        self.advance_draft_machine(cx);
    }
}
