//! Mermaid diagrams in rendered Markdown: chat messages and the Files panel's Markdown preview.
//!
//! `conn-markdown` draws the card of a closed `mermaid` fence and asks the host, through
//! [`markdown::DiagramOptions`], whether it can draw the chart and for the chart itself. Both
//! hosts build those options here ([`options`]) from their [`Diagrams`] and a [`DiagramHost`]:
//! the chart is an [`IsolatedSurface`] with the Files panel's page and renderer
//! ([`chat_mermaid`]), held as element state, so it goes when its block stops drawing. The
//! inline page is still: the document scrolls over it, and a click opens the diagram viewer
//! ([`super::diagram_viewer`]) on the block. While the viewer shows a block, its inline page
//! goes, so one canvas draws it at a time; the placeholder keeps the block's height.
//!
//! The chat's timeline unmounts offscreen rows by itself. The Files preview lays out its whole
//! document in one scroll, so there a block holds its page only while it is in or near the view
//! ([`chat_mermaid::is_near`]) and keeps its measured height while it has none.
//!
//! Each block's state is keyed by [`markdown::diagram_key`] (message or file, place, body):
//! whether the reader switched it to source, the height its chart takes and whether the
//! renderer failed. A thread switch, another file or changed content clears it all.

use std::rc::Rc;

use conn_panel_files::chat_mermaid::{self, DiagramFacts, Diagrams, PageMessage, Placement};
use conn_theme::Tokens;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, RenderOnce, Role, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, Window,
    canvas, div, px,
};

use super::color::hsla;
use super::embedded_document::{IsolatedSurface, SurfaceEvent};
use super::markdown::{self, DiagramBlock, DiagramStatus};
use super::{ChatEvent, ChatView};
use crate::a11y::ConnA11yExt as _;

/// The block id a diagram key starts with ([`markdown::diagram_key`]).
pub(super) fn block_id(key: &str) -> &str {
    key.rsplit_once('@').map_or(key, |(block, _)| block)
}

/// Switches a block (by key) between its chart and its source.
pub(crate) type ToggleHook = Rc<dyn Fn(String, &mut App)>;
/// Takes what a block's (by key) inline page reports.
pub(crate) type MessageHook = Rc<dyn Fn(&str, PageMessage, &mut App)>;
/// Opens a block in the diagram viewer; the focus handle gets the keyboard back on close.
pub(crate) type OpenHook = Rc<dyn Fn(DiagramBlock, Option<FocusHandle>, &mut App)>;

/// Where the diagram blocks of some Markdown draw, and what they tell their host.
pub(crate) struct DiagramHost {
    /// Scopes the blocks' element state: pages and focus. It changes when the content does.
    pub(crate) scope: String,
    pub(crate) tokens: Tokens,
    /// The scroll of a document that lays out whole (the Files preview): a block holds its page
    /// only near its view. `None` when the host unmounts offscreen blocks itself (the chat).
    pub(crate) scroll: Option<ScrollHandle>,
    /// The corners of the card's body, which the page fills.
    pub(crate) corner_radius_px: f32,
    pub(crate) on_toggle_source: ToggleHook,
    pub(crate) on_page_message: MessageHook,
    pub(crate) on_open: OpenHook,
    /// Draws the host again: a block moved into or out of reach of the view. It runs on the
    /// frame after the layout that moved it.
    pub(crate) on_moved: Rc<dyn Fn(&mut App)>,
}

/// How a host draws the diagram fences of its Markdown.
pub(crate) fn options(diagrams: &Diagrams, host: DiagramHost) -> markdown::DiagramOptions<'_> {
    let facts = diagrams.facts();
    let status_facts = facts.clone();
    let status = Rc::new(move |block: &DiagramBlock| {
        if !chat_mermaid::is_supported(&block.source) {
            return DiagramStatus::Unsupported;
        }
        match status_facts.failed(&block.key) {
            Some(why) => DiagramStatus::Failed(why),
            None => DiagramStatus::Ready,
        }
    });
    let host = Rc::new(host);
    let mount_host = host.clone();
    let mount = Rc::new(move |block: &DiagramBlock| {
        DiagramMount {
            key: format!("{}-{}", mount_host.scope, block.key).into(),
            block: block.clone(),
            facts: facts.clone(),
            host: mount_host.clone(),
        }
        .into_any_element()
    });
    let toggle = host.on_toggle_source.clone();
    let open = host.on_open.clone();
    markdown::DiagramOptions {
        source_keys: &diagrams.source_keys,
        status,
        mount,
        on_toggle_source: Rc::new(move |key, _window, cx| toggle(key, cx)),
        on_expand: Rc::new(move |block, window, cx| {
            let focus = window.focused(cx);
            open(block, focus, cx);
        }),
    }
}

