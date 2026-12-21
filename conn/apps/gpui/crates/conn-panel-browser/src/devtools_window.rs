//! A Browser tab's DevTools, in a window of Commander's own.
//!
//! The persistent CEF host shows no windows: it renders a page's DevTools frontend offscreen as a
//! companion page and announces it (`DevToolsAttached`). This window draws the companion's frames
//! and sends it the pointer, wheel, keys and edit commands, as a Browser tab does for its page.
//! Closing the window closes the companion (`close_devtools`); the companion closing (its page
//! went, or the host closed it) closes the window.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use conn_web::host_runtime::{HostView, key_input};
use conn_web_proto::{InputEvent, PointerPhase};
use gpui_kit::prelude::*;
use gpui_kit::{
    App, Bounds, Context, FocusHandle, KeyDownEvent, KeyUpEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, RenderImage, ScrollDelta, ScrollEvent,
    Window, WindowBounds, WindowHandle, WindowOptions, canvas, div, px, size,
};

use crate::input::map_modifiers;
use crate::web_keyboard::{fallback_key_down_events, fallback_key_up_event, standard_edit_command};

/// The window's title.
pub const TITLE: &str = "Developer Tools";
const SCROLL_LINE_PX: f32 = 40.0;

/// The DevTools window of one Browser tab.
pub struct DevToolsWindow {
    /// The tab's page; its DevTools companion is what this window shows.
    view: Rc<RefCell<Option<HostView>>>,
    focus: FocusHandle,
    frame: Option<(u64, Arc<RenderImage>)>,
    bounds: Option<Bounds<Pixels>>,
    applied: Option<(i32, i32, u32)>,
}

impl std::fmt::Debug for DevToolsWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DevToolsWindow").finish_non_exhaustive()
    }
}

impl DevToolsWindow {
    /// Opens the window for the tab whose page is in `view`.
    pub fn open(view: Rc<RefCell<Option<HostView>>>, cx: &mut App) -> Option<WindowHandle<Self>> {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                Point::default(),
                size(px(960.0), px(640.0)),
            ))),
            titlebar: Some(gpui_kit::TitlebarOptions {
                title: Some(TITLE.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let opened = gpui_kit::open_window(options, cx, |window, cx| {
            window.set_window_title(TITLE);
            cx.new(|cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                // Closing the window closes the companion.
                let closing = view.clone();
                window.on_window_should_close(cx, move |_, _| {
                    if let Some(view) = closing.borrow().as_ref() {
                        view.close_dev_tools();
                    }
                    true
                });
                Self {
                    view,
                    focus,
                    frame: None,
                    bounds: None,
                    applied: None,
                }
            })
        });
        opened
            .ok()
            .and_then(|(handle, _)| handle.downcast::<Self>())
    }

    fn input(&self, event: InputEvent) {
        let client = self
            .view
            .borrow()
            .as_ref()
            .and_then(HostView::devtools_client);
        if let Some(client) = client {
            let _ = client.input(event);
        }
    }

    fn local(&self, position: Point<Pixels>) -> Option<(f32, f32)> {
        let bounds = self.bounds?;
        Some((
            f32::from(position.x) - f32::from(bounds.origin.x),
            f32::from(position.y) - f32::from(bounds.origin.y),
        ))
    }

    fn button(
        &self,
        button: MouseButton,
        down: bool,
        clicks: usize,
        at: Point<Pixels>,
        m: gpui_kit::Modifiers,
    ) {
        let Some((x, y)) = self.local(at) else {
            return;
        };
        let button = match button {
            MouseButton::Left => conn_web_proto::MouseButton::Left,
            MouseButton::Middle => conn_web_proto::MouseButton::Middle,
            MouseButton::Right => conn_web_proto::MouseButton::Right,
            _ => return,
        };
        self.input(InputEvent::Button {
            button,
            down,
            clicks: u8::try_from(clicks.clamp(1, 255)).unwrap_or(1),
            x,
            y,
            modifiers: proto_modifiers(m),
        });
    }

    /// Takes the companion's newest frame, and sizes the companion to the window.
    fn refresh(&mut self, window: &Window, cx: &mut Context<'_, Self>) {
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };
        if let Some(bounds) = self.bounds {
            let scale = window.scale_factor().max(1.0);
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            let wanted = (
                width.round() as i32,
                height.round() as i32,
                (scale * 1000.0) as u32,
            );
            if self.applied != Some(wanted) && width >= 1.0 && height >= 1.0 {
                view.set_devtools_size(width, height, scale);
                self.applied = Some(wanted);
            }
        }
        let Some(snapshot) = view.take_devtools_frame() else {
            return;
        };
        drop(guard);
        let Some(buffer) =
            image::RgbaImage::from_raw(snapshot.width, snapshot.height, snapshot.bgra)
        else {
            return;
        };
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        if let Some((_, old)) = self.frame.replace((snapshot.generation, image)) {
            cx.defer(move |cx| cx.drop_image(old, None));
        }
    }
}

