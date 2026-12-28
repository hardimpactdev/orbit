//! One-line, safe-to-show failure reasons: what `conn-cef-host` logs when it stops before
//! `READY`, and what [`crate::host_client`] reports from such a host's stderr.
//!
//! [`failure_reason`] keeps the first line that says anything and removes what must not reach a
//! log or the UI: control and invisible characters, URLs, credentials, tokens, cookies and
//! script or JSON payloads. It errs on the side of dropping text: a named secret or a payload
//! ends the line.

/// The longest reason [`failure_reason`] returns, in characters.
pub const MAX_REASON_CHARS: usize = 240;

const URL: &str = "[url]";
const REDACTED: &str = "[redacted]";
const PAYLOAD: &str = "[payload]";

/// Names whose value is a secret when a separator or a flag's argument follows.
const SECRET_NAMES: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "cookie",
    "authorization",
    "credential",
    "api_key",
    "api-key",
    "apikey",
    "private_key",
    "private-key",
    "session_id",
    "session-id",
    "sessionid",
];

/// The shortest run of letters and digits taken for an opaque token, key or digest.
const OPAQUE_RUN: usize = 24;

/// The first line of `text` that says anything, sanitized and at most [`MAX_REASON_CHARS`]
/// long; empty when there is none.
#[must_use]
pub fn failure_reason(text: &str) -> String {
    text.split(is_line_break)
        .map(sanitize_line)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
}

fn is_line_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Characters that show as nothing, or reorder what does show.
fn is_invisible(ch: char) -> bool {
    matches!(
        ch,
        '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}'
    )
}

fn sanitize_line(line: &str) -> String {
    // Removed before anything is matched, so they cannot split a name or a URL.
    let clean: String = line
        .chars()
        .filter(|ch| *ch == '\t' || !(ch.is_control() || is_invisible(*ch)))
        .collect();
    let (text, payload) = match clean.find(['{', '<']) {
        Some(at) => (&clean[..at], true),
        None => (clean.as_str(), false),
    };
    let mut out: Vec<String> = Vec::new();
    let mut words = text.split_whitespace().peekable();
    let mut ended = false;
    while let Some(word) = words.next() {
        let lower = word.to_ascii_lowercase();
        if names_a_secret(&lower, words.peek().copied()) {
            out.push(REDACTED.into());
            ended = true;
            break;
        }
        if lower.contains("javascript:") {
            out.push(PAYLOAD.into());
            ended = true;
            break;
        }
        out.push(if is_url(&lower) {
            URL.into()
        } else if has_userinfo(word) {
            REDACTED.into()
        } else {
            redact_opaque(word)
        });
    }
    if payload && !ended {
        out.push(PAYLOAD.into());
    }
    bounded(&out.join(" "))
}

/// Whether `word` (lowercase) starts a secret: a credential scheme, or a secret's name followed
/// by a separator (in the word, or opening the `next` one) or given as a flag.
fn names_a_secret(word: &str, next: Option<&str>) -> bool {
    if word.trim_matches(|ch: char| !ch.is_ascii_alphanumeric()) == "bearer" {
        return true;
    }
    SECRET_NAMES.iter().any(|name| {
        word.find(name).is_some_and(|at| {
            word.starts_with('-')
                || word[at + name.len()..].contains(['=', ':'])
                || next.is_some_and(|next| next.starts_with(['=', ':']))
        })
    })
}

fn is_url(word: &str) -> bool {
    let bare = word.trim_start_matches(|ch: char| !ch.is_ascii_alphanumeric());
    word.contains("://")
        || ["data:", "blob:", "mailto:"]
            .iter()
            .any(|scheme| bare.starts_with(scheme))
        // A query string without its scheme.
        || word
            .split_once('?')
            .is_some_and(|(_, query)| query.contains('='))
}

/// `user:password@host` without a scheme.
fn has_userinfo(word: &str) -> bool {
    word.split_once('@')
        .is_some_and(|(user, _)| user.contains(':'))
}

/// `word` with each long run that mixes letters and digits replaced: a token, key or digest.
fn redact_opaque(word: &str) -> String {
    let in_run = |ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-');
    let mut out = String::with_capacity(word.len());
    let mut rest = word;
    while !rest.is_empty() {
        let end = rest.find(|ch| !in_run(ch)).unwrap_or(rest.len());
        let (run, after) = rest.split_at(end);
        let opaque = run.len() >= OPAQUE_RUN
            && run.contains(|ch: char| ch.is_ascii_digit())
            && run.contains(|ch: char| ch.is_ascii_alphabetic());
        out.push_str(if opaque { REDACTED } else { run });
        let plain = after.find(in_run).unwrap_or(after.len());
        out.push_str(&after[..plain]);
        rest = &after[plain..];
    }
    out
}

fn bounded(text: &str) -> String {
    if text.chars().count() <= MAX_REASON_CHARS {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(MAX_REASON_CHARS - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_reasons_are_kept() {
        for reason in [
            "start CEF: CEF archive verification failed: Conn Web.bundle/Contents/Info.plist was modified",
            "another CEF host already holds /tmp/ns",
            "signed CDHash mismatch for Libraries/libvk_swiftshader.dylib (cache substitution detected)",
            "the pinned CEF runtime is not usable: CEF runtime is not installed (pass --install-if-missing to install it)",
        ] {
            assert_eq!(failure_reason(reason), reason);
        }
        assert_eq!(failure_reason(""), "");
        assert_eq!(failure_reason(" \n\t\r\n"), "");
    }

    #[test]
    fn only_the_first_line_is_kept_without_control_characters() {
        assert_eq!(
            failure_reason("\n\n  start\tfailed:\u{7}\u{1b} \u{202e}why\0  \nsecond\r\nthird"),
            "start failed: why"
        );
        assert_eq!(failure_reason("one\u{2028}two"), "one");
    }

    #[test]
    fn synthetic_secrets_urls_and_payloads_are_removed() {
        for (text, kept) in [
            (
                "fetch https://user:hunter2@example.test/x?sig=hunter2 failed",
                "fetch [url] failed",
            ),
            ("open (data:text/plain,hunter2) failed", "open [url] failed"),
            ("get example.test/x?sig=hunter2 failed", "get [url] failed"),
            (
                "proxy user:hunter2@example.test down",
                "proxy [redacted] down",
            ),
            ("denied Authorization: Basic hunter2", "denied [redacted]"),
            ("denied Bearer hunter2", "denied [redacted]"),
            ("got Cookie: a=hunter2; b=hunter2", "got [redacted]"),
            ("bad access_token=hunter2 here", "bad [redacted]"),
            ("bad password = hunter2", "bad [redacted]"),
            ("bad to\0ken=hunter2", "bad [redacted]"),
            ("bad --password hunter2", "bad [redacted]"),
            (
                "key synthetic0hunter2_0123456789abc refused",
                "key [redacted] refused",
            ),
            ("eval {\"a\":\"hunter2\"} threw", "eval [payload]"),
            ("page <script>hunter2()</script>", "page [payload]"),
            ("ran javascript:hunter2() twice", "ran [payload]"),
        ] {
            let reason = failure_reason(text);
            assert_eq!(reason, kept, "{text:?}");
            assert_eq!(failure_reason(&reason), reason, "stable when repeated");
        }
    }

    #[test]
    fn a_long_reason_is_bounded() {
        let reason = failure_reason(&"é ".repeat(MAX_REASON_CHARS));
        assert_eq!(reason.chars().count(), MAX_REASON_CHARS);
        assert!(reason.ends_with('…'));
    }
}
