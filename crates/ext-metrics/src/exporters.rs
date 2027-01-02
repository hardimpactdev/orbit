use std::{
    collections::BTreeMap,
    error::Error,
    io,
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

use axum::{body::Bytes, extract::Path, response::Response};
use futures::future::join_all;
use laravel::{container::Inject, db::Connection};
use orbit_extension::{
    CADDY_METRICS_PORT, CaddyMetricsListener, CadvisorConverge, CadvisorReads, DockerProcess,
    DockerRestart, DockerStartup, DockerVolume, ExporterConverge, ExporterUnit, Host,
    HostInspection, HostLock, HostResult, NATIVE_CADVISOR_PORT, NODE_EXPORTER_JOB,
    NODE_EXPORTER_PORT, NodeExposure, NodeFacts, OpenPorts, Refusal, StartProcess,
    cadvisor_arguments, node_exporter_arguments, reads_instances,
};
use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    SLUG,
    stack::{self, settled},
    store::{self, ExporterMode, Exporters, NativeCadvisor, Readiness},
    workload::Workload,
};

const DOCKER_PORT: u16 = 19100;
const CADVISOR_PORT: u16 = 19102;
/// The most of a `/metrics` body a probe reads before it hangs up.
const PROBE_BODY_LIMIT: usize = 16 * 1024 * 1024;
/// What only cAdvisor reports. It sorts before all that it measures.
const CADVISOR_METRIC: &[u8] = b"cadvisor_version_info";
/// The lock on what Prometheus and the exporters know of each other ([`publishing`]).
const PUBLISH: &str = "publish";

#[derive(Clone, Copy)]
pub(super) enum Exporter {
    Node,
    Cadvisor,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunningProcess {
    Keep,
    ReconcileSpec,
}

impl Exporter {
    pub(super) const ALL: [Self; 2] = [Self::Node, Self::Cadvisor];

    pub(super) fn job(self) -> &'static str {
        match self {
            Self::Node => NODE_EXPORTER_JOB,
            Self::Cadvisor => "cadvisor",
        }
    }

    pub(super) fn name(self, placement: &Exporters) -> String {
        let name = match self {
            Self::Node => "node-exporter",
            Self::Cadvisor => self.job(),
        };
        format!("metrics-{name}-{}", placement.deployment)
    }

    pub(super) fn address(self, ip: Ipv4Addr) -> SocketAddrV4 {
        // Keep clear of the standard ports on nodes shared with the existing fleet.
        SocketAddrV4::new(
            ip,
            match self {
                Self::Node => DOCKER_PORT,
                Self::Cadvisor => CADVISOR_PORT,
            },
        )
    }

