//! Metrics configuration, dashboards, and exporter service renderers.
//! Mirrors `PrometheusConfigRenderer`, `GrafanaConfigRenderer`, `NodeResourcesDashboardRenderer`,
//! `ServiceMetricsDashboardRenderer`, `ServiceMetricsConfigRenderer`, and `MetricsFleetCapture`.
use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::container_plan::HOST_POOL_RULES_PATH;
use crate::route_engine::invalid;

pub(crate) const EXPORTER_PACKAGE: &str = "prometheus-node-exporter";
pub(crate) const EXPORTER_SERVICE: &str = "prometheus-node-exporter";
pub(crate) const EXPORTER_DROP_IN_DIR: &str =
    "/etc/systemd/system/prometheus-node-exporter.service.d";
pub(crate) const EXPORTER_TEXTFILE_DIR: &str = "/var/lib/prometheus/node-exporter";
pub(crate) const EXPORTER_PORT: &str = "9100";
pub(crate) const CADVISOR_PORT: &str = "9102";
pub(crate) const CADVISOR_SERVICE: &str = "orbit-cadvisor";
pub(crate) const CADVISOR_BINARY: &str = "/usr/local/bin/orbit-cadvisor";
pub(crate) const CADVISOR_SHA256: &str =
    "6f258bed28113218c88729634c47ead8d928b81b1504b75fd911b98d29003a87";
pub(crate) const FPM_UNIT: &str = "orbit-fpm-exporter.service";
pub(crate) const FPM_BINARY: &str = "/usr/local/bin/orbit-fpm-exporter";
pub(crate) const FPM_SHA256: &str =
    "570d2b3d3284179c47acff8efd8f73ea650e42a2c6bd08c0a8e95cb4b0e3ca98";
pub(crate) const CADDY_SERVICE_PORT: &str = "9103";
pub(crate) const FPM_SERVICE_PORT: &str = "9114";
pub(crate) const ZFS_TIMER: &str = "orbit-zfs-pools.timer";
pub(crate) const ZFS_SERVICE: &str = "orbit-zfs-pools.service";
pub(crate) const ZFS_SCRIPT: &str = "/etc/orbit/service-metrics/zfs-pools.sh";
pub(crate) const ZFS_SAMPLES: &str = "/var/lib/prometheus/node-exporter/orbit_zfs_pools.prom";
pub(crate) const SERVICE_METRICS_MARKER: &str = "# Managed by Orbit: service-metrics";

const ZFS_RULES_YML: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gateway/resources/metrics/zfs-pools.rules.yml"
));
const ZFS_POOLS_SH: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../gateway/resources/metrics/zfs-pools.sh"
));

pub(crate) struct Target {
    pub(crate) name: String,
    pub(crate) address: String,
}

pub(crate) struct ProdPhpInstance {
    pub(crate) id: i64,
    pub(crate) user: String,
    pub(crate) home: String,
    pub(crate) version: String,
    pub(crate) service: String,
    pub(crate) pool: String,
    pub(crate) socket: String,
    pub(crate) document_root: String,
    pub(crate) served_applications: Vec<ServedApp>,
}

pub(crate) struct ServedApp {
    pub(crate) directory: String,
    pub(crate) suffix: String,
}

impl ProdPhpInstance {
    pub(crate) fn generated_directory(&self) -> String {
        format!("/etc/orbit/php-fpm/{}/generated", self.user)
    }

    pub(crate) fn local_tuning_path(&self) -> String {
        format!("/etc/orbit/php-fpm/{}/local.conf", self.user)
    }

    pub(crate) fn application_directory(&self, initial_release: bool) -> String {
        let root = self
            .document_root
            .strip_prefix(&format!("{}/", self.home))
            .unwrap_or("");
        let (base, root) = if initial_release && let Some(stripped) = root.strip_prefix("current/")
        {
            (format!("{}/releases/initial", self.home), stripped)
        } else {
            (self.home.clone(), root)
        };
        resolve_app_dir(&base, root)
    }

    pub(crate) fn served_application_directory(
        &self,
        relative: &str,
        initial_release: bool,
    ) -> String {
        let base = format!(
            "{}/{}",
            self.home,
            if initial_release {
                "releases/initial"
            } else {
                "current"
            }
        );
        if relative.is_empty() {
            base
        } else {
            format!("{base}/{relative}")
        }
    }

    pub(crate) fn marker(&self) -> String {
        format!(
            "user={}\nhome={}\nversion={}\nservice={}\npool={}\nsocket={}\ndocument_root={}\n",
            self.user,
            self.home,
            self.version,
            self.service,
            self.pool,
            self.socket,
            self.document_root,
        )
    }
}

fn resolve_app_dir(base: &str, root: &str) -> String {
    let trimmed = if root == "public" {
        ""
    } else if let Some(prefix) = root.strip_suffix("/public") {
        prefix
    } else {
        root
    };
    let base = base.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        base.to_owned()
    } else {
        format!("{base}/{trimmed}")
    }
}

