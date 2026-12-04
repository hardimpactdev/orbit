//! Compact the rendered withdrawal snapshots for the native Route workflow.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
};

use crate::route_publication::{
    caddy::RouteSite,
    catalog::{Config, StoredCatalog},
    dns, php_pools,
};
use laravel::db::AnyTransaction;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const PHASES: [&str; 4] = ["before", "prepared", "withdrawn", "after"];
const KINDS: [&str; 3] = ["caddy", "php", "dns"];

fn invalid() -> laravel::Error {
    laravel::abort_with(409, "route.withdrawal_failed")
}

/// Render Caddy and stage network policy from the same stored Route snapshot.
/// The caller supplies the participating Nodes from the removal inventory.
#[allow(dead_code, reason = "Used by native Instance removal capture")]
pub(crate) async fn capture_caddy_and_policy(
    tx: &mut AnyTransaction<'_>,
    capture: &mut Capture,
    config: Config<'_>,
    removing: &BTreeSet<i64>,
) -> laravel::Result<()> {
    let mut before = Vec::new();
    let mut after = Vec::new();
    let mut nodes = BTreeMap::new();
    for publication in &mut capture.publications {
        let id = publication["node_id"].as_i64().ok_or_else(invalid)?;
        let (address, user) = tx
            .query("select lan_ip,user from nodes where id=?")
            .bind(id)
            .select_one_as::<(Option<String>, String)>()
            .await?
            .ok_or_else(invalid)?;
        let address = address
            .as_deref()
            .filter(|address| !address.is_empty())
            .map(str::parse)
            .transpose()
            .map_err(|_| invalid())?;
        nodes.insert(id, address);
        let catalog = StoredCatalog::capture_withdrawal(tx, id, config, removing).await?;
        publication["before"]["php"] = php_pools::render(&user, &catalog.before)?;
        let after_pools = php_pools::render(&user, &catalog.after)?;
        publication["before"]["caddy"] = catalog.before_caddy;
        for phase in ["prepared", "withdrawn", "after"] {
            publication[phase]["caddy"] = catalog.after_caddy.clone();
            publication[phase]["php"] = after_pools.clone();
        }
        before.extend(catalog.before);
        after.extend(catalog.after);
    }
    stage_policy(capture, &nodes, &before, &after)
}

