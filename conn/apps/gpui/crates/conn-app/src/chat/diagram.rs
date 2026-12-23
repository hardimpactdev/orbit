//! Mermaid diagrams in chat messages.
//!
//! `conn-markdown` draws the card of a closed `mermaid` fence and asks the chat, through
//! [`markdown::DiagramOptions`], whether it can draw the chart and for the chart itself. The
//! chat draws it like an embedded document ([`super::embedded_mount`]): an [`IsolatedSurface`]
//! held only while its row is in the timeline, with the Files panel's page and renderer
//! ([`chat_mermaid`]). The inline page is still: the chat scrolls over it, and a click opens the
//! diagram viewer ([`super::diagram_viewer`]) on the block. While the viewer shows a block, its
//! inline page goes, so one canvas draws it at a time; the placeholder keeps the row's height.
//!
//! Each block's state is keyed by [`markdown::diagram_key`] (message, place, body): whether the
//! reader switched it to source, the height its chart takes and whether the renderer failed. A
//! thread switch clears it all.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use conn_panel_files::chat_mermaid::{self, PageMessage, Placement};
use conn_theme::Tokens;
use gpui_kit::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, RenderOnce, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _, WeakEntity,
    Window, div, px,
};

use super::color::hsla;
use super::embedded_document::{IsolatedSurface, SurfaceEvent};
use super::markdown::{self, DiagramBlock, DiagramStatus};
use super::{ChatEvent, ChatView};
use crate::a11y::ConnA11yExt as _;

/// The inline chart's height before its page reports one.
pub(super) const INLINE_DEFAULT_HEIGHT_PX: f32 = 280.0;
/// The inline chart's height stays within these; a taller chart is scaled down to fit.
pub(super) const INLINE_MIN_HEIGHT_PX: f32 = 120.0;
pub(super) const INLINE_MAX_HEIGHT_PX: f32 = 480.0;

/// What the chat learns about each diagram block while its thread shows.
#[derive(Debug, Default)]
pub(super) struct DiagramFacts {
    heights: HashMap<String, f32>,
    failed: HashMap<String, String>,
    /// The block the diagram viewer shows.
    expanded: Option<String>,
}

/// The chat's diagram state ([`ChatView::diagrams`]).
#[derive(Debug, Default)]
pub(super) struct ChatDiagrams {
    /// Blocks the reader switched to source.
    pub(super) source_keys: HashSet<String>,
    /// Shared with the render hooks, which outlive the borrow of the view.
    facts: Rc<RefCell<DiagramFacts>>,
}

impl ChatDiagrams {
    /// Forgets every block: another thread shows.
    pub(super) fn clear(&mut self) {
        self.source_keys.clear();
        *self.facts.borrow_mut() = DiagramFacts::default();
    }
}

/// The block id a diagram key starts with ([`markdown::diagram_key`]).
pub(super) fn block_id(key: &str) -> &str {
    key.rsplit_once('@').map_or(key, |(block, _)| block)
}

/// The inline page and what listens to it, for as long as the block's row shows.
struct InlineSurface {
    surface: Entity<IsolatedSurface>,
    tokens: Tokens,
    _events: Subscription,
}

fn inline_surface(
    block: &DiagramBlock,
    tokens: &Tokens,
    view: WeakEntity<ChatView>,
    window: &mut Window,
    cx: &mut App,
) -> InlineSurface {
    let source = block.source.clone();
    let page_tokens = tokens.clone();
    let surface = cx.new(|cx| {
        IsolatedSurface::new(
            |prefix| chat_mermaid::page(&source, &page_tokens, prefix, Placement::Inline),
            format!("chat.md.{}.diagram.canvas", block.block_id),
            "Diagram page",
            tokens.clone(),
            window,
            cx,
        )
    });
    let key = block.key.clone();
    let events = cx.subscribe(&surface, move |_, event: &SurfaceEvent, cx| {
        if let SurfaceEvent::Message(message) = event {
            let _ = view.update(cx, |view, cx| {
                view.on_inline_page_message(&key, message, cx)
            });
        }
    });
    InlineSurface {
        surface,
        tokens: tokens.clone(),
        _events: events,
    }
}

/// A drawn diagram in its message.
#[derive(IntoElement)]
struct DiagramMount {
    /// Element state key: the connection epoch, the thread and the block's diagram key.
    key: SharedString,
    block: DiagramBlock,
    height: f32,
    expanded: bool,
    tokens: Tokens,
    view: WeakEntity<ChatView>,
}

