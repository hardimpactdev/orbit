//! Publicly trusted certificates of private Routes: `route:certificate:set`, and the timer that renews them.
//!
//! The Hub orders a certificate ([`crate::acme`]) and sends it to the node that answers the Route's clients: the Router of an
//! active Cluster, else the serving node. That node's Caddy presents it for the one domain. The Route stays private, and its
//! upstream, its visitors and a Router's way to the serving node stay as they are.
//!
//! An attempt ends with a proof: the answering node opens TLS to itself as a client would, trusts only public authorities, and
//! has to get the very certificate. Until then the node goes on with the one before, which also comes back when a step fails.

use std::collections::HashSet;
use std::time::Duration;

use axum::{
    Json,
    extract::{Path, rejection::JsonRejection},
    response::Response,
};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::container::Inject;
use orbit_hub_core::acme;
use orbit_hub_core::db::{
    certificates::{self, Stored},
    clusters,
};
use orbit_hub_core::operations::cluster_routes::RouteChanges;
use orbit_proto::action;
use orbit_proto::cluster::{Probe, ProbeReport, Probes, Trust};
use orbit_proto::pki::PublicCertificate;
use serde::Deserialize;
use serde_json::json;

use super::{
    assert_user_managed, converge_step, db_err, ensure_route_free, find, kind, rdb, require_active,
    route_key, serving_node,
};
use crate::AppState;
use crate::api::{ApiError, ApiResult, accepted, transaction};
use crate::db::{self, routes::Route};
use crate::operations::{self, JobError, JobResult};

const UNSUPPORTED: &str = "route.certificate_unsupported";

/// The HTTPS port at which clients reach a private name.
const CLIENT_HTTPS_PORT: u16 = 443;

/// How long the Hub waits after a failed attempt. It starts with a third of the lifetime left, so there are many more.
const RETRY: TimeDelta = TimeDelta::hours(6);
/// How long it waits for a Route, or a Cluster, that another Operation changes.
const BUSY: TimeDelta = TimeDelta::minutes(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Issuer {
    /// The node's authority under the Fleet Root CA, the default.
    Orbit,
    LetsEncrypt,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SetBody {
    issuer: Issuer,
}

pub(super) async fn set(
    state: Inject<AppState>,
    Path(id): Path<String>,
    body: Result<Json<SetBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(SetBody { issuer }) = body?;
    let public = issuer == Issuer::LetsEncrypt;
    let (route, op) = transaction(async || {
        let route = find(&id).await?;
        assert_user_managed(&route)?;
        require_active(&route)?;
        if public {
            require_eligible(&route).await?;
        }
        let answering = answering(&route)
            .await?
            .ok_or_else(|| ApiError::conflict("cluster.router_busy", "The Cluster is changing."))?;
        for node in [&route.node, &answering] {
            serving_or_router(&state, node, &route.node).await?;
        }
        ensure_route_free(&state, route.id)?;
        let issuer = if public {
            certificates::LETS_ENCRYPT
        } else {
            "orbit"
        };
        let input = json!({"route_id": route.id, "domain": route.domain, "issuer": issuer});
        let op = operations::record(&route.node, kind::CERTIFICATE_SET, input).await?;
        Ok((route, op))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        // An order, a send and a Cluster's settling nest deep: their state stays off the stack.
        let done = if public {
            Box::pin(present(&s, &route)).await
        } else {
            Box::pin(withdraw(&s, &route)).await
        };
        certificates::changed();
        done
    });
    Ok(accepted(op))
}

/// Only a proxy of one private name takes a public certificate, and only with a zone in which the Hub can prove that name.
async fn require_eligible(route: &Route) -> ApiResult<()> {
    if route.publication != "private" || route.instance_id.is_some() || route.upstream.is_none() {
        return Err(ApiError::conflict(
            UNSUPPORTED,
            "Only a private custom proxy Route can have a public certificate.",
        ));
    }
    if certificates::zone_of(&route.domain).await?.is_none() {
        return Err(ApiError::conflict(
            acme::ZONE_MISSING,
            format!(
                "No authorized DNS zone covers {}. Add it with acme:zone:set first.",
                route.domain
            ),
        ));
    }
    Ok(())
}

/// The serving node runs Caddy for its roles, and a Router for its Cluster. Both have to be online.
async fn serving_or_router(state: &AppState, node: &str, serving: &str) -> ApiResult<()> {
    if node == serving {
        return serving_node(state, node).await.map(drop);
    }
    let router = db::get_node(node)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("node {node} not found")))?;
    crate::api::require_online_at_request(state, &router, || {
        ApiError::conflict(
            "route.executor_unavailable",
            format!("the Cluster Router {node} is offline"),
        )
    })
}