/// The inline page and what listens to it, for as long as the block draws it.
struct InlineSurface {
    surface: Entity<IsolatedSurface>,
    tokens: Tokens,
    _events: Subscription,
    #[cfg(test)]
    _count: PageCount,
}

#[cfg(test)]
thread_local! {
    /// Inline pages made, and those still held, on this test's thread.
    static PAGES: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// Counts one inline page while it is held.
#[cfg(test)]
struct PageCount;

#[cfg(test)]
impl PageCount {
    fn new() -> Self {
        PAGES.with(|pages| {
            let (made, held) = pages.get();
            pages.set((made + 1, held + 1));
        });
        Self
    }
}

#[cfg(test)]
impl Drop for PageCount {
    fn drop(&mut self) {
        PAGES.with(|pages| {
            let (made, held) = pages.get();
            pages.set((made, held.saturating_sub(1)));
        });
    }
}

/// Test helper: how many inline diagram pages this thread made, and how many are held now.
#[cfg(test)]
pub(crate) fn inline_pages_for_test() -> (usize, usize) {
    PAGES.with(std::cell::Cell::get)
}

fn inline_surface(
    block: &DiagramBlock,
    host: &Rc<DiagramHost>,
    window: &mut Window,
    cx: &mut App,
) -> InlineSurface {
    let source = block.source.clone();
    let page_tokens = host.tokens.clone();
    let surface = cx.new(|cx| {
        IsolatedSurface::new(
            |prefix| chat_mermaid::page(&source, &page_tokens, prefix, Placement::Inline),
            format!("chat.md.{}.diagram.canvas", block.block_id),
            "Diagram page",
            host.tokens.clone(),
            window,
            cx,
        )
        .with_corner_radius(host.corner_radius_px)
    });
    let key = block.key.clone();
    let on_message = host.on_page_message.clone();
    let events = cx.subscribe(&surface, move |_, event: &SurfaceEvent, cx| {
        if let SurfaceEvent::Message(message) = event
            && let Some(message) = chat_mermaid::read_message(message)
        {
            on_message(&key, message, cx);
        }
    });
    InlineSurface {
        surface,
        tokens: host.tokens.clone(),
        _events: events,
        #[cfg(test)]
        _count: PageCount::new(),
    }
}

/// Whether the block placed at `placed` is in or near `scroll`'s view.
fn near_view(scroll: &ScrollHandle, placed: Option<(f32, f32)>) -> bool {
    chat_mermaid::is_near(
        placed,
        -f32::from(scroll.offset().y),
        f32::from(scroll.bounds().size.height),
    )
}

/// A drawn diagram in its document.
#[derive(IntoElement)]
struct DiagramMount {
    /// Element state key: the host's scope and the block's diagram key.
    key: SharedString,
    block: DiagramBlock,
    facts: DiagramFacts,
    host: Rc<DiagramHost>,
}

impl RenderOnce for DiagramMount {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let block_id = self.block.block_id.clone();
        let height = self.facts.height(&self.block.key);
        let expanded = self.facts.is_expanded(&self.block.key);
        let near = self
            .host
            .scroll
            .as_ref()
            .is_none_or(|scroll| near_view(scroll, self.facts.placed(&self.block.key)));
        // The block keeps its focus while the viewer shows it, so closing gives it back.
        let focus = window
            .use_keyed_state(
                SharedString::from(format!("{}:focus", self.key)),
                cx,
                |_, cx| cx.focus_handle(),
            )
            .read(cx)
            .clone();
        // Not drawing the page's state for a frame drops it: the page goes.
        let surface = (!expanded && near).then(|| {
            let state = window.use_keyed_state(self.key.clone(), cx, |window, cx| {
                inline_surface(&self.block, &self.host, window, cx)
            });
            // A new theme draws the chart again in its colours.
            if state.read(cx).tokens != self.host.tokens {
                let next = inline_surface(&self.block, &self.host, window, cx);
                state.update(cx, |state, _| *state = next);
            }
            state.read(cx).surface.clone()
        });
        let muted = hsla(self.host.tokens.muted_foreground);
        let open = {
            let on_open = self.host.on_open.clone();
            let block = self.block.clone();
            let focus = focus.clone();
            move |window: &mut Window, cx: &mut App| {
                window.focus(&focus, cx);
                on_open(block.clone(), Some(focus.clone()), cx);
            }
        };
        let open_by_key = open.clone();
        // In a document that lays out whole, the block notes where it is after each layout, and
        // draws again on the next frame when that takes it into or out of reach of the view.
        let placement = self.host.scroll.clone().map(|scroll| {
            let (facts, key, host) = (
                self.facts.clone(),
                self.block.key.clone(),
                self.host.clone(),
            );
            canvas(
                move |bounds, window, _| {
                    let top = bounds.top() - scroll.bounds().top() - scroll.offset().y;
                    let placed = (f32::from(top), f32::from(bounds.size.height));
                    facts.place(&key, placed.0, placed.1);
                    // A notify while the frame draws is lost: ask for the next frame instead.
                    if near_view(&scroll, Some(placed)) != near {
                        window.on_next_frame(move |_, cx| (host.on_moved)(cx));
                    }
                },
                |_, (), _, _| {},
            )
            .absolute()
            .size_full()
        });
        div()
            .id(SharedString::from(format!("diagram-inline-{block_id}")))
            .test_support()
            .relative()
            .w_full()
            .h(px(height))
            .rounded(px(self.host.corner_radius_px))
            .bg(hsla(self.host.tokens.code_background))
            .children(placement)
            .child(match surface {
                Some(surface) => div()
                    .id(SharedString::from(format!("diagram-page-{block_id}")))
                    .a11y_group(
                        format!("chat.md.{block_id}.diagram.preview"),
                        "Mermaid diagram preview",
                    )
                    .test_support()
                    .absolute()
                    .inset_0()
                    .child(surface)
                    .into_any_element(),
                None if expanded => div()
                    .id(SharedString::from(format!("diagram-placeholder-{block_id}")))
                    .a11y(
                        Role::Status,
                        format!("chat.md.{block_id}.diagram.placeholder"),
                        "Showing in the diagram viewer",
                    )
                    .test_support()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(13.0))
                    .line_height(px(20.0))
                    .text_color(muted)
                    .child("Showing in the diagram viewer")
                    .into_any_element(),
                // Out of reach of the view: no page, at the height the chart took.
                None => div().into_any_element(),
            })
            // The page is still: the document scrolls over it, and a click opens the viewer.
            .child(
                div()
                    .id(SharedString::from(format!("diagram-open-{block_id}")))
                    .a11y_button(
                        format!("chat.md.{block_id}.diagram.open"),
                        "Open diagram viewer",
                    )
                    .test_support()
                    .track_focus(&focus)
                    .tab_index(0)
                    .absolute()
                    .inset_0()
                    .cursor_pointer()
                    .block_mouse_except_scroll()
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        open(window, cx);
                    })
                    .on_key_down(move |event: &KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            open_by_key(window, cx);
                        }
                    }),
            )
    }
}

