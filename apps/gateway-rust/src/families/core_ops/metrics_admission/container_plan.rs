//! Canonical Prometheus and Grafana container specifications, units and labels.
//! Matches `App\Domain\Metrics\MetricsContainerPlan` byte for byte.
use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::route_engine::invalid;

pub(crate) const HASH_LABEL: &str = "com.orbit.metrics.spec-hash";
pub(crate) const HOST_POOL_RULES_PATH: &str = "/etc/orbit/metrics/orbit-zfs.rules.yml";
pub(crate) const POOL_RULES_PATH: &str = "/etc/prometheus/rules.yml";
pub(crate) const GRAFANA_PASSWORD_PATH: &str = "/etc/orbit/metrics/grafana/admin-password";

pub(crate) const PINNED_IMAGES: [(&str, &str); 2] = [
    (
        "prom/prometheus",
        "sha256:63805ebb8d2b3920190daf1cb14a60871b16fd38bed42b857a3182bc621f4996",
    ),
    (
        "grafana/grafana",
        "sha256:a1701c2180249361737a99a01bc770db39381640e4d631825d38ff4535efa47d",
    ),
];

const PATHS: [&str; 8] = [
    "/etc/orbit/metrics/prometheus.yml",
    "/etc/orbit/metrics/grafana/grafana.ini",
    "/etc/orbit/metrics/grafana/provisioning/datasources/prometheus.yml",
    "/etc/orbit/metrics/grafana/provisioning/dashboards/provider.yml",
    "/etc/orbit/metrics/grafana/dashboards/orbit-node-resources.json",
    "/etc/orbit/metrics/grafana/dashboards/orbit-caddy.json",
    "/etc/orbit/metrics/grafana/dashboards/orbit-fpm.json",
    GRAFANA_PASSWORD_PATH,
];

pub(crate) fn owned_containers(assignment: i64) -> Vec<(String, BTreeMap<String, String>)> {
    ["prometheus", "grafana"]
        .into_iter()
        .map(|service| {
            let mut map = labels(service, false);
            map.insert(
                "com.orbit.metrics.assignment".into(),
                assignment.to_string(),
            );
            (service_name(service), map)
        })
        .collect()
}

pub(crate) fn retained_volumes() -> Vec<(String, BTreeMap<String, String>)> {
    ["prometheus", "grafana"]
        .into_iter()
        .map(|service| (volume_name(service), labels(service, true)))
        .collect()
}

pub(crate) struct ContainerService {
    pub(crate) name: String,
    pub(crate) image: String,
    pub(crate) unit: String,
    pub(crate) volume_args: Vec<String>,
    pub(crate) argv: Vec<String>,
    pub(crate) check: Value,
}

impl ContainerService {
    pub(crate) fn to_value(&self) -> Value {
        json!({
            "name": self.name,
            "image": self.image,
            "unit": self.unit,
            "volume_args": self.volume_args,
            "argv": self.argv,
            "check": self.check,
        })
    }
}

pub(crate) struct ContainerPlan {
    pub(crate) services: Vec<ContainerService>,
    pub(crate) files: Vec<(String, String)>,
}

impl ContainerPlan {
    pub(crate) fn to_value(&self) -> Value {
        json!({
            "services": self.services.iter().map(ContainerService::to_value).collect::<Vec<_>>(),
            "files": self.files.iter().map(|(path, content)| json!({"path": path, "content": content})).collect::<Vec<_>>(),
        })
    }
}

pub(crate) fn plan_for(
    assignment: i64,
    address: &str,
    configuration: &BTreeMap<String, String>,
    pinned: bool,
) -> laravel::Result<ContainerPlan> {
    if configuration
        .keys()
        .any(|path| path.ends_with("/admin-password"))
    {
        return Err(invalid("metrics.public_plan_private_field"));
    }
    let services: Vec<ContainerService> = ["prometheus", "grafana"]
        .into_iter()
        .map(|service| build_unit(service, assignment, address, configuration, pinned))
        .collect::<laravel::Result<_>>()?;
    let mut files = vec![("/etc/orbit/metrics/.orbit-owner".into(), "metrics\n".into())];
    for service in &services {
        files.push((
            format!("/etc/systemd/system/{}.service", service.name),
            service.unit.clone(),
        ));
    }
    Ok(ContainerPlan { services, files })
}

