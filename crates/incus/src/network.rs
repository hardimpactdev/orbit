//! `incus.network.ensure`: one managed bridge in one project, or its absence.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{connect, not_converged, plain, Failure, State, NAME};

/// Network request parameters for the Incus client.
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
    /// Desired presence or running state.
    pub state: State,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
    /// Present only, and only `bridge`.
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    /// Configuration keys and their values.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
}

/// Converge one managed bridge, or remove it when nothing uses it.
///
/// Present creates the bridge or merges the given configuration keys, and sends the description read with the `ETag`.
/// An existing address that differs is refused before any write. Absent deletes the bridge only when it is managed,
/// its type is `bridge` and `used_by` is empty. A network whose `project` is not the requested one is not this bridge.
/// A project other than `default` is written only when its `features.networks` is `true`. A repeat answers 0.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.network_type`, `incus.network_unmanaged`, `incus.network_address`,
/// `incus.network_in_use`, `incus.network_project`, `incus.operation_timeout`, `incus.api_failed` or
/// `incus.not_converged`.
pub fn network_ensure(input: &Input) -> Result<u32, Failure> {
    if !wanted(input) {
        return Err(Failure::new(
            "incus.input_invalid",
            "present takes type bridge and a closed configuration; absent takes neither",
        ));
    }
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.name],
    )?;
    let path = format!("/1.0/networks/{}?project={}", input.name, input.project);
    let found = client.get(&path)?;
    match input.state {
        State::Absent => remove(&client, &path, input, found),
        State::Present => apply(&client, &path, input, found),
    }
}

fn wanted(input: &Input) -> bool {
    match input.state {
        State::Present => input.kind.as_deref() == Some("bridge") && admitted(&input.config),
        State::Absent => input.kind.is_none() && input.config.is_empty(),
    }
}

fn admitted(config: &BTreeMap<String, String>) -> bool {
    config.contains_key("ipv4.address")
        && config.iter().all(|(key, value)| match key.as_str() {
            "ipv4.address" => cidr(value),
            "ipv4.dhcp.ranges" => plain(value) && value.len() <= 256,
            "ipv4.nat" => matches!(value.as_str(), "true" | "false"),
            "ipv6.address" => value == "none",
            "raw.dnsmasq" => value == "port=0",
            "security.acls" => value.split(',').all(|name| NAME.is_match(name)),
            "security.acls.default.ingress.action" | "security.acls.default.egress.action" => {
                matches!(value.as_str(), "allow" | "reject" | "drop")
            }
            _ => false,
        })
}

fn cidr(value: &str) -> bool {
    let Some((address, prefix)) = value.split_once('/') else {
        return false;
    };
    let Ok(prefix) = prefix.parse::<u8>() else {
        return false;
    };
    if prefix > 32 {
        return false;
    }
    let parts: Vec<&str> = address.split('.').collect();
    parts.len() == 4
        && parts
            .iter()
            .all(|part| part.parse::<u8>().is_ok() && (part.len() == 1 || !part.starts_with('0')))
}

fn remove(
    client: &crate::NodeSystem,
    path: &str,
    input: &Input,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let Some((network, _)) = found else {
        return Ok(0);
    };
    owned(&network, &input.name, &input.project)?;
    bridge(&network)?;
    if users(&network)? {
        return Err(Failure::new(
            "incus.network_in_use",
            format!("{} is in use", input.name),
        ));
    }
    require_owner(client, &input.project)?;
    client.change("DELETE", path, None, None)?;
    match client.get(path)? {
        None => Ok(1),
        Some(_) => Err(not_converged(&input.name)),
    }
}

fn apply(
    client: &crate::NodeSystem,
    path: &str,
    input: &Input,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let change = match found {
        None => {
            require_owner(client, &input.project)?;
            client.change(
                "POST",
                &format!("/1.0/networks?project={}", input.project),
                Some(&json!({ "name": input.name, "type": "bridge", "config": input.config })),
                None,
            )
        }
        Some((network, etag)) => {
            owned(&network, &input.name, &input.project)?;
            bridge(&network)?;
            if address_conflict(&network, &input.config) {
                return Err(Failure::new(
                    "incus.network_address",
                    "the bridge address differs",
                ));
            }
            if holds(&network, &input.config) {
                return Ok(0);
            }
            require_owner(client, &input.project)?;
            client.change(
                "PATCH",
                path,
                Some(&json!({ "config": input.config, "description": description_of(&network)? })),
                etag.as_deref(),
            )
        }
    };
    change?;
    match client.get(path)? {
        Some((network, _))
            if owned(&network, &input.name, &input.project).is_ok()
                && holds(&network, &input.config) =>
        {
            Ok(1)
        }
        _ => Err(not_converged(&input.name)),
    }
}

