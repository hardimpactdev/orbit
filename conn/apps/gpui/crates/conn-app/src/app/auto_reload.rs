//! Idle-gated live auto-reload: when this device opted in, an installed update whose pre-warmed
//! guest is READY swaps in by itself once the app has been idle, through the same GO as the
//! update button ([`super::handover_flow`]).
//!
//! The gate fails closed. [`evaluate`] allows a reload only when every signal in
//! [`AutoReloadSignals`] is known and proves the app idle; a signal that is missing or unknown
//! (`None`) blocks it, and a blocked reload is only deferred, never forced. The gate runs twice:
//! at each poll ([`AUTO_RELOAD_POLL`]), and again right before the pages are sealed and GO is
//! sent ([`pre_go`]). A signal that turned busy or unknown between the two defers the reload
//! without disturbing this app or retiring the warm guest. The update button works whatever the
//! opt-in says.
//!
//! A guest that observed no CEF host ([`ObserverReport::Unavailable`] with
//! [`crate::handover::Ready::observer_no_host`]) may take over by itself only while this app runs
//! no host by every measure ([`host_absent`]): no warm-up begun, the runtime idle and no live
//! page, read when the offer was written, at each poll, after the agent drain and once more right
//! before GO. When this app starts or runs a host meanwhile, that guest could never observe it:
//! it is retired with a pre-warm backoff, so a fresh guest that observes the host is warmed.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui_kit::{App, Context, Window};

use super::ConnMacApp;
use crate::handover::prewarm;
use crate::handover::{self, ObserverReport, Started, cutover};
use crate::update_check::WarmCheck;

/// How long the app must have had no user input before it reloads by itself.
pub(crate) const AUTO_RELOAD_IDLE: Duration = Duration::from_secs(10);

/// How often an opted-in app checks the gate while an update is installed.
pub(crate) const AUTO_RELOAD_POLL: Duration = Duration::from_secs(2);

#[cfg(test)]
thread_local! {
    /// Stands in for [`ConnMacApp::cef_host_absent`] in a test (tests never start a host).
    pub(crate) static HOST_ABSENT_FOR_TEST: std::cell::Cell<Option<bool>> =
        const { std::cell::Cell::new(None) };
}

/// The pre-warmed guest of the installed update, as the outgoing app sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WarmGuestState {
    /// READY, verified alive (pid and start time, its lock held, no outcome), still the
    /// installed commit, within its time to live.
    Ready,
    /// No warm guest runs.
    Missing,
    /// It runs but has not said READY (or no longer verifies, or the installed commit moved).
    Unready,
    /// It outlived its time to live.
    Expired,
}

/// Every signal the gate reads. `None` means the signal could not be read: it blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AutoReloadSignals {
    /// This device's opt-in (`reload_prefs.json`).
    pub(crate) opted_in: Option<bool>,
    /// The warm guest.
    pub(crate) warm_guest: Option<WarmGuestState>,
    /// What the warm guest's READY said about the CEF host and its Observer frames.
    pub(crate) observer: Option<ObserverReport>,
    /// Whether its READY said the offer named no CEF host (`None` from a guest too old to say).
    pub(crate) observer_no_host: Option<bool>,
    /// Whether a CEF host was present when the warm guest's offer was written.
    pub(crate) offered_cef_host: Option<bool>,
    /// Whether this app runs no CEF host now, by every measure ([`host_absent`]).
    pub(crate) host_absent: Option<bool>,
    /// Every window of the app is a plain, shown one ([`crate::handover::can_hand_over`]) with a
    /// window number.
    pub(crate) can_hand_over: Option<bool>,
    /// Whether this window's Space and the frontmost app could be read now. When this app is
    /// not frontmost or its window is on another Space, the swap still happens, without
    /// activating anything; when they cannot be read at all, nothing happens.
    pub(crate) space_verified: Option<bool>,
    /// How long since the last user input in this app.
    pub(crate) idle_for: Option<Duration>,
    /// Every composer's dictation is idle (not starting, recording or transcribing).
    pub(crate) dictation_idle: Option<bool>,
    /// A keystroke sequence is pending (a chord half typed).
    pub(crate) typing: Option<bool>,
    /// The key view has marked text (an IME composition).
    pub(crate) ime_composing: Option<bool>,
    /// A mouse button is down.
    pub(crate) pointer_down: Option<bool>,
    /// A drag is under way (text selection, a sidebar row, a seam).
    pub(crate) dragging: Option<bool>,
    /// A modal, dialog, popover, menu or sheet is open.
    pub(crate) modal_open: Option<bool>,
    /// A native open or save panel is open.
    pub(crate) file_picker_open: Option<bool>,
    /// A Vault request that may prompt (an unlock, a passkey) is in flight.
    pub(crate) vault_ceremony: Option<bool>,
    /// A local (non-server) terminal shell runs.
    pub(crate) live_local_pty: Option<bool>,
    /// The Database panel has a query running, unsaved SQL, a failed save or a waiting query.
    pub(crate) database_busy: Option<bool>,
    /// A device or Mac screen stream is live.
    pub(crate) device_stream: Option<bool>,
    /// Agent panel calls in flight.
    pub(crate) agent_calls: Option<usize>,
}

/// A signal of [`AutoReloadSignals`], named when it could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signal {
    OptedIn,
    WarmGuest,
    Observer,
    CanHandOver,
    Space,
    Idle,
    Dictation,
    Typing,
    Ime,
    PointerDown,
    Dragging,
    Modal,
    FilePicker,
    VaultCeremony,
    LocalPty,
    Database,
    DeviceStream,
    AgentCalls,
}

/// Why the gate holds a reload back (`handover.log`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoReloadBlocker {
    /// A signal could not be read.
    Unknown(Signal),
    OptedOut,
    NoWarmGuest,
    WarmGuestUnready,
    WarmGuestExpired,
    /// The guest could not observe this app's CEF host (another or no host, another version).
    IncompatibleHost,
    /// The guest observed the host but never painted a rendered frame of the visible page.
    NoRenderedFrame,
    /// The guest observed no CEF host, and this app runs or starts one now.
    HostStarted,
    CannotHandOver,
    SpaceUnverified,
    NotIdleLongEnough,
    Dictating,
    Typing,
    ImeComposing,
    PointerDown,
    Dragging,
    ModalOpen,
    FilePickerOpen,
    VaultCeremony,
    LiveLocalPty,
    DatabaseBusy,
    DeviceStream,
    AgentCallInFlight,
    /// Something of this app could not be saved.
    NotSaved,
}

impl AutoReloadBlocker {
    /// The `handover.log` name.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Unknown(_) => "unknown_signal",
            Self::OptedOut => "opted_out",
            Self::NoWarmGuest => "no_warm_guest",
            Self::WarmGuestUnready => "warm_guest_unready",
            Self::WarmGuestExpired => "warm_guest_expired",
            Self::IncompatibleHost => "incompatible_host",
            Self::NoRenderedFrame => "no_rendered_frame",
            Self::HostStarted => "host_started",
            Self::CannotHandOver => "cannot_hand_over",
            Self::SpaceUnverified => "space_unverified",
            Self::NotIdleLongEnough => "not_idle",
            Self::Dictating => "dictating",
            Self::Typing => "typing",
            Self::ImeComposing => "ime_composing",
            Self::PointerDown => "pointer_down",
            Self::Dragging => "dragging",
            Self::ModalOpen => "modal_open",
            Self::FilePickerOpen => "file_picker_open",
            Self::VaultCeremony => "vault_ceremony",
            Self::LiveLocalPty => "live_local_pty",
            Self::DatabaseBusy => "database_busy",
            Self::DeviceStream => "device_stream",
            Self::AgentCallInFlight => "agent_call_in_flight",
            Self::NotSaved => "not_saved",
        }
    }
}

/// The value of `signal`, or [`AutoReloadBlocker::Unknown`].
fn known<T>(value: Option<T>, signal: Signal) -> Result<T, AutoReloadBlocker> {
    value.ok_or(AutoReloadBlocker::Unknown(signal))
}

/// Blocks with `blocker` when the known flag `busy` is set.
fn clear(
    busy: Option<bool>,
    signal: Signal,
    blocker: AutoReloadBlocker,
) -> Result<(), AutoReloadBlocker> {
    if known(busy, signal)? {
        Err(blocker)
    } else {
        Ok(())
    }
}

