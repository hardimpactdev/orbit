//! Receipt-plan qualification and step builder for `metrics.enable`.
//! Matches `App\Domain\Metrics\RustMetricsEnableAdmission`.
use std::{collections::BTreeMap, time::Duration};

use base64::Engine as _;
use orbit_executor_core::seal;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    container_plan::{self, GRAFANA_PASSWORD_PATH, HOST_POOL_RULES_PATH, PINNED_IMAGES},
    render::{EXPORTER_DROP_IN_DIR, EXPORTER_PACKAGE},
    role_input::{MetricsAssignment, NodeRow},
};
use crate::{
    engine,
    families::{core_ops::metrics_packages, database::credentials},
    route_publication::certificates::PublicRoot,
};

const RECIPIENT_PATH: &str = "/etc/orbit/executor/database.key";
const CADDYFILE: &str = "/etc/caddy/Caddyfile";
const CADDY_LOCK: &str = "/etc/caddy/.orbit-publish.lock";
const RECOVERY_DIR: &str = "/var/lib/orbit/executor/config-recovery";

const REQUIRED_ACTIONS: &[&str] = &[
    "config.apply",
    "docker.container.ensure",
    "docker.image.ensure",
    "docker.promtool.validate",
    "docker.volume.ensure",
    "file.create_if_absent",
    "file.delete_if_digest",
    "file.download.ensure",
    "file.ensure",
    "file.private.match",
    "file.read",
    "file.sealed.ensure",
    "http.probe",
    "package.ensure",
    "package.read",
    "systemd.manager.ensure",
    "systemd.unit.ensure",
    "systemd.unit.restart",
    "tls.ensure_csr",
    "ufw.ensure_rule",
];

const REQUIRED_FEATURES: &[&str] = &[
    "docker.container.expected_id",
    "docker.promtool.validate_rules",
    "file.private.match_numeric_owner",
    "file.sealed.ensure_numeric_owner",
    "package.ensure_verify_only",
    "systemd.manager.ensure_files",
    "tls.csr_input",
    "ufw.ensure_rule_untagged_input",
];

pub(crate) struct Probe {
    pub(crate) recipient: String,
    pub(crate) caddy_from_sha256: String,
    pub(crate) versions: BTreeMap<&'static str, String>,
}

pub(crate) struct EnableReceiptPlan {
    pub(crate) prepare: Vec<(String, Value)>,
    pub(crate) publish: Value,
}

fn receipt_plan_enabled(kind: &str) -> bool {
    crate::var("ORBIT_RUST_RECEIPT_PLANS", "")
        .split(',')
        .any(|entry| entry.trim() == kind)
}

pub(crate) async fn read_json(node: i64, label: &str, action: &str, input: Value) -> Option<Value> {
    let line = engine::request_read(
        node,
        node,
        &format!("metrics-{label}-{}", uuid::Uuid::new_v4()),
        action,
        input,
    )
    .await
    .ok()??;
    if line["status"] != "output" {
        return None;
    }
    serde_json::from_str::<Value>(line["stdout"].as_str()?).ok()
}

pub(crate) async fn node_supports_plan(node: i64, actions: &[&str], features: &[&str]) -> bool {
    let Ok(report) = engine::node_report(node).await else {
        return false;
    };
    let has_all = |field: &str, required: &[&str]| {
        report[field]
            .as_array()
            .is_some_and(|items| required.iter().all(|name| items.contains(&json!(name))))
    };
    has_all("actions", actions) && has_all("node_targets", actions) && has_all("features", features)
}

/// Probe the target Node over NATS before opening the SQLite writer transaction.
pub(crate) async fn probe(node: i64) -> Option<Probe> {
    if !receipt_plan_enabled("metrics.enable") {
        return None;
    }
    let recipient = credentials::recipient(node)?;
    if !node_supports_plan(node, REQUIRED_ACTIONS, REQUIRED_FEATURES).await {
        return None;
    }
    let (caddy, key_file, metrics_dir, cert_dir, versions) =
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                read_json(node, "caddy", "file.read", json!({"path": CADDYFILE})),
                read_json(
                    node,
                    "recipient",
                    "file.read",
                    json!({"path": RECIPIENT_PATH})
                ),
                read_json(
                    node,
                    "metrics-dir",
                    "file.read",
                    json!({"path": "/etc/orbit/metrics"})
                ),
                read_json(
                    node,
                    "cert-dir",
                    "file.read",
                    json!({"path": "/etc/caddy/orbit-metrics-cert-current"})
                ),
                metrics_packages::versions(node),
            )
        })
        .await
        .ok()?;
    let caddy = caddy?;
    let key_file = key_file?;
    let metrics_dir = metrics_dir?;
    let cert_dir = cert_dir?;
    let versions = versions?;
    let from = caddy["sha256"].as_str()?;
    if from.len() != 64
        || !from
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    if key_file["type"] != "file"
        || key_file["mode"] != "0600"
        || key_file["uid"] != 0
        || metrics_dir["state"] != "absent"
        || cert_dir["state"] != "absent"
    {
        return None;
    }
    Some(Probe {
        recipient,
        caddy_from_sha256: from.to_owned(),
        versions,
    })
}

