//! The Devices panel: the screens, simulators and emulators of the fleet's Macs, for every thread.
//!
//! - [`macs`] and [`fleet`]: what the Hub says about each physical Mac, its switches, and the devices each one serves;
//! - [`pages`] and [`layout`]: the pages drawn from it;
//! - [`stream`] and [`workspace`]: one simulator or emulator, live from its Mac's device relay;
//! - `vm_*`: Remote Control of a Mac or a Mac VM.
//!
//! H.264 decoding and its VideoToolbox FFI live in `conn-video`, so this crate holds no
//! `unsafe` code.

#![forbid(unsafe_code)]

mod agent_screen;
mod fleet;
mod layout;
mod macs;
mod pages;
mod search;
mod stream;
mod ui;
mod vm_capture;
mod vm_hotkey;
mod vm_paste;
mod vm_screen;
mod vm_session;
mod vm_stream;
mod vm_stream_stats;
mod workspace;

pub use self::agent_screen::{HOST_SCREEN_WAIT, HostScreen};
pub use self::macs::DeviceFleet;
pub use self::vm_stream::ScreenCandidate;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use conn_annotations::{AnnotationAction, AnnotationSubject, AnnotationUiState, PendingPinDraft};
use conn_client::device_hub::{
    DeviceEventLogEntry, DeviceForegroundInfo, DeviceInputCommand, DeviceOrientation,
    DevicePlatform, HardwareButton, KeyPhase, TouchPhase, android_keycode_for_key,
    append_device_event_log, hid_usage_for_key,
};
use conn_state::{AnnotationPinPoint, AnnotationRecord, build_device_annotation_capture};
use conn_theme::Tokens;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Bounds, Context, Entity, EventEmitter, FocusHandle, IntoElement, KeyDownEvent,
    KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Render,
    RenderImage, SharedString, Window, canvas, div, px,
};

use self::fleet::FleetState;
use self::stream::{
    DeviceKey, EventLogHandle, ScreenInfo, StreamSessionHandle, StreamSessionReceivers,
    StreamStatus, StreamUiEvent, capture_and_save_screenshot, map_window_point_to_screen,
    screen_aspect, start_event_log_stream, start_stream_session,
};
use self::ui::{LoadingStage, device_loading_view, outline_sm_button};
use self::workspace::{ToolsInputs, WorkspaceMenu, render_workspace};

/// The Device panel entity.
pub struct DevicePanel {
    tokens: Tokens,
    /// The clip of the shell card the panel stands in: a screen runs to the card's corners.
    card_clip: conn_ui::chrome::CardClip,
    /// The Macs, their devices and the one each thread has open.
    hub: FleetState,
    /// What the list is searched for. It stays while a page, a device or a screen is open.
    search: Entity<InputState>,
    /// The width the pages were last laid out in: a narrow panel leaves words out.
    width: Rc<Cell<Pixels>>,

    // The open device's controls and Tools drawer.
    tools_open: bool,
    workspace_menu: Option<WorkspaceMenu>,
    #[cfg(any(test, feature = "test-support"))]
    streams_for_test: bool,
    tools_inputs: ToolsInputs,
    last_ios_orientation: DeviceOrientation,
    launching: bool,
    launch_error: Option<String>,

    // Live device screen stream, input socket, SSE, and screenshots.
    /// Shown and uncovered: simulator and emulator streams, event logs and screenshots run
    /// only then.
    visible: bool,
    /// Shown, an overlay over it or not: the Remote Control screen keeps streaming under one.
    screen_visible: bool,
    focus_handle: FocusHandle,
    screen_viewport_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    stream_session: Option<StreamSessionHandle>,
    stream_session_gen: u64,
    stream_status: StreamStatus,
    stream_frame: Option<Arc<RenderImage>>,
    stream_frame_size: Option<(u32, u32)>,
    stream_screen: Option<ScreenInfo>,
    input_connected: bool,
    input_detail: Option<String>,
    active_touch: Option<(f64, f64)>,
    held_ios_modifiers: Vec<u16>,
    live_foreground_app: Option<Option<DeviceForegroundInfo>>,
    event_log_handle: Option<EventLogHandle>,
    event_log_gen: u64,
    event_log_entries: Vec<DeviceEventLogEntry>,
    screenshot_pending: bool,
    screenshot_error: Option<String>,
    screenshot_notice: Option<String>,

