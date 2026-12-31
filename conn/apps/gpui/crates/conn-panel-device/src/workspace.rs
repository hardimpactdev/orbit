//! The open simulator or emulator: the bar with its controls, its live screen and the Tools drawer.
//!
//! Everything here goes over the device's own relay connections: touch, keys and hardware buttons through the input
//! socket, launching an app as a typed request, and the foreground app and event log as streams.

use std::rc::Rc;

use conn_client::device_hub::{DevicePlatform, HardwareButton};
use conn_theme::Tokens;
use conn_ui::a11y::ConnA11yExt as _;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Div, Entity, FontWeight, ImageSource, InteractiveElement, IntoElement,
    KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit,
    ParentElement, SharedString, Styled, Subscription, Window, canvas, div, img, px,
};

use super::DevicePanel;
use super::fleet::OpenDevice;
use super::macs::platform_name;
use super::stream::StreamStatus;
use super::ui::{
    LoadingStage, compact_input, device_loading_view, enabled, icon_button, outline_sm_button,
    outline_xs_button,
};
use conn_annotations::{
    AnnotationAction, PinComposerCallbacks, QueuePopoverCallbacks, render_pin_composer,
    render_pins_overlay, render_queue_popover, toggle_annotation_dictation,
};
use conn_ui::chrome::{
    self, BAR_HEIGHT_PX, BarButtonState, BarEdge, CONTROL_RADIUS_PX, ConnTooltipExt as _,
    XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use conn_ui::theme::MONO_FONT;

/// Around the screen, which is as large as fits in the rest.
const SCREEN_PAD_PX: f32 = 16.0;
const TOOLS_WIDTH_PX: f32 = 288.0;

/// Which popup menu is open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WorkspaceMenu {
    /// The Remote Control toolbar's device switcher.
    RemoteTarget,
}

/// What the Tools drawer keeps between renders.
pub(super) struct ToolsInputs {
    pub(super) launch_app: Entity<InputState>,
    pub(super) event_log_open: bool,
    _subscription: Subscription,
}