fn build_unit(
    service: &str,
    assignment: i64,
    address: &str,
    configuration: &BTreeMap<String, String>,
    pinned: bool,
) -> laravel::Result<ContainerService> {
    let image = image_ref(service, pinned);
    let (args, volumes) = build_spec(service, assignment, address, configuration, &image)?;
    let quoted = args
        .iter()
        .map(|value| {
            let pct = value.replace('%', "%%");
            let encoded = serde_json::to_string(&pct).unwrap_or_default();
            encoded.replace('$', "$$")
        })
        .collect::<Vec<_>>()
        .join(" ");
    let name = service_name(service);
    let unit = format!(
        "[Unit]\nDescription=Orbit Metrics {service}\nAfter=docker.service network-online.target\nRequires=docker.service\n\
         [Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/usr/bin/docker {quoted}\n"
    );
    let mut volume_args = vec!["/usr/bin/docker".into(), "volume".into(), "create".into()];
    volume_args.extend(label_args(&labels(service, true)));
    volume_args.push(volume_name(service));
    let mut argv = vec!["timeout".into(), "60".into(), "/usr/bin/docker".into()];
    argv.extend(args);
    Ok(ContainerService {
        name,
        image,
        unit,
        volume_args,
        argv,
        check: json!({"volumes": volumes, "restart": "unless-stopped", "ports": []}),
    })
}

fn build_spec(
    service: &str,
    assignment: i64,
    address: &str,
    configuration: &BTreeMap<String, String>,
    image: &str,
) -> laravel::Result<(Vec<String>, Vec<String>)> {
    let prometheus = service == "prometheus";
    let volume = volume_name(service);
    let target = if prometheus {
        "/prometheus"
    } else {
        "/var/lib/grafana"
    };
    let mut args = vec![
        "container".into(),
        "run".into(),
        "--detach".into(),
        "--pull=never".into(),
        "--name".into(),
        service_name(service),
        "--restart".into(),
        "unless-stopped".into(),
        "--network".into(),
        "host".into(),
        "--log-driver".into(),
        "json-file".into(),
        "--log-opt".into(),
        "max-size=10m".into(),
        "--log-opt".into(),
        "max-file=3".into(),
    ];
    args.extend(label_args(&labels(service, false)));
    args.push("--label".into());
    args.push(format!("com.orbit.metrics.assignment={assignment}"));
    args.push("--mount".into());
    args.push(format!("type=volume,source={volume},target={target}"));

    let binds: Vec<String> = if prometheus {
        vec![
            format!("{}:/etc/prometheus/prometheus.yml:ro", PATHS[0]),
            format!("{HOST_POOL_RULES_PATH}:{POOL_RULES_PATH}:ro"),
        ]
    } else {
        vec![
            format!("{}:/etc/grafana/grafana.ini:ro", PATHS[1]),
            "/etc/orbit/metrics/grafana/provisioning:/etc/grafana/provisioning:ro".into(),
            "/etc/orbit/metrics/grafana/dashboards:/var/lib/grafana/dashboards:ro".into(),
            format!("{}:/run/orbit/grafana-admin-password:ro", PATHS[7]),
        ]
    };
    for bind in &binds {
        args.push("--volume".into());
        args.push(bind.clone());
    }
    if !prometheus {
        for var in [
            "GF_SECURITY_ADMIN_USER=admin".to_owned(),
            "GF_SECURITY_ADMIN_PASSWORD__FILE=/run/orbit/grafana-admin-password".to_owned(),
            format!("GF_SERVER_HTTP_ADDR={address}"),
            "GF_SERVER_HTTP_PORT=3000".to_owned(),
        ] {
            args.push("--env".into());
            args.push(var);
        }
    }
    let health = if prometheus {
        "http://127.0.0.1:9090/-/ready".to_owned()
    } else {
        format!("http://{address}:3000/api/health")
    };
    args.extend([
        "--health-cmd".into(),
        format!("wget --no-verbose --tries=1 --spider {health}"),
        "--health-start-period".into(),
        "30s".into(),
        "--health-interval".into(),
        "5s".into(),
        "--health-retries".into(),
        "12".into(),
    ]);
    let command: Vec<String> = if prometheus {
        vec![
            "--config.file=/etc/prometheus/prometheus.yml".into(),
            "--storage.tsdb.path=/prometheus".into(),
            "--storage.tsdb.retention.time=7d".into(),
            "--web.listen-address=127.0.0.1:9090".into(),
        ]
    } else {
        Vec::new()
    };
    let input_paths: &[&str] = if prometheus {
        &[PATHS[0], HOST_POOL_RULES_PATH]
    } else {
        &PATHS[1..4]
    };
    let inputs: Vec<Value> = input_paths
        .iter()
        .map(|path| json!([path, configuration.get(*path).map(String::as_str)]))
        .collect();
    let hash_payload = serde_json::to_string(&json!([&args, image, &command, &inputs]))
        .map_err(|_| invalid("metrics.plan_encode_failed"))?;
    let hash = hex::encode(Sha256::digest(hash_payload.as_bytes()));

    args.push("--label".into());
    args.push(format!("{HASH_LABEL}={hash}"));
    args.push("--".into());
    args.push(image.to_owned());
    args.extend(command);

    let mut volumes = vec![format!("{volume}:{target}")];
    volumes.extend(binds);
    Ok((args, volumes))
}

