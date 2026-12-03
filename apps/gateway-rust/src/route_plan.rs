//! Assemble the stock native Route-create payload from admitted publication facts.
//!
//! The caller reserves the Route and owns Operation admission and publication
//! holds. A composing parent and a standalone Route use the same plan.

use std::{collections::BTreeSet, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use sha2::{Digest, Sha256};

use crate::route_publication::certificates::RouteLeaf;

type Raw = Box<RawValue>;
const EMPTY: [(); 0] = [];

macro_rules! object {
    ($($key:literal: $value:expr),* $(,)?) => {
        ordered([$(($key, to_raw_value(&$value)?)),*])?
    };
}

fn ordered<'a>(fields: impl IntoIterator<Item = (&'a str, Raw)>) -> serde_json::Result<Raw> {
    use serde::ser::{SerializeMap, Serializer};
    struct Map<'a>(Vec<(&'a str, Raw)>);
    impl Serialize for Map<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(self.0.len()))?;
            for (key, value) in &self.0 {
                map.serialize_entry(key, value)?;
            }
            map.end()
        }
    }
    to_raw_value(&Map(fields.into_iter().collect()))
}

#[derive(Deserialize)]
pub(crate) struct Input {
    pub(crate) route: i64,
    pub(crate) instance: i64,
    pub(crate) domain: String,
    pub(crate) checkout: String,
    pub(crate) relative_root: String,
    pub(crate) application: String,
    pub(crate) laravel: bool,
    pub(crate) wake: bool,
    pub(crate) serving_nodes: Vec<i64>,
    pub(crate) ingress: Option<i64>,
    pub(crate) readonly_vpn: Option<VpnCapture>,
    pub(crate) before: Snapshot,
    pub(crate) after: Snapshot,
    pub(crate) previous_leaf: Option<RouteLeaf>,
    pub(crate) leaf: RouteLeaf,
    pub(crate) root_certificate: String,
    pub(crate) ssh: Ssh,
    pub(crate) probe_ssh: Ssh,
}

