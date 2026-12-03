use std::net::Ipv4Addr;

use super::*;

#[derive(Deserialize)]
pub(crate) struct Clustered {
    pub(crate) router: i64,
    pub(crate) nodes: Vec<Node>,
    pub(crate) leaves: Vec<RouteLeaf>,
}

#[derive(Deserialize)]
pub(crate) struct Node {
    pub(crate) before: Snapshot,
    pub(crate) after: Snapshot,
    pub(crate) ssh: Ssh,
    pub(crate) before_scopes: Vec<String>,
    pub(crate) before_lan: Vec<Lan>,
    pub(crate) after_lan: Vec<Lan>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Lan {
    pub(crate) port: u16,
    pub(crate) protocol: String,
    pub(crate) source: Ipv4Addr,
}

fn invalid() -> laravel::Error {
    laravel::abort_with(422, "route.publication_invalid")
}

pub(super) fn build(input: &Input, cluster: &Clustered) -> laravel::Result<Payload> {
    let workload_id = input.ssh.target.node_id;
    let control = input.ssh.control_node_id;
    let router_id = cluster.router;
    if input.ingress.is_some() {
        return Err(unavailable());
    }
    let serving = BTreeSet::from([workload_id, router_id]);
    let root_hash = hex::encode(Sha256::digest(input.root_certificate.as_bytes()));
    if input.route < 1
        || input.instance < 1
        || workload_id < 1
        || router_id < 1
        || control < 1
        || serving.len() != 2
        || input.serving_nodes.iter().copied().collect::<BTreeSet<_>>() != serving
        || !input.container
        || input.wake
        || input.previous_leaf.is_some()
        || !crate::route_engine::valid_domain(&input.domain)
        || input.probe_ssh.control_node_id != control
        || input.probe_ssh.target.node_id != control
    {
        return Err(invalid());
    }
    let mut nodes: Vec<_> = cluster.nodes.iter().collect();
    nodes.sort_by_key(|node| node.ssh.target.node_id);
    if nodes
        .windows(2)
        .any(|pair| pair[0].ssh.target.node_id == pair[1].ssh.target.node_id)
    {
        return Err(invalid());
    }
    let workload = nodes
        .iter()
        .copied()
        .find(|node| node.ssh.target.node_id == workload_id)
        .ok_or_else(invalid)?;
    let router = nodes
        .iter()
        .copied()
        .find(|node| node.ssh.target.node_id == router_id)
        .ok_or_else(invalid)?;
    let expected_scopes = [
        (workload, format!("app-instance-{}", input.instance)),
        (router, format!("route-{}-router", input.route)),
    ];
    if cluster.leaves.len() != expected_scopes.len()
        || !cluster
            .leaves
            .iter()
            .zip(&expected_scopes)
            .all(|(leaf, (node, scope))| {
                leaf.placement.node_id == node.ssh.target.node_id
                    && leaf.placement.user == node.ssh.target.user
                    && leaf.placement.scope == *scope
                    && leaf.domain == input.domain
                    && leaf.root_hash == root_hash
                    && leaf.version.len() == 16
                    && leaf.version.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
    {
        return Err(invalid());
    }
    let mut artifacts = Artifacts::default();
    let mut forward = Vec::new();
    let mut restore = Vec::new();
    let mut renders = Vec::new();
    let mut connections = Vec::new();
    let mut caddy = Vec::new();
    let mut dns = Vec::new();
    let mut probes = Vec::new();
    let mut probed_router = false;
    let mut prep_lan = Vec::new();
    let mut restore_lan = Vec::new();
    let mut retire_forward_lan = Vec::new();
    let mut retire_restore_lan = Vec::new();
    let mut create_lan = Vec::new();
    let mut prepare_publications = Vec::new();
    let mut prepare_renders = Vec::new();
    let mut participants = BTreeSet::from([control]);

    for (index, node) in nodes.iter().enumerate() {
        let ssh = &node.ssh;
        let id = ssh.target.node_id;
        let user = &ssh.target.user;
        let serves = serving.contains(&id);
        if id < 1
            || ssh.control_node_id != control
            || ssh.target.host_keys.is_empty()
            || node.before.pools != node.after.pools
            || (!serves
                && (node.before.caddy.content != node.after.caddy.content
                    || node.after.dns.is_none()))
        {
            return Err(invalid());
        }
        let [before, after] = artifacts.index(ssh, &node.before, &node.after)?;
        let connection = connection(ssh)?;
        let publication = |direction| -> laravel::Result<Raw> {
            Ok(object! {
                "index": index, "node_id": id, "user": user, "serves_routes": serves,
                "control_node_id": control, "host_keys": ssh.target.host_keys,
                "connection": connection, "prepared": after, "withdrawn": after,
                "after": after, "before": before, "direction": direction
            })
        };
        forward.push(publication("forward")?);
        restore.push(publication("restore")?);
        let key = id.to_string();
        participants.insert(id);
        renders.push((
            key.clone(),
            object! {
                "caddy": node.after.caddy.content, "php": php_snapshot(&node.after.pools,user)?,
                "dns": full_dns(id, &node.after)?, "prepared": node.after.caddy.content, "scopes": node.before_scopes
            },
        ));
        if serves && before.caddy != after.caddy {
            caddy.push(object! { "node_id": id, "content": node.after.caddy.content });
        }
        if serves && before.caddy != after.caddy {
            probed_router |= id == router_id;
            probes.push(
                object! { "node_id": id, "address": ssh.target.host, "domain": input.domain },
            );
        }
        if let Some(write) = dns_write(id, &node.before, &node.after, &before, &after)? {
            dns.push(write);
        }
        if serves || before.dns != after.dns {
            connections.push((
                key.clone(),
                object! {
                    "control_node_id": control, "host": ssh.target.host, "user": user,
                    "port": ssh.target.port, "identity_file": ssh.identity_file,
                    "host_keys": ssh.target.host_keys, "account": user
                },
            ));
        }
        if id == workload_id {
            prepare_publications.push(object! {
                "node_id": id, "user": user, "control_node_id": control, "host_keys": ssh.target.host_keys,
                "connection": connection, "before": before.caddy, "after": after.caddy,
                "direction": "forward", "alternatives": [before.caddy, after.caddy, after.caddy, after.caddy]
            });
            prepare_renders.push((key, to_raw_value(&node.after.caddy.content)?));
        }
        let mut union = node.before_lan.clone();
        for entry in &node.after_lan {
            if !union.contains(entry) {
                union.push(entry.clone());
            }
        }
        if !union.is_empty() {
            if union
                .iter()
                .any(|entry| entry.port != 443 || entry.protocol != "tcp")
            {
                return Err(invalid());
            }
            prep_lan.push(lan_rules(id, &[], &union)?);
            restore_lan.push(lan_rules(id, &[], &union)?);
            retire_forward_lan.push(lan_rules(id, &union, &node.after_lan)?);
            retire_restore_lan.push(lan_rules(id, &union, &node.before_lan)?);
            for row in union {
                create_lan.push(object! {
                    "node_id": id, "port": row.port, "protocol": row.protocol, "source": row.source
                });
            }
        }
    }

    if !probed_router {
        probes.push(object! {
            "node_id": router_id, "address": router.ssh.target.host, "domain": input.domain
        });
    }

    let certificates = cluster
        .leaves
        .iter()
        .map(to_raw_value)
        .collect::<Result<Vec<_>, _>>()?;
    let mut leaf_work = Vec::new();
    let mut scope_cleanup = Vec::new();
    let mut scopes = Vec::new();
    for leaf in &cluster.leaves {
        let scope = &leaf.placement.scope;
        let node = leaf.placement.node_id;
        let user = &leaf.placement.user;
        let dir = format!("/etc/caddy/orbit-certificates/{scope}");
        let target = format!("versions/{}", leaf.version);
        scopes.push(object! { "node_id": node, "scope": scope });
        let placement = if node == workload_id {
            workload
        } else {
            router
        };
        if !placement.before_scopes.contains(scope) {
            scope_cleanup.push(object! {
                "node_id": node, "user": user, "scope": scope,
                "agent_sha256": leaf.placement.agent_sha256, "in_use": false
            });
        }
        leaf_work.push(object! {
            "node_id": node, "scope": scope, "domain": input.domain, "root_hash": leaf.root_hash,
            "directory": format!("{dir}/{target}"), "current": format!("{dir}/current"),
            "target": target, "user": user
        });
    }
    let node_ids: Vec<_> = nodes.iter().map(|node| node.ssh.target.node_id).collect();
    let route_summary = |scopes: &[Raw]| -> laravel::Result<Raw> {
        Ok(object! {
            "route_id": input.route, "domain": input.domain, "node_ids": node_ids,
            "certificate_scopes": scopes
        })
    };
    let forward = object! {
        "routes": [route_summary(&scopes)?], "certificates": certificates, "url_writes": EMPTY,
        "publications": forward, "prepare_certificates": EMPTY, "cleanup": EMPTY,
        "retire_lan": retire_forward_lan, "lan": EMPTY, "retire_ingress": EMPTY, "ingress": EMPTY
    };
    let restore = object! {
        "routes": [route_summary(&[])?], "certificates": EMPTY, "url_writes": EMPTY,
        "publications": restore, "cleanup": scope_cleanup, "retire_lan": retire_restore_lan,
        "lan": restore_lan, "retire_ingress": EMPTY, "ingress": EMPTY
    };
    let mutations = object! {
        "schema_version": 2, "artifacts": artifacts, "forward": forward, "restore": restore
    };
    let prepare_probe = object! {
        "node_id": router_id, "control_node_id": control, "host_keys": router.ssh.target.host_keys,
        "connection": connection(&router.ssh)?,
        "probe": object! { "address": workload.ssh.target.host, "port": 443, "domain": input.domain }
    };
    let access = object! { "user": workload.ssh.target.user, "sites": EMPTY };
    let phase = object! {
        "source_access": access, "served_roots": None::<()>, "runtime": None::<()>,
        "acl": EMPTY, "links": EMPTY
    };
    let workload = object! {
        "node_id": workload_id, "instance_id": input.instance, "control_node_id": control,
        "host_keys": workload.ssh.target.host_keys, "connection": connection(&workload.ssh)?,
        "prepare": phase, "selected": phase, "restore": phase
    };
    let ordered_owned = |entries: &[(String, Raw)]| {
        ordered(
            entries
                .iter()
                .map(|(key, value)| (key.as_str(), value.clone())),
        )
    };
    let preparation = object! {
        "certificates": certificates, "lan": prep_lan, "publications": prepare_publications,
        "probes": [prepare_probe], "renders": ordered_owned(&prepare_renders)?, "upstream_firewalls": EMPTY
    };
    let lifecycle = object! {
        "route_id": input.route, "result_route_id": input.route, "effectful": true,
        "workloads": [workload], "awake": EMPTY, "offline": false, "removal": false,
        "public_activated": false, "preparation": preparation, "verifications": EMPTY,
        "route_mutations": mutations, "renders": ordered_owned(&renders)?
    };
    let trust: Vec<_> = cluster
        .leaves
        .iter()
        .map(|leaf| leaf.placement.node_id)
        .collect();
    let create = object! {
        "route_id": input.route, "domain": input.domain, "lan": create_lan, "ingress_ports": EMPTY,
        "acl": EMPTY, "links": EMPTY, "php_files": EMPTY, "php_tests": EMPTY, "php_reloads": EMPTY,
        "leaves": leaf_work, "caddy": caddy, "url_lines": EMPTY, "env_files": EMPTY,
        "probes": probes, "ingress": EMPTY, "dns": dns, "awake": EMPTY, "leaf_indexes": [0,1],
        "trust": trust, "root_certificate": input.root_certificate, "site_nodes": serving,
        "nodes": ordered_owned(&connections)?, "probe_ssh": input.probe_ssh
    };
    Ok(Payload {
        mode: "converge",
        route_lifecycle: lifecycle,
        route_create: create,
        certificates,
        participant_node_ids: participants.into_iter().collect(),
        execution_secrets: EMPTY,
    })
}

pub(crate) struct WithdrawalRoute {
    pub(crate) route_id: i64,
    pub(crate) domain: String,
    pub(crate) node_ids: Vec<i64>,
    pub(crate) leaves: Vec<WithdrawalLeaf>,
}

#[derive(Clone, Eq, PartialEq, Serialize)]
pub(crate) struct WithdrawalLeaf {
    pub(crate) node_id: i64,
    pub(crate) user: String,
    pub(crate) scope: String,
    pub(crate) agent_sha256: String,
}

pub(crate) struct WithdrawalNode {
    pub(crate) ssh: Ssh,
    pub(crate) serves_routes: bool,
    pub(crate) before: Snapshot,
    pub(crate) after: Snapshot,
    pub(crate) before_lan: Vec<Lan>,
    pub(crate) after_lan: Vec<Lan>,
}

pub(crate) struct WithdrawalResult {
    pub(crate) route_mutations: serde_json::Value,
    pub(crate) publication_nodes: Vec<i64>,
}

/// Assemble the exact `NativeRouteMutationInput::capture` withdrawal payload
/// (`desired = []`, `previous = routes`, `restorable = true`) used by `instance.destroy`.
pub(crate) fn build_withdrawal(
    routes: &[WithdrawalRoute],
    mut nodes: Vec<WithdrawalNode>,
    swamp_node_id: Option<i64>,
) -> laravel::Result<WithdrawalResult> {
    nodes.sort_by_key(|node| node.ssh.target.node_id);
    let mut artifacts = Artifacts::default();
    let mut forward_pubs = Vec::new();
    let mut restore_pubs = Vec::new();
    let mut participants = BTreeSet::new();
    let mut forward_lan = Vec::new();
    let mut restore_lan = Vec::new();
    let mut retire_forward_lan = Vec::new();
    let mut retire_restore_lan = Vec::new();

    for (index, node) in nodes.iter().enumerate() {
        let ssh = &node.ssh;
        let id = ssh.target.node_id;
        participants.insert(id);
        participants.insert(ssh.control_node_id);
        let [before, after] = artifacts.index(ssh, &node.before, &node.after)?;
        let conn = connection(ssh)?;
        let publication = |direction: &str| -> laravel::Result<Raw> {
            Ok(object! {
                "index": index, "node_id": id, "user": ssh.target.user,
                "serves_routes": node.serves_routes, "control_node_id": ssh.control_node_id,
                "host_keys": ssh.target.host_keys, "connection": conn,
                "prepared": after, "withdrawn": after, "after": after, "before": before,
                "direction": direction
            })
        };
        forward_pubs.push(publication("forward")?);
        restore_pubs.push(publication("restore")?);

        let mut union = node.before_lan.clone();
        for entry in &node.after_lan {
            if !union.contains(entry) {
                union.push(entry.clone());
            }
        }
        if !union.is_empty() {
            let open = lan_rules(id, &[], &union)?;
            forward_lan.push(open.clone());
            restore_lan.push(open);
            retire_forward_lan.push(lan_rules(id, &union, &node.after_lan)?);
            retire_restore_lan.push(lan_rules(id, &union, &node.before_lan)?);
        }
    }

    let mut all_leaves: Vec<WithdrawalLeaf> = Vec::new();
    let mut restore_routes = Vec::new();
    for route in routes {
        let mut scopes = Vec::new();
        for leaf in &route.leaves {
            if !all_leaves.contains(leaf) {
                all_leaves.push(leaf.clone());
            }
            scopes.push(object! { "node_id": leaf.node_id, "scope": leaf.scope });
        }
        restore_routes.push(object! {
            "route_id": route.route_id, "domain": route.domain,
            "node_ids": route.node_ids, "certificate_scopes": scopes
        });
    }
    if !all_leaves.is_empty()
        && let Some(swamp) = swamp_node_id
    {
        participants.insert(swamp);
    }

    let cleanup_for = |use_after: bool| -> laravel::Result<Vec<Raw>> {
        let mut cleanup = Vec::new();
        for leaf in &all_leaves {
            let Some(node) = nodes.iter().find(|n| n.ssh.target.node_id == leaf.node_id) else {
                return Err(invalid());
            };
            let scopes = if use_after {
                &node.after.certificate_scopes
            } else {
                &node.before.certificate_scopes
            };
            if !scopes.iter().any(|scope| scope == &leaf.scope) {
                cleanup.push(object! {
                    "node_id": leaf.node_id, "user": leaf.user, "scope": leaf.scope,
                    "agent_sha256": leaf.agent_sha256, "in_use": false
                });
            }
        }
        Ok(cleanup)
    };
    let forward_cleanup = cleanup_for(true)?;
    let restore_cleanup = cleanup_for(false)?;

    let forward = object! {
        "routes": EMPTY, "certificates": EMPTY, "url_writes": EMPTY,
        "publications": forward_pubs, "prepare_certificates": EMPTY, "cleanup": forward_cleanup,
        "lan": forward_lan, "retire_lan": retire_forward_lan,
        "ingress": EMPTY, "retire_ingress": EMPTY
    };
    let restore = object! {
        "routes": restore_routes, "certificates": all_leaves, "url_writes": EMPTY,
        "publications": restore_pubs, "cleanup": restore_cleanup,
        "lan": restore_lan, "retire_lan": retire_restore_lan,
        "ingress": EMPTY, "retire_ingress": EMPTY
    };
    let mutations = object! {
        "schema_version": 2, "artifacts": artifacts, "forward": forward, "restore": restore
    };
    Ok(WithdrawalResult {
        route_mutations: serde_json::from_str(mutations.get())?,
        publication_nodes: participants.into_iter().collect(),
    })
}

fn digest(text: &str) -> String {
    hex::encode(Sha256::digest(text))
}

fn connection(ssh: &Ssh) -> laravel::Result<Raw> {
    Ok(object! {
        "nodeHost": ssh.target.host, "nodeUser": ssh.target.user,
        "nodePort": ssh.target.port, "nodeIdentityFile": ssh.identity_file, "become": true
    })
}

fn lan_rules(node: i64, old: &[Lan], desired: &[Lan]) -> laravel::Result<Raw> {
    let mut rules = Vec::new();
    for (entry, ensure) in desired.iter().map(|entry| (entry, "present")).chain(
        old.iter()
            .filter(|entry| !desired.contains(entry))
            .map(|entry| (entry, "absent")),
    ) {
        let hash = digest(&format!(
            "{}/{}/{}",
            entry.port, entry.protocol, entry.source
        ));
        rules.push(object! {
            "port": entry.port, "protocol": entry.protocol, "source": entry.source,
            "ensure": ensure, "model_name": &hash[..16]
        });
    }
    Ok(object! { "node_id": node, "rules": rules })
}

#[derive(Default, Serialize)]
pub(super) struct Artifacts {
    caddy: Vec<Raw>,
    php: Vec<Raw>,
    dns: Vec<Raw>,
}

impl Artifacts {
    pub(super) fn index(
        &mut self,
        ssh: &Ssh,
        old: &Snapshot,
        new: &Snapshot,
    ) -> laravel::Result<[ArtifactIndexes; 2]> {
        let caddy = compact_caddy(&old.caddy, &new.caddy)?
            .map(|artifact| intern_artifact(&mut self.caddy, artifact));
        let pools = compact_pools(&old.pools, &new.pools);
        let [before, after] = dns_pair(ssh.target.node_id, old, new)?;
        let dns = match (before, after) {
            (Some(before), Some(after)) => {
                let scoped = compact_dns(&before, &after)?;
                scoped.map(|artifact| Some(intern_artifact(&mut self.dns, artifact)))
            }
            (None, None) => [None, None],
            _ => return Err(invalid()),
        };
        let user = &ssh.target.user;
        let php = [
            intern_artifact(&mut self.php, php_snapshot(&pools[0], user)?),
            intern_artifact(&mut self.php, php_snapshot(&pools[1], user)?),
        ];
        Ok([0, 1].map(|index| ArtifactIndexes {
            caddy: caddy[index],
            php: php[index],
            dns: dns[index],
        }))
    }
}

#[derive(Deserialize, Serialize)]
struct Dns {
    node_id: i64,
    records: String,
    catalog: String,
    digest: String,
    retired: Raw,
}

fn decode_dns(node: i64, snapshot: &Snapshot) -> laravel::Result<Option<Dns>> {
    let value: Option<Dns> = snapshot
        .dns
        .as_deref()
        .map(|raw| serde_json::from_str(raw.get()))
        .transpose()?;
    if value
        .as_ref()
        .is_some_and(|dns| dns.node_id != node || dns.digest != digest(&dns.catalog))
    {
        return Err(invalid());
    }
    Ok(value)
}

pub(super) fn full_dns(node: i64, snapshot: &Snapshot) -> laravel::Result<Option<Raw>> {
    Ok(decode_dns(node, snapshot)?
        .as_ref()
        .map(to_raw_value)
        .transpose()?)
}

fn dns_pair(node: i64, old: &Snapshot, new: &Snapshot) -> laravel::Result<[Option<Dns>; 2]> {
    Ok([decode_dns(node, old)?, decode_dns(node, new)?])
}

pub(super) fn dns_write(
    node: i64,
    old: &Snapshot,
    new: &Snapshot,
    before: &ArtifactIndexes,
    after: &ArtifactIndexes,
) -> laravel::Result<Option<Raw>> {
    if before.dns == after.dns {
        return Ok(None);
    }
    let [Some(prior), Some(next)] = dns_pair(node, old, new)? else {
        return Err(invalid());
    };
    let from = object! { "records": digest(&prior.records), "catalog": digest(&prior.catalog) };
    Ok(Some(object! {
        "node_id": node, "records": next.records, "catalog": next.catalog, "from": from
    }))
}

fn compact_dns(before: &Dns, after: &Dns) -> laravel::Result<[Raw; 2]> {
    let records = |input: &str| {
        input
            .lines()
            .filter_map(|line| {
                let (kind, body) = line.split_once('=')?;
                let key = match kind {
                    "host-record" => body.split_once(',')?.0,
                    "address" | "local" => body.strip_prefix('/')?.split_once('/')?.0,
                    _ => return None,
                };
                Some((format!("{kind}:{key}"), line.to_owned()))
            })
            .collect::<Vec<_>>()
    };
    let left = records(&before.records);
    let right = records(&after.records);
    let a: Raw = serde_json::from_str(&before.catalog)?;
    let b: Raw = serde_json::from_str(&after.catalog)?;
    let [a, b] = scope_json(Some(&a), Some(&b))?;
    let render = |source: &Dns,
                  mine: &[(String, String)],
                  other: &[(String, String)],
                  catalog: Option<Raw>|
     -> laravel::Result<Raw> {
        let lines = mine
            .iter()
            .filter(|entry| !other.contains(entry))
            .map(|(_, line)| line.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let records = format!("# Managed by Orbit.\n{lines}\n");
        let catalog = format!("{}\n", catalog.as_deref().map_or("{}", RawValue::get));
        Ok(object! {
            "node_id": source.node_id, "records": records, "catalog": catalog,
            "digest": digest(&catalog), "retired": source.retired
        })
    };
    Ok([
        render(before, &left, &right, a)?,
        render(after, &right, &left, b)?,
    ])
}

fn scope_json(a: Option<&RawValue>, b: Option<&RawValue>) -> laravel::Result<[Option<Raw>; 2]> {
    if a.map(RawValue::get) == b.map(RawValue::get) {
        return Ok([None, None]);
    }
    let object = |value: Option<&RawValue>| -> serde_json::Result<Option<OrderedFields>> {
        match value.map(RawValue::get) {
            None | Some("[]") => Ok(Some(OrderedFields(Vec::new()))),
            Some(value) if value.starts_with('{') => serde_json::from_str(value).map(Some),
            _ => Ok(None),
        }
    };
    let (Some(a_obj), Some(b_obj)) = (object(a)?, object(b)?) else {
        return Ok([a.map(RawValue::to_owned), b.map(RawValue::to_owned)]);
    };
    let mut keys = BTreeSet::new();
    let mut left = Vec::new();
    let mut right = Vec::new();
    for (key, _) in a_obj.0.iter().chain(&b_obj.0) {
        if !keys.insert(key) {
            continue;
        }
        let find = |obj: &OrderedFields| obj.0.iter().position(|(name, _)| name == key);
        let [l, r] = scope_json(
            find(&a_obj).map(|i| a_obj.0[i].1.as_ref()),
            find(&b_obj).map(|i| b_obj.0[i].1.as_ref()),
        )?;
        if let Some(value) = l {
            left.push((key.as_str(), value));
        }
        if let Some(value) = r {
            right.push((key.as_str(), value));
        }
    }
    Ok([Some(ordered(left)?), Some(ordered(right)?)])
}

struct OrderedFields(Vec<(String, Raw)>);

impl<'de> Deserialize<'de> for OrderedFields {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Fields;
        impl<'de> serde::de::Visitor<'de> for Fields {
            type Value = OrderedFields;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a DNS catalog object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut fields = Vec::new();
                while let Some(entry) = map.next_entry()? {
                    fields.push(entry);
                }
                Ok(OrderedFields(fields))
            }
        }
        deserializer.deserialize_map(Fields)
    }
}
