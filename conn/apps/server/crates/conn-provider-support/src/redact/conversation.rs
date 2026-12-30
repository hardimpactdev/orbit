//! [`conversation`]: credentials in what people say or write to each other.
//!
//! It masks what [`super::redact`] does, and more forms that a credential is quoted in. It
//! differs in one point: "basic" and "bearer" are words too. What follows them is still masked
//! unless it is plainly a word, and a Basic value is known by what it holds: Base64 of
//! `user:password`. So "the basic idea" stays, and no credential passes for looking harmless.
//!
//! Every rule reads the text as it was written and only names the [`Spans`] to mask. None sees
//! what another one left, so none can take away the key by which the next one knows a value. A
//! value also ends where the next line starts an assignment of its own ([`starts_assignment`]).

use std::ops::Range;

use conn_support::base64::url_decode;

use super::{is_key_char, is_space, is_word, printable, urls};

const MASK: &str = "[REDACTED]";

/// The parts of a text to mask, in bytes.
type Spans = Vec<Range<usize>>;

/// The words that may follow "bearer". Anything else there is a token.
const BEARER_WORDS: &[&str] = &[
    "a",
    "access",
    "an",
    "and",
    "api",
    "are",
    "as",
    "at",
    "auth",
    "authentication",
    "authorization",
    "based",
    "bond",
    "bonds",
    "but",
    "by",
    "credential",
    "credentials",
    "for",
    "format",
    "from",
    "has",
    "header",
    "headers",
    "if",
    "in",
    "instead",
    "is",
    "jwt",
    "key",
    "keys",
    "method",
    "my",
    "of",
    "on",
    "only",
    "or",
    "prefix",
    "scheme",
    "schemes",
    "share",
    "shares",
    "string",
    "style",
    "that",
    "the",
    "then",
    "to",
    "token",
    "tokens",
    "type",
    "value",
    "values",
    "was",
    "when",
    "which",
    "who",
    "with",
    "your",
];
/// English words that are also Base64 of a pair without a user, such as `:x`.
const PAIR_WORDS: &[&str] = &[
    "Oh", "Oid", "Oil", "Ok", "Oklch", "Old", "Older", "On", "One", "Only", "Onopen", "Onto", "Op",
    "Or", "Os", "Ou",
];
/// Names of a credential, matched at the end of a key. `authorization` names one only by an
/// assignment.
const NAMES: &[&str] = &[
    "authorization",
    "credential",
    "passcode",
    "passphrase",
    "passwd",
    "password",
    "pwd",
    "secret",
    "token",
];
/// What makes a "key" one, before it: `api_key`, "API key", `SECRET_ACCESS_KEY`.
const KEYS: &[&str] = &[
    "access",
    "api",
    "encryption",
    "private",
    "secret",
    "signing",
];
/// Letters and digits that a credential "is" without being one.
const FORMATS: &[&str] = &[
    "aes128", "aes256", "base32", "base58", "base64", "ed25519", "oauth2", "sha256", "sha384",
    "sha512",
];
/// How well-known tokens begin.
const PREFIXES: &[&str] = &[
    "AIza",
    "SG.",
    "dop_v1_",
    "github_pat_",
    "gho_",
    "ghp_",
    "ghr_",
    "ghs_",
    "ghu_",
    "glpat-",
    "hf_",
    "npm_",
    "pypi-",
    "rk_live_",
    "rk_test_",
    "sk_live_",
    "sk_test_",
    "whsec_",
    "xapp-",
    "xoxa-",
    "xoxb-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    "ya29.",
];

/// The text as it may be stored in a conversation or given to another model.
pub fn conversation(text: &str) -> String {
    let text = urls(&printable(&private_keys(text)));
    let mut spans = Spans::new();
    schemes(&text, &mut spans);
    assignments(&text, &mut spans);
    prefixed(&text, &mut spans);
    tokens(&text, &mut spans);
    masked(&text, spans).trim_matches(is_space).to_owned()
}

fn masked(text: &str, mut spans: Spans) -> String {
    spans.sort_by_key(|span| (span.start, span.end));
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for span in spans {
        // One that overlaps the last shares its mark.
        if span.start >= done {
            out.push_str(text.get(done..span.start).unwrap_or_default());
            out.push_str(MASK);
        }
        done = done.max(span.end);
    }
    out.push_str(text.get(done..).unwrap_or_default());
    out
}