/// The node that answers the Route's clients. None while its Cluster changes.
async fn answering(route: &Route) -> db::Result<Option<String>> {
    let cluster = clusters::for_member(&route.node).await?;
    let changing = match &cluster {
        Some(cluster) => clusters::router_busy(cluster.id).await?,
        None => false,
    };
    if changing || clusters::membership_busy(&route.node).await? {
        return Ok(None);
    }
    clusters::answering(&route.node).await
}

async fn require_answering(route: &Route) -> Result<String, JobError> {
    let node = answering(route).await.map_err(db_err)?;
    node.ok_or_else(|| JobError::coded("cluster.router_busy", "The Cluster is changing."))
}

/// Has clients of `route` get a public certificate: the stored one, or a new one when that is due or for another name.
async fn present(state: &AppState, route: &Route) -> JobResult {
    let node = require_answering(route).await?;
    require_capable(state, &node).await?;
    let before = certificates::get(route.id).await.map_err(db_err)?;
    let now = Utc::now();
    let current = before
        .as_ref()
        .is_some_and(|stored| stored.hostname == route.domain && stored.renews_at() > now);
    if !current {
        let zone = certificates::zone_of(&route.domain).await.map_err(db_err)?;
        let zone = zone.ok_or_else(|| {
            JobError::coded(
                acme::ZONE_MISSING,
                format_args!("no authorized DNS zone covers {}", route.domain),
            )
        })?;
        let issued = Box::pin(acme::order(&state.acme, &zone, &route.domain)).await?;
        // Kept from here on, also if the Operation is cancelled: the authority limits how many it gives for one name.
        certificates::store(route.id, &route.domain, &issued)
            .await
            .map_err(db_err)?;
    }
    let stored = certificates::get(route.id).await.map_err(db_err)?;
    let stored = stored.ok_or_else(|| JobError::coded("route.not_found", "the Route is gone"))?;
    // It is one piece: a node that has the certificate and a record that says otherwise must not outlast a cancel.
    operations::cancel::settling(async {
        certificates::enable(route.id, true).await.map_err(db_err)?;
        let proof = Proof::Public(&stored.leaf_sha256);
        let sent = match send(state, route, &node, "forward").await {
            Ok(()) => prove(state, route, &node, proof, "prove").await,
            Err(error) => Err(error),
        };
        if let Err(error) = sent {
            return Err(put_back(state, route, &node, before.as_ref(), error).await);
        }
        certificates::served(route.id, &node, &stored.leaf_sha256)
            .await
            .map_err(db_err)?;
        Ok::<_, JobError>(())
    })
    .await?;
    Ok(json!({
        "route_id": route.id, "domain": route.domain, "issuer": certificates::LETS_ENCRYPT, "served_by": node,
        "ordered": !current, "not_after": stored.not_after, "renews_at": stored.renews_at(),
    }))
}

/// Has clients of `route` get a certificate from the node's own authority again.
async fn withdraw(state: &AppState, route: &Route) -> JobResult {
    let node = require_answering(route).await?;
    let before = certificates::get(route.id).await.map_err(db_err)?;
    if let Some(before) = before.filter(|stored| stored.enabled) {
        operations::cancel::settling(async {
            certificates::enable(route.id, false)
                .await
                .map_err(db_err)?;
            let sent = match send(state, route, &node, "forward").await {
                Ok(()) => prove(state, route, &node, Proof::Fleet, "prove").await,
                Err(error) => Err(error),
            };
            match sent {
                Ok(()) => Ok(()),
                Err(error) => Err(put_back(state, route, &node, Some(&before), error).await),
            }
        })
        .await?;
    }
    Ok(json!({"route_id": route.id, "domain": route.domain, "issuer": "orbit", "served_by": node}))
}

