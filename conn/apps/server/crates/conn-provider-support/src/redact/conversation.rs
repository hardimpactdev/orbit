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

/// Whether `text` starts with `<key>:` or `<key>=` and is no value: a colon ends the key's
/// word or that of a credential's name, and `=` stands apart or before a value, unlike the
/// padding of Base64.
fn starts_assignment(text: &str) -> bool {
    let key = list_item(text).trim_start_matches(opens);
    let Some(rest) = key
        .find(|c| !is_key_char(c) && c != '.')
        .filter(|end| *end > 0)
        .and_then(|end| key.get(end..))
    else {
        return false;
    };
    let unquoted = rest.trim_start_matches(['"', '\'', '`', '*']);
    let link = unquoted.trim_start_matches([' ', '\t']);
    if let Some(value) = link.strip_prefix(':') {
        let name = key.get(..key.len() - rest.len()).unwrap_or_default();
        return value.is_empty()
            || value.starts_with(|c| is_space(c) || c == '=')
            || names_credential(name);
    }
    link.strip_prefix('=').is_some_and(|value| {
        !value.is_empty()
            && !value.starts_with('=')
            && (link.len() < unquoted.len() || !value.starts_with(is_space))
    })
}

/// Whether a key ends in the name of a credential.
fn names_credential(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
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
            let mut inner = value;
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
    (!rest.starts_with(is_key_char)).then_some(text.len() - rest.len())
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
    let name_end = rest.trim_start_matches(opens);
    let link = name_end.trim_start_matches(is_space);
    let (behind, plain) = match link.strip_prefix([':', '=']) {
        // Also `:=`, `==` and `=>`.
        Some(behind) => (behind.strip_prefix(['=', '>']).unwrap_or(behind), true),
        None => {
            let word = link.split(|c: char| !c.is_alphanumeric()).next()?;
            if !["is", "was", "equals"].contains(&word.to_ascii_lowercase().as_str()) {
                return None;
            }
            let behind = link.get(word.len()..)?;
            let value = behind.strip_prefix([':', '=']);
            (value.unwrap_or(behind), value.is_some())
        }
    };
    let mut value = behind.trim_start_matches(is_space);
    let gap = behind.get(..behind.len() - value.len())?;
    if is_next_assignment(gap, value) {
        return None;
    }
    value = list_item(value);
    // A YAML block: the value starts on the next line.
    if value.starts_with(['|', '>'])
        && word_of(value)
            .trim_start_matches(['|', '>', '+', '-'])
            .is_empty()
    {
        value = value
            .trim_start_matches(['|', '>', '+', '-'])
            .trim_start_matches(is_space);
    }
    let bare = value.trim_start_matches(['"', '\'', '`', '\\', '“', '‘']);
    let quoted = bare.len() < value.len();
    let start = rest.len() - bare.len();
    // A quoted value ends at the quote that began it.
    let quote = value
        .get(..value.len() - bare.len())
        .and_then(|quotes| quotes.chars().next_back());
    let closing = quote
        .map(|quote| match quote {
            '“' => '”',
            '‘' => '’',
            same => same,
        })
        .and_then(|quote| bare.find(quote))
        .and_then(|end| bare.get(..end));
    let word = match closing {
        Some(text) => text.trim_end_matches('\\'),
        None if plain => word_of(bare).trim_end_matches(['"', '\'', '`']),
        None => word_of(bare).trim_end_matches(closes),
    };
    // "`Secret`: a token" explains a name, in more than a word.
    let explains = rest.starts_with(['`', '*'])
        && link.starts_with(':')
        && gap.starts_with(' ')
        && bare
            .lines()
            .next()
            .and_then(|line| line.split_once(is_space))
            .is_some_and(|(_, more)| more.contains(char::is_alphanumeric));
    // A bracket, a dash or a comment is no value.
    let mark = word.len() <= 2 && !word.contains(char::is_alphanumeric);
    let masks = !word.is_empty()
        && !mark
        && !bare.starts_with(MASK)
        && ((plain && (!explains || quoted)) || mixes(word));
    masks.then_some(start..start + word.len())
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