/// What links a label to its value: `:`, `=`, `:=`, `=>` or "is".
struct Link<'a> {
    /// `None` for "is".
    sign: Option<char>,
    /// Whether a space stands before the sign.
    apart: bool,
    /// Whether the label is marked up, as `**Token**` or `` `token` ``.
    marked: bool,
    behind: &'a str,
}

/// Reads the link in `rest`, the text behind a label: `**Token**:`, `**Token:**`, `"token" =`,
/// `Token (staging):`.
fn link(rest: &str) -> Option<Link<'_>> {
    let markup = |c: char| matches!(c, '*' | '_' | '`');
    let marks = |c: char| markup(c) || matches!(c, '"' | '\'' | '\\' | '”' | '’');
    let label_end = rest.trim_start_matches(marks);
    let mut marked = rest.get(..rest.len() - label_end.len())?.contains(markup);
    let mut next = label_end.trim_start_matches(is_space);
    // A short note: `Token (staging)`.
    let note = next.char_indices().take(64).skip(1);
    if next.starts_with('(')
        && let Some((end, ')')) = note
            .into_iter()
            .find(|(_, c)| matches!(c, ')' | '(' | '\n' | '\r'))
    {
        next = next.get(end + 1..)?.trim_start_matches(is_space);
    }
    let apart = next.len() < label_end.len();
    let signed = next
        .strip_prefix([':', '='])
        .map(|behind| (next.chars().next(), behind));
    let (sign, behind) = match signed {
        Some(signed) => signed,
        None => {
            let word = next.split(|c: char| !c.is_alphanumeric()).next()?;
            if !["is", "was", "equals"].contains(&word.to_ascii_lowercase().as_str()) {
                return None;
            }
            let behind = next.get(word.len()..)?;
            match behind.strip_prefix([':', '=']) {
                Some(value) => (behind.chars().next(), value),
                None => (None, behind),
            }
        }
    };
    let mut behind = match sign {
        Some(_) => behind.strip_prefix(['=', '>']).unwrap_or(behind),
        None => behind,
    };
    // Markup that closes behind the sign.
    let inside = behind.trim_start_matches(marks);
    let closing = behind.get(..behind.len() - inside.len())?;
    if sign.is_some()
        && (closing.chars().all(markup) || closing.chars().count() == 1)
        && !closing.is_empty()
        && (inside.is_empty() || inside.starts_with(is_space))
    {
        marked |= closing.contains(markup);
        behind = inside;
    }
    Some(Link {
        sign,
        apart,
        marked,
        behind,
    })
}

/// Whether the line at the start of `text` assigns something to a key. In doubt it does not:
/// what is no key is a value, and is masked. So the `=` that ends Base64 is none, whatever
/// closes behind it.
fn starts_assignment(text: &str) -> bool {
    let line = list_item(text)
        .split(['\n', '\r'])
        .next()
        .unwrap_or_default();
    let key = line.trim_start_matches(opens);
    let lower = key.to_ascii_lowercase();
    // The name of a credential may have a space: "API key".
    if let Some(len) = name_len(&lower) {
        return key.get(len..).and_then(link).is_some();
    }
    let end = key.find(|c| !is_key_char(c) && c != '.').unwrap_or(0);
    let (name, rest) = key.split_at(end);
    let Some(link) = link(rest).filter(|_| !name.is_empty()) else {
        return false;
    };
    // The quote that begins a key ends it as well.
    let quote = line
        .get(..line.len() - key.len())
        .and_then(|marks| marks.chars().next_back())
        .filter(|c| matches!(c, '"' | '\'' | '`' | '“' | '‘'))
        .map(closing_quote);
    let ends = |quote| {
        let rest = rest.trim_start_matches('\\');
        rest.starts_with(quote)
            || rest
                .strip_prefix(':')
                .is_some_and(|rest| rest.starts_with(quote))
    };
    if quote.is_some_and(|quote| !ends(quote)) {
        return false;
    }
    if names_credential(name) {
        return true;
    }
    let value = link.behind;
    match link.sign {
        Some('=') if link.apart => !value.trim_start_matches(is_space).is_empty(),
        Some('=') => value
            .trim_start_matches(['"', '\'', '`'])
            .starts_with(|c: char| c.is_alphanumeric() || matches!(c, '/' | '$')),
        Some(_) => value.is_empty() || value.starts_with(is_space),
        None => false,
    }
}

