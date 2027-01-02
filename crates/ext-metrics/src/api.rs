use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    time::Duration,
};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::rejection::JsonRejection,
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use futures::future::try_join_all;
use laravel::container::Inject;
use orbit_extension::{
    CadvisorReads, Caller, EVENT_COUNTERS_JOB, FORWARDED_PEER_HEADER, Host, HostResult, Refusal,
    task_insights::TaskInsights,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    BUS_JOB, BUS_PATH, COUNTERS_PATH, SLUG, TASK_INSIGHTS_PATH, bus as message_bus,
    counters as event_counters,
    exporters::{self, Exporter, Runtime},
    grafana::{self, Grafana},
    scrape::READS_INSTANCES,
    stack, store,
    store::{ExporterMode, Exporters},
    task_insights,
    workload::Workload,
};

const LOCK: &str = "stack";

/// How long a scrape waits for the message bus to tell its state.
#[cfg(not(any(test, feature = "test-fixtures")))]
const BUS_INSPECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Tests cut the Hub off the bus. This ends well before the 2 seconds after which their link notices that and disconnects.
#[cfg(any(test, feature = "test-fixtures"))]
const BUS_INSPECT_TIMEOUT: Duration = Duration::from_millis(250);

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
    let placed = store::stack(&db).await?;
    if placed
        .as_ref()
        .is_some_and(|placed| placed.node != input.node)
    {
        return Err(Refusal::conflict(
            "metrics.node_changed",
            "Run metrics:disable before selecting another node.",
        ));
    }
    let node = host
        .node(&input.node)
        .await?
        .ok_or_else(|| Refusal::new(404, "not_found", format!("Node {} not found.", input.node)))?;
    if node.platform != "linux" || !node.online || !node.wireguard_peer || !node.serves_routes {
        return Err(Refusal::conflict(
            "metrics.node_unavailable",
            "Select an online Linux node with a WireGuard address and an active Caddy role.",
        ));
    }
    let address = host.node_http_address().ok_or_else(|| {
        Refusal::conflict(
            "metrics.discovery_unavailable",
            "Configure the Hub's WireGuard HTTP address.",
        )
    })?;
    let placement = placed.unwrap_or_else(|| store::Stack {
        node_id: node.id,
        node: node.name,
        domain: format!("metrics.{}", host.domain_suffix()),
        deployment: Uuid::new_v4().simple().to_string(),
        route_id: None,
        readiness: store::Readiness::Initializing,
    });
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
            "Hub access is required for Grafana.",
        )
    };
    let Extension(caller) = caller.ok_or_else(denied)?;
    let forwarded = headers.get_all(FORWARDED_PEER_HEADER);
    let mut peers = forwarded.iter();
    let peer = if let Some(peer) = peers.next() {
        let db = host.database()?;
        let placement = store::stack(&db).await?.ok_or_else(denied)?;
        // Caddy overwrites this header. Only the authenticated node hosting Grafana can attest to it.
        if caller.node_id() != Some(placement.node_id.as_str()) || peers.next().is_some() {
            return Err(denied());
        }
        let address: IpAddr = peer
            .to_str()
            .ok()
            .and_then(|peer| peer.parse().ok())
            .ok_or_else(denied)?;
        let peer = host.wireguard_caller(address).await?.ok_or_else(denied)?;
        // Until initialization verifies and commits the password, only the Hub itself can reach Grafana.
        if host
            .node_http_address()
            .is_none_or(|hub| hub.ip() != address.to_canonical())
            && placement.readiness != store::Readiness::Ready
        {
            return Err(denied());
        }
        peer
    } else {
        caller
    };
    if host.hub_access(&peer).await? {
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

    fn hub(job: &'static str, hub: std::net::SocketAddr, path: &str) -> Self {
        Self {
            targets: [hub.to_string()],
            labels: BTreeMap::from([
                ("job", job.into()),
                ("__metrics_path__", format!("/api/v1{path}")),
            ]),
        }
    }

    /// The cAdvisor of `selected` at `address`. The scrape rule applies to one that `reads` Instances.
    fn cadvisor(selected: &Exporters, address: SocketAddrV4, reads: CadvisorReads) -> Self {
        let job = Exporter::Cadvisor;
        let mut group = Self::new(job.job(), &selected.node, address.to_string());
        let usual = job.address(selected.address);
        if address != usual {
            // Its series go on under the same labels when cAdvisor moves into Docker.
            group.labels.insert("instance", usual.to_string());
        }
        if reads == CadvisorReads::Instances {
            group.labels.insert(READS_INSTANCES, "true".into());
        }
        group
    }

    fn direct_web(job: &'static str, node: &str, address: SocketAddrV4, path: String) -> Self {
        let mut group = Self::new(job, node, address.to_string());
        group.labels.insert("__metrics_path__", path);
        group
    }
}