pub(crate) fn build_plan(
    probe: &Probe,
    assignment: &MetricsAssignment,
    node: &NodeRow,
    intent: &Value,
    files: &BTreeMap<String, String>,
    password: &str,
    root: &PublicRoot,
) -> Option<EnableReceiptPlan> {
    let fleet = intent["fleet"].as_array()?;
    let caddy = intent["caddy"].as_object()?;
    let publication = caddy.get("caddy")?.as_object()?;
    let leaves = intent["certificates"]["leaves"].as_array()?;
    let dns = intent["dns"].as_array()?;

    if node.architecture != "x86_64"
        || caddy.get("node_id")?.as_i64()? != node.id
        || publication.get("unserved")?.as_bool()?
        || fleet.len() != 1
        || fleet[0]["exporter_node_id"].as_i64()? != node.id
        || fleet[0]["enabled"] != true
        || fleet[0]["service"]["pools"]
            .as_array()
            .is_none_or(|p| !p.is_empty())
        || !fleet[0]["service"]["caddy"].is_null()
        || leaves.len() != 1
        || leaves[0]["node_id"].as_i64()? != node.id
        || leaves[0]["scope"] != "role-metrics"
        || dns.iter().any(|entry| entry["before"] != entry["after"])
    {
        return None;
    }

    let leaf = &leaves[0];
    if root.sha256() != leaf["root_hash"].as_str()? || leaf["domain"] != "metrics.orbit" {
        return None;
    }

    let sealed = seal::seal(&probe.recipient, password.as_bytes()).ok()?;
    let address = node.wireguard_ip.as_deref()?;
    let pinned = container_plan::plan_for(assignment.id, address, files, true).ok()?;

    let mut prepare: Vec<(String, Value)> = Vec::new();
    for pkg in ["docker.io", "openssl"] {
        prepare.push((
            format!("package-{}", pkg.replace('.', "-")),
            package_step(pkg, probe.versions.get(pkg)?),
        ));
    }
    prepare.push((
        "docker-daemon".into(),
        step("systemd.unit.ensure", running("docker.service")),
    ));
    for (index, (name, _)) in container_plan::owned_containers(assignment.id)
        .into_iter()
        .enumerate()
    {
        prepare.push((
            format!("verify-no-container-{index}"),
            step(
                "docker.container.ensure",
                json!({"name": name, "state": "absent", "expected_id": null, "timeout_seconds": 20}),
            ),
        ));
    }
    for (repository, digest) in PINNED_IMAGES {
        let base = repository.rsplit('/').next().unwrap_or(repository);
        prepare.push((
            format!("pull-{base}"),
            step(
                "docker.image.ensure",
                json!({"name": repository, "digest": digest, "state": "present", "timeout_seconds": 120}),
            ),
        ));
    }
    for (name, labels) in container_plan::retained_volumes() {
        prepare.push((
            format!("volume-{name}"),
            step(
                "docker.volume.ensure",
                json!({"name": name, "labels": labels, "state": "present", "timeout_seconds": 20}),
            ),
        ));
    }
    for (index, dir) in intent["directories"].as_array()?.iter().enumerate() {
        prepare.push((format!("directory-{index}"), directory_step(dir.as_str()?)));
    }

    let prometheus = "/etc/orbit/metrics/prometheus.yml";
    for file_entry in intent["files"].as_array()? {
        let path = file_entry["path"].as_str()?;
        let content = file_entry["content"].as_str()?;
        if path != prometheus {
            let idx = prepare.len();
            prepare.push((format!("config-{idx}"), create_file(path, content, "0644")));
        }
    }

    let prom_bytes = files.get(prometheus)?;
    let candidate = format!(
        "/etc/orbit/metrics/prometheus-candidate-{}.yml",
        assignment.id
    );
    let digest = hex::encode(Sha256::digest(prom_bytes.as_bytes()));
    prepare.push((
        "stage-prometheus".into(),
        create_file(&candidate, prom_bytes, "0644"),
    ));
    prepare.push((
        "validate-prometheus".into(),
        step(
            "docker.promtool.validate",
            json!({
                "name": format!("orbit-metrics-check-{}", assignment.id),
                "image": pinned.services[0].image,
                "path": candidate,
                "rules_path": HOST_POOL_RULES_PATH,
                "timeout_seconds": 30,
            }),
        ),
    ));
    prepare.push((
        "publish-prometheus".into(),
        step(
            "file.ensure",
            json!({
                "state": "file",
                "path": prometheus,
                "source_path": candidate,
                "source_sha256": digest,
                "owner": {"user": "root", "group": "root", "mode": "0644"},
            }),
        ),
    ));
    let mut rm_cand = step(
        "file.delete_if_digest",
        json!({"path": candidate, "sha256": digest}),
    );
    rm_cand["cleanup_after"] = json!("stage-prometheus");
    prepare.push(("remove-prometheus-candidate".into(), rm_cand));

    let fingerprint = hex::encode(Sha256::digest(password.as_bytes()));
    let credential = json!({
        "path": GRAFANA_PASSWORD_PATH,
        "sha256": fingerprint,
        "owner": {"uid": 472, "gid": 472, "mode": "0400"},
    });
    let mut write_cred_input = credential.clone();
    write_cred_input["recipient_path"] = json!(RECIPIENT_PATH);
    write_cred_input["sealed"] = json!(sealed);
    prepare.push((
        "write-grafana-credential".into(),
        step("file.sealed.ensure", write_cred_input),
    ));
    prepare.push((
        "read-grafana-credential".into(),
        json!({
            "action": "file.private.match",
            "input": credential,
            "expect": {"matches": true},
        }),
    ));

    for (index, (path, content)) in pinned.files.iter().enumerate() {
        prepare.push((
            format!("unit-file-{index}"),
            create_file(path, content, "0644"),
        ));
    }
    let units: Vec<String> = pinned
        .services
        .iter()
        .map(|s| format!("{}.service", s.name))
        .collect();
    prepare.push((
        "load-metrics-units".into(),
        reload_step(&format!("metrics-{}", assignment.id), &units),
    ));
    for (index, unit) in units.iter().enumerate() {
        prepare.push((
            format!("start-metrics-unit-{index}"),
            step(
                "systemd.unit.ensure",
                json!({"unit": unit, "enabled": false, "state": "running", "budget_ms": 30_000}),
            ),
        ));
    }
    prepare.push((
        "prometheus-ready".into(),
        probe_step("http://127.0.0.1:9090/-/ready"),
    ));
    prepare.push((
        "grafana-ready".into(),
        probe_step(&format!("http://{address}:3000/api/health")),
    ));

    let service = &fleet[0]["service"];
    prepare.push((
        "exporter-package".into(),
        package_step(EXPORTER_PACKAGE, probe.versions.get(EXPORTER_PACKAGE)?),
    ));
    prepare.push((
        "exporter-drop-in-directory".into(),
        directory_step(EXPORTER_DROP_IN_DIR),
    ));
    prepare.push((
        "exporter-config-directory".into(),
        directory_step("/etc/orbit/service-metrics"),
    ));
    for (index, download) in service["downloads"].as_array()?.iter().enumerate() {
        prepare.push((
            format!("exporter-download-{index}"),
            json!({
                "action": "file.download.ensure",
                "input": {
                    "path": download["path"],
                    "url": download["url"],
                    "sha256": download["checksum"],
                    "redirect_hosts": ["release-assets.githubusercontent.com", "objects.githubusercontent.com"],
                    "max_bytes": 64 * 1024 * 1024,
                    "budget_ms": 90_000,
                    "expected": "absent",
                    "owner": {"user": "root", "group": "root", "mode": "0755"},
                },
                "receipt_expect": {
                    "sha256": download["checksum"],
                    "uid": 0,
                    "gid": 0,
                    "mode": 0o755,
                },
            }),
        ));
    }
    for (index, file) in service["files"].as_array()?.iter().enumerate() {
        if file["ensure"] == "present" {
            prepare.push((
                format!("exporter-file-{index}"),
                create_file(
                    file["path"].as_str()?,
                    file["content"].as_str()?,
                    file["mode"].as_str()?,
                ),
            ));
        }
    }
    let exporters: Vec<String> = service["units"]
        .as_array()?
        .iter()
        .filter(|u| u["enabled"] == true)
        .filter_map(|u| u["service"].as_str().map(str::to_owned))
        .collect();
    prepare.push((
        "load-exporter-units".into(),
        reload_step(&format!("exporters-{}", assignment.id), &exporters),
    ));
    for (index, unit) in exporters.iter().enumerate() {
        prepare.push((
            format!("start-exporter-{index}"),
            step("systemd.unit.ensure", running(unit)),
        ));
        prepare.push((
            format!("restart-exporter-{index}"),
            json!({
                "action": "systemd.unit.restart",
                "input": {"unit": unit, "budget_ms": 30_000},
                "receipt_expect": {"state": "restarted"},
            }),
        ));
    }
    for (index, rule) in service["rules"].as_array()?.iter().enumerate() {
        prepare.push((format!("exporter-rule-{index}"), firewall_step(rule)?));
    }
    for (index, check) in service["checks"].as_array()?.iter().enumerate() {
        prepare.push((
            format!("verify-exporter-{index}"),
            probe_step(check.as_str()?),
        ));
    }

    let version = leaf["version"].as_str()?;
    let directory = format!("/var/lib/orbit/role-certificates/role-metrics/{version}");
    prepare.push((
        "metrics-csr".into(),
        json!({
            "action": "tls.ensure_csr",
            "input": {
                "directory": directory,
                "key": format!("{directory}/key.pem"),
                "user": "root",
                "group": "root",
                "directory_mode": "0700",
                "key_mode": "0600",
                "subject": "/CN=Orbit",
                "domain": leaf["domain"],
            },
            "receipt_expect": {"format": "pem-csr"},
        }),
    ));

    let caddy_content = publication.get("content")?.as_str()?;
    let publish = json!({
        "node": node.id,
        "address": address,
        "domain": leaf["domain"],
        "root": root.pem(),
        "root_hash": leaf["root_hash"],
        "key": format!("{directory}/key.pem"),
        "password_sha256": fingerprint,
        "steps": {
            "metrics-allow-gateway": firewall_step(&intent["firewall"])?,
            "metrics-publish-site": step("config.apply", caddy_apply(caddy_content, &probe.caddy_from_sha256)),
        },
    });

    Some(EnableReceiptPlan { prepare, publish })
}

