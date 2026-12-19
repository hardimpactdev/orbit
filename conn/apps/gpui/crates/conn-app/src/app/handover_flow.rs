//! The app's side of an update handover ([`crate::handover`]): the "Update ready" click in the
//! outgoing app, and the quiet guest and its takeover in the new copy.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::{BackgroundExecutor, Context, RenderImage, Task, Window};

use super::ConnApp;
use crate::handover::{self, Go, Pid, Started};
use crate::panels::MaskIdentity;

/// How often a click that waits for an agent checks again.
const AGENT_WAIT_POLL: Duration = Duration::from_millis(50);

/// Where a click on "Update ready" stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum HandoverUiState {
    #[default]
    Idle,
    /// An agent's panel request is being handled; the handover starts when it ends.
    WaitingForAgent,
    /// The new version is starting behind this window.
    Preparing,
    /// The new version did not become ready; this app stayed.
    Failed,
}

/// Starts the desktop control socket once the old process has exited.
pub(crate) type DeferredControl =
    Box<dyn FnOnce() -> Option<conn_desktop::control::ControlServerHandle>>;

#[derive(Default)]
pub(super) struct HandoverSlot {
    pub(super) state: HandoverUiState,
    /// The agent wait, the outgoing handover, or the guest's readiness and commit.
    task: Option<Task<()>>,
    /// The new copy's wait for the old process to exit, then its placeholder's.
    exclusive_task: Option<Task<()>>,
    /// The new copy's control socket, started once the old process has exited.
    deferred_control: Option<DeferredControl>,
    /// [`handover::OUTGOING_LOCK`]: the outgoing app's own, or the one the new copy took once
    /// the old process exited.
    outgoing_lock: Option<std::fs::File>,
    /// The outgoing app's channel while it prepares, so a quit can cancel.
    channel: Option<PathBuf>,
    /// What the handed-over frame showed when it was taken (outgoing app).
    mask_identity: Option<MaskIdentity>,
    /// GO's view for a thread this copy does not list yet; it applies once that thread opens.
    pending_go: Option<Go>,
    /// How many handovers started (tests).
    #[cfg(test)]
    pub(super) starts: usize,
}

impl ConnApp {
    /// The "Update ready" pill: hands over to the new version, after an agent request ends
    /// unless the user clicks again.
    pub(crate) fn click_update(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        match self.handover.state {
            HandoverUiState::Preparing => {}
            HandoverUiState::WaitingForAgent => {
                self.handover.task = None;
                self.start_handover(window, cx);
            }
            HandoverUiState::Idle | HandoverUiState::Failed => {
                if handover::in_flight_agent_calls() == 0 {
                    self.start_handover(window, cx);
                    return;
                }
                self.handover.state = HandoverUiState::WaitingForAgent;
                cx.notify();
                self.handover.task = Some(cx.spawn_in(window, async move |this, cx| {
                    loop {
                        cx.background_executor().timer(AGENT_WAIT_POLL).await;
                        if handover::in_flight_agent_calls() == 0 {
                            break;
                        }
                    }
                    let _ = this.update_in(cx, |app, window, cx| {
                        if app.handover.state == HandoverUiState::WaitingForAgent {
                            app.start_handover(window, cx);
                        }
                    });
                }));
            }
        }
    }

