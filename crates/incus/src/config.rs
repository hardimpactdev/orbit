//! `incus.config.ensure`: set the given keys of one instance and do not clear omitted keys.
//!
//! Ported from `apps/agent/crates/incus/src/config.rs` (Orbit, the Rust migration branch), extended
//! with the closed list of production release identity keys (`user.orbit.release.*`).

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{connect, not_converged, Failure};

/// Config request parameters for the Incus client.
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
    /// Configuration keys and their values.
    pub config: BTreeMap<String, String>,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
}

/// Set the given configuration keys of one instance that already exists.
///
/// This sets those keys and does not clear omitted keys. A key that already holds its value is left
/// alone. A repeat that finds every key right changes nothing. An empty value is invalid.
/// This never creates, starts or stops the instance, and a `PATCH` sets only the given keys.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.instance_missing`, `incus.operation_timeout`, `incus.api_failed` or
/// `incus.not_converged`.
pub fn config_ensure(input: &Input) -> Result<u32, Failure> {
    if input.config.is_empty()
        || input
            .config
            .iter()
            .any(|(key, value)| !admitted(key, value))
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "the configuration is outside the closed list",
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
    if holds(&instance, &input.config) {
        return Ok(0);
    }
    client.change(
        "PATCH",
        &path,
        Some(&json!({ "config": input.config })),
        etag.as_deref(),
    )?;
    let (instance, _) = read(&client, &path, &input.instance)?;
    if holds(&instance, &input.config) {
        Ok(1)
    } else {
        Err(not_converged("the configuration"))
    }
}

/// Admitted keys for [`config_ensure`]: the Instance keys, the restricted-guest markers, and the
/// release identity keys (`user.orbit.release.*`), each checked against its strict grammar.
pub fn admitted(key: &str, value: &str) -> bool {
    crate::instance::admitted(key, value)
        || (matches!(key, "user.orbit.restricted_guest" | "user.orbit.restricted")
            && value == "true")
        || release_key(key, value)
        || nesting_key(key, value)
}

/// The keys that let a nested-fleet Instance run its own Incus: nesting, the two system call interceptions nested
/// containers need, and the size of its isolated ID map. Only [`config_ensure`] admits them, on an instance that exists: a create or a copy never sets them,
/// and the node's project refuses them unless it allows nesting.
fn nesting_key(key: &str, value: &str) -> bool {
    match key {
        "security.nesting"
        | "security.syscalls.intercept.mknod"
        | "security.syscalls.intercept.setxattr" => value == "true",
        // An isolated map wide enough for the inner Incus to map its own guests.
        "security.idmap.size" => crate::instance::count(value),
        _ => false,
    }
}

