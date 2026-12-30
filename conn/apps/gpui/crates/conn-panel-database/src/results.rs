//! The rows of a query (`.lab-db-results table` in the desktop lab), as a view of its own. GPUI
//! reuses what it drew until another result or theme arrives, so a key typed in the SQL editor
//! lays out no rows, and scrolling builds only the rows in sight.

use std::rc::Rc;

use conn_database::api::DatabaseQueryResult;
use conn_theme::Tokens;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{self, UI_LINE_HEIGHT_PX, UI_TEXT_PX, XS_TEXT_PX};
use conn_ui::color::to_hsla;
use conn_ui::theme::MONO_FONT;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, ScrollHandle, SharedString, StyleRefinement,
    UniformListScrollHandle, Window, div, px, uniform_list,
};

use super::store::{CellDisplay, format_cell_value, measure_column_widths};
use super::views::{RESULT_TEXT_X_PX, hover_fill};

/// `.lab-db-results th, td`: `padding: 10px 12px` around a 17px line.
const CELL_PAD_Y_PX: f32 = 10.0;
const CELL_LINE_HEIGHT_PX: f32 = 17.0;

/// The rows of one result and where they are scrolled to.
pub(crate) struct ResultsGrid {
    tokens: Tokens,
    result: Option<Rc<DatabaseQueryResult>>,
    /// Each column's width in `result`, measured once.
    widths: Rc<[f32]>,
    across: ScrollHandle,
    down: UniformListScrollHandle,
    #[cfg(test)]
    pub(crate) renders: usize,
    /// How many rows were built since the test last cleared it.
    #[cfg(test)]
    pub(crate) rows_built: usize,
}

impl ResultsGrid {
    pub(crate) fn new(tokens: Tokens) -> Self {
        Self {
            tokens,
            result: None,
            widths: Rc::from([]),
            across: ScrollHandle::new(),
            down: UniformListScrollHandle::new(),
            #[cfg(test)]
            renders: 0,
            #[cfg(test)]
            rows_built: 0,
        }
    }

    /// Shows `result` from its first row and column. The one already shown stays as it is.
    pub(crate) fn show(
        &mut self,
        result: Option<&Rc<DatabaseQueryResult>>,
        cx: &mut Context<'_, Self>,
    ) {
        let same = match (&self.result, result) {
            (Some(shown), Some(next)) => Rc::ptr_eq(shown, next),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        self.result = result.cloned();
        self.widths = result.map_or_else(
            || Rc::from([]),
            |result| measure_column_widths(result).into(),
        );
        self.across = ScrollHandle::new();
        self.down = UniformListScrollHandle::new();
        cx.notify();
    }

    pub(crate) fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens;
        cx.notify();
    }

    /// The layout of the cached view: all of the space under the tabs.
    pub(crate) fn style() -> StyleRefinement {
        StyleRefinement::default().size_full()
    }

    /// `(across, down)`, each zero or less.
    #[cfg(test)]
    pub(crate) fn scrolled(&self) -> (f32, f32) {
        (
            self.across.offset().x.as_f32(),
            self.down.0.borrow().base_handle.offset().y.as_f32(),
        )
    }

    fn render_header(&self, result: &DatabaseQueryResult, total_width: f32) -> impl IntoElement {
        let tokens = &self.tokens;
        let mut header = h_flex()
            .id("db-results-header")
            .test_support()
            .a11y_group("panel.database.results.header", "Result columns")
            .flex_shrink_0()
            .w_full()
            .min_w(px(total_width))
            .items_center()
            .bg(to_hsla(chrome::card_solid_fill(tokens)))
            .border_b_1()
            .border_color(chrome::bar_line(tokens))
            .font_weight(FontWeight::MEDIUM)
            .text_color(to_hsla(tokens.muted_foreground));
        for (index, column) in result.columns.iter().enumerate() {
            header = header.child(cell(&self.widths, index).child(column.clone()));
        }
        header
    }

    fn render_row(
        &self,
        result: &DatabaseQueryResult,
        row_index: usize,
        total_width: f32,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let muted = to_hsla(tokens.muted_foreground);
        let hover = hover_fill(tokens);
        let mut line = h_flex()
            .id(SharedString::from(format!("db-row-{row_index}")))
            .a11y_group(
                format!("panel.database.row.{row_index}"),
                format!("Result row {}", row_index + 1),
            )
            .w_full()
            .min_w(px(total_width))
            .items_center()
            .border_b_1()
            .border_color(chrome::bar_line(tokens))
            .text_color(to_hsla(tokens.foreground))
            .hover(move |s| s.bg(hover));
        let row = result.rows.get(row_index);
        for (index, column) in result.columns.iter().enumerate() {
            let cell = cell(&self.widths, index);
            line = line.child(
                match format_cell_value(row.and_then(|row| row.get(column))) {
                    CellDisplay::Null => cell.italic().text_color(muted).child("NULL"),
                    CellDisplay::Text(text) => cell.child(text),
                },
            );
        }
        line.into_any_element()
    }
}

/// One cell of column `index`. The last column takes the width that is left.
fn cell(widths: &[f32], index: usize) -> Div {
    let width = px(widths.get(index).copied().unwrap_or_default());
    let cell = div()
        .px(px(RESULT_TEXT_X_PX))
        .py(px(CELL_PAD_Y_PX))
        .overflow_hidden()
        .whitespace_nowrap()
        .truncate();
    if index + 1 == widths.len() {
        cell.flex_1().min_w(width)
    } else {
        cell.w(width).flex_shrink_0()
    }
}

impl Render for ResultsGrid {
    fn render(&mut self, _: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        let Some(result) = self.result.clone() else {
            return div().into_any_element();
        };
        if result.columns.is_empty() {
            // The same muted hint as the panel's others (`.panel p`).
            return div()
                .p(px(RESULT_TEXT_X_PX))
                .text_size(px(UI_TEXT_PX))
                .line_height(px(UI_LINE_HEIGHT_PX))
                .text_color(to_hsla(self.tokens.muted_foreground))
                .child("The query returned no columns.")
                .into_any_element();
        }

        let total_width: f32 = self.widths.iter().sum();
        let header = self.render_header(&result, total_width).into_any_element();
        let row_count = result.rows.len();
        let rows = uniform_list(
            "db-results-body",
            row_count,
            cx.processor(move |grid, range: std::ops::Range<usize>, _, _| {
                #[cfg(test)]
                {
                    grid.rows_built += range.len();
                }
                range
                    .map(|row| grid.render_row(&result, row, total_width))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.down)
        .w_full()
        .flex_1()
        .min_h_0();

        // The header and rows share a horizontal viewport. Only the rows scroll vertically.
        div()
            .id("db-results-across")
            .test_support()
            .size_full()
            .overflow_x_scroll()
            .track_scroll(&self.across)
            .child(
                v_flex()
                    .size_full()
                    .min_w(px(total_width))
                    .font_family(SharedString::from(MONO_FONT))
                    .text_size(px(XS_TEXT_PX))
                    .line_height(px(CELL_LINE_HEIGHT_PX))
                    .child(header)
                    .child(rows),
            )
            .into_any_element()
    }
}
