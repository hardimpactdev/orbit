//! Keeps an order's parameters out of what its node says about a failure.
//!
//! A failed action quotes whatever its command printed, and that may be a bare password or `.env` value which no pattern
//! recognizes. The Hub knows the values it sent, so it takes them out of the text ([`Secrets::clean`]). An answer about an order
//! whose values it does not have, as when it only asks for the result, keeps its codes and evidence and no text
//! ([`withhold`]).

use ed25519_dalek::SigningKey;
use orbit_proto::ActionResult;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::redact::{REDACTED, SETTING_KEYS, redact, redact_credentials};

/// Parameters that name something and are no secret, so an error may repeat them. A parameter that is not here counts as one.
const NAMES: &[&str] = &[
    "action",
    "arch",
    "branch",
    "calendar",
    "commit",
    "container",
    "directory",
    "domain",
    "driver",
    "id",
    "kind",
    "manager",
    "merge",
    "mode",
    "name",
    "network",
    "node",
    "package",
    "path",
    "phase",
    "platform",
    "port",
    "protocol",
    "role",
    "roles",
    "runtime",
    "slug",
    "state",
    "status",
    "unit",
    "username",
    "version",
    "working_directory",
];
const NAME_ENDINGS: &[&str] = &["_id", "_ids", "_name", "_names", "_slug", "_sha256"];
/// The fields of a result that hold what a command printed.
const PRINTED: &[&str] = &[
    "detail",
    "details",
    "error",
    "log",
    "message",
    "output",
    "output_tail",
    "reason",
    "stderr",
    "stdout",
];
/// A shorter value that is no password would blank ordinary words out of the text.
const SHORTEST: usize = 4;
const SHORTEST_LINE: usize = 8;
const FAILED: &str = "operation.failed";

/// The values of an order's parameters that no error may show.
pub(super) struct Secrets {
    /// Every value but the names, for free text.
    all: Zeroizing<Vec<String>>,
    /// Passwords, tokens and environment values, for the structured evidence of a failure, which may repeat the others.
    known: Zeroizing<Vec<String>>,
}

impl std::fmt::Debug for Secrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Secrets")
            .field("values", &self.all.len())
            .finish()
    }
}

fn is_name(key: &str) -> bool {
    let key = orbit_redact::normalize_key(key);
    NAMES.contains(&key.as_str()) || NAME_ENDINGS.iter().any(|ending| key.ends_with(ending))
}

fn is_setting(key: &str) -> bool {
    SETTING_KEYS.contains(&key.to_ascii_uppercase().as_str())
}

/// The name and the unquoted value of a line of a `.env` file.
fn assignment(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let (name, value) = line
        .strip_prefix("export ")
        .unwrap_or(line)
        .split_once('=')?;
    let value = value.trim();
    let quoted = |quote: char| value.strip_prefix(quote)?.strip_suffix(quote);
    orbit_redact::is_valid_environment_name(name)
        .then(|| (name, quoted('"').or_else(|| quoted('\'')).unwrap_or(value)))
}

impl Secrets {
    pub(super) fn of(params: &Value) -> Self {
        let mut secrets = Self {
            all: Zeroizing::default(),
            known: Zeroizing::default(),
        };
        secrets.collect(params, false, SHORTEST);
        for values in [&mut secrets.all, &mut secrets.known] {
            values.sort();
            values.dedup();
        }
        secrets
    }