/// This network is the requested one only when `name` and `project` match the request.
///
/// Incus fills `project` from the project that holds the network. A restricted project with `features.networks`
/// can still be served a named bridge from `default`, and that body's `project` is `default`. That bridge is not
/// this one: it is not accepted, and no write is planned.
fn owned(network: &Value, name: &str, project: &str) -> Result<(), Failure> {
    if network.get("name").and_then(Value::as_str) != Some(name) {
        return Err(Failure::new(
            "incus.api_failed",
            "the network answer names another network",
        ));
    }
    if network.get("project").and_then(Value::as_str) != Some(project) {
        return Err(Failure::new(
            "incus.api_failed",
            "the network answer names another project",
        ));
    }
    Ok(())
}

fn bridge(network: &Value) -> Result<(), Failure> {
    if network.get("type").and_then(Value::as_str) != Some("bridge") {
        return Err(Failure::new(
            "incus.network_type",
            "the network is not a bridge",
        ));
    }
    if network.get("managed").and_then(Value::as_bool) != Some(true) {
        return Err(Failure::new(
            "incus.network_unmanaged",
            "the bridge is not managed",
        ));
    }
    Ok(())
}

/// The description on the network just read. Incus stores an empty description when a `PATCH` omits it.
fn description_of(network: &Value) -> Result<&str, Failure> {
    match network.get("description") {
        None | Some(Value::Null) => Ok(""),
        Some(Value::String(text)) => Ok(text),
        Some(_) => Err(Failure::new(
            "incus.api_failed",
            "description is not a string",
        )),
    }
}

/// Refuses a write unless the requested project is the one Incus would store the network in.
///
/// Incus uses the requested project only when `features.networks` is `true`. Otherwise the network lives in `default`.
/// The `default` project is that owner either way, so naming it needs no further read. A bridge shared from `default`
/// is refused from the network's own `project` before this check.
fn require_owner(client: &crate::NodeSystem, project: &str) -> Result<(), Failure> {
    if project == "default" {
        return Ok(());
    }
    let Some((record, _)) = client.get(&format!("/1.0/projects/{project}"))? else {
        return Err(Failure::new("incus.api_failed", "the project is missing"));
    };
    if record.get("name").and_then(Value::as_str) != Some(project) {
        return Err(Failure::new(
            "incus.api_failed",
            "the project answer names another project",
        ));
    }
    if record
        .pointer("/config/features.networks")
        .and_then(Value::as_str)
        == Some("true")
    {
        return Ok(());
    }
    Err(Failure::new(
        "incus.network_project",
        "the project does not own its networks",
    ))
}

fn address_conflict(network: &Value, config: &BTreeMap<String, String>) -> bool {
    network
        .get("config")
        .and_then(|config| config.get("ipv4.address"))
        .and_then(Value::as_str)
        .is_some_and(|address| Some(address) != config.get("ipv4.address").map(String::as_str))
}

fn holds(network: &Value, wanted: &BTreeMap<String, String>) -> bool {
    let Some(config) = network.get("config") else {
        return false;
    };
    wanted
        .iter()
        .all(|(key, value)| config.get(key).and_then(Value::as_str) == Some(value.as_str()))
}

