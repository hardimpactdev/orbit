//! Secret redaction for logs, step output and Activity: a port of the old Orbit agent's
//! `crates/contract/src/redact.rs` (itself a port of the PHP Hub's `CommandActivityInputSanitizer::redactText`).
//!
//! PHP runs these patterns without `/u`, so `\b`, `\s`, `\S`, and `/i` use ASCII byte semantics. The
//! patterns below use `(?-u)` on bytes for the same result. `tests/redaction_cases.json` holds the
//! shared golden corpus, including multiline and repeated pathological inputs. PHP needs possessive
//! repeats and `(*SKIP)` guards, which Rust's regex engine does not support; the corpus is the contract.
use regex::bytes::Regex;
use std::sync::OnceLock;

/// What stands in for a redacted value.
pub const REDACTED: &str = "[REDACTED]";
/// What stands in for an environment variable name that is not a valid name.
pub const INVALID_ENVIRONMENT_NAME: &str = "[INVALID_ENVIRONMENT_NAME]";
/// What stands in for a property name that is not a valid name.
pub const INVALID_PROPERTY_NAME: &str = "[INVALID_PROPERTY_NAME]";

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
    "jitconfig",
];

/// A node's credential in an enrollment answer. A `seed` alone is no secret word: databases and default Instances have
/// seeds too.
const SEED_KEYS: &[&str] = &["nats_seed", "node_seed"];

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

/// Splits camelCase and acronyms, collapses non-alphanumerics to `_`, lowercases and trims `_`.
pub fn normalize_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let mut separated = String::with_capacity(key.len() + 4);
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
    let mut out = String::with_capacity(separated.len());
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

/// Whether any normalized word in `name` is a secret word.
pub fn has_secret_word(name: &str) -> bool {
    normalize_key(name)
        .split('_')
        .any(|s| SECRET_WORDS.contains(&s))
}

/// Whether `key` names a sensitive value that must be redacted unless it is a numeric metric.
pub fn is_sensitive_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    if normalized == "content_text"
        || normalized == "content_base64"
        || SEED_KEYS.contains(&normalized.as_str())
    {
        return true;
    }
    if NON_SECRET_KEYS.contains(&normalized.as_str()) {
        return false;
    }
    normalized.split('_').any(|s| SECRET_WORDS.contains(&s))
}

/// Whether `key` ends with a numeric metric suffix (`_tokens`, `_count`).
pub fn is_numeric_metric_key(key: &str) -> bool {
    normalize_key(key)
        .rsplit('_')
        .next()
        .is_some_and(|s| NUMERIC_METRIC_SUFFIXES.contains(&s))
}

/// Whether `key` is `environment` in `snake_case` (matching Orbit's `Str::snake($key) === 'environment'`).
pub fn is_environment_key(key: &str) -> bool {
    if key.chars().all(char::is_lowercase) {
        return key == "environment";
    }
    let mut words = String::with_capacity(key.len());
    let mut start = true;
    for c in key.chars() {
        if c.is_whitespace() {
            start = true;
            continue;
        }
        if start {
            words.extend(c.to_uppercase());
        } else {
            words.push(c);
        }
        start = false;
    }
    let mut snake = String::with_capacity(words.len() + 4);
    for (i, c) in words.chars().enumerate() {
        if i > 0 && c.is_uppercase() {
            snake.push('_');
        }
        snake.extend(c.to_lowercase());
    }
    snake == "environment"
}

/// Whether `name` is a valid shell environment variable identifier (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn is_valid_environment_name(name: &str) -> bool {
    name.bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether `name` contains no control, line/paragraph separator, or invisible format characters.
pub fn is_valid_property_name(name: &str) -> bool {
    !name.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{2028}'
                    | '\u{2029}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{206F}'
                    | '\u{FEFF}'
            )
    })
}

const PREFIX: &str = r"(?:[A-Za-z][A-Za-z0-9]*[_-])";
const SUFFIX: &str = r"(?:[_-](?:HASH|BASE))?";

