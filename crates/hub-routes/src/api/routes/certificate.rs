//! Publicly trusted certificates of private Routes: `route:certificate:set`, and the timer that renews them.
//!
//! The Hub orders a certificate ([`crate::acme`]) and sends it to the node that answers the Route's clients: the Router of an
//! active Cluster, else the serving node. That node's Caddy presents it for the one domain. The Route stays private, and its
//! upstream and a Router's way to the serving node stay as they are. Its site answers only visitors from WireGuard then, as a
//! Router's sites do anyway: the node can have its web ports open to the internet.
//!
//! An attempt ends with a proof: the answering node opens TLS to itself as a client would, and has to get what the record says,
//! the very certificate under public authorities alone or one of its own under the Fleet Root CA. When it does not, the record
//! goes back to what clients had, and that has to be proved as well. A record that nobody proved is never taken for what clients
//! get: the timer sends and proves it until a node did, as soon as a node that was lost is back.

use std::collections::HashMap;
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
    certificates::{self, Certificate, Stored},
    clusters,
};
use orbit_hub_core::operations::cluster_routes::RouteChanges;
use orbit_hub_core::presence::Connection;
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

/// How long the Hub waits after a failed renewal. It starts with a third of the lifetime left, so there are many more.
const RETRY: TimeDelta = TimeDelta::hours(6);
/// How long it waits with what no node proved yet, and for a Route or a Cluster that another Operation changes. Neither asks the
/// authority for anything.
const SOON: TimeDelta = TimeDelta::minutes(5);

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
        require_eligible(&route)?;
        let answering = answering(&route).await?;
        if public {
            require_zone(&route).await?;
        }
        match &answering {
            Answering::Changing => {
                let busy = "The Cluster is changing.";
                return Err(ApiError::conflict("cluster.router_busy", busy));
            }
            // A Router that is gone must not keep the Route from its node's own certificate: a Cluster change that gets by without
            // that Router needs it on record first.
            Answering::Nobody if !public => {}
            Answering::Node(node) if !public && *node != route.node && !online(&state, node) => {}
            Answering::Nobody => {
                let unfinished = "Finish the Cluster's unfinished Router change first.";
                return Err(ApiError::conflict("cluster.router_busy", unfinished));
            }
            Answering::Node(node) => {
                for node in [&route.node, node] {
                    serving_or_router(&state, node, &route.node).await?;
                }
            }
        }
        ensure_route_free(&state, route.id)?;
        let issuer = if public {
            certificates::LETS_ENCRYPT
        } else {
            certificates::ORBIT
        };
        let input = json!({"route_id": route.id, "domain": route.domain, "issuer": issuer});
        let op = operations::record(&route.node, kind::CERTIFICATE_SET, input).await?;
        Ok((route, op))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        let done = Box::pin(attempt(&s, &route, public, false)).await;
        certificates::changed();
        done
    });
    Ok(accepted(op))
}

/// Only a proxy of one private name can have a public certificate, or come back from one.
fn require_eligible(route: &Route) -> ApiResult<()> {
    if route.publication == "private" && route.instance_id.is_none() && route.upstream.is_some() {
        return Ok(());
    }
    Err(ApiError::conflict(
        UNSUPPORTED,
        "Only the certificate of a private custom proxy Route has an issuer to choose.",
    ))
}

/// The Hub can prove the name only in a zone that it may write in.
async fn require_zone(route: &Route) -> ApiResult<()> {
    if certificates::zone_of(&route.domain).await?.is_some() {
        return Ok(());
    }
    Err(ApiError::conflict(
        acme::ZONE_MISSING,
        format!(
            "No authorized DNS zone covers {}. Add it with acme:zone:set first.",
            route.domain
        ),
    ))
}

fn online(state: &AppState, node: &str) -> bool {
    state.presence.is_online(node)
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

/// Who answers a Route's clients.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Answering {
    Node(String),
    /// A running Cluster change decides it.
    Changing,
    /// A Cluster change ended halfway.
    Nobody,
}

