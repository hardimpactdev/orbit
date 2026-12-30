//! Where a value begins and ends in a text that people write: `key: value`, `KEY="a b"`, YAML
//! blocks, and the value on the line behind its key.
//!
//! All positions are bytes of the text as it was written. One reading serves the values of
//! named credentials and those behind an HTTP scheme:
//!
//! 1. [`link`] reads what stands between a label and its value: closing markup and quotes, a
//!    note in brackets, the sign, and what closes behind the sign.
//! 2. [`value_start`] goes on to the value: past a comment or the sign of a YAML block, and over
//!    the line's end, unless the next line is an entry of its own ([`is_entry`]).
//! 3. [`scalar`] reads the value there: a quoted one whole, a block's lines, or a word.

use std::ops::Range;

use super::super::{is_key_char, is_space};
use super::{list_item, name_len, names_credential};

/// The most bytes that a quoted value may have. One that is longer does not end.
const MAX_QUOTED: usize = 8 * 1024;

fn is_line_end(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn is_blank(c: char) -> bool {
    is_space(c) && !is_line_end(c)
}

const QUOTES: [char; 3] = ['"', '\'', '`'];

/// A text with its lines and quotes, read once.
pub(super) struct Text<'a> {
    pub(super) text: &'a str,
    /// Where each line begins.
    lines: Vec<usize>,
    /// How many of each of [`QUOTES`] a line has.
    totals: Vec<[usize; 3]>,
    /// Each quote that is no apostrophe in a word and is not escaped: where it is, its kind,
    /// and how many of its kind the line has before it.
    quotes: Vec<(usize, usize, usize)>,
}

impl<'a> Text<'a> {
    pub(super) fn new(text: &'a str) -> Self {
        let mut lines = vec![0];
        let mut quotes = Vec::new();
        let mut totals = Vec::new();
        let mut counts = [0; 3];
        let mut last = ' ';
        let mut chars = text.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            let next = chars.peek().map_or(' ', |(_, next)| *next);
            if is_line_end(c) {
                lines.push(at + c.len_utf8());
                totals.push(std::mem::take(&mut counts));
            }
            let kind = QUOTES.iter().position(|quote| *quote == c);
            let apostrophe = c == '\'' && last.is_alphanumeric() && next.is_alphanumeric();
            if let Some(kind) = kind
                && let Some(count) = counts.get_mut(kind)
                && last != '\\'
                && !apostrophe
            {
                quotes.push((at, kind, *count));
                *count += 1;
            }
            last = c;
        }
        totals.push(counts);
        Self {
            text,
            lines,
            totals,
            quotes,
        }
    }

    /// The text from `at` on.
    pub(super) fn rest(&self, at: usize) -> &'a str {
        self.text.get(at..).unwrap_or_default()
    }

    pub(super) fn get(&self, span: Range<usize>) -> &'a str {
        self.text.get(span).unwrap_or_default()
    }

    fn first(&self, at: usize) -> Option<char> {
        self.rest(at).chars().next()
    }

    fn skip(&self, at: usize, skipped: impl Fn(char) -> bool) -> usize {
        self.text.len() - self.rest(at).trim_start_matches(skipped).len()
    }

    fn line_start(&self, at: usize) -> usize {
        let line = self.lines.partition_point(|start| *start <= at);
        self.lines.get(line.wrapping_sub(1)).copied().unwrap_or(0)
    }

    /// The rest of the line at `at`.
    fn line(&self, at: usize) -> &'a str {
        let next = self.lines.partition_point(|start| *start <= at);
        let end = self.lines.get(next).copied().unwrap_or(self.text.len());
        let end = end.max(at);
        self.get(at..end).trim_end_matches(is_line_end)
    }

    /// How far the line of `at` is indented.
    fn indent(&self, at: usize) -> usize {
        let start = self.line_start(at);
        self.skip(start, is_blank) - start
    }

    /// Whether the quote at `at` ends a text that began before it on the line, as in
    /// `"Password: " + x`. When the quotes of the line do not pair up, it is taken for the
    /// beginning of a value.
    fn ends_text(&self, at: usize) -> bool {
        let quote = self.quotes.partition_point(|(quote, ..)| *quote < at);
        let Some((_, kind, before)) = self.quotes.get(quote).filter(|quote| quote.0 == at) else {
            return false;
        };
        let line = self.lines.partition_point(|start| *start <= at);
        let total = self.totals.get(line.wrapping_sub(1));
        let total = total.and_then(|line| line.get(*kind)).copied();
        let next = self.first(at + 1);
        before % 2 == 1
            && total.is_some_and(|total| total % 2 == 0)
            && !next.is_some_and(char::is_alphanumeric)
    }
}

fn is_markup(c: char) -> bool {
    matches!(c, '*' | '_')
}

/// The quote that ends what `open` begins.
fn closing(open: char) -> Option<char> {
    match open {
        '"' | '\'' | '`' => Some(open),
        '“' => Some('”'),
        '‘' => Some('’'),
        _ => None,
    }
}

