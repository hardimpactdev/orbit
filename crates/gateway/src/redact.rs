//! Redacts a record's stored environment values out of log text.
//!
//! Ported from Orbit's PHP Gateway, `App\Domain\Logs\LogRedactor` (`valuesFor`,
//! `replaceCovered`); the old Rust has no counterpart. The secret-pattern pass that follows it
//! there comes with the shared redaction crate.

use serde_json::{Map, Value};

pub const REDACTED: &str = "[REDACTED]";

/// A shorter value would blank ordinary words, such as `true` or `local`, out of the log.
const SHORTEST_VALUE: usize = 8;

/// Keys whose values are Laravel settings, not secrets. Each is named in full: a pattern such
/// as `LOG_*` would also skip `LOG_SLACK_WEBHOOK_URL`, which holds a secret.
const SETTING_KEYS: &[&str] = &[
    "APP_ENV",
    "APP_NAME",
    "APP_DEBUG",
    "APP_LOCALE",
    "APP_FALLBACK_LOCALE",
    "APP_FAKER_LOCALE",
    "APP_TIMEZONE",
    "APP_MAINTENANCE_DRIVER",
    "APP_MAINTENANCE_STORE",
    "BCRYPT_ROUNDS",
    "LOG_CHANNEL",
    "LOG_STACK",
    "LOG_LEVEL",
    "LOG_DEPRECATIONS_CHANNEL",
    "DB_CONNECTION",
    "DB_PORT",
    "SESSION_DRIVER",
    "SESSION_LIFETIME",
    "SESSION_ENCRYPT",
    "BROADCAST_CONNECTION",
    "FILESYSTEM_DISK",
    "QUEUE_CONNECTION",
    "CACHE_STORE",
    "CACHE_DRIVER",
    "MAIL_MAILER",
    "MAIL_PORT",
    "MAIL_ENCRYPTION",
];

/// The values to replace, longest first: each environment value of eight bytes or more,
/// except the values of [`SETTING_KEYS`].
pub fn values(environment: Option<&Map<String, Value>>) -> Vec<String> {
    let mut values: Vec<String> = environment
        .into_iter()
        .flatten()
        .filter(|(k, _)| !SETTING_KEYS.contains(&k.to_ascii_uppercase().as_str()))
        .filter_map(|(_, v)| v.as_str())
        .filter(|v| v.len() >= SHORTEST_VALUE)
        .map(str::to_owned)
        .collect();
    values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values.dedup();
    values
}

/// What every log answer goes through before it leaves the Gateway, as Orbit's `LogRedactor` does: the stored values,
/// then the shared secret patterns (`orbit-redact`: URL credentials, bearer and Authorization values, secret-named
/// keys, PEM blocks). The node does not redact a one-shot read.
pub fn log_text(text: &str, values: &[String]) -> String {
    orbit_redact::redact_text(&redact(text, values))
}

/// Replaces the union of every occurrence of every value with one marker per covered range.
/// Replacing value by value would leave the rest of an overlapping value, and could match a
/// value inside an inserted marker.
pub fn redact(text: &str, values: &[String]) -> String {
    // ends[start] = the furthest end of a value that starts at byte `start`.
    let mut ends: std::collections::BTreeMap<usize, usize> = Default::default();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_text_redacts_stored_values_and_secret_patterns() {
        let values = vec!["stored-secret-1".to_owned()];
        let text = "a stored-secret-1 b\nAuthorization: Bearer abcdefgh12345678\nDB_PASSWORD=hunter2 https://u:p@host/x";
        let out = log_text(text, &values);
        for leaked in ["stored-secret-1", "abcdefgh12345678", "hunter2", "u:p@"] {
            assert!(!out.contains(leaked), "{leaked}: {out}");
        }
        assert!(out.contains("[REDACTED]"));
    }
    use serde_json::json;

    #[test]
    fn values_skip_short_values_and_settings_longest_first() {
        let env = json!({
            "DB_PASSWORD": "hunter2hunter2",
            "TOKEN": "abcdefgh",
            "SHORT": "true",
            "APP_ENV": "production",
            "app_name": "my-application",
            "OTHER": "abcdefgh",
        });
        assert_eq!(
            values(env.as_object()),
            vec!["hunter2hunter2".to_owned(), "abcdefgh".to_owned()]
        );
        assert!(values(None).is_empty());
    }

    #[test]
    fn overlapping_values_become_one_marker() {
        let values = vec!["abcdefgh".to_owned(), "fghijk".to_owned()];
        assert_eq!(redact("x abcdefghijk y", &values), "x [REDACTED] y");
        assert_eq!(
            redact("abcdefgh and fghijk", &values),
            "[REDACTED] and [REDACTED]"
        );
        assert_eq!(redact("nothing here", &values), "nothing here");
        // A marker never gets matched again.
        let values = vec!["REDACTED".to_owned()];
        assert_eq!(redact("REDACTED", &values), "[REDACTED]");
    }

    #[test]
    fn multibyte_text_around_values_stays_whole() {
        let values = vec!["sécret-value".to_owned()];
        assert_eq!(redact("é sécret-value é", &values), "é [REDACTED] é");
    }
}
