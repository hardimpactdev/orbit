//! Keeps an order's parameters out of what its node says about a failure.
//!
//! A failed action quotes whatever its command printed. That may be a bare password, or a part of one, escaped, wrapped or cut in
//! ways nobody can foresee. So nothing looks for values in such a text. An order whose parameters only name things keeps its
//! node's words. For every other order a failure keeps what the agent's own code decides ([`withhold`]): the error code, if it is
//! one of the agent's, and the typed evidence.

use orbit_proto::{ACTION_FAILED, ActionResult, action, is_action_code};
use serde_json::Value;

use crate::redact::REDACTED;

/// Parameters that name something, so an error may repeat them. Any other text in an order may be a secret.
const NAMES: &[&str] = &[
    "driver", "id", "kind", "mode", "name", "node", "package", "phase", "platform", "role",
    "roles", "runtime", "slug", "state", "status", "unit", "version",
];
const NAME_ENDINGS: &[&str] = &["_id", "_ids", "_name", "_names", "_slug", "_sha256"];
/// The other fields of typed evidence, the cleanup of a CI runner, whose texts the agent sets from its own words or such names.
const EVIDENCE: &[&str] = &["disposition", "image_alias", "image_fingerprint", "target"];
/// Orders whose type has room only for names and for the public releases of a macOS template. Their proof repeats the order.
const PUBLIC: &[&str] = &[
    action::PROVIDER_TEMPLATE_INSPECT,
    action::PROVIDER_TEMPLATE_REFRESH,
    action::PROVIDER_TEMPLATE_RECONCILE,
];

fn is_name(key: &str) -> bool {
    let key = orbit_redact::normalize_key(key);
    NAMES.contains(&key.as_str()) || NAME_ENDINGS.iter().any(|ending| key.ends_with(ending))
}

/// Whether the `params` of an order of `kind` may hold a secret: any text that is not under the key of a name, or anything at all under one that says so.
pub(super) fn holds_secrets(kind: &str, params: &Value) -> bool {
    !PUBLIC.contains(&kind) && holds(params, false, false)
}

fn holds(value: &Value, named: bool, secret: bool) -> bool {
    match value {
        Value::Object(members) => members.iter().any(|(key, value)| {
            let secret = secret
                || orbit_redact::is_sensitive_key(key)
                || orbit_redact::is_environment_key(key);
            holds(value, is_name(key), secret)
        }),
        Value::Array(items) => items.iter().any(|item| holds(item, named, secret)),
        Value::String(text) => !text.is_empty() && (secret || !named),
        Value::Number(_) => secret,
        Value::Bool(_) | Value::Null => false,
    }
}

/// Leaves of a failed `result` of the order `id` only what cannot quote a parameter.
pub(super) fn withhold(node: &str, id: &str, result: &mut ActionResult) {
    if result.ok {
        return;
    }
    let code = result.error_code.take().filter(|code| is_action_code(code));
    let code = code.unwrap_or_else(|| ACTION_FAILED.to_owned());
    // An error without a code of its own may still name one at its start.
    let named = result.error.take().and_then(|error| {
        let (named, _) = error.split_once(": ")?;
        is_action_code(named).then(|| named.to_owned())
    });
    let named = if code == ACTION_FAILED {
        named.unwrap_or_else(|| code.clone())
    } else {
        code.clone()
    };
    result.error = Some(format!(
        "{named}: node {node} did not carry out order {id}; its own words are left out, as they may quote the order's parameters"
    ));
    result.error_code = Some(code);
    result.failed_step = None;
    evidence(&mut result.output, false);
}

