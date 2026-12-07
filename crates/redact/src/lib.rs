//! Secret redaction for logs, step output and Activity: a port of the old Orbit agent's
//! `crates/contract/src/redact.rs` (itself a port of the PHP Gateway's `CommandActivityInputSanitizer::redactText`).
//!
//! PHP runs these patterns without `/u`, so `\b`, `\s`, `\S`, and `/i` use ASCII byte semantics. The
//! patterns below use `(?-u)` on bytes for the same result. `tests/redaction_cases.json` holds the
//! shared golden corpus, including multiline and repeated pathological inputs. PHP needs possessive
//! repeats and `(*SKIP)` guards, which Rust's regex engine does not support; the corpus is the contract.
use regex::bytes::Regex;
use std::sync::OnceLock;

pub const REDACTED: &str = "[REDACTED]";
pub const INVALID_ENVIRONMENT_NAME: &str = "[INVALID_ENVIRONMENT_NAME]";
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
    if normalized == "content_text" || normalized == "content_base64" {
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

/// Whether `key` is `environment` in snake_case (matching Orbit's `Str::snake($key) === 'environment'`).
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
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let keys = format!(
            "(?:{PREFIX}*(?:TOKENS?|SECRETS?|PASSWORDS?|PASSWD|PASSPHRASE|CREDENTIALS?|BEARER|APIKEY|APPKEY|AUTHTOKEN|ACCESSTOKEN|PRIVATEKEY)|{PREFIX}+KEYS?){SUFFIX}"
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
            // The leading group stands in for the Gateway's `(?<![A-Za-z0-9])`.
            github: compile(r"(?-u)(\A|[^A-Za-z0-9])(?:gh[pousr]_[A-Za-z0-9_.-]{16,}|github_pat_[A-Za-z0-9_]{20,})"),
            // A JSON Web Token: two base64url segments that start `eyJ`, then the signature.
            // A console error box wraps a token over padded lines: each further piece has the box margin on both sides.
            continuation: compile(r"(?-u)\A[ \t]{2,}\r?\n[ \t]{2,}[A-Za-z0-9_.-]+"),
            // What must follow a piece for it to be one (the Gateway's lookahead): an optional quote, the margin, the line end.
            after_continuation: compile(r#"(?-u)\A["']?[ \t]{2,}(?:\r?\n|\z)"#),
            jwt: compile(r"(?-u)(\A|[^A-Za-z0-9_-])eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*"),
            word: compile(r"(?-u)[A-Za-z0-9]+"),
            // A terminal escape sequence (CSI): colour and cursor codes carry no evidence and would split a token from its margin.
            escape: compile(r"(?-u)\x1b\[[0-?]*[ -/]*[@-~]"),
        }
    })
}

/// Redacts one text exactly as the Gateway's `redactText` does.
pub fn redact_text(text: &str) -> String {
    let p = patterns();
    let pem = p.pem_text.replace_all(text.as_bytes(), REDACTED.as_bytes());
    into_string(redact_after_pem(&pem))
}