pub(crate) fn relative_directory(root: Option<&str>) -> String {
    let Some(root) = root else {
        return String::new();
    };
    let trimmed = root.trim().trim_matches('/');
    if trimmed.is_empty() || trimmed == "." || trimmed == "public" {
        return String::new();
    }
    if let Some(prefix) = trimmed.strip_suffix("/public") {
        prefix.trim_matches('/').to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn app_suffix(directory: &str) -> String {
    hex::encode(Sha256::digest(directory.as_bytes()))[..8].to_owned()
}

pub(crate) struct ServiceMetricsNode {
    pub(crate) node_id: i64,
    pub(crate) node_name: String,
    pub(crate) wireguard_ip: String,
    pub(crate) caddy: bool,
    pub(crate) fpm: bool,
    pub(crate) instances: Vec<ProdPhpInstance>,
    pub(crate) hosts: Vec<String>,
}

/// Ordered list matching PHP's `MetricsConfigurationRenderer::publicFiles` insertion order.
pub(crate) fn public_files(
    targets: &[Target],
    services: &[ServiceMetricsNode],
    gateway_address: Option<&str>,
    root_pem: Option<&str>,
) -> laravel::Result<Vec<(String, String)>> {
    let prometheus = render_prometheus(targets, services, gateway_address, root_pem)?;
    let node_names: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
    Ok(vec![
        ("/etc/orbit/metrics/prometheus.yml".into(), prometheus),
        (HOST_POOL_RULES_PATH.into(), ZFS_RULES_YML.into()),
        (
            "/etc/orbit/metrics/grafana/grafana.ini".into(),
            "[server]\ndomain = metrics.orbit\nroot_url = https://metrics.orbit\n".into(),
        ),
        (
            "/etc/orbit/metrics/grafana/provisioning/datasources/prometheus.yml".into(),
            "apiVersion: 1\nprune: true\ndatasources:\n  - name: orbit-prometheus\n    type: prometheus\n    uid: orbit-prometheus\n    orgId: 1\n    version: 1\n    url: http://127.0.0.1:9090\n    access: proxy\n    isDefault: true\n"
                .into(),
        ),
        (
            "/etc/orbit/metrics/grafana/provisioning/dashboards/provider.yml".into(),
            "apiVersion: 1\nproviders:\n  - name: Orbit\n    type: file\n    folder: Orbit\n    folderUid: orbit\n    disableDeletion: true\n    allowUiUpdates: false\n    updateIntervalSeconds: 10\n    options:\n      path: /var/lib/grafana/dashboards\n"
                .into(),
        ),
        (
            "/etc/orbit/metrics/grafana/dashboards/orbit-node-resources.json".into(),
            render_node_resources_dashboard(&node_names)?,
        ),
        (
            "/etc/orbit/metrics/grafana/dashboards/orbit-caddy.json".into(),
            render_service_dashboard("caddy")?,
        ),
        (
            "/etc/orbit/metrics/grafana/dashboards/orbit-fpm.json".into(),
            render_service_dashboard("fpm")?,
        ),
    ])
}

fn guard_target(name: &str, address: &str) -> laravel::Result<()> {
    let ok_addr = !address.is_empty()
        && address
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b));
    let ok_name = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if !ok_addr || !ok_name {
        return Err(invalid("metrics.target_invalid"));
    }
    Ok(())
}

pub(crate) fn render_prometheus(
    targets: &[Target],
    services: &[ServiceMetricsNode],
    gateway_address: Option<&str>,
    root_pem: Option<&str>,
) -> laravel::Result<String> {
    let mut sorted: Vec<&Target> = targets.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for t in &sorted {
        guard_target(&t.name, &t.address)?;
    }
    let mut out = String::from(
        "global:\n  scrape_interval: 10s\n  evaluation_interval: 10s\nrule_files:\n  - /etc/prometheus/rules.yml\nscrape_configs:\n",
    );
    out.push_str(&render_job("orbit-node-exporter", &sorted, EXPORTER_PORT));
    out.push_str(&render_job("orbit-cadvisor", &sorted, CADVISOR_PORT));
    out.push_str(&render_service_jobs(services)?);
    if let (Some(address), Some(root)) = (gateway_address, root_pem) {
        out.push_str(&render_task_insights_job(address, root));
    }
    Ok(out)
}

fn render_job(name: &str, nodes: &[&Target], port: &str) -> String {
    let mut entries = String::new();
    for node in nodes {
        entries.push_str(&format!(
            "      - targets: [\"{}:{}\"]\n        labels:\n          node: \"{}\"\n",
            node.address, port, node.name
        ));
    }
    format!("  - job_name: {name}\n    static_configs:\n{entries}")
}

fn render_service_jobs(services: &[ServiceMetricsNode]) -> laravel::Result<String> {
    let mut out = String::new();
    for target in services {
        guard_target(&target.node_name, &target.wireguard_ip)?;
        for (kind, enabled) in [
            ("caddy", target.caddy),
            ("fpm", target.fpm && !target.instances.is_empty()),
        ] {
            if !enabled {
                continue;
            }
            let port = if kind == "caddy" {
                CADDY_SERVICE_PORT
            } else {
                FPM_SERVICE_PORT
            };
            out.push_str(&format!(
                "  -\n    job_name: orbit-{}-{}\n    scrape_interval: 15s\n    scrape_timeout: 12s\n    sample_limit: 20000\n    static_configs:\n      -\n        targets:\n          - '{}:{}'\n        labels:\n          node: {}\n          node_id: '{}'\n          service: {}\n    metric_relabel_configs:\n",
                kind,
                target.node_id,
                target.wireguard_ip,
                port,
                yaml_scalar(&target.node_name),
                target.node_id,
                kind,
            ));
            if kind == "caddy" {
                let hosts = target
                    .hosts
                    .iter()
                    .map(|h| preg_quote(h))
                    .collect::<Vec<_>>();
                let regex = if hosts.is_empty() {
                    String::new()
                } else {
                    format!("({})?", hosts.join("|"))
                };
                out.push_str(
                    "      -\n        source_labels:\n          - __name__\n        regex: 'caddy_http_.*|caddy_reverse_proxy_upstreams_healthy'\n        action: keep\n",
                );
                out.push_str(&format!(
                    "      -\n        source_labels:\n          - host\n        regex: {}\n        action: keep\n",
                    yaml_single_quoted(&regex)
                ));
            } else {
                out.push_str(
                    "      -\n        source_labels:\n          - __name__\n        regex: 'phpfpm_process_.*'\n        action: drop\n",
                );
                for inst in &target.instances {
                    out.push_str(&format!(
                        "      -\n        source_labels:\n          - pool\n        regex: {}\n        target_label: instance_id\n        replacement: '{}'\n",
                        yaml_single_quoted(&preg_quote(&inst.pool)),
                        inst.id,
                    ));
                }
            }
        }
    }
    Ok(out)
}

