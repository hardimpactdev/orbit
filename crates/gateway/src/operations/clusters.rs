//! The cluster family's Operations: `cluster.router_set`, `cluster.router_unset`, `cluster.activate`,
//! `cluster.deactivate`, `cluster.node_add`, `cluster.node_remove` and `cluster.update`.
//!
//! Each one runs Orbit's ordered Router move (`docs/cli/cluster/router-set.mmd`, `dev/cluster-contract.md`) against
//! the agent actions, from what the Gateway records:
//!
//! 1. `cluster.router_prepare` on a new Router.
//! 2. `tls.certificate_request` where a node lacks a valid Orbit certificate for a domain it serves; the Gateway signs
//!    each request with the Orbit root ([`crate::ca`]).
//! 3. `route.caddy_converge` on each member: its Cluster Routes with `"tls": "orbit"` and their certificates. While the
//!    Cluster already serves, the members admit both the serving and the new Router; otherwise anyone.
//! 4. `cluster.router_publish` on the Router with every Cluster Route, the old Orbit's wildcard and the LAN sources.
//! 5. `cluster.router_probe` from the Router. A refusal restores what the Gateway records (members, Router sites, a
//!    candidate's sites withdrawn) and fails.
//! 6. The cutover: the Gateway records the new state, then private DNS answers from it ([`private_dns::publish`]),
//!    then the 31-second grace.
//! 7. `cluster.router_withdraw` on a replaced Router.
//! 8. `route.caddy_converge` on each member with only the Router's addresses as `router_sources`.
//!
//! Leaving runs the reverse: the members admit anyone (still with the Orbit pair), the cutover, private DNS and the
//! grace, then the Router publishes the smaller site list (or none, or withdraws), then the members serve as recorded.
//!
//! A failure after the cutover leaves the recorded state in force; the same call again finishes the work.

use std::collections::BTreeSet;

use chrono::{TimeDelta, Utc};
use orbit_proto::action;
use serde_json::{Value, json};

use super::{Job, JobResult, send_action};
use crate::{
    AppState, ca,
    db::{
        self,
        clusters::{self as cdb, Cluster, PrivateRoute},
    },
    firewall::NodePorts,
    private_dns::{self, is_cluster_route},
};

pub const ROUTER_SET: &str = "cluster.router_set";
pub const ROUTER_UNSET: &str = "cluster.router_unset";
pub const ACTIVATE: &str = "cluster.activate";
pub const DEACTIVATE: &str = "cluster.deactivate";
pub const NODE_ADD: &str = "cluster.node_add";
pub const NODE_REMOVE: &str = "cluster.node_remove";
pub const UPDATE: &str = "cluster.update";

/// A certificate younger than this is asked for again.
const RENEW_BEFORE: TimeDelta = TimeDelta::days(30);

/// How the agent takes at most this many names in one request.
const MAX_NAMES: usize = 256;

fn db_err(err: laravel::Error) -> String {
    tracing::error!(%err, "database error in cluster operation");
    "database error".into()
}

fn no_authority() -> String {
    format!(
        "{}: no Orbit root CA is stored; load it with `orbit-gateway ca:import`",
        ca::code::UNAVAILABLE
    )
}

/// What a member's Caddy serves with: Gateway-signed certificates for `domains`, and only `router_sources` reach them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MemberScope {
    pub domains: BTreeSet<String>,
    pub router_sources: Vec<String>,
}

/// The Router's addresses: its LAN address, then its WireGuard address.
pub async fn router_addresses(node: &str) -> db::Result<Vec<String>> {
    let a = cdb::addresses(node).await?;
    Ok(a.lan_ip.into_iter().chain(a.wireguard_ip).collect())
}

/// The Cluster Routes `plan` serves.
async fn cluster_routes(plan: &Cluster) -> db::Result<Vec<PrivateRoute>> {
    Ok(cdb::private_routes()
        .await?
        .into_iter()
        .filter(|r| is_cluster_route(r, plan))
        .collect())
}

