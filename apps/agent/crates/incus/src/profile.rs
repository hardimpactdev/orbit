//! `incus.profile.ensure` and `incus.profile.read`: one profile in one project.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::acl_read::string_map;
use crate::instance::no_proxy;
use crate::{connect, input, not_converged, plain, Failure, State, NAME};

/// What `incus.profile.read` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProfileRead {
    /// Incus holds no such profile. A missing project reads the same.
    Absent,
    /// The profile as Incus holds it.
    Present {
        /// Its description.
        description: String,
        /// Its configuration, as a map of strings.
        config: BTreeMap<String, String>,
        /// Its devices, each a map of strings.
        devices: BTreeMap<String, BTreeMap<String, String>>,
        /// The URL of each resource that uses it.
        used_by: Vec<String>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureInput {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    name: String,
    state: State,
    timeout_ms: u64,
    #[serde(default)]
    description: String,
    #[serde(default)]
    config: BTreeMap<String, String>,
    #[serde(default)]
    devices: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    name: String,
    timeout_ms: u64,
}

/// Replace one profile's description, configuration and devices, or remove the profile when nothing uses it.
///
/// Present writes exactly the maps the Gateway sends. The Gateway reads first when it must keep a key. A repeat answers 0.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.profile_in_use`, `incus.operation_timeout`, `incus.api_failed` or `incus.not_converged`.
pub fn profile_ensure(raw: &Value) -> Result<u32, Failure> {
    let input: EnsureInput = input(raw)?;
    if !wanted(&input) {
        return Err(Failure::new(
            "incus.input_invalid",
            "present takes a closed configuration and devices; absent takes neither",
        ));
    }
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.name],
    )?;
    let path = format!("/1.0/profiles/{}?project={}", input.name, input.project);
    let found = client.get(&path)?;
    match input.state {
        State::Absent => remove(&client, &path, &input.name, found),
        State::Present => apply(&client, &path, &input, found),
    }
}

/// Read one profile. It never writes.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.operation_timeout` or `incus.api_failed`.
pub fn profile_read(raw: &Value) -> Result<ProfileRead, Failure> {
    let input: ReadInput = input(raw)?;
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.name],
    )?;
    let path = format!("/1.0/profiles/{}?project={}", input.name, input.project);
    let Some((profile, _)) = client.get(&path)? else {
        return Ok(ProfileRead::Absent);
    };
    present(&profile, &input.name, &path)
}

fn wanted(input: &EnsureInput) -> bool {
    match input.state {
        State::Present => {
            (input.description.is_empty() || plain(&input.description))
                && config_ok(&input.config)
                && devices_ok(&input.devices)
        }
        State::Absent => {
            input.description.is_empty() && input.config.is_empty() && input.devices.is_empty()
        }
    }
}

fn config_ok(config: &BTreeMap<String, String>) -> bool {
    config.iter().all(|(key, value)| match key.as_str() {
        "environment.PATH" => path_env(value),
        "environment.VP_HOME" => absolute(value),
        "environment.VP_NO_UPDATE_CHECK" | "environment.NODE_USE_ENV_PROXY" => value == "1",
        "environment.HTTP_PROXY"
        | "environment.HTTPS_PROXY"
        | "environment.http_proxy"
        | "environment.https_proxy" => proxy(value),
        "environment.NO_PROXY" | "environment.no_proxy" => no_proxy(value),
        _ => false,
    })
}

fn path_env(value: &str) -> bool {
    !value.is_empty()
        && value
            .split(':')
            .all(|part| part == "$PATH" || absolute(part))
}

fn absolute(value: &str) -> bool {
    let mut parts = value.split('/');
    value.len() <= 4096
        && parts.next() == Some("")
        && parts.clone().all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part.bytes().all(|byte| byte.is_ascii_graphic())
        })
}

fn proxy(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("http://") else {
        return false;
    };
    let Some((host, port)) = rest.rsplit_once(':') else {
        return false;
    };
    let Ok(port) = port.parse::<u16>() else {
        return false;
    };
    (1..=65535).contains(&port)
        && !host.is_empty()
        && host.len() <= 253
        && !host.contains("..")
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".:-[]".contains(&byte))
}

fn devices_ok(devices: &BTreeMap<String, BTreeMap<String, String>>) -> bool {
    devices.iter().all(|(name, device)| {
        NAME.is_match(name)
            && matches!(
                device.get("type").map(String::as_str),
                Some("disk" | "nic" | "proxy")
            )
            && device
                .iter()
                .all(|(key, value)| NAME.is_match(key) && plain(value))
            && device
                .keys()
                .all(|key| key != "security.privileged" && !key.starts_with("raw."))
            && !device.contains_key("dependent")
    })
}