async fn answering(route: &Route) -> db::Result<Answering> {
    let cluster = clusters::for_member(&route.node).await?;
    let changing = match &cluster {
        Some(cluster) => clusters::router_busy(cluster.id).await?,
        None => false,
    };
    if changing || clusters::membership_busy(&route.node).await? {
        return Ok(Answering::Changing);
    }
    let node = clusters::answering(&route.node).await?;
    Ok(node.map_or(Answering::Nobody, Answering::Node))
}

/// One attempt at what clients of `route` are to get, and the record of how it ended. `due`: the timer started it.
async fn attempt(state: &AppState, route: &Route, public: bool, due: bool) -> JobResult {
    // An order, a send and a Cluster's settling nest deep: their state stays off the stack.
    let done = if public {
        Box::pin(present(state, route)).await
    } else {
        Box::pin(withdraw(state, route)).await
    };
    if let Err(error) = &done {
        let now = Utc::now();
        let stored = certificates::get(route.id).await.map_err(db_err)?;
        let unproved = stored.is_some_and(|stored| stored.served_by.is_none());
        if unproved || due {
            let retry = now
                + if unproved && !asked_authority(error) {
                    SOON
                } else {
                    RETRY
                };
            let failed = certificates::failed(route.id, error.code(), retry).await;
            failed.map_err(db_err)?;
        }
    }
    done
}

/// Whether the attempt ended at the authority or at the DNS provider, which limit how often anyone asks.
fn asked_authority(error: &JobError) -> bool {
    error.code().starts_with("acme.")
}

/// What clients are to get, as the record says it.
#[derive(Clone, Copy)]
enum Wanted<'a> {
    Public(&'a Certificate),
    /// One from the node's own authority. Names the certificate that stays on record with it.
    Own(Option<&'a str>),
}

/// Has clients of `route` get a public certificate.
async fn present(state: &AppState, route: &Route) -> JobResult {
    let Answering::Node(node) = answering(route).await.map_err(db_err)? else {
        return Err(cluster_changing());
    };
    require_capable(state, &node).await?;
    let before = certificates::get(route.id).await.map_err(db_err)?;
    let kept = certificates::issued(route.id).await.map_err(db_err)?;
    let (chosen, ordered) = match choose(before.as_ref(), &kept, &route.domain, Utc::now()) {
        Some(chosen) => (chosen.clone(), false),
        None => (order(state, route).await?, true),
    };
    let back = back(before.as_ref(), &kept, &chosen, &route.domain, Utc::now());
    settle(state, route, &node, Wanted::Public(&chosen), back).await?;
    Ok(json!({
        "route_id": route.id, "domain": route.domain, "issuer": certificates::LETS_ENCRYPT, "served_by": node,
        "ordered": ordered, "not_after": chosen.not_after, "renews_at": chosen.renews_at(),
    }))
}

/// The kept certificate that clients of `domain` are to get. None: the Hub has to order one.
///
/// That is the one that ends last, when it is not due itself: also a renewal that did not get to its node. With no such one, a
/// record that nobody proved comes before its renewal: clients may have no certificate at all.
fn choose<'a>(
    before: Option<&'a Stored>,
    kept: &'a [Certificate],
    domain: &str,
    now: DateTime<Utc>,
) -> Option<&'a Certificate> {
    let newest = kept.iter().find(|one| one.hostname == domain);
    newest.filter(|one| one.renews_at() > now).or_else(|| {
        let unproved = before.filter(|one| one.enabled && one.served_by.is_none())?;
        let recorded = &unproved.certificate;
        (recorded.hostname == domain && recorded.not_after > now).then_some(recorded)
    })
}

