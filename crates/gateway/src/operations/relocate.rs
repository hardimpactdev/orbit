//! `node.role_relocate`: moves a role from one node to another with one active holder throughout.
//!
//! Because `ingress` relocation watches public DNS for up to an hour and `websocket` relocation waits out the DNS
//! grace, Gateway restarts during a relocate are a normal path. Each relocate persists its [`Plan`] in
//! `operation_plans` before its first order and updates it at every milestone, with fixed per-step order ids
//! (`<op>.<step>`), so a resumed job never replays a completed switch or overwrites target sites with an already
//! cleared source.
//!
//! Phase 1 prepares the target while its role stays `pending`. Any failure in Phase 1 marks the target `failed` and
//! leaves the source `active`, so `websocket::runtimes()` never counts an uninitialized target and a retry is admitted.
//! Only once the target is initialized and serving does Phase 1 mark the target `active` and hand off to Phase 2
//! (source withdrawal and removal). Any failure in Phase 2 restores the source role to `active` and keeps the target
//! `active`, so neither node is wedged in `removing`.
//!
//! Ported from Orbit's `AdmitNodeRoleOperationAction::relocate`, `NodeRoleRelocateInput`, `role_relocate.rs` and
//! `docs/cli/node/role-relocate.mmd`.

use std::net::IpAddr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_proto::{action, caddyfile};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    Job, JobResult, attach, current_operation, db_err, ingress_watch, instances as iops,
    require_online, role_remove_order, send_order,
};
use crate::{
    AppState,
    api::caddy::publish_params,
    db::{
        self, Operation, caddy as cdb, databases as ddb, instances as idb, projects as pdb,
        websockets as wdb,
    },
};

pub const KIND: &str = "node.role_relocate";

/// The roles a relocate moves.
pub const RELOCATABLE: &[&str] = &["gateway", "websocket", "ingress"];

/// Orbit's DNS grace after switching Reverb to the target (31 s, matching the 30 s TTL plus 1 s).
const DEFAULT_WEBSOCKET_GRACE_SECS: u64 = 31;

/// System CA bundle used for HTTPS upstream HEAD probes (Orbit's `role_relocate::target_probes`).
const SYSTEM_ROOTS: &str = "/etc/ssl/certs/ca-certificates.crt";

