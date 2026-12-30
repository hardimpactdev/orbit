//! Completes what is typed in an address field to an address that loaded before, for both Browser
//! toolbars: the field holds the typed text with the rest of the highlighted match selected after
//! it, and a list under it offers the newest matches.
//!
//! The typed text is the only draft. What completion puts in the field is a preview: typing
//! replaces it, and Escape, a blur or another tab takes it out again. Accepting a match opens the
//! address it stands for, not the text in the field.

use std::ops::Range;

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
    /// What was selected in the field while it showed the preview: what composed text replaces.
    selection: Range<usize>,
    /// The edits not taken by [`Self::edited`] yet, folded into one.
    edit: Option<Edit>,
}

/// What the user's edits made of the field.
#[derive(Debug)]
struct Edit {
    text: String,
    /// How much of `text`, from its start, is typed. The rest is what is left of a preview.
    typed: usize,
    /// The last edit put text in, so a match may be completed. A deletion must not bring back what
    /// it took out.
    inserted: bool,
}

/// How much of the text is typed after `replaced` of it became `new_end - replaced.start` bytes,
/// when `typed` bytes were before. An edit that begins inside the preview takes the preview up to
/// there, so all of the text is typed then (`None`).
fn typed_after(typed: usize, replaced: &Range<usize>, new_end: usize) -> Option<usize> {
    (replaced.start <= typed).then(|| new_end + typed.saturating_sub(replaced.end))
}

/// What of `old` a replacement of `selection` took to make it `new`, and where the new text ends.
/// Without such a replacement, the smallest one that does.
fn replacement(old: &str, new: &str, selection: &Range<usize>) -> (Range<usize>, usize) {
    let (old_bytes, new_bytes) = (old.as_bytes(), new.as_bytes());
    let tail = old.len().saturating_sub(selection.end);
    if let Some(new_end) = new.len().checked_sub(tail)
        && new_end >= selection.start
        && old_bytes.get(..selection.start) == new_bytes.get(..selection.start)
        && old_bytes.get(old.len() - tail..) == new_bytes.get(new_end..)
    {
        return (selection.clone(), new_end);
    }
    let start = old
        .char_indices()
        .zip(new.chars())
        .find(|((_, a), b)| a != b)
        .map_or(old.len().min(new.len()), |((at, _), _)| at);
    let tail: usize = old[start..]
        .chars()
        .rev()
        .zip(new[start..].chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum();
    (start..old.len() - tail, new.len() - tail)
}

impl AddressCompletion {
    /// Whether the list shows.
    pub(crate) fn is_open(&self) -> bool {
        !self.urls.is_empty()
    }

    /// What the user typed, without the preview. Text being composed counts: the field reports no
    /// change for it until it is committed.
    pub(crate) fn draft(&self, input: &Entity<InputState>, cx: &App) -> String {
        let mut text = input.read(cx).value().to_string();
        match &self.preview {
            Some(preview) if *preview == text => self.draft.clone(),
            Some(preview) => {
                let (replaced, new_end) = replacement(preview, &text, &self.selection);
                if let Some(typed) = typed_after(self.draft.len(), &replaced, new_end) {
                    text.truncate(typed);
                }
                text
            }
            None => text,
        }
    }

    /// The field changed in any way: notes the selection a composition would replace.
    pub(crate) fn note_selection(&mut self, input: &Entity<InputState>, cx: &App) {
        let input = input.read(cx);
        if self.preview.as_deref() == Some(input.value().as_ref()) {
            self.selection = input.selected_range();
        }
    }

    /// The edits of the change that [`Self::edited`] hears of next.
    pub(crate) fn note_edits(&mut self, event: &InputEditsEvent) {
        for (edit, text) in event.edits() {
            let text = text.to_string();
            let previewed = self
                .edit
                .is_none()
                .then_some(self.preview.as_ref())
                .flatten();
            let (replaced, new_end) = match previewed {
                // Composed text is reported as one edit of the whole field.
                Some(preview) if edit.start_byte == 0 && edit.old_end_byte == preview.len() => {
                    replacement(preview, &text, &self.selection)
                }
                _ => (edit.start_byte..edit.old_end_byte, edit.new_end_byte),
            };
            // Without a preview all of the field was typed, and stays so.
            let before = match (&self.edit, previewed) {
                (Some(edit), _) if edit.typed < edit.text.len() => Some(edit.typed),
                (None, Some(_)) => Some(self.draft.len()),
                _ => None,
            };
            let typed = before
                .and_then(|typed| typed_after(typed, &replaced, new_end))
                .unwrap_or(text.len());
            self.edit = Some(Edit {
                typed,
                inserted: edit.new_end_byte > edit.start_byte,
                text,
            });
        }
    }

    /// The user changed the field. Takes what is left of a preview out of it, offers what `find`
    /// has for the typed text while the field has the keyboard, and completes the first match after
    /// text typed at the end. Returns the typed text, or `None` for a change that a later one,
    /// queued behind it, has already overtaken.
    pub(crate) fn edited(
        &mut self,
        find: impl FnOnce(&str) -> Vec<String>,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<String> {
        let (mut text, caret, focused) = {
            let input = input.read(cx);
            (
                input.value().to_string(),
                input.cursor(),
                input.focus_handle(cx).is_focused(window),
            )
        };
        if self.edit.as_ref().is_some_and(|edit| edit.text != text) {
            return None;
        }
        let edit = self.edit.take();
        let inserted = edit.as_ref().is_some_and(|edit| edit.inserted);
        text.truncate(edit.map_or(text.len(), |edit| edit.typed));
        let caret = caret.min(text.len());
        let had_preview = self.preview.take().is_some();
        self.urls = if focused { find(&text) } else { Vec::new() };
        self.draft.clone_from(&text);
        self.highlighted = None;
        if inserted && caret == text.len() && self.is_open() {
            self.highlight(0, input, window, cx);
        } else if had_preview {
            // The field's undo history holds the preview this edit replaced. Setting the text
            // clears it, so undo cannot bring the preview back as typed text.
            input.update(cx, |input, cx| {
                input.set_value(text.clone(), window, cx);
                input.set_selected_range(caret..caret, cx);
            });
        }
        Some(text)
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
        self.selection = rest.clone();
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
        // While text is composed the arrows belong to the composition.
        if count == 0 || self.draft(input, cx) != self.draft {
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
        .with_priority(conn_ui::chrome::MENU_LAYER_PRIORITY)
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