    /// `known`: the value is under a key that says it is a secret. Then it counts from `shortest` bytes on.
    fn collect(&mut self, value: &Value, known: bool, shortest: usize) {
        match value {
            Value::Object(members) => {
                for (key, value) in members {
                    if key == "merge" || known && is_setting(key) {
                        continue;
                    }
                    if orbit_redact::is_sensitive_key(key) {
                        self.collect(value, true, 1);
                    } else if known || orbit_redact::is_environment_key(key) {
                        self.collect(value, true, shortest);
                    } else if !is_name(key) || value.is_object() {
                        self.collect(value, false, shortest);
                    } else if let Value::Array(items) = value {
                        for item in items.iter().filter(|item| item.is_object()) {
                            self.collect(item, false, shortest);
                        }
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.collect(item, known, shortest);
                }
            }
            Value::String(text) => self.text(text, known, shortest),
            Value::Number(number) if known => self.add(&number.to_string(), true, SHORTEST),
            Value::Number(_) | Value::Bool(_) | Value::Null => {}
        }
    }

    /// `text`, and each part of it that can appear alone.
    fn text(&mut self, text: &str, known: bool, shortest: usize) {
        self.add(text, known, shortest);
        self.add(text.trim(), known, shortest);
        for line in text.lines() {
            match assignment(line) {
                Some((name, value)) if !is_setting(name) => self.add(value, true, SHORTEST),
                Some(_) => {}
                None if line.trim() != text.trim() => self.add(line.trim(), known, SHORTEST_LINE),
                None => {}
            }
        }
        // The login in a URL.
        let login = text.split_once("://").and_then(|(_, rest)| {
            let (login, _) = rest.split_once('@')?;
            (!login.contains('/')).then_some(login)
        });
        if let Some((_, password)) = login.and_then(|login| login.split_once(':')) {
            self.add(password, true, 1);
        }
    }

    fn add(&mut self, value: &str, known: bool, shortest: usize) {
        if value.len() < shortest.max(1) {
            return;
        }
        // As a program prints it within JSON.
        let quoted = serde_json::to_string(value).unwrap_or_default();
        let escaped = quoted
            .get(1..quoted.len().saturating_sub(1))
            .unwrap_or_default();
        for value in [value, escaped] {
            if value.is_empty() {
                continue;
            }
            self.all.push(value.to_owned());
            if known {
                self.known.push(value.to_owned());
            }
        }
    }

    /// Tells later whether the Hub has the values an order was first sent with, and tells nobody without `key` anything.
    pub(super) fn digest(&self, key: &SigningKey) -> String {
        let mut digest = Sha256::new_with_prefix(b"orbit-bus-order-secrets:v1\0");
        digest.update(key.to_bytes());
        for value in &*self.all {
            digest.update((value.len() as u64).to_be_bytes());
            digest.update(value);
        }
        data_encoding::HEXLOWER.encode(&digest.finalize())
    }

    /// Takes the values out of a failed `result`. Its codes stay.
    pub(super) fn clean(&self, result: &mut ActionResult) {
        if result.ok {
            return;
        }
        let safe = |text: &str| redact_credentials(&redact(text, &self.all));
        for text in [&mut result.error, &mut result.failed_step]
            .into_iter()
            .flatten()
        {
            *text = safe(text);
        }
        if let Some(code) = &mut result.error_code
            && (!is_code(code) || safe(code) != *code)
        {
            FAILED.clone_into(code);
        }
        each_text(&mut result.output, None, &|_, text| {
            redact(text, &self.known)
        });
    }
}

/// Leaves of a failed `result` of the order `id` only what cannot quote a parameter: its code, and its evidence without
/// anything a command printed.
pub(super) fn withhold(node: &str, id: &str, result: &mut ActionResult) {
    if result.ok {
        return;
    }
    let code = result.error_code.take();
    let code = code.filter(|code| is_code(code) && code.contains('.'));
    let code = code.unwrap_or_else(|| FAILED.to_owned());
    result.error = Some(format!(
        "{code}: node {node} did not carry out order {id}; its own words are left out, as they may quote the order's parameters"
    ));
    result.error_code = Some(code);
    result.failed_step = None;
    each_text(&mut result.output, None, &|key, text| {
        let printed = key.is_some_and(|key| PRINTED.contains(&key));
        if printed || text.contains(char::is_whitespace) {
            REDACTED.to_owned()
        } else {
            redact_credentials(text)
        }
    });
}

/// Whether `text` looks like an error code.
pub(super) fn is_code(text: &str) -> bool {
    let part = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b);
    (1..=100).contains(&text.len()) && text.bytes().all(part)
}

