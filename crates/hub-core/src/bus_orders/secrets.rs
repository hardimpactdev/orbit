//! Keeps an order's parameters out of what its node says about a failure.
//!
//! A failed action quotes whatever its command printed, and that may be a bare password or `.env` value which no pattern
//! recognizes. The Hub knows the values it sent, so it takes them out of the text ([`Secrets::clean`]). An answer about an order
//! whose values it does not have, as when it only asks for the result, keeps its codes and evidence and no text
//! ([`withhold`]).

use std::collections::HashSet;
use std::ops::Range;

use ed25519_dalek::SigningKey;
use orbit_proto::ActionResult;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::redact::{REDACTED, SETTING_KEYS, redact_credentials};
use crate::validation::instance::render_value;

/// Parameters that name something and are no secret, so an error may repeat them. A parameter that is not here counts as one.
const NAMES: &[&str] = &[
    "action",
    "address",
    "arch",
    "branch",
    "calendar",
    "commit",
    "container",
    "database",
    "databases",
    "directory",
    "domain",
    "driver",
    "id",
    "kind",
    "locale",
    "manager",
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
    "test_database",
    "test_prefix",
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
/// A value from here on is taken out wherever it appears, and a shorter one only where it stands alone: it can be part of an
/// ordinary word.
const LONG: usize = 8;
/// A value that is no password counts from here on. A single character says nothing.
const SHORTEST: usize = 2;
/// Evidence keeps a shorter value that is no password: it repeats kinds, states and numbers.
const SHORTEST_EVIDENCE: usize = 4;
const SHORTEST_LINE: usize = 8;
/// Texts are cut to a length, which can leave a part of a secret. So many bytes of one that runs on without a space count as it.
const PART: usize = 8;
/// What a `.env` file says without telling anything.
const PLAIN: [&str; 3] = ["true", "false", "null"];
const FAILED: &str = orbit_proto::ACTION_FAILED;

/// How much a value of the parameters matters.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Nothing says that it is a secret, or it is a setting of the framework.
    Other,
    /// A value of an environment.
    Environment,
    /// A password, a token or a key.
    Password,
}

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

/// The kind of the environment variable `name`.
fn variable(name: &str) -> Kind {
    if SETTING_KEYS.contains(&name.to_ascii_uppercase().as_str()) {
        Kind::Other
    } else if orbit_redact::is_sensitive_key(name) {
        Kind::Password
    } else {
        Kind::Environment
    }
}

/// The variables in a text that may be a `.env` file, as `render_env` writes one: each name, the value as it is written, and as
/// phpdotenv reads it. A quoted value may go over lines.
fn entries(text: &str) -> Vec<(&str, &str, Zeroizing<String>)> {
    let mut entries = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let (line, after) = rest.split_once('\n').unwrap_or((rest, ""));
        rest = after;
        let line_at = line.as_ptr() as usize - text.as_ptr() as usize;
        let plain = line.trim_start();
        let named = plain
            .strip_prefix("export ")
            .unwrap_or(plain)
            .split_once('=');
        let Some((name, value)) =
            named.filter(|(name, _)| orbit_redact::is_valid_environment_name(name.trim()))
        else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim_start());
        let Some(quote) = value.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
            let value = value.split(" #").next().unwrap_or_default().trim();
            entries.push((name, value, Zeroizing::new(value.to_owned())));
            continue;
        };
        // From behind the quote to the next one that is not escaped, wherever that is.
        let start = line_at + (value.as_ptr() as usize - line.as_ptr() as usize) + 1;
        let mut read = Zeroizing::new(String::new());
        let mut end = text.len();
        let mut chars = text[start..].char_indices();
        while let Some((at, c)) = chars.next() {
            if c == quote {
                end = start + at;
                break;
            }
            if c != '\\' {
                read.push(c);
                continue;
            }
            match chars.next().map(|(_, c)| c) {
                Some('n') if quote == '"' => read.push('\n'),
                Some('r') if quote == '"' => read.push('\r'),
                Some('t') if quote == '"' => read.push('\t'),
                Some(c @ ('\\' | '$' | '"' | '\'')) => read.push(c),
                Some(c) => read.extend(['\\', c]),
                None => read.push('\\'),
            }
        }
        entries.push((name, &text[start..end], read));
        let after = text.get(end + 1..).unwrap_or_default();
        rest = after.split_once('\n').map_or("", |(_, next)| next);
    }
    entries
}

