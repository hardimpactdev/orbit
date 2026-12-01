//! `incus.project.ensure` and `incus.project.read`: one Incus project.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::acl_read::string_map;
use crate::instance::count;
use crate::{connect, input, not_converged, Failure, NAME};

const UNSET_KEY: &str = "restricted.devices.disk.paths";

/// What `incus.project.read` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProjectRead {
    /// Incus holds no such project.
    Absent,
    /// The project as Incus holds it.
    Present {
        /// Its description.
        description: String,
        /// Its configuration, as a map of strings.
        config: BTreeMap<String, String>,
        /// The URL of each resource that uses it.
        used_by: Vec<String>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    state: crate::State,
    timeout_ms: u64,
    #[serde(default)]
    config: BTreeMap<String, String>,
    /// Keys that must be absent. Only `restricted.devices.disk.paths` is admitted.
    #[serde(default)]
    unset: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadInput {
    #[serde(default)]
    socket: Option<String>,
    name: String,
    timeout_ms: u64,
}

/// Converge selected configuration keys of one project, or remove the project when nothing uses it.
///
/// A key named in `unset` is removed. A repeat that finds every key right changes nothing.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.project_in_use`, `incus.operation_timeout`, `incus.api_failed` or
/// `incus.not_converged`.
pub fn project_ensure(raw: &Value) -> Result<u32, Failure> {
    let input: EnsureInput = input(raw)?;
    if !wanted(&input) {
        return Err(Failure::new(
            "incus.input_invalid",
            "the configuration is outside the closed list, or unset names another key",
        ));
    }
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[&input.name])?;
    let path = format!("/1.0/projects/{}", input.name);
    let found = client.get(&path)?;
    match input.state {
        crate::State::Absent => remove(&client, &path, &input, found),
        crate::State::Present => apply(&client, &path, &input, found),
    }
}

/// Read one project. It never writes.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.operation_timeout` or `incus.api_failed`.
pub fn project_read(raw: &Value) -> Result<ProjectRead, Failure> {
    let input: ReadInput = input(raw)?;
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[&input.name])?;
    let path = format!("/1.0/projects/{}", input.name);
    let Some((project, _)) = client.get(&path)? else {
        return Ok(ProjectRead::Absent);
    };
    present(&project, &input.name, &path)
}

fn wanted(input: &EnsureInput) -> bool {
    let unset_ok = input.unset.iter().all(|key| key == UNSET_KEY)
        && !input.unset.iter().any(|key| input.config.contains_key(key));
    match input.state {
        crate::State::Present => {
            unset_ok && input.config.iter().all(|(key, value)| admitted(key, value))
        }
        crate::State::Absent => unset_ok && input.config.is_empty() && input.unset.is_empty(),
    }
}

fn admitted(key: &str, value: &str) -> bool {
    let flag = matches!(value, "true" | "false");
    let choice = matches!(value, "allow" | "block" | "managed" | "deny");
    match key {
        "features.images"
        | "features.profiles"
        | "features.networks"
        | "features.storage.volumes"
        | "restricted" => flag,
        "restricted.containers.privilege" => matches!(value, "unprivileged" | "isolated" | "allow"),
        "restricted.devices.disk"
        | "restricted.devices.proxy"
        | "restricted.snapshots"
        | "restricted.containers.nesting"
        | "restricted.containers.interception"
        | "restricted.containers.lowlevel" => choice,
        "restricted.networks.access" => value.split(',').all(|name| NAME.is_match(name)),
        "limits.virtual-machines" => value == "0" || count(value),
        _ => false,
    }
}

fn remove(
    client: &crate::NodeSystem,
    path: &str,
    input: &EnsureInput,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let Some((project, _)) = found else {
        return Ok(0);
    };
    owned(&project, &input.name)?;
    if users(&project)? {
        return Err(Failure::new(
            "incus.project_in_use",
            format!("{} is in use", input.name),
        ));
    }
    client.change("DELETE", path, None, None)?;
    match client.get(path)? {
        None => Ok(1),
        Some(_) => Err(not_converged(&input.name)),
    }
}

fn apply(
    client: &crate::NodeSystem,
    path: &str,
    input: &EnsureInput,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let change = match found {
        None => client.change(
            "POST",
            "/1.0/projects",
            Some(&json!({ "name": input.name, "config": input.config })),
            None,
        ),
        Some((project, etag)) => {
            owned(&project, &input.name)?;
            if holds(&project, input) {
                return Ok(0);
            }
            client.change(
                "PATCH",
                path,
                Some(&json!({ "config": patch(input) })),
                etag.as_deref(),
            )
        }
    };
    change?;
    match client.get(path)? {
        Some((project, _)) if holds(&project, input) => Ok(1),
        _ => Err(not_converged(&input.name)),
    }
}

fn patch(input: &EnsureInput) -> BTreeMap<String, String> {
    let mut config = input.config.clone();
    for key in &input.unset {
        config.insert(key.clone(), String::new());
    }
    config
}

fn holds(project: &Value, input: &EnsureInput) -> bool {
    let Some(config) = project.get("config") else {
        return false;
    };
    input
        .config
        .iter()
        .all(|(key, value)| config.get(key).and_then(Value::as_str) == Some(value.as_str()))
        && input.unset.iter().all(|key| config.get(key).is_none())
}