#[derive(Deserialize)]
pub(crate) struct Snapshot {
    pub(crate) caddy: Caddy,
    /// Versions are in the renderer's order, with the whole pool file for each.
    pub(crate) pools: Vec<(String, String)>,
    pub(crate) dns: Option<Raw>,
    #[serde(default)]
    pub(crate) certificate_scopes: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct VpnCapture {
    pub(crate) ssh: Ssh,
    pub(crate) before: Snapshot,
    pub(crate) after: Snapshot,
}

#[derive(Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Caddy {
    pub(crate) content: String,
    pub(crate) version: String,
    pub(crate) listen_addresses: Vec<String>,
    pub(crate) unserved: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Ssh {
    pub(crate) control_node_id: i64,
    pub(crate) identity_file: String,
    pub(crate) public_key: String,
    pub(crate) target: SshTarget,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct SshTarget {
    pub(crate) name: String,
    pub(crate) node_id: i64,
    pub(crate) host: String,
    pub(crate) user: String,
    pub(crate) port: u16,
    pub(crate) host_keys: Vec<String>,
}

#[derive(Serialize)]
pub(crate) struct Payload {
    mode: &'static str,
    pub(crate) route_lifecycle: Raw,
    pub(crate) route_create: Raw,
    pub(crate) certificates: Vec<Raw>,
    pub(crate) participant_node_ids: Vec<i64>,
    execution_secrets: [(); 0],
}

fn unavailable() -> laravel::Error {
    laravel::abort_with(503, "operation.kind_unavailable")
}

/// Private app Route on one standalone development checkout. Reject topologies
/// whose native plan would require additional publications, Ingress or DNS.
#[allow(
    dead_code,
    reason = "The public registration and standalone Route handlers compose this plan"
)]
pub(crate) fn build(input: &Input) -> laravel::Result<Payload> {
    let node = input.ssh.target.node_id;
    let user = &input.ssh.target.user;
    if input.serving_nodes != [node] || input.ingress.is_some() {
        return Err(unavailable());
    }
    let leaf = &input.leaf;
    if input.route < 1
        || input.instance < 1
        || node < 1
        || leaf.placement.node_id != node
        || leaf.placement.user != *user
        || leaf.domain != input.domain
        || leaf.placement.scope != format!("app-instance-{}", input.instance)
        || leaf.root_hash != hex::encode(Sha256::digest(input.root_certificate.as_bytes()))
        || input.ssh.target.host_keys.is_empty()
        || input.probe_ssh.control_node_id != input.ssh.control_node_id
        || input.probe_ssh.target.node_id != input.ssh.control_node_id
        || !valid_directory(&input.checkout)
        || !valid_directory(&input.application)
        || !(input.application == input.checkout
            || input
                .application
                .strip_prefix(&input.checkout)
                .is_some_and(|suffix| suffix.starts_with('/')))
        || input.relative_root.starts_with('/')
        || input
            .relative_root
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
        || !crate::route_engine::valid_domain(&input.domain)
        || input.previous_leaf.as_ref().is_some_and(|prior| {
            prior.placement.node_id != node
                || prior.placement.scope != leaf.placement.scope
                || prior.domain != leaf.domain
                || prior.placement.user != *user
        })
    {
        return Err(laravel::abort_with(422, "route.publication_invalid"));
    }

    let full = [&input.before, &input.after];
    let sparse_caddy = compact_caddy(&input.before.caddy, &input.after.caddy)?;
    let sparse_pools = compact_pools(&input.before.pools, &input.after.pools);
    let pool_artifacts = [
        php_snapshot(&sparse_pools[0], user)?,
        php_snapshot(&sparse_pools[1], user)?,
    ];
    let mut caddy_artifacts = Vec::new();
    let mut pool_artifacts_out = Vec::new();
    let mut dns_artifacts = Vec::new();
    let vpn = input.readonly_vpn.as_ref();
    let mut vpn_publication = None;
    if let Some(vpn) = vpn.filter(|vpn| vpn.ssh.target.node_id < node) {
        vpn_publication = Some(capture_vpn(
            vpn,
            node,
            input.ssh.control_node_id,
            &mut caddy_artifacts,
            &mut pool_artifacts_out,
            &mut dns_artifacts,
        )?);
    }
    let workload_dns = match (&input.before.dns, &input.after.dns) {
        (None, None) => None,
        (Some(_), Some(_)) if vpn.is_none() => Some(intern(
            &mut dns_artifacts,
            unchanged_dns(node, &input.before, &input.after)?,
        )),
        _ => return Err(unavailable()),
    };
    let caddy_indexes = sparse_caddy.map(|artifact| intern(&mut caddy_artifacts, artifact));
    let pool_indexes = pool_artifacts.map(|artifact| intern(&mut pool_artifacts_out, artifact));
    let [before, after] = [0, 1].map(|index| ArtifactIndexes {
        caddy: caddy_indexes[index],
        php: pool_indexes[index],
        dns: workload_dns,
    });
    if let Some(vpn) = vpn.filter(|vpn| vpn.ssh.target.node_id >= node) {
        vpn_publication = Some(capture_vpn(
            vpn,
            node,
            input.ssh.control_node_id,
            &mut caddy_artifacts,
            &mut pool_artifacts_out,
            &mut dns_artifacts,
        )?);
    }
    let connection = connection(&input.ssh)?;
    let mut publication_nodes = vec![node];
    if let Some(vpn) = vpn {
        publication_nodes.push(vpn.ssh.target.node_id);
        publication_nodes.sort_unstable();
    }
    let publications = |direction: &str| -> laravel::Result<Vec<Raw>> {
        publication_nodes
            .iter()
            .enumerate()
            .map(|(index, id)| {
                if *id == node {
                    publication(index, &input.ssh, true, &before, &after, direction)
                } else {
                    let (vpn, state) = vpn.zip(vpn_publication.as_ref()).ok_or_else(unavailable)?;
                    publication(index, &vpn.ssh, false, state, state, direction)
                }
            })
            .collect()
    };
    let scope = object! { "node_id": node, "scope": leaf.placement.scope };
    let summary = |has_leaf: bool| -> laravel::Result<Raw> {
        Ok(object! {
            "route_id": input.route, "domain": input.domain, "node_ids": publication_nodes,
            "certificate_scopes": has_leaf.then_some(&scope).into_iter().collect::<Vec<_>>()
        })
    };
    let leaf_data = to_raw_value(leaf)?;
    let prior_data = input.previous_leaf.as_ref().map(to_raw_value).transpose()?;
    let mut certificates = vec![leaf_data.clone()];
    if let Some(prior) = &prior_data
        && prior.get() != leaf_data.get()
    {
        certificates.push(prior.clone());
    }
    let cleanup = object! {
        "node_id": node, "user": user, "scope": leaf.placement.scope,
        "agent_sha256": leaf.placement.agent_sha256, "in_use": false
    };
    let forward = object! {
        "routes": [summary(true)?], "certificates": [&leaf_data], "url_writes": EMPTY,
        "publications": publications("forward")?, "prepare_certificates": EMPTY,
        "cleanup": EMPTY, "retire_lan": EMPTY, "lan": EMPTY, "retire_ingress": EMPTY, "ingress": EMPTY
    };
    let restore = object! {
        "routes": [summary(prior_data.is_some())?], "certificates": prior_data.iter().collect::<Vec<_>>(),
        "url_writes": EMPTY, "publications": publications("restore")?,
        "cleanup": prior_data.is_none().then_some(&cleanup).into_iter().collect::<Vec<_>>(),
        "retire_lan": EMPTY, "lan": EMPTY, "retire_ingress": EMPTY, "ingress": EMPTY
    };
    let artifacts = object! {
        "caddy": caddy_artifacts, "php": pool_artifacts_out, "dns": dns_artifacts
    };
    let mutations = object! { "schema_version": 2, "artifacts": artifacts, "forward": forward, "restore": restore };

    let acl = acl_commands(input)?;
    let site_access = object! { "checkout": input.checkout, "relative_root": input.relative_root, "application": input.application };
    let access = object! { "user": user, "sites": [site_access] };
    let phase = object! {
        "source_access": access, "served_roots": None::<()>, "runtime": None::<()>, "acl": acl, "links": EMPTY
    };
    let workload = object! {
        "node_id": node, "instance_id": input.instance, "control_node_id": input.ssh.control_node_id,
        "host_keys": input.ssh.target.host_keys, "connection": connection,
        "prepare": phase, "selected": phase, "restore": phase
    };
    let awake = if input.wake {
        vec![object! {
            "node_id": node, "instance_id": input.instance,
            "path": format!("/dev/shm/orbit/hibernation/{}.awake", leaf.placement.scope)
        }]
    } else {
        Vec::new()
    };
    let prepare_publication = object! {
        "node_id": node, "user": user, "control_node_id": input.ssh.control_node_id,
        "host_keys": input.ssh.target.host_keys, "connection": connection,
        "before": before.caddy, "after": after.caddy, "direction": "forward",
        "alternatives": [before.caddy, after.caddy, after.caddy, after.caddy]
    };
    let key = node.to_string();
    let prepare_render = ordered([(key.as_str(), to_raw_value(&input.after.caddy.content)?)])?;
    let preparation = object! {
        "certificates": [&leaf_data], "lan": EMPTY, "publications": [prepare_publication],
        "probes": EMPTY, "renders": prepare_render, "upstream_firewalls": EMPTY
    };
    let mut scopes = input.before.certificate_scopes.clone();
    if let Some(prior) = &input.previous_leaf
        && !scopes.contains(&prior.placement.scope)
    {
        scopes.push(prior.placement.scope.clone());
        scopes.sort();
    }
    let rendered_dns = input
        .after
        .dns
        .as_deref()
        .map(|raw| serde_json::from_str::<serde_json::Value>(raw.get()))
        .transpose()?;
    let rendered = object! {
        "caddy": input.after.caddy.content, "php": php_snapshot(&input.after.pools, user)?,
        "dns": rendered_dns, "prepared": input.after.caddy.content, "scopes": scopes
    };
    let mut render_rows = vec![(node, rendered)];
    if let Some(vpn) = vpn {
        let dns: serde_json::Value =
            serde_json::from_str(vpn.after.dns.as_ref().ok_or_else(unavailable)?.get())?;
        let captured = object! {
            "caddy": vpn.after.caddy.content, "php": php_snapshot(&vpn.after.pools, &vpn.ssh.target.user)?,
            "dns": dns, "prepared": vpn.after.caddy.content, "scopes": vpn.before.certificate_scopes
        };
        render_rows.push((vpn.ssh.target.node_id, captured));
    }
    render_rows.sort_by_key(|(id, _)| *id);
    let render_rows: Vec<_> = render_rows
        .into_iter()
        .map(|(id, raw)| (id.to_string(), raw))
        .collect();
    let renders = ordered(
        render_rows
            .iter()
            .map(|(id, raw)| (id.as_str(), raw.clone())),
    )?;
    let lifecycle = object! {
        "route_id": input.route, "result_route_id": input.route, "effectful": true,
        "workloads": [workload], "awake": awake, "offline": false, "removal": false,
        "public_activated": false, "preparation": preparation, "verifications": EMPTY,
        "route_mutations": mutations, "renders": renders
    };

    let mut php_files = Vec::new();
    let mut php_tests = Vec::new();
    let mut php_reloads = Vec::new();
    if before.php != after.php {
        for (version, content) in &full[1].pools {
            if !matches!(version.as_str(), "8.4" | "8.5") {
                return Err(laravel::abort_with(409, "app-dev.php_version_unsupported"));
            }
            php_files.push(object! {
                "node_id": node, "path": format!("/etc/php/{version}/fpm/pool.d/orbit-scopes.conf"),
                "content": content, "owner": "root"
            });
            php_tests.push(object! { "node_id": node, "argv": [format!("/usr/sbin/php-fpm{version}"), "-t".into()] });
            php_reloads
                .push(object! { "node_id": node, "unit": format!("php{version}-fpm.service") });
        }
    }
    let directory = format!("/etc/caddy/orbit-certificates/{}", leaf.placement.scope);
    let target = format!("versions/{}", leaf.version);
    let leaf_work = object! {
        "node_id": node, "scope": leaf.placement.scope, "domain": input.domain, "root_hash": leaf.root_hash,
        "directory": format!("{directory}/{target}"), "current": format!("{directory}/current"),
        "target": target, "user": user
    };
    let mut caddy = Vec::new();
    let mut probes = Vec::new();
    if before.caddy != after.caddy {
        caddy.push(object! { "node_id": node, "content": input.after.caddy.content });
        probes.push(
            object! { "node_id": node, "address": input.ssh.target.host, "domain": input.domain },
        );
    }
    let ssh_node = object! {
        "control_node_id": input.ssh.control_node_id, "host": input.ssh.target.host,
        "user": user, "port": input.ssh.target.port, "identity_file": input.ssh.identity_file,
        "host_keys": input.ssh.target.host_keys, "account": user
    };
    let nodes = ordered([(key.as_str(), ssh_node)])?;
    let probe_ssh = if probes.is_empty() {
        object! {}
    } else {
        to_raw_value(&input.probe_ssh)?
    };
    let create = object! {
        "route_id": input.route, "domain": input.domain, "lan": EMPTY, "ingress_ports": EMPTY,
        "acl": acl, "links": EMPTY, "php_files": php_files, "php_tests": php_tests, "php_reloads": php_reloads,
        "leaves": [leaf_work], "caddy": caddy, "url_lines": EMPTY, "env_files": EMPTY,
        "probes": probes, "ingress": EMPTY, "dns": EMPTY, "awake": awake, "leaf_indexes": [0],
        "trust": [node], "root_certificate": input.root_certificate, "site_nodes": [node],
        "nodes": nodes, "probe_ssh": probe_ssh
    };
    let participant_node_ids = BTreeSet::from_iter(
        publication_nodes
            .into_iter()
            .chain([input.ssh.control_node_id]),
    )
    .into_iter()
    .collect();
    Ok(Payload {
        mode: "converge",
        route_lifecycle: lifecycle,
        route_create: create,
        certificates,
        participant_node_ids,
        execution_secrets: EMPTY,
    })
}

