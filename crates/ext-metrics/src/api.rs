use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    time::Duration,
};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{
        Path, Query,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures::future::try_join_all;
use laravel::container::Inject;
use orbit_extension::{
    Caller, FORWARDED_PEER_HEADER, Host, HostResult, MetricsRead, NodeMetrics, Refusal, WebMetrics,
    task_insights::TaskInsights,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    SCRAPE_PATH, SLUG, TASK_INSIGHTS_PATH,
    exporters::{self, Exporter, Runtime},
    grafana::{self, Grafana},
    stack, store,
    store::{ExporterMode, Exporters},
    task_insights,
    workload::Workload,
};

const LOCK: &str = "stack";

#[derive(Deserialize)]
pub(super) struct MetricsQuery {
    #[serde(default)]
    fresh: bool,
}

#[derive(Serialize)]
pub(super) struct NodeMetricsResponse {
    data: NodeMetricsData,
}

#[derive(Serialize)]
struct NodeMetricsData {
    node_name: String,
    #[serde(flatten)]
    sample: NodeMetrics,
}

pub(super) async fn node_metrics(
    host: Inject<dyn Host>,
    Path(node): Path<String>,
    query: Result<Query<MetricsQuery>, QueryRejection>,
) -> HostResult<(
    [(header::HeaderName, &'static str); 1],
    Json<NodeMetricsResponse>,
)> {
    let Query(query) = query
        .map_err(|_| Refusal::new(422, "validation.failed", "Fresh must be true or false."))?;
    let read = if query.fresh {
        MetricsRead::Live
    } else {
        MetricsRead::Recorded
    };
    let sample = host.node_metrics(&node, read).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(NodeMetricsResponse {
            data: NodeMetricsData {
                node_name: node,
                sample,
            },
        }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Enable {
    node: String,
}

pub(super) async fn enable(
    host: Inject<dyn Host>,
    input: Result<Json<Enable>, JsonRejection>,
) -> HostResult<Response> {
    let Json(input) = input
        .ok()
        .filter(|input| !input.node.is_empty())
        .ok_or_else(|| Refusal::new(422, "validation.failed", "Provide a node name."))?;
    let lock = host.try_lock(SLUG, LOCK)?;
    let db = host.database()?;
    let placement = match store::stack(&db).await? {
        Some(placement) if placement.node == input.node => placement,
        Some(_) => {
            return Err(Refusal::conflict(
                "metrics.node_changed",
                "Run metrics:disable before selecting another node.",
            ));
        }
        None => store::Stack {
            node: input.node,
            domain: format!("metrics.{}", host.domain_suffix()),
            deployment: Uuid::new_v4().simple().to_string(),
            route_id: None,
            readiness: store::Readiness::Initializing,
        },
    };
    let node = host.node(&placement.node).await?.ok_or_else(|| {
        Refusal::new(
            404,
            "not_found",
            format!("Node {} not found.", placement.node),
        )
    })?;
    if node.platform != "linux" || !node.online || !node.wireguard_peer || !node.serves_routes {
        return Err(Refusal::conflict(
            "metrics.node_unavailable",
            "Select an online Linux node with a WireGuard address and an active Caddy role.",
        ));
    }
    let address = host.node_http_address().ok_or_else(|| {
        Refusal::conflict(
            "metrics.discovery_unavailable",
            "Configure the Gateway's WireGuard HTTP address.",
        )
    })?;
    stack::route(&*host, &placement).await?;

    let job_host = host.clone();
    host.start_operation(
        "metrics.enable",
        lock,
        Box::pin(async move { stack::enable(&*job_host, &db, placement, address).await }),
    )
    .await
}

pub(super) async fn disable(host: Inject<dyn Host>) -> HostResult<Response> {
    let lock = host.try_lock(SLUG, LOCK)?;
    let db = host.database()?;
    let job_host = host.clone();
    host.start_operation(
        "metrics.disable",
        lock,
        Box::pin(async move { stack::disable(&*job_host, &db).await }),
    )
    .await
}

#[derive(Serialize)]
pub(super) struct CredentialsResponse {
    data: Login,
}

#[derive(Serialize)]
struct Login {
    url: String,
    username: String,
    password: String,
}

pub(super) async fn credentials(
    host: Inject<dyn Host>,
) -> HostResult<(
    [(header::HeaderName, &'static str); 1],
    Json<CredentialsResponse>,
)> {
    let _lock = host.try_lock(SLUG, LOCK)?;
    let db = host.database()?;
    let placement = stack::active(&*host, &db).await?;
    if placement.readiness != store::Readiness::Ready {
        return Err(grafana::missing());
    }
    let login = grafana::verified(&db, &Grafana::connect(&*host, &placement).await?).await?;
    let data = Login {
        url: format!("https://{}", placement.domain),
        username: login.username.expose().to_owned(),
        password: login.password.expose().to_owned(),
    };
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(CredentialsResponse { data }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reset {}

pub(super) async fn reset(host: Inject<dyn Host>, body: Bytes) -> HostResult<Response> {
    if !body.iter().all(u8::is_ascii_whitespace) && serde_json::from_slice::<Reset>(&body).is_err()
    {
        return Err(Refusal::new(
            422,
            "validation.failed",
            "Provide an empty request body.",
        ));
    }
    let lock = host.try_lock(SLUG, LOCK)?;
    let db = host.database()?;
    let placement = stack::active(&*host, &db).await?;
    if placement.readiness != store::Readiness::Ready {
        return Err(grafana::missing());
    }
    let current = store::credentials(&db)
        .await?
        .ok_or_else(grafana::missing)?;
    let client = Grafana::connect(&*host, &placement).await?;
    host.start_operation(
        "metrics.credentials_reset",
        lock,
        Box::pin(async move { grafana::rotate(&db, &client, &current).await }),
    )
    .await
}

pub(super) async fn authorize(
    host: Inject<dyn Host>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
) -> HostResult<StatusCode> {
    let denied = || {
        Refusal::new(
            403,
            "node_access.required",
            "Gateway access is required for Grafana.",
        )
    };
    let Extension(caller) = caller.ok_or_else(denied)?;
    let forwarded = headers.get_all(FORWARDED_PEER_HEADER);
    let mut peers = forwarded.iter();
    let peer = if let Some(peer) = peers.next() {
        let db = host.database()?;
        let placement = store::stack(&db).await?.ok_or_else(denied)?;
        // Caddy overwrites this header. Only the authenticated node hosting Grafana can attest to it.
        if caller.node() != Some(placement.node.as_str()) || peers.next().is_some() {
            return Err(denied());
        }
        let address: IpAddr = peer
            .to_str()
            .ok()
            .and_then(|peer| peer.parse().ok())
            .ok_or_else(denied)?;
        let peer = host.wireguard_caller(address).await?.ok_or_else(denied)?;
        // Until initialization verifies and commits the password, only the Gateway itself can reach Grafana.
        if host
            .node_http_address()
            .is_none_or(|gateway| gateway.ip() != address.to_canonical())
            && placement.readiness != store::Readiness::Ready
        {
            return Err(denied());
        }
        peer
    } else {
        caller
    };
    if host.gateway_access(&peer).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(denied())
    }
}

#[derive(Serialize)]
pub(super) struct TargetGroup {
    targets: [String; 1],
    labels: BTreeMap<&'static str, String>,
}

impl TargetGroup {
    fn new(job: &'static str, node: &str, address: String) -> Self {
        Self {
            targets: [address],
            labels: BTreeMap::from([("job", job.into()), ("node", node.into())]),
        }
    }

    fn gateway(job: &'static str, gateway: std::net::SocketAddr, path: &str) -> Self {
        Self {
            targets: [gateway.to_string()],
            labels: BTreeMap::from([
                ("job", job.into()),
                ("__metrics_path__", format!("/api/v1{path}")),
            ]),
        }
    }

    fn direct_web(job: &'static str, node: &str, address: SocketAddrV4, path: String) -> Self {
        let mut group = Self::new(job, node, address.to_string());
        group.labels.insert("__metrics_path__", path);
        group
    }

    fn relayed(job: &'static str, node: &str, gateway: std::net::SocketAddr, source: &str) -> Self {
        let mut group = Self::gateway(job, gateway, &format!("{SCRAPE_PATH}/{node}/{source}"));
        group.labels.insert("node", node.into());
        group
    }
}

fn require_scraper(caller: Option<&Extension<Caller>>, node: &str) -> HostResult<()> {
    if caller.and_then(|caller| caller.node()) != Some(node) {
        return Err(scraper_required());
    }
    Ok(())
}

fn scraper_required() -> Refusal {
    Refusal::new(
        403,
        "metrics.scraper_required",
        "The Metrics node is the only peer that can read scrape targets.",
    )
}

pub(super) async fn discovery(
    host: Inject<dyn Host>,
    caller: Option<Extension<Caller>>,
) -> HostResult<(
    [(header::HeaderName, &'static str); 1],
    Json<Vec<TargetGroup>>,
)> {
    let db = host.database()?;
    let mut groups = Vec::new();
    if let Some(placement) = store::stack(&db).await? {
        require_scraper(caller.as_ref(), &placement.node)?;
        let gateway = host.node_http_address();
        let scraper = host
            .node(&placement.node)
            .await?
            .and_then(|node| node.wireguard_address);
        let mut web_targets = Vec::new();
        for workload in Workload::ALL {
            let process = host
                .process(&placement.node, &workload.name(&placement))
                .await?;
            if process.as_ref().is_some_and(Workload::running) {
                groups.push(TargetGroup::new(
                    workload.slug(),
                    &placement.node,
                    workload.address(),
                ));
            }
        }
        if let Some(gateway) = gateway {
            groups.push(TargetGroup::gateway(
                "task-insights",
                gateway,
                TASK_INSIGHTS_PATH,
            ));
        }
        for selected in store::exporters(&db)
            .await?
            .into_iter()
            .filter(|row| row.enabled)
        {
            let Some(facts) = host.node(&selected.node).await? else {
                continue;
            };
            if facts.wireguard_address == Some(selected.address) {
                match selected.mode {
                    ExporterMode::Host | ExporterMode::External => groups.push(TargetGroup::new(
                        Exporter::Node.job(),
                        &selected.node,
                        SocketAddrV4::new(selected.address, selected.port).to_string(),
                    )),
                    ExporterMode::Docker if facts.online => {
                        for exporter in Exporter::ALL {
                            if exporters::is_registered(&*host, &selected, exporter).await? {
                                groups.push(TargetGroup::new(
                                    exporter.job(),
                                    &selected.node,
                                    exporter.address(selected.address).to_string(),
                                ));
                            }
                        }
                    }
                    ExporterMode::Docker => {}
                }
            }
            if selected.mode == ExporterMode::Host {
                if facts.online && facts.wireguard_address == Some(selected.address) {
                    if selected.docker_available
                        && exporters::is_registered(&*host, &selected, Exporter::Cadvisor).await?
                    {
                        groups.push(TargetGroup::new(
                            Exporter::Cadvisor.job(),
                            &selected.node,
                            Exporter::Cadvisor.address(selected.address).to_string(),
                        ));
                    }
                    if let (true, Some(port), Some(scraper)) =
                        (facts.serves_routes, selected.caddy_metrics_port, scraper)
                    {
                        let host = &*host;
                        web_targets.push(async move {
                            direct_web_targets(host, &selected, scraper, port).await
                        });
                        continue;
                    }
                }
                if !facts.serves_routes || selected.caddy_metrics_port.is_some() {
                    continue;
                }
            }
            if let Some(gateway) = gateway.filter(|_| facts.online) {
                if facts.serves_routes {
                    groups.push(TargetGroup::relayed(
                        "caddy",
                        &selected.node,
                        gateway,
                        "caddy",
                    ));
                }
                for instance in host.web_instances(&selected.node).await? {
                    let id = instance.to_string();
                    let mut group =
                        TargetGroup::relayed("frankenphp", &selected.node, gateway, &id);
                    group.labels.insert("orbit_instance", id);
                    groups.push(group);
                }
            }
        }
        groups.extend(try_join_all(web_targets).await?.into_iter().flatten());
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(groups)))
}

async fn direct_web_targets(
    host: &dyn Host,
    selected: &Exporters,
    scraper: Ipv4Addr,
    port: u16,
) -> HostResult<Vec<TargetGroup>> {
    let Ok(Some(targets)) = host.metrics_caddy_targets(&selected.node).await else {
        return Ok(Vec::new());
    };
    if targets.listener.scraper != scraper || targets.listener.port != port {
        return Ok(Vec::new());
    }
    let node = &selected.node;
    let address = SocketAddrV4::new(selected.address, port);
    let mut groups = vec![TargetGroup::direct_web(
        "caddy",
        node,
        address,
        "/metrics".into(),
    )];
    let active = host.web_instances(node).await?;
    for id in targets.instances {
        if i64::try_from(id).is_ok_and(|id| active.binary_search(&id).is_ok()) {
            let mut group =
                TargetGroup::direct_web("frankenphp", node, address, format!("/frankenphp/{id}"));
            group.labels.insert("orbit_instance", id.to_string());
            groups.push(group);
        }
    }
    Ok(groups)
}

pub(super) async fn scrape(
    host: Inject<dyn Host>,
    caller: Option<Extension<Caller>>,
    Path((node, source)): Path<(String, String)>,
) -> HostResult<PrometheusText> {
    let db = host.database()?;
    let missing = || Refusal::new(404, "not_found", "The scrape target is not registered.");
    let placement = store::stack(&db).await?.ok_or_else(missing)?;
    require_scraper(caller.as_ref(), &placement.node)?;
    if store::node_exporters(&db, &node)
        .await?
        .is_none_or(|selected| !selected.enabled)
    {
        return Err(missing());
    }
    let facts = host
        .node(&node)
        .await?
        .filter(|facts| facts.online)
        .ok_or_else(missing)?;
    let source = if source == "caddy" && facts.serves_routes {
        WebMetrics::Caddy
    } else {
        let id = source
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(missing)?;
        let instance = host
            .instance(id)
            .await?
            .filter(|instance| {
                instance.node == node && instance.status == "active" && instance.power == "awake"
            })
            .ok_or_else(missing)?;
        WebMetrics::FrankenPhp {
            instance: id.unsigned_abs(),
            production: instance.production,
        }
    };
    Ok(prometheus_text(host.web_metrics(&node, source).await?))
}

pub(super) async fn task_insights(
    host: Inject<dyn Host>,
    insights: Inject<dyn TaskInsights>,
    Extension(caller): Extension<Caller>,
) -> HostResult<PrometheusText> {
    if !host.gateway_access(&caller).await? {
        let db = host.database()?;
        let placement = store::stack(&db).await?;
        if placement
            .as_ref()
            .is_none_or(|stack| caller.node() != Some(stack.node.as_str()))
        {
            return Err(scraper_required());
        }
    }
    Ok(prometheus_text(
        task_insights::scrape(&*host, &*insights).await?,
    ))
}

type PrometheusText = ([(header::HeaderName, &'static str); 2], String);

fn prometheus_text(body: String) -> PrometheusText {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
        ],
        body,
    )
}

#[derive(Serialize)]
pub(super) struct StatusResponse {
    data: Status,
}

#[derive(Serialize)]
struct Status {
    enabled: bool,
    node: Option<String>,
    url: Option<String>,
    prometheus: Runtime,
    grafana: Runtime,
    exporters: Vec<NodeStatus>,
}

#[derive(Serialize)]
struct NodeStatus {
    node: String,
    enabled: bool,
    online: bool,
    mode: ExporterMode,
    port: u16,
    node_exporter: Runtime,
    cadvisor: Runtime,
}

pub(super) async fn status(host: Inject<dyn Host>) -> HostResult<Json<StatusResponse>> {
    let db = host.database()?;
    let placement = store::stack(&db).await?;
    let (prometheus, grafana) = if let Some(stack) = &placement {
        let facts = host.node(&stack.node).await?;
        (
            exporters::runtime(
                &*host,
                &stack.node,
                &Workload::Prometheus.name(stack),
                facts.as_ref(),
            )
            .await?,
            exporters::runtime(
                &*host,
                &stack.node,
                &Workload::Grafana.name(stack),
                facts.as_ref(),
            )
            .await?,
        )
    } else {
        (Runtime::Missing, Runtime::Missing)
    };
    let selected = store::exporters(&db).await?;
    let probe_client = selected
        .iter()
        .any(|row| row.enabled && row.mode != ExporterMode::Docker)
        .then(|| exporters::probe_client(Duration::from_secs(2)))
        .transpose()?;
    let exporters = try_join_all(
        selected
            .into_iter()
            .map(|row| exporter_status(&*host, row, probe_client.as_ref())),
    )
    .await?;
    Ok(Json(StatusResponse {
        data: Status {
            enabled: placement.is_some(),
            url: placement
                .as_ref()
                .map(|stack| format!("https://{}", stack.domain)),
            node: placement.map(|stack| stack.node),
            prometheus,
            grafana,
            exporters,
        },
    }))
}

async fn exporter_status(
    host: &dyn Host,
    selected: Exporters,
    probe_client: Option<&reqwest::Client>,
) -> HostResult<NodeStatus> {
    let facts = host.node(&selected.node).await?;
    let runtime = |exporter: Exporter| {
        let name = exporter.name(&selected);
        let facts = facts.as_ref();
        let node = &selected.node;
        async move { exporters::runtime(host, node, &name, facts).await }
    };
    let (node_exporter, cadvisor) = match (selected.enabled, selected.mode) {
        (false, _) => (Runtime::Missing, Runtime::Missing),
        (true, ExporterMode::Docker) => {
            tokio::try_join!(runtime(Exporter::Node), runtime(Exporter::Cadvisor))?
        }
        (true, ExporterMode::Host | ExporterMode::External) => {
            let native = selected.mode == ExporterMode::Host;
            let probe = async {
                let mut status = Runtime::Unknown;
                if facts.as_ref().and_then(|node| node.wireguard_address) == Some(selected.address)
                    && let Some(client) = probe_client
                {
                    status = exporters::probe(
                        client,
                        SocketAddrV4::new(selected.address, selected.port),
                    )
                    .await;
                }
                Ok(if native { status.host_probe() } else { status })
            };
            let cadvisor = async {
                if native && selected.docker_available {
                    Ok(runtime(Exporter::Cadvisor).await?.host_cadvisor())
                } else {
                    Ok(Runtime::Missing)
                }
            };
            tokio::try_join!(probe, cadvisor)?
        }
    };
    Ok(NodeStatus {
        node: selected.node,
        enabled: selected.enabled,
        online: facts.is_some_and(|node| node.online),
        mode: selected.mode,
        port: selected.port,
        node_exporter,
        cadvisor,
    })
}
