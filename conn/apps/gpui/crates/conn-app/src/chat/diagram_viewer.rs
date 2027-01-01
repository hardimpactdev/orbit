//! The diagram viewer: a diagram block of a chat message or a Files Markdown preview in a large
//! dialog styled like Settings.
//!
//! It is a window-level overlay owned by `ConnMacApp`, like the image viewer, opened with
//! [`ChatEvent::OpenDiagram`](super::ChatEvent::OpenDiagram) or the Files panel's
//! `FilesEvent::OpenDiagram`. Closing it tells the [`DiagramOrigin`] that opened it. Its canvas is the Files panel's
//! ([`chat_mermaid`], [`Placement::Expanded`]): the dot grid, drag and wheel to pan, pinch or
//! Ctrl/Cmd and the wheel to zoom, double click and Cmd+0 to fit. The header holds the zoom
//! control, Fit and Close. Escape, Close and a click outside the dialog close it and give the
//! keyboard back to the block that opened it. The scrim takes every pointer event, so the
//! chat behind it does not scroll. A new theme draws the chart again.

use conn_panel_files::chat_mermaid::{self, Command, PageMessage, Placement};
use conn_theme::{Appearance, ShellGeometry, Tokens};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, EventEmitter, FocusHandle,
    FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, TestSupportExt as _, Window, anchored, div, point, px,
};

use super::embedded_document::{IsolatedSurface, SurfaceEvent};
use super::markdown::DiagramBlock;
use crate::a11y::ConnA11yExt as _;
use crate::theme::{hsla, hsla_alpha};

/// The dialog takes the window less this margin, up to its largest size.
const MARGIN_PX: f32 = 48.0;
const MAX_WIDTH_PX: f32 = 1280.0;
const MAX_HEIGHT_PX: f32 = 900.0;
const MIN_WIDTH_PX: f32 = 320.0;
const MIN_HEIGHT_PX: f32 = 240.0;
const INNER_BORDER_PX: f32 = 0.5;
const BUTTON_PX: f32 = 28.0;

/// The surface whose diagram block the viewer shows: it draws the block inline again on close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiagramOrigin {
    Chat,
    Files,
}

/// What the viewer opens with.
pub(crate) struct DiagramOpen {
    pub(crate) block: DiagramBlock,
    pub(crate) origin: DiagramOrigin,
    /// The thread the block belongs to; the viewer closes when another thread shows.
    pub(crate) thread_id: Option<String>,
    /// What gets the keyboard back on close: the block, or what had it before.
    pub(crate) return_focus: Option<FocusHandle>,
    pub(crate) reduce_transparency: bool,
}

/// What the viewer tells `ConnMacApp`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiagramViewerEvent {
    Close,
}

/// The expanded page, in the colours it was drawn with.
struct Canvas {
    surface: Entity<IsolatedSurface>,
    tokens: Tokens,
    _events: Subscription,
}

pub(crate) struct DiagramViewer {
    block: DiagramBlock,
    origin: DiagramOrigin,
    thread_id: Option<String>,
    return_focus: Option<FocusHandle>,
    reduce_transparency: bool,
    tokens: Tokens,
    geometry: ShellGeometry,
    canvas: Canvas,
    zoom: Option<u16>,
    failed: Option<String>,
    focus_handle: FocusHandle,
}

impl EventEmitter<DiagramViewerEvent> for DiagramViewer {}