/// Render private DNS for the whole fleet, using the worker's extension
/// hostname contributions for both sides.
#[allow(dead_code, reason = "Used by native Instance removal capture")]
pub(crate) async fn capture_dns(
    tx: &mut AnyTransaction<'_>,
    capture: &mut Capture,
    removing: &BTreeSet<i64>,
    before: &[dns::Site<'_>],
    after: &[dns::Site<'_>],
    request: &str,
    caller: i64,
) -> laravel::Result<()> {
    let participants = tx
        .query(
            "select n.id from nodes n where n.status='active' and exists(
        select 1 from node_roles r where r.node_id=n.id and r.role='vpn' and r.status='active')",
        )
        .select_as::<(i64,)>()
        .await?
        .into_iter()
        .map(|(node,)| node)
        .collect::<BTreeSet<_>>();
    if participants.is_empty() {
        return Ok(());
    }
    let contributions = if std::env::var_os("ORBIT_RUST_CADDY_PROVIDER").is_some() {
        dns::read_contributions().await?
    } else {
        crate::credential_admission::dns_contributions(request, caller).await?
    };
    let before = dns::capture(tx, before, &contributions).await?;
    let after = dns::capture_excluding(tx, after, &contributions, removing).await?;
    let for_node = |node: i64, data: &dns::Publication| {
        json!({
            "node_id":node,"records":data.records,"catalog":data.catalog,
            "digest":data.digest,"retired":data.retired,
        })
    };
    for publication in &mut capture.publications {
        let id = publication["node_id"].as_i64().ok_or_else(invalid)?;
        if participants.contains(&id) {
            publication["before"]["dns"] = for_node(id, &before);
            for phase in ["prepared", "withdrawn", "after"] {
                publication[phase]["dns"] = for_node(id, &after);
            }
        }
    }
    Ok(())
}

/// Compute Node-wide policy from both catalogs. Other Routes can own the same
/// LAN rule or public listener, so deleting a Route alone is insufficient.
pub(crate) fn stage_policy(
    capture: &mut Capture,
    nodes: &BTreeMap<i64, Option<Ipv4Addr>>,
    before: &[RouteSite],
    after: &[RouteSite],
) -> laravel::Result<()> {
    let mut lan = Vec::new();
    let mut forward_retire_lan = Vec::new();
    let mut restore_retire_lan = Vec::new();
    let mut ingress = Vec::new();
    let mut forward_retire_ingress = Vec::new();
    let mut restore_retire_ingress = Vec::new();
    for (&node, &address) in nodes {
        let prior = lan_sources(nodes, before, node, address)?;
        let desired = lan_sources(nodes, after, node, address)?;
        let combined = prior.union(&desired).cloned().collect::<BTreeSet<_>>();
        if !combined.is_empty() {
            lan.push(json!({"node_id":node,"rules":lan_rules(&BTreeSet::new(),&combined)}));
            forward_retire_lan.push(json!({"node_id":node,"rules":lan_rules(&combined,&desired)}));
            restore_retire_lan.push(json!({"node_id":node,"rules":lan_rules(&combined,&prior)}));
        }
        let opens = |sites: &[RouteSite]| {
            sites
                .iter()
                .any(|site| site.node_id == node && site.public_listener)
        };
        let was_open = opens(before);
        let stays_open = opens(after);
        if was_open != stays_open {
            ingress.push(ingress_rules(node, true));
            forward_retire_ingress.push(ingress_rules(node, stays_open));
            restore_retire_ingress.push(ingress_rules(node, was_open));
        }
    }
    for (stage, retire_lan, retire_ingress) in [
        (
            &mut capture.forward,
            forward_retire_lan,
            forward_retire_ingress,
        ),
        (
            &mut capture.restore,
            restore_retire_lan,
            restore_retire_ingress,
        ),
    ] {
        stage.insert("lan".into(), json!(lan));
        stage.insert("retire_lan".into(), json!(retire_lan));
        stage.insert("ingress".into(), json!(ingress));
        stage.insert("retire_ingress".into(), json!(retire_ingress));
    }
    Ok(())
}

fn lan_sources(
    nodes: &BTreeMap<i64, Option<Ipv4Addr>>,
    sites: &[RouteSite],
    node: i64,
    address: Option<Ipv4Addr>,
) -> laravel::Result<BTreeSet<String>> {
    let Some(address) = address.map(|address| address.to_string()) else {
        return Ok(BTreeSet::new());
    };
    let local = sites
        .iter()
        .filter(|site| site.node_id == node)
        .map(|site| site.domain.as_str())
        .collect::<BTreeSet<_>>();
    sites
        .iter()
        .filter(|site| {
            site.node_id != node
                && local.contains(site.domain.as_str())
                && site.upstreams.contains(&address)
        })
        .map(|site| {
            nodes
                .get(&site.node_id)
                .copied()
                .flatten()
                .map(|ip| ip.to_string())
                .ok_or_else(|| laravel::abort_with(409, "route.lan_unreachable"))
        })
        .collect()
}

fn lan_rules(before: &BTreeSet<String>, desired: &BTreeSet<String>) -> Vec<Value> {
    desired.iter().map(|source| (source, "present"))
        .chain(before.difference(desired).map(|source| (source, "absent")))
        .map(|(source, ensure)| {
            let digest = hex::encode(Sha256::digest(format!("443/tcp/{source}").as_bytes()));
            json!({"port":443,"protocol":"tcp","source":source,"ensure":ensure,"model_name":&digest[..16]})
        }).collect()
}

fn ingress_rules(node: i64, open: bool) -> Value {
    let ensure = if open { "present" } else { "absent" };
    let rules = [80, 443].map(|port| json!({"port":port,"protocol":"tcp","ensure":ensure}));
    json!({"node_id":node,"rules":rules})
}

/// Rendered Nodes and the route-specific parts of the two workflow directions.
pub(crate) struct Capture {
    pub publications: Vec<Value>,
    pub forward: Map<String, Value>,
    pub restore: Map<String, Value>,
}

pub(crate) fn assemble(mut capture: Capture) -> laravel::Result<Value> {
    let artifacts = compact(&mut capture.publications)?;
    for (direction, stage) in [
        ("forward", &mut capture.forward),
        ("restore", &mut capture.restore),
    ] {
        let publications = capture
            .publications
            .iter()
            .map(|publication| {
                let mut publication = publication.as_object().cloned().ok_or_else(invalid)?;
                if let Some(connection) = publication.remove("restore_connection")
                    && direction == "restore"
                {
                    let user = connection["nodeUser"].as_str().ok_or_else(invalid)?;
                    publication.insert("user".into(), json!(user));
                    publication.insert("connection".into(), connection);
                }
                publication.insert("direction".into(), json!(direction));
                Ok(Value::Object(publication))
            })
            .collect::<laravel::Result<Vec<_>>>()?;
        stage.insert("publications".into(), json!(publications));
    }
    Ok(json!({
        "schema_version":2,"artifacts":artifacts,
        "forward":capture.forward,"restore":capture.restore,
    }))
}

/// Give equal scoped artifacts one reference, including when several Nodes
/// use the same rendered state. Keep the pinned connection on each Node row.
fn compact(publications: &mut [Value]) -> laravel::Result<Value> {
    let mut artifacts: [Vec<Value>; 3] = std::array::from_fn(|_| Vec::new());
    for publication in publications {
        let states = PHASES.map(|phase| publication[phase].clone());
        let caddy = scope_caddy(&states)?;
        let pools = scope_pools(&states)?;
        let dns = scope_dns(&states)?;
        for (index, phase) in PHASES.into_iter().enumerate() {
            let snapshots = [&caddy[index], &pools[index], &dns[index]];
            let mut object = Map::new();
            for ((kind, artifact), interned) in KINDS.into_iter().zip(snapshots).zip(&mut artifacts)
            {
                let reference = if artifact.is_null() {
                    Value::Null
                } else if let Some(position) = interned.iter().position(|row| row == artifact) {
                    json!(position)
                } else {
                    let position = interned.len();
                    interned.push(artifact.clone());
                    json!(position)
                };
                object.insert(kind.into(), reference);
            }
            publication[phase] = Value::Object(object);
        }
    }
    Ok(Value::Object(
        KINDS
            .into_iter()
            .zip(artifacts)
            .map(|(kind, values)| (kind.into(), json!(values)))
            .collect(),
    ))
}

fn changed<K: Ord + Clone, V: PartialEq>(states: &[BTreeMap<K, V>; 4]) -> BTreeSet<K> {
    states
        .iter()
        .flat_map(|state| state.keys())
        .filter(|key| {
            states[1..]
                .iter()
                .any(|state| state.get(*key) != states[0].get(*key))
        })
        .cloned()
        .collect()
}

fn caddy_blocks(text: &str) -> (&str, Vec<(&str, &str)>) {
    let markers = text
        .match_indices("# orbit: ")
        .filter(|(index, _)| *index == 0 || text.as_bytes()[index - 1] == b'\n')
        .collect::<Vec<_>>();
    let header = &text[..markers.first().map_or(text.len(), |(index, _)| *index)];
    let blocks = markers
        .iter()
        .enumerate()
        .filter_map(|(i, (start, _))| {
            let end = markers.get(i + 1).map_or(text.len(), |(index, _)| *index);
            let block = text[*start..end].trim_end_matches('\n');
            let (marker, _) = block.split_once('\n')?;
            Some((marker, block))
        })
        .collect();
    (header, blocks)
}

fn scope_caddy(states: &[Value; 4]) -> laravel::Result<[Value; 4]> {
    let artifacts = states.each_ref().map(|state| state["caddy"].clone());
    let texts = artifacts
        .each_ref()
        .map(|artifact| artifact["content"].as_str());
    let blocks = texts.map(|text| text.map(caddy_blocks));
    let maps = blocks.each_ref().map(|state| {
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        if let Some((_, blocks)) = state {
            for &(marker, text) in blocks {
                groups.entry(marker).or_default().push(text);
            }
        }
        groups
    });
    let keys = changed(&maps);
    let mut output = Vec::with_capacity(4);
    for (artifact, parsed) in artifacts.iter().zip(blocks) {
        let (header, groups) = parsed.ok_or_else(invalid)?;
        let retained = groups
            .iter()
            .filter(|(marker, _)| keys.contains(marker))
            .map(|(_, block)| *block)
            .collect::<Vec<_>>();
        let mut content = format!("{}\n", header.trim_end_matches('\n'));
        if !retained.is_empty() {
            content.push('\n');
            content.push_str(&retained.join("\n\n"));
            content.push('\n');
        }
        let mut artifact = artifact.as_object().cloned().ok_or_else(invalid)?;
        artifact.remove("blocks");
        artifact
            .entry("had_served_groups")
            .or_insert(json!(!groups.is_empty()));
        artifact.insert("unserved".into(), json!(retained.is_empty()));
        artifact.insert(
            "version".into(),
            json!(hex::encode(Sha256::digest(content.as_bytes()))[..32]),
        );
        artifact.insert("content".into(), json!(content));
        output.push(Value::Object(artifact));
    }
    output.try_into().map_err(|_| invalid())
}

fn pool_sections(text: &str) -> (&str, Vec<(&str, &str)>) {
    let sections = text
        .match_indices('[')
        .filter_map(|(i, _)| {
            if i != 0 && text.as_bytes()[i - 1] != b'\n' {
                return None;
            }
            let line = text[i..].lines().next()?;
            let pool = line.strip_prefix('[')?.strip_suffix(']')?;
            Some((i, pool))
        })
        .collect::<Vec<_>>();
    let prefix = &text[..sections.first().map_or(text.len(), |(i, _)| *i)];
    let groups = sections
        .iter()
        .enumerate()
        .map(|(index, &(start, pool))| {
            (
                pool,
                &text[start..sections.get(index + 1).map_or(text.len(), |(i, _)| *i)],
            )
        })
        .collect();
    (prefix, groups)
}

fn scope_pools(states: &[Value; 4]) -> laravel::Result<[Value; 4]> {
    let mut maps = std::array::from_fn(|_| BTreeMap::new());
    for (index, state) in states.iter().enumerate() {
        for (version, file) in state["php"]["configurations"]
            .as_object()
            .ok_or_else(invalid)?
        {
            for (pool, section) in pool_sections(file.as_str().ok_or_else(invalid)?).1 {
                maps[index].insert((version.as_str(), pool), section);
            }
        }
    }
    let keys = changed(&maps);
    let mut output = states.each_ref().map(|state| state["php"].clone());
    for state in &mut output {
        let mut scoped = Map::new();
        for (version, file) in state["configurations"].as_object().ok_or_else(invalid)? {
            let (prefix, pools) = pool_sections(file.as_str().ok_or_else(invalid)?);
            let mut content = String::new();
            for (pool, section) in pools {
                if keys.contains(&(version.as_str(), pool)) {
                    if content.is_empty() {
                        content.push_str(prefix);
                    }
                    content.push_str(section);
                }
            }
            if !content.is_empty() {
                scoped.insert(version.clone(), json!(content));
            }
        }
        state["configurations"] = Value::Object(scoped);
    }
    Ok(output)
}

fn dns_key(line: &str) -> Option<(&str, &str)> {
    let (kind, body) = line.split_once('=')?;
    let domain = match kind {
        "host-record" => body.split_once(',')?.0,
        "address" | "local" => body.strip_prefix('/')?.split_once('/')?.0,
        _ => return None,
    };
    Some((kind, domain))
}

/// Keep only keys whose values differ across the states. Arrays are atomic
/// because the DNS publisher compares their full records.
fn scope_catalog(values: [Option<&Value>; 4]) -> [Option<Value>; 4] {
    if values[1..].iter().all(|value| *value == values[0]) {
        return [None, None, None, None];
    }
    if values
        .into_iter()
        .flatten()
        .any(|value| !value.is_object() && !value.as_array().is_some_and(Vec::is_empty))
    {
        return values.map(|value| value.cloned());
    }
    let keys: BTreeSet<_> = values
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .flat_map(|map| map.keys())
        .collect();
    let mut scoped: [Map<String, Value>; 4] = std::array::from_fn(|_| Map::new());
    for key in keys {
        let children = scope_catalog(values.map(|value| value.and_then(|value| value.get(key))));
        for (object, child) in scoped.iter_mut().zip(children) {
            if let Some(value) = child {
                object.insert(key.clone(), value);
            }
        }
    }
    scoped.map(|object| Some(Value::Object(object)))
}

fn scope_dns(states: &[Value; 4]) -> laravel::Result<[Value; 4]> {
    let mut output = states.each_ref().map(|state| state["dns"].clone());
    let mut records: [Vec<((&str, &str), &str)>; 4] = std::array::from_fn(|_| Vec::new());
    let mut catalogs = std::array::from_fn::<_, 4, _>(|_| None);
    for (index, state) in states.iter().map(|state| &state["dns"]).enumerate() {
        if state.is_null() {
            continue;
        }
        let text = state["records"].as_str().ok_or_else(invalid)?;
        records[index] = text
            .lines()
            .filter_map(|line| dns_key(line).map(|key| (key, line)))
            .collect();
        catalogs[index] = Some(serde_json::from_str::<Value>(
            state["catalog"].as_str().ok_or_else(invalid)?,
        )?);
    }
    let changed = changed(
        &records
            .each_ref()
            .map(|record| record.iter().copied().collect()),
    );
    let scoped = scope_catalog(catalogs.each_ref().map(Option::as_ref));
    for (index, state) in output.iter_mut().enumerate() {
        if state.is_null() {
            continue;
        }
        let included = records[index]
            .iter()
            .filter(|(key, _)| changed.contains(key))
            .map(|(_, line)| *line)
            .collect::<Vec<_>>();
        let catalog = format!(
            "{}\n",
            serde_json::to_string(scoped[index].as_ref().unwrap_or(&json!({})))?
        );
        state["records"] = json!(format!("# Managed by Orbit.\n{}\n", included.join("\n")));
        state["digest"] = json!(hex::encode(Sha256::digest(catalog.as_bytes())));
        state["catalog"] = json!(catalog);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn withdrawal_keeps_shared_network_policy_and_restores_the_original_rules() {
        let nodes = BTreeMap::from([
            (3, Some("192.168.10.3".parse().unwrap())),
            (5, Some("192.168.10.5".parse().unwrap())),
        ]);
        let sites = |domain: &str| {
            [
                RouteSite {
                    node_id: 3,
                    domain: domain.into(),
                    ..RouteSite::default()
                },
                RouteSite {
                    node_id: 5,
                    domain: domain.into(),
                    upstreams: vec!["192.168.10.3".into()],
                    public_listener: true,
                    ..RouteSite::default()
                },
            ]
        };
        let before = [sites("one.orbit"), sites("two.orbit")].concat();
        let after = sites("two.orbit");
        let mut capture = Capture {
            publications: vec![],
            forward: Map::new(),
            restore: Map::new(),
        };
        stage_policy(&mut capture, &nodes, &before, &after).unwrap();
        assert_eq!(
            capture.forward["retire_lan"][0]["rules"][0]["ensure"],
            "present"
        );
        assert_eq!(capture.forward["retire_ingress"], json!([]));
        stage_policy(&mut capture, &nodes, &before, &[]).unwrap();
        assert_eq!(
            capture.forward["retire_lan"][0]["rules"][0]["ensure"],
            "absent"
        );
        assert_eq!(
            capture.restore["retire_lan"][0]["rules"][0]["ensure"],
            "present"
        );
        assert_eq!(
            capture.forward["retire_ingress"][0]["rules"][0]["ensure"],
            "absent"
        );
        assert_eq!(
            capture.restore["retire_ingress"][0]["rules"][0]["ensure"],
            "present"
        );
    }

    #[test]
    fn native_withdrawal_shares_equal_artifacts_without_touching_other_routes() {
        let home = "{
    admin off
}";
        let site = "# orbit: route gone\ngone.orbit {\n}";
        let neighbor = "# orbit: route retained\nretained.orbit {\n}";
        let state = |before: bool| {
            let removed_site = if before {
                format!("\n\n{site}")
            } else {
                String::new()
            };
            let removed_pool = if before { "[gone]\nuser=orbit\n" } else { "" };
            let removed_dns = if before {
                "host-record=gone.orbit,10.0.0.1\n"
            } else {
                ""
            };
            let mut catalog =
                json!({"requesters":{"node":"10.0.0.3"},"answers":{"retained.orbit":["10.0.0.2"]}});
            if before {
                catalog["answers"]["gone.orbit"] = json!(["10.0.0.1"]);
            }
            json!({
                "caddy": {"content":format!("{home}{removed_site}\n\n{neighbor}\n"),"blocks":[]},
                "php": {"configurations":{"8.5":format!("; managed\n{removed_pool}[retained]\nuser=orbit\n")}},
                "dns": {"records":format!("# Managed by Orbit.\n{removed_dns}host-record=retained.orbit,10.0.0.2\n"),
                    "catalog":catalog.to_string(),"retired":{}},
            })
        };
        let intent = assemble(Capture {
            publications: vec![
                json!({"node_id":3,"before":state(true),"prepared":state(false),
                "withdrawn":state(false),"after":state(false),
                "connection":{"nodeUser":"forward"},"restore_connection":{"nodeUser":"restore"}}),
            ],
            forward: Map::new(),
            restore: Map::new(),
        })
        .unwrap();
        let publications = &intent["forward"]["publications"];
        assert_eq!(publications[0]["direction"], "forward");
        assert_eq!(publications[0]["connection"]["nodeUser"], "forward");
        assert_eq!(
            intent["restore"]["publications"][0]["connection"]["nodeUser"],
            "restore"
        );
        assert!(publications[0].get("restore_connection").is_none());
        let artifacts = &intent["artifacts"];
        assert_eq!(
            publications[0]["before"],
            json!({"caddy":0,"php":0,"dns":0})
        );
        assert_eq!(publications[0]["after"], json!({"caddy":1,"php":1,"dns":1}));
        assert_eq!(publications[0]["prepared"], publications[0]["after"]);
        assert_eq!(
            artifacts["caddy"][0]["content"],
            format!("{home}\n\n{site}\n")
        );
        assert_eq!(artifacts["caddy"][1]["content"], format!("{home}\n"));
        assert_eq!(artifacts["caddy"][1]["had_served_groups"], true);
        assert_eq!(
            artifacts["php"][0]["configurations"]["8.5"],
            "; managed\n[gone]\nuser=orbit\n"
        );
        assert_eq!(artifacts["php"][1]["configurations"], json!({}));
        assert_eq!(
            artifacts["dns"][0]["records"],
            "# Managed by Orbit.\nhost-record=gone.orbit,10.0.0.1\n"
        );
        let catalog: Value =
            serde_json::from_str(artifacts["dns"][0]["catalog"].as_str().unwrap()).unwrap();
        assert_eq!(catalog, json!({"answers":{"gone.orbit":["10.0.0.1"]}}));
    }
}