fn proto_modifiers(m: gpui_kit::Modifiers) -> conn_web_proto::Modifiers {
    let m = map_modifiers(m, None, false);
    conn_web_proto::Modifiers {
        shift: m.shift,
        control: m.control,
        alt: m.alt,
        command: m.command,
    }
}

impl Render for DevToolsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.refresh(window, cx);
        let image = self.frame.as_ref().map(|(_, image)| image.clone());
        let entity = cx.entity().downgrade();
        div()
            .id("browser.devtools")
            .size_full()
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, w, cx| {
                    w.focus(&this.focus, cx);
                    this.button(e.button, true, e.click_count, e.position, e.modifiers);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, e: &MouseDownEvent, _, _| {
                    this.button(e.button, true, e.click_count, e.position, e.modifiers);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, e: &MouseUpEvent, _, _| {
                    this.button(e.button, false, e.click_count, e.position, e.modifiers);
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|this, e: &MouseUpEvent, _, _| {
                    this.button(e.button, false, e.click_count, e.position, e.modifiers);
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, _| {
                if let Some((x, y)) = this.local(e.position) {
                    this.input(InputEvent::Pointer {
                        phase: PointerPhase::Move,
                        x,
                        y,
                        modifiers: proto_modifiers(e.modifiers),
                    });
                }
            }))
            .on_scroll(cx.listener(|this, e: &ScrollEvent, _, _| {
                let Some((x, y)) = this.local(e.position) else {
                    return;
                };
                let (dx, dy) = match e.delta {
                    ScrollDelta::Pixels(delta) => (f32::from(delta.x), f32::from(delta.y)),
                    ScrollDelta::Lines(delta) => {
                        (delta.x * SCROLL_LINE_PX, delta.y * SCROLL_LINE_PX)
                    }
                };
                this.input(InputEvent::Wheel {
                    x,
                    y,
                    delta_x: dx,
                    delta_y: dy,
                    modifiers: proto_modifiers(e.modifiers),
                });
            }))
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                cx.stop_propagation();
                if let Some(command) = standard_edit_command(&e.keystroke) {
                    let client = this
                        .view
                        .borrow()
                        .as_ref()
                        .and_then(HostView::devtools_client);
                    if let Some(client) = client {
                        let _ = client.execute_edit_command(edit_command(command));
                    }
                    return;
                }
                for event in fallback_key_down_events(&e.keystroke, e.is_held) {
                    this.input(key_input(&event));
                }
            }))
            .on_key_up(cx.listener(|this, e: &KeyUpEvent, _, cx| {
                cx.stop_propagation();
                this.input(key_input(&fallback_key_up_event(&e.keystroke)));
            }))
            .child(
                canvas(
                    move |bounds, _, cx| {
                        if let Some(entity) = entity.upgrade() {
                            entity.update(cx, |this, cx| {
                                if this.bounds != Some(bounds) {
                                    this.bounds = Some(bounds);
                                    cx.notify();
                                }
                            });
                        }
                    },
                    move |bounds, (), window, _| {
                        if let Some(image) = image {
                            let _ = window.paint_image(
                                bounds,
                                bounds,
                                gpui_kit::Corners::default(),
                                image,
                                0,
                                false,
                            );
                        }
                    },
                )
                .size_full(),
            )
    }
}

fn edit_command(command: conn_web::EditCommand) -> conn_web_proto::EditCommand {
    match command {
        conn_web::EditCommand::Copy => conn_web_proto::EditCommand::Copy,
        conn_web::EditCommand::Cut => conn_web_proto::EditCommand::Cut,
        conn_web::EditCommand::Paste => conn_web_proto::EditCommand::Paste,
        conn_web::EditCommand::SelectAll => conn_web_proto::EditCommand::SelectAll,
        conn_web::EditCommand::Undo => conn_web_proto::EditCommand::Undo,
        conn_web::EditCommand::Redo => conn_web_proto::EditCommand::Redo,
    }
}
