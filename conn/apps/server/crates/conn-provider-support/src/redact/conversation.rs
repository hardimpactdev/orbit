//! [`conversation`]: credentials in what people say or write to each other.
//!
//! It masks all that [`super::redact`] does, and more forms that a credential is quoted in. It
//! differs in one point: "basic" and "bearer" are words too. What follows them is still masked
//! unless it is plainly a word, and a Basic value is known by what it holds: Base64 of
//! `user:password`. So "the basic idea" stays, and no credential passes for looking harmless.

use conn_support::base64::url_decode;

use super::{is_key_char, is_space, redact_with};

const MASK: &str = "[REDACTED]";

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
/// Names of a credential, matched at the end of a key.
const NAMES: &[&str] = &[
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
    let text = redact_with(&private_keys(text), |before, scheme, value| {
        let value: String = value.iter().collect();
        let end = value.trim_end_matches(closes).len();
        let core = value.get(..end).unwrap_or_default();
        let named = before.trim_end_matches(|c| is_space(c) || opens(c) || matches!(c, ':' | '='));
        let assigned = before
            .get(named.len()..)
            .is_some_and(|between| between.contains([':', '=']));
        let word = core.trim_start_matches(opens);
        let harmless = if assigned && named.to_ascii_lowercase().ends_with("authorization") {
            false
        } else if scheme == "bearer" {
            parts(word).all(|part| BEARER_WORDS.contains(&part.to_ascii_lowercase().as_str()))
        } else {
            follows_basic(word)
        };
        if harmless { 0 } else { core.chars().count() }
    });
    assignments(&tokens(&text))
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
        || (!word.contains(['=', '+'])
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

/// Tokens that show what they are wherever they stand: a Basic value away from its scheme, a
/// JSON web token, and those with a well-known start.
fn tokens(text: &str) -> String {
    let in_token = |c: char| is_base64(c) || c == '.';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(in_token) {
        let (before, from) = rest.split_at(start);
        let (run, after) = from.split_at(from.find(|c| !in_token(c)).unwrap_or(from.len()));
        out.push_str(before);
        // `<name>=<value>`, or the value alone.
        let (name, value) = match run.split_once('=') {
            Some((name, value)) if is_token(bare(value)) => (Some(name), value),
            _ => (None, run),
        };
        if let Some(name) = name {
            out.push_str(name);
            out.push('=');
        }
        let token = bare(value);
        if is_token(token) {
            out.push_str(MASK);
            out.push_str(value.get(token.len()..).unwrap_or_default());
        } else {
            out.push_str(value);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Without the end of a sentence.
fn bare(run: &str) -> &str {
    run.trim_end_matches(['.', '-'])
}

fn is_token(token: &str) -> bool {
    let digits = |body: &str| body.contains(|c: char| c.is_ascii_digit());
    let known = PREFIXES
        .iter()
        .filter_map(|prefix| token.strip_prefix(prefix))
        .any(|body| body.len() >= 16 && digits(body));
    let aws = ["AKIA", "ASIA"]
        .iter()
        .filter_map(|prefix| token.strip_prefix(prefix))
        .any(|body| {
            let upper = |b: u8| b.is_ascii_uppercase() || b.is_ascii_digit();
            body.len() == 16 && body.bytes().all(upper)
        });
    let jwt = token.starts_with("eyJ") && token.matches('.').count() == 2;
    known || aws || jwt || (token.len() >= 8 && is_pair(token))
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
fn assignments(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let (mut copied, mut at) = (0, 0);
    while let Some(here) = lower.get(at..).filter(|here| !here.is_empty()) {
        let step = here.chars().next().map_or(1, char::len_utf8);
        let Some(len) = name_len(here) else {
            at += step;
            continue;
        };
        at += len;
        let Some((start, end)) = text.get(at..).and_then(assigned) else {
            continue;
        };
        let pwd = lower.get(..at).is_some_and(|name| name.ends_with("pwd"));
        let value = text.get(at + start..at + end).unwrap_or_default();
        // The working directory.
        if pwd && value.starts_with(['/', '~']) {
            continue;
        }
        out.push_str(text.get(copied..at + start).unwrap_or_default());
        out.push_str(MASK);
        at += end;
        copied = at;
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    out
}

/// Where the value lies that `rest`, the text behind a name, gives to it.
fn assigned(rest: &str) -> Option<(usize, usize)> {
    let name_end = rest.trim_start_matches(opens);
    let quoted_name = name_end.len() < rest.len();
    let link = name_end.trim_start_matches(is_space);
    let (value, plain) = match link.strip_prefix([':', '=']) {
        Some(value) => (value, true),
        None => {
            let word = link.split(|c: char| !c.is_alphanumeric()).next()?;
            if !["is", "was", "equals"].contains(&word.to_ascii_lowercase().as_str()) {
                return None;
            }
            let value = link.get(word.len()..)?;
            match value.strip_prefix([':', '=']) {
                Some(value) => (value, true),
                None => (value, false),
            }
        }
    };
    // "`Secret`: a token" explains a name. A value would be quoted as well.
    let spaced = value.trim_start_matches(is_space);
    let value = spaced.trim_start_matches(|c| is_space(c) || opens(c));
    let plain = plain && (!quoted_name || value.len() < spaced.len());
    let start = rest.len() - value.len();
    let word = value
        .split(|c| is_space(c) || matches!(c, ',' | ';'))
        .next()?;
    let word = word.trim_end_matches(closes);
    let masks = !word.is_empty() && !word.starts_with("REDACTED") && (plain || mixes(word));
    masks.then_some((start, start + word.len()))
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