/// What clients of `domain` go back to when they do not get `chosen`: the certificate before it while that is valid, or the node's
/// own when they had none. None: there is no other, so `chosen` stays on record.
fn back<'a>(
    before: Option<&'a Stored>,
    kept: &'a [Certificate],
    chosen: &'a Certificate,
    domain: &str,
    now: DateTime<Utc>,
) -> Option<Wanted<'a>> {
    let Some(before) = before.filter(|before| before.enabled) else {
        return Some(Wanted::Own(Some(&chosen.leaf_sha256)));
    };
    let recorded = std::iter::once(&before.certificate).chain(kept);
    let mut other = recorded.filter(|one| {
        one.leaf_sha256 != chosen.leaf_sha256 && one.hostname == domain && one.not_after > now
    });
    other.next().map(Wanted::Public)
}

/// Orders a certificate for `route` and keeps it. It is kept from here on, whatever comes of it: the authority limits how many it
/// gives for one name.
async fn order(state: &AppState, route: &Route) -> Result<Certificate, JobError> {
    let zone = certificates::zone_of(&route.domain).await.map_err(db_err)?;
    let zone = zone.ok_or_else(|| {
        JobError::coded(
            acme::ZONE_MISSING,
            format_args!("no authorized DNS zone covers {}", route.domain),
        )
    })?;
    let issued = Box::pin(acme::order(&state.acme, &zone, &route.domain)).await?;
    certificates::keep(route.id, &route.domain, &issued)
        .await
        .map_err(db_err)?;
    let kept = certificates::issued(route.id).await.map_err(db_err)?;
    let kept = kept
        .into_iter()
        .find(|one| one.leaf_sha256 == issued.leaf_sha256);
    kept.ok_or_else(|| JobError::coded("route.not_found", "the Route is gone"))
}

/// Has clients of `route` get a certificate from the node's own authority.
async fn withdraw(state: &AppState, route: &Route) -> JobResult {
    let before = certificates::get(route.id).await.map_err(db_err)?;
    let recorded = before
        .as_ref()
        .map(|stored| &*stored.certificate.leaf_sha256);
    let result = |node: Option<&str>| json!({"route_id": route.id, "domain": route.domain, "issuer": certificates::ORBIT, "served_by": node});
    let node = match answering(route).await.map_err(db_err)? {
        Answering::Node(node) if node == route.node || online(state, &node) => node,
        Answering::Changing => return Err(cluster_changing()),
        // Nobody can prove it now. It is on record, and the timer does as soon as somebody can.
        Answering::Node(_) | Answering::Nobody => {
            if let Some(leaf) = recorded {
                certificates::record(route.id, false, leaf)
                    .await
                    .map_err(db_err)?;
            }
            return Ok(result(None));
        }
    };
    let now = Utc::now();
    let back = before
        .as_ref()
        .filter(|one| one.enabled && one.certificate.not_after > now)
        .map(|one| Wanted::Public(&one.certificate));
    settle(state, route, &node, Wanted::Own(recorded), back).await?;
    Ok(result(Some(&node)))
}

fn cluster_changing() -> JobError {
    JobError::coded("cluster.router_busy", "The Cluster is changing.")
}

/// Has `node` give clients what is `wanted`, or else what they had before, `back`. Ends with the record proved, or unproved and so
/// for the timer to go on with.
///
/// It is one piece: a cancel must not part what the node has from what the record says.
///
/// # Errors
///
/// Why clients do not get what is `wanted`.
async fn settle(
    state: &AppState,
    route: &Route,
    node: &str,
    wanted: Wanted<'_>,
    back: Option<Wanted<'_>>,
) -> Result<(), JobError> {
    operations::cancel::settling(async {
        let Err(error) = Box::pin(establish(state, route, node, wanted, "forward")).await else {
            return Ok(());
        };
        let Some(back) = back else {
            return Err(error);
        };
        match Box::pin(establish(state, route, node, back, "rollback")).await {
            Ok(()) => Err(error),
            Err(again) => Err(error.map_message(|text| {
                format!("{text}; what clients had before is not proved yet either: {again}")
            })),
        }
    })
    .await
}