fn remove(
    client: &crate::NodeSystem,
    path: &str,
    name: &str,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let Some((profile, _)) = found else {
        return Ok(0);
    };
    owned(&profile, name)?;
    if users(&profile)? {
        return Err(Failure::new(
            "incus.profile_in_use",
            format!("{name} is in use"),
        ));
    }
    client.change("DELETE", path, None, None)?;
    match client.get(path)? {
        None => Ok(1),
        Some(_) => Err(not_converged(name)),
    }
}

fn apply(
    client: &crate::NodeSystem,
    path: &str,
    input: &EnsureInput,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let body = json!({ "description": input.description, "config": input.config, "devices": input.devices });
    let change = match found {
        None => {
            let mut create = body.clone();
            create["name"] = json!(input.name);
            client.change(
                "POST",
                &format!("/1.0/profiles?project={}", input.project),
                Some(&create),
                None,
            )
        }
        Some((profile, etag)) => {
            owned(&profile, &input.name)?;
            if same(&profile, input) {
                return Ok(0);
            }
            client.change("PUT", path, Some(&body), etag.as_deref())
        }
    };
    change?;
    match client.get(path)? {
        Some((profile, _)) if same(&profile, input) => Ok(1),
        _ => Err(not_converged(&input.name)),
    }
}

fn same(profile: &Value, input: &EnsureInput) -> bool {
    profile
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        == input.description
        && string_map(profile.get("config").unwrap_or(&json!({}))).as_ref() == Some(&input.config)
        && device_map(profile.get("devices").unwrap_or(&json!({}))).as_ref() == Some(&input.devices)
}

fn owned(profile: &Value, name: &str) -> Result<(), Failure> {
    if profile.get("name").and_then(Value::as_str) == Some(name) {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.api_failed",
            "the profile answer names another profile",
        ))
    }
}

fn users(profile: &Value) -> Result<bool, Failure> {
    match profile.get("used_by") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Array(users)) => Ok(!users.is_empty()),
        Some(_) => Err(Failure::new("incus.api_failed", "used_by is not a list")),
    }
}

fn present(profile: &Value, name: &str, path: &str) -> Result<ProfileRead, Failure> {
    let malformed = |what: &str| Failure::new("incus.api_failed", format!("{path}: {what}"));
    owned(profile, name)?;
    let description = profile
        .get("description")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("no description"))?
        .to_owned();
    let config = string_map(
        profile
            .get("config")
            .ok_or_else(|| malformed("no config"))?,
    )
    .ok_or_else(|| malformed("a config value that is not a string"))?;
    let devices = device_map(
        profile
            .get("devices")
            .ok_or_else(|| malformed("no devices"))?,
    )
    .ok_or_else(|| malformed("a device value that is not a string"))?;
    let used_by = used_by(profile).ok_or_else(|| malformed("used_by is not a list of strings"))?;
    Ok(ProfileRead::Present {
        description,
        config,
        devices,
        used_by,
    })
}

fn device_map(value: &Value) -> Option<BTreeMap<String, BTreeMap<String, String>>> {
    value
        .as_object()?
        .iter()
        .map(|(name, device)| Some((name.clone(), string_map(device)?)))
        .collect()
}