/// Replaces every text in `value` with what `with` makes of it and the key it is under.
fn each_text(value: &mut Value, key: Option<&str>, with: &impl Fn(Option<&str>, &str) -> String) {
    match value {
        Value::String(text) => *text = with(key, text),
        Value::Array(items) => items.iter_mut().for_each(|item| each_text(item, key, with)),
        Value::Object(members) => members
            .iter_mut()
            .for_each(|(key, value)| each_text(value, Some(key), with)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use orbit_proto::ActionError;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;

    fn failed(error: &str) -> ActionResult {
        let error = ActionError::coded("instance.step_failed", error).with_step("config:cache");
        ActionResult::failure(Uuid::nil(), error)
    }

    #[test]
    fn a_failure_repeats_no_value_of_the_order_and_still_says_what_failed() {
        let params = json!({
            "instance_id": 7, "name": "shop", "branch": "main", "role": "app-dev",
            "password": "pw7", "command": ["deploy --with synthetic-argument"],
            "environment": {
                "content": "APP_ENV=production\nAPP_KEY=\"base64:synthetic-key\"\nexport MODE='synthetic-mode'\nN=ab\n",
                "merge": ["APP_KEY"],
            },
            "database": {"url": "postgres://shop:synthetic-login@10.0.0.4/shop"},
            "files": [{"path": "/etc/x", "content": "first synthetic line\nsay \"synthetic\""}],
        });
        let secrets = Secrets::of(&params);
        for secret in [
            "pw7",
            "deploy --with synthetic-argument",
            "base64:synthetic-key",
            "synthetic-mode",
            "synthetic-login",
            "first synthetic line",
            r#"say \"synthetic\""#,
        ] {
            let mut result = failed(&format!(
                "shop on main: rejected {secret}, APP_KEY is wrong"
            ));
            result.output = json!({"runner": "shop", "stderr": format!("bad {secret}")});
            secrets.clean(&mut result);
            let error = result.error.clone().unwrap();
            assert_eq!(
                error,
                "instance.step_failed: shop on main: rejected [REDACTED], APP_KEY is wrong"
            );
            assert_eq!(result.error_code.as_deref(), Some("instance.step_failed"));
            assert_eq!(result.failed_step.as_deref(), Some("config:cache"));
            assert_eq!(result.output["runner"], "shop");
        }
        let mut result = failed("x");
        result.output = json!({"stderr": "bad synthetic-mode"});
        secrets.clean(&mut result);
        assert_eq!(result.output, json!({"stderr": "bad [REDACTED]"}));
        result.error_code = Some("pw7".into());
        secrets.clean(&mut result);
        assert_eq!(result.error_code.as_deref(), Some(FAILED));
        assert!(!format!("{secrets:?}").contains("synthetic"));
    }

    #[test]
    fn a_failure_of_unknown_values_keeps_its_code_and_evidence_alone() {
        let mut result = failed("rejected synthetic-value");
        result.output = json!({
            "kind": "macos_native", "runner_name": "run-7", "slot_cleared": true, "pid": 3,
            "output_tail": "synthetic-value", "note": "rejected synthetic-value",
        });
        withhold("n1", "op.x.0", &mut result);
        assert!(!format!("{result:?}").contains("synthetic-value"));
        assert_eq!(result.error_code.as_deref(), Some("instance.step_failed"));
        assert_eq!(result.output["runner_name"], "run-7");
        assert_eq!(result.output["slot_cleared"], true);
        let mut fine = ActionResult::success(Uuid::nil(), json!({"output": "all of it"}));
        let before = fine.clone();
        withhold("n1", "op.x.0", &mut fine);
        assert_eq!(fine, before);
    }

    #[test]
    fn a_digest_tells_values_apart_and_needs_the_key() {
        let key = |byte| SigningKey::from_bytes(&[byte; 32]);
        let of = |params: Value, byte| Secrets::of(&params).digest(&key(byte));
        let first = of(json!({"password": "synthetic", "name": "a"}), 1);
        assert_eq!(first, of(json!({"password": "synthetic", "name": "b"}), 1));
        assert_ne!(first, of(json!({"password": "synthetic2", "name": "a"}), 1));
        assert_ne!(first, of(json!({"password": "synthetic", "name": "a"}), 2));
    }
}