struct Patterns {
    pem: Regex,
    pem_text: Regex,
    url: Regex,
    authorization: Regex,
    authorization_value: Regex,
    bearer: Regex,
    basic: Regex,
    arrow: Regex,
    env: Regex,
    json: Regex,
    colon: Regex,
    begin: Regex,
    end: Regex,
    github: Regex,
    continuation: Regex,
    after_continuation: Regex,
    jwt: Regex,
    word: Regex,
    escape: Regex,
    osc_escape: Regex,
    cookie_quoted_key: Regex,
    cookie_header: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let keys = format!(
            "(?:{PREFIX}*(?:TOKENS?|SECRETS?|PASSWORDS?|PASSWD|PASSPHRASE|CREDENTIALS?|BEARER|APIKEY|APPKEY|AUTHTOKEN|ACCESSTOKEN|PRIVATEKEY|JITCONFIG|NATS_?SEED|NODE_?SEED)|{PREFIX}+KEYS?){SUFFIX}"
        );
        let compile = |pattern: &str| Regex::new(pattern).expect("redaction pattern compiles");
        Patterns {
            pem: compile(r"(?-u)-----BEGIN [A-Z0-9 ]+-----[\s\S]*?-----END [A-Z0-9 ]+-----"),
            pem_text: compile(r"(?-u)-----BEGIN [A-Z0-9 ]+-----[\s\S]*?(?:-----END [A-Z0-9 ]+-----|\z)"),
            url: compile(r"(?i-u)\b([a-z][a-z0-9+.-]*://)[^/@\s]+@"),
            // Check PHP's negative lookahead before scanning the potentially long value.
            authorization: compile(r"(?i-u)\b((?:Proxy-)?Authorization)\s*:\s*"),
            authorization_value: compile(r#"(?-u)\A[^\s'"]+(?:\s+[^\s'"]+)?"#),
            bearer: compile(
                r#"(?i-u)\bBearer\s+(?:"[^"]*"|'[^']*'|[A-Za-z0-9][A-Za-z0-9._\-+/=]{7,})"#,
            ),
            basic: compile(r"(?i-u)\b(Basic\s+)([A-Za-z0-9+/_-]{2,})={0,2}"),
            // PHP's `print_r`, `var_dump` and array source: a quoted or bracketed key, `=>`, then the rest of the line
            // or, for `var_dump`, the typed value on the next one.
            arrow: compile(&format!(
                r#"(?i-u)((?:\[\s*["']?|["'])(?:{PREFIX}*AUTHORIZATION|PHP_AUTH_PW|KEYS?|{keys})(?:["']?\s*\]|["'])[ \t]*=>[ \t]*)(?:\r?\n[ \t]*(?:string|int|float)\([^)\r\n]*\)[ \t]*)?(?:\[REDACTED\]|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^\s][^\r\n]*|)"#
            )),
            env: compile(&format!(
                r#"(?i-u)\b({keys})\s*=\s*(?:"[^"]*"|'[^']*'|[^\s&#]+)"#
            )),
            json: compile(&format!(
                r#"(?i-u)("(?:{keys})"\s*:\s*)(?:"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|[^,}}\s]+)"#
            )),
            colon: compile(&format!(
                r#"(?i-u)\b({keys})\s*:\s*(?:"[^"]*"|'[^']*'|\S+)"#
            )),
            begin: compile(r"(?-u)-----BEGIN [A-Z0-9 ]+-----"),
            end: compile(r"(?-u)-----END [A-Z0-9 ]+-----"),
            // A bare GitHub token: `gh[pousr]_`, an installation token with dots and dashes, or a fine-grained `github_pat_`.
            // The leading group stands in for the Hub's `(?<![A-Za-z0-9])`.
            github: compile(r"(?-u)(\A|[^A-Za-z0-9])(?:gh[pousr]_[A-Za-z0-9_.-]{16,}|github_pat_[A-Za-z0-9_]{20,})"),
            // A JSON Web Token: two base64url segments that start `eyJ`, then the signature.
            // A console error box wraps a token over padded lines: each further piece has the box margin on both sides.
            continuation: compile(r"(?-u)\A[ \t]{2,}\r?\n[ \t]{2,}[A-Za-z0-9_.-]+"),
            // What must follow a piece for it to be one (the Hub's lookahead): an optional quote, the margin, the line end.
            after_continuation: compile(r#"(?-u)\A["']?[ \t]{2,}(?:\r?\n|\z)"#),
            jwt: compile(r"(?-u)(\A|[^A-Za-z0-9_-])eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*"),
            word: compile(r"(?-u)[A-Za-z0-9]+"),
            // A terminal escape sequence (CSI): colour and cursor codes carry no evidence and would split a token from its margin.
            escape: compile(r"(?-u)\x1b\[[0-?]*[ -/]*[@-~]"),
            // Operating System Command (OSC) escape sequence, terminated by BEL or ST.
            osc_escape: compile(r"(?-u)\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)"),
            // Quoted HTTP Cookie / Set-Cookie header key in JSON or structured dumps.
            cookie_quoted_key: compile(r#"(?i-u)["'](?:Set-)?Cookie["']\s*:\s*"#),
            // Plain HTTP Cookie / Set-Cookie header lines.
            cookie_header: compile(r"(?i-u)\b((?:Set-)?Cookie)\s*:\s*\S[^\r\n]*"),
        }
    })
}

/// Redacts one text exactly as the Hub's `redactText` does.
pub fn redact_text(text: &str) -> String {
    let p = patterns();
    let pem = p.pem_text.replace_all(text.as_bytes(), REDACTED.as_bytes());
    into_string(redact_after_pem(&pem))
}

/// The longest [`plain_word`].
pub const MAX_WORD: usize = 64;

/// `text` when it is one plain identifier or number that no redaction rule touches: what may be shown or sent on of a code
/// that somebody else chose, such as a provider's error code.
#[must_use]
pub fn plain_word(text: &str) -> Option<String> {
    let text = text.trim();
    let name = text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let number = text.parse::<i32>().is_ok();
    ((name || number) && text.len() <= MAX_WORD && redact_credentials(&redact_text(text)) == text)
        .then(|| text.to_owned())
}

/// [`redact_text`], after dropping terminal escape sequences and every standalone run of exactly 64 hexadecimal digits, as the Hub's `redactText` does with
/// `credentialHex`: for command output, where such a run is more likely a credential than a digest worth keeping.
pub fn redact_credentials(text: &str) -> String {
    let p = patterns();
    // Escape sequences go first, so a colour code never shields a token, and none is kept in stored output.
    let stripped = p.escape.replace_all(text.as_bytes(), b"".as_slice());
    let stripped = p.osc_escape.replace_all(&stripped, b"".as_slice());
    // Redact Cookie / Set-Cookie headers before `redact_text` so env-var matching inside cookie
    // values (such as `token=a`) cannot consume closing JSON quotes or swallow sibling fields.
    let cookies = redact_cookie_quoted(p, &stripped);
    let cookies = p
        .cookie_header
        .replace_all(&cookies, b"${1}: [REDACTED]".as_slice());
    let bytes: &[u8] = &cookies;
    let mut out = Vec::with_capacity(bytes.len());
    let mut copied = 0;
    for word in p.word.find_iter(bytes) {
        if word.len() == 64 && word.as_bytes().iter().all(u8::is_ascii_hexdigit) {
            out.extend_from_slice(&bytes[copied..word.start()]);
            out.extend_from_slice(REDACTED.as_bytes());
            copied = word.end();
        }
    }
    out.extend_from_slice(&bytes[copied..]);
    let text = redact_text(&into_string(out));
    // A tail cut inside a PEM block holds its end without its start: everything through the last `-----END ...-----` goes.
    match text.rfind("-----END ") {
        Some(end) => {
            let tail = &text[end + 9..];
            tail.find("-----")
                .map_or_else(|| tail.to_owned(), |close| tail[close + 5..].to_owned())
        }
        None => text,
    }
}

/// Scans a double- or single-quoted string starting at `start` (where `bytes[start]` is the opening
/// quote), preserving quote state across raw line breaks and stopping after the matching unescaped
/// quote or at EOF.
fn scan_quoted_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b if b == quote => return i + 1,
            b'\\' => {
                i += 1;
                if i < bytes.len() {
                    i += 1;
                    while i < bytes.len() && (bytes[i] & 0xC0) == 0x80 {
                        i += 1;
                    }
                }
            }
            _ => i += 1,
        }
    }
    i
}

