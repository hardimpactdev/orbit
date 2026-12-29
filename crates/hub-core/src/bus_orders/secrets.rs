//! Keeps an order's parameters out of what its node says about a failure.
//!
//! A failed action quotes whatever its command printed. That may be a bare password, or a part of one, escaped, wrapped or cut in
//! ways nobody can foresee. So nothing looks for values in such a text. An order whose parameters only name things keeps its
//! node's words. For every other order a failure keeps what the agent's own code decides ([`withhold`]): the error code and the
//! failed step, if they are of the agent's own, and the typed evidence. The output of an `instance.exec` is what its caller asked
//! for, so it stays, with credentials redacted as the agent did already.

use orbit_proto::instance_exec::{Executed, failure_text};
use orbit_proto::{ACTION_FAILED, ActionResult, action, is_action_code, is_action_step};
use serde_json::Value;

use crate::redact::{REDACTED, redact_credentials};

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

/// Leaves of a failed `result` of the order `id` of `kind` only what cannot quote a parameter.
///
/// The text begins as the agent began it, with the step and the code, as callers read both there: a code that a step wraps is only
/// in the text.
pub(super) fn withhold(node: &str, id: &str, kind: &str, result: &mut ActionResult) {
    if result.ok {
        return;
    }
    let code = result.error_code.take().filter(|code| is_action_code(code));
    let code = code.unwrap_or_else(|| ACTION_FAILED.to_owned());
    result.failed_step.take_if(|step| !is_action_step(step));
    let step = result.failed_step.as_deref();
    let said = result.error.take().unwrap_or_default();
    let (at, said) = match step.and_then(|step| said.strip_prefix(step)?.strip_prefix(": ")) {
        Some(behind) => (
            step.map(|step| format!("{step}: ")).unwrap_or_default(),
            behind,
        ),
        None => (String::new(), said.as_str()),
    };
    let named = said.split_once(": ").map(|(named, _)| named);
    let named = named.filter(|named| code == ACTION_FAILED && is_action_code(named));
    let named = named.unwrap_or(&code);
    let executed = if kind == action::INSTANCE_EXEC {
        executed(&result.output)
    } else {
        None
    };
    let timed_out = executed.as_ref().map(|executed| executed.timed_out);
    let text = Some(kind).filter(|kind| *kind == action::INSTANCE_EXEC);
    let text = text.and_then(|_| failure_text(&code, step, timed_out));
    result.error = Some(match text {
        Some(text) => format!("{named}: {text}"),
        None => format!(
            "{at}{named}: node {node} did not carry out order {id}; its own words are left out, as they may quote the order's parameters"
        ),
    });
    result.error_code = Some(code);
    match executed {
        Some(executed) => result.output = serde_json::json!(executed),
        None => evidence(&mut result.output, false),
    }
}