fn used_by(profile: &Value) -> Option<Vec<String>> {
    match profile.get("used_by")? {
        Value::Null => Some(Vec::new()),
        Value::Array(users) => users
            .iter()
            .map(|user| user.as_str().map(str::to_owned))
            .collect(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    fn device() -> Value {
        json!({
            "root": { "type": "disk", "path": "/", "pool": "default" },
            "eth0": { "type": "nic", "name": "eth0", "network": "br0", "security.acls": "proxy" }
        })
    }

    fn config() -> Value {
        json!({
            "environment.PATH": "/usr/bin:$PATH",
            "environment.VP_HOME": "/var/lib/runtime",
            "environment.VP_NO_UPDATE_CHECK": "1",
            "environment.HTTP_PROXY": "http://10.0.0.1:3128",
            "environment.NO_PROXY": "localhost,127.0.0.1"
        })
    }

    fn ensure(socket: &str, state: &str, extra: Value) -> Value {
        let mut body = json!({
            "socket": socket, "project": "proj", "name": "default", "state": state, "timeout_ms": 5000
        });
        if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
            for (key, value) in extra {
                body.insert(key.clone(), value.clone());
            }
        }
        body
    }

    #[test]
    fn a_missing_profile_is_created_and_a_repeat_only_reads() {
        let fake = Fake::new();
        let body = ensure(
            &fake.socket(),
            "present",
            json!({ "description": "runtime", "config": config(), "devices": device() }),
        );
        assert_eq!(profile_ensure(&body).expect("create"), 1);
        assert_eq!(profile_ensure(&body).expect("again"), 0);
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "POST", "GET", "GET"]);
        let doc = fake
            .doc("/1.0/profiles/default?project=proj")
            .expect("stored");
        assert_eq!(doc["config"]["environment.PATH"], "/usr/bin:$PATH");
        assert_eq!(doc["devices"]["eth0"]["network"], "br0");
    }

    #[test]
    fn a_differing_device_is_replaced_and_a_repeat_only_reads() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({ "name": "default", "description": "runtime", "config": config(), "devices": { "root": { "type": "disk", "path": "/", "pool": "old" } }, "used_by": [] }),
        );
        fake.insert(
            "/1.0/profiles/other?project=proj",
            json!({ "name": "other" }),
        );
        let body = ensure(
            &fake.socket(),
            "present",
            json!({ "description": "runtime", "config": config(), "devices": device() }),
        );
        assert_eq!(profile_ensure(&body).expect("put"), 1);
        assert_eq!(fake.calls()[1].method, "PUT");
        assert_eq!(fake.calls()[1].if_match.as_deref(), Some("\"t1\""));
        assert_eq!(profile_ensure(&body).expect("again"), 0);
        assert_eq!(
            fake.doc("/1.0/profiles/default?project=proj").expect("doc")["devices"]["root"]["pool"],
            "default"
        );
        assert_eq!(
            fake.doc("/1.0/profiles/other?project=proj").expect("other")["name"],
            "other"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "PUT")
                .count(),
            1
        );
    }

    #[test]
    fn a_read_answers_the_profile_and_a_missing_one_stays_absent() {
        let fake = Fake::new();
        let socket = fake.socket();
        let read =
            json!({ "socket": socket, "project": "proj", "name": "default", "timeout_ms": 5000 });
        assert_eq!(profile_read(&read).expect("absent"), ProfileRead::Absent);
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({ "name": "default", "description": "runtime", "config": config(), "devices": device(), "used_by": null }),
        );
        let present = profile_read(&read).expect("present");
        assert!(matches!(present, ProfileRead::Present { used_by, .. } if used_by.is_empty()));
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn a_bad_device_or_config_and_a_used_profile_write_nothing_new() {
        let fake = Fake::new();
        let socket = fake.socket();
        let bad = [
            json!({ "type": "usb" }),
            json!({ "type": "disk", "path": "/", "pool": "default", "security.privileged": "true" }),
            json!({ "type": "disk", "path": "/", "pool": "default", "raw.lxc": "x" }),
            json!({ "type": "disk", "path": "/", "pool": "default", "dependent": "true" }),
        ];
        for device in bad {
            let body = ensure(&socket, "present", json!({ "devices": { "root": device } }));
            assert_eq!(
                profile_ensure(&body).expect_err("device").code,
                "incus.input_invalid"
            );
        }
        let body = ensure(
            &socket,
            "present",
            json!({ "config": { "environment.PATH": "relative" } }),
        );
        assert_eq!(
            profile_ensure(&body).expect_err("path").code,
            "incus.input_invalid"
        );
        assert_eq!(fake.calls(), Vec::new());
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({ "name": "default", "description": "", "config": {}, "devices": {}, "used_by": ["/1.0/instances/app"] }),
        );
        assert_eq!(
            profile_ensure(&ensure(&socket, "absent", json!({})))
                .expect_err("used")
                .code,
            "incus.profile_in_use"
        );
        assert!(fake.doc("/1.0/profiles/default?project=proj").is_some());
    }

    #[test]
    fn an_answer_for_another_name_writes_nothing() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/profiles/default?project=proj",
            json!({ "name": "other", "description": "", "config": {}, "devices": {} }),
        );
        let socket = fake.socket();
        let error = profile_ensure(&ensure(
            &socket,
            "present",
            json!({ "devices": { "root": { "type": "disk", "path": "/", "pool": "default" } } }),
        ))
        .expect_err("name");
        assert_eq!(error.code, "incus.api_failed");
        assert_eq!(
            profile_read(&json!({ "socket": socket, "project": "proj", "name": "default", "timeout_ms": 5000 }))
                .expect_err("read")
                .code,
            "incus.api_failed"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }
}