/// What stands between a label and its value.
pub(super) struct Link {
    /// `:` or `=`, also of `:=`, `==` and `=>`. `None` for "is".
    pub(super) sign: Option<char>,
    /// Whether the label is marked up, as `**Token**` or `` `token` ``.
    pub(super) marked: bool,
    /// Whether a space stands before the sign.
    apart: bool,
    /// Whether the label's quotes or markup close before the sign, and behind it.
    closed: bool,
    closed_behind: bool,
    /// Where the side of the value begins.
    pub(super) end: usize,
}

/// Reads the link behind the label that ends at `at`: `**Token**:`, `**Token:**`, `"token" =`,
/// `Token (staging):`, `token is`.
pub(super) fn link(text: &Text<'_>, at: usize) -> Option<Link> {
    let label_end = text.skip(at, |c| {
        is_markup(c) || matches!(c, '"' | '\'' | '`' | '”' | '’' | '\\')
    });
    let mut marked = text.get(at..label_end).contains(['*', '_', '`']);
    let mut next = text.skip(label_end, is_space);
    // A short note.
    let mut note = text.rest(next).char_indices().take(64);
    if note.next().is_some_and(|(_, c)| c == '(')
        && let Some((end, ')')) = note.find(|(_, c)| matches!(c, '(' | ')') || is_line_end(*c))
    {
        next = text.skip(next + end + 1, is_space);
    }
    let sign_at = |at: usize| text.first(at).filter(|c| matches!(c, ':' | '='));
    let mut end = next;
    let mut sign = sign_at(next);
    if sign.is_none() {
        let word = text
            .rest(next)
            .split(|c: char| !c.is_alphanumeric())
            .next()?;
        if !["is", "was", "equals"].contains(&word.to_ascii_lowercase().as_str()) {
            return None;
        }
        end += word.len();
        sign = sign_at(end);
    }
    let mut closed_behind = false;
    if sign.is_some() {
        end += 1;
        end += usize::from(text.rest(end).starts_with(['=', '>']));
        // Marks that close here. Markup does so before a space, a quote if it began before.
        let mut marks = end;
        while let Some(c) = text.first(marks)
            && (is_markup(c) || (closing(c).is_some() && text.ends_text(marks)))
        {
            marks += c.len_utf8();
        }
        let behind = text.rest(marks);
        if marks > end && (behind.is_empty() || behind.starts_with(is_space)) {
            marked |= text.get(end..marks).contains(['*', '_', '`']);
            closed_behind = true;
            end = marks;
        }
    }
    Some(Link {
        sign,
        marked,
        apart: next > label_end,
        closed: label_end > at,
        closed_behind,
        end,
    })
}

/// Where a value begins, and whether it is a YAML block.
pub(super) struct Start {
    pub(super) at: usize,
    pub(super) block: bool,
}

/// Goes from the end of a link or a scheme to the value. `sign` is the sign of the entry that
/// the value is in. `None` when there is no value: the next line is an entry of its own.
pub(super) fn value_start(text: &Text<'_>, from: usize, sign: Option<char>) -> Option<Start> {
    let mut at = text.skip(from, is_blank);
    let mut block = false;
    if sign == Some(':') {
        let line = text.line(at);
        let indicator = line
            .strip_prefix(['|', '>'])
            .map(|line| line.trim_start_matches(|c: char| matches!(c, '+' | '-' | '0'..='9')));
        block = indicator.is_some_and(|more| {
            let more = more.trim_start_matches(is_blank);
            more.is_empty() || more.starts_with('#')
        });
        if block || line.starts_with("# ") {
            at += line.len();
        }
    }
    let next = text.skip(at, is_space);
    if !block && text.get(at..next).contains(is_line_end) {
        // In `KEY=value` lines the next one is a sibling, unless it is indented deeper.
        let sibling = sign == Some('=') && text.indent(next) <= text.indent(from);
        if is_entry(text, next, sibling) {
            return None;
        }
    }
    let at = text.text.len() - list_item(text.rest(next)).len();
    Some(Start {
        at: if block { next } else { at },
        block,
    })
}

