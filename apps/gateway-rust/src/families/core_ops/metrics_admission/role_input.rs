//! Shared Metrics role admission queries, fence, holds, exporter projection, and `MetricsRoleInput` capture.
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    path::{Path, PathBuf},
};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::{Value, json};

use super::{
    container_plan,
    render::{self, ProdPhpInstance, ServedApp, ServiceMetricsNode, Target},
};
use crate::{
    activity_http::{Answer, error, gateway_db},
    engine, firewall_swamp,
    route_engine::invalid,
    route_publication::{
        self,
        catalog::{Config, StoredCatalog},
        certificates::{self, PublicRoot, RoleCertificatePlan},
        contributions::Contributions,
        dns,
    },
};

pub(crate) const LOCK_KEY: &str = "metrics:role";

pub(crate) fn reject(status: StatusCode, code: &'static str, message: &'static str) -> Answer {
    error(status, code, message, json!({}))
}

pub(crate) fn unavailable() -> Answer {
    reject(
        StatusCode::SERVICE_UNAVAILABLE,
        "metrics.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
    )
}

#[derive(Clone, laravel::db::FromRow)]
pub(crate) struct NodeRow {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) status: String,
    pub(crate) platform: String,
    pub(crate) architecture: String,
    pub(crate) user: String,
    pub(crate) wireguard_ip: Option<String>,
    pub(crate) ssh_host_fingerprint: Option<String>,
}

impl NodeRow {
    pub(crate) fn managed_eligible(&self) -> bool {
        self.status == "active"
            && self.platform == "linux"
            && self.wireguard_ip.as_deref().is_some_and(|v| !v.is_empty())
            && self
                .ssh_host_fingerprint
                .as_deref()
                .is_some_and(|v| !v.is_empty())
    }
}

#[derive(Clone, laravel::db::FromRow)]
pub(crate) struct MetricsAssignment {
    pub(crate) id: i64,
    pub(crate) node_id: i64,
    pub(crate) status: String,
}

#[derive(laravel::db::FromRow)]
pub(crate) struct RoleRow {
    node_id: i64,
    role: String,
    status: String,
    failed_step: Option<String>,
}

impl RoleRow {
    fn active_or_provisioning(&self) -> bool {
        matches!(self.status.as_str(), "active" | "provisioning")
    }

    fn serves(&self) -> bool {
        self.active_or_provisioning()
            || (self.status == "failed"
                && self
                    .failed_step
                    .as_deref()
                    .is_some_and(|step| step.starts_with("converge:")))
    }
}

pub(crate) async fn fence_available(tx: &mut AnyTransaction<'_>) -> laravel::Result<bool> {
    let busy = tx
        .query(
            "select id from operations where lock_key = ? or
             (status in ('queued','running','waiting') and
              (kind in ('metrics.enable','metrics.disable','metrics.credentials_reset') or
               (kind in ('node.role_add','node.role_converge','node.role_remove','node.role_relocate')
                and json_extract(input,'$.role') = 'metrics'))) limit 1",
        )
        .bind(LOCK_KEY)
        .scalar::<i64>()
        .await?;
    Ok(busy.is_none())
}

pub(crate) async fn load_node(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
) -> laravel::Result<Option<NodeRow>> {
    tx.query(
        "select id, name, status, platform, architecture, user, wireguard_ip, ssh_host_fingerprint
         from nodes where id = ?",
    )
    .bind(node_id)
    .select_one_as()
    .await
}

pub(crate) async fn resolve_gateway(
    tx: &mut AnyTransaction<'_>,
) -> laravel::Result<Result<NodeRow, Answer>> {
    let gateways = tx
        .query(
            "select n.id, n.name, n.status, n.platform, n.architecture, n.user, n.wireguard_ip, n.ssh_host_fingerprint
             from nodes n where n.status = 'active' and exists (
                 select 1 from node_roles r where r.node_id = n.id and r.role = 'gateway' and r.status = 'active'
             ) order by n.id limit 2",
        )
        .select_as::<NodeRow>()
        .await?;
    let [gateway] = gateways.as_slice() else {
        return Ok(Err(reject(
            StatusCode::CONFLICT,
            "metrics.gateway_ambiguous",
            "Metrics publication requires exactly one active Gateway.",
        )));
    };
    Ok(Ok(gateway.clone()))
}