    /// `reads` is what cAdvisor reads on the node. It means nothing to `node_exporter`.
    fn spec(self, placement: &Exporters, reads: CadvisorReads) -> DockerProcess {
        let address = self.address(placement.address);
        let (image, command, inspection, volumes, healthcheck_command) = match self {
            Self::Node => (
                "prom/node-exporter@sha256:3ac34ce007accad95afed72149e0d2b927b7e42fd1c866149b945b84737c62c3",
                node_exporter_arguments(address),
                HostInspection::Filesystem,
                vec![],
                None,
            ),
            Self::Cadvisor => (
                "ghcr.io/google/cadvisor@sha256:763aecf1c32c2be8a1a75f9abfc2fc461005c9dbbaa39cb356b354aac1296dbe",
                cadvisor_arguments(address, reads),
                HostInspection::Cgroups,
                // A Docker that keeps its images in containerd, as a new installation does, names a container's
                // layers only there. Without its socket cAdvisor registers no Docker containers at all.
                [
                    "/sys",
                    "/var/run/docker.sock",
                    "/var/lib/docker",
                    "/run/containerd",
                ]
                .into_iter()
                .map(|path| DockerVolume {
                    source: path.into(),
                    target: path.into(),
                    read_only: true,
                })
                .collect(),
                // cAdvisor's image healthcheck.sh probes localhost, which refuses connections when
                // listening only on the node's private WireGuard address.
                Some(vec![
                    "wget".into(),
                    "-q".into(),
                    "-O".into(),
                    "/dev/null".into(),
                    format!("http://{address}/healthz"),
                ]),
            ),
        };
        DockerProcess {
            node: placement.node.clone(),
            name: self.name(placement),
            image: image.into(),
            environment: BTreeMap::new(),
            ports: vec![],
            volumes,
            start: StartProcess::Running,
            restart_policy: Some(DockerRestart::UnlessStopped),
            health_check: None,
            startup: Some(DockerStartup {
                command: Some(command),
                files: BTreeMap::new(),
                host_network: true,
                host_inspection: Some(inspection),
                healthcheck_command,
                check_command: None,
            }),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnableBody {
    mode: Option<ExporterMode>,
    port: Option<u16>,
}

impl EnableBody {
    fn parse(body: &[u8]) -> HostResult<(ExporterMode, u16)> {
        let invalid = |message| Refusal::new(422, "validation.failed", message);
        let input = if body.iter().all(u8::is_ascii_whitespace) {
            Self::default()
        } else {
            if !body.trim_ascii_start().starts_with(b"{") {
                return Err(invalid(
                    "Provide a JSON object with optional mode and port.",
                ));
            }
            serde_json::from_slice::<Self>(body)
                .map_err(|_| invalid("Provide a valid exporter mode and port."))?
        };
        let mode = input.mode.unwrap_or(ExporterMode::Host);
        let port = match (mode, input.port) {
            (_, Some(0)) => return Err(invalid("The exporter port must be between 1 and 65535.")),
            (ExporterMode::Docker, Some(_)) => {
                return Err(invalid("A custom port requires host or external mode."));
            }
            (ExporterMode::Docker, None) => DOCKER_PORT,
            (ExporterMode::Host, Some(DOCKER_PORT | CADDY_METRICS_PORT | CADVISOR_PORT)) => {
                return Err(invalid(
                    "That port is reserved for another Metrics listener.",
                ));
            }
            (ExporterMode::Host | ExporterMode::External, port) => {
                port.unwrap_or(NODE_EXPORTER_PORT)
            }
        };
        Ok((mode, port))
    }
}

pub(super) async fn enable(
    host: Inject<dyn Host>,
    Path(node): Path<String>,
    body: Bytes,
) -> HostResult<Response> {
    let (mode, port) = EnableBody::parse(&body)?;
    let lock = host.try_lock(SLUG, &format!("exporter:{node}"))?;
    let facts = host.node(&node).await?.ok_or_else(|| not_found(&node))?;
    let unavailable = match mode {
        ExporterMode::Host => "Select an online Linux or macOS node with a WireGuard address.",
        ExporterMode::Docker => "Select an online Linux node with Docker and a WireGuard address.",
        ExporterMode::External => "Select a node with a WireGuard address.",
    };
    let available = match mode {
        ExporterMode::Host => native_exporter_available(&facts),
        ExporterMode::Docker => facts.online && facts.platform == "linux",
        ExporterMode::External => true,
    };
    let address = facts
        .wireguard_address
        .filter(|_| available)
        .ok_or_else(|| Refusal::conflict("metrics.node_unavailable", unavailable))?;
    let db = host.database()?;
    let job_host = host.clone();
    host.start_operation(
        "metrics.exporter_enable",
        lock,
        Box::pin(async move {
            let existing = store::node_exporters(&db, &node).await?;
            if let Some(old) = &existing {
                keep(&*job_host, &db, old, &facts).await?;
            }
            match mode {
                ExporterMode::Host => {
                    converge_host(
                        &*job_host,
                        &db,
                        &facts,
                        existing,
                        address,
                        port,
                        RunningProcess::ReconcileSpec,
                    )
                    .await
                }
                ExporterMode::Docker => {
                    install_docker(&*job_host, &db, &node, existing, address).await
                }
                ExporterMode::External => {
                    select_external(&*job_host, &db, &node, existing, address, port).await
                }
            }
        }),
    )
    .await
}

pub(super) async fn disable(
    host: Inject<dyn Host>,
    Path(node): Path<String>,
) -> HostResult<Response> {
    let lock = host.try_lock(SLUG, &format!("exporter:{node}"))?;
    if host.node(&node).await?.is_none() {
        return Err(not_found(&node));
    }
    let db = host.database()?;
    let job_host = host.clone();
    host.start_operation(
        "metrics.exporter_disable",
        lock,
        Box::pin(async move {
            if let Some(placement) = store::node_exporters(&db, &node).await? {
                store::reject_exporters(&db, &node).await?;
                uninstall(&*job_host, &placement).await?;
                store::clear_exporter_runtime(&db, &node).await?;
            }
            Ok(())
        }),
    )
    .await
}

/// The ports of the exporters `on` the node of `placement`, for Prometheus on `scraper` and for the Hub, which probes them. That of
/// its Caddy metrics is for Prometheus alone.
fn exposed(placement: &Exporters, on: &[Exporter], scraper: Option<&str>) -> Vec<NodeExposure> {
    let expose = |service, port, hub| NodeExposure {
        node: placement.node.clone(),
        service,
        port,
        consumers: scraper.map(str::to_owned).into_iter().collect(),
        hub,
    };
    let exporters = on.iter().map(|exporter| match exporter {
        Exporter::Node => expose("node-exporter", placement.port, true),
        Exporter::Cadvisor => expose("cadvisor", CADVISOR_PORT, true),
    });
    let host = placement.mode == ExporterMode::Host;
    let caddy = placement.caddy_metrics_port.filter(|_| host);
    let native = placement.native_cadvisor_ports().filter(|_| host);
    exporters
        .chain(native.map(|port| expose("cadvisor", port, true)))
        .chain(caddy.map(|port| expose("caddy-metrics", port, false)))
        .collect()
}

/// How far a container is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Container {
    /// It was made. A later change that failed keeps the state it had: it can still run.
    Made,
    /// It was made, or its image is on the way.
    Coming,
}

/// Whether `node` has the Process `name` and its container is as far as `container`. One whose image never came has no runtime
/// state, and nothing to reach.
async fn has(host: &dyn Host, node: &str, name: &str, container: Container) -> HostResult<bool> {
    let process = host.process(node, name).await?;
    Ok(process.is_some_and(|process| {
        process.runtime_status.is_some()
            || container == Container::Coming && process.status == "creating"
    }))
}

/// The exporters of `placement` on its node: a native or external one, and each container that is as far as `container`.
async fn present(
    host: &dyn Host,
    placement: &Exporters,
    container: Container,
) -> HostResult<Vec<Exporter>> {
    let containers: &[_] = match placement.mode {
        ExporterMode::Docker => &Exporter::ALL,
        ExporterMode::Host if placement.docker_available => &[Exporter::Cadvisor],
        ExporterMode::Host | ExporterMode::External => &[],
    };
    let mut on = Vec::new();
    if placement.mode != ExporterMode::Docker {
        on.push(Exporter::Node);
    }
    for exporter in containers {
        if has(host, &placement.node, &exporter.name(placement), container).await? {
            on.push(*exporter);
        }
    }
    Ok(on)
}

/// The ports that `placement` serves on its node, of which `facts` are what the Hub knows now. None when it is disabled, or when
/// the node no longer has the address it listens on.
async fn served(
    host: &dyn Host,
    placement: &Exporters,
    facts: Option<&NodeFacts>,
    scraper: Option<&str>,
    container: Container,
) -> HostResult<Vec<NodeExposure>> {
    let address = facts.and_then(|node| node.wireguard_address);
    if !placement.enabled || address != Some(placement.address) {
        return Ok(Vec::new());
    }
    let on = present(host, placement, container).await?;
    Ok(exposed(placement, &on, scraper))
}

/// The node of Prometheus, from when its container is on the way. A placement whose Prometheus failed to come reads nothing.
async fn reader(host: &dyn Host, db: &Connection) -> HostResult<Option<String>> {
    let Some(stack) = store::stack(db).await? else {
        return Ok(None);
    };
    let name = Workload::Prometheus.name(&stack);
    let reads = has(host, &stack.node, &name, Container::Coming).await?;
    Ok(reads.then_some(stack.node))
}

/// Held for a moment by whoever changes what Prometheus and the exporters know of each other: `metrics.enable` while it opens
/// the exporters on record and puts the Process of Prometheus on record, and an exporter while it opens to the reader on record
/// and gets on record itself. So the later of the two finds the earlier one. Nobody who holds it waits for another Metrics lock, and
/// nobody waits for it who has ports open ([`OpenPorts`]): whoever holds it can wait for a switch to strict access.
pub(super) async fn publishing(host: &dyn Host) -> HostResult<HostLock> {
    host.lock(SLUG, PUBLISH).await
}

/// Puts `placement`, which serves, on record once its ports let the Hub and Prometheus in.
async fn publish(host: &dyn Host, db: &Connection, placement: &Exporters) -> HostResult<()> {
    let _publishing = publishing(host).await?;
    record(host, db, placement).await
}

/// [`publish`] for whoever holds the lock.
async fn record(host: &dyn Host, db: &Connection, placement: &Exporters) -> HostResult<()> {
    let on = present(host, placement, Container::Coming).await?;
    let _opened = open(host, db, placement, &on).await?;
    store::select_exporters(db, placement).await
}

/// Keeps the ports that `placement` serves open until the Operation ends, which can replace it and has to reach it to tell
/// whether it still serves.
async fn keep(
    host: &dyn Host,
    db: &Connection,
    placement: &Exporters,
    facts: &NodeFacts,
) -> HostResult<()> {
    let scraper = reader(host, db).await?;
    let ports = served(
        host,
        placement,
        Some(facts),
        scraper.as_deref(),
        Container::Made,
    )
    .await?;
    host.keep_node_exposures(ports).await
}

/// What the exporters serve now, to the Hub and to Prometheus.
pub(super) async fn exposures(
    host: &dyn Host,
    db: &Connection,
    nodes: &[NodeFacts],
) -> HostResult<Vec<NodeExposure>> {
    let scraper = reader(host, db).await?;
    let mut out = Vec::new();
    for placement in store::exporters(db).await? {
        let facts = nodes.iter().find(|node| node.name == placement.node);
        let made = Container::Made;
        out.extend(served(host, &placement, facts, scraper.as_deref(), made).await?);
    }
    Ok(out)
}

/// Opens the ports of `on` and the Caddy metrics of `placement` before they are probed or scraped, recorded or not. The caller keeps the
/// answer until whatever serves or reads them was ordered.
async fn open(
    host: &dyn Host,
    db: &Connection,
    placement: &Exporters,
    on: &[Exporter],
) -> HostResult<OpenPorts> {
    let scraper = reader(host, db).await?;
    host.open_node_exposures(exposed(placement, on, scraper.as_deref()))
        .await
}

/// Opens every exporter to Prometheus on `scraper`, which reads them as soon as it runs. The Hub reads them already. The caller keeps the
/// answer until it runs.
pub(super) async fn open_to_scraper(
    host: &dyn Host,
    db: &Connection,
    scraper: &str,
) -> HostResult<OpenPorts> {
    let mut exposures = Vec::new();
    for placement in store::exporters(db).await? {
        let facts = host.node(&placement.node).await?;
        let coming = Container::Coming;
        exposures.extend(served(host, &placement, facts.as_ref(), Some(scraper), coming).await?);
    }
    for exposure in &mut exposures {
        exposure.hub = false;
    }
    host.open_node_exposures(exposures).await
}

fn not_found(node: &str) -> Refusal {
    Refusal::new(404, "not_found", format!("Node {node} not found."))
}

fn placement(node: &str, address: Ipv4Addr, mode: ExporterMode, port: u16) -> Exporters {
    Exporters {
        node: node.into(),
        deployment: Uuid::new_v4().simple().to_string(),
        address,
        enabled: true,
        mode,
        port,
        docker_available: false,
        caddy_metrics_port: None,
        native_cadvisor: None,
    }
}

/// Whether the node runs Instances in Incus, as a node with either of these roles does.
fn hosts_instances(facts: &NodeFacts) -> bool {
    let hosts = |role: &String| matches!(role.as_str(), "app-dev" | "app-prod");
    facts.platform == "linux" && facts.roles.iter().any(hosts)
}

/// The port for the native cAdvisor of a node whose `node_exporter` goes to `port`. It stays where it is unless that is in the way. A
/// `node_exporter` can be on any port, and holds its earlier one until it moves, so a new cAdvisor keeps clear of both.
fn native_cadvisor_port(existing: Option<&Exporters>, port: u16) -> u16 {
    let earlier = existing.map(|old| old.port);
    let taken = |candidate: &u16| *candidate == port || Some(*candidate) == earlier;
    existing
        .and_then(|old| old.native_cadvisor)
        .map(|native| native.port)
        .filter(|current| *current != port)
        .or_else(|| {
            (NATIVE_CADVISOR_PORT..=NATIVE_CADVISOR_PORT + 2).find(|candidate| !taken(candidate))
        })
        .unwrap_or(NATIVE_CADVISOR_PORT)
}

/// Where Prometheus reads the cAdvisor of `placement`, and what that one reads.
///
/// Usually there is one place for it. While one takes over from another there are more, also long after an answer of the agent got
/// lost, when nobody knows what became of the order. Then the first one that answers now is it. A native one goes before the one in
/// Docker, because it is removed only once that one serves. When none answers, the first shows as down.
pub(super) async fn cadvisor_target(
    host: &dyn Host,
    placement: &Exporters,
    facts: &NodeFacts,
) -> HostResult<Option<(SocketAddrV4, CadvisorReads)>> {
    let host_mode = placement.mode == ExporterMode::Host;
    let native = placement.native_cadvisor_ports().filter(|_| host_mode);
    let mut places: Vec<_> = native
        .map(|port| {
            let address = SocketAddrV4::new(placement.address, port);
            (address, CadvisorReads::Instances)
        })
        .collect();
    if placement.mode == ExporterMode::Docker || host_mode && placement.docker_available {
        let process = host
            .process(&placement.node, &Exporter::Cadvisor.name(placement))
            .await?
            .filter(|process| process.runtime_status.as_deref() == Some("running"));
        places.extend(process.map(|process| {
            // What it was started with counts as much as the roles of the node: a role can fail for a while, and cAdvisor reads on.
            let reads = if hosts_instances(facts) || reads_instances(&process.arguments) {
                CadvisorReads::Instances
            } else {
                CadvisorReads::Docker
            };
            (Exporter::Cadvisor.address(placement.address), reads)
        }));
    }
    if places.len() > 1 {
        let client = probe_client(Duration::from_secs(2), Duration::from_secs(5))?;
        let probes = places
            .iter()
            .map(|(address, _)| probe_cadvisor(&client, *address));
        let answers = join_all(probes).await;
        if let Some(serving) = answers
            .iter()
            .position(|answer| matches!(answer, Runtime::Running))
        {
            return Ok(Some(places[serving]));
        }
    }
    Ok(places.first().copied())
}

/// Whether an exporter that Orbit runs for the enabled `placement` listens on `port`. What the Hub last heard of a container does
/// not tell that it is absent: the answer to its create can be lost. Docker says so then.
async fn manages(host: &dyn Host, placement: &Exporters, port: u16) -> HostResult<bool> {
    let container = match placement.mode {
        ExporterMode::External => return Ok(false),
        ExporterMode::Docker if port == DOCKER_PORT => Exporter::Node,
        ExporterMode::Host if port == placement.port => return Ok(true),
        ExporterMode::Host if placement.native_cadvisor_ports().any(|own| own == port) => {
            return Ok(true);
        }
        ExporterMode::Docker | ExporterMode::Host if port == CADVISOR_PORT => Exporter::Cadvisor,
        ExporterMode::Docker | ExporterMode::Host => {
            return Ok(placement.caddy_metrics_port == Some(port));
        }
    };
    let name = container.name(placement);
    let Some(process) = host.process(&placement.node, &name).await? else {
        return Ok(false);
    };
    Ok(process.runtime_status.is_some() || host.docker_process_state(&process).await?.is_some())
}

async fn select_external(
    host: &dyn Host,
    db: &Connection,
    node: &str,
    mut existing: Option<Exporters>,
    address: Ipv4Addr,
    port: u16,
) -> HostResult<()> {
    let endpoint = SocketAddrV4::new(address, port);
    // Whatever Orbit runs beside the selection, or left behind, goes before the probe: it could answer in place of the external
    // one. A refusal costs nothing that serves.
    finish_switch(host, db, existing.as_mut()).await?;
    if let Some(old) = &existing {
        if !old.enabled {
            uninstall(host, old).await?;
        } else if old.address == address && manages(host, old, port).await? {
            return Err(Refusal::conflict(
                "metrics.exporter_port_managed",
                "Disable the managed exporter before registering an external exporter at its address.",
            ));
        } else {
            if old.mode != ExporterMode::Docker {
                remove_process(host, old, Exporter::Node).await?;
            }
            if old.mode == ExporterMode::External {
                remove_process(host, old, Exporter::Cadvisor).await?;
            }
        }
    }
    let mut selected = placement(node, address, ExporterMode::External, port);
    let opened = open(host, db, &selected, &[Exporter::Node]).await?;
    let unavailable = || {
        Refusal::conflict(
            "metrics.exporter_not_running",
            format!("External node_exporter at {endpoint} did not answer /metrics on {node}."),
        )
    };
    let client =
        probe_client(Duration::from_secs(5), Duration::from_secs(5)).map_err(|_| unavailable())?;
    if !matches!(probe(&client, endpoint).await, Runtime::Running) {
        return Err(unavailable());
    }
    // Its record opens them again.
    drop(opened);
    if let Some(old) = &existing {
        selected.deployment.clone_from(&old.deployment);
    }
    let Some(old) = existing.as_ref().filter(|old| old.enabled) else {
        return publish(host, db, &selected).await;
    };
    replace(host, db, old, &mut selected).await
}

/// Puts `next`, which serves, in the place of `old`. Nothing of `old` goes before `next` lets its readers in and is on record.
async fn replace(
    host: &dyn Host,
    db: &Connection,
    old: &Exporters,
    next: &mut Exporters,
) -> HostResult<()> {
    if old.mode == ExporterMode::Host && next.mode != ExporterMode::Host {
        next.docker_available = true;
        // The host enrollment had succeeded, so its unit stops, also when only a repeat gets to it.
        next.caddy_metrics_port = (!old.gives_back()).then_some(CADDY_METRICS_PORT);
        next.native_cadvisor = old.native_cadvisor;
    }
    publish(host, db, next).await?;
    retire(host, db, old, next).await
}

/// Removes what only `old` runs, now that `next` is on record. When a step fails, `old` serves again and is the one on record: the
/// switch failed. Should `old` not come back, `next` stays on record, and a repeat or a disable finishes the removal.
async fn retire(
    host: &dyn Host,
    db: &Connection,
    old: &Exporters,
    next: &mut Exporters,
) -> HostResult<()> {
    let Err(error) = remove_former(host, db, old, next).await else {
        return Ok(());
    };
    if old.enabled && old.address == next.address {
        revive(host, db, old, next).await;
    }
    Err(error)
}

/// The steps of [`retire`]. The node exporter goes before cAdvisor, so a refusal of either finds cAdvisor running.
async fn remove_former(
    host: &dyn Host,
    db: &Connection,
    old: &Exporters,
    next: &mut Exporters,
) -> HostResult<()> {
    if old.mode == ExporterMode::Host && next.mode != ExporterMode::Host {
        if old.caddy_metrics_port.is_some() {
            host.metrics_caddy_configure(&old.node, None).await?;
        }
        host.metrics_exporter_remove(&old.node, unit_after(old))
            .await?;
        next.docker_available = false;
        next.caddy_metrics_port = None;
        store::select_exporters(db, next).await?;
    }
    if next.mode != ExporterMode::Docker {
        remove_process(host, old, Exporter::Node).await?;
    }
    if next.mode == ExporterMode::External {
        remove_process(host, old, Exporter::Cadvisor).await?;
    }
    if next.mode != ExporterMode::Host {
        remove_native_cadvisor(host, db, next).await?;
    }
    Ok(())
}

/// [`bring_back`] after a failure, which is the one to report.
async fn revive(host: &dyn Host, db: &Connection, old: &Exporters, next: &Exporters) {
    if let Err(why) = bring_back(host, db, old, next).await {
        tracing::warn!(node = %old.node, code = why.code, "a failed switch did not bring all of the earlier exporters back");
    }
}

/// Gets the exporters of `old` to serve again after a switch to `next` failed, and records them once its node exporter does.
async fn bring_back(
    host: &dyn Host,
    db: &Connection,
    old: &Exporters,
    next: &Exporters,
) -> HostResult<()> {
    let caddy_metrics = match (old.mode, old.caddy_metrics_port) {
        (ExporterMode::Host, Some(_)) => listener(scraper(host, db).await?),
        _ => None,
    };
    let endpoint = SocketAddrV4::new(old.address, old.port);
    let answers = async || -> HostResult<bool> {
        let client = probe_client(Duration::from_secs(5), Duration::from_secs(5))?;
        Ok(matches!(probe(&client, endpoint).await, Runtime::Running))
    };
    let mut listens = caddy_metrics.is_none();
    match old.mode {
        ExporterMode::Docker => restart_process(host, db, old, Exporter::Node).await?,
        ExporterMode::Host if !answers().await? => {
            let order = ExporterConverge {
                wireguard_ip: old.address,
                port: old.port,
                caddy_metrics,
                without_docker: false,
            };
            host.metrics_exporter_converge(&old.node, order).await?;
            verify_native_exporter(&old.node, endpoint).await?;
            listens = true;
        }
        ExporterMode::External if !answers().await? => {
            return Err(Refusal::conflict(
                "metrics.exporter_not_running",
                format!("External node_exporter at {endpoint} no longer answers."),
            ));
        }
        ExporterMode::Host | ExporterMode::External => {}
    }
    let mut kept = old.clone();
    if old.mode != ExporterMode::Host {
        // The native exporter that was to take over is there now.
        kept.docker_available = next.mode == ExporterMode::Host;
    }
    publish(host, db, &kept).await?;
    if old.mode == ExporterMode::Host
        && let Some(order) = native_order(old)
    {
        host.metrics_cadvisor_converge(&old.node, order).await??;
    }
    if old.mode != ExporterMode::External {
        restart_process(host, db, old, Exporter::Cadvisor).await?;
    }
    if !listens {
        host.metrics_caddy_configure(&old.node, caddy_metrics)
            .await?;
    }
    Ok(())
}

/// Gets the container of `exporter` to run again when a removal took it. One that was never made stays away, and a Docker that
/// does not answer removed nothing that the Hub knows of.
async fn restart_process(
    host: &dyn Host,
    db: &Connection,
    old: &Exporters,
    exporter: Exporter,
) -> HostResult<()> {
    let process = host.process(&old.node, &exporter.name(old)).await?;
    let runs = match &process {
        Some(process) if process.runtime_status.is_some() => host
            .docker_process_state(process)
            .await
            .map_or(true, |state| state.as_deref() == Some("running")),
        // In host mode cAdvisor is optional, and it goes last: without a Process there was none.
        Some(_) | None => old.mode == ExporterMode::Host,
    };
    if runs {
        return Ok(());
    }
    ensure_process(host, db, old, exporter, RunningProcess::Keep).await
}

async fn install_docker(
    host: &dyn Host,
    db: &Connection,
    node: &str,
    mut existing: Option<Exporters>,
    address: Ipv4Addr,
) -> HostResult<()> {
    finish_switch(host, db, existing.as_mut()).await?;
    let mut selected = placement(node, address, ExporterMode::Docker, DOCKER_PORT);
    selected.native_cadvisor = existing.as_ref().and_then(|old| old.native_cadvisor);
    // Both have to open before anything changes. Each one opens again right before its container starts ([`ensure_process`]).
    drop(open(host, db, &selected, &Exporter::ALL).await?);
    if let Some(old) = &existing {
        if old.address != address {
            store::reject_exporters(db, node).await?;
            uninstall(host, old).await?;
        }
        selected.deployment.clone_from(&old.deployment);
    } else {
        // Names the Processes for a retry or a disable. The exporters count once both run.
        let started = Exporters {
            enabled: false,
            ..selected.clone()
        };
        store::select_exporters(db, &started).await?;
    }
    for exporter in Exporter::ALL {
        ensure_process(host, db, &selected, exporter, RunningProcess::ReconcileSpec).await?;
    }
    // The native exporter has a port of its own, so it serves until its successors do.
    match &existing {
        Some(old) => replace(host, db, old, &mut selected).await,
        None => publish(host, db, &selected).await,
    }
}

/// Undoes an order to the node's exporter unit that a switch left, now or when it failed before: a unit that ran before Orbit took
/// it over, such as the external exporter itself, runs again as it was, and any other one stops.
async fn finish_switch(
    host: &dyn Host,
    db: &Connection,
    selected: Option<&mut Exporters>,
) -> HostResult<()> {
    let Some(selected) = selected.filter(|row| row.mode != ExporterMode::Host) else {
        return Ok(());
    };
    remove_native_cadvisor(host, db, selected).await?;
    if !selected.native() {
        return Ok(());
    }
    host.metrics_exporter_remove(&selected.node, unit_after(selected))
        .await?;
    selected.docker_available = false;
    selected.caddy_metrics_port = None;
    store::select_exporters(db, selected).await
}

pub(super) async fn scraper(host: &dyn Host, db: &Connection) -> HostResult<Option<Ipv4Addr>> {
    let Some(stack) = store::stack(db)
        .await?
        .filter(|stack| stack.readiness == Readiness::Ready)
    else {
        return Ok(None);
    };
    if stack::route(host, &stack)
        .await?
        .is_none_or(|route| route.status != "active")
    {
        return Ok(None);
    }
    Ok(host
        .node(&stack.node)
        .await?
        .and_then(|node| node.wireguard_address))
}

fn listener(scraper: Option<Ipv4Addr>) -> Option<CaddyMetricsListener> {
    scraper.map(|scraper| CaddyMetricsListener {
        scraper,
        port: CADDY_METRICS_PORT,
    })
}

async fn converge_host(
    host: &dyn Host,
    db: &Connection,
    facts: &NodeFacts,
    mut existing: Option<Exporters>,
    address: Ipv4Addr,
    port: u16,
    running_cadvisor: RunningProcess,
) -> HostResult<()> {
    let node = &facts.name;
    let mut selected = placement(node, address, ExporterMode::Host, port);
    if let Some(old) = &existing {
        selected.deployment.clone_from(&old.deployment);
        selected.native_cadvisor = old.native_cadvisor;
    }
    let caddy_metrics = if facts.serves_routes {
        listener(scraper(host, db).await?)
    } else {
        None
    };
    selected.caddy_metrics_port = caddy_metrics.map(|listener| listener.port);
    // Before anything changes. The order for the exporter checks it again.
    drop(open(host, db, &selected, &[Exporter::Node]).await?);
    // The order moves the node's exporter unit to `port`. The exporter on record can be that very unit, also an external one, so
    // cAdvisor runs before the order takes a working one away.
    let takes_over = existing.as_ref().is_some_and(|old| {
        let same = old.mode == ExporterMode::Host && old.port == port;
        old.enabled && old.address == address && !same
    });
    let asked = takes_over && facts.platform == "linux";
    let prepared = asked && host.docker_available(node).await?;
    if prepared {
        ensure_cadvisor(host, db, &selected, running_cadvisor).await?;
        if existing
            .as_ref()
            .is_some_and(|old| old.mode != ExporterMode::Docker)
        {
            // One that an earlier switch to Docker left.
            remove_process(host, &selected, Exporter::Node).await?;
        }
    }
    if asked && let Some(old) = &mut existing {
        // Where the order moves node_exporter to, nothing else can listen.
        let in_the_way = old.native_cadvisor_ports().any(|own| own == port);
        if hosts_instances(facts) && (in_the_way || !prepared) {
            ensure_native_cadvisor(host, db, &mut selected, old).await?;
        } else if in_the_way {
            remove_native_cadvisor(host, db, old).await?;
            selected.native_cadvisor = None;
        }
    }
    if let Some(old) = &existing
        && old.mode != ExporterMode::Host
    {
        // The order can fail half done, and its answer can be lost. Whoever comes next undoes it then.
        let begun = Exporters {
            docker_available: true,
            ..old.clone()
        };
        store::select_exporters(db, &begun).await?;
    }
    // A node that converges enrolls by itself, and tries again by itself. One that was asked for is known from here on, so a
    // disable removes what a failure leaves, and it stays disabled until somebody asks again.
    if running_cadvisor == RunningProcess::ReconcileSpec
        && existing
            .as_ref()
            .is_none_or(|old| old.mode == ExporterMode::Host && !old.enabled)
    {
        if let Some(old) = existing.as_ref().filter(|old| !old.gives_back()) {
            // Its disable may not have got to the node. What is left of that enrollment is no unit that somebody else runs.
            uninstall(host, old).await?;
            selected.native_cadvisor = None;
        }
        let begun = Exporters {
            enabled: false,
            docker_available: true,
            caddy_metrics_port: None,
            ..selected.clone()
        };
        store::select_exporters(db, &begun).await?;
    }
    let order = ExporterConverge {
        wireguard_ip: address,
        port,
        caddy_metrics,
        // Docker can answer by now. The agent refuses the order then, before it moves the unit.
        without_docker: asked && !prepared,
    };
    // No reader comes while a working exporter gives way: the one that is there was let in before.
    let publishing = if takes_over {
        let publishing = publishing(host).await?;
        let on: &[_] = if prepared {
            &Exporter::ALL
        } else {
            &[Exporter::Node]
        };
        let opened = open(host, db, &selected, on).await?;
        Some((publishing, opened))
    } else {
        None
    };
    let taken = async {
        let result = host.metrics_exporter_converge(node, order).await?;
        verify_native_exporter(node, SocketAddrV4::new(address, port)).await?;
        // What was settled before the order holds: nothing that can be refused comes after it.
        selected.docker_available = if asked {
            prepared
        } else {
            result.docker_available
        };
        selected.caddy_metrics_port = selected
            .caddy_metrics_port
            .filter(|_| result.caddy_metrics_configured);
        if selected.docker_available
            && !asked
            && existing.as_ref().is_some_and(|old| {
                old.address != address || (old.mode == ExporterMode::Host && !old.docker_available)
            })
        {
            remove_process(host, &selected, Exporter::Cadvisor).await?;
        }
        // Record the native listener before reconciling optional Docker workloads. A failed
        // Docker pull can be retried, and the native service can still be managed.
        if takes_over {
            record(host, db, &selected).await
        } else {
            publish(host, db, &selected).await
        }
    }
    .await;
    drop(publishing);
    if let Err(error) = taken {
        match existing {
            Some(mut old) if old.mode != ExporterMode::Host => {
                old.docker_available = true;
                if let Err(why) = finish_switch(host, db, Some(&mut old)).await {
                    tracing::warn!(
                        node,
                        code = why.code,
                        "the exporter unit waits for another try to undo a failed switch"
                    );
                }
            }
            Some(old) if takes_over => revive(host, db, &old, &selected).await,
            _ => {}
        }
        return Err(error);
    }
    if let Some(old) = &existing
        && prepared
    {
        retire(host, db, old, &mut selected).await?;
    }
    if facts.serves_routes {
        let current = listener(scraper(host, db).await?);
        if current != caddy_metrics {
            configure_listener(host, db, &mut selected, current).await?;
        }
    }
    if selected.docker_available {
        remove_process(host, &selected, Exporter::Node).await?;
        if !asked {
            ensure_cadvisor(host, db, &selected, running_cadvisor).await?;
        }
        // The one in Docker answers now.
        remove_native_cadvisor(host, db, &mut selected).await?;
    } else {
        if !hosts_instances(facts) {
            remove_native_cadvisor(host, db, &mut selected).await?;
        } else if !asked {
            let mut recorded = selected.clone();
            ensure_native_cadvisor(host, db, &mut selected, &mut recorded).await?;
        }
        for exporter in Exporter::ALL {
            if let Err(error) = remove_process(host, &selected, exporter).await {
                tracing::warn!(node, exporter = exporter.job(), %error, "could not remove stale metrics Process");
            }
        }
    }
    Ok(())
}

/// The order that gets the native cAdvisor of `placement` to run at its port, when it has one.
fn native_order(placement: &Exporters) -> Option<CadvisorConverge> {
    placement.native_cadvisor.map(|native| CadvisorConverge {
        wireguard_ip: placement.address,
        port: native.port,
    })
}

/// Gets the native cAdvisor of a node without Docker to run for `selected`, and notes it on `recorded`, the exporters on record.
/// From then on it is a scrape target in host mode, so one that does not come up shows as down.
async fn ensure_native_cadvisor(
    host: &dyn Host,
    db: &Connection,
    selected: &mut Exporters,
    recorded: &mut Exporters,
) -> HostResult<()> {
    stack::converge_prometheus(host, db).await?;
    let before = recorded.native_cadvisor;
    let port = native_cadvisor_port(Some(recorded), selected.port);
    // The record names both ports before the order goes out. Whatever becomes of the order or of the Hub, one of them is right.
    let ordered = NativeCadvisor {
        port,
        earlier: before.and_then(|native| native.ports().find(|own| *own != port)),
    };
    selected.native_cadvisor = Some(ordered);
    let _opened = open(host, db, selected, &[]).await?;
    note_native_cadvisor(db, recorded, Some(ordered)).await?;
    let Some(order) = native_order(selected) else {
        return Ok(());
    };
    let answer = host
        .metrics_cadvisor_converge(&selected.node, order)
        .await?;
    let settled = match &answer {
        Ok(()) => Some(NativeCadvisor {
            port,
            earlier: None,
        }),
        // The agent left the one from before as it was. One that does not know the order has none, and could not remove it.
        Err(error) if before.is_some() || error.code == "metrics.agent_upgrade_required" => before,
        Err(_) => Some(ordered),
    };
    selected.native_cadvisor = settled;
    note_native_cadvisor(db, recorded, settled).await?;
    answer
}

/// Puts `native` on record for `recorded`, the exporters on record.
async fn note_native_cadvisor(
    db: &Connection,
    recorded: &mut Exporters,
    native: Option<NativeCadvisor>,
) -> HostResult<()> {
    if recorded.native_cadvisor != native {
        recorded.native_cadvisor = native;
        store::select_exporters(db, recorded).await?;
    }
    Ok(())
}

/// Removes the native cAdvisor that `placement`, which is on record, may have.
async fn remove_native_cadvisor(
    host: &dyn Host,
    db: &Connection,
    placement: &mut Exporters,
) -> HostResult<()> {
    if placement.native_cadvisor.is_some() {
        host.metrics_cadvisor_remove(&placement.node).await?;
        note_native_cadvisor(db, placement, None).await?;
    }
    Ok(())
}

/// Opens the port of cAdvisor on a node with a native exporter, and gets it to run.
async fn ensure_cadvisor(
    host: &dyn Host,
    db: &Connection,
    selected: &Exporters,
    running: RunningProcess,
) -> HostResult<()> {
    drop(open(host, db, selected, &[Exporter::Cadvisor]).await?);
    ensure_process(host, db, selected, Exporter::Cadvisor, running).await
}

async fn configure_listener(
    host: &dyn Host,
    db: &Connection,
    selected: &mut Exporters,
    listener: Option<CaddyMetricsListener>,
) -> HostResult<()> {
    let _opened = match listener {
        Some(listener) => {
            let mut wanted = selected.clone();
            wanted.caddy_metrics_port = Some(listener.port);
            Some(open(host, db, &wanted, &[]).await?)
        }
        None => None,
    };
    let configured = host
        .metrics_caddy_configure(&selected.node, listener)
        .await?;
    selected.caddy_metrics_port = listener
        .filter(|_| configured)
        .map(|listener| listener.port);
    store::select_exporters(db, selected).await
}

pub(super) async fn refresh_listeners(
    host: &dyn Host,
    db: &Connection,
    scraper: Option<Ipv4Addr>,
) -> HostResult<()> {
    for row in store::exporters(db)
        .await?
        .into_iter()
        .filter(|row| row.enabled && row.mode == ExporterMode::Host)
    {
        let _lock = host.lock(SLUG, &format!("exporter:{}", row.node)).await?;
        let Some(mut selected) = store::node_exporters(db, &row.node)
            .await?
            .filter(|row| row.enabled && row.mode == ExporterMode::Host)
        else {
            continue;
        };
        let Some(facts) = host
            .node(&selected.node)
            .await?
            .filter(|facts| facts.online)
        else {
            continue;
        };
        let listener = if facts.serves_routes {
            listener(scraper)
        } else {
            None
        };
        if (listener.is_some() || selected.caddy_metrics_port.is_some())
            && let Err(error) = configure_listener(host, db, &mut selected, listener).await
        {
            tracing::warn!(node = %selected.node, %error, "could not refresh the Caddy metrics listener");
        }
    }
    Ok(())
}

fn native_exporter_available(facts: &NodeFacts) -> bool {
    facts.online && matches!(facts.platform.as_str(), "linux" | "macos")
}

pub(super) async fn auto_enroll(host: &dyn Host, node: &str) -> HostResult<()> {
    let db = host.database()?;
    let _lock = host.try_lock(SLUG, &format!("exporter:{node}"))?;
    let existing = store::node_exporters(&db, node).await?;
    if let Some(row) = existing
        .as_ref()
        .filter(|row| row.enabled && row.mode == ExporterMode::Docker)
    {
        return update_node_exporter(host, &db, row).await;
    }
    if existing
        .as_ref()
        .is_some_and(|row| !row.enabled || row.mode != ExporterMode::Host)
    {
        return Ok(());
    }
    let Some(facts) = host.node(node).await?.filter(native_exporter_available) else {
        return Ok(());
    };
    let Some(address) = facts.wireguard_address else {
        return Ok(());
    };
    if existing.is_none() && scraper(host, &db).await?.is_none() {
        return Ok(());
    }
    let port = existing.as_ref().map_or(NODE_EXPORTER_PORT, |row| row.port);
    converge_host(
        host,
        &db,
        &facts,
        existing,
        address,
        port,
        RunningProcess::Keep,
    )
    .await
}

async fn ensure_process(
    host: &dyn Host,
    db: &Connection,
    placement: &Exporters,
    exporter: Exporter,
    running: RunningProcess,
) -> HostResult<()> {
    let facts = host.node(&placement.node).await?;
    let reads = if facts.as_ref().is_some_and(hosts_instances) {
        CadvisorReads::Instances
    } else {
        CadvisorReads::Docker
    };
    let desired = exporter.spec(placement, reads);
    let needs_rule = matches!(exporter, Exporter::Cadvisor) && reads == CadvisorReads::Instances;
    // A native cAdvisor goes next. So this one has to read what that one does, and to serve by now.
    let takes_over = matches!(exporter, Exporter::Cadvisor) && placement.native_cadvisor.is_some();
    let answers = async || {
        if takes_over {
            verify_cadvisor(&placement.node, exporter.address(placement.address)).await
        } else {
            Ok(())
        }
    };
    let process = host
        .process(&placement.node, &exporter.name(placement))
        .await?;
    let runs = match &process {
        Some(process) if process.status == "active" => {
            host.docker_process_state(process).await?.as_deref() == Some("running")
        }
        _ => false,
    };
    if runs && running == RunningProcess::Keep && !takes_over {
        return Ok(());
    }
    if needs_rule {
        // Without the rule, Prometheus would take in every group inside the Instances.
        stack::converge_prometheus(host, db).await?;
    }
    if let Some(process) = process {
        if runs {
            let _opened = open(host, db, placement, &[exporter]).await?;
            if let Some(operation) = host.process_reconcile_docker(process.id, desired).await? {
                settled(host, operation).await?;
            }
            return answers().await;
        }
        settled(host, host.process_destroy(process.id).await?).await?;
    }
    let (started, opened) = {
        let _publishing = publishing(host).await?;
        let opened = open(host, db, placement, &[exporter]).await?;
        (host.process_create(desired).await?, opened)
    };
    settled(host, started).await?;
    drop(opened);
    if !is_registered(host, placement, exporter).await? {
        return Err(Refusal::conflict(
            "metrics.exporter_not_running",
            format!("{} did not start on {}.", exporter.job(), placement.node),
        ));
    }
    answers().await
}

/// Gives the `node_exporter` that runs in Docker the arguments of this release, such as the folder with what the agent measures. One that
/// does not run is somebody's choice or has a fault, and stays as it is.
async fn update_node_exporter(
    host: &dyn Host,
    db: &Connection,
    placement: &Exporters,
) -> HostResult<()> {
    let facts = host.node(&placement.node).await?;
    let here = facts
        .is_some_and(|facts| facts.online && facts.wireguard_address == Some(placement.address));
    if !here || !is_registered(host, placement, Exporter::Node).await? {
        return Ok(());
    }
    ensure_process(
        host,
        db,
        placement,
        Exporter::Node,
        RunningProcess::ReconcileSpec,
    )
    .await
}

async fn remove_process(
    host: &dyn Host,
    placement: &Exporters,
    exporter: Exporter,
) -> HostResult<()> {
    if let Some(process) = host
        .process(&placement.node, &exporter.name(placement))
        .await?
    {
        settled(host, host.process_destroy(process.id).await?).await?;
    }
    Ok(())
}

/// What becomes of the native exporter's unit when `placement` goes.
fn unit_after(placement: &Exporters) -> ExporterUnit {
    if placement.gives_back() {
        ExporterUnit::GiveBack
    } else {
        ExporterUnit::Stop
    }
}

/// Removes what Orbit runs for `placement`.
async fn uninstall(host: &dyn Host, placement: &Exporters) -> HostResult<()> {
    for exporter in Exporter::ALL.into_iter().rev() {
        remove_process(host, placement, exporter).await?;
    }
    if placement.native() {
        host.metrics_exporter_remove(&placement.node, unit_after(placement))
            .await?;
    }
    if placement.native_cadvisor.is_some() {
        host.metrics_cadvisor_remove(&placement.node).await?;
    }
    Ok(())
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Runtime {
    Running,
    Stopped,
    Failed,
    Pending,
    Missing,
    Unknown,
    Unreachable,
}

impl Runtime {
    pub(super) fn host_cadvisor(self) -> Self {
        match self {
            Self::Failed | Self::Pending => Self::Stopped,
            runtime => runtime,
        }
    }

    pub(super) fn host_probe(self) -> Self {
        match self {
            Self::Stopped => Self::Missing,
            Self::Unknown => Self::Unreachable,
            runtime => runtime,
        }
    }
}

async fn verify_native_exporter(node: &str, endpoint: SocketAddrV4) -> HostResult<()> {
    let window = Duration::from_secs(3);
    verify("Native node_exporter", b"", node, endpoint, window).await
}

/// cAdvisor listens once it has read every cgroup of the node.
async fn verify_cadvisor(node: &str, endpoint: SocketAddrV4) -> HostResult<()> {
    let window = Duration::from_secs(30);
    verify("cAdvisor", CADVISOR_METRIC, node, endpoint, window).await
}

async fn verify(
    what: &str,
    metric: &'static [u8],
    node: &str,
    endpoint: SocketAddrV4,
    startup_window: Duration,
) -> HostResult<()> {
    let client = probe_client(startup_window, startup_window)?;
    // The service manager can acknowledge startup before the listener is ready.
    tokio::time::timeout(startup_window, async {
        let mut retries = tokio::time::interval(Duration::from_millis(250));
        retries.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            retries.tick().await;
            if matches!(probe_for(&client, endpoint, metric).await, Runtime::Running) {
                break;
            }
        }
    })
    .await
    .map_err(|_| {
        Refusal::conflict(
            "metrics.exporter_not_running",
            format!("{what} at {endpoint} did not answer /metrics on {node}."),
        )
    })
}

/// `idle` bounds the connection and each read, `total` the whole probe including its body.
pub(super) fn probe_client(idle: Duration, total: Duration) -> HostResult<Client> {
    orbit_http::hardened_client(idle, idle)
        .timeout(total)
        .build()
        .map_err(|_| {
            Refusal::new(
                500,
                "metrics.probe_failed",
                "The Hub could not prepare the exporter probe.",
            )
        })
}

pub(super) async fn probe(client: &Client, endpoint: SocketAddrV4) -> Runtime {
    probe_for(client, endpoint, b"").await
}

/// [`probe`], where anything but a cAdvisor counts as none.
pub(super) async fn probe_cadvisor(client: &Client, endpoint: SocketAddrV4) -> Runtime {
    probe_for(client, endpoint, CADVISOR_METRIC).await
}

/// Whether metrics with `metric` among them answer at `endpoint`.
async fn probe_for(client: &Client, endpoint: SocketAddrV4, metric: &'static [u8]) -> Runtime {
    match client
        .get(format!("http://{endpoint}/metrics"))
        .send()
        .await
    {
        Ok(response) => {
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .map(str::trim);
            if response.status() == StatusCode::OK
                && content_type.is_some_and(|media_type| {
                    media_type.eq_ignore_ascii_case("text/plain")
                        || media_type.eq_ignore_ascii_case("application/openmetrics-text")
                })
            {
                drain(response, metric).await
            } else {
                Runtime::Stopped
            }
        }
        Err(error) if error.is_connect() && !error.is_timeout() => {
            let mut source = error.source();
            while let Some(cause) = source {
                if cause
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::ConnectionRefused)
                {
                    return Runtime::Stopped;
                }
                source = cause.source();
            }
            Runtime::Unknown
        }
        Err(_) => Runtime::Unknown,
    }
}

/// Reads a metrics body to its end without keeping it. Hanging up earlier makes `node_exporter` log a broken pipe
/// for every metric it still has to write. Metrics without `metric` are those of another exporter.
async fn drain(mut response: reqwest::Response, metric: &'static [u8]) -> Runtime {
    let mut read = 0;
    let mut found = metric.is_empty();
    // The end of what was read, which can hold the start of the metric.
    let mut tail = Vec::new();
    while read < PROBE_BODY_LIMIT {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                read += chunk.len();
                if !found {
                    tail.extend_from_slice(&chunk);
                    found = tail.windows(metric.len()).any(|part| part == metric);
                    tail.drain(..tail.len().saturating_sub(metric.len()));
                }
            }
            Ok(None) => break,
            Err(_) => return Runtime::Unknown,
        }
    }
    if found {
        Runtime::Running
    } else {
        Runtime::Stopped
    }
}