fn step(action: &str, input: Value) -> Value {
    json!({"action": action, "input": input})
}

fn create_file(path: &str, bytes: &str, mode: &str) -> Value {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes.as_bytes());
    step(
        "file.create_if_absent",
        json!({
            "path": path,
            "content": {"blob": {"base64": encoded}},
            "owner": {"user": "root", "group": "root", "mode": mode},
        }),
    )
}

fn package_step(package: &str, version: &str) -> Value {
    step(
        "package.ensure",
        json!({"package": package, "state": "present", "version": version, "verify_only": true}),
    )
}

fn directory_step(path: &str) -> Value {
    step(
        "file.ensure",
        json!({"state": "directory", "path": path, "owner": {"user": "root", "group": "root", "mode": "0755"}}),
    )
}

fn running(unit: &str) -> Value {
    json!({"unit": unit, "enabled": true, "state": "running", "budget_ms": 30_000})
}

fn reload_step(nonce: &str, units: &[String]) -> Value {
    let hash = hex::encode(Sha256::digest(nonce.as_bytes()));
    step(
        "systemd.manager.ensure",
        json!({
            "reloaded": true,
            "budget_ms": 30_000,
            "files": {
                "nonce": &hash[..32],
                "marker": "/var/lib/orbit/executor/metrics-systemd.marker",
                "units": units,
            },
        }),
    )
}

fn probe_step(url: &str) -> Value {
    step("http.probe", json!({"url": url, "budget_ms": 30_000}))
}

fn firewall_step(rule: &Value) -> Option<Value> {
    let port = rule["port"].as_i64()?;
    Some(step(
        "ufw.ensure_rule",
        json!({
            "action": rule["action"],
            "port": port.to_string(),
            "protocol": "tcp",
            "source": rule["source"],
            "comment": "",
            "ensure": rule["ensure"],
            "route": false,
            "destination": "any",
        }),
    ))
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
