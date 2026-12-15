//! `instance_create`: one container made from a local image alias of its own project, stopped. A repeat finds the container
//! and checks it came from the same alias.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{Answer, NodeSystem, API_FAILED, TIMEOUT};
use crate::instance::{client, count};
use crate::{resources, Failure, NAME};

/// The instance key that records the image alias a container was made from.
pub(crate) const IMAGE_KEY: &str = "user.source_image";

/// Create request parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus project name.
    pub project: String,
    /// Incus resource name.
    pub name: String,
    /// A local image alias in `project`.
    pub image: String,
    /// Instance keys set in the create, from a closed list ([`admitted`]).
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// Profiles assigned to the container on creation. Omitted lets Incus attach `["default"]`.
    #[serde(default)]
    pub profiles: Option<Vec<String>>,
    /// A root disk on this pool with this size, in place of the profile's: only a pool that can bound it takes one.
    #[serde(default)]
    pub root: Option<Root>,
    /// Deadline budget in seconds.
    pub timeout_seconds: u64,
}

/// Root disk settings for a newly created instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Root {
    /// Incus storage pool name.
    pub pool: String,
    /// Root disk size understood by Incus.
    pub size: String,
}

/// Makes the container from the image when it is missing and answers 1; a container that is there and records the same
/// alias answers 0. The container is left stopped.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.source_conflict` for a container that is there
/// and was made from something else; `incus.operation_failed` for a create that fails; `incus.operation_timeout` past the
/// budget; `incus.api_failed` for a request Incus refuses or answers unexpectedly; `incus.readback_mismatch` when the
/// container does not read back with the alias.
pub fn instance_create(input: &Input) -> Result<u32, Failure> {
    validate(input)?;
    let incus = client(input.socket.as_deref(), None, input.timeout_seconds)?;
    let url = format!("/1.0/instances/{}?project={}", input.name, input.project);
    if let Some(found) = incus.get(&url)? {
        return match recorded(&found.0) {
            Some(alias) if alias == input.image => Ok(0),
            other => Err(Failure::new(
                "incus.source_conflict",
                format!("{url} records {other:?}, the order {}", input.image),
            )),
        };
    }
    let mut config = input.config.clone();
    config.insert(IMAGE_KEY.to_owned(), input.image.clone());
    let mut body = json!({
        "name": input.name,
        "type": "container",
        "config": config,
        "source": {"type": "image", "alias": input.image},
    });
    if let Some(profiles) = &input.profiles {
        body["profiles"] = json!(profiles);
    }
    if let Some(root) = &input.root {
        body["devices"] =
            json!({"root": {"type": "disk", "path": "/", "pool": root.pool, "size": root.size}});
    }
    let collection = format!("/1.0/instances?project={}", input.project);
    settle(
        &incus,
        incus.request("POST", &collection, Some(&body))?,
        &collection,
    )?;
    match incus.get(&url)? {
        Some((found, _)) if recorded(&found).as_deref() == Some(input.image.as_str()) => Ok(1),
        _ => Err(Failure::new(
            "incus.readback_mismatch",
            format!("{url} does not read back from {}", input.image),
        )),
    }
}

fn recorded(instance: &Value) -> Option<String> {
    instance["config"][IMAGE_KEY].as_str().map(str::to_owned)
}

fn validate(input: &Input) -> Result<(), Failure> {
    let invalid = |detail: &str| Failure::new("incus.input_invalid", detail.to_owned());
    resources(&[&input.project])?;
    if !NAME.is_match(&input.name) || !NAME.is_match(&input.image) {
        return Err(invalid("name or image"));
    }
    if !input.config.iter().all(|(key, value)| admitted(key, value)) {
        return Err(invalid("config"));
    }
    if let Some(profiles) = &input.profiles {
        if profiles.is_empty() || !profiles.iter().all(|profile| NAME.is_match(profile)) {
            return Err(invalid("profiles"));
        }
    }
    if let Some(root) = &input.root {
        if !NAME.is_match(&root.pool) || !size(&root.size) {
            return Err(invalid("root"));
        }
    }
    if !(1..=600).contains(&input.timeout_seconds) {
        return Err(invalid("timeout_seconds"));
    }
    Ok(())
}

