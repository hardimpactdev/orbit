//! CommandActivityInputSanitizer::sanitize() for the read path of `activity:show` (ActivityData::properties()).
//!
//! The text patterns are PHP's, verbatim, compiled with PCRE2 (the engine PHP uses) in byte mode without UTF, as PHP
//! compiles them without `/u`. Any PCRE2 error answers PHP's failure text instead of the value. PHP array semantics
//! that change the JSON shape are mirrored: object keys that are canonical decimal integers become integer keys (not
//! names, so never treated as secret names, and dropped at the top level), and an array whose keys are 0..n-1 in order,
//! including an empty object, is a JSON list.
//!
//! Known difference: PHP raises `pcre.backtrack_limit` to 10 × the input length; PCRE2 here uses its default match
//! limit, so a pathological input may answer the failure text in Rust where PHP still redacts.

use pcre2::bytes::{Regex, RegexBuilder};
use serde_json::{Map, Value};
use std::sync::LazyLock;

pub const REDACTED: &str = "[REDACTED]";
const REDACTION_FAILURE: &str = "Output withheld: redaction failed.";
const INVALID_ENVIRONMENT_NAME: &str = "[INVALID_ENVIRONMENT_NAME]";
const INVALID_PROPERTY_NAME: &str = "[INVALID_PROPERTY_NAME]";

const SECRET_WORDS: &[&str] = &[
    "key",
    "keys",
    "token",
    "tokens",
    "secret",
    "secrets",
    "password",
    "passwords",
    "passwd",
    "passphrase",
    "credential",
    "credentials",
    "bearer",
    "pem",
    "apikey",
    "appkey",
    "authtoken",
    "accesstoken",
    "privatekey",
    "authorization",
    "cookie",
    "cookies",
    "session",
    "sessionid",
    "phpsessid",
];
const NON_SECRET_KEYS: &[&str] = &[
    "public_key",
    "wireguard_public_key",
    "ssh_public_key",
    "public_pem",
    "host_key_fingerprint",
    "runtime_key",
    "env_key",
    "idempotency_key",
    "token_expires_at",
];
const NUMERIC_METRIC_SUFFIXES: &[&str] = &["tokens", "count"];

const SECRET_KEY_PREFIX: &str = "(?:[A-Za-z][A-Za-z0-9]*+[_-])";
const SECRET_KEY_SUFFIX: &str = "(?:[_-](?:HASH|BASE))?";
const SECRET_TEXT_WORDS: &str = "(?:TOKENS?|SECRETS?|PASSWORDS?|PASSWD|PASSPHRASE|CREDENTIALS?|BEARER|APIKEY|APPKEY|AUTHTOKEN|ACCESSTOKEN|PRIVATEKEY)";

fn secret_key_identifier() -> String {
    let non_terminal =
        format!("(?![A-Za-z0-9]++[_-](?:HASH|BASE)(?![A-Za-z0-9_-])){SECRET_KEY_PREFIX}");
    format!(
        "(?:(?:{non_terminal})++(?:{SECRET_TEXT_WORDS}|KEYS?)|{SECRET_TEXT_WORDS}){SECRET_KEY_SUFFIX}"
    )
}

fn skip_key_prefix() -> String {
    format!("|\\b{SECRET_KEY_PREFIX}++(*SKIP)(*F)")
}

fn re(pattern: &str, caseless: bool) -> Option<Regex> {
    RegexBuilder::new().caseless(caseless).build(pattern).ok()
}

