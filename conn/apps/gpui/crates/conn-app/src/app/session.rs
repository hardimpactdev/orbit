//! Debounced screen-state persistence (`session_state.json`), periodic bundle update checks,
//! and clean state-flushed restart when the user clicks the sidebar update button.
//!
//! Beside the layout, a session keeps the live view: reading positions (`history.rs`), the
//! sidebar scroll, the composer selection and which surface has the keyboard. None of them is
//! observed: they are read whenever a snapshot is taken (a debounced save, the restart flush, the
//! quit hook), so scrolling never writes to disk. Focus needs the window, so it is read where one
//! is at hand and the last reading is kept.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use conn_state::{PanelSurface, RightPanelTab};
use gpui_kit::{AnyWindowHandle, App, Context, Focusable as _, Task, Window, point, px};

use super::ConnMacApp;
use crate::session_state::{
    FocusedSurface, SESSION_STATE_VERSION, SavedSelection, SavedWindowBounds, SessionState,
    capture_window_bounds, sidebar_scroll_to_save,
};
use crate::update_check::UPDATE_CHECK_INTERVAL;
#[cfg(not(test))]
use crate::update_check::spawn_relaunch_after_exit;

/// Debounce delay so window dragging/resizing coalesces into a single atomic disk write.
const SESSION_SAVE_DELAY: Duration = Duration::from_millis(350);

/// Serializes writes to `session_state.json` (which share a fixed `.json.tmp` staging file)
/// across debounced background writes, synchronous restart flushes, and quit hooks.
static SESSION_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// Takes the next generation of one app's writes ([`SessionSaves::write_gen`]).
fn next_session_write_gen(write_gen: &AtomicU64) -> u64 {
    write_gen.fetch_add(1, Ordering::AcqRel) + 1
}

/// Writes `snapshot` to `path` under [`SESSION_WRITE_LOCK`] iff `generation` is still the latest
/// write its app scheduled in `write_gen`, preventing stale background tasks from overwriting
/// newer flushes or racing on the `.json.tmp` staging file.
fn write_session_state_serialized(
    write_gen: &AtomicU64,
    path: &Path,
    snapshot: &SessionState,
    generation: u64,
) -> std::io::Result<bool> {
    let _guard = SESSION_WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if write_gen.load(Ordering::Acquire) != generation {
        return Ok(false);
    }
    snapshot.save_to(path)?;
    Ok(true)
}

/// Waits for any in-flight serialized session write to finish releasing [`SESSION_WRITE_LOCK`].
fn drain_session_write_lock() {
    let _guard = SESSION_WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
}

/// The saved sidebar scroll, composer selection and focus, waiting for the restored thread.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PendingView {
    sidebar_scroll_y: Option<f32>,
    selection: Option<SavedSelection>,
    focus: Option<FocusedSurface>,
}

/// Coalesced background saver for `session_state.json`.
#[derive(Default)]
pub(super) struct SessionSaves {
    pub(super) path: Option<PathBuf>,
    /// The latest write this app scheduled. Per app, so another app in the process (tests run many
    /// at once) never makes this one's write stale.
    write_gen: Arc<AtomicU64>,
    /// The last background write failed, so [`Self::last_written`] is not on disk.
    write_failed: Arc<AtomicBool>,
    /// Last snapshot written to disk (or loaded from disk at startup).
    pub(super) last_written: Option<SessionState>,
    /// Last snapshot already queued for the pending timer, so unchanged state is a zero-cost no-op.
    last_scheduled: Option<SessionState>,
    /// Latest window bounds observed via `observe_window_bounds`.
    pub(super) latest_window: Option<SavedWindowBounds>,
    /// What had the keyboard when a window was last at hand ([`ConnMacApp::capture_live_focus`]).
    latest_focus: Option<FocusedSurface>,
    /// The loaded session's view until [`ConnMacApp::apply_restored_view`] settles it.
    pending_view: Option<PendingView>,
    /// The main window, to read the focus in the quit hook.
    window: Option<AnyWindowHandle>,
    scheduled: Option<Task<()>>,
    pub(super) quitting: bool,
}