impl ToolsInputs {
    pub(super) fn new(window: &mut Window, cx: &mut Context<'_, DevicePanel>) -> Self {
        let launch_app =
            cx.new(|cx| InputState::new(window, cx).placeholder("Bundle ID or package name"));
        let subscription = cx.subscribe(&launch_app, |_panel, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        Self {
            launch_app,
            event_log_open: false,
            _subscription: subscription,
        }
    }
}

/// The open device: the bar over its screen and, when open, the Tools drawer beside both. In a narrow panel the drawer
/// lies over the screen, under the bar that closes it again.
pub(super) fn render_workspace(
    panel: &DevicePanel,
    open: &OpenDevice,
    cx: &mut Context<'_, DevicePanel>,
) -> AnyElement {
    let tokens = &panel.tokens;
    let mut stage = v_flex()
        .relative()
        .flex_1()
        .min_w_0()
        .h_full()
        .min_h_0()
        .child(render_controls_bar(panel, open, cx));

    let screenshot = match (&panel.screenshot_error, &panel.screenshot_notice) {
        (Some(error), _) => Some((error, gpui_kit::Role::Alert, tokens.destructive)),
        (None, Some(notice)) => Some((notice, gpui_kit::Role::Status, tokens.muted_foreground)),
        (None, None) => None,
    };
    if let Some((text, role, color)) = screenshot {
        stage = stage.child(
            div()
                .id("device-screenshot-notice")
                .a11y(role, "panel.device.screenshot-notice", text.clone())
                .w_full()
                .flex_shrink_0()
                .px(px(12.0))
                .py(px(6.0))
                .border_b_1()
                .border_color(chrome::bar_line(tokens))
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .text_color(to_hsla(color))
                .child(text.clone())
                .test_support(),
        );
    }
    stage = stage.child(
        div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .child(render_device_stream(panel, open, cx))
            .children(render_annotation_queue(panel, cx)),
    );

    let mut workspace = h_flex().relative().size_full().min_h_0().child(stage);
    if panel.tools_open {
        let tools = render_tools_panel(panel, open, cx);
        workspace = workspace.child(if panel.overlays_tools() {
            let fill = to_hsla(chrome::card_solid_fill(tokens));
            div()
                .absolute()
                .top(px(BAR_HEIGHT_PX))
                .right_0()
                .bottom_0()
                .max_w_full()
                .occlude()
                .child(panel.card_clip.background(fill))
                .child(tools.relative().h_full().max_w_full())
        } else {
            tools.h_full()
        });
    }

    workspace.into_any_element()
}

/// Live device screen viewport: aspect-fitted GPUI image (`RenderImage`)
/// with viewport bounds tracking and Conn's `DeviceLoadingView` overlay when
/// connecting or on stream error.
fn render_device_stream(
    panel: &DevicePanel,
    open: &OpenDevice,
    cx: &mut Context<'_, DevicePanel>,
) -> AnyElement {
    let tokens = &panel.tokens;
    let entity = cx.entity();
    let viewport_bounds = panel.screen_viewport_bounds.clone();

    // Captures the exact viewport bounds (excluding the space around it) at prepaint without
    // triggering any repaint.
    let bounds_tracker = canvas(
        move |bounds, _window, _cx| {
            viewport_bounds.set(Some(bounds));
        },
        |_bounds, (), _window, _cx| {},
    )
    .absolute()
    .inset_0()
    .size_full();

    let mut viewport = div()
        .id("device-screen-viewport")
        .a11y_group("panel.device.screen", "Device screen")
        .relative()
        .flex()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .items_center()
        .justify_center()
        .overflow_hidden()
        .p(px(SCREEN_PAD_PX))
        .track_focus(&panel.focus_handle)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, event: &MouseDownEvent, window, cx| {
                this.handle_screen_mouse_down(event, window, cx);
                cx.stop_propagation();
            }),
        )
        .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, _cx| {
            this.handle_screen_mouse_move(event);
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, event: &MouseUpEvent, _window, _cx| {
                this.handle_screen_mouse_up(event);
            }),
        )
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            this.handle_screen_key_down(event, window, cx);
        }))
        .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, cx| {
            this.handle_screen_key_up(event, window, cx);
        }));

    let mut media_host = div()
        .relative()
        .flex()
        .size_full()
        .min_h_0()
        .min_w_0()
        .items_center()
        .justify_center()
        .child(bounds_tracker);

    if let Some(frame) = panel.stream_frame.as_ref() {
        media_host = media_host.child(
            img(ImageSource::Render(frame.clone()))
                .size_full()
                .object_fit(ObjectFit::Contain),
        );
    }

    let viewport_size = panel
        .screen_viewport_bounds
        .get()
        .map(|b| (f32::from(b.size.width), f32::from(b.size.height)));
    if let Some(overlay) = render_pins_overlay(&panel.annotations, tokens, viewport_size) {
        media_host = media_host.child(overlay);
    }
    if let Some(composer) = render_pin_composer(
        &panel.annotations,
        tokens,
        viewport_size,
        PinComposerCallbacks {
            on_submit: {
                let entity = entity.clone();
                Rc::new(move |window, cx| {
                    entity.update(cx, |p, cx| p.submit_pending_annotation(window, cx));
                })
            },
            on_cancel: {
                let entity = entity.clone();
                Rc::new(move |_, cx| {
                    entity.update(cx, |p, cx| {
                        p.annotations.cancel_pin();
                        cx.notify();
                    });
                })
            },
            on_toggle_dictation: {
                let entity = entity.clone();
                Rc::new(move |window, cx| {
                    entity.update(cx, |panel, cx| {
                        toggle_annotation_dictation(panel, window, cx, |p: &mut DevicePanel| {
                            &mut p.annotations
                        });
                    });
                })
            },
        },
    ) {
        media_host = media_host.child(composer);
    }

    viewport = viewport.child(media_host);

    // Input disconnected pill while video is streaming.
    if panel.stream_status == StreamStatus::Streaming && !panel.input_connected {
        let banner = match panel.input_detail.as_deref() {
            Some(detail) if !detail.is_empty() => {
                format!("Input disconnected ({detail}), reconnecting…")
            }
            _ => "Input disconnected, reconnecting…".to_owned(),
        };
        viewport = viewport.child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .flex()
                .justify_center()
                .p(px(8.0))
                .child(
                    div()
                        .rounded(px(CONTROL_RADIUS_PX))
                        .bg(chrome::alpha(tokens.background, 0.85))
                        .px(px(8.0))
                        .py(px(4.0))
                        .text_size(px(XS_TEXT_PX))
                        .line_height(px(XS_LINE_HEIGHT_PX))
                        .text_color(to_hsla(tokens.muted_foreground))
                        .child(banner),
                ),
        );
    }

    // Loading / error overlay.
    let waits = panel.waits_for_mac();
    let status = waits.as_ref().unwrap_or(&panel.stream_status);
    let show_overlay = *status != StreamStatus::Streaming || panel.stream_frame.is_none();
    if show_overlay {
        let (message, is_error) = match status {
            StreamStatus::Connecting(Some(detail)) => (detail.clone(), false),
            StreamStatus::Connecting(None) | StreamStatus::Streaming => {
                ("Connecting video…".to_owned(), false)
            }
            StreamStatus::Offline(detail) | StreamStatus::Moved(detail) => (detail.clone(), false),
            StreamStatus::Error(detail) => (detail.clone(), true),
        };
        let reconnect_action = is_error.then(|| {
            let entity = entity.clone();
            outline_sm_button(
                "device-stream-reconnect",
                None,
                "Reconnect",
                tokens,
                false,
                move |_, _, cx| {
                    entity.update(cx, |p, cx| p.reconnect_device(cx));
                },
            )
            .test_support()
            .into_any_element()
        });
        let platform = platform_name(open.device.platform);
        let description = SharedString::from(format!("{} · {platform}", open.node));
        viewport = viewport.child(div().absolute().inset_0().child(device_loading_view(
            tokens,
            open.device.platform,
            open.device.name.clone(),
            Some(description),
            LoadingStage::Stream,
            message,
            is_error,
            reconnect_action,
        )));
    }

    viewport.into_any_element()
}