pub(crate) async fn metrics_assignments(
    tx: &mut AnyTransaction<'_>,
) -> laravel::Result<Vec<MetricsAssignment>> {
    tx.query("select id, node_id, status from node_roles where role = 'metrics' order by id")
        .select_as()
        .await
}

pub(crate) async fn dns_publishers(tx: &mut AnyTransaction<'_>) -> laravel::Result<Vec<i64>> {
    #[derive(laravel::db::FromRow)]
    struct Publisher {
        id: i64,
    }
    Ok(tx
        .query(
            "select n.id from nodes n where n.status = 'active' and exists (
                 select 1 from node_roles r where r.node_id = n.id and r.role = 'vpn' and r.status = 'active'
             ) order by n.id",
        )
        .select_as::<Publisher>()
        .await?
        .into_iter()
        .map(|row| row.id)
        .collect())
}

pub(crate) async fn snapshot_dns(
    tx: &mut AnyTransaction<'_>,
    contributions: &[dns::Hostname],
) -> laravel::Result<Value> {
    #[derive(laravel::db::FromRow)]
    struct SiteNode {
        id: i64,
    }
    let nodes = tx
        .query("select id from nodes order by id")
        .select_as::<SiteNode>()
        .await?;
    let mut projected = Vec::new();
    for node in nodes {
        projected.extend(route_publication::catalog_routes::capture(tx, node.id).await?);
    }
    let sites: Vec<_> = projected
        .iter()
        .map(|site| dns::Site {
            domain: &site.domain,
            node: site.node_id,
            proxy: !site.upstreams.is_empty()
                || site.analytics_upstream.is_some()
                || site.local_unix_upstream.is_some()
                || site.local_http_upstream.is_some()
                || site.managed_tls_upstream.is_some(),
            secondary: site.secondary,
        })
        .collect();
    let files = dns::capture(tx, &sites, contributions).await?;
    Ok(json!({
        "records": files.records,
        "catalog": files.catalog,
        "digest": files.digest,
        "retired": files.retired,
    }))
}

pub(crate) fn node_expects_caddy(roles: &[RoleRow], node_id: i64) -> bool {
    roles.iter().any(|r| {
        r.node_id == node_id
            && r.active_or_provisioning()
            && matches!(
                r.role.as_str(),
                "gateway"
                    | "router"
                    | "ingress"
                    | "app-dev"
                    | "app-prod"
                    | "websocket"
                    | "analytics"
                    | "swamp"
            )
    })
}

/// Which Nodes need Caddy extension contributions and whether DNS contributions are required.
pub(crate) async fn role_requirements() -> laravel::Result<(BTreeSet<i64>, bool)> {
    let mut tx = gateway_db()?.begin().await?;
    let mut nodes = BTreeSet::new();
    if let Ok(gateway) = resolve_gateway(&mut tx).await? {
        nodes.insert(gateway.id);
    }
    let roles = tx
        .query("select node_id, role, status, failed_step from node_roles order by id")
        .select_as::<RoleRow>()
        .await?;
    let active_nodes = tx
        .query(
            "select id, name, status, platform, architecture, user, wireguard_ip, ssh_host_fingerprint
             from nodes where status = 'active' order by id",
        )
        .select_as::<NodeRow>()
        .await?;
    for node in &active_nodes {
        if node.managed_eligible() && node_expects_caddy(&roles, node.id) {
            nodes.insert(node.id);
        }
    }
    let needs_dns = !dns_publishers(&mut tx).await?.is_empty();
    Ok((nodes, needs_dns))
}