pub(super) async fn runtime(
    host: &dyn Host,
    node: &str,
    name: &str,
    facts: Option<&NodeFacts>,
) -> HostResult<Runtime> {
    let Some(process) = host.process(node, name).await? else {
        return Ok(Runtime::Missing);
    };
    Ok(match process.status.as_str() {
        "failed" => Runtime::Failed,
        "active" if facts.is_some_and(|node| node.online) => {
            match host.docker_process_state(&process).await {
                Ok(Some(state)) if state == "running" => Runtime::Running,
                Ok(Some(_)) => Runtime::Stopped,
                Ok(None) => Runtime::Missing,
                Err(_) => Runtime::Unknown,
            }
        }
        "active" => Runtime::Unknown,
        _ => Runtime::Pending,
    })
}

/// Whether the container of `exporter` ran when the Hub last heard of it, also when a later change to it failed. Prometheus says
/// itself whether it still answers.
pub(super) async fn is_registered(
    host: &dyn Host,
    placement: &Exporters,
    exporter: Exporter,
) -> HostResult<bool> {
    Ok(host
        .process(&placement.node, &exporter.name(placement))
        .await?
        .is_some_and(|process| process.runtime_status.as_deref() == Some("running")))
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Read as _, Write as _},
        net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
        thread::{self, JoinHandle},
        time::Duration,
    };

    use orbit_extension::{CadvisorReads, HostInspection};

    use super::{
        CADVISOR_PORT, DOCKER_PORT, EnableBody, Exporter, ExporterMode, Exporters,
        NODE_EXPORTER_PORT, NativeCadvisor, PROBE_BODY_LIMIT, Runtime, native_cadvisor_port,
        placement, probe, probe_cadvisor, probe_client,
    };

    const CHUNK: [u8; 16 * 1024] = [b'#'; 16 * 1024];

    /// Answers one request with `head`, then lets `body` write the rest.
    fn serve_once<T: Send + 'static>(
        head: &'static str,
        body: impl FnOnce(TcpStream) -> T + Send + 'static,
    ) -> (SocketAddrV4, JoinHandle<T>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!("bound to IPv4")
        };
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            assert!(request.starts_with(b"GET /metrics "));
            write!(stream, "HTTP/1.1 {head}\r\nConnection: close\r\n\r\n").unwrap();
            body(stream)
        });
        (address, server)
    }

    async fn probe_once(endpoint: SocketAddrV4) -> Runtime {
        let timeout = Duration::from_secs(30);
        probe(&probe_client(timeout, timeout).unwrap(), endpoint).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn probe_reads_the_metrics_body_to_its_end() {
        let (endpoint, server) = serve_once(
            "200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nTransfer-Encoding: chunked",
            |mut stream| -> io::Result<usize> {
                for _ in 0..64 {
                    write!(stream, "{:x}\r\n", CHUNK.len())?;
                    stream.write_all(&CHUNK)?;
                    stream.write_all(b"\r\n")?;
                    // A client that hangs up after the headers is gone before the next chunk.
                    thread::sleep(Duration::from_millis(1));
                }
                stream.write_all(b"0\r\n\r\n")?;
                // A clean close reads as zero bytes; one with unread data resets the connection.
                stream.read(&mut [0])
            },
        );
        assert!(matches!(probe_once(endpoint).await, Runtime::Running));
        assert_eq!(server.join().unwrap().unwrap(), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn probe_stops_reading_an_oversized_body_at_the_limit() {
        let (endpoint, server) = serve_once("200 OK\r\nContent-Type: text/plain", |mut stream| {
            let mut written = 0;
            while written < 8 * PROBE_BODY_LIMIT && stream.write_all(&CHUNK).is_ok() {
                written += CHUNK.len();
            }
            written
        });
        assert!(matches!(probe_once(endpoint).await, Runtime::Running));
        let written = server.join().unwrap();
        assert!(
            (PROBE_BODY_LIMIT..8 * PROBE_BODY_LIMIT).contains(&written),
            "{written}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn probe_refuses_other_responses_and_truncated_metrics() {
        for head in [
            "200 OK\r\nContent-Type: text/html\r\nContent-Length: 0",
            "200 OK\r\nContent-Length: 0",
            "503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: 0",
        ] {
            let (endpoint, server) = serve_once(head, drop);
            assert!(
                matches!(probe_once(endpoint).await, Runtime::Stopped),
                "{head}"
            );
            server.join().unwrap();
        }
        let (endpoint, server) = serve_once(
            "200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100",
            |mut stream| stream.write_all(b"up 1\n").unwrap(),
        );
        assert!(matches!(probe_once(endpoint).await, Runtime::Unknown));
        server.join().unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_cadvisor_passes_for_one() {
        const HEAD: &str = "200 OK\r\nContent-Type: text/plain";
        async fn asked(parts: &'static [&'static str]) -> Runtime {
            let (endpoint, server) = serve_once(HEAD, move |mut stream| {
                for part in parts {
                    stream.write_all(part.as_bytes()).unwrap();
                    stream.flush().unwrap();
                    thread::sleep(Duration::from_millis(20));
                }
            });
            let timeout = Duration::from_secs(30);
            let client = probe_client(timeout, timeout).unwrap();
            let runtime = probe_cadvisor(&client, endpoint).await;
            server.join().unwrap();
            runtime
        }
        // The name can arrive in two pieces.
        assert!(matches!(
            asked(&["# HELP cadvisor_ver", "sion_info A metric\n", "more 1\n"]).await,
            Runtime::Running
        ));
        assert!(matches!(
            asked(&["node_exporter_build_info 1\n", "node_cpu 1\n"]).await,
            Runtime::Stopped
        ));
    }

    #[test]
    fn a_native_cadvisor_keeps_clear_of_node_exporter() {
        let on = |port, native: Option<u16>| Exporters {
            native_cadvisor: native.map(|port| NativeCadvisor {
                port,
                earlier: None,
            }),
            ..placement("node", Ipv4Addr::LOCALHOST, ExporterMode::Host, port)
        };
        for (existing, port, native) in [
            (None, 9100, 19104),
            (None, 19104, 19105),
            (Some(on(19104, None)), 19104, 19105),
            // node_exporter listens on its earlier port until it moves.
            (Some(on(19104, None)), 9100, 19105),
            (Some(on(19104, None)), 19105, 19106),
            // One that runs stays, unless node_exporter comes to its port.
            (Some(on(9100, Some(19105))), 19104, 19105),
            (Some(on(9100, Some(19104))), 19104, 19105),
        ] {
            assert_eq!(native_cadvisor_port(existing.as_ref(), port), native);
        }
    }

    #[test]
    fn enable_body_defaults_to_host_and_accepts_explicit_legacy_modes() {
        for body in ["", " \r\n\t", "{}"] {
            assert_eq!(
                EnableBody::parse(body.as_bytes()).unwrap(),
                (ExporterMode::Host, NODE_EXPORTER_PORT),
            );
        }
        assert_eq!(
            EnableBody::parse(br#"{"mode":"docker"}"#).unwrap(),
            (ExporterMode::Docker, DOCKER_PORT),
        );
        assert_eq!(
            EnableBody::parse(br#"{"mode":"external"}"#).unwrap(),
            (ExporterMode::External, NODE_EXPORTER_PORT),
        );
        // Any port that no container of Orbit has can be node_exporter's.
        assert_eq!(
            EnableBody::parse(br#"{"port":19104}"#).unwrap(),
            (ExporterMode::Host, 19104),
        );
        for body in [
            "{",
            "[]",
            "null",
            r#"{"mode":"external","port":65536}"#,
            r#"{"mode":"host","port":19101}"#,
        ] {
            assert!(EnableBody::parse(body.as_bytes()).is_err(), "{body}");
        }
    }

    #[test]
    fn cadvisor_spec_targets_assigned_private_healthz_while_node_exporter_is_unchanged() {
        let placement = Exporters {
            node: "services".into(),
            deployment: "fixture".into(),
            address: Ipv4Addr::new(10, 44, 0, 3),
            enabled: true,
            mode: ExporterMode::Host,
            port: NODE_EXPORTER_PORT,
            docker_available: true,
            caddy_metrics_port: None,
            native_cadvisor: None,
        };
        let node = Exporter::Node.spec(&placement, CadvisorReads::Docker);
        let node = node.startup.and_then(|startup| startup.command).unwrap();
        // What the agent measures itself is in files that only this option has the exporter read.
        assert!(
            node.contains(
                &"--collector.textfile.directory=/rootfs/var/lib/prometheus/node-exporter"
                    .to_owned()
            ),
            "{node:?}"
        );
        let cadvisor = Exporter::Cadvisor.spec(&placement, CadvisorReads::Docker);
        assert_eq!(
            cadvisor.image,
            "ghcr.io/google/cadvisor@sha256:763aecf1c32c2be8a1a75f9abfc2fc461005c9dbbaa39cb356b354aac1296dbe"
        );
        assert_eq!(cadvisor.ports, []);
        assert!(cadvisor.health_check.is_none());
        // Every path is only read. Docker's containers are found through its socket and containerd's.
        assert_eq!(
            cadvisor
                .volumes
                .iter()
                .map(|volume| (volume.source.as_str(), volume.read_only))
                .collect::<Vec<_>>(),
            [
                ("/sys", true),
                ("/var/run/docker.sock", true),
                ("/var/lib/docker", true),
                ("/run/containerd", true),
            ]
        );
        let startup = cadvisor.startup.expect("cadvisor startup");
        assert!(startup.host_network);
        assert_eq!(startup.host_inspection, Some(HostInspection::Cgroups));
        assert_eq!(
            startup.command.as_deref(),
            Some(
                [
                    "--listen_ip=10.44.0.3".to_owned(),
                    format!("--port={CADVISOR_PORT}"),
                    "--enable_metrics=cpu,memory".to_owned(),
                    "--store_container_labels=false".to_owned(),
                    "--docker_only=true".to_owned(),
                ]
                .as_slice()
            )
        );
        assert_eq!(
            startup.healthcheck_command,
            Some(vec![
                "wget".into(),
                "-q".into(),
                "-O".into(),
                "/dev/null".into(),
                format!("http://10.44.0.3:{CADVISOR_PORT}/healthz"),
            ])
        );
        assert!(startup.valid_healthcheck());

        let relocated = Exporters {
            address: Ipv4Addr::new(10, 44, 0, 99),
            ..placement
        };
        assert_eq!(
            Exporter::Cadvisor
                .spec(&relocated, CadvisorReads::Docker)
                .startup
                .unwrap()
                .healthcheck_command,
            Some(vec![
                "wget".into(),
                "-q".into(),
                "-O".into(),
                "/dev/null".into(),
                format!("http://10.44.0.99:{CADVISOR_PORT}/healthz"),
            ])
        );

        // A node that hosts Instances has them read too. That is the only difference.
        let mut instances = Exporter::Cadvisor
            .spec(&relocated, CadvisorReads::Instances)
            .startup
            .unwrap();
        assert_eq!(
            instances.command.as_mut().unwrap().pop().as_deref(),
            Some("--raw_cgroup_prefix_whitelist=/lxc.payload.")
        );
        assert_eq!(
            Some(instances),
            Exporter::Cadvisor
                .spec(&relocated, CadvisorReads::Docker)
                .startup
        );

        let node = Exporter::Node.spec(&relocated, CadvisorReads::Instances);
        assert_eq!(node.startup.unwrap().healthcheck_command, None);
    }
}
