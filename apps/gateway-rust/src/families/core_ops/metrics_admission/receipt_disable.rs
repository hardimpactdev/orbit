//! Receipt-plan qualification and step builder for `metrics.disable`.
//! Matches `App\Domain\Metrics\RustMetricsDisableAdmission`.
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    container_plan::{self, GRAFANA_PASSWORD_PATH},
    receipt_enable::{node_supports_plan, read_json},
    render::{
        CADVISOR_BINARY, CADVISOR_SHA256, EXPORTER_DROP_IN_DIR, EXPORTER_PACKAGE, ZFS_SAMPLES,
        ZFS_SCRIPT, ZFS_SERVICE, ZFS_TIMER,
    },
    role_input::{MetricsAssignment, NodeRow},
};

const CERT_DIR: &str = "/etc/caddy/orbit-metrics-cert-current";
const CERT_FILES: [&str; 3] = ["metrics.key", "metrics.pem", "root-ca.pem"];
const CADDYFILE: &str = "/etc/caddy/Caddyfile";
const CADDY_LOCK: &str = "/etc/caddy/.orbit-publish.lock";
const RECOVERY_DIR: &str = "/var/lib/orbit/executor/config-recovery";
const EXPORTER_DROP_IN: &str = "/etc/systemd/system/prometheus-node-exporter.service.d/orbit.conf";
const CADVISOR_UNIT: &str = "/etc/systemd/system/orbit-cadvisor.service";

const REQUIRED_ACTIONS: &[&str] = &[
    "config.apply",
    "docker.container.ensure",
    "docker.container.read",
    "docker.volume.read",
    "file.delete_if_digest",
    "file.ensure",
    "file.private.match",
    "file.read",
    "package.ensure",
    "systemd.manager.ensure",
    "systemd.unit.ensure",
    "tcp.listen.read",
    "ufw.ensure_rule",
];

const REQUIRED_FEATURES: &[&str] = &[
    "docker.container.expected_id",
    "docker.container.read_presence",
    "docker.container.read_membership",
    "file.private.match_numeric_owner",
    "systemd.unit.ensure_reset_failed",
    "ufw.ensure_rule_untagged_input",
];

pub(crate) struct DisableProbe {
    pub(crate) node_id: i64,
    pub(crate) assignment_id: i64,
    pub(crate) password_sha256: String,
    pub(crate) caddy: Value,
    pub(crate) role_marker: Value,
    pub(crate) exporter_marker: Value,
    pub(crate) grafana_file: Value,
    pub(crate) certs: [Value; 3],
    pub(crate) containers: BTreeMap<String, Value>,
    pub(crate) volumes: BTreeMap<String, Value>,
    pub(crate) units: BTreeMap<String, Value>,
}

fn receipt_plan_enabled() -> bool {
    crate::var("ORBIT_RUST_RECEIPT_PLANS", "")
        .split(',')
        .any(|entry| entry.trim() == "metrics.disable")
}