/// [`redact_text`], after dropping terminal escape sequences and every standalone run of exactly 64 hexadecimal digits, as the Gateway's `redactText` does with
/// `credentialHex`: for command output, where such a run is more likely a credential than a digest worth keeping.
pub fn redact_credentials(text: &str) -> String {
    let p = patterns();
    // Escape sequences go first, so a colour code never shields a token, and none is kept in stored output.
    let stripped = p.escape.replace_all(text.as_bytes(), b"".as_slice());
    let bytes: &[u8] = &stripped;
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

/// Maximum characters kept by [`redact_tail`].
const MAX_TAIL_CHARS: usize = 1000;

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

/// Whether `s` is a 64-character lowercase hex SHA-256 digest (optionally prefixed with `sha256:`).
pub fn is_sha256_digest(s: &str) -> bool {
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_digest_key(key: Option<&str>) -> bool {
    matches!(
        key,
        Some(
            "sha256"
                | "source_sha256"
                | "binary_sha256"
                | "caddyfile_sha256"
                | "digest"
                | "artifact"
        )
    )
}

fn is_pem_base64_line(line: &str) -> bool {
    !line.is_empty()
        && line
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Whether `s` is strictly one public PEM Certificate Signing Request with no extra text,
/// private key material, or escape sequences.
pub fn is_public_csr(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.contains('\x1b') {
        return false;
    }
    let mut lines = trimmed.lines().map(|l| l.trim_end_matches('\r'));
    if lines.next() != Some("-----BEGIN CERTIFICATE REQUEST-----") {
        return false;
    }
    let mut body = false;
    while let Some(line) = lines.next() {
        if line == "-----END CERTIFICATE REQUEST-----" {
            return body && lines.next().is_none();
        }
        if !is_pem_base64_line(line) {
            return false;
        }
        body = true;
    }
    false
}

/// Whether `s` is strictly one or more public PEM X.509 certificates with no extra text,
/// private key material, or escape sequences.
pub fn is_public_certificate_chain(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.contains('\x1b') {
        return false;
    }
    let mut in_cert = false;
    let mut has_body = false;
    let mut certs = 0usize;
    for line in trimmed.lines().map(|l| l.trim_end_matches('\r')) {
        if line == "-----BEGIN CERTIFICATE-----" {
            if in_cert {
                return false;
            }
            in_cert = true;
            has_body = false;
        } else if line == "-----END CERTIFICATE-----" {
            if !in_cert || !has_body {
                return false;
            }
            in_cert = false;
            certs += 1;
        } else if in_cert {
            if !is_pem_base64_line(line) {
                return false;
            }
            has_body = true;
        } else if !line.is_empty() {
            return false;
        }
    }
    !in_cert && certs > 0
}

/// Redacts one string value from a structured action or Operation result with [`redact_credentials`],
/// keeping SHA-256 digests under digest keys and verified public PEM payloads (`csr`, `certificate`).
pub fn redact_result_field(key: Option<&str>, text: &str) -> String {
    if (is_digest_key(key) && is_sha256_digest(text))
        || (key == Some("csr") && is_public_csr(text))
        || (key == Some("certificate") && is_public_certificate_chain(text))
    {
        return text.to_owned();
    }
    redact_credentials(text)
}

fn redact_after_pem(text: &[u8]) -> Vec<u8> {
    let p = patterns();
    let text = p.url.replace_all(text, b"${1}[REDACTED]@".as_slice());
    let text = replace_authorization(p, &text);
    let text = p.bearer.replace_all(&text, b"Bearer [REDACTED]".as_slice());
    let text = replace_github(p, &text);
    let text = p.jwt.replace_all(&text, b"${1}[REDACTED]".as_slice());
    let text = p.env.replace_all(&text, b"${1}=[REDACTED]".as_slice());
    let text = p.json.replace_all(&text, b"${1}\"[REDACTED]\"".as_slice());
    p.colon
        .replace_all(&text, b"${1}: [REDACTED]".as_slice())
        .into_owned()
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

/// Redacts a stream line by line. It carries the state of a PEM block that spans lines.
#[derive(Debug, Default)]
pub struct Redactor {
    pem_open: bool,
}

impl Redactor {
    /// Returns the redacted line, or `None` when the line is part of a PEM block.
    pub fn line(&mut self, line: &str) -> Option<String> {
        self.process(line, true)
    }

    /// Updates the PEM state for a line that is dropped without being sent.
    pub fn observe(&mut self, line: &str) {
        if self.pem_open || line.contains("-----") {
            self.process(line, false);
        }
    }

    fn process(&mut self, line: &str, render: bool) -> Option<String> {
        let p = patterns();
        if self.pem_open {
            if let Some(end) = p.end.find(line.as_bytes()) {
                self.pem_open = false;
                let rest = &line[end.end()..];
                return if rest.is_empty() {
                    None
                } else {
                    self.process(rest, render)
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
    fn redact_result_field_keeps_digests_and_public_pems_but_redacts_secrets() {
        let digest = "a".repeat(64);
        assert_eq!(redact_result_field(Some("sha256"), &digest), digest);
        assert_eq!(redact_result_field(Some("source_sha256"), &digest), digest);
        assert_eq!(
            redact_result_field(Some("artifact"), &format!("sha256:{digest}")),
            format!("sha256:{digest}")
        );
        // Same 64-hex run under an error or unknown key is treated as a credential.
        assert_eq!(redact_result_field(Some("error"), &digest), "[REDACTED]");
        assert_eq!(redact_result_field(None, &digest), "[REDACTED]");
        // A secret smuggled under a digest key is still redacted.
        assert_eq!(
            redact_result_field(Some("sha256"), "https://u:pw@github.com/o/r"),
            "https://[REDACTED]@github.com/o/r"
        );

        let csr = "-----BEGIN CERTIFICATE REQUEST-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\n-----END CERTIFICATE REQUEST-----\n";
        assert_eq!(redact_result_field(Some("csr"), csr), csr);
        let smuggled_csr =
            format!("{csr}-----BEGIN PRIVATE KEY-----\nMII\n-----END PRIVATE KEY-----\n");
        assert!(!redact_result_field(Some("csr"), &smuggled_csr).contains("MII"));
        let trailing_token_csr = format!("{csr}TOKEN=s3cr3t");
        assert!(!redact_result_field(Some("csr"), &trailing_token_csr).contains("s3cr3t"));

        let cert = "-----BEGIN CERTIFICATE-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8A\n-----END CERTIFICATE-----\n";
        assert_eq!(redact_result_field(Some("certificate"), cert), cert);
        assert_eq!(
            redact_result_field(
                Some("certificate"),
                "-----BEGIN PRIVATE KEY-----\nMII\n-----END PRIVATE KEY-----\n"
            ),
            "[REDACTED]\n"
        );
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

    #[test]
    fn shared_cases_match_the_gateway_implementation() {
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
}
