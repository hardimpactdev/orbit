//! Completes what is typed in an address field to an address that loaded before, for both Browser
//! toolbars: the field holds the typed text with the rest of the highlighted match selected after
//! it, and a list under it offers the newest matches.
//!
//! The typed text is the only draft. What completion puts in the field is a preview: typing
//! replaces it, and Escape, a blur or another tab takes it out again. Accepting a match opens the
//! address it stands for, not the text in the field.

use conn_theme::Tokens;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::chrome::{
    MENU_FONT_PX, MENU_LINE_PX, MENU_ROW_HEIGHT_PX, MENU_ROW_RADIUS_PX, MenuHighlight, menu_surface,
};
use conn_ui::theme::hsla;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{InputEditsEvent, InputState};
use gpui_kit::{
    AnyElement, App, Context, Entity, Focusable as _, InteractiveElement as _, IntoElement as _,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
    div, px,
};

/// The most matches offered at once.
pub(crate) const MAX_COMPLETIONS: usize = 6;
/// The list's gap to its field.
const LIST_GAP_PX: f32 = 6.0;

/// `typed` with the rest of `url` after it, or `None` when `url` does not start with it. Text
/// without a scheme is matched from the host on. Only the scheme and host ignore case.
pub(crate) fn complete(typed: &str, url: &str) -> Option<String> {
    let shown = if typed.contains("://") {
        url
    } else {
        url.split_once("://")?.1
    };
    let (head, rest) = shown.split_at_checked(typed.len())?;
    (!typed.is_empty() && fold_host(head) == fold_host(typed)).then(|| format!("{typed}{rest}"))
}

/// `text` with its scheme and host in lowercase; the path keeps its case.
fn fold_host(text: &str) -> String {
    let host = text.find("://").map_or(0, |at| at + 3);
    let end = text[host..]
        .find(['/', '?', '#'])
        .map_or(text.len(), |at| host + at);
    format!("{}{}", text[..end].to_ascii_lowercase(), &text[end..])
}

/// One address field's completion.
#[derive(Debug, Default)]
pub(crate) struct AddressCompletion {
    /// What the user typed.
    draft: String,
    /// The field's text while a match is highlighted: the draft and the rest of that match.
    preview: Option<String>,
    /// The addresses offered, newest first.
    urls: Vec<String>,
    highlighted: Option<usize>,
    /// The edit whose change comes next: the text it left, and whether it put text in. A deletion
    /// must not bring back what it took out.
    edit: Option<(String, bool)>,
}

impl AddressCompletion {
    /// Whether the list shows.
    pub(crate) fn is_open(&self) -> bool {
        !self.urls.is_empty()
    }

    /// What the user typed, without the preview.
    pub(crate) fn draft(&self, input: &Entity<InputState>, cx: &App) -> String {
        let text = input.read(cx).value();
        if self.preview.as_deref() == Some(text.as_ref()) {
            self.draft.clone()
        } else {
            text.to_string()
        }
    }

    /// The edits of the change that [`Self::edited`] hears of next.
    pub(crate) fn note_edits(&mut self, event: &InputEditsEvent) {
        let edits = event.edits();
        let inserted = edits
            .iter()
            .any(|(edit, _)| edit.new_end_byte > edit.start_byte);
        self.edit = edits.last().map(|(_, text)| (text.to_string(), inserted));
    }

    /// The user changed the field's text, which `urls` start with. Offers them while the field has
    /// the keyboard, and completes the first one after text typed at the end. `false` for a change
    /// that a later one, queued behind it, has already overtaken.
    pub(crate) fn edited(
        &mut self,
        urls: Vec<String>,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let (text, caret, focused) = {
            let input = input.read(cx);
            (
                input.value().to_string(),
                input.cursor(),
                input.focus_handle(cx).is_focused(window),
            )
        };
        let inserted = match self.edit.take() {
            Some((left, _)) if left != text => return false,
            edit => edit.is_some_and(|(_, inserted)| inserted),
        };
        let had_preview = self.preview.take().is_some();
        let at_end = caret == text.len();
        self.draft = text;
        self.highlighted = None;
        self.urls = if focused { urls } else { Vec::new() };
        if inserted && at_end && self.is_open() {
            self.highlight(0, input, window, cx);
        } else if had_preview {
            // The field's undo history holds the preview this edit replaced. Setting the text
            // clears it, so undo cannot bring the preview back as typed text.
            let draft = self.draft.clone();
            input.update(cx, |input, cx| {
                input.set_value(draft, window, cx);
                input.set_selected_range(caret..caret, cx);
            });
        }
        true
    }