fn users(network: &Value) -> Result<bool, Failure> {
    match network.get("used_by") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Array(users)) => Ok(!users.is_empty()),
        Some(_) => Err(Failure::new("incus.api_failed", "used_by is not a list")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    fn present(socket: &str, config: &Value) -> Value {
        json!({
            "socket": socket,
            "project": "default",
            "name": "br0",
            "state": "present",
            "type": "bridge",
            "config": config,
            "timeout_ms": 5000
        })
    }

    fn config() -> Value {
        json!({
            "ipv4.address": "10.0.0.1/24",
            "ipv4.nat": "true",
            "ipv4.dhcp.ranges": "10.0.0.2-10.0.0.254",
            "ipv6.address": "none",
            "raw.dnsmasq": "port=0",
            "security.acls": "br0-egress",
            "security.acls.default.ingress.action": "reject",
            "security.acls.default.egress.action": "reject"
        })
    }

    #[test]
    fn a_missing_bridge_is_created_and_a_repeat_only_reads() {
        let fake = Fake::new();
        let body = present(&fake.socket(), &config());
        assert_eq!(incus_fixture!(network_ensure, &body).expect("create"), 1);
        assert_eq!(incus_fixture!(network_ensure, &body).expect("again"), 0);
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "POST", "GET", "GET"]);
        let doc = fake
            .doc("/1.0/networks/br0?project=default")
            .expect("stored");
        assert_eq!(doc["type"], "bridge");
        assert_eq!(doc["config"]["ipv4.address"], "10.0.0.1/24");
        assert_eq!(doc["config"]["security.acls"], "br0-egress");
    }

    #[test]
    fn a_matching_bridge_changes_nothing_and_a_differing_key_is_patched() {
        let fake = Fake::new();
        let mut stored = config();
        stored["ipv4.dhcp.ranges"] = json!("10.0.0.10-10.0.0.20");
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({
                "name": "br0",
                "type": "bridge",
                "managed": true,
                "description": "container host",
                "config": stored,
                "used_by": []
            }),
        );
        fake.insert(
            "/1.0/networks/other?project=default",
            json!({ "name": "other", "type": "bridge" }),
        );
        let body = present(&fake.socket(), &config());
        assert_eq!(incus_fixture!(network_ensure, &body).expect("patch"), 1);
        assert_eq!(fake.calls()[1].method, "PATCH");
        assert_eq!(fake.calls()[1].if_match.as_deref(), Some("\"t1\""));
        assert_eq!(fake.calls()[1].body["description"], "container host");
        assert_eq!(incus_fixture!(network_ensure, &body).expect("again"), 0);
        let doc = fake.doc("/1.0/networks/br0?project=default").expect("doc");
        assert_eq!(doc["config"]["ipv4.dhcp.ranges"], "10.0.0.2-10.0.0.254");
        assert_eq!(doc["description"], "container host");
        assert_eq!(
            fake.doc("/1.0/networks/other?project=default")
                .expect("other")["name"],
            "other"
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
    fn a_different_address_type_or_unmanaged_bridge_is_refused_before_a_write() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "bridge", "managed": true, "config": { "ipv4.address": "10.1.0.1/24" } }),
        );
        assert_eq!(
            incus_fixture!(network_ensure, &present(&socket, &config()))
                .expect_err("address")
                .code,
            "incus.network_address"
        );
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "physical", "managed": true, "config": config() }),
        );
        assert_eq!(
            incus_fixture!(network_ensure, &present(&socket, &config()))
                .expect_err("type")
                .code,
            "incus.network_type"
        );
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "bridge", "managed": false, "config": config() }),
        );
        assert_eq!(
            incus_fixture!(network_ensure, &present(&socket, &config()))
                .expect_err("managed")
                .code,
            "incus.network_unmanaged"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn absence_deletes_only_an_unused_bridge_and_a_bad_input_writes_nothing() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "bridge", "managed": true, "used_by": ["/1.0/instances/app"] }),
        );
        let absent = json!({
            "socket": socket, "project": "default", "name": "br0", "state": "absent", "timeout_ms": 5000
        });
        assert_eq!(
            incus_fixture!(network_ensure, &absent)
                .expect_err("used")
                .code,
            "incus.network_in_use"
        );
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "bridge", "managed": true, "used_by": [] }),
        );
        assert_eq!(incus_fixture!(network_ensure, &absent).expect("delete"), 1);
        assert_eq!(incus_fixture!(network_ensure, &absent).expect("again"), 0);
        assert!(fake.doc("/1.0/networks/br0?project=default").is_none());
        let calls = fake.calls().len();
        for body in [
            json!({ "socket": socket, "project": "default", "name": "br0", "state": "present", "type": "ovn", "config": config(), "timeout_ms": 5000 }),
            json!({ "socket": socket, "project": "default", "name": "br0", "state": "present", "type": "bridge", "config": { "ipv4.address": "10.0.0.1/24", "dns.mode": "none" }, "timeout_ms": 5000 }),
            json!({ "socket": socket, "project": "default", "name": "br0", "state": "absent", "config": config(), "timeout_ms": 5000, "extra": 1 }),
        ] {
            assert_eq!(
                incus_fixture!(network_ensure, &body)
                    .expect_err("input")
                    .code,
                "incus.input_invalid"
            );
        }
        assert_eq!(fake.calls().len(), calls);
    }

    #[test]
    fn absence_of_another_type_or_an_unmanaged_bridge_only_reads() {
        let fake = Fake::new();
        let socket = fake.socket();
        let absent = json!({
            "socket": socket, "project": "default", "name": "br0", "state": "absent", "timeout_ms": 5000
        });
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "physical", "managed": true, "used_by": [] }),
        );
        assert_eq!(
            incus_fixture!(network_ensure, &absent)
                .expect_err("type")
                .code,
            "incus.network_type"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .map(|call| call.method.as_str())
                .collect::<Vec<_>>(),
            ["GET"]
        );
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "bridge", "managed": false, "used_by": [] }),
        );
        assert_eq!(
            incus_fixture!(network_ensure, &absent)
                .expect_err("unmanaged")
                .code,
            "incus.network_unmanaged"
        );
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "bridge", "used_by": [] }),
        );
        assert_eq!(
            incus_fixture!(network_ensure, &absent)
                .expect_err("missing")
                .code,
            "incus.network_unmanaged"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
        assert!(fake.doc("/1.0/networks/br0?project=default").is_some());
    }

    #[test]
    fn a_project_without_its_own_networks_is_not_mutated() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert(
            "/1.0/projects/apps",
            json!({ "name": "apps", "config": { "features.networks": "false" } }),
        );
        let present = json!({
            "socket": socket,
            "project": "apps",
            "name": "br0",
            "state": "present",
            "type": "bridge",
            "config": config(),
            "timeout_ms": 5000
        });
        assert_eq!(
            incus_fixture!(network_ensure, &present)
                .expect_err("create")
                .code,
            "incus.network_project"
        );
        fake.insert(
            "/1.0/networks/br0?project=apps",
            json!({
                "name": "br0",
                "type": "bridge",
                "managed": true,
                "description": "shared",
                "config": { "ipv4.address": "10.0.0.1/24" },
                "used_by": []
            }),
        );
        assert_eq!(
            incus_fixture!(network_ensure, &present)
                .expect_err("patch")
                .code,
            "incus.network_project"
        );
        let absent = json!({
            "socket": socket, "project": "apps", "name": "br0", "state": "absent", "timeout_ms": 5000
        });
        assert_eq!(
            incus_fixture!(network_ensure, &absent)
                .expect_err("delete")
                .code,
            "incus.network_project"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
        assert_eq!(
            fake.doc("/1.0/networks/br0?project=apps").expect("kept")["description"],
            "shared"
        );
    }

    #[test]
    fn a_project_that_owns_its_networks_is_created() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/projects/nets",
            json!({ "name": "nets", "config": { "features.networks": "true" } }),
        );
        let mut body = present(&fake.socket(), &config());
        body["project"] = json!("nets");
        assert_eq!(incus_fixture!(network_ensure, &body).expect("create"), 1);
        assert!(fake
            .calls()
            .iter()
            .any(|call| call.method == "POST" && call.target == "/1.0/networks?project=nets"));
        assert_eq!(
            fake.doc("/1.0/networks/br0?project=nets").expect("stored")["config"]["ipv4.address"],
            "10.0.0.1/24"
        );
    }

    #[test]
    fn a_matching_shared_bridge_is_not_this_bridge() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert(
            "/1.0/projects/apps",
            json!({
                "name": "apps",
                "config": {
                    "features.networks": "true",
                    "restricted": "true",
                    "restricted.networks.access": "br0"
                }
            }),
        );
        fake.insert(
            "/1.0/networks/br0?project=apps",
            json!({
                "name": "br0",
                "project": "default",
                "type": "bridge",
                "managed": true,
                "description": "shared",
                "config": config(),
                "used_by": []
            }),
        );
        let present = json!({
            "socket": socket,
            "project": "apps",
            "name": "br0",
            "state": "present",
            "type": "bridge",
            "config": config(),
            "timeout_ms": 5000
        });
        let error = incus_fixture!(network_ensure, &present).expect_err("shared");
        assert_eq!(error.code, "incus.api_failed");
        assert_eq!(error.detail, "the network answer names another project");
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
        let kept = fake.doc("/1.0/networks/br0?project=apps").expect("kept");
        assert_eq!(kept["project"], "default");
        assert_eq!(kept["description"], "shared");
        assert_eq!(kept["config"], config());
        fake.insert(
            "/1.0/networks/br0?project=apps",
            json!({
                "name": "br0",
                "project": "default",
                "type": "bridge",
                "managed": true,
                "description": "shared",
                "config": { "ipv4.address": "10.0.0.1/24" },
                "used_by": []
            }),
        );
        assert_eq!(
            incus_fixture!(network_ensure, &present)
                .expect_err("differing")
                .code,
            "incus.api_failed"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
        let kept = fake.doc("/1.0/networks/br0?project=apps").expect("kept");
        assert_eq!(kept["description"], "shared");
        assert_eq!(kept["config"], json!({ "ipv4.address": "10.0.0.1/24" }));
    }
}