    // Shared project annotations queue & click-to-annotate state.
    pub(crate) annotations: AnnotationUiState,
    /// Whether the screen of a device can be annotated: not where no thread could have the pin.
    annotates: bool,

    // Virtual Machines list and the open Mac VM screen (`vm_screen.rs`).
    vm: vm_screen::VmState,
}

/// Whether a device or Mac screen stream is live: a session is held and was not cancelled.
/// `None` is no session; `Some(cancelled)` a held one.
fn stream_live(device: Option<bool>, vm: Option<bool>) -> bool {
    device.is_some_and(|cancelled| !cancelled) || vm.is_some_and(|cancelled| !cancelled)
}

impl EventEmitter<AnnotationAction> for DevicePanel {}

/// How the shell shows the Device panel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceView {
    /// Whose `(environment, thread)` it shows: Remote Control remembers a target for each.
    pub owner: Option<conn_state::PanelOwner>,
    /// The Device tab is on screen, under an overlay or not.
    pub shown: bool,
    /// No GPUI overlay (the command palette, settings, an image or diagram viewer) covers it.
    pub uncovered: bool,
}

/// The viewer requested a new Hub inventory snapshot.
#[derive(Debug)]
pub struct RefreshVirtualMachines;

impl EventEmitter<RefreshVirtualMachines> for DevicePanel {}

impl std::fmt::Debug for DevicePanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevicePanel")
            .field("page", &self.hub.page)
            .field("visible", &self.visible)
            .field("stream_status", &self.stream_status)
            .field("input_connected", &self.input_connected)
            .finish_non_exhaustive()
    }
}

impl Drop for DevicePanel {
    fn drop(&mut self) {
        self.vm.shutdown();
    }
}

impl DevicePanel {
    /// Whether a menu of the panel is open.
    #[must_use]
    pub fn overlay_open(&self) -> bool {
        self.workspace_menu.is_some() || self.hub.menu.is_some()
    }

    /// Whether a device stream (simulator or emulator screen and input) or a Mac VM screen is
    /// live, on screen or parked. Conn's idle-gated auto-reload waits while this holds.
    #[must_use]
    pub fn has_active_stream(&self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        if self.streams_for_test {
            return true;
        }
        stream_live(
            self.stream_session
                .as_ref()
                .map(StreamSessionHandle::is_cancelled),
            self.vm
                .sessions
                .values()
                .filter_map(|session| session.stream.as_ref())
                .map(vm_stream::VmStreamHandle::is_cancelled)
                .reduce(|all, cancelled| all && cancelled),
        )
    }