/// Exporter selection matching `NativeMetricsExporterProjection` + `ExporterSelector`.
pub(crate) async fn exporter_selected(
    tx: &mut AnyTransaction<'_>,
    roles: &[RoleRow],
    metrics_node_id: i64,
    node: &NodeRow,
) -> laravel::Result<Option<bool>> {
    if !node.managed_eligible() {
        return Ok(None);
    }
    if node.id == metrics_node_id {
        return Ok(Some(true));
    }
    let pref = tx
        .query(
            "select value from settings where scope_type = 'node' and scope_id = ?
             and key = 'metrics.exporter.preference' and is_secret = 0",
        )
        .bind(node.id)
        .scalar::<String>()
        .await?;
    match pref.as_deref() {
        Some("enabled") => return Ok(Some(true)),
        Some("disabled") => return Ok(Some(false)),
        _ => {}
    }
    let has_metrics_role = roles.iter().any(|r| {
        r.node_id == node.id
            && r.active_or_provisioning()
            && !matches!(r.role.as_str(), "agent" | "swamp")
    });
    Ok(Some(has_metrics_role))
}

#[derive(laravel::db::FromRow)]
struct ProdInstanceRow {
    id: i64,
    production_user: Option<String>,
    production_home: Option<String>,
    selected_php_version: Option<String>,
    production_php_service: Option<String>,
    production_php_pool: Option<String>,
    production_php_socket: Option<String>,
    checkout_path: Option<String>,
    root: Option<String>,
    project_root: Option<String>,
}

pub(crate) async fn service_metrics_node(
    tx: &mut AnyTransaction<'_>,
    roles: &[RoleRow],
    node: &NodeRow,
    selected: bool,
) -> laravel::Result<ServiceMetricsNode> {
    let wireguard_ip = node
        .wireguard_ip
        .as_deref()
        .filter(|ip| ip.parse::<Ipv4Addr>().is_ok())
        .ok_or_else(|| invalid("metrics.exporter_address_invalid"))?
        .to_owned();
    let serves = |role: &str| {
        roles
            .iter()
            .any(|r| r.node_id == node.id && r.role == role && r.serves())
    };
    let caddy = selected && serves("ingress");
    let fpm = selected && serves("app-prod");

    let rows = tx
        .query(
            "select i.id, i.production_user, i.production_home, i.selected_php_version,
                    i.production_php_service, i.production_php_pool, i.production_php_socket,
                    i.checkout_path, i.root, p.root as project_root
             from instances i join projects p on p.id = i.project_id
             where i.node_id = ? and i.status = 'active'
               and i.production_php_service is not null and i.selected_php_version is not null
             order by i.id",
        )
        .bind(node.id)
        .select_as::<ProdInstanceRow>()
        .await?;
    let mut instances = Vec::with_capacity(rows.len());
    for row in rows {
        let user = row
            .production_user
            .filter(|u| !u.is_empty())
            .ok_or_else(|| invalid("app-prod.php_runtime_identity_invalid"))?;
        let home = row
            .production_home
            .filter(|h| h == &format!("/home/{user}"))
            .ok_or_else(|| invalid("app-prod.php_runtime_identity_invalid"))?;
        let version = row
            .selected_php_version
            .filter(|v| !v.is_empty())
            .ok_or_else(|| invalid("app-prod.php_runtime_identity_invalid"))?;
        let service = format!("orbit-{user}-php{version}-fpm.service");
        let pool = format!("orbit-{user}");
        let socket = format!("/run/php/{user}.sock");
        if row.production_php_service.as_deref() != Some(&service)
            || row.production_php_pool.as_deref() != Some(&pool)
            || row.production_php_socket.as_deref() != Some(&socket)
        {
            return Err(invalid("app-prod.php_runtime_identity_invalid"));
        }
        let checkout = row
            .checkout_path
            .unwrap_or_else(|| format!("{home}/current"));
        let effective_rel = row.root.as_deref().or(row.project_root.as_deref());
        let document_root = match effective_rel
            .map(str::trim)
            .filter(|r| !r.is_empty() && *r != ".")
        {
            Some(rel) => format!(
                "{}/{}",
                checkout.trim_end_matches('/'),
                rel.trim_matches('/')
            ),
            None => checkout,
        };
        if !document_root.starts_with(&format!("{home}/")) {
            return Err(invalid("app-prod.php_runtime_identity_invalid"));
        }
        let default_dir = render::relative_directory(effective_rel);
        #[derive(laravel::db::FromRow)]
        struct WebRootRow {
            web_root: String,
        }
        let web_roots = tx
            .query(
                "select distinct r.web_root from routes r
                 join route_targets rt on rt.route_id = r.id
                 where rt.instance_id = ? and r.status = 'active' and r.web_root is not null
                 order by r.web_root",
            )
            .bind(row.id)
            .select_as::<WebRootRow>()
            .await?;
        let mut served_applications = Vec::new();
        for wr in web_roots {
            let dir = render::relative_directory(Some(&wr.web_root));
            if dir != default_dir {
                let suffix = render::app_suffix(&dir);
                served_applications.push(ServedApp {
                    directory: dir,
                    suffix,
                });
            }
        }
        instances.push(ProdPhpInstance {
            id: row.id,
            user,
            home,
            version,
            service,
            pool,
            socket,
            document_root,
            served_applications,
        });
    }

    let hosts: Vec<String> = if caddy {
        #[derive(laravel::db::FromRow)]
        struct DomainRow {
            domain: String,
        }
        tx.query(
            "select r.domain from routes r
             where r.publication = 'public' and r.status = 'active'
               and exists (
                   select 1 from node_roles nr
                   where nr.cluster_id = r.cluster_id and nr.role = 'ingress' and nr.node_id = ?
               )
             order by r.domain",
        )
        .bind(node.id)
        .select_as::<DomainRow>()
        .await?
        .into_iter()
        .map(|row| row.domain)
        .collect()
    } else {
        Vec::new()
    };

    Ok(ServiceMetricsNode {
        node_id: node.id,
        node_name: node.name.clone(),
        wireguard_ip,
        caddy: caddy && !hosts.is_empty(),
        fpm,
        instances,
        hosts,
    })
}