impl ChatView {
    /// How this chat draws the diagram fences of its messages.
    pub(super) fn diagram_options(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> markdown::DiagramOptions<'_> {
        let view = cx.entity().downgrade();
        let (toggle_view, message_view) = (view.clone(), view.clone());
        let host = DiagramHost {
            scope: format!(
                "diagram-{}-{}-{}",
                self.mount_epoch,
                self.diagrams.generation(),
                self.thread_id.as_deref().unwrap_or_default()
            ),
            tokens: self.tokens.clone(),
            scroll: None,
            corner_radius_px: super::card_face::CARD_BODY_RADIUS_PX,
            on_toggle_source: Rc::new(move |key, cx| {
                let _ = toggle_view.update(cx, |view, cx| view.toggle_diagram_source(key, cx));
            }),
            on_page_message: Rc::new(move |key, message, cx| {
                let _ = message_view
                    .update(cx, |view, cx| view.on_inline_page_message(key, message, cx));
            }),
            on_open: Rc::new(move |block, focus, cx| {
                let _ = view.update(cx, |view, cx| view.open_diagram(block, focus, cx));
            }),
            on_moved: Rc::new(|_| {}),
        };
        options(&self.diagrams, host)
    }

    /// What block `key`'s inline page reports: the height its chart takes, or that it failed.
    fn on_inline_page_message(
        &mut self,
        key: &str,
        message: PageMessage,
        cx: &mut Context<'_, Self>,
    ) {
        if self.diagrams.take_message(key, message) {
            self.remeasure_for_block(block_id(key));
            cx.notify();
        }
    }

    /// Switches a block between its chart and its source.
    pub(super) fn toggle_diagram_source(&mut self, key: String, cx: &mut Context<'_, Self>) {
        self.remeasure_for_block(block_id(&key));
        self.diagrams.toggle_source(key);
        cx.notify();
    }

    /// Asks the shell to show `block` in the diagram viewer. `return_focus` gets the keyboard
    /// back when it closes.
    pub(super) fn open_diagram(
        &mut self,
        block: DiagramBlock,
        return_focus: Option<FocusHandle>,
        cx: &mut Context<'_, Self>,
    ) {
        self.diagrams.expand(block.key.clone());
        cx.emit(ChatEvent::OpenDiagram {
            block,
            return_focus,
        });
        cx.notify();
    }

    /// The diagram viewer closed: the block draws inline again.
    pub(crate) fn diagram_viewer_closed(&mut self, cx: &mut Context<'_, Self>) {
        if self.diagrams.viewer_closed() {
            cx.notify();
        }
    }

