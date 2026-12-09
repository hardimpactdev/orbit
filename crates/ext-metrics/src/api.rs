use axum::{Extension, Json, extract::rejection::JsonRejection, http::header, response::Response};
use laravel::container::Inject;
use orbit_extension::{Caller, Host, HostResult, Refusal};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{SLUG, stack, store, workload::Workload};

const LOCK: &str = "stack";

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
pub(super) struct TargetGroup {
    targets: [String; 1],
    labels: Labels,
}

#[derive(Serialize)]
struct Labels {
    job: &'static str,
    node: String,
}

pub(super) async fn discovery(
    host: Inject<dyn Host>,
    caller: Option<Extension<Caller>>,
) -> HostResult<(
    [(header::HeaderName, &'static str); 1],
    Json<Vec<TargetGroup>>,
)> {
    let mut groups = Vec::new();
    if let Some(placement) = store::stack(&host.database()?).await? {
        if caller.as_ref().and_then(|caller| caller.node()) != Some(placement.node.as_str()) {
            return Err(Refusal::new(
                403,
                "metrics.scraper_required",
                "The Metrics node is the only peer that can read scrape targets.",
            ));
        }
        for workload in Workload::ALL {
            let process = host
                .process(&placement.node, &workload.name(&placement))
                .await?;
            if process.as_ref().is_some_and(Workload::running) {
                groups.push(TargetGroup {
                    targets: [workload.address()],
                    labels: Labels {
                        job: workload.slug(),
                        node: placement.node.clone(),
                    },
                });
            }
        }
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(groups)))
}
