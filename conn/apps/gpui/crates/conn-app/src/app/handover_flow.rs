//! The app's side of an update handover ([`crate::handover`]): the "Update ready" click in the
//! outgoing app, and the quiet guest and its takeover in the new copy.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::{Context, RenderImage, Task, Window};

use super::ConnApp;
use crate::handover::{self, Go, Pid};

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

/// Starts the desktop control socket once the new copy takes over.
pub(crate) type DeferredControl =
    Box<dyn FnOnce() -> Option<conn_desktop::control::ControlServerHandle>>;

#[derive(Default)]
pub(super) struct HandoverSlot {
    pub(super) state: HandoverUiState,
    /// The agent wait, the outgoing handover, or the guest's readiness and takeover.
    task: Option<Task<()>>,
    /// The new copy's wait for the old process to exit before Chromium starts.
    cef_task: Option<Task<()>>,
    /// The new copy's control socket, started at takeover.
    deferred_control: Option<DeferredControl>,
    /// How many handovers started (tests).
    #[cfg(test)]
    pub(super) starts: usize,
}

impl ConnApp {
    /// The "Update ready" pill: hands over to the new version, after an agent's panel request
    /// ends unless the user clicks again.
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
        if let Err(err) = handover::create_channel(&dir) {
            log::warn!("handover: could not create {}: {err}", dir.display());
            self.restart_for_update(window, cx);
            return;
        }
        self.handover.state = HandoverUiState::Preparing;
        cx.notify();
        self.flush_all_state_now(window, cx);
        let mask = self.right_panel.read(cx).shown_web_frame(cx);
        let prior = std::env::args()
            .skip(1)
            .filter(|arg| conn_desktop::control::parse_deep_link(arg).is_none());
        let args = handover::arguments(
            prior,
            &handover::Launch {
                pid,
                nonce,
                below,
                frame,
            },
        );
        self.handover.task = Some(cx.spawn_in(window, async move |this, cx| {
            let channel = dir.clone();
            let launched = cx
                .background_executor()
                .spawn(async move {
                    if let Some(png) = mask.as_deref().and_then(mask_png) {
                        // Best effort: without it the new copy shows its own page loading.
                        let _ = handover::write_file(&channel, handover::MASK, &png);
                    }
                    handover::launch(&bundle, &args)
                })
                .await;
            if let Err(err) = launched {
                log::warn!("handover: could not open the new version: {err}");
                let _ = this.update(cx, |app, cx| app.abort_handover(&dir, None, cx));
                return;
            }
            let launched_at = Instant::now();
            let mut started = None;
            loop {
                cx.background_executor().timer(handover::POLL).await;
                if started.is_none() {
                    started = handover::read_message::<Pid>(&dir, handover::STARTED);
                }
                if let Some(ready) = handover::read_message::<Pid>(&dir, handover::READY) {
                    if !handover::process_alive(ready.pid) {
                        let _ = this
                            .update(cx, |app, cx| app.abort_handover(&dir, Some(ready.pid), cx));
                        return;
                    }
                    let sent = this.update_in(cx, |app, window, cx| {
                        app.send_go(ready.pid, &dir, window, cx)
                    });
                    match sent {
                        Ok(true) => {}
                        Ok(false) => {
                            let _ = this.update(cx, |app, cx| {
                                app.abort_handover(&dir, Some(ready.pid), cx);
                            });
                            return;
                        }
                        Err(_) => return,
                    }
                    let deadline = Instant::now() + handover::DONE_TIMEOUT;
                    while Instant::now() < deadline && !dir.join(handover::DONE).exists() {
                        cx.background_executor().timer(handover::POLL).await;
                    }
                    if !dir.join(handover::DONE).exists() && !handover::process_alive(ready.pid) {
                        // It ended between GO and DONE: this app takes the window back.
                        let _ = this.update(cx, |app, cx| {
                            handover::take_clicks_again();
                            app.abort_handover(&dir, None, cx);
                        });
                        return;
                    }
                    let _ = std::fs::remove_dir_all(&dir);
                    let _ = this.update(cx, |_, cx| {
                        handover::hide_all();
                        cx.quit();
                    });
                    return;
                }
                let started_died = started.is_some_and(|s| !handover::process_alive(s.pid));
                if started_died || launched_at.elapsed() >= handover::READY_TIMEOUT {
                    log::warn!("handover: the new version did not become ready");
                    let pid = started.map(|s| s.pid);
                    let _ = this.update(cx, |app, cx| app.abort_handover(&dir, pid, cx));
                    return;
                }
            }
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
        let go = Go {
            active,
            frame,
            selected_thread_id: state.selected_thread_id,
            reading_positions: state.reading_positions,
            sidebar_scroll_y: state.sidebar_scroll_y,
            composer_selection: state.composer_selection,
            focused_surface: state.focused_surface,
        };
        handover::stop_taking_clicks();
        if active {
            handover::yield_to(incoming);
        }
        if let Err(err) = handover::write_message(dir, handover::GO, &go) {
            log::warn!("handover: could not send GO: {err}");
            handover::take_clicks_again();
            return false;
        }
        true
    }

    /// The new version failed: ends it, removes the channel and keeps this app.
    fn abort_handover(&mut self, dir: &Path, incoming: Option<u32>, cx: &mut Context<'_, Self>) {
        if let Some(pid) = incoming.filter(|pid| handover::process_alive(*pid)) {
            handover::terminate(pid);
        }
        let _ = std::fs::remove_dir_all(dir);
        handover::set_handed_over(false);
        self.handover.state = HandoverUiState::Failed;
        self.handover.task = None;
        cx.notify();
    }

    /// Starts the new copy's quiet guest: Chromium waits, the control socket waits, and the
    /// window shows under the old one once the restored thread has loaded.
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
        crate::runtime_warmup::hold();
        self.handover.deferred_control = Some(deferred_control);
        if let Some(mask) = mask {
            self.right_panel
                .update(cx, |panel, cx| panel.set_handover_mask(mask, cx));
        }
        let started = Instant::now();
        self.handover.task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(handover::POLL).await;
                if !handover::process_alive(incoming.from) {
                    let _ = this.update_in(cx, |app, window, cx| app.take_over(None, window, cx));
                    return;
                }
                match this.update(cx, |app, _| app.guest_ready(started.elapsed())) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(_) => return,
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
            if let Err(err) = handover::write_message(&incoming.dir, handover::READY, &ready) {
                log::warn!("handover: could not say READY: {err}");
            }
            let waiting_since = Instant::now();
            loop {
                cx.background_executor().timer(handover::POLL).await;
                if let Some(go) = handover::read_message::<Go>(&incoming.dir, handover::GO) {
                    let _ =
                        this.update_in(cx, |app, window, cx| app.take_over(Some(go), window, cx));
                    return;
                }
                if !handover::process_alive(incoming.from) {
                    let _ = this.update_in(cx, |app, window, cx| app.take_over(None, window, cx));
                    return;
                }
                if waiting_since.elapsed() >= handover::READY_TIMEOUT {
                    // The outgoing app gave up on this copy but did not end it.
                    let _ = this.update(cx, |_, cx| cx.quit());
                    return;
                }
            }
        }));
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

    /// Takes over from the outgoing app: reloads what it wrote last, applies GO's delta, makes
    /// the window a normal one and starts what waited. `None` when the outgoing app went away
    /// before GO: the window shows where it is, without activating.
    pub(super) fn take_over(
        &mut self,
        go: Option<Go>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !handover::waiting() {
            return;
        }
        handover::mark_taken_over();
        if let Some(go) = &go {
            self.reload_handed_over_state(cx);
            self.apply_go(go, window, cx);
        }
        let (frame, active) = go
            .as_ref()
            .map_or((None, false), |go| (go.frame, go.active));
        handover::take_over(window, frame, active);
        self.start_deferred_services(cx);
        self.watch_old_process_for_cef(cx);
        if go.is_some()
            && let Some(incoming) = handover::incoming()
        {
            let done = Pid {
                pid: std::process::id(),
            };
            if let Err(err) = handover::write_message(&incoming.dir, handover::DONE, &done) {
                log::warn!("handover: could not say DONE: {err}");
            }
        }
        self.handover.task = None;
        cx.notify();
    }

    /// Reads the state files the outgoing app wrote after this copy started.
    fn reload_handed_over_state(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(path) = self.session_saves.path.clone() {
            let saved = crate::session_state::SessionState::load_from(&path);
            self.session_saves.adopt_written(saved);
        }
        self.restore_saved_drafts(cx);
        self.sidebar.reload_prefs();
        self.restore_thread_panels(cx);
    }

    /// GO's delta: the thread, where its reader is, the sidebar scroll, the focus and the
    /// composer selection.
    fn apply_go(&mut self, go: &Go, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.session_saves.drop_pending_view();
        self.seed_reading_positions(&go.reading_positions);
        let switch = go.selected_thread_id.as_ref().filter(|id| {
            self.layout.selected_thread_id.as_deref() != Some(id.as_str())
                && self.shell.find_thread(id).is_some()
        });
        if let Some(id) = switch {
            self.select_thread(id.clone(), cx);
        } else {
            self.return_shown_thread(&go.reading_positions, cx);
        }
        self.apply_view_state(go.sidebar_scroll_y, go.focused_surface, window, cx);
        if let Some(selection) = go.composer_selection.clone() {
            self.restore_saved_selection(selection, cx);
        }
    }

    /// What the quiet guest left out: the control socket, the outbox, agent panel requests on
    /// every connection, and preview hosting.
    pub(super) fn start_deferred_services(&mut self, cx: &mut Context<'_, Self>) {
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
    }

    /// Starts Chromium once the old process exited (or [`handover::CEF_WAIT_TIMEOUT`] passed),
    /// then lets a web panel's placeholder go once its page draws, or after
    /// [`handover::MASK_TIMEOUT`].
    fn watch_old_process_for_cef(&mut self, cx: &mut Context<'_, Self>) {
        let Some(incoming) = handover::incoming() else {
            handover::mark_cef_released();
            return;
        };
        self.handover.cef_task = Some(cx.spawn(async move |this, cx| {
            let waited = Instant::now();
            while handover::process_alive(incoming.from)
                && waited.elapsed() < handover::CEF_WAIT_TIMEOUT
            {
                cx.background_executor().timer(handover::CEF_POLL).await;
            }
            let _ = std::fs::remove_dir_all(&incoming.dir);
            handover::mark_cef_released();
            let released = this.update(cx, |app, cx| {
                crate::runtime_warmup::release_hold(cx);
                crate::runtime_warmup::prepare_after_launch();
                app.right_panel.update(cx, |_, cx| cx.notify());
            });
            if released.is_err() {
                return;
            }
            let released_at = Instant::now();
            loop {
                cx.background_executor().timer(handover::CEF_POLL).await;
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

/// Subscribes `connection` to agent panel requests, unless this copy is a handover guest: it
/// subscribes at takeover ([`ConnApp::start_deferred_services`]).
pub(super) fn serve_agent_panels(connection: &conn_client::Connection, device: String) {
    if handover::waiting() {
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