/// The scope a member serves its Routes with under `plan`; None outside a serving Cluster. The Router's own Routes
/// keep their Orbit pair and admit anyone: DNS sends their visitors to the Router node itself.
fn scope_for(
    plan: &Cluster,
    routes: &[PrivateRoute],
    node: &str,
    sources: &[String],
) -> Option<MemberScope> {
    let router = plan.serving_router()?;
    if !plan.is_active() || !plan.nodes.iter().any(|n| n == node) {
        return None;
    }
    Some(MemberScope {
        domains: routes
            .iter()
            .filter(|r| r.node == node)
            .map(|r| r.domain.clone())
            .collect(),
        router_sources: if node == router {
            Vec::new()
        } else {
            sources.to_vec()
        },
    })
}

/// The scope a node serves with by what the Gateway records, with its Cluster's id.
pub async fn member_scope(node: &str) -> db::Result<Option<(i64, MemberScope)>> {
    let Some(id) = cdb::cluster_of(node).await? else {
        return Ok(None);
    };
    let Some(c) = cdb::get(id).await? else {
        return Ok(None);
    };
    let Some(router) = c.serving_router() else {
        return Ok(None);
    };
    let sources = router_addresses(router).await?;
    let routes = cluster_routes(&c).await?;
    Ok(scope_for(&c, &routes, node, &sources).map(|s| (id, s)))
}

/// The Gateway-signed certificates `node` serves `domains` with, as `[{"domain", "certificate"}]`. A domain without
/// a certificate that stays valid for 30 more days is asked for (`tls.certificate_request`) and signed first.
pub async fn certificates(
    state: &AppState,
    node: &str,
    domains: &BTreeSet<String>,
) -> Result<Vec<Value>, String> {
    let now = Utc::now();
    let mut missing = Vec::new();
    for d in domains {
        if cdb::certificate(node, d, now + RENEW_BEFORE)
            .await
            .map_err(db_err)?
            .is_none()
        {
            missing.push(d.clone());
        }
    }
    if !missing.is_empty() {
        let authority = ca::load().await.map_err(db_err)?.ok_or_else(no_authority)?;
        for chunk in missing.chunks(MAX_NAMES) {
            let out = send_action(
                state,
                node,
                action::TLS_CERTIFICATE_REQUEST,
                json!({"domains": chunk}),
            )
            .await?;
            for domain in chunk {
                let csr = out["requests"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|r| r["domain"] == domain.as_str())
                    .and_then(|r| r["csr"].as_str())
                    .ok_or_else(|| {
                        format!(
                            "{}: node {node} answered no request for {domain}",
                            ca::code::REQUEST_INVALID
                        )
                    })?;
                let leaf = ca::sign(&authority, domain, csr).await?;
                cdb::store_certificate(node, domain, &leaf.certificate, leaf.not_after, now)
                    .await
                    .map_err(db_err)?;
            }
        }
    }
    let mut out = Vec::with_capacity(domains.len());
    for d in domains {
        let certificate = cdb::certificate(node, d, now)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("{}: no certificate for {d}", ca::code::SIGN_FAILED))?;
        out.push(json!({"domain": d, "certificate": certificate}));
    }
    Ok(out)
}

/// A publication that refused a certificate makes the next one ask the node again.
pub async fn after_publish(node: &str, res: &JobResult) {
    if let Err(e) = res
        && e.starts_with("caddy.certificate_invalid")
        && let Err(err) = cdb::forget_certificates(node).await
    {
        tracing::error!(%err, node, "forget certificates");
    }
}

/// The HTTPS port node add recorded for the node.
async fn https_port(node: &str) -> Result<u16, String> {
    Ok(NodePorts::from_node_add(&db::firewall::node_add_input(node).await.map_err(db_err)?).https)
}

/// Where the Router reaches a member: its LAN address when it has one, else its WireGuard address (Orbit's rule, no
/// fallback between them).
async fn member_upstream(node: &str) -> Result<String, String> {
    let a = cdb::addresses(node).await.map_err(db_err)?;
    let host = a.lan_ip.or(a.wireguard_ip).ok_or_else(|| {
        format!("route.target_invalid: node {node} has neither a LAN nor a WireGuard address")
    })?;
    Ok(format!("{host}:{}", https_port(node).await?))
}