#[derive(Serialize)]
struct ArtifactIndexes {
    caddy: usize,
    php: usize,
    dns: Option<usize>,
}

fn connection(ssh: &Ssh) -> laravel::Result<Raw> {
    Ok(object! {
        "nodeHost": ssh.target.host, "nodeUser": ssh.target.user,
        "nodePort": ssh.target.port, "nodeIdentityFile": ssh.identity_file, "become": true
    })
}

fn publication(
    index: usize,
    ssh: &Ssh,
    serves: bool,
    before: &ArtifactIndexes,
    after: &ArtifactIndexes,
    direction: &str,
) -> laravel::Result<Raw> {
    Ok(object! {
        "index": index, "node_id": ssh.target.node_id, "user": ssh.target.user, "serves_routes": serves,
        "control_node_id": ssh.control_node_id, "host_keys": ssh.target.host_keys,
        "connection": connection(ssh)?, "prepared": after, "withdrawn": after, "after": after,
        "before": before, "direction": direction
    })
}

fn intern(artifacts: &mut Vec<Raw>, artifact: Raw) -> usize {
    if let Some(index) = artifacts
        .iter()
        .position(|existing| existing.get() == artifact.get())
    {
        return index;
    }
    artifacts.push(artifact);
    artifacts.len() - 1
}