fn closing_quote(quote: char) -> char {
    match quote {
        '“' => '”',
        '‘' => '’',
        same => same,
    }
}

/// Whether a key ends in the name of a credential.
fn names_credential(key: &str) -> bool {
    let lower = key.trim_end_matches('_').to_ascii_lowercase();
    lower
        .char_indices()
        .any(|(at, _)| lower.get(at..).and_then(name_len) == Some(lower.len() - at))
}

/// What stands behind the dashes of a YAML list.
fn list_item(text: &str) -> &str {
    let mut item = text;
    while let Some(rest) = item.strip_prefix("- ") {
        item = rest.trim_start_matches(' ');
    }
    item
}

/// Whether the value behind `gap` lies on a later line that is an assignment itself.
fn is_next_assignment(gap: &str, value: &str) -> bool {
    gap.contains(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}']) && starts_assignment(value)
}

/// The word at the start of `text`.
fn word_of(text: &str) -> &str {
    text.split(|c| is_space(c) || matches!(c, ',' | ';'))
        .next()
        .unwrap_or_default()
}

/// What follows "bearer" or "basic".
fn schemes(text: &str, spans: &mut Spans) {
    let lower = text.to_ascii_lowercase();
    for scheme in ["bearer", "basic"] {
        for (at, _) in lower.match_indices(scheme) {
            let (Some(before), Some(rest)) = (text.get(..at), text.get(at + scheme.len()..)) else {
                continue;
            };
            let value = rest.trim_start_matches(is_space);
            let gap = rest.get(..rest.len() - value.len()).unwrap_or_default();
            if before.ends_with(is_word) || gap.is_empty() || is_next_assignment(gap, value) {
                continue;
            }
            // Quotes around the value stay. A mark from an earlier pass is no value.
            let mut inner = list_item(value);
            while !inner.starts_with(MASK)
                && let Some(rest) = inner.strip_prefix(opens)
            {
                inner = rest;
            }
            let word = word_of(inner);
            let word = match word.ends_with(MASK) {
                true => word,
                false => word.trim_end_matches(closes),
            };
            if !word.is_empty() && !inner.starts_with(MASK) && !is_harmless(before, scheme, word) {
                let start = text.len() - inner.len();
                spans.push(start..start + word.len());
            }
        }
    }
}

/// Whether `word` behind a scheme is plainly no credential.
fn is_harmless(before: &str, scheme: &str, word: &str) -> bool {
    let named = before.trim_end_matches(|c| is_space(c) || opens(c) || matches!(c, ':' | '='));
    let assigned = before
        .get(named.len()..)
        .is_some_and(|between| between.contains([':', '=']));
    if assigned && named.to_ascii_lowercase().ends_with("authorization") {
        return false;
    }
    if scheme == "bearer" {
        parts(word).all(|part| BEARER_WORDS.contains(&part.to_ascii_lowercase().as_str()))
    } else {
        follows_basic(word)
    }
}

/// Quotes and brackets that may stand before a value.
fn opens(c: char) -> bool {
    matches!(
        c,
        '"' | '\'' | '`' | '*' | '(' | '[' | '{' | '<' | '$' | '“' | '‘' | '\\'
    )
}

/// Quotes, brackets and the end of a sentence behind it.
fn closes(c: char) -> bool {
    matches!(
        c,
        '"' | '\''
            | '`'
            | '*'
            | ')'
            | ']'
            | '}'
            | '>'
            | '”'
            | '’'
            | '\\'
            | '.'
            | '!'
            | '?'
            | ':'
            | '…'
    )
}

fn parts(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
}

/// Whether what follows "basic" is plainly no credential.
fn follows_basic(word: &str) -> bool {
    if holds_pair(word, 0) {
        return false;
    }
    // A name in camel case is made of words, not of single letters.
    let ordinary = |part: &str| {
        let mut length = 0;
        let mut words = true;
        let mut last = ' ';
        for c in part.chars() {
            if last.is_lowercase() && c.is_uppercase() {
                words &= length >= 2;
                length = 0;
            }
            length += 1;
            last = c;
        }
        part.chars().count() <= 6 || (part.chars().all(char::is_alphabetic) && words)
    };
    let names = |part: &str| NAMES.contains(&part.to_ascii_lowercase().as_str());
    word.chars().count() <= 4
        || word.starts_with("http://")
        || word.starts_with("https://")
        || (!word.contains(['=', '+', ':'])
            && parts(word).all(ordinary)
            // `my-secret` is a stand-in for one.
            && !(parts(word).count() > 1 && parts(word).last().is_some_and(names)))
}