/// The Router's sites under `plan` and the probes that check them.
async fn router_sites(plan: &Cluster, router: &str) -> Result<(Vec<Value>, Vec<Value>), String> {
    let local = format!("127.0.0.1:{}", https_port(router).await?);
    let mut sites = Vec::new();
    let mut probes = Vec::new();
    if !plan.is_active() {
        return Ok((sites, probes));
    }
    for r in cluster_routes(plan)
        .await
        .map_err(db_err)?
        .iter()
        .filter(|r| r.node != router)
    {
        let upstream = member_upstream(&r.node).await?;
        sites.push(json!({"id": r.id, "domain": r.domain, "upstreams": [upstream]}));
        probes.push(json!({"domain": r.domain, "address": upstream}));
        probes.push(json!({"domain": r.domain, "address": local}));
    }
    if let (Some(upstream), Some(tld)) = (&plan.old_orbit_upstream, &plan.tld) {
        sites.push(
            json!({"id": plan.id, "domain": format!("*.old.{tld}"), "upstreams": [upstream],
            "forward_suffix": format!(".{tld}")}),
        );
        probes.push(json!({"domain": format!("probe.old.{tld}"), "address": local}));
    }
    Ok((sites, probes))
}

/// `cluster.router_publish` on `router` with what `plan` serves (nothing when it is inactive). Answers the probes.
async fn publish_router(
    state: &AppState,
    plan: &Cluster,
    router: &str,
) -> Result<(Value, Vec<Value>), String> {
    let root = ca::root_certificate()
        .await
        .map_err(db_err)?
        .ok_or_else(no_authority)?;
    let (sites, probes) = router_sites(plan, router).await?;
    let domains: BTreeSet<String> = sites
        .iter()
        .filter_map(|s| s["domain"].as_str().map(str::to_owned))
        .collect();
    let certificates = certificates(state, router, &domains).await?;
    let mut sources = Vec::new();
    if plan.is_active() {
        sources.push(state.vpn.subnet());
        for m in &plan.nodes {
            if let Some(lan) = cdb::addresses(m).await.map_err(db_err)?.lan_ip {
                sources.push(lan);
            }
        }
    }
    let res = send_action(
        state,
        router,
        action::CLUSTER_ROUTER_PUBLISH,
        json!({"cluster_id": plan.id, "root_ca": root, "sources": sources, "sites": sites,
               "certificates": certificates}),
    )
    .await;
    after_publish(router, &res).await;
    Ok((res?, probes))
}

async fn probe(state: &AppState, router: &str, probes: &[Value]) -> JobResult {
    let mut probed = Vec::new();
    for chunk in probes.chunks(MAX_NAMES) {
        let out = send_action(
            state,
            router,
            action::CLUSTER_ROUTER_PROBE,
            json!({"probes": chunk}),
        )
        .await?;
        probed.extend(out["probed"].as_array().cloned().unwrap_or_default());
    }
    Ok(json!({"probed": probed.len()}))
}

/// `route.caddy_converge` on each of `nodes` that serves Routes: under `plan` with `sources` as the Router addresses,
/// or as the Gateway records it when `plan` is None.
async fn converge_members(
    state: &AppState,
    plan: Option<(&Cluster, &[String])>,
    nodes: &[String],
) -> Result<Value, String> {
    let routes = match plan {
        Some((p, _)) => cluster_routes(p).await.map_err(db_err)?,
        None => Vec::new(),
    };
    let mut out = serde_json::Map::new();
    for node in nodes {
        if db::routes::served_on(node)
            .await
            .map_err(db_err)?
            .is_empty()
        {
            continue;
        }
        let scope = match plan {
            Some((p, sources)) => scope_for(p, &routes, node, sources),
            None => member_scope(node).await.map_err(db_err)?.map(|(_, s)| s),
        };
        let res = crate::api::routes::converge_scoped(state, node, &[], None, scope.as_ref())
            .await
            .map_err(|e| format!("{e} (node {node})"))?;
        out.insert(node.clone(), json!({"changed": res["changed"]}));
    }
    Ok(Value::Object(out))
}