/// `Ok(())` only when every signal is known and proves a reload safe now; otherwise the first
/// blocker, in the order the fields are listed.
pub(crate) fn evaluate(signals: &AutoReloadSignals) -> Result<(), AutoReloadBlocker> {
    use AutoReloadBlocker as B;
    if !known(signals.opted_in, Signal::OptedIn)? {
        return Err(B::OptedOut);
    }
    match known(signals.warm_guest, Signal::WarmGuest)? {
        WarmGuestState::Ready => {}
        WarmGuestState::Missing => return Err(B::NoWarmGuest),
        WarmGuestState::Unready => return Err(B::WarmGuestUnready),
        WarmGuestState::Expired => return Err(B::WarmGuestExpired),
    }
    match known(signals.observer, Signal::Observer)? {
        ObserverReport::Painted | ObserverReport::NoVisiblePage => {}
        ObserverReport::NoFrame => return Err(B::NoRenderedFrame),
        ObserverReport::Unavailable => no_host(signals)?,
    }
    if !known(signals.can_hand_over, Signal::CanHandOver)? {
        return Err(B::CannotHandOver);
    }
    if !known(signals.space_verified, Signal::Space)? {
        return Err(B::SpaceUnverified);
    }
    if known(signals.idle_for, Signal::Idle)? < AUTO_RELOAD_IDLE {
        return Err(B::NotIdleLongEnough);
    }
    if !known(signals.dictation_idle, Signal::Dictation)? {
        return Err(B::Dictating);
    }
    clear(signals.typing, Signal::Typing, B::Typing)?;
    clear(signals.ime_composing, Signal::Ime, B::ImeComposing)?;
    clear(signals.pointer_down, Signal::PointerDown, B::PointerDown)?;
    clear(signals.dragging, Signal::Dragging, B::Dragging)?;
    clear(signals.modal_open, Signal::Modal, B::ModalOpen)?;
    clear(
        signals.file_picker_open,
        Signal::FilePicker,
        B::FilePickerOpen,
    )?;
    clear(
        signals.vault_ceremony,
        Signal::VaultCeremony,
        B::VaultCeremony,
    )?;
    clear(signals.live_local_pty, Signal::LocalPty, B::LiveLocalPty)?;
    clear(signals.database_busy, Signal::Database, B::DatabaseBusy)?;
    clear(signals.device_stream, Signal::DeviceStream, B::DeviceStream)?;
    if known(signals.agent_calls, Signal::AgentCalls)? > 0 {
        return Err(B::AgentCallInFlight);
    }
    Ok(())
}

/// Whether this app runs no CEF host: no warm-up begun ([`crate::runtime_warmup::active`]), the
/// host runtime idle (not starting, not running, whatever its host's incarnation, and not failed)
/// and no live page. Anything else counts as a host.
pub(crate) fn host_absent(warmup_active: bool, runtime_idle: bool, live_pages: usize) -> bool {
    !warmup_active && runtime_idle && live_pages == 0
}

/// An [`ObserverReport::Unavailable`] guest may take over only as a guest of no host: its offer
/// was written with no host present, its READY says the offer named none (or it is too old to
/// say), and this app still runs none.
fn no_host(signals: &AutoReloadSignals) -> Result<(), AutoReloadBlocker> {
    let offered_none = signals.offered_cef_host == Some(false);
    if !offered_none || signals.observer_no_host == Some(false) {
        return Err(AutoReloadBlocker::IncompatibleHost);
    }
    if signals.host_absent != Some(true) {
        return Err(AutoReloadBlocker::HostStarted);
    }
    Ok(())
}

/// Whether the warm guest was offered no CEF host (its offer was written while the host was
/// absent by every measure) and this app now runs or starts one, so it could never observe it.
///
/// Only such a guest is retired: a fresh guest is then offered the host that is present. A guest
/// offered while a host was already present but not observable (the runtime failed, or runs a
/// host of unknown incarnation) is never retired for it: its successor would be offered the
/// same, and retiring each one would warm and kill a guest every backoff period. It is kept as
/// [`AutoReloadBlocker::IncompatibleHost`] until its time to live runs out.
pub(crate) fn no_host_guest_stale(signals: &AutoReloadSignals) -> bool {
    signals.offered_cef_host == Some(false) && signals.host_absent == Some(false)
}

/// What an automatic handover does right before it seals the pages and sends GO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreGo {
    /// Every signal still proves the app idle: seal and send GO.
    Go,
    /// A signal turned busy or unknown since the poll: give the warm guest back, untouched,
    /// and try again at a later poll.
    Defer(AutoReloadBlocker),
    /// The guest observed no CEF host and this app runs or starts one now: retire it, so a
    /// fresh guest that observes the host is warmed ([`no_host_guest_stale`]).
    Retire,
}

/// The second check of an automatic handover, on signals read again right before GO.
pub(crate) fn pre_go(now: &AutoReloadSignals) -> PreGo {
    if no_host_guest_stale(now) {
        return PreGo::Retire;
    }
    match evaluate(now) {
        Ok(()) => PreGo::Go,
        Err(blocker) => PreGo::Defer(blocker),
    }
}

/// The warm guest as the gate reads it: its live state and what it was offered and reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WarmReport {
    pub(crate) state: WarmGuestState,
    pub(crate) observer: Option<ObserverReport>,
    pub(crate) observer_no_host: Option<bool>,
    pub(crate) offered_cef_host: bool,
}

/// The warm guest of an automatic handover, kept so a deferral right before GO can give it back
/// to [`super::handover_flow::HandoverSlot::prewarm`] as it was.
#[derive(Clone, Debug)]
pub(crate) struct AutoRestore {
    pub(crate) dir: PathBuf,
    pub(crate) commit: String,
    pub(crate) warmed_at: Instant,
    pub(crate) started: Option<Started>,
    pub(crate) observer: Option<ObserverReport>,
    pub(crate) observer_no_host: Option<bool>,
    pub(crate) observer_other_build: Option<bool>,
    pub(crate) offered_cef_host: bool,
}

impl AutoRestore {
    /// Whether this guest was offered no CEF host: it may take over only while this app still
    /// runs none (see [`no_host_guest_stale`]).
    pub(crate) fn observed_no_host(&self) -> bool {
        !self.offered_cef_host
    }
}

/// The warm guest's state from what the outgoing app knows of it, read live: READY and verified
/// alive (its identity, its lock held, no outcome yet), within its time to live, and still the
/// installed commit (`current`).
pub(crate) fn warm_guest_state(
    ready: bool,
    started: Option<Started>,
    dir: &Path,
    warmed_at: Instant,
    current: bool,
) -> WarmGuestState {
    if warmed_at.elapsed() >= prewarm::PREWARM_TTL {
        return WarmGuestState::Expired;
    }
    let alive = ready
        && started.is_some_and(cutover::verified_alive)
        && !handover::lock_free(dir, handover::INCOMING_LOCK)
        && !cutover::outcome_exists(dir);
    if alive && current {
        WarmGuestState::Ready
    } else {
        WarmGuestState::Unready
    }
}

impl ConnMacApp {
    /// Saves this device's idle auto-reload opt-in (Settings → General).
    pub(super) fn set_auto_reload_when_idle(&mut self, enabled: bool) {
        self.reload_prefs.auto_reload_when_idle = enabled;
        self.reload_prefs.save();
        self.last_auto_reload_blocker = None;
        handover::note(format_args!("auto_reload opt_in={enabled}"));
    }