impl RenderOnce for DiagramMount {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let block_id = self.block.block_id.clone();
        // The block keeps its focus while the viewer shows it, so closing gives it back.
        let focus = window
            .use_keyed_state(
                SharedString::from(format!("{}:focus", self.key)),
                cx,
                |_, cx| cx.focus_handle(),
            )
            .read(cx)
            .clone();
        let surface = (!self.expanded).then(|| {
            let state = window.use_keyed_state(self.key.clone(), cx, |window, cx| {
                inline_surface(&self.block, &self.tokens, self.view.clone(), window, cx)
            });
            // A new theme draws the chart again in its colours.
            if state.read(cx).tokens != self.tokens {
                let next = inline_surface(&self.block, &self.tokens, self.view.clone(), window, cx);
                state.update(cx, |state, _| *state = next);
            }
            state.read(cx).surface.clone()
        });
        let muted = hsla(self.tokens.muted_foreground);
        let open = {
            let view = self.view.clone();
            let block = self.block.clone();
            let focus = focus.clone();
            move |window: &mut Window, cx: &mut App| {
                window.focus(&focus, cx);
                let _ = view.update(cx, |view, cx| {
                    view.open_diagram(block.clone(), Some(focus.clone()), cx);
                });
            }
        };
        let open_by_key = open.clone();
        div()
            .id(SharedString::from(format!("diagram-inline-{block_id}")))
            .relative()
            .w_full()
            .h(px(self.height))
            .bg(hsla(self.tokens.code_background))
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
                None => div()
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
            })
            // The page is still: the chat scrolls over it, and a click opens the viewer.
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
        let facts = self.diagrams.facts.clone();
        let status = Rc::new(move |block: &DiagramBlock| {
            if !chat_mermaid::is_supported(&block.source) {
                return DiagramStatus::Unsupported;
            }
            match facts.borrow().failed.get(&block.key) {
                Some(why) => DiagramStatus::Failed(why.clone()),
                None => DiagramStatus::Ready,
            }
        });
        let facts = self.diagrams.facts.clone();
        let tokens = self.tokens.clone();
        let view = cx.entity().downgrade();
        let scope = format!(
            "diagram-{}-{}",
            self.mount_epoch,
            self.thread_id.as_deref().unwrap_or_default()
        );
        let mount = Rc::new(move |block: &DiagramBlock| {
            let facts = facts.borrow();
            DiagramMount {
                key: format!("{scope}-{}", block.key).into(),
                block: block.clone(),
                height: facts
                    .heights
                    .get(&block.key)
                    .copied()
                    .unwrap_or(INLINE_DEFAULT_HEIGHT_PX),
                expanded: facts.expanded.as_deref() == Some(block.key.as_str()),
                tokens: tokens.clone(),
                view: view.clone(),
            }
            .into_any_element()
        });
        let toggle_view = cx.entity().downgrade();
        let expand_view = cx.entity().downgrade();
        markdown::DiagramOptions {
            source_keys: &self.diagrams.source_keys,
            status,
            mount,
            on_toggle_source: Rc::new(move |key, _window, cx| {
                let _ = toggle_view.update(cx, |view, cx| view.toggle_diagram_source(key, cx));
            }),
            on_expand: Rc::new(move |block, window, cx| {
                let focus = window.focused(cx);
                let _ = expand_view.update(cx, |view, cx| view.open_diagram(block, focus, cx));
            }),
        }
    }

    /// What block `key`'s inline page reports: the height its chart takes, or that it failed.
    fn on_inline_page_message(
        &mut self,
        key: &str,
        message: &serde_json::Value,
        cx: &mut Context<'_, Self>,
    ) {
        match chat_mermaid::read_message(message) {
            Some(PageMessage::Height(height)) => self.set_diagram_height(key, height, cx),
            Some(PageMessage::Failed(why)) => self.set_diagram_failed(key, why, cx),
            Some(PageMessage::Zoom(_)) | None => {}
        }
    }

    /// Switches a block between its chart and its source.
    pub(super) fn toggle_diagram_source(&mut self, key: String, cx: &mut Context<'_, Self>) {
        if !self.diagrams.source_keys.remove(&key) {
            self.diagrams.source_keys.insert(key.clone());
        }
        self.remeasure_for_block(block_id(&key));
        cx.notify();
    }

    /// The inline page's chart takes `height` at its width.
    pub(super) fn set_diagram_height(
        &mut self,
        key: &str,
        height: f32,
        cx: &mut Context<'_, Self>,
    ) {
        let height = height
            .clamp(INLINE_MIN_HEIGHT_PX, INLINE_MAX_HEIGHT_PX)
            .round();
        {
            let mut facts = self.diagrams.facts.borrow_mut();
            if facts.heights.get(key) == Some(&height) {
                return;
            }
            facts.heights.insert(key.to_owned(), height);
        }
        self.remeasure_for_block(block_id(key));
        cx.notify();
    }

    /// The renderer could not draw a block: it shows its source and why.
    pub(super) fn set_diagram_failed(
        &mut self,
        key: &str,
        why: String,
        cx: &mut Context<'_, Self>,
    ) {
        self.diagrams
            .facts
            .borrow_mut()
            .failed
            .insert(key.to_owned(), why);
        self.remeasure_for_block(block_id(key));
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
        self.diagrams.facts.borrow_mut().expanded = Some(block.key.clone());
        cx.emit(ChatEvent::OpenDiagram {
            block,
            return_focus,
        });
        cx.notify();
    }

    /// The diagram viewer closed: the block draws inline again.
    pub(crate) fn diagram_viewer_closed(&mut self, cx: &mut Context<'_, Self>) {
        if self.diagrams.facts.borrow_mut().expanded.take().is_some() {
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
        self.on_inline_page_message(key, &message, cx);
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
        self.diagrams.facts.borrow().heights.get(key).copied()
    }

    /// Test helper: the block the diagram viewer shows.
    pub(crate) fn diagram_expanded_for_test(&self) -> Option<String> {
        self.diagrams.facts.borrow().expanded.clone()
    }

    /// Test helper: what the chat holds about diagram blocks, as counts of source toggles,
    /// heights and failures.
    pub(crate) fn diagram_state_sizes_for_test(&self) -> (usize, usize, usize) {
        let facts = self.diagrams.facts.borrow();
        (
            self.diagrams.source_keys.len(),
            facts.heights.len(),
            facts.failed.len(),
        )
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
                    (f32::from(chart.size.height) - INLINE_DEFAULT_HEIGHT_PX).abs() < 0.5,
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