    /// Hands over to the new version when this window can, else restarts as before.
    fn start_handover(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.session_saves.quitting {
            return;
        }
        #[cfg(test)]
        {
            self.handover.starts += 1;
        }
        self.handover.state = HandoverUiState::Idle;
        let Some((bundle, below, frame, nonce)) = self.handover_spot(window) else {
            self.handover.task = None;
            cx.notify();
            self.restart_for_update(window, cx);
            return;
        };
        let pid = std::process::id();
        let dir = handover::channel_dir(&std::env::temp_dir(), pid, &nonce);
        let locked = handover::create_channel(&dir)
            .and_then(|()| handover::hold_lock(&dir, handover::OUTGOING_LOCK));
        let lock = match locked {
            Ok(lock) => lock,
            Err(err) => {
                log::warn!("handover: could not prepare {}: {err}", dir.display());
                let _ = std::fs::remove_dir_all(&dir);
                self.restart_for_update(window, cx);
                return;
            }
        };
        self.handover.outgoing_lock = Some(lock);
        self.handover.channel = Some(dir.clone());
        self.handover.state = HandoverUiState::Preparing;
        cx.notify();
        self.flush_all_state_now(window, cx);
        let mask = self.right_panel.read(cx).shown_web_frame(cx);
        self.handover.mask_identity = mask
            .as_ref()
            .and_then(|_| self.right_panel.read(cx).shown_web_identity());
        let prior = std::env::args()
            .skip(1)
            .filter(|arg| conn_desktop::control::parse_deep_link(arg).is_none());
        let launch = handover::Launch {
            pid,
            nonce,
            below,
            frame,
        };
        let args = handover::arguments(prior, &launch);
        self.handover.task = Some(cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let channel = dir.clone();
            let launched = executor
                .spawn(async move {
                    if let Some(png) = mask.as_deref().and_then(mask_png) {
                        // Best effort: without it the new copy shows its own page loading.
                        let _ = handover::write_file(&channel, handover::MASK, &png);
                    }
                    handover::launch(&bundle, &args)
                })
                .await;
            if let Err(err) = &launched {
                log::warn!("handover: could not open the new version: {err}");
            }
            let launched_at = Instant::now();
            let mut started: Option<Started> = None;
            let ready = launched.is_ok()
                && loop {
                    executor.timer(handover::POLL).await;
                    started = started.or_else(|| handover::read_message(&dir, handover::STARTED));
                    if let Some(started) = started {
                        let ready = handover::read_message::<Pid>(&dir, handover::READY);
                        if ready.is_some_and(|ready| ready.pid == started.pid) {
                            break true;
                        }
                        if handover::lock_free(&dir, handover::INCOMING_LOCK) {
                            break false;
                        }
                    }
                    if launched_at.elapsed() >= handover::READY_TIMEOUT {
                        break false;
                    }
                };
            if let (true, Some(started)) = (ready, started) {
                let sent = this.update_in(cx, |app, window, cx| {
                    app.send_go(started.pid, &dir, window, cx)
                });
                if matches!(sent, Ok(true)) {
                    let deadline = Instant::now() + handover::DONE_TIMEOUT;
                    while Instant::now() < deadline
                        && !handover::committed(&dir, started)
                        && !handover::lock_free(&dir, handover::INCOMING_LOCK)
                    {
                        executor.timer(handover::POLL).await;
                    }
                }
            } else {
                log::warn!("handover: the new version did not become ready");
            }
            // Under the commit lock: the new copy said DONE, or it never will. Only a validated
            // DONE lets this app quit; a cancel that could not be written keeps it too.
            if handover::cancel(&dir, started) != handover::CancelOutcome::Committed {
                let _ = this.update(cx, |app, cx| app.fail_handover(cx));
                retire_guest(executor, dir, started).await;
                return;
            }
            // The new copy starts what one process may hold once this one has exited.
            let _ = this.update(cx, |_, cx| {
                handover::hide_all();
                cx.quit();
            });
        }));
    }

    /// The running bundle, this window's number and frame and a nonce, when the window can hand
    /// over: a visible, plain window of a bundle still at its launch path, outside automation.
    fn handover_spot(&self, window: &Window) -> Option<(PathBuf, i64, handover::Frame, String)> {
        if cfg!(test) || std::env::var_os("CONN_GPUI_AUTOMATION").is_some() {
            return None;
        }
        let bundle = self.running_bundle.as_ref()?.install_path.clone();
        if !bundle.exists() {
            return None;
        }
        let (below, frame) = handover::outgoing_spot(window)?;
        Some((bundle, below, frame, handover::new_nonce()?))
    }

    /// Writes session state (with the live focus), drafts, sidebar and panels now.
    fn flush_all_state_now(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        self.flush_session_state_now(Some(window), cx);
        self.flush_drafts_sync(cx);
        self.sidebar.save();
        self.flush_thread_panels_sync(cx);
    }

    /// READY came: writes the last state, stops writing, and sends GO with the live delta.
    fn send_go(
        &mut self,
        incoming: u32,
        dir: &Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        self.flush_all_state_now(window, cx);
        handover::set_handed_over(true);
        let active = handover::app_active();
        let frame = handover::outgoing_spot(window).map(|(_, frame)| frame);
        let state = self.current_session_state(cx);
        let shown = self.right_panel.read(cx).shown_web_identity();
        let go = Go {
            active,
            frame,
            selected_thread_id: state.selected_thread_id,
            reading_positions: state.reading_positions,
            sidebar_scroll_y: state.sidebar_scroll_y,
            composer_selection: state.composer_selection,
            focused_surface: state.focused_surface,
            mask_current: shown.is_some() && shown == self.handover.mask_identity,
        };
        handover::stop_taking_clicks();
        if active {
            handover::yield_to(incoming);
        }
        if let Err(err) = handover::write_message(dir, handover::GO, &go) {
            log::warn!("handover: could not send GO: {err}");
            return false;
        }
        true
    }

    /// The handover was called off: this app takes clicks and writes again, and stays.
    fn fail_handover(&mut self, cx: &mut Context<'_, Self>) {
        handover::take_clicks_again();
        handover::set_handed_over(false);
        self.handover.outgoing_lock = None;
        self.handover.channel = None;
        self.handover.state = HandoverUiState::Failed;
        cx.notify();
    }

    /// A quit while the new version still starts calls the handover off, so the new copy quits
    /// instead of taking over. After GO the new copy goes on.
    pub(super) fn cancel_handover_on_quit(&mut self) {
        if handover::handed_over() {
            return;
        }
        let Some(dir) = self.handover.channel.take() else {
            return;
        };
        handover::cancel(&dir, handover::read_message(&dir, handover::STARTED));
        if handover::lock_free(&dir, handover::INCOMING_LOCK) {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Starts the new copy's quiet guest: the window shows under the old one once the restored
    /// thread has loaded, and GO commits the takeover.
    pub(crate) fn begin_quiet_guest(
        &mut self,
        mask: Option<Arc<RenderImage>>,
        deferred_control: DeferredControl,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(incoming) = handover::incoming() else {
            return;
        };
        self.handover.deferred_control = Some(deferred_control);
        if let Some(mask) = mask {
            self.right_panel
                .update(cx, |panel, cx| panel.set_handover_mask(mask, cx));
        }
        let started = Instant::now();
        let dir = incoming.dir.as_path();
        self.handover.task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(handover::POLL).await;
                let step = this.update_in(cx, |app, window, cx| {
                    if app.guest_left_alone(dir, window, cx) {
                        return None;
                    }
                    Some(app.guest_ready(started.elapsed()))
                });
                match step {
                    Ok(Some(true)) => break,
                    Ok(Some(false)) => {}
                    Ok(None) | Err(_) => return,
                }
            }
            cx.background_executor().timer(handover::SETTLE_TIME).await;
            let shown = this.update_in(cx, |_, window, _| {
                handover::show_under(window, incoming.below);
            });
            if shown.is_err() {
                return;
            }
            let ready = Pid {
                pid: std::process::id(),
            };
            if let Err(err) = handover::write_message(dir, handover::READY, &ready) {
                log::warn!("handover: could not say READY: {err}");
            }
            loop {
                cx.background_executor().timer(handover::POLL).await;
                let go = handover::read_message::<Go>(dir, handover::GO);
                let finished = this.update_in(cx, |app, window, cx| match go {
                    Some(go) => {
                        app.commit_go(&go, dir, window, cx);
                        true
                    }
                    None => app.guest_left_alone(dir, window, cx),
                });
                if !matches!(finished, Ok(false)) {
                    return;
                }
            }
        }));
    }

    /// The outgoing app cancelled (this copy quits), or exited without cancelling (it crashed:
    /// this copy goes on alone, with GO if it sent one). Returns whether either happened.
    fn guest_left_alone(
        &mut self,
        dir: &Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !handover::cancelled(dir) {
            let Ok(Some(lock)) = handover::try_hold_lock(dir, handover::OUTGOING_LOCK) else {
                return false;
            };
            self.handover.outgoing_lock = Some(lock);
            if !handover::cancelled(dir) {
                let go = handover::read_message::<Go>(dir, handover::GO);
                self.take_over(go.as_ref(), window, cx);
                self.start_exclusive(cx);
                return true;
            }
        }
        let _ = std::fs::remove_dir_all(dir);
        cx.quit();
        true
    }

    /// Whether the guest has loaded what the user will see: the restored view settled and the
    /// restored thread's history is not still being read.
    pub(super) fn guest_ready(&self, elapsed: Duration) -> bool {
        let settled = if self.shell.synchronized {
            self.pending_restore_thread_id.is_none()
        } else {
            self.offline_demo
        };
        let busy = self.layout.selected_thread_id.is_some() && self.history_busy();
        handover::is_ready(elapsed, settled, busy)
    }

    /// GO came: applies it, commits under the commit lock (or quits when the outgoing app
    /// cancelled first), takes over the window, and waits for the old process to exit.
    fn commit_go(&mut self, go: &Go, dir: &Path, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.apply_handed_over(go, window, cx);
        if !handover::commit(dir, std::process::id()) {
            let _ = std::fs::remove_dir_all(dir);
            cx.quit();
            return;
        }
        self.show_taken_over(Some(go), window, cx);
        // Opened now, while the folder surely exists, so a cleaner removing it later cannot
        // keep this copy from seeing the old process exit. Nothing starts until the lock is ours.
        let dir = dir.to_owned();
        let mut file = handover::lock_file(&dir, handover::OUTGOING_LOCK).ok();
        self.handover.exclusive_task = Some(cx.spawn(async move |this, cx| {
            loop {
                if file.is_none() {
                    file = handover::lock_file(&dir, handover::OUTGOING_LOCK).ok();
                }
                if let Some(held) = file.take_if(|file| file.try_lock().is_ok()) {
                    let _ = this.update(cx, |app, cx| {
                        app.handover.outgoing_lock = Some(held);
                        app.start_exclusive(cx);
                    });
                    return;
                }
                cx.background_executor().timer(handover::POLL).await;
            }
        }));
    }

    /// Takes over as this copy is, after applying `go`: the window becomes a normal one, and
    /// state writes start. Without GO it shows where it is, without activating.
    pub(super) fn take_over(
        &mut self,
        go: Option<&Go>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !handover::waiting() {
            return;
        }
        if let Some(go) = go {
            self.apply_handed_over(go, window, cx);
        }
        self.show_taken_over(go, window, cx);
    }

    fn show_taken_over(
        &mut self,
        go: Option<&Go>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        handover::mark_taken_over();
        let (frame, active) = go.map_or((None, false), |go| (go.frame, go.active));
        handover::take_over(window, frame, active);
        cx.notify();
    }

    /// Reads the state files the outgoing app wrote last, then applies GO's delta.
    fn apply_handed_over(&mut self, go: &Go, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(path) = self.session_saves.path.clone() {
            let saved = crate::session_state::SessionState::load_from(&path);
            self.session_saves.adopt_written(saved);
        }
        let drafts = self.restore_saved_drafts(cx);
        self.sidebar.reload_prefs();
        self.reload_thread_panels(cx);
        if !go.mask_current {
            self.right_panel
                .update(cx, |panel, cx| panel.clear_handover_mask(cx));
        }
        self.session_saves.drop_pending_view();
        self.replace_reading_positions(&go.reading_positions);
        // Before anything returns: the live draft the reload left alone is the outgoing app's.
        if let Some(drafts) = &drafts {
            self.chat
                .update(cx, |chat, cx| chat.replace_live_draft(drafts, window, cx));
        }
        match go.selected_thread_id.as_deref() {
            Some(id) if self.shell.find_thread(id).is_none() => {
                // Not listed here yet: it opens when it arrives, and its view waits for it.
                self.pending_restore_thread_id = None;
                self.pending_open_thread = Some(id.to_owned());
                self.handover.pending_go = Some(go.clone());
                return;
            }
            Some(id) if self.layout.selected_thread_id.as_deref() != Some(id) => {
                self.select_thread(id.to_owned(), cx);
                // Leaving the old thread parked its position here; GO's wins.
                self.replace_reading_positions(&go.reading_positions);
            }
            _ => {}
        }
        self.return_shown_thread(&go.reading_positions, cx);
        self.apply_go_view(go, window, cx);
    }

    /// GO's composer selection, sidebar scroll and focus for the thread on screen.
    fn apply_go_view(&mut self, go: &Go, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(selection) = go.composer_selection.clone() {
            self.restore_saved_selection(selection, cx);
        }
        self.apply_view_state(go.sidebar_scroll_y, go.focused_surface, window, cx);
    }

    /// Applies GO's waiting view once its thread opens, or drops it when another opened.
    pub(super) fn apply_pending_go(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(go) = &self.handover.pending_go else {
            return;
        };
        let target = go.selected_thread_id.as_deref();
        if handover::waiting() {
            return;
        }
        if self.layout.selected_thread_id.as_deref() == target {
            if let Some(go) = self.handover.pending_go.take() {
                self.apply_go_view(&go, window, cx);
            }
        } else if self.pending_open_thread.as_deref() != target {
            self.handover.pending_go = None;
        }
    }

    /// The old process has exited: starts what one process at a time may hold, the control
    /// socket, the outbox, agent panels on every connection, preview hosting and Chromium.
    pub(super) fn start_exclusive(&mut self, cx: &mut Context<'_, Self>) {
        handover::mark_outgoing_gone();
        if let Some(incoming) = handover::incoming() {
            let _ = std::fs::remove_dir_all(&incoming.dir);
        }
        if let Some(start) = self.handover.deferred_control.take() {
            self._control_server = start();
        }
        self.sync_pending_sends(cx);
        let device = self.device_name();
        let files = self
            .files_subscription
            .as_ref()
            .map(|files| (files.connection.clone(), files.thread.clone()));
        for connection in self.connection.iter().chain(&self.linked_connections()) {
            #[cfg(test)]
            handover::note_panel_subscription();
            match &files {
                Some((files_connection, thread))
                    if files_connection.same_connection(connection) =>
                {
                    connection.subscribe_files_thread(
                        Some(device.clone()),
                        Some(thread.clone()),
                        false,
                    );
                }
                _ => connection.subscribe_panel_requests(Some(device.clone())),
            }
        }
        self.sync_preview_host(cx);
        crate::runtime_warmup::release_hold(cx);
        crate::runtime_warmup::prepare_after_launch();
        self.right_panel.update(cx, |_, cx| cx.notify());
        if !self.right_panel.read(cx).handover_mask_held() {
            return;
        }
        let released_at = Instant::now();
        self.handover.exclusive_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(handover::MASK_POLL).await;
                let timed_out = released_at.elapsed() >= handover::MASK_TIMEOUT;
                let held = this.update(cx, |app, cx| {
                    app.right_panel
                        .update(cx, |panel, cx| panel.settle_handover_mask(timed_out, cx))
                });
                if !matches!(held, Ok(true)) {
                    return;
                }
            }
        }));
    }
}