fn release_key(key: &str, value: &str) -> bool {
    match key {
        "user.orbit.release.target" => value.strip_prefix("instance-").is_some_and(|id| {
            !id.is_empty()
                && id.len() <= 20
                && !id.starts_with('0')
                && id.bytes().all(|b| b.is_ascii_digit())
                && id.parse::<u64>().is_ok_and(|n| n > 0)
        }),
        "user.orbit.release.role" => matches!(value, "prepare" | "candidate"),
        "user.orbit.release.operation" => {
            (1..=128).contains(&value.len())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        }
        "user.orbit.release.commit" => lower_hex(value, 40),
        "user.orbit.release.artifact" => value
            .strip_prefix("sha256:")
            .is_some_and(|digest| lower_hex(digest, 64)),
        _ => false,
    }
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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

fn holds(instance: &Value, wanted: &BTreeMap<String, String>) -> bool {
    let Some(config) = instance.get("config") else {
        return false;
    };
    if !(config.is_object() || config.is_null()) {
        return false;
    }
    wanted
        .iter()
        .all(|(key, value)| config.get(key).and_then(Value::as_str) == Some(value.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    fn order(socket: &str, config: &Value) -> Value {
        json!({
            "socket": socket,
            "project": "default",
            "instance": "app",
            "config": config,
            "timeout_ms": 5000
        })
    }

    #[test]
    fn a_missing_instance_is_refused_and_a_repeat_still_only_reads() {
        let fake = Fake::new();
        let body = order(
            &fake.socket(),
            &json!({ "environment.NO_PROXY": "127.0.0.1" }),
        );
        assert_eq!(
            incus_fixture!(config_ensure, &body)
                .expect_err("missing")
                .code,
            "incus.instance_missing"
        );
        assert_eq!(
            incus_fixture!(config_ensure, &body)
                .expect_err("again")
                .code,
            "incus.instance_missing"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .map(|call| call.method.as_str())
                .collect::<Vec<_>>(),
            ["GET", "GET"]
        );
    }

    #[test]
    fn keys_already_set_change_nothing_and_a_repeat_only_reads() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/instances/app?project=default",
            json!({
                "name": "app",
                "config": {
                    "environment.NO_PROXY": "127.0.0.1",
                    "environment.no_proxy": "127.0.0.1",
                    "volatile.uuid": "keep"
                }
            }),
        );
        let body = order(
            &fake.socket(),
            &json!({ "environment.NO_PROXY": "127.0.0.1", "environment.no_proxy": "127.0.0.1" }),
        );
        assert_eq!(incus_fixture!(config_ensure, &body).expect("first"), 0);
        assert_eq!(incus_fixture!(config_ensure, &body).expect("again"), 0);
        assert_eq!(
            fake.calls()
                .iter()
                .map(|call| call.method.as_str())
                .collect::<Vec<_>>(),
            ["GET", "GET"]
        );
        assert_eq!(
            fake.doc("/1.0/instances/app?project=default").expect("doc")["config"]["volatile.uuid"],
            "keep"
        );
    }

    #[test]
    fn a_differing_key_is_patched_and_a_repeat_finds_it() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/instances/app?project=default",
            json!({ "name": "app", "config": { "environment.NO_PROXY": "old", "volatile.uuid": "keep" } }),
        );
        let body = order(
            &fake.socket(),
            &json!({ "environment.NO_PROXY": "127.0.0.1,localhost" }),
        );
        assert_eq!(incus_fixture!(config_ensure, &body).expect("change"), 1);
        let calls = fake.calls();
        assert_eq!(calls[1].method, "PATCH");
        assert_eq!(calls[1].if_match.as_deref(), Some("\"t1\""));
        assert_eq!(incus_fixture!(config_ensure, &body).expect("again"), 0);
        let config = &fake.doc("/1.0/instances/app?project=default").expect("doc")["config"];
        assert_eq!(config["environment.NO_PROXY"], "127.0.0.1,localhost");
        assert_eq!(config["volatile.uuid"], "keep");
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "PATCH")
                .count(),
            1
        );
    }

    #[test]
    fn release_identity_keys_patch_and_keep_their_grammars() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/instances/app?project=default",
            json!({ "name": "app", "config": { "volatile.uuid": "keep" } }),
        );
        let sha = "a".repeat(40);
        let artifact = format!("sha256:{}", "b".repeat(64));
        let valid = order(
            &fake.socket(),
            &json!({
                "boot.autostart": "false",
                "user.orbit.release.target": "instance-42",
                "user.orbit.release.role": "prepare",
                "user.orbit.release.operation": "0b9e-11",
                "user.orbit.release.commit": sha,
                "user.orbit.release.artifact": artifact,
            }),
        );
        assert_eq!(
            incus_fixture!(config_ensure, &valid).expect("set release keys"),
            1
        );
        assert_eq!(
            incus_fixture!(config_ensure, &valid).expect("idempotent"),
            0
        );
        let promote = order(
            &fake.socket(),
            &json!({ "user.orbit.release.role": "candidate" }),
        );
        assert_eq!(incus_fixture!(config_ensure, &promote).expect("promote"), 1);
        let config = &fake.doc("/1.0/instances/app?project=default").expect("doc")["config"];
        assert_eq!(config["user.orbit.release.role"], "candidate");
        assert_eq!(config["user.orbit.release.target"], "instance-42");
        assert_eq!(config["volatile.uuid"], "keep");

        let socket = fake.socket();
        let before = fake.calls().len();
        for bad in [
            json!({ "user.orbit.release.target": "instance-0" }),
            json!({ "user.orbit.release.target": "gateway" }),
            json!({ "user.orbit.release.role": "live" }),
            json!({ "user.orbit.release.operation": "bad op" }),
            json!({ "user.orbit.release.commit": "short" }),
            json!({ "user.orbit.release.commit": "A".repeat(40) }),
            json!({ "user.orbit.release.artifact": "md5:abc" }),
            json!({ "user.orbit.release.other": "1" }),
            json!({ "user.seed_take": "1" }),
        ] {
            assert_eq!(
                incus_fixture!(config_ensure, &order(&socket, &bad))
                    .expect_err("refused")
                    .code,
                "incus.input_invalid",
                "{bad}"
            );
        }
        assert_eq!(fake.calls().len(), before, "refused before any request");
    }

    #[test]
    fn an_empty_value_is_input_invalid_and_writes_nothing() {
        let fake = Fake::new();
        let socket = fake.socket();
        for config in [
            json!({ "limits.cpu": "" }),
            json!({ "limits.processes": "" }),
            json!({ "limits.memory": "" }),
            json!({ "limits.memory.swap": "" }),
            json!({ "boot.autostart": "" }),
            json!({ "environment.NO_PROXY": "" }),
            json!({ "environment.no_proxy": "" }),
            json!({ "user.orbit.release.role": "" }),
        ] {
            assert_eq!(
                incus_fixture!(config_ensure, &order(&socket, &config))
                    .expect_err("empty")
                    .code,
                "incus.input_invalid"
            );
        }
        assert_eq!(fake.calls(), Vec::new());
    }

    #[test]
    fn a_closed_list_refusal_writes_nothing() {
        let fake = Fake::new();
        let socket = fake.socket();
        for config in [
            json!({}),
            json!({ "security.privileged": "true" }),
            json!({ "raw.lxc": "lxc.cap.drop=" }),
            json!({ "environment.NO_PROXY": " 127.0.0.1" }),
        ] {
            assert_eq!(
                incus_fixture!(config_ensure, &order(&socket, &config))
                    .expect_err("refused")
                    .code,
                "incus.input_invalid"
            );
        }
        assert_eq!(fake.calls(), Vec::new());
    }

    #[test]
    fn a_wrong_name_and_an_unknown_field_write_nothing() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/instances/app?project=default",
            json!({ "name": "other", "config": {} }),
        );
        let socket = fake.socket();
        assert_eq!(
            incus_fixture!(
                config_ensure,
                &order(&socket, &json!({ "boot.autostart": "true" }))
            )
            .expect_err("name")
            .code,
            "incus.api_failed"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
        let error = incus_fixture!(
            config_ensure,
            &json!({
                "socket": socket,
                "project": "default",
                "instance": "app",
                "config": { "limits.memory": "1GiB" },
                "timeout_ms": 5000,
                "extra": 1
            })
        )
        .expect_err("field");
        assert_eq!(error.code, "incus.input_invalid");
    }

    #[test]
    fn the_runtime_path_and_minors_follow_their_grammar() {
        for (key, value, ok) in [
            (
                "environment.PATH",
                "/opt/orbit-runtime/php/8.5/bin:/opt/orbit-runtime/bin:/usr/bin",
                true,
            ),
            ("environment.PATH", "/usr/bin:relative", false),
            ("environment.PATH", "/usr/bin:/a b", false),
            ("environment.PATH", "/usr/bin;rm", false),
            ("user.orbit.runtime.php", "8.5", true),
            ("user.orbit.runtime.bun", "off", true),
            ("user.orbit.runtime.php", "8.5.13", false),
            ("user.orbit.runtime.bun", "", false),
            ("user.orbit.runtime.other", "8.5", false),
            ("user.orbit.restricted", "true", true),
            ("user.orbit.restricted", "false", false),
            ("user.orbit.restricted_guest", "true", true),
            ("user.orbit.restricted_guest", "false", false),
        ] {
            assert_eq!(admitted(key, value), ok, "{key}={value}");
        }
    }
}

#[cfg(test)]
mod nesting_tests {
    use super::admitted;

    /// Only a configuration change of an existing instance turns nesting on; a create or copy still refuses it.
    #[test]
    fn nesting_keys_are_admitted_on_config_only_and_only_as_true() {
        for key in [
            "security.nesting",
            "security.syscalls.intercept.mknod",
            "security.syscalls.intercept.setxattr",
        ] {
            assert!(admitted(key, "true"), "{key}");
            assert!(!admitted(key, "false"), "{key}");
            assert!(!crate::instance::admitted(key, "true"), "{key}");
        }
        assert!(admitted("security.idmap.size", "2000000"));
        assert!(!admitted("security.idmap.size", "0"));
        assert!(!admitted("security.privileged", "true"));
    }
}
