//! Shared validation rules for signed apt repositories.
//!
//! Ported from Orbit's `AptRepositoryRules`. Both the Gateway (`tool:apt-repository-add`) and the
//! agent (`tool.apt_repository_add`, `tool.converge`, `tool.install`, `tool.update`) validate
//! against this module so the Gateway refuses up front (`422 tool.repository_invalid`) everything
//! the agent would refuse.

/// Maximum byte length of a repository name (Orbit `AptRepositoryRules`: `max:63`).
pub const MAX_NAME_BYTES: usize = 63;

/// Maximum number of entries in `uris`, `suites`, `components`, or `architectures`.
pub const MAX_LIST_ITEMS: usize = 16;

/// Maximum byte length of a repository or signing-key HTTPS URL (Orbit `AptRepositoryRules`: `max:2048`).
pub const MAX_URL_BYTES: usize = 2048;

/// Maximum byte length of a suite or component token (`[A-Za-z0-9][A-Za-z0-9._-]{0,127}`).
pub const MAX_TOKEN_BYTES: usize = 128;

/// Maximum byte length of an architecture token (`[a-z0-9][a-z0-9-]{0,31}`).
pub const MAX_ARCHITECTURE_BYTES: usize = 32;

/// Maximum byte length of a repository auth login.
pub const MAX_AUTH_LOGIN_BYTES: usize = 255;

/// Maximum byte length of a repository auth password or token.
pub const MAX_AUTH_PASSWORD_BYTES: usize = 1024;

/// Repository names reserved by Orbit's own roles.
const RESERVED_NAMES: &[&str] = &["caddy", "php"];

/// Borrowed fields of an apt repository definition for validation without cloning.
#[derive(Clone, Copy)]
pub struct DefinitionFields<'a> {
    pub uris: &'a [String],
    pub suites: &'a [String],
    pub components: &'a [String],
    pub architectures: Option<&'a [String]>,
    pub signing_key_url: &'a str,
    pub signing_key_fingerprint: &'a str,
    pub auth: Option<(&'a str, &'a str)>,
}

/// Whether `name` is a valid apt repository name: lowercase words joined by `-`, at most
/// [`MAX_NAME_BYTES`] bytes, and not reserved (`caddy`, `php`).
#[must_use]
pub fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME_BYTES).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        && !RESERVED_NAMES.contains(&name)
}

/// Whether `url` is a valid `https://` URL without a login (`@` in host), query, fragment, quotes,
/// backslashes, whitespace, or control bytes, within [`MAX_URL_BYTES`].
#[must_use]
pub fn valid_https_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    url.len() <= MAX_URL_BYTES
        && !host.is_empty()
        && !host.contains('@')
        && !url
            .bytes()
            .any(|b| b <= b' ' || b == 127 || matches!(b, b'?' | b'#' | b'"' | b'\\'))
        && !url.chars().any(char::is_whitespace)
}