    pub fn new(
        tokens: Tokens,
        card_clip: conn_ui::chrome::CardClip,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let tools_inputs = ToolsInputs::new(window, cx);
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(pages::SEARCH));
        cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
            if matches!(
                event,
                InputEvent::Change | InputEvent::Focus | InputEvent::Blur
            ) {
                cx.notify();
            }
        })
        .detach();
        let focus_handle = cx.focus_handle();
        let vm = vm_screen::VmState::new(window, cx);
        let annotations =
            AnnotationUiState::new(AnnotationSubject::Device, window, cx, |this, window, cx| {
                this.submit_pending_annotation(window, cx);
            });
        Self {
            tokens,
            card_clip,
            hub: FleetState::default(),
            search,
            width: Rc::default(),
            tools_open: false,
            workspace_menu: None,
            #[cfg(any(test, feature = "test-support"))]
            streams_for_test: false,
            tools_inputs,
            last_ios_orientation: DeviceOrientation::Portrait,
            launching: false,
            launch_error: None,
            visible: false,
            screen_visible: false,
            focus_handle,
            screen_viewport_bounds: Rc::new(Cell::new(None)),
            stream_session: None,
            stream_session_gen: 0,
            stream_status: StreamStatus::Connecting(None),
            stream_frame: None,
            stream_frame_size: None,
            stream_screen: None,
            input_connected: false,
            input_detail: None,
            active_touch: None,
            held_ios_modifiers: Vec::new(),
            live_foreground_app: None,
            event_log_handle: None,
            event_log_gen: 0,
            event_log_entries: Vec::new(),
            screenshot_pending: false,
            screenshot_error: None,
            screenshot_notice: None,
            annotations,
            annotates: true,
            vm,
        }
    }

    /// The panel is in a window of its own: it offers no annotations, as there is no thread for
    /// a pin.
    pub fn withhold_annotations(&mut self) {
        self.annotates = false;
    }

    /// A screen is live, or no longer, without a device.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stream_for_test(&mut self, live: bool) {
        self.streams_for_test = live;
    }

    /// Whether the panel offers annotations.
    #[doc(hidden)]
    #[must_use]
    pub const fn annotates_for_test(&self) -> bool {
        self.annotates
    }

    pub fn sync_annotations(
        &mut self,
        annotations: Vec<AnnotationRecord>,
        claimers: conn_state::ClaimerTitles,
        project_ready: bool,
        moves: conn_annotations::MoveTargets,
        cx: &mut Context<'_, Self>,
    ) {
        self.annotations
            .sync(annotations, claimers, project_ready, moves);
        cx.notify();
    }

    pub(crate) fn submit_pending_annotation(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.annotations.saving {
            return;
        }
        let Some(point) = self.annotations.pending_pin.as_ref().map(|d| d.point) else {
            return;
        };
        let comment = self
            .annotations
            .comment_input
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if comment.is_empty() {
            return;
        }
        let device_label = self.open_device().map_or_else(
            || "Device screen".to_owned(),
            |open| open.device.name.clone(),
        );
        let device_pathname = self
            .foreground_app_id()
            .map(str::to_owned)
            .unwrap_or_else(|| device_label.clone());
        let id = self.annotations.next_annotation_id();
        let capture =
            build_device_annotation_capture(id, comment, device_label, device_pathname, point);
        // The pin stays open until the server saves it: a refusal keeps it, and its comment,
        // with the error.
        self.annotations.saving = true;
        self.annotations.save_error = None;
        let panel = cx.entity().downgrade();
        let reply = conn_annotations::CreateReply::new(move |result, cx| {
            let _ = panel.update(cx, |panel, cx| {
                panel.annotations.saving = false;
                match result {
                    Ok(_) => panel.annotations.cancel_pin(),
                    Err(error) => panel.annotations.save_error = Some(error),
                }
                cx.notify();
            });
        });
        cx.emit(AnnotationAction::Create {
            capture,
            reply: Some(reply),
        });
        cx.notify();
    }

    /// Applies how the shell shows the panel, owner and visibility in one step. A simulator or
    /// emulator stream runs only while the panel is shown and uncovered: hidden or under an
    /// overlay it tears down immediately so nothing decodes in the background, and the active
    /// device reconnects when uncovered again. The Remote Control screen follows `shown` alone
    /// and parks while hidden (see `vm_screen`).
    pub fn set_view(&mut self, view: DeviceView, cx: &mut Context<'_, Self>) {
        let visible = view.shown && view.uncovered;
        let appears = visible && !self.visible;
        self.visible = visible;
        if self.screen_owner() != view.owner.as_ref() {
            self.tools_open = false;
            self.launch_error = None;
            self.hub.menu = None;
            self.hub.connects = false;
        }
        // Coming into view is no request of the user.
        self.hub.connects &= visible;
        self.vm_set_view(view.owner, view.shown, cx);
        if appears {
            // The app's last read can be old: an update may have failed while nobody looked.
            self.read_macs(cx);
            self.load_inventories(true, cx);
            self.load_tools(cx);
        }
        self.sync_stream_session(cx);
        self.sync_event_log_stream(cx);
        cx.notify();
    }

    /// Shows or hides the whole panel for the owner it has, uncovered.
    #[cfg(test)]
    pub(crate) fn set_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        let owner = self.screen_owner().cloned();
        self.set_view(
            DeviceView {
                owner,
                shown: visible,
                uncovered: visible,
            },
            cx,
        );
    }

    /// Whether simulator and emulator streams may run: shown and uncovered.
    #[must_use]
    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    /// Whether the Remote Control screen shows, an overlay over it or not.
    #[must_use]
    pub const fn is_screen_visible(&self) -> bool {
        self.screen_visible
    }

    fn desired_stream_target(&self) -> Option<DeviceKey> {
        let open = self.open_device().filter(|open| open.confirmed)?;
        self.visible.then(|| open.key())
    }

    fn desired_event_log_target(&self) -> Option<DeviceKey> {
        self.desired_stream_target().filter(|key| {
            // It follows a stream that runs, and starts none of its own after a refusal.
            (!self.hub.fleet.refused || self.stream_session.is_some())
                && self.tools_open
                && self.tools_inputs.event_log_open
                && key.platform == DevicePlatform::Ios
        })
    }

    fn stop_stream_session(&mut self, cx: &mut Context<'_, Self>) {
        self.stream_session_gen = self.stream_session_gen.wrapping_add(1);
        self.stream_session = None;
        if let Some(old_image) = self.stream_frame.take() {
            cx.defer(move |cx| cx.drop_image(old_image, None));
        }
        self.stream_frame_size = None;
        self.stream_screen = None;
        self.stream_status = StreamStatus::Connecting(None);
        self.input_connected = false;
        self.input_detail = None;
        self.active_touch = None;
        self.held_ios_modifiers.clear();
        self.live_foreground_app = None;
    }

    fn stop_event_log_stream(&mut self) {
        self.event_log_gen = self.event_log_gen.wrapping_add(1);
        self.event_log_handle = None;
        self.event_log_entries.clear();
    }

    fn sync_event_log_stream(&mut self, cx: &mut Context<'_, Self>) {
        let desired = self.desired_event_log_target();
        if self.event_log_handle.as_ref().map(|h| &h.key) == desired.as_ref() {
            return;
        }
        self.stop_event_log_stream();

        let Some(target) = desired else {
            return;
        };
        let Some(source) = self.source(&target.node) else {
            return;
        };
        self.event_log_gen = self.event_log_gen.wrapping_add(1);
        let generation = self.event_log_gen;
        let (handle, mut rx) = start_event_log_stream(source, target);
        self.event_log_handle = Some(handle);

        cx.spawn(async move |this, cx| {
            while let Some(batch) = rx.recv().await {
                let keep_going = this
                    .update(cx, |panel, cx| {
                        if panel.event_log_gen != generation {
                            return false;
                        }
                        append_device_event_log(
                            &mut panel.event_log_entries,
                            batch.entries,
                            batch.reset,
                        );
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Runs the stream of the device the shown thread has open, and no other. After the Hub refused this device a new one
    /// starts only when the user asked for it ([`FleetState::connects`](fleet::FleetState::connects)).
    fn sync_stream_session(&mut self, cx: &mut Context<'_, Self>) {
        let desired = self.desired_stream_target();
        let asked = desired.is_some() && std::mem::take(&mut self.hub.connects);
        if self.stream_session.as_ref().map(|s| &s.key) == desired.as_ref() {
            return;
        }
        self.stop_stream_session(cx);

        let Some(target) = desired else {
            return;
        };
        if self.hub.fleet.refused && !asked {
            self.stream_status = StreamStatus::Error(fleet::REFUSED_STREAM.to_owned());
            return;
        }
        let Some(source) = self.source(&target.node) else {
            self.stream_status = StreamStatus::Error("Not connected to the Hub.".to_owned());
            return;
        };

        self.stream_session_gen = self.stream_session_gen.wrapping_add(1);
        let generation = self.stream_session_gen;
        self.stream_status = StreamStatus::Connecting(None);

        let (handle, receivers) = start_stream_session(source, target);
        self.stream_session = Some(handle);
        Self::follow_stream(receivers, generation, cx);
    }

    /// Shows what the stream of `generation` sends, until another one takes its place. The pictures and the events are read
    /// apart, in any order, so only an event changes the status.
    fn follow_stream(
        receivers: StreamSessionReceivers,
        generation: u64,
        cx: &mut Context<'_, Self>,
    ) {
        let decoded_slot = receivers.decoded_slot;
        let mut frame_wake_rx = receivers.frame_wake_rx;
        cx.spawn(async move |this, cx| {
            while frame_wake_rx.recv().await.is_some() {
                let Some(frame) = decoded_slot.take() else {
                    continue;
                };
                let Some(rgba) = image::RgbaImage::from_raw(frame.width, frame.height, frame.bgra)
                else {
                    continue;
                };
                let new_image = Arc::new(RenderImage::new(vec![image::Frame::new(rgba)]));
                let dims = (frame.width, frame.height);
                let keep_going = this
                    .update(cx, |panel, cx| {
                        if panel.stream_session_gen != generation {
                            cx.defer(move |cx| cx.drop_image(new_image, None));
                            return false;
                        }
                        if let Some(old) = panel.stream_frame.replace(new_image) {
                            cx.defer(move |cx| cx.drop_image(old, None));
                        }
                        panel.stream_frame_size = Some(dims);
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        let mut events_rx = receivers.events_rx;
        cx.spawn(async move |this, cx| {
            while let Some(event) = events_rx.recv().await {
                let keep_going = this
                    .update(cx, |panel, cx| {
                        if panel.stream_session_gen != generation {
                            return false;
                        }
                        match event {
                            // A picture does not hide why the stream ended.
                            StreamUiEvent::Status(StreamStatus::Streaming)
                                if panel.stream_status.is_final() => {}
                            StreamUiEvent::Status(status) => {
                                let moved = matches!(status, StreamStatus::Moved(_));
                                panel.stream_status = status;
                                if moved {
                                    panel.open_device_moved(cx);
                                }
                            }
                            StreamUiEvent::InputConnected { connected, detail } => {
                                panel.input_connected = connected;
                                panel.input_detail = detail;
                                if !connected {
                                    panel.active_touch = None;
                                    panel.held_ios_modifiers.clear();
                                }
                            }
                            StreamUiEvent::ScreenConfig(info) => {
                                panel.last_ios_orientation = info.orientation;
                                panel.stream_screen = Some(info);
                            }
                            StreamUiEvent::ForegroundApp(app) => {
                                panel.live_foreground_app = Some(app);
                            }
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// The app in front of the open simulator, while its stream reports one.
    pub(crate) fn foreground_app_id(&self) -> Option<&str> {
        let app = self.live_foreground_app.as_ref()?.as_ref()?;
        Some(app.id.as_str())
    }

    fn current_screen_aspect(&self) -> f32 {
        let platform = self
            .open_device()
            .map_or(DevicePlatform::Ios, |open| open.device.platform);
        screen_aspect(platform, self.stream_screen, self.stream_frame_size)
    }

    fn types_as_ios(&self) -> bool {
        self.open_device()
            .is_none_or(|open| open.device.platform == DevicePlatform::Ios)
    }

    pub(crate) fn handle_screen_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if self.workspace_menu.take().is_some() {
            cx.notify();
        }
        if self.annotations.queue_open {
            self.annotations.queue_open = false;
            self.annotations.confirming_remove = false;
            cx.notify();
        }
        if self.annotations.annotating && event.button == MouseButton::Left {
            if let Some(viewport) = self.screen_viewport_bounds.get() {
                let vw = f32::from(viewport.size.width);
                let vh = f32::from(viewport.size.height);
                if vw > 1.0 && vh > 1.0 {
                    let local_x =
                        (f32::from(event.position.x) - f32::from(viewport.origin.x)).clamp(0.0, vw);
                    let local_y =
                        (f32::from(event.position.y) - f32::from(viewport.origin.y)).clamp(0.0, vh);
                    let x_pct = (f64::from(local_x) / f64::from(vw) * 100.0).clamp(0.0, 100.0);
                    let y_pct = (f64::from(local_y) / f64::from(vh) * 100.0).clamp(0.0, 100.0);
                    self.annotations.begin_pin(
                        PendingPinDraft {
                            point: AnnotationPinPoint {
                                x_pct,
                                y_pct,
                                viewport_w: f64::from(vw),
                                viewport_h: f64::from(vh),
                            },
                            local_x,
                            local_y,
                            detected: None,
                        },
                        window,
                        cx,
                    );
                    cx.notify();
                }
            }
            return;
        }
        if event.button != MouseButton::Left || !self.input_connected || self.active_touch.is_some()
        {
            return;
        }
        let Some(viewport) = self.screen_viewport_bounds.get() else {
            return;
        };
        let aspect = self.current_screen_aspect();
        let Some((x, y)) = map_window_point_to_screen(event.position, viewport, aspect, false)
        else {
            return;
        };
        self.active_touch = Some((x, y));
        if let Some(session) = &self.stream_session {
            session.send_input(DeviceInputCommand::Touch {
                phase: TouchPhase::Begin,
                x,
                y,
            });
        }
    }

    pub(crate) fn handle_screen_mouse_move(&mut self, event: &MouseMoveEvent) {
        let Some((last_x, last_y)) = self.active_touch else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.active_touch = None;
            if let Some(session) = &self.stream_session {
                session.send_input(DeviceInputCommand::Touch {
                    phase: TouchPhase::End,
                    x: last_x,
                    y: last_y,
                });
            }
            return;
        }
        let Some(viewport) = self.screen_viewport_bounds.get() else {
            return;
        };
        let aspect = self.current_screen_aspect();
        let Some((x, y)) = map_window_point_to_screen(event.position, viewport, aspect, true)
        else {
            return;
        };
        self.active_touch = Some((x, y));
        if let Some(session) = &self.stream_session {
            session.send_input(DeviceInputCommand::Touch {
                phase: TouchPhase::Move,
                x,
                y,
            });
        }
    }

    pub(crate) fn handle_screen_mouse_up(&mut self, event: &MouseUpEvent) {
        if event.button != MouseButton::Left {
            return;
        }
        let Some((last_x, last_y)) = self.active_touch.take() else {
            return;
        };
        let (x, y) = self
            .screen_viewport_bounds
            .get()
            .and_then(|vp| {
                map_window_point_to_screen(event.position, vp, self.current_screen_aspect(), true)
            })
            .unwrap_or((last_x, last_y));
        if let Some(session) = &self.stream_session {
            session.send_input(DeviceInputCommand::Touch {
                phase: TouchPhase::End,
                x,
                y,
            });
        }
    }

    fn release_held_ios_modifiers(&mut self) {
        let held = std::mem::take(&mut self.held_ios_modifiers);
        if let Some(session) = &self.stream_session {
            for usage in held.into_iter().rev() {
                session.send_input(DeviceInputCommand::IosKey {
                    phase: KeyPhase::Up,
                    usage,
                });
            }
        }
    }

    pub(crate) fn handle_screen_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if event.keystroke.key == "escape" {
            if self.annotations.pending_pin.is_some() {
                self.annotations.cancel_pin();
                cx.notify();
                cx.stop_propagation();
                return;
            }
            if self.annotations.annotating {
                self.annotations.toggle_annotating();
                cx.notify();
                cx.stop_propagation();
                return;
            }
        }
        if !self.focus_handle.is_focused(window) || !self.input_connected {
            return;
        }
        let ks = &event.keystroke;
        let ios = self.types_as_ios();

        // Android paste (Cmd+V / Ctrl+V) forwards clipboard text via `serve-emu` text packets.
        if !ios
            && (ks.modifiers.platform || ks.modifiers.control)
            && !ks.modifiers.alt
            && ks.key.eq_ignore_ascii_case("v")
        {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                && !text.is_empty()
                && let Some(session) = &self.stream_session
            {
                session.send_input(DeviceInputCommand::AndroidText(text));
            }
            cx.stop_propagation();
            return;
        }

        // Preserve host app Cmd shortcuts except Cmd+R (React Native reload in Conn).
        if ks.modifiers.platform && !ks.key.eq_ignore_ascii_case("r") {
            return;
        }

        if ios {
            let Some((usage, implied_shift)) = hid_usage_for_key(&ks.key) else {
                return;
            };
            self.release_held_ios_modifiers();
            let mut mods = Vec::new();
            if ks.modifiers.control {
                mods.push(0xe0u16);
            }
            if ks.modifiers.shift || implied_shift {
                mods.push(0xe1u16);
            }
            if ks.modifiers.alt {
                mods.push(0xe2u16);
            }
            if ks.modifiers.platform {
                mods.push(0xe3u16);
            }
            if let Some(session) = &self.stream_session {
                for &m in &mods {
                    session.send_input(DeviceInputCommand::IosKey {
                        phase: KeyPhase::Down,
                        usage: m,
                    });
                }
                session.send_input(DeviceInputCommand::IosKey {
                    phase: KeyPhase::Down,
                    usage,
                });
            }
            self.held_ios_modifiers = mods;
            cx.stop_propagation();
            return;
        }

        // Android (`serve-emu`): Escape -> back, special keys -> keycode, printable -> text.
        if let Some(session) = &self.stream_session {
            if ks.key == "escape" {
                session.send_input(DeviceInputCommand::AndroidBack);
                cx.stop_propagation();
            } else if let Some(keycode) = android_keycode_for_key(&ks.key) {
                session.send_input(DeviceInputCommand::AndroidKey { keycode });
                cx.stop_propagation();
            } else if !ks.modifiers.platform && !ks.modifiers.control {
                let text = ks
                    .key_char
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| (ks.key.chars().count() == 1).then_some(ks.key.as_str()));
                if let Some(text) = text {
                    session.send_input(DeviceInputCommand::AndroidText(text.to_owned()));
                    cx.stop_propagation();
                }
            }
        }
    }

    pub(crate) fn handle_screen_key_up(
        &mut self,
        event: &KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.focus_handle.is_focused(window) || !self.input_connected {
            return;
        }
        if !self.types_as_ios() {
            return;
        }
        let Some((usage, _)) = hid_usage_for_key(&event.keystroke.key) else {
            return;
        };
        if let Some(session) = &self.stream_session {
            session.send_input(DeviceInputCommand::IosKey {
                phase: KeyPhase::Up,
                usage,
            });
        }
        self.release_held_ios_modifiers();
        cx.stop_propagation();
    }

    pub(crate) fn press_hardware_button(&mut self, button: HardwareButton) {
        if !self.input_connected {
            return;
        }
        if let Some(session) = &self.stream_session {
            session.send_input(DeviceInputCommand::Button(button));
        }
    }

    pub(crate) fn rotate_ios_device(&mut self) {
        let current = self
            .stream_screen
            .map_or(self.last_ios_orientation, |s| s.orientation);
        let next = match current {
            DeviceOrientation::Portrait => DeviceOrientation::LandscapeLeft,
            DeviceOrientation::LandscapeLeft => DeviceOrientation::PortraitUpsideDown,
            DeviceOrientation::PortraitUpsideDown => DeviceOrientation::LandscapeRight,
            DeviceOrientation::LandscapeRight => DeviceOrientation::Portrait,
        };
        self.last_ios_orientation = next;
        if let Some(session) = &self.stream_session {
            session.send_input(DeviceInputCommand::IosOrientation(next));
        }
    }

    pub(crate) fn capture_screenshot(&mut self, cx: &mut Context<'_, Self>) {
        if self.screenshot_pending || !self.visible {
            return;
        }
        let Some(open) = self.open_device().cloned() else {
            return;
        };
        let Some(source) = self.source(&open.node) else {
            return;
        };
        self.screenshot_pending = true;
        self.screenshot_error = None;
        self.screenshot_notice = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let key = open.key();
            let result = capture_and_save_screenshot(source, key, open.device.name).await;
            let _ = this.update(cx, |panel, cx| {
                panel.screenshot_pending = false;
                match result {
                    Ok(path) => {
                        let name = path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("screenshot.png");
                        panel.screenshot_notice = Some(format!("Saved screenshot to {name}"));
                        panel.screenshot_error = None;
                    }
                    Err(err) => {
                        panel.screenshot_error = Some(err);
                        panel.screenshot_notice = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens;
        cx.notify();
    }

    fn toggle_workspace_menu(&mut self, menu: WorkspaceMenu, cx: &mut Context<'_, Self>) {
        self.workspace_menu = if self.workspace_menu == Some(menu) {
            None
        } else {
            Some(menu)
        };
        cx.notify();
    }
}

impl Render for DevicePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        if self.vm.selected_key().is_some() {
            return self.render_vm_screen(cx);
        }
        let body: AnyElement = if let Some(open) = self.open_device() {
            render_workspace(self, open, cx)
        } else if let Some(starting) = self.starting_device() {
            self.render_starting(starting, cx)
        } else {
            self.render_pages(window, cx)
        };
        div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .size_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|panel, _, _, cx| {
                    let menus =
                        panel.workspace_menu.take().is_some() | panel.hub.menu.take().is_some();
                    if menus || panel.annotations.queue_open {
                        panel.annotations.queue_open = false;
                        panel.annotations.confirming_remove = false;
                        cx.notify();
                    }
                }),
            )
            .child(self.measure_width(cx))
            .child(body)
            .into_any_element()
    }
}

/// From this width down the list's bar shows Manage as its icon alone.
const NO_WORDS_PX: Pixels = px(480.0);
/// Below this width the Tools drawer lies over the screen instead of beside it.
const TOOLS_BESIDE_PX: Pixels = px(540.0);

impl DevicePanel {
    /// Whether the panel is too narrow for words beside the icons in the list's bar.
    pub(crate) fn drops_words(&self) -> bool {
        (px(1.0)..=NO_WORDS_PX).contains(&self.width.get())
    }

    /// Whether the Tools drawer has to lie over the screen.
    pub(crate) fn overlays_tools(&self) -> bool {
        (px(1.0)..TOOLS_BESIDE_PX).contains(&self.width.get())
    }

    /// Notes the width the panel gets, and draws it again when other parts fit in it.
    fn measure_width(&self, cx: &mut Context<'_, Self>) -> impl IntoElement + use<> {
        let (width, panel) = (self.width.clone(), cx.weak_entity());
        let fits = |width: Pixels| (width > NO_WORDS_PX, width >= TOOLS_BESIDE_PX);
        canvas(
            move |bounds, _, cx| {
                let new = bounds.size.width;
                let old = width.replace(new);
                // Unmeasured, the panel was drawn as a wide one.
                let shown = if old == px(0.0) {
                    (true, true)
                } else {
                    fits(old)
                };
                if shown != fits(new) {
                    cx.defer(move |cx| {
                        let _ = panel.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
    }

    fn render_starting(
        &self,
        starting: &fleet::OpenDevice,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let platform = macs::platform_name(starting.device.platform);
        let back = outline_sm_button(
            "device-starting-back",
            None,
            "Back to devices",
            &self.tokens,
            false,
            cx.listener(|panel, _, _, cx| panel.return_to_list(cx)),
        );
        device_loading_view(
            &self.tokens,
            starting.device.platform,
            starting.device.name.clone(),
            Some(SharedString::from(format!(
                "{} · {platform}",
                starting.node
            ))),
            LoadingStage::Opening,
            "Starting device… The first start can take a few minutes.",
            false,
            Some(back.into_any_element()),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests;