/// Probe the live host state over NATS before claiming the SQLite writer lock.
pub(crate) async fn probe(
    node_id: i64,
    assignment_id: i64,
    password: &str,
) -> Option<DisableProbe> {
    if !receipt_plan_enabled() || password.is_empty() {
        return None;
    }
    if !node_supports_plan(node_id, REQUIRED_ACTIONS, REQUIRED_FEATURES).await {
        return None;
    }
    let password_sha256 = hex::encode(Sha256::digest(password.as_bytes()));
    let containers = container_plan::owned_containers(assignment_id);
    let volumes = container_plan::retained_volumes();
    let unit_paths = [
        "/etc/orbit/metrics/.orbit-owner".to_owned(),
        format!("/etc/systemd/system/{}.service", containers[0].0),
        format!("/etc/systemd/system/{}.service", containers[1].0),
    ];

    let result = tokio::time::timeout(Duration::from_secs(5), async {
        let (
            caddy,
            role_marker,
            exporter_marker,
            grafana_file,
            cert0,
            cert1,
            cert2,
            c0,
            c1,
            v0,
            v1,
            u0,
            u1,
            u2,
        ) = tokio::join!(
            read_json(node_id, "caddy", "file.read", json!({"path": CADDYFILE})),
            read_json(
                node_id,
                "role-marker",
                "file.read",
                json!({"path": "/etc/orbit/metrics/.orbit-owner"})
            ),
            read_json(
                node_id,
                "exporter-marker",
                "file.read",
                json!({"path": EXPORTER_DROP_IN})
            ),
            read_json(
                node_id,
                "grafana-file",
                "file.private.match",
                json!({
                    "path": GRAFANA_PASSWORD_PATH,
                    "sha256": password_sha256,
                    "owner": {"uid": 472, "gid": 472, "mode": "0400"},
                })
            ),
            read_json(
                node_id,
                "cert-0",
                "file.read",
                json!({"path": format!("{CERT_DIR}/{}", CERT_FILES[0])})
            ),
            read_json(
                node_id,
                "cert-1",
                "file.read",
                json!({"path": format!("{CERT_DIR}/{}", CERT_FILES[1])})
            ),
            read_json(
                node_id,
                "cert-2",
                "file.read",
                json!({"path": format!("{CERT_DIR}/{}", CERT_FILES[2])})
            ),
            read_json(
                node_id,
                "container-0",
                "docker.container.read",
                json!({
                    "name": containers[0].0,
                    "presence": true,
                    "labels": containers[0].1.keys().collect::<Vec<_>>(),
                    "timeout_seconds": 3,
                })
            ),
            read_json(
                node_id,
                "container-1",
                "docker.container.read",
                json!({
                    "name": containers[1].0,
                    "presence": true,
                    "labels": containers[1].1.keys().collect::<Vec<_>>(),
                    "timeout_seconds": 3,
                })
            ),
            read_json(
                node_id,
                "volume-0",
                "docker.volume.read",
                json!({"name": volumes[0].0, "labels": volumes[0].1, "timeout_seconds": 3})
            ),
            read_json(
                node_id,
                "volume-1",
                "docker.volume.read",
                json!({"name": volumes[1].0, "labels": volumes[1].1, "timeout_seconds": 3})
            ),
            read_json(
                node_id,
                "unit-0",
                "file.read",
                json!({"path": unit_paths[0]})
            ),
            read_json(
                node_id,
                "unit-1",
                "file.read",
                json!({"path": unit_paths[1]})
            ),
            read_json(
                node_id,
                "unit-2",
                "file.read",
                json!({"path": unit_paths[2]})
            ),
        );
        let mut container_map = BTreeMap::new();
        container_map.insert(containers[0].0.clone(), c0?);
        container_map.insert(containers[1].0.clone(), c1?);
        let mut volume_map = BTreeMap::new();
        volume_map.insert(volumes[0].0.clone(), v0?);
        volume_map.insert(volumes[1].0.clone(), v1?);
        let mut unit_map = BTreeMap::new();
        unit_map.insert(unit_paths[0].clone(), u0?);
        unit_map.insert(unit_paths[1].clone(), u1?);
        unit_map.insert(unit_paths[2].clone(), u2?);
        Some(DisableProbe {
            node_id,
            assignment_id,
            password_sha256,
            caddy: caddy?,
            role_marker: role_marker?,
            exporter_marker: exporter_marker?,
            grafana_file: grafana_file?,
            certs: [cert0?, cert1?, cert2?],
            containers: container_map,
            volumes: volume_map,
            units: unit_map,
        })
    })
    .await
    .ok()??;
    Some(result)
}

