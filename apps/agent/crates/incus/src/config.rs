//! `incus.config.ensure`: set the given keys of one instance and do not clear omitted keys.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::instance::admitted;
use crate::{connect, input, not_converged, Failure};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    instance: String,
    config: BTreeMap<String, String>,
    timeout_ms: u64,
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
pub fn config_ensure(raw: &Value) -> Result<u32, Failure> {
    let input: Input = input(raw)?;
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
            config_ensure(&body).expect_err("missing").code,
            "incus.instance_missing"
        );
        assert_eq!(
            config_ensure(&body).expect_err("again").code,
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
        assert_eq!(config_ensure(&body).expect("first"), 0);
        assert_eq!(config_ensure(&body).expect("again"), 0);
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
        assert_eq!(config_ensure(&body).expect("change"), 1);
        let calls = fake.calls();
        assert_eq!(calls[1].method, "PATCH");
        assert_eq!(calls[1].if_match.as_deref(), Some("\"t1\""));
        assert_eq!(config_ensure(&body).expect("again"), 0);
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
        ] {
            assert_eq!(
                config_ensure(&order(&socket, &config))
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
                config_ensure(&order(&socket, &config))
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
            config_ensure(&order(&socket, &json!({ "boot.autostart": "true" })))
                .expect_err("name")
                .code,
            "incus.api_failed"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
        let error = config_ensure(&json!({
            "socket": socket,
            "project": "default",
            "instance": "app",
            "config": { "limits.memory": "1GiB" },
            "timeout_ms": 5000,
            "extra": 1
        }))
        .expect_err("field");
        assert_eq!(error.code, "incus.input_invalid");
    }
}