pub(crate) async fn connection_for_node(
    tx: &mut AnyTransaction<'_>,
    node: &NodeRow,
) -> laravel::Result<Result<Value, Answer>> {
    let ssh = match firewall_swamp::ssh_input(tx, node.id).await? {
        Ok(ssh) => ssh,
        Err(answer) => return Ok(Err(answer)),
    };
    let Some(address) = node.wireguard_ip.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(Err(reject(
            StatusCode::SERVICE_UNAVAILABLE,
            "caddy.connection_unavailable",
            "Publication requires its admitted Node SSH address.",
        )));
    };
    Ok(Ok(json!({
        "control_node_id": ssh["control_node_id"],
        "host_keys": ssh["target"]["host_keys"],
        "connection": {
            "nodeHost": address,
            "nodeUser": ssh["target"]["user"],
            "nodePort": ssh["target"]["port"],
            "nodeIdentityFile": ssh["identity_file"],
            "become": true,
        }
    })))
}

pub(crate) async fn caddy_publication_for_node(
    tx: &mut AnyTransaction<'_>,
    node: &NodeRow,
    config: Config<'_>,
    contributions: &BTreeMap<i64, Contributions>,
    prospective_certs: &RoleCertificatePlan,
) -> laravel::Result<Result<Value, Answer>> {
    let Some(descriptors) = contributions.get(&node.id) else {
        return Ok(Err(unavailable()));
    };
    let catalog =
        StoredCatalog::capture_with_contributions(tx, node.id, config, descriptors.clone()).await?;
    let markers = catalog.certificates.prospective(prospective_certs);
    let caddy = catalog.render(catalog.routes(), &markers)?;
    let connection = match connection_for_node(tx, node).await? {
        Ok(c) => c,
        Err(answer) => return Ok(Err(answer)),
    };
    Ok(Ok(json!({
        "node_id": node.id,
        "user": node.user,
        "caddy": caddy,
        "control_node_id": connection["control_node_id"],
        "host_keys": connection["host_keys"],
        "connection": connection["connection"],
    })))
}