    /// Highlights match `index` and previews it in the field.
    fn highlight(
        &mut self,
        index: usize,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(text) = self
            .urls
            .get(index)
            .and_then(|url| complete(&self.draft, url))
        else {
            return;
        };
        self.highlighted = Some(index);
        self.preview = Some(text.clone());
        let rest = self.draft.len()..text.len();
        input.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            // The caret stays at the typed text, so a long address does not scroll it away.
            input.set_selected_range_with_direction(rest, true, cx);
        });
    }

    /// Moves the highlight one row, around the ends. `false` when no list shows.
    pub(crate) fn step(
        &mut self,
        down: bool,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let count = self.urls.len();
        if count == 0 {
            return false;
        }
        let index = match (self.highlighted, down) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(at), true) => (at + 1) % count,
            (Some(at), false) => (at + count - 1) % count,
        };
        self.highlight(index, input, window, cx);
        true
    }

    /// Closes the list and leaves only the typed text in the field. `false` when no list shows.
    pub(crate) fn dismiss(
        &mut self,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if !self.is_open() {
            return false;
        }
        let draft = self.draft(input, cx);
        if self.preview.is_some() && input.read(cx).value().as_ref() != draft {
            input.update(cx, |input, cx| input.set_value(draft.clone(), window, cx));
        }
        self.reset(draft);
        true
    }

    /// Takes the match in row `index`, or the highlighted one: closes the list, shows its address
    /// in the field and returns it. `None`, with the typed text in the field, when there is none.
    pub(crate) fn accept(
        &mut self,
        index: Option<usize>,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        let url = index
            .or(self.highlighted)
            .and_then(|index| self.urls.get(index).cloned());
        let Some(url) = url else {
            self.dismiss(input, window, cx);
            return None;
        };
        input.update(cx, |input, cx| input.set_value(url.clone(), window, cx));
        self.reset(url.clone());
        Some(url)
    }

    /// The field was given `text` by its page or tab: nothing is offered for it.
    pub(crate) fn reset(&mut self, text: String) {
        *self = Self {
            draft: text,
            ..Self::default()
        };
    }
}

/// The list under an address field `field_height_px` high. `choose` takes the clicked row.
pub(crate) fn render_completions<T: 'static>(
    completion: &AddressCompletion,
    field_height_px: f32,
    tokens: &Tokens,
    choose: fn(&mut T, usize, &mut Window, &mut Context<'_, T>),
    cx: &mut Context<'_, T>,
) -> Option<AnyElement> {
    if !completion.is_open() {
        return None;
    }
    let highlight = MenuHighlight::new(tokens);
    let rows = completion.urls.iter().enumerate().map(|(index, url)| {
        let highlighted = completion.highlighted == Some(index);
        let row = div()
            .id(SharedString::from(format!("browser-completion-{index}")))
            .test_support()
            .a11y(
                Role::ListBoxOption,
                format!("browser.completions.{index}"),
                url.clone(),
            )
            .aria_selected(highlighted)
            .flex()
            .items_center()
            .w_full()
            .min_h(px(MENU_ROW_HEIGHT_PX))
            .px(px(8.0))
            .rounded(px(MENU_ROW_RADIUS_PX))
            .text_size(px(MENU_FONT_PX))
            .line_height(px(MENU_LINE_PX))
            .cursor_pointer()
            .hover(move |style| highlight.hover_style(style))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                choose(this, index, window, cx);
            }))
            .child(div().min_w_0().truncate().child(url.clone()));
        if highlighted {
            row.bg(highlight.bg).text_color(highlight.fg)
        } else {
            row.text_color(hsla(tokens.popover_foreground))
        }
    });
    let list = menu_surface("browser-completions".into(), tokens)
        .test_support()
        .a11y(Role::ListBox, "browser.completions", "Visited addresses")
        .w_full()
        .children(rows);
    Some(
        conn_ui::overlay::deferred(
            div()
                .absolute()
                .top(px(field_height_px + LIST_GAP_PX))
                .left_0()
                .right_0()
                .child(list),
        )
        .with_priority(6)
        .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_starts_with_the_typed_text_and_folds_only_scheme_and_host() {
        let page = "https://www.site.test:8443/Docs/a";
        for (typed, expected) in [
            ("w", Some("www.site.test:8443/Docs/a")),
            ("WWW.Site", Some("WWW.Site.test:8443/Docs/a")),
            ("www.site.test:8443/Do", Some("www.site.test:8443/Docs/a")),
            ("HTTPS://www.S", Some("HTTPS://www.Site.test:8443/Docs/a")),
            ("https://", Some(page)),
            (page, Some(page)),
            // The path's case, a dropped `www`, text further on, another scheme, and no text.
            ("www.site.test:8443/do", None),
            ("site", None),
            ("Docs", None),
            ("http://www", None),
            ("https", None),
            ("", None),
            ("wé", None),
            ("https://www.site.test:8443/Docs/a/b", None),
        ] {
            assert_eq!(complete(typed, page).as_deref(), expected, "{typed}");
        }
    }
}
