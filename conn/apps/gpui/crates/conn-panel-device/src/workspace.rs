//! The open simulator or emulator: its live screen, the floating controls rail and the Tools drawer.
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
use super::layout::platform_icon;
use super::macs::platform_name;
use super::stream::StreamStatus;
use super::ui::{
    LoadingStage, PILL_RADIUS_PX, SM_LINE_HEIGHT_PX, SM_TEXT_PX, compact_input,
    device_loading_view, outline_sm_button, outline_xs_button, rail_icon_button,
};
use conn_annotations::{
    AnnotationAction, PinComposerCallbacks, QueuePopoverAnchor, QueuePopoverCallbacks,
    render_pin_composer, render_pins_overlay, render_queue_popover, toggle_annotation_dictation,
};
use conn_ui::chrome::{
    self, CONTROL_RADIUS_PX, ConnTooltipExt as _, XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use conn_ui::theme::MONO_FONT;

/// The width of the controls rail beside the screen.
const CONTROLS_RAIL_WIDTH_PX: f32 = 56.0;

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

/// The open device: its screen, the rail over it and, when open, the Tools drawer beside it.
pub(super) fn render_workspace(
    panel: &DevicePanel,
    open: &OpenDevice,
    cx: &mut Context<'_, DevicePanel>,
) -> AnyElement {
    let tokens = &panel.tokens;

    let mut stage = v_flex().relative().flex_1().min_w_0().min_h_0();

    if let Some(err) = panel.screenshot_error.as_deref() {
        stage = stage.child(
            div()
                .w_full()
                .px(px(12.0))
                .py(px(8.0))
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .text_color(to_hsla(tokens.destructive))
                .child(err.to_owned()),
        );
    } else if let Some(notice) = panel.screenshot_notice.as_deref() {
        stage = stage.child(
            div()
                .w_full()
                .px(px(12.0))
                .py(px(6.0))
                .text_size(px(XS_TEXT_PX))
                .line_height(px(XS_LINE_HEIGHT_PX))
                .text_color(to_hsla(tokens.muted_foreground))
                .child(notice.to_owned()),
        );
    }

    // Main screen viewport + floating controls rail (`DeviceStreamView` + `DeviceControlsRail`).
    let screen_area = div()
        .relative()
        .flex()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .w_full()
        .child(render_device_stream(panel, open, cx))
        .child(render_controls_rail(panel, open, cx));

    stage = stage.child(screen_area);

    let mut workspace = h_flex().relative().flex_1().min_h_0().w_full().child(stage);
    if panel.tools_open {
        workspace = workspace.child(render_tools_panel(panel, open, cx));
    }

    workspace.into_any_element()
}

/// Live device screen viewport: aspect-fitted GPUI image (`RenderImage`)
/// with right-rail inset, viewport bounds tracking, and Conn's `DeviceLoadingView` overlay when
/// connecting or on stream error.
fn render_device_stream(
    panel: &DevicePanel,
    open: &OpenDevice,
    cx: &mut Context<'_, DevicePanel>,
) -> AnyElement {
    let tokens = &panel.tokens;
    let entity = cx.entity();
    let viewport_bounds = panel.screen_viewport_bounds.clone();

    // Captures the exact viewport bounds (excluding the right controls rail inset) at prepaint
    // without triggering any repaint.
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
        .pr(px(CONTROLS_RAIL_WIDTH_PX))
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
                .right(px(CONTROLS_RAIL_WIDTH_PX))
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
            platform_icon(open.device.platform),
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

/// The floating pill of controls at the right.
fn render_controls_rail(
    panel: &DevicePanel,
    open: &OpenDevice,
    cx: &mut Context<'_, DevicePanel>,
) -> Div {
    let tokens = &panel.tokens;
    let entity = cx.entity();
    let is_android = open.device.platform == DevicePlatform::Android;
    let input_disabled = !panel.input_connected;

    let rail_divider = || {
        div()
            .my(px(4.0))
            .h(px(1.0))
            .w(px(20.0))
            .flex_shrink_0()
            .bg(chrome::alpha(tokens.border, 0.70))
    };

    let mut pill = v_flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(4.0))
        .rounded(px(PILL_RADIUS_PX))
        .border_1()
        .border_color(chrome::alpha(tokens.border, 0.50))
        .bg(chrome::alpha(tokens.background, 0.80))
        .p(px(8.0));

    // Home button.
    pill = pill.child(
        rail_icon_button(
            "device-rail-home",
            "superhero/home.svg",
            tokens,
            false,
            input_disabled,
            {
                let entity = entity.clone();
                move |_, _, cx| {
                    entity.update(cx, |p, _| p.press_hardware_button(HardwareButton::Home));
                }
            },
        )
        .conn_tooltip("Home", tokens),
    );

    if is_android {
        pill = pill
            .child(
                rail_icon_button(
                    "device-rail-back",
                    "superhero/chevron-left.svg",
                    tokens,
                    false,
                    input_disabled,
                    {
                        let entity = entity.clone();
                        move |_, _, cx| {
                            entity.update(cx, |p, _| {
                                p.press_hardware_button(HardwareButton::Back);
                            });
                        }
                    },
                )
                .conn_tooltip("Back", tokens),
            )
            .child(
                rail_icon_button(
                    "device-rail-recents",
                    "superhero/stop.svg",
                    tokens,
                    false,
                    input_disabled,
                    {
                        let entity = entity.clone();
                        move |_, _, cx| {
                            entity.update(cx, |p, _| {
                                p.press_hardware_button(HardwareButton::Recents);
                            });
                        }
                    },
                )
                .conn_tooltip("Recents", tokens),
            );
    } else {
        pill = pill.child(
            rail_icon_button(
                "device-rail-rotate-ios",
                "superhero/retry.svg",
                tokens,
                false,
                input_disabled,
                {
                    let entity = entity.clone();
                    move |_, _, cx| entity.update(cx, |p, _| p.rotate_ios_device())
                },
            )
            .conn_tooltip("Rotate device", tokens),
        );
    }

    pill = pill.child(rail_divider()).child(
        rail_icon_button(
            "device-rail-tools",
            "superhero/adjust.svg",
            tokens,
            panel.tools_open,
            false,
            {
                let entity = entity.clone();
                move |_, _, cx| {
                    entity.update(cx, |p, cx| {
                        p.tools_open = !p.tools_open;
                        p.sync_event_log_stream(cx);
                        cx.notify();
                    });
                }
            },
        )
        .conn_tooltip("Device tools", tokens)
        .test_support(),
    );

    let streaming = panel.stream_status == StreamStatus::Streaming;
    let shot_tooltip = if panel.screenshot_pending {
        "Capturing screenshot"
    } else {
        "Save screenshot"
    };
    pill = pill.child(
        rail_icon_button(
            "device-rail-screenshot",
            "superhero/camera.svg",
            tokens,
            false,
            !streaming || panel.screenshot_pending,
            {
                let entity = entity.clone();
                move |_, _, cx| {
                    entity.update(cx, |p, cx| p.capture_screenshot(cx));
                }
            },
        )
        .conn_tooltip(shot_tooltip, tokens),
    );

    pill = pill.child(
        rail_icon_button(
            "device-rail-switch",
            "superhero/phone.svg",
            tokens,
            false,
            false,
            {
                let entity = entity.clone();
                move |_, _, cx| entity.update(cx, |p, cx| p.return_to_list(cx))
            },
        )
        .aria_label("Switch device")
        .conn_tooltip("Switch device", tokens)
        .test_support(),
    );

    pill = pill.child(
        rail_icon_button(
            "device-rail-power-off",
            "superhero/power.svg",
            tokens,
            false,
            !open.confirmed,
            {
                let entity = entity.clone();
                let (node, device) = (open.node.clone(), open.device.clone());
                move |_, _, cx| entity.update(cx, |p, cx| p.power_off(&node, &device, cx))
            },
        )
        .aria_label("Power off device")
        .conn_tooltip("Power off device", tokens)
        .test_support(),
    );

    // Annotations controls (`Annotate screen` + `Annotation queue` popover).
    let ann_counts = panel.annotations.counts();
    let ann_annotating = panel.annotations.annotating;
    let ann_ready = panel.annotations.project_ready;
    let mut queue_anchor = div().relative().child(
        rail_icon_button(
            "device-rail-annotations-queue",
            "superhero/checklist.svg",
            tokens,
            panel.annotations.queue_open,
            false,
            {
                let entity = entity.clone();
                move |_, _, cx| {
                    entity.update(cx, |p, cx| {
                        p.workspace_menu = None;
                        p.annotations.toggle_queue();
                        cx.notify();
                    });
                }
            },
        )
        .conn_tooltip(
            if ann_counts.waiting > 0 {
                format!("Annotations queue ({} waiting)", ann_counts.waiting)
            } else {
                "Annotations queue".to_owned()
            },
            tokens,
        ),
    );
    if ann_counts.waiting > 0 {
        queue_anchor = queue_anchor.child(
            div()
                .absolute()
                .top(px(-3.0))
                .right(px(-3.0))
                .min_w(px(15.0))
                .h(px(15.0))
                .px(px(3.0))
                .rounded(px(9999.0))
                .bg(to_hsla(tokens.primary))
                .text_color(to_hsla(tokens.primary_foreground))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(9.0))
                .font_weight(FontWeight::SEMIBOLD)
                .child(ann_counts.waiting.to_string()),
        );
    }
    if panel.annotations.queue_open {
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
                let entity = entity.clone();
                Rc::new(move |_, cx| {
                    entity.update(cx, |p, cx| {
                        p.annotations.queue_open = false;
                        p.annotations.confirming_remove = false;
                        cx.notify();
                    });
                })
            },
        };
        queue_anchor = queue_anchor.child(render_queue_popover(
            &panel.annotations,
            tokens,
            QueuePopoverAnchor::LeftOfRail,
            callbacks,
        ));
    }

    pill = pill
        .child(rail_divider())
        .child(
            rail_icon_button(
                "device-rail-annotate",
                "superhero/comment-text.svg",
                tokens,
                ann_annotating,
                !ann_ready,
                move |_, _, cx| {
                    entity.update(cx, |p, cx| {
                        p.workspace_menu = None;
                        p.annotations.toggle_annotating();
                        cx.notify();
                    });
                },
            )
            .conn_tooltip(
                if ann_annotating {
                    "Stop annotating screen"
                } else {
                    "Annotate screen"
                },
                tokens,
            ),
        )
        .child(queue_anchor);

    div()
        .absolute()
        .top_0()
        .bottom_0()
        .right_0()
        .w(px(CONTROLS_RAIL_WIDTH_PX))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .py(px(12.0))
        .pr(px(8.0))
        .child(pill)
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
    let divider = to_hsla(tokens.shell_divider);
    let mono: SharedString = MONO_FONT.into();
    let is_ios = open.device.platform == DevicePlatform::Ios;

    let mut header = h_flex()
        .w_full()
        .h(px(36.0))
        .flex_shrink_0()
        .items_center()
        .gap(px(8.0))
        .border_b_1()
        .border_color(divider)
        .px(px(12.0))
        .child(
            div()
                .text_size(px(SM_TEXT_PX))
                .line_height(px(SM_LINE_HEIGHT_PX))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .child("Tools"),
        );
    if panel.launching {
        header = header.child(superhero_icon("superhero/spinner.svg", 14.0, muted));
    }
    header = header.child(
        div().ml_auto().child(
            chrome::icon_button(
                "device-tools-close",
                "superhero/close.svg",
                tokens,
                false,
                {
                    let entity = entity.clone();
                    move |_, _, cx| {
                        entity.update(cx, |p, cx| {
                            p.tools_open = false;
                            p.sync_event_log_stream(cx);
                            cx.notify();
                        });
                    }
                },
            )
            .conn_tooltip("Close tools", tokens),
        ),
    );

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
        .w(px(288.0))
        .flex_shrink_0()
        .h_full()
        .min_h_0()
        .border_l_1()
        .border_color(divider)
        .bg(to_hsla(tokens.shell_card))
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
        section = section
            .border_b_1()
            .border_color(to_hsla(tokens.shell_divider));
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