    /// Starts checking the gate every [`AUTO_RELOAD_POLL`] (a bundled app only).
    pub(super) fn start_auto_reload_poll(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        let task = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(AUTO_RELOAD_POLL).await;
                let alive = this.update_in(cx, |app, window, cx| app.poll_auto_reload(window, cx));
                if alive.is_err() {
                    break;
                }
            }
        });
        self._auto_reload_task = Some(task);
    }

    /// One poll: reads every signal and, when the gate allows it, hands over to the warm guest.
    pub(super) fn poll_auto_reload(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        // Cheap early outs: the probes below run only while a reload could follow.
        if !self.reload_prefs.auto_reload_when_idle
            || self.available_update.is_none()
            || self.handover.prewarm.is_none()
            || !self.may_start_auto_handover()
        {
            return;
        }
        let warm = self.handover.prewarm.as_ref().map(|warm| {
            let current = self
                .running_bundle
                .as_ref()
                .is_some_and(|bundle| bundle.revalidate_warm(&warm.commit) == WarmCheck::Current);
            WarmReport {
                state: warm_guest_state(
                    warm.ready,
                    warm.started,
                    &warm.dir,
                    warm.warmed_at,
                    current,
                ),
                observer: warm.observer,
                observer_no_host: warm.observer_no_host,
                offered_cef_host: warm.offered_cef_host,
            }
        });
        let signals = self.auto_reload_signals(warm, window, cx);
        // A guest of no host that went stale is retired now, not left until its time to live
        // runs out: the next pre-warm observes the host.
        if no_host_guest_stale(&signals) {
            self.retire_stale_no_host_guest(cx);
            return;
        }
        match evaluate(&signals) {
            Ok(()) => {
                self.last_auto_reload_blocker = None;
                handover::note("auto_reload gate=open");
                self.start_auto_handover(window, cx);
            }
            Err(blocker) => {
                if self.last_auto_reload_blocker != Some(blocker) {
                    handover::note(format_args!(
                        "auto_reload deferred reason={}",
                        blocker.as_str()
                    ));
                    self.last_auto_reload_blocker = Some(blocker);
                }
            }
        }
    }

    /// Whether this app may start a handover by itself now: it alone owns the app, it is not
    /// quitting, and no handover is under way.
    fn may_start_auto_handover(&self) -> bool {
        handover::exclusive()
            && !self.session_saves.quitting
            && self.handover.channel.is_none()
            && matches!(
                self.handover.state,
                super::HandoverUiState::Idle | super::HandoverUiState::Failed
            )
    }

    /// Whether this app runs no CEF host now, by every measure ([`host_absent`]).
    pub(crate) fn cef_host_absent(&self, cx: &App) -> bool {
        #[cfg(test)]
        if let Some(absent) = HOST_ABSENT_FOR_TEST.with(std::cell::Cell::get) {
            return absent;
        }
        host_absent(
            crate::runtime_warmup::active(),
            conn_web::host_runtime::HostRuntime::global().is_idle(),
            self.live_page_count(cx),
        )
    }

    /// How many pages in the browser host this app holds.
    pub(super) fn live_page_count(&self, cx: &App) -> usize {
        self.right_panel.read(cx).handover_pages(cx).len() + self.window_page_count(cx)
    }

    /// Retires a warm guest of no CEF host now that this app runs or starts one, and backs the
    /// next pre-warm off, so [`Self::reconcile_prewarm`] warms a fresh guest that observes the host.
    pub(super) fn retire_stale_no_host_guest(&mut self, cx: &mut Context<'_, Self>) {
        handover::note("auto_reload retire reason=host_started");
        self.last_auto_reload_blocker = Some(AutoReloadBlocker::HostStarted);
        self.retire_prewarm(prewarm::RetireReason::HostStarted, cx);
        self.handover.planner.note_failure(Instant::now());
        handover::note(format_args!(
            "prewarm_backoff failures={}",
            self.handover.planner.failures()
        ));
    }

    /// Every signal of the gate, read now. `warm` is the warm guest's state and READY report
    /// (`None` when no guest runs).
    pub(crate) fn auto_reload_signals(
        &self,
        warm: Option<WarmReport>,
        window: &Window,
        cx: &mut App,
    ) -> AutoReloadSignals {
        let native = handover::native_busy();
        if native.ime_composing == Some(true) {
            // An input method takes the keys it composes with before the app gets them.
            conn_ui::activity::note_user_input();
        }
        let foreground = handover::foreground(window);
        let can_hand_over = self.windows_can_hand_over(window, cx);
        let busy = self.right_panel.read(cx).busy_subsystems(cx);
        // What a panel window holds counts as what the right panel holds.
        let windows = self.panel_windows_busy(cx);
        let dictation_idle = self.chat.read(cx).dictation_idle(cx)
            && self
                .task_agent
                .as_ref()
                .is_none_or(|agent| agent.chat.read(cx).dictation_idle(cx));
        let chat_overlay = self.chat.read(cx).overlay_open(cx)
            || self
                .task_agent
                .as_ref()
                .is_some_and(|agent| agent.chat.read(cx).overlay_open(cx));
        let app_modal = chat_overlay
            || self.right_panel.read(cx).header_menu_open()
            || self.thread_details.scripts_menu_open
            || self.thread_details.copy_menu.is_some()
            || self.command_palette.is_some()
            || self.settings_modal.is_some()
            || self.thread_menu.is_some()
            || self.image_viewer.is_some()
            || self.diagram_viewer.is_some()
            || self.right_panel_add_menu_open
            || self.sidebar_filter_menu_open
            || self.panel_route_menu_open
            || self.project_icon_editor.is_some()
            || self.renaming_thread_id.is_some()
            || windows.iter().any(|window| window.overlay);
        // GPUI has one drag for all windows, such as that of a tab.
        let app_drag = cx.has_active_drag()
            || self.seam_drag.is_some()
            || self.pointer_captured()
            || self.chat.read(cx).selection_drag_active();
        AutoReloadSignals {
            opted_in: Some(self.reload_prefs.auto_reload_when_idle),
            warm_guest: Some(warm.map_or(WarmGuestState::Missing, |warm| warm.state)),
            observer: warm.and_then(|warm| warm.observer),
            observer_no_host: warm.and_then(|warm| warm.observer_no_host),
            offered_cef_host: warm.map(|warm| warm.offered_cef_host),
            host_absent: Some(self.cef_host_absent(cx)),
            can_hand_over: Some(can_hand_over),
            // Frontmost app and Space both readable; whether they make GO activating is
            // decided at GO ([`handover::may_activate`]).
            space_verified: Some(
                foreground.frontmost_pid.is_some() && foreground.on_active_space.is_some(),
            ),
            idle_for: conn_ui::activity::idle_for(Instant::now()),
            dictation_idle: Some(dictation_idle),
            typing: Some(window.has_pending_keystrokes()),
            ime_composing: native.ime_composing,
            pointer_down: native.pointer_down,
            dragging: Some(app_drag),
            modal_open: native.modal_open.map(|native| native || app_modal),
            file_picker_open: native.file_picker_open,
            vault_ceremony: Some(conn_desktop::vault::interactive_in_flight() > 0),
            live_local_pty: Some(busy.live_local_pty),
            database_busy: Some(busy.database_busy || windows.iter().any(|window| window.database)),
            device_stream: Some(
                busy.device_stream || windows.iter().any(|window| window.device_stream),
            ),
            agent_calls: Some(handover::in_flight_agent_calls()),
        }
    }

    /// The gate's signals right before GO of an automatic handover, with the warm guest
    /// `restore` describes (it is out of the slot while GO is prepared).
    pub(super) fn pre_go_signals(
        &self,
        restore: &AutoRestore,
        window: &Window,
        cx: &mut App,
    ) -> AutoReloadSignals {
        let current = self
            .running_bundle
            .as_ref()
            .is_some_and(|bundle| bundle.revalidate_warm(&restore.commit) == WarmCheck::Current);
        let state = warm_guest_state(
            true,
            restore.started,
            &restore.dir,
            restore.warmed_at,
            current,
        );
        let warm = WarmReport {
            state,
            observer: restore.observer,
            observer_no_host: restore.observer_no_host,
            offered_cef_host: restore.offered_cef_host,
        };
        self.auto_reload_signals(Some(warm), window, cx)
    }

    /// Whether `restore`'s guest observed no CEF host while this app now runs or starts one:
    /// the last check right before GO.
    pub(super) fn auto_guest_went_stale(&self, restore: &AutoRestore, cx: &App) -> bool {
        restore.observed_no_host() && !self.cef_host_absent(cx)
    }

    /// An automatic handover found a signal busy or unknown right before GO: this app takes
    /// input and writes again as before, and the warm guest goes back to the slot untouched, to
    /// be used at a later poll or by a click.
    pub(super) fn defer_auto_handover(
        &mut self,
        restore: AutoRestore,
        blocker: AutoReloadBlocker,
        cx: &mut Context<'_, Self>,
    ) {
        handover::note(format_args!(
            "auto_reload deferred_before_go reason={}",
            blocker.as_str()
        ));
        self.give_back_auto_guest(restore, cx);
        self.last_auto_reload_blocker = Some(blocker);
    }

    /// An automatic handover found, before GO, that its guest observed no CEF host while this
    /// app now runs or starts one: this app takes input and writes again as before, and the
    /// guest, which could never observe the host, is retired with a pre-warm backoff instead of
    /// given back.
    pub(super) fn retire_stale_auto_handover(
        &mut self,
        restore: AutoRestore,
        cx: &mut Context<'_, Self>,
    ) {
        handover::note("auto_reload stale_before_go reason=host_started");
        self.give_back_auto_guest(restore, cx);
        self.retire_stale_no_host_guest(cx);
    }

    /// Undoes what an automatic handover prepared and puts its guest back in the slot as it was.
    fn give_back_auto_guest(&mut self, restore: AutoRestore, cx: &mut Context<'_, Self>) {
        handover::set_handed_over(false);
        self.announce_panel_groups();
        handover::admit_agent_calls();
        self.flush_all_state_now(None, cx);
        let outgoing_lock = self.handover.outgoing_lock.take();
        self.handover.channel = None;
        self.handover.state = super::HandoverUiState::Idle;
        self.handover.prewarm = Some(super::handover_flow::WarmGuest {
            dir: restore.dir,
            commit: restore.commit,
            warmed_at: restore.warmed_at,
            started: restore.started,
            ready: true,
            observer: restore.observer,
            observer_no_host: restore.observer_no_host,
            observer_other_build: restore.observer_other_build,
            offered_cef_host: restore.offered_cef_host,
            handover_nonce: self.handover.handover_nonce,
            outgoing_lock,
            task: None,
        });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every signal known and idle.
    fn idle() -> AutoReloadSignals {
        AutoReloadSignals {
            opted_in: Some(true),
            warm_guest: Some(WarmGuestState::Ready),
            observer: Some(ObserverReport::Painted),
            observer_no_host: Some(false),
            offered_cef_host: Some(true),
            host_absent: Some(false),
            can_hand_over: Some(true),
            space_verified: Some(true),
            idle_for: Some(AUTO_RELOAD_IDLE),
            dictation_idle: Some(true),
            typing: Some(false),
            ime_composing: Some(false),
            pointer_down: Some(false),
            dragging: Some(false),
            modal_open: Some(false),
            file_picker_open: Some(false),
            vault_ceremony: Some(false),
            live_local_pty: Some(false),
            database_busy: Some(false),
            device_stream: Some(false),
            agent_calls: Some(0),
        }
    }

    fn blocked(change: impl FnOnce(&mut AutoReloadSignals)) -> Result<(), AutoReloadBlocker> {
        let mut signals = idle();
        change(&mut signals);
        evaluate(&signals)
    }

    #[test]
    fn auto_reload_allows_only_a_fully_idle_app() {
        assert_eq!(evaluate(&idle()), Ok(()));
        // No visible page: nothing to render, and the host connection still proved compatible.
        assert_eq!(
            blocked(|s| s.observer = Some(ObserverReport::NoVisiblePage)),
            Ok(())
        );
        assert_eq!(
            blocked(|s| s.idle_for = Some(Duration::from_secs(3600))),
            Ok(())
        );
    }

    #[test]
    fn auto_reload_is_off_unless_opted_in() {
        assert!(evaluate(&AutoReloadSignals::default()).is_err());
        assert_eq!(
            blocked(|s| s.opted_in = Some(false)),
            Err(AutoReloadBlocker::OptedOut)
        );
    }

    #[test]
    fn auto_reload_needs_a_ready_unexpired_warm_guest_on_a_compatible_host() {
        use AutoReloadBlocker as B;
        assert_eq!(
            blocked(|s| s.warm_guest = Some(WarmGuestState::Missing)),
            Err(B::NoWarmGuest)
        );
        assert_eq!(
            blocked(|s| s.warm_guest = Some(WarmGuestState::Unready)),
            Err(B::WarmGuestUnready)
        );
        assert_eq!(
            blocked(|s| s.warm_guest = Some(WarmGuestState::Expired)),
            Err(B::WarmGuestExpired)
        );
        assert_eq!(
            blocked(|s| s.observer = Some(ObserverReport::Unavailable)),
            Err(B::IncompatibleHost)
        );
        assert_eq!(
            blocked(|s| s.observer = Some(ObserverReport::NoFrame)),
            Err(B::NoRenderedFrame)
        );
    }

    #[test]
    fn auto_reload_needs_a_window_that_can_hand_over_on_a_verified_space() {
        assert_eq!(
            blocked(|s| s.can_hand_over = Some(false)),
            Err(AutoReloadBlocker::CannotHandOver)
        );
        assert_eq!(
            blocked(|s| s.space_verified = Some(false)),
            Err(AutoReloadBlocker::SpaceUnverified)
        );
    }

    #[test]
    fn auto_reload_waits_for_sustained_idle() {
        assert_eq!(
            blocked(|s| s.idle_for = Some(AUTO_RELOAD_IDLE - Duration::from_millis(1))),
            Err(AutoReloadBlocker::NotIdleLongEnough)
        );
        assert_eq!(
            blocked(|s| s.idle_for = Some(Duration::ZERO)),
            Err(AutoReloadBlocker::NotIdleLongEnough)
        );
    }

    #[test]
    fn auto_reload_never_interrupts_dictation() {
        // Recording and transcribing both read as "not idle", however long the keyboard rested.
        assert_eq!(
            blocked(|s| {
                s.dictation_idle = Some(false);
                s.idle_for = Some(Duration::from_secs(600));
            }),
            Err(AutoReloadBlocker::Dictating)
        );
    }

    #[test]
    fn auto_reload_never_interrupts_input_in_progress() {
        use AutoReloadBlocker as B;
        assert_eq!(blocked(|s| s.typing = Some(true)), Err(B::Typing));
        assert_eq!(
            blocked(|s| s.ime_composing = Some(true)),
            Err(B::ImeComposing)
        );
        assert_eq!(
            blocked(|s| s.pointer_down = Some(true)),
            Err(B::PointerDown)
        );
        assert_eq!(blocked(|s| s.dragging = Some(true)), Err(B::Dragging));
        assert_eq!(blocked(|s| s.modal_open = Some(true)), Err(B::ModalOpen));
        assert_eq!(
            blocked(|s| s.file_picker_open = Some(true)),
            Err(B::FilePickerOpen)
        );
        assert_eq!(
            blocked(|s| s.vault_ceremony = Some(true)),
            Err(B::VaultCeremony)
        );
    }

    #[gpui_kit::test]
    fn auto_reload_never_interrupts_busy_subsystems(cx: &mut gpui_kit::TestAppContext) {
        use AutoReloadBlocker as B;
        assert_eq!(
            blocked(|s| s.live_local_pty = Some(true)),
            Err(B::LiveLocalPty)
        );
        assert_eq!(
            blocked(|s| s.database_busy = Some(true)),
            Err(B::DatabaseBusy)
        );
        assert_eq!(
            blocked(|s| s.device_stream = Some(true)),
            Err(B::DeviceStream)
        );
        assert_eq!(
            blocked(|s| s.agent_calls = Some(1)),
            Err(B::AgentCallInFlight)
        );
        assert_eq!(
            blocked(|s| s.agent_calls = Some(7)),
            Err(B::AgentCallInFlight)
        );
        super::app_tests::a_panel_window_blocks_with_each_of_its_works(cx);
    }

    #[test]
    fn auto_reload_fails_closed_on_every_unknown_signal() {
        use Signal as S;
        let cases: [(fn(&mut AutoReloadSignals), Signal); 18] = [
            (|s| s.opted_in = None, S::OptedIn),
            (|s| s.warm_guest = None, S::WarmGuest),
            (|s| s.observer = None, S::Observer),
            (|s| s.can_hand_over = None, S::CanHandOver),
            (|s| s.space_verified = None, S::Space),
            (|s| s.idle_for = None, S::Idle),
            (|s| s.dictation_idle = None, S::Dictation),
            (|s| s.typing = None, S::Typing),
            (|s| s.ime_composing = None, S::Ime),
            (|s| s.pointer_down = None, S::PointerDown),
            (|s| s.dragging = None, S::Dragging),
            (|s| s.modal_open = None, S::Modal),
            (|s| s.file_picker_open = None, S::FilePicker),
            (|s| s.vault_ceremony = None, S::VaultCeremony),
            (|s| s.live_local_pty = None, S::LocalPty),
            (|s| s.database_busy = None, S::Database),
            (|s| s.device_stream = None, S::DeviceStream),
            (|s| s.agent_calls = None, S::AgentCalls),
        ];
        for (unset, signal) in cases {
            assert_eq!(
                blocked(unset),
                Err(AutoReloadBlocker::Unknown(signal)),
                "{signal:?}"
            );
        }
    }

    #[test]
    fn auto_reload_rechecks_right_before_go() {
        // The poll allowed it.
        let first = idle();
        assert_eq!(evaluate(&first), Ok(()));
        // Dictation started between the poll and GO: the reload defers.
        let mut now = first;
        now.dictation_idle = Some(false);
        assert_eq!(pre_go(&now), PreGo::Defer(AutoReloadBlocker::Dictating));
        // A key went down: the idle clock restarted.
        let mut now = first;
        now.idle_for = Some(Duration::from_millis(20));
        assert_eq!(
            pre_go(&now),
            PreGo::Defer(AutoReloadBlocker::NotIdleLongEnough)
        );
        // A signal became unreadable.
        let mut now = first;
        now.space_verified = None;
        assert_eq!(
            pre_go(&now),
            PreGo::Defer(AutoReloadBlocker::Unknown(Signal::Space))
        );
        assert_eq!(pre_go(&first), PreGo::Go);
    }

    // ---- A guest of no CEF host ------------------------------------------------------------

    /// Idle, with a warm guest whose offer named no host and which observed none.
    fn no_host() -> AutoReloadSignals {
        AutoReloadSignals {
            observer: Some(ObserverReport::Unavailable),
            observer_no_host: Some(true),
            offered_cef_host: Some(false),
            host_absent: Some(true),
            ..idle()
        }
    }

    fn no_host_blocked(
        change: impl FnOnce(&mut AutoReloadSignals),
    ) -> Result<(), AutoReloadBlocker> {
        let mut signals = no_host();
        change(&mut signals);
        evaluate(&signals)
    }

    #[test]
    fn auto_reload_ready_says_no_host_across_versions() {
        use crate::handover::{Pid, Ready};
        for no_host in [Some(true), Some(false)] {
            let ready = Ready {
                pid: 7,
                observer: Some(ObserverReport::Unavailable),
                observer_no_host: no_host,
                observer_other_build: None,
            };
            let json = serde_json::to_string(&ready).expect("json");
            assert!(json.contains("\"observer_no_host\""), "{json}");
            assert_eq!(serde_json::from_str::<Ready>(&json).expect("ready"), ready);
            // An older outgoing app reads the same READY: its pid, and the closed report.
            let pid: Pid = serde_json::from_str(&json).expect("a pid");
            assert_eq!(pid.pid, 7);
            let value: serde_json::Value = serde_json::from_str(&json).expect("value");
            assert_eq!(value["observer"], "unavailable");
        }
        // A guest too old to say: no field written, and `None` read.
        let legacy = Ready {
            pid: 7,
            observer: Some(ObserverReport::Unavailable),
            observer_no_host: None,
            observer_other_build: None,
        };
        let json = serde_json::to_string(&legacy).expect("json");
        assert!(!json.contains("observer_no_host"), "{json}");
        let old: Ready =
            serde_json::from_str("{\"pid\":7,\"observer\":\"unavailable\"}").expect("ready");
        assert_eq!(old, legacy);
    }

    #[test]
    fn auto_reload_guest_says_no_host_only_for_a_valid_offer_without_one() {
        use super::super::handover_flow::observer_no_host;
        use crate::handover::cutover::{HostIncarnation, Offer};
        let offer = |host: Option<HostIncarnation>| Offer {
            outgoing: cutover::own_identity(),
            cef_host_incarnation: host,
            handover_nonce: 1,
            pages: Vec::new(),
            group_windows: None,
            profile: None,
        };
        assert!(observer_no_host(Some(&offer(None))));
        assert!(!observer_no_host(Some(&offer(Some(HostIncarnation {
            pid: 9,
            start_time_us: 1,
        })))));
        assert!(!observer_no_host(None), "a missing offer is never no-host");
        // Its READY then blocks the gate.
        assert_eq!(
            no_host_blocked(|s| s.observer_no_host = Some(false)),
            Err(AutoReloadBlocker::IncompatibleHost)
        );
    }

    #[test]
    fn auto_reload_no_host_opens_only_for_a_guest_offered_no_host_while_none_runs() {
        use AutoReloadBlocker as B;
        assert_eq!(evaluate(&no_host()), Ok(()));
        // A legacy guest says nothing more than `Unavailable`.
        assert_eq!(no_host_blocked(|s| s.observer_no_host = None), Ok(()));
        // It said the offer named a host it could not observe, or the offer was written with a
        // host present (starting, or running with an unknown incarnation): another host.
        assert_eq!(
            no_host_blocked(|s| s.observer_no_host = Some(false)),
            Err(B::IncompatibleHost)
        );
        assert_eq!(
            no_host_blocked(|s| s.offered_cef_host = Some(true)),
            Err(B::IncompatibleHost)
        );
        assert_eq!(
            no_host_blocked(|s| {
                s.offered_cef_host = Some(true);
                s.observer_no_host = None;
            }),
            Err(B::IncompatibleHost)
        );
        assert_eq!(
            no_host_blocked(|s| s.offered_cef_host = None),
            Err(B::IncompatibleHost)
        );
        // This app runs or starts a host now, or cannot tell.
        assert_eq!(
            no_host_blocked(|s| s.host_absent = Some(false)),
            Err(B::HostStarted)
        );
        assert_eq!(
            no_host_blocked(|s| s.host_absent = None),
            Err(B::HostStarted)
        );
        // Every other signal still gates it.
        assert_eq!(no_host_blocked(|s| s.typing = Some(true)), Err(B::Typing));
    }

    #[test]
    fn auto_reload_host_is_absent_only_with_no_warmup_an_idle_runtime_and_no_page() {
        assert!(host_absent(false, true, 0));
        // A warm-up begun (`BEGUN`): a host is on its way.
        assert!(!host_absent(true, true, 0));
        // The runtime starting, running (whatever its host's incarnation) or failed.
        assert!(!host_absent(false, false, 0));
        // A live page.
        assert!(!host_absent(false, true, 1));
        assert!(!host_absent(true, false, 3));
    }

    #[test]
    fn auto_reload_retires_a_no_host_guest_once_a_host_runs() {
        let stale = AutoReloadSignals {
            host_absent: Some(false),
            ..no_host()
        };
        assert!(no_host_guest_stale(&stale));
        assert_eq!(pre_go(&stale), PreGo::Retire);
        // Whatever else is busy: the guest can never observe the host.
        let busy = AutoReloadSignals {
            typing: Some(true),
            ..stale
        };
        assert_eq!(pre_go(&busy), PreGo::Retire);
        // Offered while a host was present but not observable (the runtime failed, or runs a
        // host of unknown incarnation), and it saw none: never retired for it, since its
        // successor would be offered the same. It stays blocked as another host.
        let failed = AutoReloadSignals {
            offered_cef_host: Some(true),
            ..stale
        };
        assert!(!no_host_guest_stale(&failed));
        assert_eq!(
            pre_go(&failed),
            PreGo::Defer(AutoReloadBlocker::IncompatibleHost)
        );
        // Still no host, or unknown: not stale.
        assert!(!no_host_guest_stale(&no_host()));
        assert!(!no_host_guest_stale(&AutoReloadSignals {
            host_absent: None,
            ..stale
        }));
        // A guest that observes the host is never stale for it.
        assert!(!no_host_guest_stale(&idle()));
        assert_eq!(pre_go(&idle()), PreGo::Go);
        assert_eq!(pre_go(&no_host()), PreGo::Go);
    }

    // ---- Post-GO activation: the rule both sides share ------------------------------------

    use crate::handover::{
        ACTIVATION_WAIT, ActivationStep, Foreground, HandoverPair, activation_step,
        final_activation, may_activate,
    };

    const PAIR: HandoverPair = HandoverPair {
        outgoing: 100,
        incoming: 200,
    };

    fn front(pid: u32, on_active_space: bool) -> Foreground {
        Foreground {
            frontmost_pid: Some(pid),
            on_active_space: Some(on_active_space),
        }
    }

    #[test]
    fn auto_reload_activation_follows_live_foreground_and_space_on_both_sides() {
        // Either handover process frontmost on the active Space: activation may go on.
        assert!(may_activate(true, PAIR, front(100, true)));
        assert!(may_activate(true, PAIR, front(200, true)));
        // GO said inactive (a background or other-Space auto-reload): never.
        assert!(!may_activate(false, PAIR, front(100, true)));
        // The user switched apps, or Spaces, after GO.
        assert!(!may_activate(true, PAIR, front(300, true)));
        assert!(!may_activate(true, PAIR, front(100, false)));
        // Unknown never activates.
        assert!(!may_activate(true, PAIR, Foreground::default()));
        assert!(!may_activate(
            true,
            PAIR,
            Foreground {
                frontmost_pid: Some(100),
                on_active_space: None,
            }
        ));
    }

    #[test]
    fn auto_reload_app_switch_after_go_cancels_the_incoming_retries() {
        let half = ACTIVATION_WAIT / 2;
        // Still in front: the new copy waits, then retries once.
        assert_eq!(
            activation_step(
                true,
                false,
                Duration::ZERO,
                false,
                false,
                PAIR,
                front(100, true)
            ),
            ActivationStep::Wait
        );
        assert_eq!(
            activation_step(true, false, half, false, false, PAIR, front(100, true)),
            ActivationStep::Retry
        );
        // The user switched to another app after GO: no retry, at any point.
        assert_eq!(
            activation_step(
                true,
                false,
                Duration::ZERO,
                false,
                false,
                PAIR,
                front(300, true)
            ),
            ActivationStep::Cancel
        );
        assert_eq!(
            activation_step(true, false, half, false, false, PAIR, front(300, true)),
            ActivationStep::Cancel
        );
        // Or to another Space.
        assert_eq!(
            activation_step(true, false, half, false, false, PAIR, front(200, false)),
            ActivationStep::Cancel
        );
        // Or the state cannot be read.
        assert_eq!(
            activation_step(true, false, half, false, false, PAIR, Foreground::default()),
            ActivationStep::Cancel
        );
        // Already active, out of time, finished, or GO said inactive: done.
        assert_eq!(
            activation_step(true, true, half, false, false, PAIR, front(300, true)),
            ActivationStep::Done
        );
        assert_eq!(
            activation_step(
                true,
                false,
                ACTIVATION_WAIT,
                false,
                false,
                PAIR,
                front(100, true)
            ),
            ActivationStep::Done
        );
        assert_eq!(
            activation_step(true, false, half, false, true, PAIR, front(100, true)),
            ActivationStep::Done
        );
        assert_eq!(
            activation_step(false, false, half, false, false, PAIR, front(100, true)),
            ActivationStep::Done
        );
    }

    #[test]
    fn auto_reload_app_or_space_switch_after_go_suppresses_the_outgoing_final_retry() {
        assert!(final_activation(true, true, PAIR, front(100, true)));
        assert!(
            !final_activation(true, true, PAIR, front(300, true)),
            "the user switched apps after GO"
        );
        assert!(
            !final_activation(true, true, PAIR, front(100, false)),
            "the user switched Spaces after GO"
        );
        assert!(
            !final_activation(true, false, PAIR, front(100, true)),
            "no longer active"
        );
        assert!(
            !final_activation(false, true, PAIR, front(100, true)),
            "GO said inactive"
        );
        assert!(!final_activation(true, true, PAIR, Foreground::default()));
    }

    #[test]
    fn auto_reload_ready_report_names_what_the_observer_reached() {
        use super::super::handover_flow::observer_report;
        assert_eq!(observer_report(true, true, true), ObserverReport::Painted);
        assert_eq!(
            observer_report(false, true, false),
            ObserverReport::NoVisiblePage
        );
        assert_eq!(observer_report(false, true, true), ObserverReport::NoFrame);
        assert_eq!(
            observer_report(false, false, true),
            ObserverReport::Unavailable
        );
        assert_eq!(
            observer_report(false, false, false),
            ObserverReport::Unavailable
        );
        // An older outgoing app reads READY as a bare pid; a newer one reads an older READY with
        // no report, which the gate treats as unknown.
        let ready = crate::handover::Ready {
            pid: 7,
            observer: Some(ObserverReport::Painted),
            observer_no_host: Some(false),
            observer_other_build: Some(false),
        };
        let json = serde_json::to_string(&ready).expect("json");
        let pid: crate::handover::Pid = serde_json::from_str(&json).expect("a pid");
        assert_eq!(pid.pid, 7);
        let old: crate::handover::Ready = serde_json::from_str("{\"pid\":7}").expect("ready");
        assert_eq!(old.observer, None);
        assert_eq!(old.observer_other_build, None);
    }

    // ---- A deferral after capture started: the input goes back here, nothing stays queued ---

    use std::sync::{Arc, Mutex};

    use conn_panel_browser::handover_observer::PageId;
    use conn_panel_browser::handover_queue::{self, QueuedInput, QueuedRecord};

    use crate::handover::cutover::{CommitStep, GuestPages, OutgoingPages};

    const NONCE: u64 = 0xa070;

    fn typed(code: i32) -> QueuedInput {
        QueuedInput::Event {
            event: conn_web::host_runtime::key_input(&conn_web::KeyEvent {
                kind: conn_web::KeyEventKind::RawKeyDown,
                windows_key_code: code,
                ..Default::default()
            }),
        }
    }

    /// This app's own pages: what was replayed to them, and whether they were finalized.
    #[derive(Default)]
    struct OwnPages {
        replayed: Mutex<Vec<(u64, u64)>>,
        reclaimed: Mutex<usize>,
        finalized: Mutex<Vec<u64>>,
    }

    impl OutgoingPages for OwnPages {
        fn take_back(&self) -> bool {
            *self.reclaimed.lock().expect("reclaimed") += 1;
            true
        }
        fn deliver(&self, records: &[QueuedRecord]) -> bool {
            self.replayed.lock().expect("replayed").extend(
                records
                    .iter()
                    .map(|record| (record.page, record.replay.seq)),
            );
            true
        }
        fn finalize(&self, nonce: u64) {
            self.finalized.lock().expect("finalized").push(nonce);
        }
    }

    /// The warm guest's pages at a later GO.
    #[derive(Default)]
    struct LaterGuest(Arc<Mutex<Vec<u64>>>);

    impl GuestPages for LaterGuest {
        fn promote(&mut self, pages: &[u64]) -> Vec<u64> {
            pages.to_vec()
        }
        fn give_back(&mut self) {}
        fn replay(&mut self, records: &[QueuedRecord]) {
            self.0
                .lock()
                .expect("replayed")
                .extend(records.iter().map(|record| record.replay.seq));
        }
    }

    #[test]
    fn auto_reload_deferral_after_capture_replays_input_here_and_empties_the_queue() {
        let temp = tempfile::tempdir().expect("tempdir");
        let dir = handover::channel_dir(temp.path(), 9, "a1");
        handover::create_channel(&dir).expect("channel");
        // Captured between `prepare_go` and the deferral: two keys and a click's worth of input
        // for the visible page, one for another page.
        for (page, code) in [(1, 65), (2, 66), (1, 67)] {
            handover_queue::append(&dir, NONCE, PageId(page), &typed(code)).expect("queued");
        }
        let own = OwnPages::default();
        assert!(cutover::give_back(&dir, &own, NONCE, handover::POLL));
        assert_eq!(
            *own.replayed.lock().expect("replayed"),
            vec![(1, 1), (2, 2), (1, 3)],
            "every queued input goes back to this app's pages, in order"
        );
        assert_eq!(*own.finalized.lock().expect("finalized"), vec![NONCE]);
        assert_eq!(*own.reclaimed.lock().expect("reclaimed"), 1, "first");
        let queue =
            handover_queue::LockedQueue::lock(&dir, Duration::from_millis(500)).expect("queue");
        assert!(
            queue.records().expect("records").is_empty(),
            "the queue is empty"
        );
        drop(queue);

        // The warm guest's later GO replays nothing stale; input captured for that GO starts
        // again from the first sequence number.
        let first = handover_queue::append(&dir, NONCE, PageId(1), &typed(68)).expect("queued");
        assert_eq!(first.seq, 1);
        handover::write_message(&dir, handover::GO, &handover::Go::default()).expect("go");
        let later = LaterGuest::default();
        let seen = Arc::clone(&later.0);
        let mut guest = later;
        assert_eq!(cutover::guest_commit(&dir, &mut guest), CommitStep::Done);
        assert_eq!(
            *seen.lock().expect("seen"),
            vec![1],
            "only the new GO's own input"
        );
    }
}