/// Records what is `wanted`, sends it to `node` and has that prove it.
async fn establish(
    state: &AppState,
    route: &Route,
    node: &str,
    wanted: Wanted<'_>,
    step: &str,
) -> Result<(), JobError> {
    let recorded = match wanted {
        Wanted::Public(one) => Some((true, &*one.leaf_sha256)),
        Wanted::Own(leaf) => leaf.map(|leaf| (false, leaf)),
    };
    if let Some((public, leaf)) = recorded {
        certificates::record(route.id, public, leaf)
            .await
            .map_err(db_err)?;
    }
    if let Wanted::Own(_) = wanted {
        orbit_hub_core::pki::cover(state, node, &route.domain).await?;
    }
    send(state, route, node, step).await?;
    prove(state, route, node, wanted, &format!("{step}-prove")).await?;
    if recorded.is_some() {
        certificates::proved(route.id, node).await.map_err(db_err)?;
    }
    Ok(())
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

async fn prove(
    state: &AppState,
    route: &Route,
    node: &str,
    wanted: Wanted<'_>,
    step: &str,
) -> Result<(), JobError> {
    let record = db::get_node(node).await.map_err(db_err)?;
    let address = record.and_then(|node| node.wireguard_ip).ok_or_else(|| {
        JobError::coded(
            UNSUPPORTED,
            format_args!("node {node} has no WireGuard address at which clients reach it"),
        )
    })?;
    let (trust, leaf_sha256) = match wanted {
        Wanted::Public(one) => (Trust::Public, Some(one.leaf_sha256.clone())),
        Wanted::Own(_) => (Trust::Fleet, None),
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

/// What the timer does about one record.
#[derive(Debug, PartialEq, Eq)]
enum Due {
    Now,
    At(DateTime<Utc>),
    /// Its node has no connection.
    WhenOnline,
    /// A node proved what nobody has to renew.
    Never,
}

/// Whether the node that answers clients now proved what `stored` says. Nobody has to prove the node's own certificate again when
/// another node answers: that one never had the public one.
fn is_proved(stored: &Stored, answering: &str) -> bool {
    match stored.served_by.as_deref() {
        Some(node) => node == answering || !stored.enabled,
        None => false,
    }
}

/// When `stored` needs an Operation: when its certificate is due for renewal, or at once when the node that answers clients now did
/// not prove it. `reached`: the connection over which the Hub reaches that node. `asked`: the one of the last attempt. Over another
/// one an earlier failure does not count: it may have been the loss of that connection.
fn due(
    stored: &Stored,
    answering: &Answering,
    now: DateTime<Utc>,
    reached: Option<&Connection>,
    asked: Option<&Connection>,
) -> Due {
    let Answering::Node(answering) = answering else {
        return Due::At(now + SOON);
    };
    let proved = is_proved(stored, answering);
    if proved && !stored.enabled {
        return Due::Never;
    }
    let first = if proved {
        stored.certificate.renews_at()
    } else {
        now
    };
    if first <= now && reached.is_none() {
        return Due::WhenOnline;
    }
    let retry = stored.retry_at.filter(|_| proved || reached == asked);
    let at = retry.map_or(first, |retry| retry.max(first));
    if at > now { Due::At(at) } else { Due::Now }
}

/// What the timer waits for, apart from changes of the records.
#[derive(Default)]
struct Plan {
    at: Option<DateTime<Utc>>,
    /// The nodes that have something to do or to prove, each with the connection it had. Another one has the timer look again.
    nodes: HashMap<String, Option<Connection>>,
}

/// Renews every public certificate before it ends, and has the node that answers clients now prove every record that it did not yet,
/// until the Hub stops. It sleeps until the nearest deadline and looks again when a record or a Cluster changed, or when a node it
/// waits for has a new connection.
pub async fn run(state: AppState) {
    let mut changes = certificates::changes();
    let mut presence = state.presence.changes();
    // By Route. A node that lost its connection in the middle of an attempt can have the next one before anyone notices.
    let mut asked = HashMap::new();
    loop {
        changes.mark_unchanged();
        presence.mark_unchanged();
        let plan = match tick(&state, &mut asked).await {
            Ok(plan) => plan,
            Err(error) => {
                tracing::error!(%error, "could not read the public certificates to renew");
                Plan {
                    at: Some(Utc::now() + SOON),
                    ..Plan::default()
                }
            }
        };
        let wait = plan
            .at
            .map(|at| (at - Utc::now()).to_std().unwrap_or(Duration::ZERO));
        let deadline = tokio::time::Instant::now() + wait.unwrap_or_default();
        let reconnected = |(node, before): (&String, &Option<Connection>)| {
            let now = state.presence.connection(node);
            now.is_some() && now != *before
        };
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline), if wait.is_some() => break,
                _ = changes.changed() => break,
                _ = presence.changed(), if !plan.nodes.is_empty() => {
                    if plan.nodes.iter().any(reconnected) {
                        break;
                    }
                }
            }
        }
    }
}