fn service_name(service: &str) -> String {
    format!("orbit-metrics-{service}")
}

fn volume_name(service: &str) -> String {
    format!("{}-data", service_name(service))
}

fn image_ref(service: &str, pinned: bool) -> String {
    if pinned {
        let (repo, digest) = if service == "prometheus" {
            PINNED_IMAGES[0]
        } else {
            PINNED_IMAGES[1]
        };
        format!("{repo}@{digest}")
    } else if service == "prometheus" {
        "prom/prometheus:v3.5.0".into()
    } else {
        "grafana/grafana:12.1.1".into()
    }
}

fn labels(service: &str, volume: bool) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert("com.orbit.managed".into(), "metrics".into());
    map.insert(
        format!(
            "com.orbit.metrics.{}",
            if volume { "volume" } else { "service" }
        ),
        service.into(),
    );
    map
}

fn label_args(labels: &BTreeMap<String, String>) -> Vec<String> {
    let mut args = Vec::with_capacity(labels.len() * 2);
    for (key, value) in labels {
        args.push("--label".into());
        args.push(format!("{key}={value}"));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::families::core_ops::metrics_admission::render::{Target, public_files};

    #[test]
    fn matches_php_rendered_files_and_container_plan_hashes() {
        let targets = [Target {
            name: "gateway".into(),
            address: "10.44.0.1".into(),
        }];
        let files = public_files(&targets, &[], None, None).unwrap();
        let map: BTreeMap<String, String> = files.iter().cloned().collect();
        let sha = |s: &str| hex::encode(Sha256::digest(s.as_bytes()));
        assert_eq!(
            sha(&map["/etc/orbit/metrics/prometheus.yml"]),
            "242f2190782eadbff2734e130d7e65852470291f77d231256fea9f8472d396ff"
        );
        assert_eq!(
            sha(&map["/etc/orbit/metrics/orbit-zfs.rules.yml"]),
            "3e57c76d1e07d03d398e49d7b5ecd45d1609e5bcfb2314dc957c40309a1a8eaa"
        );
        assert_eq!(
            sha(&map["/etc/orbit/metrics/grafana/grafana.ini"]),
            "58380807b15bb186e4565d28ea9361c2764592df950de4fd896048aa1172d885"
        );
        assert_eq!(
            sha(&map["/etc/orbit/metrics/grafana/provisioning/datasources/prometheus.yml"]),
            "1e06e8bb588ef2cc079d0a2453d94fc915f9e02943b610c6e7302b27265e5709"
        );
        assert_eq!(
            sha(&map["/etc/orbit/metrics/grafana/provisioning/dashboards/provider.yml"]),
            "202539dc37ebbac6522baed48733da7e7044780cff6975c9605c33ef8fa27897"
        );
        // Check dashboards parse as valid JSON matching PHP structure
        for key in [
            "/etc/orbit/metrics/grafana/dashboards/orbit-node-resources.json",
            "/etc/orbit/metrics/grafana/dashboards/orbit-caddy.json",
            "/etc/orbit/metrics/grafana/dashboards/orbit-fpm.json",
        ] {
            let parsed: Value = serde_json::from_str(&map[key]).unwrap();
            assert!(parsed.is_object());
        }
        // Container plan spec hash & unit bytes MUST match PHP byte-for-byte
        let plan = plan_for(7, "10.44.0.1", &map, true).unwrap();
        assert_eq!(
            sha(&plan.services[0].unit),
            "15df26617ac6ffd81dae7892a0746540d371844e338ad91b603885b0665e8b6c"
        );
        assert_eq!(
            sha(&plan.services[1].unit),
            "cbec542afa49059c73375e45dcc45a4d1a7964eabededd8d7a31902119fb5017"
        );
        // Task insights YAML parity
        let with_ti = public_files(
            &targets,
            &[],
            Some("10.44.0.1"),
            Some("-----BEGIN CERTIFICATE-----\nLINE1\n-----END CERTIFICATE-----\n"),
        )
        .unwrap();
        let prom_ti = &with_ti[0].1;
        assert!(prom_ti.ends_with(
            "  -\n    job_name: orbit-task-insights\n    scrape_interval: 60s\n    scrape_timeout: 10s\n    sample_limit: 20000\n    scheme: https\n    metrics_path: /api/v1/metrics/task-insights\n    tls_config:\n      ca: |\n        -----BEGIN CERTIFICATE-----\n        LINE1\n        -----END CERTIFICATE-----\n      server_name: gateway.orbit\n    static_configs:\n      -\n        targets:\n          - '10.44.0.1:443'\n"
        ));
    }
}