impl SessionSaves {
    pub(super) fn new(
        path: Option<PathBuf>,
        loaded: &SessionState,
        window: Option<AnyWindowHandle>,
    ) -> Self {
        let initial_window = loaded.window.clone();
        let pending_view = PendingView {
            sidebar_scroll_y: loaded.sidebar_scroll_y,
            selection: loaded.composer_selection.clone(),
            focus: loaded.focused_surface,
        };
        let has_view = pending_view.sidebar_scroll_y.is_some()
            || pending_view.selection.is_some()
            || pending_view.focus.is_some();
        Self {
            path,
            write_gen: Arc::default(),
            write_failed: Arc::default(),
            last_written: Some(loaded.clone()),
            last_scheduled: Some(loaded.clone()),
            latest_window: initial_window,
            latest_focus: None,
            pending_view: has_view.then_some(pending_view),
            window,
            scheduled: None,
            quitting: false,
        }
    }

    /// Takes `saved` as what is on disk: an update handover's outgoing app wrote it last.
    pub(super) fn adopt_written(&mut self, saved: SessionState) {
        self.latest_window = saved.window.clone();
        self.last_written = Some(saved.clone());
        self.last_scheduled = Some(saved);
    }

    /// Drops the loaded session's view: an update handover applies the live one instead.
    pub(super) fn drop_pending_view(&mut self) {
        self.pending_view = None;
    }
}

/// Schedules the relaunch of the updated bundle once this process exits.
#[cfg(not(test))]
fn relaunch_after_exit(install_path: &Path, pid: u32) -> std::io::Result<()> {
    spawn_relaunch_after_exit(install_path, pid)
}

