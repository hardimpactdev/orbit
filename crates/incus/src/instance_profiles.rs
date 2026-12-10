//! `incus.instance.profiles`: set an existing instance's profile list under its `ETag`.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{connect, not_converged, Failure, NAME};

/// Profile-assignment request parameters for an existing Incus instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus project name.
    pub project: String,
    /// Incus instance name.
    pub instance: String,
    /// Exact ordered profile list the instance must hold.
    pub profiles: Vec<String>,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
}

/// Converges an existing instance's `profiles` list to `input.profiles` via `PATCH` under its
/// read `ETag`. Returns `Ok(0)` when already equal, `Ok(1)` when updated and verified on readback.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.instance_missing`, `incus.operation_timeout`, `incus.api_failed`
/// or `incus.not_converged`.
pub fn instance_profiles_ensure(input: &Input) -> Result<u32, Failure> {
    if input.profiles.is_empty() || !input.profiles.iter().all(|profile| NAME.is_match(profile)) {
        return Err(Failure::new(
            "incus.input_invalid",
            "profiles must be a non-empty list of Incus names",
        ));
    }
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.instance],
    )?;
    let path = format!(
        "/1.0/instances/{}?project={}",
        input.instance, input.project
    );
    let (instance, etag) = read(&client, &path, &input.instance)?;
    if holds(&instance, &input.profiles) {
        return Ok(0);
    }
    client.change(
        "PATCH",
        &path,
        Some(&json!({ "profiles": input.profiles })),
        etag.as_deref(),
    )?;
    let (instance, _) = read(&client, &path, &input.instance)?;
    if holds(&instance, &input.profiles) {
        Ok(1)
    } else {
        Err(not_converged("the instance profiles"))
    }
}

fn read(
    client: &crate::NodeSystem,
    path: &str,
    instance: &str,
) -> Result<(Value, Option<String>), Failure> {
    let Some((body, etag)) = client.get(path)? else {
        return Err(Failure::new(
            "incus.instance_missing",
            format!("{instance} is missing"),
        ));
    };
    if body.get("name").and_then(Value::as_str) != Some(instance) {
        return Err(Failure::new(
            "incus.api_failed",
            "the instance answer names another instance",
        ));
    }
    Ok((body, etag))
}

fn holds(instance: &Value, wanted: &[String]) -> bool {
    let Some(current) = instance.get("profiles").and_then(Value::as_array) else {
        return false;
    };
    current.len() == wanted.len()
        && current
            .iter()
            .zip(wanted)
            .all(|(have, want)| have.as_str() == Some(want.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    fn order(socket: &str, profiles: &[&str]) -> Value {
        json!({
            "socket": socket,
            "project": "orbit-releases",
            "instance": "prepare-instance-4",
            "profiles": profiles,
            "timeout_ms": 5000
        })
    }

    #[test]
    fn updates_profiles_under_etag_and_is_idempotent() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/instances/prepare-instance-4?project=orbit-releases",
            json!({
                "name": "prepare-instance-4",
                "profiles": ["default"],
                "config": { "volatile.uuid": "keep" },
                "devices": {}
            }),
        );
        let want = order(&fake.socket(), &["default", "prepare"]);
        assert_eq!(incus_fixture!(instance_profiles_ensure, &want), Ok(1));
        assert_eq!(incus_fixture!(instance_profiles_ensure, &want), Ok(0));
        let calls = fake.calls();
        let patches: Vec<_> = calls.iter().filter(|c| c.method == "PATCH").collect();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].if_match.as_deref(), Some("\"t1\""));
        let doc = fake
            .doc("/1.0/instances/prepare-instance-4?project=orbit-releases")
            .expect("doc");
        assert_eq!(doc["profiles"], json!(["default", "prepare"]));
        assert_eq!(doc["config"]["volatile.uuid"], "keep");

        // Stripping back to `["default"]` patches once and becomes idempotent.
        let strip = order(&fake.socket(), &["default"]);
        assert_eq!(incus_fixture!(instance_profiles_ensure, &strip), Ok(1));
        assert_eq!(incus_fixture!(instance_profiles_ensure, &strip), Ok(0));
        let doc = fake
            .doc("/1.0/instances/prepare-instance-4?project=orbit-releases")
            .expect("doc");
        assert_eq!(doc["profiles"], json!(["default"]));
    }

    #[test]
    fn rejects_invalid_profiles_and_missing_instance() {
        let fake = Fake::new();
        for bad in [&[][..], &["../bad"][..], &[""][..]] {
            assert_eq!(
                incus_fixture!(instance_profiles_ensure, &order(&fake.socket(), bad))
                    .expect_err("invalid")
                    .code,
                "incus.input_invalid"
            );
        }
        assert_eq!(fake.calls(), Vec::new());
        assert_eq!(
            incus_fixture!(
                instance_profiles_ensure,
                &order(&fake.socket(), &["default"])
            )
            .expect_err("missing")
            .code,
            "incus.instance_missing"
        );
    }
}