impl std::fmt::Debug for DiagramViewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagramViewer")
            .field("key", &self.block.key)
            .field("zoom", &self.zoom)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl DiagramViewer {
    pub(crate) fn new(
        open: DiagramOpen,
        tokens: Tokens,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let canvas = Self::canvas(&open.block, &tokens, window, cx);
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        Self {
            block: open.block,
            origin: open.origin,
            thread_id: open.thread_id,
            return_focus: open.return_focus,
            reduce_transparency: open.reduce_transparency,
            tokens,
            geometry: ShellGeometry::default(),
            canvas,
            zoom: None,
            failed: None,
            focus_handle,
        }
    }

    /// One canvas draws the block: the chat drops its inline page while the viewer shows it.
    fn canvas(
        block: &DiagramBlock,
        tokens: &Tokens,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Canvas {
        let source = block.source.clone();
        let page_tokens = tokens.clone();
        let surface = cx.new(|cx| {
            IsolatedSurface::new(
                |prefix| chat_mermaid::page(&source, &page_tokens, prefix, Placement::Expanded),
                "chat.diagram-viewer.page",
                "Diagram page",
                tokens.clone(),
                window,
                cx,
            )
            .with_pinch_zoom()
            .with_corner_radius(conn_ui::chrome::PANEL_CARD_BODY_RADIUS_PX)
        });
        let events = cx.subscribe(&surface, |this, _, event: &SurfaceEvent, cx| {
            if let SurfaceEvent::Message(message) = event {
                this.on_page_message(message, cx);
            }
        });
        Canvas {
            surface,
            tokens: tokens.clone(),
            _events: events,
        }
    }

    /// The canvas reports its zoom level, or that the renderer failed.
    fn on_page_message(&mut self, message: &serde_json::Value, cx: &mut Context<'_, Self>) {
        match chat_mermaid::read_message(message) {
            Some(PageMessage::Zoom(zoom)) => self.zoom = Some(zoom),
            Some(PageMessage::Failed(why)) => self.failed = Some(why),
            Some(PageMessage::Height(_)) | None => return,
        }
        cx.notify();
    }

    /// Test helper: the canvas page reports `message`, as Chromium would.
    #[cfg(test)]
    pub(crate) fn page_message_for_test(
        &mut self,
        message: serde_json::Value,
        cx: &mut Context<'_, Self>,
    ) {
        self.on_page_message(&message, cx);
    }

    /// Test helper: the theme the canvas page was drawn in, and the canvas itself.
    #[cfg(test)]
    pub(crate) fn canvas_for_test(&self) -> (Appearance, Entity<IsolatedSurface>) {
        (self.canvas.tokens.appearance, self.canvas.surface.clone())
    }

    pub(crate) fn thread_id(&self) -> Option<&str> {
        self.thread_id.as_deref()
    }

    pub(crate) fn origin(&self) -> DiagramOrigin {
        self.origin
    }

    #[cfg(any(test, feature = "automation"))]
    pub(crate) fn block(&self) -> &DiagramBlock {
        &self.block
    }

    #[cfg(feature = "automation")]
    pub(crate) fn zoom(&self) -> Option<u16> {
        self.zoom
    }

    pub(crate) fn take_return_focus(&mut self) -> Option<FocusHandle> {
        self.return_focus.take()
    }

    /// The canvas draws the chart again in the new theme when it next renders.
    pub(crate) fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        if self.tokens != tokens {
            self.tokens = tokens;
            cx.notify();
        }
    }

    fn close(&mut self, cx: &mut Context<'_, Self>) {
        cx.emit(DiagramViewerEvent::Close);
    }

    pub(crate) fn command(&self, command: Command, cx: &App) {
        self.canvas.surface.read(cx).run_js(command.script());
    }

    /// Escape closes; Cmd+0, Cmd+= and Cmd+- fit and zoom. Returns whether the key was used.
    pub(crate) fn handle_key(&mut self, event: &KeyDownEvent, cx: &mut Context<'_, Self>) -> bool {
        let keystroke = &event.keystroke;
        if keystroke.key == "escape" {
            self.close(cx);
            return true;
        }
        // The page answers the same keys when it has the keyboard; answering them here first
        // keeps one zoom step per key press.
        let modifiers = keystroke.modifiers;
        if !(modifiers.platform || modifiers.control) || modifiers.alt {
            return false;
        }
        let command = match keystroke.key.as_str() {
            "0" => Command::Fit,
            "=" | "+" => Command::ZoomIn,
            "-" => Command::ZoomOut,
            _ => return false,
        };
        self.command(command, cx);
        true
    }

    fn icon_button(
        &self,
        id: &'static str,
        ax_id: &'static str,
        label: &'static str,
        glyph: &'static str,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<'_, Self>) + 'static,
        cx: &mut Context<'_, Self>,
    ) -> impl IntoElement {
        let hover = hsla(self.tokens.shell_header_control_hover);
        div()
            .id(id)
            .a11y_button(ax_id, label)
            .test_support()
            .flex()
            .items_center()
            .justify_center()
            .size(px(BUTTON_PX))
            .rounded(px(9999.0))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                on_click(this, window, cx);
            }))
            .child(conn_ui::icons::superhero_icon(
                glyph,
                14.0,
                hsla(self.tokens.muted_foreground),
            ))
    }

    fn render_header(&self, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let fg = hsla(self.tokens.foreground);
        let muted = hsla(self.tokens.muted_foreground);
        let zoom = self.zoom.filter(|_| self.failed.is_none());
        let controls = div()
            .id("chat-diagram-viewer-zoom")
            .a11y_group("chat.diagram-viewer.zoom", "Diagram zoom")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .when_some(zoom, |group, zoom| {
                group
                    .child(self.icon_button(
                        "chat-diagram-viewer-zoom-out",
                        "chat.diagram-viewer.zoom-out",
                        "Zoom out",
                        "superhero/remove.svg",
                        |this, _, cx| this.command(Command::ZoomOut, cx),
                        cx,
                    ))
                    .child(
                        div()
                            .id("chat-diagram-viewer-zoom-level")
                            .test_support()
                            .a11y(
                                Role::Status,
                                "chat.diagram-viewer.zoom-level",
                                format!("Zoom {zoom}%"),
                            )
                            .min_w(px(44.0))
                            .text_center()
                            .text_size(px(12.0))
                            .text_color(muted)
                            .child(format!("{zoom}%")),
                    )
                    .child(self.icon_button(
                        "chat-diagram-viewer-zoom-in",
                        "chat.diagram-viewer.zoom-in",
                        "Zoom in",
                        "superhero/add.svg",
                        |this, _, cx| this.command(Command::ZoomIn, cx),
                        cx,
                    ))
                    .child(self.icon_button(
                        "chat-diagram-viewer-fit",
                        "chat.diagram-viewer.fit",
                        "Fit diagram",
                        "superhero/fit-scan.svg",
                        |this, _, cx| this.command(Command::Fit, cx),
                        cx,
                    ))
            })
            .child(self.icon_button(
                "chat-diagram-viewer-close",
                "chat.diagram-viewer.close",
                "Close diagram",
                "superhero/close.svg",
                |this, _, cx| this.close(cx),
                cx,
            ));
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(self.geometry.header_height_px))
            .flex_shrink_0()
            .pl(px(20.0))
            .pr(px(self.geometry.workspace_controls_right_px))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(14.0))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .child("Diagram"),
                    )
                    .child(div().text_color(muted).child("/"))
                    .child(div().text_color(muted).child("Mermaid")),
            )
            .child(controls)
    }

    fn render_body(&self) -> AnyElement {
        let Some(why) = &self.failed else {
            return div()
                .id("chat-diagram-viewer-canvas")
                .a11y_group("chat.diagram-viewer.canvas", "Mermaid diagram canvas")
                .test_support()
                .size_full()
                .child(self.canvas.surface.clone())
                .into_any_element();
        };
        // The renderer failed: the source, readable and selectable, with why.
        div()
            .id("chat-diagram-viewer-source")
            .a11y(
                Role::Code,
                "chat.diagram-viewer.source",
                "Mermaid diagram source",
            )
            .size_full()
            .overflow_y_scroll()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .text_color(hsla(self.tokens.muted_foreground))
                    .child(SharedString::from(format!(
                        "Couldn't draw this diagram. {why}"
                    ))),
            )
            .child(
                div()
                    .font_family(conn_ui::theme::MONO_FONT)
                    .text_size(px(13.0))
                    .line_height(px(21.0))
                    .text_color(hsla(self.tokens.code_foreground))
                    .child(SharedString::from(self.block.source.clone())),
            )
            .into_any_element()
    }
}