fn require_scraper(caller: Option<&Extension<Caller>>, placement: &store::Stack) -> HostResult<()> {
    if caller.and_then(|caller| caller.node_id()) != Some(&placement.node_id) {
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
        require_scraper(caller.as_ref(), &placement)?;
        let hub = host.node_http_address();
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
        if let Some(hub) = hub {
            groups.push(TargetGroup::hub("task-insights", hub, TASK_INSIGHTS_PATH));
            groups.push(TargetGroup::hub(EVENT_COUNTERS_JOB, hub, COUNTERS_PATH));
            groups.push(TargetGroup::hub(BUS_JOB, hub, BUS_PATH));
        }
        for selected in store::exporters(&db)
            .await?
            .into_iter()
            .filter(|row| row.enabled)
        {
            let Some(facts) = host.node(&selected.node).await? else {
                continue;
            };
            if facts.wireguard_address != Some(selected.address) {
                continue;
            }
            match selected.mode {
                ExporterMode::Host | ExporterMode::External => groups.push(TargetGroup::new(
                    Exporter::Node.job(),
                    &selected.node,
                    SocketAddrV4::new(selected.address, selected.port).to_string(),
                )),
                ExporterMode::Docker => {
                    if facts.online
                        && exporters::is_registered(&*host, &selected, Exporter::Node).await?
                    {
                        groups.push(TargetGroup::new(
                            Exporter::Node.job(),
                            &selected.node,
                            Exporter::Node.address(selected.address).to_string(),
                        ));
                    }
                }
            }
            if facts.online
                && let Some((address, reads)) =
                    exporters::cadvisor_target(&*host, &selected, &facts).await?
            {
                groups.push(TargetGroup::cadvisor(&selected, address, reads));
            }
            if selected.mode != ExporterMode::Host || !facts.online {
                continue;
            }
            if let (true, Some(port), Some(scraper)) =
                (facts.serves_routes, selected.caddy_metrics_port, scraper)
            {
                let host = &*host;
                web_targets
                    .push(async move { direct_web_targets(host, &selected, scraper, port).await });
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
    let eligible = host.web_instances(&selected.node).await?;
    Ok(web_target_groups(
        &selected.node,
        SocketAddrV4::new(selected.address, port),
        targets.instances,
        &eligible,
    ))
}

fn web_target_groups(
    node: &str,
    address: SocketAddrV4,
    routed: Vec<u64>,
    eligible: &[i64],
) -> Vec<TargetGroup> {
    let mut groups = vec![TargetGroup::direct_web(
        "caddy",
        node,
        address,
        "/metrics".into(),
    )];
    for id in routed {
        if i64::try_from(id).is_ok_and(|id| eligible.binary_search(&id).is_ok()) {
            let mut group =
                TargetGroup::direct_web("frankenphp", node, address, format!("/frankenphp/{id}"));
            group.labels.insert("orbit_instance", id.to_string());
            groups.push(group);
        }
    }
    groups
}

/// Admits a peer with Hub access and the node Metrics runs on.
async fn require_reader(host: &dyn Host, caller: &Caller) -> HostResult<()> {
    if !host.hub_access(caller).await? {
        let db = host.database()?;
        let placement = store::stack(&db).await?;
        if placement
            .as_ref()
            .is_none_or(|stack| caller.node_id() != Some(stack.node_id.as_str()))
        {
            return Err(scraper_required());
        }
    }
    Ok(())
}

pub(super) async fn counters(
    host: Inject<dyn Host>,
    Extension(caller): Extension<Caller>,
) -> HostResult<PrometheusText> {
    require_reader(&*host, &caller).await?;
    Ok(prometheus_text(event_counters::scrape(&*host).await?))
}

/// A bus that is away or silent does not fail the scrape: the Hub's own counts tell of it.
pub(super) async fn bus(
    host: Inject<dyn Host>,
    Extension(caller): Extension<Caller>,
) -> HostResult<PrometheusText> {
    require_reader(&*host, &caller).await?;
    let metrics = host.bus_metrics(BUS_INSPECT_TIMEOUT).await;
    Ok(prometheus_text(message_bus::exposition(&metrics)))
}

pub(super) async fn task_insights(
    host: Inject<dyn Host>,
    insights: Inject<dyn TaskInsights>,
    Extension(caller): Extension<Caller>,
) -> HostResult<PrometheusText> {
    require_reader(&*host, &caller).await?;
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
        .then(|| exporters::probe_client(Duration::from_secs(2), Duration::from_secs(5)))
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
                let target = match &facts {
                    Some(facts) if native && facts.wireguard_address == Some(selected.address) => {
                        exporters::cadvisor_target(host, &selected, facts).await?
                    }
                    _ => None,
                };
                let in_docker = Exporter::Cadvisor.address(selected.address);
                match (target, probe_client) {
                    (Some((endpoint, _)), Some(client)) if endpoint != in_docker => {
                        Ok(exporters::probe_cadvisor(client, endpoint).await)
                    }
                    // The node is at another address than its exporters.
                    (None, _) if native && selected.native_cadvisor.is_some() => {
                        Ok(Runtime::Unknown)
                    }
                    _ if native && selected.docker_available => {
                        Ok(runtime(Exporter::Cadvisor).await?.host_cadvisor())
                    }
                    _ => Ok(Runtime::Missing),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_targets_include_caddy_and_the_intersection_of_routed_and_eligible_instances() {
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 19101);
        let groups = web_target_groups("app-dev", address, vec![1, 2], &[2, 3]);
        let paths: Vec<_> = groups
            .iter()
            .map(|group| group.labels["__metrics_path__"].as_str())
            .collect();
        assert_eq!(paths, ["/metrics", "/frankenphp/2"]);
    }
}
