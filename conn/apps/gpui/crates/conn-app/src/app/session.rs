//! Debounced screen-state persistence (`session_state.json`), periodic bundle update checks,
//! and clean state-flushed restart when the user clicks the subtle "Update ready" header pill.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use conn_state::{PanelSurface, RightPanelTab};
use gpui_kit::{Context, Task, Window};

use super::ConnApp;
use crate::session_state::{
    SESSION_STATE_VERSION, SavedWindowBounds, SessionState, capture_window_bounds,
};
use crate::update_check::{UPDATE_CHECK_INTERVAL, spawn_relaunch_after_exit};

/// Debounce delay so window dragging/resizing coalesces into a single atomic disk write.
const SESSION_SAVE_DELAY: Duration = Duration::from_millis(350);

/// Serializes writes to `session_state.json` (which share a fixed `.json.tmp` staging file)
/// across debounced background writes, synchronous restart flushes, and quit hooks.
static SESSION_WRITE_GEN: AtomicU64 = AtomicU64::new(0);
static SESSION_WRITE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn next_session_write_gen() -> u64 {
    SESSION_WRITE_GEN.fetch_add(1, Ordering::AcqRel) + 1
}

/// Writes `snapshot` to `path` under [`SESSION_WRITE_LOCK`] iff `generation` is still the latest
/// scheduled write, preventing stale background tasks from overwriting newer flushes or racing on
/// the `.json.tmp` staging file.
fn write_session_state_serialized(
    path: &Path,
    snapshot: &SessionState,
    generation: u64,
) -> std::io::Result<bool> {
    let _guard = SESSION_WRITE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if SESSION_WRITE_GEN.load(Ordering::Acquire) != generation {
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

/// Coalesced background saver for `session_state.json`.
#[derive(Default)]
pub(super) struct SessionSaves {
    pub(super) path: Option<PathBuf>,
    /// Last snapshot written to disk (or loaded from disk at startup).
    pub(super) last_written: Option<SessionState>,
    /// Last snapshot already queued for the pending timer, so unchanged state is a zero-cost no-op.
    last_scheduled: Option<SessionState>,
    /// Latest window bounds observed via `observe_window_bounds`.
    pub(super) latest_window: Option<SavedWindowBounds>,
    scheduled: Option<Task<()>>,
    quitting: bool,
}

impl SessionSaves {
    pub(super) fn new(path: Option<PathBuf>, loaded: &SessionState) -> Self {
        let initial_window = loaded.window.clone();
        Self {
            path,
            last_written: Some(loaded.clone()),
            last_scheduled: Some(loaded.clone()),
            latest_window: initial_window,
            scheduled: None,
            quitting: false,
        }
    }
}

impl ConnApp {
    /// Builds the current [`SessionState`] snapshot to persist on disk.
    pub(super) fn current_session_state(&self) -> SessionState {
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
        }
    }

    /// Records live window bounds changes (move, resize, fullscreen) and schedules a debounced
    /// save so dragging never spams disk.
    pub(super) fn record_window_bounds(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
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
        if self.session_saves.path.is_none() || self.session_saves.quitting {
            return;
        }
        let snapshot = self.current_session_state();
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
        if self.session_saves.quitting {
            return;
        }
        let snapshot = self.current_session_state();
        if self.session_saves.last_written.as_ref() == Some(&snapshot) {
            return;
        }
        let written = snapshot.clone();
        let generation = next_session_write_gen();
        cx.background_executor()
            .spawn(async move {
                if let Err(err) = write_session_state_serialized(&path, &snapshot, generation) {
                    eprintln!("session_state: could not save {}: {err}", path.display());
                }
            })
            .detach();
        self.session_saves.last_written = Some(written.clone());
        self.session_saves.last_scheduled = Some(written);
    }

    /// Captures window bounds (if provided) and writes `session_state.json` synchronously right
    /// now. Used before restarting for an update so the relaunched process sees the exact latest
    /// screen state.
    pub(super) fn flush_session_state_now(&mut self, window: Option<&Window>, cx: &gpui_kit::App) {
        self.session_saves.scheduled = None;
        if let Some(window) = window {
            self.session_saves.latest_window = Some(capture_window_bounds(window, cx));
        }
        let Some(path) = self.session_saves.path.clone() else {
            return;
        };
        let snapshot = self.current_session_state();
        if self.session_saves.last_written.as_ref() == Some(&snapshot) {
            // Ensure any in-flight background write for this snapshot has finished renaming.
            drain_session_write_lock();
            return;
        }
        let generation = next_session_write_gen();
        match write_session_state_serialized(&path, &snapshot, generation) {
            Ok(true) => {
                self.session_saves.last_written = Some(snapshot.clone());
                self.session_saves.last_scheduled = Some(snapshot);
            }
            Ok(false) => {}
            Err(err) => {
                eprintln!("session_state: could not save {}: {err}", path.display());
            }
        }
    }

    /// Quit hook future that flushes `session_state.json` if it differs from what is on disk.
    pub(super) fn session_state_on_quit(
        &mut self,
    ) -> impl std::future::Future<Output = ()> + use<> {
        self.session_saves.quitting = true;
        self.session_saves.scheduled = None;
        let path = self.session_saves.path.clone();
        let latest = path.as_ref().map(|_| self.current_session_state());
        let written = self.session_saves.last_written.clone();
        let generation =
            (path.is_some() && written.as_ref() != latest.as_ref()).then(next_session_write_gen);
        async move {
            let (Some(path), Some(latest)) = (path, latest) else {
                return;
            };
            if let Some(generation) = generation {
                if let Err(err) = write_session_state_serialized(&path, &latest, generation) {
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
    pub(super) fn start_update_check_poll(&mut self, cx: &mut Context<'_, Self>) {
        let Some(running_bundle) = self.running_bundle.clone() else {
            return;
        };
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(UPDATE_CHECK_INTERVAL).await;
                let probe_bundle = running_bundle.clone();
                let next_update = cx
                    .background_executor()
                    .spawn(async move { probe_bundle.check_for_update() })
                    .await;
                let alive = this.update(cx, |app, cx| {
                    if app.available_update != next_update {
                        app.available_update = next_update;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        self._update_check_task = Some(task);
    }

    /// Flushes all local screen/draft/sidebar/panel state immediately, spawns a clean detached
    /// relaunch of the updated `.app` bundle, and quits this process.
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
        // version restores the exact screen state.
        self.flush_session_state_now(Some(window), cx);
        self.flush_drafts_sync(cx);
        self.sidebar.save();
        self.flush_thread_panels_sync(cx);

        match spawn_relaunch_after_exit(&install_path, std::process::id()) {
            Ok(()) => {
                cx.quit();
            }
            Err(err) => {
                self.session_saves.quitting = false;
                eprintln!(
                    "update_check: could not schedule relaunch of {}: {err}",
                    install_path.display()
                );
            }
        }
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

        let stale_gen = next_session_write_gen();
        let newer_gen = next_session_write_gen();

        let stale = SessionState {
            selected_thread_id: Some("thread-stale".to_owned()),
            ..SessionState::default()
        };
        let newer = SessionState {
            selected_thread_id: Some("thread-newer".to_owned()),
            ..SessionState::default()
        };

        assert!(
            write_session_state_serialized(&path, &newer, newer_gen)
                .expect("newer write should succeed"),
            "latest generation must land on disk"
        );
        assert!(
            !write_session_state_serialized(&path, &stale, stale_gen)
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
}
