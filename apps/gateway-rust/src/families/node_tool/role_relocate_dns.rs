//! Private DNS publication for dedicated Ingress relocation.
use std::collections::{BTreeMap, BTreeSet};

use orbit_executor_core::action::Action;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    engine,
    route_engine::{Outputs, Step, config_apply, config_file, invalid, observation, owner, text},
};

const RECORDS: &str = "/etc/dnsmasq.d/orbit-records.conf";
const CATALOG: &str = "/var/lib/orbit/private-dns/catalog.json";
const SOCKET: &str = "orbit-private-dns.socket";

pub(super) struct Publisher {
    pub(super) node: i64,
    before: Snapshot,
    after: Snapshot,
    retired: Value,
}

struct Snapshot {
    records: String,
    catalog: String,
}

fn invalid_manifest() -> laravel::Error {
    invalid("node.relocation_dns_manifest_invalid")
}

fn sha(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}

pub(super) fn freeze(intent: &Value) -> laravel::Result<Vec<Publisher>> {
    let publications = intent["publications"]
        .as_array()
        .ok_or_else(invalid_manifest)?;
    let mut nodes = BTreeSet::new();
    publications
        .iter()
        .map(|row| {
            let node = row["node_id"]
                .as_i64()
                .filter(|n| *n > 0 && nodes.insert(*n))
                .ok_or_else(invalid_manifest)?;
            let before = &row["before"]["dns"];
            let after = &row["after"]["dns"];
            let capture = |snapshot: &Value| -> laravel::Result<Snapshot> {
                let records = text(snapshot, "records")?;
                let catalog = text(snapshot, "catalog")?;
                if snapshot["node_id"] != node || snapshot["digest"] != sha(catalog) {
                    return Err(invalid_manifest());
                }
                record_sections(records)?;
                parse_catalog(catalog)?;
                Ok(Snapshot {
                    records: records.into(),
                    catalog: catalog.into(),
                })
            };
            Ok(Publisher {
                node,
                before: capture(before)?,
                after: capture(after)?,
                retired: after["retired"].clone(),
            })
        })
        .collect()
}

impl Publisher {
    fn name(&self, phase: &str) -> String {
        format!("dns-{}-{phase}", self.node)
    }

    pub(super) fn steps(&self, after: Vec<String>) -> [Step; 7] {
        let host = |name, action, depends| {
            Step::host(
                &self.name(name),
                self.node,
                action,
                depends,
                120_000,
                15_000,
            )
        };
        let mut compose = Step::local(
            &self.name("compose"),
            "node.relocation_dns_compose",
            after,
            90_000,
        );
        compose.resend_ms = 50_000;
        [
            compose,
            host("apply", Action::ConfigApply, vec![self.name("compose")]),
            host(
                "socket",
                Action::SystemdUnitEnsure,
                vec![self.name("apply")],
            ),
            host("records", Action::FileRead, vec![self.name("socket")]),
            host("catalog", Action::FileRead, vec![self.name("socket")]),
            host("active", Action::SystemdUnitRead, vec![self.name("socket")]),
            Step::local(
                &self.name("verified"),
                "node.relocation_dns_verify",
                ["records", "catalog", "active"]
                    .map(|phase| self.name(phase))
                    .into(),
                30_000,
            ),
        ]
    }

    pub(super) async fn compose_live(&self, operation: i64) -> laravel::Result<String> {
        let read = |path| {
            crate::route_destroy::read_published_file(path, |input| {
                engine::request_read(
                    operation,
                    self.node,
                    "relocation-dns-read",
                    "file.read",
                    input,
                )
            })
        };
        let live = Snapshot {
            records: read(RECORDS).await?,
            catalog: read(CATALOG).await?,
        };
        self.compose(&live)
    }

    fn compose(&self, live: &Snapshot) -> laravel::Result<String> {
        let before = record_sections(&self.before.records)?;
        let after = record_sections(&self.after.records)?;
        let mut records = record_sections(&live.records)?;
        for key in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
            let desired = merge_leaf(before.get(key), after.get(key), records.get(key))?;
            if let Some(value) = desired {
                records.insert(key.clone(), value);
            } else {
                records.remove(key);
            }
        }
        let mut lines: Vec<_> = records.into_values().collect();
        lines.sort_unstable();
        let records = format!("# Managed by Orbit.\n{}\n", lines.join("\n"));