fn is_base64(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '-' | '_' | '=')
}

/// Whether some Base64 of at least `min` characters in `text` holds `user:password`.
fn holds_pair(text: &str, min: usize) -> bool {
    let runs = text.split(|c| !is_base64(c));
    let words = text.split(|c: char| !c.is_ascii_alphanumeric());
    runs.chain(words)
        .any(|run| run.len() >= min && is_pair(run))
}

/// Whether `run`, in either alphabet, padded or not, is Base64 of `user:password`.
fn is_pair(run: &str) -> bool {
    if PAIR_WORDS.contains(&run) {
        return false;
    }
    let run = run
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_");
    // One character alone at the end says nothing: the value was cut there.
    let whole = run.len() - usize::from(run.len() % 4 == 1);
    run.get(..whole)
        .and_then(url_decode)
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .is_some_and(|pair| pair.contains(':') && !pair.contains(char::is_control))
}

/// Tokens with a well-known start, wherever a word begins.
fn prefixed(text: &str, spans: &mut Spans) {
    for prefix in PREFIXES.iter().chain(&["sk-"]) {
        for (at, _) in text.match_indices(prefix) {
            let (Some(before), Some(token)) = (text.get(..at), text.get(at..)) else {
                continue;
            };
            let end = token.find(|c| !is_key_char(c) && c != '.');
            let token = bare(token.get(..end.unwrap_or(token.len())).unwrap_or_default());
            let body = token.get(prefix.len()..).unwrap_or_default();
            let known = *prefix == "sk-" || body.contains(|c: char| c.is_ascii_digit());
            if !before.ends_with(is_word) && body.len() >= 16 && known {
                spans.push(at..at + token.len());
            }
        }
    }
}

/// Tokens that show what they are: a Basic value away from its scheme, a JSON web token and an
/// AWS key.
fn tokens(text: &str, spans: &mut Spans) {
    let in_token = |c: char| is_base64(c) || c == '.';
    let mut from = 0;
    while let Some(rest) = text.get(from..)
        && let Some(start) = rest.find(in_token)
    {
        let run = rest.get(start..).unwrap_or_default();
        let run = run
            .get(..run.find(|c| !in_token(c)).unwrap_or(run.len()))
            .unwrap_or_default();
        // The run, or its value in `<name>=<value>`.
        let value = run.split_once('=').map_or(run, |(_, value)| value);
        for token in [run, value] {
            if is_token(bare(token)) {
                let at = from + start + run.len() - token.len();
                spans.push(at..at + bare(token).len());
            }
        }
        from += start + run.len();
    }
}

/// Without the end of a sentence.
fn bare(run: &str) -> &str {
    run.trim_end_matches(['.', '-'])
}

fn is_token(token: &str) -> bool {
    let aws = ["AKIA", "ASIA"]
        .iter()
        .filter_map(|prefix| token.strip_prefix(prefix))
        .any(|body| {
            let upper = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit();
            body.len() == 16 && body.bytes().all(upper)
        });
    let jwt = token.starts_with("eyJ") && token.matches('.').count() == 2;
    aws || jwt || (token.len() >= 8 && is_pair(token))
}

/// The length of a credential's name at the start of `text` (in lower case), as a whole word.
fn name_len(text: &str) -> Option<usize> {
    let key = KEYS.iter().find_map(|first| {
        let rest = text.strip_prefix(first)?;
        let rest = rest.strip_prefix([' ', '_', '-']).unwrap_or(rest);
        rest.strip_prefix("key")
    });
    let name = || NAMES.iter().find_map(|name| text.strip_prefix(name));
    let rest = key.or_else(name)?;
    // `__token__`
    let ends = !rest.trim_start_matches('_').starts_with(is_key_char);
    ends.then_some(text.len() - rest.len())
}

