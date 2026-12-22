//! The app's side of an update handover ([`crate::handover`]): the "Update ready" click in the
//! outgoing app, and the quiet guest and its takeover in the new copy.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use conn_panel_browser::handover_observer::{
    self as observer, OBSERVER_FRAME_WAIT, ObserverSession, PageId, RuntimeHost,
};
use conn_panel_browser::handover_queue;
use gpui_kit::{Context, RenderImage, Task, Window};

use super::ConnApp;
use crate::handover::cutover::{
    self, ClientPages, CommitStep, CutoverResult, HostIncarnation, Offer, OutgoingEnd,
    SharedSession,
};
use crate::handover::{self, Go, Pid, Started};
use crate::panels::MaskIdentity;

/// How often the new copy reads the visible page's Observer frame.
const OBSERVER_PAINT_POLL: Duration = Duration::from_millis(33);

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
    pub(super) channel: Option<PathBuf>,
    /// What the handed-over frame showed when it was taken (outgoing app).
    mask_identity: Option<MaskIdentity>,
    /// GO's view for a thread this copy does not list yet; it applies once that thread opens.
    pending_go: Option<Go>,
    /// The guest's wait for the mask PNG, read and decoded off the main thread.
    mask_task: Option<Task<()>>,
    /// When the guest's primary connection started, until its shell synced (`handover.log`).
    connect_started: Option<Instant>,
    /// When that connection's first shell item came (`handover.log`).
    first_shell_item: Option<Duration>,
    /// The handover's nonce (the input queue's replay ids name it).
    handover_nonce: u64,
    /// The new copy's `offer.json`, when it matches the outgoing app.
    offer: Option<Offer>,
    /// The new copy's read-only observer of the outgoing app's pages, then its promoted pages.
    observer: Option<SharedSession>,
    /// The page whose Observer frames paint in place of the web surface on screen.
    observer_page: Option<u64>,
    /// The observer is still connecting.
    observer_pending: bool,
    /// READY went with the PNG: Observer frames no longer paint (the session stays for the
    /// commit).
    observer_png_fallback: bool,
    /// Reads and paints the visible page's Observer frames.
    observer_task: Option<Task<()>>,
    /// The new copy won `outcome.json`.
    won: bool,
    /// The steps of the exclusive start, in order (tests).
    #[cfg(test)]
    pub(super) exclusive_steps: Vec<&'static str>,
    /// How many handovers started (tests).
    #[cfg(test)]
    pub(super) starts: usize,
}

