//! Converge one endpoint of a network ACL under its shared writer lock.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Failure, Ids, System, bounded, fs, invalid, lock, parse, strings};

const FAILED: &str = "incus.bridge_endpoint_failed";
const UNRESOLVED: &str = "incus.bridge_endpoint_unresolved";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    project: String,
    acl: String,
    source: String,
    generation_prefix: String,
    lock_path: String,
    record_directory: String,
    endpoint: Endpoint,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    host: Ipv4Addr,
    port: u16,
    docker: bool,
    admitted_at: u64,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Address {
    host: Ipv4Addr,
    port: u16,
}

#[derive(Serialize)]
struct Record {
    #[serde(flatten)]
    endpoint: Endpoint,
    translated: Address,
}

/// Ensures the translated ACL rule and records the admitted generation only after Incus confirms it. Writers of the same
/// ACL and records take the same exclusive lock. A retry rereads the ACL and preserves the newest recorded generation.
///
/// # Errors
///
/// An invalid packet, a held writer lock, a missing or ambiguous Docker mapping, or an ACL or record write that fails.
pub fn bridge_endpoint_ensure(system: &impl System, raw: &Value) -> Result<Value, Failure> {
    let input: Input = parse(raw)?;
    let source = input.source.split_once('/').and_then(|(address, prefix)| {
        Some((address.parse::<Ipv4Addr>().ok()?, prefix.parse::<u8>().ok()?))
    });
    if source.is_none_or(|(_, prefix)| prefix > 32)
        || !bounded(&input.lock_path) || !bounded(&input.record_directory)
        || !valid_prefix(&input.generation_prefix) || !valid_generation(input.endpoint.admitted_at)
        || input.endpoint.port == 0
    {
        return Err(invalid("bridge endpoint"));
    }

    let failed = || Failure::new(FAILED, "cannot converge the named bridge endpoint");
    let path = Path::new(&input.lock_path).parent().ok_or_else(failed)?;
    let root = system.path(path.to_str().ok_or_else(failed)?);
    std::fs::create_dir_all(root).map_err(|_| failed())?;
    let _writer = lock::exclusive(system, &input.lock_path, Duration::ZERO)
        .map_err(|error| {
            if error.code == "host.lock_busy" {
                Failure::new("incus.bridge_endpoint_busy", "the shared bridge writer is busy")
            } else {
                failed()
            }
        })?;
    let target = if input.endpoint.docker {
        let nat = system.exec_bounded(5, &strings(&["/usr/sbin/iptables-save", "-t", "nat"]), 1024 * 1024)
            .map_err(|_| failed())?;
        if nat.code != Some(0) {
            return Err(failed());
        }
        let nat = std::str::from_utf8(&nat.stdout).map_err(|_| failed())?;
        resolve(nat, input.endpoint).ok_or_else(|| Failure::new(UNRESOLVED, "the admitted port has no unique Docker translation"))?
    } else {
        Address { host: input.endpoint.host, port: input.endpoint.port }
    };

    let read = || -> Result<Value, Failure> {
        let value = orbit_executor_incus::acl_read(&json!({"project": input.project, "name": input.acl, "timeout_ms": 4000}))
            .map_err(|_| failed())?;
        let value = serde_json::to_value(value).map_err(|_| failed())?;
        if value["state"] != "present" || !value["etag"].is_string() {
            return Err(failed());
        }
        Ok(value)
    };
    let mut before = read()?;
    let (mut added, mut confirmed) = (false, false);
    for _ in 0..5 {
        let rows = before["egress"].as_array().ok_or_else(failed)?;
        let (desired, first) = render(rows, &input, target);
        let Some(desired) = desired else {
            confirmed = true;
            break;
        };
        let request = json!({"project": input.project, "name": input.acl, "state": "present", "timeout_ms": 4000,
            "etag": before["etag"], "description": before["description"], "config": before["config"],
            "ingress": before["ingress"], "egress": desired});
        let answer = orbit_executor_incus::acl_ensure(&request);
        before = read()?;
        let rows = before["egress"].as_array().ok_or_else(failed)?;
        if render(rows, &input, target).0.is_none() {
            added |= first;
            confirmed = true;
            break;
        }
        if answer.is_err_and(|failure| failure.code != "incus.acl_changed") {
            return Err(failed());
        }
    }
    if !confirmed {
        return Err(failed());
    }
    record(system, &input, target).map_err(|_| failed())?;
    Ok(json!({"host": target.host, "port": target.port, "egress_added": added}))
}

fn valid_prefix(text: &str) -> bool {
    (1..=64).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".:_-".contains(&byte))
}

fn valid_generation(stamp: u64) -> bool {
    (1_000_000_000_000_000..10_000_000_000_000_000).contains(&stamp)
}