/// (pattern, replacement with `$1`) in PHP's order. None marks a pattern PCRE2 refused to compile.
static TEXT_RULES: LazyLock<Vec<(Option<Regex>, String)>> = LazyLock::new(|| {
    let keys = secret_key_identifier();
    let skip = skip_key_prefix();
    vec![
        (
            re(
                r"-----BEGIN [A-Z0-9 ]++-----[\s\S]*?(?:-----END [A-Z0-9 ]++-----|\z)",
                false,
            ),
            REDACTED.to_owned(),
        ),
        (
            re(
                r"\b([a-z][a-z0-9+.-]*+:\/\/)[^\/@\s]++@|\b[a-z][a-z0-9+.-]*+(*SKIP)(*F)",
                true,
            ),
            format!("$1{REDACTED}@"),
        ),
        (
            re(
                r#"\b((?:Proxy-)?Authorization)\s*+:\s*+(?!\[REDACTED\])[^\s'"]++(?:\s++[^\s'"]++)?+"#,
                true,
            ),
            format!("$1: {REDACTED}"),
        ),
        (
            re(
                r#"(*NO_START_OPT)\bBearer\s++(?:"[^"]*+"|'[^']*+'|[A-Za-z0-9][A-Za-z0-9._\-+\/=]{7,}+)"#,
                true,
            ),
            format!("Bearer {REDACTED}"),
        ),
        (
            re(
                r"(?<![A-Za-z0-9])(?:gh[pousr]_[A-Za-z0-9_]{16,}|github_pat_[A-Za-z0-9_]{20,})(?![A-Za-z0-9])",
                false,
            ),
            REDACTED.to_owned(),
        ),
        (
            re(
                &format!(r#"\b({keys})\s*+=\s*+(?:"[^"]*+"|'[^']*+'|[^\s&#]++){skip}"#),
                true,
            ),
            format!("$1={REDACTED}"),
        ),
        (
            re(
                &format!(
                    r#"("(?:{keys})"\s*+:\s*+)(?:"(?:\\.|[^"\\])*+"|'(?:\\.|[^'\\])*+'|[^,}}\s]++)"#
                ),
                true,
            ),
            format!("$1\"{REDACTED}\""),
        ),
        (
            re(
                &format!(r#"\b({keys})\s*+:\s*+(?:"[^"]*+"|'[^']*+'|\S++){skip}"#),
                true,
            ),
            format!("$1: {REDACTED}"),
        ),
    ]
});

static INVALID_NAME: LazyLock<Option<Regex>> = LazyLock::new(|| {
    RegexBuilder::new()
        .utf(true)
        .ucp(true)
        .build(r"[\p{C}\p{Zl}\p{Zp}]")
        .ok()
});

/// preg_replace with a `$1`-only template.
fn replace(regex: &Regex, subject: &[u8], template: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(subject.len());
    let mut last = 0;
    for caps in regex.captures_iter(subject) {
        let caps = caps.ok()?;
        let whole = caps.get(0)?;
        out.extend_from_slice(&subject[last..whole.start()]);
        let group = caps.get(1).map_or(&b""[..], |m| m.as_bytes());
        out.extend_from_slice(
            template
                .replace("$1", &String::from_utf8_lossy(group))
                .as_bytes(),
        );
        last = whole.end();
    }
    out.extend_from_slice(&subject[last..]);
    Some(out)
}

pub fn redact_text(value: &str) -> String {
    let mut text = value.as_bytes().to_vec();
    for (regex, template) in TEXT_RULES.iter() {
        let Some(regex) = regex else {
            return REDACTION_FAILURE.to_owned();
        };
        match replace(regex, &text, template) {
            Some(next) => text = next,
            None => return REDACTION_FAILURE.to_owned(),
        }
    }
    String::from_utf8(text).unwrap_or_else(|_| REDACTION_FAILURE.to_owned())
}

/// normalizeKey(): split camelCase and acronyms, non-alphanumerics to `_`, lower case, trim `_`.
fn normalize_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let mut separated = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
            if prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next_lower)
            {
                separated.push('_');
            }
        }
        separated.push(c);
    }
    let mut out = String::new();
    let mut in_run = false;
    for c in separated.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            in_run = false;
        } else if !in_run {
            out.push('_');
            in_run = true;
        }
    }
    out.to_lowercase().trim_matches('_').to_owned()
}

fn has_secret_word(name: &str) -> bool {
    normalize_key(name)
        .split('_')
        .any(|s| SECRET_WORDS.contains(&s))
}

fn is_sensitive_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    if normalized == "content_text" || normalized == "content_base64" {
        return true;
    }
    if NON_SECRET_KEYS.contains(&normalized.as_str()) {
        return false;
    }
    has_secret_word(key)
}

fn is_numeric_metric(key: &str, value: &Value) -> bool {
    match value {
        Value::Bool(_) | Value::Null => true,
        Value::Number(_) => normalize_key(key)
            .rsplit('_')
            .next()
            .is_some_and(|s| NUMERIC_METRIC_SUFFIXES.contains(&s)),
        _ => false,
    }
}