/// Starts what is due.
async fn tick(state: &AppState, asked: &mut HashMap<i64, Connection>) -> db::Result<Plan> {
    let now = Utc::now();
    let mut plan = Plan::default();
    for stored in certificates::tracked().await? {
        let Some(route) = rdb::get(stored.route_id).await? else {
            continue;
        };
        let answering = answering(&route).await?;
        let node = match &answering {
            Answering::Node(node) => Some(node),
            Answering::Changing | Answering::Nobody => None,
        };
        let reached = node.and_then(|node| state.presence.connection(node));
        let due = due(
            &stored,
            &answering,
            now,
            reached.as_ref(),
            asked.get(&route.id),
        );
        if let Some(node) = node
            && (!is_proved(&stored, node) || due == Due::WhenOnline)
        {
            plan.nodes.insert(node.clone(), reached.clone());
        }
        let at = match due {
            Due::Never | Due::WhenOnline => continue,
            Due::At(at) => at,
            Due::Now => {
                // Its end has this look again. A cancelled one says nothing.
                if let Some(reached) = reached {
                    asked.insert(route.id, reached);
                }
                start(state, route).await?;
                now + SOON
            }
        };
        plan.at = Some(plan.at.map_or(at, |next| next.min(at)));
    }
    Ok(plan)
}

/// Starts `route.certificate_renew` for `route`, unless another Operation holds it.
async fn start(state: &AppState, route: Route) -> db::Result<()> {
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
        return Ok(());
    };
    operations::run(state, op, move |s| async move {
        // The issuer as it is now that nothing else changes it: one that was just chosen stays.
        let recorded = certificates::get(route.id).await.map_err(db_err)?;
        let public = recorded.is_some_and(|stored| stored.enabled);
        let done = Box::pin(attempt(&s, &route, public, true)).await;
        if let Err(error) = &done {
            tracing::warn!(route = route.id, code = error.code(), %error, "a certificate was not renewed or proved");
        }
        certificates::changed();
        done
    });
    Ok(())
}

/// The Routes on `node` whose public certificate its Caddy presents itself, rather than the Router before it.
pub(super) async fn presented_by(node: &str) -> db::Result<bool> {
    Ok(clusters::answering(node).await?.as_deref() == Some(node))
}

/// The public certificate of `route` for the site of a node that answers its clients.
pub(super) async fn of(route: &Route) -> db::Result<Option<PublicCertificate>> {
    let stored = certificates::get(route.id).await?;
    Ok(stored
        .filter(|stored| stored.enabled && stored.certificate.hostname == route.domain)
        .map(|stored| stored.certificate.public()))
}

#[cfg(test)]
mod tests;