pub(crate) struct CapturedRoleInput {
    pub(crate) intent: Value,
    pub(crate) files: BTreeMap<String, String>,
    pub(crate) publication_nodes: Vec<i64>,
    pub(crate) certificates: RoleCertificatePlan,
}

pub(crate) async fn capture_current_runtime_files(
    tx: &mut AnyTransaction<'_>,
    metrics_node: &NodeRow,
    root: Option<&PublicRoot>,
) -> laravel::Result<Result<Vec<(String, String)>, Answer>> {
    let gateway = match resolve_gateway(tx).await? {
        Ok(g) => g,
        Err(answer) => return Ok(Err(answer)),
    };
    let roles = tx
        .query("select node_id, role, status, failed_step from node_roles order by id")
        .select_as::<RoleRow>()
        .await?;
    let active_nodes = tx
        .query(
            "select id, name, status, platform, architecture, user, wireguard_ip, ssh_host_fingerprint
             from nodes where status = 'active' order by id",
        )
        .select_as::<NodeRow>()
        .await?;
    let mut targets = Vec::new();
    let mut service_nodes = Vec::new();
    for node in active_nodes {
        let Some(selected) = exporter_selected(tx, &roles, metrics_node.id, &node).await? else {
            continue;
        };
        let Some(addr) = node
            .wireguard_ip
            .as_deref()
            .filter(|ip| ip.parse::<Ipv4Addr>().is_ok())
        else {
            return Ok(Err(reject(
                StatusCode::CONFLICT,
                "metrics.exporter_address_invalid",
                "An exporter needs its recorded WireGuard IPv4.",
            )));
        };
        if selected {
            targets.push(Target {
                name: node.name.clone(),
                address: addr.to_owned(),
            });
        }
        service_nodes.push(service_metrics_node(tx, &roles, &node, selected).await?);
    }
    targets.sort_by(|a, b| a.name.cmp(&b.name));
    let gateway_ip = gateway
        .wireguard_ip
        .as_deref()
        .filter(|ip| ip.parse::<Ipv4Addr>().is_ok());
    Ok(Ok(render::public_files(
        &targets,
        &service_nodes,
        gateway_ip,
        root.map(PublicRoot::pem),
    )?))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn capture_role_input(
    tx: &mut AnyTransaction<'_>,
    home: &Path,
    config: Config<'_>,
    assignment: &MetricsAssignment,
    metrics_node: &NodeRow,
    enabled: bool,
    purge: bool,
    before_dns: &BTreeMap<i64, Value>,
    contributions: &BTreeMap<i64, Contributions>,
    dns_contributions: &[dns::Hostname],
    root: Option<&PublicRoot>,
) -> laravel::Result<Result<CapturedRoleInput, Answer>> {
    let gateway = match resolve_gateway(tx).await? {
        Ok(g) => g,
        Err(answer) => return Ok(Err(answer)),
    };
    let metrics_ssh = match firewall_swamp::ssh_input(tx, metrics_node.id).await? {
        Ok(ssh) => ssh,
        Err(answer) => return Ok(Err(answer)),
    };
    let gateway_ssh = match firewall_swamp::ssh_input(tx, gateway.id).await? {
        Ok(ssh) => ssh,
        Err(answer) => return Ok(Err(answer)),
    };
    let certificates =
        certificates::capture_role_plan(tx, home, metrics_node.id, "metrics", None, !enabled)
            .await?;

    let roles = tx
        .query("select node_id, role, status, failed_step from node_roles order by id")
        .select_as::<RoleRow>()
        .await?;
    let active_nodes = tx
        .query(
            "select id, name, status, platform, architecture, user, wireguard_ip, ssh_host_fingerprint
             from nodes where status = 'active' order by id",
        )
        .select_as::<NodeRow>()
        .await?;

    let mut exporter_items: Vec<(NodeRow, bool)> = Vec::new();
    for node in active_nodes {
        if let Some(selected) = exporter_selected(tx, &roles, metrics_node.id, &node).await? {
            exporter_items.push((node, selected));
        }
    }

    let mut targets = Vec::new();
    let mut service_nodes = Vec::new();
    for (node, item_selected) in &exporter_items {
        let Some(addr) = node
            .wireguard_ip
            .as_deref()
            .filter(|ip| ip.parse::<Ipv4Addr>().is_ok())
        else {
            return Ok(Err(reject(
                StatusCode::CONFLICT,
                "metrics.exporter_address_invalid",
                "An exporter needs its recorded WireGuard IPv4.",
            )));
        };
        let selected = enabled && *item_selected;
        if selected {
            targets.push(Target {
                name: node.name.clone(),
                address: addr.to_owned(),
            });
        }
        service_nodes.push(service_metrics_node(tx, &roles, node, selected).await?);
    }
    targets.sort_by(|a, b| a.name.cmp(&b.name));

    let gateway_ip = gateway
        .wireguard_ip
        .as_deref()
        .filter(|ip| ip.parse::<Ipv4Addr>().is_ok());
    let root_pem = root.map(PublicRoot::pem);
    let ordered_files = render::public_files(&targets, &service_nodes, gateway_ip, root_pem)?;
    let file_map: BTreeMap<String, String> = ordered_files.iter().cloned().collect();
    let prometheus_content = file_map
        .get("/etc/orbit/metrics/prometheus.yml")
        .cloned()
        .unwrap_or_default();

    let metrics_ip = metrics_node.wireguard_ip.as_deref().unwrap_or_default();
    let mut fleet = Vec::with_capacity(exporter_items.len());
    for ((target, item_selected), svc_node) in exporter_items.iter().zip(service_nodes.iter()) {
        let selected = enabled && *item_selected;
        let target_ssh = match firewall_swamp::ssh_input(tx, target.id).await? {
            Ok(ssh) => ssh,
            Err(answer) => return Ok(Err(answer)),
        };
        let target_conn = match connection_for_node(tx, target).await? {
            Ok(c) => c,
            Err(answer) => return Ok(Err(answer)),
        };
        let service_caddy = if target.id != gateway.id && node_expects_caddy(&roles, target.id) {
            match caddy_publication_for_node(tx, target, config, contributions, &certificates)
                .await?
            {
                Ok(c) => Some(c),
                Err(answer) => return Ok(Err(answer)),
            }
        } else {
            None
        };
        let service =
            render::for_exporter(metrics_ip, svc_node, &target_conn, selected, service_caddy);
        fleet.push(json!({
            "exporter_node_id": target.id,
            "enabled": selected,
            "metrics_address": metrics_ip,
            "ssh_execution": target_ssh,
            "runtime": {
                "ssh_execution": metrics_ssh,
                "configuration": prometheus_content,
            },
            "service": service,
        }));
    }

    let gateway_caddy =
        match caddy_publication_for_node(tx, &gateway, config, contributions, &certificates).await?
        {
            Ok(c) => c,
            Err(answer) => return Ok(Err(answer)),
        };

    let publishers = dns_publishers(tx).await?;
    let mut dns_entries = Vec::with_capacity(publishers.len());
    if !publishers.is_empty() {
        let after_dns = snapshot_dns(tx, dns_contributions).await?;
        for dns_node_id in publishers {
            let Some(dns_node) = load_node(tx, dns_node_id).await? else {
                return Ok(Err(unavailable()));
            };
            let conn = match connection_for_node(tx, &dns_node).await? {
                Ok(c) => c,
                Err(answer) => return Ok(Err(answer)),
            };
            let before = before_dns
                .get(&dns_node_id)
                .cloned()
                .ok_or_else(|| invalid("metrics.dns_before_missing"))?;
            let mut obj = conn.as_object().cloned().unwrap_or_default();
            obj.insert("node_id".into(), json!(dns_node_id));
            obj.insert("before".into(), before);
            obj.insert("after".into(), after_dns.clone());
            obj.insert("alternatives".into(), json!([]));
            dns_entries.push(Value::Object(obj));
        }
    }

    let mut dirs: Vec<String> = ordered_files
        .iter()
        .filter_map(|(path, _)| {
            Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    dirs.sort_by_key(|d| d.matches('/').count());

    let ssh_host = metrics_ssh["target"]["host"].as_str().unwrap_or(metrics_ip);
    let plan = container_plan::plan_for(assignment.id, ssh_host, &file_map, false)?.to_value();

    let files_json: Vec<Value> = ordered_files
        .iter()
        .map(|(path, content)| json!({"path": path, "content": content}))
        .collect();

    let purge_volumes: Vec<&str> = if purge {
        vec![
            "orbit-metrics-prometheus-data",
            "orbit-metrics-grafana-data",
        ]
    } else {
        Vec::new()
    };

    let intent = json!({
        "enabled": enabled,
        "purge_data": purge,
        "assignment_id": assignment.id,
        "ssh_execution": metrics_ssh,
        "directories": dirs,
        "files": files_json,
        "plan": plan,
        "fleet": fleet,
        "caddy": gateway_caddy,
        "dns": dns_entries,
        "certificates": serde_json::to_value(&certificates)?,
        "gateway_ssh": gateway_ssh,
        "firewall": {
            "port": 3000,
            "source": gateway.wireguard_ip,
            "action": "allow",
            "ensure": if enabled { "present" } else { "absent" },
        },
        "purge_volumes": purge_volumes,
    });

    let mut pub_nodes = BTreeSet::new();
    if let Some(id) = intent["caddy"]["node_id"].as_i64() {
        pub_nodes.insert(id);
    }
    if let Some(items) = intent["fleet"].as_array() {
        for item in items {
            if let Some(id) = item["service"]["caddy"]["node_id"].as_i64() {
                pub_nodes.insert(id);
            }
        }
    }

    Ok(Ok(CapturedRoleInput {
        intent,
        files: file_map,
        publication_nodes: pub_nodes.into_iter().collect(),
        certificates,
    }))
}

pub(crate) fn catalog_config<'a>(checkout: &'a str, web: &'a str, home: &'a Path) -> Config<'a> {
    Config {
        gateway_checkout: checkout,
        gateway_web: web,
        gateway_home: home,
        gateway_release_node: None,
        websocket_port: 8790,
        activation: None,
    }
}

pub(crate) fn gateway_paths() -> (PathBuf, String, String) {
    (
        PathBuf::from(crate::var("ORBIT_HOME", "/var/lib/orbit")),
        crate::var("ORBIT_GATEWAY_CHECKOUT", "/srv/orbit/apps/gateway"),
        crate::var("ORBIT_GATEWAY_WEB", "/srv/orbit/apps/web"),
    )
}

/// Acquire `route_publication_holds` for a `RunKinds` operation, matching `RoutePublicationHolds::holdRun`.
pub(crate) async fn hold_run(
    tx: &mut AnyTransaction<'_>,
    operation_id: i64,
    nodes: &[i64],
    at: &str,
) -> laravel::Result<bool> {
    if nodes.is_empty() {
        return Ok(true);
    }
    // Clear expired leases first, matching RoutePublicationHolds::acquire.
    for &node in nodes {
        tx.query(
            "delete from route_publication_holds where node_id = ? and lease_until is not null and lease_until < ?",
        )
        .bind(node)
        .bind(at)
        .statement()
        .await?;
    }
    if waiting_overlaps(tx, nodes).await? {
        return Ok(false);
    }
    for &node in nodes {
        if route_publication::held(tx, node).await? {
            return Ok(false);
        }
    }
    for &node in nodes {
        route_publication::acquire(tx, operation_id, node, at).await?;
    }
    Ok(true)
}

async fn waiting_overlaps(tx: &mut AnyTransaction<'_>, nodes: &[i64]) -> laravel::Result<bool> {
    #[derive(laravel::db::FromRow)]
    struct Waiter {
        input: String,
        state: Option<String>,
    }
    let waiters = tx
        .query(
            "select input, state from operations
             where kind in (
                 'instance.create','instance.complete','instance.destroy','instance.unregister',
                 'instance.clone','instance.transfer','instance.migrate','instance.restore',
                 'route.create','route.update','route.destroy','route.target_set'
             )
             and status = 'waiting'
             and json_extract(state, '$.swamp_run_id') is null
             order by id",
        )
        .select_as::<Waiter>()
        .await?;
    for waiter in waiters {
        let Some(state) = waiter
            .state
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            continue;
        };
        let Some(hold_nodes) = state["hold_nodes"].as_array() else {
            continue;
        };
        if !hold_nodes
            .iter()
            .filter_map(Value::as_i64)
            .any(|n| nodes.contains(&n))
        {
            continue;
        }
        if let Some(after_id) = serde_json::from_str::<Value>(&waiter.input)
            .ok()
            .and_then(|v| v["after_operation_id"].as_i64())
        {
            let open = tx
                .query(
                    "select id from operations where id = ? and status not in ('succeeded','failed','cancelled','interrupted')",
                )
                .bind(after_id)
                .scalar::<i64>()
                .await?;
            if open.is_some() {
                continue;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

pub(crate) async fn history_budget_seconds(
    tx: &mut AnyTransaction<'_>,
    kind: &str,
) -> laravel::Result<i64> {
    let longest = tx
        .query(
            "select unixepoch(finished_at) - unixepoch(started_at) from operations
             where kind = ? and status = 'succeeded' and json_extract(state,'$.swamp_run_id') is not null
               and finished_at between datetime('now','-14 days') and datetime('now')
               and unixepoch(finished_at) >= unixepoch(started_at)
             order by unixepoch(finished_at) - unixepoch(started_at) desc limit 1",
        )
        .bind(kind)
        .scalar::<i64>()
        .await?;
    Ok(longest.map_or(1800, |seconds| 900.max(((seconds + 39) / 40) * 60)))
}

/// Bind a receipt plan's `operation_engine_steps` in exact insertion order (sequential `after`).
pub(crate) async fn insert_receipt_steps(
    tx: &mut AnyTransaction<'_>,
    operation_id: i64,
    default_node: i64,
    steps: &[(String, Value)],
) -> laravel::Result<serde_json::Map<String, Value>> {
    let mut after: Vec<String> = Vec::new();
    let mut specs = serde_json::Map::new();
    for (name, spec) in steps {
        let node = spec["node"].as_i64().unwrap_or(default_node);
        let action = spec["action"]
            .as_str()
            .ok_or_else(|| engine::fail("metrics.receipt_step_invalid"))?;
        let target = spec["target"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| node.to_string());
        let step_after = spec.get("after").cloned().unwrap_or_else(|| json!(after));
        let budget_ms = spec["budget_ms"].as_i64().unwrap_or(180_000);
        let resend_ms = spec["resend_ms"].as_i64().unwrap_or(10_000);
        let optional = i64::from(spec["optional"].as_bool().unwrap_or(false));
        let success = if spec.get("expect").is_some() || spec.get("receipt_expect").is_some() {
            "output"
        } else {
            "applied"
        };
        tx.query(
            r#"insert into operation_engine_steps
               (operation_id, name, node_id, action, target, "after", status, sends, budget_ms, resend_ms, optional, on_failure, success)
               values (?, ?, ?, ?, ?, ?, 'pending', 0, ?, ?, ?, 0, ?)"#,
        )
        .bind(operation_id)
        .bind(name)
        .bind(node)
        .bind(action)
        .bind(&target)
        .bind(step_after.to_string())
        .bind(budget_ms)
        .bind(resend_ms)
        .bind(optional)
        .bind(success)
        .statement()
        .await?;
        let mut recorded = spec.clone();
        recorded["node"] = json!(node);
        specs.insert(name.clone(), recorded);
        after = vec![name.clone()];
    }
    Ok(specs)
}