/// Str::snake($key) === 'environment'.
fn snake_is_environment(key: &str) -> bool {
    if key.chars().all(|c| c.is_lowercase()) {
        return key == "environment";
    }
    // ucwords, drop whitespace, `_` before each uppercase letter after any character, lower case.
    let mut words = String::new();
    let mut start = true;
    for c in key.chars() {
        if c.is_whitespace() {
            start = true;
            continue;
        }
        words.extend(if start {
            c.to_uppercase().collect::<Vec<_>>()
        } else {
            vec![c]
        });
        start = false;
    }
    let mut snake = String::new();
    for (i, c) in words.chars().enumerate() {
        if i > 0 && c.is_uppercase() {
            snake.push('_');
        }
        snake.extend(c.to_lowercase());
    }
    snake == "environment"
}

fn is_valid_property_name(name: &str) -> bool {
    match INVALID_NAME.as_ref() {
        Some(regex) => !regex.is_match(name.as_bytes()).unwrap_or(true),
        None => false,
    }
}

/// A PHP array key from a JSON object key: canonical decimal integers become integers.
#[derive(Clone)]
enum Key {
    Int(i64),
    Str(String),
}

/// PHP's integer array key for a name: "0", or an optional "-" then a non-zero digit and digits, within range.
pub fn canonical_int(name: &str) -> Option<i64> {
    match php_key(name) {
        Key::Int(i) => Some(i),
        Key::Str(_) => None,
    }
}

fn php_key(name: &str) -> Key {
    // PHP's rule: "0", or an optional "-" then a non-zero digit and digits, within the integer range ("-0" stays a string).
    let digits = name.strip_prefix('-').unwrap_or(name);
    let canonical = name == "0"
        || (digits
            .bytes()
            .next()
            .is_some_and(|b| (b'1'..=b'9').contains(&b))
            && digits.bytes().all(|b| b.is_ascii_digit()));
    match name.parse::<i64>() {
        Ok(i) if canonical => Key::Int(i),
        _ => Key::Str(name.to_owned()),
    }
}

/// json_encode of a PHP array: a list when its keys are exactly 0..n-1 in order (an empty array included).
fn php_array(entries: Vec<(Key, Value)>) -> Value {
    if entries
        .iter()
        .enumerate()
        .all(|(i, (k, _))| matches!(k, Key::Int(n) if usize::try_from(*n).ok() == Some(i)))
    {
        return Value::Array(entries.into_iter().map(|(_, v)| v).collect());
    }
    let mut map = Map::new();
    for (k, v) in entries {
        map.insert(
            match k {
                Key::Int(i) => i.to_string(),
                Key::Str(s) => s,
            },
            v,
        );
    }
    Value::Object(map)
}

fn entries(value: Value) -> Option<Vec<(Key, Value)>> {
    match value {
        Value::Object(map) => Some(map.into_iter().map(|(k, v)| (php_key(&k), v)).collect()),
        Value::Array(list) => Some(
            list.into_iter()
                .enumerate()
                .map(|(i, v)| (Key::Int(i64::try_from(i).unwrap_or(i64::MAX)), v))
                .collect(),
        ),
        _ => None,
    }
}

fn sanitize_at(value: Value, key: Option<&str>, path: &str) -> Value {
    let public_child_key = path == "child_phases.*.key"
        && value.as_str().is_some_and(|s| {
            let b = s.as_bytes();
            !b.is_empty()
                && b[0].is_ascii_alphanumeric()
                && b.iter()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b':' | b'-'))
        });
    if !public_child_key
        && key.is_some_and(|k| is_sensitive_key(k) && !is_numeric_metric(k, &value))
    {
        return Value::String(REDACTED.to_owned());
    }
    let Some(items) = entries(value.clone()) else {
        return match value {
            Value::String(s) => Value::String(redact_text(&s)),
            other => other,
        };
    };
    if key.is_some_and(snake_is_environment) {
        let mut out: Vec<(Key, Value)> = Vec::new();
        for (name, _) in items {
            let safe = match &name {
                Key::Str(s)
                    if s.bytes()
                        .next()
                        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
                {
                    s.clone()
                }
                _ => INVALID_ENVIRONMENT_NAME.to_owned(),
            };
            out.retain(|(k, _)| !matches!(k, Key::Str(s) if *s == safe));
            out.push((Key::Str(safe), Value::String(REDACTED.to_owned())));
        }
        return php_array(out);
    }
    properties_at(items, path)
}