fn render_task_insights_job(address: &str, root: &str) -> String {
    // Matches Symfony Yaml::dump($job, 10, 2, Yaml::DUMP_MULTI_LINE_LITERAL_BLOCK) prefixed with 2 spaces.
    let mut ca_block = String::new();
    let trimmed = root.trim_end_matches('\n');
    let chomp = if root.ends_with('\n') { "|" } else { "|-" };
    ca_block.push_str(chomp);
    ca_block.push('\n');
    for line in trimmed.split('\n') {
        ca_block.push_str("        ");
        ca_block.push_str(line);
        ca_block.push('\n');
    }
    format!(
        "  -\n    job_name: orbit-task-insights\n    scrape_interval: 60s\n    scrape_timeout: 10s\n    sample_limit: 20000\n    scheme: https\n    metrics_path: /api/v1/metrics/task-insights\n    tls_config:\n      ca: {ca_block}      server_name: gateway.orbit\n    static_configs:\n      -\n        targets:\n          - '{address}:443'\n"
    )
}

fn preg_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if r".\+*?[^]$(){}=!<>|:-#/".contains(ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn yaml_single_quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn yaml_scalar(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        s.to_owned()
    } else {
        yaml_single_quoted(s)
    }
}

fn render_node_resources_dashboard(node_names: &[&str]) -> laravel::Result<String> {
    let mut names: Vec<&str> = node_names.to_vec();
    names.sort_unstable();
    names.dedup();
    let selected = names.first().copied().unwrap_or("");
    let prom = || json!({"type": "prometheus", "uid": "orbit-prometheus"});
    let target = |ref_id: &str, expr: &str, legend: &str| {
        json!({
            "datasource": prom(),
            "editorMode": "code",
            "expr": expr,
            "instant": false,
            "legendFormat": legend,
            "range": true,
            "refId": ref_id,
        })
    };
    let stat_options = || {
        json!({
            "colorMode": "value",
            "graphMode": "area",
            "justifyMode": "auto",
            "orientation": "auto",
            "reduceOptions": {"calcs": ["lastNotNull"], "fields": "", "values": false},
            "textMode": "auto",
        })
    };
    let percent_stat = |id: i64, title: &str, col: i64, warn: i64, crit: i64, expr: &str| {
        json!({
            "datasource": prom(),
            "fieldConfig": {
                "defaults": {
                    "mappings": [],
                    "max": 100,
                    "min": 0,
                    "thresholds": {
                        "mode": "percentage",
                        "steps": [
                            {"color": "green", "value": null},
                            {"color": "orange", "value": warn},
                            {"color": "red", "value": crit},
                        ]
                    },
                    "unit": "percent",
                },
                "overrides": [],
            },
            "gridPos": {"h": 4, "w": 5, "x": col, "y": 0},
            "id": id,
            "options": stat_options(),
            "targets": [target("A", expr, "")],
            "title": title,
            "type": "stat",
        })
    };
    let timeseries = |id: i64, title: &str, grid: Value, unit: &str, targets: Value| {
        json!({
            "datasource": prom(),
            "fieldConfig": {
                "defaults": {
                    "custom": {
                        "drawStyle": "line",
                        "fillOpacity": 10,
                        "lineInterpolation": "linear",
                        "lineWidth": 1,
                        "pointSize": 5,
                        "showPoints": "never",
                        "spanNulls": false,
                    },
                    "mappings": [],
                    "thresholds": {
                        "mode": "absolute",
                        "steps": [{"color": "green", "value": null}],
                    },
                    "unit": unit,
                },
                "overrides": [],
            },
            "gridPos": grid,
            "id": id,
            "options": {
                "legend": {"calcs": ["lastNotNull"], "displayMode": "list", "placement": "bottom"},
                "tooltip": {"mode": "single", "sort": "none"},
            },
            "targets": targets,
            "title": title,
            "type": "timeseries",
        })
    };
    let options: Vec<Value> = names
        .iter()
        .map(|name| json!({"selected": *name == selected, "text": name, "value": name}))
        .collect();
    let doc = json!({
        "annotations": {
            "list": [{
                "builtIn": 1,
                "datasource": {"type": "grafana", "uid": "-- Grafana --"},
                "enable": true,
                "hide": true,
                "iconColor": "rgba(0, 211, 255, 1)",
                "name": "Annotations & Alerts",
                "type": "dashboard",
            }]
        },
        "editable": true,
        "fiscalYearStartMonth": 0,
        "graphTooltip": 0,
        "id": null,
        "links": [],
        "liveNow": false,
        "panels": [
            {
                "datasource": prom(),
                "fieldConfig": {
                    "defaults": {
                        "mappings": [],
                        "thresholds": {
                            "mode": "absolute",
                            "steps": [
                                {"color": "red", "value": null},
                                {"color": "green", "value": 1},
                            ]
                        },
                        "unit": "short",
                    },
                    "overrides": [],
                },
                "gridPos": {"h": 4, "w": 4, "x": 0, "y": 0},
                "id": 1,
                "options": stat_options(),
                "targets": [target("A", "up{job=\"orbit-node-exporter\",node=~\"$node\"}", "")],
                "title": "Exporter Up",
                "type": "stat",
            },
            percent_stat(2, "CPU Used", 4, 70, 90, "100 - (avg by (node) (rate(node_cpu_seconds_total{job=\"orbit-node-exporter\",mode=\"idle\",node=~\"$node\"}[5m])) * 100)"),
            percent_stat(3, "Memory Used", 9, 75, 90, "100 * (1 - (node_memory_MemAvailable_bytes{job=\"orbit-node-exporter\",node=~\"$node\"} / node_memory_MemTotal_bytes{job=\"orbit-node-exporter\",node=~\"$node\"}))"),
            percent_stat(4, "Root Disk Used", 14, 80, 95, "100 * (1 - (node_filesystem_avail_bytes{job=\"orbit-node-exporter\",node=~\"$node\",mountpoint=\"/\",fstype!~\"tmpfs|overlay|squashfs\"} / node_filesystem_size_bytes{job=\"orbit-node-exporter\",node=~\"$node\",mountpoint=\"/\",fstype!~\"tmpfs|overlay|squashfs\"}))"),
            timeseries(5, "CPU By Mode", json!({"h": 8, "w": 12, "x": 0, "y": 4}), "percent", json!([target("A", "100 - (avg by (mode) (rate(node_cpu_seconds_total{job=\"orbit-node-exporter\",node=~\"$node\",mode!=\"idle\"}[5m])) * 100)", "{{mode}}")])),
            timeseries(6, "Load Average", json!({"h": 8, "w": 12, "x": 12, "y": 4}), "short", json!([
                target("A", "node_load1{job=\"orbit-node-exporter\",node=~\"$node\"}", "load1"),
                target("B", "node_load5{job=\"orbit-node-exporter\",node=~\"$node\"}", "load5"),
                target("C", "node_load15{job=\"orbit-node-exporter\",node=~\"$node\"}", "load15"),
            ])),
            timeseries(7, "Memory", json!({"h": 8, "w": 12, "x": 0, "y": 12}), "decbytes", json!([
                target("A", "node_memory_MemTotal_bytes{job=\"orbit-node-exporter\",node=~\"$node\"} - node_memory_MemAvailable_bytes{job=\"orbit-node-exporter\",node=~\"$node\"}", "used"),
                target("B", "node_memory_MemAvailable_bytes{job=\"orbit-node-exporter\",node=~\"$node\"}", "available"),
            ])),
            timeseries(8, "Network Throughput", json!({"h": 8, "w": 12, "x": 12, "y": 12}), "Bps", json!([
                target("A", "sum by (node) (rate(node_network_receive_bytes_total{job=\"orbit-node-exporter\",node=~\"$node\",device!~\"lo|docker.*|br-.*|veth.*\"}[5m]))", "receive"),
                target("B", "sum by (node) (rate(node_network_transmit_bytes_total{job=\"orbit-node-exporter\",node=~\"$node\",device!~\"lo|docker.*|br-.*|veth.*\"}[5m]))", "transmit"),
            ])),
        ],
        "refresh": "30s",
        "schemaVersion": 39,
        "style": "dark",
        "tags": ["orbit", "node-exporter"],
        "templating": {
            "list": [{
                "current": {"selected": true, "text": selected, "value": selected},
                "datasource": prom(),
                "definition": "label_values(up{job=\"orbit-node-exporter\"}, node)",
                "hide": 0,
                "includeAll": false,
                "label": "Node",
                "multi": false,
                "name": "node",
                "options": options,
                "query": "label_values(up{job=\"orbit-node-exporter\"}, node)",
                "refresh": 1,
                "regex": "",
                "sort": 1,
                "type": "query",
            }]
        },
        "time": {"from": "now-1h", "to": "now"},
        "timepicker": [],
        "timezone": "browser",
        "title": "Orbit Node Resources",
        "uid": "orbit-node-resources",
        "version": 1,
        "weekStart": "",
    });
    let mut rendered =
        pretty_json_php(&doc).map_err(|_| invalid("metrics.dashboard_encode_failed"))?;
    rendered.push('\n');
    Ok(rendered)
}