/// The bar over the screen: the device's own buttons, what Conn does with it, and at the end its annotations.
fn render_controls_bar(
    panel: &DevicePanel,
    open: &OpenDevice,
    cx: &mut Context<'_, DevicePanel>,
) -> impl IntoElement + use<> {
    let tokens = &panel.tokens;
    let entity = cx.entity();
    let input = enabled(panel.input_connected);
    let pressed = |yes: bool| {
        if yes {
            BarButtonState::Open
        } else {
            BarButtonState::Idle
        }
    };
    let control = |id: &'static str,
                   icon: &'static str,
                   label: &str,
                   state: BarButtonState,
                   act: fn(&mut DevicePanel, &mut Context<'_, DevicePanel>)| {
        let entity = entity.clone();
        icon_button(
            id,
            format!("panel.device.{id}"),
            icon,
            label.to_owned(),
            tokens,
            state,
            move |_, _, cx| entity.update(cx, act),
        )
    };

    let mut buttons = chrome::bar_group(tokens).child(
        control(
            "device-rail-home",
            "superhero/home.svg",
            "Home",
            input,
            |p, _| p.press_hardware_button(HardwareButton::Home),
        )
        .test_support(),
    );
    if open.device.platform == DevicePlatform::Android {
        buttons = buttons
            .child(
                control(
                    "device-rail-back",
                    "superhero/chevron-left.svg",
                    "Back",
                    input,
                    |p, _| p.press_hardware_button(HardwareButton::Back),
                )
                .test_support(),
            )
            .child(
                control(
                    "device-rail-recents",
                    "superhero/stop.svg",
                    "Recents",
                    input,
                    |p, _| p.press_hardware_button(HardwareButton::Recents),
                )
                .test_support(),
            );
    } else {
        buttons = buttons.child(
            control(
                "device-rail-rotate-ios",
                "superhero/retry.svg",
                "Rotate device",
                input,
                |p, _| p.rotate_ios_device(),
            )
            .test_support(),
        );
    }

    let streaming = panel.stream_status == StreamStatus::Streaming;
    let shot = if panel.screenshot_pending {
        "Capturing screenshot"
    } else {
        "Save screenshot"
    };
    let power_off = {
        let entity = entity.clone();
        let (node, device) = (open.node.clone(), open.device.clone());
        icon_button(
            "device-rail-power-off",
            "panel.device.device-rail-power-off",
            "superhero/power.svg",
            "Power off device",
            tokens,
            enabled(open.confirmed),
            move |_, _, cx| entity.update(cx, |p, cx| p.power_off(&node, &device, cx)),
        )
    };
    let actions = chrome::bar_group(tokens)
        .child(
            control(
                "device-rail-tools",
                "superhero/adjust.svg",
                "Device tools",
                pressed(panel.tools_open),
                |p, cx| {
                    p.tools_open = !p.tools_open;
                    p.sync_event_log_stream(cx);
                    cx.notify();
                },
            )
            .aria_expanded(panel.tools_open)
            .test_support(),
        )
        .child(
            control(
                "device-rail-screenshot",
                "superhero/camera.svg",
                shot,
                enabled(streaming && !panel.screenshot_pending),
                DevicePanel::capture_screenshot,
            )
            .test_support(),
        )
        .child(
            control(
                "device-rail-switch",
                "superhero/phone.svg",
                "Switch device",
                BarButtonState::Idle,
                DevicePanel::return_to_list,
            )
            .test_support(),
        )
        .child(power_off.test_support());

    let annotating = panel.annotations.annotating;
    let annotate = control(
        "device-rail-annotate",
        "superhero/comment-text.svg",
        if annotating {
            "Stop annotating screen"
        } else {
            "Annotate screen"
        },
        if panel.annotations.project_ready {
            pressed(annotating)
        } else {
            BarButtonState::Disabled
        },
        |p, cx| {
            p.workspace_menu = None;
            p.annotations.toggle_annotating();
            cx.notify();
        },
    );

    let bar = chrome::bar(tokens, BarEdge::Top)
        .id("device-controls")
        .a11y(
            gpui_kit::Role::Toolbar,
            "panel.device.controls",
            "Device controls",
        )
        .child(buttons)
        .child(actions)
        .child(div().flex_1())
        .when(panel.annotates, |bar| {
            bar.child(
                chrome::bar_group(tokens)
                    .child(annotate.test_support())
                    .child(render_queue_button(panel, cx)),
            )
        });
    bar.test_support()
}