/// How a command ended, with its output, if `output` says so. Anything beside that goes.
fn executed(output: &Value) -> Option<Executed> {
    let fields = [
        "exit_code",
        "timed_out",
        "stdout",
        "stderr",
        "truncated",
        "duration_ms",
    ];
    let known = fields.map(|field| {
        (
            field.to_owned(),
            output.get(field).cloned().unwrap_or_default(),
        )
    });
    let mut executed: Executed =
        serde_json::from_value(Value::Object(known.into_iter().collect())).ok()?;
    for printed in [&mut executed.stdout, &mut executed.stderr] {
        *printed = redact_credentials(printed);
    }
    Some(executed)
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
    use orbit_proto::create_failure::{SNAPSHOT_MISSING, confirmed_cause};
    use orbit_proto::instance_exec::{error_code, failed_step};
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
                withhold("n1", "op.x.0", "x", &mut result);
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
        withhold("n1", "op.x.0", "x", &mut result);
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

        // The agent names where it failed in its own words. A step that an order names is not among them.
        for (step, kept) in [
            ("clone", true),
            (SNAPSHOT_MISSING, true),
            ("step:composer syn", false),
        ] {
            let error = ActionError::coded("instance.default_seed_unpaired", "syn").with_step(step);
            let mut result = ActionResult::failure(Uuid::nil(), error);
            withhold("n1", "op.x.0", "x", &mut result);
            assert_eq!(result.failed_step.as_deref(), kept.then_some(step));
            let error = result.into_result().unwrap_err();
            assert_eq!(confirmed_cause(&error).is_some(), step == SNAPSHOT_MISSING);
            assert!(!error.message().contains("syn"));
        }
        // A code that a phase wraps confirms a cause as before.
        let error =
            ActionError::from("incus.operation_failed: no space for syn").in_phase("container");
        let mut result = ActionResult::failure(Uuid::nil(), error);
        withhold("n1", "op.x.0", "x", &mut result);
        let error = result.into_result().unwrap_err();
        assert_eq!(
            (error.code(), error.phase()),
            (ACTION_FAILED, Some("container"))
        );
        assert!(
            error
                .message()
                .starts_with("container: incus.operation_failed: node n1 did not")
        );
        assert_eq!(confirmed_cause(&error), Some("incus.operation_failed"));

        let mut fine = ActionResult::success(Uuid::nil(), json!({"output": "all of it"}));
        let before = fine.clone();
        withhold("n1", "op.x.0", "x", &mut fine);
        assert_eq!(fine, before);
    }

    /// What the caller of a command reads of a failure is what `docs/api/instance/exec.mdx` says.
    #[test]
    fn a_failed_command_keeps_its_output_and_says_what_may_still_run() {
        let output = |exit_code: Option<i32>| {
            json!({
                "exit_code": exit_code, "timed_out": exit_code.is_none(), "truncated": true, "duration_ms": 12,
                "stdout": "step 1 of 3\nTOKEN=syn", "stderr": "", "command": "syn",
            })
        };
        let none = Value::Null;
        for (code, step, output, says) in [
            (
                error_code::TIMEOUT,
                None,
                output(None),
                "ran out of time and was killed",
            ),
            (
                error_code::FAILED,
                Some(failed_step::STOP_UNCONFIRMED),
                output(None),
                "ran out of time, but it could not be confirmed stopped; processes it started may still run",
            ),
            (
                error_code::FAILED,
                Some(failed_step::STOP_UNCONFIRMED),
                output(Some(0)),
                "The command ended, but processes it started could not be confirmed stopped and may still run",
            ),
            (
                error_code::FAILED,
                Some(failed_step::STOP_UNCONFIRMED),
                none.clone(),
                "processes it started may still run",
            ),
            (
                error_code::FAILED,
                Some(failed_step::NOTHING_RAN),
                none.clone(),
                "nothing ran",
            ),
            (
                error_code::FAILED,
                Some(failed_step::STOPPED),
                none.clone(),
                "was stopped",
            ),
            (error_code::FAILED, None, none.clone(), "may still run"),
        ] {
            let mut error = ActionError::coded(code, "the command was syn");
            if let Some(step) = step {
                error = error.with_step(step);
            }
            let exit_code = output["exit_code"].clone();
            let mut result = ActionResult::failure_with_output(Uuid::nil(), error, output);
            withhold("n1", "op.x.0", action::INSTANCE_EXEC, &mut result);
            assert!(!format!("{result:?}").contains("syn"), "{result:?}");
            assert_eq!(result.error_code.as_deref(), Some(code));
            assert_eq!(result.failed_step.as_deref(), step);
            let error = result.error.unwrap();
            assert!(
                error.starts_with(&format!("{code}: ")) && error.contains(says),
                "{error}"
            );
            if !result.output.is_null() {
                let executed: Executed = serde_json::from_value(result.output).unwrap();
                assert_eq!(json!(executed.exit_code), exit_code);
                assert_eq!(executed.stdout, "step 1 of 3\nTOKEN=[REDACTED]");
                assert!(executed.truncated && executed.duration_ms == 12);
            }
        }
    }
}