pub(crate) fn build_plan(
    probe: &DisableProbe,
    assignment: &MetricsAssignment,
    node: &NodeRow,
    intent: &Value,
    current_files: &[(String, String)],
    password: &str,
) -> Option<Vec<(String, Value)>> {
    if probe.node_id != node.id || probe.assignment_id != assignment.id {
        return None;
    }
    let password_sha256 = hex::encode(Sha256::digest(password.as_bytes()));
    if password_sha256 != probe.password_sha256 {
        return None;
    }
    let fleet = intent["fleet"].as_array()?;
    let caddy = intent["caddy"].as_object()?;
    let publication = caddy.get("caddy")?.as_object()?;
    let withdrawals = intent["certificates"]["withdrawals"].as_array()?;
    let dns = intent["dns"].as_array()?;

    if intent["purge_data"] != false
        || node.architecture != "x86_64"
        || caddy.get("node_id")?.as_i64()? != node.id
        || publication.get("unserved")?.as_bool()?
        || fleet.len() != 1
        || fleet[0]["exporter_node_id"].as_i64()? != node.id
        || fleet[0]["service"]["pools"]
            .as_array()
            .is_none_or(|p| !p.is_empty())
        || !fleet[0]["service"]["caddy"].is_null()
        || withdrawals.as_slice() != [json!({"node_id": node.id, "scope": "role-metrics"})]
        || dns.iter().any(|entry| entry["before"] != entry["after"])
    {
        return None;
    }

    let service = &fleet[0]["service"];
    let exporter_files = service["files"].as_array()?;
    let exporter_drop_in = exporter_files.first()?["content"].as_str()?;
    let from = file_digest(&probe.caddy)?;
    let role_marker_sha = hex::encode(Sha256::digest(b"metrics\n"));
    let exporter_drop_in_sha = hex::encode(Sha256::digest(exporter_drop_in.as_bytes()));
    if file_digest(&probe.role_marker).as_deref() != Some(&role_marker_sha)
        || file_digest(&probe.exporter_marker).as_deref() != Some(&exporter_drop_in_sha)
        || probe.grafana_file["matches"] != true
    {
        return None;
    }

    let address = node.wireguard_ip.as_deref()?;
    let current_map: BTreeMap<String, String> = current_files.iter().cloned().collect();
    let stock_units = container_plan::plan_for(assignment.id, address, &current_map, false).ok()?;
    let pinned_units = container_plan::plan_for(assignment.id, address, &current_map, true).ok()?;
    let containers = container_plan::owned_containers(assignment.id);
    let retained = container_plan::retained_volumes();

    let content = publication.get("content")?.as_str()?;
    let mut steps: Vec<(String, Value)> = Vec::new();
    steps.push((
        "withdraw-site".into(),
        step("config.apply", caddy_apply(content, &from), None),
    ));
    for (index, file) in CERT_FILES.iter().enumerate() {
        let digest = file_digest(&probe.certs[index])?;
        steps.push((
            format!("remove-cert-{index}"),
            delete_step(&format!("{CERT_DIR}/{file}"), &digest),
        ));
    }
    steps.push((
        "remove-cert-directory".into(),
        step(
            "file.ensure",
            json!({"state": "absent", "path": CERT_DIR}),
            None,
        ),
    ));

    let plan_services = intent["plan"]["services"].as_array()?;
    for (index, unit) in plan_services.iter().enumerate() {
        let name = unit["name"].as_str()?;
        let (_, expected_labels) = containers.iter().find(|(n, _)| n == name)?;
        let observed = probe.containers.get(name)?;
        let id = observed["id"].as_str()?;
        if id.len() != 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        let observed_labels = observed["labels"].as_object()?;
        if expected_labels
            .iter()
            .any(|(k, v)| observed_labels.get(k).and_then(Value::as_str) != Some(v.as_str()))
        {
            return None;
        }
        steps.push((
            format!("stop-service-{index}"),
            stop_step(&format!("{name}.service")),
        ));
        steps.push((
            format!("remove-container-{index}"),
            step(
                "docker.container.ensure",
                json!({
                    "name": name,
                    "state": "absent",
                    "expected_id": id,
                    "force": true,
                    "timeout_seconds": 20,
                }),
                None,
            ),
        ));
    }
    for (index, unit) in service["units"].as_array()?.iter().enumerate() {
        steps.push((
            format!("stop-exporter-{index}"),
            stop_step(unit["service"].as_str()?),
        ));
    }
    for (index, (path, stock_content)) in stock_units.files.iter().enumerate() {
        if !path.ends_with(".service") {
            continue;
        }
        let observed = file_digest(probe.units.get(path)?)?;
        let stock_sha = hex::encode(Sha256::digest(stock_content.as_bytes()));
        let pinned_sha = hex::encode(Sha256::digest(pinned_units.files[index].1.as_bytes()));
        if observed != stock_sha && observed != pinned_sha {
            return None;
        }
        steps.push((format!("remove-unit-{index}"), delete_step(path, &observed)));
    }

    steps.push((
        "create-exporter-drop-in-directory".into(),
        step(
            "file.ensure",
            json!({"state": "directory", "path": EXPORTER_DROP_IN_DIR, "owner": {"user": "root", "group": "root", "mode": "0755"}}),
            None,
        ),
    ));
    steps.push((
        "create-exporter-config-directory".into(),
        step(
            "file.ensure",
            json!({"state": "directory", "path": "/etc/orbit/service-metrics", "owner": {"user": "root", "group": "root", "mode": "0755"}}),
            None,
        ),
    ));
    steps.push((
        "remove-exporter-drop-in".into(),
        delete_step(EXPORTER_DROP_IN, &exporter_drop_in_sha),
    ));
    let cadvisor_unit_sha = hex::encode(Sha256::digest(
        exporter_files.get(1)?["content"].as_str()?.as_bytes(),
    ));
    steps.push((
        "remove-cadvisor-unit".into(),
        delete_step(CADVISOR_UNIT, &cadvisor_unit_sha),
    ));
    steps.push((
        "remove-cadvisor-binary".into(),
        delete_step(CADVISOR_BINARY, CADVISOR_SHA256),
    ));

    let zfs_paths = [
        format!("/etc/systemd/system/{ZFS_TIMER}"),
        format!("/etc/systemd/system/{ZFS_SERVICE}"),
        ZFS_SCRIPT.to_owned(),
        ZFS_SAMPLES.to_owned(),
    ];
    for (index, file) in exporter_files.iter().enumerate() {
        let path = file["path"].as_str()?;
        if path == ZFS_SAMPLES {
            steps.push((
                "remove-zfs-samples".into(),
                step(
                    "file.ensure",
                    json!({"state": "absent", "path": path}),
                    None,
                ),
            ));
        } else if zfs_paths.iter().any(|p| p == path) {
            let sha = hex::encode(Sha256::digest(file["content"].as_str()?.as_bytes()));
            steps.push((
                format!("remove-zfs-collector-{index}"),
                delete_step(path, &sha),
            ));
        }
    }

    steps.push((
        "reload-systemd".into(),
        step(
            "systemd.manager.ensure",
            json!({"reloaded": true, "budget_ms": 30_000}),
            None,
        ),
    ));
    steps.push((
        "remove-exporter-package".into(),
        step(
            "package.ensure",
            json!({"package": EXPORTER_PACKAGE, "state": "absent"}),
            None,
        ),
    ));

    let mut rules: Vec<&Value> = service["rules"].as_array()?.iter().collect();
    rules.push(&intent["firewall"]);
    for (index, rule) in rules.into_iter().enumerate() {
        if rule["ensure"] != "absent"
            || rule["action"] != "allow"
            || rule["source"].as_str() != Some(address)
        {
            return None;
        }
        let port = rule["port"].as_i64()?;
        steps.push((
            format!("withdraw-firewall-{index}"),
            step(
                "ufw.ensure_rule",
                json!({
                    "action": "allow",
                    "port": port.to_string(),
                    "protocol": "tcp",
                    "source": address,
                    "comment": "",
                    "ensure": "absent",
                    "route": false,
                    "destination": "any",
                }),
                None,
            ),
        ));
    }

    for (path, bytes) in current_files {
        let idx = steps.len();
        let sha = hex::encode(Sha256::digest(bytes.as_bytes()));
        steps.push((format!("remove-config-{idx}"), delete_step(path, &sha)));
    }
    steps.push((
        "remove-grafana-file".into(),
        delete_step(GRAFANA_PASSWORD_PATH, &password_sha256),
    ));
    steps.push((
        "remove-role-marker".into(),
        delete_step("/etc/orbit/metrics/.orbit-owner", &role_marker_sha),
    ));
    let dirs: Vec<String> = intent["directories"]
        .as_array()?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    for (index, path) in remove_directories(&dirs).into_iter().enumerate() {
        steps.push((
            format!("remove-directory-{index}"),
            step(
                "file.ensure",
                json!({"state": "absent", "path": path}),
                None,
            ),
        ));
    }

    for (index, (name, _)) in containers.iter().enumerate() {
        steps.push((
            format!("verify-container-absent-{index}"),
            step(
                "docker.container.ensure",
                json!({"name": name, "state": "absent", "expected_id": null, "timeout_seconds": 20}),
                None,
            ),
        ));
    }
    for (name, labels) in retained {
        let expect = json!({"name": name, "labels": labels});
        let observed = probe.volumes.get(&name)?;
        if observed["name"] != name || observed["labels"] != json!(labels) {
            return None;
        }
        steps.push((
            format!("verify-volume-{name}"),
            step(
                "docker.volume.read",
                json!({"name": name, "labels": labels, "timeout_seconds": 20}),
                Some(expect),
            ),
        ));
    }
    steps.push((
        "verify-config-absent".into(),
        step(
            "file.read",
            json!({"path": "/etc/orbit/metrics"}),
            Some(json!({"state": "absent"})),
        ),
    ));
    steps.push((
        "verify-site".into(),
        step(
            "file.read",
            json!({"path": CADDYFILE}),
            Some(json!({"sha256": hex::encode(Sha256::digest(content.as_bytes()))})),
        ),
    ));
    steps.push((
        "verify-grafana-closed".into(),
        step(
            "tcp.listen.read",
            json!({"address": format!("{address}:3000")}),
            Some(json!({"state": "idle"})),
        ),
    ));

    Some(steps)
}