/// Whether the line at `at` gives something to a key of its own. In doubt it does not: what is
/// no key is a value, and is masked.
fn is_entry(text: &Text<'_>, at: usize, sibling: bool) -> bool {
    let at = text.text.len() - list_item(text.rest(at)).len();
    // A shell's `export KEY=value`.
    let at = match text.rest(at).strip_prefix("export ") {
        Some(entry) => text.text.len() - entry.len(),
        None => at,
    };
    let line_end = at + text.line(at).len();
    let key = text.skip(at, super::opens);
    // The name of a credential may have a space: "API key".
    let start = text.line(key).to_ascii_lowercase();
    if let Some(len) = name_len(&start) {
        return link(text, key + len).is_some_and(|link| link.end <= line_end);
    }
    let end = text.skip(key, |c| is_key_char(c) || c == '.');
    let name = text.get(key..end);
    let Some(link) = link(text, end).filter(|l| l.end <= line_end && !name.is_empty()) else {
        return false;
    };
    // A key that begins with a quote ends with it. Else the quote is a value's.
    let quoted = text
        .get(at..key)
        .chars()
        .next_back()
        .is_some_and(|c| closing(c).is_some());
    let closed = link.closed || (link.sign == Some(':') && link.closed_behind);
    if quoted && !closed {
        return false;
    }
    if names_credential(name) {
        return true;
    }
    let line = text.line(link.end);
    match link.sign {
        Some(':') => line.is_empty() || line.starts_with(is_space),
        // `x==` and `x=` end Base64 as well, whatever closes behind them.
        Some(_) if link.closed_behind => false,
        Some(_) if !link.apart && text.get(end..link.end).ends_with("==") => false,
        Some(_) => {
            // Among siblings a key may have nothing behind it, or a space.
            let bare = sibling && !may_be_token(name);
            let spaced = link.apart || bare;
            let at = text.skip(link.end, |c| spaced && is_blank(c));
            let value = scalar(text, &Start { at, block: false }).filter(|_| at <= line_end);
            let given = value.is_some_and(|value| {
                let word = text.get(value.span);
                let word = word.trim_end_matches(super::closes);
                value.ended && (value.quoted || !(word.is_empty() || word.starts_with("</")))
            });
            given || bare
        }
        None => false,
    }
}

/// Whether `name` with one `=` behind it may be a token's Base64: of its length, or with a
/// character that no variable has.
fn may_be_token(name: &str) -> bool {
    name.contains('-') || (name.len() >= 15 && name.len() % 4 == 3 && !name.contains('_'))
}

/// A value and how it is written.
pub(super) struct Scalar {
    pub(super) span: Range<usize>,
    pub(super) quoted: bool,
    /// Whether the quote that begins it ends.
    ended: bool,
}

/// Reads the value at `start`. `None` when a quote there only ends a text around it.
pub(super) fn scalar(text: &Text<'_>, start: &Start) -> Option<Scalar> {
    let at = start.at;
    if start.block {
        return Some(Scalar {
            span: block(text, at),
            quoted: false,
            ended: true,
        });
    }
    let quote_at = text.skip(at, |c| c == '\\');
    let Some((open, close)) = text
        .first(quote_at)
        .and_then(|open| Some((open, closing(open)?)))
    else {
        return Some(Scalar {
            span: at..at + word_len(text.rest(at)),
            quoted: false,
            ended: true,
        });
    };
    if text.ends_text(quote_at) {
        return None;
    }
    // `"""a "b" c"""`, and CSV's `""a""`. Two alone are an empty value.
    let run = text.skip(quote_at, |c| c == open);
    let behind = text.first(run);
    let single = quote_at + open.len_utf8();
    let empty = run == single + open.len_utf8()
        && open == close
        && behind.is_none_or(|c| is_space(c) || super::closes(c) || matches!(c, ',' | ';'));
    if empty {
        return Some(Scalar {
            span: single..single,
            quoted: true,
            ended: true,
        });
    }
    let escaped = quote_at > at;
    let content = run;
    let ends = text.rest(content);
    let ends = ends
        .get(..ends.floor_char_boundary(MAX_QUOTED))
        .unwrap_or_default();
    let count = (run - quote_at) / open.len_utf8();
    let end = match count {
        1 => quote_end(ends, close, escaped),
        _ => ends.find(&close.to_string().repeat(count)),
    };
    // One that never ends goes on to the end of its line.
    let len = end.unwrap_or_else(|| text.line(content).trim_end_matches(is_space).len());
    Some(Scalar {
        span: content..content + len,
        quoted: true,
        ended: end.is_some(),
    })
}

/// Where the quote `close` ends `text`: not where it is escaped or doubled, unless the first
/// quote was `escaped` as well.
fn quote_end(text: &str, close: char, escaped: bool) -> Option<usize> {
    let mut chars = text.char_indices().peekable();
    let mut slashes = 0;
    while let Some((at, c)) = chars.next() {
        if c == close {
            let doubled = close != '`' && chars.peek().is_some_and(|(_, next)| *next == close);
            if escaped && slashes % 2 == 1 {
                return Some(at - 1);
            }
            if !escaped && slashes % 2 == 0 {
                if !doubled {
                    return Some(at);
                }
                chars.next();
            }
        }
        slashes = if c == '\\' { slashes + 1 } else { 0 };
    }
    // Quotes that do not follow these rules, such as a path's `"C:\"`.
    text.find(close)
}

/// The lines of a YAML block that begins at `at`: all that are indented as the first.
fn block(text: &Text<'_>, at: usize) -> Range<usize> {
    let depth = text.indent(at);
    let mut end = at + text.line(at).len();
    loop {
        let next = text.skip(end, is_space);
        if depth == 0 || next == text.text.len() || text.indent(next) < depth {
            break;
        }
        end = next + text.line(next).len();
    }
    let content = text.get(at..end);
    at..at + content.trim_end_matches(is_space).len()
}

fn word_len(text: &str) -> usize {
    text.find(|c| is_space(c) || matches!(c, ',' | ';'))
        .unwrap_or(text.len())
}