        let before = parse_catalog(&self.before.catalog)?;
        let after = parse_catalog(&self.after.catalog)?;
        let current = parse_catalog(&live.catalog)?;
        let mut catalog = merge_catalog(Some(&before), Some(&after), Some(&current), true)?
            .ok_or_else(invalid_manifest)?;
        withdraw_retired(&mut catalog, &after, &self.retired);
        catalog.sort_all_objects();
        let catalog = format!("{catalog}\n");
        Ok(json!({
            "records": records, "catalog": catalog,
            "records_from": sha(&live.records), "catalog_from": sha(&live.catalog)
        })
        .to_string())
    }

    pub(super) fn input(&self, step: &Step, outputs: &Outputs) -> laravel::Result<Value> {
        if step.node_id != self.node {
            return Err(invalid_manifest());
        }
        let phase = step
            .name
            .strip_prefix(&format!("dns-{}-", self.node))
            .ok_or_else(invalid_manifest)?;
        Ok(match phase {
            "apply" => {
                let composed = observation(outputs, &self.name("compose"))?;
                config_apply(
                    "/run/lock/orbit-dnsmasq.lock",
                    "dns",
                    vec![
                        config_file(
                            RECORDS,
                            text(&composed, "records")?,
                            owner("root", "root", "0644"),
                            Some(text(&composed, "records_from")?),
                        ),
                        config_file(
                            CATALOG,
                            text(&composed, "catalog")?,
                            owner("root", "root", "0644"),
                            Some(text(&composed, "catalog_from")?),
                        ),
                    ],
                    vec![
                        json!({"kind":"dnsmasq","conf_file":"/etc/dnsmasq.conf","conf_dir":"/etc/dnsmasq.d",
                    "skip_suffixes":[".dpkg-dist",".dpkg-old",".dpkg-new"]}),
                    ],
                    vec![json!({"unit":"dnsmasq.service","load":"restart"})],
                )
            }
            "socket" => {
                json!({"unit": SOCKET, "enabled":true, "state":"running", "budget_ms":30_000})
            }
            "records" => json!({"path": RECORDS}),
            "catalog" => json!({"path": CATALOG}),
            "active" => json!({"unit": SOCKET, "budget_ms":10_000}),
            _ => return Err(invalid_manifest()),
        })
    }

    pub(super) fn verify(&self, outputs: &Outputs) -> laravel::Result<()> {
        let bad = || invalid("node.relocation_dns_readback_mismatch");
        let composed = observation(outputs, &self.name("compose"))?;
        for phase in ["records", "catalog"] {
            let read = observation(outputs, &self.name(phase))?;
            if read["state"] != "present"
                || read["type"] != "file"
                || read["uid"] != 0
                || read["gid"] != 0
                || read["mode"] != "0644"
                || read["sha256"] != sha(text(&composed, phase)?)
            {
                return Err(bad());
            }
        }
        let socket = observation(outputs, &self.name("active"))?;
        if socket["load_state"] != "loaded"
            || socket["active_state"] != "active"
            || socket["unit_file_state"] != "enabled"
        {
            return Err(bad());
        }
        Ok(())
    }
}

fn record_sections(text: &str) -> laravel::Result<BTreeMap<(String, String), String>> {
    let mut sections = BTreeMap::new();
    for line in text
        .split('\n')
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let (kind, body) = line.split_once('=').ok_or_else(invalid_manifest)?;
        let key = match kind {
            "host-record" => body
                .split_once(',')
                .filter(|(_, address)| !address.is_empty())
                .map(|(key, _)| key),
            "address" | "local" => body
                .strip_prefix('/')
                .and_then(|body| body.split_once('/'))
                .map(|(key, _)| key),
            _ => None,
        }
        .filter(|key| !key.is_empty())
        .ok_or_else(invalid_manifest)?;
        if sections
            .insert((kind.into(), key.into()), line.into())
            .is_some()
        {
            return Err(invalid_manifest());
        }
    }
    Ok(sections)
}

fn parse_catalog(text: &str) -> laravel::Result<Value> {
    fn normalize(value: &mut Value) {
        match value {
            Value::Array(values) if values.is_empty() => *value = json!({}),
            Value::Array(values) => values.iter_mut().for_each(normalize),
            Value::Object(map) => map.values_mut().for_each(normalize),
            _ => {}
        }
    }
    let mut value: Value = serde_json::from_str(text).map_err(|_| invalid_manifest())?;
    normalize(&mut value);
    if !value.is_object() {
        return Err(invalid_manifest());
    }
    Ok(value)
}

fn merge_leaf<T: Clone + Eq>(
    before: Option<&T>,
    after: Option<&T>,
    current: Option<&T>,
) -> laravel::Result<Option<T>> {
    if before == after {
        return Ok(current.cloned());
    }
    if current != before && current != after {
        return Err(invalid("dns.owned_revision_conflict"));
    }
    Ok(after.cloned())
}