/// The keys a create may set: an isolated ID map, explicit non-privileged/non-nesting flags,
/// bounded Orbit CI Scale Set identity markers, and resource limits.
fn admitted(key: &str, value: &str) -> bool {
    match key {
        "security.idmap.isolated" => value == "true",
        "security.privileged" | "security.nesting" => value == "false",
        "user.orbit.ci-scaleset-owner" | "user.orbit.ci-scaleset-run" => {
            (1..=128).contains(&value.len())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }
        "user.orbit.ci-scaleset-fingerprint" => {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
        "limits.cpu" | "limits.processes" => count(value),
        "limits.memory" => size(value),
        _ => false,
    }
}

/// A size such as `8GiB` or `40GiB`: a whole number and a binary unit.
fn size(value: &str) -> bool {
    ["KiB", "MiB", "GiB", "TiB"]
        .iter()
        .any(|unit| value.strip_suffix(unit).is_some_and(count))
}

/// Waits for a background create within the budget; a synchronous success is already settled.
fn settle(incus: &NodeSystem, answer: Answer, url: &str) -> Result<(), Failure> {
    let operation = match answer {
        Answer::Sync(_) => return Ok(()),
        Answer::Async(operation) => operation,
        Answer::Error(code, error) => {
            return Err(Failure::new(
                API_FAILED,
                format!("POST {url}: {code} {error}"),
            ));
        }
    };
    incus.finished(&operation).map(drop).map_err(|failure| {
        if failure.code == TIMEOUT {
            failure
        } else {
            Failure::new("incus.operation_failed", failure.detail)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    fn order(fake: &Fake) -> Value {
        json!({"socket": fake.socket(), "project": "orbit-instances", "name": "instance-1", "image": "orbit-instance",
            "config": {"security.idmap.isolated": "true", "limits.cpu": "4", "limits.memory": "8GiB"},
            "timeout_seconds": 30})
    }

    #[test]
    fn a_missing_container_is_made_from_the_alias_and_a_repeat_answers_zero() {
        let fake = Fake::new();
        assert_eq!(incus_fixture!(instance_create, &order(&fake)), Ok(1));
        let doc = fake
            .doc("/1.0/instances/instance-1?project=orbit-instances")
            .expect("the container");
        assert_eq!(
            doc["source"],
            json!({"type": "image", "alias": "orbit-instance"})
        );
        assert_eq!(doc["config"]["user.source_image"], "orbit-instance");
        assert_eq!(doc["config"]["security.idmap.isolated"], "true");
        assert!(doc.get("devices").is_none());
        assert_eq!(incus_fixture!(instance_create, &order(&fake)), Ok(0));
    }

    #[test]
    fn a_root_size_overrides_the_root_disk_on_its_pool() {
        let fake = Fake::new();
        let mut input = order(&fake);
        input["root"] = json!({"pool": "orbit-instances", "size": "40GiB"});
        assert_eq!(incus_fixture!(instance_create, &input), Ok(1));
        let doc = fake
            .doc("/1.0/instances/instance-1?project=orbit-instances")
            .expect("the container");
        assert_eq!(
            doc["devices"]["root"],
            json!({"type": "disk", "path": "/", "pool": "orbit-instances", "size": "40GiB"})
        );
    }

    #[test]
    fn explicit_profiles_are_sent_on_create_and_validated() {
        let fake = Fake::new();
        let mut input = order(&fake);
        input["profiles"] = json!(["default", "prepare"]);
        assert_eq!(incus_fixture!(instance_create, &input), Ok(1));
        let doc = fake
            .doc("/1.0/instances/instance-1?project=orbit-instances")
            .expect("the container");
        assert_eq!(doc["profiles"], json!(["default", "prepare"]));

        for bad in [json!([]), json!(["../escape"]), json!([""])] {
            let mut input = order(&fake);
            input["profiles"] = bad;
            assert_eq!(
                incus_fixture!(instance_create, &input)
                    .expect_err("bad profiles")
                    .code,
                "incus.input_invalid"
            );
        }
    }

    #[test]
    fn a_container_from_something_else_is_a_conflict() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/instances/instance-1?project=orbit-instances",
            json!({"name": "instance-1", "config": {"user.source_snapshot": "p/instance-0/seed-abc1234"}}),
        );
        assert_eq!(
            incus_fixture!(instance_create, &order(&fake)).map_err(|failure| failure.code),
            Err("incus.source_conflict")
        );
    }

    #[test]
    fn the_input_is_closed_before_any_request() {
        let fake = Fake::new();
        for (field, value) in [
            ("config", json!({"security.privileged": "true"})),
            ("config", json!({"security.idmap.isolated": "false"})),
            ("config", json!({"raw.lxc": "x"})),
            ("name", json!("../x")),
            ("image", json!("images:ubuntu")),
            ("root", json!({"pool": "p", "size": "lots"})),
            ("timeout_seconds", json!(0)),
            ("command", json!("ls")),
        ] {
            let mut input = order(&fake);
            input[field] = value.clone();
            assert_eq!(
                incus_fixture!(instance_create, &input).map_err(|failure| failure.code),
                Err("incus.input_invalid"),
                "{field} {value}"
            );
        }
        assert_eq!(fake.calls().len(), 0, "no request");
    }
}