/// Gives clients what they got before a failed attempt, and answers why it failed.
///
/// A newly ordered certificate stays stored when the one before no longer serves, or when there was none: the next attempt then
/// orders none.
async fn put_back(
    state: &AppState,
    route: &Route,
    node: &str,
    before: Option<&Stored>,
    error: JobError,
) -> JobError {
    let served = before.filter(|stored| {
        stored.enabled && stored.hostname == route.domain && stored.not_after > Utc::now()
    });
    let recorded = match served {
        Some(before) => certificates::restore(before).await,
        None => certificates::enable(route.id, before.is_some_and(|b| b.enabled)).await,
    };
    let restored = match recorded {
        Ok(()) => send(state, route, node, "rollback").await,
        Err(error) => Err(db_err(error).into()),
    };
    match restored {
        Ok(()) => error,
        Err(again) => error.map_message(|text| {
            format!("{text}; sending the earlier certificate again failed: {again}")
        }),
    }
}

/// Sends `node`, which answers clients, its configuration by the records: its Routes, or a Router its proxies.
async fn send(state: &AppState, route: &Route, node: &str, step: &str) -> Result<(), JobError> {
    if node == route.node {
        return Box::pin(converge_step(state, node, step)).await.map(drop);
    }
    Box::pin(async {
        // The serving node has no part in it: the Router goes on to check it against the Fleet Root CA.
        let cluster = RouteChanges::lock(state, [route.node.as_str()])
            .await?
            .without_member_caddies();
        db::transaction(async |_| cluster.record_pending().await)
            .await
            .map_err(db_err)?;
        cluster.refresh().await
    })
    .await
}

/// What the answering node has to get from itself.
#[derive(Clone, Copy)]
enum Proof<'a> {
    /// This leaf, under a public authority.
    Public(&'a str),
    /// A certificate under the Fleet Root CA.
    Fleet,
}

async fn prove(
    state: &AppState,
    route: &Route,
    node: &str,
    proof: Proof<'_>,
    step: &str,
) -> Result<(), JobError> {
    let record = db::get_node(node).await.map_err(db_err)?;
    let address = record.and_then(|node| node.wireguard_ip).ok_or_else(|| {
        JobError::coded(
            UNSUPPORTED,
            format_args!("node {node} has no WireGuard address at which clients reach it"),
        )
    })?;
    let (trust, leaf_sha256) = match proof {
        Proof::Public(leaf) => (Trust::Public, Some(leaf.to_owned())),
        Proof::Fleet => (Trust::Fleet, None),
    };
    let probe = Probe {
        domain: route.domain.clone(),
        address: format!("{address}:{CLIENT_HTTPS_PORT}"),
        allowed_sources: Vec::new(),
        access: None,
        trust,
        leaf_sha256,
    };
    probed(state, node, step, vec![probe]).await.map(drop)
}

/// Refuses a node whose Orbit Agent would take the certificate and present its own all the same.
async fn require_capable(state: &AppState, node: &str) -> Result<(), JobError> {
    let report = probed(state, node, "capable", Vec::new()).await?;
    if serde_json::from_value::<ProbeReport>(report).is_ok_and(|report| report.public_certificates)
    {
        return Ok(());
    }
    Err(JobError::coded(
        UNSUPPORTED,
        format_args!(
            "The Orbit Agent of node {node} cannot present a public certificate. Update it first."
        ),
    ))
}

async fn probed(state: &AppState, node: &str, step: &str, probes: Vec<Probe>) -> JobResult {
    let probes = json!(Probes { probes });
    operations::send_step(state, node, action::CLUSTER_ROUTER_PROBE, step, probes).await
}

// ---- renewal ----

/// What the timer does about one certificate.
#[derive(Debug, PartialEq, Eq)]
enum Due {
    Now,
    At(DateTime<Utc>),
    /// Its node is offline.
    WhenOnline(String),
}