fn render_service_dashboard(kind: &str) -> laravel::Result<String> {
    let selector = format!("{{service=\"{kind}\",node=~\"$node\"}}");
    let caddy_sel = "service=\"caddy\",node=~\"$node\"";
    let rate = |metric: &str, extra: &str| {
        format!("rate({metric}{{{caddy_sel},handler=\"subroute\"{extra}}}[5m])")
    };
    let panels: Vec<(&str, String, &str)> = if kind == "caddy" {
        vec![
            ("Scrape health", format!("up{selector}"), "short"),
            (
                "Observed requests / second",
                format!(
                    "sum by (node, host) ({})",
                    rate("caddy_http_request_duration_seconds_count", "")
                ),
                "reqps",
            ),
            (
                "5xx responses / second",
                format!(
                    "sum by (node, host) ({})",
                    rate(
                        "caddy_http_request_duration_seconds_count",
                        ",code=~\"5..\""
                    )
                ),
                "reqps",
            ),
            (
                "Request duration p95",
                format!(
                    "histogram_quantile(0.95, sum by (le, node, host) ({}))",
                    rate("caddy_http_request_duration_seconds_bucket", "")
                ),
                "s",
            ),
            (
                "Time to first byte p95",
                format!(
                    "histogram_quantile(0.95, sum by (le, node, host) ({}))",
                    rate("caddy_http_response_duration_seconds_bucket", "")
                ),
                "s",
            ),
            (
                "Observed requests in flight",
                format!(
                    "sum by (node, host) (caddy_http_requests_in_flight{{{caddy_sel},handler=\"subroute\"}})"
                ),
                "short",
            ),
        ]
    } else {
        vec![
            ("Scrape health", format!("up{selector}"), "short"),
            ("Pool health", format!("phpfpm_up{selector}"), "short"),
            (
                "Active workers",
                format!("phpfpm_active_processes{selector}"),
                "short",
            ),
            (
                "Worker capacity",
                format!("phpfpm_pm_max_children_config{selector}"),
                "short",
            ),
            (
                "Waiting requests",
                format!("phpfpm_listen_queue{selector}"),
                "short",
            ),
            (
                "Worker limit reached / second",
                format!("rate(phpfpm_max_children_reached{selector}[5m])"),
                "ops",
            ),
            (
                "Slow requests / second (requires slowlog)",
                format!(
                    "rate(phpfpm_slow_requests{selector}[5m]) and on (node, pool) (phpfpm_request_slowlog_timeout_config{selector} > 0)"
                ),
                "reqps",
            ),
            (
                "OPcache used memory",
                format!(
                    "phpfpm_opcache_used_memory_bytes{selector} and on (node, pool) (phpfpm_opcache_enabled{selector} == 1)"
                ),
                "bytes",
            ),
            (
                "OPcache hit rate",
                format!(
                    "phpfpm_opcache_hit_rate{selector} and on (node, pool) (phpfpm_opcache_enabled{selector} == 1)"
                ),
                "percent",
            ),
            (
                "OPcache manual resets",
                format!(
                    "increase(phpfpm_opcache_manual_restarts_total{selector}[5m]) and on (node, pool) (phpfpm_opcache_enabled{selector} == 1)"
                ),
                "short",
            ),
        ]
    };
    let rendered_panels: Vec<Value> = panels
        .into_iter()
        .enumerate()
        .map(|(index, (title, expr, unit))| {
            let legend = if index == 0 {
                "{{node}}"
            } else if kind == "fpm" {
                "{{node}} / instance {{instance_id}} / {{pool}}"
            } else {
                "{{node}} {{host}}"
            };
            let desc = if kind == "fpm" && index == 1 {
                "Cbox can omit unavailable pools. Compare these series with the expected Instances; endpoint health alone does not prove every pool is healthy."
            } else {
                ""
            };
            json!({
                "id": index + 1,
                "title": title,
                "type": "timeseries",
                "description": desc,
                "datasource": {"type": "prometheus", "uid": "orbit-prometheus"},
                "gridPos": {"x": (index % 2) * 12, "y": (index / 2) * 8, "w": 12, "h": 8},
                "targets": [{"refId": "A", "expr": expr, "legendFormat": legend}],
                "fieldConfig": {"defaults": {"unit": unit, "custom": {"spanNulls": false}}, "overrides": []},
                "options": {"legend": {"displayMode": "list", "placement": "bottom"}},
            })
        })
        .collect();
    let doc = json!({
        "uid": format!("orbit-{kind}"),
        "title": if kind == "caddy" { "Orbit Caddy Traffic" } else { "Orbit PHP Capacity" },
        "description": if kind == "caddy" {
            "Outer site-handler observations. Private traffic to the same site may be included. Next-hop health is not application health."
        } else {
            "Dedicated production masters. Missing data is not zero. OPcache panels require a successful enabled-cache observation."
        },
        "schemaVersion": 39,
        "version": 1,
        "refresh": "30s",
        "tags": ["orbit", kind],
        "time": {"from": "now-1h", "to": "now"},
        "timezone": "browser",
        "templating": {"list": [{
            "name": "node",
            "type": "query",
            "label": "Node",
            "multi": true,
            "includeAll": true,
            "allValue": ".*",
            "refresh": 1,
            "datasource": {"type": "prometheus", "uid": "orbit-prometheus"},
            "query": format!("label_values(up{{service=\"{kind}\"}}, node)"),
            "current": {"text": "All", "value": "$__all"},
        }]},
        "panels": rendered_panels,
    });
    let mut rendered =
        pretty_json_php(&doc).map_err(|_| invalid("metrics.dashboard_encode_failed"))?;
    rendered.push('\n');
    Ok(rendered)
}

