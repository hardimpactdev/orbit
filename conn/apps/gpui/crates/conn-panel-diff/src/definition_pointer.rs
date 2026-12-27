//! The Diff panel's Cmd-hover and Cmd-click on pull request code. What may be looked up, and
//! where, is decided in [`crate::definitions`]; this wires the pointer to it.

use std::time::Duration;

use conn_contract::source::SourceLocation;
use conn_state::diff_parser::DiffLine;
use conn_state::review_coordinates::ReviewSide;
use conn_theme::highlight::HighlightSpan;
use conn_ui::color::to_hsla;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, CursorStyle, ElementId, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, Pixels, Point, SharedString, TestSupportExt as _, TextLayout, div,
};

use crate::definitions::{
    DefinitionProbe, DefinitionRefusal, DefinitionSymbol, PullRequestDefinitions, definition_probe,
    first_location,
};
use crate::{DiffLoadState, DiffPanel, DiffPanelEvent, linked_diff_line, styled_diff_line};

/// Hover waits this long on one symbol before it asks Conn Server, as `conn-files` does.
const HOVER_DEBOUNCE: Duration = Duration::from_millis(90);

/// One drawn code cell: a line of a hunk, on the side of the diff it is drawn on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodeCell {
    file: usize,
    hunk: usize,
    line: usize,
    side: ReviewSide,
}

impl CodeCell {
    pub(crate) fn new(file: usize, hunk: usize, line: usize, side: ReviewSide) -> Self {
        Self {
            file,
            hunk,
            line,
            side,
        }
    }

    /// `diff-code.<file>.<hunk>.<line>.<left|right>`.
    fn element_id(self) -> ElementId {
        let side = match self.side {
            ReviewSide::Left => "left",
            ReviewSide::Right => "right",
        };
        ElementId::Name(SharedString::from(format!(
            "diff-code.{}.{}.{}.{side}",
            self.file, self.hunk, self.line
        )))
    }
}

/// The symbol under a Cmd-held pointer and its lookup.
#[derive(Clone, Debug)]
pub(crate) struct DefinitionHover {
    cell: CodeCell,
    symbol: DefinitionSymbol,
    thread_id: String,
    /// Tells this lookup apart from a later one on the same symbol.
    ticket: u64,
    /// `None` while Conn Server is asked.
    result: Option<Result<SourceLocation, DefinitionRefusal>>,
}

/// The byte under `position` and the text drawn there, once the text is laid out.
fn hit(layout: &TextLayout, position: Point<Pixels>) -> Option<(usize, String)> {
    let index = layout.index_for_position(position).ok()?;
    Some((index, layout.text()))
}

impl DiffPanel {
    /// Lets the shown pull request file resolve definitions through `definitions`, or (`None`)
    /// turns them off. Ignored while no pull request file shows.
    pub fn set_pull_request_definitions(
        &mut self,
        definitions: Option<PullRequestDefinitions>,
        cx: &mut Context<'_, Self>,
    ) {
        self.definition_hover = None;
        self.definitions = definitions.filter(|_| self.pull_request.is_some());
        cx.notify();
    }

    pub(crate) fn drop_definitions(&mut self) {
        self.definitions = None;
        self.definition_hover = None;
    }

