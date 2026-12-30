//! Failure text a provider may show the user, with secrets removed and the length capped:
//! `redactProviderFailureText` and `boundedText` in `packages/provider-core/src/server/
//! failure.ts`, which the upstream server applies to every `ProviderFailure` message and code.
//!
//! In order, as TS does:
//! 1. control characters other than tab and line breaks become spaces
//! 2. `http(s)://` URLs lose user info, query and fragment (unparsable: `[REDACTED_URL]`)
//! 3. `Bearer <x>` / `Basic <x>` (any whitespace between) become `<scheme> [REDACTED]`
//! 4. JSON-style `"<…credential word>": "<value>"` gets `[REDACTED]` as value
//! 5. `<…credential word>: value` / `=value` gets `[REDACTED]` as value
//! 6. `sk-` tokens of 16 or more characters become `[REDACTED]`
//! 7. the ends are trimmed
//!
//! Credential words: `access_token` (or `-`, or none), `api_key` (likewise), `authorization`,
//! `credential`, `password`, `secret`, `token`, matched at the end of a key, any case.
//! Hand-written: the upstream patterns use look-behind, which the `regex` crate lacks, and no
//! regex engine is in the build.

mod conversation;

pub use conversation::conversation;

/// `MAX_PROVIDER_FAILURE_MESSAGE_LENGTH`, in UTF-16 code units as JavaScript counts.
pub const MAX_MESSAGE_LENGTH: usize = 4_096;
/// `MAX_PROVIDER_FAILURE_CODE_LENGTH`.
pub const MAX_CODE_LENGTH: usize = 128;

const CREDENTIAL_WORDS: &[&str] = &[
    "access_token",
    "access-token",
    "accesstoken",
    "api_key",
    "api-key",
    "apikey",
    "authorization",
    "credential",
    "password",
    "secret",
    "token",
];

/// JavaScript `\w` without the `u`-flag extensions: ASCII letters, digits, `_`.
fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn is_key_char(c: char) -> bool {
    is_word(c) || c == '-'
}

/// JavaScript `\s`.
fn is_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn ends_with_credential_word(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    CREDENTIAL_WORDS.iter().any(|w| key.ends_with(w))
}

/// `redactProviderFailureText`.
pub fn redact(text: &str) -> String {
    let text = urls(&printable(text));
    let text = auth_schemes(&text);
    let text = json_credentials(&text);
    let text = key_value_credentials(&text);
    let text = sk_tokens(&text);
    text.trim_matches(is_space).to_owned()
}

/// Step 1.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| match c as u32 {
            0..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f => ' ',
            _ => c,
        })
        .collect()
}

/// `boundedText`: redacted, then cut to `max` UTF-16 units with `…` (never inside a
/// surrogate pair).
pub fn bounded(text: &str, max: usize) -> String {
    let redacted = redact(text);
    if redacted.encode_utf16().count() <= max {
        return redacted;
    }
    let budget = max.saturating_sub(1);
    let mut used = 0;
    let mut out = String::new();
    for c in redacted.chars() {
        let width = c.len_utf16();
        if used + width > budget {
            break;
        }
        used += width;
        out.push(c);
    }
    out.push('…');
    out
}

fn chars(text: &str) -> Vec<char> {
    text.chars().collect()
}

fn starts_with_ignore_case(chars: &[char], at: usize, word: &str) -> bool {
    let mut i = at;
    for w in word.chars() {
        match chars.get(i) {
            Some(c) if c.eq_ignore_ascii_case(&w) => i += 1,
            _ => return false,
        }
    }
    true
}