/// Scans a `[...]` array value starting at `start` (where `bytes[start] == b'['`), tracking nested
/// brackets and quoted strings so brackets inside cookie values never terminate the array early.
fn scan_cookie_array(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        match bytes[i] {
            b'"' | b'\'' => i = scan_quoted_string(bytes, i),
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    i
}

/// Redacts quoted `"Cookie"` / `"Set-Cookie"` (and single-quoted) header values—scalars or arrays—
/// before [`redact_text`] runs.
fn redact_cookie_quoted(patterns: &Patterns, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(key) = patterns.cookie_quoted_key.find_at(bytes, at) {
        let val_start = key.end();
        if val_start >= bytes.len() || matches!(bytes[val_start], b',' | b'}' | b'\r' | b'\n') {
            at = val_start;
            continue;
        }
        let val_end = match bytes[val_start] {
            b'[' => scan_cookie_array(bytes, val_start),
            b'"' | b'\'' => scan_quoted_string(bytes, val_start),
            _ => {
                let mut i = val_start;
                while i < bytes.len() && !matches!(bytes[i], b',' | b'}' | b'\r' | b'\n') {
                    i += 1;
                }
                i
            }
        };
        out.extend_from_slice(&bytes[copied..val_start]);
        out.extend_from_slice(br#""[REDACTED]""#);
        copied = val_end;
        at = val_end;
    }
    out.extend_from_slice(&bytes[copied..]);
    out
}

/// Maximum characters kept by [`redact_tail`].
const MAX_TAIL_CHARS: usize = 1000;

/// Replaces the union of every occurrence of every value with one marker per covered range.
/// Replacing value by value would leave the rest of an overlapping value, and could match a
/// value inside an inserted marker.
pub fn redact_values(text: &str, values: &[String]) -> String {
    // ends[start] = the furthest end of a value that starts at byte `start`.
    let mut ends = std::collections::BTreeMap::<usize, usize>::default();
    for value in values.iter().filter(|v| !v.is_empty()) {
        let mut from = 0;
        while let Some(found) = text[from..].find(value.as_str()) {
            let start = from + found;
            let end = start + value.len();
            let e = ends.entry(start).or_insert(end);
            *e = (*e).max(end);
            // Step one character, so overlapping occurrences count too.
            from = start + text[start..].chars().next().map_or(1, char::len_utf8);
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut covered_to: Option<usize> = None;
    for (start, end) in ends {
        if covered_to.is_none_or(|c| start > c) {
            out.push_str(&text[cursor..start]);
            out.push_str(REDACTED);
        }
        let c = covered_to.map_or(end, |c| c.max(end));
        covered_to = Some(c);
        cursor = c;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Redacts `text` with [`redact_credentials`] first, then keeps its last `lines` non-empty
/// trimmed lines joined with ` | `, capped at 1,000 characters.
///
/// Redacting before taking the tail ensures a PEM block whose `BEGIN` line fell before the last
/// `lines` lines and any ANSI-colored token are redacted as a whole before any cut.
pub fn redact_tail(text: &str, lines: usize) -> String {
    let redacted = redact_credentials(text);
    let mut last: Vec<&str> = redacted
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .rev()
        .take(lines)
        .collect();
    last.reverse();
    let joined = last.join(" | ");
    match joined.char_indices().nth(MAX_TAIL_CHARS) {
        Some((i, _)) => format!("{}…", &joined[..i]),
        None => joined,
    }
}

/// Redacts `text` with [`redact_credentials`] first, trims whitespace, then keeps at most its
/// last `max_bytes` bytes starting on a UTF-8 character boundary.
pub fn redact_tail_bytes(text: &str, max_bytes: usize) -> String {
    let redacted = redact_credentials(text);
    let trimmed = redacted.trim();
    let start = trimmed.len().saturating_sub(max_bytes);
    let start = (start..=trimmed.len())
        .find(|i| trimmed.is_char_boundary(*i))
        .unwrap_or(trimmed.len());
    trimmed[start..].to_owned()
}

/// Command-output and failed-step fields inside structured `Ok` action or Operation results, named in
/// one place as `(kind, path)` pairs (`*` matches any object key or array element).
///
/// Only these fields carry raw command or step error text and are passed through
/// [`redact_credentials`]. Every other `Ok` result field is structured data and keeps its own rules
/// (for example, database reads redact only the connection password plus [`redact_text`]).
pub const COMMAND_OUTPUT_FIELDS: &[(&str, &[&str])] = &[
    ("instance.exec", &["stdout"]),
    ("instance.exec", &["stderr"]),
    ("instance.check", &["output"]),
    ("instance.check", &["objective_results", "*", "output"]),
    ("instance.check", &["deliverables", "*", "output"]),
    // Agent `node.converge` action: per-role failed-step error.
    ("node.converge", &["roles", "*", "error"]),
    // Hub `node.converge` Operation: per-node role and tool failed-step errors.
    ("node.converge", &["nodes", "*", "roles", "*", "error"]),
    (
        "node.converge",
        &["nodes", "*", "tools", "repositories", "*", "error"],
    ),
    (
        "node.converge",
        &["nodes", "*", "tools", "tools", "*", "error"],
    ),
    // Agent and Hub `tool.converge`: per-repository and per-tool failed-step errors.
    ("tool.converge", &["repositories", "*", "error"]),
    ("tool.converge", &["tools", "*", "error"]),
    // Agent `log.streams_apply`: refused stream resolve error (may carry command stderr).
    ("log.streams_apply", &["refused", "*", "reason"]),
    // Orbit Agent `ci.scaleset_run` and Hub `ci.scaleset_proof`: redacted runner output tail.
    ("ci.scaleset_run", &["output_tail"]),
    ("ci.scaleset_proof", &["runner", "output_tail"]),
];

/// Redacts every command-output or failed-step field of `value` for action or Operation `kind`
/// using [`redact_credentials`], leaving all structured data fields intact.
///
/// The fields are named in [`COMMAND_OUTPUT_FIELDS`].
pub fn redact_command_output(kind: &str, value: &mut serde_json::Value) {
    for &(entry_kind, path) in COMMAND_OUTPUT_FIELDS {
        if entry_kind == kind {
            redact_path(value, path);
        }
    }
}

fn redact_path(value: &mut serde_json::Value, path: &[&str]) {
    let Some((&segment, rest)) = path.split_first() else {
        if let serde_json::Value::String(text) = value {
            *text = redact_credentials(text);
        }
        return;
    };
    match (segment, value) {
        ("*", serde_json::Value::Array(items)) => {
            for item in items {
                redact_path(item, rest);
            }
        }
        ("*", serde_json::Value::Object(map)) => {
            for child in map.values_mut() {
                redact_path(child, rest);
            }
        }
        (key, serde_json::Value::Object(map)) => {
            if let Some(child) = map.get_mut(key) {
                redact_path(child, rest);
            }
        }
        _ => {}
    }
}

/// Marks the end of each terminal escape sequence while the patterns run. The byte never occurs in UTF-8 text, so
/// removing every copy afterwards restores the input exactly wherever nothing was redacted.
const ESCAPE_END: u8 = 0xFF;

fn redact_after_pem(text: &[u8]) -> Vec<u8> {
    let p = patterns();
    if !text.contains(&0x1b) {
        return redact_marked(p, text);
    }
    // A colour code such as `\x1b[31m` ends in a letter, which would glue to a following token and hide it from
    // every `\b` and `[^A-Za-z0-9]` boundary. The marker after each code is such a boundary; the code itself stays.
    let marked = p.escape.replace_all(text, b"${0}\xff".as_slice());
    let mut out = redact_marked(p, &marked);
    out.retain(|&byte| byte != ESCAPE_END);
    out
}

fn redact_marked(p: &Patterns, text: &[u8]) -> Vec<u8> {
    let text = p.url.replace_all(text, b"${1}[REDACTED]@".as_slice());
    let text = p.arrow.replace_all(&text, b"${1}[REDACTED]".as_slice());
    let text = replace_authorization(p, &text);
    let text = p.bearer.replace_all(&text, b"Bearer [REDACTED]".as_slice());
    let text = p
        .basic
        .replace_all(&text, |found: &regex::bytes::Captures<'_>| {
            if is_basic_login(&found[2]) {
                [&found[1], REDACTED.as_bytes()].concat()
            } else {
                found[0].to_vec()
            }
        });
    let text = replace_github(p, &text);
    let text = p.jwt.replace_all(&text, b"${1}[REDACTED]".as_slice());
    let text = p.env.replace_all(&text, b"${1}=[REDACTED]".as_slice());
    let text = p.json.replace_all(&text, b"${1}\"[REDACTED]\"".as_slice());
    p.colon
        .replace_all(&text, b"${1}: [REDACTED]".as_slice())
        .into_owned()
}

/// Whether `encoded` is the base64 of a `user:password` text, which tells a Basic login from prose such as
/// "basic authentication".
fn is_basic_login(encoded: &[u8]) -> bool {
    let mut decoded = Vec::with_capacity(encoded.len());
    let (mut bits, mut held) = (0_u32, 0_u32);
    for &byte in encoded {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            _ => 63,
        };
        bits = (bits << 6) | u32::from(value);
        held += 6;
        if held >= 8 {
            held -= 8;
            let [.., byte] = (bits >> held).to_be_bytes();
            decoded.push(byte);
        }
    }
    // Bits left over from the last byte are zero in valid base64, which few words are.
    let whole = held < 6 && bits & ((1 << held) - 1) == 0;
    whole
        && decoded.contains(&b':')
        && std::str::from_utf8(&decoded).is_ok_and(|text| !text.chars().any(char::is_control))
}

/// Each bare GitHub token, with up to six pieces a console error box wrapped onto further padded lines, becomes one marker.
fn replace_github(patterns: &Patterns, text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(captures) = patterns.github.captures_at(text, at) {
        let whole = captures.get(0).expect("group 0 always matches");
        let start = whole.start() + captures.get(1).map_or(0, |prefix| prefix.len());
        let mut end = whole.end();
        for _ in 0..6 {
            let Some(piece) = patterns.continuation.find(&text[end..]) else {
                break;
            };
            if !patterns
                .after_continuation
                .is_match(&text[end + piece.end()..])
            {
                break;
            }
            end += piece.end();
        }
        out.extend_from_slice(&text[copied..start]);
        out.extend_from_slice(REDACTED.as_bytes());
        copied = end;
        at = end;
    }
    out.extend_from_slice(&text[copied..]);
    out
}

/// PCRE rejects a start position whose value begins with `[REDACTED]` (ASCII case-insensitive) and
/// then tries the next position, so this searches again from one byte after a rejected start.
fn replace_authorization(patterns: &Patterns, text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut copied = 0;
    let mut at = 0;
    while at <= text.len() {
        let Some(captures) = patterns.authorization.captures_at(text, at) else {
            break;
        };
        let whole = captures.get(0).expect("group 0 always matches");
        let name = captures.get(1).expect("header name always matches");
        let value = &text[whole.end()..];
        if value.len() >= REDACTED.len()
            && value[..REDACTED.len()].eq_ignore_ascii_case(REDACTED.as_bytes())
        {
            at = whole.start() + 1;
            continue;
        }
        let Some(value_match) = patterns.authorization_value.find(value) else {
            at = whole.start() + 1;
            continue;
        };
        out.extend_from_slice(&text[copied..whole.start()]);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": [REDACTED]");
        copied = whole.end() + value_match.end();
        at = copied;
    }
    out.extend_from_slice(&text[copied..]);
    out
}

fn into_string(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into())
}

/// What becomes of a line the [`Redactor`] reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    /// The line is redacted and sent on.
    Sent,
    /// The line is dropped: only its PEM state counts.
    Dropped,
}

/// Redacts a stream line by line. It carries the state of a PEM block that spans lines.
#[derive(Debug, Default)]
pub struct Redactor {
    pem_open: bool,
}

impl Redactor {
    /// Returns the redacted line, or `None` when the line is part of a PEM block.
    pub fn line(&mut self, line: &str) -> Option<String> {
        self.process(line, Line::Sent)
    }

    /// Updates the PEM state for a line that is dropped without being sent.
    pub fn observe(&mut self, line: &str) {
        if self.pem_open || line.contains("-----") {
            self.process(line, Line::Dropped);
        }
    }

    fn process(&mut self, line: &str, line_is: Line) -> Option<String> {
        let render = line_is == Line::Sent;
        let p = patterns();
        if self.pem_open {
            if let Some(end) = p.end.find(line.as_bytes()) {
                self.pem_open = false;
                let rest = &line[end.end()..];
                return if rest.is_empty() {
                    None
                } else {
                    self.process(rest, line_is)
                };
            }
            return None;
        }
        if !render && !line.contains("-----") {
            return None;
        }
        let pem = p.pem.replace_all(line.as_bytes(), REDACTED.as_bytes());
        // Complete blocks are gone, so a remaining BEGIN opens a block that continues on later lines.
        if let Some(begin) = p.begin.find(&pem) {
            self.pem_open = true;
            if !render {
                return None;
            }
            let mut out = redact_after_pem(&pem[..begin.start()]);
            out.extend_from_slice(REDACTED.as_bytes());
            return Some(into_string(out));
        }
        render.then(|| into_string(redact_after_pem(&pem)))
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;

    #[test]
    fn command_output_drops_standalone_64_hex_runs_only() {
        let digest = "a".repeat(64);
        assert_eq!(
            redact_credentials(&format!("token {digest} end")),
            "token [REDACTED] end"
        );
        assert_eq!(
            redact_credentials(&format!("{digest} {digest}")),
            "[REDACTED] [REDACTED]"
        );
        let longer = "b".repeat(65);
        assert_eq!(redact_credentials(&longer), longer);
        let commit = "c".repeat(40);
        assert_eq!(redact_credentials(&commit), commit);
        // The default keeps digests: the executor's own lines name them.
        assert_eq!(redact_text(&digest), digest);
    }

    #[test]
    fn command_output_drops_escape_codes_so_none_shields_a_token() {
        assert_eq!(
            redact_credentials("\x1b[31mghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345\x1b[0m failed"),
            "[REDACTED] failed"
        );
        assert_eq!(
            redact_credentials(
                "\x1b[1;33meyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkw.sig\x1b[0m"
            ),
            "[REDACTED]"
        );
        assert_eq!(
            redact_credentials(&format!("key \x1b[31m{}\x1b[0m end", "a".repeat(64))),
            "key [REDACTED] end"
        );
        assert_eq!(
            redact_credentials("\x1b[32mPASS\x1b[0m tests/Unit"),
            "PASS tests/Unit"
        );
    }

    #[test]
    fn a_tail_cut_inside_a_pem_block_keeps_only_what_follows_its_end() {
        assert_eq!(
            redact_credentials("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\nnext"),
            "\nnext"
        );
    }

    #[test]
    fn redact_tail_redacts_before_cutting_pem_blocks_and_colored_tokens() {
        let pem_stderr = [
            "-----BEGIN PRIVATE KEY-----",
            "LINE1_SECRET_KEY_MATERIAL",
            "LINE2_SECRET_KEY_MATERIAL",
            "LINE3_SECRET_KEY_MATERIAL",
            "LINE4_SECRET_KEY_MATERIAL",
            "LINE5_SECRET_KEY_MATERIAL",
            "LINE6_SECRET_KEY_MATERIAL",
            "-----END PRIVATE KEY-----",
            "fatal: \x1b[31mghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345\x1b[0m denied",
        ]
        .join("\n");
        let got = redact_tail(&pem_stderr, 5);
        assert_eq!(got, "[REDACTED] | fatal: [REDACTED] denied");
        assert!(!got.contains("SECRET_KEY_MATERIAL"), "{got}");
        assert!(!got.contains("ghp_"), "{got}");

        let pem_tail = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\nnext";
        assert_eq!(redact_tail(pem_tail, 5), "next");

        assert_eq!(redact_tail("a\n\nb\nc\n", 2), "b | c");
        assert_eq!(redact_tail(&"x".repeat(2000), 1).chars().count(), 1001);
    }

    #[test]
    fn redact_tail_bytes_redacts_before_cutting_and_respects_utf8_boundaries() {
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n\x1b[31mghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345\x1b[0m failed",
            "SECRETKEYLINE\n".repeat(300)
        );
        let got = redact_tail_bytes(&pem, 2048);
        assert_eq!(got, "[REDACTED]\n[REDACTED] failed");
        assert!(!got.contains("SECRETKEYLINE"), "{got}");
        assert!(!got.contains("ghp_"), "{got}");

        let pem_tail = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\nafter";
        assert_eq!(redact_tail_bytes(pem_tail, 2048), "after");

        let utf8 = format!("{}étail", "x".repeat(50));
        let cut = redact_tail_bytes(&utf8, 5);
        assert_eq!(cut, "tail");
    }

    #[test]
    fn php_array_dumps_hide_the_value_of_a_secret_key() {
        for (input, expected) in [
            (
                "Array\n(\n    [DB_HOST] => db.test\n    [DB_PASSWORD] => two words\n    [APP_ENV] => local\n)",
                "Array\n(\n    [DB_HOST] => db.test\n    [DB_PASSWORD] => [REDACTED]\n    [APP_ENV] => local\n)",
            ),
            (
                "[HTTP_AUTHORIZATION] => Custom abc def\n[PHP_AUTH_PW] => pw",
                "[HTTP_AUTHORIZATION] => [REDACTED]\n[PHP_AUTH_PW] => [REDACTED]",
            ),
            (
                "'api_key' => 'abc', 'name' => 'web'",
                "'api_key' => [REDACTED], 'name' => 'web'",
            ),
            (
                "[\"DB_PASSWORD\"]=>\n  string(6) \"s3cr3t\"\n  [\"name\"]=>",
                "[\"DB_PASSWORD\"]=>[REDACTED]\n  [\"name\"]=>",
            ),
            (
                "[KEY] => synthetic-value\n['key'] => synthetic\n[name] => web",
                "[KEY] => [REDACTED]\n['key'] => [REDACTED]\n[name] => web",
            ),
            // An empty value never takes the next line with it.
            (
                "[API_TOKEN] => \n[APP_ENV] => local",
                "[API_TOKEN] => [REDACTED]\n[APP_ENV] => local",
            ),
            ("match { key => value }", "match { key => value }"),
        ] {
            assert_eq!(redact_credentials(input), expected, "{input:?}");
            assert_eq!(redact_credentials(expected), expected, "{expected:?}");
        }
    }

    #[test]
    fn a_bare_basic_login_goes_and_prose_stays() {
        // `user:synthetic-pass`
        assert_eq!(
            redact_credentials("sent Basic dXNlcjpzeW50aGV0aWMtcGFzcw== ok"),
            "sent Basic [REDACTED] ok"
        );
        // `a:b`, `a:bc` and `a:`
        for login in ["YTpi", "YTpiYw==", "YTpiYw", "YTo="] {
            assert_eq!(
                redact_credentials(&format!("Basic {login}, next")),
                "Basic [REDACTED], next",
                "{login}"
            );
        }
        for prose in [
            "Basic authentication required",
            "basic instructions follow",
            "Basic auth, basic plan: free, Basic usage of the tool",
            "key=value [name] => web",
        ] {
            assert_eq!(redact_credentials(prose), prose);
        }
    }

    #[test]
    fn instance_exec_output_is_redacted_and_its_other_fields_stay() {
        use serde_json::json;

        let mut executed = json!({
            "exit_code": 0, "timed_out": false, "truncated": false, "duration_ms": 9,
            "stdout": "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345 API_SECRET=synthetic\n[DB_PASSWORD] => synthetic",
            "stderr": "Authorization: Bearer synthetic-value https://user:synthetic@host.test/x",
        });
        redact_command_output("instance.exec", &mut executed);
        assert_eq!(
            executed,
            json!({
                "exit_code": 0, "timed_out": false, "truncated": false, "duration_ms": 9,
                "stdout": "[REDACTED] API_SECRET=[REDACTED]\n[DB_PASSWORD] => [REDACTED]",
                "stderr": "Authorization: [REDACTED] https://[REDACTED]@host.test/x",
            })
        );
    }

    #[test]
    fn redact_command_output_redacts_only_named_command_fields_and_keeps_data_intact() {
        use serde_json::json;

        let token_hex = "a".repeat(64);
        let gh_token = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";
        let pem_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC";

        // Converge action: role error is redacted, state digest stays intact.
        let mut node_converge = json!({
            "roles": {
                "app-dev": {
                    "status": "failed",
                    "error": format!(
                        "fatal: https://x-access-token:s3cr3t@github.com/o/r.git \x1b[31m{gh_token}\x1b[0m\n{pem_body}\n-----END PRIVATE KEY-----\nfailed"
                    ),
                }
            },
            "state": {"roles": {"app-dev": {"applied": token_hex}}}
        });
        redact_command_output("node.converge", &mut node_converge);
        let err = node_converge["roles"]["app-dev"]["error"].as_str().unwrap();
        assert!(!err.contains("s3cr3t"), "{err}");
        assert!(!err.contains(gh_token), "{err}");
        assert!(!err.contains(pem_body), "{err}");
        assert!(err.contains("failed"), "{err}");
        assert_eq!(
            node_converge["state"]["roles"]["app-dev"]["applied"],
            token_hex
        );

        // Hub multi-node converge Operation: nested role & tool errors are redacted.
        let mut gw_converge = json!({
            "nodes": {
                "n1": {
                    "roles": {"app-dev": {"status": "failed", "error": format!("https://u:pw@host {token_hex}")}},
                    "tools": {
                        "repositories": [{"name": "r", "status": "failed", "error": format!("\x1b[31m{gh_token}\x1b[0m")}],
                        "tools": [{"id": 1, "status": "failed", "error": "Bearer supersecrettoken1234"}]
                    }
                }
            }
        });
        redact_command_output("node.converge", &mut gw_converge);
        assert_eq!(
            gw_converge["nodes"]["n1"]["roles"]["app-dev"]["error"],
            "https://[REDACTED]@host [REDACTED]"
        );
        assert_eq!(
            gw_converge["nodes"]["n1"]["tools"]["repositories"][0]["error"],
            "[REDACTED]"
        );
        assert_eq!(
            gw_converge["nodes"]["n1"]["tools"]["tools"][0]["error"],
            "Bearer [REDACTED]"
        );

        // Tool converge action & Operation: repository and tool errors are redacted.
        let mut tool_converge = json!({
            "repositories": [{"name": "repo", "status": "failed", "error": "https://u:pw@apt.test/repo"}],
            "tools": [{"id": 1, "package": "pkg", "status": "failed", "error": format!("\x1b[31m{gh_token}\x1b[0m")}],
            "changed": 0
        });
        redact_command_output("tool.converge", &mut tool_converge);
        assert_eq!(
            tool_converge["repositories"][0]["error"],
            "https://[REDACTED]@apt.test/repo"
        );
        assert_eq!(tool_converge["tools"][0]["error"], "[REDACTED]");

        // log.streams_apply: refused reasons are redacted.
        let mut streams = json!({
            "streams": [],
            "refused": [{"id": "00", "reason": "https://u:pw@host failed"}]
        });
        redact_command_output("log.streams_apply", &mut streams);
        assert_eq!(
            streams["refused"][0]["reason"],
            "https://[REDACTED]@host failed"
        );

        // Data actions stay completely intact: 64-hex tokens in database.read.
        let mut db_read = json!({
            "columns": ["token"],
            "rows": [{"token": token_hex}],
            "row_count": 1,
            "truncated": false
        });
        let db_before = db_read.clone();
        redact_command_output("database.read", &mut db_read);
        assert_eq!(db_read, db_before);

        // redact_credentials is idempotent across every secret shape.
        let sample = format!(
            "https://u:pw@host Bearer secret12345678 TOKEN=abc \x1b[31m{gh_token}\x1b[0m {token_hex}"
        );
        let once = redact_credentials(&sample);
        assert_eq!(redact_credentials(&once), once);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Case {
        name: String,
        input: Text,
        expected: Text,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Text {
        Literal(String),
        Parts(Vec<Part>),
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Part {
        Literal(String),
        Repeat { text: String, repeat: usize },
    }

    impl Text {
        fn expand(self) -> String {
            match self {
                Self::Literal(text) => text,
                Self::Parts(parts) => parts
                    .into_iter()
                    .map(|part| match part {
                        Part::Literal(text) => text,
                        Part::Repeat { text, repeat } => text.repeat(repeat),
                    })
                    .collect(),
            }
        }
    }

    /// Each colored input with what both [`redact_text`] and the [`Redactor`] must make of it.
    const COLORED: &[(&str, &str)] = &[
        (
            "\x1b[31mghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345\x1b[0m failed",
            "\x1b[31m[REDACTED]\x1b[0m failed",
        ),
        (
            "token: \x1b[0;32mghs_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345\x1b[0m",
            "token: [REDACTED]",
        ),
        (
            "push \x1b[0;32mghs_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345\x1b[0m ok",
            "push \x1b[0;32m[REDACTED]\x1b[0m ok",
        ),
        (
            "\x1b[1;33mgithub_pat_ABCDEFGHIJKLMNOPQRSTUVWXYZ\x1b[0m",
            "\x1b[1;33m[REDACTED]\x1b[0m",
        ),
        (
            "jwt \x1b[36meyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkw.c2lnbmF0dXJl\x1b[0m end",
            "jwt \x1b[36m[REDACTED]\x1b[0m end",
        ),
        (
            "\x1b[1mBearer supersecrettoken1234\x1b[0m",
            "\x1b[1mBearer [REDACTED]\x1b[0m",
        ),
        (
            "\x1b[33mGITHUB_TOKEN=hunter2hunter2\x1b[0m",
            "\x1b[33mGITHUB_TOKEN=[REDACTED]",
        ),
        (
            "\x1b[2mhttps://x-access-token:s3cr3t@github.com/o/r.git\x1b[0m",
            "\x1b[2mhttps://[REDACTED]@github.com/o/r.git\x1b[0m",
        ),
        (
            "\x1b[32mPASS\x1b[0m tests/Unit \x1b[1mghp_short\x1b[0m",
            "\x1b[32mPASS\x1b[0m tests/Unit \x1b[1mghp_short\x1b[0m",
        ),
    ];

    #[test]
    fn colored_tokens_are_redacted_and_escape_codes_kept() {
        for &(input, expected) in COLORED {
            assert_eq!(redact_text(input), expected, "{input:?}");
            assert_eq!(
                Redactor::default().line(input).as_deref(),
                Some(expected),
                "{input:?} through the line redactor"
            );
        }
        // Text without an escape code comes back byte for byte, even outside ASCII.
        let plain = "naïve ✓ output\twith tabs";
        assert_eq!(redact_text(plain), plain);
        assert_eq!(
            redact_text("\x1b[31mnaïve ✓\x1b[0m"),
            "\x1b[31mnaïve ✓\x1b[0m"
        );
    }

    #[test]
    fn a_colored_token_after_a_pem_block_in_a_stream_is_redacted() {
        let mut redactor = Redactor::default();
        assert_eq!(
            redactor.line("-----BEGIN PRIVATE KEY-----").as_deref(),
            Some("[REDACTED]")
        );
        assert_eq!(redactor.line("MIIEvQIBADANBgkqhkiG9w0BAQEFAASC"), None);
        assert_eq!(
            redactor
                .line(
                    "-----END PRIVATE KEY----- \x1b[31mghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345\x1b[0m"
                )
                .as_deref(),
            Some(" \x1b[31m[REDACTED]\x1b[0m")
        );
    }

    #[test]
    fn shared_cases_match_the_hub_implementation() {
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../tests/redaction_cases.json")).unwrap();
        assert!(cases.len() >= 50);
        for case in cases {
            let input = case.input.expand();
            let expected = case.expected.expand();
            assert_eq!(redact_text(&input), expected, "case {}", case.name);
            let mut redactor = Redactor::default();
            if !input.contains('\n') {
                assert_eq!(
                    redactor.line(&input).as_deref(),
                    Some(expected.as_str()),
                    "case {} through the line redactor",
                    case.name
                );
            }
        }
    }

    #[test]
    fn authorization_lookahead_skips_every_start_of_an_already_redacted_value() {
        assert_eq!(
            redact_text("Proxy-Authorization: [REDACTED] then Authorization: abc"),
            "Proxy-Authorization: [REDACTED] then Authorization: [REDACTED]"
        );
        assert_eq!(
            redact_text("Authorization: [REDACTEDX] y"),
            "Authorization: [REDACTED]"
        );
    }

    #[test]
    fn pem_block_across_lines_is_one_redacted_line() {
        let mut r = Redactor::default();
        let lines = [
            "key follows: -----BEGIN OPENSSH PRIVATE KEY-----",
            "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ",
            "AAAAC3NzaC1lZDI1NTE5AAAAIGQ",
            "-----END OPENSSH PRIVATE KEY----- password=hunter2",
            "next line",
        ];
        let out: Vec<_> = lines.iter().filter_map(|l| r.line(l)).collect();
        assert_eq!(
            out,
            [
                "key follows: [REDACTED]",
                " password=[REDACTED]",
                "next line"
            ]
        );
    }

    #[test]
    fn pem_block_without_end_stays_hidden_beyond_200_lines() {
        let mut r = Redactor::default();
        assert_eq!(
            r.line("-----BEGIN CERTIFICATE-----").as_deref(),
            Some("[REDACTED]")
        );
        for _ in 0..1000 {
            assert_eq!(r.line("MIIBszCCAVmgAwIBAgIU"), None);
        }
        r.observe("still private");
        assert_eq!(r.line("still hidden"), None);
        assert_eq!(r.line("-----END CERTIFICATE-----"), None);
        assert_eq!(r.line("after").as_deref(), Some("after"));
    }

    #[test]
    fn observed_lines_keep_the_pem_state() {
        let mut r = Redactor::default();
        r.observe("-----BEGIN RSA PRIVATE KEY-----");
        assert_eq!(r.line("MIIEpAIBAAKCAQEA"), None);
        r.observe("-----END RSA PRIVATE KEY-----");
        assert_eq!(r.line("plain").as_deref(), Some("plain"));
        r.observe("no marker here");
        assert_eq!(r.line("plain").as_deref(), Some("plain"));
    }

    #[test]
    fn single_line_block_then_open_block_on_the_same_line() {
        let mut r = Redactor::default();
        assert_eq!(
            r.line("a -----BEGIN X-----y-----END X----- b -----BEGIN Y----- z")
                .as_deref(),
            Some("a [REDACTED] b [REDACTED]")
        );
        assert_eq!(r.line("-----END Y-----"), None);
        assert_eq!(r.line("c").as_deref(), Some("c"));
    }

    #[test]
    fn a_nodes_seed_is_redacted_under_each_of_its_names() {
        const SEED: &str = "SUSYNTHETICSEED";
        for text in [
            format!(r#"{{"credentials":{{"nats_seed":"{SEED}","node_seed":"{SEED}"}}}}"#),
            format!(r#"{{"node_seed": "{SEED}"}}"#),
            format!("enroll answered node_seed={SEED} nats_seed: {SEED}"),
            format!("ORBIT_NATS_SEED={SEED}"),
        ] {
            for redacted in [redact_text(&text), redact_credentials(&text)] {
                assert!(redacted.contains(REDACTED), "{redacted}");
                assert!(!redacted.contains(SEED), "{redacted}");
            }
        }
        let plain = "seed=demo seed_archive=nightly";
        assert_eq!(redact_text(plain), plain);
    }

    #[test]
    fn key_normalization_and_sensitivity_match_orbit() {
        assert_eq!(normalize_key("apiKey"), "api_key");
        assert_eq!(normalize_key("HTTPToken"), "http_token");
        assert_eq!(normalize_key("--Session ID--"), "session_id");
        assert_eq!(normalize_key("v2Secret"), "v2_secret");

        for sensitive in [
            "api_token",
            "apiKey",
            "HTTPToken",
            "password",
            "content_text",
            "contentBase64",
            "privateKey",
            "cookie",
            "session_id",
            "bearer",
            "nats_seed",
            "nodeSeed",
        ] {
            assert!(
                is_sensitive_key(sensitive),
                "should be sensitive: {sensitive}"
            );
        }
        for safe in [
            "public_key",
            "wireguardPublicKey",
            "ssh_public_key",
            "public_pem",
            "host_key_fingerprint",
            "runtime_key",
            "env_key",
            "idempotency_key",
            "token_expires_at",
            "name",
            "monkey",
            "keyboard",
            "seed",
            "seed_archive",
        ] {
            assert!(!is_sensitive_key(safe), "should not be sensitive: {safe}");
        }
        assert!(is_numeric_metric_key("token_count"));
        assert!(is_numeric_metric_key("promptTokens"));
        assert!(!is_numeric_metric_key("api_token"));
        assert!(is_environment_key("environment"));
        assert!(is_environment_key("Environment"));
        assert!(!is_environment_key("env"));
        assert!(is_valid_environment_name("APP_KEY"));
        assert!(!is_valid_environment_name("9BAD"));
        assert!(is_valid_property_name("normal_key"));
        assert!(!is_valid_property_name("bad\nkey"));
        assert!(!is_valid_property_name("bad\u{2028}key"));
    }

    #[test]
    fn redact_credentials_strips_osc_escapes_and_redacts_cookie_headers() {
        let input = concat!(
            "\x1b]0;build-window\x07Cookie: session_id=synthetic_cookie_secret; theme=dark\n",
            "Set-Cookie: sid=synthetic_set_cookie_secret; HttpOnly; Path=/\n",
            "{\"Cookie\": \"sid=json_cookie_secret\", \"Set-Cookie\": \"a=json_set_cookie\"}\n",
            "{'Cookie': 'sid=single_quoted_secret'}\n",
        );
        let redacted = redact_credentials(input);
        assert!(
            !redacted.contains("\x1b]") && !redacted.contains("build-window"),
            "{redacted}"
        );
        for leaked in [
            "synthetic_cookie_secret",
            "synthetic_set_cookie_secret",
            "json_cookie_secret",
            "json_set_cookie",
            "single_quoted_secret",
        ] {
            assert!(!redacted.contains(leaked), "leaked {leaked}: {redacted}");
        }
        assert!(redacted.contains("Cookie: [REDACTED]"), "{redacted}");
        assert!(redacted.contains("Set-Cookie: [REDACTED]"), "{redacted}");
        assert!(
            redacted.contains("\"Cookie\": \"[REDACTED]\""),
            "{redacted}"
        );
        assert!(
            redacted.contains("\"Set-Cookie\": \"[REDACTED]\""),
            "{redacted}"
        );
        assert!(redacted.contains("'Cookie': \"[REDACTED]\""), "{redacted}");
        // Idempotent across repeated calls.
        assert_eq!(redact_credentials(&redacted), redacted);
        // `redact_text` keeps its golden contract for non-header cookie identifiers.
        assert_eq!(redact_text("session_cookie=abc"), "session_cookie=abc");

        // Array-valued Cookie / Set-Cookie headers (compact, brackets inside values, multi-line,
        // single-quoted, and truncated) are redacted in full while sibling fields stay intact.
        let arrays = concat!(
            "{\"Set-Cookie\":[\"theme=dark\",\"sid=synthetic_array_secret\"],\"Host\":\"example.test\"}\n",
            "{\"Set-Cookie\":[\"pref=[a]\",\"sid=bracket_array_secret\"],\"Ok\":true}\n",
            "{\n  \"Set-Cookie\": [\n    \"theme=dark\",\n    \"sid=multiline_array_secret\"\n  ],\n  \"Keep\": \"yes\"\n}\n",
            "{'Cookie': ['a=1', 'sid=single_array_secret'], 'Host': 'example.test'}\n",
        );
        let redacted_arrays = redact_credentials(arrays);
        for leaked in [
            "theme=dark",
            "synthetic_array_secret",
            "bracket_array_secret",
            "multiline_array_secret",
            "single_array_secret",
        ] {
            assert!(
                !redacted_arrays.contains(leaked),
                "leaked {leaked}: {redacted_arrays}"
            );
        }
        assert!(
            redacted_arrays.contains("{\"Set-Cookie\":\"[REDACTED]\",\"Host\":\"example.test\"}"),
            "{redacted_arrays}"
        );
        assert!(
            redacted_arrays.contains("{\"Set-Cookie\":\"[REDACTED]\",\"Ok\":true}"),
            "{redacted_arrays}"
        );
        assert!(
            redacted_arrays.contains("\"Keep\": \"yes\""),
            "{redacted_arrays}"
        );
        assert!(
            redacted_arrays.contains("{'Cookie': \"[REDACTED]\", 'Host': 'example.test'}"),
            "{redacted_arrays}"
        );
        assert_eq!(redact_credentials(&redacted_arrays), redacted_arrays);

        let truncated = "{\"Set-Cookie\":[\"theme=dark\",\"sid=truncated_array_secret";
        let redacted_truncated = redact_credentials(truncated);
        assert!(
            !redacted_truncated.contains("truncated_array_secret")
                && !redacted_truncated.contains("theme=dark"),
            "{redacted_truncated}"
        );
        assert_eq!(redacted_truncated, "{\"Set-Cookie\":\"[REDACTED]\"");

        // Env-like tokens (`token=a`) inside JSON Cookie / Set-Cookie arrays must not eat closing
        // quotes, leak subsequent elements after embedded `]`, or swallow sibling JSON fields.
        let env_and_brackets = r#"{"Set-Cookie":["token=a", "pref=[x]", "sid=demo"]}"#;
        let redacted_env_and_brackets = redact_credentials(env_and_brackets);
        assert_eq!(redacted_env_and_brackets, r#"{"Set-Cookie":"[REDACTED]"}"#);
        assert!(!redacted_env_and_brackets.contains("sid=demo"));

        let compact_with_sibling = r#"{"Set-Cookie":["token=a"],"other":"keep"}"#;
        assert_eq!(
            redact_credentials(compact_with_sibling),
            r#"{"Set-Cookie":"[REDACTED]","other":"keep"}"#
        );

        let nested_with_escapes =
            r#"{"Set-Cookie":["token=\"[a]\"",{"v":["nested_secret"]}],"other":"keep"}"#;
        assert_eq!(
            redact_credentials(nested_with_escapes),
            r#"{"Set-Cookie":"[REDACTED]","other":"keep"}"#
        );

        // Raw line breaks inside wrapped log strings must preserve quote tracking so an embedded `]`
        // never terminates the array early or leaks later cookies.
        let wrapped_array = "{\"Set-Cookie\":[\"pref=[x\n]\",\"sid=demo\"],\"other\":\"keep\"}";
        let redacted_wrapped = redact_credentials(wrapped_array);
        assert_eq!(
            redacted_wrapped,
            r#"{"Set-Cookie":"[REDACTED]","other":"keep"}"#
        );
        assert!(!redacted_wrapped.contains("sid=demo"));

        let wrapped_crlf = "{\"Set-Cookie\":[\"pref=[x\r\n]\",\"sid=demo\"]}";
        assert_eq!(
            redact_credentials(wrapped_crlf),
            r#"{"Set-Cookie":"[REDACTED]"}"#
        );
    }
}