/// Pretty JSON with 4-space indentation matching PHP's `json_encode(..., JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES)`.
fn pretty_json_php(value: &Value) -> serde_json::Result<String> {
    let mut buf = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
    serde::Serialize::serialize(value, &mut ser)?;
    Ok(String::from_utf8(buf).unwrap_or_default())
}

pub(crate) fn render_fpm_config(target: &ServiceMetricsNode) -> String {
    let mut pools = String::new();
    if target.instances.is_empty() {
        pools.push_str(" []\n");
    } else {
        pools.push('\n');
        for inst in &target.instances {
            pools.push_str(&format!(
                "    -\n      socket: 'unix://{}'\n      status_socket: 'unix://{}.status'\n      status_path: /orbit-fpm-status\n      config_path: {}/php-fpm.conf\n      binary: /usr/sbin/php-fpm{}\n      cli_binary: /usr/bin/php{}\n      poll_interval: 15s\n      timeout: 3s\n",
                inst.socket,
                inst.socket,
                inst.generated_directory(),
                inst.version,
                inst.version,
            ));
        }
    }
    format!(
        "{SERVICE_METRICS_MARKER}\nmonitor:\n  listen_addr: '{}:{}'\n  enable_json: false\n  scrape_timeout: 10s\nphp:\n  enabled: false\nphpfpm:\n  enabled: true\n  autodiscover: false\n  poll_interval: 15s\n  pools:{pools}laravel: []\nlogging:\n  level: warn\n  format: json\n",
        target.wireguard_ip, FPM_SERVICE_PORT
    )
}

