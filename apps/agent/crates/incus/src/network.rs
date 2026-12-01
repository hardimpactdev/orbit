//! `incus.network.ensure`: one managed bridge in one project, or its absence.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{connect, input, not_converged, plain, Failure, State, NAME};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    name: String,
    state: State,
    timeout_ms: u64,
    /// Present only, and only `bridge`.
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    config: BTreeMap<String, String>,
}

/// Converge one managed bridge, or remove it when nothing uses it.
///
/// Present creates the bridge or merges the given configuration keys. An existing address that differs is refused before
/// any write. Absent deletes the bridge only when `used_by` is empty. A repeat answers 0.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.network_type`, `incus.network_unmanaged`, `incus.network_address`,
/// `incus.network_in_use`, `incus.operation_timeout`, `incus.api_failed` or `incus.not_converged`.
pub fn network_ensure(raw: &Value) -> Result<u32, Failure> {
    let input: Input = input(raw)?;
    if !wanted(&input) {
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
        State::Absent => remove(&client, &path, &input.name, found),
        State::Present => apply(&client, &path, &input, found),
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
    name: &str,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let Some((network, _)) = found else {
        return Ok(0);
    };
    owned(&network, name)?;
    if users(&network)? {
        return Err(Failure::new(
            "incus.network_in_use",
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
    input: &Input,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let change = match found {
        None => client.change(
            "POST",
            &format!("/1.0/networks?project={}", input.project),
            Some(&json!({ "name": input.name, "type": "bridge", "config": input.config })),
            None,
        ),
        Some((network, etag)) => {
            owned(&network, &input.name)?;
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
            client.change(
                "PATCH",
                path,
                Some(&json!({ "config": input.config })),
                etag.as_deref(),
            )
        }
    };
    change?;
    match client.get(path)? {
        Some((network, _))
            if owned(&network, &input.name).is_ok() && holds(&network, &input.config) =>
        {
            Ok(1)
        }
        _ => Err(not_converged(&input.name)),
    }
}

fn owned(network: &Value, name: &str) -> Result<(), Failure> {
    if network.get("name").and_then(Value::as_str) == Some(name) {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.api_failed",
            "the network answer names another network",
        ))
    }
}

fn bridge(network: &Value) -> Result<(), Failure> {
    if network.get("type").and_then(Value::as_str) != Some("bridge") {
        return Err(Failure::new(
            "incus.network_type",
            "the network is not a bridge",
        ));
    }
    if network.get("managed").and_then(Value::as_bool) == Some(false) {
        return Err(Failure::new(
            "incus.network_unmanaged",
            "the bridge is not managed",
        ));
    }
    Ok(())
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
        assert_eq!(network_ensure(&body).expect("create"), 1);
        assert_eq!(network_ensure(&body).expect("again"), 0);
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
            json!({ "name": "br0", "type": "bridge", "managed": true, "config": stored, "used_by": [] }),
        );
        fake.insert(
            "/1.0/networks/other?project=default",
            json!({ "name": "other", "type": "bridge" }),
        );
        let body = present(&fake.socket(), &config());
        assert_eq!(network_ensure(&body).expect("patch"), 1);
        assert_eq!(fake.calls()[1].method, "PATCH");
        assert_eq!(fake.calls()[1].if_match.as_deref(), Some("\"t1\""));
        assert_eq!(network_ensure(&body).expect("again"), 0);
        assert_eq!(
            fake.doc("/1.0/networks/br0?project=default").expect("doc")["config"]
                ["ipv4.dhcp.ranges"],
            "10.0.0.2-10.0.0.254"
        );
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
            network_ensure(&present(&socket, &config()))
                .expect_err("address")
                .code,
            "incus.network_address"
        );
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "physical", "managed": true, "config": config() }),
        );
        assert_eq!(
            network_ensure(&present(&socket, &config()))
                .expect_err("type")
                .code,
            "incus.network_type"
        );
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "bridge", "managed": false, "config": config() }),
        );
        assert_eq!(
            network_ensure(&present(&socket, &config()))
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
            json!({ "name": "br0", "type": "bridge", "used_by": ["/1.0/instances/app"] }),
        );
        let absent = json!({
            "socket": socket, "project": "default", "name": "br0", "state": "absent", "timeout_ms": 5000
        });
        assert_eq!(
            network_ensure(&absent).expect_err("used").code,
            "incus.network_in_use"
        );
        fake.insert(
            "/1.0/networks/br0?project=default",
            json!({ "name": "br0", "type": "bridge", "used_by": [] }),
        );
        assert_eq!(network_ensure(&absent).expect("delete"), 1);
        assert_eq!(network_ensure(&absent).expect("again"), 0);
        assert!(fake.doc("/1.0/networks/br0?project=default").is_none());
        let calls = fake.calls().len();
        for body in [
            json!({ "socket": socket, "project": "default", "name": "br0", "state": "present", "type": "ovn", "config": config(), "timeout_ms": 5000 }),
            json!({ "socket": socket, "project": "default", "name": "br0", "state": "present", "type": "bridge", "config": { "ipv4.address": "10.0.0.1/24", "dns.mode": "none" }, "timeout_ms": 5000 }),
            json!({ "socket": socket, "project": "default", "name": "br0", "state": "absent", "config": config(), "timeout_ms": 5000, "extra": 1 }),
        ] {
            assert_eq!(
                network_ensure(&body).expect_err("input").code,
                "incus.input_invalid"
            );
        }
        assert_eq!(fake.calls().len(), calls);
    }
}
