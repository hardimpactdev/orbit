//! The canonical forms of a Project's `external_domains` and `app_bundle_ids`.
//!
//! Annotation target resolution matches a captured hostname or bundle ID against these values
//! exactly, so each is stored in one canonical spelling and never as a pattern: no wildcard, no
//! suffix rule, and nothing beyond the bare identifier.

use super::domain::valid_dns_label;

/// The most values one Project declares in each list.
pub const MAX_TARGETS: usize = 100;

/// The canonical form of an external website hostname: ASCII-lowercased, at most 253 bytes, at least
/// two DNS labels and a top-level label that is not all digits, so an IP address is refused. A
/// scheme, credentials, port, path, query, fragment, wildcard, leading-dot suffix rule or trailing
/// dot is refused, as is a non-ASCII name: send its punycode (`xn--`) form.
pub fn canonical_external_domain(value: &str) -> Result<String, &'static str> {
    if let Some(problem) = locator_problem(value) {
        return Err(problem);
    }
    if value.starts_with('.') {
        return Err("must be an exact hostname, not a suffix rule");
    }
    if value.ends_with('.') {
        return Err("must not end with a dot");
    }
    if !value.is_ascii() {
        return Err("must be ASCII; send the punycode (xn--) form of an internationalized name");
    }
    let host = value.to_ascii_lowercase();
    if host.len() > 253 {
        return Err("must be at most 253 bytes");
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || !labels.iter().all(|label| valid_dns_label(label)) {
        return Err(
            "must be a hostname of at least two labels of letters, digits and inner hyphens",
        );
    }
    if labels
        .last()
        .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("must be a hostname, not an IP address");
    }
    Ok(host)
}

/// The canonical form of a native application's bundle ID: a reverse-DNS identifier of at least
/// two non-empty segments of ASCII letters, digits and hyphens, at most 255 bytes, lowercased
/// because bundle IDs are case-insensitive. A wildcard or anything beyond the identifier is refused.
pub fn canonical_app_bundle_id(value: &str) -> Result<String, &'static str> {
    if let Some(problem) = locator_problem(value) {
        return Err(problem);
    }
    if value.len() > 255 {
        return Err("must be at most 255 bytes");
    }
    let segments: Vec<&str> = value.split('.').collect();
    let valid = segments.len() >= 2
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    if !valid {
        return Err(
            "must be a reverse-DNS bundle ID of at least two dot-separated segments of letters, digits and hyphens",
        );
    }
    Ok(value.to_ascii_lowercase())
}

/// Why a value is a pattern or a locator rather than a bare identifier, if it is one.
fn locator_problem(value: &str) -> Option<&'static str> {
    if value.is_empty() {
        Some("must not be empty")
    } else if value.chars().any(char::is_whitespace) {
        Some("must not contain whitespace")
    } else if value.contains('*') {
        Some("must be exact; wildcards are not matched")
    } else if value.contains("://") {
        Some("must not include a scheme")
    } else if value.contains('@') {
        Some("must not include credentials")
    } else if value.contains('/') || value.contains('\\') {
        Some("must not include a path")
    } else if value.contains('?') {
        Some("must not include a query string")
    } else if value.contains('#') {
        Some("must not include a fragment")
    } else if value.contains(':') {
        Some("must not include a port")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_domains_are_exact_lowercase_hostnames() {
        for (value, canonical) in [
            ("example.com", "example.com"),
            ("Shop.Example.COM", "shop.example.com"),
            ("xn--bcher-kva.example", "xn--bcher-kva.example"),
            ("a-b.co", "a-b.co"),
        ] {
            assert_eq!(canonical_external_domain(value).as_deref(), Ok(canonical));
        }
        for value in [
            "",
            "example",
            "*.example.com",
            ".example.com",
            "example.com.",
            "https://example.com",
            "user:pass@example.com",
            "example.com:443",
            "example.com/path",
            "example.com?q=1",
            "example.com#top",
            " example.com",
            "bücher.example",
            "-bad.example.com",
            "bad_.example.com",
            "a..example.com",
            "10.0.0.1",
            &format!("{}.com", "a".repeat(64)),
            &format!("{}com", "abcdefghi.".repeat(26)),
        ] {
            assert!(canonical_external_domain(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn app_bundle_ids_are_lowercase_reverse_dns() {
        for (value, canonical) in [
            ("com.apple.Safari", "com.apple.safari"),
            ("dev.orbit.conn-desktop", "dev.orbit.conn-desktop"),
            ("com.example.App2", "com.example.app2"),
        ] {
            assert_eq!(canonical_app_bundle_id(value).as_deref(), Ok(canonical));
        }
        for value in [
            "",
            "safari",
            "com.apple.*",
            "com..apple",
            ".com.apple",
            "com.apple.",
            "com.apple safari",
            "com.apple/safari",
            "com.apple_safari.x",
            "https://com.apple",
            "user@com.apple",
            "com.apple:1",
            "com.apple?x",
            &format!("com.{}", "a".repeat(252)),
        ] {
            assert!(canonical_app_bundle_id(value).is_err(), "{value:?}");
        }
    }
}