impl Render for DiagramViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        if self.canvas.tokens != self.tokens {
            self.canvas = Self::canvas(&self.block, &self.tokens, window, cx);
            self.zoom = None;
            self.failed = None;
        }
        let viewport = window.viewport_size();
        let viewport_w = f32::from(viewport.width);
        let viewport_h = f32::from(viewport.height);
        let width = MAX_WIDTH_PX.min((viewport_w - MARGIN_PX).max(MIN_WIDTH_PX));
        let height = MAX_HEIGHT_PX.min((viewport_h - MARGIN_PX).max(MIN_HEIGHT_PX));

        // Settings' scrim and frame: the frame's frosted tint flattened onto the sidebar.
        let scrim_alpha = match self.tokens.appearance {
            Appearance::Dark => 0.50,
            Appearance::Light => 0.25,
        };
        let frame_bg = if self.reduce_transparency {
            hsla(self.tokens.shell_card)
        } else {
            hsla(conn_ui::chrome::composite_over(
                self.tokens.shell_fill,
                self.tokens.sidebar,
            ))
        };
        let inner_bg = hsla(self.tokens.background);
        let inset = px(self.geometry.shell_inset_px);

        let dialog = div()
            .id("chat-diagram-viewer")
            .test_support()
            .a11y(Role::Dialog, "chat.diagram-viewer", "Diagram viewer")
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .w(px(width))
            .h(px(height))
            .rounded(px(self.geometry.window_radius_px))
            .overflow_hidden()
            .bg(frame_bg)
            .border_1()
            .border_color(hsla(self.tokens.shell_inner_border))
            .shadow_lg()
            .font_family(".SystemUIFont")
            .text_size(px(self.geometry.ui_font_size_px))
            .line_height(px(self.geometry.ui_line_height_px))
            .text_color(hsla(self.tokens.foreground))
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(self.render_header(cx))
            .child(
                div()
                    .id("chat-diagram-viewer-body")
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .mx(inset)
                    .mb(inset)
                    .rounded(px(self.geometry.shell_corner_px))
                    .overflow_hidden()
                    .bg(inner_bg)
                    .border(px(INNER_BORDER_PX))
                    .border_color(hsla(self.tokens.shell_inner_border))
                    .child(self.render_body()),
            );

        conn_ui::overlay::deferred(
            anchored().position(point(px(0.0), px(0.0))).child(
                div()
                    .id("chat-diagram-viewer-backdrop")
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(viewport.width)
                    .h(viewport.height)
                    .bg(hsla_alpha(self.tokens.background, scrim_alpha))
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _window, cx| this.close(cx)),
                    )
                    .child(dialog),
            ),
        )
        .with_priority(conn_ui::chrome::MODAL_LAYER_PRIORITY)
    }
}

pub(crate) fn render_overlay(viewer: &Entity<DiagramViewer>) -> AnyElement {
    viewer.clone().into_any_element()
}