impl ConnApp {
    /// The sidebar update button: hands over to the new version, after an agent request ends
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
        handover::note(format_args!("click below={below}"));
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
        let flush_started = Instant::now();
        self.flush_all_state_now(Some(window), cx);
        handover::note(format_args!(
            "flush ms={}",
            flush_started.elapsed().as_millis()
        ));
        let mask = self.right_panel.read(cx).shown_web_frame(cx);
        self.handover.mask_identity = mask
            .as_ref()
            .and_then(|_| self.right_panel.read(cx).shown_web_identity());
        // Before `open`: the new copy reads which host and pages it may observe.
        let handover_nonce = cutover::new_handover_nonce();
        self.handover.handover_nonce = handover_nonce;
        let (offer, _) = self.current_offer(handover_nonce, cx);
        if let Err(err) = handover::write_message(&dir, cutover::OFFER, &offer) {
            log::warn!("handover: could not write the offer: {err}");
        }
        handover::note(format_args!(
            "offer pages={} host={}",
            offer.pages.len(),
            offer.cef_host_incarnation.is_some()
        ));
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
            // `open` first: the new copy starts while the mask is encoded beside it.
            let launch = executor.spawn(async move {
                let started = Instant::now();
                (handover::launch(&bundle, &args), started.elapsed())
            });
            let mask_written = mask.map(|image| executor.spawn(write_mask(image, dir.clone())));
            let (launched, open_took) = launch.await;
            let launched_at = Instant::now();
            match &launched {
                Ok(()) => {
                    handover::note(format_args!("launched open_ms={}", open_took.as_millis()))
                }
                Err(err) => {
                    log::warn!("handover: could not open the new version: {err}");
                    handover::note(format_args!("launch_failed error={err}"));
                }
            }
            let mut started: Option<Started> = None;
            let ready = launched.is_ok()
                && loop {
                    executor.timer(handover::POLL).await;
                    if started.is_none() {
                        started = handover::read_message(&dir, handover::STARTED);
                        if let Some(started) = started {
                            handover::note(format_args!(
                                "started pid={} ms={}",
                                started.pid,
                                launched_at.elapsed().as_millis()
                            ));
                        }
                    }
                    if let Some(started) = started {
                        let ready = handover::read_message::<Pid>(&dir, handover::READY);
                        if ready.is_some_and(|ready| ready.pid == started.pid) {
                            handover::note(format_args!(
                                "ready pid={} ms={}",
                                started.pid,
                                launched_at.elapsed().as_millis()
                            ));
                            break true;
                        }
                        if handover::lock_free(&dir, handover::INCOMING_LOCK) {
                            handover::note("not_ready reason=guest_exited");
                            break false;
                        }
                    }
                    if launched_at.elapsed() >= handover::READY_TIMEOUT {
                        handover::note("timeout waiting=ready");
                        break false;
                    }
                };
            let mut go_active = false;
            // The new copy may be signalled only once its identity verified before sealing.
            let mut may_signal = true;
            let mut sealed: Option<Arc<ClientPages>> = None;
            let mut end: Option<OutgoingEnd> = None;
            match (ready, started) {
                (true, Some(started)) if !cutover::verified_alive(started) => {
                    // Its pid and start time do not name a live process: nothing is sealed and
                    // nothing is ever signalled.
                    handover::note("abort reason=guest_unverified sealed=false");
                    may_signal = false;
                }
                (true, Some(started)) => {
                    let mask_written = match mask_written {
                        Some(written) => {
                            let timeout = executor.timer(handover::MASK_WRITE_WAIT);
                            match futures::future::select(written, timeout).await {
                                futures::future::Either::Left((written, _)) => written,
                                futures::future::Either::Right(_) => {
                                    handover::note("mask timed_out=true");
                                    false
                                }
                            }
                        }
                        None => false,
                    };
                    let prepared = this.update_in(cx, |app, window, cx| {
                        app.prepare_go(&dir, mask_written, window, cx)
                    });
                    if let Ok(Some((go, pages))) = prepared {
                        let pages = Arc::new(pages);
                        let sealing = Arc::clone(&pages);
                        let count = executor
                            .spawn(async move { sealing.freeze_and_seal() })
                            .await;
                        handover::note(format_args!("sealed pages={count}/{}", pages.0.len()));
                        sealed = Some(pages);
                        let sent = this.update_in(cx, |app, window, cx| {
                            app.send_go(started.pid, &dir, &go, window, cx)
                        });
                        if let Ok(Some(active)) = sent {
                            go_active = active;
                            let after_dir = dir.clone();
                            end = Some(
                                executor
                                    .spawn(async move {
                                        cutover::outgoing_after_go(
                                            &after_dir,
                                            started,
                                            &cutover::verified_alive,
                                            &mut || quiesce(&after_dir),
                                            handover::DONE_TIMEOUT,
                                            handover::POLL,
                                        )
                                    })
                                    .await,
                            );
                        }
                    }
                }
                _ => log::warn!("handover: the new version did not become ready"),
            }
            let end = match end {
                Some(end) => end,
                None => {
                    let cancel_dir = dir.clone();
                    executor
                        .spawn(async move {
                            cutover::resolve_cancel(&cancel_dir, started, &cutover::verified_alive)
                        })
                        .await
                }
            };
            match end {
                OutgoingEnd::QuitDetach => {
                    // The new copy won `cutover_complete`: it is never signalled; this app
                    // detaches and quits, which lets go of [`handover::OUTGOING_LOCK`].
                    handover::note("outcome cutover_complete");
                    let _ = this.update(cx, |app, cx| {
                        // Still active: the system refused the new copy's own request, so hand
                        // it over once more from here. Behind another app nothing is asked.
                        let still_active = go_active && handover::app_active();
                        if let (true, Some(started)) = (still_active, started) {
                            handover::activate_app(started.pid);
                        }
                        handover::note(format_args!(
                            "hide_all go_active={go_active} outgoing_still_active={still_active}"
                        ));
                        handover::hide_all();
                        app.quit_with_host(crate::runtime_warmup::HostQuitMode::Detach, cx);
                    });
                }
                OutgoingEnd::Rollback { retire_guest } => {
                    handover::note(format_args!("outcome cancel retire_guest={retire_guest}"));
                    let nonce = handover_nonce;
                    let rollback_dir = dir.clone();
                    executor
                        .spawn(async move {
                            handover_queue::stop_capture();
                            let gone = if retire_guest {
                                cutover::retire_guest(
                                    &rollback_dir,
                                    started,
                                    may_signal,
                                    handover::POLL,
                                )
                            } else {
                                handover::lock_free(&rollback_dir, handover::INCOMING_LOCK)
                            };
                            let pages = sealed.unwrap_or_else(|| Arc::new(ClientPages(Vec::new())));
                            // Deleted only once the new copy is gone, its pages reclaimed and
                            // the queue replayed and finalized.
                            if cutover::rollback(&rollback_dir, pages.as_ref(), nonce, gone) {
                                let _ = std::fs::remove_dir_all(&rollback_dir);
                            }
                        })
                        .await;
                    let _ = this.update(cx, |app, cx| app.fail_handover(cx));
                }
            }
        }));
    }

    /// The offer of this app's pages now: its own verified identity, its CEF host and every
    /// live page, with a handle on each page's commands.
    fn current_offer(&self, handover_nonce: u64, cx: &Context<'_, Self>) -> (Offer, ClientPages) {
        let live = self.right_panel.read(cx).handover_pages(cx);
        let cef_host_incarnation = conn_web::host_runtime::HostRuntime::global()
            .incarnation()
            .map(HostIncarnation::from_web);
        let offer = Offer {
            outgoing: cutover::own_identity(),
            cef_host_incarnation,
            handover_nonce,
            pages: live.iter().map(|(binding, _)| binding.clone()).collect(),
        };
        let clients = ClientPages(
            live.into_iter()
                .map(|(binding, client)| (binding.page, client))
                .collect(),
        );
        (offer, clients)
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
    fn flush_all_state_now(&mut self, window: Option<&Window>, cx: &mut Context<'_, Self>) {
        self.flush_session_state_now(window, cx);
        self.flush_drafts_sync(cx);
        self.sidebar.save();
        self.flush_thread_panels_sync(cx);
    }

    /// READY came and the new copy verified: writes the last state and stops writing, refreshes
    /// `offer.json` with the pages now (so a new copy whose outgoing app dies before GO finds
    /// them), starts queueing their keys, and builds GO (`mask_written`: the mask PNG is whole in
    /// the channel). The pages are sealed next, off the main thread.
    fn prepare_go(
        &mut self,
        dir: &Path,
        mask_written: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<(Go, ClientPages)> {
        self.flush_all_state_now(Some(window), cx);
        handover::set_handed_over(true);
        let active = handover::app_active();
        let frame = handover::outgoing_spot(window).map(|(_, frame)| frame);
        let state = self.current_session_state(cx);
        let shown = self.right_panel.read(cx).shown_web_identity();
        // Named as the history and reading positions name it.
        let selected_environment = state
            .selected_thread_id
            .as_deref()
            .map(|id| self.thread_env(id).unwrap_or_default().to_owned());
        let handover_nonce = self.handover.handover_nonce;
        let (offer, pages) = self.current_offer(handover_nonce, cx);
        if let Err(err) = handover::write_message(dir, cutover::OFFER, &offer) {
            log::warn!("handover: could not refresh the offer: {err}");
        }
        handover_queue::start_capture(handover_queue::Capture {
            dir: dir.to_owned(),
            handover_nonce,
            pages: offer.pages.iter().map(|binding| binding.page).collect(),
        });
        let go = Go {
            active,
            frame,
            selected_thread_id: state.selected_thread_id,
            selected_environment,
            reading_positions: state.reading_positions,
            sidebar_scroll_y: state.sidebar_scroll_y,
            composer_selection: state.composer_selection,
            focused_surface: state.focused_surface,
            mask_current: mask_written && shown.is_some() && shown == self.handover.mask_identity,
            handover_nonce,
            pages: offer.pages,
        };
        Some((go, pages))
    }

    /// The pages are sealed: hands activation over and sends GO. Returns GO's `active` once
    /// sent.
    fn send_go(
        &mut self,
        incoming: u32,
        dir: &Path,
        go: &Go,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> Option<bool> {
        let active = go.active;
        handover::stop_taking_clicks();
        if active {
            // While this app is still the active one: the new copy may activate itself, and this
            // app activates it too, as the system may refuse the new copy's own request.
            handover::yield_to(incoming);
            let activated = handover::activate_app(incoming);
            handover::note(format_args!(
                "yield_to pid={incoming} activate_from_outgoing={activated}"
            ));
        }
        if let Err(err) = handover::write_message(dir, handover::GO, go) {
            log::warn!("handover: could not send GO: {err}");
            handover::note(format_args!("go_failed error={err}"));
            return None;
        }
        handover::note(format_args!("go active={active} pages={}", go.pages.len()));
        Some(active)
    }

    /// The handover was called off: this app takes clicks and writes again (what changed while
    /// it had handed over, too), and stays.
    fn fail_handover(&mut self, cx: &mut Context<'_, Self>) {
        handover_queue::stop_capture();
        handover::take_clicks_again();
        handover::set_handed_over(false);
        self.flush_all_state_now(None, cx);
        self.handover.outgoing_lock = None;
        self.handover.channel = None;
        self.handover.state = HandoverUiState::Failed;
        cx.notify();
    }

    /// A quit while the new version still starts calls the handover off, so the new copy quits
    /// instead of taking over. After GO the new copy goes on. Should the new copy already have
    /// won (`outcome.json` says `cutover_complete`), this app detaches instead of shutting the
    /// browser host down under it.
    pub(super) fn cancel_handover_on_quit(&mut self) {
        if handover::handed_over() {
            return;
        }
        let Some(dir) = self.handover.channel.take() else {
            return;
        };
        handover_queue::stop_capture();
        let started = handover::read_message(&dir, handover::STARTED);
        if cutover::resolve_cancel(&dir, started, &cutover::verified_alive)
            == OutgoingEnd::QuitDetach
        {
            self.host_quit_mode = crate::runtime_warmup::HostQuitMode::Detach;
            return;
        }
        if handover::lock_free(&dir, handover::INCOMING_LOCK) {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Starts the new copy's quiet guest: the window shows under the old one once the restored
    /// thread has loaded, and GO commits the takeover.
    pub(crate) fn begin_quiet_guest(
        &mut self,
        window_open: Duration,
        deferred_control: DeferredControl,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(incoming) = handover::incoming() else {
            return;
        };
        self.handover.deferred_control = Some(deferred_control);
        let started = Instant::now();
        let linked = self.linked_load_stats();
        handover::note(format_args!(
            "guest_start from={} window_open_ms={} linked_load_ms={} linked_count={} \
             linked_bytes={}",
            incoming.from,
            window_open.as_millis(),
            linked.took.as_millis(),
            linked.count,
            linked.bytes,
        ));
        self.load_handover_mask(&incoming.dir, cx);
        self.peek_device_cache();
        let offer = handover::read_message::<Offer>(&incoming.dir, cutover::OFFER)
            .filter(|offer| offer.outgoing.pid == incoming.from);
        if let Some(offer) = offer {
            self.handover.handover_nonce = offer.handover_nonce;
            self.start_observer(&offer, &incoming.dir, cx);
            self.handover.offer = Some(offer);
        } else {
            handover::note("observer skipped reason=no_offer");
        }
        let dir = incoming.dir.as_path();
        self.handover.task = Some(cx.spawn_in(window, async move |this, cx| {
            // Where the load wait goes: the shell's sync, the restored view, the history read.
            let (mut synced_ms, mut settled_ms, mut busy) = (None, None, false);
            loop {
                cx.background_executor().timer(handover::POLL).await;
                let step = this.update_in(cx, |app, window, cx| {
                    if app.guest_left_alone(dir, window, cx) {
                        return None;
                    }
                    let elapsed = started.elapsed();
                    let settled;
                    (settled, busy) = app.guest_load_state();
                    if app.shell.synchronized {
                        synced_ms.get_or_insert(elapsed.as_millis());
                    }
                    if settled {
                        settled_ms.get_or_insert(elapsed.as_millis());
                    }
                    Some(handover::is_ready(elapsed, settled, busy))
                });
                match step {
                    Ok(Some(true)) => break,
                    Ok(Some(false)) => {}
                    Ok(None) | Err(_) => return,
                }
            }
            let loaded = started.elapsed();
            let ms = |at: Option<u128>| at.map_or_else(|| "never".to_owned(), |ms| ms.to_string());
            handover::note(format_args!(
                "guest_loaded ms={} shell_synced_ms={} view_settled_ms={} history_busy={busy} \
                 timed_out={}",
                loaded.as_millis(),
                ms(synced_ms),
                ms(settled_ms),
                loaded >= handover::LOAD_TIMEOUT,
            ));
            // READY needs an Observer frame that was read, is non-empty and was painted in the
            // web surface's place (never a ring generation), or the PNG stands in.
            let since = Instant::now();
            loop {
                let state = this.read_with(cx, |app, cx| {
                    (
                        app.handover.observer_pending,
                        app.handover.observer_page.is_some(),
                        app.right_panel.read(cx).observer_painted(),
                    )
                });
                let Ok((pending, observing, painted)) = state else {
                    return;
                };
                if painted || (!pending && !observing) {
                    handover::note(format_args!(
                        "observer painted={painted} ms={}",
                        since.elapsed().as_millis()
                    ));
                    break;
                }
                if since.elapsed() >= OBSERVER_FRAME_WAIT {
                    handover::note("observer fallback=png reason=no_rendered_frame");
                    let _ = this.update(cx, |app, cx| app.stop_observer_paint(cx));
                    break;
                }
                cx.background_executor().timer(handover::POLL).await;
            }
            // No pause before showing: under the old window GPUI does not draw, and the reveal
            // draws a fresh frame ([`Self::reveal`]).
            let shown = this.update_in(cx, |_, window, _| {
                handover::show_under(window, incoming.below);
            });
            if shown.is_err() {
                return;
            }
            let ready = Pid {
                pid: std::process::id(),
            };
            match handover::write_message(dir, handover::READY, &ready) {
                Ok(()) => {
                    handover::note(format_args!("ready ms={}", started.elapsed().as_millis()))
                }
                Err(err) => log::warn!("handover: could not say READY: {err}"),
            }
            let go = loop {
                cx.background_executor().timer(handover::POLL).await;
                let go = handover::read_message::<Go>(dir, handover::GO);
                let step = this.update_in(cx, |app, window, cx| match go {
                    Some(go) => {
                        app.reveal_go(&go, window, cx);
                        ControlFlow::Break(Some(go))
                    }
                    None => {
                        if app.guest_left_alone(dir, window, cx) {
                            ControlFlow::Break(None)
                        } else {
                            ControlFlow::Continue(())
                        }
                    }
                });
                match step {
                    Ok(ControlFlow::Continue(())) => {}
                    Ok(ControlFlow::Break(Some(go))) => break go,
                    Ok(ControlFlow::Break(None)) | Err(_) => return,
                }
            };
            // Before DONE lets the outgoing app quit: it stays the active app's anchor until this
            // copy is the active app, so no other app comes forward in between.
            let revealed = Instant::now();
            let mut retried = false;
            while go.active
                && !handover::app_active()
                && revealed.elapsed() < handover::ACTIVATION_WAIT
                && !cutover::outcome_exists(dir)
            {
                cx.background_executor().timer(handover::POLL).await;
                if !retried && revealed.elapsed() >= handover::ACTIVATION_WAIT / 2 {
                    retried = true;
                    let _ = this.update_in(cx, |_, window, _| handover::activate(window));
                }
            }
            let waited = revealed.elapsed();
            let _ = this.update_in(cx, |app, window, cx| {
                handover::note(format_args!(
                    "take_over active={} waited_ms={} retried={retried} {}",
                    go.active,
                    waited.as_millis(),
                    handover::window_state(window),
                ));
                app.commit_go(dir, cx);
            });
        }));
    }

    /// Connects read-only to the outgoing app's CEF host, when it is the one `offer` names, and
    /// observes the visible page; keys typed into it are queued until this copy wins. Any
    /// failure leaves the PNG in place.
    fn start_observer(&mut self, offer: &Offer, dir: &Path, cx: &mut Context<'_, Self>) {
        if crate::runtime_warmup::disabled() {
            handover::note("observer skipped reason=no_cef");
            return;
        }
        let Some(host) = offer.cef_host_incarnation else {
            handover::note("observer skipped reason=no_host");
            return;
        };
        let visible = offer
            .pages
            .iter()
            .find(|binding| binding.visible)
            .map(|binding| binding.page);
        handover_queue::start_capture(handover_queue::Capture {
            dir: dir.to_owned(),
            handover_nonce: offer.handover_nonce,
            pages: offer.pages.iter().map(|binding| binding.page).collect(),
        });
        self.handover.observer_pending = true;
        let opening = cx.background_executor().spawn(async move {
            let pages: Vec<PageId> = visible.into_iter().map(PageId).collect();
            ObserverSession::open(Arc::new(RuntimeHost), host.to_web(), &pages)
        });
        self.handover.observer_task = Some(cx.spawn(async move |this, cx| {
            let opened = opening.await;
            let page = match opened {
                Ok(session) => {
                    let page = visible.filter(|page| session.observes(PageId(*page)));
                    handover::note(format_args!(
                        "observer connected observed={}",
                        page.is_some()
                    ));
                    let shared: SharedSession = Arc::new(Mutex::new(Some(session)));
                    let stored = this.update(cx, |app, _| {
                        app.handover.observer = Some(shared.clone());
                        app.handover.observer_pending = false;
                        if !app.handover.observer_png_fallback {
                            app.handover.observer_page = page;
                        }
                    });
                    if stored.is_err() {
                        return;
                    }
                    (page, shared)
                }
                Err(why) => {
                    handover::note(format_args!("observer fallback=png reason={why:?}"));
                    let _ = this.update(cx, |app, _| app.handover.observer_pending = false);
                    return;
                }
            };
            let (Some(page), shared) = page else {
                return;
            };
            let executor = cx.background_executor().clone();
            let mut last = 0_u64;
            loop {
                executor.timer(OBSERVER_PAINT_POLL).await;
                let reading = Arc::clone(&shared);
                let image = executor
                    .spawn(async move {
                        let session = reading.lock().ok()?;
                        let frame = session.as_ref()?.rendered_frame(PageId(page))?;
                        (frame.generation != last).then_some(())?;
                        let generation = frame.generation;
                        Some((generation, crate::panels::observer_image(frame)?))
                    })
                    .await;
                let painted = this.update(cx, |app, cx| {
                    if app.handover.observer_page != Some(page) || !handover::outgoing_alive() {
                        return false;
                    }
                    if let Some((_, image)) = &image {
                        app.right_panel.update(cx, |panel, cx| {
                            panel.set_observer_frame(page, image.clone(), cx)
                        });
                    }
                    true
                });
                match painted {
                    Ok(true) => {
                        if let Some((generation, _)) = image {
                            last = generation;
                        }
                    }
                    Ok(false) | Err(_) => return,
                }
            }
        }));
    }

    /// Stops painting Observer frames: the PNG stands in again. The session stays for the
    /// commit.
    fn stop_observer_paint(&mut self, cx: &mut Context<'_, Self>) {
        // The paint loop ends on its next read; a connection still under way stays, so the
        // commit can promote through it.
        self.handover.observer_png_fallback = true;
        self.handover.observer_page = None;
        self.right_panel
            .update(cx, |panel, cx| panel.clear_observer_frame(cx));
    }

    /// Reads the outgoing app's mask PNG off the main thread once it is written whole (the
    /// outgoing app encodes it while this copy starts), and shows it in place of the web surface.
    /// GO ends the wait ([`Self::settle_handover_mask`]).
    fn load_handover_mask(&mut self, dir: &Path, cx: &mut Context<'_, Self>) {
        let dir = dir.to_owned();
        self.handover.mask_task = Some(cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let timer = executor.clone();
            let started = Instant::now();
            let read = executor.spawn(async move {
                loop {
                    if let Some(png) = handover::read_file(&dir, handover::MASK) {
                        return Some((png.len(), handover::mask_image(&png)));
                    }
                    if started.elapsed() >= handover::READY_TIMEOUT {
                        return None;
                    }
                    timer.timer(handover::POLL).await;
                }
            });
            let Some((bytes, image)) = read.await else {
                return;
            };
            handover::note(format_args!(
                "mask_loaded ms={} bytes={bytes} decoded={}",
                started.elapsed().as_millis(),
                image.is_some()
            ));
            if let Some(image) = image {
                let _ = this.update(cx, |app, cx| {
                    app.right_panel
                        .update(cx, |panel, cx| panel.set_handover_mask(image, cx));
                });
            }
        }));
    }

    /// GO came (`None`: the outgoing app is gone without one): the mask wait ends. A mask the
    /// background read already decoded stays when GO calls it current; one still being read (or
    /// that failed) is dropped, never read on the main thread, and the web surface shows its own
    /// page loading instead.
    fn settle_handover_mask(&mut self, go: Option<&Go>, cx: &mut Context<'_, Self>) {
        self.handover.mask_task = None;
        let held = self.right_panel.read(cx).handover_mask_held();
        if !go.is_none_or(|go| go.mask_current) {
            self.right_panel
                .update(cx, |panel, cx| panel.clear_handover_mask(cx));
        } else if !held && go.is_some_and(|go| go.mask_current) {
            handover::note("mask skipped reason=not_decoded_at_go");
        }
    }

    /// Logs what the device cache already holds for the saved primary environment and the
    /// restored thread, read-only and off the main thread (`conn_cache::peek`): what a cached
    /// first paint could draw. Nothing on screen changes.
    fn peek_device_cache(&self) {
        let Some(path) = self.device_db_path().map(Path::to_owned) else {
            handover::note("peek skipped=no_device_db");
            return;
        };
        let sessions = &self.orbit.sessions;
        let primary_id = sessions.active_server_id.as_deref();
        let Some(env) = primary_id
            .and_then(|id| sessions.sessions.get(id))
            .map(|session| session.url.clone())
        else {
            handover::note("peek skipped=no_saved_primary");
            return;
        };
        let thread = self
            .pending_restore_thread_id
            .clone()
            .or_else(|| self.layout.selected_thread_id.clone());
        // The primary environment's cache only: a thread a linked environment lists is not in it.
        if thread
            .as_deref()
            .is_some_and(|id| self.thread_of_linked_environment(id, primary_id))
        {
            handover::note("peek skipped=linked_thread");
            return;
        }
        let anchor = thread
            .as_deref()
            .and_then(|id| self.parked_reading_item(&env, id));
        crate::live::RT.spawn(async move {
            let started = Instant::now();
            let peek = conn_cache::peek(&path, &env, thread.as_deref()).await;
            let anchor_hit = match (&anchor, &peek.thread) {
                (None, _) => "latest",
                (Some(item), Some(state)) if state.entries.iter().any(|e| e.id() == item) => {
                    "true"
                }
                _ => "false",
            };
            handover::note(format_args!(
                "peek ms={} shell_ok={} shell_threads={} thread={} thread_rows={} anchor_hit={anchor_hit}",
                started.elapsed().as_millis(),
                peek.shell.is_some(),
                peek.shell.as_ref().map_or(0, |shell| shell.threads.len()),
                thread.is_some(),
                peek.thread.as_ref().map_or(0, |state| state.entries.len()),
            ));
        });
    }

    /// The guest's primary connection starts (`handover.log` times it to its synced shell).
    pub(super) fn mark_guest_connect(&mut self) -> bool {
        let waiting = handover::waiting();
        if waiting {
            self.handover.connect_started = Some(Instant::now());
            self.handover.first_shell_item = None;
        }
        waiting
    }

    /// The guest's primary engine opened (or failed to), off the main thread.
    pub(super) fn note_primary_engine_open(&self, took: Duration, opened: bool) {
        if self.handover.connect_started.is_some() && handover::waiting() {
            handover::note(format_args!(
                "engine_opened engine_open_ms={} ok={opened}",
                took.as_millis()
            ));
        }
    }

    /// A primary shell item arrived while the guest's connection is traced.
    pub(super) fn trace_primary_shell_item(&mut self) {
        if let Some(started) = self.handover.connect_started {
            self.handover
                .first_shell_item
                .get_or_insert_with(|| started.elapsed());
        }
    }

    /// The primary shell synced: logs how long the guest's connection took to get there, when
    /// its first shell item came, and the transport it uses.
    pub(super) fn note_guest_shell_synced(&mut self) {
        let Some(started) = self.handover.connect_started.take() else {
            return;
        };
        if !handover::waiting() {
            return;
        }
        let first_item = self.handover.first_shell_item.take();
        let transport = match self
            .connection
            .as_ref()
            .map(conn_client::Connection::active_transport)
        {
            Some(conn_client::TransportKind::QuicV3) => "quic",
            Some(conn_client::TransportKind::WebSocketBinaryV3) => "ws3",
            Some(conn_client::TransportKind::WebSocketJsonV2) => "ws2",
            None => "none",
        };
        handover::note(format_args!(
            "shell_synced connect_to_shell_ms={} first_item_ms={} transport={transport}",
            started.elapsed().as_millis(),
            first_item.map_or_else(|| "none".to_owned(), |at| at.as_millis().to_string()),
        ));
    }

    /// The outgoing app cancelled (this copy quits, detaching, and leaves the channel to it), or
    /// exited without an outcome (it crashed: this copy takes over alone, with GO if it sent
    /// one, else with the refreshed offer's pages). Returns whether either happened.
    pub(super) fn guest_left_alone(
        &mut self,
        dir: &Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self.handover.won {
            return false;
        }
        if cutover::outcome_exists(dir) {
            handover::note("left_alone reason=cancelled");
            self.quit_cancelled_guest(cx);
            return true;
        }
        let Ok(Some(lock)) = handover::try_hold_lock(dir, handover::OUTGOING_LOCK) else {
            return false;
        };
        self.handover.outgoing_lock = Some(lock);
        let go = handover::read_message::<Go>(dir, handover::GO);
        handover::note(format_args!(
            "left_alone reason=outgoing_gone go={}",
            go.is_some()
        ));
        self.take_over_crashed_outgoing(dir, go, window, cx);
        true
    }

    /// Gives the new copy an observer session and the old process's lock (tests).
    #[cfg(test)]
    pub(super) fn set_handover_observer_for_test(
        &mut self,
        session: ObserverSession,
        outgoing_lock: Option<std::fs::File>,
    ) {
        self.handover.observer = Some(Arc::new(Mutex::new(Some(session))));
        self.handover.outgoing_lock = outgoing_lock;
        self.handover.handover_nonce = 42;
    }

    /// A cancelled (or refused) new copy quits, detaching from the browser host it only
    /// observed; it never deletes the channel (the outgoing app does, once it is gone).
    fn quit_cancelled_guest(&mut self, cx: &mut Context<'_, Self>) {
        handover_queue::stop_capture();
        self.handover.observer_page = None;
        self.quit_with_host(crate::runtime_warmup::HostQuitMode::Detach, cx);
    }

    /// The old process died without an outcome: wins `cutover_complete` under the commit lock,
    /// promotes the pages (GO's, else the refreshed offer's), takes the queue over, and — the
    /// old process's lock already held — starts the exclusive services.
    fn take_over_crashed_outgoing(
        &mut self,
        dir: &Path,
        go: Option<Go>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let session = self.handover.observer.clone();
        let host = self
            .handover
            .offer
            .as_ref()
            .and_then(|offer| offer.cef_host_incarnation)
            .filter(|_| !crate::runtime_warmup::disabled());
        let takeover_dir = dir.to_owned();
        let taking = cx.background_executor().spawn(async move {
            // Not observing yet: connect now, to the same host only.
            let session = session.or_else(|| {
                let host = host?;
                let opened =
                    ObserverSession::open(Arc::new(RuntimeHost), host.to_web(), &[]).ok()?;
                Some(Arc::new(Mutex::new(Some(opened))))
            });
            let mut pages = cutover::SessionPages(session.clone());
            (cutover::guest_takeover(&takeover_dir, &mut pages), session)
        });
        self.handover.exclusive_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (result, session) = taking.await;
            let _ = this.update_in(cx, |app, window, cx| match result {
                CutoverResult::Won => {
                    handover::note("takeover outcome=cutover_complete");
                    app.handover.observer = session;
                    app.handover.won = true;
                    handover_queue::stop_capture();
                    app.take_over(go.as_ref(), window, cx);
                    app.start_exclusive(cx);
                }
                CutoverResult::Lost => {
                    handover::note("takeover outcome=lost");
                    app.quit_cancelled_guest(cx);
                }
            });
        }));
    }

    /// Whether the guest has loaded what the user will see: the restored view settled and the
    /// restored thread's history is not still being read.
    #[cfg(test)]
    pub(super) fn guest_ready(&self, elapsed: Duration) -> bool {
        let (settled, busy) = self.guest_load_state();
        handover::is_ready(elapsed, settled, busy)
    }

    /// Whether the restored view has settled, and whether the shown thread still reads history.
    fn guest_load_state(&self) -> (bool, bool) {
        let settled = if self.shell.synchronized {
            self.pending_restore_thread_id.is_none()
        } else {
            self.offline_demo
        };
        let busy = self.layout.selected_thread_id.is_some() && self.history_busy();
        (settled, busy)
    }

    /// GO came: applies it and shows the window where the old one is, active when the old app
    /// was. Nothing is written until [`Self::commit_go`].
    fn reveal_go(&mut self, go: &Go, window: &mut Window, cx: &mut Context<'_, Self>) {
        handover::note(format_args!("go active={}", go.active));
        self.apply_handed_over(go, window, cx);
        self.reveal(Some(go), window, cx);
        // The handed-over page had keyboard focus: keys typed now wait in the queue for it.
        if go
            .pages
            .iter()
            .any(|binding| binding.focused && binding.visible)
            && let Some(focus) = self.right_panel.read(cx).observer_focus()
        {
            window.focus(&focus, cx);
        }
    }

    /// Commits: under the commit lock (off the main thread) promotes GO's pages, replays the
    /// queue so far and says DONE, then runs the cutover. Winning `outcome.json` makes this
    /// copy the one that writes state and takes input; it then waits for the old process to
    /// exit before it starts what one process at a time may hold. Losing (or a refused commit)
    /// quits, detaching, without ever taking input.
    fn commit_go(&mut self, dir: &Path, cx: &mut Context<'_, Self>) {
        let session = self.handover.observer.clone();
        let executor = cx.background_executor().clone();
        let dir = dir.to_owned();
        // Opened now, while the folder surely exists, so a cleaner removing it later cannot
        // keep this copy from seeing the old process exit. Nothing starts until the lock is ours.
        let mut file = handover::lock_file(&dir, handover::OUTGOING_LOCK).ok();
        self.handover.exclusive_task = Some(cx.spawn(async move |this, cx| {
            let commit_dir = dir.clone();
            let committing = session.clone();
            let step = executor
                .spawn(async move {
                    cutover::guest_commit(&commit_dir, &mut cutover::SessionPages(committing))
                })
                .await;
            if step == CommitStep::Refused {
                handover::note("commit refused");
                let _ = this.update(cx, |app, cx| app.quit_cancelled_guest(cx));
                return;
            }
            handover::note("done");
            let cutover_dir = dir.clone();
            let result = executor
                .spawn(async move {
                    let gone_dir = cutover_dir.clone();
                    cutover::guest_cutover(
                        &cutover_dir,
                        &mut cutover::SessionPages(session),
                        &|| handover::lock_free(&gone_dir, handover::OUTGOING_LOCK),
                        handover::POLL,
                    )
                })
                .await;
            if result == CutoverResult::Lost {
                handover::note("cutover outcome=lost");
                let _ = this.update(cx, |app, cx| app.quit_cancelled_guest(cx));
                return;
            }
            handover::note("cutover outcome=cutover_complete");
            let enabled = this.update(cx, |app, cx| {
                app.handover.won = true;
                handover_queue::stop_capture();
                handover::mark_taken_over();
                handover::take_clicks_again();
                cx.notify();
            });
            if enabled.is_err() {
                return;
            }
            // Retained: nothing exclusive starts before the old process let go of its lock.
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
        match go {
            Some(go) => self.apply_handed_over(go, window, cx),
            None => self.settle_handover_mask(None, cx),
        }
        handover::mark_taken_over();
        self.reveal(go, window, cx);
        handover::take_clicks_again();
    }

    /// Shows the window as a normal one at GO's frame (still click-through), activating it only
    /// when the old app was active, and draws a fresh frame: GPUI stopped drawing it while the old
    /// window covered it.
    fn reveal(&mut self, go: Option<&Go>, window: &mut Window, cx: &mut Context<'_, Self>) {
        let (frame, active) = go.map_or((None, false), |go| (go.frame, go.active));
        handover::take_over(window, frame, active);
        window.refresh();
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
        self.settle_handover_mask(Some(go), cx);
        self.session_saves.drop_pending_view();
        self.replace_reading_positions(&go.reading_positions);
        // Before anything returns: the live draft the reload left alone is the outgoing app's.
        if let Some(drafts) = &drafts {
            self.chat
                .update(cx, |chat, cx| chat.replace_live_draft(drafts, window, cx));
        }
        match go.selected_thread_id.as_deref() {
            Some(id) if !self.lists_thread_in(id, go.selected_environment.as_deref()) => {
                // Not listed here yet, or listed only as another environment's thread of that id:
                // it opens when GO's environment lists it, and its view waits for it.
                self.pending_restore_thread_id = None;
                self.pending_open_thread = Some(id.to_owned());
                self.handover.pending_go = Some(go.clone());
                return;
            }
            Some(id) if self.layout.selected_thread_id.as_deref() != Some(id) => {
                self.select_thread(id.to_owned(), cx);
                // Leaving the old thread parked its position here; GO's wins.
                self.replace_reading_positions(&go.reading_positions);
                self.return_shown_thread(&go.reading_positions, cx);
            }
            // The thread the guest loaded: its history read goes on unless the reader moved.
            _ => {
                let returned = self.return_shown_thread_if_moved(
                    &go.reading_positions,
                    go.selected_environment.as_deref(),
                    cx,
                );
                handover::note(format_args!("go_thread returned={returned}"));
            }
        }
        self.apply_go_view(go, window, cx);
    }

    /// Whether the list has thread `id` as `environment`'s (as history names environments). The
    /// list holds one thread per id; `None` (an outgoing app that names no environment) takes any.
    fn lists_thread_in(&self, id: &str, environment: Option<&str>) -> bool {
        self.shell.find_thread(id).is_some()
            && environment.is_none_or(|env| self.thread_env(id).unwrap_or_default() == env)
    }

    /// Whether the thread `id` waiting to open may open now: it is listed, and when it is the
    /// thread a waiting GO names, as GO's environment's.
    pub(super) fn can_open_pending_thread(&self, id: &str) -> bool {
        let environment = self
            .handover
            .pending_go
            .as_ref()
            .filter(|go| go.selected_thread_id.as_deref() == Some(id))
            .and_then(|go| go.selected_environment.as_deref());
        self.lists_thread_in(id, environment)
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
        let environment = go.selected_environment.as_deref();
        if self.layout.selected_thread_id.as_deref() == target
            && target.is_none_or(|id| self.lists_thread_in(id, environment))
        {
            if let Some(go) = self.handover.pending_go.take() {
                self.apply_go_view(&go, window, cx);
            }
        } else if self.pending_open_thread.as_deref() != target {
            self.handover.pending_go = None;
        }
    }

    /// The old process has exited (its [`handover::OUTGOING_LOCK`] is held here): finalizes
    /// the handover's replay ids on the promoted pages and hands those views to the surfaces
    /// (so none attaches twice), then starts what one process at a time may hold, and deletes
    /// the channel last.
    pub(super) fn start_exclusive(&mut self, cx: &mut Context<'_, Self>) {
        #[cfg(test)]
        self.handover
            .exclusive_steps
            .push(if self.handover.outgoing_lock.is_some() {
                "outgoing_lock"
            } else {
                "no_outgoing_lock"
            });
        handover::mark_outgoing_gone();
        self.handover.observer_task = None;
        self.handover.observer_page = None;
        let Some(session) = self.handover.observer.take() else {
            self.finish_exclusive(cx);
            return;
        };
        let nonce = self.handover.handover_nonce;
        let finalizing = cx.background_executor().spawn(async move {
            let taken = session.lock().ok().and_then(|mut session| session.take());
            if let Some(mut session) = taken {
                session.finalize(nonce);
                session.publish_promoted_views();
            }
        });
        self.handover.exclusive_task = Some(cx.spawn(async move |this, cx| {
            finalizing.await;
            let _ = this.update(cx, |app, cx| {
                #[cfg(test)]
                app.handover.exclusive_steps.push("finalize");
                app.finish_exclusive(cx);
            });
        }));
    }

    /// The exclusive start's rest: the control socket, the outbox, agent panels on every
    /// connection, preview hosting, the browser host and panel service holds, and the channel.
    fn finish_exclusive(&mut self, cx: &mut Context<'_, Self>) {
        handover::note("exclusive_started");
        self.right_panel
            .update(cx, |panel, cx| panel.clear_observer_frame(cx));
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
        // The browser host runs already when this copy promoted pages in it: releasing the hold
        // starts nothing twice, and surfaces reuse the promoted views.
        crate::runtime_warmup::release_hold(cx);
        crate::runtime_warmup::prepare_after_launch();
        #[cfg(test)]
        self.handover.exclusive_steps.push("release_hold");
        if let Some(incoming) = handover::incoming() {
            let _ = std::fs::remove_dir_all(&incoming.dir);
        }
        #[cfg(test)]
        self.handover.exclusive_steps.push("delete_channel");
        self.right_panel.update(cx, |_, cx| cx.notify());
        let released_at = Instant::now();
        let mut mask_held = self.right_panel.read(cx).handover_mask_held();
        self.handover.exclusive_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(handover::MASK_POLL).await;
                let timed_out = released_at.elapsed() >= handover::MASK_TIMEOUT;
                if mask_held {
                    let held = this.update(cx, |app, cx| {
                        app.right_panel
                            .update(cx, |panel, cx| panel.settle_handover_mask(timed_out, cx))
                    });
                    mask_held = matches!(held, Ok(true));
                }
                if timed_out {
                    // Promoted pages no surface took (a tab closed meanwhile) stay in the host.
                    observer::release_unclaimed_views();
                    return;
                }
            }
        }));
    }
}

