//! Which nodes Prometheus keeps the Instances of as a whole, and the configuration that says so.
//!
//! A node takes that rule when its cAdvisor is asked for, and no other node changes with it. The record of the nodes that did is
//! what a Prometheus is made with, what a running one loads, and what its Process keeps.

use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
};

use laravel::db::Connection;
use orbit_extension::{Host, HostLock, HostResult, ProcessFacts, Refusal};

use crate::{
    SLUG,
    exporters::Exporter,
    store::{self, Exporters, Stack},
    workload::Workload,
};

/// Held while a configuration is computed from the record and given to Prometheus, so two nodes that take the rule at once both
/// keep it.
const RULE: &str = "scrape-rule";

pub(super) async fn lock(host: &dyn Host) -> HostResult<HostLock> {
    host.lock(SLUG, RULE).await
}

/// The addresses of the cAdvisors whose Instances Prometheus keeps as a whole.
pub(super) async fn targets(db: &Connection) -> HostResult<BTreeSet<SocketAddrV4>> {
    let nodes = store::whole_instances(db).await?;
    Ok(nodes.into_iter().map(target).collect())
}

fn target(address: Ipv4Addr) -> SocketAddrV4 {
    Exporter::Cadvisor.address(address)
}

/// Has Prometheus keep the Instances of the node of `placement` as a whole. A cAdvisor that reports what runs inside them comes
/// after it. When Prometheus refuses, nothing changes for any node.
pub(super) async fn take(
    host: &dyn Host,
    db: &Connection,
    placement: &Exporters,
) -> HostResult<()> {
    let _rule = lock(host).await?;
    if let Some(stack) = store::stack(db).await? {
        // One that is still to come is made, or loads right after, with what is on record by then.
        let made = prometheus(host, &stack).await?;
        if let Some(process) = made.filter(|process| process.runtime_status.is_some()) {
            let mut targets = targets(db).await?;
            targets.insert(target(placement.address));
            load(host, &stack, &process, &targets).await?;
        }
    }
    store::take_whole_instances(db, placement).await
}

/// Gets a running Prometheus to load what is on record.
pub(super) async fn refresh(host: &dyn Host, db: &Connection, stack: &Stack) -> HostResult<()> {
    let _rule = lock(host).await?;
    if let Some(process) = prometheus(host, stack).await?.filter(Workload::running) {
        load(host, stack, &process, &targets(db).await?).await?;
    }
    Ok(())
}

async fn load(
    host: &dyn Host,
    stack: &Stack,
    process: &ProcessFacts,
    targets: &BTreeSet<SocketAddrV4>,
) -> HostResult<()> {
    let config = Workload::prometheus_configure(process, hub(host)?, targets)?;
    host.metrics_prometheus_configure(&stack.node, config).await
}

async fn prometheus(host: &dyn Host, stack: &Stack) -> HostResult<Option<ProcessFacts>> {
    host.process(&stack.node, &Workload::Prometheus.name(stack))
        .await
}

fn hub(host: &dyn Host) -> HostResult<SocketAddr> {
    host.node_http_address().ok_or_else(|| {
        Refusal::conflict(
            "metrics.discovery_unavailable",
            "Configure the Hub's WireGuard HTTP address.",
        )
    })
}