/// After a cancel: gives the new copy [`handover::CANCEL_GRACE`] to quit, ends it if it is still
/// that same process, and removes the channel once it is gone (else the new copy does).
async fn retire_guest(executor: BackgroundExecutor, dir: PathBuf, started: Option<Started>) {
    for _ in 0..2 {
        let deadline = Instant::now() + handover::CANCEL_GRACE;
        while Instant::now() < deadline {
            if handover::lock_free(&dir, handover::INCOMING_LOCK) {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            executor.timer(handover::POLL).await;
        }
        if let Some(started) = started {
            handover::terminate(started);
        }
    }
}

/// Subscribes `connection` to agent panel requests, unless this copy still waits for the old
/// process: it subscribes then ([`ConnApp::start_exclusive`]).
pub(super) fn serve_agent_panels(connection: &conn_client::Connection, device: String) {
    if handover::outgoing_alive() {
        return;
    }
    #[cfg(test)]
    handover::note_panel_subscription();
    connection.subscribe_panel_requests(Some(device));
}

/// Encodes a drawn frame (GPUI keeps CEF's BGRA pixels) as the mask PNG.
fn mask_png(image: &RenderImage) -> Option<Vec<u8>> {
    let size = image.size(0);
    let width = u32::try_from(size.width.0).ok()?;
    let height = u32::try_from(size.height.0).ok()?;
    handover::encode_mask(width, height, image.as_bytes(0)?)
}