fn owned(project: &Value, name: &str) -> Result<(), Failure> {
    if project.get("name").and_then(Value::as_str) == Some(name) {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.api_failed",
            "the project answer names another project",
        ))
    }
}

fn users(project: &Value) -> Result<bool, Failure> {
    match project.get("used_by") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Array(users)) => Ok(!users.is_empty()),
        Some(_) => Err(Failure::new("incus.api_failed", "used_by is not a list")),
    }
}

fn present(project: &Value, name: &str, path: &str) -> Result<ProjectRead, Failure> {
    let malformed = |what: &str| Failure::new("incus.api_failed", format!("{path}: {what}"));
    owned(project, name)?;
    let description = project
        .get("description")
        .and_then(Value::as_str)
        .ok_or_else(|| malformed("no description"))?
        .to_owned();
    let config = string_map(
        project
            .get("config")
            .ok_or_else(|| malformed("no config"))?,
    )
    .ok_or_else(|| malformed("a config value that is not a string"))?;
    let used_by = match project
        .get("used_by")
        .ok_or_else(|| malformed("no used_by"))?
    {
        Value::Null => Vec::new(),
        Value::Array(users) => users
            .iter()
            .map(|user| user.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| malformed("used_by is not a list of strings"))?,
        _ => return Err(malformed("used_by is not a list of strings")),
    };
    Ok(ProjectRead::Present {
        description,
        config,
        used_by,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    fn config() -> Value {
        json!({
            "features.images": "true",
            "features.profiles": "true",
            "features.networks": "false",
            "restricted": "true",
            "restricted.networks.access": "br0",
            "restricted.containers.privilege": "isolated",
            "restricted.devices.disk": "allow",
            "restricted.devices.proxy": "allow",
            "restricted.snapshots": "allow",
            "limits.virtual-machines": "0"
        })
    }

    fn order(socket: &str, state: &str, config: &Value, unset: &Value) -> Value {
        json!({ "socket": socket, "name": "inst", "state": state, "config": config, "unset": unset, "timeout_ms": 5000 })
    }

    #[test]
    fn a_missing_project_is_created_and_a_repeat_only_reads() {
        let fake = Fake::new();
        let body = order(&fake.socket(), "present", &config(), &json!([]));
        assert_eq!(project_ensure(&body).expect("create"), 1);
        assert_eq!(project_ensure(&body).expect("again"), 0);
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "POST", "GET", "GET"]);
        assert_eq!(
            fake.doc("/1.0/projects/inst").expect("stored")["config"]["features.networks"],
            "false"
        );
    }

    #[test]
    fn an_unset_key_is_removed_and_a_repeat_only_reads() {
        let fake = Fake::new();
        let mut stored = config();
        stored["restricted.devices.disk.paths"] = json!("/");
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "inst", "description": "", "config": stored, "used_by": [] }),
        );
        fake.insert(
            "/1.0/projects/other",
            json!({ "name": "other", "config": { "restricted": "false" } }),
        );
        let body = order(
            &fake.socket(),
            "present",
            &config(),
            &json!(["restricted.devices.disk.paths"]),
        );
        assert_eq!(project_ensure(&body).expect("patch"), 1);
        assert_eq!(fake.calls()[1].method, "PATCH");
        assert_eq!(fake.calls()[1].if_match.as_deref(), Some("\"t1\""));
        assert!(fake.doc("/1.0/projects/inst").expect("doc")["config"]
            .get("restricted.devices.disk.paths")
            .is_none());
        assert_eq!(project_ensure(&body).expect("again"), 0);
        assert_eq!(
            fake.doc("/1.0/projects/other").expect("other")["config"]["restricted"],
            "false"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "PATCH")
                .count(),
            1
        );
    }

    #[test]
    fn a_read_answers_config_and_a_bad_input_writes_nothing() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "inst", "description": "", "config": config(), "used_by": null }),
        );
        let read = project_read(&json!({ "socket": socket, "name": "inst", "timeout_ms": 5000 }))
            .expect("read");
        assert!(matches!(read, ProjectRead::Present { used_by, .. } if used_by.is_empty()));
        for body in [
            order(
                &socket,
                "present",
                &json!({ "security.privileged": "true" }),
                &json!([]),
            ),
            order(&socket, "present", &config(), &json!(["restricted"])),
            json!({ "socket": socket, "name": "inst", "state": "absent", "timeout_ms": 5000, "extra": 1 }),
        ] {
            assert_eq!(
                project_ensure(&body).expect_err("input").code,
                "incus.input_invalid"
            );
        }
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn absence_deletes_only_an_unused_project() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert("/1.0/projects/inst", json!({ "name": "inst", "description": "", "config": {}, "used_by": ["/1.0/instances/app"] }));
        let absent = order(&socket, "absent", &json!({}), &json!([]));
        assert_eq!(
            project_ensure(&absent).expect_err("used").code,
            "incus.project_in_use"
        );
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "other", "description": "", "config": {}, "used_by": [] }),
        );
        assert_eq!(
            project_ensure(&absent).expect_err("name").code,
            "incus.api_failed"
        );
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "inst", "description": "", "config": {}, "used_by": [] }),
        );
        assert_eq!(project_ensure(&absent).expect("delete"), 1);
        assert_eq!(project_ensure(&absent).expect("again"), 0);
        assert!(fake.doc("/1.0/projects/inst").is_none());
    }
}