/// The button of the annotation queue, with how many wait.
fn render_queue_button(
    panel: &DevicePanel,
    cx: &mut Context<'_, DevicePanel>,
) -> impl IntoElement + use<> {
    let tokens = &panel.tokens;
    let entity = cx.entity();
    let waiting = panel.annotations.counts().waiting;
    let queue_open = panel.annotations.queue_open;
    let label = if waiting > 0 {
        format!("Annotations queue ({waiting} waiting)")
    } else {
        "Annotations queue".to_owned()
    };
    icon_button(
        "device-rail-annotations-queue",
        "panel.device.device-rail-annotations-queue",
        "superhero/checklist.svg",
        label,
        tokens,
        if queue_open {
            BarButtonState::Open
        } else {
            BarButtonState::Idle
        },
        move |_, _, cx| {
            entity.update(cx, |p, cx| {
                p.workspace_menu = None;
                p.annotations.toggle_queue();
                cx.notify();
            });
        },
    )
    .aria_expanded(queue_open)
    // The press would close the queue that the click toggles.
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .when(waiting > 0, |el| {
        el.px(px(4.0)).gap(px(3.0)).child(
            div()
                .min_w(px(14.0))
                .h(px(14.0))
                .px(px(3.0))
                .rounded(px(chrome::PILL_RADIUS_PX))
                .bg(to_hsla(tokens.primary))
                .text_color(to_hsla(tokens.primary_foreground))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(9.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child(waiting.to_string()),
        )
    })
    .test_support()
}

/// The open annotation queue, over the screen under its button.
fn render_annotation_queue(
    panel: &DevicePanel,
    cx: &mut Context<'_, DevicePanel>,
) -> Option<AnyElement> {
    let entity = cx.entity();
    panel.annotations.queue_open.then(|| {
        let callbacks = QueuePopoverCallbacks {
            on_toggle_annotating: Some({
                let entity = entity.clone();
                Rc::new(move |_, cx| {
                    entity.update(cx, |p, cx| {
                        p.annotations.toggle_annotating();
                        cx.notify();
                    });
                })
            }),
            on_remove_ids: {
                let entity = entity.clone();
                Rc::new(move |ids, _, cx| {
                    entity.update(cx, |p, cx| {
                        p.annotations.confirming_remove = false;
                        cx.emit(AnnotationAction::Remove { ids });
                        cx.notify();
                    });
                })
            },
            on_change_claim: {
                let entity = entity.clone();
                Rc::new(move |id, change, _, cx| {
                    entity.update(cx, |_p, cx| {
                        cx.emit(AnnotationAction::ChangeClaim { id, change });
                        cx.notify();
                    });
                })
            },
            on_toggle_move: {
                let entity = entity.clone();
                Rc::new(move |moving, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.annotations.moving = moving;
                        cx.notify();
                    });
                })
            },
            on_reassign: {
                let entity = entity.clone();
                Rc::new(move |action, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.annotations.moving = None;
                        cx.emit(action);
                        cx.notify();
                    });
                })
            },
            on_set_confirming_remove: {
                let entity = entity.clone();
                Rc::new(move |confirming, _, cx| {
                    entity.update(cx, |p, cx| {
                        p.annotations.confirming_remove = confirming;
                        cx.notify();
                    });
                })
            },
            on_close: {
                Rc::new(move |_, cx| {
                    entity.update(cx, |p, cx| {
                        p.annotations.queue_open = false;
                        p.annotations.confirming_remove = false;
                        cx.notify();
                    });
                })
            },
        };
        render_queue_popover(&panel.annotations, &panel.tokens, callbacks)
    })
}