fn properties_at(items: Vec<(Key, Value)>, path: &str) -> Value {
    let mut out: Vec<(Key, Value)> = Vec::new();
    for (name, value) in items {
        if let Key::Str(s) = &name
            && !is_valid_property_name(s)
        {
            out.retain(|(k, _)| !matches!(k, Key::Str(x) if x == INVALID_PROPERTY_NAME));
            out.push((
                Key::Str(INVALID_PROPERTY_NAME.to_owned()),
                Value::String(REDACTED.to_owned()),
            ));
            continue;
        }
        let (segment, key) = match &name {
            Key::Str(s) => (s.clone(), Some(s.as_str())),
            Key::Int(_) => ("*".to_owned(), None),
        };
        let nested = if path.is_empty() {
            segment
        } else {
            format!("{path}.{segment}")
        };
        let sanitized = sanitize_at(value, key, &nested);
        out.push((name, sanitized));
    }
    php_array(out)
}

/// A decoded JSON value as PHP's json_decode(assoc) then json_encode leaves it: objects whose keys are 0..n-1 in order,
/// and empty objects, become lists, recursively.
pub fn php_value(value: Value) -> Value {
    match value {
        Value::Object(_) | Value::Array(_) => match entries(value) {
            Some(items) => php_array(items.into_iter().map(|(k, v)| (k, php_value(v))).collect()),
            None => Value::Array(vec![]),
        },
        scalar => scalar,
    }
}

/// array_filter() over a decoded JSON object or list, keeping PHP's keys, then encoded as PHP does.
pub fn php_filter(value: Value, keep: impl Fn(&Value) -> bool) -> Value {
    match entries(value) {
        Some(items) => php_array(
            items
                .into_iter()
                .filter(|(_, v)| keep(v))
                .map(|(k, v)| (k, php_value(v)))
                .collect(),
        ),
        None => Value::Array(vec![]),
    }
}

/// CommandActivityInputSanitizer::sanitizeProperties() for a JSON object (string keys only).
pub fn sanitize_properties(map: Map<String, Value>) -> Value {
    properties_at(map.into_iter().map(|(k, v)| (php_key(&k), v)).collect(), "")
}

/// ActivityData::properties(): top-level integer keys dropped, then sanitize() with no key.
pub fn activity_properties(stored: &str) -> Value {
    let Ok(decoded) = serde_json::from_str::<Value>(stored) else {
        return Value::Array(vec![]);
    };
    let Some(items) = entries(decoded) else {
        return Value::Array(vec![]);
    };
    let strings: Vec<(Key, Value)> = items
        .into_iter()
        .filter(|(k, _)| matches!(k, Key::Str(_)))
        .collect();
    match properties_at(strings, "") {
        Value::Object(map) => Value::Object(map),
        Value::Array(list) if list.is_empty() => Value::Array(list),
        _ => Value::Array(vec![]),
    }
}

#[cfg(test)]
mod tests {
    use super::{activity_properties, normalize_key, redact_text};

    #[test]
    fn normalizes_keys_like_php() {
        assert_eq!(normalize_key("apiKey"), "api_key");
        assert_eq!(normalize_key("HTTPToken"), "http_token");
        assert_eq!(normalize_key("--Session ID--"), "session_id");
    }

    #[test]
    fn redacts_names_values_and_keeps_public_ones() {
        let out = activity_properties(
            r#"{"event":"x","api_token":"abc","public_key":"ssh-ed25519 AAA","token_count":3,"enabled_token":true,
                "nested":{"password":"p","url":"https://user:pw@host/x"},"note":"Bearer abcdefgh12345","environment":{"A":"1","9x":"2"}}"#,
        );
        assert_eq!(out["api_token"], "[REDACTED]");
        assert_eq!(out["public_key"], "ssh-ed25519 AAA");
        assert_eq!(out["token_count"], 3);
        assert_eq!(out["enabled_token"], true);
        assert_eq!(out["nested"]["password"], "[REDACTED]");
        assert_eq!(out["nested"]["url"], "https://[REDACTED]@host/x");
        assert_eq!(out["note"], "Bearer [REDACTED]");
        assert_eq!(out["environment"]["A"], "[REDACTED]");
        assert_eq!(
            out["environment"]["[INVALID_ENVIRONMENT_NAME]"],
            "[REDACTED]"
        );
    }

    #[test]
    fn redacts_key_value_text() {
        assert_eq!(
            redact_text("DB_PASSWORD=hunter2 next"),
            "DB_PASSWORD=[REDACTED] next"
        );
    }
}
