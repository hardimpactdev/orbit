//! The app's side of an update handover ([`crate::handover`]): the "Update ready" click in the
//! outgoing app, and the quiet guest and its takeover in the new copy.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use conn_panel_browser::handover_observer::{
    self as observer, OBSERVER_FRAME_WAIT, ObserverFallback, ObserverSession, PageId, RuntimeHost,
};
use conn_panel_browser::handover_queue;
use conn_state::WindowGroupId;
use gpui_kit::{App, AsyncWindowContext, Context, Task, WeakEntity, Window};

use super::ConnMacApp;
use super::auto_reload::{self, AutoRestore, PreGo};
use super::panel_windows::CarriedPages;
use crate::handover::cutover::{
    self, ClientPages, CommitStep, CutoverResult, HandoverPageBinding, HostIncarnation, Offer,
    OutgoingEnd, PagePlace, SharedSession,
};
use crate::handover::prewarm::{self, RetireReason};
use crate::handover::{self, Blocking as _, Go, Ready, Started};
use crate::session_state::SessionState;
use crate::update_check::WarmCheck;

/// How often a pre-warm launch looks for STARTED and READY (it is off the click's path).
const PREWARM_POLL: Duration = Duration::from_millis(100);

/// How often the new copy reads the visible pages' Observer frames.
const OBSERVER_PAINT_POLL: Duration = Duration::from_millis(33);

/// How long the new copy waits before it asks a browser host again that did not answer.
const OBSERVER_RETRY: Duration = Duration::from_millis(250);

/// How long the new copy's commit waits for its connection to the browser host, when GO comes
/// before it: well within the outgoing app's wait for DONE.
const OBSERVER_CONNECT_WAIT: Duration = Duration::from_secs(1);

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
    pub(super) task: Option<Task<()>>,
    /// The question whether to restart, while it is open ([`ConnMacApp::ask_before_restart`]).
    asking: Option<Task<()>>,
    /// The new copy's wait for the old process to exit, then its placeholder's.
    exclusive_task: Option<Task<()>>,
    /// The new copy's control socket, started once the old process has exited.
    deferred_control: Option<DeferredControl>,
    /// [`handover::OUTGOING_LOCK`]: the outgoing app's own, or the one the new copy took once
    /// the old process exited.
    pub(super) outgoing_lock: Option<std::fs::File>,
    /// The outgoing app's channel while it prepares, so a quit can cancel.
    pub(super) channel: Option<PathBuf>,
    /// GO's view for a thread this copy does not list yet; it applies once that thread opens.
    pending_go: Option<Go>,
    /// When the guest's primary connection started, until its shell synced (`handover.log`).
    connect_started: Option<Instant>,
    /// When that connection's first shell item came (`handover.log`).
    first_shell_item: Option<Duration>,
    /// The handover's nonce (the input queue's replay ids name it).
    pub(super) handover_nonce: u64,
    /// The new copy's `offer.json`, when it matches the outgoing app.
    pub(super) offer: Option<Offer>,
    /// The new copy's read-only observer of the outgoing app's pages, then its promoted pages.
    observer: Option<SharedSession>,
    /// The visible pages, each with where its Observer frames paint in place of its web surface:
    /// one in the right panel, and one in each window.
    pub(super) observed: Vec<(PagePlace, u64)>,
    /// The observer is still connecting.
    pub(super) observer_pending: bool,
    /// Reads and paints the visible pages' Observer frames.
    observer_task: Option<Task<()>>,
    /// The new copy's valid offer named no CEF host: its READY says so
    /// ([`handover::Ready::observer_no_host`]).
    observer_no_host: bool,
    /// The running browser host is of another version ([`handover::Ready::observer_other_build`]).
    observer_other_build: bool,
    /// The channel that input comes through for the pages this copy won, until the old process is
    /// gone.
    input_from: Option<PathBuf>,
    /// The new copy won `outcome.json`.
    won: bool,
    /// The outgoing app's panel window that had the keyboard at GO.
    key_at_go: Option<WindowGroupId>,
    /// The background pre-warmed guest of an installed update (at most one), outgoing side.
    pub(super) prewarm: Option<WarmGuest>,
    /// When to pre-warm, keep or retire it, and how failures back off.
    pub(super) planner: prewarm::Planner,
    /// Deep links that came while this copy was a guest: handled once it alone owns the app.
    pub(super) deferred_deep_links: Vec<String>,
    /// Why warm guests were retired, in order (tests).
    #[cfg(test)]
    pub(super) retired: Vec<RetireReason>,
    /// How many pre-warms launched (tests).
    #[cfg(test)]
    pub(super) prewarm_launches: usize,
    /// How many clicks handed over to a warm guest (tests).
    #[cfg(test)]
    pub(super) prewarm_consumed: usize,
    /// What `handover.log` said at the last cutover (tests).
    #[cfg(test)]
    pub(super) last_timings: Option<String>,
    /// The steps of the exclusive start, in order (tests).
    #[cfg(test)]
    pub(super) exclusive_steps: Vec<&'static str>,
    /// How many handovers started (tests).
    #[cfg(test)]
    pub(super) starts: usize,
}

/// A pre-warmed guest of the installed update, as the outgoing app tracks it.
pub(super) struct WarmGuest {
    /// Its channel.
    pub(super) dir: PathBuf,
    /// The commit it runs (`warm_bundle_commit`).
    pub(super) commit: String,
    pub(super) warmed_at: Instant,
    /// Its OS-verified identity, once it said STARTED and READY.
    pub(super) started: Option<Started>,
    /// It said READY and verified.
    pub(super) ready: bool,
    /// What its READY said about this app's CEF host and its Observer frames (`None` from a
    /// guest too old to say, or before READY).
    pub(super) observer: Option<handover::ObserverReport>,
    /// Whether its READY said the offer named no CEF host ([`handover::Ready::observer_no_host`];
    /// `None` from a guest too old to say, or before READY).
    pub(super) observer_no_host: Option<bool>,
    /// Whether its READY said the running host is of another version
    /// ([`handover::Ready::observer_other_build`]).
    pub(super) observer_other_build: Option<bool>,
    /// Whether a CEF host was present when its offer was written: anything but
    /// [`super::auto_reload::host_absent`]. A guest offered none can only take over while none runs.
    pub(super) offered_cef_host: bool,
    /// The nonce `offer.json` names (its input queue's replay ids).
    pub(super) handover_nonce: u64,
    /// [`handover::OUTGOING_LOCK`], held while it waits.
    pub(super) outgoing_lock: Option<std::fs::File>,
    /// Its launch and its wait for READY.
    pub(super) task: Option<Task<()>>,
}

/// What a click does with the warm guest, once revalidated.
pub(super) enum WarmUse {
    /// Hand over to it: only GO is left.
    Use(WarmGuest),
    /// None runs, or it was unusable and is retired: a cold handover.
    Cold,
    /// The installed bundle is the running commit again: nothing to hand over to.
    RolledBack,
}

/// The `handover.log` fields of a finished cutover: the click to DONE and GO to DONE apart, and
/// whether a pre-warmed guest took the click.
pub(crate) fn done_timings(
    prewarm_used: bool,
    click_to_done: Duration,
    go_to_done: Option<Duration>,
) -> String {
    format!(
        "prewarm_used={prewarm_used} click_to_done_ms={} go_to_done_ms={}",
        click_to_done.as_millis(),
        go_to_done.map_or_else(|| "none".to_owned(), |took| took.as_millis().to_string()),
    )
}

/// What [`ConnMacApp::send_go`] did.
pub(super) enum GoSent {
    /// GO is out, with its `active`.
    Sent(bool),
    /// These pages opened since the seal: they are captured from here, and are sealed next.
    Unsealed(ClientPages),
    /// Something of this app could not be saved: the new copy would never see it.
    NotSaved,
    /// It could not be sent, or a window went to the Dock or full screen: the handover is off.
    Failed,
}

/// Why nothing was prepared. The handover is off, and nothing was captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NotPrepared {
    /// A window is in the Dock or full screen.
    WindowAway,
    /// Something of this app could not be saved.
    NotSaved,
}

/// What the user hears of a handover that is off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Say {
    /// Something could not be saved, so this app goes on.
    NotSaved,
    /// The update's browser cannot hold the pages: whether to restart.
    OtherBrowser,
}

/// Why the update can only restart Conn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestartReason {
    /// A window is in the Dock or full screen, with panels open in windows.
    WindowAway,
    /// It brings another browser version, and pages are open.
    OtherBrowser,
}

/// The READY report of a guest whose Observer `painted` a rendered frame of every visible page, or
/// `connected` to the host; `visible` says the offer had a visible page to paint.
pub(crate) fn observer_report(
    painted: bool,
    connected: bool,
    visible: bool,
) -> handover::ObserverReport {
    match (painted, connected, visible) {
        (true, _, _) => handover::ObserverReport::Painted,
        (false, true, false) => handover::ObserverReport::NoVisiblePage,
        (false, true, true) => handover::ObserverReport::NoFrame,
        (false, false, _) => handover::ObserverReport::Unavailable,
    }
}

/// What the new copy's READY says in [`handover::Ready::observer_no_host`] for its `offer`
/// (`None`: no valid offer): `true` only for a valid offer that named no CEF host. No offer, or
/// a host this copy failed to observe, is `false`.
pub(crate) fn observer_no_host(offer: Option<&Offer>) -> bool {
    offer.is_some_and(|offer| offer.cef_host_incarnation.is_none())
}

#[cfg(test)]
thread_local! {
    /// The browser host this test's new copy asks, in place of the real one.
    pub(crate) static OBSERVER_HOST_FOR_TEST: std::cell::RefCell<
        Option<Arc<dyn observer::ObserverHost>>,
    > = const { std::cell::RefCell::new(None) };
    /// The window can hand over in this test, at a stand-in spot (tests have no bundle).
    pub(crate) static PREWARM_SPOT_FOR_TEST: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Identity a test can put in the real offer without connecting to a host.
    pub(super) static HOST_FOR_TEST: std::cell::Cell<Option<HostIncarnation>> =
        const { std::cell::Cell::new(None) };
    /// Whether a test's pre-warm launch succeeds (tests never run `open`).
    pub(crate) static PREWARM_LAUNCH_SUCCEEDS: std::cell::Cell<bool> =
        const { std::cell::Cell::new(true) };
}

/// Launches the pre-warmed copy.
#[cfg(not(test))]
fn launch_prewarm(bundle: &Path, args: &[String]) -> std::io::Result<()> {
    handover::launch(bundle, args)
}

#[cfg(test)]
fn launch_prewarm(_bundle: &Path, _args: &[String]) -> std::io::Result<()> {
    if PREWARM_LAUNCH_SUCCEEDS.with(std::cell::Cell::get) {
        Ok(())
    } else {
        Err(std::io::Error::other("no launch in this test"))
    }
}