#[cfg(test)]
thread_local! {
    /// What a test's relaunch reports: tests never spawn the real relaunch helper.
    pub(crate) static RELAUNCH_SUCCEEDS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

#[cfg(test)]
fn relaunch_after_exit(_install_path: &Path, _pid: u32) -> std::io::Result<()> {
    if RELAUNCH_SUCCEEDS.with(std::cell::Cell::get) {
        Ok(())
    } else {
        Err(std::io::Error::other("no relaunch in this test"))
    }
}

impl ConnMacApp {
    /// Builds the current [`SessionState`] snapshot to persist on disk.
    pub(super) fn current_session_state(&self, cx: &App) -> SessionState {
        // Preserve any pending launch-time selection while waiting for the first live server sync
        // so resizing the window before sync completes never clobbers the saved thread id.
        let selected_thread_id = if self.connection.is_some() || self.user_selected_thread {
            self.layout
                .selected_thread_id
                .clone()
                .or_else(|| self.pending_restore_thread_id.clone())
        } else {
            self.pending_restore_thread_id.clone()
        };
        let selected_project_id = if self.connection.is_some() || self.user_selected_thread {
            self.layout.selected_project_id.clone()
        } else {
            self.session_saves
                .last_written
                .as_ref()
                .and_then(|s| s.selected_project_id.clone())
        };

        let (right_panel_open, right_panel_tab, right_panel_file) =
            if let Some(pending) = &self.pending_restore_right_panel {
                (pending.open, pending.tab.clone(), pending.file_path.clone())
            } else {
                let active = self.right_panel_tabs.active();
                let tab = active.map(PanelSurface::kind).or_else(|| {
                    self.layout
                        .right_panel_open
                        .then(|| self.layout.right_panel_tab.clone())
                });
                let file = active.and_then(|surface| match surface {
                    PanelSurface::File(path) => Some(path.clone()),
                    PanelSurface::Kind(_)
                    | PanelSurface::Browser(_)
                    | PanelSurface::OrbitDocument(_) => None,
                });
                // Avoid saving `RightPanelTab::File` without its file path.
                let tab = if matches!(tab, Some(RightPanelTab::File)) && file.is_none() {
                    Some(RightPanelTab::Files)
                } else {
                    tab
                };
                (self.layout.right_panel_open, tab, file)
            };

        SessionState {
            version: SESSION_STATE_VERSION,
            selected_thread_id,
            selected_project_id,
            sidebar_open: Some(self.layout.sidebar_open),
            right_panel_open,
            right_panel_tab,
            right_panel_file,
            window: self.session_saves.latest_window.clone(),
            reading_positions: self.saved_reading_positions(cx),
            sidebar_scroll_y: self.saved_sidebar_scroll_y(),
            composer_selection: self.saved_composer_selection(cx),
            focused_surface: self
                .session_saves
                .pending_view
                .as_ref()
                .map_or(self.session_saves.latest_focus, |pending| pending.focus),
        }
    }

    /// The sidebar scroll to save: the restored one until it applies, then the live offset.
    fn saved_sidebar_scroll_y(&self) -> Option<f32> {
        if let Some(pending) = &self.session_saves.pending_view {
            return pending.sidebar_scroll_y;
        }
        sidebar_scroll_to_save(f32::from(self.sidebar_tree.scroll().offset().y))
    }

    /// The restored selection until it settles, then the shown thread draft's.
    fn saved_composer_selection(&self, cx: &App) -> Option<SavedSelection> {
        if let Some(pending) = &self.session_saves.pending_view {
            return pending.selection.clone();
        }
        let (thread_id, range) = self.chat.read(cx).saved_composer_selection(cx)?;
        Some(SavedSelection {
            environment: self.thread_env(&thread_id).unwrap_or_default().to_owned(),
            thread_id,
            start: range.start,
            end: range.end,
        })
    }

    /// The surface that has the keyboard in `window`, among those a session restores.
    fn live_focused_surface(&self, window: &Window, cx: &App) -> Option<FocusedSurface> {
        let terminal = self.right_panel.read(cx).terminal_entity();
        if terminal.focus_handle(cx).contains_focused(window, cx) {
            Some(FocusedSurface::Terminal)
        } else if self.chat.read(cx).spike_input_focused(window, cx) {
            Some(FocusedSurface::Composer)
        } else {
            None
        }
    }

    /// Reads what has the keyboard now, for the next snapshot. A restore still waiting keeps
    /// its saved focus.
    pub(super) fn capture_live_focus(&mut self, window: &Window, cx: &App) {
        if self.session_saves.pending_view.is_none() {
            self.session_saves.latest_focus = self.live_focused_surface(window, cx);
        }
    }

    /// Restores the saved view once the startup selection settled and a thread shows. What the
    /// user did first wins: a thread they opened drops it all, a sidebar they scrolled keeps its
    /// scroll, a control they focused keeps the keyboard. The selection goes only to the saved
    /// thread of the saved environment. Runs as the root renders, before the sidebar lays out, so
    /// the offset is clamped to its real content.
    pub(super) fn apply_restored_view(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        // The new copy of an update handover waits for the outgoing app's live view, and must not
        // move the keyboard behind its concealed window.
        if self.session_saves.pending_view.is_none() || crate::handover::waiting() {
            return;
        }
        if self.user_selected_thread {
            self.session_saves.pending_view = None;
            return;
        }
        // A live shell has synchronized and resolved the saved thread, or the offline fixture
        // is all there will be. The fixture shown while Orbit may still connect waits.
        let settled = if self.shell.synchronized {
            self.pending_restore_thread_id.is_none()
        } else {
            self.offline_demo
        };
        if !settled || self.layout.selected_thread_id.is_none() {
            return;
        }
        let Some(view) = self.session_saves.pending_view.take() else {
            return;
        };
        if let Some(selection) = view.selection {
            self.restore_saved_selection(selection, cx);
        }
        let scrolled = self.sidebar_tree.scroll().offset().y != px(0.0);
        let focused = window
            .focused(cx)
            .is_some_and(|handle| handle != self.focus_handle);
        let scroll = view.sidebar_scroll_y.filter(|_| !scrolled);
        let focus = view.focus.filter(|_| !focused);
        self.apply_view_state(scroll, focus, window, cx);
        if focused {
            self.capture_live_focus(window, cx);
        }
    }

    /// Restores a saved composer selection, only in the saved thread of the saved environment
    /// when it shows.
    pub(super) fn restore_saved_selection(
        &mut self,
        selection: SavedSelection,
        cx: &mut Context<'_, Self>,
    ) {
        if self.layout.selected_thread_id.as_deref() != Some(selection.thread_id.as_str())
            || self.thread_env(&selection.thread_id).unwrap_or_default() != selection.environment
        {
            return;
        }
        self.chat.update(cx, |chat, cx| {
            chat.restore_composer_selection(
                &selection.thread_id,
                selection.start..selection.end,
                cx,
            );
        });
    }

    /// Scrolls the sidebar to `sidebar_scroll_y` and gives the keyboard to `focus` where it shows.
    /// Focus moves only inside the window; it never activates the app.
    pub(super) fn apply_view_state(
        &mut self,
        sidebar_scroll_y: Option<f32>,
        focus: Option<FocusedSurface>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(y) = sidebar_scroll_y.filter(|y| y.is_finite()) {
            let scroll = self.sidebar_tree.scroll();
            // The sidebar's next prepaint clamps this to its content.
            scroll.set_offset(point(scroll.offset().x, px(y.min(0.0))));
            self.regions.sidebar.update(cx, |_, cx| cx.notify());
        }
        let applied = match focus {
            Some(FocusedSurface::Composer)
                if self.layout.selected_thread_id.is_some() || self.draft.is_some() =>
            {
                self.chat
                    .update(cx, |chat, cx| chat.focus_composer(window, cx));
                focus
            }
            Some(FocusedSurface::Terminal) if self.terminal_shows() => {
                let terminal = self.right_panel.read(cx).terminal_entity();
                terminal.update(cx, |terminal, cx| terminal.focus(window, cx));
                focus
            }
            _ => None,
        };
        self.session_saves.latest_focus = applied;
    }

    /// Whether the terminal is on screen: in the drawer or as the right panel's tab.
    fn terminal_shows(&self) -> bool {
        self.terminal_drawer_open
            || self.layout.right_panel_open
                && self.layout.right_panel_tab == RightPanelTab::Terminal
    }

    /// Records live window bounds changes (move, resize, fullscreen) and schedules a debounced
    /// save so dragging never spams disk.
    pub(super) fn record_window_bounds(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.capture_live_focus(window, cx);
        let captured = capture_window_bounds(window, cx);
        if self.session_saves.latest_window.as_ref() == Some(&captured) {
            return;
        }
        self.session_saves.latest_window = Some(captured);
        self.schedule_session_state_save(cx);
    }

    /// Schedules a debounced background save of `session_state.json` when the current state
    /// differs from the last written/scheduled snapshot.
    pub(super) fn schedule_session_state_save(&mut self, cx: &mut Context<'_, Self>) {
        if self.session_saves.path.is_none()
            || self.session_saves.quitting
            || !crate::handover::saves_allowed()
        {
            return;
        }
        let snapshot = self.current_session_state(cx);
        if self.session_saves.last_scheduled.as_ref() == Some(&snapshot) {
            return;
        }
        self.session_saves.last_scheduled = Some(snapshot);
        self.session_saves.scheduled = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SESSION_SAVE_DELAY).await;
            let _ = this.update(cx, |app, cx| app.flush_session_state_async(cx));
        }));
    }

    fn flush_session_state_async(&mut self, cx: &mut Context<'_, Self>) {
        self.session_saves.scheduled = None;
        let Some(path) = self.session_saves.path.clone() else {
            return;
        };
        if self.session_saves.quitting || !crate::handover::saves_allowed() {
            return;
        }
        let snapshot = self.current_session_state(cx);
        if self.session_saves.last_written.as_ref() == Some(&snapshot) {
            return;
        }
        let written = snapshot.clone();
        let write_gen = Arc::clone(&self.session_saves.write_gen);
        let write_failed = Arc::clone(&self.session_saves.write_failed);
        let generation = next_session_write_gen(&write_gen);
        cx.background_executor()
            .spawn(async move {
                match write_session_state_serialized(&write_gen, &path, &snapshot, generation) {
                    Ok(landed) if landed => write_failed.store(false, Ordering::Release),
                    Ok(_) => {}
                    Err(err) => {
                        write_failed.store(true, Ordering::Release);
                        eprintln!("session_state: could not save {}: {err}", path.display());
                    }
                }
            })
            .detach();
        self.session_saves.last_written = Some(written.clone());
        self.session_saves.last_scheduled = Some(written);
    }

    /// Captures window bounds and focus (if a window is provided) and writes
    /// `session_state.json` synchronously right now. Used before restarting for an update so the
    /// relaunched process sees the exact latest screen state. Whether it is on disk.
    pub(super) fn flush_session_state_now(&mut self, window: Option<&Window>, cx: &App) -> bool {
        self.session_saves.scheduled = None;
        if let Some(window) = window {
            self.session_saves.latest_window = Some(capture_window_bounds(window, cx));
            self.capture_live_focus(window, cx);
        }
        let Some(path) = self
            .session_saves
            .path
            .clone()
            .filter(|_| crate::handover::saves_allowed())
        else {
            return true;
        };
        let snapshot = self.current_session_state(cx);
        if self.session_saves.last_written.as_ref() == Some(&snapshot) {
            // Ensure any in-flight background write for this snapshot has finished renaming.
            drain_session_write_lock();
            if !self.session_saves.write_failed.load(Ordering::Acquire) {
                return true;
            }
        }
        let write_gen = &self.session_saves.write_gen;
        let generation = next_session_write_gen(write_gen);
        match write_session_state_serialized(write_gen, &path, &snapshot, generation) {
            Ok(true) => {
                self.session_saves
                    .write_failed
                    .store(false, Ordering::Release);
                self.session_saves.last_written = Some(snapshot.clone());
                self.session_saves.last_scheduled = Some(snapshot);
                true
            }
            Ok(false) => true,
            Err(err) => {
                eprintln!("session_state: could not save {}: {err}", path.display());
                false
            }
        }
    }

    /// Quit hook future that flushes `session_state.json` if it differs from what is on disk.
    /// The main window is still open while quit hooks run, so the focus is read fresh.
    pub(super) fn session_state_on_quit(
        &mut self,
        cx: &mut Context<'_, Self>,
    ) -> impl std::future::Future<Output = ()> + use<> {
        self.session_saves.quitting = true;
        self.session_saves.scheduled = None;
        if let Some(handle) = self.session_saves.window {
            let _ = handle.update(cx, |_, window, cx| self.capture_live_focus(window, cx));
        }
        // After an update handover the new copy owns the file; a guest has nothing to write.
        let path = self
            .session_saves
            .path
            .clone()
            .filter(|_| crate::handover::saves_allowed());
        let latest = path.as_ref().map(|_| self.current_session_state(cx));
        let written = self.session_saves.last_written.clone();
        let write_gen = Arc::clone(&self.session_saves.write_gen);
        let generation = (path.is_some() && written.as_ref() != latest.as_ref())
            .then(|| next_session_write_gen(&write_gen));
        async move {
            let (Some(path), Some(latest)) = (path, latest) else {
                return;
            };
            if let Some(generation) = generation {
                if let Err(err) =
                    write_session_state_serialized(&write_gen, &path, &latest, generation)
                {
                    eprintln!("session_state: could not save {}: {err}", path.display());
                }
            } else {
                // Ensure any in-flight background write finishes before process exit.
                drain_session_write_lock();
            }
        }
    }

    /// Periodically checks `<install_path>/Contents/Info.plist` off the UI thread when running
    /// from a commit-stamped macOS `.app` bundle.
    pub(super) fn start_update_check_poll(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        let Some(running_bundle) = self.running_bundle.clone() else {
            return;
        };
        let task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(UPDATE_CHECK_INTERVAL).await;
                let probe_bundle = running_bundle.clone();
                let next_update = cx
                    .background_executor()
                    .spawn(async move { probe_bundle.check_for_update() })
                    .await;
                let alive = this.update_in(cx, |app, window, cx| {
                    if app.available_update != next_update {
                        app.available_update = next_update;
                        cx.notify();
                    }
                    // A compatible update pre-warms in the background (an exclusive app only),
                    // and a warm guest that no longer fits retires.
                    app.reconcile_prewarm(window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        self._update_check_task = Some(task);
        // Idle auto-reload swaps the installed update in by itself, on this device's opt-in.
        self.start_auto_reload_poll(window, cx);
    }

    /// Flushes all local screen/draft/sidebar/panel state immediately, spawns a clean detached
    /// relaunch of the updated `.app` bundle, and quits this process. The sidebar update button
    /// hands over invisibly instead ([`Self::click_update`]) where the window allows, and falls
    /// back to this.
    pub(crate) fn restart_for_update(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.session_saves.quitting {
            return;
        }
        let Some(install_path) = self
            .available_update
            .as_ref()
            .map(|u| u.install_path.clone())
            .or_else(|| self.running_bundle.as_ref().map(|b| b.install_path.clone()))
        else {
            return;
        };

        // Guard against double-click re-entry before flushing and spawning the relaunch helper.
        self.session_saves.quitting = true;

        // Flush every persisted state file synchronously before quitting so the relaunched
        // version restores the exact screen state. What is not on disk would be lost, so this copy
        // goes on instead.
        if !self.flush_all_state_now(Some(window), cx) {
            self.session_saves.quitting = false;
            self.handover.state = super::HandoverUiState::Idle;
            log::warn!("update_check: did not restart, as not all state could be saved");
            self.say_not_saved(window, cx);
            return;
        }

        // The updated Conn reattaches to this one's browser host: leave it running.
        self.host_quit_mode = crate::runtime_warmup::HostQuitMode::Detach;
        match relaunch_after_exit(&install_path, std::process::id()) {
            Ok(()) => {
                cx.quit();
            }
            Err(err) => {
                self.session_saves.quitting = false;
                // No relaunch: a later quit is an explicit one again.
                self.host_quit_mode = crate::runtime_warmup::HostQuitMode::Shutdown;
                eprintln!(
                    "update_check: could not schedule relaunch of {}: {err}",
                    install_path.display()
                );
            }
        }
    }

    /// Not all state could be saved, so the update waits and this copy goes on.
    pub(super) fn say_not_saved(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let answer = window.prompt(
            gpui_kit::PromptLevel::Warning,
            "Conn did not restart",
            Some(
                "Conn could not save its state to this Mac, so it did not restart for the \
                 update. Check that the disk has space, then try again.",
            ),
            &["OK"],
            cx,
        );
        cx.spawn(async move |_, _| {
            let _ = answer.await;
        })
        .detach();
        cx.notify();
    }

    /// How quitting will leave the browser host.
    #[cfg(test)]
    pub(crate) fn host_quit_mode(&self) -> crate::runtime_warmup::HostQuitMode {
        self.host_quit_mode
    }

    /// Quits, leaving the browser host the way `mode` says: [`HostQuitMode::Detach`] when the
    /// next Conn takes over (a completed handover), [`HostQuitMode::Shutdown`] for every
    /// explicit quit.
    ///
    /// [`HostQuitMode::Detach`]: crate::runtime_warmup::HostQuitMode::Detach
    /// [`HostQuitMode::Shutdown`]: crate::runtime_warmup::HostQuitMode::Shutdown
    pub(crate) fn quit_with_host(
        &mut self,
        mode: crate::runtime_warmup::HostQuitMode,
        cx: &mut gpui_kit::App,
    ) {
        self.host_quit_mode = mode;
        cx.quit();
    }

    #[cfg(test)]
    pub(crate) fn set_available_update_for_test(
        &mut self,
        update: Option<crate::update_check::AvailableUpdate>,
        cx: &mut Context<'_, Self>,
    ) {
        self.available_update = update;
        cx.notify();
    }
}

#[cfg(test)]
mod write_serialization_tests {
    use super::*;

    #[test]
    fn stale_generation_write_is_skipped_and_never_clobbers_newer_flush() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("session_state.json");

        let write_gen = AtomicU64::default();
        let stale_gen = next_session_write_gen(&write_gen);
        let newer_gen = next_session_write_gen(&write_gen);

        let stale = SessionState {
            selected_thread_id: Some("thread-stale".to_owned()),
            ..SessionState::default()
        };
        let newer = SessionState {
            selected_thread_id: Some("thread-newer".to_owned()),
            ..SessionState::default()
        };

        assert!(
            write_session_state_serialized(&write_gen, &path, &newer, newer_gen)
                .expect("newer write should succeed"),
            "latest generation must land on disk"
        );
        assert!(
            !write_session_state_serialized(&write_gen, &path, &stale, stale_gen)
                .expect("stale write check should not error"),
            "stale generation must be skipped"
        );

        let loaded = SessionState::load_from(&path);
        assert_eq!(
            loaded.selected_thread_id.as_deref(),
            Some("thread-newer"),
            "stale background write must never overwrite a newer flush"
        );
    }

    #[test]
    fn another_apps_save_never_makes_a_write_stale() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("session_state.json");
        let loaded = SessionState::default();
        let app = SessionSaves::new(Some(path.clone()), &loaded, None);
        let other = SessionSaves::new(None, &loaded, None);

        let generation = next_session_write_gen(&app.write_gen);
        next_session_write_gen(&other.write_gen);

        assert!(
            write_session_state_serialized(&app.write_gen, &path, &loaded, generation)
                .expect("write should succeed"),
            "a save another app scheduled in between must not drop this one"
        );
    }
}