fn remove_directories(captured: &[String]) -> Vec<String> {
    let root = "/etc/orbit/metrics";
    let mut set = BTreeSet::new();
    set.insert(root.to_owned());
    for dir in captured {
        let mut current = dir.clone();
        while current.starts_with(&format!("{root}/")) {
            set.insert(current.clone());
            match Path::new(&current).parent() {
                Some(parent) => current = parent.to_string_lossy().into_owned(),
                None => break,
            }
        }
    }
    let mut list: Vec<String> = set.into_iter().collect();
    list.sort_by_key(|a| std::cmp::Reverse(a.matches('/').count()));
    list
}

fn file_digest(file: &Value) -> Option<String> {
    let digest = file["sha256"].as_str()?;
    (file["state"] == "present"
        && file["type"] == "file"
        && file["uid"] == 0
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| digest.to_owned())
}

fn delete_step(path: &str, sha256: &str) -> Value {
    step(
        "file.delete_if_digest",
        json!({"path": path, "sha256": sha256}),
        None,
    )
}

fn stop_step(unit: &str) -> Value {
    step(
        "systemd.unit.ensure",
        json!({
            "unit": unit,
            "enabled": false,
            "state": "stopped",
            "budget_ms": 30_000,
            "reset_failed": true,
        }),
        None,
    )
}

fn step(action: &str, input: Value, expect: Option<Value>) -> Value {
    match expect {
        Some(expect) => json!({"action": action, "input": input, "expect": expect}),
        None => json!({"action": action, "input": input}),
    }
}

fn caddy_apply(content: &str, from: &str) -> Value {
    json!({
        "lock": CADDY_LOCK,
        "recovery_dir": format!("{RECOVERY_DIR}/caddy"),
        "files": [{
            "path": CADDYFILE,
            "content": {"blob": {"content": content}},
            "from_sha256": from,
            "owner": {"user": "root", "group": "caddy", "mode": "0640"},
        }],
        "validators": [{"kind": "caddy", "config": CADDYFILE, "user": "caddy"}],
        "units": [{"unit": "caddy.service", "load": "reload"}],
    })
}