/// Step 2: `\bhttps?:\/\/[^\s<>"']+`, case-insensitive.
fn urls(text: &str) -> String {
    let c = chars(text);
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        let boundary = i == 0 || !is_word(c[i - 1]);
        let scheme = if starts_with_ignore_case(&c, i, "https://") {
            8
        } else if starts_with_ignore_case(&c, i, "http://") {
            7
        } else {
            0
        };
        if boundary && scheme > 0 {
            let mut end = i + scheme;
            while end < c.len() && !is_space(c[end]) && !matches!(c[end], '<' | '>' | '"' | '\'') {
                end += 1;
            }
            if end > i + scheme {
                let matched: String = c[i..end].iter().collect();
                out.push_str(&redact_url(&matched));
                i = end;
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// `redactUrl`: the URL without user info, query and fragment, as `URL.toString()` writes it;
/// trailing punctuation stays outside.
fn redact_url(matched: &str) -> String {
    let candidate = matched.trim_end_matches([')', ',', '.', ';', '!', '?']);
    let trailing = &matched[candidate.len()..];
    let Some((scheme, rest)) = candidate.split_once("://") else {
        return format!("[REDACTED_URL]{trailing}");
    };
    let scheme = scheme.to_ascii_lowercase();
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = match host_port.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((h, after)) => (
                format!("[{}]", h.to_ascii_lowercase()),
                after.strip_prefix(':'),
            ),
            None => return format!("[REDACTED_URL]{trailing}"),
        },
        None => match host_port.rsplit_once(':') {
            Some((h, p)) => (h.to_ascii_lowercase(), Some(p)),
            None => (host_port.to_ascii_lowercase(), None),
        },
    };
    let host_ok = !host.is_empty()
        && !host
            .chars()
            .any(|ch| is_space(ch) || matches!(ch, '%' | '<' | '>' | '^' | '|' | '"'));
    let default_port = if scheme == "http" { "80" } else { "443" };
    let port = match port {
        None | Some("") => String::new(),
        Some(p) => match p.parse::<u16>() {
            Ok(n) if n.to_string() == default_port => String::new(),
            Ok(n) => format!(":{n}"),
            Err(_) => return format!("[REDACTED_URL]{trailing}"),
        },
    };
    if !host_ok {
        return format!("[REDACTED_URL]{trailing}");
    }
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = tail[..path_end].replace('\\', "/");
    let path = if path.is_empty() {
        "/".to_owned()
    } else {
        path
    };
    format!("{scheme}://{host}{port}{path}{trailing}")
}

/// Step 3: `\b(Bearer|Basic)\s+[^\s,;]+`, case-insensitive → `$1 [REDACTED]`.
fn auth_schemes(text: &str) -> String {
    let c = chars(text);
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        let boundary = i == 0 || !is_word(c[i - 1]);
        let word = ["bearer", "basic"]
            .into_iter()
            .find(|w| boundary && starts_with_ignore_case(&c, i, w));
        if let Some(word) = word {
            let after = i + word.len();
            let mut j = after;
            while j < c.len() && is_space(c[j]) {
                j += 1;
            }
            let mut k = j;
            while k < c.len() && !is_space(c[k]) && !matches!(c[k], ',' | ';') {
                k += 1;
            }
            if j > after && k > j {
                out.extend(&c[i..after]);
                out.push_str(" [REDACTED]");
                i = k;
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// Step 4: `(["'][\w-]*WORD["']\s*:\s*["'])[^"']*(["'])` → `$1[REDACTED]$2`.
fn json_credentials(text: &str) -> String {
    let c = chars(text);
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        if matches!(c[i], '"' | '\'') {
            let mut k = i + 1;
            while k < c.len() && is_key_char(c[k]) {
                k += 1;
            }
            let key: String = c[i + 1..k].iter().collect();
            if ends_with_credential_word(&key) && matches!(c.get(k), Some('"' | '\'')) {
                let mut j = k + 1;
                while j < c.len() && is_space(c[j]) {
                    j += 1;
                }
                if c.get(j) == Some(&':') {
                    j += 1;
                    while j < c.len() && is_space(c[j]) {
                        j += 1;
                    }
                    if matches!(c.get(j), Some('"' | '\'')) {
                        let mut v = j + 1;
                        while v < c.len() && !matches!(c[v], '"' | '\'') {
                            v += 1;
                        }
                        if v < c.len() {
                            out.extend(&c[i..=j]);
                            out.push_str("[REDACTED]");
                            out.push(c[v]);
                            i = v + 1;
                            continue;
                        }
                    }
                }
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// Step 5: `((?<![\w-])[\w-]*WORD\b\s*[:=]\s*)("[^"]*"|'[^']*'|[^\s,;]+)` → `$1[REDACTED]`.
fn key_value_credentials(text: &str) -> String {
    let c = chars(text);
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        let starts_key = is_key_char(c[i]) && (i == 0 || !is_key_char(c[i - 1]));
        if starts_key {
            let mut k = i;
            while k < c.len() && is_key_char(c[k]) {
                k += 1;
            }
            let key: String = c[i..k].iter().collect();
            if ends_with_credential_word(&key) {
                let mut j = k;
                while j < c.len() && is_space(c[j]) {
                    j += 1;
                }
                if matches!(c.get(j), Some(':' | '=')) {
                    j += 1;
                    while j < c.len() && is_space(c[j]) {
                        j += 1;
                    }
                    let quoted = match c.get(j) {
                        Some(&q @ ('"' | '\'')) => {
                            let close = c[j + 1..].iter().position(|&x| x == q);
                            close.map(|p| j + 1 + p + 1)
                        }
                        _ => None,
                    };
                    let end = quoted.unwrap_or_else(|| {
                        let mut v = j;
                        while v < c.len() && !is_space(c[v]) && !matches!(c[v], ',' | ';') {
                            v += 1;
                        }
                        v
                    });
                    if end > j {
                        out.extend(&c[i..j]);
                        out.push_str("[REDACTED]");
                        i = end;
                        continue;
                    }
                }
            }
            // Not a credential key: copy the whole key so its tail is not tried again.
            out.extend(&c[i..k]);
            i = k;
            continue;
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

/// Step 6: `\bsk-[A-Za-z0-9_-]{16,}\b`.
fn sk_tokens(text: &str) -> String {
    let c = chars(text);
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        let boundary = i == 0 || !is_word(c[i - 1]);
        if boundary && c[i] == 's' && c.get(i + 1) == Some(&'k') && c.get(i + 2) == Some(&'-') {
            let mut k = i + 3;
            while k < c.len() && is_key_char(c[k]) {
                k += 1;
            }
            // The match must end on a word character (`\b`), so trailing hyphens stay.
            let mut end = k;
            while end > i + 3 && c[end - 1] == '-' {
                end -= 1;
            }
            if end - (i + 3) >= 16 {
                out.push_str("[REDACTED]");
                i = end;
                continue;
            }
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Conversation keeps its words.
    #[test]
    fn conversation_keeps_words() {
        for plain in [
            "the basic idea, and a basic understanding of JavaScript",
            "Basic JavaScript/TypeScript, basic HTML5 and CSS3, basic C++.",
            "a basic step-by-step plan, a basic key-value store, basic 2-factor auth",
            "basic **rules**, \"basic\" (basic) and basic `node.js`",
            "Basic auth, or Basic authentication, is what the header needs",
            "a basic One-line fix, the Basic Only mode, a basic getThreadProjection call",
            "`Secret`: a token with a `Debug`, `signing-key`: 32 random bytes",
            "- **Credential:** the instance's setting, __Token__: an id of the user",
            "the bearer of bad news, a bearer token, Bearer tokens and bearer auth",
            "send Bearer <token> or Bearer $TOKEN",
            "the token is 32 bytes, the password is wrong, my secret is patience",
            "tokens per second, a password-less login, the API key is missing",
            "see src/main.rs:42, commit 1dcb62f1fd32bf5b16262fecfb36f39f217158a9",
            "the id is 01a2c8e9-071d-75a7-ae11-7f9fb8327c3a and it is 10:30",
        ] {
            assert_eq!(conversation(plain), plain);
        }
    }

    /// A Basic value is masked for what it holds, however it looks and wherever it stands.
    #[test]
    fn conversation_loses_basic_credentials() {
        let encode = conn_support::base64::encode;
        let url_encode = conn_support::base64::url_encode;
        assert_eq!(encode(b"demo:pw"), "ZGVtbzpwdw==", "the reported value");
        for user in [
            "a",
            "me",
            "demo",
            "admin",
            "someone@example.test",
            "Jürgen",
            "",
        ] {
            for password in [
                "b",
                "pw",
                "pass",
                "hunter",
                "pä ss",
                "~~~???>>>",
                "a:b:c",
                "",
            ] {
                let pair = format!("{user}:{password}");
                for value in [encode(pair.as_bytes()), url_encode(pair.as_bytes())] {
                    for (before, after) in [
                        ("set the header to Basic ", " please"),
                        ("use basic ", ", then stop"),
                        ("curl -H \"x: BASIC ", "\" and go"),
                        ("it is `Basic ", "`."),
                    ] {
                        assert_eq!(
                            conversation(&format!("{before}{value}{after}")),
                            format!("{before}[REDACTED]{after}"),
                            "{pair}"
                        );
                    }
                }
            }
        }
        // Any user and password, from a fixed sequence.
        let mut seed = 88_172_645_463_325_252_u64;
        let mut next = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % below as u64).unwrap()
        };
        let letters: Vec<char> = "abcdefghijklmnopqrstuvwxyzABCXYZ019!@#$%-_ é"
            .chars()
            .collect();
        for _ in 0..3_000 {
            let mut word = |most: usize| -> String {
                let length = 1 + next(most);
                (0..length).map(|_| letters[next(letters.len())]).collect()
            };
            let pair = format!("{}:{}", word(10), word(12));
            for value in [encode(pair.as_bytes()), url_encode(pair.as_bytes())] {
                let shown = conversation(&format!("the header Basic {value} is"));
                assert_eq!(shown, "the header Basic [REDACTED] is", "{pair}");
            }
        }
        // Without the scheme next to it.
        for before in ["Basic auth with ", "the value is ", "basic: "] {
            let said = format!("{before}ZGVtbzpwdw== here");
            assert_eq!(conversation(&said), format!("{before}[REDACTED] here"));
        }
        // No user and password, but no word either.
        for value in [
            "dG9rZW4=",
            "c3ludGhldGlj0",
            "synthetic-secret",
            "a1b2c3d4e5",
        ] {
            let said = format!("send Basic {value} now");
            assert_eq!(conversation(&said), "send Basic [REDACTED] now");
        }
    }

    /// An assignment on the next line keeps its key and loses its value, whatever stands at the
    /// end of the line before it.
    #[test]
    fn conversation_keeps_the_keys_of_the_next_line() {
        let opaque = [
            "synthetic-secret",
            "syntheticopaquevalue",
            "Zx9synth_77.etic~A",
        ];
        let before = [
            "tokenType: Bearer",
            "token_type=bearer",
            "\"tokenType\": Bearer",
            "type: Basic",
            "scheme: Bearer # as usual",
            "Authorization: Bearer",
            "secret:",
            "password:",
        ];
        let keys = [
            "accessToken: ",
            "access_token: ",
            "\"accessToken\": ",
            "- clientSecret: ",
            "api_key = ",
            "ACCESS_TOKEN=",
            "password: ",
            "accessToken: \"",
        ];
        for value in opaque {
            for (first, key) in before.iter().flat_map(|b| keys.iter().map(move |k| (b, k))) {
                for (end, indent) in [
                    ("\n", ""),
                    ("\n", "  "),
                    ("\r\n", "\t"),
                    ("\r\n\r\n", "    "),
                ] {
                    let close = if key.ends_with('"') { "\"" } else { "" };
                    let text = format!(
                        "my config{end}{indent}{first}{end}{indent}{key}{value}{close}{end}{indent}region: west"
                    );
                    let shown = conversation(&text);
                    assert!(
                        !shown.contains(value),
                        "{first:?} {key:?} {end:?}: a value shows"
                    );
                    let mut expected = text.replace(value, "[REDACTED]");
                    if first.starts_with("Authorization") {
                        expected = expected.replace("Bearer", "[REDACTED]");
                    }
                    assert_eq!(shown, expected);
                }
            }
        }
        // Keys that name no credential stay with their values.
        let plain = "token_type: Bearer\r\nexpires_in: 3600\r\nscope: read\r\n";
        assert_eq!(conversation(plain), plain.trim_end());
        // A token on a line of its own is no key, nor is one with padding.
        for value in ["syntheticopaquevalue", "c3ludGhldGlj=", "c3ludGhldGlj=="] {
            for rest in ["", "\nregion: west", " and more"] {
                assert_eq!(
                    conversation(&format!("Bearer\n  {value}{rest}")),
                    format!("Bearer\n  [REDACTED]{rest}")
                );
            }
        }
        // On one line it is not clear which of the two is meant: neither shows.
        let shown = conversation("Bearer synthetic-secret: syntheticopaquevalue ok");
        assert!(!shown.contains("synthetic"), "{shown}");
        for list in ["secret:\n  - ", "accessToken:\r\n    ", "- password: "] {
            assert_eq!(
                conversation(&format!("{list}synthetic\nregion: west")),
                format!("{list}[REDACTED]\nregion: west")
            );
        }
        for scalar in ["|", ">-"] {
            assert_eq!(
                conversation(&format!("accessToken: {scalar}\n  synthetic\nregion: west")),
                format!("accessToken: {scalar}\n  [REDACTED]\nregion: west")
            );
        }
    }

    /// Base64 with one `=` behind it is a value, in quotes or brackets too, and no key.
    #[test]
    fn conversation_knows_padding_from_an_assignment() {
        let value = conn_support::base64::encode(&[b'x'; 32]);
        assert!(value.ends_with("g="), "one character of padding");
        for first in [
            "accessToken:",
            "tokenType: Bearer",
            "Bearer",
            "secret:",
            "password: # new",
        ] {
            for end in ["\n", "\r\n"] {
                for (open, close) in [
                    ("\"", "\""),
                    ("'", "'"),
                    ("`", "`"),
                    ("", ""),
                    ("(", ")"),
                    ("<b>", "</b>"),
                    ("\"", "\","),
                    ("\\\"", "\\\""),
                    ("- \"", "\""),
                    ("**", "**"),
                    ("_", "_"),
                ] {
                    let text = format!("{first}{end}  {open}{value}{close}{end}region: west");
                    let shown = conversation(&text);
                    assert!(!shown.contains("eHh4"), "{first:?} {open:?}: a value shows");
                    assert!(shown.starts_with(first) && shown.ends_with("region: west"));
                    if ["\"", "'", "`"].contains(&open) {
                        assert_eq!(shown, text.replace(&value, "[REDACTED]"));
                    }
                }
                // A key in quotes is still one.
                for key in [
                    "\"accessToken\": ",
                    "'accessToken' = ",
                    "**accessToken:** ",
                    "TOKEN=",
                ] {
                    for quote in ["\"", ""] {
                        let text = format!("{first}{end}  {key}{quote}{value}{quote}{end}x: y");
                        assert_eq!(conversation(&text), text.replace(&value, "[REDACTED]"));
                    }
                }
            }
        }
    }

    /// Whatever its label looks like and whatever is noted beside it, a value that is given to
    /// the name of a credential does not show. The label and the note do.
    #[test]
    fn conversation_loses_labelled_values() {
        let value = conn_support::base64::encode(&[b'x'; 32]);
        let values = [
            "synthetic-secret",
            "syntheticopaquevalue",
            "Synthetic_9.x~y",
            "SYNTHETIC",
            &value,
            "a/synthetic+b==",
        ];
        let labels = [
            "Token:",
            "**Token**:",
            "**Token:**",
            "__Token__:",
            "_Token:_",
            "`Token`:",
            "`token:`",
            "\"token\":",
            "'token' :",
            "token =",
            "Token (staging):",
            "**API key** (old):",
            "* **Access key**:",
            "| secret:",
            "ACCESS_TOKEN=",
            "client-secret :=",
            "Password is:",
        ];
        let notes = [
            "",
            " (staging)",
            " for staging",
            " staging",
            " # staging",
            " - staging",
            ", staging",
            "; staging",
            " | staging |",
            " // it is old",
            " [staging]",
            " \u{2014} staging",
            " a b c",
        ];
        for before in [
            "",
            "see ",
            "tokenType: Bearer\n",
            "secret:\r\n  ",
            "a **note**: ",
        ] {
            for label in labels {
                for join in [" ", "\n  ", "\r\n\t"] {
                    for quote in ["", "\"", "'", "`"] {
                        for note in notes {
                            for value in values {
                                let text =
                                    format!("{before}{label}{join}{quote}{value}{quote}{note}");
                                let shown = conversation(&text);
                                assert_eq!(
                                    shown,
                                    text.replace(value, "[REDACTED]").trim_end(),
                                    "{before:?} {label:?} {join:?} {quote:?} {note:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// The same behind "Bearer", on its line or the next.
    #[test]
    fn conversation_loses_bearer_values() {
        let value = conn_support::base64::encode(&[b'x'; 32]);
        for before in ["", "type: ", "Authorization: ", "send "] {
            for scheme in ["Bearer", "bearer"] {
                for gap in [" ", "\n", "\r\n  ", "\n\n\t", "\n  - "] {
                    for (open, close) in [
                        ("", ""),
                        ("\"", "\""),
                        ("'", "'"),
                        ("`", "`"),
                        ("(", ")"),
                        ("**", "**"),
                        ("<", ">"),
                    ] {
                        for note in [
                            "",
                            " (staging)",
                            " # staging",
                            ".",
                            ", ok",
                            " ok",
                            "\nregion: west",
                        ] {
                            for value in ["synthetic-secret", "syntheticopaquevalue", &value] {
                                let text =
                                    format!("{before}{scheme}{gap}{open}{value}{close}{note}");
                                let shown = conversation(&text);
                                assert!(
                                    !shown.contains(value),
                                    "{before:?} {gap:?} {open:?} {note:?}: a value shows"
                                );
                                assert!(shown.ends_with(note.trim_end_matches('.')));
                            }
                        }
                    }
                }
            }
        }
    }

    /// The matrix that the seed of a call, emitted speech and stored speech are tested with too.
    #[test]
    fn conversation_matrix() {
        let matrix: serde_json::Value =
            serde_json::from_str(include_str!("../testdata/conversation.json")).unwrap();
        let cases = matrix["cases"].as_array().unwrap();
        let mut wrong = Vec::new();
        for case in cases {
            let shown = conversation(case[0].as_str().unwrap());
            if shown != case[1] {
                wrong.push(format!("{shown:?}\n  not {}", case[1]));
            }
            assert_eq!(conversation(&shown), shown, "read again");
        }
        assert!(
            wrong.is_empty(),
            "{} of {} (all values are synthetic):\n{}",
            wrong.len(),
            cases.len(),
            wrong.join("\n")
        );
    }

    /// What is stored without its credentials is read again for the next call.
    #[test]
    fn conversation_leaves_its_own_marks() {
        for text in [
            "send Bearer synthetic now, or Basic ZGVtbzpwdw== then",
            "Authorization: Bearer synthetic",
            "{\"api_key\": \"synthetic\", \"token\": 'synthetic'}",
            "the password is synthetic1. API key: synthetic!",
            "tokenType: Bearer\n  accessToken: synthetic",
            "type=Bearer client-secret: synthetic",
            "send Bearer \"synthetic\" or `Bearer synthetic`: ok",
            "Bearer\ntoken:synthetic, password: 'synthetic one'",
        ] {
            let once = conversation(text);
            assert!(!once.contains("synthetic"), "{once}");
            assert_eq!(conversation(&once), once);
        }
    }

    /// The other forms that a credential is quoted in.
    #[test]
    fn conversation_loses_other_credentials() {
        let key = format!(
            "-----BEGIN {0}-----\nc3lu\ndGhl\n-----END {0}-----",
            "PRIVATE KEY"
        );
        for (said, shown) in [
            (
                "use api_key=synthetic-key for it",
                "use api_key=[REDACTED] for it",
            ),
            ("the API key: synthetic now", "the API key: [REDACTED] now"),
            (
                "AWS_SECRET_ACCESS_KEY=synthetic now",
                "AWS_SECRET_ACCESS_KEY=[REDACTED] now",
            ),
            ("passwd: synthetic, ok", "passwd: [REDACTED], ok"),
            (
                "password: \"synthetic's one\" ok",
                "password: \"[REDACTED]\" ok",
            ),
            (
                "password = 'synthetic \"one\"' ok",
                "password = '[REDACTED]' ok",
            ),
            ("token := synthetic now", "token := [REDACTED] now"),
            ("`secret`:synthetic", "`secret`:[REDACTED]"),
            ("**Token**: synthetic\nok", "**Token**: [REDACTED]\nok"),
            ("token => 'synthetic' now", "token => '[REDACTED]' now"),
            ("Basic synthetic:pw now", "Basic [REDACTED] now"),
            (
                "Bearer\naccessToken:synthetic",
                "Bearer\naccessToken:[REDACTED]",
            ),
            (
                "{\"api key\": \"synthetic\"}",
                "{\"api key\": \"[REDACTED]\"}",
            ),
            (
                "the password is synthetic1 ok",
                "the password is [REDACTED] ok",
            ),
            ("my API key is synthetic-1a.", "my API key is [REDACTED]."),
            ("send Bearer synthetic now", "send Bearer [REDACTED] now"),
            (
                "send Bearer synthetic-secret now",
                "send Bearer [REDACTED] now",
            ),
            ("`Bearer synthetic0123456789`", "`Bearer [REDACTED]`"),
            (
                "Authorization: Bearer synthetic then",
                "Authorization: [REDACTED] [REDACTED] then",
            ),
            ("it is sk-synthetic0123456789 ok", "it is [REDACTED] ok"),
            ("it is ghp_synthetic0123456789 ok", "it is [REDACTED] ok"),
            ("(github_pat_synthetic0123456789)", "([REDACTED])"),
            ("it is AKIASYNTHETIC0123456 ok", "it is [REDACTED] ok"),
            (
                "it is eyJhbGciOiJub25lIn0.eyJzdWIiOiJ4In0.c3lu ok",
                "it is [REDACTED] ok",
            ),
            (
                "clone https://me:synthetic@example.test/x now",
                "clone https://example.test/x now",
            ),
            (&format!("here: {key} done"), "here: [REDACTED] done"),
        ] {
            assert_eq!(conversation(said), shown);
        }
        // One that is cut off is no less a key.
        assert_eq!(conversation(&key[..40]), "[REDACTED]");
    }

    /// `failure.test.ts`: "redacts credentials and URL secrets from provider failures".
    #[test]
    fn redacts_credentials_and_url_secrets() {
        let message = bounded(
            r#"request failed: Authorization: Bearer bearer-secret https://user:pass@example.test/path?access_token=url-secret#fragment {"token":"json-secret"} api_key=key-secret sk-abcdefghijklmnop"#,
            MAX_MESSAGE_LENGTH,
        );
        assert!(message.contains("[REDACTED]"));
        assert!(message.contains("https://example.test/path"), "{message}");
        for secret in [
            "bearer-secret",
            "user:pass",
            "url-secret",
            "json-secret",
            "key-secret",
            "sk-abcdefghijklmnop",
        ] {
            assert!(!message.contains(secret), "{secret} in {message}");
        }
        assert_eq!(
            bounded("provider_rejected", MAX_CODE_LENGTH),
            "provider_rejected"
        );
    }

    /// "redacts credentials whose key names end in a credential word".
    #[test]
    fn redacts_keys_ending_in_a_credential_word() {
        assert_eq!(
            bounded(r#"{"refresh_token":"code value"}"#, MAX_CODE_LENGTH),
            r#"{"refresh_token":"[REDACTED]"}"#
        );
        assert_eq!(
            bounded(
                r#"oauth refresh failed: client_secret=client-value refresh_token=refresh-value {"client_secret":"json-value"} clientSecret: camel-value X-Auth-Token: header-value max_tokens=4096"#,
                MAX_MESSAGE_LENGTH
            ),
            r#"oauth refresh failed: client_secret=[REDACTED] refresh_token=[REDACTED] {"client_secret":"[REDACTED]"} clientSecret: [REDACTED] X-Auth-Token: [REDACTED] max_tokens=4096"#
        );
    }

    /// "does not split a surrogate pair at the truncation boundary".
    #[test]
    fn never_cuts_inside_a_surrogate_pair() {
        let text = format!("{}🚀tail", "a".repeat(MAX_MESSAGE_LENGTH - 2));
        let message = bounded(&text, MAX_MESSAGE_LENGTH);
        assert_eq!(message.encode_utf16().count(), MAX_MESSAGE_LENGTH - 1);
        assert!(message.ends_with('…'));
        assert!(!message.contains('🚀'));
    }

    #[test]
    fn other_forms() {
        assert_eq!(
            redact("Basic\t\tYWxhZGRpbjpvcGVu, next"),
            "Basic [REDACTED], next"
        );
        assert_eq!(redact("see https://x.test/a?b=c."), "see https://x.test/a.");
        assert_eq!(redact("HTTP://Host.Test:80"), "http://host.test/");
        assert_eq!(redact("password='a b' ok"), "password=[REDACTED] ok");
        assert_eq!(redact("bell\u{7}x\n"), "bell x");
        assert_eq!(redact("sk-short ok"), "sk-short ok");
        assert_eq!(redact("tokens: 5"), "tokens: 5");
    }
}