fn capture_vpn(
    vpn: &VpnCapture,
    workload: i64,
    control: i64,
    caddy: &mut Vec<Raw>,
    php: &mut Vec<Raw>,
    dns: &mut Vec<Raw>,
) -> laravel::Result<ArtifactIndexes> {
    let node = vpn.ssh.target.node_id;
    let before = &vpn.before;
    let after = &vpn.after;
    if node < 1
        || node == workload
        || vpn.ssh.control_node_id != control
        || vpn.ssh.target.host_keys.is_empty()
        || before.caddy != after.caddy
        || before.pools != after.pools
        || before.certificate_scopes != after.certificate_scopes
    {
        return Err(unavailable());
    }
    let artifact = unchanged_dns(node, before, after)?;
    let [sparse, _] = compact_caddy(&before.caddy, &after.caddy)?;
    Ok(ArtifactIndexes {
        caddy: intern(caddy, sparse),
        php: intern(php, php_snapshot(&[], &vpn.ssh.target.user)?),
        dns: Some(intern(dns, artifact)),
    })
}

fn unchanged_dns(node: i64, before: &Snapshot, after: &Snapshot) -> laravel::Result<Raw> {
    let old = before.dns.as_deref().ok_or_else(unavailable)?;
    let new = after.dns.as_deref().ok_or_else(unavailable)?;
    if old.get() != new.get() {
        return Err(unavailable());
    }

    #[derive(Deserialize)]
    struct Dns {
        node_id: i64,
        retired: serde_json::Value,
    }
    let captured: Dns = serde_json::from_str(old.get())?;
    if captured.node_id != node {
        return Err(unavailable());
    }
    // A read-only DNS publication carries PHP's sparse no-change artifact.
    let catalog = "{}\n";
    Ok(object! {
        "node_id": node, "records": "# Managed by Orbit.\n\n", "catalog": catalog,
        "digest": hex::encode(Sha256::digest(catalog.as_bytes())), "retired": captured.retired
    })
}