/// After DONE the outgoing app stops queueing keys; taking the queue's lock once makes sure the
/// last captured one is written before it says it is quiesced.
fn quiesce(dir: &Path) {
    handover_queue::stop_capture();
    let _ = handover_queue::LockedQueue::lock(dir, handover_queue::QUEUE_LOCK_WAIT);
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

/// Encodes `image` and writes it whole as the channel's mask PNG. Returns whether it was written;
/// without it the new copy shows its own page loading.
async fn write_mask(image: Arc<RenderImage>, dir: PathBuf) -> bool {
    let started = Instant::now();
    let png = mask_png(&image);
    let encoded = started.elapsed();
    let written = png
        .as_deref()
        .is_some_and(|png| handover::write_file(&dir, handover::MASK, png).is_ok());
    handover::note(format_args!(
        "mask encode_ms={} write_ms={} bytes={} written={written}",
        encoded.as_millis(),
        (started.elapsed() - encoded).as_millis(),
        png.as_ref().map_or(0, Vec::len),
    ));
    written
}

/// Encodes a drawn frame (GPUI keeps CEF's BGRA pixels) as the mask PNG.
fn mask_png(image: &RenderImage) -> Option<Vec<u8>> {
    let size = image.size(0);
    let width = u32::try_from(size.width.0).ok()?;
    let height = u32::try_from(size.height.0).ok()?;
    handover::encode_mask(width, height, image.as_bytes(0)?)
}