/// The gate on a mounted app: what it reads, and how a deferral right before GO leaves things.
#[cfg(test)]
mod app_tests {
    use std::path::Path;
    use std::time::Instant;

    use conn_theme::Tokens;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds,
        WindowOptions, px, size,
    };

    use super::*;
    use crate::handover::{
        Foreground, NativeBusy, TEST_FOREGROUND, TEST_NATIVE_BUSY, TestHandover,
    };
    use crate::session_state::SessionState;
    use crate::theme::apply_kit_theme;

    fn mount(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<ConnMacApp>) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = crate::live::default_theme();
            let tokens = Tokens::derive(&theme);
            apply_kit_theme(&tokens, cx);
            crate::app::register_keybindings(cx);
            let bounds = Bounds::new(Point::default(), size(px(1280.0), px(800.0)));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            };
            let Ok(opened) = gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| {
                    ConnMacApp::new_with_session_state_for_test(
                        theme.id,
                        tokens,
                        SessionState::default(),
                        None,
                        None,
                        window,
                        cx,
                    )
                })
            }) else {
                panic!("failed to open headless test window");
            };
            opened
        })
    }

    /// AppKit reads as quiet, the app frontmost on the active Space.
    struct QuietSystem;

    impl QuietSystem {
        fn on() -> Self {
            TEST_FOREGROUND.with(|now| {
                now.set(Some(Foreground {
                    frontmost_pid: Some(std::process::id()),
                    on_active_space: Some(true),
                }))
            });
            TEST_NATIVE_BUSY.with(|busy| {
                busy.set(Some(NativeBusy {
                    pointer_down: Some(false),
                    ime_composing: Some(false),
                    modal_open: Some(false),
                    file_picker_open: Some(false),
                }))
            });
            Self
        }
    }

    impl Drop for QuietSystem {
        fn drop(&mut self) {
            TEST_FOREGROUND.with(|now| now.set(None));
            TEST_NATIVE_BUSY.with(|busy| busy.set(None));
        }
    }

    fn signals(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        app: &Entity<ConnMacApp>,
        restore: &AutoRestore,
    ) -> AutoReloadSignals {
        cx.update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| app.pre_go_signals(restore, window, cx))
        })
        .expect("window")
    }

    /// A panel window with a Database and a Devices panel: each work it holds blocks the reload
    /// alone, also in a tab that does not show, and nothing else does.
    pub(super) fn a_panel_window_blocks_with_each_of_its_works(cx: &mut TestAppContext) {
        use crate::handover::{Frame, TEST_WINDOWS};
        use crate::panels::header::WindowTarget;
        use conn_state::RightPanelTab;
        use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};

        let _state = TestHandover::outgoing();
        let _system = QuietSystem::on();
        let (main, app) = mount(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.reload_prefs.auto_reload_when_idle = true;
                app.open_in_window(RightPanelTab::Database, &WindowTarget::New, cx);
            });
        });
        cx.run_until_parked();
        let group = cx.read(|cx| {
            let groups = app.read(cx).panel_groups_for_test();
            groups.read(cx).get().groups()[0].id().clone()
        });
        let (window, view) = cx
            .read(|cx| app.read(cx).panel_window_for_test(&group))
            .expect("its window");
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
                .expect("its window");
            cx.run_until_parked();
        };
        draw(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let target = WindowTarget::Group(group.clone());
                app.open_in_window(RightPanelTab::Device, &target, cx);
            });
        });
        cx.run_until_parked();
        draw(cx);
        let panels = cx.read(|cx| {
            let groups = app.read(cx).panel_groups_for_test();
            let group = groups.read(cx).get().groups()[0].clone();
            let ids: Vec<_> = group.panels().iter().map(|p| p.id().clone()).collect();
            ids
        });
        let (database, device) = cx.read(|cx| {
            let view = view.read(cx);
            (
                view.database_for_test(&panels[0]).expect("Database"),
                view.device_for_test(&panels[1]).expect("Devices"),
            )
        });
        TEST_WINDOWS.with_borrow_mut(|windows| {
            for (number, window) in [(1, main), (2, window)] {
                let frame = Frame::new(0.0, 0.0, 900.0, 600.0);
                let spot = frame.map(|frame| (number, frame));
                windows.spots.insert(window.window_id(), spot);
            }
        });
        let temp = tempfile::tempdir().expect("tempdir");
        let restore = restore(temp.path());
        // All but what the windows say is as good as it gets.
        let gate = |cx: &mut TestAppContext| {
            let mut now = signals(cx, main, &app, &restore);
            now.idle_for = Some(AUTO_RELOAD_IDLE);
            now.warm_guest = Some(WarmGuestState::Ready);
            evaluate(&now)
        };
        assert_eq!(gate(cx), Ok(()), "an open window alone is no hindrance");

        // SQL whose write failed, in the tab that does not show.
        cx.update(|cx| database.update(cx, |page, cx| page.note_persisted_for_test(false, cx)));
        assert_eq!(gate(cx), Err(AutoReloadBlocker::DatabaseBusy));
        cx.update(|cx| database.update(cx, |page, cx| page.note_persisted_for_test(true, cx)));
        assert_eq!(gate(cx), Ok(()));
        // A live screen.
        cx.update(|cx| device.update(cx, |device, _| device.stream_for_test(true)));
        assert_eq!(gate(cx), Err(AutoReloadBlocker::DeviceStream));
        cx.update(|cx| device.update(cx, |device, _| device.stream_for_test(false)));
        assert_eq!(gate(cx), Ok(()));
        // The window's own menu.
        let toggle_menu = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                window.focus(&view.read(cx).focus_for_test(), cx);
                window.render_frame(cx);
                window.key_down("cmd-t", false, cx);
            })
            .expect("its window");
            cx.run_until_parked();
        };
        toggle_menu(cx);
        assert_eq!(gate(cx), Err(AutoReloadBlocker::ModalOpen));
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.key_down("escape", false, cx);
        })
        .expect("its window");
        cx.run_until_parked();
        assert_eq!(gate(cx), Ok(()));
        // A tab on its way to another place.
        let tab = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window
                    .elements()
                    .iter()
                    .find(|element| {
                        let id = element.path().last().map(ToString::to_string);
                        id.is_some_and(|id| id.starts_with("right-panel-tab-0-"))
                    })
                    .map(|element| element.bounds())
            })
            .expect("its window")
            .expect("the first tab");
        cx.update_window(window, |_, window, cx| {
            window.pointer_down(tab.center(), gpui_kit::MouseButton::Left, cx);
            let away = tab.center() + gpui_kit::point(px(40.0), px(0.0));
            window.pointer_move(away, Some(gpui_kit::MouseButton::Left), cx);
            window.render_frame(cx);
        })
        .expect("its window");
        assert_eq!(gate(cx), Err(AutoReloadBlocker::Dragging));
        cx.update_window(window, |_, window, cx| {
            window.pointer_up(tab.center(), gpui_kit::MouseButton::Left, cx);
            window.render_frame(cx);
        })
        .expect("its window");
        cx.run_until_parked();
        assert_eq!(gate(cx), Ok(()));
        // A query that runs: no answer comes in this test.
        cx.update(|cx| database.update(cx, |page, _| page.hold_query_for_test()));
        assert_eq!(gate(cx), Err(AutoReloadBlocker::DatabaseBusy));
    }

    fn restore(dir: &Path) -> AutoRestore {
        AutoRestore {
            dir: dir.to_owned(),
            commit: "b".repeat(40),
            warmed_at: Instant::now(),
            started: Some(cutover::own_identity()),
            observer: Some(ObserverReport::Painted),
            observer_no_host: Some(false),
            observer_other_build: Some(false),
            offered_cef_host: true,
        }
    }

    #[gpui_kit::test]
    fn auto_reload_is_off_by_default_and_an_opted_out_poll_does_nothing(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        let (window, app) = mount(cx);
        assert!(!cx.read(|cx| app.read(cx).reload_prefs.auto_reload_when_idle));
        let temp = tempfile::tempdir().expect("tempdir");
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.set_prewarm_for_test(
                    temp.path().to_owned(),
                    "b",
                    Some(cutover::own_identity()),
                    true,
                )
            })
        });
        cx.update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| app.poll_auto_reload(window, cx));
        })
        .expect("window");
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.handover.prewarm_consumed, 0);
            assert!(app.handover.prewarm.is_some(), "the warm guest stays");
            assert_eq!(app.handover.state, super::super::HandoverUiState::Idle);
        });
        cx.update(|cx| app.update(cx, |app, _| app.retire_prewarm_on_quit()));
    }

    #[gpui_kit::test]
    fn auto_reload_reads_dictation_starting_between_checks_and_defers_before_go(
        cx: &mut TestAppContext,
    ) {
        let _state = TestHandover::outgoing();
        let _system = QuietSystem::on();
        let (window, app) = mount(cx);
        cx.update(|cx| app.update(cx, |app, _| app.reload_prefs.auto_reload_when_idle = true));
        let temp = tempfile::tempdir().expect("tempdir");
        let restore = restore(temp.path());

        let first = signals(cx, window, &app, &restore);
        assert_eq!(first.opted_in, Some(true));
        assert_eq!(first.dictation_idle, Some(true));
        assert_eq!(first.live_local_pty, Some(false));
        assert_eq!(first.database_busy, Some(false));
        assert_eq!(first.device_stream, Some(false));
        assert_eq!(first.agent_calls, Some(0));
        assert_eq!(first.space_verified, Some(true));
        assert_eq!(first.modal_open, Some(false));

        // Recording starts between the poll and GO.
        let composer = cx.read(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
        cx.update(|cx| composer.update(cx, |composer, _| composer.start_recording_for_test()));
        let now = signals(cx, window, &app, &restore);
        assert_eq!(now.dictation_idle, Some(false));
        assert!(matches!(pre_go(&now), PreGo::Defer(_)));
        let mut idle_otherwise = now;
        idle_otherwise.idle_for = Some(AUTO_RELOAD_IDLE);
        idle_otherwise.warm_guest = Some(WarmGuestState::Ready);
        idle_otherwise.can_hand_over = Some(true);
        assert_eq!(
            pre_go(&idle_otherwise),
            PreGo::Defer(AutoReloadBlocker::Dictating)
        );

        // Transcribing blocks as well.
        cx.update(|cx| composer.update(cx, |composer, _| composer.start_transcribing_for_test()));
        assert_eq!(
            signals(cx, window, &app, &restore).dictation_idle,
            Some(false)
        );

        // A modal opening reads as busy too.
        TEST_NATIVE_BUSY.with(|busy| {
            busy.set(Some(NativeBusy {
                modal_open: Some(true),
                ..busy.get().unwrap_or_default()
            }))
        });
        assert_eq!(signals(cx, window, &app, &restore).modal_open, Some(true));
        // And AppKit state that cannot be read is unknown.
        TEST_NATIVE_BUSY.with(|busy| busy.set(Some(NativeBusy::default())));
        let unknown = signals(cx, window, &app, &restore);
        assert_eq!(unknown.pointer_down, None);
        assert!(evaluate(&unknown).is_err(), "unknown never opens the gate");
    }

    #[gpui_kit::test]
    fn auto_reload_reads_open_composer_popovers_and_app_menus_as_modal(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        let _system = QuietSystem::on();
        let (window, app) = mount(cx);
        let temp = tempfile::tempdir().expect("tempdir");
        let restore = restore(temp.path());
        assert_eq!(signals(cx, window, &app, &restore).modal_open, Some(false));

        // The model picker, open (perhaps with a filter typed) and left alone.
        let composer = cx.read(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
        cx.update(|cx| composer.update(cx, |composer, _| composer.open_model_picker_for_test()));
        let open = signals(cx, window, &app, &restore);
        assert_eq!(open.modal_open, Some(true), "a composer popover is busy");
        let mut idle_otherwise = open;
        idle_otherwise.opted_in = Some(true);
        idle_otherwise.idle_for = Some(AUTO_RELOAD_IDLE * 6);
        idle_otherwise.warm_guest = Some(WarmGuestState::Ready);
        idle_otherwise.can_hand_over = Some(true);
        assert_eq!(evaluate(&idle_otherwise), Err(AutoReloadBlocker::ModalOpen));

        // The header details' scripts menu, with the composer closed again.
        cx.update(|cx| composer.update(cx, |composer, cx| composer.close_overlays(cx)));
        assert_eq!(signals(cx, window, &app, &restore).modal_open, Some(false));
        cx.update(|cx| app.update(cx, |app, _| app.thread_details.scripts_menu_open = true));
        assert_eq!(signals(cx, window, &app, &restore).modal_open, Some(true));
    }

    #[gpui_kit::test]
    fn auto_reload_deferred_before_go_gives_the_warm_guest_back_untouched(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        let (_window, app) = mount(cx);
        let temp = tempfile::tempdir().expect("tempdir");
        let restore = restore(temp.path());
        // As `prepare_go` and the drain leave things.
        crate::handover::set_handed_over(true);
        crate::handover::drain_agent_calls();
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.handover.channel = Some(temp.path().to_owned());
                app.handover.state = super::super::HandoverUiState::Preparing;
                app.handover.handover_nonce = 42;
                app.defer_auto_handover(restore.clone(), AutoReloadBlocker::Dictating, cx);
            })
        });
        cx.read(|cx| {
            let app = app.read(cx);
            let warm = app.handover.prewarm.as_ref().expect("the guest is back");
            assert_eq!(warm.dir, restore.dir);
            assert_eq!(warm.commit, restore.commit);
            assert!(warm.ready);
            assert_eq!(warm.started, restore.started);
            assert_eq!(warm.observer, Some(ObserverReport::Painted));
            assert_eq!(warm.handover_nonce, 42);
            assert!(app.handover.retired.is_empty(), "nothing retired");
            assert_eq!(app.handover.state, super::super::HandoverUiState::Idle);
            assert!(app.handover.channel.is_none());
            assert_eq!(
                app.last_auto_reload_blocker,
                Some(AutoReloadBlocker::Dictating)
            );
        });
        assert!(!crate::handover::handed_over(), "this app writes again");
        assert!(
            crate::handover::try_admit_agent_call().is_some(),
            "agents may call again"
        );
        cx.update(|cx| app.update(cx, |app, _| app.retire_prewarm_on_quit()));
    }

    fn no_host_restore(dir: &Path) -> AutoRestore {
        AutoRestore {
            observer: Some(ObserverReport::Unavailable),
            observer_no_host: Some(true),
            offered_cef_host: false,
            ..restore(dir)
        }
    }

    /// Sets what [`ConnMacApp::cef_host_absent`] reads, until dropped.
    struct HostAbsent;

    impl HostAbsent {
        fn set(absent: bool) -> Self {
            HOST_ABSENT_FOR_TEST.with(|now| now.set(Some(absent)));
            Self
        }
    }

    impl Drop for HostAbsent {
        fn drop(&mut self) {
            HOST_ABSENT_FOR_TEST.with(|now| now.set(None));
        }
    }

    #[gpui_kit::test]
    fn auto_reload_host_absence_reads_the_runtime_warmup_and_pages(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        let (_window, app) = mount(cx);
        // Tests never start a host: no warm-up, an idle runtime, no page.
        assert!(!crate::runtime_warmup::active());
        assert!(conn_web::host_runtime::HostRuntime::global().is_idle());
        assert!(cx.read(|cx| app.read(cx).cef_host_absent(cx)));
        let _present = HostAbsent::set(false);
        assert!(!cx.read(|cx| app.read(cx).cef_host_absent(cx)));
    }

    #[gpui_kit::test]
    fn auto_reload_poll_retires_a_stale_no_host_guest_with_backoff(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        let _system = QuietSystem::on();
        let (window, app) = mount(cx);
        let temp = tempfile::tempdir().expect("tempdir");
        let commit = "b".repeat(40);
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.reload_prefs.auto_reload_when_idle = true;
                app.available_update = Some(crate::update_check::AvailableUpdate {
                    install_path: "/nonexistent/Conn.app".into(),
                    new_commit: commit.clone(),
                    new_short_version: None,
                    new_bundle_version: None,
                });
                app.set_reported_prewarm_for_test(
                    temp.path().to_owned(),
                    &commit,
                    false,
                    Some(ObserverReport::Unavailable),
                    Some(true),
                );
            })
        });
        // This app started a host since the guest's offer: it is retired at the poll, not left
        // to its time to live.
        let _present = HostAbsent::set(false);
        cx.update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| app.poll_auto_reload(window, cx));
        })
        .expect("window");
        cx.read(|cx| {
            let app = app.read(cx);
            assert!(app.handover.prewarm.is_none(), "the stale guest is retired");
            assert_eq!(
                app.handover.retired,
                vec![crate::handover::prewarm::RetireReason::HostStarted]
            );
            assert_eq!(app.handover.prewarm_consumed, 0, "never handed over to");
            assert_eq!(
                app.handover.planner.failures(),
                1,
                "the next pre-warm backs off"
            );
            assert!(!app.handover.planner.may_start(Instant::now()));
            assert_eq!(
                app.last_auto_reload_blocker,
                Some(AutoReloadBlocker::HostStarted)
            );
        });
    }

    #[gpui_kit::test]
    fn auto_reload_allows_a_warm_host_with_zero_pages(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        let _system = QuietSystem::on();
        let _present = HostAbsent::set(false);
        let (window, app) = mount(cx);
        let temp = tempfile::tempdir().expect("tempdir");
        let guest = AutoRestore {
            observer: Some(super::super::handover_flow::observer_report(
                false, true, false,
            )),
            ..restore(temp.path())
        };
        let now = signals(cx, window, &app, &guest);
        assert_eq!(now.host_absent, Some(false));
        assert_eq!(now.offered_cef_host, Some(true));
        assert_eq!(now.observer, Some(ObserverReport::NoVisiblePage));
        assert!(!no_host_guest_stale(&now));
        let idle_otherwise = AutoReloadSignals {
            opted_in: Some(true),
            warm_guest: Some(WarmGuestState::Ready),
            can_hand_over: Some(true),
            idle_for: Some(AUTO_RELOAD_IDLE),
            ..now
        };
        assert_eq!(evaluate(&idle_otherwise), Ok(()));
    }

    #[gpui_kit::test]
    fn auto_reload_poll_keeps_a_no_host_guest_while_no_host_runs(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        let _system = QuietSystem::on();
        let (window, app) = mount(cx);
        let temp = tempfile::tempdir().expect("tempdir");
        let guest = no_host_restore(temp.path());
        let _absent = HostAbsent::set(true);
        let now = signals(cx, window, &app, &guest);
        assert_eq!(now.host_absent, Some(true));
        assert_eq!(now.offered_cef_host, Some(false));
        assert_eq!(now.observer_no_host, Some(true));
        assert!(!no_host_guest_stale(&now));
        // As far as the host goes, the gate is open.
        let idle_otherwise = AutoReloadSignals {
            opted_in: Some(true),
            warm_guest: Some(WarmGuestState::Ready),
            can_hand_over: Some(true),
            idle_for: Some(AUTO_RELOAD_IDLE),
            ..now
        };
        assert_eq!(evaluate(&idle_otherwise), Ok(()));
        drop(_absent);
        // A warm-up begun, a runtime starting or running, or a page: retired before GO.
        let _present = HostAbsent::set(false);
        let now = signals(cx, window, &app, &guest);
        assert_eq!(pre_go(&now), PreGo::Retire);
        assert!(cx.read(|cx| app.read(cx).auto_guest_went_stale(&guest, cx)));
        // A guest that observes the host is never stale for it.
        let observing = restore(temp.path());
        assert!(!cx.read(|cx| app.read(cx).auto_guest_went_stale(&observing, cx)));
    }

    #[gpui_kit::test]
    fn auto_reload_stale_no_host_guest_consumed_before_go_is_retired(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        let (_window, app) = mount(cx);
        let temp = tempfile::tempdir().expect("tempdir");
        let restore = no_host_restore(temp.path());
        // As `prepare_go` and the drain leave things.
        crate::handover::set_handed_over(true);
        crate::handover::drain_agent_calls();
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.handover.channel = Some(temp.path().to_owned());
                app.handover.state = super::super::HandoverUiState::Preparing;
                app.handover.handover_nonce = 42;
                app.retire_stale_auto_handover(restore.clone(), cx);
            })
        });
        cx.read(|cx| {
            let app = app.read(cx);
            assert!(
                app.handover.prewarm.is_none(),
                "retired, never given back to be restored"
            );
            assert_eq!(
                app.handover.retired,
                vec![crate::handover::prewarm::RetireReason::HostStarted]
            );
            assert_eq!(
                app.handover.planner.failures(),
                1,
                "the next pre-warm backs off"
            );
            assert_eq!(app.handover.state, super::super::HandoverUiState::Idle);
            assert!(app.handover.channel.is_none());
            assert_eq!(
                app.last_auto_reload_blocker,
                Some(AutoReloadBlocker::HostStarted)
            );
        });
        assert!(!crate::handover::handed_over(), "this app writes again");
        assert!(
            crate::handover::try_admit_agent_call().is_some(),
            "agents may call again"
        );
    }

    #[gpui_kit::test]
    fn auto_reload_never_retires_a_guest_offered_a_failed_or_unknown_host(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        let _system = QuietSystem::on();
        let (window, app) = mount(cx);
        let temp = tempfile::tempdir().expect("tempdir");
        let commit = "b".repeat(40);
        // The runtime is `Failed` (or runs a host of unknown incarnation): the host counts as
        // present, yet the offer names none, so the guest observed none.
        let _present = HostAbsent::set(false);
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.reload_prefs.auto_reload_when_idle = true;
                app.available_update = Some(crate::update_check::AvailableUpdate {
                    install_path: "/nonexistent/Conn.app".into(),
                    new_commit: commit.clone(),
                    new_short_version: None,
                    new_bundle_version: None,
                });
                app.set_reported_prewarm_for_test(
                    temp.path().to_owned(),
                    &commit,
                    true,
                    Some(ObserverReport::Unavailable),
                    Some(true),
                );
            })
        });
        for _ in 0..5 {
            cx.update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| app.poll_auto_reload(window, cx));
            })
            .expect("window");
        }
        cx.read(|cx| {
            let app = app.read(cx);
            assert!(app.handover.prewarm.is_some(), "the guest stays");
            assert!(
                app.handover.retired.is_empty(),
                "nothing retired: {:?}",
                app.handover.retired
            );
            assert_eq!(app.handover.planner.failures(), 0);
            assert_eq!(app.handover.prewarm_consumed, 0);
            // Blocked (this test runs no bundle, so as an unready guest), never as stale.
            assert_ne!(
                app.last_auto_reload_blocker,
                Some(AutoReloadBlocker::HostStarted)
            );
        });
        // Before GO too: such a guest is never stale.
        let guest = AutoRestore {
            observer: Some(ObserverReport::Unavailable),
            observer_no_host: Some(true),
            offered_cef_host: true,
            ..restore(temp.path())
        };
        assert!(!cx.read(|cx| app.read(cx).auto_guest_went_stale(&guest, cx)));
        cx.update(|cx| app.update(cx, |app, _| app.retire_prewarm_on_quit()));
    }
}
