//! The page area's "could not load" state, shared by the Browser tab and web panels: a plain
//! sentence, Chromium's or the server's name for the failure, the address when the owner shows
//! one, and a Retry button reachable by pointer, keyboard and assistive technology.

use conn_theme::Tokens;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::focus_ring;
use conn_ui::color::to_hsla;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::v_flex;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, ClickEvent, FocusHandle, FontWeight, IntoElement, ParentElement, Role,
    SharedString, Styled, Window, div, px,
};

const TEXT_PX: f32 = 13.0;
const LINE_HEIGHT_PX: f32 = 20.0;
const GAP_PX: f32 = 10.0;
const RETRY_HEIGHT_PX: f32 = 28.0;
const RETRY_PAD_X_PX: f32 = 12.0;
const SIDE_PAD_PX: f32 = 24.0;

/// Stable ids for one error view: GPUI element ids and dotted accessibility ids.
#[derive(Clone, Debug)]
pub struct LoadErrorIds {
    /// GPUI id of the view.
    pub view: SharedString,
    /// Accessibility id of the view's group.
    pub view_ax: SharedString,
    /// Accessibility label of the view's group.
    pub view_label: SharedString,
    /// GPUI id of the Retry button.
    pub retry: SharedString,
    /// Accessibility id of the Retry button.
    pub retry_ax: SharedString,
}

/// What the view says.
#[derive(Clone, Debug)]
pub struct LoadErrorText {
    /// One plain sentence: what went wrong.
    pub message: String,
    /// The technical name under it, such as `ERR_CONNECTION_REFUSED` or `HTTP 404`.
    pub detail: String,
    /// The address that failed, already free of credentials; `None` shows none.
    pub address: Option<String>,
}

impl LoadErrorText {
    /// Everything the view says, as one accessibility description.
    #[must_use]
    pub fn description(&self) -> String {
        match &self.address {
            Some(address) => format!("{} {address} ({})", self.message, self.detail),
            None => format!("{} ({})", self.message, self.detail),
        }
    }
}

/// The error state, covering its parent (which must be `relative`). It takes the pointer, so
/// nothing under it receives a click. `on_retry` runs for a click and for Enter or Space while
/// Retry has keyboard focus. `retry_focus` is the owner's handle for Retry, a tab stop
/// (`cx.focus_handle().tab_index(0).tab_stop(true)`), so Tab reaches it. `card_clip` is the clip
/// of the shell card it stands in.
pub fn render_load_error(
    ids: LoadErrorIds,
    text: LoadErrorText,
    retry_focus: &FocusHandle,
    card_clip: &conn_ui::chrome::CardClip,
    tokens: &Tokens,
    on_retry: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let fg = to_hsla(tokens.foreground);
    let muted = to_hsla(tokens.muted_foreground);
    let tile_bg = to_hsla(tokens.shell_tile);
    let tile_border = to_hsla(tokens.shell_tile_border);
    let ring = focus_ring(tokens);
    let line = || div().text_size(px(TEXT_PX)).line_height(px(LINE_HEIGHT_PX));
    let description = text.description();
    v_flex()
        .id(ids.view)
        .test_support()
        .a11y_desc(Role::Group, ids.view_ax, ids.view_label, description)
        .absolute()
        .inset_0()
        .items_center()
        .justify_center()
        .gap(px(GAP_PX))
        .px(px(SIDE_PAD_PX))
        .occlude()
        .child(card_clip.background(to_hsla(conn_ui::chrome::card_solid_fill(tokens))))
        .child(
            line()
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .text_center()
                .child(text.message),
        )
        .children(text.address.map(|address| {
            line()
                .max_w_full()
                .truncate()
                .text_color(muted)
                .child(address)
        }))
        .child(line().text_color(muted).child(text.detail))
        .child(
            div()
                .id(ids.retry)
                .test_support()
                .a11y_button(ids.retry_ax, "Retry")
                .track_focus(retry_focus)
                .focus_visible(move |style| style.shadow(vec![ring]))
                .h(px(RETRY_HEIGHT_PX))
                .px(px(RETRY_PAD_X_PX))
                .flex()
                .items_center()
                .rounded(px(9999.0))
                .bg(tile_bg)
                .border_1()
                .border_color(tile_border)
                .text_size(px(TEXT_PX))
                .text_color(fg)
                .cursor_pointer()
                .on_click(on_retry)
                .child("Retry"),
        )
        .into_any_element()
}