async fn load(id: i64) -> Result<Cluster, String> {
    cdb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("cluster {id} not found"))
}

/// `cluster.router_withdraw`. The node deletes the key and certificate of each withdrawn domain no Route of its own
/// serves, so the Gateway forgets those certificates: a later Router publish asks the node for new requests.
async fn withdraw(state: &AppState, node: &str) -> JobResult {
    let out = send_action(state, node, action::CLUSTER_ROUTER_WITHDRAW, json!({})).await?;
    for domain in removed_certificates(&out) {
        cdb::forget_certificate(node, domain)
            .await
            .map_err(db_err)?;
    }
    Ok(out)
}

/// The domains whose key and certificate a withdraw removed.
fn removed_certificates(out: &Value) -> impl Iterator<Item = &str> {
    out["certificates_removed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// Puts back what the Gateway records after a failed step before the cutover: the members, the serving Router's
/// sites, and no sites on a candidate that is not the recorded Router. Answers the step's error, with the restore's.
async fn restore(state: &AppState, id: i64, candidate: Option<&str>, error: String) -> String {
    let mut failed = Vec::new();
    let stored = match load(id).await {
        Ok(c) => c,
        Err(e) => return format!("{error}; the restore failed too: {e}"),
    };
    if let Err(e) = converge_members(state, None, &stored.nodes).await {
        failed.push(e);
    }
    if let Some(router) = stored.serving_router()
        && let Err(e) = publish_router(state, &stored, router).await
    {
        failed.push(e);
    }
    if let Some(c) = candidate.filter(|c| stored.serving_router() != Some(*c))
        && let Err(e) = withdraw(state, c).await
    {
        failed.push(e);
    }
    if failed.is_empty() {
        format!("{error} (the Cluster serves as before)")
    } else {
        format!("{error}; the restore failed too: {}", failed.join("; "))
    }
}

/// Steps 2 to 8 of the Router move for `plan`, from the `current` recorded Cluster: members, Router, probe, the
/// `cutover`, private DNS and the grace, the `retire`d Routers' withdrawal, and the members' final scope.
async fn serve(
    state: &AppState,
    current: &Cluster,
    plan: &Cluster,
    retire: &[String],
    cutover: impl AsyncFnOnce() -> db::Result<()>,
) -> JobResult {
    let router = plan
        .serving_router()
        .ok_or("cluster.router_required: the Cluster has no Router")?
        .to_owned();
    let mut both = router_addresses(&router).await.map_err(db_err)?;
    let serving = current
        .serving_router()
        .filter(|_| current.is_active())
        .map(str::to_owned);
    if let Some(old) = &serving {
        both.extend(router_addresses(old).await.map_err(db_err)?);
    }
    both.dedup();
    // Members admit both Routers while one already serves; otherwise nothing restricts them yet.
    let open: Vec<String> = if serving.is_some() { both } else { Vec::new() };
    let candidate = Some(router.as_str()).filter(|r| current.serving_router() != Some(*r));
    let before = async {
        let members = converge_members(state, Some((plan, &open)), &plan.nodes).await?;
        let (publish, probes) = publish_router(state, plan, &router).await?;
        let probed = if probes.is_empty() {
            json!({"probed": 0})
        } else {
            probe(state, &router, &probes).await?
        };
        Ok::<_, String>(json!({"members": members, "publish": publish, "probe": probed}))
    }
    .await;
    let mut result = match before {
        Ok(r) => r,
        Err(e) => return Err(restore(state, current.id, candidate, e).await),
    };
    cutover().await.map_err(db_err)?;
    if plan.tld.is_some() || !cluster_routes(plan).await.map_err(db_err)?.is_empty() {
        result["dns"] = private_dns::publish(state).await?;
        tokio::time::sleep(private_dns::GRACE).await;
    }
    for old in retire.iter().filter(|r| **r != router) {
        cdb::set_retiring_router(plan.id, Some(old))
            .await
            .map_err(db_err)?;
        let out = withdraw(state, old).await.map_err(|e| {
            format!("{e} (the Router is {router}; a rerun withdraws {old}'s Router sites)")
        })?;
        cdb::set_retiring_router(plan.id, None)
            .await
            .map_err(db_err)?;
        result["withdrawn"] = json!({"node": old, "removed": out["removed"]});
    }
    result["members_final"] = converge_members(state, None, &plan.nodes).await?;
    Ok(result)
}

/// The Cluster as it serves once `router` is its active Router.
fn with_router(c: &Cluster, router: &str) -> Cluster {
    let mut plan = c.clone();
    plan.router = Some(router.into());
    plan.router_status = Some("active".into());
    plan
}

/// After a Route change on a member of a serving Cluster: the Router publishes the Cluster's sites again and private
/// DNS answers the new names. No probe and no grace: the other Routes do not move.
pub async fn republish(state: &AppState, id: i64) -> JobResult {
    let c = load(id).await?;
    let Some(router) = c.serving_router().filter(|_| c.is_active()) else {
        return Ok(Value::Null);
    };
    let (publish, _) = publish_router(state, &c, router).await?;
    let dns = private_dns::publish(state).await?;
    Ok(json!({"publish": publish, "dns": dns}))
}

/// `cluster.router_set`: prepares `candidate`, moves an active Cluster's Routes onto it, then retires the old Router.
pub async fn router_set(state: AppState, id: i64, candidate: String) -> JobResult {
    let current = load(id).await?;
    let prepare = send_action(
        &state,
        &candidate,
        action::CLUSTER_ROUTER_PREPARE,
        json!({}),
    )
    .await?;
    let retire: Vec<String> = current
        .serving_router()
        .into_iter()
        .chain(current.retiring_router.as_deref())
        .filter(|r| *r != candidate)
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let plan = with_router(&current, &candidate);
    let record = async || cdb::set_router(id, Some(&candidate), Some("active"), Utc::now()).await;
    let mut result = if current.is_active() {
        serve(&state, &current, &plan, &retire, record).await?
    } else {
        // An inactive Cluster serves nothing through its Router; it is recorded and an old Router withdrawn.
        record().await.map_err(db_err)?;
        let mut out = json!({});
        for old in &retire {
            cdb::set_retiring_router(id, Some(old))
                .await
                .map_err(db_err)?;
            withdraw(&state, old).await.map_err(|e| {
                format!("{e} (the Router is {candidate}; a rerun withdraws {old}'s Router sites)")
            })?;
            cdb::set_retiring_router(id, None).await.map_err(db_err)?;
            out["withdrawn"] = json!(old);
        }
        out
    };
    result["prepare"] = json!({"changed": prepare["changed"]});
    result["router"] = json!(candidate);
    Ok(result)
}

/// `cluster.router_unset`: members serve without the Router, the Router is recorded as retiring, private DNS follows
/// an active Cluster, then the Router's sites are withdrawn and the Router cleared.
pub async fn router_unset(state: AppState, id: i64) -> JobResult {
    let current = load(id).await?;
    let router = current
        .router
        .clone()
        .ok_or("cluster.router_required: the Cluster has no Router")?;
    let mut after = current.clone();
    after.router_status = Some("retiring".into());
    let fail = async |e: String| {
        let _ = cdb::set_router(id, Some(&router), Some("failed"), Utc::now()).await;
        e
    };
    let members = match converge_members(&state, Some((&after, &[])), &current.nodes).await {
        Ok(m) => m,
        Err(e) => return Err(fail(e).await),
    };
    cdb::set_router(id, Some(&router), Some("retiring"), Utc::now())
        .await
        .map_err(db_err)?;
    let mut result = json!({"members": members});
    if current.is_active() && current.serving_router().is_some() {
        match private_dns::publish(&state).await {
            Ok(dns) => result["dns"] = dns,
            Err(e) => return Err(fail(e).await),
        }
        tokio::time::sleep(private_dns::GRACE).await;
    }
    for node in current
        .retiring_router
        .iter()
        .filter(|r| **r != router)
        .chain(std::iter::once(&router))
    {
        match withdraw(&state, node).await {
            Ok(out) => result["withdrawn"] = json!({"node": node, "removed": out["removed"]}),
            Err(e) => return Err(fail(e).await),
        }
    }
    cdb::set_router(id, None, None, Utc::now())
        .await
        .map_err(db_err)?;
    cdb::set_retiring_router(id, None).await.map_err(db_err)?;
    Ok(result)
}

/// `cluster.activate`: the Cluster's Routes move onto its Router.
pub async fn activate(state: AppState, id: i64) -> JobResult {
    let current = load(id).await?;
    let mut plan = current.clone();
    plan.state = cdb::state::ACTIVE.into();
    let record = async || {
        cdb::set_state(id, cdb::state::ACTIVE, Utc::now()).await?;
        cdb::set_transition(id, None).await
    };
    if plan.serving_router().is_none() {
        // Admission let this through only with no TLD and no Cluster Route: nothing moves.
        record().await.map_err(db_err)?;
        return Ok(json!({"moved": 0}));
    }
    serve(&state, &current, &plan, &[], record).await
}

/// Leaves the Router for the members of `before` that `after` no longer serves through it: they admit anyone (with
/// their Orbit pair), the `cutover`, private DNS and the grace, the Router's new site list, then the members' recorded
/// scope.
async fn unserve(
    state: &AppState,
    before: &Cluster,
    after: &Cluster,
    nodes: &[String],
    cutover: impl AsyncFnOnce() -> db::Result<()>,
) -> JobResult {
    let mut result = json!({});
    if before.is_active() && before.serving_router().is_some() {
        result["members"] = converge_members(state, Some((before, &[])), nodes).await?;
    }
    cutover().await.map_err(db_err)?;
    if let Some(router) = before.serving_router().filter(|_| before.is_active()) {
        result["dns"] = private_dns::publish(state).await?;
        tokio::time::sleep(private_dns::GRACE).await;
        result["publish"] = publish_router(state, after, router).await?.0;
    }
    result["members_final"] = converge_members(state, None, nodes).await?;
    Ok(result)
}

/// `cluster.deactivate`: the Routes return to their nodes and the Router serves nothing.
pub async fn deactivate(state: AppState, id: i64) -> JobResult {
    let current = load(id).await?;
    let mut after = current.clone();
    after.state = cdb::state::INACTIVE.into();
    unserve(&state, &current, &after, &current.nodes, async || {
        cdb::set_state(id, cdb::state::INACTIVE, Utc::now()).await?;
        cdb::set_transition(id, None).await
    })
    .await
}

/// `cluster.node_add`: the node joins an active Cluster and its Routes move onto the Router.
pub async fn node_add(state: AppState, id: i64, node: String) -> JobResult {
    let current = load(id).await?;
    let mut plan = current.clone();
    if !plan.nodes.contains(&node) {
        plan.nodes.push(node.clone());
        plan.nodes.sort();
    }
    let record = async || {
        cdb::add_member(id, &node, Utc::now()).await?;
        cdb::set_transition(id, None).await
    };
    if plan.serving_router().is_none() || !plan.is_active() {
        record().await.map_err(db_err)?;
        return Ok(json!({"moved": 0}));
    }
    serve(&state, &current, &plan, &[], record).await
}

/// `cluster.node_remove`: the node's Routes return to it, then it leaves the Cluster.
pub async fn node_remove(state: AppState, id: i64, node: String) -> JobResult {
    let current = load(id).await?;
    let mut after = current.clone();
    after.nodes.retain(|n| *n != node);
    unserve(
        &state,
        &current,
        &after,
        std::slice::from_ref(&node),
        async || {
            cdb::remove_member(id, &node).await?;
            cdb::set_transition(id, None).await
        },
    )
    .await
}

/// `cluster.update` on an active Cluster: a new TLD or old-Orbit upstream moves onto the Router.
pub async fn update(state: AppState, id: i64, fields: cdb::Fields) -> JobResult {
    let current = load(id).await?;
    let mut plan = current.clone();
    plan.name = fields.name.clone();
    plan.tld = fields.tld.clone();
    plan.old_orbit_upstream = fields.old_orbit_upstream.clone();
    let record = async || {
        cdb::update(id, &fields, Utc::now()).await?;
        cdb::set_transition(id, None).await
    };
    if plan.serving_router().is_none() || !plan.is_active() {
        record().await.map_err(db_err)?;
        return Ok(json!({"moved": 0}));
    }
    serve(&state, &current, &plan, &[], record).await
}

/// The job of a running cluster Operation, rebuilt from its input after a Gateway restart.
pub fn job(state: AppState, kind: &str, input: &Value) -> Option<Job> {
    let id = input["cluster_id"].as_i64()?;
    let node = || input["node"].as_str().map(str::to_owned);
    Some(match kind {
        ROUTER_SET => Box::pin(router_set(state, id, node()?)),
        ROUTER_UNSET => Box::pin(router_unset(state, id)),
        ACTIVATE => Box::pin(activate(state, id)),
        DEACTIVATE => Box::pin(deactivate(state, id)),
        NODE_ADD => Box::pin(node_add(state, id, node()?)),
        NODE_REMOVE => Box::pin(node_remove(state, id, node()?)),
        UPDATE => Box::pin(update(
            state,
            id,
            cdb::Fields {
                name: input["name"].as_str()?.to_owned(),
                tld: input["tld"].as_str().map(str::to_owned),
                old_orbit_upstream: input["old_orbit_upstream"].as_str().map(str::to_owned),
            },
        )),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster(state: &str) -> Cluster {
        Cluster {
            id: 3,
            name: "lab".into(),
            tld: Some("test".into()),
            state: state.into(),
            router: Some("router".into()),
            router_status: Some("active".into()),
            retiring_router: None,
            old_orbit_upstream: None,
            transition: None,
            nodes: vec!["m1".into(), "router".into()],
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn route(domain: &str, node: &str) -> PrivateRoute {
        PrivateRoute {
            id: 1,
            domain: domain.into(),
            node: node.into(),
        }
    }

    #[test]
    fn a_withdraw_names_the_certificates_it_removed() {
        let out = json!({"removed": ["router-shop.test.caddy"], "certificates_removed": ["shop.test", "*.old.test"]});
        assert_eq!(
            removed_certificates(&out).collect::<Vec<_>>(),
            ["shop.test", "*.old.test"]
        );
        assert_eq!(removed_certificates(&json!({})).count(), 0);
    }

    #[test]
    fn members_serve_their_cluster_routes_behind_the_router() {
        let routes = [route("shop.test", "m1"), route("own.test", "router")];
        let sources = ["192.168.6.20".to_owned(), "10.6.0.7".to_owned()];
        let m1 = scope_for(&cluster("active"), &routes, "m1", &sources).unwrap();
        assert_eq!(m1.domains, BTreeSet::from(["shop.test".to_owned()]));
        assert_eq!(m1.router_sources, sources);
        // The Router's own Routes keep the Orbit pair and admit anyone.
        let router = scope_for(&cluster("active"), &routes, "router", &sources).unwrap();
        assert_eq!(router.domains, BTreeSet::from(["own.test".to_owned()]));
        assert!(router.router_sources.is_empty());
        // No scope outside a serving Cluster, or for a node outside it.
        assert!(scope_for(&cluster("inactive"), &routes, "m1", &sources).is_none());
        assert!(scope_for(&cluster("active"), &routes, "other", &sources).is_none());
        let mut failed = cluster("active");
        failed.router_status = Some("failed".into());
        assert!(scope_for(&failed, &routes, "m1", &sources).is_none());
    }
}