fn resolve(nat: &str, endpoint: Endpoint) -> Option<Address> {
    let port = endpoint.port.to_string();
    let host = format!("{}/32", endpoint.host);
    let mut found = None;
    for line in nat.lines().filter(|line| line.starts_with("-A DOCKER ")) {
        let words: Vec<_> = line.split_ascii_whitespace().collect();
        let value = |flag| words.windows(2).find_map(|pair| (pair[0] == flag).then_some(pair[1]));
        if value("-p") != Some("tcp") || value("--dport") != Some(port.as_str()) || value("-j") != Some("DNAT")
            || value("-d").is_some_and(|address| address != "0.0.0.0/0" && address != host)
        {
            continue;
        }
        let (host, port) = value("--to-destination")?.split_once(':')?;
        let address = Address { host: host.parse().ok()?, port: port.parse().ok()? };
        if address.port == 0 || found.replace(address).is_some() {
            return None;
        }
    }
    found
}

fn render(rows: &[Value], input: &Input, target: Address) -> (Option<Vec<Value>>, bool) {
    let target_host = format!("{}/32", target.host);
    let target_port = target.port.to_string();
    let owned = |rule: &Value| {
        let stamp = rule["description"].as_str()?.strip_prefix(&input.generation_prefix)?.parse::<u64>().ok()?;
        if !valid_generation(stamp) || rule["source"] != input.source || rule["destination"] != target_host
            || rule["destination_port"] != target_port || rule["action"] != "allow" || rule["protocol"] != "tcp"
            || rule["state"] != "enabled"
            || ["source_port", "icmp_type", "icmp_code"].iter().any(|key| rule.get(*key).is_some_and(|value| value != ""))
        {
            return None;
        }
        Some(stamp)
    };
    let newest = rows.iter().filter_map(owned).max();
    if newest.is_some_and(|stamp| stamp >= input.endpoint.admitted_at) {
        return (None, false);
    }
    let mut desired: Vec<Value> = rows.iter().filter(|row| owned(row).is_none()).cloned().collect();
    desired.push(json!({"description": format!("{}{}", input.generation_prefix, input.endpoint.admitted_at),
        "source": input.source, "destination": target_host, "destination_port": target_port,
        "action": "allow", "protocol": "tcp", "state": "enabled"}));
    (Some(desired), newest.is_none())
}

fn record(system: &impl System, input: &Input, target: Address) -> std::io::Result<()> {
    let directory = system.path(&input.record_directory);
    std::fs::create_dir_all(&directory)?;
    let prefix = format!("{}-{}-", input.endpoint.host, input.endpoint.port);
    let mut seen = BTreeMap::new();
    for entry in std::fs::read_dir(&directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stamp) = name.to_str().and_then(|name| name.strip_prefix(&prefix))
            .and_then(|name| name.strip_suffix(".json")).and_then(|stamp| stamp.parse::<u64>().ok())
        else {
            continue;
        };
        if !entry.file_type()?.is_file() || !valid_generation(stamp) {
            return Err(std::io::Error::other("invalid endpoint record"));
        }
        seen.insert(stamp, entry.path());
    }
    let stamp = input.endpoint.admitted_at;
    let newest = seen.keys().next_back().copied().unwrap_or(stamp).max(stamp);
    if stamp == newest {
        let row = Record { endpoint: input.endpoint, translated: target };
        let mut bytes = serde_json::to_vec(&row)?;
        bytes.push(b'\n');
        let path = directory.join(format!("{prefix}{stamp}.json"));
        fs::ensure(&path, &bytes, Ids { uid: 0, gid: 0, mode: 0o644 })?;
    }
    for (generation, path) in seen {
        if generation < newest {
            std::fs::remove_file(path)?;
        }
    }
    std::fs::File::open(directory)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> Input {
        serde_json::from_value(json!({"project":"default","acl":"sample", "source":"10.253.0.0/24",
            "generation_prefix":"endpoint:", "lock_path":"/tmp/writer", "record_directory":"/tmp/records",
            "endpoint":{"host":"10.253.0.1","port":1025,"docker":true,"admitted_at":1_800_000_000_000_100_u64}})).unwrap()
    }

    #[test]
    fn resolves_only_a_unique_exact_tcp_publication() {
        let input = input();
        let line = "-A DOCKER -d 10.253.0.1/32 -p tcp -m tcp --dport 1025 -j DNAT --to-destination 172.25.0.4:1025";
        assert_eq!(resolve(line, input.endpoint).map(|address| (address.host.to_string(), address.port)), Some(("172.25.0.4".into(), 1025)));
        assert!(resolve(&format!("{line}\n{line}"), input.endpoint).is_none());
        assert!(resolve(&line.replace(" -p tcp ", " -p udp "), input.endpoint).is_none());
    }

    #[test]
    fn restamping_the_same_tuple_preserves_foreign_rules_and_never_admits_it_twice() {
        let mut input = input();
        let target = Address { host: "172.25.0.4".parse().unwrap(), port: 1025 };
        let foreign = json!({"description":"manual"});
        let (rows, first) = render(std::slice::from_ref(&foreign), &input, target);
        let rows = rows.unwrap();
        assert_eq!(rows[0], foreign);
        assert!(first);
        input.endpoint.admitted_at += 1;
        let (restamped, first) = render(&rows, &input, target);
        let restamped = restamped.unwrap();
        assert_eq!(rows.len(), restamped.len());
        assert!(!first);
        input.endpoint.admitted_at -= 2;
        assert!(render(&restamped, &input, target).0.is_none());
    }
}