impl ConnMacApp {
    /// The sidebar update button: hands over to the new version, after an agent request ends
    /// unless the user clicks again. Only an exclusive app hands over: a guest (pre-warmed or
    /// not) never starts a nested one.
    pub(crate) fn click_update(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !handover::exclusive() {
            return;
        }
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

    /// The idle gate opened ([`super::auto_reload`]): hands over to the warm guest exactly as a
    /// click would, once it revalidates. Without a usable warm guest nothing happens (an
    /// automatic reload never restarts cold).
    pub(super) fn start_auto_handover(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.session_saves.quitting || !handover::exclusive() {
            return;
        }
        let started = Instant::now();
        match self.take_usable_prewarm(cx) {
            WarmUse::Use(warm) => self.consume_prewarm(warm, started, true, window, cx),
            WarmUse::Cold => handover::note("auto_reload skipped reason=no_usable_guest"),
            WarmUse::RolledBack => {
                self.available_update = None;
                cx.notify();
            }
        }
    }

    /// The update can only restart Conn, and the pages of all windows and threads load again. So
    /// nothing happens before the user agrees.
    fn ask_before_restart(
        &mut self,
        why: RestartReason,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.handover.state = HandoverUiState::Idle;
        cx.notify();
        if self.handover.asking.is_some() {
            return;
        }
        let detail = match why {
            RestartReason::WindowAway => {
                "A Conn window is in the Dock or full screen, so this update restarts Conn. The \
                 pages of all windows and threads load again: text typed in them is lost, and what \
                 runs in them stops. To keep them, bring that window back first."
            }
            RestartReason::OtherBrowser => {
                "This update brings another version of the built-in browser, so it restarts Conn. \
                 The pages of all windows and threads load again: text typed in them is lost, and \
                 what runs in them stops."
            }
        };
        let answer = window.prompt(
            gpui_kit::PromptLevel::Info,
            "Restart Conn for the update?",
            Some(detail),
            &["Restart now", "Not now"],
            cx,
        );
        self.handover.asking = Some(cx.spawn_in(window, async move |this, cx| {
            let restart = answer.await == Ok(0);
            let _ = this.update_in(cx, |app, window, cx| {
                app.handover.asking = None;
                if restart {
                    app.restart_for_update(window, cx);
                }
            });
        }));
    }

    /// Hands over to the new version when every window can, else restarts as before.
    fn start_handover(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.session_saves.quitting || !handover::exclusive() {
            return;
        }
        if self.has_panel_windows(cx) && !self.windows_can_hand_over(window, cx) {
            self.ask_before_restart(RestartReason::WindowAway, window, cx);
            return;
        }
        let clicked = Instant::now();
        #[cfg(test)]
        {
            self.handover.starts += 1;
        }
        self.handover.state = HandoverUiState::Idle;
        match self.take_usable_prewarm(cx) {
            WarmUse::Use(warm) => {
                self.consume_prewarm(warm, clicked, false, window, cx);
                return;
            }
            WarmUse::Cold => {}
            WarmUse::RolledBack => {
                // The installed bundle is the running commit again: there is nothing to hand
                // over to, and the update button goes.
                self.available_update = None;
                self.handover.task = None;
                cx.notify();
                return;
            }
        }
        let Some((bundle, below, frame, nonce)) = self.handover_spot(window, cx) else {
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
        // The new copy loads what is on disk now. Only the save right before GO counts.
        self.flush_all_state_now(Some(window), cx);
        handover::note(format_args!(
            "flush ms={}",
            flush_started.elapsed().as_millis()
        ));
        // Before `open`: the new copy reads which host and pages it may observe.
        let handover_nonce = cutover::new_handover_nonce();
        self.handover.handover_nonce = handover_nonce;
        let (offer, _) = self.current_offer(handover_nonce, cx);
        if let Err(err) = handover::write_message(&dir, cutover::OFFER, &offer) {
            log::warn!("handover: could not write the offer: {err}");
        }
        handover::note(format_args!(
            "offer pages={} windows={} host={}",
            offer.pages.len(),
            offer.window_count(),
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
            prewarm: false,
        };
        let args = handover::arguments(prior, &launch);
        handover::note("click prewarm_used=false");
        self.handover.task = Some(cx.spawn_in(window, async move |this, cx| {
            let executor = cx.background_executor().clone();
            let launch = executor.spawn(async move {
                let started = Instant::now();
                (handover::launch(&bundle, &args), started.elapsed())
            });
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
            let ready = loop {
                if launched.is_err() {
                    break None;
                }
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
                    let ready = handover::read_message::<Ready>(&dir, handover::READY);
                    if let Some(ready) = ready.filter(|ready| ready.pid == started.pid) {
                        handover::note(format_args!(
                            "ready pid={} ms={}",
                            started.pid,
                            launched_at.elapsed().as_millis()
                        ));
                        break Some(ready);
                    }
                    if handover::lock_free(&dir, handover::INCOMING_LOCK) {
                        handover::note("not_ready reason=guest_exited");
                        break None;
                    }
                }
                if launched_at.elapsed() >= handover::READY_TIMEOUT {
                    handover::note("timeout waiting=ready");
                    break None;
                }
            };
            hand_over_ready(
                this,
                cx,
                dir,
                started,
                ready,
                handover_nonce,
                clicked,
                false,
                None,
            )
            .await;
        }));
    }

    /// The offer of this app's pages now: its own verified identity, its CEF host, its panel
    /// windows and every live page, with a handle on each page's commands.
    pub(super) fn current_offer(&self, handover_nonce: u64, cx: &mut App) -> (Offer, ClientPages) {
        let mut live = self.right_panel.read(cx).handover_pages(cx);
        live.extend(self.window_pages(cx));
        let cef_host_incarnation = conn_web::host_runtime::HostRuntime::global()
            .incarnation()
            .map(HostIncarnation::from_web);
        #[cfg(test)]
        let cef_host_incarnation = HOST_FOR_TEST.get().or(cef_host_incarnation);
        let offer = Offer {
            outgoing: cutover::own_identity(),
            cef_host_incarnation,
            handover_nonce,
            pages: live.iter().map(|(binding, _)| binding.clone()).collect(),
            // A window that cannot hand over stops the handover where that is decided.
            group_windows: self.group_windows(cx).ok().flatten(),
            profile: self.bound_profile(),
        };
        let clients = ClientPages(
            live.into_iter()
                .filter_map(|(binding, live)| Some((binding.page, live.client?)))
                .collect(),
        );
        (offer, clients)
    }

    /// The running bundle, this window's number and frame and a nonce, when the app can hand over:
    /// a visible, plain window of a bundle still at its launch path, outside automation, and every
    /// panel window beside it is visible and plain too.
    fn handover_spot(
        &self,
        window: &Window,
        cx: &mut App,
    ) -> Option<(PathBuf, i64, handover::Frame, String)> {
        self.group_windows(cx).ok()?;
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

    /// Writes session state (with the live focus), drafts, sidebar, panels, panel windows and what
    /// Database could not save before now.
    /// Whether all of it is on disk.
    pub(super) fn flush_all_state_now(
        &mut self,
        window: Option<&Window>,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        [
            self.flush_session_state_now(window, cx),
            self.flush_drafts_sync(cx),
            self.sidebar.save(),
            self.flush_thread_panels_sync(cx),
            self.flush_panel_windows_now(cx),
            #[cfg(feature = "panel-database")]
            conn_panel_database::DatabasePanel::save_now(cx),
        ]
        .into_iter()
        .all(|saved| saved)
    }

    /// READY came and the new copy verified: saves, refreshes `offer.json` with the pages now (so a
    /// new copy whose outgoing app dies before GO finds them) and starts queueing their keys.
    /// Returns the pages, which every way out needs to give the keys back. Agent calls drain and
    /// the pages are sealed next, off the main thread; [`Self::send_go`] says everything as it is
    /// then.
    pub(super) fn prepare_go(
        &mut self,
        dir: &Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<ClientPages, NotPrepared> {
        if self.has_panel_windows(cx) && !self.windows_can_hand_over(window, cx) {
            handover::note("abort reason=window_away sealed=false");
            return Err(NotPrepared::WindowAway);
        }
        if !self.flush_all_state_now(Some(window), cx) {
            handover::note("abort reason=not_saved sealed=false");
            return Err(NotPrepared::NotSaved);
        }
        let handover_nonce = self.handover.handover_nonce;
        let (offer, pages) = self.current_offer(handover_nonce, cx);
        if let Err(err) = handover::write_message(dir, cutover::OFFER, &offer) {
            log::warn!("handover: could not refresh the offer: {err}");
        }
        capture_input(dir, handover_nonce, &offer.pages);
        Ok(pages)
    }

    /// GO for `offer`: this app as it is now, with what it saved last.
    fn go(&self, offer: Offer, window: &Window, cx: &mut Context<'_, Self>) -> Go {
        let state = self.current_session_state(cx);
        let session = state.clone();
        let open_draft_id = self
            .draft
            .as_ref()
            .filter(|_| self.layout.selected_thread_id.is_none())
            .map(|draft| draft.draft_id.clone());
        // Named as the history and reading positions name it.
        let selected_environment = state
            .selected_thread_id
            .as_deref()
            .map(|id| self.thread_env(id).unwrap_or_default().to_owned());
        Go {
            active: handover::app_active(),
            frame: handover::outgoing_spot(window).map(|(_, frame)| frame),
            selected_thread_id: state.selected_thread_id,
            selected_environment,
            reading_positions: state.reading_positions,
            sidebar_scroll_y: state.sidebar_scroll_y,
            composer_selection: state.composer_selection,
            focused_surface: state.focused_surface,
            handover_nonce: offer.handover_nonce,
            pages: offer.pages,
            // Filled in once the tabs are detached.
            preview_tabs: Vec::new(),
            session: Some(session),
            open_draft_id,
            group_windows: offer.group_windows,
            profile: offer.profile,
        }
    }

    /// The pages are sealed and every agent call answered: saves for the last time and stops
    /// writing, detaches the preview tabs without closing a record (GO hands each exact record
    /// over), hands activation over and sends GO, with every window and page as it is now. Nothing
    /// goes while a page is not in `sealed`, or when this last save fails.
    pub(super) fn send_go(
        &mut self,
        incoming: u32,
        dir: &Path,
        sealed: &ClientPages,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> GoSent {
        let (offer, live) = self.current_offer(self.handover.handover_nonce, cx);
        let unsealed = live.without(sealed);
        if !unsealed.0.is_empty() {
            capture_input(dir, offer.handover_nonce, &offer.pages);
            return GoSent::Unsealed(unsealed);
        }
        if self.has_panel_windows(cx) && !self.windows_can_hand_over(window, cx) {
            handover::note("abort reason=window_away sealed=true");
            return GoSent::Failed;
        }
        if !self.flush_all_state_now(Some(window), cx) {
            handover::note("abort reason=not_saved sealed=true");
            return GoSent::NotSaved;
        }
        handover::set_handed_over(true);
        self.announce_panel_groups();
        let mut go = self.go(offer, window, cx);
        // Revalidated now: GO's `active` holds only while this app still is the active one, it
        // is frontmost and its window with the keyboard is on the active Space
        // ([`handover::may_activate`], the rule the new copy applies too); otherwise the windows
        // swap in place, unactivated.
        let live_active = go.active;
        let pair = handover::HandoverPair {
            outgoing: std::process::id(),
            incoming,
        };
        let active = go.active
            && handover::may_activate(
                go.active,
                pair,
                self.foreground_at(go.key_group(), window, cx),
            );
        go.active = active;
        self.handover.key_at_go = go.key_group().cloned();
        go.preview_tabs = self.detach_preview_for_handover();
        handover::stop_taking_clicks();
        // While this app is still the active one: the new copy may activate itself, and this app
        // activates it too, as the system may refuse the new copy's own request.
        let activated = handover::hand_activation_to(incoming, active, live_active, &mut |pid| {
            handover::yield_to(pid);
            handover::activate_app(pid)
        });
        if let Some(activated) = activated {
            handover::note(format_args!(
                "yield_to pid={incoming} activate_from_outgoing={activated}"
            ));
        }
        if let Err(err) = handover::write_message(dir, handover::GO, &go) {
            log::warn!("handover: could not send GO: {err}");
            handover::note(format_args!("go_failed error={err}"));
            return GoSent::Failed;
        }
        handover::note(format_args!(
            "go active={active} pages={} windows={} key_window={} preview_tabs={}",
            go.pages.len(),
            go.group_windows.as_ref().map_or(0, |now| now.windows.len()),
            if go.key_group().is_some() {
                "panel"
            } else {
                "main"
            },
            go.preview_tabs.len()
        ));
        GoSent::Sent(active)
    }

    /// Stops hosting preview tabs for a handover, without closing a record, and keeps any sync
    /// from hosting them again until the handover ends. Returns each tab's exact record.
    pub(crate) fn detach_preview_for_handover(
        &mut self,
    ) -> Vec<conn_panel_browser::preview_host::HandoverPreviewTab> {
        self.preview_detached_for_handover = true;
        self.preview_host.detach_all()
    }

    /// Tells every server whether this copy answers for its panel windows: the one that owns the app
    /// does. One that handed over answers again when that is called off.
    pub(super) fn announce_panel_groups(&self) {
        for connection in self.connection.iter().chain(&self.linked_connections()) {
            connection.set_hosts_panel_groups(handover::exclusive());
        }
    }

    /// The handover was called off: this app takes clicks and writes again (what changed while it
    /// had handed over, too), and stays.
    pub(super) fn go_on(&mut self, cx: &mut Context<'_, Self>) {
        handover::take_clicks_again();
        handover::set_handed_over(false);
        self.announce_panel_groups();
        // Agents may call again, and the tabs register again under the records they had.
        handover::admit_agent_calls();
        self.preview_detached_for_handover = false;
        self.sync_preview_host(cx);
        self.flush_all_state_now(None, cx);
    }

    /// The handover was called off, and its pages and keys are back ([`cutover::give_back`]):
    /// another one may start.
    pub(crate) fn fail_handover(&mut self, cx: &mut Context<'_, Self>) {
        self.go_on(cx);
        self.handover.outgoing_lock = None;
        self.handover.channel = None;
        self.handover.state = HandoverUiState::Failed;
        cx.notify();
    }

    /// Runs this app as the bundle `bundle` (tests have none).
    #[cfg(test)]
    pub(crate) fn set_running_bundle_for_test(
        &mut self,
        bundle: Option<crate::update_check::RunningBundle>,
    ) {
        self.running_bundle = bundle;
    }

    /// Gives this app a warm guest in `dir` (tests).
    #[cfg(test)]
    pub(crate) fn set_prewarm_for_test(
        &mut self,
        dir: PathBuf,
        commit: &str,
        started: Option<Started>,
        ready: bool,
    ) {
        self.handover.prewarm = Some(WarmGuest {
            dir,
            commit: commit.to_owned(),
            warmed_at: Instant::now(),
            started,
            ready,
            observer: None,
            observer_no_host: None,
            observer_other_build: None,
            offered_cef_host: true,
            handover_nonce: 7,
            outgoing_lock: None,
            task: None,
        });
    }

    /// Gives this app a READY warm guest in `dir` whose offer had a CEF host or not, and whose
    /// READY said `observer` and `observer_no_host` (tests).
    #[cfg(test)]
    pub(crate) fn set_reported_prewarm_for_test(
        &mut self,
        dir: PathBuf,
        commit: &str,
        offered_cef_host: bool,
        observer: Option<handover::ObserverReport>,
        observer_no_host: Option<bool>,
    ) {
        self.handover.prewarm = Some(WarmGuest {
            dir,
            commit: commit.to_owned(),
            warmed_at: Instant::now(),
            started: Some(cutover::own_identity()),
            ready: true,
            observer,
            observer_no_host,
            observer_other_build: None,
            offered_cef_host,
            handover_nonce: 7,
            outgoing_lock: None,
            task: None,
        });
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
        // This app and its pages end.
        handover_queue::give_up();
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

    // ---- Pre-warm (outgoing side) ------------------------------------------------------

    /// The warm guest, when a click may hand over to it: revalidated right now, never from the
    /// update poll's cache. The installed bundle is re-read synchronously and must still be the
    /// guest's commit, and the guest must be READY and still the process it was (pid and start
    /// time, its [`handover::INCOMING_LOCK`] held, no outcome yet). A guest that fails is
    /// retired.
    pub(super) fn take_usable_prewarm(&mut self, cx: &mut Context<'_, Self>) -> WarmUse {
        let Some(warm) = self.handover.prewarm.as_ref() else {
            return WarmUse::Cold;
        };
        let check = self
            .running_bundle
            .as_ref()
            .map_or(WarmCheck::RolledBack, |bundle| {
                bundle.revalidate_warm(&warm.commit)
            });
        // Offered while this app ran no browser host: it could take over none of the pages now.
        let missed_host = !warm.offered_cef_host && !self.cef_host_absent(cx);
        let alive = warm.ready
            && warm.started.is_some_and(cutover::verified_alive)
            && !handover::lock_free(&warm.dir, handover::INCOMING_LOCK)
            && !cutover::outcome_exists(&warm.dir);
        let rejected = match check {
            WarmCheck::Current if alive && missed_host => Some(RetireReason::HostStarted),
            WarmCheck::Current if alive => None,
            WarmCheck::Current => Some(RetireReason::Stale),
            WarmCheck::Superseded => Some(RetireReason::NewerCommit),
            WarmCheck::RolledBack => Some(RetireReason::RolledBack),
        };
        handover::note(format_args!(
            "click_revalidate check={check:?} ready={} alive={alive}",
            warm.ready
        ));
        let Some(reason) = rejected else {
            return self
                .handover
                .prewarm
                .take()
                .map_or(WarmUse::Cold, WarmUse::Use);
        };
        self.retire_prewarm(reason, cx);
        if reason == RetireReason::RolledBack {
            WarmUse::RolledBack
        } else {
            WarmUse::Cold
        }
    }

    /// Hands over to the revalidated warm guest: it is READY already, so only GO is left
    /// (refresh `offer.json`, freeze and seal, drain, detach the previews, GO, cut over).
    fn consume_prewarm(
        &mut self,
        mut warm: WarmGuest,
        clicked: Instant,
        auto: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        #[cfg(test)]
        {
            self.handover.prewarm_consumed += 1;
        }
        if let Some(task) = warm.task.take() {
            task.detach();
        }
        let WarmGuest {
            dir,
            commit,
            started,
            observer,
            observer_no_host,
            observer_other_build,
            offered_cef_host,
            handover_nonce,
            outgoing_lock,
            warmed_at,
            ..
        } = warm;
        handover::note(format_args!(
            "{} prewarm_used=true pid={} warm_ms={}",
            if auto { "auto_reload" } else { "click" },
            started.map_or(0, |started| started.pid),
            warmed_at.elapsed().as_millis()
        ));
        // An automatic handover checks the gate again right before GO, and gives the guest
        // back as it was when a signal turned busy meanwhile.
        let restore = auto.then(|| AutoRestore {
            dir: dir.clone(),
            commit,
            warmed_at,
            started,
            observer,
            observer_no_host,
            observer_other_build,
            offered_cef_host,
        });
        let ready = Ready {
            pid: started.map_or(0, |started| started.pid),
            observer,
            observer_no_host,
            observer_other_build,
        };
        self.handover.outgoing_lock = outgoing_lock;
        self.handover.channel = Some(dir.clone());
        self.handover.handover_nonce = handover_nonce;
        self.handover.state = HandoverUiState::Preparing;
        cx.notify();
        self.handover.task = Some(cx.spawn_in(window, async move |this, cx| {
            hand_over_ready(
                this,
                cx,
                dir,
                started,
                Some(ready),
                handover_nonce,
                clicked,
                true,
                restore,
            )
            .await;
        }));
    }

    /// The window's spot for a pre-warm (as a click's).
    fn prewarm_spot(
        &self,
        window: &Window,
        cx: &mut App,
    ) -> Option<(PathBuf, i64, handover::Frame, String)> {
        #[cfg(test)]
        if PREWARM_SPOT_FOR_TEST.with(std::cell::Cell::get) && self.group_windows(cx).is_ok() {
            let frame = handover::Frame::new(0.0, 0.0, 1280.0, 800.0)?;
            let bundle = PathBuf::from("/nonexistent/Conn.app");
            return Some((bundle, 1, frame, handover::new_nonce()?));
        }
        self.handover_spot(window, cx)
    }

    /// After an update poll: pre-warms the installed update, keeps the warm guest, or retires
    /// it ([`prewarm::Planner::decide`]).
    pub(super) fn reconcile_prewarm(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let eligible = self.prewarm_spot(window, cx).is_some();
        self.reconcile_prewarm_at(eligible, Instant::now(), window, cx);
    }

    /// [`Self::reconcile_prewarm`] with the window's eligibility and the time given.
    pub(super) fn reconcile_prewarm_at(
        &mut self,
        eligible: bool,
        now: Instant,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let installed = self
            .available_update
            .as_ref()
            .map(|update| update.new_commit.clone());
        let committing = !matches!(
            self.handover.state,
            HandoverUiState::Idle | HandoverUiState::Failed
        ) || self.handover.channel.is_some();
        let poll = prewarm::Poll {
            exclusive: handover::exclusive() && !self.session_saves.quitting,
            installed: installed.as_deref(),
            eligible,
            committing,
        };
        let warm = self.handover.prewarm.as_ref().map(|warm| prewarm::Warm {
            commit: &warm.commit,
            warmed_at: warm.warmed_at,
        });
        let commit = match self.handover.planner.decide(warm, poll, now) {
            prewarm::Action::Idle | prewarm::Action::Keep => return,
            prewarm::Action::Start(commit) => commit,
            prewarm::Action::Retire { reason, then } => {
                self.retire_prewarm(reason, cx);
                let Some(commit) = then else { return };
                commit
            }
        };
        // Use the very identity we will write. A guest without one can only observe absence.
        // Defer an unknown host without consuming a retry or interfering with a manual click.
        let (offer, _) = self.current_offer(cutover::new_handover_nonce(), cx);
        if offer.cef_host_incarnation.is_none() && !self.cef_host_absent(cx) {
            return;
        }
        self.start_prewarm(commit, offer, window, cx);
    }

    /// Launches the installed update `commit` as a pre-warmed guest behind this window: it
    /// reads the state written now, observes the visible pages and says READY, and waits.
    fn start_prewarm(
        &mut self,
        commit: String,
        offer: Offer,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.handover.prewarm.is_some() || !handover::exclusive() {
            return;
        }
        let Some((bundle, below, frame, nonce)) = self.prewarm_spot(window, cx) else {
            return;
        };
        let pid = std::process::id();
        let dir = handover::channel_dir(&std::env::temp_dir(), pid, &nonce);
        let locked = handover::create_channel(&dir)
            .and_then(|()| handover::hold_lock(&dir, handover::OUTGOING_LOCK));
        let lock = match locked {
            Ok(lock) => lock,
            Err(err) => {
                log::warn!("handover: could not prepare a pre-warm: {err}");
                let _ = std::fs::remove_dir_all(&dir);
                self.handover.planner.note_failure(Instant::now());
                return;
            }
        };
        #[cfg(test)]
        {
            self.handover.prewarm_launches += 1;
        }
        // The guest loads what is on disk now; GO carries what changes before the click.
        self.flush_all_state_now(Some(window), cx);
        let handover_nonce = offer.handover_nonce;
        let offered_cef_host = offer.cef_host_incarnation.is_some();
        if let Err(err) = handover::write_message(&dir, cutover::OFFER, &offer) {
            log::warn!("handover: could not write the pre-warm offer: {err}");
            let _ = std::fs::remove_dir_all(&dir);
            self.handover.planner.note_failure(Instant::now());
            return;
        }
        let prior = std::env::args()
            .skip(1)
            .filter(|arg| conn_desktop::control::parse_deep_link(arg).is_none());
        let launch = handover::Launch {
            pid,
            nonce,
            below,
            frame,
            prewarm: true,
        };
        let args = handover::arguments(prior, &launch);
        handover::note(format_args!(
            "prewarm_start commit={} pages={} windows={} host={} offered_cef_host={offered_cef_host}",
            commit.get(..7).unwrap_or(&commit),
            offer.pages.len(),
            offer.window_count(),
            offer.cef_host_incarnation.is_some()
        ));
        let warmed_at = Instant::now();
        let wait_dir = dir.clone();
        let task = cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let launched = executor
                .spawn(async move { launch_prewarm(&bundle, &args) })
                .await;
            if let Err(err) = &launched {
                handover::note(format_args!("prewarm_launch_failed error={err}"));
            }
            // Counted in polls, so the deadline holds under a test clock too.
            let polls = prewarm::PREWARM_READY_TIMEOUT.as_millis() / PREWARM_POLL.as_millis();
            let mut started: Option<Started> = None;
            let mut report = None;
            let mut waited = 0;
            let ready = launched.is_ok()
                && loop {
                    executor.timer(PREWARM_POLL).await;
                    waited += 1;
                    if started.is_none() {
                        started = handover::read_message(&wait_dir, handover::STARTED);
                    }
                    if let Some(started) = started {
                        let ready =
                            handover::read_message::<handover::Ready>(&wait_dir, handover::READY);
                        if let Some(ready) = ready.filter(|ready| ready.pid == started.pid) {
                            report = Some(ready);
                            break true;
                        }
                        if handover::lock_free(&wait_dir, handover::INCOMING_LOCK) {
                            break false;
                        }
                    }
                    if waited >= polls {
                        break false;
                    }
                };
            let verified = ready && started.is_some_and(cutover::verified_alive);
            let _ = this.update(cx, |app, cx| {
                app.prewarm_settled(&wait_dir, started, verified, report, warmed_at, cx);
            });
        });
        self.handover.prewarm = Some(WarmGuest {
            dir,
            commit,
            warmed_at,
            started: None,
            ready: false,
            observer: None,
            observer_no_host: None,
            observer_other_build: None,
            offered_cef_host,
            handover_nonce,
            outgoing_lock: Some(lock),
            task: Some(task),
        });
    }

    /// The pre-warm in `dir` said READY (`report`, and verified), or failed.
    pub(super) fn prewarm_settled(
        &mut self,
        dir: &Path,
        started: Option<Started>,
        ready: bool,
        report: Option<handover::Ready>,
        warmed_at: Instant,
        cx: &mut Context<'_, Self>,
    ) {
        let observer = report.and_then(|report| report.observer);
        let observer_no_host = report.and_then(|report| report.observer_no_host);
        let Some(warm) = self
            .handover
            .prewarm
            .as_mut()
            .filter(|warm| warm.dir == dir)
        else {
            // Retired (or replaced) meanwhile.
            return;
        };
        if ready {
            warm.started = started;
            warm.ready = true;
            warm.observer = observer;
            warm.observer_no_host = observer_no_host;
            warm.observer_other_build = report.and_then(|report| report.observer_other_build);
            self.handover.planner.note_ready();
            handover::note(format_args!(
                "prewarm_ready pid={} ms={} observer={observer:?} observer_no_host={observer_no_host:?}",
                started.map_or(0, |started| started.pid),
                warmed_at.elapsed().as_millis()
            ));
        } else {
            warm.started = started.or(warm.started);
            self.retire_prewarm(RetireReason::Failed, cx);
            self.handover.planner.note_failure(Instant::now());
            handover::note(format_args!(
                "prewarm_backoff failures={}",
                self.handover.planner.failures()
            ));
        }
    }

    /// Retires the warm guest: publishes the cancel (it quits on its own, detached, leaving the
    /// browser host and the preview tabs alone), then off the main thread waits for it to exit,
    /// ending it only while its verified pid and start time still match, and deletes its
    /// channel. This app is never disturbed.
    pub(super) fn retire_prewarm(&mut self, reason: RetireReason, cx: &mut Context<'_, Self>) {
        let Some(retiring) = self.cancel_prewarm(reason) else {
            return;
        };
        if cfg!(test) || !retiring.signal {
            retiring.finish_without_waiting();
            return;
        }
        cx.background_executor()
            .spawn(async move { retiring.finish() })
            .detach();
    }

    /// Cmd+Q: retires the warm guest without waiting for it (it quits on its own).
    pub(super) fn retire_prewarm_on_quit(&mut self) {
        if let Some(retiring) = self.cancel_prewarm(RetireReason::Shutdown) {
            retiring.finish_without_waiting();
        }
    }

    /// Takes the warm guest and publishes its cancel.
    fn cancel_prewarm(&mut self, reason: RetireReason) -> Option<Retiring> {
        let mut warm = self.handover.prewarm.take()?;
        #[cfg(test)]
        self.handover.retired.push(reason);
        if let Some(task) = warm.task.take() {
            task.detach();
        }
        let started = warm
            .started
            .or_else(|| handover::read_message(&warm.dir, handover::STARTED));
        let end = cutover::resolve_cancel(&warm.dir, started, &cutover::verified_alive);
        handover::note(format_args!(
            "prewarm_retire reason={} commit={} ready={} end={end:?}",
            reason.as_str(),
            warm.commit.get(..7).unwrap_or(&warm.commit),
            warm.ready
        ));
        Some(Retiring {
            dir: warm.dir,
            started,
            signal: matches!(end, OutgoingEnd::Rollback { retire_guest: true }),
            outgoing_lock: warm.outgoing_lock,
        })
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
        self.peek_device_cache();
        let offer = handover::read_message::<Offer>(&incoming.dir, cutover::OFFER)
            .filter(|offer| offer.outgoing.pid == incoming.from);
        self.handover.observer_no_host = observer_no_host(offer.as_ref());
        if let Some(offer) = offer {
            self.take_offer(offer, &incoming.dir, cx);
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
            // READY needs, for every window, an Observer frame that was read, is non-empty and was
            // painted in the web surface's place (never a ring generation), or it goes without.
            let since = Instant::now();
            let report = loop {
                let Ok(settled) = this.read_with(cx, |app, cx| app.observer_settled(cx)) else {
                    return;
                };
                if let Some(report) = settled {
                    handover::note(format_args!(
                        "observer painted={} ms={}",
                        report == handover::ObserverReport::Painted,
                        since.elapsed().as_millis()
                    ));
                    break report;
                }
                if since.elapsed() >= OBSERVER_FRAME_WAIT {
                    handover::note("observer fallback=none reason=no_rendered_frame");
                    let _ = this.update(cx, |app, cx| app.stop_waiting_for_frames(cx));
                    break handover::ObserverReport::NoFrame;
                }
                cx.background_executor().timer(handover::POLL).await;
            };
            // No pause before showing: under the old window GPUI does not draw, and the reveal
            // draws a fresh frame ([`Self::reveal`]). A pre-warmed copy may wait many minutes,
            // while the old windows move: its own stay invisible until GO places them.
            let shown = this.update_in(cx, |app, window, cx| {
                if !handover::prewarmed() {
                    handover::show_under(window, incoming.below);
                    app.show_group_windows_under(cx);
                }
            });
            if shown.is_err() {
                return;
            }
            let said = this.read_with(cx, |app, _| {
                let slot = &app.handover;
                (slot.observer_no_host, slot.observer_other_build)
            });
            let Ok((no_host, other_build)) = said else {
                return;
            };
            let ready = handover::Ready {
                pid: std::process::id(),
                observer: Some(report),
                observer_no_host: Some(no_host),
                observer_other_build: Some(other_build),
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
                        app.reveal_go(&go, dir, window, cx);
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
            let mut cancelled = false;
            let pair = handover::HandoverPair {
                outgoing: incoming.from,
                incoming: std::process::id(),
            };
            loop {
                // Read live before every retry: a switch of app or Space since GO ends them.
                let step = this.update_in(cx, |app, window, cx| {
                    handover::activation_step(
                        go.active,
                        handover::app_active(),
                        revealed.elapsed(),
                        retried,
                        cutover::outcome_exists(dir),
                        pair,
                        app.foreground_at(go.key_group(), window, cx),
                    )
                });
                match step {
                    Ok(handover::ActivationStep::Done) | Err(_) => break,
                    Ok(handover::ActivationStep::Cancel) => {
                        cancelled = true;
                        break;
                    }
                    Ok(handover::ActivationStep::Retry) => {
                        retried = true;
                        let _ = this.update_in(cx, |app, window, cx| {
                            app.activate_at(go.key_group(), window, cx);
                        });
                    }
                    Ok(handover::ActivationStep::Wait) => {}
                }
                cx.background_executor().timer(handover::POLL).await;
            }
            let waited = revealed.elapsed();
            let _ = this.update_in(cx, |app, window, cx| {
                handover::note(format_args!(
                    "take_over active={} waited_ms={} retried={retried} \
                     activation_cancelled={cancelled} {}",
                    go.active,
                    waited.as_millis(),
                    handover::window_state(window),
                ));
                app.commit_go(dir, cx);
            });
        }));
    }

    /// Takes the outgoing app's offer: observes its visible pages, and opens a concealed window
    /// under each of its panel windows.
    pub(super) fn take_offer(&mut self, offer: Offer, dir: &Path, cx: &mut Context<'_, Self>) {
        self.handover.handover_nonce = offer.handover_nonce;
        self.start_observer(&offer, dir, cx);
        self.adopt_bound_profile(offer.profile, cx);
        if let Some(now) = &offer.group_windows {
            let pages = carried_pages(Some(&offer), Some(now), &offer.pages, false);
            self.match_group_windows(Some(now), pages, cx);
        }
        self.handover.offer = Some(offer);
    }

    /// Connects read-only to the outgoing app's CEF host, when it is the one `offer` names, and
    /// observes the visible pages; keys typed into them are queued. A host that could not be asked
    /// is asked again, for as long as this copy waits: it has its pages all the same. Without one
    /// (none runs, or one of another version) this copy can take over no page.
    fn start_observer(&mut self, offer: &Offer, dir: &Path, cx: &mut Context<'_, Self>) {
        let browser = observer_host();
        #[cfg(test)]
        let scripted = OBSERVER_HOST_FOR_TEST.with_borrow(Option::is_some);
        #[cfg(not(test))]
        let scripted = false;
        if crate::runtime_warmup::disabled() && !scripted {
            handover::note("observer skipped reason=no_cef");
            return;
        }
        let Some(host) = offer.cef_host_incarnation else {
            handover::note("observer skipped reason=no_host");
            return;
        };
        let visible = cutover::visible_pages(&offer.pages);
        capture_input(dir, offer.handover_nonce, &offer.pages);
        self.handover.observer_pending = true;
        self.handover.observed.clone_from(&visible);
        let pages: Vec<PageId> = visible.iter().map(|(_, page)| PageId(*page)).collect();
        self.handover.observer_task = Some(cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let mut asked = 0;
            let opened = loop {
                let (browser, pages) = (Arc::clone(&browser), pages.clone());
                let opened = executor
                    .run_blocking(move || ObserverSession::open(browser, host.to_web(), &pages))
                    .await;
                match opened {
                    // The host was busy, starting or leaving. It may answer the next time.
                    Err(why @ ObserverFallback::Failed(_)) if handover::waiting() => {
                        if asked == 0 {
                            handover::note(format_args!("observer waits reason={why:?}"));
                        }
                        asked += 1;
                        executor.timer(OBSERVER_RETRY).await;
                    }
                    opened => break opened,
                }
            };
            match opened {
                Ok(session) => {
                    let shared = this.update(cx, |app, _| app.observer_connected(session));
                    if let Ok(shared) = shared {
                        paint_observed(this, shared, cx).await;
                    }
                }
                Err(why) => {
                    handover::note(format_args!("observer fallback=none reason={why:?}"));
                    let _ = this.update(cx, |app, _| {
                        app.handover.observer_pending = false;
                        app.handover.observer_other_build = why == ObserverFallback::OtherBuild;
                        app.handover.observed.clear();
                    });
                }
            }
        }));
    }

    /// The observer connected: what it does not observe has no frames to wait for.
    pub(super) fn observer_connected(&mut self, session: ObserverSession) -> SharedSession {
        self.handover
            .observed
            .retain(|(_, page)| session.observes(PageId(*page)));
        handover::note(format_args!(
            "observer connected observed={}",
            self.handover.observed.len()
        ));
        let shared: SharedSession = Arc::new(Mutex::new(Some(session)));
        self.handover.observer = Some(Arc::clone(&shared));
        self.handover.observer_pending = false;
        shared
    }

    /// Paints `image`, a rendered Observer frame of `page`, where the page shows.
    pub(super) fn paint_observed_frame(
        &self,
        place: &PagePlace,
        page: u64,
        image: Arc<gpui_kit::RenderImage>,
        cx: &mut Context<'_, Self>,
    ) {
        match place {
            PagePlace::RightPanel => self.right_panel.update(cx, |panel, cx| {
                panel.set_observer_frame(page, image, cx);
            }),
            PagePlace::Window(_) => self.paint_in_window(page, &image, cx),
        }
    }

    fn paints_observed(&self, place: &PagePlace, page: u64, cx: &App) -> bool {
        match place {
            PagePlace::RightPanel => self.right_panel.read(cx).observer_paints(page),
            PagePlace::Window(panel) => self.window_paints(panel, page, cx),
        }
    }

    /// What READY says of the Observer, once a rendered frame of the visible page of every window
    /// is painted, or it is known that there is none to wait for. `None` until then.
    pub(super) fn observer_settled(&self, cx: &App) -> Option<handover::ObserverReport> {
        let slot = &self.handover;
        let waits = |(place, page): &(PagePlace, u64)| !self.paints_observed(place, *page, cx);
        if slot.observer_pending || slot.observed.iter().any(waits) {
            return None;
        }
        let visible = slot
            .offer
            .as_ref()
            .map_or(0, |offer| cutover::visible_pages(&offer.pages).len());
        Some(observer_report(
            visible > 0 && slot.observed.len() == visible,
            slot.observer.is_some(),
            visible > 0,
        ))
    }

    /// READY goes without the frames that did not come: those places stay empty. The session stays
    /// for the commit, also one that still connects.
    pub(super) fn stop_waiting_for_frames(&mut self, cx: &App) {
        let mut observed = std::mem::take(&mut self.handover.observed);
        observed.retain(|(place, page)| self.paints_observed(place, *page, cx));
        self.handover.observed = observed;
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
        // A pre-warmed copy may be minutes old: before GO, it takes over alone only while the
        // installed bundle is still its own build (read from disk now). Otherwise it quits,
        // detached, and writes nothing.
        if go.is_none() && handover::is_prewarm() && !self.prewarm_build_still_installed() {
            handover::note("left_alone refused=build_not_installed");
            self.quit_cancelled_guest(cx);
            return true;
        }
        self.take_over_crashed_outgoing(dir, go, window, cx);
        true
    }

    /// Whether the bundle installed at this copy's launch path is still the build it runs.
    fn prewarm_build_still_installed(&self) -> bool {
        self.running_bundle
            .as_ref()
            .is_some_and(crate::update_check::RunningBundle::still_installed)
    }

    /// Takes over with `go`, then runs the exclusive start as once the old process exited
    /// (tests).
    #[cfg(test)]
    pub(crate) fn take_over_and_start_exclusive_for_test(
        &mut self,
        go: &Go,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        self.take_over(Some(go), window, cx);
        self.start_exclusive(cx);
    }

    /// Paints the Observer frames of the session it has, as once it connected (tests).
    #[cfg(test)]
    pub(super) fn paint_observed_for_test(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(session) = self.handover.observer.clone() {
            self.handover.observer_task = Some(cx.spawn(async move |this, cx| {
                paint_observed(this, session, cx).await;
            }));
        }
    }

    /// Gives the new copy an observer session and the old process's lock (tests).
    #[cfg(test)]
    pub(super) fn set_handover_observer_for_test(
        &mut self,
        session: ObserverSession,
        outgoing_lock: Option<std::fs::File>,
    ) {
        self.observer_connected(session);
        self.handover.outgoing_lock = outgoing_lock;
        self.handover.handover_nonce = 42;
    }

    /// A cancelled (or refused) new copy quits, detaching from the browser host it only
    /// observed; it never deletes the channel (the outgoing app does, once it is gone). Its windows
    /// go at once, and the outgoing app may be the active one again.
    /// Keys that still come here are queued for that app until this one has exited.
    fn quit_cancelled_guest(&mut self, cx: &mut Context<'_, Self>) {
        self.handover.observed.clear();
        if let Some(pair) = handover::incoming_pair() {
            handover::yield_to(pair.outgoing);
        }
        handover::hide_all();
        self.quit_with_host(crate::runtime_warmup::HostQuitMode::Detach, cx);
    }

    /// The old process died without an outcome: wins `cutover_complete` under the commit lock,
    /// promotes the pages (GO's, else the refreshed offer's), takes the queue over, and — the
    /// old process's lock already held — starts the exclusive services. Without GO the panel
    /// windows are those of the saved file.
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
        // Refreshed right before the old process sealed its pages, and read before the channel goes.
        let offer = handover::read_message::<Offer>(dir, cutover::OFFER);
        let takeover_dir = dir.to_owned();
        let dir = dir.to_owned();
        let browser = observer_host();
        let taking = cx.background_executor().run_blocking(move || {
            // Not observing yet: connect now, to the same host only.
            let session = session.or_else(|| {
                let host = host?;
                let opened = ObserverSession::open(browser, host.to_web(), &[]).ok()?;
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
                    if go.is_none() {
                        // No GO: what the old process wrote last is the truth, read before this
                        // copy writes anything.
                        app.reload_persisted_state(window, cx);
                        app.take_file_windows(offer.as_ref(), cx);
                    }
                    app.handover.input_from = Some(dir.clone());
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

    /// The old process died before GO: its file says which panel windows there are, and `offer`
    /// which page each of their panels had.
    fn take_file_windows(&mut self, offer: Option<&Offer>, cx: &mut Context<'_, Self>) {
        let windows = offer.and_then(|offer| offer.group_windows.as_ref());
        let bindings = offer
            .map(|offer| offer.pages.as_slice())
            .unwrap_or_default();
        let pages = carried_pages(offer, windows, bindings, true);
        self.leave_windows_to_the_file(pages, cx);
    }

    /// GO came: applies it and shows every window where the old one is, active when the old app
    /// was. Nothing is written until [`Self::commit_go`].
    pub(super) fn reveal_go(
        &mut self,
        go: &Go,
        dir: &Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        handover::note(format_args!("go active={}", go.active));
        // The pages can be others than the offer named: their keys and frames count from now on.
        if handover_queue::capturing() {
            capture_input(dir, go.handover_nonce, &go.pages);
        }
        if self.handover.observer.is_some() || self.handover.observer_pending {
            self.handover.observed = cutover::visible_pages(&go.pages);
        }
        self.apply_handed_over(go, window, cx);
        self.reveal(Some(go), window, cx);
        // The handed-over page had keyboard focus: keys typed now wait in the queue for it. A
        // panel window sees to its own ([`Self::reveal_group_windows`]).
        if go.pages.iter().any(|binding| {
            binding.focused && binding.visible && binding.owner.place() == PagePlace::RightPanel
        }) && let Some(focus) = self.right_panel.read(cx).observer_focus()
        {
            window.focus(&focus, cx);
        }
    }

    /// Commits: under the commit lock (off the main thread) promotes GO's pages, all of them or
    /// none, replays the queue so far and says DONE, then runs the cutover. Winning `outcome.json`
    /// makes this copy the one that writes state and takes input; it then waits for the old process
    /// to exit before it starts what one process at a time may hold. Losing (or a refused commit)
    /// quits, detaching, without ever taking input.
    pub(super) fn commit_go(&mut self, dir: &Path, cx: &mut Context<'_, Self>) {
        let executor = cx.background_executor().clone();
        let dir = dir.to_owned();
        // Opened now, while the folder surely exists, so a cleaner removing it later cannot
        // keep this copy from seeing the old process exit. Nothing starts until the lock is ours.
        let mut file = handover::lock_file(&dir, handover::OUTGOING_LOCK).ok();
        self.handover.exclusive_task = Some(cx.spawn(async move |this, cx| {
            let since = Instant::now();
            // GO came while this copy still connects to the host: without the connection no page
            // could be promoted.
            let session = loop {
                let state = this.read_with(cx, |app, _| {
                    (app.handover.observer_pending, app.handover.observer.clone())
                });
                let Ok((pending, session)) = state else {
                    return;
                };
                if !pending {
                    break session;
                }
                if since.elapsed() >= OBSERVER_CONNECT_WAIT {
                    // Without one the commit is refused, unless GO has no page.
                    break None;
                }
                cx.background_executor().timer(handover::POLL).await;
            };
            let commit_dir = dir.clone();
            let committing = session.clone();
            let step = executor
                .run_blocking(move || {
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
            let cutting = session.clone();
            let result = executor
                .run_blocking(move || {
                    let gone_dir = cutover_dir.clone();
                    cutover::guest_cutover(
                        &cutover_dir,
                        &mut cutover::SessionPages(cutting),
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
                app.handover.input_from = Some(dir.clone());
                handover::mark_taken_over();
                handover::take_clicks_again();
                app.save_handed_over_groups(cx);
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
                // Keys typed into either window until then reach their page as they come.
                let (dir, session) = (dir.clone(), session.clone());
                executor
                    .run_blocking(move || {
                        cutover::follow_queue(&dir, &mut cutover::SessionPages(session));
                    })
                    .await;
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
        handover::mark_taken_over();
        self.reveal(go, window, cx);
        handover::take_clicks_again();
        self.save_handed_over_groups(cx);
    }

    /// Shows every window as a normal one at GO's frame (still click-through), activating the one
    /// that had the keyboard only when the old app was active, and draws a fresh frame: GPUI
    /// stopped drawing them while the old windows covered them.
    fn reveal(&mut self, go: Option<&Go>, window: &mut Window, cx: &mut Context<'_, Self>) {
        let (frame, go_active) = go.map_or((None, false), |go| (go.frame, go.active));
        // Never from GO's captured `active` alone: the user may have switched apps or Spaces
        // since the outgoing app sent it.
        let key = go.and_then(Go::key_group).cloned();
        let now = self.foreground_at(key.as_ref(), window, cx);
        let active = go_active
            && handover::incoming_pair()
                .is_some_and(|pair| handover::may_activate(go_active, pair, now));
        if go_active && !active {
            handover::note("activation suppressed reason=foreground_or_space_changed");
        }
        self.promote_prewarmed(frame, active, window, cx);
        if let (Some(incoming), Some(_)) = (handover::incoming(), go) {
            // Among the other windows where its counterpart is now.
            handover::show_under(window, incoming.below);
        }
        handover::take_over(window, frame, active && key.is_none());
        window.refresh();
        cx.notify();
        // After the windows that GO named and this copy had not opened yet are there.
        let app = cx.weak_entity();
        cx.defer(move |cx| {
            let key = key.filter(|_| active);
            let _ = app.update(cx, |app, cx| app.reveal_group_windows(key.as_ref(), cx));
        });
    }

    /// A pre-warmed copy becomes a regular app (Dock icon) as GO (or a takeover alone)
    /// arrives: placed right under the old window at `frame` first, so it never shows on top of
    /// another app. It activates only through `active` (GO's), in [`handover::take_over`].
    fn promote_prewarmed(
        &mut self,
        frame: Option<handover::Frame>,
        active: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !handover::is_prewarm() || !handover::mark_promoted() {
            return;
        }
        if let Some(incoming) = handover::incoming() {
            handover::conceal(window, frame.unwrap_or(incoming.frame), incoming.below);
        }
        self.conceal_group_windows(cx);
        cx.set_activation_policy(gpui_kit::ActivationPolicy::Regular);
        handover::note(format_args!(
            "prewarm_promoted policy=regular active={active}"
        ));
    }

    /// Reads every state file the old process wrote last and applies it as the truth: session
    /// (sidebar, project, thread), panel layout and widths, and the drafts, which replace the
    /// ones held here (deleted ones go). A pre-warmed copy's takeover without GO runs it before
    /// it writes anything.
    pub(super) fn reload_persisted_state(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let session = self.adopt_saved_session();
        let drafts = self.restore_saved_drafts(cx);
        self.reload_layout_files(cx);
        #[cfg(feature = "panel-database")]
        conn_panel_database::DatabasePanel::reload_saved(cx);
        if let Some(session) = &session {
            self.apply_session_layout(session);
            match session.selected_thread_id.as_deref() {
                Some(id) if self.shell.find_thread(id).is_none() => {
                    self.pending_restore_thread_id = None;
                    self.pending_open_thread = Some(id.to_owned());
                }
                Some(id) if self.layout.selected_thread_id.as_deref() != Some(id) => {
                    self.select_thread(id.to_owned(), cx);
                }
                _ => {}
            }
        }
        if let Some(drafts) = &drafts {
            self.chat
                .update(cx, |chat, cx| chat.replace_live_draft(drafts, window, cx));
            self.prune_drafts_to(drafts, cx);
        }
        cx.notify();
    }

    /// Reads `session_state.json` and takes it as written. `None` without a session file path.
    fn adopt_saved_session(&mut self) -> Option<SessionState> {
        let path = self.session_saves.path.clone()?;
        let saved = SessionState::load_from(&path);
        self.session_saves.adopt_written(saved.clone());
        Some(saved)
    }

    /// Re-reads the sidebar's prefs (widths) and every thread's panel layout.
    fn reload_layout_files(&mut self, cx: &mut Context<'_, Self>) {
        self.sidebar.reload_prefs();
        let (sidebar_width, panel_width) = self.sidebar.saved_widths();
        if let Some(width) = sidebar_width {
            self.layout.set_sidebar_width(width);
        }
        if let Some(width) = panel_width {
            self.layout.set_right_panel_width(width);
        }
        self.reload_thread_panels(cx);
    }

    /// The session's sidebar and selected project, exactly.
    fn apply_session_layout(&mut self, session: &SessionState) {
        if let Some(open) = session.sidebar_open {
            self.layout.sidebar_open = open;
        }
        self.layout.selected_project_id = session.selected_project_id.clone();
    }

    /// Switches to the new-thread draft `draft_id` the outgoing app showed. Returns whether it
    /// is open now.
    fn open_handed_over_draft(&mut self, draft_id: &str, cx: &mut Context<'_, Self>) -> bool {
        if self
            .draft
            .as_ref()
            .is_some_and(|draft| draft.draft_id == draft_id)
        {
            return true;
        }
        let Some(session) = self.drafts.take(draft_id) else {
            return false;
        };
        self.park_active_draft();
        self.pending_restore_thread_id = None;
        // The keyboard follows GO's focus ([`Self::apply_go_view`]), not the switch.
        self.activate_draft(session, None, cx);
        true
    }

    /// Reads the state files the outgoing app wrote last, then applies GO: its session state
    /// authoritatively (sidebar, project, thread or new-thread draft, panel layout), its panel
    /// windows, and the drafts file as the exact set of drafts (sent or discarded ones go), then
    /// its view.
    fn apply_handed_over(&mut self, go: &Go, window: &mut Window, cx: &mut Context<'_, Self>) {
        let saved = self.adopt_saved_session();
        // GO's own session wins; an older outgoing app sends none, and its file is as fresh.
        let session = go.session.clone().or(saved);
        let drafts = self.restore_saved_drafts(cx);
        self.reload_layout_files(cx);
        #[cfg(feature = "panel-database")]
        conn_panel_database::DatabasePanel::reload_saved(cx);
        // Before anything derives a page's key: this copy may have started under another profile.
        self.adopt_bound_profile(go.profile, cx);
        let windows = go.group_windows.as_ref();
        let pages = carried_pages(self.handover.offer.as_ref(), windows, &go.pages, true);
        self.match_group_windows(windows, pages, cx);
        // Each preview tab the outgoing app detached registers under exactly its record once
        // hosting starts ([`Self::finish_exclusive`]).
        self.preview_host.expect_transferred(&go.preview_tabs);
        self.session_saves.drop_pending_view();
        self.replace_reading_positions(&go.reading_positions);
        if let Some(session) = &session {
            self.apply_session_layout(session);
        }
        // Before anything returns: the live draft the reload left alone is the outgoing app's.
        if let Some(drafts) = &drafts {
            self.chat
                .update(cx, |chat, cx| chat.replace_live_draft(drafts, window, cx));
        }
        let waiting = self.apply_go_selection(go, cx);
        // After the switch, which parks the draft it leaves: only the file's drafts stay.
        if let Some(drafts) = &drafts {
            self.prune_drafts_to(drafts, cx);
        }
        if !waiting {
            self.apply_go_view(go, window, cx);
        }
    }

    /// Opens GO's thread or new-thread draft. Returns whether its view waits for a thread not
    /// listed yet.
    fn apply_go_selection(&mut self, go: &Go, cx: &mut Context<'_, Self>) -> bool {
        match go.selected_thread_id.as_deref() {
            Some(id) if !self.lists_thread_in(id, go.selected_environment.as_deref()) => {
                // Not listed here yet, or listed only as another environment's thread of that id:
                // it opens when GO's environment lists it, and its view waits for it.
                self.pending_restore_thread_id = None;
                self.pending_open_thread = Some(id.to_owned());
                self.handover.pending_go = Some(go.clone());
                return true;
            }
            None if go.open_draft_id.is_some() => {
                let draft_id = go.open_draft_id.as_deref().unwrap_or_default();
                let opened = self.open_handed_over_draft(draft_id, cx);
                handover::note(format_args!("go_draft opened={opened}"));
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
        false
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

    /// A deep link arrived. Until this copy alone owns the app (a guest, pre-warmed or not, or
    /// one whose old process still runs) it is kept for later and nothing activates: a hidden
    /// guest never comes forward. Returns whether it was handled now (then the window
    /// activates).
    pub(crate) fn open_deep_link(&mut self, url: String, cx: &mut Context<'_, Self>) -> bool {
        if handover::waiting() || handover::outgoing_alive() {
            handover::note("deep_link deferred=true");
            self.handover.deferred_deep_links.push(url);
            return false;
        }
        self.handle_deep_link(&url, cx);
        true
    }

    /// Deep links kept while this copy was a guest (tests).
    #[cfg(test)]
    pub(crate) fn deferred_deep_links_for_test(&self) -> &[String] {
        &self.handover.deferred_deep_links
    }

    /// The old process has exited (its [`handover::OUTGOING_LOCK`] is held here): delivers the last
    /// queued keys and holds what comes now for the surfaces ([`deliver_last_keys`]), finalizes the
    /// handover's replay ids on the promoted pages and hands those views to the surfaces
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
        self.handover.observer_task = None;
        self.handover.observed.clear();
        let input_from = self.handover.input_from.take();
        let Some(session) = self.handover.observer.take() else {
            // Without a session this copy won no page, so nothing was captured for one.
            handover_queue::give_up();
            self.finish_exclusive(true, cx);
            return;
        };
        let nonce = self.handover.handover_nonce;
        let finalizing = cx.background_executor().run_blocking(move || {
            let taken = session.lock().ok().and_then(|mut session| session.take());
            let Some(mut session) = taken else {
                return true;
            };
            let delivered = input_from.is_none_or(|dir| deliver_last_keys(&dir, &mut session));
            session.finalize(nonce);
            session.publish_promoted_views();
            delivered
        });
        self.handover.exclusive_task = Some(cx.spawn(async move |this, cx| {
            let delivered = finalizing.await;
            let _ = this.update(cx, |app, cx| {
                #[cfg(test)]
                app.handover.exclusive_steps.push("finalize");
                app.finish_exclusive(delivered, cx);
            });
        }));
    }

    /// The exclusive start's rest: the control socket, the outbox, agent panels on every
    /// connection, preview hosting, the browser host and panel service holds, and the channel, once
    /// all that was queued in it is `delivered`.
    fn finish_exclusive(&mut self, delivered: bool, cx: &mut Context<'_, Self>) {
        // Not before: a surface takes its page once the old process counts as gone, and one that did
        // so while the last keys were on their way would take the page from under them.
        handover::mark_outgoing_gone();
        handover::note("exclusive_started");
        // Before any panel asks for its session: what the old process recorded last.
        conn_panel_browser::panel_session::PanelSessions::reload_ledger(cx);
        self.resume_tab_sync(cx);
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
        // From here this copy answers for the windows too.
        self.announce_panel_groups();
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
        self.restore_panel_windows(cx);
        // Deep links that came while this copy was a guest: this copy owns the app now.
        let links = std::mem::take(&mut self.handover.deferred_deep_links);
        for url in &links {
            self.handle_deep_link(url, cx);
        }
        if !links.is_empty() {
            cx.activate(true);
        }
        // The browser host runs already when this copy promoted pages in it: releasing the hold
        // starts nothing twice, and surfaces reuse the promoted views.
        crate::runtime_warmup::release_hold();
        crate::runtime_warmup::start_exclusive(cx, handover::exclusive);
        #[cfg(test)]
        self.handover.exclusive_steps.push("release_hold");
        if let Some(incoming) = handover::incoming().filter(|_| delivered) {
            let _ = std::fs::remove_dir_all(&incoming.dir);
        }
        #[cfg(test)]
        self.handover.exclusive_steps.push("delete_channel");
        self.right_panel.update(cx, |_, cx| cx.notify());
        // Surfaces mount on the promoted views at once; nothing waits on a stand-in frame.
        // Promoted pages no surface took (a tab closed meanwhile) are let go later.
        self.handover.exclusive_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(handover::VIEW_CLAIM_TIMEOUT)
                .await;
            observer::release_unclaimed_views();
            handover_queue::release_held();
        }));
    }
}

/// How a try to hand over went on past READY.
struct Attempt {
    /// This app's pages: all that were captured, sealed yet or not. Every way out gives their keys
    /// back through these.
    pages: ClientPages,
    /// GO is out.
    go_sent: Option<Instant>,
    go_active: bool,
    /// The new copy may be signalled: its identity verified.
    may_signal: bool,
}

/// Why it is off before the two copies decided it between them.
enum Off {
    /// This app is closing.
    Gone,
    /// An automatic one waits: the warm copy stays as it was.
    Deferred(auto_reload::AutoReloadBlocker),
    /// The warm copy was offered no browser host, and this app runs one now.
    Stale,
    /// The new copy goes, and the user may hear why.
    Cancelled(Option<Say>),
}

/// The outgoing app once the new copy `started` said READY (`None`: it did not): seals, drains,
/// sends GO and cuts over, or calls the handover off. `clicked` is when the user clicked;
/// `prewarm_used` says a pre-warmed guest took the click (`handover.log`).
///
/// Whatever way it ends, what was typed for the pages since [`ConnMacApp::prepare_go`] is
/// delivered by the copy that has them then: the new one, or this one ([`cutover::give_back`]).
#[expect(
    clippy::too_many_arguments,
    reason = "the click's whole state, moved into its task"
)]
pub(super) async fn hand_over_ready(
    this: WeakEntity<ConnMacApp>,
    cx: &mut AsyncWindowContext,
    dir: PathBuf,
    started: Option<Started>,
    ready: Option<Ready>,
    handover_nonce: u64,
    clicked: Instant,
    prewarm_used: bool,
    auto: Option<AutoRestore>,
) {
    let executor = cx.background_executor().clone();
    let mut attempt = Attempt {
        pages: ClientPages::default(),
        go_sent: None,
        go_active: false,
        may_signal: true,
    };
    let tried = match (ready, started) {
        (Some(ready), Some(started)) => {
            try_hand_over(
                &this,
                cx,
                &dir,
                started,
                &ready,
                auto.as_ref(),
                &mut attempt,
            )
            .await
        }
        _ => {
            log::warn!("handover: the new version did not become ready");
            Err(Off::Cancelled(None))
        }
    };
    let (end, say) = match tried {
        Ok(end) => (end, None),
        Err(Off::Gone) => return,
        Err(Off::Cancelled(say)) => {
            let cancel_dir = dir.clone();
            let end = executor
                .run_blocking(move || {
                    cutover::resolve_cancel(&cancel_dir, started, &cutover::verified_alive)
                })
                .await;
            (end, say)
        }
        Err(off @ (Off::Deferred(_) | Off::Stale)) => {
            let (pages, back_dir) = (attempt.pages, dir.clone());
            let delivered = executor
                .run_blocking(move || {
                    cutover::give_back(&back_dir, &pages, handover_nonce, handover::POLL)
                })
                .await;
            let Some(restore) = auto else { return };
            let _ = this.update(cx, |app, cx| {
                match off {
                    Off::Deferred(blocker) => app.defer_auto_handover(restore, blocker, cx),
                    _ => app.retire_stale_auto_handover(restore, cx),
                }
                if !delivered {
                    // Its queue still holds keys, which a later GO would replay.
                    app.retire_prewarm(RetireReason::Failed, cx);
                }
            });
            return;
        }
    };
    match end {
        OutgoingEnd::QuitDetach => {
            // The new copy won `cutover_complete`: it is never signalled; this app
            // detaches and quits, which lets go of [`handover::OUTGOING_LOCK`]. Until then its
            // keys go on being queued, for the new copy.
            let timings = done_timings(
                prewarm_used,
                clicked.elapsed(),
                attempt.go_sent.map(|sent| sent.elapsed()),
            );
            handover::note(format_args!("outcome cutover_complete {timings}"));
            let go_active = attempt.go_active;
            let _ = this.update_in(cx, |app, window, cx| {
                #[cfg(test)]
                {
                    app.handover.last_timings = Some(timings.clone());
                }
                // Still active: the system refused the new copy's own request, so hand
                // it over once more from here. Behind another app, or once the user switched
                // apps or Spaces after GO, nothing is asked.
                let key = app.key_group(cx);
                let now = app.foreground_at(key.as_ref(), window, cx);
                let still_active = started.is_some_and(|started| {
                    handover::final_activation(
                        go_active,
                        handover::app_active(),
                        handover::HandoverPair {
                            outgoing: std::process::id(),
                            incoming: started.pid,
                        },
                        now,
                    )
                });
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
            // The new copy may be the active app since GO. While the user is still in one of the
            // two, this app and its window with the keyboard get it back.
            let go_active = attempt.go_active;
            let _ = this.update_in(cx, |app, window, cx| {
                let key = app.handover.key_at_go.take();
                let now = app.foreground_at(key.as_ref(), window, cx);
                let pair = started.map(|started| handover::HandoverPair {
                    outgoing: std::process::id(),
                    incoming: started.pid,
                });
                if pair.is_some_and(|pair| handover::may_activate(go_active, pair, now)) {
                    app.activate_at(key.as_ref(), window, cx);
                }
            });
            let (pages, may_signal) = (attempt.pages, attempt.may_signal);
            let guest_dir = dir.clone();
            let gone = executor
                .run_blocking(move || {
                    if retire_guest {
                        cutover::retire_guest(&guest_dir, started, may_signal, handover::POLL)
                    } else {
                        handover::lock_free(&guest_dir, handover::INCOMING_LOCK)
                    }
                })
                .await;
            // The windows work again now. Their pages do once the host answers, and keys go on
            // being queued for them until then.
            let _ = this.update(cx, |app, cx| app.go_on(cx));
            executor
                .run_blocking(move || {
                    let delivered =
                        cutover::give_back(&dir, &pages, handover_nonce, handover::POLL);
                    if gone && delivered {
                        let _ = std::fs::remove_dir_all(&dir);
                    }
                })
                .await;
            let _ = this.update_in(cx, |app, window, cx| {
                app.fail_handover(cx);
                match say {
                    Some(Say::NotSaved) => app.say_not_saved(window, cx),
                    Some(Say::OtherBrowser) => {
                        app.ask_before_restart(RestartReason::OtherBrowser, window, cx);
                    }
                    None => {}
                }
            });
        }
    }
}

/// The new copy is READY: everything up to what the two copies decided between them.
async fn try_hand_over(
    this: &WeakEntity<ConnMacApp>,
    cx: &mut AsyncWindowContext,
    dir: &Path,
    started: Started,
    ready: &Ready,
    auto: Option<&AutoRestore>,
    attempt: &mut Attempt,
) -> Result<OutgoingEnd, Off> {
    let executor = cx.background_executor().clone();
    // An automatic handover checks the gate before anything is captured, and once more right
    // before the pages are sealed: a signal that turned busy in between defers it.
    let gate = |cx: &mut AsyncWindowContext| -> Result<(), Off> {
        let Some(restore) = auto else {
            return Ok(());
        };
        let decision = this.update_in(cx, |app, window, cx| {
            auto_reload::pre_go(&app.pre_go_signals(restore, window, cx))
        });
        match decision {
            Ok(PreGo::Go) => Ok(()),
            Ok(PreGo::Defer(blocker)) => Err(Off::Deferred(blocker)),
            Ok(PreGo::Retire) => Err(Off::Stale),
            Err(_) => Err(Off::Gone),
        }
    };
    if !cutover::verified_alive(started) {
        // Its pid and start time do not name a live process: nothing is sealed and
        // nothing is ever signalled.
        handover::note("abort reason=guest_unverified sealed=false");
        attempt.may_signal = false;
        return Err(Off::Cancelled(None));
    }
    gate(cx)?;
    let prepared = this.update_in(cx, |app, window, cx| {
        if ready.observer_other_build == Some(true) && app.live_page_count(cx) > 0 {
            handover::note("abort reason=other_browser sealed=false");
            return Err(Off::Cancelled(Some(Say::OtherBrowser)));
        }
        app.prepare_go(dir, window, cx).map_err(|why| match why {
            NotPrepared::NotSaved if auto.is_some() => {
                Off::Deferred(auto_reload::AutoReloadBlocker::NotSaved)
            }
            NotPrepared::NotSaved => Off::Cancelled(Some(Say::NotSaved)),
            NotPrepared::WindowAway => Off::Cancelled(None),
        })
    });
    attempt.pages = prepared.map_err(|_| Off::Gone)??;
    // The final admission gate: new agent calls are refused from here, and GO waits for every
    // admitted one to reply (its server reply included). An automatic handover never waits: a
    // call admitted since its check defers it instead.
    if auto.is_some() {
        handover::drain_agent_calls();
        if handover::in_flight_agent_calls() > 0 {
            return Err(Off::Deferred(
                auto_reload::AutoReloadBlocker::AgentCallInFlight,
            ));
        }
        gate(cx)?;
    } else if !drain_agent_calls(&executor).await {
        return Err(Off::Cancelled(None));
    }
    let mut unsealed = ClientPages(attempt.pages.0.clone());
    let sent = loop {
        let (sealing, pages) = (ClientPages(unsealed.0), attempt.pages.0.len());
        let count = executor
            .run_blocking(move || sealing.freeze_and_seal())
            .await;
        handover::note(format_args!("sealed pages={count} of={pages}"));
        // The seal ran off the main thread, which could start a host meanwhile: a guest of no
        // host is checked once more in the same main-thread turn as GO.
        let sent = this.update_in(cx, |app, window, cx| {
            if auto.is_some_and(|restore| app.auto_guest_went_stale(restore, cx)) {
                return None;
            }
            Some(app.send_go(started.pid, dir, &attempt.pages, window, cx))
        });
        match sent {
            // A page opened meanwhile changes over with the others.
            Ok(Some(GoSent::Unsealed(more))) => {
                attempt.pages.0.extend(more.0.iter().cloned());
                unsealed = more;
            }
            sent => break sent,
        }
    };
    match sent {
        Err(_) => Err(Off::Gone),
        Ok(None) => Err(Off::Stale),
        Ok(Some(GoSent::NotSaved)) => Err(Off::Cancelled(auto.is_none().then_some(Say::NotSaved))),
        Ok(Some(GoSent::Unsealed(_) | GoSent::Failed)) => Err(Off::Cancelled(None)),
        Ok(Some(GoSent::Sent(active))) => {
            attempt.go_active = active;
            attempt.go_sent = Some(Instant::now());
            let after_dir = dir.to_owned();
            Ok(executor
                .run_blocking(move || {
                    cutover::outgoing_after_go(
                        &after_dir,
                        started,
                        &cutover::verified_alive,
                        // What this app could not queue so far is there before the new copy
                        // looks again.
                        &mut || {
                            handover_queue::write_waiting();
                        },
                        handover::DONE_TIMEOUT,
                        handover::POLL,
                    )
                })
                .await)
        }
    }
}

/// The browser host this copy may observe: the running one.
fn observer_host() -> Arc<dyn observer::ObserverHost> {
    #[cfg(test)]
    if let Some(host) = OBSERVER_HOST_FOR_TEST.with_borrow(Clone::clone) {
        return host;
    }
    Arc::new(RuntimeHost)
}

/// The old process is gone, and this copy has its pages: delivers the last queued keys, and holds
/// what comes from now on until the surface of its page is there. Whether they all arrived.
fn deliver_last_keys(dir: &Path, session: &mut ObserverSession) -> bool {
    let pages = session.promoted_pages().into_iter().map(|page| page.0);
    let delivered = handover_queue::deliver_and_hold(dir, pages, |records| {
        session.replay(records);
        session.delivered(records)
    });
    match &delivered {
        Ok(count) => handover::note(format_args!("last_keys delivered={count}")),
        Err(err) => {
            log::warn!("handover: the last keys are lost: {err}");
            handover_queue::give_up();
        }
    }
    delivered.is_ok()
}

/// Queues the input of `pages` for whoever ends up controlling them.
fn capture_input(dir: &Path, handover_nonce: u64, pages: &[HandoverPageBinding]) {
    handover_queue::start_capture(handover_queue::Capture {
        dir: dir.to_owned(),
        handover_nonce,
        pages: pages.iter().map(|binding| binding.page).collect(),
    });
}

/// What the windows of the new copy take over: `bindings`, in the browser host `offer` names, and
/// what `windows` says of the profiles that are put away.
fn carried_pages(
    offer: Option<&Offer>,
    windows: Option<&handover::GroupWindows>,
    bindings: &[HandoverPageBinding],
    settled: bool,
) -> CarriedPages {
    let host = offer.and_then(|offer| offer.cef_host_incarnation);
    CarriedPages {
        host: host.map(HostIncarnation::to_web),
        bindings: bindings.to_vec(),
        parked: windows
            .map(|windows| windows.parked.clone())
            .unwrap_or_default(),
        settled,
    }
}

/// Paints the newest Observer frame of every visible page where it shows, until the old process is
/// gone. A page that shows since the last look is observed from then on.
async fn paint_observed(
    this: WeakEntity<ConnMacApp>,
    session: SharedSession,
    cx: &mut gpui_kit::AsyncApp,
) {
    let executor = cx.background_executor().clone();
    let mut drawn: HashMap<u64, u64> = HashMap::new();
    loop {
        executor.timer(OBSERVER_PAINT_POLL).await;
        let observed = this.read_with(cx, |app, _| {
            handover::outgoing_alive().then(|| app.handover.observed.clone())
        });
        let Ok(Some(observed)) = observed else {
            return;
        };
        let (reading, seen) = (Arc::clone(&session), drawn.clone());
        let (frames, gone) = executor
            .spawn(async move { read_frames(&reading, observed, &seen) })
            .await;
        let painted = this.update(cx, |app, cx| {
            if !handover::outgoing_alive() {
                return false;
            }
            app.handover
                .observed
                .retain(|(_, page)| !gone.contains(page));
            for (place, page, generation, image) in frames {
                if app.handover.observed.contains(&(place.clone(), page)) {
                    app.paint_observed_frame(&place, page, image, cx);
                    drawn.insert(page, generation);
                }
            }
            true
        });
        if !matches!(painted, Ok(true)) {
            return;
        }
    }
}

/// A newer frame of a page: where it shows, the page, its generation and its image.
type NewFrame = (PagePlace, u64, u64, Arc<gpui_kit::RenderImage>);

/// The frames of `observed` that are newer than those `drawn`, and the pages that are gone.
fn read_frames(
    session: &SharedSession,
    observed: Vec<(PagePlace, u64)>,
    drawn: &HashMap<u64, u64>,
) -> (Vec<NewFrame>, Vec<u64>) {
    let (mut frames, mut gone) = (Vec::new(), Vec::new());
    let Ok(mut session) = session.lock() else {
        return (frames, gone);
    };
    let Some(session) = session.as_mut() else {
        return (frames, gone);
    };
    for (place, page) in observed {
        if !session.watch(PageId(page)) {
            gone.push(page);
            continue;
        }
        let Some(frame) = session.rendered_frame(PageId(page)) else {
            continue;
        };
        let generation = frame.generation;
        if drawn.get(&page) != Some(&generation)
            && let Some(image) = crate::panels::observer_image(frame)
        {
            frames.push((place, page, generation, image));
        }
    }
    (frames, gone)
}

/// A cancelled warm guest on its way out.
struct Retiring {
    dir: PathBuf,
    started: Option<Started>,
    /// It may still run: wait for it, and end it while it is the verified process.
    signal: bool,
    /// Held until it is gone, so it never mistakes this app for a crashed one.
    outgoing_lock: Option<std::fs::File>,
}

impl Retiring {
    /// Waits for the guest to exit (bounded), then deletes the channel.
    fn finish(self) {
        let gone = cutover::retire_guest(&self.dir, self.started, true, handover::POLL);
        if gone {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
        drop(self.outgoing_lock);
    }

    /// Deletes the channel when no guest holds it; a guest still running deletes nothing and
    /// quits on the cancel.
    fn finish_without_waiting(self) {
        if handover::lock_free(&self.dir, handover::INCOMING_LOCK) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
        drop(self.outgoing_lock);
    }
}

/// Subscribes `connection` to agent panel requests, unless this copy still waits for the old
/// process: it subscribes then ([`ConnMacApp::start_exclusive`]).
pub(super) fn serve_agent_panels(connection: &conn_client::Connection, device: String) {
    if handover::outgoing_alive() {
        return;
    }
    #[cfg(test)]
    handover::note_panel_subscription();
    connection.set_hosts_panel_groups(handover::exclusive());
    connection.subscribe_panel_requests(Some(device));
}

/// The final admission gate before GO: refuses new agent calls, then waits for every admitted
/// one to finish, its server reply included, up to [`handover::AGENT_DRAIN_TIMEOUT`]. Returns
/// whether none is left; when one is, the handover is called off ([`ConnMacApp::fail_handover`]
/// admits calls again).
pub(super) async fn drain_agent_calls(executor: &gpui_kit::BackgroundExecutor) -> bool {
    handover::drain_agent_calls();
    // Counted in polls of the executor's clock, so the deadline holds under a test clock too.
    let polls = handover::AGENT_DRAIN_TIMEOUT.as_millis() / AGENT_WAIT_POLL.as_millis();
    let mut waited = 0;
    loop {
        let left = handover::in_flight_agent_calls();
        if left == 0 {
            handover::note(format_args!("agents drained polls={waited}"));
            return true;
        }
        if waited >= polls {
            handover::note(format_args!("abort reason=agents_busy in_flight={left}"));
            return false;
        }
        waited += 1;
        executor.timer(AGENT_WAIT_POLL).await;
    }
}
