use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddrV4},
};

use axum::{extract::Path, response::Response};
use laravel::{container::Inject, db::Connection};
use orbit_extension::{
    DockerProcess, DockerRestart, DockerStartup, DockerVolume, HOST_ROOT, Host, HostInspection,
    HostResult, NodeFacts, Refusal, StartProcess,
};
use serde::Serialize;
use uuid::Uuid;

use crate::{
    SLUG,
    stack::settled,
    store::{self, Exporters},
    workload::Workload,
};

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
                Self::Node => 19100,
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

pub(super) async fn enable(
    host: Inject<dyn Host>,
    Path(node): Path<String>,
) -> HostResult<Response> {
    let lock = host.try_lock(SLUG, &format!("exporter:{node}"))?;
    let facts = host.node(&node).await?.ok_or_else(|| not_found(&node))?;
    let address = facts
        .wireguard_address
        .filter(|_| facts.online && facts.platform == "linux")
        .ok_or_else(|| {
            Refusal::conflict(
                "metrics.node_unavailable",
                "Select an online Linux node with Docker and a WireGuard address.",
            )
        })?;
    let db = host.database()?;
    let job_host = host.clone();
    host.start_operation(
        "metrics.exporter_enable",
        lock,
        Box::pin(async move { install(&*job_host, &db, node, address).await }),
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
    node: String,
    address: Ipv4Addr,
) -> HostResult<()> {
    let mut placement = store::node_exporters(db, &node)
        .await?
        .unwrap_or_else(|| Exporters {
            node,
            deployment: Uuid::new_v4().simple().to_string(),
            address,
            enabled: true,
        });
    if placement.address != address {
        store::reject_exporters(db, &placement.node).await?;
        uninstall(host, &placement).await?;
        placement.address = address;
    }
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