    /// Remeasures the row that holds the Markdown block `block_id` (`<entry>-b<n>…`).
    pub(super) fn remeasure_for_block(&self, block_id: &str) {
        if let Some(entry_id) = block_id.match_indices("-b").find_map(|(at, _)| {
            self.cache
                .find_item_index_for_id(&block_id[..at])
                .map(|_| &block_id[..at])
        }) {
            self.viewport.mark_remeasure_id(entry_id);
        }
    }
}

#[cfg(test)]
impl ChatView {
    /// Test helper: block `key`'s inline page reports `message`, as Chromium would.
    pub(crate) fn diagram_page_message_for_test(
        &mut self,
        key: &str,
        message: serde_json::Value,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(message) = chat_mermaid::read_message(&message) {
            self.on_inline_page_message(key, message, cx);
        }
    }

    /// Test helper: switches block `key` between its chart and its source.
    pub(crate) fn toggle_diagram_source_for_test(
        &mut self,
        key: String,
        cx: &mut Context<'_, Self>,
    ) {
        self.toggle_diagram_source(key, cx);
    }

    /// Test helper: the height block `key`'s chart takes, once its page reported one.
    pub(crate) fn diagram_height_for_test(&self, key: &str) -> Option<f32> {
        self.diagrams.height(key)
    }

    /// Test helper: the block the diagram viewer shows.
    pub(crate) fn diagram_expanded_for_test(&self) -> Option<String> {
        self.diagrams.expanded()
    }

    /// Test helper: what the chat holds about diagram blocks, as counts of source toggles,
    /// heights and failures.
    pub(crate) fn diagram_state_sizes_for_test(&self) -> (usize, usize, usize) {
        self.diagrams.sizes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diagram_key_names_its_block() {
        let key = markdown::diagram_key("msg-1-b2-i0-b1", "sequenceDiagram");
        assert_eq!(block_id(&key), "msg-1-b2-i0-b1");
        assert_eq!(block_id("plain"), "plain");
    }

    /// The native card lays out offscreen at a wide window and at narrow split widths: the
    /// chart fills the text column at its inline height, under one header row whose buttons
    /// stay inside the card.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_drawn_diagram_lays_out_natively_offscreen_at_every_width() {
        use gpui_kit::HeadlessAppContext;
        use gpui_kit::test::TestQueryExt as _;

        let mut ctx = HeadlessAppContext::with_platform(
            std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
            std::sync::Arc::new(crate::superhero::AppAssets),
            gpui_kit::platform::current_headless_renderer,
        );
        let mut thread = conn_state::ThreadState::new("thread-selected");
        thread.synchronized = true;
        thread.entries.push(conn_state::TimelineEntry::Assistant {
            id: "m1".to_owned(),
            markdown: "Flow:\n\n```mermaid\nsequenceDiagram\n    A->>B: hi\n```".to_owned(),
            streaming: false,
            created_at: None,
            run_id: None,
            status: conn_state::ItemStatus::Completed,
        });
        for width in [1100.0_f32, 800.0, 640.0] {
            let (window, _) = super::super::card_shots::open_thread_scene(
                &mut ctx,
                "dark-ocean",
                width,
                900.0,
                thread.clone(),
            );
            ctx.update_window(window, |_, window, _| {
                let card = window.find_by_label("Mermaid diagram").bounds();
                let chart = window.find_by_label("Open diagram viewer").bounds();
                let page = window.find_by_label("Mermaid diagram preview").bounds();
                assert_eq!(page, chart, "at {width}: the page fills the chart");
                assert!(
                    (f32::from(chart.size.height) - chat_mermaid::INLINE_DEFAULT_HEIGHT_PX).abs()
                        < 0.5,
                    "at {width}: chart height {:?}",
                    chart.size.height
                );
                assert!(card.contains(&chart.origin) && chart.right() <= card.right());
                assert!(chart.bottom() <= card.bottom());
                assert!(
                    card.right() <= gpui_kit::px(width),
                    "at {width}: inside the window"
                );
                let header: Vec<_> = ["Show source", "Expand diagram", "Copy code"]
                    .into_iter()
                    .map(|label| window.find_by_label(label).bounds())
                    .collect();
                for button in &header {
                    assert!(
                        card.contains(&button.origin) && button.right() <= card.right(),
                        "at {width}: {button:?} outside {card:?}"
                    );
                    assert_eq!(button.origin.y, header[0].origin.y, "one header row");
                    assert!(button.bottom() <= chart.top(), "above the chart");
                }
                assert!(
                    header[0].right() <= header[1].left() && header[1].right() <= header[2].left()
                );
                assert!(window.try_find_by_label("Toggle word wrap").is_none());
            })
            .unwrap_or_else(|error| panic!("no window: {error}"));
        }
    }
}