    /// The code of one row. With definitions on, it answers Cmd-hover and Cmd-click and
    /// underlines a symbol whose definition resolved.
    pub(crate) fn code_text(
        &self,
        cell: CodeCell,
        line: &DiffLine,
        spans: Option<&[HighlightSpan]>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        if self.definitions.is_none() || self.pull_request.is_none() {
            return styled_diff_line(&line.text, spans).into_any_element();
        }
        let link = self
            .definition_hover
            .as_ref()
            .filter(|hover| hover.cell == cell && matches!(hover.result, Some(Ok(_))))
            .map(|hover| hover.symbol.bytes.clone());
        let linked = link.is_some();
        let styled = match link {
            Some(range) => linked_diff_line(&line.text, spans, range, to_hsla(self.tokens.primary)),
            None => styled_diff_line(&line.text, spans),
        };
        let on_move = styled.layout().clone();
        let on_down = on_move.clone();
        div()
            .id(cell.element_id())
            .test_support()
            .when(linked, |el| el.cursor(CursorStyle::PointingHand))
            .child(styled)
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                let held = event.modifiers == Modifiers::secondary_key(cx);
                let at = held.then(|| hit(&on_move, event.position)).flatten();
                this.definition_pointer(cell, at, false, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if event.modifiers != Modifiers::secondary_key(cx) {
                        return;
                    }
                    cx.stop_propagation();
                    let at = hit(&on_down, event.position);
                    this.definition_pointer(cell, at, true, cx);
                }),
            )
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if !*hovered
                    && this
                        .definition_hover
                        .as_ref()
                        .is_some_and(|hover| hover.cell == cell)
                {
                    this.clear_definition_hover(cx);
                }
            }))
            .into_any_element()
    }

    /// A Cmd-held pointer at byte `at` (and the text drawn there) of `cell`; `None` when the
    /// pointer is off the text or Cmd is not held.
    fn definition_pointer(
        &mut self,
        cell: CodeCell,
        at: Option<(usize, String)>,
        click: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let probe = match at {
            Some((index, drawn)) => self.probe_at(cell, &drawn, index),
            None => Err(DefinitionRefusal::NoSymbol),
        };
        match probe {
            Ok(probe) if click => self.click_definition(probe, cx),
            Ok(probe) => self.hover_definition(cell, probe, cx),
            Err(_) => self.clear_definition_hover(cx),
        }
    }

    fn probe_at(
        &self,
        cell: CodeCell,
        drawn: &str,
        index: usize,
    ) -> Result<DefinitionProbe, DefinitionRefusal> {
        let (Some(definitions), Some(source), DiffLoadState::Loaded(files)) = (
            self.definitions.as_ref(),
            self.pull_request_source(),
            &self.state,
        ) else {
            return Err(DefinitionRefusal::NoCandidate);
        };
        let file = files.get(cell.file).ok_or(DefinitionRefusal::Unmapped)?;
        let line = file
            .hunks
            .get(cell.hunk)
            .and_then(|hunk| hunk.lines.get(cell.line))
            .ok_or(DefinitionRefusal::Unmapped)?;
        definition_probe(
            source,
            file,
            line,
            cell.side,
            drawn,
            index,
            &definitions.candidates,
        )
    }

    fn clear_definition_hover(&mut self, cx: &mut Context<'_, Self>) {
        if self.definition_hover.take().is_some() {
            cx.notify();
        }
    }

    fn next_definition_ticket(&mut self) -> u64 {
        self.definition_ticket = self.definition_ticket.wrapping_add(1);
        self.definition_ticket
    }

    /// Looks the symbol up after a short pause on it. A newer symbol, reload or file drops
    /// the answer.
    fn hover_definition(
        &mut self,
        cell: CodeCell,
        probe: DefinitionProbe,
        cx: &mut Context<'_, Self>,
    ) {
        if self.definition_hover.as_ref().is_some_and(|hover| {
            hover.cell == cell && hover.symbol == probe.symbol && hover.thread_id == probe.thread_id
        }) {
            return;
        }
        let Some(lookup) = self.definitions.as_ref().map(|d| d.lookup.clone()) else {
            return;
        };
        let ticket = self.next_definition_ticket();
        let had_link = self
            .definition_hover
            .as_ref()
            .is_some_and(|hover| matches!(hover.result, Some(Ok(_))));
        self.definition_hover = Some(DefinitionHover {
            cell,
            symbol: probe.symbol,
            thread_id: probe.thread_id,
            ticket,
            result: None,
        });
        if had_link {
            cx.notify();
        }
        let generation = self.generation;
        let current = move |panel: &DiffPanel| {
            panel.generation == generation
                && panel
                    .definition_hover
                    .as_ref()
                    .is_some_and(|hover| hover.ticket == ticket && hover.result.is_none())
        };
        let request = probe.request;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_DEBOUNCE).await;
            if !this
                .read_with(cx, |panel, _| current(panel))
                .unwrap_or(false)
            {
                return;
            }
            let answer = lookup.lookup(request, true).await;
            let _ = this.update(cx, |panel, cx| {
                if !current(panel) {
                    return;
                }
                let result = answer
                    .map_err(|_| DefinitionRefusal::NoMatch)
                    .and_then(first_location);
                if let Some(hover) = panel.definition_hover.as_mut() {
                    hover.result = Some(result);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Resolves the symbol and asks the shell to show its definition. A resolved hover on the
    /// same symbol answers at once; otherwise Conn Server is asked with `mode=first`. Any refusal
    /// is silent.
    fn click_definition(&mut self, probe: DefinitionProbe, cx: &mut Context<'_, Self>) {
        if let Some(hover) = self.definition_hover.as_ref()
            && hover.symbol == probe.symbol
            && hover.thread_id == probe.thread_id
            && let Some(Ok(location)) = &hover.result
        {
            cx.emit(DiffPanelEvent::Definition {
                thread_id: probe.thread_id,
                location: location.clone(),
            });
            return;
        }
        let Some(lookup) = self.definitions.as_ref().map(|d| d.lookup.clone()) else {
            return;
        };
        let generation = self.generation;
        let source = self.pull_request_source().cloned();
        let DefinitionProbe {
            thread_id, request, ..
        } = probe;
        cx.spawn(async move |this, cx| {
            let answer = lookup.lookup(request, false).await;
            let _ = this.update(cx, |panel, cx| {
                // A reload, another file or other definitions since the click drop it.
                let same_thread = panel
                    .definitions
                    .as_ref()
                    .zip(panel.pull_request_source())
                    .and_then(|(d, s)| crate::definitions::select_thread(s, &d.candidates).ok())
                    .is_some_and(|candidate| candidate.thread_id == thread_id);
                if panel.generation != generation
                    || panel.pull_request_source().cloned() != source
                    || !same_thread
                {
                    return;
                }
                if let Ok(location) = answer
                    .map_err(|_| DefinitionRefusal::NoMatch)
                    .and_then(first_location)
                {
                    cx.emit(DiffPanelEvent::Definition {
                        thread_id,
                        location,
                    });
                }
            });
        })
        .detach();
    }

    /// The hovered symbol's thread and its lookup result (`None` while it runs), for tests.
    #[doc(hidden)]
    #[must_use]
    pub fn definition_hover_state(
        &self,
    ) -> Option<(String, Option<Result<SourceLocation, DefinitionRefusal>>)> {
        self.definition_hover
            .as_ref()
            .map(|hover| (hover.thread_id.clone(), hover.result.clone()))
    }
}