/// `text` with every `%41` read.
fn percent_decoded(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte == b'%' {
            let (hex, after) = after.split_at_checked(2)?;
            bytes.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            rest = after;
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

impl Secrets {
    pub(super) fn of(params: &Value) -> Self {
        let mut secrets = Self {
            all: Zeroizing::default(),
            known: Zeroizing::default(),
        };
        secrets.collect(params, Kind::Other);
        for values in [&mut secrets.all, &mut secrets.known] {
            values.sort();
            values.dedup();
        }
        secrets
    }

    fn collect(&mut self, value: &Value, kind: Kind) {
        match value {
            Value::Object(members) => {
                for (key, value) in members {
                    self.member(key, value, kind);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| self.collect(item, kind)),
            Value::String(text) => self.text(text, kind),
            Value::Number(number) if kind != Kind::Other => self.add(&number.to_string(), kind),
            Value::Number(_) | Value::Bool(_) | Value::Null => {}
        }
    }

    fn member(&mut self, key: &str, value: &Value, kind: Kind) {
        match kind {
            Kind::Password => self.collect(value, kind),
            // Only the names of variables.
            Kind::Environment if key == "merge" => {}
            Kind::Environment => self.collect(value, variable(key)),
            Kind::Other if orbit_redact::is_sensitive_key(key) => {
                self.collect(value, Kind::Password);
            }
            Kind::Other if orbit_redact::is_environment_key(key) => {
                self.collect(value, Kind::Environment);
            }
            // What is in a named thing has keys of its own.
            Kind::Other if is_name(key) => match value {
                Value::Object(_) => self.collect(value, kind),
                Value::Array(items) => items
                    .iter()
                    .filter(|item| item.is_object())
                    .for_each(|item| self.collect(item, kind)),
                _ => {}
            },
            Kind::Other => self.collect(value, kind),
        }
    }

    /// `text`, and each part of it that can appear alone.
    fn text(&mut self, text: &str, kind: Kind) {
        self.add(text, kind);
        self.lines(text, kind);
        for (name, written, read) in entries(text) {
            let kind = match (kind, variable(name)) {
                (Kind::Password, _) => Kind::Password,
                (_, kind) => kind,
            };
            for value in [written, &**read] {
                self.add(value, kind);
                self.lines(value, kind);
                self.login(value);
            }
        }
        self.login(text);
    }

    /// Each line of a text with more than one. A program shows them apart, or joined by something else.
    fn lines(&mut self, text: &str, kind: Kind) {
        if !text.trim().contains('\n') {
            return;
        }
        for line in text
            .lines()
            .filter(|line| line.trim().len() >= SHORTEST_LINE)
        {
            self.add(line, kind);
        }
    }

    /// The password in a URL, as it is written there and as it is read.
    fn login(&mut self, text: &str) {
        let login = text.split_once("://").and_then(|(_, rest)| {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            rest[..end].rsplit_once('@').map(|(login, _)| login)
        });
        if let Some((_, password)) = login.and_then(|login| login.split_once(':')) {
            self.add(password, Kind::Password);
            if let Some(read) = percent_decoded(password).map(Zeroizing::new) {
                self.add(&read, Kind::Password);
            }
        }
    }

    fn add(&mut self, value: &str, kind: Kind) {
        let value = value.trim();
        let shortest = if kind == Kind::Password { 1 } else { SHORTEST };
        if value.len() < shortest || PLAIN.contains(&value.to_ascii_lowercase().as_str()) {
            return;
        }
        // As a program prints it within JSON, and as a `.env` file holds it.
        let inner = |text: String| {
            let text = Zeroizing::new(text);
            let inner = text
                .strip_prefix('"')
                .and_then(|text| text.strip_suffix('"'));
            inner.map(|inner| Zeroizing::new(inner.to_owned()))
        };
        let quoted = inner(serde_json::to_string(value).unwrap_or_default());
        let rendered = inner(render_value(&Value::String(value.to_owned())));
        let forms = [quoted, rendered].into_iter().flatten();
        for value in
            std::iter::once(value).chain(forms.collect::<Vec<_>>().iter().map(|form| form.as_str()))
        {
            self.all.push(value.to_owned());
            let evident = kind == Kind::Password
                || kind == Kind::Environment && value.len() >= SHORTEST_EVIDENCE;
            if evident {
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

    /// Whether a node may have made `code` of a parameter. The agent's codes are fixed words, and a word that a name or a setting
    /// has too, such as `database`, tells nothing.
    fn makes(&self, code: &str) -> bool {
        let telling = |value: &str| {
            value.len() >= SHORTEST_EVIDENCE && value.bytes().any(|b| b.is_ascii_digit())
                || value.len() >= 12 && !value.contains('_')
        };
        self.all.iter().any(|value| value == code)
            || self
                .known
                .iter()
                .any(|value| telling(value) && !alone(code, value).is_empty())
    }

    /// Takes the values out of a failed `result`. A code that is one stays as it is, so whoever branches on it still can.
    pub(super) fn clean(&self, result: &mut ActionResult) {
        if result.ok {
            return;
        }
        if let Some(code) = &mut result.error_code
            && (!is_code(code) || self.makes(code))
        {
            FAILED.clone_into(code);
        }
        let code = result.error_code.as_deref().filter(|code| *code != FAILED);
        if let Some(error) = &mut result.error {
            // The text of an error starts with its code, also behind the name of a phase.
            let parts: Vec<String> = match code {
                Some(code) => error
                    .split(code)
                    .map(|part| self.hide(part, &self.all))
                    .collect(),
                None => vec![self.hide(error, &self.all)],
            };
            *error = redact_credentials(&parts.join(code.unwrap_or_default()));
        }
        if let Some(step) = &mut result.failed_step {
            *step = redact_credentials(&self.hide(step, &self.all));
        }
        each_text(&mut result.output, None, &|_, text| {
            self.hide(text, &self.known)
        });
    }

    /// `text` without `values`, and without a part of a secret that a cut left of it.
    fn hide(&self, text: &str, values: &[String]) -> String {
        let mut covered = Vec::new();
        for value in values {
            if value.len() >= LONG {
                covered.extend(
                    text.match_indices(value.as_str())
                        .map(|(at, _)| at..at + value.len()),
                );
            } else {
                covered.extend(alone(text, value));
            }
        }
        let runs_on = |value: &&String| {
            value.len() > PART && !value.contains(char::is_whitespace) && !value.contains("://")
        };
        let parts: HashSet<&[u8]> = self
            .known
            .iter()
            .filter(runs_on)
            .flat_map(|value| value.as_bytes().windows(PART))
            .collect();
        if !parts.is_empty() {
            for (at, part) in text.as_bytes().windows(PART).enumerate() {
                if parts.contains(part) {
                    covered.push(at..at + PART);
                }
            }
        }
        without(text, covered)
    }
}

/// Where `value` stands in `text` and is no part of a longer word.
fn alone(text: &str, value: &str) -> Vec<Range<usize>> {
    let word = |c: char| c.is_alphanumeric();
    let (first, last) = (value.starts_with(word), value.ends_with(word));
    text.match_indices(value)
        .map(|(at, _)| at..at + value.len())
        .filter(|at| {
            !(first && text[..at.start].ends_with(word) || last && text[at.end..].starts_with(word))
        })
        .collect()
}

/// `text` with one mark for each stretch that `covered` covers.
fn without(text: &str, mut covered: Vec<Range<usize>>) -> String {
    covered.sort_by_key(|range| range.start);
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    let mut covered = covered.into_iter().peekable();
    while let Some(mut range) = covered.next() {
        while let Some(next) = covered.next_if(|next| next.start <= range.end) {
            range.end = range.end.max(next.end);
        }
        // A part may begin or end within a character.
        while !text.is_char_boundary(range.start) {
            range.start -= 1;
        }
        while !text.is_char_boundary(range.end) {
            range.end += 1;
        }
        if range.start > at || at == 0 {
            out.push_str(&text[at..range.start.max(at)]);
            out.push_str(REDACTED);
        }
        at = at.max(range.end);
    }
    out.push_str(&text[at..]);
    out
}

/// Leaves of a failed `result` of the order `id` only what cannot quote a parameter: its code, and its evidence without
/// anything a command printed.
pub(super) fn withhold(node: &str, id: &str, result: &mut ActionResult) {
    if result.ok {
        return;
    }
    let code = result.error_code.take();
    // The agent's codes are words. One with a digit may be made of a value nobody can compare it with.
    let words = |code: &String| {
        is_code(code) && code.contains('.') && !code.bytes().any(|b| b.is_ascii_digit())
    };
    let code = code.filter(words);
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

    /// What `render_env` writes is not what a program prints, and what it prints may be cut.
    #[test]
    fn a_value_of_an_env_file_is_known_in_every_form() {
        let values = json!({
            "PIN": "4711", "SHORT": "ab7", "DOLLAR": "pa$$ word\\end", "QUOTED": "say \"syn\"",
            "LINES": "first secret line\nsecond secret line", "PLAIN": "synthetic-long-value-0123456789",
            "APP_NAME": "Synthetic", "URL": "mysql://u:p%40ss@db/x", "ON": "true",
        });
        let content = crate::validation::instance::render_env(values.as_object().unwrap());
        for params in [
            json!({"environment": content}),
            json!({"environment": {"content": content, "merge": ["PIN"]}}),
            json!({"file": content}),
            json!({"environment": values}),
        ] {
            let secrets = Secrets::of(&params);
            for said in [
                "4711",
                "ab7",
                "pa$$ word\\end",
                "pa\\$\\$ word\\\\end",
                "say \"syn\"",
                "say \\\"syn\\\"",
                "first secret line\nsecond secret line",
                "second secret line",
                "synthetic-long-value-0123456789",
                "Synthetic",
                "p%40ss",
                "p@ss",
            ] {
                let mut result = failed(&format!("PIN is true: <{said}>"));
                secrets.clean(&mut result);
                let error = result.error.unwrap();
                assert_eq!(
                    error, "instance.step_failed: PIN is true: <[REDACTED]>",
                    "{said}"
                );
            }
            for cut in ["…-value-0123456789 is bad", "bad: synthetic-long-va…"] {
                let mut result = failed(cut);
                secrets.clean(&mut result);
                let error = result.error.unwrap();
                assert!(error.contains("[REDACTED]"), "{error}");
                assert!(!error.contains("-va") && !error.contains("0123"), "{error}");
            }
        }
    }

    /// The codes are the agent's own words, also when a name or a setting of the order is one of them.
    #[test]
    fn a_code_stays_unless_a_secret_is_in_it() {
        let secrets = Secrets::of(&json!({
            "database": "data", "databases": ["data", "name_conflict"], "username": "conflict", "locale": "name",
            "rules": ["database", "conflict"], "root_password": "synthetic-77", "password": "database",
            "environment": "DB_CONNECTION=database\nQUEUE=name\nTOKEN=syntheticsecret\n",
        }));
        let code_of = |code: &str| {
            let error = ActionError::coded(code, "data is taken, not syntheticsecret");
            let mut result = ActionResult::failure(Uuid::nil(), error.in_phase("create"));
            secrets.clean(&mut result);
            assert!(!format!("{result:?}").contains("synthetic"), "{result:?}");
            let (code, error) = (result.error_code.unwrap(), result.error.unwrap());
            assert!(
                error.ends_with(": data is taken, not [REDACTED]"),
                "{error}"
            );
            (code, error)
        };
        for code in [
            "database.name_conflict",
            "database.owner_login_failed",
            "name.taken",
        ] {
            let (kept, error) = code_of(code);
            assert_eq!(kept, code);
            assert!(error.starts_with(&format!("create: {code}: ")), "{error}");
        }
        for code in [
            "synthetic-77",
            "database.synthetic-77",
            "database.syntheticsecret",
            "Not a code: syntheticsecret",
        ] {
            assert_eq!(code_of(code).0, FAILED);
        }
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
        for (code, kept) in [
            ("database.name_conflict", "database.name_conflict"),
            ("database.synthetic-77", FAILED),
            ("synthetic", FAILED),
        ] {
            result.error_code = Some(code.into());
            withhold("n1", "op.x.0", &mut result);
            assert_eq!(result.error_code.as_deref(), Some(kept));
            assert!(!format!("{result:?}").contains("synthetic"));
        }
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