/// The Tools drawer: the app in front, launching another one, and a simulator's event log.
fn render_tools_panel(
    panel: &DevicePanel,
    open: &OpenDevice,
    cx: &mut Context<'_, DevicePanel>,
) -> Div {
    let tokens = &panel.tokens;
    let entity = cx.entity();
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let divider = chrome::bar_line(tokens);
    let mono: SharedString = MONO_FONT.into();
    let is_ios = open.device.platform == DevicePlatform::Ios;

    let close = {
        let entity = entity.clone();
        let (id, state) = ("device-tools-close", BarButtonState::Idle);
        chrome::bar_loose_button(id, tokens, state)
            .a11y_button("panel.device-tools-close", "Close tools")
            .conn_tooltip("Close tools", tokens)
            .on_click(move |_, _, cx| {
                entity.update(cx, |p, cx| {
                    p.tools_open = false;
                    p.sync_event_log_stream(cx);
                    cx.notify();
                });
            })
            .child(chrome::bar_icon(id, "superhero/close.svg", tokens, state))
    };
    let header = chrome::bar(tokens, BarEdge::Top)
        // Its words start with those under it.
        .pl(px(12.0))
        .child(
            div()
                .text_size(px(14.0))
                .line_height(px(20.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg)
                .child("Tools"),
        )
        .when(panel.launching, |el| {
            el.child(superhero_icon("superhero/spinner.svg", 14.0, muted))
        })
        .child(div().flex_1())
        .child(close.test_support());

    let mut content = v_flex().w_full();

    let launch_value = panel
        .tools_inputs
        .launch_app
        .read(cx)
        .value()
        .trim()
        .to_owned();
    let mut app_section = tools_section(tokens, "App", true);
    if is_ios {
        let foreground = panel.foreground_app_id().unwrap_or("-").to_owned();
        app_section = app_section.child(tools_row(
            tokens,
            "Foreground",
            div()
                .max_w(px(150.0))
                .truncate()
                .font_family(mono.clone())
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .text_color(fg)
                .child(foreground),
        ));
    }
    app_section = app_section
        .child(
            h_flex()
                .w_full()
                .items_center()
                .gap(px(6.0))
                .child(compact_input(
                    &panel.tools_inputs.launch_app,
                    true,
                    tokens,
                    panel.launching,
                ))
                .child(
                    outline_xs_button(
                        "device-tools-launch-app",
                        "Launch",
                        tokens,
                        panel.launching || !open.confirmed || launch_value.is_empty(),
                        {
                            let entity = entity.clone();
                            move |_, window, cx| {
                                let app_id = launch_value.clone();
                                entity.update(cx, |p, cx| {
                                    p.tools_inputs.launch_app.update(cx, |input, cx| {
                                        input.set_value(String::new(), window, cx);
                                    });
                                    p.launch_app(app_id, cx);
                                });
                            }
                        },
                    )
                    .test_support(),
                ),
        )
        .children(panel.launch_error.clone().map(|error| {
            div()
                .id("device-tools-launch-error")
                .a11y(
                    gpui_kit::Role::Alert,
                    "panel.device.launch-error",
                    error.clone(),
                )
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .text_color(to_hsla(tokens.destructive_foreground))
                .child(error)
        }));
    content = content.child(app_section);

    if is_ios {
        let log_open = panel.tools_inputs.event_log_open;
        let entity_log = entity;
        let mut log_block = v_flex().w_full().child(
            h_flex()
                .id("device-tools-event-log-toggle")
                .a11y_button("panel.device-tools-event-log-toggle", "Event log")
                .w_full()
                .items_center()
                .gap(px(6.0))
                .border_b_1()
                .border_color(divider)
                .px(px(12.0))
                .py(px(10.0))
                .cursor_pointer()
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted)
                .on_click(move |_, _, cx| {
                    entity_log.update(cx, |p, cx| {
                        p.tools_inputs.event_log_open = !p.tools_inputs.event_log_open;
                        p.sync_event_log_stream(cx);
                        cx.notify();
                    });
                })
                .child("Event log")
                .child(div().ml_auto().child(superhero_icon(
                    if log_open {
                        "superhero/chevron-down.svg"
                    } else {
                        "superhero/chevron-left.svg"
                    },
                    14.0,
                    muted,
                ))),
        );
        if log_open {
            let mut list = v_flex()
                .id("device-tools-event-log-list")
                .a11y_group("panel.device.event-log", "Device event log")
                .max_h(px(256.0))
                .overflow_y_scroll()
                .px(px(12.0))
                .py(px(8.0))
                .gap(px(2.0))
                .font_family(mono)
                .text_size(px(11.0))
                .line_height(px(16.0));
            if panel.event_log_entries.is_empty() {
                list = list.child(div().text_color(muted).child("No events yet."));
            } else {
                for entry in &panel.event_log_entries {
                    let time = entry
                        .timestamp
                        .get(11..19)
                        .unwrap_or(entry.timestamp.as_str())
                        .to_owned();
                    list = list.child(
                        h_flex()
                            .w_full()
                            .gap(px(8.0))
                            .child(div().flex_shrink_0().text_color(muted).child(time))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_color(fg)
                                    .child(entry.summary.clone()),
                            ),
                    );
                }
            }
            log_block = log_block.child(list);
        }
        content = content.child(log_block);
    }

    v_flex()
        .w(px(TOOLS_WIDTH_PX))
        .flex_shrink_0()
        .min_h_0()
        .border_l_1()
        .border_color(divider)
        .child(header)
        .child(
            div()
                .id("device-tools-scroll")
                .a11y_group("panel.device.tools", "Device tools")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(content),
        )
}

fn tools_section(tokens: &Tokens, title: &'static str, border_bottom: bool) -> Div {
    let mut section = v_flex()
        .w_full()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(10.0))
        .child(
            div()
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .font_weight(FontWeight::MEDIUM)
                .text_color(to_hsla(tokens.muted_foreground))
                .child(title),
        );
    if border_bottom {
        section = section.border_b_1().border_color(chrome::bar_line(tokens));
    }
    section
}

fn tools_row(tokens: &Tokens, label: &'static str, control: impl IntoElement) -> Div {
    h_flex()
        .w_full()
        .min_h(px(28.0))
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .text_color(to_hsla(tokens.muted_foreground))
                .child(label),
        )
        .child(
            h_flex()
                .min_w_0()
                .items_center()
                .justify_end()
                .child(control),
        )
}
