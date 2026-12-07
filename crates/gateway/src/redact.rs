//! Redacts log text: first each stored environment value of the record, then the shared secret
//! patterns. Every log answer the Gateway gives goes through [`log_text`].
//!
//! Ported from Orbit's PHP Gateway, `App\Domain\Logs\LogRedactor` (`valuesFor`, `redact`,
//! `replaceCovered`); the old Rust has no counterpart.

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

/// The values to replace, longest first: each value of the given environments of eight bytes
/// or more, except the values of [`SETTING_KEYS`].
pub fn values<'a>(environments: impl IntoIterator<Item = &'a Map<String, Value>>) -> Vec<String> {
    let mut values: Vec<String> = environments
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
/// then the shared secret patterns for command output ([`orbit_redact::redact_credentials`]: URL credentials, bearer
/// and Authorization values, secret-named keys such as `APP_KEY`, PEM blocks, 64-digit hex credentials, terminal
/// escapes). The node does not redact a one-shot read.
pub fn log_text(text: &str, values: &[String]) -> String {
    orbit_redact::redact_credentials(&redact(text, values))
}

/// Sanitizes a JSON value for Activity properties and other safe views: replaces values of sensitive keys (while
/// preserving allowlisted public keys and numeric/bool/null metrics), redacts every value inside `environment` maps
/// (flagging invalid environment names), flags invalid property names, and redacts secret patterns in all strings.
///
/// Ported from Orbit's `sanitizer.rs` (`CommandActivityInputSanitizer`).
pub fn sanitize(value: &Value) -> Value {
    sanitize_at(value, None, "")
}

fn is_numeric_metric(key: &str, value: &Value) -> bool {
    match value {
        Value::Bool(_) | Value::Null => true,
        Value::Number(_) => orbit_redact::is_numeric_metric_key(key),
        _ => false,
    }
}

fn is_public_child_key(path: &str, value: &Value) -> bool {
    path == "child_phases.*.key"
        && value.as_str().is_some_and(|s| {
            let b = s.as_bytes();
            !b.is_empty()
                && b[0].is_ascii_alphanumeric()
                && b.iter()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b':' | b'-'))
        })
}