/// Preserve renderer order and group multiple blocks belonging to one site.
fn caddy_groups(text: &str) -> (&str, Vec<(&str, Vec<String>)>) {
    let mut markers = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(marker) = line
            .strip_prefix("# orbit: ")
            .and_then(|line| line.strip_suffix('\n'))
            && marker
                .split_once(' ')
                .is_some_and(|(source, group)| !source.is_empty() && !group.is_empty())
        {
            markers.push((offset, marker));
        }
        offset += line.len();
    }
    let header = &text[..markers.first().map_or(text.len(), |(offset, _)| *offset)];
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    for (index, (start, name)) in markers.iter().enumerate() {
        let end = markers
            .get(index + 1)
            .map_or(text.len(), |(offset, _)| *offset);
        let block = format!("{}\n", text[*start..end].trim_end_matches('\n'));
        if let Some((_, blocks)) = groups.iter_mut().find(|(key, _)| key == name) {
            blocks.push(block);
        } else {
            groups.push((name, vec![block]));
        }
    }
    (header, groups)
}

fn compact_caddy(before: &Caddy, after: &Caddy) -> laravel::Result<[Raw; 2]> {
    let [prior, next] = [before, after].map(|caddy| caddy_groups(&caddy.content));
    let render = |source: &Caddy,
                  (header, groups): &(&str, Vec<(&str, Vec<String>)>),
                  other: &[(&str, Vec<String>)]|
     -> laravel::Result<Raw> {
        let blocks: Vec<_> = groups
            .iter()
            .filter(|(key, blocks)| {
                other
                    .iter()
                    .find(|(other_key, _)| other_key == key)
                    .is_none_or(|(_, other_blocks)| other_blocks != blocks)
            })
            .flat_map(|(_, blocks)| blocks.iter().map(String::as_str))
            .collect();
        let mut content = format!("{}\n", header.trim_end_matches('\n'));
        if !blocks.is_empty() {
            content.push('\n');
            content.push_str(&blocks.join("\n"));
        }
        let hash = hex::encode(Sha256::digest(content.as_bytes()));
        Ok(object! {
            "content": content, "version": &hash[..32], "listen_addresses": source.listen_addresses,
            "unserved": blocks.is_empty(), "had_served_groups": !groups.is_empty()
        })
    };
    Ok([
        render(before, &prior, &next.1)?,
        render(after, &next, &prior.1)?,
    ])
}