/// `<name>: value`, `<name>=value` and "the <name> is value". What a name "is" may be a word, so
/// there only a mix of letters and digits is masked.
fn assignments(text: &str, spans: &mut Spans) {
    let lower = text.to_ascii_lowercase();
    for (at, _) in lower.char_indices() {
        let Some(len) = lower.get(at..).and_then(name_len) else {
            continue;
        };
        let end = at + len;
        let Some(value) = text.get(end..).and_then(assigned) else {
            continue;
        };
        let span = end + value.start..end + value.end;
        // The working directory.
        let path = text
            .get(span.clone())
            .is_some_and(|value| value.starts_with(['/', '~']));
        if !(path && lower.get(..end).is_some_and(|name| name.ends_with("pwd"))) {
            spans.push(span);
        }
    }
}

/// Where the value lies that `rest`, the text behind a name, gives to it.
fn assigned(rest: &str) -> Option<Range<usize>> {
    let link = link(rest)?;
    let mut value = link.behind.trim_start_matches(is_space);
    // `key: # a comment`, or the sign of a YAML block: the value starts on the next line.
    let block = value.trim_start_matches(['|', '>']);
    let block = (block.len() < value.len()).then(|| block.trim_start_matches(['+', '-']));
    if link.sign == Some(':') {
        if value.starts_with("# ") {
            value = value.find(['\n', '\r']).and_then(|end| value.get(end..))?;
        } else if let Some(next) = block.filter(|next| next.starts_with(['\n', '\r'])) {
            value = next;
        }
        value = value.trim_start_matches(is_space);
    }
    let gap = link.behind.get(..link.behind.len() - value.len())?;
    if block.is_none() && is_next_assignment(gap, value) {
        return None;
    }
    let value = list_item(value);
    let bare = value.trim_start_matches(['"', '\'', '`', '\\', '“', '‘']);
    let start = rest.len() - bare.len();
    // A quoted value ends at the quote that began it.
    let quotes = value.get(..value.len() - bare.len())?;
    let quoted = quotes
        .chars()
        .next_back()
        .and_then(|quote| bare.find(closing_quote(quote)))
        .and_then(|end| bare.get(..end));
    let plain = link.sign.is_some();
    let word = match quoted {
        Some(text) => text.trim_end_matches('\\'),
        None if plain => word_of(bare).trim_end_matches(['"', '\'', '`']),
        None => word_of(bare).trim_end_matches(closes),
    };
    // A bracket, a dash or a comment is no value.
    let mark = word.len() <= 2 && !word.contains(char::is_alphanumeric);
    let explains = link.marked && quotes.is_empty() && is_prose(bare);
    let masks = !word.is_empty()
        && !mark
        && !bare.starts_with(MASK)
        && ((plain && !explains) || mixes(word));
    masks.then_some(start..start + word.len())
}

/// "`Secret`: a token" explains a name. A first word this short is no credential, and prose goes
/// on behind it, where a note would stand in brackets.
fn is_prose(text: &str) -> bool {
    let word = word_of(text);
    word.chars().count() <= 3
        && text
            .get(word.len()..)
            .and_then(|more| more.strip_prefix(' '))
            .is_some_and(|more| more.starts_with(char::is_alphanumeric))
}

/// Letters and digits in one value, unlike "128-bit" or "sha256".
fn mixes(word: &str) -> bool {
    let digit = |c: char| c.is_ascii_digit();
    let measure = parts(word)
        .next()
        .is_some_and(|first| first.chars().all(digit))
        && parts(word)
            .skip(1)
            .all(|part| part.chars().all(char::is_alphabetic));
    word.chars().count() >= 6
        && word.contains(digit)
        && word.contains(char::is_alphabetic)
        && !measure
        && !FORMATS.contains(&word.to_ascii_lowercase().as_str())
}

/// PEM private keys, also one that is cut off.
fn private_keys(text: &str) -> String {
    const BEGIN: &str = "-----BEGIN ";
    const END: &str = "-----END ";
    const DASHES: &str = "-----";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, body)) = rest.split_once(BEGIN) {
        out.push_str(before);
        let kind = body.split(DASHES).next().unwrap_or_default();
        if kind.len() > 64 || !kind.contains("PRIVATE KEY") {
            out.push_str(BEGIN);
            rest = body;
            continue;
        }
        out.push_str(MASK);
        rest = body
            .split_once(END)
            .and_then(|(_, end)| end.split_once(DASHES))
            .map_or("", |(_, after)| after);
    }
    out.push_str(rest);
    out
}