fn sanitize_at(value: &Value, key: Option<&str>, path: &str) -> Value {
    if !is_public_child_key(path, value)
        && key.is_some_and(|k| orbit_redact::is_sensitive_key(k) && !is_numeric_metric(k, value))
    {
        return Value::String(REDACTED.to_owned());
    }
    match value {
        Value::Object(map) => {
            if key.is_some_and(orbit_redact::is_environment_key) {
                let mut out = Map::with_capacity(map.len());
                for name in map.keys() {
                    let safe = if orbit_redact::is_valid_environment_name(name) {
                        name.clone()
                    } else {
                        orbit_redact::INVALID_ENVIRONMENT_NAME.to_owned()
                    };
                    out.insert(safe, Value::String(REDACTED.to_owned()));
                }
                return Value::Object(out);
            }
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if !orbit_redact::is_valid_property_name(k) {
                    out.insert(
                        orbit_redact::INVALID_PROPERTY_NAME.to_owned(),
                        Value::String(REDACTED.to_owned()),
                    );
                    continue;
                }
                let nested = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                out.insert(k.clone(), sanitize_at(v, Some(k), &nested));
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            if key.is_some_and(orbit_redact::is_environment_key) {
                if items.is_empty() {
                    return Value::Array(Vec::new());
                }
                let mut out = Map::new();
                out.insert(
                    orbit_redact::INVALID_ENVIRONMENT_NAME.to_owned(),
                    Value::String(REDACTED.to_owned()),
                );
                return Value::Object(out);
            }
            let nested = if path.is_empty() {
                "*".to_owned()
            } else {
                format!("{path}.*")
            };
            Value::Array(
                items
                    .iter()
                    .map(|item| sanitize_at(item, None, &nested))
                    .collect(),
            )
        }
        Value::String(s) => Value::String(orbit_redact::redact_text(s)),
        other => other.clone(),
    }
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

    #[test]
    fn sanitize_redacts_sensitive_keys_and_preserves_allowlisted_keys_and_metrics() {
        let input = json!({
            "event": "x",
            "apiKey": "abc",
            "HTTPToken": "xyz",
            "content_text": "raw secret body",
            "content_base64": "c2VjcmV0",
            "public_key": "ssh-ed25519 AAA",
            "wireguard_public_key": "wg-pub",
            "ssh_public_key": "ssh-pub",
            "host_key_fingerprint": "SHA256:abc",
            "idempotency_key": "req-1",
            "token_expires_at": "2026-12-08T00:00:00Z",
            "token_count": 3,
            "prompt_tokens": 42,
            "enabled_token": true,
            "nullable_secret": null,
            "child_phases": [{"key": "build:assets"}],
            "nested": {"password": "p", "url": "https://user:pw@host/x"},
            "note": "Bearer abcdefgh12345",
            "environment": {"A": "1", "9x": "2"},
            "bad\nkey": "leaked",
        });
        let out = sanitize(&input);
        assert_eq!(out["apiKey"], "[REDACTED]");
        assert_eq!(out["HTTPToken"], "[REDACTED]");
        assert_eq!(out["content_text"], "[REDACTED]");
        assert_eq!(out["content_base64"], "[REDACTED]");
        assert_eq!(out["public_key"], "ssh-ed25519 AAA");
        assert_eq!(out["wireguard_public_key"], "wg-pub");
        assert_eq!(out["ssh_public_key"], "ssh-pub");
        assert_eq!(out["host_key_fingerprint"], "SHA256:abc");
        assert_eq!(out["idempotency_key"], "req-1");
        assert_eq!(out["token_expires_at"], "2026-12-08T00:00:00Z");
        assert_eq!(out["token_count"], 3);
        assert_eq!(out["prompt_tokens"], 42);
        assert_eq!(out["enabled_token"], true);
        assert_eq!(out["nullable_secret"], Value::Null);
        assert_eq!(out["child_phases"][0]["key"], "build:assets");
        assert_eq!(out["nested"]["password"], "[REDACTED]");
        assert_eq!(out["nested"]["url"], "https://[REDACTED]@host/x");
        assert_eq!(out["note"], "Bearer [REDACTED]");
        assert_eq!(out["environment"]["A"], "[REDACTED]");
        assert_eq!(
            out["environment"]["[INVALID_ENVIRONMENT_NAME]"],
            "[REDACTED]"
        );
        assert_eq!(out["[INVALID_PROPERTY_NAME]"], "[REDACTED]");
        assert!(out.get("bad\nkey").is_none());
    }

    /// Secrets the record does not store are still found by their shape.
    #[test]
    fn log_text_always_runs_the_secret_patterns() {
        let log = "connect postgres://app:s3cretpass@db:5432/app\n\
                   Authorization: Bearer abcdefghijklmnop\n\
                   APP_KEY=base64:Zm9vYmFyYmF6cXV4\n\
                   plain line";
        let out = log_text(log, &[]);
        for secret in ["s3cretpass", "abcdefghijklmnop", "Zm9vYmFyYmF6cXV4"] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert!(out.contains("postgres://[REDACTED]@db:5432/app"), "{out}");
        assert!(out.contains("plain line"));
        let out = log_text("token is my-stored-value", &["my-stored-value".to_owned()]);
        assert_eq!(out, "token is [REDACTED]");
    }

    #[test]
    fn values_come_from_every_environment_given() {
        let a = json!({"DB_PASSWORD": "hunter2hunter2", "APP_ENV": "production"});
        let b = json!({"REVERB_APP_SECRET": "reverb-secret-1", "SAME": "hunter2hunter2"});
        assert_eq!(
            values([a.as_object().unwrap(), b.as_object().unwrap()]),
            vec!["reverb-secret-1".to_owned(), "hunter2hunter2".to_owned()]
        );
    }

    /// A real run: redacts the journal a real Process wrote (the agent's `real_systemd_process_env`
    /// proof) with the values of its Instance `.env`. `ORBIT_PROOF_LOG` and `ORBIT_PROOF_ENV`
    /// name the files.
    #[test]
    #[ignore = "reads the files of a real run"]
    fn redact_a_real_journal() {
        let log = std::fs::read_to_string(std::env::var("ORBIT_PROOF_LOG").unwrap()).unwrap();
        let env: Map<String, Value> =
            std::fs::read_to_string(std::env::var("ORBIT_PROOF_ENV").unwrap())
                .unwrap()
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_owned(), Value::from(v)))
                .collect();
        let out = log_text(&log, &values([&env]));
        println!("{out}");
        assert!(!out.contains("pg-proof-pass"), "{out}");
    }
}