fn pools_by_section(text: &str) -> (&str, Vec<(&str, &str)>) {
    let mut markers = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some(name) = line
            .trim_end_matches(['\n', '\r'])
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
            .filter(|name| !name.is_empty() && !name.contains(']'))
        {
            markers.push((offset, name));
        }
        offset += line.len();
    }
    let prefix = &text[..markers.first().map_or(text.len(), |(offset, _)| *offset)];
    let sections = markers
        .iter()
        .enumerate()
        .map(|(index, (start, name))| {
            let end = markers
                .get(index + 1)
                .map_or(text.len(), |(offset, _)| *offset);
            (*name, &text[*start..end])
        })
        .collect();
    (prefix, sections)
}

fn compact_pools(
    before: &[(String, String)],
    after: &[(String, String)],
) -> [Vec<(String, String)>; 2] {
    let subset = |source: &[(String, String)], other: &[(String, String)]| {
        source
            .iter()
            .filter_map(|(version, content)| {
                let (prefix, sections) = pools_by_section(content);
                let remaining = other
                    .iter()
                    .find(|(v, _)| v == version)
                    .map(|(_, text)| pools_by_section(text).1)
                    .unwrap_or_default();
                let changed: String = sections
                    .into_iter()
                    .filter(|(name, section)| {
                        remaining
                            .iter()
                            .find(|(n, _)| n == name)
                            .is_none_or(|(_, other)| other != section)
                    })
                    .map(|(_, section)| section)
                    .collect();
                (!changed.is_empty()).then(|| (version.clone(), format!("{prefix}{changed}")))
            })
            .collect()
    };
    [subset(before, after), subset(after, before)]
}

fn php_snapshot(pools: &[(String, String)], user: &str) -> laravel::Result<Raw> {
    let configurations = pools
        .iter()
        .map(|(version, content)| Ok((version.as_str(), to_raw_value(content)?)))
        .collect::<Result<Vec<_>, serde_json::Error>>()?;
    Ok(object! { "configurations": ordered(configurations)?, "account_user": user })
}

fn valid_directory(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|path| {
        path.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..")
                && !segment.bytes().any(|byte| byte.is_ascii_control())
        })
    })
}