/// When `stored`, whose Route `answering` answers for, needs an Operation: when it is due for renewal, or when another node than
/// the one that proved it answers clients now.
fn due(
    stored: &Stored,
    answering: Option<&str>,
    now: DateTime<Utc>,
    online: impl Fn(&str) -> bool,
) -> Due {
    let Some(answering) = answering else {
        return Due::At(now + BUSY);
    };
    let at = if stored.served_by.as_deref() == Some(answering) {
        stored.renews_at()
    } else {
        now
    };
    let at = stored.retry_at.map_or(at, |retry| retry.max(at));
    if at > now {
        Due::At(at)
    } else if online(answering) {
        Due::Now
    } else {
        Due::WhenOnline(answering.to_owned())
    }
}

/// Renews every certificate before it ends, and sends it to the node that answers clients now, until the Hub stops. It sleeps
/// until the nearest deadline and looks again when a certificate or a Cluster changed, or when a node it waits for is back.
pub async fn run(state: AppState) {
    let mut changes = certificates::changes();
    let mut presence = state.presence.changes();
    loop {
        changes.mark_unchanged();
        presence.mark_unchanged();
        let (next, offline) = match tick(&state).await {
            Ok(plan) => plan,
            Err(error) => {
                tracing::error!(%error, "could not read the public certificates to renew");
                (Some(Utc::now() + RETRY), HashSet::new())
            }
        };
        let wait = next.map(|at| (at - Utc::now()).to_std().unwrap_or(Duration::ZERO));
        let deadline = tokio::time::Instant::now() + wait.unwrap_or_default();
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline), if wait.is_some() => break,
                _ = changes.changed() => break,
                _ = presence.changed(), if !offline.is_empty() => {
                    if offline.iter().any(|node| state.presence.is_online(node)) {
                        break;
                    }
                }
            }
        }
    }
}

/// Starts what is due. Answers when to look again, and the offline nodes that something is due for.
async fn tick(state: &AppState) -> db::Result<(Option<DateTime<Utc>>, HashSet<String>)> {
    let now = Utc::now();
    let mut next: Option<DateTime<Utc>> = None;
    let mut offline = HashSet::new();
    let mut later = |at: DateTime<Utc>| next = Some(next.map_or(at, |next| next.min(at)));
    for stored in certificates::enabled().await? {
        let Some(route) = rdb::get(stored.route_id).await? else {
            continue;
        };
        let answering = answering(&route).await?;
        match due(&stored, answering.as_deref(), now, |node| {
            state.presence.is_online(node)
        }) {
            Due::At(at) => later(at),
            Due::WhenOnline(node) => {
                offline.insert(node);
            }
            Due::Now => {
                // Its end has this look again. A cancelled one says nothing.
                let started = start(state, route).await?;
                later(now + if started { RETRY } else { BUSY });
            }
        }
    }
    Ok((next, offline))
}

/// Starts `route.certificate_renew` for `route`. Answers false while another Operation holds it.
async fn start(state: &AppState, route: Route) -> db::Result<bool> {
    let op = db::transaction(async |_| {
        if state.locks.held(&route_key(route.id)) {
            return Ok(None);
        }
        let input = json!({"route_id": route.id, "domain": route.domain});
        operations::record(&route.node, kind::CERTIFICATE_RENEW, input)
            .await
            .map(Some)
    })
    .await?;
    let Some(op) = op else {
        return Ok(false);
    };
    operations::run(state, op, move |s| async move {
        let done = Box::pin(present(&s, &route)).await;
        if let Err(error) = &done {
            tracing::warn!(route = route.id, code = error.code(), %error, "a public certificate was not renewed");
            let failed = certificates::failed(route.id, error.code(), Utc::now() + RETRY).await;
            failed.map_err(db_err)?;
        }
        certificates::changed();
        done
    });
    Ok(true)
}

/// The Routes on `node` whose public certificate its Caddy presents itself, rather than the Router before it.
pub(super) async fn presented_by(node: &str) -> db::Result<bool> {
    Ok(clusters::answering(node).await?.as_deref() == Some(node))
}

/// The public certificate of `route` for the site of a node that answers its clients.
pub(super) async fn of(route: &Route) -> db::Result<Option<PublicCertificate>> {
    let stored = certificates::get(route.id).await?;
    Ok(stored
        .filter(|stored| stored.enabled && stored.hostname == route.domain)
        .map(|stored| stored.public()))
}

#[cfg(test)]
mod tests;