/// Whether `value` is a valid suite or component token.
#[must_use]
pub fn valid_suite_or_component(value: &str) -> bool {
    (1..=MAX_TOKEN_BYTES).contains(&value.len())
        && value.starts_with(|c: char| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// Whether `value` is a valid Debian architecture token.
#[must_use]
pub fn valid_architecture(value: &str) -> bool {
    (1..=MAX_ARCHITECTURE_BYTES).contains(&value.len())
        && value.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `fingerprint` is a 40- or 64-character uppercase hex primary key fingerprint.
#[must_use]
pub fn valid_fingerprint(fingerprint: &str) -> bool {
    matches!(fingerprint.len(), 40 | 64)
        && fingerprint
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
}

/// Whether an `apt_auth.conf` token (`login` or `password`) fits `max_bytes` and holds no spaces,
/// control characters, DEL, or Unicode whitespace.
fn valid_auth_token(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && !value.bytes().any(|b| b <= b' ' || b == 127)
        && !value.chars().any(char::is_whitespace)
}

/// Whether `login` and `password` are safe to write into `/etc/apt/auth.conf.d/*.conf`.
#[must_use]
pub fn valid_auth(login: &str, password: &str) -> bool {
    valid_auth_token(login, MAX_AUTH_LOGIN_BYTES)
        && valid_auth_token(password, MAX_AUTH_PASSWORD_BYTES)
}

fn valid_distinct_list(items: &[String], item_ok: impl Fn(&str) -> bool) -> bool {
    if items.is_empty() || items.len() > MAX_LIST_ITEMS || !items.iter().all(|i| item_ok(i)) {
        return false;
    }
    let mut seen: Vec<&str> = items.iter().map(String::as_str).collect();
    seen.sort_unstable();
    seen.dedup();
    seen.len() == items.len()
}

/// Validates an apt repository's definition fields.
///
/// # Errors
///
/// Returns the offending field name (`"uris"`, `"suites"`, `"components"`, `"architectures"`,
/// `"signing_key.url"`, `"signing_key.fingerprint"`, or `"auth"`), never echoing a value that may
/// be secret.
pub fn validate_definition(fields: DefinitionFields<'_>) -> Result<(), &'static str> {
    if !valid_distinct_list(fields.uris, valid_https_url) {
        return Err("uris");
    }
    if !valid_distinct_list(fields.suites, valid_suite_or_component) {
        return Err("suites");
    }
    if !valid_distinct_list(fields.components, valid_suite_or_component) {
        return Err("components");
    }
    if let Some(architectures) = fields.architectures
        && !valid_distinct_list(architectures, valid_architecture)
    {
        return Err("architectures");
    }
    if !valid_https_url(fields.signing_key_url) {
        return Err("signing_key.url");
    }
    if !valid_fingerprint(fields.signing_key_fingerprint) {
        return Err("signing_key.fingerprint");
    }
    if let Some((login, password)) = fields.auth
        && !valid_auth(login, password)
    {
        return Err("auth");
    }
    Ok(())
}

/// Validates a named apt repository (name and definition).
///
/// # Errors
///
/// Returns `"name"` or the offending definition field name.
pub fn validate_repository(name: &str, fields: DefinitionFields<'_>) -> Result<(), &'static str> {
    if !valid_name(name) {
        return Err("name");
    }
    validate_definition(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP40: &str = "0123456789ABCDEF0123456789ABCDEF01234567";
    const FP64: &str = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";

    fn valid_fields<'a>(
        uris: &'a [String],
        suites: &'a [String],
        components: &'a [String],
        architectures: Option<&'a [String]>,
        key_url: &'a str,
        fp: &'a str,
        auth: Option<(&'a str, &'a str)>,
    ) -> DefinitionFields<'a> {
        DefinitionFields {
            uris,
            suites,
            components,
            architectures,
            signing_key_url: key_url,
            signing_key_fingerprint: fp,
            auth,
        }
    }

    #[test]
    fn names_follow_orbit_rules() {
        for ok in ["github-cli", "a", "repo-1-2", &"a".repeat(63)] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            "caddy",
            "php",
            "Rex",
            "1repo",
            "-repo",
            "repo-",
            "repo--a",
            "../x",
            "a_b",
            &"a".repeat(64),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn urls_and_lists_follow_orbit_limits() {
        let uris_16: Vec<String> = (0..16)
            .map(|i| format!("https://apt-{i}.example.com/pkg"))
            .collect();
        let uris_17: Vec<String> = (0..17)
            .map(|i| format!("https://apt-{i}.example.com/pkg"))
            .collect();
        let long_ok = format!(
            "https://apt.example.com/{}",
            "a".repeat(2048 - "https://apt.example.com/".len())
        );
        let long_bad = format!("{long_ok}a");
        let suites = vec!["stable".to_owned()];
        let components = vec!["main".to_owned()];

        assert!(
            validate_repository(
                "github-cli",
                valid_fields(
                    &uris_16,
                    &suites,
                    &components,
                    None,
                    &long_ok,
                    FP64,
                    Some(("deploy", &"t".repeat(1024))),
                ),
            )
            .is_ok()
        );
        assert_eq!(
            validate_definition(valid_fields(
                &uris_17,
                &suites,
                &components,
                None,
                &long_ok,
                FP40,
                None,
            )),
            Err("uris")
        );
        for bad_url in [
            long_bad.as_str(),
            "http://apt.example.com/pkg",
            "https://user:pass@apt.example.com/pkg",
            "https://apt.example.com/a?q=1",
            "https://apt.example.com/a#frag",
            "https://apt.example.com/a\"b",
            "https://apt.example.com/a\\b",
            "https://apt.example.com/a b",
            "https://apt.example.com/a\x01b",
            "https://apt.example.com/a\x7fb",
            "https://",
            "https:///path",
        ] {
            assert!(!valid_https_url(bad_url), "{bad_url:?}");
        }
    }

    #[test]
    fn auth_enforces_lengths_and_netrc_safe_tokens() {
        assert!(valid_auth(&"u".repeat(255), &"p".repeat(1024)));
        assert!(valid_auth("deploy", &"t".repeat(600)));
        for (login, password) in [
            ("", "pass"),
            ("user", ""),
            (&"u".repeat(256), "pass"),
            ("user", &"p".repeat(1025)),
            ("user name", "pass"),
            ("user\tname", "pass"),
            ("user\x01", "pass"),
            ("user", "has space"),
            ("user", "has\ttab"),
            ("user", "has\nnewline"),
            ("user", "has\rcr"),
            ("user", "has\0nul"),
            ("user", "has\x1fctrl"),
            ("user", "has\x7fdel"),
            ("user", "has\u{00a0}nbsp"),
        ] {
            assert!(!valid_auth(login, password), "{login:?} / {password:?}");
        }
    }

    #[test]
    fn distinct_lists_and_optional_architectures() {
        let uris = vec!["https://apt.example.com/rex".to_owned()];
        let suites = vec!["stable".to_owned()];
        let components = vec!["main".to_owned()];
        let dup = vec!["stable".to_owned(), "stable".to_owned()];
        let empty: Vec<String> = Vec::new();
        let arch = vec!["amd64".to_owned(), "arm64".to_owned()];

        assert_eq!(
            validate_definition(valid_fields(
                &uris,
                &dup,
                &components,
                None,
                &uris[0],
                FP40,
                None,
            )),
            Err("suites")
        );
        assert_eq!(
            validate_definition(valid_fields(
                &uris,
                &suites,
                &components,
                Some(&empty),
                &uris[0],
                FP40,
                None,
            )),
            Err("architectures")
        );
        assert!(
            validate_definition(valid_fields(
                &uris,
                &suites,
                &components,
                Some(&arch),
                &uris[0],
                FP40,
                None,
            ))
            .is_ok()
        );
    }
}
