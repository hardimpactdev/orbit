use std::{
    collections::BTreeMap,
    error::Error,
    io,
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};

use axum::{body::Bytes, extract::Path, response::Response};
use laravel::{container::Inject, db::Connection};
use orbit_extension::{
    DockerProcess, DockerRestart, DockerStartup, DockerVolume, HOST_ROOT, Host, HostInspection,
    HostResult, NodeFacts, Refusal, StartProcess,
};
use reqwest::{Client, StatusCode, header, redirect::Policy};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    SLUG,
    stack::settled,
    store::{self, ExporterMode, Exporters},
    workload::Workload,
};

const DOCKER_PORT: u16 = 19100;
const EXTERNAL_PORT: u16 = 9100;

#[derive(Clone, Copy)]
pub(super) enum Exporter {
    Node,
    Cadvisor,
}

impl Exporter {
    pub(super) const ALL: [Self; 2] = [Self::Node, Self::Cadvisor];

    pub(super) fn job(self) -> &'static str {
        match self {
            Self::Node => "node_exporter",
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
                Self::Cadvisor => 19102,
            },
        )
    }

    fn spec(self, placement: &Exporters) -> DockerProcess {
        let address = self.address(placement.address);
        let (image, command, inspection, volumes) = match self {
            Self::Node => (
                "prom/node-exporter@sha256:3ac34ce007accad95afed72149e0d2b927b7e42fd1c866149b945b84737c62c3",
                vec![
                    format!("--path.rootfs={HOST_ROOT}"),
                    format!("--web.listen-address={address}"),
                ],
                HostInspection::Filesystem,
                vec![],
            ),
            Self::Cadvisor => (
                "ghcr.io/google/cadvisor@sha256:763aecf1c32c2be8a1a75f9abfc2fc461005c9dbbaa39cb356b354aac1296dbe",
                vec![
                    format!("--listen_ip={}", address.ip()),
                    format!("--port={}", address.port()),
                    "--enable_metrics=cpu,memory".into(),
                    "--store_container_labels=false".into(),
                ],
                HostInspection::Cgroups,
                ["/sys", "/var/run/docker.sock", "/var/lib/docker"]
                    .into_iter()
                    .map(|path| DockerVolume {
                        source: path.into(),
                        target: path.into(),
                        read_only: true,
                    })
                    .collect(),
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
        let mode = input.mode.unwrap_or(ExporterMode::Docker);
        let port = match (mode, input.port) {
            (_, Some(0)) => return Err(invalid("The exporter port must be between 1 and 65535.")),
            (ExporterMode::Docker, Some(_)) => {
                return Err(invalid("A custom port requires external mode."));
            }
            (ExporterMode::Docker, None) => DOCKER_PORT,
            (ExporterMode::External, port) => port.unwrap_or(EXTERNAL_PORT),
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
        ExporterMode::Docker => "Select an online Linux node with Docker and a WireGuard address.",
        ExporterMode::External => "Select a node with a WireGuard address.",
    };
    let address = facts
        .wireguard_address
        .filter(|_| mode == ExporterMode::External || (facts.online && facts.platform == "linux"))
        .ok_or_else(|| Refusal::conflict("metrics.node_unavailable", unavailable))?;
    let db = host.database()?;
    let job_host = host.clone();
    host.start_operation(
        "metrics.exporter_enable",
        lock,
        Box::pin(async move {
            let existing = store::node_exporters(&db, &node).await?;
            let had_placement = existing.is_some();
            let mut placement = existing.unwrap_or_else(|| Exporters {
                node,
                deployment: Uuid::new_v4().simple().to_string(),
                address,
                enabled: true,
                mode,
                port,
            });
            match mode {
                ExporterMode::External => {
                    let endpoint = SocketAddrV4::new(address, port);
                    let unavailable = || {
                        Refusal::conflict(
                            "metrics.exporter_not_running",
                            format!(
                                "External node_exporter at {endpoint} did not answer /metrics on {}.",
                                placement.node
                            ),
                        )
                    };
                    let client = probe_client(Duration::from_secs(5)).map_err(|_| unavailable())?;
                    if !matches!(probe(&client, endpoint).await, Runtime::Running) {
                        return Err(unavailable());
                    }
                    if had_placement {
                        uninstall(&*job_host, &placement).await?;
                    }
                    placement.address = address;
                    placement.mode = mode;
                    placement.port = port;
                    store::select_exporters(&db, &placement).await
                }
                ExporterMode::Docker => install(&*job_host, &db, placement, address).await,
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
                store::remove_exporters(&db, &node).await?;
            }
            Ok(())
        }),
    )
    .await
}

fn not_found(node: &str) -> Refusal {
    Refusal::new(404, "not_found", format!("Node {node} not found."))
}

async fn install(
    host: &dyn Host,
    db: &Connection,
    mut placement: Exporters,
    address: Ipv4Addr,
) -> HostResult<()> {
    if placement.address != address {
        store::reject_exporters(db, &placement.node).await?;
        uninstall(host, &placement).await?;
        placement.address = address;
    }
    placement.mode = ExporterMode::Docker;
    placement.port = DOCKER_PORT;
    store::select_exporters(db, &placement).await?;
    for exporter in Exporter::ALL {
        if let Some(process) = host
            .process(&placement.node, &exporter.name(&placement))
            .await?
        {
            if process.status == "active"
                && host.docker_process_state(&process).await?.as_deref() == Some("running")
            {
                continue;
            }
            settled(host, host.process_destroy(process.id).await?).await?;
        }
        settled(host, host.process_create(exporter.spec(&placement)).await?).await?;
        if !is_registered(host, &placement, exporter).await? {
            return Err(Refusal::conflict(
                "metrics.exporter_not_running",
                format!("{} did not start on {}.", exporter.job(), placement.node),
            ));
        }
    }
    Ok(())
}

async fn uninstall(host: &dyn Host, placement: &Exporters) -> HostResult<()> {
    for exporter in Exporter::ALL.into_iter().rev() {
        if let Some(process) = host
            .process(&placement.node, &exporter.name(placement))
            .await?
        {
            settled(host, host.process_destroy(process.id).await?).await?;
        }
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
}

pub(super) fn probe_client(timeout: Duration) -> HostResult<Client> {
    Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|_| {
            Refusal::new(
                500,
                "metrics.probe_failed",
                "The Gateway could not prepare the exporter probe.",
            )
        })
}

pub(super) async fn probe(client: &Client, endpoint: SocketAddrV4) -> Runtime {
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
                Runtime::Running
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

pub(super) async fn is_registered(
    host: &dyn Host,
    placement: &Exporters,
    exporter: Exporter,
) -> HostResult<bool> {
    Ok(host
        .process(&placement.node, &exporter.name(placement))
        .await?
        .as_ref()
        .is_some_and(Workload::running))
}

#[cfg(test)]
mod tests {
    use super::{DOCKER_PORT, EXTERNAL_PORT, EnableBody, ExporterMode};

    #[test]
    fn enable_body_accepts_legacy_requests_and_defaults_the_external_port() {
        for body in ["", " \r\n\t", "{}", r#"{"mode":"docker"}"#] {
            assert_eq!(
                EnableBody::parse(body.as_bytes()).unwrap(),
                (ExporterMode::Docker, DOCKER_PORT),
            );
        }
        assert_eq!(
            EnableBody::parse(br#"{"mode":"external"}"#).unwrap(),
            (ExporterMode::External, EXTERNAL_PORT),
        );
        for body in ["{", "[]", "null", r#"{"mode":"external","port":65536}"#] {
            assert!(EnableBody::parse(body.as_bytes()).is_err(), "{body}");
        }
    }
}