fn merge_catalog(
    before: Option<&Value>,
    after: Option<&Value>,
    current: Option<&Value>,
    root: bool,
) -> laravel::Result<Option<Value>> {
    let sides = [before, after, current];
    if sides
        .iter()
        .any(|side| side.is_some_and(|item| !item.is_object()))
    {
        return merge_leaf(before, after, current);
    }
    let keys: BTreeSet<_> = sides
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .flat_map(|map| map.keys())
        .collect();
    let mut merged = serde_json::Map::new();
    for key in keys {
        let [before, after, current] = sides.map(|side| side.and_then(|map| map.get(key)));
        let item = if root && key == "requesters" {
            Some(merge_requesters(before, after, current))
        } else {
            merge_catalog(before, after, current, false)?
        };
        if let Some(item) = item
            && (root || item.as_object().is_none_or(|map| !map.is_empty()))
        {
            merged.insert(key.clone(), item);
        }
    }
    Ok(Some(Value::Object(merged)))
}

fn merge_requesters(
    before: Option<&Value>,
    after: Option<&Value>,
    current: Option<&Value>,
) -> Value {
    let map = |value: Option<&Value>| {
        value
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    let (before, after, mut current) = (map(before), map(after), map(current));
    for key in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        let desired = after.get(key);
        if before.get(key) == desired {
            continue;
        }
        if let Some(desired) = desired {
            current.insert(key.clone(), desired.clone());
        } else {
            current.remove(key);
        }
    }
    Value::Object(current)
}

fn withdraw_retired(merged: &mut Value, desired: &Value, retired: &Value) {
    let Some(retired) = retired.as_object() else {
        return;
    };
    let Some(overrides) = merged.get_mut("overrides").and_then(Value::as_object_mut) else {
        return;
    };
    for (requester, answers) in retired {
        let Some(answers) = answers.as_object() else {
            continue;
        };
        let Some(live) = overrides.get_mut(requester).and_then(Value::as_object_mut) else {
            continue;
        };
        live.retain(|name, address| {
            desired["overrides"][requester].get(name).is_some()
                || answers.get(name) != Some(address)
        });
        if live.is_empty() {
            overrides.remove(requester);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::route_engine::StepOutput;

    use super::*;

    #[test]
    fn role_relocate_dns_preserves_stock_retirement_and_guards_the_merged_files() {
        let fixture: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../apps/gateway/tests/Fixtures/PrivateDns/swamp-lan-retired-catalog.json"
        )))
        .unwrap();
        let mut before = fixture["before"].clone();
        let mut after = fixture["after"].clone();
        for row in [&mut before, &mut after] {
            row["node_id"] = json!(3);
            row["digest"] = json!(sha(row["catalog"].as_str().unwrap()));
        }
        let pubs = freeze(
            &json!({"publications":[{"node_id":3,"before":{"dns":before},"after":{"dns":after}}]}),
        )
        .unwrap();
        let publisher = &pubs[0];
        let steps = publisher.steps(vec!["target-ready".into()]);
        let live = Snapshot {
            records: publisher.before.records.clone(),
            catalog: fixture["live_before"].as_str().unwrap().into(),
        };
        let composed = publisher.compose(&live).unwrap();
        let result: Value = serde_json::from_str(&composed).unwrap();
        assert_eq!(result["catalog"], fixture["written"]);
        let mut outputs = Outputs::from([(
            steps[0].name.clone(),
            StepOutput {
                output: Some(composed),
                done_ms: Some(1),
            },
        )]);
        let order = publisher.input(&steps[1], &outputs).unwrap();
        assert_eq!(order["files"][1]["from_sha256"], sha(&live.catalog));
        assert_eq!(order["lock"], "/run/lock/orbit-dnsmasq.lock");
        let socket_read = steps
            .iter()
            .find(|step| step.name == publisher.name("active"))
            .unwrap();
        assert_eq!(
            publisher.input(socket_read, &outputs).unwrap(),
            json!({"unit": SOCKET, "budget_ms": 10_000})
        );
        for phase in ["records", "catalog"] {
            outputs.insert(publisher.name(phase), StepOutput{ output:Some(json!({
                "state":"present","type":"file","uid":0,"gid":0,"mode":"0644","sha256":sha(result[phase].as_str().unwrap())
            }).to_string()), done_ms:Some(2) });
        }
        outputs.insert(
            publisher.name("active"),
            StepOutput {
                output: Some(
                    json!({
                        "load_state":"loaded","active_state":"active","unit_file_state":"enabled"
                    })
                    .to_string(),
                ),
                done_ms: Some(3),
            },
        );
        publisher.verify(&outputs).unwrap();
        outputs.remove(&publisher.name("catalog"));
        assert!(publisher.verify(&outputs).is_err());
    }
}