fn acl_commands(input: &Input) -> laravel::Result<Vec<Raw>> {
    let node = input.ssh.target.node_id;
    let checkout = input.checkout.as_str();
    let root = format!("{checkout}/{}", input.relative_root);
    let optional_storage = format!("{}/storage/app/public", input.application);
    let mut paths = vec![root.as_str()];
    if input.laravel && root.ends_with("/public") {
        paths.push(&optional_storage);
    }
    let mut passage = Vec::new();
    for path in &paths {
        for parent in Path::new(path)
            .ancestors()
            .skip(1)
            .filter_map(Path::to_str)
            .filter(|path| *path != "/")
        {
            if !passage.contains(&parent) {
                passage.push(parent);
            }
        }
    }
    let required: BTreeSet<_> = Path::new(&root)
        .ancestors()
        .filter_map(Path::to_str)
        .collect();
    let as_user = [
        "/usr/sbin/runuser",
        "-u",
        &input.ssh.target.user,
        "--",
        "/usr/bin/env",
        "-C",
        "/",
    ];
    let command = |argv: Vec<&str>| -> laravel::Result<Raw> {
        let optional: Vec<_> = argv
            .iter()
            .copied()
            .filter(|path| {
                (paths.contains(path) || passage.contains(path)) && !required.contains(path)
            })
            .collect();
        if optional.is_empty() {
            Ok(object! { "node_id": node, "argv": argv })
        } else {
            Ok(object! { "node_id": node, "argv": argv, "optional_paths": optional })
        }
    };
    Ok(vec![
        command(
            [
                as_user.as_slice(),
                &[
                    "/usr/bin/find",
                    "-P",
                    checkout,
                    "-type",
                    "d",
                    "-exec",
                    "/usr/bin/setfacl",
                    "-m",
                    "d:u:caddy:---",
                    "--",
                    "{}",
                    "+",
                ],
            ]
            .concat(),
        )?,
        command(
            [
                as_user.as_slice(),
                &[
                    "/usr/bin/setfacl",
                    "-P",
                    "-R",
                    "-n",
                    "-m",
                    "u:caddy:---",
                    "--",
                    checkout,
                ],
            ]
            .concat(),
        )?,
        command(
            [
                &["/usr/bin/setfacl", "-m", "u:caddy:--x", "--"][..],
                &passage,
            ]
            .concat(),
        )?,
        command(
            [
                as_user.as_slice(),
                &["/usr/bin/find", "-P"],
                &paths,
                &[
                    "-type",
                    "d",
                    "-exec",
                    "/usr/bin/setfacl",
                    "-m",
                    "d:u:caddy:r-x",
                    "--",
                    "{}",
                    "+",
                ],
            ]
            .concat(),
        )?,
        command(
            [
                as_user.as_slice(),
                &[
                    "/usr/bin/setfacl",
                    "-P",
                    "-R",
                    "-n",
                    "-m",
                    "u:caddy:r-X",
                    "--",
                ],
                &paths,
            ]
            .concat(),
        )?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[derive(Deserialize)]
    struct Case {
        input: Input,
        expected: Raw,
    }

    const STATIC: &str = include_str!("../tests/fixtures/native-route-static.json");
    const COLOCATED_VPN: &str = include_str!("../tests/fixtures/native-route-colocated-vpn.json");
    const VPN: &str = include_str!("../tests/fixtures/native-route-vpn.json");
    const LARAVEL: &str = include_str!("../tests/fixtures/native-route-laravel.json");

    #[test]
    fn private_checkout_plans_match_php_byte_for_byte() {
        for fixture in [STATIC, LARAVEL, VPN, COLOCATED_VPN] {
            let case: Case = serde_json::from_str(fixture).unwrap();
            let actual = crate::php_json::encode_ordered(&build(&case.input).unwrap()).unwrap();
            let expected = case.expected.get();
            let first_difference = actual
                .bytes()
                .zip(expected.bytes())
                .position(|(a, b)| a != b);
            assert!(
                actual == expected,
                "PHP byte difference at {first_difference:?}"
            );
        }
    }

    #[tokio::test]
    async fn vpn_plan_matches_php_with_dns_rendered_from_stored_facts() -> laravel::Result<()> {
        use crate::route_publication::dns::{Site, capture};

        let database = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", database.path().display());
        let application = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        application
            .scope(async || {
                let mut tx = crate::activity_http::gateway_db()?.begin().await?;
                let fixture = include_str!("../tests/fixtures/private-dns-publication.sql");
                for statement in fixture
                    .split(';')
                    .take_while(|sql| !sql.trim_start().starts_with("insert"))
                {
                    tx.query(laravel::db::sqlx::AssertSqlSafe(statement))
                        .statement()
                        .await?;
                }
                tx.query(
                    "insert into nodes values
                (1,null,'active','dev.test','10.44.0.9',null,null),
                (2,null,'active',null,'10.44.0.209',null,null)",
                )
                .statement()
                .await?;
                tx.query(
                    "insert into node_roles values
                (1,1,null,'app-dev','active',null,null),
                (2,2,null,'swamp','active',null,null),
                (3,2,null,'vpn','active',null,null)",
                )
                .statement()
                .await?;

                for (fixture, node) in [(VPN, 2), (COLOCATED_VPN, 1)] {
                    tx.query("update node_roles set node_id=? where role='vpn'")
                        .bind(node)
                        .statement()
                        .await?;
                    let mut case: Case = serde_json::from_str(fixture)?;
                    let before = capture(&mut tx, &[], &[]).await?.native_artifact(node)?;
                    let after = capture(
                        &mut tx,
                        &[Site {
                            domain: &case.input.domain,
                            node: 1,
                            proxy: false,
                            secondary: false,
                        }],
                        &[],
                    )
                    .await?
                    .native_artifact(node)?;
                    let (old, new) = match &mut case.input.readonly_vpn {
                        Some(vpn) => (&mut vpn.before, &mut vpn.after),
                        None => (&mut case.input.before, &mut case.input.after),
                    };
                    assert_eq!(
                        crate::php_json::encode_ordered(&before)?,
                        old.dns.as_ref().unwrap().get()
                    );
                    assert_eq!(
                        crate::php_json::encode_ordered(&after)?,
                        new.dns.as_ref().unwrap().get()
                    );
                    old.dns = Some(before);
                    new.dns = Some(after);
                    assert_eq!(
                        crate::php_json::encode_ordered(&build(&case.input)?)?,
                        case.expected.get()
                    );
                }
                Ok(())
            })
            .await
    }

    #[test]
    fn only_changed_caddy_groups_enter_the_compact_artifact() {
        let caddy = |content: String| Caddy {
            content,
            version: String::new(),
            listen_addresses: vec!["10.44.0.9".to_owned()],
            unserved: false,
        };
        let shared =
            "# orbit: ai-router collector\nhttps://collector.orbit {\n    respond 204\n}\n";
        let new = "# orbit: app-dev app-instance-1\nhttps://app.dev.test {\n    respond 200\n}\n";
        let before = caddy(format!("# Caddy\n\n{shared}"));
        let after = caddy(format!("# Caddy\n\n{shared}\n{new}"));
        let [before, after] = compact_caddy(&before, &after).unwrap();
        let before: Value = serde_json::from_str(before.get()).unwrap();
        let after: Value = serde_json::from_str(after.get()).unwrap();
        assert_eq!(before["content"], "# Caddy\n");
        assert_eq!(after["content"], format!("# Caddy\n\n{new}"));
        assert_eq!(before["had_served_groups"], true);
        assert_eq!(before["unserved"], true);
    }

    #[test]
    fn refuses_a_changed_vpn_snapshot() {
        for fixture in [VPN, COLOCATED_VPN] {
            let mut input = serde_json::from_str::<Case>(fixture).unwrap().input;
            let after = match input.readonly_vpn.as_mut() {
                Some(vpn) => &mut vpn.after,
                None => &mut input.after,
            };
            let mut dns = serde_json::from_str::<Value>(after.dns.as_ref().unwrap().get()).unwrap();
            dns["records"] =
                serde_json::json!("# Managed by Orbit.\nhost-record=new.dev.test,10.44.0.9\n");
            after.dns = Some(to_raw_value(&dns).unwrap());
            assert!(
                build(&input)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("operation.kind_unavailable")
            );
        }
    }

    #[test]
    fn nested_node_tld_needs_a_dns_write_in_php() {
        let case: Case = serde_json::from_str(include_str!(
            "../tests/fixtures/native-route-nested-tld-vpn.json"
        ))
        .unwrap();
        let expected: Value = serde_json::from_str(case.expected.get()).unwrap();
        assert_eq!(expected["route_create"]["dns"].as_array().unwrap().len(), 1);
        assert!(
            build(&case.input)
                .err()
                .unwrap()
                .to_string()
                .contains("operation.kind_unavailable")
        );
    }

    #[test]
    fn refuses_multi_node_ingress_and_dns_before_building_the_plan() {
        let mut input = serde_json::from_str::<Case>(STATIC).unwrap().input;
        input.serving_nodes.push(3);
        assert!(
            build(&input)
                .err()
                .unwrap()
                .to_string()
                .contains("operation.kind_unavailable")
        );
        input.serving_nodes.pop();
        input.ingress = Some(3);
        assert!(build(&input).is_err());
        input.ingress = None;
        input.before.dns = Some(to_raw_value(&true).unwrap());
        assert!(build(&input).is_err());
    }
}