/// Leaves only the texts in `value` that name something, besides numbers and yes or no.
fn evidence(value: &mut Value, named: bool) {
    match value {
        Value::String(text) => {
            let word = text.len() <= 128 && !text.contains(char::is_whitespace);
            if !(named && word) {
                REDACTED.clone_into(text);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| evidence(item, named)),
        Value::Object(members) => members.iter_mut().for_each(|(key, value)| {
            let secret =
                orbit_redact::is_sensitive_key(key) || orbit_redact::is_environment_key(key);
            let known = is_name(key) || EVIDENCE.contains(&key.as_str());
            evidence(value, known && !secret);
        }),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The error code at the start of `text`, if it is one of the agent's.
pub(super) fn code_of(text: &str) -> &str {
    let code = text.split(':').next().unwrap_or_default();
    if is_action_code(code) {
        code
    } else {
        ACTION_FAILED
    }
}

#[cfg(test)]
mod tests {
    use orbit_proto::ActionError;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;

    #[test]
    fn an_order_holds_secrets_unless_it_only_names_things() {
        for plain in [
            json!({}),
            json!(null),
            json!({"role": "bus", "purge": false}),
            json!({"instance_id": 7, "name": "shop", "units": 3, "roles": ["database"], "digest_sha256": "ab"}),
            json!({"target": {"node": "mac", "name": "base"}, "password": null, "note": ""}),
        ] {
            assert!(!holds_secrets("x", &plain), "{plain}");
        }
        for secret in [
            json!({"password": "x"}),
            json!({"password": 4711}),
            json!({"environment": "PIN=1"}),
            json!({"environment": {"NAME": "x"}}),
            json!({"role": "bus", "bus": {"key": "x"}}),
            json!({"name": "shop", "command": "true"}),
            json!({"users": [{"name": "a", "rules": "x"}]}),
            json!("x"),
        ] {
            assert!(holds_secrets("x", &secret), "{secret}");
        }
    }

    /// However the node writes a value, and wherever.
    #[test]
    fn a_withheld_failure_shows_only_codes_and_evidence() {
        for said in [
            "pw",
            "true",
            "syn thetic",
            "c3ludGhldGlj",
            "syn\n  thetic",
            "…thetic",
        ] {
            for code in ["database.name_conflict", "database.syn", said] {
                let error = ActionError::coded(code, format!("refused {said}")).with_step(said);
                let mut result = ActionResult::failure(Uuid::nil(), error);
                result.output = json!({
                    "stdout": said, "note": said, "exit_code": 3, "timed_out": true, "nested": [{"any": [said]}],
                    "runner_name": "run-7", "disposition": "removed_and_absent", "cleanup_verified": true,
                });
                withhold("n1", "op.x.0", &mut result);
                let known = code == "database.name_conflict";
                let expected = if known { code } else { ACTION_FAILED };
                assert_eq!(result.error_code.as_deref(), Some(expected));
                let error = result.error.as_deref().unwrap();
                assert_eq!(
                    error,
                    format!(
                        "{expected}: node n1 did not carry out order op.x.0; its own words are left out, as they may quote the order's parameters"
                    )
                );
                assert_eq!(result.failed_step, None);
                assert_eq!(
                    result.output,
                    json!({
                        "stdout": REDACTED, "note": REDACTED, "exit_code": 3, "timed_out": true, "nested": [{"any": [REDACTED]}],
                        "runner_name": "run-7", "disposition": "removed_and_absent", "cleanup_verified": true,
                    })
                );
            }
        }
        // Not every error of an agent has a code, and callers read the one at its start.
        let mut result = ActionResult::failure(Uuid::nil(), "node.busy: refused syn");
        withhold("n1", "op.x.0", &mut result);
        assert_eq!(result.error_code.as_deref(), Some(ACTION_FAILED));
        assert!(
            result
                .error
                .unwrap()
                .starts_with("node.busy: node n1 did not")
        );

        // What callers read from a failure is all there.
        use orbit_proto::scaleset::{CleanupDisposition, CleanupEvidence, MacosCleanupEvidence};
        let linux = CleanupEvidence {
            run_id: "proof-1".into(),
            container_name: "orbit-ci-1".into(),
            runner_name: "run-7".into(),
            image_alias: "orbit-ci/base".into(),
            image_fingerprint: "ab".repeat(32),
            cleanup_verified: true,
            disposition: CleanupDisposition::RemovedAndAbsent,
        };
        let macos = MacosCleanupEvidence {
            run_id: "mac-1".into(),
            runner_name: "run-8".into(),
            cleanup_verified: true,
            disposition: CleanupDisposition::NotCreated,
        };
        let mut both = json!([linux, macos, {"target": "macos_native"}]);
        let before = both.clone();
        evidence(&mut both, false);
        assert_eq!(both, before);

        let mut fine = ActionResult::success(Uuid::nil(), json!({"output": "all of it"}));
        let before = fine.clone();
        withhold("n1", "op.x.0", &mut fine);
        assert_eq!(fine, before);
    }
}