pub(crate) fn render_fpm_unit() -> String {
    format!(
        "{SERVICE_METRICS_MARKER}\n[Unit]\nDescription=Orbit production PHP-FPM metrics\nAfter=network-online.target wg-quick@orbit.service\nWants=network-online.target\n\n\
         [Service]\nExecStart={FPM_BINARY} serve --config /etc/orbit/service-metrics/fpm.yml\nEnvironment=TMPDIR=/run/orbit-fpm-exporter\n\
         RuntimeDirectory=orbit-fpm-exporter\nRuntimeDirectoryMode=0755\nRestart=always\nRestartSec=5\nNoNewPrivileges=true\n\
         ProtectHome=read-only\nProtectSystem=strict\nReadWritePaths=/run/orbit-fpm-exporter /var/log/php-fpm.log\nUMask=0022\n\n\
         [Install]\nWantedBy=multi-user.target\n"
    )
}

pub(crate) fn render_php_pool_runtime(
    identity: &ProdPhpInstance,
    metrics: bool,
    initial_release: bool,
) -> Value {
    let app_dir = identity.application_directory(initial_release);
    let generated = identity.generated_directory();
    let local_tuning = identity.local_tuning_path();
    let main = format!(
        "[global]\nprocess_control_timeout = 30s\npid = /run/php/{}.pid\nerror_log = /var/log/php-fpm.log\ninclude = {generated}/pool.conf\ninclude = {local_tuning}\n",
        identity.user
    );
    let mut pool = format!(
        "[{}]\nuser = {}\ngroup = {}\nlisten = {}\nlisten.owner = {}\nlisten.group = caddy\nlisten.mode = 0660\nchdir = {app_dir}\nclear_env = yes\nenv[HOME] = {}\nenv[USER] = {}\nenv[PATH] = /usr/local/bin:/opt/orbit/composer/vendor/bin:/usr/bin:/bin\n",
        identity.pool,
        identity.user,
        identity.user,
        identity.socket,
        identity.user,
        identity.home,
        identity.user
    );
    if metrics {
        pool.push_str(&format!(
            "pm.status_path = /orbit-fpm-status\npm.status_listen = {}.status\n",
            identity.socket
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for app in &identity.served_applications {
        if !seen.insert(&app.suffix) {
            continue;
        }
        let app_socket = format!(
            "{}.{}.sock",
            identity
                .socket
                .strip_suffix(".sock")
                .unwrap_or(&identity.socket),
            app.suffix
        );
        pool.push_str(&format!(
            "\n[{}-{}]\nuser = {}\ngroup = {}\nlisten = {app_socket}\nlisten.owner = {}\nlisten.group = caddy\nlisten.mode = 0660\nchdir = {}\nclear_env = yes\nenv[HOME] = {}\nenv[USER] = {}\nenv[PATH] = /usr/local/bin:/opt/orbit/composer/vendor/bin:/usr/bin:/bin\npm = ondemand\npm.max_children = 20\npm.process_idle_timeout = 10s\npm.max_requests = 500\ncatch_workers_output = yes\n",
            identity.pool,
            app.suffix,
            identity.user,
            identity.user,
            identity.user,
            identity.served_application_directory(&app.directory, initial_release),
            identity.home,
            identity.user
        ));
    }
    let local_defaults = format!(
        "[{}]\npm = ondemand\npm.max_children = 20\npm.process_idle_timeout = 10s\npm.max_requests = 500\ncatch_workers_output = yes\n",
        identity.pool
    );
    let master_ini = "; Managed by Orbit for this dedicated production PHP-FPM master.\n\
        opcache.enable = On\nopcache.memory_consumption = 256\nopcache.interned_strings_buffer = 32\n\
        opcache.max_accelerated_files = 65407\nopcache.validate_timestamps = 0\nopcache.jit = disable\nopcache.jit_buffer_size = 0\n";
    let unit = format!(
        "[Unit]\nDescription=Orbit PHP {} FPM for {}\nAfter=network.target\n\n\
         [Service]\nType=notify\nEnvironment=PHP_INI_SCAN_DIR=/etc/php/{}/fpm/conf.d:{generated}\n\
         ExecStart=/usr/sbin/php-fpm{} --nodaemonize --fpm-config {generated}/php-fpm.conf\n\
         ExecReload=/bin/kill -USR2 $MAINPID\nPIDFile=/run/php/{}.pid\nRestart=on-failure\n\n\
         [Install]\nWantedBy=multi-user.target\n",
        identity.version, identity.user, identity.version, identity.version, identity.user
    );
    json!({
        "main": main,
        "pool": pool,
        "local_defaults": local_defaults,
        "master_ini": master_ini,
        "unit": unit,
    })
}

pub(crate) fn for_exporter(
    metrics_address: &str,
    service_node: &ServiceMetricsNode,
    connection: &Value,
    enabled: bool,
    caddy: Option<Value>,
) -> Value {
    let host = &connection["connection"];
    let fpm_active = service_node.fpm && !service_node.instances.is_empty();
    let fpm_config = fpm_active.then(|| render_fpm_config(service_node));
    let fpm_unit = fpm_active.then(render_fpm_unit);
    let address = &service_node.wireguard_ip;
    let exporter_drop_in = format!(
        "# Managed by Orbit: metrics\n[Service]\nExecStart=\nExecStart=/usr/bin/prometheus-node-exporter --web.listen-address={address}:9100 --collector.systemd --collector.systemd.unit-include=orbit-node-worker[.]service --collector.textfile.directory={EXPORTER_TEXTFILE_DIR}\nRestart=always\nRestartSec=2\n"
    );
    let cadvisor_unit = format!(
        "# Managed by Orbit: metrics-cadvisor\n[Unit]\nDescription=Orbit cAdvisor exporter\nAfter=network-online.target\nWants=network-online.target\n\n\
         [Service]\nExecStart=/usr/local/bin/orbit-cadvisor --listen_ip={address} --port=9102 --store_container_labels=false --docker_only=false --disable_metrics=sched,percpu,memory_numa,cpuLoad,diskIO,disk,network,tcp,advtcp,udp,app,process,hugetlb,referenced_memory,cpu_topology,resctrl,cpuset,oom_event,pressure\n\
         Restart=always\nRestartSec=2\n\n[Install]\nWantedBy=multi-user.target\n"
    );
    let mut raw_files: Vec<Value> = vec![
        json!({"path": "/etc/systemd/system/prometheus-node-exporter.service.d/orbit.conf", "ensure": if enabled { "present" } else { "absent" }, "content": exporter_drop_in}),
        json!({"path": "/etc/systemd/system/orbit-cadvisor.service", "ensure": if enabled { "present" } else { "absent" }, "content": cadvisor_unit}),
        json!({"path": "/etc/systemd/system/orbit-fpm-exporter.service", "ensure": if fpm_active { "present" } else { "absent" }, "content": fpm_unit.as_deref().unwrap_or("")}),
        json!({"path": "/etc/orbit/service-metrics/fpm.yml", "ensure": if fpm_active { "present" } else { "absent" }, "content": fpm_config.as_deref().unwrap_or(""), "mode": "0600"}),
    ];
    if !enabled {
        raw_files.push(json!({"path": ZFS_SAMPLES, "ensure": "absent"}));
    }
    let zfs_timer_content = "[Unit]\nDescription=Sample ZFS pool capacity\n[Timer]\nOnActiveSec=1s\nOnUnitInactiveSec=30s\nAccuracySec=1s\n[Install]\nWantedBy=timers.target\n";
    let zfs_service_content = format!(
        "[Unit]\nDescription=Sample ZFS pool capacity\n[Service]\nType=oneshot\nTimeoutStartSec=15s\nExecStartPre=/usr/bin/install -d -m 0755 {EXPORTER_TEXTFILE_DIR}\nExecStart=/bin/sh {ZFS_SCRIPT} {ZFS_SAMPLES}\nExecStopPost=/bin/sh -c 'test \"$SERVICE_RESULT\" = success || rm -f -- {ZFS_SAMPLES}'\n"
    );
    for (path, content) in [
        (ZFS_SCRIPT.to_owned(), ZFS_POOLS_SH.to_owned()),
        (
            format!("/etc/systemd/system/{ZFS_TIMER}"),
            zfs_timer_content.to_owned(),
        ),
        (
            format!("/etc/systemd/system/{ZFS_SERVICE}"),
            zfs_service_content,
        ),
    ] {
        raw_files.push(json!({"path": path, "ensure": if enabled { "present" } else { "absent" }, "content": content}));
    }
    if !enabled {
        raw_files.push(json!({"path": CADVISOR_BINARY, "ensure": "absent"}));
    }
    if !fpm_active {
        raw_files.push(json!({"path": FPM_BINARY, "ensure": "absent"}));
    }
    let files: Vec<Value> = raw_files
        .into_iter()
        .map(|entry| {
            let mut merged = host.as_object().cloned().unwrap_or_default();
            merged.insert("owner".into(), json!("root"));
            merged.insert("group".into(), json!("root"));
            merged.insert("mode".into(), json!("0644"));
            if let Some(obj) = entry.as_object() {
                for (k, v) in obj {
                    merged.insert(k.clone(), v.clone());
                }
            }
            Value::Object(merged)
        })
        .collect();

    let mut raw_units = vec![
        (format!("{EXPORTER_SERVICE}.service"), enabled),
        (format!("{CADVISOR_SERVICE}.service"), enabled),
        (FPM_UNIT.to_owned(), fpm_active),
        (ZFS_TIMER.to_owned(), enabled),
    ];
    if !enabled {
        raw_units.push((ZFS_SERVICE.to_owned(), false));
    }
    let units: Vec<Value> = raw_units
        .into_iter()
        .map(|(service, is_enabled)| {
            let mut merged = host.as_object().cloned().unwrap_or_default();
            merged.insert(
                "ensure".into(),
                json!(if is_enabled { "running" } else { "stopped" }),
            );
            merged.insert("service".into(), json!(service));
            merged.insert("enabled".into(), json!(is_enabled));
            Value::Object(merged)
        })
        .collect();

    let mut raw_downloads = Vec::new();
    if enabled {
        raw_downloads.push(json!({
            "url": "https://github.com/google/cadvisor/releases/download/v0.60.5/cadvisor-v0.60.5-linux-amd64",
            "path": CADVISOR_BINARY,
            "checksum": CADVISOR_SHA256,
        }));
    }
    if fpm_active {
        raw_downloads.push(json!({
            "url": "https://github.com/cboxdk/fpm-exporter/releases/download/v3.1.1/fpm-exporter-linux-amd64",
            "path": FPM_BINARY,
            "checksum": FPM_SHA256,
        }));
    }
    let downloads: Vec<Value> = raw_downloads
        .into_iter()
        .map(|entry| {
            let mut merged = host.as_object().cloned().unwrap_or_default();
            merged.insert("owner".into(), json!("root"));
            merged.insert("group".into(), json!("root"));
            merged.insert("mode".into(), json!("0755"));
            if let Some(obj) = entry.as_object() {
                for (k, v) in obj {
                    merged.insert(k.clone(), v.clone());
                }
            }
            Value::Object(merged)
        })
        .collect();

    let rule_specs = [
        (9100_i64, enabled),
        (9102_i64, enabled),
        (9114_i64, fpm_active),
        (9103_i64, service_node.caddy),
    ];
    let rules: Vec<Value> = rule_specs
        .iter()
        .map(|&(port, selected)| {
            let mut merged = host.as_object().cloned().unwrap_or_default();
            merged.insert("port".into(), json!(port));
            merged.insert("source".into(), json!(metrics_address));
            merged.insert("action".into(), json!("allow"));
            merged.insert(
                "ensure".into(),
                json!(if selected { "present" } else { "absent" }),
            );
            Value::Object(merged)
        })
        .collect();

    let mut firewall_commands: Vec<Value> = Vec::new();
    for (port, comment) in [
        (EXPORTER_PORT, "orbit:metrics-node-exporter"),
        (CADVISOR_PORT, "orbit:metrics-cadvisor"),
    ] {
        let base = vec![
            "allow",
            "in",
            "on",
            "orbit",
            "proto",
            "tcp",
            "from",
            metrics_address,
            "to",
            address,
            "port",
            port,
            "comment",
            comment,
        ];
        if enabled {
            let mut cmd = vec!["ufw"];
            cmd.extend(base);
            firewall_commands.push(json!(cmd));
        } else {
            let mut cmd = vec!["ufw", "--force", "delete"];
            cmd.extend(base);
            firewall_commands.push(json!(cmd));
        }
    }
    for (kind, port, selected) in [
        ("caddy", CADDY_SERVICE_PORT, service_node.caddy),
        ("fpm", FPM_SERVICE_PORT, fpm_active),
    ] {
        for allow in [false, true] {
            let action = if allow { "allow" } else { "deny" };
            let source = if allow { metrics_address } else { "any" };
            let comment = format!("orbit:metrics-service-{kind}-{action}");
            let base = vec![
                action, "in", "on", "orbit", "proto", "tcp", "from", source, "to", address, "port",
                port, "comment", &comment,
            ];
            if selected {
                let mut cmd = vec!["ufw", "insert", "1"];
                cmd.extend(base);
                firewall_commands.push(json!(cmd));
            } else {
                let mut cmd = vec!["ufw", "--force", "delete"];
                cmd.extend(base);
                firewall_commands.push(json!(cmd));
            }
        }
    }

    let checks: Vec<String> = rule_specs
        .iter()
        .filter(|(_, selected)| *selected)
        .map(|(port, _)| format!("http://{address}:{port}/metrics"))
        .collect();

    let pools: Vec<Value> = service_node
        .instances
        .iter()
        .map(|inst| {
            let mut modes = BTreeMap::new();
            for mode_enabled in [true, false] {
                let cfg = render_php_pool_runtime(inst, mode_enabled, false);
                let initial = render_php_pool_runtime(inst, mode_enabled, true);
                modes.insert(
                    mode_enabled,
                    json!({
                        "mode": "monitor",
                        "user": inst.user,
                        "home": inst.home,
                        "version": inst.version,
                        "marker": inst.marker(),
                        "configuration": {
                            "main": cfg["main"],
                            "pool": cfg["pool"],
                            "local_defaults": cfg["local_defaults"],
                            "master_ini": cfg["master_ini"],
                            "unit": cfg["unit"],
                            "initial_pool": initial["pool"],
                        },
                        "application": inst.application_directory(false),
                        "initial_application": inst.application_directory(true),
                    }),
                );
            }
            let mut obj = connection.as_object().cloned().unwrap_or_default();
            obj.insert("node_id".into(), json!(service_node.node_id));
            obj.insert("php_runtime".into(), modes[&service_node.fpm].clone());
            Value::Object(obj)
        })
        .collect();

    json!({
        "connection": host,
        "rules": rules,
        "firewall_commands": firewall_commands,
        "files": files,
        "downloads": downloads,
        "units": units,
        "checks": checks,
        "pools": pools,
        "caddy": caddy,
    })
}