/// Tests: deterministic hooks for relocate's DNS watch and websocket grace, without mutating process env vars.
#[cfg(test)]
pub struct TestHooks {
    pub watch: Box<dyn Fn(&[String], &str) -> Result<Value, String> + Send + Sync>,
    pub websocket_grace: Duration,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GatewayPlan {
    #[serde(default)]
    target_role: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct WebsocketPlan {
    #[serde(default)]
    target_role: Option<Value>,
    #[serde(default)]
    registry: Option<Value>,
    /// Frozen list of active attached Instance ids whose Reverb listener changes.
    #[serde(default)]
    instances: Option<Vec<i64>>,
    /// Recorded outputs once every affected Instance switched.
    #[serde(default)]
    switched: Option<Vec<Value>>,
    /// When the DNS grace ends; set once the target is active and Instances switched.
    #[serde(default)]
    grace_until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IngressPlan {
    https_port: i64,
    preamble: String,
    /// Target-ready sites (network `bind` lines stripped so the target binds its own addresses).
    sites: Value,
    #[serde(default)]
    target_role: Option<Value>,
    #[serde(default)]
    probed: Option<Value>,
    #[serde(default)]
    marked: Option<Value>,
    #[serde(default)]
    watched: Option<Value>,
    #[serde(default)]
    published: Option<Value>,
    #[serde(default)]
    withdrawn: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum Plan {
    Gateway(GatewayPlan),
    Websocket(Box<WebsocketPlan>),
    Ingress(Box<IngressPlan>),
}

fn order(step: &str) -> String {
    current_operation()
        .map(|op| format!("{op}.{step}"))
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

async fn load_plan() -> Result<Option<Plan>, String> {
    let Some(op) = current_operation() else {
        return Ok(None);
    };
    let Some(raw) = db::operation_plan(op).await.map_err(db_err)? else {
        return Ok(None);
    };
    serde_json::from_value(raw)
        .map(Some)
        .map_err(|e| format!("stored relocate plan: {e}"))
}

async fn save_plan(plan: &Plan) -> Result<(), String> {
    let Some(op) = current_operation() else {
        return Ok(());
    };
    let raw = serde_json::to_value(plan).map_err(|e| format!("serialize relocate plan: {e}"))?;
    db::put_operation_plan(op, &raw).await.map_err(db_err)
}

/// Rebuilds a running `node.role_relocate` after a Gateway restart, re-taking the node locks on both the source and
/// target nodes. Returns `None` when the input is incomplete or either node is already held.
pub fn resume(state: &AppState, op: &Operation) -> Option<Job> {
    if op.kind != KIND {
        return None;
    }
    let role = op.input["role"].as_str()?.to_owned();
    let from = op.input["from"].as_str()?.to_owned();
    let to = op.node.clone();
    let claim = state.node_locks.claim(&[from.clone(), to.clone()]).ok()?;
    let s = state.clone();
    Some(Box::pin(async move {
        let res = job(s, role, from, to).await;
        drop(claim);
        res
    }))
}

pub async fn job(state: AppState, role: String, from: String, to: String) -> JobResult {
    match role.as_str() {
        "ingress" => ingress(state, from, to).await,
        "websocket" => websocket(state, from, to).await,
        "gateway" => gateway(state, from, to).await,
        other => Err(format!("role {other} cannot be relocated")),
    }
}

async fn apply_role_step(state: &AppState, node: &str, role: &str) -> JobResult {
    require_online(state, node).await?;
    send_order(
        state,
        node,
        action::ROLE_ADD,
        json!({"role": role}),
        order("role-add"),
    )
    .await
    .map_err(|e| format!("role {role}: {e}"))
}

// ---- gateway ----

async fn gateway(state: AppState, from: String, to: String) -> JobResult {
    let mut plan = match load_plan().await? {
        Some(Plan::Gateway(p)) => p,
        _ => {
            let p = GatewayPlan::default();
            save_plan(&Plan::Gateway(p.clone())).await?;
            p
        }
    };
    let target = if let Some(out) = plan.target_role.clone() {
        out
    } else {
        let out = match apply_role_step(&state, &to, "gateway").await {
            Ok(out) => out,
            Err(e) => {
                db::set_role(&to, "gateway", "failed", Utc::now())
                    .await
                    .map_err(db_err)?;
                return Err(e);
            }
        };
        db::set_role(&to, "gateway", "active", Utc::now())
            .await
            .map_err(db_err)?;
        plan.target_role = Some(out.clone());
        save_plan(&Plan::Gateway(plan.clone())).await?;
        out
    };
    db::set_role(&from, "gateway", "removing", Utc::now())
        .await
        .map_err(db_err)?;
    let source = role_remove_order(
        state,
        from.clone(),
        "gateway".into(),
        false,
        "active".into(),
        order("role-remove"),
    )
    .await?;
    Ok(json!({
        "role": "gateway",
        "from": from,
        "to": to,
        "target": target,
        "registry": Value::Null,
        "source": source,
    }))
}

// ---- websocket ----

fn websocket_grace(state: &AppState) -> Result<Duration, String> {
    #[cfg(test)]
    if let Some(hooks) = &state.relocate_test {
        return Ok(hooks.websocket_grace);
    }
    let _ = state;
    let secs = std::env::var("ORBIT_WEBSOCKET_GRACE_SECS")
        .ok()
        .map(|s| s.parse::<u64>())
        .transpose()
        .map_err(|e| format!("ORBIT_WEBSOCKET_GRACE_SECS: {e}"))?
        .unwrap_or(DEFAULT_WEBSOCKET_GRACE_SECS);
    Ok(Duration::from_secs(secs))
}

/// Active attached Instances whose Reverb listener changes when `from` gives up the websocket role and `to` takes it.
async fn affected_websocket_instances(from: &str, to: &str) -> Result<Vec<i64>, String> {
    let records = wdb::node_records().await.map_err(db_err)?;
    let before: Vec<_> = records.iter().filter(|r| r.node != to).cloned().collect();
    let after: Vec<_> = records.iter().filter(|r| r.node != from).cloned().collect();
    let attached = wdb::all_attached_instance_ids().await.map_err(db_err)?;
    let mut ids = Vec::new();
    for id in attached {
        let Some(i) = idb::get(id).await.map_err(db_err)? else {
            continue;
        };
        if i.status != idb::status::ACTIVE {
            continue;
        }
        let old = attach::listener_for(&i.node, &before).map(|r| r.node.as_str());
        let new = attach::listener_for(&i.node, &after).map(|r| r.node.as_str());
        if old != new {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Sends `instance.connection_environment` with the Instance's new Reverb listener (hosts, ACL, CA trust; `.env` keys
/// stay as they are).
async fn switch_websocket_instance(
    state: &AppState,
    instance_id: i64,
    remaining: &[wdb::NodeRecord],
    to: &str,
) -> Result<Option<Value>, String> {
    let Some(i) = idb::get(instance_id).await.map_err(db_err)? else {
        return Ok(None);
    };
    if i.status != idb::status::ACTIVE || wdb::target(i.id).await.map_err(db_err)?.is_none() {
        return Ok(None);
    }
    let listener = attach::listener_for(&i.node, remaining).ok_or_else(|| {
        format!("websocket.runtime_unavailable: target node {to} has no listener record")
    })?;
    let project = pdb::get_project_by_id(i.project_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("project {} of instance {} was removed", i.project_id, i.id))?;
    let prefixes: Vec<String> = ddb::targets(i.id)
        .await
        .map_err(db_err)?
        .into_iter()
        .map(|t| t.prefix)
        .collect();
    let access = attach::access(
        &i.node,
        &prefixes,
        &i.environment,
        Some(listener),
        &state.domain_suffix,
    );
    let mut params = json!({
        "instance_id": i.id,
        "application": iops::application(&i, &project),
        "environment": {"set": [], "remove": []},
        "access": access,
    });
    if i.is_production() {
        params["flavor"] = json!("production");
    }
    require_online(state, &i.node).await?;
    let out = send_order(
        state,
        &i.node,
        action::INSTANCE_CONNECTION_ENVIRONMENT,
        params,
        order(&format!("instance.{}", i.id)),
    )
    .await?;
    Ok(Some(json!({
        "instance_id": i.id,
        "node": i.node,
        "listener": listener.node,
        "result": out,
    })))
}

async fn save_websocket(plan: &WebsocketPlan) -> Result<(), String> {
    save_plan(&Plan::Websocket(Box::new(plan.clone()))).await
}

async fn websocket_prepare(
    state: &AppState,
    from: &str,
    to: &str,
    plan: &mut WebsocketPlan,
) -> Result<(), String> {
    if plan.target_role.is_none() {
        plan.target_role = Some(apply_role_step(state, to, "websocket").await?);
        save_websocket(plan).await?;
    }
    if plan.registry.is_none() {
        let out =
            crate::api::websockets::apply_on_order(state.clone(), to.to_owned(), order("registry"))
                .await
                .map_err(|e| format!("websocket registry on {to}: {e}"))?;
        plan.registry = Some(out);
        save_websocket(plan).await?;
    }
    if plan.switched.is_none() {
        let ids = match &plan.instances {
            Some(ids) => ids.clone(),
            None => {
                let ids = affected_websocket_instances(from, to).await?;
                plan.instances = Some(ids.clone());
                save_websocket(plan).await?;
                ids
            }
        };
        let remaining: Vec<_> = wdb::node_records()
            .await
            .map_err(db_err)?
            .into_iter()
            .filter(|r| r.node != from)
            .collect();
        let mut results = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(switched) = switch_websocket_instance(state, id, &remaining, to).await? {
                results.push(switched);
            }
        }
        db::set_role(to, "websocket", "active", Utc::now())
            .await
            .map_err(db_err)?;
        let grace = websocket_grace(state)?;
        let until = Utc::now() + chrono::TimeDelta::from_std(grace).unwrap_or_default();
        plan.switched = Some(results);
        plan.grace_until = Some(until);
        save_websocket(plan).await?;
    }
    Ok(())
}

async fn websocket(state: AppState, from: String, to: String) -> JobResult {
    let mut plan = match load_plan().await? {
        Some(Plan::Websocket(p)) => *p,
        _ => {
            let p = WebsocketPlan::default();
            save_websocket(&p).await?;
            p
        }
    };
    if let Err(e) = websocket_prepare(&state, &from, &to, &mut plan).await {
        db::set_role(&to, "websocket", "failed", Utc::now())
            .await
            .map_err(db_err)?;
        return Err(e);
    }
    let WebsocketPlan {
        target_role,
        registry,
        switched,
        grace_until,
        ..
    } = plan;
    if let Some(until) = grace_until
        && let Ok(wait) = (until - Utc::now()).to_std()
        && !wait.is_zero()
    {
        tokio::time::sleep(wait).await;
    }
    db::set_role(&from, "websocket", "removing", Utc::now())
        .await
        .map_err(db_err)?;
    let source = role_remove_order(
        state,
        from.clone(),
        "websocket".into(),
        false,
        "active".into(),
        order("role-remove"),
    )
    .await?;
    Ok(json!({
        "role": "websocket",
        "from": from,
        "to": to,
        "target": target_role.unwrap_or(Value::Null),
        "registry": registry.unwrap_or(Value::Null),
        "instances": switched.unwrap_or_default(),
        "source": source,
    }))
}

// ---- ingress ----

/// The public host names the sites serve: no wildcards, no addresses.
pub fn public_names(sites: &Value) -> Vec<String> {
    let mut names: Vec<String> = sites
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["hosts"].as_array().cloned().unwrap_or_default())
        .filter_map(|h| h.as_str().map(str::to_owned))
        .filter(|h| !h.contains('*') && h.contains('.') && h.parse::<IpAddr>().is_err())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Prepares adopted sites for the target ingress node by stripping source-specific network `bind` lines.
pub fn relocate_sites(sites: &Value) -> Value {
    let Some(list) = sites.as_array() else {
        return sites.clone();
    };
    Value::Array(
        list.iter()
            .map(|site| {
                let mut site = site.clone();
                if let Some(text) = site["text"].as_str() {
                    site["text"] = json!(caddyfile::strip_network_binds(text));
                }
                site
            })
            .collect(),
    )
}

/// Builds Orbit's activation HEAD probes (`http.probe`, `method: HEAD`, `status: any`) for each backend/router
/// upstream of `sites`, run from the target before the switch (`docs/cli/node/role-relocate.mmd`).
pub fn activation_probes(sites: &Value) -> Vec<Value> {
    let mut probes = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for site in sites.as_array().into_iter().flatten() {
        let domain = site["hosts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|h| !h.contains('*') && h.contains('.') && h.parse::<IpAddr>().is_err());
        for raw in site["upstreams"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if raw.starts_with("unix/") {
                continue;
            }
            let Some(probe) = probe_for_upstream(raw, domain) else {
                continue;
            };
            let key = probe.to_string();
            if seen.insert(key) {
                probes.push(probe);
            }
        }
    }
    probes
}

fn probe_for_upstream(raw: &str, domain: Option<&str>) -> Option<Value> {
    let (https, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (false, r)
    } else if raw.contains("://") {
        return None;
    } else {
        (false, raw)
    };
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return None;
    }
    if https {
        let (host, port) = split_authority(authority, 443)?;
        if host.parse::<IpAddr>().is_ok()
            && let Some(d) = domain
        {
            let url = if port == 443 {
                format!("https://{d}/")
            } else {
                format!("https://{d}:{port}/")
            };
            let resolve = if host.contains(':') {
                format!("{d}:{port}:[{host}]")
            } else {
                format!("{d}:{port}:{host}")
            };
            return Some(json!({
                "url": url,
                "method": "HEAD",
                "status": "any",
                "budget_ms": 10_000,
                "ca": SYSTEM_ROOTS,
                "resolve": resolve,
            }));
        }
        return Some(json!({
            "url": format!("https://{authority}/"),
            "method": "HEAD",
            "status": "any",
            "budget_ms": 10_000,
            "ca": SYSTEM_ROOTS,
        }));
    }
    let mut probe = json!({
        "url": format!("http://{authority}/"),
        "method": "HEAD",
        "status": "any",
        "budget_ms": 10_000,
    });
    if let Some(d) = domain {
        probe["headers"] = json!([{"name": "Host", "value": d}]);
    }
    Some(probe)
}

fn split_authority(authority: &str, default_port: u16) -> Option<(&str, u16)> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']')?;
        if after.is_empty() {
            return Some((host, default_port));
        }
        let port = after.strip_prefix(':')?.parse::<u16>().ok()?;
        return (port > 0).then_some((host, port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => {
            let port = port.parse::<u16>().ok()?;
            (!host.is_empty() && port > 0).then_some((host, port))
        }
        _ => Some((authority, default_port)),
    }
}

async fn watch_ingress(state: &AppState, names: &[String], to: &str) -> Result<Value, String> {
    #[cfg(test)]
    if let Some(hooks) = &state.relocate_test {
        return (hooks.watch)(names, to);
    }
    let _ = state;
    let cfg = ingress_watch::Config::from_env()?;
    ingress_watch::watch(&cfg, names, to).await
}

async fn save_ingress(plan: &IngressPlan) -> Result<(), String> {
    save_plan(&Plan::Ingress(Box::new(plan.clone()))).await
}

async fn ingress_prepare(state: &AppState, to: &str, plan: &mut IngressPlan) -> Result<(), String> {
    if plan.target_role.is_none() {
        plan.target_role = Some(apply_role_step(state, to, "ingress").await?);
        save_ingress(plan).await?;
    }
    if plan.probed.is_none() {
        let probes = activation_probes(&plan.sites);
        let out = if probes.is_empty() {
            json!({"probed": []})
        } else {
            require_online(state, to).await?;
            send_order(
                state,
                to,
                action::HTTP_PROBE,
                json!({"probes": probes}),
                order("probe"),
            )
            .await?
        };
        plan.probed = Some(out);
        save_ingress(plan).await?;
    }
    if plan.marked.is_none() {
        require_online(state, to).await?;
        let out = send_order(
            state,
            to,
            action::CADDY_ADOPTED_PUBLISH,
            publish_params(&plan.sites, Some(to)),
            order("mark"),
        )
        .await?;
        plan.marked = Some(out);
        save_ingress(plan).await?;
    }
    if plan.watched.is_none() {
        let names = public_names(&plan.sites);
        // Until the watch passes, the source keeps the role and serves; the target's sites wait unseen.
        plan.watched = Some(watch_ingress(state, &names, to).await?);
        save_ingress(plan).await?;
    }
    if plan.published.is_none() {
        require_online(state, to).await?;
        let out = send_order(
            state,
            to,
            action::CADDY_ADOPTED_PUBLISH,
            publish_params(&plan.sites, None),
            order("publish"),
        )
        .await?;
        cdb::record_relocated_sites(to, plan.https_port, &plan.preamble, &plan.sites, Utc::now())
            .await
            .map_err(db_err)?;
        db::set_role(to, "ingress", "active", Utc::now())
            .await
            .map_err(db_err)?;
        plan.published = Some(out);
        save_ingress(plan).await?;
    }
    Ok(())
}

async fn ingress(state: AppState, from: String, to: String) -> JobResult {
    let mut plan = match load_plan().await? {
        Some(Plan::Ingress(p)) => *p,
        _ => {
            let source = match cdb::get(&from)
                .await
                .map_err(db_err)?
                .filter(|a| a.status != cdb::status::RESTORED)
            {
                Some(s) => s,
                None => {
                    db::set_role(&to, "ingress", "failed", Utc::now())
                        .await
                        .map_err(db_err)?;
                    return Err(
                        "ingress.sites_unknown: Orbit does not serve the source's sites; adopt its Caddy first"
                            .into(),
                    );
                }
            };
            let p = IngressPlan {
                https_port: source.https_port,
                preamble: source.preamble,
                sites: relocate_sites(&source.sites),
                target_role: None,
                probed: None,
                marked: None,
                watched: None,
                published: None,
                withdrawn: None,
            };
            save_ingress(&p).await?;
            p
        }
    };
    if let Err(e) = ingress_prepare(&state, &to, &mut plan).await {
        db::set_role(&to, "ingress", "failed", Utc::now())
            .await
            .map_err(db_err)?;
        return Err(e);
    }

    // Target is active and serving; withdraw the source and remove its role. Any failure here restores the source role
    // to `active` so the node is never wedged in `removing`, while the target stays `active`.
    db::set_role(&from, "ingress", "removing", Utc::now())
        .await
        .map_err(db_err)?;
    if plan.withdrawn.is_none() {
        let res = match require_online(&state, &from).await {
            Ok(()) => {
                send_order(
                    &state,
                    &from,
                    action::CADDY_ADOPTED_PUBLISH,
                    json!({"sites": []}),
                    order("withdraw"),
                )
                .await
            }
            Err(e) => Err(e),
        };
        let out = match res {
            Ok(out) => out,
            Err(e) => {
                db::set_role(&from, "ingress", "active", Utc::now())
                    .await
                    .map_err(db_err)?;
                return Err(e);
            }
        };
        cdb::set_sites(&from, &json!([]), Utc::now())
            .await
            .map_err(db_err)?;
        plan.withdrawn = Some(out);
        save_ingress(&plan).await?;
    }
    let IngressPlan {
        target_role,
        probed,
        marked,
        watched,
        published,
        withdrawn,
        ..
    } = plan;
    let removed = role_remove_order(
        state,
        from.clone(),
        "ingress".into(),
        false,
        "active".into(),
        order("role-remove"),
    )
    .await?;
    Ok(json!({
        "role": "ingress",
        "from": from,
        "to": to,
        "target": target_role.unwrap_or(Value::Null),
        "probe": probed.unwrap_or(Value::Null),
        "marked": marked.unwrap_or(Value::Null),
        "watch": watched.unwrap_or(Value::Null),
        "published": published.unwrap_or(Value::Null),
        "withdrawn": withdrawn.unwrap_or(Value::Null),
        "source": removed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_watch_follows_every_public_name_once() {
        let sites = json!([
            {"name": "route-389", "hosts": ["nckrtl.com"]},
            {"name": "a", "hosts": ["mealou.app", "*.mealou.app", "10.0.0.8"]},
            {"name": "b", "hosts": ["nckrtl.com", "localhost"]},
        ]);
        assert_eq!(public_names(&sites), ["mealou.app", "nckrtl.com"]);
    }

    #[test]
    fn relocate_sites_strips_source_network_binds_from_each_site() {
        let sites = json!([
            {
                "name": "route-389",
                "hosts": ["nckrtl.com"],
                "upstreams": ["https://10.0.0.4"],
                "text": "nckrtl.com {\n    bind 0.0.0.0 10.44.0.16 10.0.0.8\n    tls force_automate\n    reverse_proxy https://10.0.0.4\n}\n"
            }
        ]);
        let moved = relocate_sites(&sites);
        let text = moved[0]["text"].as_str().unwrap();
        assert!(!text.contains("bind 0.0.0.0"), "{text}");
        assert!(!text.contains("10.44.0.16"), "{text}");
        assert!(text.contains("tls force_automate"), "{text}");
        assert!(text.contains("reverse_proxy https://10.0.0.4"), "{text}");
    }

    #[test]
    fn activation_probes_build_head_requests_for_http_and_https_upstreams() {
        let sites = json!([
            {"name": "route-389", "hosts": ["nckrtl.com"], "upstreams": ["https://10.0.0.4"]},
            {"name": "route-277", "hosts": ["sync.mealou.app"], "upstreams": ["http://10.0.0.6:8095"]},
            {"name": "route-dup", "hosts": ["sync.mealou.app"], "upstreams": ["http://10.0.0.6:8095"]},
            {"name": "route-static", "hosts": ["static.example"], "upstreams": []},
        ]);
        let probes = activation_probes(&sites);
        assert_eq!(
            probes,
            vec![
                json!({
                    "url": "https://nckrtl.com/",
                    "method": "HEAD",
                    "status": "any",
                    "budget_ms": 10_000,
                    "ca": SYSTEM_ROOTS,
                    "resolve": "nckrtl.com:443:10.0.0.4",
                }),
                json!({
                    "url": "http://10.0.0.6:8095/",
                    "method": "HEAD",
                    "status": "any",
                    "budget_ms": 10_000,
                    "headers": [{"name": "Host", "value": "sync.mealou.app"}],
                }),
            ]
        );
    }
}
